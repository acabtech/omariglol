//! USBTMC transport: SCPI over USB, implementing [`ScpiTransport`].
//!
//! USBTMC wraps SCPI messages in a fixed 12-byte bulk header in each direction.
//! Because it is a `ScpiTransport`, the DS1054Z over USB reuses the entire SCPI
//! path — the driver command surface, screenshots, benchmarking, measurement and
//! the Python API all work unchanged.

use crate::device::Target;
use crate::error::{Error, Result};
use crate::transport::ScpiTransport;

/// Size of the USBTMC bulk message header, in bytes.
const HEADER_LEN: usize = 12;

/// `DEV_DEP_MSG_OUT`: a message from the host to the device.
const MSG_DEV_DEP_MSG_OUT: u8 = 1;

/// `REQUEST_DEV_DEP_MSG_IN`: the host asks the device for a message.
const MSG_REQUEST_DEV_DEP_MSG_IN: u8 = 2;

/// The `EOM` (end of message) transfer attribute bit.
const EOM: u8 = 0x01;

/// How many bytes to request per bulk-in round trip.
///
/// Kept at 64 KiB: some USBTMC instruments, including the Rigol DS1000Z, stall
/// when asked for a larger single transfer. Larger responses are read in
/// several chunks until the `EOM` attribute is set.
const MAX_TRANSFER: usize = 64 * 1024;

const TERMINATOR: u8 = b'\n';

/// Validate the payload length a device announces in a bulk-in header.
///
/// The host never requests more than [`MAX_TRANSFER`] bytes, so a larger
/// declaration cannot be satisfied by the fixed-size read buffer. Reject it as
/// a protocol error rather than letting it drive an out-of-bounds slice or
/// leave the receive loop waiting for bytes that cannot arrive.
fn validate_declared_len(declared: usize) -> Result<()> {
    if declared > MAX_TRANSFER {
        return Err(Error::UsbTmc(format!(
            "bulk-in payload length {declared} exceeds maximum transfer size {MAX_TRANSFER}"
        )));
    }
    Ok(())
}

/// Verify that a bulk-in header echoes the request's `bTag`/`bTagInverse`.
///
/// Per the USBTMC specification the device must echo both bytes; a mismatch
/// means the response is stale, duplicated or misordered and must not be
/// attributed to the current request.
fn validate_btag_echo(header: &[u8], tag: u8) -> Result<()> {
    if header.len() < 3 || header[1] != tag || header[2] != !tag {
        let inverse = !tag;
        return Err(Error::UsbTmc(format!(
            "bulk-in bTag mismatch: expected {tag}={inverse}, got {}/{}",
            header.get(1).copied().unwrap_or(0),
            header.get(2).copied().unwrap_or(0)
        )));
    }
    Ok(())
}

/// Return the end offset of a bulk-in payload, rejecting a short transfer.
///
/// `declared` is the payload length from the header and `filled` is how many
/// bytes (header included) actually arrived. A zero-length packet can end the
/// read early; that must be reported as an error rather than exposed as
/// zero-filled payload bytes.
fn payload_end(declared: usize, filled: usize) -> Result<usize> {
    let end = HEADER_LEN + declared;
    if filled < end {
        return Err(Error::UsbTmc(format!(
            "short bulk-in payload: received {} of {declared} declared bytes",
            filled.saturating_sub(HEADER_LEN)
        )));
    }
    Ok(end)
}

#[cfg(feature = "usb")]
pub use real::UsbTmcTransport;

#[cfg(not(feature = "usb"))]
pub use stub::UsbTmcTransport;

#[cfg(feature = "usb")]
mod real {
    use super::*;
    use crate::usb::backend::UsbHandle;
    use std::time::Duration;

    /// A live USBTMC connection to an instrument.
    pub struct UsbTmcTransport {
        handle: UsbHandle,
        btag: u8,
        closed: bool,
    }

    impl UsbTmcTransport {
        /// Open a USBTMC connection for `target`.
        pub fn connect(target: &Target) -> Result<Self> {
            let selector = target.usb.clone().ok_or_else(|| {
                Error::Usb("USB target has no vendor/product selector".to_string())
            })?;
            let handle = UsbHandle::open(&selector, target.timeout)?;
            Ok(Self {
                handle,
                btag: 0,
                closed: false,
            })
        }

        /// The next bulk message tag, kept in `1..=255`.
        fn next_tag(&mut self) -> u8 {
            self.btag = self.btag.wrapping_add(1);
            if self.btag == 0 {
                self.btag = 1;
            }
            self.btag
        }

        /// Write every byte to the bulk-out endpoint.
        fn write_all(&self, mut data: &[u8]) -> Result<()> {
            while !data.is_empty() {
                match self.handle.write_bulk(data) {
                    Ok(0) => {
                        return Err(Error::UsbTmc("short bulk-out write (0 bytes)".to_string()));
                    }
                    Ok(written) => data = &data[written..],
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        }

        /// Fill `buf` completely from the bulk-in endpoint.
        fn read_exact(&self, buf: &mut [u8]) -> Result<()> {
            let mut filled = 0;
            while filled < buf.len() {
                match self.handle.read_bulk(&mut buf[filled..]) {
                    Ok(0) => {
                        return Err(Error::UsbTmc("short bulk-in read (0 bytes)".to_string()));
                    }
                    Ok(read) => filled += read,
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        }
    }

    impl ScpiTransport for UsbTmcTransport {
        fn send(&mut self, command: &str) -> Result<()> {
            let mut payload = command.as_bytes().to_vec();
            if payload.last() != Some(&TERMINATOR) {
                payload.push(TERMINATOR);
            }

            let tag = self.next_tag();
            let mut message = Vec::with_capacity(HEADER_LEN + payload.len());
            message.push(MSG_DEV_DEP_MSG_OUT);
            message.push(tag);
            message.push(!tag);
            message.push(0);
            message.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            message.push(EOM);
            message.extend_from_slice(&[0, 0, 0]);
            message.extend_from_slice(&payload);

            self.write_all(&message)
        }

        fn receive(&mut self) -> Result<Vec<u8>> {
            let mut data = Vec::new();
            loop {
                let tag = self.next_tag();

                // Ask the device for the next chunk of its response.
                let mut request = [0u8; HEADER_LEN];
                request[0] = MSG_REQUEST_DEV_DEP_MSG_IN;
                request[1] = tag;
                request[2] = !tag;
                request[3] = 0;
                request[4..8].copy_from_slice(&(MAX_TRANSFER as u32).to_le_bytes());
                // No termchar: rely on the EOM attribute instead.
                request[8] = 0;
                self.write_all(&request)?;

                // The device often coalesces the 12-byte header and the payload
                // into a single bulk-in transfer. Reading a 12-byte header first
                // would then overflow, so read into a header+payload buffer and
                // parse the announced length out of it.
                let mut buf = vec![0u8; HEADER_LEN + MAX_TRANSFER];
                let mut filled = 0usize;
                let mut payload_len = None;
                let mut zero_reads = 0u32;
                loop {
                    let read = self.handle.read_bulk(&mut buf[filled..])?;
                    if read == 0 {
                        // A USBTMC device may emit a zero-length packet while it
                        // is still preparing a large response (the DS1000Z does
                        // this while rendering a screenshot). Treat it as "not
                        // ready yet" and retry briefly before giving up.
                        if filled >= HEADER_LEN {
                            break;
                        }
                        zero_reads += 1;
                        if zero_reads > 200 {
                            return Err(Error::UsbTmc(
                                "no data after 200 zero-length reads".to_string(),
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    filled += read;
                    zero_reads = 0;
                    if payload_len.is_none() && filled >= HEADER_LEN {
                        if buf[0] != MSG_REQUEST_DEV_DEP_MSG_IN {
                            return Err(Error::UsbTmc(format!(
                                "unexpected bulk-in message id {}",
                                buf[0]
                            )));
                        }
                        // The device must echo the bTag/bTagInverse of the
                        // request; a mismatch means this header answers a
                        // stale, duplicated or misordered transfer.
                        validate_btag_echo(&buf, tag)?;
                        let declared =
                            u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
                        // The buffer is only HEADER_LEN + MAX_TRANSFER long, so
                        // an over-long declaration could never be satisfied and
                        // must not reach the slice below.
                        validate_declared_len(declared)?;
                        payload_len = Some(declared);
                    }
                    if let Some(len) = payload_len
                        && filled >= HEADER_LEN + len
                    {
                        break;
                    }
                }

                let len = payload_len.unwrap_or(0);
                let attributes = buf[8];
                let end = payload_end(len, filled)?;
                if data.len().saturating_add(len) > crate::transport::raw::MAX_RESPONSE {
                    return Err(Error::Malformed(format!(
                        "USBTMC response exceeds MAX_RESPONSE ({} bytes)",
                        crate::transport::raw::MAX_RESPONSE
                    )));
                }
                data.extend_from_slice(&buf[HEADER_LEN..end]);

                if attributes & EOM != 0 || len == 0 {
                    break;
                }
            }

            // Strip the transport terminator, but never eat a payload byte of a
            // definite-length binary block (a screenshot, say).
            crate::transport::strip_response_terminator(&mut data);
            Ok(data)
        }

        fn close(&mut self) -> Result<()> {
            // The handle releases the interface and reattaches the kernel driver
            // on drop; there is no USBTMC link to tear down.
            self.closed = true;
            Ok(())
        }

        fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
            self.handle.set_timeout(timeout);
            Ok(())
        }

        fn read_status_byte(&mut self) -> Result<u8> {
            self.handle.read_status_byte()
        }

        fn device_clear(&mut self) -> Result<()> {
            self.handle.device_clear()
        }

        fn device_trigger(&mut self) -> Result<()> {
            // USBTMC has no separate trigger endpoint; `*TRG` is the portable
            // SCPI equivalent and is what instruments implement.
            self.send("*TRG")
        }

        fn description(&self) -> String {
            format!("USBTMC (interface {})", self.handle.interface())
        }
    }
}

#[cfg(not(feature = "usb"))]
mod stub {
    use super::*;

    /// A placeholder that reports USB support as not compiled in.
    pub struct UsbTmcTransport {
        _private: (),
    }

    impl UsbTmcTransport {
        /// Always fails: the `usb` feature was not enabled at build time.
        pub fn connect(_target: &Target) -> Result<Self> {
            Err(Error::Unsupported(
                "USBTMC support was not compiled in; rebuild with the `usb` feature".to_string(),
            ))
        }
    }

    impl ScpiTransport for UsbTmcTransport {
        fn send(&mut self, _command: &str) -> Result<()> {
            Err(Error::Unsupported(
                "USBTMC support was not compiled in".to_string(),
            ))
        }

        fn receive(&mut self) -> Result<Vec<u8>> {
            Err(Error::Unsupported(
                "USBTMC support was not compiled in".to_string(),
            ))
        }

        fn close(&mut self) -> Result<()> {
            Ok(())
        }

        fn description(&self) -> String {
            "USBTMC (unavailable; `usb` feature disabled)".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a `DEV_DEP_MSG_OUT` header and verify its fields.
    #[test]
    fn test_bulk_out_header_layout() {
        let payload = b":RUN\n";
        let tag = 7u8;
        let mut message = vec![MSG_DEV_DEP_MSG_OUT, tag, !tag, 0];
        message.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        message.push(EOM);
        message.extend_from_slice(&[0, 0, 0]);

        assert_eq!(message.len(), HEADER_LEN);
        assert_eq!(message[0], MSG_DEV_DEP_MSG_OUT);
        assert_eq!(message[1], tag);
        assert_eq!(message[2], !tag);
        assert_eq!(
            u32::from_le_bytes([message[4], message[5], message[6], message[7]]) as usize,
            payload.len()
        );
        assert_eq!(message[8] & EOM, EOM);
    }

    #[test]
    fn test_bulk_in_btag_echo_is_validated() {
        let tag = 42u8;

        // A correct bulk-in header echoes both bTag and its inverse.
        let mut header = vec![MSG_REQUEST_DEV_DEP_MSG_IN, tag, !tag, 0];
        header.extend_from_slice(&(MAX_TRANSFER as u32).to_le_bytes());
        header.push(EOM);
        header.extend_from_slice(&[0, 0, 0]);
        assert_eq!(header.len(), HEADER_LEN);
        assert!(validate_btag_echo(&header, tag).is_ok());

        // A stale or duplicated response carries the wrong tag.
        let stale = vec![
            MSG_REQUEST_DEV_DEP_MSG_IN,
            tag.wrapping_sub(1),
            !tag.wrapping_sub(1),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        match validate_btag_echo(&stale, tag) {
            Err(Error::UsbTmc(message)) => assert!(message.contains("bTag mismatch")),
            other => panic!("expected Error::UsbTmc, got {other:?}"),
        }

        // A wrong bTagInverse is rejected even when bTag matches.
        let bad_inverse = vec![
            MSG_REQUEST_DEV_DEP_MSG_IN,
            tag,
            tag,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        assert!(validate_btag_echo(&bad_inverse, tag).is_err());

        // A header too short to carry the tag cannot be verified.
        assert!(validate_btag_echo(&header[..2], tag).is_err());
    }

    #[test]
    fn test_terminator_is_newline() {
        assert_eq!(TERMINATOR, b'\n');
    }

    #[test]
    fn test_declared_len_bounded_by_max_transfer() {
        assert!(validate_declared_len(0).is_ok());
        assert!(validate_declared_len(MAX_TRANSFER).is_ok());
        match validate_declared_len(MAX_TRANSFER + 1) {
            Err(Error::UsbTmc(message)) => assert!(message.contains("exceeds maximum")),
            other => panic!("expected Error::UsbTmc, got {other:?}"),
        }
    }

    #[test]
    fn test_payload_end_rejects_short_transfer() {
        assert_eq!(payload_end(4, HEADER_LEN + 4).unwrap(), HEADER_LEN + 4);
        match payload_end(4, HEADER_LEN + 2) {
            Err(Error::UsbTmc(message)) => assert!(message.contains("short bulk-in")),
            other => panic!("expected Error::UsbTmc, got {other:?}"),
        }
    }
}
