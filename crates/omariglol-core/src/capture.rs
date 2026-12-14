//! Sample capture for non-SCPI instruments: logic analyzers and DAQs.
//!
//! SCPI instruments answer queries; a logic analyzer or a DAQ streams sample
//! blocks. This module is the shared shape for the second kind, so each USB
//! protocol driver (SUMP, the device stubs) can expose a capture without
//! pulling the SCPI machinery in.
//!
//! The representation is bounded: [`CapturedSamples`] keeps at most
//! [`DEFAULT_MAX_SAMPLES`] interleaved samples, so a runaway device cannot
//! exhaust memory. Samples are stored exactly as the device sends them (one
//! byte per time step, bit `n` is channel `n`), and [`CapturedSamples::channel`]
//! deinterleaves a single channel on demand.

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::waveform::DigitalWaveform;

/// How many samples a capture keeps in memory unless the caller asks for less.
pub const DEFAULT_MAX_SAMPLES: usize = 1 << 20;

/// What a capture source reports about itself before streaming.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureMetadata {
    /// Number of usable channels (probes).
    pub channels: u8,
    /// Sample rate in hertz.
    pub sample_rate_hz: u32,
    /// How many samples the device will send, when it knows up front.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<u64>,
}

/// A bounded block of interleaved samples.
///
/// One byte per time step; bit `n` of a byte is channel `n`. This matches the
/// SUMP wire format and the common logic-analyzer byte layout, so no
/// per-channel copy is needed to store a capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedSamples {
    /// Channels represented in each byte.
    pub channels: u8,
    /// Interleaved samples, oldest first.
    pub samples: Vec<u8>,
}

impl CapturedSamples {
    /// An empty block for `channels` channels.
    pub fn new(channels: u8) -> Self {
        Self {
            channels,
            samples: Vec::new(),
        }
    }

    /// Number of time steps captured.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// True when nothing was captured.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// The levels of one channel, one `bool` per time step.
    ///
    /// Returns `None` when `channel` is outside the captured channel count, so
    /// a misconfigured caller gets a clear answer instead of silently reading
    /// a neighbouring bit.
    pub fn channel(&self, channel: u8) -> Option<Vec<bool>> {
        if channel >= self.channels {
            return None;
        }
        let mask = 1u8 << channel;
        Some(
            self.samples
                .iter()
                .map(|sample| sample & mask != 0)
                .collect(),
        )
    }

    /// Fan this block out into bounded per-channel digital traces.
    ///
    /// The interleaved byte layout is exactly what a logic analyzer produces,
    /// so this is the bridge from a raw capture to the waveform model.
    pub fn to_digital(&self, sample_rate_hz: u32, max_samples: usize) -> DigitalWaveform {
        DigitalWaveform::from_interleaved(&self.samples, sample_rate_hz, self.channels, max_samples)
    }
}

/// A device that can stream samples.
///
/// Implementations own their transport; the trait is deliberately small so a
/// stub (a device that enumerates but cannot capture yet) can satisfy it by
/// returning [`not_implemented`] from every operation.
pub trait CaptureSource {
    /// Human name of the device or protocol driver.
    fn name(&self) -> &str;

    /// Channel count, sample rate and expected sample count.
    fn metadata(&self) -> Result<CaptureMetadata>;

    /// Begin a capture.
    fn start(&mut self) -> Result<()>;

    /// Read the next block, keeping at most `max_samples` time steps.
    fn read_samples(&mut self, max_samples: usize) -> Result<CapturedSamples>;

    /// Stop a capture and release the device.
    fn stop(&mut self) -> Result<()>;
}

/// The error a stub returns: the device is recognised, but its capture
/// protocol is not implemented.
pub fn not_implemented(device: &str) -> Error {
    Error::Unsupported(format!(
        "{device} capture is not implemented yet: the device enumerates and \
         identifies, but its capture protocol is not supported"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_channel_deinterleaves_bits() {
        // Three time steps, channel 0 high-low-high, channel 1 low-high-high.
        let block = CapturedSamples {
            channels: 2,
            samples: vec![0b01, 0b10, 0b11],
        };
        assert_eq!(block.channel(0), Some(vec![true, false, true]));
        assert_eq!(block.channel(1), Some(vec![false, true, true]));
    }

    #[test]
    fn test_channel_out_of_range_is_none() {
        let block = CapturedSamples::new(2);
        assert!(block.channel(2).is_none());
        assert!(block.channel(0).is_some());
        assert!(block.is_empty());
    }

    #[test]
    fn test_to_digital_fans_out_channels() {
        let block = CapturedSamples {
            channels: 2,
            samples: vec![0b01, 0b10, 0b11],
        };
        let digital = block.to_digital(1_000_000, 16);
        assert_eq!(digital.len(), 3);
        assert_eq!(
            digital.channel(0).unwrap().to_levels(),
            vec![true, false, true]
        );
        assert_eq!(
            digital.channel(1).unwrap().to_levels(),
            vec![false, true, true]
        );
    }

    #[test]
    fn test_not_implemented_names_the_device() {
        let err = not_implemented("NI USB-6001");
        let text = err.to_string();
        assert!(text.contains("NI USB-6001"));
        assert!(text.contains("not implemented"));
        assert!(matches!(err, Error::Unsupported(_)));
    }
}
