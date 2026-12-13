//! NI USB-6009 backend — a Rust port of librenidaq's verified transport.
//!
//! The frame grammar and every command template come from
//! [librenidaq](https://github.com/brrrassica/librenidaq)
//! (`src/usb6009.c`), which derived them exclusively from committed usbmon
//! captures of NI-DAQmx driving the device and verified them byte-identical
//! to NI's traffic round by round. Nothing here invents a new wire fact;
//! the conformance gate is that this port's frames are byte-identical to
//! librenidaq's on the same actions (round-10 evidence).
//!
//! Round 10 scope: open/settle and on-demand analog-output writes. Round 11
//! adds the AI on-demand read (16-command template + ARM + 2-byte EP2
//! result). Round 12 adds the digital I/O port (read/write/direction on
//! port0). Round 13 adds the counter input (start/read/stop on ctr0).

use std::time::Duration;

use rusb::{Context, DeviceHandle, UsbContext};

use crate::error::{Error, Result};

/// USB ID of the NI USB-6009.
pub const USB_6009_ID: (u16, u16) = (0x3923, 0x717b);

/// The single vendor interface on the device.
const INTERFACE: u8 = 0;

/// Bulk endpoint 1 OUT — the framed command channel.
const EP1_OUT: u8 = 0x01;
/// Bulk endpoint 1 IN — ACKs and framed responses.
const EP1_IN: u8 = 0x81;
/// Bulk endpoint 2 IN — raw AI results (2-byte ADC codes) and timed streams.
const EP2_IN: u8 = 0x82;

/// Wire timeout observed well above any device latency in the captures.
const CMD_TIMEOUT: Duration = Duration::from_millis(1000);

/// Bulk EP1 max packet size (full-speed device).
const EP1_MAX_PACKET: usize = 64;

/// The settle librenidaq applies after claiming the interface: an AO
/// on-demand write issued immediately after claim is ignored by the device
/// (NI's driver masks the same quirk with its multi-second EEPROM
/// calibration sweep at open).
const OPEN_SETTLE: Duration = Duration::from_millis(300);

/// Standard ACK payload from the captures: `01 00 00 00 00 02`.
const ACK_PAYLOAD: [u8; 6] = [0x01, 0x00, 0x00, 0x00, 0x00, 0x02];

/// librenidaq error codes this backend reproduces verbatim.
const ERR_BAD_ARGS: i32 = -5001;
const ERR_DEVICE_UNAVAILABLE: i32 = -5002;
const ERR_UNEXPECTED_ACK: i32 = -5005;
const ERR_INVALID_VALUE: i32 = -200077;

/// The device's AO range envelope, enforced lazily at the first write like
/// NI-DAQmx on this device (`DAQmx_AO_Max` must be within [0, 5]).
pub const AO_MAX_ENVELOPE: (f64, f64) = (0.0, 5.0);

/// The captured AI on-demand read template (librenidaq `src/usb6009.c`,
/// verbatim from `ai.pcapng`, first on-demand read at 12:07:30.998): task
/// config preamble, convert programming, start/stop, then the ARM frame
/// whose response is the ADC result itself.
const AI_ONDEMAND_PRE: [&[u8]; 5] = [
    &[0x01, 0x0f, 0x02, 0x02, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00],
    &[0x01, 0x0e, 0x02, 0x02, 0x00, 0x00, 0x00, 0x03, 0x02, 0x00],
    &[
        0x01, 0x10, 0x02, 0x02, 0x00, 0x00, 0x00, 0x00, 0x27, 0x10, 0xff, 0xff, 0xd8, 0xf0, 0xfd,
        0xfd, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00,
    ],
    &[0x01, 0x0e, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    &[0x01, 0x0f, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01],
];

/// Six-byte commands between the config block and the ARM frame.
const AI_ONDEMAND_MID: [[u8; 6]; 6] = [
    [0x01, 0x13, 0x02, 0x00, 0x00, 0x00], // start
    [0x01, 0x15, 0x02, 0x00, 0x00, 0x00], // stop
    [0x01, 0x18, 0x02, 0x00, 0x00, 0x00],
    [0x01, 0x0f, 0x02, 0x03, 0x00, 0x00],
    [0x01, 0x09, 0x02, 0x03, 0x00, 0x00],
    [0x01, 0x09, 0x02, 0x00, 0x00, 0x00],
];

/// The ARM frame: `00 14 02 03 …`. The device does NOT ack this on EP1 —
/// the response is the 2-byte ADC result itself on EP2 IN (verified in the
/// captures: ARM OUT -> EP2 IN 2 B, no EP1 frame in between).
const AI_ONDEMAND_ARM: [u8; 10] = [0x00, 0x14, 0x02, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01];

/// Post-read commands from the template (their results are ignored, like
/// librenidaq's).
const AI_ONDEMAND_POST: [[u8; 6]; 4] = [
    [0x01, 0x0b, 0x02, 0x00, 0x00, 0x00],
    [0x01, 0x0c, 0x02, 0x00, 0x00, 0x00],
    [0x01, 0x0c, 0x02, 0x03, 0x00, 0x00],
    [0x01, 0x0d, 0x02, 0x00, 0x00, 0x00],
];

/// The captured DIO port-read payload (`dio.pcapng` frame 1616). The
/// response is the extended 10-byte ACK `01 00 00 00 00 02 00 03 <V8> 00`
/// carrying the whole-port value at byte 8 (line masking is host-side).
const DIO_READ: [u8; 10] = [0x01, 0x0e, 0x02, 0x10, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00];

/// Counter input (ctr0) on-demand commands, captured in `ci.pcapng`:
/// start = arm `01 0f 02 20 …` + go `01 09 02 20 …`; each scalar read
/// `01 0e 02 20 …` gets a 10-byte extended ACK whose payload bytes 6..9 are
/// the 32-bit count (little-endian); stop is `01 0c 02 20 …`.
const CI_ARM: [u8; 10] = [0x01, 0x0f, 0x02, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
const CI_GO: [u8; 6] = [0x01, 0x09, 0x02, 0x20, 0x00, 0x00];
const CI_READ: [u8; 6] = [0x01, 0x0e, 0x02, 0x20, 0x00, 0x00];
const CI_STOP: [u8; 6] = [0x01, 0x0c, 0x02, 0x20, 0x00, 0x00];

/// Empirical code→volts fit for the on-demand template, measured by
/// librenidaq driving ao0 through its transport and reading ai0 through the
/// jumpered loopback (`loopback-sweep.txt`: 11 points 0..5 V, least-squares
/// fit, max deviation 6.4 mV). These are librenidaq's measured constants,
/// not NI's.
const AI_ONDEMAND_SLOPE: f64 = 1571.227;
const AI_ONDEMAND_INTERCEPT: f64 = -16677.86;

/// An open, settled USB-6009, ready for framed commands.
pub struct Usb6009 {
    handle: DeviceHandle<Context>,
    #[allow(dead_code)] // reattach on Drop, like the USBTMC backend
    detached_kernel_driver: bool,
}

impl std::fmt::Debug for Usb6009 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Usb6009").finish_non_exhaustive()
    }
}

/// Enumerate attached USB-6009 devices (serial number when readable).
///
/// Without the `daq` feature this is always empty.
pub fn enumerate() -> Vec<(u8, u8, Option<String>)> {
    #[cfg(feature = "daq")]
    {
        let mut found = Vec::new();
        if let Ok(context) = Context::new()
            && let Ok(devices) = context.devices()
        {
            for device in devices.iter() {
                let Ok(descriptor) = device.device_descriptor() else {
                    continue;
                };
                if descriptor.vendor_id() != USB_6009_ID.0
                    || descriptor.product_id() != USB_6009_ID.1
                {
                    continue;
                }
                let serial = device
                    .open()
                    .ok()
                    .and_then(|h| h.read_serial_number_string_ascii(&descriptor).ok())
                    .map(|s| {
                        s.chars()
                            .filter(|c| !c.is_control())
                            .collect::<String>()
                            .trim()
                            .to_string()
                    });
                found.push((device.bus_number(), device.address(), serial));
            }
        }
        found
    }
    #[cfg(not(feature = "daq"))]
    {
        Vec::new()
    }
}

impl Usb6009 {
    /// Open the first attached USB-6009, claim its interface and settle.
    ///
    /// Fails with `DAQ error -5002` when no device is present or it cannot
    /// be claimed (busy — a VM passthrough or another librenidaq program).
    pub fn open() -> Result<Self> {
        let context = Context::new().map_err(|err| Error::Usb(err.to_string()))?;
        let devices = context
            .devices()
            .map_err(|err| Error::Usb(err.to_string()))?;

        for device in devices.iter() {
            let Ok(descriptor) = device.device_descriptor() else {
                continue;
            };
            if descriptor.vendor_id() != USB_6009_ID.0 || descriptor.product_id() != USB_6009_ID.1 {
                continue;
            }
            let handle = device.open().map_err(|err| Error::Daq {
                code: ERR_DEVICE_UNAVAILABLE,
                message: format!(
                    "USB-6009 found on bus {} address {} but cannot be opened: {err} \
                         (check udev permissions)",
                    device.bus_number(),
                    device.address()
                ),
            })?;

            let mut detached_kernel_driver = false;
            if handle.kernel_driver_active(INTERFACE).unwrap_or(false) {
                handle
                    .detach_kernel_driver(INTERFACE)
                    .map_err(|err| Error::Usb(err.to_string()))?;
                detached_kernel_driver = true;
            }
            if let Err(err) = handle.claim_interface(INTERFACE) {
                // Don't leave the kernel driver detached behind a failed open.
                if detached_kernel_driver {
                    let _ = handle.attach_kernel_driver(INTERFACE);
                }
                return Err(Error::Daq {
                    code: ERR_DEVICE_UNAVAILABLE,
                    message: format!(
                        "USB-6009 interface {INTERFACE} cannot be claimed: {err} \
                         (the device is busy — a VM passthrough or another DAQ program \
                         is holding it)"
                    ),
                });
            }

            // The settle quirk (see OPEN_SETTLE): writes issued right after
            // claim are swallowed by the device.
            std::thread::sleep(OPEN_SETTLE);

            return Ok(Self {
                handle,
                detached_kernel_driver,
            });
        }

        Err(Error::Daq {
            code: ERR_DEVICE_UNAVAILABLE,
            message: "no NI USB-6009 (3923:717b) attached".to_string(),
        })
    }

    /// Write `volts` to analog output `channel` (0 or 1) and return the
    /// DAC code that was sent.
    ///
    /// Enforces the device's [0, 5] envelope on the requested value with
    /// NI's `-200077`, like librenidaq's lazy `DAQmx_AO_Max` check.
    pub fn set_ao(&mut self, channel: u8, volts: f64) -> Result<u16> {
        let (lo, hi) = AO_MAX_ENVELOPE;
        if !(lo..=hi).contains(&volts) {
            return Err(Error::Daq {
                code: ERR_INVALID_VALUE,
                message: format!("value {volts} outside the AO range [{lo}, {hi}] (DAQmx_AO_Max)"),
            });
        }
        let code = ao_code_from_volts(volts);
        self.ao_write_raw(channel, code)?;
        Ok(code)
    }

    /// Send the captured on-demand AO write template for `channel`.
    pub fn ao_write_raw(&mut self, channel: u8, code: u16) -> Result<()> {
        if channel > 1 {
            return Err(Error::Daq {
                code: ERR_BAD_ARGS,
                message: format!("AO channel {channel} out of range (this device has ao0/ao1)"),
            });
        }
        // Captured template (librenidaq src/usb6009.c):
        //   01 0e 02 21 [chan u16 BE] [code u16 BE] 00 00
        let payload = ao_write_payload(channel, code);
        self.cmd(&payload)
    }

    /// Send one framed command without waiting for an ACK (used only for
    /// the AI ARM frame, whose response is the ADC result on EP2 IN).
    fn send_framed(&mut self, payload: &[u8]) -> Result<()> {
        let frame = frame_encode(payload);
        self.write_bulk_all(EP1_OUT, &frame)
    }

    fn write_bulk_all(&mut self, endpoint: u8, frame: &[u8]) -> Result<()> {
        let n = self
            .handle
            .write_bulk(endpoint, frame, CMD_TIMEOUT)
            .map_err(|err| Error::Daq {
                code: ERR_DEVICE_UNAVAILABLE,
                message: format!("bulk OUT failed: {err}"),
            })?;
        if n == frame.len() {
            Ok(())
        } else {
            Err(Error::Daq {
                code: ERR_DEVICE_UNAVAILABLE,
                message: format!("bulk OUT short write ({n} of {} bytes)", frame.len()),
            })
        }
    }

    /// One on-demand analog-input read on the captured template. Returns
    /// the raw 16-bit ADC code (big-endian bytes from EP2 IN).
    ///
    /// The template configures ai0 (the captured single-channel form);
    /// per librenidaq there is no channel parameter in this flow.
    pub fn ai_read_raw(&mut self) -> Result<u16> {
        for payload in AI_ONDEMAND_PRE {
            self.cmd(payload)?;
        }
        for payload in AI_ONDEMAND_MID {
            self.cmd(&payload)?;
        }
        // Arm: no EP1 ACK — the 2-byte ADC result arrives on EP2 IN.
        self.send_framed(&AI_ONDEMAND_ARM)?;
        let mut raw = [0u8; 2];
        let n = self
            .handle
            .read_bulk(EP2_IN, &mut raw, CMD_TIMEOUT)
            .map_err(|err| Error::Daq {
                code: ERR_DEVICE_UNAVAILABLE,
                message: format!("AI result read on EP2 failed: {err}"),
            })?;
        if n != 2 {
            return Err(Error::Daq {
                code: ERR_DEVICE_UNAVAILABLE,
                message: format!("AI result read returned {n} bytes (expected 2)"),
            });
        }
        // Post-read commands from the template; results ignored, like
        // librenidaq's.
        for payload in AI_ONDEMAND_POST {
            let _ = self.cmd(&payload);
        }
        Ok(u16::from_be_bytes(raw))
    }

    /// One on-demand analog-input read converted to volts with librenidaq's
    /// measured loopback fit (`(code - intercept) / slope`).
    pub fn ai_read_volts(&mut self) -> Result<f64> {
        let code = self.ai_read_raw()?;
        Ok(ai_volts_from_code(code))
    }

    /// Read the whole 8-line digital port (port0) and return the raw byte.
    ///
    /// Line masking is host-side, exactly like librenidaq: the device
    /// always reports all 8 lines. Reading lines configured as outputs
    /// returns the driven value.
    pub fn dio_read_port(&mut self) -> Result<u8> {
        self.send_framed(&DIO_READ)?;
        let ack = self.recv_framed()?;
        // Extended ACK: standard 6-byte ACK + status `00 03` + value byte.
        if ack.len() < 9
            || ack[..ACK_PAYLOAD.len()] != ACK_PAYLOAD
            || ack[6] != 0x00
            || ack[7] != 0x03
        {
            return Err(Error::Daq {
                code: ERR_UNEXPECTED_ACK,
                message: format!(
                    "unexpected DIO read ACK {ack:02x?} (expected {} 00 03 <value>)",
                    ACK_PAYLOAD.as_hex()
                ),
            });
        }
        Ok(ack[8])
    }

    /// Drive the output lines of the digital port with `value`.
    pub fn dio_write_port(&mut self, value: u8) -> Result<()> {
        self.cmd(&dio_write_payload(value))
    }

    /// Set the port direction mask: bit i = line i is an output
    /// (`0xff` = all 8 lines out, `0xf0` = lines 4-7 out / 0-3 in).
    pub fn dio_set_dir(&mut self, dirmask: u8) -> Result<()> {
        self.cmd(&dio_dir_payload(dirmask))
    }

    /// Arm and start ctr0 edge counting (captured arm + go pair).
    pub fn ci_start(&mut self) -> Result<()> {
        self.cmd(&CI_ARM)?;
        self.cmd(&CI_GO)
    }

    /// One scalar ctr0 count read. The extended ACK carries the 32-bit
    /// count little-endian at payload bytes 6..9.
    pub fn ci_read_count(&mut self) -> Result<u32> {
        self.send_framed(&CI_READ)?;
        let ack = self.recv_framed()?;
        if ack.len() < 10 || ack[..ACK_PAYLOAD.len()] != ACK_PAYLOAD {
            return Err(Error::Daq {
                code: ERR_UNEXPECTED_ACK,
                message: format!(
                    "unexpected counter read ACK {ack:02x?} (expected {} + 4-byte count)",
                    ACK_PAYLOAD.as_hex()
                ),
            });
        }
        Ok(u32::from_le_bytes([ack[6], ack[7], ack[8], ack[9]]))
    }

    /// Stop the counter task (a single captured `01 0c 02 20` command; no
    /// clear command follows it).
    pub fn ci_stop(&mut self) -> Result<()> {
        self.cmd(&CI_STOP)
    }

    /// Send one framed command and expect the standard ACK.
    fn cmd(&mut self, payload: &[u8]) -> Result<()> {
        let frame = frame_encode(payload);
        self.write_bulk_all(EP1_OUT, &frame)?;

        let ack = self.recv_framed()?;
        // Like librenidaq's nidaq_usb6009_cmd: exactly the standard 6-byte
        // ACK. A longer (extended) ACK here means the command/response
        // stream is out of sync, not a success.
        if !is_standard_ack(&ack) {
            return Err(Error::Daq {
                code: ERR_UNEXPECTED_ACK,
                message: format!(
                    "unexpected ACK {ack:02x?} (expected exactly {})",
                    ACK_PAYLOAD.as_hex()
                ),
            });
        }
        Ok(())
    }

    /// Read one framed response on EP1 IN, verifying the length header and
    /// returning its payload.
    fn recv_framed(&mut self) -> Result<Vec<u8>> {
        let mut frame = vec![0u8; EP1_MAX_PACKET];
        let n = self
            .handle
            .read_bulk(EP1_IN, &mut frame, CMD_TIMEOUT)
            .map_err(|err| Error::Daq {
                code: ERR_DEVICE_UNAVAILABLE,
                message: format!("bulk IN failed: {err}"),
            })?;
        frame.truncate(n);
        frame_decode(&frame).ok_or_else(|| Error::Daq {
            code: ERR_UNEXPECTED_ACK,
            message: "response frame does not match the captured grammar".to_string(),
        })
    }
}

impl Drop for Usb6009 {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(INTERFACE);
        if self.detached_kernel_driver {
            let _ = self.handle.attach_kernel_driver(INTERFACE);
        }
    }
}

/// Encode a payload into the captured frame grammar:
/// `[u16 flags=1][u16 total][u16 total-4][payload]`, all big-endian.
///
/// Public for the conformance tests that gate the Rust port against
/// librenidaq's bytes.
pub fn frame_encode(payload: &[u8]) -> Vec<u8> {
    let total = 6 + payload.len();
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&[0x00, 0x01]); // flags
    frame.extend_from_slice(&(total as u16).to_be_bytes());
    frame.extend_from_slice(&((total - 4) as u16).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Decode a framed response, returning its payload — or `None` when the
/// header does not match the captured grammar.
pub fn frame_decode(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.len() < 6 {
        return None;
    }
    let total = u16::from_be_bytes([frame[2], frame[3]]) as usize;
    let len2 = u16::from_be_bytes([frame[4], frame[5]]) as usize;
    if total != frame.len() || len2 != total - 4 || total < 6 {
        return None;
    }
    Some(frame[6..].to_vec())
}

/// The captured AO on-demand write payload:
/// `01 0e 02 21 [chan u16 BE] [code u16 BE] 00 00`.
pub fn ao_write_payload(channel: u8, code: u16) -> [u8; 10] {
    [
        0x01,
        0x0e,
        0x02,
        0x21,
        0x00,
        channel,
        (code >> 8) as u8,
        (code & 0xff) as u8,
        0x00,
        0x00,
    ]
}

/// The captured DIO port-write payload (`dio.pcapng` frame 1628): the value
/// sits at byte 11 of `01 0f 02 10 00 00 00 03 00 00 03 <V8> 00 00`.
fn dio_write_payload(value: u8) -> [u8; 14] {
    [
        0x01, 0x0f, 0x02, 0x10, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, value, 0x00, 0x00,
    ]
}

/// The captured DIO direction payload (`dio.pcapng` frame 1624): the mask
/// sits at byte 8 of `01 12 02 10 00 00 00 04 <M8> 00 00 04 00 00`.
fn dio_dir_payload(dirmask: u8) -> [u8; 14] {
    [
        0x01, 0x12, 0x02, 0x10, 0x00, 0x00, 0x00, 0x04, dirmask, 0x00, 0x00, 0x04, 0x00, 0x00,
    ]
}

/// The librenidaq empirical volts→DAC-code model (ao0 captured pairs fit
/// `code = 813.25*V - 9.25`): round half away from zero into a 16-bit
/// two's-complement word.
pub fn ao_code_from_volts(volts: f64) -> u16 {
    const SLOPE: f64 = 813.25;
    const OFFSET: f64 = -9.25;
    let c = (SLOPE * volts + OFFSET).clamp(-32768.0, 32767.0);
    // Rounding is half away from zero (librenidaq's C cast idiom), which
    // is why this is not a plain `.round()`.
    let rounded = if c < 0.0 { c - 0.5 } else { c + 0.5 };
    (rounded as i32 as i16) as u16
}

/// Convert a raw ADC code to volts with librenidaq's measured loopback fit
/// (`(code - intercept) / slope`); public so callers can convert a code
/// from [`Usb6009::ai_read_raw`] without issuing a second read.
pub fn ai_volts_from_code(code: u16) -> f64 {
    let signed = code as i16 as f64;
    (signed - AI_ONDEMAND_INTERCEPT) / AI_ONDEMAND_SLOPE
}

/// Whether `ack` is exactly the standard 6-byte ACK. Extended ACKs are
/// valid only for the commands that request them (DIO and counter reads),
/// which parse them directly instead of going through [`Usb6009::cmd`].
fn is_standard_ack(ack: &[u8]) -> bool {
    ack == ACK_PAYLOAD.as_slice()
}

/// Helper trait for hex-formatting the ACK in error messages.
trait HexSlice {
    fn as_hex(&self) -> String;
}

impl HexSlice for [u8] {
    fn as_hex(&self) -> String {
        self.iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frames librenidaq (and NI-DAQmx before it) put on the wire for
    /// the round-2 captured AO sequence — the byte-match gate for this port.
    #[test]
    fn test_frame_grammar_matches_librenidaq() {
        // Header: flags=1, total=16, total-4=12.
        assert_eq!(
            frame_encode(&ao_write_payload(0, 0x07e8)),
            vec![
                0x00, 0x01, 0x00, 0x10, 0x00, 0x0c, 0x01, 0x0e, 0x02, 0x21, 0x00, 0x00, 0x07, 0xe8,
                0x00, 0x00
            ]
        );
        // Channel and code words are big-endian.
        assert_eq!(
            ao_write_payload(1, 0x0c99),
            [0x01, 0x0e, 0x02, 0x21, 0x00, 0x01, 0x0c, 0x99, 0x00, 0x00]
        );
    }

    /// Captured volts→code pairs from the round-2 captures:
    /// 0 V→`fff7`, 1 V→`0324`, 2.5 V→`07e8`, 5 V→`0fd9`; ao1 @ 4 V→`0c99`.
    #[test]
    fn test_ao_code_model_matches_captures() {
        assert_eq!(ao_code_from_volts(0.0), 0xfff7);
        assert_eq!(ao_code_from_volts(1.0), 0x0324);
        assert_eq!(ao_code_from_volts(2.5), 0x07e8);
        assert_eq!(ao_code_from_volts(5.0), 0x0fd9);
    }

    #[test]
    fn test_frame_decode_roundtrip() {
        let payload = ao_write_payload(0, 2024);
        let frame = frame_encode(&payload);
        assert_eq!(frame_decode(&frame).as_deref(), Some(&payload[..]));
        assert_eq!(frame_decode(&frame[..5]), None, "truncated");
        // Corrupt the length word.
        let mut bad = frame.clone();
        bad[3] = 0x11;
        assert_eq!(frame_decode(&bad), None, "total mismatch");
    }

    #[test]
    fn test_code_model_clamps() {
        assert_eq!(ao_code_from_volts(-100.0), 0x8000);
        assert_eq!(ao_code_from_volts(100.0), 0x7fff);
    }

    /// The standard ACK check is exact-length, like librenidaq's
    /// `nidaq_usb6009_cmd` (`n != sizeof(ACK_PAYLOAD)` is an error): the
    /// 10-byte extended ACKs of the DIO/counter reads must not pass it.
    #[test]
    fn test_standard_ack_is_exact() {
        assert!(is_standard_ack(&ACK_PAYLOAD));
        // Captured DIO read ACK (extended, value byte) and counter read ACK.
        assert!(!is_standard_ack(&[
            0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0xff, 0x00
        ]));
        assert!(!is_standard_ack(&[
            0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00
        ]));
        assert!(!is_standard_ack(&ACK_PAYLOAD[..5]), "truncated");
    }

    /// The AI on-demand template shapes, pinned against librenidaq's C
    /// arrays (`nidaq_usb6009_ai_on_demand_raw`): 5 + 6 + 1 + 4 = 16 OUT
    /// frames, 15 of them ACKed, with the ARM frame last-but-four and
    /// unACKed (its response is the EP2 result itself).
    #[test]
    fn test_ai_on_demand_template_shapes() {
        assert_eq!(AI_ONDEMAND_PRE.len(), 5);
        assert_eq!(AI_ONDEMAND_MID.len(), 6);
        assert_eq!(AI_ONDEMAND_POST.len(), 4);
        // Config payload lengths as captured (22-byte convert programming).
        assert_eq!(AI_ONDEMAND_PRE[2].len(), 22);
        for p in AI_ONDEMAND_PRE
            .iter()
            .map(|p| &p[..])
            .chain(AI_ONDEMAND_MID.iter().map(|p| &p[..]))
        {
            assert_eq!(frame_encode(p).len(), 6 + p.len());
        }
        // ARM header words `00 14 02 03` + trailing param 01, exactly as
        // captured; and the response bytes are 2, not framed.
        assert_eq!(AI_ONDEMAND_ARM[..4], [0x00, 0x14, 0x02, 0x03]);
        assert_eq!(AI_ONDEMAND_ARM[9], 0x01);
        assert_eq!(frame_encode(&AI_ONDEMAND_ARM).len(), 16);
    }

    /// The DIO frames pinned against the committed `dio.pcapng` captures
    /// (frames 1616/1628/1624): identical payloads and header lengths.
    #[test]
    fn test_dio_frames_match_captures() {
        // frame 1616: port read
        assert_eq!(
            frame_encode(&DIO_READ),
            vec![
                0x00, 0x01, 0x00, 0x10, 0x00, 0x0c, 0x01, 0x0e, 0x02, 0x10, 0x00, 0x00, 0x00, 0x03,
                0x00, 0x00
            ]
        );
        // frame 1628: write 0x0f
        assert_eq!(
            frame_encode(&dio_write_payload(0x0f)),
            vec![
                0x00, 0x01, 0x00, 0x14, 0x00, 0x10, 0x01, 0x0f, 0x02, 0x10, 0x00, 0x00, 0x00, 0x03,
                0x00, 0x00, 0x03, 0x0f, 0x00, 0x00
            ]
        );
        // frame 1624: direction mask 0xff
        assert_eq!(
            frame_encode(&dio_dir_payload(0xff)),
            vec![
                0x00, 0x01, 0x00, 0x14, 0x00, 0x10, 0x01, 0x12, 0x02, 0x10, 0x00, 0x00, 0x00, 0x04,
                0xff, 0x00, 0x00, 0x04, 0x00, 0x00
            ]
        );
    }

    /// The counter frames pinned against `ci.pcapng` (frames 343-435):
    /// arm/go/read/stop, with the count ACK prefix `01 00 00 00 00 02`.
    #[test]
    fn test_ci_frames_match_captures() {
        // frame 343: arm
        assert_eq!(
            frame_encode(&CI_ARM),
            vec![
                0x00, 0x01, 0x00, 0x10, 0x00, 0x0c, 0x01, 0x0f, 0x02, 0x20, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00
            ]
        );
        // frame 347: go
        assert_eq!(
            frame_encode(&CI_GO),
            vec![
                0x00, 0x01, 0x00, 0x0c, 0x00, 0x08, 0x01, 0x09, 0x02, 0x20, 0x00, 0x00
            ]
        );
        // frame 351: scalar read request
        assert_eq!(
            frame_encode(&CI_READ),
            vec![
                0x00, 0x01, 0x00, 0x0c, 0x00, 0x08, 0x01, 0x0e, 0x02, 0x20, 0x00, 0x00
            ]
        );
        // frame 433: stop
        assert_eq!(
            frame_encode(&CI_STOP),
            vec![
                0x00, 0x01, 0x00, 0x0c, 0x00, 0x08, 0x01, 0x0c, 0x02, 0x20, 0x00, 0x00
            ]
        );
        // Captured count ACK payload (frame 353) and its little-endian count.
        let ack = [0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(
            u32::from_le_bytes([ack[6], ack[7], ack[8], ack[9]]),
            0,
            "captured (PFI0 floated) count"
        );
    }

    /// The librenidaq measured code→volts fit: slope 1571.227 codes/V with
    /// intercept −16677.86, pinned at the loopback-sweep endpoints.
    #[test]
    fn test_ai_volts_fit_matches_librenidaq() {
        let volts = |code: i16| (f64::from(code) - AI_ONDEMAND_INTERCEPT) / AI_ONDEMAND_SLOPE;
        // Zero-crossing of the fit at the intercept code.
        assert!((volts(-16678) - (-0.00009)).abs() < 0.01);
        // Loopback-sweep high endpoint: 5 V ≈ code -16677.86 + 5*1571.227.
        assert!((volts(-8822) - 5.0).abs() < 0.01);
    }
}
