//! VXI-11 client: the ONC RPC `device_core` channel that `lxi scpi` uses by
//! default.
//!
//! Flow: resolve the `DEVICE_CORE` program through the portmapper on port 111,
//! `create_link` to obtain a link id, then `device_write` / `device_read` pairs.

use std::io::Read;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use super::ScpiTransport;
use super::rpc::{self, IPPROTO_TCP, RpcClient, Xdr, XdrReader};
use crate::device::Target;
use crate::error::{Error, Result, vxi11_error_name};

/// VXI-11 `DEVICE_CORE` program number.
pub const DEVICE_CORE: u32 = 0x0006_07AF;
/// VXI-11 `DEVICE_CORE` version.
pub const DEVICE_CORE_VERSION: u32 = 1;
/// VXI-11 `DEVICE_ASYNC` program number: the abort channel.
pub const DEVICE_ASYNC: u32 = 0x0006_07B0;
/// VXI-11 `DEVICE_ASYNC` version.
pub const DEVICE_ASYNC_VERSION: u32 = 1;
/// `device_abort` procedure number on the abort channel.
pub const PROC_DEVICE_ABORT: u32 = 1;

// Procedure numbers from the VXI-11 specification.
pub const PROC_CREATE_LINK: u32 = 10;
pub const PROC_DEVICE_WRITE: u32 = 11;
pub const PROC_DEVICE_READ: u32 = 12;
pub const PROC_DEVICE_READSTB: u32 = 13;
pub const PROC_DEVICE_TRIGGER: u32 = 14;
pub const PROC_DEVICE_CLEAR: u32 = 15;
pub const PROC_DEVICE_REMOTE: u32 = 16;
pub const PROC_DEVICE_LOCAL: u32 = 17;
pub const PROC_DEVICE_LOCK: u32 = 18;
pub const PROC_DEVICE_UNLOCK: u32 = 19;
pub const PROC_DEVICE_ENABLE_SRQ: u32 = 20;
pub const PROC_DEVICE_DOCMD: u32 = 22;
pub const PROC_DESTROY_LINK: u32 = 23;
pub const PROC_CREATE_INTR_CHAN: u32 = 25;
pub const PROC_DESTROY_INTR_CHAN: u32 = 26;

// `Device_Flags` bits.
pub const FLAG_WAIT_LOCK: i32 = 1;
pub const FLAG_END: i32 = 8;
pub const FLAG_TERMCHRSET: i32 = 128;

// `Device_ReadResp.reason` values.
pub const REASON_REQCNT: i32 = 1;
pub const REASON_CHR: i32 = 2;
pub const REASON_END: i32 = 4;

/// The default per-request read size, matching liblxi.
pub const DEFAULT_READ_SIZE: u32 = 1024 * 128;

/// The client id presented in `create_link`; liblxi uses 0.
const CLIENT_ID: i32 = 0;

/// The SCPI terminator: commands are newline-terminated and responses are read
/// up to a newline.
const TERMINATOR: u8 = b'\n';

/// Convert a [`Duration`] to the millisecond count VXI-11 timeouts use,
/// saturating rather than wrapping.
fn timeout_ms(timeout: Duration) -> u32 {
    let ms = timeout.as_millis();
    if ms > u32::MAX as u128 {
        u32::MAX
    } else {
        ms as u32
    }
}

// ---------------------------------------------------------------------------
// Request encoders
//
// Each procedure's arguments are encoded by a small pure function so the wire
// format can be unit-tested without a live instrument.
// ---------------------------------------------------------------------------

/// `Create_LinkParms { clientId, lockDevice, lock_timeout, device }`.
fn encode_create_link(device: &str) -> Vec<u8> {
    let mut x = Xdr::new();
    x.i32(CLIENT_ID);
    x.bool(false);
    x.u32(0); // lock_timeout
    x.string(device);
    x.into_bytes()
}

/// `Device_WriteParms { lid, io_timeout, lock_timeout, flags, data }`.
fn encode_device_write(lid: i32, io_timeout: u32, flags: i32, data: &[u8]) -> Vec<u8> {
    let mut x = Xdr::new();
    x.i32(lid);
    x.u32(io_timeout);
    x.u32(0); // lock_timeout
    x.i32(flags);
    x.opaque(data);
    x.into_bytes()
}

/// `Device_ReadParms { lid, requestSize, io_timeout, lock_timeout, flags, termChar }`.
fn encode_device_read(
    lid: i32,
    request_size: u32,
    io_timeout: u32,
    flags: i32,
    term_char: i32,
) -> Vec<u8> {
    let mut x = Xdr::new();
    x.i32(lid);
    x.u32(request_size);
    x.u32(io_timeout);
    x.u32(0); // lock_timeout
    x.i32(flags);
    x.i32(term_char);
    x.into_bytes()
}

/// `Device_GenericParms { lid, flags, lock_timeout, io_timeout }`.
///
/// Shared by `device_readstb`, `device_trigger`, `device_clear` and
/// `device_local`.
fn encode_generic(lid: i32, flags: i32, lock_timeout: u32, io_timeout: u32) -> Vec<u8> {
    let mut x = Xdr::new();
    x.i32(lid);
    x.i32(flags);
    x.u32(lock_timeout);
    x.u32(io_timeout);
    x.into_bytes()
}

/// `Device_LockParms { lid, flags, lock_timeout }`.
fn encode_lock(lid: i32, flags: i32, lock_timeout: u32) -> Vec<u8> {
    let mut x = Xdr::new();
    x.i32(lid);
    x.i32(flags);
    x.u32(lock_timeout);
    x.into_bytes()
}

/// `Device_Link { lid }`, used by `device_unlock` and `destroy_link`.
fn encode_link(lid: i32) -> Vec<u8> {
    let mut x = Xdr::new();
    x.i32(lid);
    x.into_bytes()
}

/// `Device_RemoteParms { lid, func }` where `func` is a `Device_RemoteFunc`.
///
/// The interrupt channel is managed separately by
/// [`Vxi11Transport::subscribe_srq`], so this remote function is all zeroes
/// with the TCP address family, matching liblxi.
fn encode_remote(lid: i32) -> Vec<u8> {
    let mut x = Xdr::new();
    x.i32(lid);
    x.u32(0); // hostAddr
    x.u32(0); // hostPort
    x.u32(0); // progNum
    x.u32(0); // progVers
    x.i32(0); // progFamily = DEVICE_TCP
    x.into_bytes()
}

// ---------------------------------------------------------------------------
// LXI events (status byte + standard event register)
// ---------------------------------------------------------------------------

/// Why an instrument requested service, decoded from the standard event
/// register (IEEE 488.2 `*ESR?`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LxiEventReason {
    /// The last command's operation completed.
    OperationComplete,
    /// A query produced an error.
    QueryError,
    /// A device-dependent error.
    DeviceError,
    /// A command could not execute.
    ExecutionError,
    /// A command was malformed.
    CommandError,
    /// The user pressed a local key.
    UserRequest,
    /// Power was cycled since the last read.
    PowerOn,
}

impl LxiEventReason {
    /// The `*ESR?` bit this reason comes from.
    pub fn mask(&self) -> u8 {
        match self {
            LxiEventReason::OperationComplete => 0x01,
            LxiEventReason::QueryError => 0x04,
            LxiEventReason::DeviceError => 0x08,
            LxiEventReason::ExecutionError => 0x10,
            LxiEventReason::CommandError => 0x20,
            LxiEventReason::UserRequest => 0x40,
            LxiEventReason::PowerOn => 0x80,
        }
    }

    /// A human label.
    pub fn label(&self) -> &'static str {
        match self {
            LxiEventReason::OperationComplete => "operation complete",
            LxiEventReason::QueryError => "query error",
            LxiEventReason::DeviceError => "device error",
            LxiEventReason::ExecutionError => "execution error",
            LxiEventReason::CommandError => "command error",
            LxiEventReason::UserRequest => "user request",
            LxiEventReason::PowerOn => "power on",
        }
    }

    /// Every reason whose bit is set in `standard_event`, in bit order.
    pub fn decode(standard_event: u8) -> Vec<LxiEventReason> {
        [
            LxiEventReason::OperationComplete,
            LxiEventReason::QueryError,
            LxiEventReason::DeviceError,
            LxiEventReason::ExecutionError,
            LxiEventReason::CommandError,
            LxiEventReason::UserRequest,
            LxiEventReason::PowerOn,
        ]
        .into_iter()
        .filter(|reason| standard_event & reason.mask() != 0)
        .collect()
    }
}

/// One service request, with the registers that explain it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LxiEvent {
    /// The IEEE 488.2 status byte (`device_readstb`).
    pub status_byte: u8,
    /// The standard event register read with `*ESR?` (cleared by the read),
    /// or 0 when the event summary bit was not set.
    pub standard_event: u8,
}

impl LxiEvent {
    /// Status-byte bit 6: the instrument is requesting service (RQS/MSS).
    pub fn service_requested(&self) -> bool {
        self.status_byte & 0x40 != 0
    }

    /// Status-byte bit 5: a standard event is pending.
    pub fn event_summary(&self) -> bool {
        self.status_byte & 0x20 != 0
    }

    /// Status-byte bit 4: a response is waiting to be read.
    pub fn message_available(&self) -> bool {
        self.status_byte & 0x10 != 0
    }

    /// The decoded standard-event reasons.
    pub fn reasons(&self) -> Vec<LxiEventReason> {
        LxiEventReason::decode(self.standard_event)
    }
}

// ---------------------------------------------------------------------------
// Interrupt channel (service requests)
// ---------------------------------------------------------------------------

/// VXI-11 `DEVICE_INTR` program number: the interrupt channel.
pub const DEVICE_INTR: u32 = 0x0006_07B1;
/// VXI-11 `DEVICE_INTR` version.
pub const DEVICE_INTR_VERSION: u32 = 1;
/// `device_intr_srq` procedure number.
pub const PROC_DEVICE_INTR_SRQ: u32 = 30;
/// `Device_AddrFamily::DEVICE_TCP`, the only family this client advertises.
pub const ADDR_FAMILY_TCP: u32 = 0;

/// The largest interrupt RPC record accepted, so a bad length cannot exhaust
/// memory.
const MAX_INTR_RECORD: usize = 64 * 1024;

/// `Device_RemoteFunc { hostAddr, hostPort, progNum, progVers, progFamily }`
/// for `create_intr_chan`.
fn encode_create_intr_chan(host_addr: u32, host_port: u16) -> Vec<u8> {
    let mut x = Xdr::new();
    x.u32(host_addr);
    x.u32(u32::from(host_port));
    x.u32(DEVICE_INTR);
    x.u32(DEVICE_INTR_VERSION);
    x.u32(ADDR_FAMILY_TCP);
    x.into_bytes()
}

/// `Device_EnableSrqParms { lid, enable, handle }`.
fn encode_enable_srq(lid: i32, enable: bool, handle: &[u8]) -> Vec<u8> {
    let mut x = Xdr::new();
    x.i32(lid);
    x.bool(enable);
    x.opaque(handle);
    x.into_bytes()
}

/// One `device_intr_srq` call the instrument sent on the interrupt channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptCall {
    /// RPC transaction id.
    pub xid: u32,
    /// Program number (must be [`DEVICE_INTR`]).
    pub prog: u32,
    /// Program version.
    pub vers: u32,
    /// Procedure number (must be [`PROC_DEVICE_INTR_SRQ`]).
    pub proc: u32,
    /// The handle echoed from `device_enable_srq`.
    pub handle: Vec<u8>,
}

/// Parse an ONC RPC CALL for `device_intr_srq`.
pub fn parse_interrupt_call(body: &[u8]) -> Result<InterruptCall> {
    let mut reader = XdrReader::new(body);
    let xid = reader.u32()?;
    let message_type = reader.u32()?;
    if message_type != rpc::RPC_CALL {
        return Err(Error::Malformed(format!(
            "interrupt RPC is not a CALL (message type {message_type})"
        )));
    }
    let rpc_version = reader.u32()?;
    if rpc_version != rpc::RPC_VERSION {
        return Err(Error::Malformed(format!(
            "interrupt RPC version {rpc_version} is not {}",
            rpc::RPC_VERSION
        )));
    }
    let prog = reader.u32()?;
    let vers = reader.u32()?;
    let proc = reader.u32()?;
    reader.skip_auth()?; // credentials
    reader.skip_auth()?; // verifier
    let handle = reader.opaque()?.to_vec();
    Ok(InterruptCall {
        xid,
        prog,
        vers,
        proc,
        handle,
    })
}

/// Read one RPC record (possibly fragmented) from the interrupt connection.
fn read_record(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut marker = [0u8; 4];
        stream.read_exact(&mut marker)?;
        let raw = u32::from_be_bytes(marker);
        let last = raw & 0x8000_0000 != 0;
        let len = (raw & 0x7FFF_FFFF) as usize;
        if len > MAX_INTR_RECORD {
            return Err(Error::Malformed(format!(
                "interrupt RPC record of {len} bytes exceeds the {MAX_INTR_RECORD}-byte maximum"
            )));
        }
        let start = body.len();
        body.resize(start + len, 0);
        stream.read_exact(&mut body[start..])?;
        if last {
            return Ok(body);
        }
    }
}

/// Accept a connection until `deadline`, or report that none came.
fn accept_until(listener: &TcpListener, deadline: Instant) -> Result<Option<TcpStream>> {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(Some(stream));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(None);
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(20)));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// The client side of a VXI-11 interrupt channel.
///
/// VXI-11 reverses the usual roles for interrupts: the *client* listens and
/// the instrument connects back and sends a one-way `device_intr_srq` RPC.
/// [`Vxi11Transport::subscribe_srq`] advertises this listener with
/// `create_intr_chan` and enables it with `device_enable_srq`.
pub struct InterruptChannel {
    listener: TcpListener,
    stream: Option<TcpStream>,
    handle: Vec<u8>,
}

impl InterruptChannel {
    /// Bind an interrupt listener that expects `handle` back on each SRQ.
    pub fn bind(handle: impl Into<Vec<u8>>) -> Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            stream: None,
            handle: handle.into(),
        })
    }

    /// The port to advertise in `create_intr_chan`.
    pub fn port(&self) -> Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }

    /// The handle passed back by the instrument.
    pub fn handle(&self) -> &[u8] {
        &self.handle
    }

    /// Wait up to `timeout` for the next service request.
    ///
    /// Returns `Ok(true)` when `device_intr_srq` arrived with the expected
    /// handle and `Ok(false)` on timeout. The one-way RPC gets no reply, per
    /// the specification.
    pub fn wait(&mut self, timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        if self.stream.is_none() {
            let Some(stream) = accept_until(&self.listener, deadline)? else {
                return Ok(false);
            };
            self.stream = Some(stream);
        }
        let stream = self.stream.as_mut().expect("accepted above");
        let remaining = deadline.saturating_duration_since(Instant::now());
        stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;

        let record = match read_record(stream) {
            Ok(record) => record,
            Err(error) if error.is_timeout() => return Ok(false),
            Err(error) => return Err(error),
        };
        let call = parse_interrupt_call(&record)?;
        if call.prog != DEVICE_INTR
            || call.vers != DEVICE_INTR_VERSION
            || call.proc != PROC_DEVICE_INTR_SRQ
        {
            return Err(Error::Malformed(format!(
                "unexpected interrupt RPC {}/{}/{} (expected {DEVICE_INTR}/{DEVICE_INTR_VERSION}/{PROC_DEVICE_INTR_SRQ})",
                call.prog, call.vers, call.proc
            )));
        }
        if call.handle != self.handle {
            return Err(Error::Malformed(format!(
                "interrupt handle {:02x?} does not match the subscribed {:02x?}",
                call.handle, self.handle
            )));
        }
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// A live VXI-11 connection to an instrument.
pub struct Vxi11Transport {
    rpc: RpcClient,
    lid: i32,
    read_size: u32,
    timeout: Duration,
    last_reason: i32,
    addr: SocketAddr,
    closed: bool,
    /// The abort channel port the instrument advertised at `create_link`.
    abort_port: u16,
    /// The interrupt channel, once `subscribe_srq` has set one up.
    srq: Option<InterruptChannel>,
}

impl Vxi11Transport {
    /// Open a VXI-11 link to `target`.
    pub fn connect(target: &Target) -> Result<Self> {
        // Resolve the core channel port: an explicit override wins, otherwise
        // ask the portmapper on port 111.
        let port = match target.port {
            Some(port) => port,
            None => rpc::pmap_getport(
                target.address,
                DEVICE_CORE,
                DEVICE_CORE_VERSION,
                IPPROTO_TCP,
                target.timeout,
            )?
            .ok_or_else(|| Error::Portmap {
                program: DEVICE_CORE,
                message: "DEVICE_CORE is not registered".to_string(),
            })?,
        };

        let addr = SocketAddr::new(target.address, port);
        let mut rpc = RpcClient::connect(addr, target.timeout)?;

        let params = encode_create_link(&target.device_name);
        let reply = rpc.call(DEVICE_CORE, DEVICE_CORE_VERSION, PROC_CREATE_LINK, &params)?;
        let mut reader = XdrReader::new(&reply);
        let error = reader.i32()?;
        if error != 0 {
            return Err(Error::Vxi11 {
                code: error,
                message: vxi11_error_name(error).to_string(),
            });
        }
        let lid = reader.i32()?;
        let abort_port = reader.u32()? as u16;
        let max_recv_size = reader.u32()?;
        // Prefer the instrument's advertised maximum, falling back to the
        // liblxi-compatible default when it reports none.
        let read_size = if max_recv_size > 0 {
            max_recv_size
        } else {
            DEFAULT_READ_SIZE
        };

        Ok(Self {
            rpc,
            lid,
            read_size,
            timeout: target.timeout,
            last_reason: 0,
            addr,
            closed: false,
            abort_port,
            srq: None,
        })
    }

    /// Issue a procedure whose only result is a `Device_ErrorCode`.
    fn call_error(&mut self, proc: u32, params: &[u8]) -> Result<()> {
        let reply = self
            .rpc
            .call(DEVICE_CORE, DEVICE_CORE_VERSION, proc, params)?;
        let mut reader = XdrReader::new(&reply);
        let error = reader.i32()?;
        if error != 0 {
            return Err(Error::Vxi11 {
                code: error,
                message: vxi11_error_name(error).to_string(),
            });
        }
        Ok(())
    }

    /// `device_trigger` — the hardware trigger.
    pub fn trigger(&mut self) -> Result<()> {
        let params = encode_generic(self.lid, 0, 0, timeout_ms(self.timeout));
        self.call_error(PROC_DEVICE_TRIGGER, &params)
    }

    /// `device_clear` — clears the device's input/output buffers.
    pub fn clear(&mut self) -> Result<()> {
        let params = encode_generic(self.lid, 0, 0, timeout_ms(self.timeout));
        self.call_error(PROC_DEVICE_CLEAR, &params)
    }

    /// `device_remote` / `device_local` — front-panel lockout toggles.
    pub fn set_remote(&mut self, remote: bool) -> Result<()> {
        if remote {
            let params = encode_remote(self.lid);
            self.call_error(PROC_DEVICE_REMOTE, &params)
        } else {
            let params = encode_generic(self.lid, 0, 0, timeout_ms(self.timeout));
            self.call_error(PROC_DEVICE_LOCAL, &params)
        }
    }

    /// `device_lock` / `device_unlock`.
    pub fn set_lock(&mut self, lock: bool) -> Result<()> {
        if lock {
            let params = encode_lock(self.lid, 0, 0);
            self.call_error(PROC_DEVICE_LOCK, &params)
        } else {
            let params = encode_link(self.lid);
            self.call_error(PROC_DEVICE_UNLOCK, &params)
        }
    }

    /// Subscribe to the instrument's service requests.
    ///
    /// Binds a local interrupt channel, advertises it with `create_intr_chan`
    /// and enables SRQ with `device_enable_srq`. `handle` is opaque to the
    /// instrument and comes back in each interrupt, identifying this link.
    pub fn subscribe_srq(&mut self, handle: &[u8]) -> Result<()> {
        if self.srq.is_some() {
            return Err(Error::Other(
                "SRQ is already subscribed on this link".to_string(),
            ));
        }
        let local = self.rpc.local_addr()?;
        let IpAddr::V4(local_ip) = local.ip() else {
            return Err(Error::Unsupported(
                "VXI-11 interrupt channels carry IPv4 addresses only".to_string(),
            ));
        };
        let channel = InterruptChannel::bind(handle)?;
        let params = encode_create_intr_chan(u32::from(local_ip), channel.port()?);
        self.call_error(PROC_CREATE_INTR_CHAN, &params)?;
        let params = encode_enable_srq(self.lid, true, handle);
        if let Err(error) = self.call_error(PROC_DEVICE_ENABLE_SRQ, &params) {
            // Don't leave the instrument with a channel nobody listens on.
            let _ = self.call_error(PROC_DESTROY_INTR_CHAN, &[]);
            return Err(error);
        }
        self.srq = Some(channel);
        Ok(())
    }

    /// Wait up to `timeout` for the instrument's next service request.
    ///
    /// Returns `Ok(true)` when one arrived. Requires
    /// [`subscribe_srq`](Self::subscribe_srq).
    pub fn wait_srq(&mut self, timeout: Duration) -> Result<bool> {
        let channel = self
            .srq
            .as_mut()
            .ok_or_else(|| Error::Other("SRQ is not subscribed on this link".to_string()))?;
        channel.wait(timeout)
    }

    /// Disable SRQ and tear the interrupt channel down.
    pub fn unsubscribe_srq(&mut self) -> Result<()> {
        let Some(channel) = self.srq.take() else {
            return Ok(());
        };
        let params = encode_enable_srq(self.lid, false, channel.handle());
        let disabled = self.call_error(PROC_DEVICE_ENABLE_SRQ, &params);
        let destroyed = self.call_error(PROC_DESTROY_INTR_CHAN, &[]);
        disabled.and(destroyed)
    }

    /// Wait for a service request and decode what caused it.
    ///
    /// Waits on the interrupt channel (see [`subscribe_srq`](Self::subscribe_srq)),
    /// then reads the status byte and, when the event summary bit is set, the
    /// standard event register with `*ESR?` (which clears it). Returns `None`
    /// on timeout.
    pub fn wait_event(&mut self, timeout: Duration) -> Result<Option<LxiEvent>> {
        if !self.wait_srq(timeout)? {
            return Ok(None);
        }
        let status_byte = self.read_status_byte()?;
        let standard_event = if status_byte & 0x20 != 0 {
            let bytes = self.query("*ESR?")?;
            let text = String::from_utf8_lossy(&bytes);
            let text = text.trim();
            text.parse::<u32>()
                .map(|value| value as u8)
                .map_err(|_| Error::Malformed(format!("bad *ESR? response {text:?}")))?
        } else {
            0
        };
        Ok(Some(LxiEvent {
            status_byte,
            standard_event,
        }))
    }

    /// Abort the link's in-progress operation over the VXI-11 abort (async)
    /// channel.
    ///
    /// The abort channel is a separate RPC service whose port the instrument
    /// advertises at link creation; a server that did not advertise one is
    /// reported as unsupported.
    pub fn abort(&mut self) -> Result<()> {
        if self.abort_port == 0 {
            return Err(Error::Unsupported(
                "the instrument did not advertise a VXI-11 abort channel".to_string(),
            ));
        }
        let addr = SocketAddr::new(self.addr.ip(), self.abort_port);
        let mut rpc = RpcClient::connect(addr, self.timeout)?;
        let params = encode_link(self.lid);
        let reply = rpc.call(
            DEVICE_ASYNC,
            DEVICE_ASYNC_VERSION,
            PROC_DEVICE_ABORT,
            &params,
        )?;
        let mut reader = XdrReader::new(&reply);
        let error = reader.i32()?;
        if error != 0 {
            return Err(Error::Vxi11 {
                code: error,
                message: vxi11_error_name(error).to_string(),
            });
        }
        Ok(())
    }

    /// Read the status byte — the VXI-11 equivalent of `*STB?`.
    pub fn read_status_byte(&mut self) -> Result<u8> {
        let params = encode_generic(self.lid, 0, 0, timeout_ms(self.timeout));
        let reply = self.rpc.call(
            DEVICE_CORE,
            DEVICE_CORE_VERSION,
            PROC_DEVICE_READSTB,
            &params,
        )?;
        let mut reader = XdrReader::new(&reply);
        let error = reader.i32()?;
        if error != 0 {
            return Err(Error::Vxi11 {
                code: error,
                message: vxi11_error_name(error).to_string(),
            });
        }
        Ok(reader.u32()? as u8)
    }

    /// Reason code from the most recent read, so callers can tell whether the
    /// instrument ended on a termchar or on the END indicator.
    pub fn last_reason(&self) -> i32 {
        self.last_reason
    }
}

impl ScpiTransport for Vxi11Transport {
    fn send(&mut self, command: &str) -> Result<()> {
        let mut data = command.as_bytes().to_vec();
        if data.last() != Some(&TERMINATOR) {
            data.push(TERMINATOR);
        }
        let params = encode_device_write(self.lid, timeout_ms(self.timeout), FLAG_END, &data);
        let reply = self
            .rpc
            .call(DEVICE_CORE, DEVICE_CORE_VERSION, PROC_DEVICE_WRITE, &params)?;
        let mut reader = XdrReader::new(&reply);
        let error = reader.i32()?;
        if error != 0 {
            return Err(Error::Vxi11 {
                code: error,
                message: vxi11_error_name(error).to_string(),
            });
        }
        let _written = reader.u32()?;
        Ok(())
    }

    fn receive(&mut self) -> Result<Vec<u8>> {
        // A single `device_read` returns at most `read_size` bytes and sets the
        // reason bits to say why it stopped. Instruments such as the Rigol
        // DS1000Z advertise a small `maxRecvSize` (1500 bytes, one Ethernet
        // MTU), so a large response — a screenshot, say — arrives in many
        // chunks. Keep reading until the END indicator is set, accumulating the
        // payload, so the caller sees the whole response.
        let mut data = Vec::new();
        loop {
            // No termination character: END is the authoritative
            // message-complete signal. Setting a termchar makes some
            // instruments (the Rigol DS1000Z included) stop at the newline and
            // report CHR without END, which forces a second, blocking read and
            // adds hundreds of milliseconds to every query.
            let params =
                encode_device_read(self.lid, self.read_size, timeout_ms(self.timeout), 0, 0);
            let reply =
                self.rpc
                    .call(DEVICE_CORE, DEVICE_CORE_VERSION, PROC_DEVICE_READ, &params)?;
            let mut reader = XdrReader::new(&reply);
            let error = reader.i32()?;
            if error != 0 {
                return Err(Error::Vxi11 {
                    code: error,
                    message: vxi11_error_name(error).to_string(),
                });
            }
            let reason = reader.i32()?;
            self.last_reason = reason;
            let chunk = reader.opaque()?;
            let chunk_len = chunk.len();
            if data.len().saturating_add(chunk_len) > super::raw::MAX_RESPONSE {
                return Err(Error::Malformed(format!(
                    "VXI-11 response exceeds MAX_RESPONSE ({} bytes)",
                    super::raw::MAX_RESPONSE
                )));
            }
            data.extend_from_slice(chunk);

            // END means the instrument has sent everything. A zero-length chunk
            // means no progress, so stop rather than spin forever.
            if reason & REASON_END != 0 || chunk_len == 0 {
                break;
            }
        }

        // Strip the transport terminator, as the trait contract requires, but
        // never eat a payload byte of a definite-length binary block.
        super::strip_response_terminator(&mut data);
        Ok(data)
    }

    fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let params = encode_link(self.lid);
        self.call_error(PROC_DESTROY_LINK, &params)
    }

    fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        // The VXI-11 `io_timeout` is carried in every `device_read`/`write`
        // request, so updating the field is enough; the RPC socket keeps its
        // own connect-time timeout.
        self.timeout = timeout;
        Ok(())
    }

    fn description(&self) -> String {
        format!("VXI-11 {} (lid {})", self.addr, self.lid)
    }
}

impl Drop for Vxi11Transport {
    fn drop(&mut self) {
        // Best effort: a failure here is not actionable.
        if !self.closed {
            let _ = self.unsubscribe_srq();
        }
        let _ = self.close();
    }
}

/// Convenience helper used by discovery: does this host expose VXI-11?
pub fn has_vxi11(addr: IpAddr, timeout: Duration) -> bool {
    matches!(
        rpc::pmap_getport(addr, DEVICE_CORE, DEVICE_CORE_VERSION, IPPROTO_TCP, timeout),
        Ok(Some(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Transport;

    #[test]
    fn test_create_link_encoding() {
        let bytes = encode_create_link("inst0");
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), CLIENT_ID);
        assert!(!reader.bool().unwrap());
        assert_eq!(reader.u32().unwrap(), 0);
        assert_eq!(reader.string().unwrap(), "inst0");
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_device_write_encoding() {
        let bytes = encode_device_write(7, 1000, FLAG_END, b"*IDN?\n");
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), 7);
        assert_eq!(reader.u32().unwrap(), 1000);
        assert_eq!(reader.u32().unwrap(), 0);
        assert_eq!(reader.i32().unwrap(), FLAG_END);
        assert_eq!(reader.opaque().unwrap(), b"*IDN?\n");
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_device_read_encoding() {
        let bytes = encode_device_read(
            7,
            DEFAULT_READ_SIZE,
            1000,
            FLAG_TERMCHRSET,
            TERMINATOR as i32,
        );
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), 7);
        assert_eq!(reader.u32().unwrap(), DEFAULT_READ_SIZE);
        assert_eq!(reader.u32().unwrap(), 1000);
        assert_eq!(reader.u32().unwrap(), 0);
        assert_eq!(reader.i32().unwrap(), FLAG_TERMCHRSET);
        assert_eq!(reader.i32().unwrap(), TERMINATOR as i32);
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_device_readstb_encoding() {
        let bytes = encode_generic(3, 0, 0, 500);
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), 3);
        assert_eq!(reader.i32().unwrap(), 0);
        assert_eq!(reader.u32().unwrap(), 0);
        assert_eq!(reader.u32().unwrap(), 500);
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_device_trigger_encoding() {
        let bytes = encode_generic(3, 0, 0, 500);
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), 3);
        assert_eq!(reader.i32().unwrap(), 0);
        assert_eq!(reader.u32().unwrap(), 0);
        assert_eq!(reader.u32().unwrap(), 500);
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_device_clear_encoding() {
        let bytes = encode_generic(9, 0, 0, 250);
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), 9);
        assert_eq!(reader.i32().unwrap(), 0);
        assert_eq!(reader.u32().unwrap(), 0);
        assert_eq!(reader.u32().unwrap(), 250);
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_device_lock_unlock_encoding() {
        let lock = encode_lock(5, 0, 0);
        let mut reader = XdrReader::new(&lock);
        assert_eq!(reader.i32().unwrap(), 5);
        assert_eq!(reader.i32().unwrap(), 0);
        assert_eq!(reader.u32().unwrap(), 0);
        assert_eq!(reader.remaining(), 0);

        let unlock = encode_link(5);
        let mut reader = XdrReader::new(&unlock);
        assert_eq!(reader.i32().unwrap(), 5);
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_device_remote_local_encoding() {
        let remote = encode_remote(5);
        let mut reader = XdrReader::new(&remote);
        assert_eq!(reader.i32().unwrap(), 5);
        assert_eq!(reader.u32().unwrap(), 0); // hostAddr
        assert_eq!(reader.u32().unwrap(), 0); // hostPort
        assert_eq!(reader.u32().unwrap(), 0); // progNum
        assert_eq!(reader.u32().unwrap(), 0); // progVers
        assert_eq!(reader.i32().unwrap(), 0); // progFamily = DEVICE_TCP
        assert_eq!(reader.remaining(), 0);

        let local = encode_generic(5, 0, 0, 100);
        let mut reader = XdrReader::new(&local);
        assert_eq!(reader.i32().unwrap(), 5);
        assert_eq!(reader.remaining(), 12);
    }

    #[test]
    fn test_destroy_link_encoding() {
        let bytes = encode_link(42);
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), 42);
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_has_vxi11_unreachable_is_false() {
        // 192.0.2.0/24 is TEST-NET-1 and is never routable, so the helper must
        // report false rather than panic.
        let result = has_vxi11("192.0.2.1".parse().unwrap(), Duration::from_millis(50));
        assert!(!result);
    }

    // ---- interrupt channel ---------------------------------------------

    use std::io::Write;
    use std::net::Ipv4Addr;

    /// A one-way `device_intr_srq` CALL body (no record marker).
    fn intr_call_body(xid: u32, handle: &[u8]) -> Vec<u8> {
        let mut x = Xdr::new();
        x.u32(xid);
        x.u32(rpc::RPC_CALL);
        x.u32(rpc::RPC_VERSION);
        x.u32(DEVICE_INTR);
        x.u32(DEVICE_INTR_VERSION);
        x.u32(PROC_DEVICE_INTR_SRQ);
        x.u32(0); // credentials: AUTH_NULL
        x.u32(0);
        x.u32(0); // verifier: AUTH_NULL
        x.u32(0);
        x.opaque(handle);
        x.into_bytes()
    }

    /// The same CALL wrapped in a single-fragment record marker.
    fn intr_call(xid: u32, handle: &[u8]) -> Vec<u8> {
        let body = intr_call_body(xid, handle);
        let mut record = Vec::new();
        record.extend_from_slice(&((body.len() as u32) | 0x8000_0000).to_be_bytes());
        record.extend_from_slice(&body);
        record
    }

    fn send_intrs(port: u16, handle: &[u8], count: usize) {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        for _ in 0..count {
            stream.write_all(&intr_call(42, handle)).unwrap();
        }
        stream.flush().unwrap();
    }

    fn send_intr(port: u16, handle: &[u8]) {
        send_intrs(port, handle, 1);
    }

    #[test]
    fn test_create_intr_chan_encoding() {
        let bytes = encode_create_intr_chan(0xC0A8_0102, 40000);
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.u32().unwrap(), 0xC0A8_0102);
        assert_eq!(reader.u32().unwrap(), 40000);
        assert_eq!(reader.u32().unwrap(), DEVICE_INTR);
        assert_eq!(reader.u32().unwrap(), DEVICE_INTR_VERSION);
        assert_eq!(reader.u32().unwrap(), ADDR_FAMILY_TCP);
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_enable_srq_encoding() {
        let bytes = encode_enable_srq(7, true, b"abc");
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), 7);
        assert!(reader.bool().unwrap());
        assert_eq!(reader.opaque().unwrap(), b"abc");
        assert_eq!(reader.remaining(), 0);

        // Disabling with an empty handle still carries the two length words.
        let bytes = encode_enable_srq(7, false, b"");
        let mut reader = XdrReader::new(&bytes);
        assert_eq!(reader.i32().unwrap(), 7);
        assert!(!reader.bool().unwrap());
        assert_eq!(reader.opaque().unwrap(), b"");
        assert_eq!(reader.remaining(), 0);
    }

    #[test]
    fn test_parse_interrupt_call() {
        let call = parse_interrupt_call(&intr_call_body(0x1234, b"link-1")).unwrap();
        assert_eq!(
            call,
            InterruptCall {
                xid: 0x1234,
                prog: DEVICE_INTR,
                vers: DEVICE_INTR_VERSION,
                proc: PROC_DEVICE_INTR_SRQ,
                handle: b"link-1".to_vec(),
            }
        );

        // A REPLY (message type 1) is not a valid interrupt.
        let mut reply_body = intr_call_body(1, b"x");
        reply_body[4..8].copy_from_slice(&1u32.to_be_bytes());
        assert!(parse_interrupt_call(&reply_body).is_err());
        // Nor is a truncated body.
        assert!(parse_interrupt_call(&intr_call_body(1, b"x")[..20]).is_err());
    }

    #[test]
    fn test_interrupt_channel_receives_srqs_on_one_connection() {
        let mut channel = InterruptChannel::bind(b"link-1".to_vec()).unwrap();
        let port = channel.port().unwrap();
        let sender = std::thread::spawn(move || send_intrs(port, b"link-1", 2));
        // Two service requests arrive on the single interrupt connection.
        assert!(channel.wait(Duration::from_secs(2)).unwrap());
        assert!(channel.wait(Duration::from_secs(2)).unwrap());
        sender.join().unwrap();
    }

    #[test]
    fn test_interrupt_channel_times_out_without_connection() {
        let mut channel = InterruptChannel::bind(b"x".to_vec()).unwrap();
        let started = Instant::now();
        assert!(!channel.wait(Duration::from_millis(50)).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn test_interrupt_channel_rejects_wrong_handle() {
        let mut channel = InterruptChannel::bind(b"link-1".to_vec()).unwrap();
        let port = channel.port().unwrap();
        let sender = std::thread::spawn(move || send_intr(port, b"other"));
        let error = channel
            .wait(Duration::from_secs(2))
            .unwrap_err()
            .to_string();
        assert!(error.contains("does not match"), "{error}");
        sender.join().unwrap();
    }

    /// Read one RPC record from a stream (test-side framing).
    fn read_rpc_record(stream: &mut TcpStream) -> Result<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            let mut marker = [0u8; 4];
            stream.read_exact(&mut marker)?;
            let raw = u32::from_be_bytes(marker);
            let len = (raw & 0x7FFF_FFFF) as usize;
            let start = body.len();
            body.resize(start + len, 0);
            stream.read_exact(&mut body[start..])?;
            if raw & 0x8000_0000 != 0 {
                return Ok(body);
            }
        }
    }

    /// A fake VXI-11 instrument: answers the core-channel calls used by the
    /// SRQ flow and connects back to the advertised interrupt port.
    ///
    /// Returns the core port and the procedures it saw, in order.
    /// What the fake instrument should do.
    #[derive(Clone, Copy)]
    struct FakeConfig {
        /// Send one SRQ as soon as create_intr_chan arrives.
        send_srq: bool,
        /// The status byte answered by device_readstb.
        status_byte: u8,
        /// The standard event register answered by `*ESR?`.
        esr: u8,
        /// Open an abort channel and advertise it in create_link.
        abort: bool,
    }

    impl Default for FakeConfig {
        fn default() -> Self {
            Self {
                send_srq: true,
                status_byte: 0,
                esr: 0,
                abort: false,
            }
        }
    }

    /// The handles of a running fake instrument.
    struct FakeCore {
        port: u16,
        core: std::thread::JoinHandle<Vec<u32>>,
        abort: Option<std::thread::JoinHandle<Vec<u32>>>,
    }

    /// Write an accepted RPC reply carrying `result`.
    fn write_rpc_reply(stream: &mut TcpStream, xid: u32, result: &[u8]) {
        let mut reply = Xdr::new();
        reply.u32(xid);
        reply.u32(1); // REPLY
        reply.u32(0); // MSG_ACCEPTED
        reply.u32(0); // verifier flavor
        reply.u32(0); // verifier length
        reply.u32(0); // SUCCESS
        reply.raw(result);
        let body = reply.into_bytes();
        let mut record = Vec::new();
        record.extend_from_slice(&((body.len() as u32) | 0x8000_0000).to_be_bytes());
        record.extend_from_slice(&body);
        stream.write_all(&record).unwrap();
    }

    fn spawn_fake_core(config: FakeConfig) -> FakeCore {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();

        // The abort channel is a second RPC service on its own port.
        let (abort_port, abort) = if config.abort {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let abort_port = listener.local_addr().unwrap().port();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let body = read_rpc_record(&mut stream).unwrap();
                let mut reader = XdrReader::new(&body);
                let xid = reader.u32().unwrap();
                assert_eq!(reader.u32().unwrap(), rpc::RPC_CALL);
                assert_eq!(reader.u32().unwrap(), rpc::RPC_VERSION);
                assert_eq!(reader.u32().unwrap(), DEVICE_ASYNC);
                assert_eq!(reader.u32().unwrap(), DEVICE_ASYNC_VERSION);
                let proc = reader.u32().unwrap();
                reader.skip_auth().unwrap();
                reader.skip_auth().unwrap();
                assert_eq!(reader.i32().unwrap(), 7); // lid
                let mut result = Xdr::new();
                result.i32(0); // error
                write_rpc_reply(&mut stream, xid, &result.into_bytes());
                vec![proc]
            });
            (abort_port, Some(handle))
        } else {
            (0, None)
        };

        let core = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut procedures = Vec::new();
            while let Ok(body) = read_rpc_record(&mut stream) {
                let mut reader = XdrReader::new(&body);
                let xid = reader.u32().unwrap();
                assert_eq!(reader.u32().unwrap(), rpc::RPC_CALL);
                assert_eq!(reader.u32().unwrap(), rpc::RPC_VERSION);
                let prog = reader.u32().unwrap();
                assert_eq!(prog, DEVICE_CORE);
                let _vers = reader.u32().unwrap();
                let proc = reader.u32().unwrap();
                reader.skip_auth().unwrap();
                reader.skip_auth().unwrap();
                procedures.push(proc);

                let result = match proc {
                    PROC_CREATE_LINK => {
                        let _client = reader.i32().unwrap();
                        let _lock = reader.bool().unwrap();
                        let _lock_timeout = reader.u32().unwrap();
                        let _device = reader.string().unwrap();
                        let mut x = Xdr::new();
                        x.i32(0); // error
                        x.i32(7); // lid
                        x.u32(u32::from(abort_port)); // abort port
                        x.u32(0); // max receive size
                        x.into_bytes()
                    }
                    PROC_CREATE_INTR_CHAN => {
                        let host_addr = reader.u32().unwrap();
                        let host_port = reader.u32().unwrap();
                        assert_eq!(host_addr, u32::from(Ipv4Addr::LOCALHOST));
                        assert_eq!(reader.u32().unwrap(), DEVICE_INTR);
                        assert_eq!(reader.u32().unwrap(), DEVICE_INTR_VERSION);
                        assert_eq!(reader.u32().unwrap(), ADDR_FAMILY_TCP);
                        if config.send_srq {
                            // Connect back and deliver one service request.
                            let mut back =
                                TcpStream::connect((Ipv4Addr::LOCALHOST, host_port as u16))
                                    .unwrap();
                            back.write_all(&intr_call(42, b"link-1")).unwrap();
                        }
                        let mut x = Xdr::new();
                        x.i32(0); // error
                        x.into_bytes()
                    }
                    PROC_DEVICE_ENABLE_SRQ => {
                        assert_eq!(reader.i32().unwrap(), 7);
                        let _enable = reader.bool().unwrap();
                        let _handle = reader.opaque().unwrap();
                        let mut x = Xdr::new();
                        x.i32(0); // error
                        x.into_bytes()
                    }
                    PROC_DEVICE_READSTB => {
                        let _lid = reader.i32().unwrap();
                        let _flags = reader.i32().unwrap();
                        let _lock_timeout = reader.u32().unwrap();
                        let _io_timeout = reader.u32().unwrap();
                        let mut x = Xdr::new();
                        x.i32(0); // error
                        x.u32(u32::from(config.status_byte));
                        x.into_bytes()
                    }
                    PROC_DEVICE_WRITE => {
                        let _lid = reader.i32().unwrap();
                        let _io_timeout = reader.u32().unwrap();
                        let _lock_timeout = reader.u32().unwrap();
                        let _flags = reader.i32().unwrap();
                        let data = reader.opaque().unwrap();
                        assert_eq!(data, b"*ESR?\n");
                        let mut x = Xdr::new();
                        x.i32(0); // error
                        x.u32(data.len() as u32); // size
                        x.into_bytes()
                    }
                    PROC_DEVICE_READ => {
                        let _lid = reader.i32().unwrap();
                        let _request_size = reader.u32().unwrap();
                        let _io_timeout = reader.u32().unwrap();
                        let _lock_timeout = reader.u32().unwrap();
                        let _flags = reader.i32().unwrap();
                        let _term_char = reader.i32().unwrap();
                        let text = format!("{}\n", config.esr);
                        let mut x = Xdr::new();
                        x.i32(0); // error
                        x.i32(REASON_END);
                        x.opaque(text.as_bytes());
                        x.into_bytes()
                    }
                    PROC_DESTROY_INTR_CHAN => {
                        let mut x = Xdr::new();
                        x.i32(0);
                        x.into_bytes()
                    }
                    PROC_DESTROY_LINK => {
                        let mut x = Xdr::new();
                        x.i32(0);
                        x.into_bytes()
                    }
                    other => panic!("unexpected procedure {other}"),
                };

                write_rpc_reply(&mut stream, xid, &result);
            }
            procedures
        });
        FakeCore { port, core, abort }
    }

    #[test]
    fn test_subscribe_wait_unsubscribe_round_trip() {
        let fake = spawn_fake_core(FakeConfig::default());
        let target = Target::new(IpAddr::V4(Ipv4Addr::LOCALHOST), Transport::Vxi11)
            .with_port(fake.port)
            .with_timeout(Duration::from_secs(2));
        let mut transport = Vxi11Transport::connect(&target).unwrap();
        transport.subscribe_srq(b"link-1").unwrap();
        assert!(transport.wait_srq(Duration::from_secs(2)).unwrap());
        transport.unsubscribe_srq().unwrap();
        drop(transport);

        let procedures = fake.core.join().unwrap();
        assert_eq!(
            procedures,
            vec![
                PROC_CREATE_LINK,
                PROC_CREATE_INTR_CHAN,
                PROC_DEVICE_ENABLE_SRQ,
                PROC_DEVICE_ENABLE_SRQ,
                PROC_DESTROY_INTR_CHAN,
                PROC_DESTROY_LINK,
            ]
        );
    }

    #[test]
    fn test_wait_srq_requires_subscription() {
        // The error path does not need a live instrument: the check happens
        // before any RPC.
        let fake = spawn_fake_core(FakeConfig::default());
        let target = Target::new(IpAddr::V4(Ipv4Addr::LOCALHOST), Transport::Vxi11)
            .with_port(fake.port)
            .with_timeout(Duration::from_secs(2));
        let mut transport = Vxi11Transport::connect(&target).unwrap();
        let error = transport
            .wait_srq(Duration::from_millis(10))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not subscribed"), "{error}");
        // No enable/destroy traffic was sent; only the link exists.
        drop(transport);
        assert_eq!(
            fake.core.join().unwrap(),
            vec![PROC_CREATE_LINK, PROC_DESTROY_LINK]
        );
    }

    #[test]
    fn test_event_reason_decoding() {
        // 0x21 is operation complete + command error.
        assert_eq!(
            LxiEventReason::decode(0x21),
            vec![
                LxiEventReason::OperationComplete,
                LxiEventReason::CommandError
            ]
        );
        assert!(LxiEventReason::decode(0x00).is_empty());
        // Bits with no defined reason (0x02) are ignored.
        assert!(LxiEventReason::decode(0x02).is_empty());
        let event = LxiEvent {
            status_byte: 0x70,
            standard_event: 0x04,
        };
        assert!(event.service_requested());
        assert!(event.event_summary());
        assert!(event.message_available());
        assert_eq!(event.reasons(), vec![LxiEventReason::QueryError]);
        assert_eq!(LxiEventReason::QueryError.label(), "query error");
    }

    #[test]
    fn test_wait_event_reads_status_and_esr() {
        let fake = spawn_fake_core(FakeConfig {
            send_srq: true,
            status_byte: 0x60, // RQS + event summary
            esr: 0x21,         // operation complete + command error
            abort: false,
        });
        let target = Target::new(IpAddr::V4(Ipv4Addr::LOCALHOST), Transport::Vxi11)
            .with_port(fake.port)
            .with_timeout(Duration::from_secs(2));
        let mut transport = Vxi11Transport::connect(&target).unwrap();
        transport.subscribe_srq(b"link-1").unwrap();

        let event = transport
            .wait_event(Duration::from_secs(2))
            .unwrap()
            .expect("a service request");
        assert_eq!(event.status_byte, 0x60);
        assert_eq!(event.standard_event, 0x21);
        assert!(event.service_requested());
        assert_eq!(
            event.reasons(),
            vec![
                LxiEventReason::OperationComplete,
                LxiEventReason::CommandError
            ]
        );

        transport.unsubscribe_srq().unwrap();
        drop(transport);
        fake.core.join().unwrap();
    }

    #[test]
    fn test_wait_event_times_out() {
        let fake = spawn_fake_core(FakeConfig {
            send_srq: false,
            ..FakeConfig::default()
        });
        let target = Target::new(IpAddr::V4(Ipv4Addr::LOCALHOST), Transport::Vxi11)
            .with_port(fake.port)
            .with_timeout(Duration::from_secs(2));
        let mut transport = Vxi11Transport::connect(&target).unwrap();
        transport.subscribe_srq(b"link-1").unwrap();
        assert_eq!(
            transport.wait_event(Duration::from_millis(50)).unwrap(),
            None
        );
        transport.unsubscribe_srq().unwrap();
        drop(transport);
        fake.core.join().unwrap();
    }

    #[test]
    fn test_abort_uses_the_async_channel() {
        let fake = spawn_fake_core(FakeConfig {
            send_srq: false,
            abort: true,
            ..FakeConfig::default()
        });
        let target = Target::new(IpAddr::V4(Ipv4Addr::LOCALHOST), Transport::Vxi11)
            .with_port(fake.port)
            .with_timeout(Duration::from_secs(2));
        let mut transport = Vxi11Transport::connect(&target).unwrap();
        transport.abort().unwrap();
        drop(transport);
        fake.core.join().unwrap();
        assert_eq!(fake.abort.unwrap().join().unwrap(), vec![PROC_DEVICE_ABORT]);
    }

    #[test]
    fn test_abort_without_a_channel_is_unsupported() {
        // abort_port is 0 when the fake advertises none; the check happens
        // before any connection.
        let fake = spawn_fake_core(FakeConfig::default());
        let target = Target::new(IpAddr::V4(Ipv4Addr::LOCALHOST), Transport::Vxi11)
            .with_port(fake.port)
            .with_timeout(Duration::from_secs(2));
        let mut transport = Vxi11Transport::connect(&target).unwrap();
        let error = transport.abort().unwrap_err().to_string();
        assert!(error.contains("abort channel"), "{error}");
        drop(transport);
        fake.core.join().unwrap();
    }
}
