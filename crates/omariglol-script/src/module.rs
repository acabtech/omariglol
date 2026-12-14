//! The `omariglol` Python module.
//!
//! This is the surface scripts actually touch: `connect()`, the instrument
//! object it returns, the progress helpers (`sample`, `status`, `checkpoint`)
//! and the CSV logger. Everything here is a thin shim over `omariglol-core`;
//! the interesting policy (cancellation, timeouts, event routing) lives in
//! [`crate::context`].

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::Duration;

use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyModule};

use omariglol_core::device::{Device, Target, Transport};
use omariglol_core::transport::Session;

use crate::context;
use crate::{ScriptError, ScriptEvent};

create_exception!(omariglol, ScriptCancelled, PyException);
create_exception!(omariglol, ScriptTimeout, PyException);

/// Translate a core error into a Python exception.
fn to_pyerr(err: omariglol_core::Error) -> PyErr {
    PyRuntimeError::new_err(err.to_string())
}

/// Convert a caller-supplied timeout in seconds into a [`Duration`].
///
/// Negative values (and NaN) clamp to zero, matching the previous behaviour.
/// `+inf` and finite values outside [`Duration`]'s range are rejected instead
/// of panicking inside `Duration::from_secs_f64`.
pub(crate) fn timeout_from_secs(seconds: f64) -> PyResult<Duration> {
    Duration::try_from_secs_f64(seconds.max(0.0)).map_err(|_| {
        PyValueError::new_err(format!(
            "timeout must be finite and representable as a duration, got {seconds}"
        ))
    })
}

/// Translate a script error into a Python exception, preserving cancellation
/// and timeout so the engine can classify them when they surface.
pub(crate) fn script_err_to_py(err: ScriptError) -> PyErr {
    match err {
        ScriptError::Cancelled => ScriptCancelled::new_err("script cancelled"),
        ScriptError::Timeout(limit) => {
            ScriptTimeout::new_err(format!("script exceeded its time limit of {limit:?}"))
        }
        other => PyRuntimeError::new_err(other.to_string()),
    }
}

/// A live connection to one instrument, as seen from Python.
///
/// The link is either a direct [`Session`] or, when the daemon is configured,
/// a proxy to the daemon that owns the session, so several scripts can share
/// one instrument connection.
#[pyclass]
pub struct Instrument {
    link: Box<dyn InstrumentLink>,
    timeout: Duration,
}

/// What an [`Instrument`] talks to. Keeps the direct and daemon-backed
/// connections interchangeable for the Python methods.
trait InstrumentLink: Send + Sync {
    fn send(&mut self, command: &str) -> omariglol_core::Result<()>;
    fn query(&mut self, command: &str) -> omariglol_core::Result<String>;
    fn query_raw(&mut self, command: &str) -> omariglol_core::Result<Vec<u8>>;
    fn identify(&mut self) -> omariglol_core::Result<String>;
    fn set_timeout(&mut self, timeout: Duration) -> omariglol_core::Result<()>;
    fn close(&mut self) -> omariglol_core::Result<()>;
    fn description(&self) -> String;
}

impl InstrumentLink for Session {
    fn send(&mut self, command: &str) -> omariglol_core::Result<()> {
        Session::send(self, command)
    }

    fn query(&mut self, command: &str) -> omariglol_core::Result<String> {
        Session::query(self, command)
    }

    fn query_raw(&mut self, command: &str) -> omariglol_core::Result<Vec<u8>> {
        Session::query_raw(self, command)
    }

    fn identify(&mut self) -> omariglol_core::Result<String> {
        Session::identify(self)
    }

    fn set_timeout(&mut self, timeout: Duration) -> omariglol_core::Result<()> {
        Session::set_timeout(self, timeout)
    }

    fn close(&mut self) -> omariglol_core::Result<()> {
        Session::close(self)
    }

    fn description(&self) -> String {
        Session::description(self)
    }
}

/// A proxy to a session held by the daemon.
#[cfg(unix)]
struct DaemonLink {
    client: omariglol_core::DaemonClient,
    address: String,
}

#[cfg(unix)]
impl InstrumentLink for DaemonLink {
    fn send(&mut self, command: &str) -> omariglol_core::Result<()> {
        self.client.write(&self.address, command)
    }

    fn query(&mut self, command: &str) -> omariglol_core::Result<String> {
        self.client.query(&self.address, command)
    }

    fn query_raw(&mut self, command: &str) -> omariglol_core::Result<Vec<u8>> {
        self.client.query_raw(&self.address, command)
    }

    fn identify(&mut self) -> omariglol_core::Result<String> {
        self.client.identify(&self.address)
    }

    fn set_timeout(&mut self, timeout: Duration) -> omariglol_core::Result<()> {
        self.client.set_timeout(&self.address, timeout)
    }

    fn close(&mut self) -> omariglol_core::Result<()> {
        self.client.close(&self.address).map(|_| ())
    }

    fn description(&self) -> String {
        format!("daemon session {}", self.address)
    }
}

#[pymethods]
impl Instrument {
    /// Write a command, adding a terminator if the caller omitted one.
    fn write(&mut self, command: &str) -> PyResult<()> {
        context::checkpoint().map_err(script_err_to_py)?;
        self.link.send(command).map_err(to_pyerr)
    }

    /// Send a query and return the response as a trimmed string.
    fn query(&mut self, command: &str) -> PyResult<String> {
        context::checkpoint().map_err(script_err_to_py)?;
        self.link.query(command).map_err(to_pyerr)
    }

    /// Send a query and return the raw response bytes.
    fn query_raw<'py>(&mut self, py: Python<'py>, command: &str) -> PyResult<Bound<'py, PyBytes>> {
        context::checkpoint().map_err(script_err_to_py)?;
        let bytes = self.link.query_raw(command).map_err(to_pyerr)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Identify the instrument with `*IDN?`.
    fn idn(&mut self) -> PyResult<String> {
        context::checkpoint().map_err(script_err_to_py)?;
        self.link.identify().map_err(to_pyerr)
    }

    /// The socket timeout, in seconds.
    #[getter]
    fn timeout(&self) -> f64 {
        self.timeout.as_secs_f64()
    }

    /// Change the socket timeout, in seconds.
    #[setter]
    fn set_timeout(&mut self, seconds: f64) -> PyResult<()> {
        let timeout = timeout_from_secs(seconds)?;
        self.link.set_timeout(timeout).map_err(to_pyerr)?;
        self.timeout = timeout;
        Ok(())
    }

    /// Release the link.
    fn close(&mut self) -> PyResult<()> {
        self.link.close().map_err(to_pyerr)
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
        self.close()?;
        Ok(false)
    }

    fn __repr__(&self) -> String {
        format!("<omariglol.Instrument {}>", self.link.description())
    }
}

/// Open a connection to an instrument.
///
/// `transport` is `"vxi11"` (the default), `"raw"` or `"usb"`; `port`
/// overrides the transport default; `timeout` is in seconds. When `daemon` is
/// a socket path (or `OMARIGLOL_DAEMON` is set), the connection is proxied
/// through the daemon, so every script using the same address shares one
/// instrument session.
#[pyfunction]
#[pyo3(signature = (address, transport=None, port=None, timeout=None, daemon=None))]
fn connect(
    address: &str,
    transport: Option<&str>,
    port: Option<u16>,
    timeout: Option<f64>,
    daemon: Option<&str>,
) -> PyResult<Instrument> {
    let defaults = context::defaults().unwrap_or_else(|| context::ScriptDefaults {
        transport: Transport::Vxi11,
        timeout: Duration::from_secs(3),
        working_dir: None,
    });

    let kind = match transport {
        None => defaults.transport,
        Some("vxi11") => Transport::Vxi11,
        Some("raw") => Transport::Raw,
        Some("hislip") => Transport::HiSlip,
        Some("usb") => Transport::Usb,
        Some(other) => {
            return Err(PyValueError::new_err(format!(
                "unknown transport '{other}' (expected 'vxi11', 'raw', 'hislip' or 'usb')"
            )));
        }
    };

    let timeout = timeout
        .map(timeout_from_secs)
        .transpose()?
        .unwrap_or(defaults.timeout);

    // The daemon owns instrument sessions when it is configured; ask it to
    // open (or reuse) this address instead of opening a second connection.
    #[cfg(unix)]
    if let Some(socket) = daemon_socket(daemon) {
        let mut client = omariglol_core::DaemonClient::connect(&socket).map_err(to_pyerr)?;
        client
            .open(address, Some(&kind.to_string()), port, timeout)
            .map_err(to_pyerr)?;
        return Ok(Instrument {
            link: Box::new(DaemonLink {
                client,
                address: address.to_string(),
            }),
            timeout,
        });
    }
    #[cfg(not(unix))]
    let _ = daemon;

    let device = Device::from_address(address, kind).map_err(to_pyerr)?;

    let mut target = Target::from_device(&device, kind).with_timeout(timeout);
    if let Some(port) = port {
        target = target.with_port(port);
    }

    let session = Session::open(target).map_err(to_pyerr)?;
    Ok(Instrument {
        link: Box::new(session),
        timeout,
    })
}

/// The daemon socket to use: the explicit argument, else `OMARIGLOL_DAEMON`.
/// An empty value disables the daemon.
#[cfg(unix)]
fn daemon_socket(requested: Option<&str>) -> Option<PathBuf> {
    match requested {
        Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
        Some(_) => None,
        None => std::env::var("OMARIGLOL_DAEMON")
            .ok()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from),
    }
}

/// Emit a named numeric sample, for live charts.
#[pyfunction]
fn sample(series: &str, value: f64) {
    context::emit(ScriptEvent::Sample {
        series: series.to_string(),
        value,
    });
}

/// Emit a human-readable status update.
#[pyfunction]
fn status(message: &str) {
    context::emit(ScriptEvent::Status {
        message: message.to_string(),
    });
}

/// Poll for cancellation and the wall-clock limit.
///
/// Long loops should call this so the script stays interruptible.
#[pyfunction]
fn checkpoint() -> PyResult<()> {
    context::checkpoint().map_err(script_err_to_py)
}

/// The working directory configured for the current run, if any.
#[pyfunction]
fn working_dir() -> Option<String> {
    context::defaults()
        .and_then(|defaults| defaults.working_dir)
        .map(|path| path.display().to_string())
}

/// Append-only CSV writer exposed to scripts.
#[pyclass]
pub struct CsvLogger {
    writer: BufWriter<File>,
    closed: bool,
}

#[pymethods]
impl CsvLogger {
    #[new]
    fn new(path: PathBuf, fields: Vec<String>) -> PyResult<Self> {
        let file = File::create(&path).map_err(|err| {
            PyRuntimeError::new_err(format!("could not create '{}': {err}", path.display()))
        })?;
        let mut writer = BufWriter::new(file);
        let header = fields
            .iter()
            .map(|field| csv_field(field))
            .collect::<Vec<_>>()
            .join(",");
        writeln!(writer, "{header}").map_err(io_pyerr)?;
        Ok(Self {
            writer,
            closed: false,
        })
    }

    /// Append one row. Values are stringified and CSV-escaped.
    #[pyo3(signature = (*values))]
    fn log(&mut self, py: Python<'_>, values: Vec<PyObject>) -> PyResult<()> {
        if self.closed {
            return Err(PyRuntimeError::new_err("CSV logger is closed"));
        }
        let mut cells = Vec::with_capacity(values.len());
        for value in values {
            let text = value.bind(py).str()?.to_string_lossy().into_owned();
            cells.push(csv_field(&text));
        }
        writeln!(self.writer, "{}", cells.join(",")).map_err(io_pyerr)?;
        Ok(())
    }

    /// Flush and close the file.
    fn close(&mut self) -> PyResult<()> {
        if !self.closed {
            self.writer.flush().map_err(io_pyerr)?;
            self.closed = true;
        }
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
        self.close()?;
        Ok(false)
    }
}

/// Wrap an I/O failure as a Python exception.
fn io_pyerr(err: std::io::Error) -> PyErr {
    PyRuntimeError::new_err(err.to_string())
}

/// Quote a CSV field when it contains a delimiter, quote or newline.
fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Which standard stream a write came from.
#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

/// A file-like object that forwards writes to the event sink.
///
/// Installed as `sys.stdout`/`sys.stderr` for the duration of a run, so
/// `print()` output streams back as [`ScriptEvent`]s before the script
/// finishes rather than being buffered until the end.
#[pyclass]
pub struct EventWriter {
    stream: Stream,
    text: String,
}

impl EventWriter {
    /// A writer that reports as stdout.
    pub fn stdout() -> Self {
        Self {
            stream: Stream::Stdout,
            text: String::new(),
        }
    }

    /// A writer that reports as stderr.
    pub fn stderr() -> Self {
        Self {
            stream: Stream::Stderr,
            text: String::new(),
        }
    }

    /// Everything written so far.
    pub fn text(&self) -> &str {
        &self.text
    }
}

#[pymethods]
impl EventWriter {
    fn write(&mut self, text: &str) -> usize {
        self.text.push_str(text);
        let event = match self.stream {
            Stream::Stdout => ScriptEvent::Stdout {
                text: text.to_string(),
            },
            Stream::Stderr => ScriptEvent::Stderr {
                text: text.to_string(),
            },
        };
        context::emit(event);
        text.len()
    }

    fn flush(&self) {}

    fn isatty(&self) -> bool {
        false
    }

    fn writable(&self) -> bool {
        true
    }
}

/// The `omariglol` Python module.
#[pymodule]
pub fn omariglol(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(connect, m)?)?;
    m.add_function(wrap_pyfunction!(sample, m)?)?;
    m.add_function(wrap_pyfunction!(status, m)?)?;
    m.add_function(wrap_pyfunction!(checkpoint, m)?)?;
    m.add_function(wrap_pyfunction!(working_dir, m)?)?;
    m.add_class::<Instrument>()?;
    m.add_class::<CsvLogger>()?;
    // The multi-instrument workspace API (concepts.md §5.2).
    crate::workspace::register(m)?;
    m.add("__version__", omariglol_core::VERSION)?;
    m.add("ScriptCancelled", m.py().get_type::<ScriptCancelled>())?;
    m.add("ScriptTimeout", m.py().get_type::<ScriptTimeout>())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timeout_from_secs_rejects_unrepresentable_values() {
        Python::with_gil(|_py| {
            assert_eq!(timeout_from_secs(-1.0).unwrap(), Duration::ZERO);
            assert_eq!(timeout_from_secs(f64::NAN).unwrap(), Duration::ZERO);
            assert_eq!(timeout_from_secs(1.5).unwrap(), Duration::from_millis(1500));
            assert!(timeout_from_secs(f64::INFINITY).is_err());
            assert!(timeout_from_secs(f64::MAX).is_err());
        });
    }

    /// `connect(..., daemon=socket)` must go through the daemon: two connects
    /// to one address share a single opened session, and the instrument
    /// methods proxy to it.
    #[cfg(unix)]
    #[test]
    fn test_connect_through_daemon_shares_a_session() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use omariglol_core::daemon::{Daemon, DaemonClient, DaemonSession, SessionOpener};

        struct FakeSession {
            id: String,
        }

        impl DaemonSession for FakeSession {
            fn identify(&mut self) -> omariglol_core::Result<String> {
                Ok(format!("FAKE,{}", self.id))
            }

            fn query(&mut self, command: &str) -> omariglol_core::Result<String> {
                Ok(format!("{}={command}", self.id))
            }

            fn query_raw(&mut self, command: &str) -> omariglol_core::Result<Vec<u8>> {
                Ok(format!("{}={command}", self.id).into_bytes())
            }

            fn write(&mut self, _command: &str) -> omariglol_core::Result<()> {
                Ok(())
            }

            fn set_timeout(&mut self, _timeout: Duration) -> omariglol_core::Result<()> {
                Ok(())
            }

            fn description(&self) -> String {
                format!("fake {}", self.id)
            }
        }

        #[derive(Default)]
        struct FakeOpener {
            opens: Arc<AtomicUsize>,
        }

        impl SessionOpener for FakeOpener {
            fn open(
                &self,
                address: &str,
                _transport: Option<&str>,
                _port: Option<u16>,
                _timeout: Duration,
            ) -> omariglol_core::Result<Box<dyn DaemonSession>> {
                self.opens.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(FakeSession {
                    id: address.to_string(),
                }))
            }
        }

        let path = std::env::temp_dir().join(format!(
            "omariglol-script-daemon-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let opens = Arc::new(AtomicUsize::new(0));
        let daemon = Daemon::bind(
            &path,
            Box::new(FakeOpener {
                opens: Arc::clone(&opens),
            }),
        )
        .expect("bind daemon");
        let handle = std::thread::spawn(move || daemon.run());
        let socket = path.to_str().expect("utf-8 socket path").to_string();

        Python::with_gil(|py| {
            let mut first =
                connect("192.168.1.50", None, None, None, Some(&socket)).expect("first connect");
            let mut second =
                connect("192.168.1.50", None, None, None, Some(&socket)).expect("second connect");
            // Both scripts share the daemon's one session.
            assert_eq!(opens.load(Ordering::SeqCst), 1);

            assert_eq!(first.idn().unwrap(), "FAKE,192.168.1.50");
            assert_eq!(second.query(":MEAS?").unwrap(), "192.168.1.50=:MEAS?");
            first.set_timeout(1.5).unwrap();
            assert_eq!(first.timeout(), 1.5);
            assert_eq!(
                first.query_raw(py, "wave?").unwrap().as_bytes(),
                b"192.168.1.50=wave?"
            );
            first.write(":RUN").unwrap();
            first.close().unwrap();
        });

        let mut client = DaemonClient::connect(&path).expect("control client");
        client.shutdown().expect("shutdown");
        handle.join().expect("daemon thread").expect("daemon run");
    }
}
