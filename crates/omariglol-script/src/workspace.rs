//! The `Workspace` Python API (concepts.md §5.2).
//!
//! This is the multi-instrument evolution of the `connect()` shim: scripts open
//! a workspace, address instruments by name, and run automation sequences that
//! are recorded on the shared timeline.
//!
//! ```python
//! from omariglol import Workspace
//!
//! ws = Workspace.open("my-workspace")
//! scope = ws.instruments["Rigol DS1054Z"]
//! freq = float(scope.query(":MEAS:FREQ?"))
//!
//! results = ws.batch_query({scope: ":MEAS:FREQ?"})
//! ws.apply_preset("Rack Power-Up")
//!
//! with ws.run("frequency-sweep") as run:
//!     scope.write(":RUN")
//!     run.wait("*OPC?", scope)
//!     run.record(freq=freq)
//! ```
//!
//! The workspace is loaded from (and saved to) a directory of JSON files, the
//! same format the desktop app persists. Connections are opened lazily and
//! owned by the workspace, so a script never manages sockets by hand.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pyo3::exceptions::{PyKeyError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyModule};

use omariglol_core::device::{Target, Transport};
use omariglol_core::discovery_engine::{CachedInstrument, DiscoveryEngine, DiscoveryOptions};
use omariglol_core::instrument::InstrumentId;
use omariglol_core::preset::Preset;
use omariglol_core::rule::{Comparison, EvaluationMode, Rule};
use omariglol_core::timeline::{TimelineEvent, TimelineEventKind};
use omariglol_core::transport::Session;
use omariglol_core::trigger::Trigger;
use omariglol_core::workspace::{InstrumentUpdate, Workspace as CoreWorkspace, now_millis};

use crate::context;
use crate::module::timeout_from_secs;

/// The shared, mutable state behind a workspace and its instruments.
struct WorkspaceData {
    inner: CoreWorkspace,
    sessions: HashMap<InstrumentId, Session>,
    dir: Option<PathBuf>,
    /// The discovery engine and its TTL cache, owned by the workspace.
    discovery: DiscoveryEngine,
    /// User-assigned names for instruments, so a script can bind a friendly
    /// reference to a discovered endpoint.
    aliases: HashMap<String, InstrumentId>,
}

impl WorkspaceData {
    /// The id of an instrument, resolved from an alias, id or label.
    fn resolve_id(&self, key: &str) -> Option<InstrumentId> {
        if let Some(id) = self.aliases.get(key) {
            return Some(id.clone());
        }
        if let Some(instrument) = self.inner.instrument(&InstrumentId::new(key)) {
            return Some(instrument.id.clone());
        }
        self.inner
            .instrument_by_label(key)
            .map(|instrument| instrument.id.clone())
    }

    /// Record a timeline event.
    fn record(
        &mut self,
        instrument: Option<InstrumentId>,
        kind: TimelineEventKind,
        message: String,
    ) {
        self.inner
            .timeline
            .record(TimelineEvent::new(now_millis(), instrument, kind, message));
    }

    /// Persist the workspace to its directory, if it has one.
    fn persist(&self) -> PyResult<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        std::fs::create_dir_all(dir).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        let path = dir.join(format!("{}.json", self.inner.id.as_str()));
        let json = serde_json::to_string_pretty(&self.inner)
            .map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        std::fs::write(path, json).map_err(|e| PyRuntimeError::new_err(e.to_string()))?;
        Ok(())
    }

    /// Apply a configuration edit, keeping sessions and aliases aligned when
    /// the instrument is re-keyed, then persist the result.
    fn update_instrument(
        &mut self,
        id: &InstrumentId,
        update: &InstrumentUpdate,
    ) -> PyResult<InstrumentId> {
        let new_id = match self.inner.update_instrument(id, update) {
            Some(new_id) => new_id,
            None if self.inner.instrument(id).is_some() => {
                return Err(PyValueError::new_err(format!(
                    "cannot apply that configuration to '{id}': the transport does not match the device, or the new id collides"
                )));
            }
            None => return Err(PyKeyError::new_err(format!("no instrument '{id}'"))),
        };
        if &new_id != id {
            if let Some(session) = self.sessions.remove(id) {
                self.sessions.insert(new_id.clone(), session);
            }
            for alias in self.aliases.values_mut() {
                if alias == id {
                    *alias = new_id.clone();
                }
            }
        }
        self.persist()?;
        Ok(new_id)
    }
}

/// Translate a core error into a Python exception.
fn to_pyerr(err: omariglol_core::Error) -> PyErr {
    PyRuntimeError::new_err(err.to_string())
}

/// Parse a transport name coming from Python.
fn parse_transport(name: &str) -> PyResult<Transport> {
    match name {
        "vxi11" => Ok(Transport::Vxi11),
        "raw" => Ok(Transport::Raw),
        "hislip" => Ok(Transport::HiSlip),
        "usb" => Ok(Transport::Usb),
        other => Err(PyValueError::new_err(format!(
            "unknown transport '{other}' (expected 'vxi11', 'raw', 'hislip' or 'usb')"
        ))),
    }
}

/// The default directory workspaces are stored in.
fn default_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("omariglol")
            .join("workspaces");
    }
    PathBuf::from("omariglol-workspaces")
}

/// Load every workspace JSON in `dir` and return the one matching `name_or_id`.
fn load_workspace(dir: &PathBuf, name_or_id: &str) -> Option<CoreWorkspace> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(workspace) = serde_json::from_str::<CoreWorkspace>(&text) else {
            continue;
        };
        if workspace.name == name_or_id || workspace.id.as_str() == name_or_id {
            return Some(workspace);
        }
    }
    None
}

/// A live connection to one instrument, as seen from Python.
#[pyclass]
pub struct WorkspaceInstrument {
    data: Arc<Mutex<WorkspaceData>>,
    id: InstrumentId,
    name: String,
}

#[pymethods]
impl WorkspaceInstrument {
    /// The instrument's display name.
    #[getter]
    fn name(&self) -> String {
        let data = self.data.lock().unwrap();
        data.inner
            .instrument(&self.id)
            .map(|instrument| instrument.label())
            .unwrap_or_else(|| self.name.clone())
    }

    /// The instrument's stable id.
    #[getter]
    fn id(&self) -> String {
        self.id.to_string()
    }

    /// The instrument's `*IDN?` string, when known.
    #[getter]
    fn idn(&self) -> Option<String> {
        let data = self.data.lock().unwrap();
        data.inner
            .instrument(&self.id)
            .and_then(|instrument| instrument.idn.clone())
    }

    /// The instrument's display label.
    #[getter]
    fn label(&self) -> String {
        let data = self.data.lock().unwrap();
        data.inner
            .instrument(&self.id)
            .map(|instrument| instrument.label())
            .unwrap_or_else(|| self.name.clone())
    }

    /// Set a display label; `None` restores the device-derived one.
    #[setter]
    fn set_label(&mut self, label: Option<String>) -> PyResult<()> {
        self.apply(&InstrumentUpdate {
            label: Some(label),
            ..InstrumentUpdate::default()
        })
    }

    /// The transport used to reach the instrument.
    #[getter]
    fn transport(&self) -> String {
        let data = self.data.lock().unwrap();
        data.inner
            .instrument(&self.id)
            .map(|instrument| instrument.config.transport.to_string())
            .unwrap_or_default()
    }

    /// Change the transport. The instrument is re-keyed if its id encodes it,
    /// so other handles to the same instrument become stale.
    #[setter]
    fn set_transport(&mut self, transport: &str) -> PyResult<()> {
        let transport = parse_transport(transport)?;
        self.apply(&InstrumentUpdate {
            transport: Some(transport),
            ..InstrumentUpdate::default()
        })
    }

    /// The explicit port override, if any.
    #[getter]
    fn port(&self) -> Option<u16> {
        let data = self.data.lock().unwrap();
        data.inner
            .instrument(&self.id)
            .and_then(|instrument| instrument.config.port)
    }

    /// Set the port; `None` clears it back to the transport default.
    #[setter]
    fn set_port(&mut self, port: Option<u16>) -> PyResult<()> {
        let update = match port {
            Some(port) => InstrumentUpdate {
                port: Some(port),
                ..InstrumentUpdate::default()
            },
            None => InstrumentUpdate {
                clear_port: true,
                ..InstrumentUpdate::default()
            },
        };
        self.apply(&update)
    }

    /// The socket timeout, in seconds.
    #[getter]
    fn timeout(&self) -> f64 {
        let data = self.data.lock().unwrap();
        data.inner
            .instrument(&self.id)
            .map(|instrument| instrument.config.timeout().as_secs_f64())
            .unwrap_or(0.0)
    }

    /// Set the socket timeout, in seconds.
    #[setter]
    fn set_timeout(&mut self, timeout: f64) -> PyResult<()> {
        let timeout = timeout_from_secs(timeout)?;
        self.apply(&InstrumentUpdate {
            timeout_secs: Some(persisted_timeout_secs(timeout)),
            ..InstrumentUpdate::default()
        })
    }

    /// Write a command, adding a terminator if the caller omitted one.
    fn write(&self, command: &str) -> PyResult<()> {
        context::checkpoint().map_err(crate::module::script_err_to_py)?;
        let mut data = self.data.lock().unwrap();
        let session = data
            .sessions
            .get_mut(&self.id)
            .ok_or_else(|| PyRuntimeError::new_err(format!("{} is not connected", self.name)))?;
        session.send(command).map_err(to_pyerr)?;
        data.record(
            Some(self.id.clone()),
            TimelineEventKind::Command,
            command.to_string(),
        );
        Ok(())
    }

    /// Send a query and return the response as a trimmed string.
    fn query(&self, command: &str) -> PyResult<String> {
        context::checkpoint().map_err(crate::module::script_err_to_py)?;
        let mut data = self.data.lock().unwrap();
        let session = data
            .sessions
            .get_mut(&self.id)
            .ok_or_else(|| PyRuntimeError::new_err(format!("{} is not connected", self.name)))?;
        let response = session.query(command).map_err(to_pyerr)?;
        data.record(
            Some(self.id.clone()),
            TimelineEventKind::Query,
            format!("{command} -> {response}"),
        );
        Ok(response)
    }

    /// Send a query and return the raw response bytes.
    fn query_raw<'py>(
        &self,
        py: Python<'py>,
        command: &str,
    ) -> PyResult<Bound<'py, pyo3::types::PyBytes>> {
        context::checkpoint().map_err(crate::module::script_err_to_py)?;
        let mut data = self.data.lock().unwrap();
        let session = data
            .sessions
            .get_mut(&self.id)
            .ok_or_else(|| PyRuntimeError::new_err(format!("{} is not connected", self.name)))?;
        let bytes = session.query_raw(command).map_err(to_pyerr)?;
        Ok(pyo3::types::PyBytes::new(py, &bytes))
    }

    /// Identify the instrument with `*IDN?`.
    fn identify(&self) -> PyResult<String> {
        self.query("*IDN?")
    }

    /// The named operations the instrument's driver exposes.
    fn commands(&self) -> Vec<String> {
        let data = self.data.lock().unwrap();
        let idn = data
            .inner
            .instrument(&self.id)
            .and_then(|instrument| instrument.idn.clone())
            .unwrap_or_default();
        omariglol_core::driver::InstrumentDriver::from_idn(&idn)
            .commands
            .iter()
            .map(|command| command.name.clone())
            .collect()
    }

    /// Run a named driver command, appending `args` to its SCPI mnemonic.
    #[pyo3(signature = (name, args=None))]
    fn run_command(&self, name: &str, args: Option<&str>) -> PyResult<Option<String>> {
        let (scpi, is_query) = {
            let data = self.data.lock().unwrap();
            let idn = data
                .inner
                .instrument(&self.id)
                .and_then(|instrument| instrument.idn.clone())
                .unwrap_or_default();
            let driver = omariglol_core::driver::InstrumentDriver::from_idn(&idn);
            let command = driver
                .command(name)
                .ok_or_else(|| PyValueError::new_err(format!("no command '{name}'")))?;
            (command.scpi.clone(), command.query)
        };
        let full = match args {
            Some(args) if !args.trim().is_empty() => format!("{scpi} {}", args.trim()),
            _ => scpi,
        };
        if is_query {
            Ok(Some(self.query(&full)?))
        } else {
            self.write(&full)?;
            Ok(None)
        }
    }

    fn __repr__(&self) -> String {
        format!("<omariglol.WorkspaceInstrument {}>", self.label())
    }
}

impl WorkspaceInstrument {
    /// Apply a configuration update, refreshing the cached id and name.
    fn apply(&mut self, update: &InstrumentUpdate) -> PyResult<()> {
        let mut data = self.data.lock().unwrap();
        self.id = data.update_instrument(&self.id, update)?;
        self.name = data
            .inner
            .instrument(&self.id)
            .map(|instrument| instrument.label())
            .unwrap_or_else(|| self.name.clone());
        Ok(())
    }
}

/// A recorded automation run, used as a context manager.
#[pyclass]
pub struct WorkspaceRun {
    data: Arc<Mutex<WorkspaceData>>,
    name: String,
    last: Option<InstrumentId>,
}

#[pymethods]
impl WorkspaceRun {
    /// The run's name.
    #[getter]
    fn name(&self) -> String {
        self.name.clone()
    }

    /// Block until a query returns `1` (typically `*OPC?`).
    ///
    /// `instrument` may be a [`WorkspaceInstrument`] or a name; when omitted the
    /// last instrument used in this run is targeted.
    #[pyo3(signature = (query, instrument=None))]
    fn wait(&mut self, query: &str, instrument: Option<Bound<'_, PyAny>>) -> PyResult<String> {
        let id = match instrument {
            Some(obj) => resolve_instrument(&self.data, &obj)?,
            None => self
                .last
                .clone()
                .ok_or_else(|| PyRuntimeError::new_err("no instrument to wait on"))?,
        };
        self.last = Some(id.clone());
        let mut data = self.data.lock().unwrap();
        let session = data
            .sessions
            .get_mut(&id)
            .ok_or_else(|| PyRuntimeError::new_err("instrument is not connected"))?;
        let response = session.query(query).map_err(to_pyerr)?;
        data.record(
            Some(id),
            TimelineEventKind::Query,
            format!("wait {query} -> {response}"),
        );
        Ok(response)
    }

    /// Record arbitrary key-value data at this point in the run.
    #[pyo3(signature = (**kwargs))]
    fn record(&mut self, kwargs: Option<Bound<'_, PyDict>>) -> PyResult<()> {
        let mut data = self.data.lock().unwrap();
        let payload = match kwargs {
            Some(dict) => {
                let mut map = serde_json::Map::new();
                for (key, value) in dict.iter() {
                    let key: String = key.extract()?;
                    let value: serde_json::Value = python_to_json(&value)?;
                    map.insert(key, value);
                }
                serde_json::Value::Object(map)
            }
            None => serde_json::Value::Null,
        };
        let event = TimelineEvent::new(
            now_millis(),
            self.last.clone(),
            TimelineEventKind::Script,
            format!("record @ {}", self.name),
        )
        .with_data(payload);
        data.inner.timeline.record(event);
        Ok(())
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_value=None, _traceback=None))]
    fn __exit__(
        &mut self,
        _exc_type: Option<Bound<'_, PyAny>>,
        _exc_value: Option<Bound<'_, PyAny>>,
        _traceback: Option<Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        let mut data = self.data.lock().unwrap();
        data.record(
            self.last.clone(),
            TimelineEventKind::Script,
            format!("run '{}' finished", self.name),
        );
        Ok(false)
    }
}

/// A workspace: a named collection of instruments and automation artifacts.
#[pyclass]
pub struct Workspace {
    data: Arc<Mutex<WorkspaceData>>,
}

impl Workspace {
    /// Build a Python workspace from a core workspace and a directory.
    fn from_core(inner: CoreWorkspace, dir: Option<PathBuf>) -> Self {
        Workspace {
            data: Arc::new(Mutex::new(WorkspaceData {
                inner,
                sessions: HashMap::new(),
                dir,
                discovery: DiscoveryEngine::default(),
                aliases: HashMap::new(),
            })),
        }
    }
}

#[pymethods]
impl Workspace {
    /// Open a saved workspace by name or id.
    #[pyo3(signature = (name, dir=None))]
    #[staticmethod]
    fn open(name: &str, dir: Option<PathBuf>) -> PyResult<Self> {
        let dir = dir.unwrap_or_else(default_dir);
        let workspace = load_workspace(&dir, name).ok_or_else(|| {
            PyKeyError::new_err(format!("no workspace '{name}' in {}", dir.display()))
        })?;
        Ok(Workspace::from_core(workspace, Some(dir)))
    }

    /// Create a new, empty workspace.
    #[pyo3(signature = (name, dir=None))]
    #[staticmethod]
    fn create(name: &str, dir: Option<PathBuf>) -> PyResult<Self> {
        let dir = dir.unwrap_or_else(default_dir);
        let workspace = Workspace::from_core(CoreWorkspace::new(name), Some(dir));
        // Match the autosave behaviour of every other structural change, so a
        // script that creates a workspace and exits still leaves it on disk.
        workspace.data.lock().unwrap().persist()?;
        Ok(workspace)
    }

    /// The workspace's name.
    #[getter]
    fn name(&self) -> String {
        self.data.lock().unwrap().inner.name.clone()
    }

    /// The workspace's id.
    #[getter]
    fn id(&self) -> String {
        self.data.lock().unwrap().inner.id.to_string()
    }

    /// The instruments, keyed by display name.
    #[getter]
    fn instruments(&self, py: Python<'_>) -> PyResult<PyObject> {
        let data = self.data.lock().unwrap();
        let dict = PyDict::new(py);
        for instrument in &data.inner.instruments {
            let handle = Py::new(
                py,
                WorkspaceInstrument {
                    data: self.data.clone(),
                    id: instrument.id.clone(),
                    name: instrument.label(),
                },
            )?;
            dict.set_item(instrument.label(), handle)?;
        }
        Ok(dict.into())
    }

    /// Look up an instrument by name or id.
    fn instrument(&self, py: Python<'_>, name: &str) -> PyResult<Py<WorkspaceInstrument>> {
        let data = self.data.lock().unwrap();
        let id = data
            .resolve_id(name)
            .ok_or_else(|| PyKeyError::new_err(format!("no instrument '{name}'")))?;
        let label = data
            .inner
            .instrument(&id)
            .map(|instrument| instrument.label())
            .unwrap_or_else(|| name.to_string());
        drop(data);
        Py::new(
            py,
            WorkspaceInstrument {
                data: self.data.clone(),
                id,
                name: label,
            },
        )
    }

    /// Edit an instrument that is already in the workspace.
    ///
    /// An empty label clears it. `port` is only applied when `clear_port` is
    /// false; `clear_port=True` restores the transport default.
    #[pyo3(signature = (name, label=None, transport=None, port=None, clear_port=false, timeout=None))]
    #[allow(clippy::too_many_arguments)]
    fn configure(
        &self,
        name: &str,
        label: Option<String>,
        transport: Option<&str>,
        port: Option<u16>,
        clear_port: bool,
        timeout: Option<f64>,
    ) -> PyResult<()> {
        let id = {
            let data = self.data.lock().unwrap();
            data.resolve_id(name)
                .ok_or_else(|| PyKeyError::new_err(format!("no instrument '{name}'")))?
        };
        let transport = match transport {
            Some(transport) => Some(parse_transport(transport)?),
            None => None,
        };
        let timeout_secs = match timeout {
            Some(timeout) => Some(persisted_timeout_secs(timeout_from_secs(timeout)?)),
            None => None,
        };
        let update = InstrumentUpdate {
            label: label.map(|label| {
                if label.trim().is_empty() {
                    None
                } else {
                    Some(label)
                }
            }),
            transport,
            port,
            clear_port,
            timeout_secs,
        };
        self.data.lock().unwrap().update_instrument(&id, &update)?;
        Ok(())
    }

    /// Add an instrument and, by default, connect it.
    ///
    /// Pass `connect=False` to only register it in the workspace; call
    /// [`Self::connect`] (or the handle's queries) later.
    #[pyo3(signature = (address, transport="vxi11", port=None, timeout=3.0, connect=true))]
    fn add_instrument(
        &self,
        py: Python<'_>,
        address: &str,
        transport: &str,
        port: Option<u16>,
        timeout: f64,
        connect: bool,
    ) -> PyResult<Py<WorkspaceInstrument>> {
        let timeout = timeout_from_secs(timeout)?;
        let kind = parse_transport(transport)?;
        let mut device =
            omariglol_core::device::Device::from_address(address, kind).map_err(to_pyerr)?;
        match kind {
            Transport::Vxi11 => device.vxi11_port = port,
            Transport::Raw => device.raw_port = port,
            Transport::HiSlip | Transport::Usb => {}
        }

        let mut data = self.data.lock().unwrap();
        // Use the configured add so the id matches the transport actually
        // requested, instead of the one inferred from advertised ports.
        let id = data
            .inner
            .add_instrument_configured(device, kind, port, persisted_timeout_secs(timeout))
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        // Structural change: save before connecting so a failed connection
        // cannot leave the file out of step with the in-memory workspace.
        data.persist()?;
        if !connect {
            let label = data
                .inner
                .instrument(&id)
                .map(|instrument| instrument.label())
                .unwrap_or_else(|| address.to_string());
            drop(data);
            return Py::new(
                py,
                WorkspaceInstrument {
                    data: self.data.clone(),
                    id,
                    name: label,
                },
            );
        }
        let target = {
            let instrument = data.inner.instrument(&id).expect("just added");
            let mut target = Target::from_device(&instrument.device, kind).with_timeout(timeout);
            if let Some(port) = port {
                target = target.with_port(port);
            }
            target
        };
        let mut session = Session::open(target).map_err(to_pyerr)?;
        let idn = session.identify().map_err(to_pyerr)?;
        data.sessions.insert(id.clone(), session);
        if let Some(instrument) = data.inner.instrument_mut(&id) {
            instrument.mark_connected(idn.clone(), now_millis());
        }
        let label = data
            .inner
            .instrument(&id)
            .map(|instrument| instrument.label())
            .unwrap_or_else(|| address.to_string());
        drop(data);
        Py::new(
            py,
            WorkspaceInstrument {
                data: self.data.clone(),
                id,
                name: label,
            },
        )
    }

    /// Connect an instrument that is already in the workspace.
    fn connect(&self, name: &str) -> PyResult<()> {
        let mut data = self.data.lock().unwrap();
        let id = data
            .resolve_id(name)
            .ok_or_else(|| PyKeyError::new_err(format!("no instrument '{name}'")))?;
        let target = {
            let instrument = data.inner.instrument(&id).expect("resolved above");
            let mut target = Target::from_device(&instrument.device, instrument.config.transport)
                .with_timeout(instrument.config.timeout());
            if let Some(port) = instrument.config.port {
                target = target.with_port(port);
            }
            target
        };
        let mut session = Session::open(target).map_err(to_pyerr)?;
        let idn = session.identify().map_err(to_pyerr)?;
        data.sessions.insert(id.clone(), session);
        if let Some(instrument) = data.inner.instrument_mut(&id) {
            instrument.mark_connected(idn, now_millis());
        }
        Ok(())
    }

    /// Disconnect an instrument, keeping it in the workspace.
    fn disconnect(&self, name: &str) -> PyResult<()> {
        let mut data = self.data.lock().unwrap();
        let id = data
            .resolve_id(name)
            .ok_or_else(|| PyKeyError::new_err(format!("no instrument '{name}'")))?;
        if let Some(mut session) = data.sessions.remove(&id) {
            let _ = session.close();
        }
        if let Some(instrument) = data.inner.instrument_mut(&id) {
            instrument.mark_disconnected();
        }
        Ok(())
    }

    /// Remove an instrument from the workspace, closing its session.
    ///
    /// This is the counterpart to [`Self::add_instrument`]: a script that
    /// creates entries can also clean them up. A connected instrument must be
    /// disconnected first, or removed with `force=True`. Changes persist
    /// automatically.
    #[pyo3(signature = (name, force=false))]
    fn remove_instrument(&self, name: &str, force: bool) -> PyResult<()> {
        let mut data = self.data.lock().unwrap();
        let id = data
            .resolve_id(name)
            .ok_or_else(|| PyKeyError::new_err(format!("no instrument '{name}'")))?;
        if data.sessions.contains_key(&id) && !force {
            return Err(PyRuntimeError::new_err(format!(
                "'{name}' is connected; disconnect it first or pass force=True"
            )));
        }
        if let Some(mut session) = data.sessions.remove(&id) {
            let _ = session.close();
        }
        if !data.inner.remove_instrument(&id) {
            return Err(PyKeyError::new_err(format!("no instrument '{name}'")));
        }
        data.aliases.retain(|_, alias_id| alias_id != &id);
        data.record(
            Some(id),
            TimelineEventKind::Command,
            format!("removed instrument {name}"),
        );
        data.persist()?;
        Ok(())
    }

    /// Query several instruments at once.
    ///
    /// `mapping` maps an instrument (or its name) to a query string.
    fn batch_query(&self, py: Python<'_>, mapping: Bound<'_, PyDict>) -> PyResult<PyObject> {
        let result = PyDict::new(py);
        for (key, value) in mapping.iter() {
            let id = resolve_instrument(&self.data, &key)?;
            let query: String = value.extract()?;
            let mut data = self.data.lock().unwrap();
            let session = data
                .sessions
                .get_mut(&id)
                .ok_or_else(|| PyRuntimeError::new_err("instrument is not connected"))?;
            let response = session.query(&query).map_err(to_pyerr)?;
            data.record(
                Some(id),
                TimelineEventKind::Query,
                format!("{query} -> {response}"),
            );
            result.set_item(key, response)?;
        }
        Ok(result.into())
    }

    /// Write to several instruments at once.
    fn batch_write(&self, mapping: Bound<'_, PyDict>) -> PyResult<()> {
        for (key, value) in mapping.iter() {
            let id = resolve_instrument(&self.data, &key)?;
            let command: String = value.extract()?;
            let mut data = self.data.lock().unwrap();
            let session = data
                .sessions
                .get_mut(&id)
                .ok_or_else(|| PyRuntimeError::new_err("instrument is not connected"))?;
            session.send(&command).map_err(to_pyerr)?;
            data.record(Some(id), TimelineEventKind::Command, command);
        }
        Ok(())
    }

    /// Apply a preset by name, sending each command to its instrument.
    fn apply_preset(&self, name: &str) -> PyResult<usize> {
        let mut data = self.data.lock().unwrap();
        let preset = data
            .inner
            .presets
            .iter()
            .find(|preset| preset.name == name)
            .cloned()
            .ok_or_else(|| PyKeyError::new_err(format!("no preset '{name}'")))?;
        let plan = preset.plan(&data.inner.instrument_ids());
        let mut sent = 0;
        for step in &plan.steps {
            if let Some(session) = data.sessions.get_mut(&step.instrument) {
                session.send(&step.command).map_err(to_pyerr)?;
                sent += 1;
            }
        }
        data.record(
            None,
            TimelineEventKind::Preset,
            format!("applied preset '{name}' ({sent} steps)"),
        );
        Ok(sent)
    }

    /// Define a preset from a mapping of instrument name to command list.
    fn define_preset(&self, name: &str, mapping: Bound<'_, PyDict>) -> PyResult<()> {
        // Resolve every instrument *before* taking the workspace lock:
        // `resolve_instrument` locks `self.data` itself, and `std::sync::Mutex`
        // is not reentrant, so holding the guard across the call would deadlock.
        let mut preset = Preset::new(format!("preset-{}", now_millis()), name);
        for (key, value) in mapping.iter() {
            let id = resolve_instrument_lenient(&self.data, &key)?;
            let commands: Vec<String> = value.extract()?;
            for command in commands {
                preset.add_command(id.clone(), command);
            }
        }
        self.data.lock().unwrap().inner.add_preset(preset);
        self.data.lock().unwrap().persist()?;
        Ok(())
    }

    /// Define a conditional routing rule.
    #[pyo3(signature = (name, source, query, threshold, target, action, comparison=">", fallback=None))]
    #[allow(clippy::too_many_arguments)]
    fn define_rule(
        &self,
        name: &str,
        source: Bound<'_, PyAny>,
        query: &str,
        threshold: f64,
        target: Bound<'_, PyAny>,
        action: &str,
        comparison: &str,
        fallback: Option<&str>,
    ) -> PyResult<()> {
        let source_id = resolve_instrument_lenient(&self.data, &source)?;
        let target_id = resolve_instrument_lenient(&self.data, &target)?;
        let comparison = match comparison {
            ">" => Comparison::GreaterThan,
            ">=" => Comparison::GreaterOrEqual,
            "<" => Comparison::LessThan,
            "<=" => Comparison::LessOrEqual,
            "==" => Comparison::Equal,
            "!=" => Comparison::NotEqual,
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown comparison '{other}'"
                )));
            }
        };
        let mut rule = Rule::new(format!("rule-{}", now_millis()), name, source_id, target_id);
        rule.query = query.to_string();
        rule.comparison = comparison;
        rule.threshold = threshold;
        rule.action = action.to_string();
        rule.fallback = fallback.map(str::to_string);
        rule.mode = EvaluationMode::Continuous;
        self.data.lock().unwrap().inner.add_rule(rule);
        self.data.lock().unwrap().persist()?;
        Ok(())
    }

    /// Define a trigger edge between two instruments.
    fn define_trigger(
        &self,
        name: &str,
        source: Bound<'_, PyAny>,
        target: Bound<'_, PyAny>,
        condition: &str,
        action: &str,
    ) -> PyResult<()> {
        let source_id = resolve_instrument_lenient(&self.data, &source)?;
        let target_id = resolve_instrument_lenient(&self.data, &target)?;
        let trigger = Trigger::new(
            format!("trg-{}", now_millis()),
            source_id,
            target_id,
            condition,
            action,
        );
        self.data
            .lock()
            .unwrap()
            .inner
            .add_trigger(trigger)
            .map_err(|e| PyValueError::new_err(e.to_string()))?;
        self.data.lock().unwrap().persist()?;
        let _ = name;
        Ok(())
    }

    /// Start a recorded automation run, used as a context manager.
    fn run(&self, name: &str) -> WorkspaceRun {
        {
            let mut data = self.data.lock().unwrap();
            data.record(
                None,
                TimelineEventKind::Script,
                format!("run '{name}' started"),
            );
        }
        WorkspaceRun {
            data: self.data.clone(),
            name: name.to_string(),
            last: None,
        }
    }

    /// Record a free-form marker on the timeline.
    fn record(&self, message: &str) -> PyResult<()> {
        let mut data = self.data.lock().unwrap();
        data.record(None, TimelineEventKind::Marker, message.to_string());
        Ok(())
    }

    /// Run discovery and return the instruments found.
    ///
    /// Uses the workspace's own cache, so a repeated call with
    /// `incremental=True` only probes what is new or expired.
    #[pyo3(signature = (use_broadcast=true, use_mdns=true, scan_subnet=true, extra_hosts=None, timeout=3.0, ttl=300.0, incremental=true))]
    #[allow(clippy::too_many_arguments)]
    fn discover(
        &self,
        py: Python<'_>,
        use_broadcast: bool,
        use_mdns: bool,
        scan_subnet: bool,
        extra_hosts: Option<Vec<String>>,
        timeout: f64,
        ttl: f64,
        incremental: bool,
    ) -> PyResult<PyObject> {
        let extra: Vec<std::net::IpAddr> = extra_hosts
            .unwrap_or_default()
            .iter()
            .filter_map(|host| host.parse().ok())
            .collect();
        let listen_timeout = timeout_from_secs(timeout)?;
        let options = DiscoveryOptions {
            use_broadcast,
            use_mdns,
            scan_subnet,
            extra_hosts: extra,
            ttl_secs: ttl.max(0.0) as u64,
            incremental,
            listen_timeout,
            ..Default::default()
        };
        let engine = self.data.lock().unwrap().discovery.clone();
        let report = engine.run(&options, |_| {});
        {
            let mut data = self.data.lock().unwrap();
            data.record(
                None,
                TimelineEventKind::Marker,
                format!(
                    "discover: {} found in {:.0} ms",
                    report.found.len(),
                    report.elapsed_ms
                ),
            );
        }
        let list = PyList::empty(py);
        for instrument in &report.found {
            list.append(cached_to_dict(py, instrument)?)?;
        }
        Ok(list.into())
    }

    /// Every cached discovery result, fresh or not.
    fn available_instruments(&self, py: Python<'_>) -> PyResult<PyObject> {
        let engine = self.data.lock().unwrap().discovery.clone();
        let cache = engine.cache();
        let guard = cache.lock().unwrap();
        let list = PyList::empty(py);
        for instrument in guard.all() {
            list.append(cached_to_dict(py, instrument)?)?;
        }
        Ok(list.into())
    }

    /// Cached instruments whose model contains `needle`.
    fn find_by_model(&self, py: Python<'_>, needle: &str) -> PyResult<PyObject> {
        let engine = self.data.lock().unwrap().discovery.clone();
        let cache = engine.cache();
        let guard = cache.lock().unwrap();
        let list = PyList::empty(py);
        for instrument in guard.find_by_model(needle) {
            list.append(cached_to_dict(py, instrument)?)?;
        }
        Ok(list.into())
    }

    /// Cached instruments that expose a named capability.
    fn find_by_capability(&self, py: Python<'_>, capability: &str) -> PyResult<PyObject> {
        let engine = self.data.lock().unwrap().discovery.clone();
        let cache = engine.cache();
        let guard = cache.lock().unwrap();
        let list = PyList::empty(py);
        for instrument in guard.find_by_capability(capability) {
            list.append(cached_to_dict(py, instrument)?)?;
        }
        Ok(list.into())
    }

    /// Bind a friendly name to an endpoint, adding and connecting it.
    #[pyo3(signature = (name, address, transport="vxi11", port=None, timeout=3.0))]
    fn bind(
        &self,
        py: Python<'_>,
        name: &str,
        address: &str,
        transport: &str,
        port: Option<u16>,
        timeout: f64,
    ) -> PyResult<Py<WorkspaceInstrument>> {
        let handle = self.add_instrument(py, address, transport, port, timeout, true)?;
        let id = handle.borrow(py).id.clone();
        self.data
            .lock()
            .unwrap()
            .aliases
            .insert(name.to_string(), id);
        Ok(handle)
    }

    /// The detected network configuration, as a dict.
    fn network_config(&self, py: Python<'_>) -> PyResult<PyObject> {
        let config = omariglol_core::netconfig::detect();
        let dict = PyDict::new(py);
        if let Some(primary) = &config.primary {
            dict.set_item("address", primary.address.to_string())?;
            dict.set_item("prefix_len", primary.prefix_len)?;
            dict.set_item("netmask", primary.netmask.to_string())?;
            dict.set_item("network", primary.network.to_string())?;
            dict.set_item("broadcast", primary.broadcast.to_string())?;
            dict.set_item("interface", &primary.name)?;
            dict.set_item("vlan", primary.vlan)?;
            dict.set_item("is_link_local", primary.is_link_local)?;
        }
        dict.set_item("gateway", config.gateway.map(|gateway| gateway.to_string()))?;
        dict.set_item("online", config.is_online())?;
        Ok(dict.into())
    }

    /// The number of events on the timeline.
    #[getter]
    fn timeline_len(&self) -> usize {
        self.data.lock().unwrap().inner.timeline.len()
    }

    /// Persist the workspace to its directory.
    fn save(&self) -> PyResult<()> {
        self.data.lock().unwrap().persist()
    }

    /// Enter a context that saves the workspace on exit.
    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    /// Save the workspace when the `with` block ends.
    #[pyo3(signature = (_exc_type=None, _exc_value=None, _traceback=None))]
    fn __exit__(
        &self,
        _exc_type: Option<Bound<'_, PyAny>>,
        _exc_value: Option<Bound<'_, PyAny>>,
        _traceback: Option<Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        self.save()?;
        Ok(false)
    }

    fn __repr__(&self) -> String {
        let data = self.data.lock().unwrap();
        format!(
            "<omariglol.Workspace '{}' ({} instruments)>",
            data.inner.name,
            data.inner.instruments.len()
        )
    }
}

/// Convert a cached discovery result into a Python dict.
fn cached_to_dict<'py>(
    py: Python<'py>,
    instrument: &CachedInstrument,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    dict.set_item("address", instrument.display_address())?;
    dict.set_item("idn", &instrument.idn)?;
    dict.set_item("vendor", &instrument.vendor)?;
    dict.set_item("model", &instrument.model)?;
    dict.set_item("serial", &instrument.serial)?;
    dict.set_item("capabilities", instrument.capabilities.clone())?;
    dict.set_item("vlan", instrument.vlan)?;
    dict.set_item("method", instrument.device.method.to_string())?;
    dict.set_item("raw_port", instrument.device.raw_port)?;
    dict.set_item("vxi11_port", instrument.device.vxi11_port)?;
    Ok(dict)
}

/// Resolve a Python object (an instrument handle or a name) to an instrument id.
fn resolve_instrument(
    data: &Arc<Mutex<WorkspaceData>>,
    obj: &Bound<'_, PyAny>,
) -> PyResult<InstrumentId> {
    if let Ok(handle) = obj.extract::<PyRef<'_, WorkspaceInstrument>>() {
        return Ok(handle.id.clone());
    }
    if let Ok(name) = obj.extract::<String>() {
        let guard = data.lock().unwrap();
        return guard
            .resolve_id(&name)
            .ok_or_else(|| PyKeyError::new_err(format!("no instrument '{name}'")));
    }
    Err(PyValueError::new_err(
        "expected an instrument handle or a name",
    ))
}

/// Resolve a Python object to an instrument id, tolerating names that are not
/// (yet) in the workspace.
///
/// Presets, rules and triggers are declarative data: they are defined up front
/// and applied later, and [`Preset::plan`] already skips instruments that are
/// absent. So an unknown name is treated as a stable id rather than an error,
/// which lets a script declare automation before the instrument is connected.
fn resolve_instrument_lenient(
    data: &Arc<Mutex<WorkspaceData>>,
    obj: &Bound<'_, PyAny>,
) -> PyResult<InstrumentId> {
    if let Ok(handle) = obj.extract::<PyRef<'_, WorkspaceInstrument>>() {
        return Ok(handle.id.clone());
    }
    if let Ok(name) = obj.extract::<String>() {
        let guard = data.lock().unwrap();
        if let Some(id) = guard.resolve_id(&name) {
            return Ok(id);
        }
        return Ok(InstrumentId::new(&name));
    }
    Err(PyValueError::new_err(
        "expected an instrument handle or a name",
    ))
}

/// Convert a Python value into a JSON value, for timeline payloads.
fn python_to_json(value: &Bound<'_, PyAny>) -> PyResult<serde_json::Value> {
    if value.is_none() {
        return Ok(serde_json::Value::Null);
    }
    if let Ok(b) = value.extract::<bool>() {
        return Ok(serde_json::Value::Bool(b));
    }
    if let Ok(i) = value.extract::<i64>() {
        return Ok(serde_json::Value::Number(i.into()));
    }
    if let Ok(f) = value.extract::<f64>() {
        return Ok(serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null));
    }
    if let Ok(s) = value.extract::<String>() {
        return Ok(serde_json::Value::String(s));
    }
    Ok(serde_json::Value::String(
        value.str()?.to_string_lossy().into_owned(),
    ))
}

/// Convert a connection timeout into whole seconds for [`InstrumentConfig`].
///
/// Sub-second positive timeouts are rounded up so a value like 0.5s does not
/// become 0 (which would break later reconnects). Zero stays zero.
fn persisted_timeout_secs(timeout: Duration) -> u64 {
    if timeout.is_zero() {
        0
    } else {
        timeout.as_secs_f64().ceil().max(1.0) as u64
    }
}

/// Register the workspace classes with the `omariglol` module.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Workspace>()?;
    m.add_class::<WorkspaceInstrument>()?;
    m.add_class::<WorkspaceRun>()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_dir_ends_with_workspaces() {
        let dir = default_dir();
        assert!(dir.ends_with("workspaces"));
    }

    #[test]
    fn test_load_workspace_roundtrip() {
        let dir = std::env::temp_dir().join(format!("omariglol-script-{}", now_millis()));
        std::fs::create_dir_all(&dir).unwrap();
        let workspace = CoreWorkspace::new("Script Test");
        let path = dir.join(format!("{}.json", workspace.id.as_str()));
        std::fs::write(&path, serde_json::to_string(&workspace).unwrap()).unwrap();

        let loaded = load_workspace(&dir, "Script Test").unwrap();
        assert_eq!(loaded.name, "Script Test");
        // Also resolvable by id.
        let by_id = load_workspace(&dir, workspace.id.as_str()).unwrap();
        assert_eq!(by_id.id, workspace.id);
        assert!(load_workspace(&dir, "missing").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_workspace_remove_instrument() {
        let mut core = CoreWorkspace::new("Remove Test");
        core.add_instrument(omariglol_core::device::Device::manual(
            "192.168.1.50".parse().unwrap(),
        ));
        let workspace = Workspace::from_core(core, None);
        workspace.remove_instrument("192.168.1.50", false).unwrap();
        assert_eq!(workspace.data.lock().unwrap().inner.instruments.len(), 0);
        assert!(workspace.remove_instrument("192.168.1.50", false).is_err());
    }

    #[test]
    fn test_persisted_timeout_secs_rounds_subsecond_up() {
        assert_eq!(persisted_timeout_secs(Duration::from_millis(500)), 1);
        assert_eq!(persisted_timeout_secs(Duration::from_nanos(1)), 1);
        assert_eq!(persisted_timeout_secs(Duration::from_millis(1500)), 2);
        assert_eq!(persisted_timeout_secs(Duration::from_secs(3)), 3);
        assert_eq!(persisted_timeout_secs(Duration::ZERO), 0);
    }

    #[test]
    fn test_python_to_json_scalars() {
        Python::with_gil(|py| {
            let value = python_to_json(&1i64.into_pyobject(py).unwrap().into_any()).unwrap();
            assert_eq!(value, serde_json::json!(1));
            let value = python_to_json(&"hi".into_pyobject(py).unwrap().into_any()).unwrap();
            assert_eq!(value, serde_json::json!("hi"));
        });
    }

    #[test]
    fn test_workspace_autosaves_structural_changes() {
        let dir = std::env::temp_dir().join(format!("omariglol-autosave-{}", now_millis()));
        let mut core = CoreWorkspace::new("Autosave");
        core.add_instrument(omariglol_core::device::Device::manual(
            "192.168.1.50".parse().unwrap(),
        ));
        let workspace = Workspace::from_core(core, Some(dir.clone()));

        workspace.remove_instrument("192.168.1.50", false).unwrap();

        // No explicit save(): the removal is already on disk.
        let loaded = load_workspace(&dir, "Autosave").unwrap();
        assert!(loaded.instruments.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_workspace_configure_edits_and_persists() {
        let dir = std::env::temp_dir().join(format!("omariglol-configure-{}", now_millis()));
        let mut core = CoreWorkspace::new("Configure");
        core.add_instrument(omariglol_core::device::Device::manual(
            "192.168.1.50".parse().unwrap(),
        ));
        let workspace = Workspace::from_core(core, Some(dir.clone()));

        workspace
            .configure(
                "192.168.1.50",
                Some("Bench scope".to_string()),
                Some("raw"),
                Some(5025),
                false,
                Some(2.5),
            )
            .unwrap();

        let loaded = load_workspace(&dir, "Configure").unwrap();
        let instrument = &loaded.instruments[0];
        assert_eq!(instrument.label(), "Bench scope");
        assert_eq!(instrument.config.transport, Transport::Raw);
        assert_eq!(instrument.config.port, Some(5025));
        assert_eq!(instrument.config.timeout_secs, 3);
        assert_eq!(instrument.id.as_str(), "raw:192.168.1.50");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_workspace_context_manager_saves_on_exit() {
        let dir = std::env::temp_dir().join(format!("omariglol-context-{}", now_millis()));
        let workspace = Workspace::from_core(CoreWorkspace::new("Context"), Some(dir.clone()));
        {
            let mut data = workspace.data.lock().unwrap();
            data.inner.name = "Context edited".to_string();
        }
        workspace.__exit__(None, None, None).unwrap();

        let loaded = load_workspace(&dir, "Context edited").unwrap();
        assert_eq!(loaded.name, "Context edited");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_workspace_create_persists() {
        let dir = std::env::temp_dir().join(format!("omariglol-create-{}", now_millis()));
        let _workspace = Workspace::create("Created", Some(dir.clone())).unwrap();
        assert!(load_workspace(&dir, "Created").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_workspace_add_without_connecting() {
        Python::with_gil(|py| {
            let workspace = Workspace::from_core(CoreWorkspace::new("No connect"), None);
            let handle = workspace
                .add_instrument(py, "192.168.1.99", "vxi11", None, 3.0, false)
                .unwrap();
            assert_eq!(handle.borrow(py).id.as_str(), "vxi11:192.168.1.99");
            let data = workspace.data.lock().unwrap();
            assert_eq!(data.inner.instruments.len(), 1);
            assert!(data.sessions.is_empty());
        });
    }
}
