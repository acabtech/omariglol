//! The entire Tauri IPC surface.
//!
//! Long-running work (discovery, benchmarks, screenshots, scripts) must not
//! block the UI thread, so those commands run on `spawn_blocking` and report
//! progress through Tauri events.
//!
//! ## State
//!
//! The app is organised around the **workspace** model (concepts.md §2.4): a
//! [`WorkspaceManager`] owns the set of workspaces and tracks the active one,
//! and a map of live [`Connection`]s holds one transport session per connected
//! instrument. A single embedded Python [`ScriptEngine`] is shared.
//!
//! [`WorkspaceState`] is cheap to clone (every field is an `Arc`), so a clone
//! can be moved into a background task while the managed copy stays put.
//!
//! ## Locking
//!
//! The manager and the session map are separate mutexes. Commands never hold
//! both at once: they read what they need from the manager, release it, do the
//! network work under the session lock, then re-acquire the manager to record
//! the result. This keeps the lock order trivial and deadlock-free.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omariglol_core::benchmark::{self, BenchmarkOptions, BenchmarkReport};
use omariglol_core::capture::{CaptureSession, FileCaptureSource};
use omariglol_core::connection::Connection;
use omariglol_core::device::{Device, Target, Transport};
use omariglol_core::discovery;
use omariglol_core::discovery_engine::DEFAULT_TTL_SECS;
use omariglol_core::discovery_engine::{
    CachedInstrument, DiscoveryEngine, DiscoveryEvent, DiscoveryOptions, DiscoveryReport,
};
use omariglol_core::driver::{InstrumentDriver, instrument_type_for_usb};
use omariglol_core::error::Error;
use omariglol_core::instrument::{Instrument, InstrumentId, InstrumentState};
use omariglol_core::netconfig::{self, NetworkConfig};
use omariglol_core::preset::Preset;
use omariglol_core::rule::Rule;
use omariglol_core::screenshot::{self, ImageFormat, Screenshot};
use omariglol_core::snippets::{Snippet, SnippetLibrary};
use omariglol_core::timeline::{TimelineEvent, TimelineEventKind};
use omariglol_core::trigger::Trigger;
use omariglol_core::waveform::{
    AnalogRender, DigitalRender, DigitalRenderBuilder, MAX_DIGITAL_SAMPLES,
};
use omariglol_core::workspace::{
    InstrumentUpdate, Workspace, WorkspaceId, WorkspaceManager, now_millis,
};
use omariglol_script::{ScriptEngine, ScriptOptions};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, State};

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Event emitted as each instrument is discovered.
pub const EVENT_DISCOVER_DEVICE: &str = "discover:device";
/// Event emitted after each benchmark round trip.
pub const EVENT_BENCHMARK_SAMPLE: &str = "benchmark:sample";
/// Event emitted for each line, sample or status a script produces.
pub const EVENT_SCRIPT_EVENT: &str = "script:event";

/// An instrument in the workspace connected successfully.
pub const EVENT_WORKSPACE_INSTRUMENT_CONNECTED: &str = "workspace:instrument-connected";
/// An instrument in the workspace disconnected.
pub const EVENT_WORKSPACE_INSTRUMENT_DISCONNECTED: &str = "workspace:instrument-disconnected";
/// An instrument reported an error.
pub const EVENT_WORKSPACE_INSTRUMENT_ERROR: &str = "workspace:instrument-error";
/// An instrument's state changed.
pub const EVENT_WORKSPACE_INSTRUMENT_STATE: &str = "workspace:instrument-state";
/// A conditional routing rule was evaluated and its action executed.
pub const EVENT_WORKSPACE_RULE_FIRED: &str = "workspace:rule-fired";
/// A trigger condition was met and its action executed.
pub const EVENT_WORKSPACE_TRIGGER_FIRED: &str = "workspace:trigger-fired";
/// A new event was added to the shared timeline.
pub const EVENT_WORKSPACE_TIMELINE_EVENT: &str = "workspace:timeline-event";
/// A preset was applied to all target instruments.
pub const EVENT_WORKSPACE_PRESET_APPLIED: &str = "workspace:preset-applied";
/// A structured event from the discovery engine.
pub const EVENT_DISCOVERY_EVENT: &str = "discovery:event";
/// Progress while streaming a capture file: samples captured so far.
pub const EVENT_CAPTURE_PROGRESS: &str = "capture:progress";
/// A completed column block of a running capture, for live drawing.
pub const EVENT_CAPTURE_BLOCK: &str = "capture:block";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors surfaced to the frontend.
#[derive(Debug, Clone, Serialize)]
pub struct CommandError {
    /// Machine-readable category, so the UI can choose a message.
    pub kind: String,
    pub message: String,
}

impl CommandError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        CommandError {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

pub type CommandResult<T> = std::result::Result<T, CommandError>;

/// Build a driver description, consulting the user's profile database when
/// it is readable.
///
/// A missing or unreadable profile directory must never break instrument
/// views, so a load error falls back to the compiled driver table.
fn driver_for_idn(idn: &str) -> InstrumentDriver {
    match omariglol_core::ProfileDatabase::open_default() {
        Ok(database) => InstrumentDriver::from_idn_with_database(idn, &database),
        Err(_) => InstrumentDriver::from_idn(idn),
    }
}

/// Map a core error onto a machine-readable `kind` plus a message.
///
/// Timeouts are classified first, so an OS-level `TimedOut` I/O error is
/// reported as `timeout` rather than the generic `io`.
impl From<Error> for CommandError {
    fn from(err: Error) -> Self {
        let kind = if err.is_timeout() {
            "timeout"
        } else {
            match &err {
                Error::Io(_) => "io",
                Error::Addr(_) => "addr",
                Error::Timeout(_) => "timeout",
                Error::Vxi11 { .. } => "vxi11",
                Error::Rpc(_) => "rpc",
                Error::Portmap { .. } => "portmap",
                Error::NotFound(_) => "not-found",
                Error::Malformed(_) => "malformed",
                Error::ScreenshotUnsupported(_) => "screenshot-unsupported",
                Error::Unsupported(_) => "unsupported",
                Error::Usb(_) => "usb",
                Error::UsbTmc(_) => "usbtmc",
                Error::Other(_) => "other",
            }
        };
        CommandError::new(kind, err.to_string())
    }
}

/// Map a scripting error onto a machine-readable `kind` plus a message.
impl From<omariglol_script::ScriptError> for CommandError {
    fn from(err: omariglol_script::ScriptError) -> Self {
        use omariglol_script::ScriptError;
        let kind = match &err {
            ScriptError::Read { .. } => "io",
            ScriptError::Python { .. } => "python",
            ScriptError::Cancelled => "cancelled",
            ScriptError::Timeout(_) => "timeout",
            ScriptError::InterpreterUnavailable(_) => "interpreter",
            ScriptError::Other(_) => "other",
        };
        CommandError::new(kind, err.to_string())
    }
}

/// Wrap a background-task join failure.
fn join_error(err: impl std::fmt::Display) -> CommandError {
    CommandError::new("internal", format!("background task failed: {err}"))
}

/// The standard "no instrument connected" error.
fn no_session() -> CommandError {
    CommandError::new(
        "no-session",
        "No instrument connected. Open one from Search.",
    )
}

/// Drop live sessions for `deleted_ids` unless another workspace still owns
/// them.
///
/// Sessions are keyed by instrument id only, so a connection is closed solely
/// when no remaining workspace references the instrument. The manager lock must
/// be released before calling this, since it takes the session lock.
fn close_orphaned_sessions(
    sessions: &mut HashMap<InstrumentId, SharedConnection>,
    deleted_ids: &[InstrumentId],
    remaining_ids: &[InstrumentId],
) {
    sessions.retain(|instrument_id, connection| {
        let keep = !deleted_ids.contains(instrument_id) || remaining_ids.contains(instrument_id);
        if !keep {
            connection.lock().unwrap().close();
        }
        keep
    });
}

/// The standard "no such instrument" error.
fn no_instrument(id: impl std::fmt::Display) -> CommandError {
    CommandError::new(
        "no-instrument",
        format!("No instrument '{id}' in the active workspace."),
    )
}

/// The standard "no active workspace" error.
fn no_workspace() -> CommandError {
    CommandError::new("no-workspace", "No active workspace.")
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// What the desktop's one-step undo will restore.
#[derive(Clone)]
enum UndoEntry {
    /// A workspace snapshot, whether it was active, and a fingerprint of the
    /// workspace right after the destructive action (`None` when it was
    /// deleted). Undo refuses to run if the workspace changed since, so a
    /// later edit or connection is never silently reverted.
    Workspace {
        workspace: Workspace,
        active: bool,
        expected_fingerprint: Option<String>,
    },
    /// The discovery cache entries cleared by the last action.
    Discovery { entries: Vec<CachedInstrument> },
}

/// A live connection shared between commands.
///
/// Each connection has its own mutex, so a slow round trip on one instrument
/// never blocks commands against another. Only a quick lookup of the handle
/// touches the session map's own lock.
type SharedConnection = Arc<Mutex<Connection>>;

/// Shared application state.
///
/// Cloning is cheap: every field is an `Arc`, so a clone can be moved into a
/// `spawn_blocking` task while the managed copy stays put.
#[derive(Clone)]
pub struct WorkspaceState {
    /// The set of workspaces and the active one.
    manager: Arc<Mutex<WorkspaceManager>>,
    /// Live connections, keyed by instrument id.
    sessions: Arc<Mutex<HashMap<InstrumentId, SharedConnection>>>,
    /// The embedded Python engine, created on first use.
    engine: Arc<Mutex<Option<ScriptEngine>>>,
    /// The cancellation handle of the running script, if any.
    script_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    /// The cancellation flag of the running benchmark, if any.
    benchmark_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    /// The discovery engine and its shared TTL cache.
    discovery: DiscoveryEngine,
    /// The snapshot behind the one-step undo toast, if any.
    undo: Arc<Mutex<Option<UndoEntry>>>,
}

impl WorkspaceState {
    /// An in-memory state with no persistence.
    pub fn new() -> Self {
        WorkspaceState {
            manager: Arc::new(Mutex::new(WorkspaceManager::new())),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            engine: Arc::new(Mutex::new(None)),
            script_cancel: Arc::new(Mutex::new(None)),
            benchmark_cancel: Arc::new(Mutex::new(None)),
            discovery: DiscoveryEngine::new(DEFAULT_TTL_SECS),
            undo: Arc::new(Mutex::new(None)),
        }
    }

    /// A state that persists workspaces to `dir` and loads any already there.
    pub fn with_dir(dir: impl Into<std::path::PathBuf>) -> Self {
        let mut manager = WorkspaceManager::with_dir(dir);
        let _ = manager.load_all();
        WorkspaceState {
            manager: Arc::new(Mutex::new(manager)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            engine: Arc::new(Mutex::new(None)),
            script_cancel: Arc::new(Mutex::new(None)),
            benchmark_cancel: Arc::new(Mutex::new(None)),
            discovery: DiscoveryEngine::new(DEFAULT_TTL_SECS),
            undo: Arc::new(Mutex::new(None)),
        }
    }

    /// Ensure an active workspace exists, creating a default one if needed.
    fn ensure_workspace(&self) -> WorkspaceId {
        let mut manager = self.manager.lock().unwrap();
        if let Some(id) = manager.active_id() {
            return id.clone();
        }
        // Prefer activating a workspace that already exists over creating a
        // second one with the default name, which `create` would now reject.
        if let Some(id) = manager.list().first().map(|workspace| workspace.id.clone()) {
            manager.open(&id);
            return id;
        }
        manager
            .create("Default Workspace")
            .expect("no workspaces existed, so the default cannot collide")
    }

    /// The shared handle for a connected instrument, if any.
    ///
    /// Clones the handle out and releases the session map lock, so the caller
    /// can lock only this connection for the duration of its I/O.
    fn session(&self, id: &InstrumentId) -> Option<SharedConnection> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    /// Record a timeline event on the active workspace.
    fn record_timeline(
        &self,
        instrument_id: Option<InstrumentId>,
        kind: TimelineEventKind,
        message: impl Into<String>,
    ) {
        let mut manager = self.manager.lock().unwrap();
        if let Some(workspace) = manager.active_mut() {
            workspace.timeline.record(TimelineEvent::new(
                now_millis(),
                instrument_id,
                kind,
                message,
            ));
        }
    }

    /// Remember a workspace so the undo toast can put it back.
    ///
    /// `expected_fingerprint` is the serialized state right after the
    /// destructive action; undo only applies while the workspace still looks
    /// like that.
    fn set_workspace_undo(
        &self,
        workspace: Workspace,
        active: bool,
        expected_fingerprint: Option<String>,
    ) {
        *self.undo.lock().unwrap() = Some(UndoEntry::Workspace {
            workspace,
            active,
            expected_fingerprint,
        });
    }

    /// The fingerprint used to decide whether an undo snapshot is still valid.
    fn workspace_fingerprint(workspace: &Workspace) -> String {
        serde_json::to_string(workspace).unwrap_or_default()
    }

    /// Remember the discovery cache so the undo toast can put it back.
    fn snapshot_discovery(&self) {
        let entries = self
            .discovery
            .cache()
            .lock()
            .unwrap()
            .all()
            .into_iter()
            .cloned()
            .collect();
        *self.undo.lock().unwrap() = Some(UndoEntry::Discovery { entries });
    }
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self::new()
    }
}

/// Build a transport target from an instrument's configuration.
fn target_for(instrument: &Instrument) -> Target {
    let mut target = Target::from_device(&instrument.device, instrument.config.transport)
        .with_timeout(instrument.config.timeout());
    if let Some(port) = instrument.config.port {
        target = target.with_port(port);
    }
    target.device_name = instrument.device.device_name.clone();
    target
}

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// An instrument as the frontend needs it, with derived display fields.
#[derive(Debug, Clone, Serialize)]
pub struct InstrumentView {
    pub id: String,
    pub label: String,
    pub address: String,
    pub transport: Transport,
    pub port: Option<u16>,
    pub timeout_secs: u64,
    pub state: InstrumentState,
    pub idn: Option<String>,
    pub instrument_type: String,
    pub instrument_glyph: String,
    pub last_error: Option<String>,
    pub capabilities: Vec<String>,
}

impl From<&Instrument> for InstrumentView {
    fn from(instrument: &Instrument) -> Self {
        let driver = instrument.idn.as_deref().map(driver_for_idn);
        // A device with no `*IDN?` may still be a first-class USB instrument
        // (e.g. the NI USB-6009 DAQ, which speaks no SCPI at all). Fall back to
        // descriptor-based recognition. The `(Some(driver), _)` arm below takes
        // precedence, so this is only consulted when there is no IDN.
        let usb_type = instrument
            .device
            .usb
            .as_ref()
            .and_then(|selector| instrument_type_for_usb(selector.vendor, selector.product));
        let (instrument_type, glyph) = match (&driver, &usb_type) {
            (Some(driver), _) => (
                driver.instrument_type.label().to_string(),
                driver.instrument_type.glyph().to_string(),
            ),
            (None, Some(kind)) => (kind.label().to_string(), kind.glyph().to_string()),
            (None, None) => ("instrument".to_string(), "inst".to_string()),
        };
        InstrumentView {
            id: instrument.id.to_string(),
            label: instrument.label(),
            // `display_address` renders a USB instrument as its `usb:...`
            // selector; the raw `address` is `0.0.0.0` for USB and would show
            // the wrong thing in the workspace and topology views.
            address: instrument.device.display_address(),
            transport: instrument.config.transport,
            port: instrument.config.port,
            timeout_secs: instrument.config.timeout_secs,
            state: instrument.state,
            idn: instrument.idn.clone(),
            instrument_type,
            instrument_glyph: glyph,
            last_error: instrument.last_error.clone(),
            capabilities: instrument
                .capabilities
                .iter()
                .map(|c| c.to_string())
                .collect(),
        }
    }
}

/// A workspace summary for the workspace list.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceSummary {
    pub id: String,
    pub name: String,
    pub instrument_count: usize,
    pub connected_count: usize,
    pub modified_ms: u64,
    pub active: bool,
}

/// The full active workspace, with the timeline reduced to a count.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceView {
    pub id: String,
    pub name: String,
    pub instruments: Vec<InstrumentView>,
    pub presets: Vec<Preset>,
    pub rules: Vec<Rule>,
    pub triggers: Vec<Trigger>,
    pub timeline_len: usize,
    pub modified_ms: u64,
}

impl WorkspaceView {
    fn from_workspace(workspace: &Workspace) -> Self {
        WorkspaceView {
            id: workspace.id.to_string(),
            name: workspace.name.clone(),
            instruments: workspace
                .instruments
                .iter()
                .map(InstrumentView::from)
                .collect(),
            presets: workspace.presets.clone(),
            rules: workspace.rules.clone(),
            triggers: workspace.triggers.clone(),
            timeline_len: workspace.timeline.len(),
            modified_ms: workspace.modified_ms,
        }
    }
}

/// A payload describing an instrument state change.
#[derive(Debug, Clone, Serialize)]
pub struct InstrumentEvent {
    pub workspace_id: String,
    pub instrument_id: String,
    pub state: InstrumentState,
    pub idn: Option<String>,
    pub message: Option<String>,
    pub timestamp_ms: u64,
}

/// A payload describing a rule or trigger firing.
#[derive(Debug, Clone, Serialize)]
pub struct AutomationEvent {
    pub workspace_id: String,
    pub id: String,
    pub source: String,
    pub target: String,
    pub command: Option<String>,
    pub message: String,
    pub timestamp_ms: u64,
}

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

/// The application version, shown in the About panel.
#[tauri::command]
pub fn version() -> String {
    omariglol_core::VERSION.to_string()
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Arguments for [`discover`].
#[derive(Debug, Deserialize)]
pub struct DiscoverRequest {
    /// Also browse mDNS/DNS-SD.
    pub mdns: bool,
    /// How long to listen, in seconds.
    pub timeout_secs: u64,
}

/// Find instruments on the network.
///
/// Emits `discover:device` events as results arrive, then resolves with the
/// full list, so the UI can populate incrementally.
#[tauri::command]
pub async fn discover(app: AppHandle, request: DiscoverRequest) -> CommandResult<Vec<Device>> {
    let timeout = Duration::from_secs(request.timeout_secs);
    let mdns = request.mdns;
    tauri::async_runtime::spawn_blocking(move || {
        let mut devices = discovery::discover_vxi11(timeout).unwrap_or_default();
        for device in &devices {
            let _ = app.emit(EVENT_DISCOVER_DEVICE, device.clone());
        }
        if mdns && let Ok(found) = discovery::discover_mdns(timeout) {
            for device in &found {
                let _ = app.emit(EVENT_DISCOVER_DEVICE, device.clone());
            }
            devices = discovery::merge_devices(devices, found);
        }
        Ok(devices)
    })
    .await
    .map_err(join_error)?
}

// ---------------------------------------------------------------------------
// Discovery engine
// ---------------------------------------------------------------------------

/// A serde default of `true`.
fn default_true() -> bool {
    true
}

/// The default broadcast/mDNS listen window, in seconds.
fn default_listen_secs() -> u64 {
    3
}

/// The default cache TTL, in seconds.
fn default_ttl() -> u64 {
    DEFAULT_TTL_SECS
}

/// Arguments for [`discovery_scan`].
#[derive(Debug, Deserialize)]
pub struct DiscoveryScanRequest {
    /// Run the VXI-11 broadcast strategy.
    #[serde(default = "default_true")]
    pub use_broadcast: bool,
    /// Run the mDNS/DNS-SD strategy.
    #[serde(default = "default_true")]
    pub use_mdns: bool,
    /// Scan the local subnet with direct TCP probes.
    #[serde(default = "default_true")]
    pub scan_subnet: bool,
    /// Additional hosts to probe (static addresses, other subnets).
    #[serde(default)]
    pub extra_hosts: Vec<String>,
    /// The broadcast/mDNS listen window, in seconds.
    #[serde(default = "default_listen_secs")]
    pub timeout_secs: u64,
    /// The TTL applied to new cache entries, in seconds.
    #[serde(default = "default_ttl")]
    pub ttl_secs: u64,
    /// Skip hosts whose cache entry is still fresh.
    #[serde(default = "default_true")]
    pub incremental: bool,
}

/// Describe a network configuration in one line, for the timeline.
fn describe_network(config: &NetworkConfig) -> String {
    match &config.primary {
        Some(interface) => {
            let vlan = interface
                .vlan
                .map(|vlan| format!(" (vlan {vlan})"))
                .unwrap_or_default();
            format!(
                "{}/{} on {}{}",
                interface.address, interface.prefix_len, interface.name, vlan
            )
        }
        None => "offline".to_string(),
    }
}

/// Run the multi-strategy discovery engine.
///
/// Emits `discovery:event` events and records structured events on the shared
/// timeline for audit and replay.
#[tauri::command]
pub async fn discovery_scan(
    app: AppHandle,
    state: State<'_, WorkspaceState>,
    request: DiscoveryScanRequest,
) -> CommandResult<DiscoveryReport> {
    let state = state.inner().clone();
    let engine = state.discovery.clone();
    let extra_hosts: Vec<IpAddr> = request
        .extra_hosts
        .iter()
        .filter_map(|host| host.parse().ok())
        .collect();
    let options = DiscoveryOptions {
        use_broadcast: request.use_broadcast,
        use_mdns: request.use_mdns,
        scan_subnet: request.scan_subnet,
        extra_hosts,
        ttl_secs: request.ttl_secs,
        incremental: request.incremental,
        listen_timeout: Duration::from_secs(request.timeout_secs),
        ..Default::default()
    };

    tauri::async_runtime::spawn_blocking(move || {
        let state_for_events = state.clone();
        let app_for_events = app.clone();
        let on_event = move |event: DiscoveryEvent| {
            let _ = app_for_events.emit(EVENT_DISCOVERY_EVENT, event.clone());
            let (kind, message) = match &event {
                DiscoveryEvent::Started { strategies } => (
                    TimelineEventKind::Marker,
                    format!("discovery started: {}", strategies.join(", ")),
                ),
                DiscoveryEvent::NetworkDetected { config } => (
                    TimelineEventKind::Marker,
                    format!("network: {}", describe_network(config)),
                ),
                DiscoveryEvent::InstrumentFound { instrument } => {
                    let label = if instrument.model.is_empty() {
                        "instrument"
                    } else {
                        instrument.model.as_str()
                    };
                    (
                        TimelineEventKind::Marker,
                        format!("found {label} at {}", instrument.display_address()),
                    )
                }
                // Progress is too noisy for the timeline; it is emitted as an
                // event only.
                DiscoveryEvent::Progress { .. } => return,
                DiscoveryEvent::Finished { found, elapsed_ms } => (
                    TimelineEventKind::Marker,
                    format!("discovery finished: {found} found in {elapsed_ms:.0} ms"),
                ),
            };
            state_for_events.record_timeline(None, kind, message);
        };
        Ok(engine.run(&options, on_event))
    })
    .await
    .map_err(join_error)?
}

/// Return every cached discovery result, fresh or not.
#[tauri::command]
pub async fn discovery_cache(
    state: State<'_, WorkspaceState>,
) -> CommandResult<Vec<CachedInstrument>> {
    let state = state.inner().clone();
    let cache = state.discovery.cache();
    let guard = cache.lock().unwrap();
    Ok(guard.all().into_iter().cloned().collect())
}

/// Clear the discovery cache, forcing the next scan to probe everything.
#[tauri::command]
pub async fn discovery_invalidate(state: State<'_, WorkspaceState>) -> CommandResult<()> {
    let state = state.inner().clone();
    state.snapshot_discovery();
    let cache = state.discovery.cache();
    cache.lock().unwrap().clear();
    Ok(())
}

/// Forget one cached discovery result, by cache key.
///
/// The key is the value shown in the Discovery table: an IP address, or the
/// `usb:...` selector. Returns whether an entry was removed.
#[tauri::command]
pub async fn discovery_remove(
    state: State<'_, WorkspaceState>,
    address: String,
) -> CommandResult<bool> {
    let state = state.inner().clone();
    let cache = state.discovery.cache();
    Ok(cache.lock().unwrap().remove(&address))
}

/// Detect the current network configuration.
#[tauri::command]
pub async fn network_config() -> CommandResult<NetworkConfig> {
    Ok(netconfig::detect())
}

// ---------------------------------------------------------------------------
// Workspace management
// ---------------------------------------------------------------------------

/// Create a new workspace and make it active.
#[tauri::command]
pub async fn workspace_create(
    state: State<'_, WorkspaceState>,
    name: String,
) -> CommandResult<WorkspaceView> {
    let state = state.inner().clone();
    let mut manager = state.manager.lock().unwrap();
    let id = manager
        .create(name)
        .map_err(|error| CommandError::new("invalid", error.to_string()))?;
    let _ = manager.save(&id);
    let workspace = manager.get(&id).ok_or_else(no_workspace)?;
    Ok(WorkspaceView::from_workspace(workspace))
}

/// Rename a workspace.
#[tauri::command]
pub async fn workspace_rename(
    state: State<'_, WorkspaceState>,
    id: String,
    name: String,
) -> CommandResult<WorkspaceView> {
    let state = state.inner().clone();
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(CommandError::new(
            "invalid",
            "workspace name cannot be empty",
        ));
    }
    let workspace_id = WorkspaceId(id);
    let mut manager = state.manager.lock().unwrap();
    if manager
        .list()
        .iter()
        .any(|workspace| workspace.id != workspace_id && workspace.name == name)
    {
        return Err(CommandError::new(
            "invalid",
            format!("a workspace named '{name}' already exists"),
        ));
    }
    {
        let workspace = manager.get_mut(&workspace_id).ok_or_else(no_workspace)?;
        workspace.name = name;
        workspace.touch();
    }
    manager
        .save(&workspace_id)
        .map_err(|e| CommandError::new("io", format!("could not save the workspace: {e}")))?;
    let workspace = manager.get(&workspace_id).ok_or_else(no_workspace)?;
    Ok(WorkspaceView::from_workspace(workspace))
}

/// List all saved workspaces with summary metadata.
#[tauri::command]
pub async fn workspace_list(
    state: State<'_, WorkspaceState>,
) -> CommandResult<Vec<WorkspaceSummary>> {
    let state = state.inner().clone();
    let manager = state.manager.lock().unwrap();
    let active = manager.active_id().cloned();
    Ok(manager
        .list()
        .iter()
        .map(|workspace| WorkspaceSummary {
            id: workspace.id.to_string(),
            name: workspace.name.clone(),
            instrument_count: workspace.instruments.len(),
            connected_count: workspace.connected_count(),
            modified_ms: workspace.modified_ms,
            active: active.as_ref() == Some(&workspace.id),
        })
        .collect())
}

/// Open a workspace, making it active and returning its contents.
#[tauri::command]
pub async fn workspace_open(
    state: State<'_, WorkspaceState>,
    id: String,
) -> CommandResult<WorkspaceView> {
    let state = state.inner().clone();
    let mut manager = state.manager.lock().unwrap();
    let workspace_id = WorkspaceId(id);
    if !manager.open(&workspace_id) {
        return Err(no_workspace());
    }
    let workspace = manager.get(&workspace_id).ok_or_else(no_workspace)?;
    Ok(WorkspaceView::from_workspace(workspace))
}

/// Persist the active workspace.
#[tauri::command]
pub async fn workspace_save(state: State<'_, WorkspaceState>) -> CommandResult<()> {
    let state = state.inner().clone();
    let manager = state.manager.lock().unwrap();
    manager
        .save_active()
        .map_err(|e| CommandError::new("io", format!("could not save the workspace: {e}")))?;
    Ok(())
}

/// Delete a workspace and all its data, closing the connections it owned.
#[tauri::command]
pub async fn workspace_delete(state: State<'_, WorkspaceState>, id: String) -> CommandResult<()> {
    let state = state.inner().clone();
    let workspace_id = WorkspaceId(id);

    // Collect the workspace's instruments while it still exists, then release
    // the manager lock before touching the session map (see the module docs on
    // lock ordering).
    let (deleted_ids, remaining_ids) = {
        let mut manager = state.manager.lock().unwrap();
        let deleted_ids = manager
            .get(&workspace_id)
            .map(|workspace| workspace.instrument_ids())
            .unwrap_or_default();
        let snapshot = manager.get(&workspace_id).cloned();
        let was_active = manager.active_id() == Some(&workspace_id);
        if !manager.delete(&workspace_id) {
            return Err(no_workspace());
        }
        if let Some(snapshot) = snapshot {
            state.set_workspace_undo(snapshot, was_active, None);
        }
        let remaining_ids: Vec<InstrumentId> = manager
            .list()
            .iter()
            .flat_map(|workspace| workspace.instrument_ids())
            .collect();
        (deleted_ids, remaining_ids)
    };

    close_orphaned_sessions(
        &mut state.sessions.lock().unwrap(),
        &deleted_ids,
        &remaining_ids,
    );
    Ok(())
}

/// Return the active workspace, creating a default one if none exists.
#[tauri::command]
pub async fn workspace_get(state: State<'_, WorkspaceState>) -> CommandResult<WorkspaceView> {
    let state = state.inner().clone();
    state.ensure_workspace();
    let manager = state.manager.lock().unwrap();
    let workspace = manager.active().ok_or_else(no_workspace)?;
    Ok(WorkspaceView::from_workspace(workspace))
}

// ---------------------------------------------------------------------------
// Instrument management
// ---------------------------------------------------------------------------

/// Arguments for [`workspace_add_instrument`].
#[derive(Debug, Deserialize)]
pub struct AddInstrumentRequest {
    pub address: String,
    pub transport: Transport,
    pub port: Option<u16>,
    pub timeout_secs: u64,
}

/// Persist the active workspace after a structural change.
///
/// Mutations used to live only in memory until the user pressed Save in the
/// Workspace panel; an add or remove that is not written back comes back after
/// a restart. Connection state is deliberately not persisted by this helper.
fn save_active_workspace(state: &WorkspaceState) -> CommandResult<()> {
    let manager = state.manager.lock().unwrap();
    manager
        .save_active()
        .map_err(|e| CommandError::new("io", format!("could not save the workspace: {e}")))
}

/// Add a discovered or manual instrument to the active workspace.
#[tauri::command]
pub async fn workspace_add_instrument(
    state: State<'_, WorkspaceState>,
    request: AddInstrumentRequest,
) -> CommandResult<InstrumentView> {
    let state = state.inner().clone();
    let mut device = Device::from_address(&request.address, request.transport)?;
    match request.transport {
        Transport::Vxi11 => device.vxi11_port = request.port,
        Transport::Raw => device.raw_port = request.port,
        Transport::HiSlip | Transport::Usb => {}
    }

    state.ensure_workspace();
    let view = {
        let mut manager = state.manager.lock().unwrap();
        let workspace = manager.active_mut().ok_or_else(no_workspace)?;
        let id = workspace
            .add_instrument_configured(
                device,
                request.transport,
                request.port,
                request.timeout_secs,
            )
            .map_err(|error| CommandError::new("invalid", error.to_string()))?;
        let instrument = workspace
            .instrument(&id)
            .ok_or_else(|| no_instrument(&id))?;
        InstrumentView::from(instrument)
    };
    save_active_workspace(&state)?;
    Ok(view)
}

/// Remove an instrument from the active workspace.
#[tauri::command]
pub async fn workspace_remove_instrument(
    state: State<'_, WorkspaceState>,
    instrument_id: String,
) -> CommandResult<()> {
    let state = state.inner().clone();
    let id = InstrumentId(instrument_id);
    // Close any live connection first.
    if let Some(connection) = state.sessions.lock().unwrap().remove(&id) {
        connection.lock().unwrap().close();
    }
    {
        let mut manager = state.manager.lock().unwrap();
        let workspace_id = manager.active_id().cloned().ok_or_else(no_workspace)?;
        let snapshot = manager.get(&workspace_id).cloned();
        let was_active = manager.active_id() == Some(&workspace_id);
        let workspace = manager.active_mut().ok_or_else(no_workspace)?;
        if !workspace.remove_instrument(&id) {
            return Err(no_instrument(&id));
        }
        let expected = manager
            .get(&workspace_id)
            .map(WorkspaceState::workspace_fingerprint);
        if let Some(snapshot) = snapshot {
            state.set_workspace_undo(snapshot, was_active, expected);
        }
    }
    save_active_workspace(&state)?;
    Ok(())
}

/// A post-add edit to an instrument's configuration.
#[derive(Debug, Deserialize)]
pub struct UpdateInstrumentRequest {
    pub instrument_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub transport: Option<Transport>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub clear_port: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Edit an instrument that is already in the active workspace.
///
/// A present label is always applied: an empty string clears it.
#[tauri::command]
pub async fn workspace_update_instrument(
    state: State<'_, WorkspaceState>,
    request: UpdateInstrumentRequest,
) -> CommandResult<InstrumentView> {
    let state = state.inner().clone();
    let id = InstrumentId(request.instrument_id);
    let update = InstrumentUpdate {
        label: request.label.map(|label| {
            if label.trim().is_empty() {
                None
            } else {
                Some(label)
            }
        }),
        transport: request.transport,
        port: request.port,
        clear_port: request.clear_port,
        timeout_secs: request.timeout_secs,
    };
    let connection_changed = update.transport.is_some()
        || update.port.is_some()
        || update.clear_port
        || update.timeout_secs.is_some();
    let new_id = {
        let mut manager = state.manager.lock().unwrap();
        let workspace = manager.active_mut().ok_or_else(no_workspace)?;
        workspace.update_instrument(&id, &update).ok_or_else(|| {
            if workspace.instrument(&id).is_some() {
                CommandError::new(
                    "invalid",
                    format!(
                        "cannot apply that configuration to {id}: the transport does not match the device, or the new id collides"
                    ),
                )
            } else {
                no_instrument(&id)
            }
        })?
    };
    // A live connection was opened with the old transport/port/timeout, so it
    // no longer matches the configuration. Close it and show the instrument as
    // disconnected rather than keeping a stale session under the new id.
    if connection_changed {
        {
            let mut sessions = state.sessions.lock().unwrap();
            for key in [&id, &new_id] {
                if let Some(connection) = sessions.remove(key) {
                    connection.lock().unwrap().close();
                }
            }
        }
        let mut manager = state.manager.lock().unwrap();
        if let Some(workspace) = manager.active_mut() {
            if let Some(instrument) = workspace.instrument_mut(&new_id) {
                instrument.mark_disconnected();
                instrument.last_error = None;
            }
        }
    }
    // Build the view after the connection handling so its state is current.
    let view = {
        let manager = state.manager.lock().unwrap();
        let workspace = manager.active().ok_or_else(no_workspace)?;
        let instrument = workspace
            .instrument(&new_id)
            .ok_or_else(|| no_instrument(&new_id))?;
        InstrumentView::from(instrument)
    };
    save_active_workspace(&state)?;
    Ok(view)
}

/// Undo the last destructive action: instrument removal, workspace deletion or
/// clearing the discovery cache.
#[tauri::command]
pub async fn workspace_undo(state: State<'_, WorkspaceState>) -> CommandResult<bool> {
    let state = state.inner().clone();
    let Some(entry) = state.undo.lock().unwrap().take() else {
        return Ok(false);
    };
    match entry {
        UndoEntry::Workspace {
            workspace,
            active,
            expected_fingerprint,
        } => {
            let id = workspace.id.clone();
            // A restored instrument has no live session; never show it as
            // connected. Read the session ids before taking the manager lock
            // to keep the lock order (manager, then sessions) intact.
            let live: Vec<InstrumentId> = state.sessions.lock().unwrap().keys().cloned().collect();
            let mut manager = state.manager.lock().unwrap();
            // The workspace moved on since the action: keep the newer state.
            let current = manager.get(&id).map(WorkspaceState::workspace_fingerprint);
            if current != expected_fingerprint {
                return Ok(false);
            }
            manager.restore(workspace, active);
            if let Some(restored) = manager.get_mut(&id) {
                for instrument in &mut restored.instruments {
                    if !live.contains(&instrument.id) {
                        instrument.state = InstrumentState::Disconnected;
                        instrument.last_error = None;
                    }
                }
            }
            manager.save(&id).map_err(|e| {
                CommandError::new("io", format!("could not save the workspace: {e}"))
            })?;
        }
        UndoEntry::Discovery { entries } => {
            let cache = state.discovery.cache();
            let mut guard = cache.lock().unwrap();
            for entry in entries {
                guard.insert(entry);
            }
        }
    }
    Ok(true)
}

/// List all instruments in the active workspace with their connection status.
#[tauri::command]
pub async fn instrument_list(
    state: State<'_, WorkspaceState>,
) -> CommandResult<Vec<InstrumentView>> {
    let state = state.inner().clone();
    state.ensure_workspace();
    let manager = state.manager.lock().unwrap();
    let workspace = manager.active().ok_or_else(no_workspace)?;
    Ok(workspace
        .instruments
        .iter()
        .map(InstrumentView::from)
        .collect())
}

/// Open a connection to an instrument in the active workspace.
#[tauri::command]
pub async fn instrument_connect(
    app: AppHandle,
    state: State<'_, WorkspaceState>,
    instrument_id: String,
) -> CommandResult<InstrumentView> {
    let state = state.inner().clone();
    let id = InstrumentId(instrument_id);

    // 1. Read the target and workspace id, then release the manager lock.
    let (target, workspace_id) = {
        let manager = state.manager.lock().unwrap();
        let workspace = manager.active().ok_or_else(no_workspace)?;
        let instrument = workspace
            .instrument(&id)
            .ok_or_else(|| no_instrument(&id))?;
        (target_for(instrument), workspace.id.to_string())
    };

    // 2. Do the network work under the session lock only.
    let id_for_task = id.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut connection = Connection::new(id_for_task, target);
        connection.open()?;
        let idn = connection.identify()?;
        Ok::<_, Error>((connection, idn))
    })
    .await
    .map_err(join_error)?;

    match result {
        Ok((connection, idn)) => {
            state
                .sessions
                .lock()
                .unwrap()
                .insert(id.clone(), Arc::new(Mutex::new(connection)));
            let now = now_millis();
            let mut manager = state.manager.lock().unwrap();
            if let Some(workspace) = manager.active_mut() {
                if let Some(instrument) = workspace.instrument_mut(&id) {
                    instrument.mark_connected(idn.clone(), now);
                    instrument.capabilities = driver_for_idn(&idn)
                        .commands
                        .iter()
                        .map(|c| c.name.clone())
                        .collect();
                }
                workspace.timeline.record(TimelineEvent::new(
                    now,
                    Some(id.clone()),
                    TimelineEventKind::Command,
                    format!("connected: {idn}"),
                ));
            }
            let _ = app.emit(
                EVENT_WORKSPACE_INSTRUMENT_CONNECTED,
                InstrumentEvent {
                    workspace_id,
                    instrument_id: id.to_string(),
                    state: InstrumentState::Connected,
                    idn: Some(idn),
                    message: None,
                    timestamp_ms: now,
                },
            );
            let manager = state.manager.lock().unwrap();
            let workspace = manager.active().ok_or_else(no_workspace)?;
            let instrument = workspace
                .instrument(&id)
                .ok_or_else(|| no_instrument(&id))?;
            Ok(InstrumentView::from(instrument))
        }
        Err(err) => {
            let now = now_millis();
            let message = err.to_string();
            let mut manager = state.manager.lock().unwrap();
            if let Some(workspace) = manager.active_mut() {
                if let Some(instrument) = workspace.instrument_mut(&id) {
                    instrument.mark_error(message.clone(), now);
                }
                workspace.timeline.record(TimelineEvent::new(
                    now,
                    Some(id.clone()),
                    TimelineEventKind::Error,
                    message.clone(),
                ));
            }
            let _ = app.emit(
                EVENT_WORKSPACE_INSTRUMENT_ERROR,
                InstrumentEvent {
                    workspace_id,
                    instrument_id: id.to_string(),
                    state: InstrumentState::Error,
                    idn: None,
                    message: Some(message.clone()),
                    timestamp_ms: now,
                },
            );
            Err(CommandError::from(err))
        }
    }
}

/// Close the connection to an instrument, keeping it in the workspace.
#[tauri::command]
pub async fn instrument_disconnect(
    app: AppHandle,
    state: State<'_, WorkspaceState>,
    instrument_id: String,
) -> CommandResult<()> {
    let state = state.inner().clone();
    let id = InstrumentId(instrument_id);
    if let Some(connection) = state.sessions.lock().unwrap().remove(&id) {
        connection.lock().unwrap().close();
    }
    let now = now_millis();
    let workspace_id = {
        let mut manager = state.manager.lock().unwrap();
        let workspace = manager.active_mut().ok_or_else(no_workspace)?;
        if let Some(instrument) = workspace.instrument_mut(&id) {
            instrument.mark_disconnected();
        }
        workspace.timeline.record(TimelineEvent::new(
            now,
            Some(id.clone()),
            TimelineEventKind::Command,
            "disconnected",
        ));
        workspace.id.to_string()
    };
    let _ = app.emit(
        EVENT_WORKSPACE_INSTRUMENT_DISCONNECTED,
        InstrumentEvent {
            workspace_id,
            instrument_id: id.to_string(),
            state: InstrumentState::Disconnected,
            idn: None,
            message: None,
            timestamp_ms: now,
        },
    );
    Ok(())
}

/// Send a SCPI query to a specific instrument.
#[tauri::command]
pub async fn instrument_query(
    state: State<'_, WorkspaceState>,
    instrument_id: String,
    command: String,
) -> CommandResult<String> {
    let state = state.inner().clone();
    let id = InstrumentId(instrument_id);
    let state_for_task = state.clone();
    let id_for_task = id.clone();
    let command_for_task = command.clone();
    let response = tauri::async_runtime::spawn_blocking(move || {
        let connection = state_for_task.session(&id_for_task).ok_or_else(no_session)?;
        let mut connection = connection.lock().unwrap();
        let response = connection.query(&command_for_task)?;
        connection.record_success();
        Ok::<_, CommandError>(response)
    })
    .await
    .map_err(join_error)??;

    state.record_timeline(
        Some(id),
        TimelineEventKind::Query,
        format!("{command} -> {response}"),
    );
    Ok(response)
}

/// Send a SCPI command (no response expected) to a specific instrument.
#[tauri::command]
pub async fn instrument_write(
    state: State<'_, WorkspaceState>,
    instrument_id: String,
    command: String,
) -> CommandResult<()> {
    let state = state.inner().clone();
    let id = InstrumentId(instrument_id);
    let command_for_timeline = command.clone();
    let state_for_task = state.clone();
    let id_for_task = id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let connection = state_for_task.session(&id_for_task).ok_or_else(no_session)?;
        let mut connection = connection.lock().unwrap();
        connection.send(&command)?;
        connection.record_success();
        Ok::<_, CommandError>(())
    })
    .await
    .map_err(join_error)??;

    state.record_timeline(Some(id), TimelineEventKind::Command, command_for_timeline);
    Ok(())
}

/// Return the driver description for an instrument.
///
/// The driver is derived from the instrument's `*IDN?`; for a known family
/// (currently the Rigol DS1000Z) it carries the full operation surface, so the
/// UI can render every control the instrument supports.
#[tauri::command]
pub async fn instrument_driver(
    state: State<'_, WorkspaceState>,
    instrument_id: String,
) -> CommandResult<InstrumentDriver> {
    let state = state.inner().clone();
    let id = InstrumentId(instrument_id);
    let manager = state.manager.lock().unwrap();
    let workspace = manager.active().ok_or_else(no_workspace)?;
    let instrument = workspace
        .instrument(&id)
        .ok_or_else(|| no_instrument(&id))?;
    let idn = instrument.idn.clone().unwrap_or_default();
    Ok(driver_for_idn(&idn))
}

/// Run a named driver command against an instrument.
///
/// `args` is appended to the command's SCPI mnemonic, so a setter such as
/// `channel1_scale` becomes `:CHAN1:SCAL <args>`. Queries ignore `args` and
/// return the response; writes return `None`.
#[tauri::command]
pub async fn instrument_run_command(
    state: State<'_, WorkspaceState>,
    instrument_id: String,
    name: String,
    args: Option<String>,
) -> CommandResult<Option<String>> {
    let inner = state.inner().clone();
    let id = InstrumentId(instrument_id);

    // Resolve the SCPI command from the instrument's driver.
    let (scpi, is_query) = {
        let manager = inner.manager.lock().unwrap();
        let workspace = manager.active().ok_or_else(no_workspace)?;
        let instrument = workspace
            .instrument(&id)
            .ok_or_else(|| no_instrument(&id))?;
        let idn = instrument.idn.clone().unwrap_or_default();
        let driver = driver_for_idn(&idn);
        let command = driver
            .command(&name)
            .ok_or_else(|| CommandError::new("no-command", format!("No command '{name}'.")))?;
        (command.scpi.clone(), command.query)
    };

    let full = match args {
        Some(args) if !args.trim().is_empty() => format!("{scpi} {}", args.trim()),
        _ => scpi,
    };

    if is_query {
        let response = instrument_query(state, id.to_string(), full).await?;
        Ok(Some(response))
    } else {
        instrument_write(state, id.to_string(), full).await?;
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Batch and routing
// ---------------------------------------------------------------------------

/// Arguments for the batch commands: a map from instrument id to command.
#[derive(Debug, Deserialize)]
pub struct BatchRequest {
    pub commands: HashMap<String, String>,
}

/// The outcome of one instrument operation inside a batch command.
///
/// The tagged representation lets callers tell a device response from an error
/// without inspecting the string: a successful query carries `value`, a failure
/// carries a machine-readable `kind` and a displayable `message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum BatchResult {
    /// The operation succeeded. Writes have `value: None`.
    Ok { value: Option<String> },
    /// The operation failed.
    Error { kind: String, message: String },
}

impl BatchResult {
    /// A successful outcome, carrying a query response when there is one.
    fn ok(value: Option<String>) -> Self {
        BatchResult::Ok { value }
    }

    /// A failed outcome.
    fn error(err: CommandError) -> Self {
        BatchResult::Error {
            kind: err.kind,
            message: err.message,
        }
    }
}

/// Send commands to multiple instruments, one background task per instrument.
#[tauri::command]
pub async fn instrument_batch_write(
    state: State<'_, WorkspaceState>,
    request: BatchRequest,
) -> CommandResult<HashMap<String, BatchResult>> {
    let state = state.inner().clone();
    // Dispatch every task before awaiting any, so one slow instrument cannot
    // hold up the others from starting.
    let mut tasks = Vec::with_capacity(request.commands.len());
    for (instrument_id, command) in request.commands {
        let id = InstrumentId(instrument_id.clone());
        let state_clone = state.clone();
        let command_clone = command.clone();
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let connection = state_clone.session(&id).ok_or_else(no_session)?;
            let mut connection = connection.lock().unwrap();
            connection.send(&command_clone)?;
            connection.record_success();
            Ok::<_, CommandError>(())
        });
        tasks.push((instrument_id, command, handle));
    }

    let mut results = HashMap::with_capacity(tasks.len());
    for (instrument_id, command, handle) in tasks {
        let outcome = match handle.await {
            Ok(Ok(())) => {
                state.record_timeline(
                    Some(InstrumentId(instrument_id.clone())),
                    TimelineEventKind::Command,
                    command,
                );
                BatchResult::ok(None)
            }
            Ok(Err(err)) => BatchResult::error(err),
            Err(err) => BatchResult::error(join_error(err)),
        };
        results.insert(instrument_id, outcome);
    }
    Ok(results)
}

/// Query multiple instruments, one background task per instrument.
#[tauri::command]
pub async fn instrument_batch_query(
    state: State<'_, WorkspaceState>,
    request: BatchRequest,
) -> CommandResult<HashMap<String, BatchResult>> {
    let state = state.inner().clone();
    let mut tasks = Vec::with_capacity(request.commands.len());
    for (instrument_id, command) in request.commands {
        let id = InstrumentId(instrument_id.clone());
        let state_clone = state.clone();
        let command_clone = command.clone();
        let handle = tauri::async_runtime::spawn_blocking(move || {
            let connection = state_clone.session(&id).ok_or_else(no_session)?;
            let mut connection = connection.lock().unwrap();
            let response = connection.query(&command_clone)?;
            connection.record_success();
            Ok::<_, CommandError>(response)
        });
        tasks.push((instrument_id, command, handle));
    }

    let mut results = HashMap::with_capacity(tasks.len());
    for (instrument_id, command, handle) in tasks {
        let outcome = match handle.await {
            Ok(Ok(response)) => {
                state.record_timeline(
                    Some(InstrumentId(instrument_id.clone())),
                    TimelineEventKind::Query,
                    format!("{command} -> {response}"),
                );
                BatchResult::ok(Some(response))
            }
            Ok(Err(err)) => BatchResult::error(err),
            Err(err) => BatchResult::error(join_error(err)),
        };
        results.insert(instrument_id, outcome);
    }
    Ok(results)
}

/// Evaluate a conditional routing rule and execute its action if the condition
/// is met.
#[tauri::command]
pub async fn rule_evaluate(
    app: AppHandle,
    state: State<'_, WorkspaceState>,
    rule_id: String,
) -> CommandResult<Option<String>> {
    let state = state.inner().clone();

    // Read the rule and workspace id.
    let (rule, workspace_id) = {
        let manager = state.manager.lock().unwrap();
        let workspace = manager.active().ok_or_else(no_workspace)?;
        let rule = workspace
            .rules
            .iter()
            .find(|r| r.id == rule_id)
            .cloned()
            .ok_or_else(|| CommandError::new("no-rule", format!("No rule '{rule_id}'.")))?;
        (rule, workspace.id.to_string())
    };

    // Query the source instrument.
    let source_id = rule.source.clone();
    let query = rule.query.clone();
    let state_for_query = state.clone();
    let reading = tauri::async_runtime::spawn_blocking(move || {
        let connection = state_for_query.session(&source_id).ok_or_else(no_session)?;
        let mut connection = connection.lock().unwrap();
        let response = connection.query(&query)?;
        let value = response
            .trim()
            .parse::<f64>()
            .map_err(|_| CommandError::new("malformed", format!("not a number: {response}")))?;
        Ok::<_, CommandError>(value)
    })
    .await
    .map_err(join_error)??;

    let decision = rule.evaluate(reading);
    let now = now_millis();

    // Send the action, if any.
    if let Some(command) = &decision.command {
        let target_id = decision.target.clone();
        let command_clone = command.clone();
        let state_clone = state.clone();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            if let Some(connection) = state_clone.session(&target_id) {
                let mut connection = connection.lock().unwrap();
                let _ = connection.send(&command_clone);
            }
        })
        .await;
    }

    state.record_timeline(
        Some(rule.source.clone()),
        TimelineEventKind::Rule,
        format!(
            "{}: {} {} -> {}",
            rule.name,
            rule.condition_text(),
            reading,
            decision.command.as_deref().unwrap_or("(no action)")
        ),
    );

    let _ = app.emit(
        EVENT_WORKSPACE_RULE_FIRED,
        AutomationEvent {
            workspace_id,
            id: rule.id.clone(),
            source: rule.source.to_string(),
            target: rule.target.to_string(),
            command: decision.command.clone(),
            message: format!("{} = {reading}", rule.condition_text()),
            timestamp_ms: now,
        },
    );

    Ok(decision.command)
}

/// Arm a trigger so it fires when its condition is met.
#[tauri::command]
pub async fn trigger_arm(
    state: State<'_, WorkspaceState>,
    trigger_id: String,
) -> CommandResult<()> {
    let state = state.inner().clone();
    let mut manager = state.manager.lock().unwrap();
    let workspace = manager.active_mut().ok_or_else(no_workspace)?;
    let trigger = workspace
        .triggers
        .iter_mut()
        .find(|t| t.id == trigger_id)
        .ok_or_else(|| CommandError::new("no-trigger", format!("No trigger '{trigger_id}'.")))?;
    trigger.arm();
    Ok(())
}

/// Disarm a trigger.
#[tauri::command]
pub async fn trigger_disarm(
    state: State<'_, WorkspaceState>,
    trigger_id: String,
) -> CommandResult<()> {
    let state = state.inner().clone();
    let mut manager = state.manager.lock().unwrap();
    let workspace = manager.active_mut().ok_or_else(no_workspace)?;
    let trigger = workspace
        .triggers
        .iter_mut()
        .find(|t| t.id == trigger_id)
        .ok_or_else(|| CommandError::new("no-trigger", format!("No trigger '{trigger_id}'.")))?;
    trigger.disarm();
    Ok(())
}

/// Add a trigger edge, validating that the dependency graph stays acyclic.
#[tauri::command]
pub async fn trigger_add(
    state: State<'_, WorkspaceState>,
    source: String,
    target: String,
    condition: String,
    action: String,
) -> CommandResult<Trigger> {
    let state = state.inner().clone();
    let trigger = {
        let mut manager = state.manager.lock().unwrap();
        let workspace = manager.active_mut().ok_or_else(no_workspace)?;
        let id = format!("trg-{}", now_millis());
        let trigger = Trigger::new(
            id,
            InstrumentId(source),
            InstrumentId(target),
            condition,
            action,
        );
        workspace
            .add_trigger(trigger.clone())
            .map_err(|e| CommandError::new("trigger", e.to_string()))?;
        trigger
    };
    save_active_workspace(&state)?;
    Ok(trigger)
}

// ---------------------------------------------------------------------------
// Presets and timeline
// ---------------------------------------------------------------------------

/// Apply a preset to all instruments in the active workspace.
#[tauri::command]
pub async fn preset_apply(
    app: AppHandle,
    state: State<'_, WorkspaceState>,
    preset_id: String,
) -> CommandResult<HashMap<String, Option<String>>> {
    let state = state.inner().clone();

    let (plan, workspace_id) = {
        let manager = state.manager.lock().unwrap();
        let workspace = manager.active().ok_or_else(no_workspace)?;
        let preset = workspace
            .presets
            .iter()
            .find(|p| p.id == preset_id)
            .ok_or_else(|| CommandError::new("no-preset", format!("No preset '{preset_id}'.")))?;
        let plan = preset.plan(&workspace.instrument_ids());
        (plan, workspace.id.to_string())
    };

    let mut results: HashMap<String, Option<String>> = HashMap::new();
    for step in &plan.steps {
        let id = step.instrument.clone();
        let command = step.command.clone();
        let state_clone = state.clone();
        let outcome = tauri::async_runtime::spawn_blocking(move || {
            let connection = state_clone.session(&id).ok_or_else(no_session)?;
            let mut connection = connection.lock().unwrap();
            connection.send(&command)?;
            connection.record_success();
            Ok::<_, CommandError>(())
        })
        .await
        .map_err(join_error)?;
        match outcome {
            Ok(()) => {
                results.insert(step.instrument.to_string(), None);
            }
            Err(err) => {
                results.insert(step.instrument.to_string(), Some(err.message));
            }
        }
    }

    state.record_timeline(
        None,
        TimelineEventKind::Preset,
        format!(
            "applied preset '{}' ({} steps)",
            plan.preset_name,
            plan.len()
        ),
    );

    let _ = app.emit(
        EVENT_WORKSPACE_PRESET_APPLIED,
        AutomationEvent {
            workspace_id,
            id: plan.preset_id.clone(),
            source: String::new(),
            target: String::new(),
            command: None,
            message: format!("applied '{}'", plan.preset_name),
            timestamp_ms: now_millis(),
        },
    );

    Ok(results)
}

/// Retrieve timeline events for a time range.
#[tauri::command]
pub async fn timeline_get(
    state: State<'_, WorkspaceState>,
    start_ms: u64,
    end_ms: u64,
) -> CommandResult<Vec<TimelineEvent>> {
    let state = state.inner().clone();
    let manager = state.manager.lock().unwrap();
    let workspace = manager.active().ok_or_else(no_workspace)?;
    Ok(workspace
        .timeline
        .range(start_ms, end_ms)
        .into_iter()
        .cloned()
        .collect())
}

/// Jump to a point in the timeline and return the most recent event there.
#[tauri::command]
pub async fn timeline_scrub(
    state: State<'_, WorkspaceState>,
    timestamp_ms: u64,
) -> CommandResult<Option<TimelineEvent>> {
    let state = state.inner().clone();
    let manager = state.manager.lock().unwrap();
    let workspace = manager.active().ok_or_else(no_workspace)?;
    Ok(workspace.timeline.at(timestamp_ms).cloned())
}

// ---------------------------------------------------------------------------
// Legacy single-instrument commands (kept for compatibility)
// ---------------------------------------------------------------------------

/// Arguments for [`connect`].
#[derive(Debug, Deserialize)]
pub struct ConnectRequest {
    pub address: String,
    pub transport: Transport,
    pub port: Option<u16>,
    pub timeout_secs: u64,
}

/// Add an instrument to the active workspace and connect it.
///
/// This is the single-instrument entry point retained for compatibility; the
/// workspace-scoped [`workspace_add_instrument`] + [`instrument_connect`] pair
/// is the multi-instrument evolution.
#[tauri::command]
pub async fn connect(
    app: AppHandle,
    state: State<'_, WorkspaceState>,
    request: ConnectRequest,
) -> CommandResult<String> {
    let view = workspace_add_instrument(
        state.clone(),
        AddInstrumentRequest {
            address: request.address,
            transport: request.transport,
            port: request.port,
            timeout_secs: request.timeout_secs,
        },
    )
    .await?;
    let connected = instrument_connect(app, state, view.id).await?;
    Ok(connected.idn.unwrap_or_default())
}

/// Close every connection in the active workspace.
#[tauri::command]
pub async fn disconnect(state: State<'_, WorkspaceState>) -> CommandResult<()> {
    let state = state.inner().clone();
    let ids: Vec<InstrumentId> = {
        let manager = state.manager.lock().unwrap();
        manager
            .active()
            .map(|workspace| workspace.instrument_ids())
            .unwrap_or_default()
    };
    let mut sessions = state.sessions.lock().unwrap();
    for id in ids {
        if let Some(connection) = sessions.remove(&id) {
            connection.lock().unwrap().close();
        }
    }
    Ok(())
}

/// Send a SCPI query to the first connected instrument.
#[tauri::command]
pub async fn scpi_query(
    state: State<'_, WorkspaceState>,
    command: String,
) -> CommandResult<String> {
    let id = first_connected(&state)?;
    instrument_query(state, id.to_string(), command).await
}

/// Send a SCPI command to the first connected instrument.
#[tauri::command]
pub async fn scpi_write(state: State<'_, WorkspaceState>, command: String) -> CommandResult<()> {
    let id = first_connected(&state)?;
    instrument_write(state, id.to_string(), command).await
}

/// The id of the first connected instrument in the active workspace.
fn first_connected(state: &WorkspaceState) -> CommandResult<InstrumentId> {
    let manager = state.manager.lock().unwrap();
    let workspace = manager.active().ok_or_else(no_workspace)?;
    workspace
        .instruments
        .iter()
        .find(|instrument| instrument.state.is_connected())
        .map(|instrument| instrument.id.clone())
        .ok_or_else(no_session)
}

/// Arguments for [`capture_screenshot`].
#[derive(Debug, Deserialize)]
pub struct ScreenshotRequest {
    /// Overrides the profile's capture query.
    pub command: Option<String>,
    /// The instrument to capture, or the first connected one.
    #[serde(default)]
    pub instrument_id: Option<String>,
}

/// A screenshot ready for the frontend: the image is base64-encoded.
#[derive(Debug, Clone, Serialize)]
pub struct ScreenshotResponse {
    /// Base64-encoded image bytes.
    pub data: String,
    pub format: ImageFormat,
    pub idn: String,
    pub profile: String,
}

impl From<Screenshot> for ScreenshotResponse {
    fn from(shot: Screenshot) -> Self {
        ScreenshotResponse {
            data: shot.to_base64(),
            format: shot.format,
            idn: shot.idn,
            profile: shot.profile,
        }
    }
}

/// Capture an instrument's screen.
#[tauri::command]
pub async fn capture_screenshot(
    state: State<'_, WorkspaceState>,
    request: ScreenshotRequest,
) -> CommandResult<ScreenshotResponse> {
    let state = state.inner().clone();
    let id = match request.instrument_id {
        Some(id) => InstrumentId(id),
        None => first_connected(&state)?,
    };

    let command = request.command;
    tauri::async_runtime::spawn_blocking(move || {
        let connection = state.session(&id).ok_or_else(no_session)?;
        let mut connection = connection.lock().unwrap();
        let idn = connection.identify()?;
        let shot = screenshot::capture(
            connection.session_mut()?.transport_mut(),
            &idn,
            command.as_deref(),
        )?;
        Ok(ScreenshotResponse::from(shot))
    })
    .await
    .map_err(join_error)?
}

/// Arguments for [`run_benchmark`].
#[derive(Debug, Deserialize)]
pub struct BenchmarkRequest {
    pub command: String,
    pub iterations: usize,
    /// The instrument to benchmark, or the first connected one.
    #[serde(default)]
    pub instrument_id: Option<String>,
}

/// One benchmark progress sample, emitted as `benchmark:sample`.
#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkSample {
    pub iteration: usize,
    pub sample_ms: f64,
}

/// Run a benchmark, emitting `benchmark:sample` events as it goes.
#[tauri::command]
pub async fn run_benchmark(
    app: AppHandle,
    state: State<'_, WorkspaceState>,
    request: BenchmarkRequest,
) -> CommandResult<BenchmarkReport> {
    let state = state.inner().clone();
    let id = match request.instrument_id {
        Some(id) => InstrumentId(id),
        None => first_connected(&state)?,
    };
    let cancel = Arc::new(AtomicBool::new(false));
    *state.benchmark_cancel.lock().unwrap() = Some(cancel.clone());
    let state_for_clear = state.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let connection = state.session(&id).ok_or_else(no_session)?;
        let mut connection = connection.lock().unwrap();
        let options = BenchmarkOptions {
            command: request.command,
            iterations: request.iterations,
            cancel: Some(cancel),
            ..Default::default()
        };
        let report = benchmark::run(
            connection.session_mut()?.transport_mut(),
            &options,
            |iteration, sample_ms| {
                let _ = app.emit(
                    EVENT_BENCHMARK_SAMPLE,
                    BenchmarkSample {
                        iteration,
                        sample_ms,
                    },
                );
            },
        )?;
        Ok(report)
    })
    .await
    .map_err(join_error)?;
    *state_for_clear.benchmark_cancel.lock().unwrap() = None;
    result
}

/// Ask the running benchmark to stop between round trips.
#[tauri::command]
pub async fn cancel_benchmark(state: State<'_, WorkspaceState>) -> CommandResult<()> {
    if let Some(flag) = state.benchmark_cancel.lock().unwrap().clone() {
        flag.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Arguments for [`run_script`].
#[derive(Debug, Deserialize)]
pub struct ScriptRequest {
    /// The Python source to execute.
    pub source: String,
    /// Path the source came from, used for tracebacks and relative imports.
    pub path: Option<String>,
}

/// Execute a Python measurement script, emitting `script:event` events.
#[tauri::command]
pub async fn run_script(
    app: AppHandle,
    state: State<'_, WorkspaceState>,
    request: ScriptRequest,
) -> CommandResult<()> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = state.engine.lock().unwrap();
        if guard.is_none() {
            *guard = Some(ScriptEngine::new()?);
        }
        let engine = guard.as_mut().expect("engine initialised above");
        *state.script_cancel.lock().unwrap() = Some(engine.cancel_handle());

        let options = ScriptOptions {
            working_dir: request
                .path
                .as_deref()
                .and_then(|path| Path::new(path).parent().map(Path::to_path_buf)),
            ..Default::default()
        };

        let result = engine.run_source(&request.source, &options, move |event| {
            let _ = app.emit(EVENT_SCRIPT_EVENT, event);
        });

        *state.script_cancel.lock().unwrap() = None;
        result?;
        Ok(())
    })
    .await
    .map_err(join_error)?
}

/// Ask a running script to stop.
#[tauri::command]
pub async fn cancel_script(state: State<'_, WorkspaceState>) -> CommandResult<()> {
    if let Some(flag) = state.script_cancel.lock().unwrap().clone() {
        flag.store(true, Ordering::Relaxed);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Snippets (the saved script library)
// ---------------------------------------------------------------------------

/// The saved snippets, newest edits included.
#[tauri::command]
pub fn snippet_list() -> CommandResult<Vec<Snippet>> {
    Ok(SnippetLibrary::open_default()?.list().to_vec())
}

/// Save `code` under `name`: update the existing snippet or add a new one.
/// Returns the snippet id.
#[tauri::command]
pub fn snippet_save(
    name: String,
    code: String,
    description: Option<String>,
) -> CommandResult<String> {
    let mut library = SnippetLibrary::open_default()?;
    let id = match library.get(&name) {
        Some(existing) => {
            let id = existing.id.clone();
            library.update_code(&id, code)?;
            id
        }
        None => library.add(name, code)?,
    };
    if let Some(description) = description {
        library.set_description(&id, Some(description))?;
    }
    Ok(id)
}

/// Delete a snippet by name or id. Returns whether it existed.
#[tauri::command]
pub fn snippet_remove(name: String) -> CommandResult<bool> {
    Ok(SnippetLibrary::open_default()?.remove(&name)?)
}

// ---------------------------------------------------------------------------
// Capture (Omawave)
// ---------------------------------------------------------------------------

/// Arguments for [`capture_render_file`].
#[derive(Debug, Deserialize)]
pub struct CaptureFileRequest {
    /// Raw interleaved sample bytes, one byte per time step.
    pub path: String,
    /// Channels carried in each byte.
    pub channels: u8,
    /// Sample rate in hertz.
    pub sample_rate_hz: u32,
    /// Columns to render.
    pub width: usize,
    /// Optional cap on kept samples (defaults to the model's bound).
    #[serde(default)]
    pub max_samples: Option<usize>,
    /// First sample of the view window (defaults to the whole capture).
    #[serde(default)]
    pub start: Option<usize>,
    /// One past the last sample of the view window.
    #[serde(default)]
    pub end: Option<usize>,
    /// Trigger sample to mark in the view, when known.
    #[serde(default)]
    pub trigger: Option<usize>,
}

/// Progress while streaming a capture file.
#[derive(Debug, Clone, Serialize)]
pub struct CaptureProgress {
    /// Samples captured so far.
    pub samples: usize,
    /// The file's total sample count, when known.
    pub total: Option<u64>,
}

/// Stream a raw sample file through the capture session and render it.
///
/// Reads the file block by block (never the whole file at once), emitting
/// `capture:progress` for each block, and returns the downsampled Omawave
/// render of the bounded result.
#[tauri::command]
pub async fn capture_render_file(
    app: AppHandle,
    request: CaptureFileRequest,
) -> CommandResult<DigitalRender> {
    tauri::async_runtime::spawn_blocking(move || {
        let source =
            FileCaptureSource::open(&request.path, request.channels, request.sample_rate_hz)?;
        let max_samples = request.max_samples.unwrap_or(MAX_DIGITAL_SAMPLES);
        let mut session = CaptureSession::start(Box::new(source), max_samples)?;

        // Only a full-capture request streams blocks: a windowed re-render
        // (zoom/pan) would emit columns for the wrong window.
        let streaming = request.start.is_none() && request.end.is_none();
        let total = session
            .metadata()
            .samples
            .map(|total| total.min(max_samples as u64) as usize)
            .unwrap_or(max_samples);
        let mut builder = streaming.then(|| {
            DigitalRenderBuilder::new(
                request.sample_rate_hz,
                request.channels,
                request.width,
                total,
            )
        });

        while !session.is_done() {
            let Some(block) = session.pump_block(64 * 1024)? else {
                break;
            };
            if let Some(builder) = builder.as_mut() {
                builder.push(&block.samples);
                if let Some(rendered) = builder.take_block() {
                    let _ = app.emit(EVENT_CAPTURE_BLOCK, rendered);
                }
            }
            let _ = app.emit(
                EVENT_CAPTURE_PROGRESS,
                CaptureProgress {
                    samples: session.waveform().len(),
                    total: session.metadata().samples,
                },
            );
        }
        let waveform = session.finish()?;
        let samples = waveform.len();
        Ok(waveform.render_window(
            request.start.unwrap_or(0),
            request.end.unwrap_or(samples),
            request.width,
            request.trigger,
        ))
    })
    .await
    .map_err(join_error)?
}

/// Arguments for [`waveform_render_file`].
#[derive(Debug, Deserialize)]
pub struct AnalogFileRequest {
    /// A waveform CSV (`time_s,voltage_v`), as `riglol capture --csv` writes.
    pub path: String,
    /// Columns to render.
    pub width: usize,
    /// First sample of the view window (defaults to the whole capture).
    #[serde(default)]
    pub start: Option<usize>,
    /// One past the last sample of the view window.
    #[serde(default)]
    pub end: Option<usize>,
}

/// Read a waveform CSV and render it for Omawave.
///
/// This is the analog counterpart of [`capture_render_file`]: no USB stream,
/// just a file the scope capture already wrote.
#[tauri::command]
pub async fn waveform_render_file(request: AnalogFileRequest) -> CommandResult<AnalogRender> {
    tauri::async_runtime::spawn_blocking(move || {
        let text = std::fs::read_to_string(&request.path).map_err(Error::from)?;
        let waveform = omariglol_core::Waveform::from_csv(&text)?;
        let samples = waveform.len();
        Ok(waveform.render_window(
            request.start.unwrap_or(0),
            request.end.unwrap_or(samples),
            request.width,
        ))
    })
    .await
    .map_err(join_error)?
}

/// Build a target from a connect request. Kept separate so the conversion is
/// testable independently of the IPC layer.
pub fn target_from_request(request: &ConnectRequest) -> omariglol_core::Result<Target> {
    let device = Device::from_address(&request.address, request.transport)?;
    let mut target = Target::from_device(&device, request.transport)
        .with_timeout(Duration::from_secs(request.timeout_secs));
    if let Some(port) = request.port {
        target = target.with_port(port);
    }
    Ok(target)
}

// ---------------------------------------------------------------------------
// Daemon
// ---------------------------------------------------------------------------

/// A daemon started from the desktop app.
#[cfg(unix)]
struct RunningDaemon {
    socket: std::path::PathBuf,
    handle: std::thread::JoinHandle<()>,
}

/// Owns the optional in-app daemon so the UI can start and stop it.
#[cfg(unix)]
#[derive(Default)]
pub struct DaemonSupervisor {
    running: Mutex<Option<RunningDaemon>>,
}

#[cfg(unix)]
impl DaemonSupervisor {
    /// Start the daemon on `socket` (or the default path), returning where it
    /// listens. Idempotent while it is already running.
    pub fn start(
        &self,
        socket: Option<std::path::PathBuf>,
    ) -> CommandResult<std::path::PathBuf> {
        let mut guard = self.running.lock().unwrap();
        if let Some(running) = guard.as_ref() {
            return Ok(running.socket.clone());
        }
        let socket = socket
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(omariglol_core::daemon::default_socket_path);
        let daemon = omariglol_core::Daemon::bind(
            &socket,
            Box::new(omariglol_core::InstrumentOpener),
        )?;
        let handle = std::thread::spawn(move || {
            let _ = daemon.run();
        });
        *guard = Some(RunningDaemon {
            socket: socket.clone(),
            handle,
        });
        Ok(socket)
    }

    /// Ask the daemon to stop and join its thread.
    pub fn stop(&self) -> CommandResult<()> {
        let mut guard = self.running.lock().unwrap();
        let Some(running) = guard.take() else {
            return Ok(());
        };
        if let Ok(mut client) = omariglol_core::DaemonClient::connect(&running.socket) {
            let _ = client.shutdown();
        }
        let _ = running.handle.join();
        Ok(())
    }

    /// The socket of the running daemon, if any.
    pub fn status(&self) -> Option<std::path::PathBuf> {
        self.running
            .lock()
            .unwrap()
            .as_ref()
            .map(|running| running.socket.clone())
    }
}

/// Resolve an optional socket argument to a path.
#[cfg(unix)]
fn daemon_socket(socket: Option<String>) -> std::path::PathBuf {
    socket
        .map(std::path::PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(omariglol_core::daemon::default_socket_path)
}

/// Whether a SCPI line is a query, using the same header rule as the CLI: the
/// `?` belongs to the command header, not the end of the line.
fn command_is_query(command: &str) -> bool {
    command.split(';').any(|part| {
        part.split_whitespace()
            .next()
            .is_some_and(|header| header.contains('?'))
    })
}

/// Compact hex for a non-UTF-8 response.
fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Start the in-app daemon (or return the running one's socket).
#[cfg(unix)]
#[tauri::command]
pub fn daemon_start(
    state: State<'_, DaemonSupervisor>,
    socket: Option<String>,
) -> CommandResult<String> {
    let socket = state.start(socket.map(std::path::PathBuf::from))?;
    Ok(socket.display().to_string())
}

/// Stop the in-app daemon.
#[cfg(unix)]
#[tauri::command]
pub fn daemon_stop(state: State<'_, DaemonSupervisor>) -> CommandResult<()> {
    state.stop()
}

/// The running daemon's socket, or null.
#[cfg(unix)]
#[tauri::command]
pub fn daemon_status(state: State<'_, DaemonSupervisor>) -> CommandResult<Option<String>> {
    Ok(state.status().map(|socket| socket.display().to_string()))
}

/// The sessions a daemon holds open.
#[cfg(unix)]
#[tauri::command]
pub fn daemon_sessions(
    socket: Option<String>,
) -> CommandResult<Vec<omariglol_core::daemon::SessionInfo>> {
    let mut client = omariglol_core::DaemonClient::connect(daemon_socket(socket))?;
    Ok(client.list()?)
}

/// One SCPI exchange through the daemon.
#[cfg(unix)]
#[derive(Debug, Deserialize)]
pub struct DaemonScpiRequest {
    /// Daemon socket; defaults to the standard path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Instrument address (opens or reuses the daemon's session).
    pub address: String,
    /// The SCPI command or query.
    pub command: String,
    /// `auto`, `vxi11`, `raw`, `hislip` or `usb`.
    #[serde(default)]
    pub transport: Option<String>,
    /// Port override when opening the session.
    #[serde(default)]
    pub port: Option<u16>,
    /// Session timeout in seconds.
    #[serde(default = "default_daemon_timeout")]
    pub timeout: f64,
}

/// Default session timeout for a daemon SCPI request.
#[cfg(unix)]
fn default_daemon_timeout() -> f64 {
    3.0
}

/// The result of one daemon SCPI exchange.
#[cfg(unix)]
#[derive(Debug, Serialize)]
pub struct DaemonScpiReply {
    /// Trimmed text response for a query, null for a write.
    pub response: Option<String>,
    /// True when the response was not UTF-8 and `response` is hex.
    pub hex: bool,
}

/// Open (or reuse) a session in the daemon and send one command.
#[cfg(unix)]
#[tauri::command]
pub fn daemon_scpi(request: DaemonScpiRequest) -> CommandResult<DaemonScpiReply> {
    let mut client = omariglol_core::DaemonClient::connect(daemon_socket(request.socket))?;
    client.open(
        &request.address,
        request.transport.as_deref(),
        request.port,
        Duration::from_secs_f64(request.timeout.max(0.0)),
    )?;
    if command_is_query(&request.command) {
        let bytes = client.query_raw(&request.address, &request.command)?;
        Ok(match String::from_utf8(bytes) {
            Ok(text) => DaemonScpiReply {
                response: Some(text.trim().to_string()),
                hex: false,
            },
            Err(error) => DaemonScpiReply {
                response: Some(hex_encode(error.as_bytes())),
                hex: true,
            },
        })
    } else {
        client.write(&request.address, &request.command)?;
        Ok(DaemonScpiReply {
            response: None,
            hex: false,
        })
    }
}

/// Close one session in the daemon.
#[cfg(unix)]
#[tauri::command]
pub fn daemon_close(socket: Option<String>, address: String) -> CommandResult<String> {
    let mut client = omariglol_core::DaemonClient::connect(daemon_socket(socket))?;
    Ok(client.close(&address)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn request(
        address: &str,
        transport: Transport,
        port: Option<u16>,
        timeout_secs: u64,
    ) -> ConnectRequest {
        ConnectRequest {
            address: address.to_string(),
            transport,
            port,
            timeout_secs,
        }
    }

    #[test]
    fn test_target_from_request_literal_ip() {
        let target =
            target_from_request(&request("192.168.1.50", Transport::Raw, Some(5555), 7)).unwrap();
        assert_eq!(target.address, "192.168.1.50".parse::<IpAddr>().unwrap());
        assert_eq!(target.transport, Transport::Raw);
        assert_eq!(target.port, Some(5555));
        assert_eq!(target.timeout, Duration::from_secs(7));
    }

    #[test]
    fn test_target_from_request_defaults_port() {
        let target = target_from_request(&request("10.0.0.1", Transport::Vxi11, None, 3)).unwrap();
        assert_eq!(target.port, None);
        assert_eq!(target.effective_port(), 111);
    }

    #[test]
    fn test_target_from_request_rejects_empty_address() {
        assert!(target_from_request(&request("   ", Transport::Raw, None, 3)).is_err());
    }

    #[test]
    fn test_command_error_kind_from_core_error() {
        assert_eq!(
            CommandError::from(Error::Timeout("read".to_string())).kind,
            "timeout"
        );
        assert_eq!(
            CommandError::from(Error::Addr("bad".to_string())).kind,
            "addr"
        );
        assert_eq!(
            CommandError::from(Error::ScreenshotUnsupported("x".to_string())).kind,
            "screenshot-unsupported"
        );
        assert_eq!(
            CommandError::from(Error::NotFound("127.0.0.1:5025".parse().unwrap())).kind,
            "not-found"
        );
    }

    #[test]
    fn test_command_error_kind_from_script_error() {
        use omariglol_script::ScriptError;
        assert_eq!(CommandError::from(ScriptError::Cancelled).kind, "cancelled");
        assert_eq!(
            CommandError::from(ScriptError::Timeout(Duration::from_secs(1))).kind,
            "timeout"
        );
    }

    #[test]
    fn test_batch_result_wire_format_is_tagged() {
        // `src/lib/api.ts` depends on this shape: an error must never look
        // like a successful response string.
        let written = serde_json::to_value(BatchResult::ok(None)).unwrap();
        assert_eq!(written, serde_json::json!({"status": "ok", "value": null}));

        let queried =
            serde_json::to_value(BatchResult::ok(Some("*IDN? -> X".to_string()))).unwrap();
        assert_eq!(
            queried,
            serde_json::json!({"status": "ok", "value": "*IDN? -> X"})
        );

        let failed = serde_json::to_value(BatchResult::error(CommandError::new(
            "timeout",
            "no answer",
        )))
        .unwrap();
        assert_eq!(
            failed,
            serde_json::json!({"status": "error", "kind": "timeout", "message": "no answer"})
        );
    }

    #[test]
    fn test_close_orphaned_sessions_keeps_shared_instruments() {
        let target =
            target_from_request(&request("192.168.1.50", Transport::Raw, None, 3)).unwrap();
        let gone = InstrumentId::new("raw:192.168.1.50");
        let shared = InstrumentId::new("raw:192.168.1.51");
        let other = InstrumentId::new("raw:192.168.1.52");
        let mut sessions = HashMap::new();
        for id in [&gone, &shared, &other] {
            sessions.insert(
                id.clone(),
                Arc::new(Mutex::new(Connection::new(id.clone(), target.clone()))),
            );
        }

        close_orphaned_sessions(
            &mut sessions,
            std::slice::from_ref(&gone),
            std::slice::from_ref(&shared),
        );

        assert!(!sessions.contains_key(&gone), "deleted-only session closed");
        assert!(sessions.contains_key(&shared), "shared session kept");
        assert!(sessions.contains_key(&other), "unrelated session kept");
    }

    #[test]
    fn test_workspace_state_ensure_workspace() {
        let state = WorkspaceState::new();
        let id = state.ensure_workspace();
        // Calling again returns the same workspace.
        assert_eq!(state.ensure_workspace(), id);
    }

    #[test]
    fn test_instrument_view_from_instrument() {
        let mut instrument =
            Instrument::from_device(Device::manual("192.168.1.50".parse::<IpAddr>().unwrap()));
        instrument.mark_connected("RIGOL TECHNOLOGIES,DS1054Z,SN,1.0".to_string(), 1);
        let view = InstrumentView::from(&instrument);
        assert_eq!(view.instrument_type, "oscilloscope");
        assert_eq!(view.instrument_glyph, "scope");
        assert_eq!(view.state, InstrumentState::Connected);
        assert_eq!(view.address, "192.168.1.50");
    }

    #[test]
    fn test_instrument_view_usb_address_is_selector_not_unspecified_ip() {
        // A USB instrument's `device.address` is `0.0.0.0`; the view must expose
        // the `usb:...` selector instead, matching the discovery panel.
        let selector =
            omariglol_core::device::UsbSelector::new(0x1AB1, 0x04CE).with_serial("DS1ZA1");
        let instrument = Instrument::from_device(Device::usb(selector));
        let view = InstrumentView::from(&instrument);
        assert_eq!(view.address, "usb:0x1AB1:0x04CE:DS1ZA1");
        assert!(!view.address.contains("0.0.0.0"));
        assert_eq!(view.transport, Transport::Usb);
    }

    #[test]
    fn test_target_for_uses_config() {
        let mut instrument =
            Instrument::from_device(Device::manual("192.168.1.50".parse::<IpAddr>().unwrap()));
        instrument.config.transport = Transport::Raw;
        instrument.config.port = Some(5555);
        instrument.config.timeout_secs = 9;
        let target = target_for(&instrument);
        assert_eq!(target.transport, Transport::Raw);
        assert_eq!(target.port, Some(5555));
        assert_eq!(target.timeout, Duration::from_secs(9));
    }

    #[test]
    fn test_command_is_query() {
        assert!(command_is_query("*IDN?"));
        assert!(command_is_query(":MEAS:VPP? CHAN1"));
        assert!(command_is_query(":RUN;:CHAN1:SCAL?"));
        assert!(!command_is_query(":RUN"));
        // The `?` belongs to the header, not a quoted parameter.
        assert!(!command_is_query(":CHAN1:LABEL 'READY?'"));
    }

    #[cfg(unix)]
    #[test]
    fn test_daemon_supervisor_start_stop() {
        let socket = std::env::temp_dir().join(format!(
            "omariglol-desktop-daemon-{}-{}.sock",
            std::process::id(),
            now_millis()
        ));
        let _ = std::fs::remove_file(&socket);

        let supervisor = DaemonSupervisor::default();
        assert!(supervisor.status().is_none());
        assert_eq!(supervisor.start(Some(socket.clone())).unwrap(), socket);
        // Idempotent while it runs.
        assert_eq!(supervisor.start(None).unwrap(), socket);
        assert_eq!(supervisor.status().as_deref(), Some(socket.as_path()));

        // A client reaches the daemon on that socket.
        let mut client = omariglol_core::DaemonClient::connect(&socket).unwrap();
        assert!(client.list().unwrap().is_empty());

        supervisor.stop().unwrap();
        assert!(supervisor.status().is_none());
        assert!(!socket.exists());
        // Stopping twice is fine.
        supervisor.stop().unwrap();
    }
}
