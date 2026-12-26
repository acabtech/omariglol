//! Raw TCP SCPI transport (the `lxi scpi --raw` path).
//!
//! Instruments supporting the LXI "raw socket" convention listen on TCP 5025
//! and speak bare SCPI terminated by `\n`, with no RPC framing at all.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

use super::ScpiTransport;
use crate::device::Target;
use crate::error::{Error, Result};

/// The IANA-assigned LXI raw socket port.
pub const DEFAULT_RAW_PORT: u16 = 5025;

/// Upper bound on a single raw response, so an instrument that never sends a
/// terminator cannot exhaust memory.
pub const MAX_RESPONSE: usize = 32 * 1024 * 1024;

/// The SCPI terminator.
const TERMINATOR: u8 = b'\n';

/// A raw TCP connection to an instrument's SCPI socket.
pub struct RawTransport {
    stream: TcpStream,
    timeout: Duration,
    /// Bytes already read past the terminator, kept for the next receive.
    pending: Vec<u8>,
    /// A definite-length block was returned but its trailing terminator has
    /// not been consumed yet (it may arrive in a later segment).
    awaiting_block_terminator: bool,
    addr: SocketAddr,
}

impl RawTransport {
    pub fn connect(target: &Target) -> Result<Self> {
        let port = target.port.unwrap_or(DEFAULT_RAW_PORT);
        let addr = SocketAddr::new(target.address, port);
        let stream = TcpStream::connect_timeout(&addr, target.timeout)?;
        stream.set_read_timeout(Some(target.timeout))?;
        stream.set_write_timeout(Some(target.timeout))?;
        Ok(Self {
            stream,
            timeout: target.timeout,
            pending: Vec::new(),
            awaiting_block_terminator: false,
            addr,
        })
    }

    /// The socket address this transport is connected to.
    pub fn peer(&self) -> SocketAddr {
        self.addr
    }

    /// Set the read timeout for subsequent reads.
    pub fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.stream.set_read_timeout(Some(timeout))?;
        self.timeout = timeout;
        Ok(())
    }

    /// Pull one newline-terminated line out of `pending`, if one is buffered.
    ///
    /// The terminator (and a preceding `\r`, for CRLF instruments) is stripped.
    fn take_line(&mut self) -> Option<Vec<u8>> {
        let pos = self.pending.iter().position(|&b| b == TERMINATOR)?;
        let mut line: Vec<u8> = self.pending.drain(..=pos).collect();
        line.pop(); // drop the '\n'
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(line)
    }

    /// Consume the line terminator that follows a definite-length block.
    ///
    /// A block's declared length covers only its payload, but instruments still
    /// terminate the response with `\n` (or `\r\n`). Leaving that terminator in
    /// `pending` would make the next `receive` return an empty line and push the
    /// real reply one call late.
    ///
    /// This only handles a terminator that is already buffered; `receive` deals
    /// with one that arrives in a later segment via
    /// [`Self::awaiting_block_terminator`].
    fn consume_buffered_block_terminator(&mut self) {
        if !self.awaiting_block_terminator {
            return;
        }
        match self.pending.first() {
            Some(&b'\r') => {
                // A lone CR may be the first half of a CRLF split across
                // segments: wait for the next receive rather than guessing.
                if self.pending.len() >= 2 {
                    if self.pending[1] == TERMINATOR {
                        self.pending.drain(..2);
                    } else {
                        // A bare CR terminator.
                        self.pending.remove(0);
                    }
                    self.awaiting_block_terminator = false;
                }
            }
            Some(&TERMINATOR) => {
                self.pending.remove(0);
                self.awaiting_block_terminator = false;
            }
            Some(_) => {
                // The stream has already moved on to the next reply, so there
                // is no terminator to consume.
                self.awaiting_block_terminator = false;
            }
            None => {}
        }
    }
}

impl ScpiTransport for RawTransport {
    fn send(&mut self, command: &str) -> Result<()> {
        let mut data = command.as_bytes().to_vec();
        if data.last() != Some(&TERMINATOR) {
            data.push(TERMINATOR);
        }
        self.stream.write_all(&data)?;
        self.stream.flush()?;
        Ok(())
    }

    fn receive(&mut self) -> Result<Vec<u8>> {
        let mut buf = [0u8; 4096];
        // A previous definite-length block may have ended before its terminator
        // arrived. Strip that terminator now, reading one more segment if
        // necessary, instead of returning it as an empty line.
        while self.awaiting_block_terminator {
            let need_more = self.pending.is_empty()
                || (self.pending.first() == Some(&b'\r') && self.pending.len() == 1);
            if need_more {
                let n = self.stream.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                self.pending.extend_from_slice(&buf[..n]);
                if self.pending.len() > MAX_RESPONSE {
                    return Err(Error::Malformed(format!(
                        "raw response exceeds MAX_RESPONSE ({} bytes)",
                        MAX_RESPONSE
                    )));
                }
                continue;
            }
            self.consume_buffered_block_terminator();
        }
        loop {
            // A definite-length IEEE-488.2 block declares its own size, so read
            // exactly that many bytes rather than waiting for a newline that a
            // binary payload may never contain. This is what makes large binary
            // reads — screenshots — both correct and fast over the raw socket:
            // the whole image streams in at TCP speed instead of being truncated
            // at the first `\n` byte inside the pixel data.
            if let Some(total) = super::declared_block_len(&self.pending) {
                while self.pending.len() < total {
                    let n = self.stream.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    self.pending.extend_from_slice(&buf[..n]);
                    if self.pending.len() > MAX_RESPONSE {
                        return Err(Error::Malformed(format!(
                            "raw response exceeds MAX_RESPONSE ({} bytes)",
                            MAX_RESPONSE
                        )));
                    }
                }
                if self.pending.len() < total {
                    return Err(Error::Io(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        format!(
                            "short IEEE-488.2 block: expected {total} bytes, got {}",
                            self.pending.len()
                        ),
                    )));
                }
                let block: Vec<u8> = self.pending.drain(..total).collect();
                self.awaiting_block_terminator = true;
                self.consume_buffered_block_terminator();
                return Ok(block);
            }

            // A complete newline-terminated line already buffered?
            if let Some(line) = self.take_line() {
                return Ok(line);
            }

            let n = self.stream.read(&mut buf)?;
            if n == 0 {
                // The peer closed. Hand back whatever is buffered, or report
                // EOF when there is nothing to return.
                if self.pending.is_empty() {
                    return Err(Error::Io(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "raw socket closed before a response was received",
                    )));
                }
                let mut line = std::mem::take(&mut self.pending);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }

            self.pending.extend_from_slice(&buf[..n]);
            if self.pending.len() > MAX_RESPONSE {
                return Err(Error::Malformed(format!(
                    "raw response exceeds MAX_RESPONSE ({} bytes) without a terminator",
                    MAX_RESPONSE
                )));
            }
        }
    }

    fn close(&mut self) -> Result<()> {
        // Best effort: the peer may already be gone.
        let _ = self.stream.shutdown(Shutdown::Both);
        Ok(())
    }

    fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        RawTransport::set_timeout(self, timeout)
    }

    fn description(&self) -> String {
        format!("raw TCP {}", self.addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Transport;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    /// Start a one-shot TCP server on an ephemeral port and run `handler`
    /// against the first accepted connection.
    fn spawn_server<F>(handler: F) -> (SocketAddr, thread::JoinHandle<()>)
    where
        F: FnOnce(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                handler(stream);
            }
        });
        (addr, handle)
    }

    fn connect_to(addr: SocketAddr) -> RawTransport {
        let target = Target {
            address: addr.ip(),
            transport: Transport::Raw,
            port: Some(addr.port()),
            usb: None,
            device_name: "inst0".to_string(),
            timeout: Duration::from_secs(2),
        };
        RawTransport::connect(&target).unwrap()
    }

    #[test]
    fn test_raw_connect() {
        let (addr, handle) = spawn_server(|_s| {});
        let transport = connect_to(addr);
        assert_eq!(transport.peer(), addr);
        let _ = handle.join();
    }

    #[test]
    fn test_raw_send() {
        let (tx, rx) = mpsc::channel();
        let (addr, handle) = spawn_server(move |mut s| {
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            while let Ok(n) = s.read(&mut byte) {
                if n == 0 || byte[0] == TERMINATOR {
                    break;
                }
                buf.push(byte[0]);
            }
            let _ = tx.send(buf);
        });
        let mut transport = connect_to(addr);
        transport.send("*IDN?").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), b"*IDN?");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_receive() {
        let (addr, handle) = spawn_server(|mut s| {
            let _ = s.write_all(b"hello\n");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), b"hello");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_partial_read() {
        let (addr, handle) = spawn_server(|mut s| {
            let _ = s.write_all(b"par");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(50));
            let _ = s.write_all(b"tial\n");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), b"partial");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_response_split_across_packets() {
        let (addr, handle) = spawn_server(|mut s| {
            for chunk in [&b"one "[..], &b"two "[..], &b"three\n"[..]] {
                let _ = s.write_all(chunk);
                let _ = s.flush();
                thread::sleep(Duration::from_millis(30));
            }
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), b"one two three");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_response_without_terminator_bounded() {
        let (addr, handle) = spawn_server(|mut s| {
            let _ = s.write_all(b"x");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        // Pretend a full response with no terminator is already buffered; the
        // next byte must trip the MAX_RESPONSE guard rather than grow forever.
        transport.pending = vec![b'a'; MAX_RESPONSE];
        let err = transport.receive().unwrap_err();
        assert!(matches!(err, Error::Malformed(_)));
        let _ = handle.join();
    }

    #[test]
    fn test_raw_receive_definite_block_with_newline_in_payload() {
        // A definite-length block whose binary payload contains a `\n` must be
        // read in full, not truncated at the newline. The whole block (header
        // included) is returned; the screenshot layer strips the header.
        let payload: &[u8] = b"BM\x00\x0a\x00binary\x0a\x00";
        let mut block = format!("#2{:02}", payload.len()).into_bytes();
        block.extend_from_slice(payload);
        let expected = block.clone();
        let (addr, handle) = spawn_server(move |mut s| {
            let _ = s.write_all(&block);
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), expected);
        let _ = handle.join();
    }

    #[test]
    fn test_raw_block_terminator_does_not_desync_next_query() {
        // An instrument answers `#15hello\n`, then the next query's text reply.
        // The trailing `\n` must be consumed with the block, not returned as an
        // empty line ahead of the real response.
        let (addr, handle) = spawn_server(|mut s| {
            let _ = s.write_all(b"#15hello\n*IDN? reply\n");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), b"#15hello");
        assert_eq!(transport.receive().unwrap(), b"*IDN? reply");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_block_crlf_terminator_consumed() {
        let (addr, handle) = spawn_server(|mut s| {
            let _ = s.write_all(b"#15hello\r\nnext\r\n");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), b"#15hello");
        assert_eq!(transport.receive().unwrap(), b"next");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_block_terminator_arriving_in_later_segment() {
        // The block data and its trailing terminator arrive in separate
        // segments. The next receive must strip the late terminator instead of
        // returning an empty line ahead of the real reply.
        let (addr, handle) = spawn_server(|mut s| {
            let _ = s.write_all(b"#15hello");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(50));
            let _ = s.write_all(b"\r\n*IDN? reply\n");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), b"#15hello");
        assert_eq!(transport.receive().unwrap(), b"*IDN? reply");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_block_terminator_split_between_cr_and_lf() {
        // A CRLF terminator whose two bytes land in different segments must
        // still be consumed as one terminator.
        let (addr, handle) = spawn_server(|mut s| {
            let _ = s.write_all(b"#15hello");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(50));
            let _ = s.write_all(b"\r");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(50));
            let _ = s.write_all(b"\nnext\n");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), b"#15hello");
        assert_eq!(transport.receive().unwrap(), b"next");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_receive_block_split_across_packets() {
        // The block header and payload may arrive in separate TCP segments.
        let payload: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x01\x02\x03";
        let mut block = format!("#2{:02}", payload.len()).into_bytes();
        block.extend_from_slice(payload);
        let expected = block.clone();
        let (head, tail) = block.split_at(5);
        let head = head.to_vec();
        let tail = tail.to_vec();
        let (addr, handle) = spawn_server(move |mut s| {
            let _ = s.write_all(&head);
            let _ = s.flush();
            thread::sleep(Duration::from_millis(50));
            let _ = s.write_all(&tail);
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), expected);
        let _ = handle.join();
    }

    #[test]
    fn test_raw_receive_definite_block_short_eof() {
        // A definite-length block whose payload is cut short before the declared
        // length must be reported as an error, not returned as a truncated block.
        let (addr, handle) = spawn_server(|mut s| {
            // Declares 10 bytes total (#15 + 5-byte payload), but only 3 payload bytes sent.
            let _ = s.write_all(b"#15hel");
            let _ = s.flush();
            // Close immediately so the receiver sees EOF.
        });
        let mut transport = connect_to(addr);
        let err = transport.receive().unwrap_err();
        assert!(matches!(
            err,
            Error::Io(ref e) if e.kind() == ErrorKind::UnexpectedEof
        ));
        let _ = handle.join();
    }

    #[test]
    fn test_raw_bytes_past_terminator_buffered() {
        let (addr, handle) = spawn_server(|mut s| {
            let _ = s.write_all(b"first\nsecond\n");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(200));
        });
        let mut transport = connect_to(addr);
        assert_eq!(transport.receive().unwrap(), b"first");
        assert_eq!(transport.receive().unwrap(), b"second");
        let _ = handle.join();
    }

    #[test]
    fn test_raw_peer() {
        let (addr, handle) = spawn_server(|_s| {});
        let transport = connect_to(addr);
        assert_eq!(transport.peer(), addr);
        let _ = handle.join();
    }

    #[test]
    fn test_raw_set_timeout() {
        let (addr, handle) = spawn_server(|_s| {});
        let mut transport = connect_to(addr);
        transport.set_timeout(Duration::from_millis(123)).unwrap();
        assert_eq!(transport.timeout, Duration::from_millis(123));
        let _ = handle.join();
    }
}
