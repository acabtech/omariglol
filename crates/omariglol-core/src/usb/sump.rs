//! SUMP: the sample-streaming protocol of open logic analyzers.
//!
//! A logic analyzer does not answer SCPI queries; it streams sample blocks.
//! This module implements the protocol half of that conversation, which is
//! fully specified in public documentation and testable without hardware:
//! command encoding, metadata parsing and sample decoding. The USB transport
//! (and therefore the end-to-end capture from a Saleae clone) is the part that
//! needs the device on the bench.
//!
//! Wire format, from the public SUMP specification (sump.org, mirrored in the
//! Dangerous Prototypes and sigrok docs):
//!
//! * Short commands are one byte: reset `0x00`, arm `0x01`, query id `0x02`,
//!   metadata `0x04`.
//! * Extended commands are five bytes: the opcode followed by one
//!   little-endian 32-bit argument (`0x80` divider, `0x81` read+delay count,
//!   `0x82` flags, `0x83` trigger mask, `0xC0..` trigger values).
//! * The id query answers `1ALS`.
//! * Metadata is a sequence of type-length-value tokens ended by `0x00`:
//!   `0x01..0x1F` a NUL-terminated UTF-8 string, `0x20..0x3F` a big-endian
//!   `u32`, `0x40..0x5F` a `u8`.
//! * Samples are one byte per time step (bit `n` is channel `n`); at very low
//!   rates the stream may instead be run-length encoded, see [`decode_rle`].

use crate::capture::CapturedSamples;
use crate::error::{Error, Result};

/// Reset the analyzer. The spec asks for five to be sure.
pub const CMD_RESET: u8 = 0x00;
/// Arm the trigger and start sampling.
pub const CMD_ARM: u8 = 0x01;
/// Query the device id; answers [`ID_REPLY`].
pub const CMD_ID: u8 = 0x02;
/// Request the metadata token block.
pub const CMD_METADATA: u8 = 0x04;
/// Set the sample-rate divider (one `u32` argument).
pub const CMD_SET_DIVIDER: u8 = 0x80;
/// Set the read and delay counts (one `u32`: read count low 24 bits, delay
/// high 8 bits).
pub const CMD_SET_READ_DELAY: u8 = 0x81;
/// Set the flags word (one `u32`).
pub const CMD_SET_FLAGS: u8 = 0x82;
/// Set the trigger mask (one `u32`).
pub const CMD_SET_TRIGGER_MASK: u8 = 0x83;
/// Set a trigger value for stage 1; stages 2–4 are `0xC1..0xC3`.
pub const CMD_SET_TRIGGER_VALUE: u8 = 0xC0;

/// The four bytes a device answers to [`CMD_ID`], in transmission order.
pub const ID_REPLY: [u8; 4] = *b"1ALS";

/// The base clock most SUMP firmware divides: 100 MHz on the Open Logic
/// Sniffer design. Other firmware uses a different clock, so rate conversion
/// takes the clock as an argument rather than assuming this one.
pub const COMMON_BASE_CLOCK_HZ: u32 = 100_000_000;

/// Flags word bits, from the SUMP base protocol.
pub mod flags {
    /// Demultiplex the input.
    pub const DEMUX: u32 = 1 << 0;
    /// Enable the input filter.
    pub const FILTER: u32 = 1 << 1;
    /// Disable channel group 1 (channels 0–7).
    pub const DISABLE_GROUP_1: u32 = 1 << 2;
    /// Disable channel group 2 (channels 8–15).
    pub const DISABLE_GROUP_2: u32 = 1 << 3;
    /// Disable channel group 3 (channels 16–23).
    pub const DISABLE_GROUP_3: u32 = 1 << 4;
    /// Disable channel group 4 (channels 24–31).
    pub const DISABLE_GROUP_4: u32 = 1 << 5;
    /// Use the external trigger input.
    pub const EXTERNAL: u32 = 1 << 6;
    /// Invert the external trigger.
    pub const INVERT_EXTERNAL: u32 = 1 << 7;
}

/// Encode a short command.
pub fn encode_short(command: u8) -> Vec<u8> {
    vec![command]
}

/// Encode an extended command: opcode plus a little-endian `u32` argument.
pub fn encode_extended(command: u8, argument: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    out.push(command);
    out.extend_from_slice(&argument.to_le_bytes());
    out
}

/// The divider that makes `base_clock_hz` sample at `rate_hz`, if reachable.
///
/// SUMP divides the base clock by `divider + 1`, so a rate faster than the
/// base clock (or zero) cannot be expressed.
pub fn divider_for_rate(base_clock_hz: u32, rate_hz: u32) -> Option<u32> {
    if rate_hz == 0 || rate_hz > base_clock_hz {
        return None;
    }
    // Round to the nearest divider so the resulting rate is as close as
    // possible to the request.
    let divider = (u64::from(base_clock_hz) + u64::from(rate_hz) / 2) / u64::from(rate_hz);
    Some((divider.saturating_sub(1)).min(u64::from(u32::MAX)) as u32)
}

/// The rate a divider produces from `base_clock_hz`.
pub fn rate_for_divider(base_clock_hz: u32, divider: u32) -> u32 {
    base_clock_hz / (divider.saturating_add(1))
}

/// Encode `CMD_SET_DIVIDER` for `rate_hz`, if the rate is reachable.
pub fn encode_sample_rate(base_clock_hz: u32, rate_hz: u32) -> Option<Vec<u8>> {
    divider_for_rate(base_clock_hz, rate_hz)
        .map(|divider| encode_extended(CMD_SET_DIVIDER, divider))
}

/// Encode `CMD_SET_READ_DELAY`: the read count in the low 24 bits and the
/// post-trigger delay in the high 8 bits.
pub fn encode_read_delay(read: u32, delay: u32) -> Vec<u8> {
    encode_extended(
        CMD_SET_READ_DELAY,
        (delay & 0xFF) << 24 | (read & 0x00FF_FFFF),
    )
}

/// Encode `CMD_SET_FLAGS`.
pub fn encode_flags(flags: u32) -> Vec<u8> {
    encode_extended(CMD_SET_FLAGS, flags)
}

/// Encode `CMD_SET_TRIGGER_MASK`.
pub fn encode_trigger_mask(mask: u32) -> Vec<u8> {
    encode_extended(CMD_SET_TRIGGER_MASK, mask)
}

/// Encode a trigger value for stage `stage` (1–4).
pub fn encode_trigger_value(stage: u8, value: u32) -> Option<Vec<u8>> {
    (1..=4)
        .contains(&stage)
        .then(|| encode_extended(CMD_SET_TRIGGER_VALUE + stage - 1, value))
}

/// The metadata a device reports through [`CMD_METADATA`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SumpMetadata {
    /// Device name (token `0x01`).
    pub device_name: Option<String>,
    /// Firmware version (token `0x02`).
    pub firmware: Option<String>,
    /// Ancillary firmware version (token `0x03`).
    pub ancillary: Option<String>,
    /// Usable probes (token `0x20`, long form).
    pub probes: Option<u32>,
    /// Sample memory in bytes (token `0x21`).
    pub sample_memory: Option<u32>,
    /// Dynamic memory in bytes (token `0x22`).
    pub dynamic_memory: Option<u32>,
    /// Maximum sample rate in hertz (token `0x23`).
    pub max_sample_rate: Option<u32>,
    /// Protocol version (token `0x24`, long form).
    pub protocol_version: Option<u32>,
    /// Usable probes (token `0x40`, short form).
    pub probes_short: Option<u8>,
    /// Protocol version (token `0x41`, short form).
    pub protocol_version_short: Option<u8>,
}

impl SumpMetadata {
    /// Probe count from whichever form the device sent.
    pub fn probe_count(&self) -> Option<u32> {
        self.probes.or_else(|| self.probes_short.map(u32::from))
    }
}

/// Parse a metadata token block.
///
/// Integers are read MSB-first as the metadata specification says. Unknown
/// tokens are skipped by their type's length, never rejected, so newer
/// firmware still parses.
pub fn parse_metadata(bytes: &[u8]) -> Result<SumpMetadata> {
    let mut meta = SumpMetadata::default();
    let mut i = 0usize;
    while i < bytes.len() {
        let key = bytes[i];
        i += 1;
        match key {
            0x00 => {
                return Ok(meta);
            }
            // NUL-terminated UTF-8 string.
            0x01..=0x1F => {
                let end = bytes[i..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|offset| i + offset)
                    .ok_or_else(|| {
                        Error::Malformed(format!(
                            "SUMP metadata string 0x{key:02x} is not terminated"
                        ))
                    })?;
                let text = String::from_utf8_lossy(&bytes[i..end]).into_owned();
                i = end + 1;
                match key {
                    0x01 => meta.device_name = Some(text),
                    0x02 => meta.firmware = Some(text),
                    0x03 => meta.ancillary = Some(text),
                    _ => {}
                }
            }
            // Big-endian u32.
            0x20..=0x3F => {
                let raw = bytes.get(i..i + 4).ok_or_else(|| {
                    Error::Malformed(format!("SUMP metadata integer 0x{key:02x} is truncated"))
                })?;
                let value = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
                i += 4;
                match key {
                    0x20 => meta.probes = Some(value),
                    0x21 => meta.sample_memory = Some(value),
                    0x22 => meta.dynamic_memory = Some(value),
                    0x23 => meta.max_sample_rate = Some(value),
                    0x24 => meta.protocol_version = Some(value),
                    _ => {}
                }
            }
            // u8.
            0x40..=0x5F => {
                let value = *bytes.get(i).ok_or_else(|| {
                    Error::Malformed(format!("SUMP metadata byte 0x{key:02x} is truncated"))
                })?;
                i += 1;
                match key {
                    0x40 => meta.probes_short = Some(value),
                    0x41 => meta.protocol_version_short = Some(value),
                    _ => {}
                }
            }
            // Reserved type: its length is unknown, so the stream cannot be
            // skipped safely. Stop rather than misparse the following tokens.
            _ => {
                return Err(Error::Malformed(format!(
                    "SUMP metadata token 0x{key:02x} has a reserved type"
                )));
            }
        }
    }
    // No 0x00 terminator: the block was cut short.
    Err(Error::Malformed(
        "SUMP metadata is missing its 0x00 terminator".to_string(),
    ))
}

/// Decode a raw (not run-length encoded) sample stream.
///
/// One byte per time step, bit `n` is channel `n`. Only the first
/// `max_samples` steps are kept, bounding memory on a runaway device.
pub fn decode_samples(raw: &[u8], channels: u8, max_samples: usize) -> CapturedSamples {
    let keep = raw.len().min(max_samples);
    CapturedSamples {
        channels,
        samples: raw[..keep].to_vec(),
    }
}

/// Decode a run-length encoded sample stream.
///
/// At very low sample rates SUMP firmware switches to RLE: a byte with the top
/// bit clear is a sample (bits 0–6, so at most seven channels), and a byte with
/// the top bit set repeats the previous sample `(byte & 0x7F) + 1` times. A run
/// before any sample is malformed.
pub fn decode_rle(raw: &[u8], channels: u8, max_samples: usize) -> Result<CapturedSamples> {
    if channels > 7 {
        return Err(Error::Malformed(format!(
            "SUMP RLE carries at most 7 channels, device reports {channels}"
        )));
    }
    let mut samples = Vec::new();
    let mut last: Option<u8> = None;
    for &byte in raw {
        if samples.len() >= max_samples {
            break;
        }
        if byte & 0x80 == 0 {
            samples.push(byte);
            last = Some(byte);
        } else {
            let Some(previous) = last else {
                return Err(Error::Malformed(
                    "SUMP RLE run before any sample".to_string(),
                ));
            };
            let repeats = usize::from(byte & 0x7F) + 1;
            let room = max_samples.saturating_sub(samples.len());
            samples.extend(std::iter::repeat_n(previous, repeats.min(room)));
        }
    }
    Ok(CapturedSamples { channels, samples })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_short_commands() {
        assert_eq!(encode_short(CMD_RESET), vec![0x00]);
        assert_eq!(encode_short(CMD_ARM), vec![0x01]);
        assert_eq!(encode_short(CMD_ID), vec![0x02]);
        assert_eq!(encode_short(CMD_METADATA), vec![0x04]);
        assert_eq!(ID_REPLY, *b"1ALS");
    }

    #[test]
    fn test_extended_command_is_little_endian() {
        assert_eq!(
            encode_extended(CMD_SET_DIVIDER, 0x1234_5678),
            vec![0x80, 0x78, 0x56, 0x34, 0x12]
        );
    }

    #[test]
    fn test_divider_round_trips() {
        // 1 MHz from a 100 MHz clock divides by 100, so divider 99.
        assert_eq!(divider_for_rate(100_000_000, 1_000_000), Some(99));
        assert_eq!(rate_for_divider(100_000_000, 99), 1_000_000);
        // 12 MHz does not divide evenly; the nearest rate wins.
        let divider = divider_for_rate(100_000_000, 12_000_000).unwrap();
        assert_eq!(divider, 7);
        assert_eq!(rate_for_divider(100_000_000, divider), 12_500_000);
        // Unreachable rates are refused rather than clamped silently.
        assert_eq!(divider_for_rate(100_000_000, 0), None);
        assert_eq!(divider_for_rate(100_000_000, 200_000_000), None);
    }

    #[test]
    fn test_read_delay_packs_counts() {
        // Read count 0x123456 in the low 24 bits, delay 0xAB in the top byte.
        assert_eq!(
            encode_read_delay(0x12_3456, 0xAB),
            vec![0x81, 0x56, 0x34, 0x12, 0xAB]
        );
        // Out-of-range fields are masked, not shifted into each other.
        assert_eq!(
            encode_read_delay(0x1FF_FFFF, 0x1FF),
            vec![0x81, 0xFF, 0xFF, 0xFF, 0xFF]
        );
    }

    #[test]
    fn test_flags_and_trigger_encoding() {
        assert_eq!(
            encode_flags(flags::DEMUX),
            vec![0x82, 0x01, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            encode_trigger_mask(0x0F),
            vec![0x83, 0x0F, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            encode_trigger_value(1, 0x01),
            Some(vec![0xC0, 0x01, 0x00, 0x00, 0x00])
        );
        assert_eq!(
            encode_trigger_value(4, 0x01),
            Some(vec![0xC3, 0x01, 0x00, 0x00, 0x00])
        );
        assert_eq!(encode_trigger_value(5, 0x01), None);
    }

    /// A metadata block in the order the spec documents, with every token
    /// type (string, big-endian u32, u8) plus an unknown one to skip.
    fn metadata_fixture() -> Vec<u8> {
        let mut block = Vec::new();
        block.push(0x01);
        block.extend_from_slice(b"Open Logic Sniffer v1.01\0");
        block.push(0x02);
        block.extend_from_slice(b"3.0\0");
        block.push(0x23);
        block.extend_from_slice(&100_000_000u32.to_be_bytes());
        block.push(0x40);
        block.push(8);
        // Unknown string token: skipped by its type.
        block.push(0x05);
        block.extend_from_slice(b"ignored\0");
        // Unknown integer token: skipped by its type.
        block.push(0x30);
        block.extend_from_slice(&7u32.to_be_bytes());
        block.push(0x00);
        block
    }

    #[test]
    fn test_parse_metadata() {
        let meta = parse_metadata(&metadata_fixture()).unwrap();
        assert_eq!(
            meta.device_name.as_deref(),
            Some("Open Logic Sniffer v1.01")
        );
        assert_eq!(meta.firmware.as_deref(), Some("3.0"));
        assert_eq!(meta.max_sample_rate, Some(100_000_000));
        assert_eq!(meta.probes_short, Some(8));
        assert_eq!(meta.probe_count(), Some(8));
    }

    #[test]
    fn test_parse_metadata_prefers_long_form() {
        let mut block = vec![0x20];
        block.extend_from_slice(&16u32.to_be_bytes());
        block.push(0x40);
        block.push(8);
        block.push(0x00);
        let meta = parse_metadata(&block).unwrap();
        assert_eq!(meta.probe_count(), Some(16));
    }

    #[test]
    fn test_parse_metadata_rejects_malformed() {
        // Missing terminator.
        assert!(parse_metadata(&[0x01, b'a', 0]).is_err());
        // Truncated integer.
        assert!(parse_metadata(&[0x20, 0x00, 0x00]).is_err());
        // Truncated string.
        assert!(parse_metadata(&[0x01, b'a']).is_err());
        // Reserved type cannot be skipped safely.
        assert!(parse_metadata(&[0x60, 0x00]).is_err());
    }

    #[test]
    fn test_decode_samples_is_bounded() {
        let raw = [0b01, 0b10, 0b11, 0b00];
        let block = decode_samples(&raw, 2, 3);
        assert_eq!(block.channels, 2);
        assert_eq!(block.samples, vec![0b01, 0b10, 0b11]);
        assert_eq!(block.channel(0), Some(vec![true, false, true]));
        assert_eq!(block.channel(1), Some(vec![false, true, true]));
    }

    #[test]
    fn test_decode_rle() {
        // Samples 0b01, 0b10; then 0b10 repeated 3 times (run byte 0x82);
        // then a final 0b11.
        let raw = [0b01, 0b10, 0x82, 0b11];
        let block = decode_rle(&raw, 2, 10).unwrap();
        assert_eq!(block.samples, vec![0b01, 0b10, 0b10, 0b10, 0b10, 0b11]);
    }

    #[test]
    fn test_decode_rle_is_bounded_and_validated() {
        // A run is truncated at the sample cap rather than growing past it.
        let block = decode_rle(&[0b01, 0xFF], 1, 5).unwrap();
        assert_eq!(block.samples.len(), 5);
        // No sample to repeat.
        assert!(decode_rle(&[0xFF], 1, 10).is_err());
        // RLE cannot carry more than seven channels.
        assert!(decode_rle(&[0b01], 8, 10).is_err());
    }
}
