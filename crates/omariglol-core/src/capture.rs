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

/// A capture in progress: a [`CaptureSource`] feeding the bounded digital
/// model.
///
/// The session owns the pacing: [`pump`](Self::pump) pulls one block, appends
/// it to the waveform and stops at the sample bound, so a frontend can stream
/// blocks and show progress without ever buffering the whole device output.
pub struct CaptureSession {
    source: Box<dyn CaptureSource>,
    metadata: CaptureMetadata,
    waveform: DigitalWaveform,
    blocks: usize,
    exhausted: bool,
    stopped: bool,
}

impl CaptureSession {
    /// Start `source` and prepare a waveform bounded at `max_samples`.
    pub fn start(mut source: Box<dyn CaptureSource>, max_samples: usize) -> Result<Self> {
        source.start()?;
        let metadata = match source.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                let _ = source.stop();
                return Err(error);
            }
        };
        if metadata.channels == 0 || metadata.channels > 32 {
            let _ = source.stop();
            return Err(Error::Malformed(format!(
                "capture source reports {} channels (expected 1..=32)",
                metadata.channels
            )));
        }
        let waveform =
            DigitalWaveform::new(metadata.sample_rate_hz, metadata.channels, max_samples);
        Ok(Self {
            source,
            metadata,
            waveform,
            blocks: 0,
            exhausted: false,
            stopped: false,
        })
    }

    /// What the source reported at start.
    pub fn metadata(&self) -> &CaptureMetadata {
        &self.metadata
    }

    /// The samples captured so far.
    pub fn waveform(&self) -> &DigitalWaveform {
        &self.waveform
    }

    /// How many blocks have been read.
    pub fn blocks(&self) -> usize {
        self.blocks
    }

    /// True when the source has no more data (or the waveform is full).
    pub fn is_done(&self) -> bool {
        self.exhausted || self.waveform.is_full()
    }

    /// Pull one block into the waveform.
    ///
    /// Returns how many samples were added: zero when the source is exhausted
    /// or the waveform is full.
    pub fn pump(&mut self, max_samples: usize) -> Result<usize> {
        Ok(self.pull(max_samples)?.0)
    }

    /// Like [`pump`](Self::pump), but also returns the block that was read,
    /// truncated to the samples the waveform accepted.
    ///
    /// A live view uses this to render each block as it arrives instead of
    /// waiting for the whole capture.
    pub fn pump_block(&mut self, max_samples: usize) -> Result<Option<CapturedSamples>> {
        Ok(self.pull(max_samples)?.1)
    }

    fn pull(&mut self, max_samples: usize) -> Result<(usize, Option<CapturedSamples>)> {
        if self.is_done() {
            return Ok((0, None));
        }
        let remaining = self.waveform.max_samples - self.waveform.samples;
        let want = max_samples.min(remaining).max(1);
        let mut block = self.source.read_samples(want)?;
        if block.channels != self.metadata.channels {
            return Err(Error::Malformed(format!(
                "capture block has {} channels but the source reported {}",
                block.channels, self.metadata.channels
            )));
        }
        if block.is_empty() {
            self.exhausted = true;
            return Ok((0, None));
        }
        let before = self.waveform.samples;
        // Keep only what the bounded waveform accepted.
        block.samples.retain(|sample| self.waveform.push(*sample));
        self.blocks += 1;
        Ok((self.waveform.samples - before, Some(block)))
    }

    /// Pump until the source is exhausted, the waveform is full, or
    /// `max_blocks` blocks have been read.
    pub fn pump_all(&mut self, max_blocks: usize) -> Result<usize> {
        let mut total = 0;
        for _ in 0..max_blocks {
            let remaining = self.waveform.max_samples - self.waveform.samples;
            let added = self.pump(remaining)?;
            if added == 0 {
                break;
            }
            total += added;
        }
        Ok(total)
    }

    /// Stop the source and take the waveform.
    pub fn finish(mut self) -> Result<DigitalWaveform> {
        self.source.stop()?;
        self.stopped = true;
        Ok(std::mem::replace(
            &mut self.waveform,
            DigitalWaveform::new(0, 0, 0),
        ))
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        // A session dropped without finish() must still release the device.
        if !self.stopped {
            let _ = self.source.stop();
        }
    }
}

/// A [`CaptureSource`] over a file of raw interleaved sample bytes.
///
/// One byte per time step, bit `n` for channel `n` (the SUMP wire format), so
/// a capture exported by a logic analyzer can be replayed through the same
/// pipeline as a live device.
pub struct FileCaptureSource {
    file: std::fs::File,
    channels: u8,
    sample_rate_hz: u32,
    remaining: Option<u64>,
}

impl FileCaptureSource {
    /// Open a raw sample file.
    pub fn open(
        path: impl AsRef<std::path::Path>,
        channels: u8,
        sample_rate_hz: u32,
    ) -> Result<Self> {
        if !(1..=8).contains(&channels) {
            return Err(Error::Other(format!(
                "a raw sample file carries 1 to 8 channels (one byte per sample), got {channels}"
            )));
        }
        let file = std::fs::File::open(path)?;
        let length = file.metadata()?.len();
        Ok(Self {
            file,
            channels,
            sample_rate_hz,
            remaining: Some(length),
        })
    }
}

impl CaptureSource for FileCaptureSource {
    fn name(&self) -> &str {
        "raw sample file"
    }

    fn metadata(&self) -> Result<CaptureMetadata> {
        Ok(CaptureMetadata {
            channels: self.channels,
            sample_rate_hz: self.sample_rate_hz,
            samples: self.remaining,
        })
    }

    fn start(&mut self) -> Result<()> {
        Ok(())
    }

    fn read_samples(&mut self, max_samples: usize) -> Result<CapturedSamples> {
        use std::io::Read as _;
        let mut buffer = vec![0u8; max_samples.max(1)];
        let read = self.file.read(&mut buffer)?;
        buffer.truncate(read);
        if let Some(remaining) = &mut self.remaining {
            *remaining = remaining.saturating_sub(read as u64);
        }
        Ok(CapturedSamples {
            channels: self.channels,
            samples: buffer,
        })
    }

    fn stop(&mut self) -> Result<()> {
        Ok(())
    }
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
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A scripted source: hands out the queued blocks, then empty ones.
    struct FakeSource {
        blocks: VecDeque<Vec<u8>>,
        channels: u8,
        rate: u32,
        stopped: Arc<AtomicBool>,
    }

    impl CaptureSource for FakeSource {
        fn name(&self) -> &str {
            "fake"
        }

        fn metadata(&self) -> Result<CaptureMetadata> {
            Ok(CaptureMetadata {
                channels: self.channels,
                sample_rate_hz: self.rate,
                samples: None,
            })
        }

        fn start(&mut self) -> Result<()> {
            Ok(())
        }

        fn read_samples(&mut self, max_samples: usize) -> Result<CapturedSamples> {
            let mut samples = self.blocks.pop_front().unwrap_or_default();
            samples.truncate(max_samples);
            Ok(CapturedSamples {
                channels: self.channels,
                samples,
            })
        }

        fn stop(&mut self) -> Result<()> {
            self.stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn test_capture_session_pumps_and_bounds() {
        let stopped = Arc::new(AtomicBool::new(false));
        let source = FakeSource {
            blocks: VecDeque::from(vec![vec![0b01, 0b10, 0b11], vec![0b00, 0b01, 0b10]]),
            channels: 2,
            rate: 1_000_000,
            stopped: Arc::clone(&stopped),
        };
        let mut session = CaptureSession::start(Box::new(source), 5).unwrap();
        assert_eq!(session.metadata().sample_rate_hz, 1_000_000);
        assert_eq!(session.pump(10).unwrap(), 3);
        assert!(!session.is_done());
        // The second block is cut at the sample bound.
        assert_eq!(session.pump(10).unwrap(), 2);
        assert!(session.is_done());
        assert_eq!(session.pump(10).unwrap(), 0);
        assert_eq!(session.blocks(), 2);

        let waveform = session.finish().unwrap();
        assert_eq!(waveform.len(), 5);
        assert_eq!(
            waveform.channel(0).unwrap().to_levels(),
            vec![true, false, true, false, true]
        );
        // finish() stops the source exactly once.
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn test_capture_session_drop_stops_the_source() {
        let stopped = Arc::new(AtomicBool::new(false));
        let source = FakeSource {
            blocks: VecDeque::new(),
            channels: 1,
            rate: 1,
            stopped: Arc::clone(&stopped),
        };
        drop(CaptureSession::start(Box::new(source), 16).unwrap());
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn test_capture_session_returns_each_block() {
        let stopped = Arc::new(AtomicBool::new(false));
        let source = FakeSource {
            blocks: VecDeque::from(vec![vec![0b01, 0b10], vec![0b11]]),
            channels: 2,
            rate: 1,
            stopped,
        };
        let mut session = CaptureSession::start(Box::new(source), 2).unwrap();
        let first = session.pump_block(8).unwrap().expect("first block");
        assert_eq!(first.samples, vec![0b01, 0b10]);
        // The waveform is full at two samples, so the next block is refused.
        assert!(session.pump_block(8).unwrap().is_none());
        assert_eq!(session.waveform().len(), 2);
    }

    #[test]
    fn test_capture_session_rejects_channel_mismatch() {
        struct LyingSource;
        impl CaptureSource for LyingSource {
            fn name(&self) -> &str {
                "lying"
            }
            fn metadata(&self) -> Result<CaptureMetadata> {
                Ok(CaptureMetadata {
                    channels: 2,
                    sample_rate_hz: 1,
                    samples: None,
                })
            }
            fn start(&mut self) -> Result<()> {
                Ok(())
            }
            fn read_samples(&mut self, _max_samples: usize) -> Result<CapturedSamples> {
                Ok(CapturedSamples {
                    channels: 1,
                    samples: vec![1],
                })
            }
            fn stop(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let mut session = CaptureSession::start(Box::new(LyingSource), 16).unwrap();
        let error = session.pump(8).unwrap_err().to_string();
        assert!(error.contains("channels"), "{error}");
    }

    #[test]
    fn test_file_capture_source_reads_blocks() {
        let path = std::env::temp_dir().join(format!(
            "omariglol-capture-{}-{}.bin",
            std::process::id(),
            now_test_millis()
        ));
        std::fs::write(&path, [0b01, 0b10, 0b11, 0b00]).unwrap();
        let mut source = FileCaptureSource::open(&path, 2, 500_000).unwrap();
        assert_eq!(source.metadata().unwrap().samples, Some(4));
        assert_eq!(source.metadata().unwrap().channels, 2);
        assert_eq!(source.metadata().unwrap().sample_rate_hz, 500_000);

        let first = source.read_samples(3).unwrap();
        assert_eq!(first.samples, vec![0b01, 0b10, 0b11]);
        assert_eq!(source.metadata().unwrap().samples, Some(1));
        assert_eq!(source.read_samples(8).unwrap().samples, vec![0b00]);
        assert!(source.read_samples(8).unwrap().is_empty());

        // One byte per sample carries at most eight channels.
        assert!(FileCaptureSource::open(&path, 9, 1).is_err());
        assert!(FileCaptureSource::open(&path, 0, 1).is_err());
        std::fs::remove_file(&path).ok();
    }

    fn now_test_millis() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0)
    }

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
