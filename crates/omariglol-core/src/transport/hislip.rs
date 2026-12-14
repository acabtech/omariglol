//! HiSLIP: SCPI over the IVI High-Speed LAN Instrument Protocol (IVI-6.1).
//!
//! HiSLIP is a TCP protocol on port 4880 with two channels: a synchronous
//! channel for SCPI data and an asynchronous one for locks, service requests
//! and status. Each message is a 16-byte header followed by a counted payload
//! (Table 2 of the specification):
//!
//! ```text
//! "HS" | type (u8) | control (u8) | parameter (u32 BE) | payload length (u64 BE) | payload
//! ```
//!
//! The handshake is: send `Initialize` on the synchronous connection (protocol
//! version in the upper 16 bits of the parameter, vendor id in the lower),
//! receive `InitializeResponse` (negotiated version, session id), open the
//! asynchronous connection, send `AsyncInitialize` with the session id and
//! receive `AsyncInitializeResponse`. SCPI traffic then flows as `Data` /
//! `DataEnd` messages carrying a `MessageID` that the client increments by two
//! per message in synchronized mode.
//!
//! This implementation is deliberately synchronized mode only: an overlapped
//! server, a mandatory-encryption server or a TLS-required server is refused
//! with a clear error rather than half-supported.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};

use crate::device::Target;
use crate::error::{Error, Result};
use crate::transport::{ScpiTransport, strip_response_terminator};

/// The IANA-assigned HiSLIP port.
pub const DEFAULT_HISLIP_PORT: u16 = 4880;

/// The protocol version this client speaks, encoded as `major << 8 | minor`:
/// 2.0.
pub const PROTOCOL_VERSION: u16 = 0x0200;

/// The largest payload accepted from a peer, so a bad length cannot make the
/// client allocate unbounded memory.
const MAX_PAYLOAD: u64 = 64 * 1024 * 1024;

/// HiSLIP message type values used here (IVI-6.1 Table 4).
pub mod message {
    /// Client → server on the synchronous channel: open a session.
    pub const INITIALIZE: u8 = 0;
    /// Server → client on the synchronous channel: session id and version.
    pub const INITIALIZE_RESPONSE: u8 = 1;
    /// Either direction: the connection cannot continue.
    pub const FATAL_ERROR: u8 = 2;
    /// Either direction: a recoverable protocol error.
    pub const ERROR: u8 = 3;
    /// Server → client: response data.
    pub const DATA: u8 = 6;
    /// Server → client: final response data (or client → server: command end).
    pub const DATA_END: u8 = 7;
    /// Server → client: an asynchronous event interrupted the exchange.
    pub const INTERRUPTED: u8 = 13;
    /// Client → server on the asynchronous channel: associate it.
    pub const ASYNC_INITIALIZE: u8 = 17;
    /// Server → client on the asynchronous channel: association accepted.
    pub const ASYNC_INITIALIZE_RESPONSE: u8 = 18;
}

/// One HiSLIP message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Message type (see [`message`]).
    pub message_type: u8,
    /// Control code; its meaning depends on the type.
    pub control: u8,
    /// Message parameter; its meaning depends on the type.
    pub parameter: u32,
    /// Counted payload.
    pub payload: Vec<u8>,
}

impl Message {
    /// A message with a payload.
    pub fn new(message_type: u8, control: u8, parameter: u32, payload: &[u8]) -> Self {
        Self {
            message_type,
            control,
            parameter,
            payload: payload.to_vec(),
        }
    }

    /// Encode the header and payload.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.payload.len());
        out.extend_from_slice(b"HS");
        out.push(self.message_type);
        out.push(self.control);
        out.extend_from_slice(&self.parameter.to_be_bytes());
        out.extend_from_slice(&(self.payload.len() as u64).to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Read one message, validating the prologue and bounding the payload.
    pub fn read_from(reader: &mut impl Read) -> Result<Self> {
        let mut header = [0u8; 16];
        reader.read_exact(&mut header)?;
        if &header[0..2] != b"HS" {
            return Err(Error::Malformed(format!(
                "bad HiSLIP prologue {:02x?} (expected \"HS\")",
                &header[0..2]
            )));
        }
        let message_type = header[2];
        let control = header[3];
        let parameter = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let length = u64::from_be_bytes(
            header[8..16]
                .try_into()
                .expect("the header slice is exactly eight bytes"),
        );
        if length > MAX_PAYLOAD {
            return Err(Error::Malformed(format!(
                "HiSLIP payload length {length} exceeds the {MAX_PAYLOAD}-byte maximum"
            )));
        }
        let mut payload = vec![0u8; length as usize];
        reader.read_exact(&mut payload)?;
        Ok(Self {
            message_type,
            control,
            parameter,
            payload,
        })
    }

    /// Write this message.
    pub fn write_to(&self, writer: &mut impl Write) -> Result<()> {
        writer.write_all(&self.encode())?;
        writer.flush()?;
        Ok(())
    }
}

/// A HiSLIP connection to one instrument.
#[derive(Debug)]
pub struct HiSlipTransport {
    sync: TcpStream,
    asynchronous: TcpStream,
    /// The MessageID of the last client message, for synchronized mode.
    message_id: u32,
    description: String,
}

impl HiSlipTransport {
    /// Open both channels and perform the initialization handshake.
    pub fn connect(target: &Target) -> Result<Self> {
        let address = SocketAddr::new(target.address, target.effective_port());
        let timeout = target.timeout;

        let mut sync = TcpStream::connect_timeout(&address, timeout)?;
        sync.set_read_timeout(Some(timeout))?;
        sync.set_write_timeout(Some(timeout))?;
        let _ = sync.set_nodelay(true);

        // Initialize: version in the upper 16 bits, vendor id (none) below.
        // HiSLIP sub-addresses are VISA resource names ("hislip0" by
        // default); Target.device_name defaults to VXI-11's "inst0", which is
        // not one, so fall back to the HiSLIP default.
        let sub_address = if target.device_name.starts_with("hislip") {
            target.device_name.as_str()
        } else {
            "hislip0"
        };
        let parameter = u32::from(PROTOCOL_VERSION) << 16;
        Message::new(message::INITIALIZE, 0, parameter, sub_address.as_bytes())
            .write_to(&mut sync)?;

        let response = Message::read_from(&mut sync)?;
        if response.message_type != message::INITIALIZE_RESPONSE {
            return Err(unexpected(&response, "InitializeResponse"));
        }
        let negotiated = (response.parameter >> 16) as u16;
        let session_id = response.parameter as u16;
        // Control bits: 0 overlap mode, 1 encryption mandatory, 2 TLS
        // transaction follows (IVI-6.1 Table 12).
        if response.control & 0b001 != 0 {
            return Err(Error::Unsupported(
                "HiSLIP overlapped mode is not supported (the server prefers it)".to_string(),
            ));
        }
        if response.control & 0b010 != 0 {
            return Err(Error::Unsupported(
                "HiSLIP encryption is mandatory on this server".to_string(),
            ));
        }
        if response.control & 0b100 != 0 {
            return Err(Error::Unsupported(
                "HiSLIP secure connection (TLS) is required by this server".to_string(),
            ));
        }

        let mut asynchronous = TcpStream::connect_timeout(&address, timeout)?;
        asynchronous.set_read_timeout(Some(timeout))?;
        asynchronous.set_write_timeout(Some(timeout))?;
        let _ = asynchronous.set_nodelay(true);

        Message::new(message::ASYNC_INITIALIZE, 0, u32::from(session_id), b"")
            .write_to(&mut asynchronous)?;
        let async_response = Message::read_from(&mut asynchronous)?;
        if async_response.message_type != message::ASYNC_INITIALIZE_RESPONSE {
            return Err(unexpected(&async_response, "AsyncInitializeResponse"));
        }

        Ok(Self {
            sync,
            asynchronous,
            message_id: 0,
            description: format!(
                "HiSLIP {} (session {session_id}, protocol {}.{})",
                address,
                negotiated >> 8,
                negotiated & 0xff
            ),
        })
    }

    /// The MessageID for the next client message: synchronized mode
    /// increments by two (IVI-6.1 §3.1.2).
    fn next_message_id(&mut self) -> u32 {
        let id = self.message_id;
        self.message_id = self.message_id.wrapping_add(2);
        id
    }
}

fn unexpected(message: &Message, expected: &str) -> Error {
    Error::Malformed(format!(
        "unexpected HiSLIP message type {} (expected {expected})",
        message.message_type
    ))
}

impl ScpiTransport for HiSlipTransport {
    fn send(&mut self, command: &str) -> Result<()> {
        let mut bytes = command.as_bytes().to_vec();
        let mut control = 0;
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
            // The terminator is the response message terminator, so flag it as
            // delivered (control code bit 0).
            control = 1;
        }
        let id = self.next_message_id();
        Message::new(message::DATA_END, control, id, &bytes).write_to(&mut self.sync)
    }

    fn receive(&mut self) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        loop {
            let message = Message::read_from(&mut self.sync)?;
            match message.message_type {
                message::DATA => data.extend_from_slice(&message.payload),
                message::DATA_END => {
                    data.extend_from_slice(&message.payload);
                    strip_response_terminator(&mut data);
                    return Ok(data);
                }
                // An asynchronous SRQ or lock event can arrive mid-exchange;
                // it is not part of the response, so keep reading.
                message::INTERRUPTED => continue,
                message::ERROR | message::FATAL_ERROR => {
                    return Err(Error::Other(format!(
                        "HiSLIP error {}: {}",
                        message.parameter,
                        String::from_utf8_lossy(&message.payload)
                    )));
                }
                other => {
                    return Err(Error::Malformed(format!(
                        "unexpected HiSLIP message type {other} while reading a response"
                    )));
                }
            }
        }
    }

    fn close(&mut self) -> Result<()> {
        use std::net::Shutdown;
        let _ = self.sync.shutdown(Shutdown::Both);
        let _ = self.asynchronous.shutdown(Shutdown::Both);
        Ok(())
    }

    fn set_timeout(&mut self, timeout: std::time::Duration) -> Result<()> {
        self.sync.set_read_timeout(Some(timeout))?;
        self.sync.set_write_timeout(Some(timeout))?;
        self.asynchronous.set_read_timeout(Some(timeout))?;
        self.asynchronous.set_write_timeout(Some(timeout))?;
        Ok(())
    }

    fn description(&self) -> String {
        self.description.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Transport;
    use std::io::Cursor;
    use std::net::{IpAddr, Ipv4Addr, TcpListener};
    use std::thread::JoinHandle;
    use std::time::Duration;

    /// A minimal in-process HiSLIP server: handshake, then canned responses.
    ///
    /// It is deliberately strict about the handshake so a client regression
    /// (wrong message type, session id or prologue) fails the test.
    fn spawn_fake_server(control: u8) -> (u16, JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            // Synchronous channel.
            let (mut sync, _) = listener.accept().expect("sync accept");
            let init = Message::read_from(&mut sync).expect("initialize");
            assert_eq!(init.message_type, message::INITIALIZE);
            assert_eq!((init.parameter >> 16) as u16, PROTOCOL_VERSION);
            assert_eq!(init.payload, b"hislip0");
            let parameter = (u32::from(PROTOCOL_VERSION) << 16) | 7; // session 7
            Message::new(message::INITIALIZE_RESPONSE, control, parameter, b"")
                .write_to(&mut sync)
                .expect("initialize response");
            // A refusal client abandons the connection here; don't wait for an
            // asynchronous channel that will never come.
            if control != 0 {
                return;
            }

            // Asynchronous channel.
            let (mut asynchronous, _) = listener.accept().expect("async accept");
            let async_init = Message::read_from(&mut asynchronous).expect("async initialize");
            assert_eq!(async_init.message_type, message::ASYNC_INITIALIZE);
            assert_eq!(async_init.parameter, 7);
            Message::new(message::ASYNC_INITIALIZE_RESPONSE, 0, 0, b"")
                .write_to(&mut asynchronous)
                .expect("async initialize response");

            // Serve commands until the client disconnects.
            while let Ok(request) = Message::read_from(&mut sync) {
                if request.message_type != message::DATA_END {
                    continue;
                }
                let command = String::from_utf8_lossy(&request.payload).trim().to_string();
                let id = request.parameter;
                match command.as_str() {
                    "*IDN?" => {
                        Message::new(message::DATA, 0, id, b"FAKE,")
                            .write_to(&mut sync)
                            .unwrap();
                        Message::new(message::DATA, 0, id, b"HiSLIP,1.0\n")
                            .write_to(&mut sync)
                            .unwrap();
                        Message::new(message::DATA_END, 0, id, b"")
                            .write_to(&mut sync)
                            .unwrap();
                    }
                    "*OPC?" => {
                        Message::new(message::DATA_END, 0, id, b"1\n")
                            .write_to(&mut sync)
                            .unwrap();
                    }
                    "BINARY?" => {
                        Message::new(message::DATA_END, 0, id, &[0x00, 0xFF, 0x10])
                            .write_to(&mut sync)
                            .unwrap();
                    }
                    "LONG?" => {
                        for chunk in [b"one,".as_slice(), b"two,".as_slice()] {
                            Message::new(message::DATA, 0, id, chunk)
                                .write_to(&mut sync)
                                .unwrap();
                        }
                        Message::new(message::DATA_END, 0, id, b"three\n")
                            .write_to(&mut sync)
                            .unwrap();
                    }
                    // A write: no response.
                    _ => {}
                }
            }
        });
        (port, handle)
    }

    fn target(port: u16) -> Target {
        Target::new(IpAddr::V4(Ipv4Addr::LOCALHOST), Transport::HiSlip)
            .with_port(port)
            .with_timeout(Duration::from_secs(2))
    }

    #[test]
    fn test_message_header_round_trip() {
        let message = Message::new(message::DATA, 1, 0x1234_5678, b"abc");
        let encoded = message.encode();
        assert_eq!(&encoded[0..2], b"HS");
        assert_eq!(encoded.len(), 16 + 3);
        let decoded = Message::read_from(&mut Cursor::new(encoded)).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn test_message_rejects_bad_prologue_and_truncation() {
        let mut bad = Message::new(message::DATA, 0, 0, b"").encode();
        bad[0] = b'X';
        let error = Message::read_from(&mut Cursor::new(bad))
            .unwrap_err()
            .to_string();
        assert!(error.contains("prologue"), "{error}");

        // A header promising five payload bytes with only two present.
        let mut short = Message::new(message::DATA, 0, 0, b"hello").encode();
        short.truncate(16 + 2);
        assert!(Message::read_from(&mut Cursor::new(short)).is_err());

        // A header claiming an enormous payload is refused before allocating.
        let mut huge = Message::new(message::DATA, 0, 0, b"").encode();
        huge[8..16].copy_from_slice(&(MAX_PAYLOAD + 1).to_be_bytes());
        let error = Message::read_from(&mut Cursor::new(huge))
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeds"), "{error}");
    }

    #[test]
    fn test_query_reassembles_and_strips_terminator() {
        let (port, server) = spawn_fake_server(0);
        let mut transport = HiSlipTransport::connect(&target(port)).expect("connect");
        assert_eq!(
            transport.query("*IDN?").unwrap(),
            b"FAKE,HiSLIP,1.0".to_vec()
        );
        assert_eq!(transport.query("*OPC?").unwrap(), b"1".to_vec());
        // A multi-chunk response is stitched back together.
        assert_eq!(transport.query("LONG?").unwrap(), b"one,two,three".to_vec());
        // Binary responses survive untouched.
        assert_eq!(transport.query("BINARY?").unwrap(), vec![0x00, 0xFF, 0x10]);
        // A write produces no response and must not poison the next query.
        transport.send(":RUN").unwrap();
        assert_eq!(transport.query("*OPC?").unwrap(), b"1".to_vec());
        assert!(transport.description().contains("session 7"));
        transport.close().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn test_overlapped_server_is_refused() {
        let (port, server) = spawn_fake_server(0b001);
        let error = HiSlipTransport::connect(&target(port))
            .unwrap_err()
            .to_string();
        assert!(error.contains("overlapped"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn test_encryption_and_tls_are_refused() {
        for (control, needle) in [(0b010, "encryption"), (0b100, "TLS")] {
            let (port, server) = spawn_fake_server(control);
            let error = HiSlipTransport::connect(&target(port))
                .unwrap_err()
                .to_string();
            assert!(error.contains(needle), "{error}");
            server.join().unwrap();
        }
    }
}
