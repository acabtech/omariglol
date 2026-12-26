//! Workspaces: the unit of work in the multi-instrument platform
//! (concepts.md §4.1, §2.4).
//!
//! A [`Workspace`] is a named collection of instruments, their presets, rules
//! and triggers, and the shared [`Timeline`] that records what happened. The
//! [`WorkspaceManager`] owns the set of workspaces and tracks which one is
//! active, persisting them to disk as JSON when a directory is configured.
//!
//! This module is pure data plus file I/O: it never opens a network connection.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::device::{Device, Transport};
use crate::instrument::{Instrument, InstrumentId};
use crate::preset::Preset;
use crate::rule::Rule;
use crate::timeline::Timeline;
use crate::trigger::{self, Trigger, TriggerError};

/// Milliseconds since the UNIX epoch, saturating at 0 before it.
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A monotonic counter so ids are unique even within the same millisecond.
static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Generate a unique, sortable id with the given prefix.
fn generate_id(prefix: &str) -> String {
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{counter}", now_millis())
}

/// A stable identifier for a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WorkspaceId(pub String);

impl WorkspaceId {
    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a workspace could not be created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    /// The name was empty once trimmed.
    EmptyName,
    /// Another workspace already uses the name.
    DuplicateName(String),
    /// The requested transport cannot reach this device.
    TransportMismatch,
}

impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkspaceError::EmptyName => f.write_str("workspace name cannot be empty"),
            WorkspaceError::DuplicateName(name) => {
                write!(f, "a workspace named '{name}' already exists")
            }
            WorkspaceError::TransportMismatch => f.write_str(
                "the transport does not match the device: a USB instrument needs USBTMC and a network instrument needs a network transport",
            ),
        }
    }
}

impl std::error::Error for WorkspaceError {}

/// Attribution and versioning metadata for a workspace (concepts.md §3.4).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceMetadata {
    /// The workspace owner, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Collaborators who have contributed to the workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collaborators: Vec<String>,
    /// A monotonically increasing version number.
    #[serde(default)]
    pub version: u32,
}

/// A post-add edit to one instrument's configuration.
///
/// Every field is optional so a caller only changes what the user touched.
/// `label` and `port` are doubly optional: the outer `None` means "leave it",
/// while `Some(None)` clears the override.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstrumentUpdate {
    /// A new display label; `Some(None)` restores the derived label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<Option<String>>,
    /// A new transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    /// A new explicit port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Clear the explicit port back to the transport default.
    #[serde(default)]
    pub clear_port: bool,
    /// A new socket timeout, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// A named collection of instruments and automation artifacts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    /// Stable id.
    pub id: WorkspaceId,
    /// Display name.
    pub name: String,
    /// Creation time, in milliseconds since the epoch.
    pub created_ms: u64,
    /// Last-modified time, in milliseconds since the epoch.
    pub modified_ms: u64,
    /// The instruments in the workspace.
    #[serde(default)]
    pub instruments: Vec<Instrument>,
    /// Presets defined for this workspace.
    #[serde(default)]
    pub presets: Vec<Preset>,
    /// Conditional routing rules.
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Trigger dependency edges.
    #[serde(default)]
    pub triggers: Vec<Trigger>,
    /// The shared automation timeline.
    #[serde(default)]
    pub timeline: Timeline,
    /// Attribution and versioning metadata.
    #[serde(default)]
    pub metadata: WorkspaceMetadata,
}

impl Workspace {
    /// Create an empty workspace with a generated id.
    pub fn new(name: impl Into<String>) -> Self {
        let now = now_millis();
        Workspace {
            id: WorkspaceId(generate_id("ws")),
            name: name.into(),
            created_ms: now,
            modified_ms: now,
            instruments: Vec::new(),
            presets: Vec::new(),
            rules: Vec::new(),
            triggers: Vec::new(),
            timeline: Timeline::new(),
            metadata: WorkspaceMetadata::default(),
        }
    }

    /// Update the modified timestamp.
    pub fn touch(&mut self) {
        self.modified_ms = now_millis();
    }

    /// Add a device as an instrument, returning its id.
    ///
    /// Adding a device that is already present (same id) is a no-op that
    /// returns the existing id, so re-adding from discovery is safe.
    pub fn add_instrument(&mut self, device: Device) -> InstrumentId {
        let instrument = Instrument::from_device(device);
        let id = instrument.id.clone();
        if self.instrument(&id).is_none() {
            self.instruments.push(instrument);
            self.touch();
        }
        id
    }

    /// Add a device with an explicit transport configuration.
    ///
    /// [`Self::add_instrument`] infers the transport from the device's
    /// advertised ports, which is wrong when the caller explicitly asks for
    /// VXI-11 on a host that advertises no port yet (the portmapper finds it).
    /// This keeps the instrument id consistent with the configuration actually
    /// used, instead of inheriting the inferred one.
    pub fn add_instrument_configured(
        &mut self,
        device: Device,
        transport: Transport,
        port: Option<u16>,
        timeout_secs: u64,
    ) -> Result<InstrumentId, WorkspaceError> {
        let mut instrument = Instrument::from_device(device);
        // A USB instrument is only reachable over USBTMC, and a network
        // instrument has no USB selector: refuse the mismatch instead of
        // storing a configuration that can never connect. This mirrors
        // `update_instrument`.
        if (transport == Transport::Usb) != instrument.device.usb.is_some() {
            return Err(WorkspaceError::TransportMismatch);
        }
        instrument.config.transport = transport;
        instrument.config.port = port;
        // A zero timeout cannot be set on a socket, so clamp it the same way
        // the edit path does.
        instrument.config.timeout_secs = timeout_secs.max(1);
        instrument.id = InstrumentId::from_device(&instrument.device, transport);
        let id = instrument.id.clone();
        if self.instrument(&id).is_none() {
            self.instruments.push(instrument);
            self.touch();
        }
        Ok(id)
    }

    /// Remove an instrument and every artifact that references it.
    pub fn remove_instrument(&mut self, id: &InstrumentId) -> bool {
        let before = self.instruments.len();
        self.instruments.retain(|instrument| &instrument.id != id);
        if self.instruments.len() == before {
            return false;
        }
        // Drop presets, rules and triggers that reference the removed instrument.
        self.presets
            .retain(|preset| !preset.commands.contains_key(id));
        self.rules
            .retain(|rule| &rule.source != id && &rule.target != id);
        self.triggers
            .retain(|trigger| &trigger.source != id && &trigger.target != id);
        self.touch();
        true
    }

    /// Look up an instrument by id.
    pub fn instrument(&self, id: &InstrumentId) -> Option<&Instrument> {
        self.instruments
            .iter()
            .find(|instrument| &instrument.id == id)
    }

    /// Look up an instrument mutably by id.
    pub fn instrument_mut(&mut self, id: &InstrumentId) -> Option<&mut Instrument> {
        self.instruments
            .iter_mut()
            .find(|instrument| &instrument.id == id)
    }

    /// Apply a post-add configuration edit, returning the instrument's id.
    ///
    /// Changing the transport re-keys the instrument, because its id encodes
    /// the transport. References from presets, rules and triggers follow the
    /// move. Returns `None` when the instrument does not exist or the new id
    /// would collide with another instrument.
    pub fn update_instrument(
        &mut self,
        id: &InstrumentId,
        update: &InstrumentUpdate,
    ) -> Option<InstrumentId> {
        let index = self
            .instruments
            .iter()
            .position(|instrument| &instrument.id == id)?;
        let transport = update
            .transport
            .unwrap_or(self.instruments[index].config.transport);
        // A USB instrument is only reachable over USBTMC, and a network
        // instrument has no USB selector: refuse the mismatch instead of
        // storing a configuration that can never connect.
        if (transport == Transport::Usb) != self.instruments[index].device.usb.is_some() {
            return None;
        }
        let new_id = InstrumentId::from_device(&self.instruments[index].device, transport);
        if new_id != *id && self.instrument(&new_id).is_some() {
            return None;
        }

        let instrument = &mut self.instruments[index];
        if let Some(label) = &update.label {
            instrument.custom_label = label.clone().filter(|label| !label.trim().is_empty());
        }
        if let Some(transport) = update.transport {
            instrument.config.transport = transport;
            // A port belongs to a transport: drop the old one unless the
            // caller supplies a replacement.
            instrument.config.port = None;
        }
        if update.clear_port {
            instrument.config.port = None;
        } else if let Some(port) = update.port {
            instrument.config.port = Some(port);
        }
        if let Some(timeout) = update.timeout_secs {
            instrument.config.timeout_secs = timeout.max(1);
        }
        instrument.id = new_id.clone();
        instrument.touch(now_millis());

        if new_id != *id {
            self.remap_instrument(id, &new_id);
        }
        self.touch();
        Some(new_id)
    }

    /// Move every reference to an instrument from `old` to `new`.
    fn remap_instrument(&mut self, old: &InstrumentId, new: &InstrumentId) {
        for preset in &mut self.presets {
            if let Some(commands) = preset.commands.remove(old) {
                // Merge rather than overwrite: the preset may already target
                // the new id for another reason.
                preset
                    .commands
                    .entry(new.clone())
                    .or_default()
                    .extend(commands);
            }
        }
        for rule in &mut self.rules {
            if &rule.source == old {
                rule.source = new.clone();
            }
            if &rule.target == old {
                rule.target = new.clone();
            }
        }
        for trigger in &mut self.triggers {
            if &trigger.source == old {
                trigger.source = new.clone();
            }
            if &trigger.target == old {
                trigger.target = new.clone();
            }
        }
    }

    /// Look up an instrument by its display label.
    pub fn instrument_by_label(&self, label: &str) -> Option<&Instrument> {
        self.instruments
            .iter()
            .find(|instrument| instrument.label() == label)
    }

    /// The ids of every instrument in the workspace.
    pub fn instrument_ids(&self) -> Vec<InstrumentId> {
        self.instruments
            .iter()
            .map(|instrument| instrument.id.clone())
            .collect()
    }

    /// The number of connected instruments.
    pub fn connected_count(&self) -> usize {
        self.instruments
            .iter()
            .filter(|instrument| instrument.state.is_connected())
            .count()
    }

    /// Add a preset.
    pub fn add_preset(&mut self, preset: Preset) {
        self.presets.retain(|existing| existing.id != preset.id);
        self.presets.push(preset);
        self.touch();
    }

    /// Add a rule.
    pub fn add_rule(&mut self, rule: Rule) {
        self.rules.retain(|existing| existing.id != rule.id);
        self.rules.push(rule);
        self.touch();
    }

    /// Add a trigger, validating that it keeps the dependency graph acyclic.
    ///
    /// Triggers are replaced by id, so a trigger being updated is excluded from
    /// the graph during validation; otherwise its own old edge would be seen as
    /// a cycle and a valid replacement would be rejected.
    pub fn add_trigger(&mut self, trigger: Trigger) -> Result<(), TriggerError> {
        let existing: Vec<Trigger> = self
            .triggers
            .iter()
            .filter(|existing| existing.id != trigger.id)
            .cloned()
            .collect();
        trigger::validate_edge(&existing, &trigger)?;
        self.triggers.retain(|existing| existing.id != trigger.id);
        self.triggers.push(trigger);
        self.touch();
        Ok(())
    }

    /// Remove a trigger by id.
    pub fn remove_trigger(&mut self, id: &str) -> bool {
        let before = self.triggers.len();
        self.triggers.retain(|trigger| trigger.id != id);
        if self.triggers.len() != before {
            self.touch();
            true
        } else {
            false
        }
    }
}

/// Owns the set of workspaces and tracks the active one.
#[derive(Debug, Default)]
pub struct WorkspaceManager {
    workspaces: Vec<Workspace>,
    active: Option<WorkspaceId>,
    dir: Option<PathBuf>,
}

impl WorkspaceManager {
    /// An in-memory manager with no persistence.
    pub fn new() -> Self {
        WorkspaceManager::default()
    }

    /// A manager that persists workspaces as JSON files in `dir`.
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        WorkspaceManager {
            workspaces: Vec::new(),
            active: None,
            dir: Some(dir.into()),
        }
    }

    /// The directory workspaces are persisted to, if any.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Create a workspace, validate its name, make it active, and persist it.
    ///
    /// The name is trimmed; an empty or already-used name is rejected so every
    /// caller — CLI, desktop and scripts — produces the same valid names that
    /// the rename path would accept.
    pub fn create(&mut self, name: impl Into<String>) -> Result<WorkspaceId, WorkspaceError> {
        let name = name.into();
        let name = name.trim();
        if name.is_empty() {
            return Err(WorkspaceError::EmptyName);
        }
        if self
            .workspaces
            .iter()
            .any(|workspace| workspace.name == name)
        {
            return Err(WorkspaceError::DuplicateName(name.to_string()));
        }
        let workspace = Workspace::new(name);
        let id = workspace.id.clone();
        self.workspaces.push(workspace);
        self.active = Some(id.clone());
        let _ = self.save(&id);
        self.persist_active();
        Ok(id)
    }

    /// The file remembering which workspace was active, if this manager
    /// persists to disk.
    fn active_path(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|dir| dir.join(".active"))
    }

    /// Remember the active workspace across restarts.
    ///
    /// Best-effort: failing to write the marker must never fail the operation
    /// that changed the selection, so the next start simply falls back to the
    /// first workspace.
    fn persist_active(&self) {
        let Some(path) = self.active_path() else {
            return;
        };
        match &self.active {
            Some(id) => {
                if let Some(dir) = &self.dir {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(path, id.as_str());
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// All workspaces, in creation order.
    pub fn list(&self) -> &[Workspace] {
        &self.workspaces
    }

    /// The active workspace id, if any.
    pub fn active_id(&self) -> Option<&WorkspaceId> {
        self.active.as_ref()
    }

    /// The active workspace, if any.
    pub fn active(&self) -> Option<&Workspace> {
        self.active.as_ref().and_then(|id| self.get(id))
    }

    /// The active workspace, mutably, if any.
    pub fn active_mut(&mut self) -> Option<&mut Workspace> {
        let id = self.active.clone()?;
        self.get_mut(&id)
    }

    /// Look up a workspace by id.
    pub fn get(&self, id: &WorkspaceId) -> Option<&Workspace> {
        self.workspaces.iter().find(|workspace| &workspace.id == id)
    }

    /// Look up a workspace mutably by id.
    pub fn get_mut(&mut self, id: &WorkspaceId) -> Option<&mut Workspace> {
        self.workspaces
            .iter_mut()
            .find(|workspace| &workspace.id == id)
    }

    /// Make a workspace active, returning false when it does not exist.
    pub fn open(&mut self, id: &WorkspaceId) -> bool {
        if self.get(id).is_some() {
            self.active = Some(id.clone());
            self.persist_active();
            true
        } else {
            false
        }
    }

    /// Put a workspace back after an undo, replacing any copy with the same id.
    ///
    /// `make_active` restores the active selection too, so undoing a delete
    /// returns the bench to exactly what it was.
    pub fn restore(&mut self, workspace: Workspace, make_active: bool) -> WorkspaceId {
        let id = workspace.id.clone();
        if let Some(existing) = self.get_mut(&id) {
            *existing = workspace;
        } else {
            self.workspaces.push(workspace);
        }
        if make_active {
            self.active = Some(id.clone());
            self.persist_active();
        }
        id
    }

    /// Delete a workspace and clear it as active if it was.
    pub fn delete(&mut self, id: &WorkspaceId) -> bool {
        let before = self.workspaces.len();
        self.workspaces.retain(|workspace| &workspace.id != id);
        if self.workspaces.len() == before {
            return false;
        }
        if self.active.as_ref() == Some(id) {
            // Fall forward to another workspace instead of leaving the bench
            // with no active unit at all.
            self.active = self
                .workspaces
                .first()
                .map(|workspace| workspace.id.clone());
            self.persist_active();
        }
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join(format!("{}.json", id.as_str())));
        }
        true
    }

    /// Persist a workspace to disk, if a directory is configured.
    pub fn save(&self, id: &WorkspaceId) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let Some(workspace) = self.get(id) else {
            return Ok(());
        };
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{}.json", id.as_str()));
        let json = serde_json::to_string_pretty(workspace)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, json)
    }

    /// Persist the active workspace, if any.
    pub fn save_active(&self) -> std::io::Result<()> {
        match &self.active {
            Some(id) => self.save(id),
            None => Ok(()),
        }
    }

    /// Load every workspace from the configured directory.
    ///
    /// Unreadable or malformed files are skipped rather than failing the whole
    /// load, so one corrupt workspace cannot make the app unusable.
    pub fn load_all(&mut self) -> std::io::Result<usize> {
        let Some(dir) = &self.dir else {
            return Ok(0);
        };
        if !dir.exists() {
            return Ok(0);
        }
        let mut loaded = 0;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(mut workspace) = serde_json::from_str::<Workspace>(&text) else {
                continue;
            };
            // Connection state is runtime state: a saved "connected" (or a
            // stale error) must not survive a restart, when no session exists.
            for instrument in &mut workspace.instruments {
                instrument.state = crate::instrument::InstrumentState::Disconnected;
                instrument.last_error = None;
            }
            if self.get(&workspace.id).is_none() {
                self.workspaces.push(workspace);
                loaded += 1;
            }
        }
        if self.active.is_none() {
            // Restore the workspace the user last selected, so a restart never
            // silently switches benches (the directory order is arbitrary).
            let remembered = self
                .active_path()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .map(|text| WorkspaceId(text.trim().to_string()))
                .filter(|id| self.get(id).is_some());
            self.active = remembered.or_else(|| self.workspaces.first().map(|w| w.id.clone()));
        }
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn device(addr: &str) -> Device {
        Device::manual(addr.parse::<IpAddr>().unwrap())
    }

    #[test]
    fn test_workspace_new() {
        let workspace = Workspace::new("Test");
        assert_eq!(workspace.name, "Test");
        assert!(workspace.instruments.is_empty());
        assert!(workspace.id.as_str().starts_with("ws-"));
        assert_eq!(workspace.created_ms, workspace.modified_ms);
    }

    #[test]
    fn test_add_and_remove_instrument() {
        let mut workspace = Workspace::new("Test");
        let id = workspace.add_instrument(device("192.168.1.50"));
        assert_eq!(workspace.instruments.len(), 1);
        assert!(workspace.instrument(&id).is_some());

        // Re-adding the same device is a no-op.
        let again = workspace.add_instrument(device("192.168.1.50"));
        assert_eq!(again, id);
        assert_eq!(workspace.instruments.len(), 1);

        assert!(workspace.remove_instrument(&id));
        assert!(workspace.instruments.is_empty());
        assert!(!workspace.remove_instrument(&id));
    }

    #[test]
    fn test_remove_instrument_cleans_artifacts() {
        let mut workspace = Workspace::new("Test");
        let a = workspace.add_instrument(device("192.168.1.50"));
        let b = workspace.add_instrument(device("192.168.1.51"));

        let mut preset = Preset::new("p1", "P");
        preset.add_command(a.clone(), ":VOLT 1");
        workspace.add_preset(preset);

        let mut rule = Rule::new("r1", "R", a.clone(), b.clone());
        rule.action = ":INIT".to_string();
        workspace.add_rule(rule);

        let trigger = Trigger::new("t1", a.clone(), b.clone(), "*OPC?", ":INIT");
        workspace.add_trigger(trigger).unwrap();

        workspace.remove_instrument(&a);
        assert!(workspace.presets.is_empty());
        assert!(workspace.rules.is_empty());
        assert!(workspace.triggers.is_empty());
    }

    #[test]
    fn test_add_trigger_replaces_by_id_without_false_cycle() {
        let mut workspace = Workspace::new("Test");
        let a = workspace.add_instrument(device("192.168.1.50"));
        let b = workspace.add_instrument(device("192.168.1.51"));

        workspace
            .add_trigger(Trigger::new("t1", a.clone(), b.clone(), "*OPC?", ":INIT"))
            .unwrap();
        // Replacing t1 with the reverse edge leaves a single acyclic edge, so
        // the old a -> b edge must not count against it.
        workspace
            .add_trigger(Trigger::new("t1", b.clone(), a.clone(), "*OPC?", ":INIT"))
            .unwrap();
        assert_eq!(workspace.triggers.len(), 1);
        let trigger = &workspace.triggers[0];
        assert_eq!(trigger.id, "t1");
        assert_eq!(trigger.source, b);
        assert_eq!(trigger.target, a);
    }

    #[test]
    fn test_add_trigger_validates_cycles() {
        let mut workspace = Workspace::new("Test");
        let a = workspace.add_instrument(device("192.168.1.50"));
        let b = workspace.add_instrument(device("192.168.1.51"));

        workspace
            .add_trigger(Trigger::new("t1", a.clone(), b.clone(), "*OPC?", ":INIT"))
            .unwrap();
        // The reverse edge would create a cycle.
        let result =
            workspace.add_trigger(Trigger::new("t2", b.clone(), a.clone(), "*OPC?", ":INIT"));
        assert_eq!(result, Err(TriggerError::Cycle));
        assert_eq!(workspace.triggers.len(), 1);
    }

    #[test]
    fn test_connected_count() {
        let mut workspace = Workspace::new("Test");
        let id = workspace.add_instrument(device("192.168.1.50"));
        assert_eq!(workspace.connected_count(), 0);
        workspace
            .instrument_mut(&id)
            .unwrap()
            .mark_connected("IDN".to_string(), 1);
        assert_eq!(workspace.connected_count(), 1);
    }

    #[test]
    fn test_manager_create_and_open() {
        let mut manager = WorkspaceManager::new();
        let a = manager.create("A").unwrap();
        let b = manager.create("B").unwrap();
        assert_eq!(manager.list().len(), 2);
        // The most recently created is active.
        assert_eq!(manager.active_id(), Some(&b));
        assert!(manager.open(&a));
        assert_eq!(manager.active_id(), Some(&a));
        assert!(!manager.open(&WorkspaceId("nope".to_string())));
    }

    #[test]
    fn test_manager_delete() {
        let mut manager = WorkspaceManager::new();
        let a = manager.create("A").unwrap();
        assert!(manager.delete(&a));
        assert!(manager.active_id().is_none());
        assert!(!manager.delete(&a));
    }

    #[test]
    fn test_manager_persistence_roundtrip() {
        let dir = std::env::temp_dir().join(format!("omariglol-test-{}", now_millis()));
        let mut manager = WorkspaceManager::with_dir(&dir);
        let id = manager.create("Persisted").unwrap();
        manager
            .get_mut(&id)
            .unwrap()
            .add_instrument(device("192.168.1.50"));
        manager.save(&id).unwrap();

        let mut reloaded = WorkspaceManager::with_dir(&dir);
        let count = reloaded.load_all().unwrap();
        assert_eq!(count, 1);
        let workspace = reloaded.get(&id).unwrap();
        assert_eq!(workspace.name, "Persisted");
        assert_eq!(workspace.instruments.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_add_instrument_configured_keeps_explicit_transport() {
        let mut workspace = Workspace::new("Configured");
        let id = workspace
            .add_instrument_configured(device("192.168.1.50"), Transport::Vxi11, None, 7)
            .unwrap();
        assert_eq!(id.as_str(), "vxi11:192.168.1.50");
        let instrument = workspace.instrument(&id).unwrap();
        assert_eq!(instrument.config.transport, Transport::Vxi11);
        assert_eq!(instrument.config.timeout_secs, 7);
    }

    #[test]
    fn test_add_instrument_configured_rejects_transport_mismatch() {
        let mut workspace = Workspace::new("Mismatch");
        assert_eq!(
            workspace.add_instrument_configured(device("192.168.1.50"), Transport::Usb, None, 3),
            Err(WorkspaceError::TransportMismatch)
        );
        assert!(workspace.instruments.is_empty());
    }

    #[test]
    fn test_add_instrument_configured_clamps_zero_timeout() {
        let mut workspace = Workspace::new("Timeout");
        let id = workspace
            .add_instrument_configured(device("192.168.1.50"), Transport::Raw, None, 0)
            .unwrap();
        assert_eq!(workspace.instrument(&id).unwrap().config.timeout_secs, 1);
    }

    #[test]
    fn test_create_rejects_empty_and_duplicate_names() {
        let mut manager = WorkspaceManager::new();
        assert_eq!(manager.create("   "), Err(WorkspaceError::EmptyName));
        let id = manager.create("  Bench  ").unwrap();
        assert_eq!(manager.get(&id).unwrap().name, "Bench");
        assert_eq!(
            manager.create("Bench"),
            Err(WorkspaceError::DuplicateName("Bench".to_string()))
        );
        assert_eq!(manager.list().len(), 1);
    }

    #[test]
    fn test_active_workspace_persists() {
        let dir = std::env::temp_dir().join(format!("omariglol-active-{}", now_millis()));
        let mut manager = WorkspaceManager::with_dir(&dir);
        let first = manager.create("First").unwrap();
        let second = manager.create("Second").unwrap();
        assert!(manager.open(&first));

        let mut reloaded = WorkspaceManager::with_dir(&dir);
        reloaded.load_all().unwrap();
        assert_eq!(reloaded.active_id(), Some(&first));
        assert_ne!(reloaded.active_id(), Some(&second));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_manager_load_skips_corrupt() {
        let dir = std::env::temp_dir().join(format!("omariglol-corrupt-{}", now_millis()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bad.json"), "{ not json").unwrap();
        let mut manager = WorkspaceManager::with_dir(&dir);
        assert_eq!(manager.load_all().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_update_instrument_config_and_label() {
        let mut workspace = Workspace::new("Editable");
        let id = workspace.add_instrument(device("192.168.1.50"));

        let update = InstrumentUpdate {
            label: Some(Some("Bench scope".to_string())),
            port: Some(5025),
            timeout_secs: Some(9),
            ..InstrumentUpdate::default()
        };
        let same_id = workspace.update_instrument(&id, &update).unwrap();
        assert_eq!(same_id, id);
        let instrument = workspace.instrument(&id).unwrap();
        assert_eq!(instrument.label(), "Bench scope");
        assert_eq!(instrument.config.port, Some(5025));
        assert_eq!(instrument.config.timeout_secs, 9);

        // Clearing the label falls back to the device-derived one.
        let cleared = InstrumentUpdate {
            label: Some(None),
            clear_port: true,
            ..InstrumentUpdate::default()
        };
        workspace.update_instrument(&id, &cleared).unwrap();
        let instrument = workspace.instrument(&id).unwrap();
        assert_eq!(instrument.label(), "192.168.1.50");
        assert_eq!(instrument.config.port, None);
    }

    #[test]
    fn test_update_instrument_transport_rekeys_references() {
        let mut workspace = Workspace::new("Rekey");
        let id = workspace
            .add_instrument_configured(device("192.168.1.50"), Transport::Raw, Some(5025), 3)
            .unwrap();
        assert_eq!(id.as_str(), "raw:192.168.1.50");

        let mut preset = Preset::new("p1", "P");
        preset.add_command(id.clone(), ":VOLT 1");
        preset.add_command(InstrumentId::new("vxi11:192.168.1.50"), ":VOLT 2");
        workspace.add_preset(preset);
        let mut rule = Rule::new("r1", "R", id.clone(), id.clone());
        rule.action = ":INIT".to_string();
        workspace.add_rule(rule);

        let update = InstrumentUpdate {
            transport: Some(Transport::Vxi11),
            ..InstrumentUpdate::default()
        };
        let new_id = workspace.update_instrument(&id, &update).unwrap();
        assert_eq!(new_id.as_str(), "vxi11:192.168.1.50");
        assert!(workspace.instrument(&id).is_none());
        assert_eq!(workspace.instrument(&new_id).unwrap().config.port, None);
        assert!(workspace.presets[0].commands.contains_key(&new_id));
        assert_eq!(workspace.presets[0].commands[&new_id].len(), 2);
        assert_eq!(workspace.rules[0].source, new_id);
        assert_eq!(workspace.rules[0].target, new_id);
    }

    #[test]
    fn test_update_instrument_rejects_collision() {
        let mut workspace = Workspace::new("Collision");
        let raw = workspace
            .add_instrument_configured(device("192.168.1.50"), Transport::Raw, None, 3)
            .unwrap();
        let vxi = workspace
            .add_instrument_configured(device("192.168.1.50"), Transport::Vxi11, None, 3)
            .unwrap();
        assert_ne!(raw, vxi);

        let update = InstrumentUpdate {
            transport: Some(Transport::Vxi11),
            ..InstrumentUpdate::default()
        };
        assert_eq!(workspace.update_instrument(&raw, &update), None);
        assert!(workspace.instrument(&raw).is_some());
    }

    #[test]
    fn test_update_instrument_rejects_transport_the_device_lacks() {
        let mut workspace = Workspace::new("Transport check");
        let net = workspace.add_instrument(device("192.168.1.50"));
        let usb =
            workspace.add_instrument(Device::usb(crate::device::UsbSelector::new(0x1AB1, 0x04CE)));

        let to_usb = InstrumentUpdate {
            transport: Some(Transport::Usb),
            ..InstrumentUpdate::default()
        };
        assert_eq!(workspace.update_instrument(&net, &to_usb), None);

        let to_raw = InstrumentUpdate {
            transport: Some(Transport::Raw),
            ..InstrumentUpdate::default()
        };
        assert_eq!(workspace.update_instrument(&usb, &to_raw), None);

        // The matching transport still works.
        assert!(workspace.update_instrument(&net, &to_raw).is_some());
    }

    #[test]
    fn test_manager_restore_after_delete() {
        let mut manager = WorkspaceManager::new();
        let id = manager.create("Undoable").unwrap();
        let snapshot = manager.get(&id).unwrap().clone();
        assert!(manager.delete(&id));
        assert!(manager.get(&id).is_none());

        manager.restore(snapshot, true);
        assert!(manager.get(&id).is_some());
        assert_eq!(manager.active_id(), Some(&id));
        assert_eq!(manager.get(&id).unwrap().name, "Undoable");
    }
}
