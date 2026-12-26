//! Headless daemon: one instrument connection shared by many clients.
//!
//! Opening a VXI-11 or USBTMC session per script is wasteful and, on USB, can
//! make two scripts fight over the same device. The daemon owns the sessions
//! instead: clients ask it to `open` an address once, then `query`/`write`
//! through it, and every client asking for the same address shares the same
//! session (serialized by a per-session lock so the wire never interleaves).
//!
//! Transport is a Unix socket carrying newline-delimited JSON: one [`Request`]
//! per line, one [`Response`] per line. The socket path defaults to
//! `$XDG_RUNTIME_DIR/riglol.sock`, falling back to
//! `~/.config/omariglol/daemon.sock`.
//!
//! The instrument side sits behind [`SessionOpener`], so the broker is tested
//! against a fake backend without hardware:
//!
//! ```no_run
//! use omariglol_core::daemon::{Daemon, DaemonClient, InstrumentOpener};
//! use std::time::Duration;
//!
//! let path = omariglol_core::daemon::default_socket_path();
//! let daemon = Daemon::bind(&path, Box::new(InstrumentOpener))?;
//! std::thread::spawn(move || daemon.run());
//! let mut client = DaemonClient::connect(&path)?;
//! client.open("192.168.1.50", None, None, Duration::from_secs(3))?;
//! println!("{}", client.query("192.168.1.50", "*IDN?")?);
//! # Ok::<(), omariglol_core::Error>(())
//! ```

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::device::{Device, Target, Transport};
use crate::error::{Error, Result};
use crate::transport::Session;

/// Default request timeout in seconds.
fn default_timeout() -> f64 {
    3.0
}

/// Where the daemon listens by default.
///
/// `$XDG_RUNTIME_DIR` is per-user and cleaned up at logout, which is exactly
/// what a socket wants; without it, the config directory is the fallback.
pub fn default_socket_path() -> PathBuf {
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
        if !runtime.is_empty() {
            return PathBuf::from(runtime).join("riglol.sock");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config/omariglol/daemon.sock");
    }
    PathBuf::from("riglol.sock")
}

/// One JSON request line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Open (or reuse) the session for `address`.
    Open {
        address: String,
        /// `auto` (default), `vxi11`, `raw` or `usb`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        #[serde(default = "default_timeout")]
        timeout: f64,
    },
    /// Send a query and return its response as text.
    Query { address: String, command: String },
    /// Identify the session's instrument (`*IDN?`).
    Identify { address: String },
    /// Send a query and return its response bytes (hex-encoded on the wire).
    QueryRaw { address: String, command: String },
    /// Send a command without reading a response.
    Write { address: String, command: String },
    /// Change a session's timeout.
    Timeout { address: String, timeout: f64 },
    /// List the open sessions.
    List,
    /// Close one session.
    Close { address: String },
    /// Stop the daemon after this response.
    Shutdown,
}

/// One JSON response line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    /// Whether the request succeeded.
    pub ok: bool,
    /// Error text when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Text result (`query`, `identify`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// Hex-encoded bytes (`query_raw`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_hex: Option<String>,
    /// Open sessions (`list`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<SessionInfo>>,
    /// A human note (`open`, `close`, `write`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Response {
    fn ok() -> Self {
        Response {
            ok: true,
            error: None,
            data: None,
            data_hex: None,
            sessions: None,
            message: None,
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Response {
            ok: false,
            error: Some(message.into()),
            ..Response::ok()
        }
    }

    fn message(message: impl Into<String>) -> Self {
        Response {
            message: Some(message.into()),
            ..Response::ok()
        }
    }

    fn data(data: impl Into<String>) -> Self {
        Response {
            data: Some(data.into()),
            ..Response::ok()
        }
    }

    fn raw(bytes: &[u8]) -> Self {
        Response {
            data_hex: Some(hex_encode(bytes)),
            ..Response::ok()
        }
    }

    fn sessions(sessions: Vec<SessionInfo>) -> Self {
        Response {
            sessions: Some(sessions),
            ..Response::ok()
        }
    }
}

/// A session the daemon holds open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// The address the client opened it with.
    pub address: String,
    /// The underlying transport's description.
    pub description: String,
}

/// A live instrument connection the daemon can share.
///
/// The trait is the seam that lets the broker be tested without hardware;
/// [`InstrumentSession`] is the production implementation over [`Session`].
pub trait DaemonSession: Send {
    /// `*IDN?`.
    fn identify(&mut self) -> Result<String>;
    /// A text query.
    fn query(&mut self, command: &str) -> Result<String>;
    /// A query whose response may be binary.
    fn query_raw(&mut self, command: &str) -> Result<Vec<u8>>;
    /// A command with no response.
    fn write(&mut self, command: &str) -> Result<()>;
    /// Adjust the timeout for later operations.
    fn set_timeout(&mut self, timeout: Duration) -> Result<()>;
    /// Human description of the connection.
    fn description(&self) -> String;
}

/// Opens [`DaemonSession`]s for addresses the daemon does not hold yet.
pub trait SessionOpener: Send + Sync {
    /// Open a session for `address`.
    fn open(
        &self,
        address: &str,
        transport: Option<&str>,
        port: Option<u16>,
        timeout: Duration,
    ) -> Result<Box<dyn DaemonSession>>;
}

/// The production opener: real SCPI sessions over VXI-11, raw TCP or USBTMC.
#[derive(Debug, Default)]
pub struct InstrumentOpener;

impl SessionOpener for InstrumentOpener {
    fn open(
        &self,
        address: &str,
        transport_hint: Option<&str>,
        port: Option<u16>,
        timeout: Duration,
    ) -> Result<Box<dyn DaemonSession>> {
        let transport = parse_transport(address, transport_hint)?;
        let device = Device::from_address(address, transport)?;
        let mut target = Target::from_device(&device, transport).with_timeout(timeout);
        if let Some(port) = port {
            target = target.with_port(port);
        }
        Ok(Box::new(InstrumentSession {
            session: Session::open(target)?,
        }))
    }
}

/// Resolve a transport hint the way the CLI does: `usb:` wins by prefix,
/// otherwise VXI-11 unless the client asks for raw or USB.
fn parse_transport(address: &str, hint: Option<&str>) -> Result<Transport> {
    match hint.unwrap_or("auto") {
        "auto" => Ok(if address.starts_with("usb:") {
            Transport::Usb
        } else {
            Transport::Vxi11
        }),
        "vxi11" => Ok(Transport::Vxi11),
        "raw" => Ok(Transport::Raw),
        "hislip" => Ok(Transport::HiSlip),
        "usb" => Ok(Transport::Usb),
        other => Err(Error::Addr(format!(
            "unknown transport '{other}' (expected auto, vxi11, raw, hislip or usb)"
        ))),
    }
}

/// A [`DaemonSession`] backed by a real [`Session`].
pub struct InstrumentSession {
    session: Session,
}

impl DaemonSession for InstrumentSession {
    fn identify(&mut self) -> Result<String> {
        self.session.identify()
    }

    fn query(&mut self, command: &str) -> Result<String> {
        self.session.query(command)
    }

    fn query_raw(&mut self, command: &str) -> Result<Vec<u8>> {
        self.session.query_raw(command)
    }

    fn write(&mut self, command: &str) -> Result<()> {
        self.session.send(command)
    }

    fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.session.set_timeout(timeout)
    }

    fn description(&self) -> String {
        self.session.description()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in one client must not take the daemon down with it.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One shared, lock-guarded instrument session.
type SharedSession = Arc<Mutex<Box<dyn DaemonSession>>>;

/// The daemon's open sessions, keyed by address.
type SessionMap = Mutex<HashMap<String, SharedSession>>;

/// Shared sessions plus the opener, serving requests from any connection.
struct Broker {
    opener: Box<dyn SessionOpener>,
    sessions: SessionMap,
}

impl Broker {
    fn new(opener: Box<dyn SessionOpener>) -> Self {
        Self {
            opener,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Serve one request, turning any error into an `ok: false` response.
    fn handle(&self, request: Request) -> Response {
        match self.dispatch(request) {
            Ok(response) => response,
            Err(error) => Response::error(error.to_string()),
        }
    }

    fn dispatch(&self, request: Request) -> Result<Response> {
        match request {
            Request::Open {
                address,
                transport,
                port,
                timeout,
            } => {
                // Do not hold the map lock across a blocking connect: a slow
                // instrument must not stall every other address. Build the
                // session first, then take the lock just long enough to insert.
                if lock(&self.sessions).contains_key(&address) {
                    return Ok(Response::message(format!("opened {address}")));
                }
                let session = self.opener.open(
                    &address,
                    transport.as_deref(),
                    port,
                    Duration::from_secs_f64(timeout.max(0.0)),
                )?;
                let mut sessions = lock(&self.sessions);
                // Another thread may have opened the same address while this
                // one was connecting; keep its session and drop ours.
                if !sessions.contains_key(&address) {
                    sessions.insert(address.clone(), Arc::new(Mutex::new(session)));
                }
                Ok(Response::message(format!("opened {address}")))
            }
            Request::Query { address, command } => {
                let session = self.session(&address)?;
                let mut session = lock(&session);
                Ok(Response::data(session.query(&command)?))
            }
            Request::Identify { address } => {
                let session = self.session(&address)?;
                let mut session = lock(&session);
                Ok(Response::data(session.identify()?))
            }
            Request::QueryRaw { address, command } => {
                let session = self.session(&address)?;
                let mut session = lock(&session);
                Ok(Response::raw(&session.query_raw(&command)?))
            }
            Request::Write { address, command } => {
                let session = self.session(&address)?;
                let mut session = lock(&session);
                session.write(&command)?;
                Ok(Response::message("written"))
            }
            Request::Timeout { address, timeout } => {
                let session = self.session(&address)?;
                let mut session = lock(&session);
                session.set_timeout(Duration::from_secs_f64(timeout.max(0.0)))?;
                Ok(Response::message(format!("timeout {timeout}s")))
            }
            Request::List => {
                // Copy the handles out first, so the map lock is never held
                // while a session lock is taken.
                let handles: Vec<(String, SharedSession)> = lock(&self.sessions)
                    .iter()
                    .map(|(address, session)| (address.clone(), Arc::clone(session)))
                    .collect();
                let mut infos = Vec::with_capacity(handles.len());
                for (address, session) in handles {
                    let description = lock(&session).description();
                    infos.push(SessionInfo {
                        address,
                        description,
                    });
                }
                infos.sort_by(|a, b| a.address.cmp(&b.address));
                Ok(Response::sessions(infos))
            }
            Request::Close { address } => {
                let removed = lock(&self.sessions).remove(&address);
                Ok(match removed {
                    Some(_) => Response::message(format!("closed {address}")),
                    None => Response::message(format!("'{address}' was not open")),
                })
            }
            Request::Shutdown => Ok(Response::message("shutting down")),
        }
    }

    /// The shared handle for an open address.
    fn session(&self, address: &str) -> Result<SharedSession> {
        lock(&self.sessions).get(address).cloned().ok_or_else(|| {
            Error::Other(format!(
                "instrument '{address}' is not open; send an open request first"
            ))
        })
    }
}

/// The listening daemon.
pub struct Daemon {
    path: PathBuf,
    listener: UnixListener,
    broker: Arc<Broker>,
    shutdown: Arc<AtomicBool>,
}

impl Daemon {
    /// Bind the socket and prepare to serve.
    ///
    /// A stale socket left by a crashed daemon is replaced; a live one is an
    /// error, so two daemons never fight over the same path.
    pub fn bind(path: impl Into<PathBuf>, opener: Box<dyn SessionOpener>) -> Result<Self> {
        let path = path.into();
        if path.exists() {
            match UnixStream::connect(&path) {
                Ok(_) => {
                    return Err(Error::Other(format!(
                        "a daemon is already listening on {}",
                        path.display()
                    )));
                }
                Err(_) => {
                    // Stale: nobody is accepting on it.
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            path,
            listener,
            broker: Arc::new(Broker::new(opener)),
            shutdown: Arc::new(AtomicBool::new(false)),
        })
    }

    /// The socket this daemon listens on.
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// Serve connections until a client asks the daemon to shut down.
    ///
    /// Each connection gets its own thread, so a script holding one open does
    /// not block another; the per-session lock keeps instrument traffic
    /// serialized.
    pub fn run(&self) -> Result<()> {
        while !self.shutdown.load(Ordering::SeqCst) {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let broker = Arc::clone(&self.broker);
                    let shutdown = Arc::clone(&self.shutdown);
                    std::thread::spawn(move || {
                        let _ = handle_connection(&broker, stream, &shutdown);
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Serve exactly one connection, for tests and one-shot use.
    pub fn serve_once(&self) -> Result<()> {
        let stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error.into()),
            }
        };
        handle_connection(&self.broker, stream, &self.shutdown)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // Leave no stale socket behind.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Read request lines from one client until it disconnects or asks to shut
/// down, answering each.
fn handle_connection(broker: &Broker, stream: UnixStream, shutdown: &AtomicBool) -> Result<()> {
    let reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                reply(
                    &mut writer,
                    &Response::error(format!("bad request: {error}")),
                )?;
                continue;
            }
        };
        let stop = matches!(request, Request::Shutdown);
        reply(&mut writer, &broker.handle(request))?;
        if stop {
            shutdown.store(true, Ordering::SeqCst);
            break;
        }
    }
    Ok(())
}

fn reply(writer: &mut UnixStream, response: &Response) -> Result<()> {
    let line = serde_json::to_string(response)
        .map_err(|error| Error::Other(format!("cannot encode response: {error}")))?;
    writeln!(writer, "{line}")?;
    writer.flush()?;
    Ok(())
}

/// A client for a running daemon.
pub struct DaemonClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl DaemonClient {
    /// Connect to a daemon's socket.
    pub fn connect(path: impl AsRef<Path>) -> Result<Self> {
        let stream = UnixStream::connect(path)?;
        // Never hang a caller (or a test) on a daemon that stopped answering.
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Self { stream, reader })
    }

    /// Send one request and wait for its response.
    pub fn call(&mut self, request: &Request) -> Result<Response> {
        let line = serde_json::to_string(request)
            .map_err(|error| Error::Other(format!("cannot encode request: {error}")))?;
        writeln!(self.stream, "{line}")?;
        self.stream.flush()?;
        let mut reply = String::new();
        self.reader.read_line(&mut reply)?;
        if reply.is_empty() {
            return Err(Error::Other("the daemon closed the connection".to_string()));
        }
        let response: Response = serde_json::from_str(&reply)
            .map_err(|error| Error::Malformed(format!("bad daemon response: {error}")))?;
        if !response.ok {
            return Err(Error::Other(
                response
                    .error
                    .clone()
                    .unwrap_or_else(|| "the daemon reported an error".to_string()),
            ));
        }
        Ok(response)
    }

    /// Open or reuse the session for `address`.
    pub fn open(
        &mut self,
        address: &str,
        transport: Option<&str>,
        port: Option<u16>,
        timeout: Duration,
    ) -> Result<Response> {
        self.call(&Request::Open {
            address: address.to_string(),
            transport: transport.map(str::to_string),
            port,
            timeout: timeout.as_secs_f64(),
        })
    }

    /// A text query.
    pub fn query(&mut self, address: &str, command: &str) -> Result<String> {
        Ok(self
            .call(&Request::Query {
                address: address.to_string(),
                command: command.to_string(),
            })?
            .data
            .unwrap_or_default())
    }

    /// `*IDN?` for a session.
    pub fn identify(&mut self, address: &str) -> Result<String> {
        Ok(self
            .call(&Request::Identify {
                address: address.to_string(),
            })?
            .data
            .unwrap_or_default())
    }

    /// A query with a possibly binary response.
    pub fn query_raw(&mut self, address: &str, command: &str) -> Result<Vec<u8>> {
        let response = self.call(&Request::QueryRaw {
            address: address.to_string(),
            command: command.to_string(),
        })?;
        from_hex(response.data_hex.as_deref().unwrap_or_default())
    }

    /// A command with no response.
    pub fn write(&mut self, address: &str, command: &str) -> Result<()> {
        self.call(&Request::Write {
            address: address.to_string(),
            command: command.to_string(),
        })?;
        Ok(())
    }

    /// Change a session's timeout.
    pub fn set_timeout(&mut self, address: &str, timeout: Duration) -> Result<()> {
        self.call(&Request::Timeout {
            address: address.to_string(),
            timeout: timeout.as_secs_f64(),
        })?;
        Ok(())
    }

    /// The sessions the daemon holds open.
    pub fn list(&mut self) -> Result<Vec<SessionInfo>> {
        Ok(self.call(&Request::List)?.sessions.unwrap_or_default())
    }

    /// Close one session, returning the daemon's note.
    pub fn close(&mut self, address: &str) -> Result<String> {
        Ok(self
            .call(&Request::Close {
                address: address.to_string(),
            })?
            .message
            .unwrap_or_default())
    }

    /// Ask the daemon to stop.
    pub fn shutdown(&mut self) -> Result<()> {
        self.call(&Request::Shutdown)?;
        Ok(())
    }
}

/// Encode bytes as compact lowercase hex (no separators).
fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Decode the hex the daemon uses for byte payloads.
///
/// Whitespace is ignored, so both the compact form this module emits and the
/// space-separated form `riglol scpi --hex` prints are accepted.
fn from_hex(text: &str) -> Result<Vec<u8>> {
    let compact: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let bytes = compact.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(Error::Malformed(format!(
            "odd-length hex payload: {text:?}"
        )));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| Error::Malformed(format!("bad hex payload: {text:?}")))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| Error::Malformed(format!("bad hex payload: {text:?}")))?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    // ---- fake instrument backend -----------------------------------------

    struct FakeSession {
        id: String,
        timeout: Duration,
    }

    impl DaemonSession for FakeSession {
        fn identify(&mut self) -> Result<String> {
            Ok(format!("FAKE,{}", self.id))
        }

        fn query(&mut self, command: &str) -> Result<String> {
            Ok(format!(
                "{}:{}:{:.3}",
                self.id,
                command,
                self.timeout.as_secs_f64()
            ))
        }

        fn query_raw(&mut self, command: &str) -> Result<Vec<u8>> {
            Ok(format!("{}:{command}", self.id).into_bytes())
        }

        fn write(&mut self, _command: &str) -> Result<()> {
            Ok(())
        }

        fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
            self.timeout = timeout;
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
            timeout: Duration,
        ) -> Result<Box<dyn DaemonSession>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeSession {
                id: address.to_string(),
                timeout,
            }))
        }
    }

    fn socket_path(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "omariglol-daemon-{tag}-{}-{unique}.sock",
            std::process::id()
        ))
    }

    fn fake_daemon(path: &Path) -> (Daemon, Arc<AtomicUsize>) {
        let opens = Arc::new(AtomicUsize::new(0));
        let daemon = Daemon::bind(
            path,
            Box::new(FakeOpener {
                opens: Arc::clone(&opens),
            }),
        )
        .expect("bind");
        (daemon, opens)
    }

    #[test]
    fn test_request_round_trip_json() {
        let request = Request::Open {
            address: "192.168.1.50".to_string(),
            transport: Some("raw".to_string()),
            port: Some(5555),
            timeout: 3.0,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"op\":\"open\""));
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), request);

        let response = Response::raw(&[0x00, 0xFF, 0x10]);
        let json = serde_json::to_string(&response).unwrap();
        assert_eq!(json, r#"{"ok":true,"data_hex":"00ff10"}"#);
        assert_eq!(from_hex("00ff10").unwrap(), vec![0x00, 0xFF, 0x10]);
        // The spaced form `scpi --hex` prints is accepted too.
        assert_eq!(from_hex("00 ff 10").unwrap(), vec![0x00, 0xFF, 0x10]);
        assert!(from_hex("abc").is_err());
        assert!(from_hex("zz").is_err());
    }

    #[test]
    fn test_shared_session_round_trip() {
        let path = socket_path("roundtrip");
        let (daemon, opens) = fake_daemon(&path);
        let handle = std::thread::spawn(move || daemon.serve_once());

        let mut client = DaemonClient::connect(&path).expect("connect");
        client
            .open("192.168.1.50", None, None, Duration::from_secs(2))
            .unwrap();
        // A second open of the same address reuses the session.
        client
            .open("192.168.1.50", None, None, Duration::from_secs(2))
            .unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 1);

        // Query carries the timeout from open.
        let reply = client.query("192.168.1.50", "*IDN?").unwrap();
        assert!(reply.starts_with("192.168.1.50:*IDN?:2.000"), "{reply}");
        // Raw responses survive the hex round trip.
        assert_eq!(
            client.query_raw("192.168.1.50", "wave?").unwrap(),
            b"192.168.1.50:wave?"
        );
        client.write("192.168.1.50", ":RUN").unwrap();
        client
            .set_timeout("192.168.1.50", Duration::from_millis(500))
            .unwrap();
        let reply = client.query("192.168.1.50", "x").unwrap();
        assert!(reply.ends_with(":0.500"), "{reply}");

        let sessions = client.list().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].address, "192.168.1.50");
        assert_eq!(sessions[0].description, "fake 192.168.1.50");

        client.close("192.168.1.50").unwrap();
        assert!(client.list().unwrap().is_empty());
        // A closed address cannot be queried.
        assert!(client.query("192.168.1.50", "*IDN?").is_err());

        client.shutdown().unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn test_query_before_open_is_an_error() {
        let path = socket_path("notopen");
        let (daemon, _) = fake_daemon(&path);
        let handle = std::thread::spawn(move || daemon.serve_once());

        let mut client = DaemonClient::connect(&path).unwrap();
        let error = client.query("10.0.0.1", "*IDN?").unwrap_err().to_string();
        assert!(error.contains("not open"), "{error}");
        client.shutdown().unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn test_bad_request_line_is_reported() {
        let path = socket_path("badjson");
        let (daemon, _) = fake_daemon(&path);
        let handle = std::thread::spawn(move || daemon.serve_once());

        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(b"not json\n").unwrap();
        stream.flush().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.contains("bad request"), "{line}");
        // Both client-side handles must close, or the server waits for more
        // input forever.
        drop(reader);
        drop(stream);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn test_stale_socket_is_replaced() {
        let path = socket_path("stale");
        // Simulate a crashed daemon: the file exists but nothing listens.
        {
            let listener = UnixListener::bind(&path).unwrap();
            drop(listener);
        }
        assert!(path.exists());
        let (daemon, _) = fake_daemon(&path);
        assert_eq!(daemon.socket_path(), path);
        drop(daemon);
        assert!(!path.exists(), "drop cleans up the socket");
    }

    #[test]
    fn test_live_socket_is_refused() {
        let path = socket_path("live");
        let (daemon, _) = fake_daemon(&path);
        // Bound but not accepting: connect succeeds through the backlog, so
        // the second bind must refuse rather than steal the path.
        match Daemon::bind(
            &path,
            Box::new(FakeOpener {
                opens: Arc::new(AtomicUsize::new(0)),
            }),
        ) {
            Ok(_) => panic!("a live socket must not be replaced"),
            Err(error) => assert!(error.to_string().contains("already listening"), "{error}"),
        }
        drop(daemon);
    }
}
