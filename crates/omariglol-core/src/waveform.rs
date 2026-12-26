//! Waveform capture: read a scope's raw acquisition memory and write it to a
//! file the caller can post-process.
//!
//! ## Why this exists
//!
//! On the Rigol DS1000Z family, `:WAV:MODE RAW` is the only way to get the full
//! acquisition memory (up to 24 M points on a DS1054Z with the memory option),
//! but it has two awkward constraints:
//!
//! 1. It only works while the scope is **stopped**.
//! 2. A single `:WAV:DATA?` returns at most **250 k points**; the rest has to be
//!    read in chunks using `:WAV:STAR`/`:WAV:STOP`.
//!
//! This module hides both. [`capture`] stops the instrument, reads the preamble,
//! walks the memory in chunks, stitches the payloads back into one buffer and
//! converts the raw codes to volts using the preamble's scaling factors. The
//! result is written either as a NumPy `.npy` array (the default, so an agent can
//! `numpy.load()` it without pulling samples through its context) or as CSV.
//!
//! No GUI or CLI types leak in here: the frontends decide where the data goes.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::screenshot::parse_ieee_block;
use crate::transport::ScpiTransport;

/// The largest point count a DS1000Z-family instrument can report (24 M on a
/// DS1054Z with the deep-memory option). Anything above this in a `:WAV:PRE?`
/// response is treated as malformed rather than trusted.
const MAX_WAVEFORM_POINTS: u64 = 24_000_000;

/// The SCPI waveform data format (`:WAV:FORM`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaveformFormat {
    /// One 8-bit code per point.
    Byte,
    /// One 16-bit code per point.
    Word,
    /// One decimal number per point, comma-separated ASCII.
    Ascii,
}

impl WaveformFormat {
    /// The SCPI mnemonic for `:WAV:FORM`.
    pub fn mnemonic(&self) -> &'static str {
        match self {
            WaveformFormat::Byte => "BYTE",
            WaveformFormat::Word => "WORD",
            WaveformFormat::Ascii => "ASC",
        }
    }

    /// Parse the format code from a `:WAV:PRE?` preamble.
    pub fn from_preamble_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(WaveformFormat::Byte),
            1 => Some(WaveformFormat::Word),
            2 => Some(WaveformFormat::Ascii),
            _ => None,
        }
    }
}

/// The SCPI waveform acquisition mode (`:WAV:MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaveformMode {
    /// Screen-memory samples only.
    Normal,
    /// Peak-detect envelope over the display.
    Maximum,
    /// The full acquisition memory; requires a stopped instrument.
    Raw,
}

impl WaveformMode {
    /// The SCPI mnemonic for `:WAV:MODE`.
    pub fn mnemonic(&self) -> &'static str {
        match self {
            WaveformMode::Normal => "NORM",
            WaveformMode::Maximum => "MAX",
            WaveformMode::Raw => "RAW",
        }
    }
}

/// Byte order of a 16-bit WORD payload.
///
/// Rigol documentation is inconsistent across firmware revisions, so this is
/// explicit rather than assumed. `Little` matches the common DS1000Z
/// interpretation; a capture that looks byte-swapped (values near the rails)
/// should be retried with `--word-order big`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WordByteOrder {
    Little,
    Big,
}

impl WordByteOrder {
    /// Decode two bytes into a raw word using this byte order.
    fn decode(self, lo: u8, hi: u8) -> u16 {
        match self {
            WordByteOrder::Little => u16::from_le_bytes([lo, hi]),
            WordByteOrder::Big => u16::from_be_bytes([lo, hi]),
        }
    }
}

/// The `:WAV:PRE?` preamble, the scaling factors for the raw sample codes.
///
/// Field order follows the DS1000Z programming guide:
/// `format, type, points, count, xincrement, xorigin, xreference, yincrement,
/// yorigin, yreference`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaveformPreamble {
    /// The data format code (0 = BYTE, 1 = WORD, 2 = ASCII).
    pub format_code: i64,
    /// The acquisition type code (0 = NORM, 1 = MAX, 2 = RAW).
    pub type_code: i64,
    /// The number of points the instrument will return.
    pub points: u64,
    /// The number of waveforms averaged (1 for a single acquisition).
    pub count: i64,
    /// Seconds between consecutive samples.
    pub x_increment: f64,
    /// Time of the first sample, in seconds.
    pub x_origin: f64,
    /// The sample index used as the horizontal reference.
    pub x_reference: f64,
    /// Volts per raw code.
    pub y_increment: f64,
    /// The vertical origin, in raw codes.
    pub y_origin: f64,
    /// The vertical reference, in raw codes.
    pub y_reference: f64,
}

impl WaveformPreamble {
    /// Parse a `:WAV:PRE?` response.
    pub fn parse(text: &str) -> Result<Self> {
        let fields: Vec<&str> = text.trim().split(',').map(str::trim).collect();
        if fields.len() < 10 {
            return Err(Error::Malformed(format!(
                "waveform preamble has {} fields, expected 10: {text:?}",
                fields.len()
            )));
        }
        let num = |index: usize, name: &str| -> Result<f64> {
            let value = fields[index].parse::<f64>().map_err(|_| {
                Error::Malformed(format!(
                    "waveform preamble field {name} is not a number: {:?}",
                    fields[index]
                ))
            })?;
            if !value.is_finite() {
                return Err(Error::Malformed(format!(
                    "waveform preamble field {name} is not finite: {value:?}"
                )));
            }
            Ok(value)
        };
        let points = num(2, "points")?;
        if points < 1.0 || points > MAX_WAVEFORM_POINTS as f64 {
            return Err(Error::Malformed(format!(
                "waveform preamble points {points} outside 1..={MAX_WAVEFORM_POINTS}"
            )));
        }
        Ok(WaveformPreamble {
            format_code: num(0, "format")? as i64,
            type_code: num(1, "type")? as i64,
            points: points as u64,
            count: num(3, "count")? as i64,
            x_increment: num(4, "xincrement")?,
            x_origin: num(5, "xorigin")?,
            x_reference: num(6, "xreference")?,
            y_increment: num(7, "yincrement")?,
            y_origin: num(8, "yorigin")?,
            y_reference: num(9, "yreference")?,
        })
    }

    /// The format implied by the preamble.
    pub fn format(&self) -> Option<WaveformFormat> {
        WaveformFormat::from_preamble_code(self.format_code)
    }
}

/// Options controlling a capture.
#[derive(Debug, Clone)]
pub struct CaptureOptions {
    /// The source channel (`CHAN1`..`CHAN4`), or a math/reference source.
    pub source: String,
    /// The acquisition mode. `Raw` is the full-memory path.
    pub mode: WaveformMode,
    /// The data format.
    pub format: WaveformFormat,
    /// Point count for `NORM`/`MAX`; ignored for `Raw`, which reads the whole
    /// memory reported by the preamble.
    pub points: Option<u64>,
    /// Maximum points per `:WAV:DATA?` transfer.
    ///
    /// The DS1000Z caps a RAW read at 250 000 points; larger requests are
    /// rejected or truncated. The default matches that limit.
    pub chunk_points: u64,
    /// Byte order for a WORD payload.
    pub word_byte_order: WordByteOrder,
    /// Stop the instrument before reading. RAW mode requires this, so it is on
    /// by default; turning it off is only useful when the instrument is already
    /// stopped and the caller wants to preserve a running state.
    pub stop_first: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        CaptureOptions {
            source: "CHAN1".to_string(),
            mode: WaveformMode::Raw,
            format: WaveformFormat::Word,
            points: None,
            // The DS1000Z refuses to return more than 250 k points per read.
            chunk_points: 250_000,
            word_byte_order: WordByteOrder::Little,
            stop_first: true,
        }
    }
}

/// A captured waveform: the preamble plus decoded samples.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Waveform {
    /// The request the capture satisfied.
    pub source: String,
    pub mode: WaveformMode,
    pub format: WaveformFormat,
    /// The instrument's preamble, including the scaling factors.
    pub preamble: WaveformPreamble,
    /// Decoded voltages, one per point.
    pub samples: Vec<f64>,
    /// How many `:WAV:DATA?` chunks were stitched together.
    pub chunks: usize,
}

impl Waveform {
    /// The number of decoded samples.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// True when no samples were decoded.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// The time, in seconds, of the sample at `index`.
    pub fn time_at(&self, index: usize) -> f64 {
        self.preamble.x_origin + index as f64 * self.preamble.x_increment
    }

    /// Iterate `(time, voltage)` pairs.
    pub fn pairs(&self) -> impl Iterator<Item = (f64, f64)> + '_ {
        self.samples
            .iter()
            .enumerate()
            .map(move |(index, voltage)| (self.time_at(index), *voltage))
    }

    /// The sample rate implied by the preamble, in hertz.
    pub fn sample_rate_hz(&self) -> f64 {
        if self.preamble.x_increment > 0.0 {
            1.0 / self.preamble.x_increment
        } else {
            0.0
        }
    }

    /// Parse the two-column CSV [`write_csv`](Self::write_csv) emits
    /// (`time_s,voltage_v`).
    ///
    /// The preamble is reconstructed from the data: `x_origin` is the first
    /// timestamp and `x_increment` the average spacing, so a saved capture can
    /// be opened again without its JSON sidecar.
    pub fn from_csv(text: &str) -> Result<Self> {
        let mut times = Vec::new();
        let mut values = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if index == 0 && line.starts_with("time_s") {
                continue;
            }
            let mut fields = line.split(',');
            let time = fields
                .next()
                .and_then(|field| field.trim().parse::<f64>().ok());
            let value = fields
                .next()
                .and_then(|field| field.trim().parse::<f64>().ok());
            match (time, value) {
                (Some(time), Some(value)) if time.is_finite() && value.is_finite() => {
                    times.push(time);
                    values.push(value);
                }
                _ => {
                    return Err(Error::Malformed(format!(
                        "CSV line {} is not 'time_s,voltage_v': {line:?}",
                        index + 1
                    )));
                }
            }
        }
        if values.is_empty() {
            return Err(Error::Malformed("waveform CSV has no samples".to_string()));
        }
        let x_increment = if times.len() > 1 {
            (times[times.len() - 1] - times[0]) / (times.len() - 1) as f64
        } else {
            1.0
        };
        Ok(Self {
            source: "csv".to_string(),
            mode: WaveformMode::Raw,
            format: WaveformFormat::Ascii,
            preamble: WaveformPreamble {
                format_code: 2,
                type_code: 0,
                points: values.len() as u64,
                count: 1,
                x_increment,
                x_origin: times[0],
                x_reference: 0.0,
                y_increment: 1.0,
                y_origin: 0.0,
                y_reference: 0.0,
            },
            samples: values,
            chunks: 1,
        })
    }

    /// Write the waveform as a two-column CSV (`time_s,voltage_v`).
    pub fn write_csv(&self, path: &Path) -> Result<()> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        writeln!(writer, "time_s,voltage_v")?;
        for (time, voltage) in self.pairs() {
            writeln!(writer, "{time:.12e},{voltage:.9e}")?;
        }
        writer.flush()?;
        Ok(())
    }

    /// Write the waveform as a NumPy `.npy` array of shape `(n, 2)`.
    ///
    /// Column 0 is time in seconds, column 1 is voltage in volts. `numpy.load()`
    /// reads it directly with no extra dependency, which is the point: an agent
    /// can analyse the capture with numpy instead of streaming every sample
    /// through its context.
    pub fn write_npy(&self, path: &Path) -> Result<()> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        write_npy_header(&mut writer, self.samples.len(), 2)?;
        let mut row = Vec::with_capacity(16);
        for (time, voltage) in self.pairs() {
            row.clear();
            row.extend_from_slice(&time.to_le_bytes());
            row.extend_from_slice(&voltage.to_le_bytes());
            writer.write_all(&row)?;
        }
        writer.flush()?;
        Ok(())
    }

    /// Write a JSON metadata sidecar: the preamble, units and capture options.
    pub fn write_metadata(&self, path: &Path) -> Result<()> {
        #[derive(Serialize)]
        struct Metadata<'a> {
            source: &'a str,
            mode: WaveformMode,
            format: WaveformFormat,
            points: usize,
            chunks: usize,
            columns: [&'static str; 2],
            units: [&'static str; 2],
            preamble: &'a WaveformPreamble,
        }
        let metadata = Metadata {
            source: &self.source,
            mode: self.mode,
            format: self.format,
            points: self.samples.len(),
            chunks: self.chunks,
            columns: ["time_s", "voltage_v"],
            units: ["s", "V"],
            preamble: &self.preamble,
        };
        let json = serde_json::to_string_pretty(&metadata)
            .map_err(|err| Error::Other(format!("could not encode metadata: {err}")))?;
        std::fs::write(path, json)?;
        Ok(())
    }
}

/// Write a NumPy v1.0 header for a C-order little-endian float64 array.
fn write_npy_header(writer: &mut impl Write, rows: usize, cols: usize) -> Result<()> {
    let dict = format!("{{'descr': '<f8', 'fortran_order': False, 'shape': ({rows}, {cols}), }}");
    let mut header = dict.into_bytes();
    // The spec requires the total header (magic + version + length + dict) to be
    // a multiple of 64 bytes and to end with a newline, padded with spaces.
    // magic (6) + version (2) + header length (2) = 10 bytes before the dict.
    let base = 10;
    while (base + header.len() + 1) % 64 != 0 {
        header.push(b' ');
    }
    header.push(b'\n');

    writer.write_all(b"\x93NUMPY")?;
    writer.write_all(&[1, 0])?;
    writer.write_all(&(header.len() as u16).to_le_bytes())?;
    writer.write_all(&header)?;
    Ok(())
}

/// Capture a waveform from an open transport.
///
/// In `Raw` mode the instrument is stopped first (the mode is only valid while
/// stopped), then the preamble is read and the memory is walked in
/// `chunk_points`-sized windows via `:WAV:STAR`/`:WAV:STOP`. Every chunk's
/// IEEE-488.2 block is parsed and its payload appended, so the caller gets one
/// contiguous sample vector regardless of how many round trips it took.
pub fn capture(transport: &mut dyn ScpiTransport, options: &CaptureOptions) -> Result<Waveform> {
    if options.chunk_points == 0 {
        return Err(Error::Other(
            "waveform chunk size must be greater than zero".to_string(),
        ));
    }

    // RAW mode is only valid while the instrument is stopped.
    if options.stop_first {
        transport.send(":STOP")?;
    }
    transport.send(&format!(":WAV:SOUR {}", options.source))?;
    transport.send(&format!(":WAV:MODE {}", options.mode.mnemonic()))?;
    transport.send(&format!(":WAV:FORM {}", options.format.mnemonic()))?;
    if let Some(points) = options.points
        && options.mode != WaveformMode::Raw
    {
        transport.send(&format!(":WAV:POIN {points}"))?;
    }

    let preamble_text = transport.query(":WAV:PRE?")?;
    let preamble = WaveformPreamble::parse(&String::from_utf8_lossy(&preamble_text))?;

    let total_points = match options.mode {
        WaveformMode::Raw => preamble.points,
        _ => options.points.unwrap_or(preamble.points),
    };
    if total_points == 0 {
        return Err(Error::Malformed(
            "instrument reports zero waveform points".to_string(),
        ));
    }

    // Expected byte count from the preamble: `points` samples at `bytes_per_point`
    // each. Chunks that would push the accumulated buffer past this bound are
    // rejected so a lying instrument cannot make us allocate without limit.
    let bytes_per_point = match options.format {
        WaveformFormat::Byte => 1u64,
        WaveformFormat::Word => 2,
        // ASCII returns decimal text such as "-1.23e-3,", not one byte per
        // sample. A fixed per-point budget must account for the separators and
        // exponent, or every real capture trips the guard below.
        WaveformFormat::Ascii => 32,
    };
    let max_bytes = total_points.saturating_mul(bytes_per_point);

    let mut raw = Vec::new();
    let mut chunks = 0usize;
    let mut start: u64 = 1;
    while start <= total_points {
        let stop = (start + options.chunk_points - 1).min(total_points);
        transport.send(&format!(":WAV:STAR {start}"))?;
        transport.send(&format!(":WAV:STOP {stop}"))?;
        let block = transport.query(":WAV:DATA?")?;
        let payload = parse_ieee_block(&block).ok_or_else(|| {
            Error::Malformed(format!(
                "waveform chunk {start}..{stop} is not a valid IEEE-488.2 block"
            ))
        })?;
        if (raw.len() as u64).saturating_add(payload.len() as u64) > max_bytes {
            return Err(Error::Malformed(format!(
                "waveform data exceeds the {} points reported by the preamble",
                total_points
            )));
        }
        raw.extend_from_slice(&payload);
        chunks += 1;
        start = stop + 1;
    }

    let samples = decode_samples(&raw, &preamble, options)?;
    Ok(Waveform {
        source: options.source.clone(),
        mode: options.mode,
        format: options.format,
        preamble,
        samples,
        chunks,
    })
}

/// Decode raw waveform bytes into voltages using the preamble scaling factors.
fn decode_samples(
    raw: &[u8],
    preamble: &WaveformPreamble,
    options: &CaptureOptions,
) -> Result<Vec<f64>> {
    let scale = |code: i64| -> f64 {
        (code as f64 - preamble.y_origin - preamble.y_reference) * preamble.y_increment
    };

    let mut samples = Vec::new();
    match options.format {
        WaveformFormat::Byte => {
            samples.reserve(raw.len());
            for &code in raw {
                samples.push(scale(code as i64));
            }
        }
        WaveformFormat::Word => {
            samples.reserve(raw.len() / 2);
            for pair in raw.chunks_exact(2) {
                let code = options.word_byte_order.decode(pair[0], pair[1]);
                samples.push(scale(code as i64));
            }
        }
        WaveformFormat::Ascii => {
            let text = String::from_utf8_lossy(raw);
            for field in text.split(',') {
                let field = field.trim();
                if field.is_empty() {
                    continue;
                }
                let code = field.parse::<f64>().map_err(|_| {
                    Error::Malformed(format!("ASCII waveform sample is not a number: {field:?}"))
                })?;
                samples.push(scale(code as i64));
            }
        }
    }

    // Trim any padding beyond the preamble's point count.
    let expected = preamble.points as usize;
    if expected > 0 && samples.len() > expected {
        samples.truncate(expected);
    }
    Ok(samples)
}

/// The largest number of samples a single digital trace keeps by default.
pub const MAX_DIGITAL_SAMPLES: usize = 1 << 20;

/// One digital channel's levels, bit-packed and bounded.
///
/// A logic analyzer produces one bit per channel per time step. Storing each as
/// a byte is 8× wasteful and unbounded, so levels are packed 64 to a `u64`
/// word and the trace refuses samples past its `max_samples` limit. That makes
/// memory use explicit and predictable: at most `max_samples / 8` bytes per
/// channel, no matter how long the device streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigitalTrace {
    channel: u8,
    max_samples: usize,
    samples: usize,
    /// Bit-packed levels: bit `i` of `words[n]` is sample `n * 64 + i`.
    words: Vec<u64>,
}

impl DigitalTrace {
    /// An empty trace for `channel`, keeping at most `max_samples` levels.
    pub fn new(channel: u8, max_samples: usize) -> Self {
        Self {
            channel,
            max_samples,
            samples: 0,
            words: Vec::new(),
        }
    }

    /// Build a trace from levels, truncating at `max_samples`.
    pub fn from_levels(channel: u8, levels: &[bool], max_samples: usize) -> Self {
        let mut trace = Self::new(channel, max_samples);
        for &level in levels.iter().take(max_samples) {
            trace.push(level);
        }
        trace
    }

    /// The channel index this trace carries.
    pub fn channel(&self) -> u8 {
        self.channel
    }

    /// The sample limit.
    pub fn max_samples(&self) -> usize {
        self.max_samples
    }

    /// How many levels are stored.
    pub fn len(&self) -> usize {
        self.samples
    }

    /// True when no level is stored.
    pub fn is_empty(&self) -> bool {
        self.samples == 0
    }

    /// True when the sample limit is reached.
    pub fn is_full(&self) -> bool {
        self.samples >= self.max_samples
    }

    /// Append a level. Returns false (and stores nothing) when full.
    pub fn push(&mut self, level: bool) -> bool {
        if self.is_full() {
            return false;
        }
        if self.samples % 64 == 0 {
            self.words.push(0);
        }
        if level {
            let word = self.samples / 64;
            self.words[word] |= 1 << (self.samples % 64);
        }
        self.samples += 1;
        true
    }

    /// The level at `index`, or `None` past the end.
    pub fn get(&self, index: usize) -> Option<bool> {
        if index >= self.samples {
            return None;
        }
        Some((self.words[index / 64] >> (index % 64)) & 1 == 1)
    }

    /// Iterate the stored levels in time order.
    pub fn iter(&self) -> impl Iterator<Item = bool> + '_ {
        (0..self.samples).map(|index| self.get(index).expect("index is in range"))
    }

    /// Expand to one `bool` per sample.
    pub fn to_levels(&self) -> Vec<bool> {
        self.iter().collect()
    }

    /// Heap bytes used by the packed levels.
    pub fn bytes_used(&self) -> usize {
        self.words.len() * std::mem::size_of::<u64>()
    }
}

/// A bounded set of digital traces sharing a timebase.
///
/// This is the digital counterpart of [`Waveform`] (which is analog): feed it
/// interleaved sample bytes and it fans each bit out to its channel trace,
/// stopping at `max_samples`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigitalWaveform {
    /// Sample rate in hertz.
    pub sample_rate_hz: u32,
    /// The per-channel sample limit.
    pub max_samples: usize,
    /// Time steps accepted so far.
    pub samples: usize,
    /// One trace per channel, in channel order.
    pub traces: Vec<DigitalTrace>,
}

impl DigitalWaveform {
    /// An empty waveform with `channels` traces, each bounded at `max_samples`.
    pub fn new(sample_rate_hz: u32, channels: u8, max_samples: usize) -> Self {
        Self {
            sample_rate_hz,
            max_samples,
            samples: 0,
            traces: (0..channels)
                .map(|channel| DigitalTrace::new(channel, max_samples))
                .collect(),
        }
    }

    /// Build from interleaved sample bytes (bit `n` is channel `n`).
    pub fn from_interleaved(
        bytes: &[u8],
        sample_rate_hz: u32,
        channels: u8,
        max_samples: usize,
    ) -> Self {
        let mut waveform = Self::new(sample_rate_hz, channels, max_samples);
        for &byte in bytes {
            if !waveform.push(byte) {
                break;
            }
        }
        waveform
    }

    /// Fan one interleaved sample byte out to every trace.
    ///
    /// Returns false (and stores nothing) once the sample limit is reached.
    pub fn push(&mut self, sample: u8) -> bool {
        if self.samples >= self.max_samples {
            return false;
        }
        for trace in &mut self.traces {
            trace.push(sample & (1 << trace.channel()) != 0);
        }
        self.samples += 1;
        true
    }

    /// The trace for `channel`, if the waveform has one.
    pub fn channel(&self, channel: u8) -> Option<&DigitalTrace> {
        self.traces.iter().find(|trace| trace.channel() == channel)
    }

    /// Time steps stored.
    pub fn len(&self) -> usize {
        self.samples
    }

    /// True when no time step was stored.
    pub fn is_empty(&self) -> bool {
        self.samples == 0
    }

    /// True when the sample limit is reached.
    pub fn is_full(&self) -> bool {
        self.samples >= self.max_samples
    }

    /// Heap bytes used by all traces.
    pub fn bytes_used(&self) -> usize {
        self.traces.iter().map(DigitalTrace::bytes_used).sum()
    }

    /// The span covered, in seconds.
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate_hz == 0 {
            return 0.0;
        }
        self.samples as f64 / f64::from(self.sample_rate_hz)
    }

    /// Downsample to `width` columns per channel for drawing.
    ///
    /// Each column covers a slice of time and records whether any sample in it
    /// was high and whether any was low, so a fast square wave becomes a
    /// visible band (`high && low`) instead of aliasing to one level. `width`
    /// is clamped to `1..=samples`; an empty waveform renders no columns.
    pub fn render(&self, width: usize) -> DigitalRender {
        self.render_window(0, self.samples, width, None)
    }

    /// Render the sample window `start..end` into `width` columns.
    ///
    /// This is the zoom/pan primitive: the window is clamped to the capture,
    /// `width` to the window length, and an optional `trigger` sample index is
    /// carried through so the view can mark it. `DigitalRender::samples` stays
    /// the total capture length, and `start`/`end` describe the window.
    pub fn render_window(
        &self,
        start: usize,
        end: usize,
        width: usize,
        trigger: Option<usize>,
    ) -> DigitalRender {
        if self.samples == 0 {
            return DigitalRender {
                sample_rate_hz: self.sample_rate_hz,
                samples: 0,
                start: 0,
                end: 0,
                width: 0,
                trigger,
                traces: self
                    .traces
                    .iter()
                    .map(|trace| RenderTrace {
                        channel: trace.channel(),
                        columns: Vec::new(),
                    })
                    .collect(),
            };
        }
        let start = start.min(self.samples - 1);
        let end = end.clamp(start + 1, self.samples);
        let span = end - start;
        let width = width.clamp(1, span);
        let mut traces: Vec<RenderTrace> = self
            .traces
            .iter()
            .map(|trace| RenderTrace {
                channel: trace.channel(),
                columns: vec![
                    RenderColumn {
                        high: false,
                        low: false,
                    };
                    width
                ],
            })
            .collect();
        for (trace_index, trace) in self.traces.iter().enumerate() {
            for sample in start..end {
                let column = (sample - start) * width / span;
                let cell = &mut traces[trace_index].columns[column];
                if trace.get(sample).unwrap_or(false) {
                    cell.high = true;
                } else {
                    cell.low = true;
                }
            }
        }
        DigitalRender {
            sample_rate_hz: self.sample_rate_hz,
            samples: self.samples,
            start,
            end,
            width,
            trigger,
            traces,
        }
    }
}

/// One rendered column of a digital trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderColumn {
    /// Any sample in this column was high.
    pub high: bool,
    /// Any sample in this column was low.
    pub low: bool,
}

impl RenderColumn {
    /// True when the column contains both levels, i.e. an edge happened.
    pub fn is_transition(&self) -> bool {
        self.high && self.low
    }

    /// The level when the column is constant, `None` when it is empty or a
    /// transition.
    pub fn level(&self) -> Option<bool> {
        match (self.high, self.low) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }
}

/// A rendered channel: one column per horizontal pixel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderTrace {
    /// Channel index.
    pub channel: u8,
    /// The columns, oldest first.
    pub columns: Vec<RenderColumn>,
}

/// A downsampled digital waveform ready to draw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigitalRender {
    /// Sample rate in hertz.
    pub sample_rate_hz: u32,
    /// Total samples in the capture (not just the rendered window).
    pub samples: usize,
    /// First sample shown (`0` for a full render).
    #[serde(default)]
    pub start: usize,
    /// One past the last sample shown (`samples` for a full render).
    #[serde(default)]
    pub end: usize,
    /// Columns per trace.
    pub width: usize,
    /// Trigger sample index, when the capture has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<usize>,
    /// One trace per channel.
    pub traces: Vec<RenderTrace>,
}

impl DigitalRender {
    /// Samples covered by the window.
    pub fn window(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// True when `sample` is inside the rendered window.
    pub fn contains(&self, sample: usize) -> bool {
        sample >= self.start && sample < self.end
    }
}

// ---------------------------------------------------------------------------
// Analog render
// ---------------------------------------------------------------------------

/// One rendered column of an analog trace: the value range it covers.
///
/// Keeping the minimum and maximum (rather than one value) means a fast
/// transient is still visible when thousands of samples share a column.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AnalogColumn {
    /// Smallest value in the column.
    pub min: f64,
    /// Largest value in the column.
    pub max: f64,
}

impl AnalogColumn {
    /// The middle of the column's range, for drawing a trend line.
    pub fn mid(&self) -> f64 {
        (self.min + self.max) / 2.0
    }
}

/// A rendered analog channel: one column per horizontal pixel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalogRenderTrace {
    /// Channel index (0 for a single-channel capture).
    pub channel: u8,
    /// The columns, oldest first.
    pub columns: Vec<AnalogColumn>,
}

/// A downsampled analog waveform ready to draw.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalogRender {
    /// The capture source (e.g. `CHAN1` or `csv`).
    pub source: String,
    /// Sample rate in hertz.
    pub sample_rate_hz: f64,
    /// Total samples in the capture (not just the rendered window).
    pub samples: usize,
    /// First sample shown.
    pub start: usize,
    /// One past the last sample shown.
    pub end: usize,
    /// Columns per trace.
    pub width: usize,
    /// Smallest value in the window, for scaling the view.
    pub min: f64,
    /// Largest value in the window, for scaling the view.
    pub max: f64,
    /// One trace per channel.
    pub traces: Vec<AnalogRenderTrace>,
}

impl AnalogRender {
    /// Samples covered by the window.
    pub fn window(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// True when `sample` is inside the rendered window.
    pub fn contains(&self, sample: usize) -> bool {
        sample >= self.start && sample < self.end
    }
}

// ---------------------------------------------------------------------------
// Incremental render (live capture)
// ---------------------------------------------------------------------------

/// A slice of a render produced while a capture is still running.
///
/// Columns are fixed by the expected capture length, so blocks arrive in
/// order and can be appended: `from_column` is always the previous block's
/// `to_column`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderBlock {
    /// Sample rate in hertz.
    pub sample_rate_hz: u32,
    /// Samples captured so far.
    pub samples: usize,
    /// Expected total samples at the start of the capture.
    pub total: usize,
    /// Columns per trace for the whole capture.
    pub width: usize,
    /// First column in this block.
    pub from_column: usize,
    /// One past the last column in this block.
    pub to_column: usize,
    /// Traces whose `columns` cover `from_column..to_column`.
    pub traces: Vec<RenderTrace>,
}

/// Builds a [`DigitalRender`] incrementally while a capture runs.
///
/// The expected total is known up front (a file's length, a configured sample
/// count), so every sample maps to a fixed column and completed columns can be
/// handed to a viewer as soon as they can no longer change.
pub struct DigitalRenderBuilder {
    sample_rate_hz: u32,
    width: usize,
    total: usize,
    samples: usize,
    traces: Vec<RenderTrace>,
    emitted: usize,
}

impl DigitalRenderBuilder {
    /// A builder for `total` expected samples, rendered `width` columns wide.
    pub fn new(sample_rate_hz: u32, channels: u8, width: usize, total: usize) -> Self {
        let width = width.clamp(1, total.max(1));
        Self {
            sample_rate_hz,
            width,
            total,
            samples: 0,
            traces: (0..channels)
                .map(|channel| RenderTrace {
                    channel,
                    columns: vec![
                        RenderColumn {
                            high: false,
                            low: false,
                        };
                        width
                    ],
                })
                .collect(),
            emitted: 0,
        }
    }

    /// Expected total samples.
    pub fn total(&self) -> usize {
        self.total
    }

    /// Samples pushed so far.
    pub fn samples(&self) -> usize {
        self.samples
    }

    /// Feed interleaved sample bytes. Returns how many were accepted (the
    /// builder stops at the expected total).
    pub fn push(&mut self, samples: &[u8]) -> usize {
        let mut accepted = 0;
        for &sample in samples {
            if self.samples >= self.total {
                break;
            }
            let column = self.samples * self.width / self.total;
            for trace in &mut self.traces {
                let cell = &mut trace.columns[column];
                if sample & (1 << trace.channel) != 0 {
                    cell.high = true;
                } else {
                    cell.low = true;
                }
            }
            self.samples += 1;
            accepted += 1;
        }
        accepted
    }

    /// The columns completed since the last call, if any.
    ///
    /// A column is complete once a later sample has started it, or the
    /// capture is full.
    pub fn take_block(&mut self) -> Option<RenderBlock> {
        if self.total == 0 {
            return None;
        }
        let complete = if self.samples >= self.total {
            self.width
        } else {
            (self.samples * self.width / self.total).min(self.width)
        };
        if complete <= self.emitted {
            return None;
        }
        let from_column = self.emitted;
        self.emitted = complete;
        Some(RenderBlock {
            sample_rate_hz: self.sample_rate_hz,
            samples: self.samples,
            total: self.total,
            width: self.width,
            from_column,
            to_column: complete,
            traces: self
                .traces
                .iter()
                .map(|trace| RenderTrace {
                    channel: trace.channel,
                    columns: trace.columns[from_column..complete].to_vec(),
                })
                .collect(),
        })
    }

    /// The render of the whole expected capture.
    pub fn finish(self) -> DigitalRender {
        DigitalRender {
            sample_rate_hz: self.sample_rate_hz,
            samples: self.total,
            start: 0,
            end: self.total,
            width: self.width,
            trigger: None,
            traces: self.traces,
        }
    }
}

impl Waveform {
    /// Render the whole capture to `width` columns.
    pub fn render(&self, width: usize) -> AnalogRender {
        self.render_window(0, self.samples.len(), width)
    }

    /// Render the sample window `start..end` to `width` columns.
    ///
    /// The window is clamped to the capture and `width` to the window length.
    /// Each column carries the minimum and maximum value it covers, and the
    /// render carries the overall range for vertical scaling.
    pub fn render_window(&self, start: usize, end: usize, width: usize) -> AnalogRender {
        let samples = self.samples.len();
        if samples == 0 {
            return AnalogRender {
                source: self.source.clone(),
                sample_rate_hz: self.sample_rate_hz(),
                samples: 0,
                start: 0,
                end: 0,
                width: 0,
                min: 0.0,
                max: 0.0,
                traces: vec![AnalogRenderTrace {
                    channel: 0,
                    columns: Vec::new(),
                }],
            };
        }
        let start = start.min(samples - 1);
        let end = end.clamp(start + 1, samples);
        let span = end - start;
        let width = width.clamp(1, span);
        let mut columns = vec![
            AnalogColumn {
                min: f64::INFINITY,
                max: f64::NEG_INFINITY,
            };
            width
        ];
        for (offset, value) in self.samples[start..end].iter().enumerate() {
            let column = offset * width / span;
            let value = *value;
            if !value.is_finite() {
                continue;
            }
            let cell = &mut columns[column];
            cell.min = cell.min.min(value);
            cell.max = cell.max.max(value);
        }
        // A column that held only non-finite values becomes a flat zero
        // rather than poisoning the view's scale.
        for column in &mut columns {
            if !column.min.is_finite() || !column.max.is_finite() {
                column.min = 0.0;
                column.max = 0.0;
            }
        }
        let min = columns
            .iter()
            .map(|column| column.min)
            .fold(f64::INFINITY, f64::min);
        let max = columns
            .iter()
            .map(|column| column.max)
            .fold(f64::NEG_INFINITY, f64::max);
        AnalogRender {
            source: self.source.clone(),
            sample_rate_hz: self.sample_rate_hz(),
            samples,
            start,
            end,
            width,
            min,
            max,
            traces: vec![AnalogRenderTrace {
                channel: 0,
                columns,
            }],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A transport that replays queued responses and records what was sent.
    struct MockTransport {
        sent: Vec<String>,
        responses: VecDeque<Vec<u8>>,
    }

    impl MockTransport {
        fn new(responses: Vec<Vec<u8>>) -> Self {
            MockTransport {
                sent: Vec::new(),
                responses: responses.into_iter().collect(),
            }
        }
    }

    impl ScpiTransport for MockTransport {
        fn send(&mut self, command: &str) -> Result<()> {
            self.sent.push(command.to_string());
            Ok(())
        }

        fn receive(&mut self) -> Result<Vec<u8>> {
            self.responses
                .pop_front()
                .ok_or_else(|| Error::Other("no response queued".to_string()))
        }

        fn close(&mut self) -> Result<()> {
            Ok(())
        }

        fn description(&self) -> String {
            "mock".to_string()
        }
    }

    /// Build a definite-length IEEE-488.2 block around `payload`.
    fn block(payload: &[u8]) -> Vec<u8> {
        let mut out = format!("#2{:02}", payload.len()).into_bytes();
        out.extend_from_slice(payload);
        out
    }

    fn preamble_text(format_code: i64, points: u64) -> String {
        // format, type, points, count, xinc, xorig, xref, yinc, yorig, yref
        format!("{format_code},2,{points},1,0.000001,0,0,0.01,0,0")
    }

    #[test]
    fn test_parse_preamble() {
        let preamble = WaveformPreamble::parse("0,0,1200,1,5e-09,0,0,0.01,0,128").unwrap();
        assert_eq!(preamble.format_code, 0);
        assert_eq!(preamble.points, 1200);
        assert_eq!(preamble.x_increment, 5e-9);
        assert_eq!(preamble.y_increment, 0.01);
        assert_eq!(preamble.y_reference, 128.0);
        assert_eq!(preamble.format(), Some(WaveformFormat::Byte));
    }

    #[test]
    fn test_parse_preamble_rejects_short_input() {
        assert!(WaveformPreamble::parse("0,0,1200").is_err());
    }

    #[test]
    fn test_parse_preamble_rejects_non_numeric() {
        assert!(WaveformPreamble::parse("x,0,1200,1,1,1,1,1,1,1").is_err());
    }

    #[test]
    fn test_parse_preamble_rejects_non_finite_points() {
        for bad in ["inf", "-inf", "NaN", "1e400"] {
            let text = format!("0,0,{bad},1,1,1,1,1,1,1");
            assert!(
                WaveformPreamble::parse(&text).is_err(),
                "expected {bad} to be rejected"
            );
        }
    }

    #[test]
    fn test_parse_preamble_rejects_out_of_bounds_points() {
        for bad in ["0", "-5", "25000000"] {
            let text = format!("0,0,{bad},1,1,1,1,1,1,1");
            assert!(
                WaveformPreamble::parse(&text).is_err(),
                "expected {bad} to be rejected"
            );
        }
    }

    #[test]
    fn test_parse_preamble_rejects_non_finite_x_increment() {
        assert!(WaveformPreamble::parse("0,0,1200,1,inf,0,0,0.01,0,128").is_err());
        assert!(WaveformPreamble::parse("0,0,1200,1,NaN,0,0,0.01,0,128").is_err());
    }

    #[test]
    fn test_parse_preamble_rejects_non_finite_y_reference() {
        assert!(WaveformPreamble::parse("0,0,1200,1,5e-09,0,0,0.01,0,inf").is_err());
    }

    #[test]
    fn test_decode_byte_samples() {
        let preamble = WaveformPreamble {
            format_code: 0,
            type_code: 2,
            points: 3,
            count: 1,
            x_increment: 1e-6,
            x_origin: 0.0,
            x_reference: 0.0,
            y_increment: 0.01,
            y_origin: 0.0,
            y_reference: 128.0,
        };
        let options = CaptureOptions {
            format: WaveformFormat::Byte,
            ..Default::default()
        };
        let samples = decode_samples(&[128, 129, 127], &preamble, &options).unwrap();
        assert_eq!(samples, vec![0.0, 0.01, -0.01]);
    }

    #[test]
    fn test_decode_word_little_and_big() {
        let preamble = WaveformPreamble {
            format_code: 1,
            type_code: 2,
            points: 1,
            count: 1,
            x_increment: 1e-6,
            x_origin: 0.0,
            x_reference: 0.0,
            y_increment: 1.0,
            y_origin: 0.0,
            y_reference: 0.0,
        };
        let raw = [0x01u8, 0x00u8]; // 1 little-endian, 256 big-endian
        let little = CaptureOptions {
            format: WaveformFormat::Word,
            word_byte_order: WordByteOrder::Little,
            ..Default::default()
        };
        assert_eq!(decode_samples(&raw, &preamble, &little).unwrap(), vec![1.0]);

        let big = CaptureOptions {
            word_byte_order: WordByteOrder::Big,
            ..little
        };
        assert_eq!(decode_samples(&raw, &preamble, &big).unwrap(), vec![256.0]);
    }

    #[test]
    fn test_decode_ascii_samples() {
        let preamble = WaveformPreamble {
            format_code: 2,
            type_code: 2,
            points: 3,
            count: 1,
            x_increment: 1e-6,
            x_origin: 0.0,
            x_reference: 0.0,
            y_increment: 1.0,
            y_origin: 0.0,
            y_reference: 0.0,
        };
        let options = CaptureOptions {
            format: WaveformFormat::Ascii,
            ..Default::default()
        };
        let samples = decode_samples(b"1,2,3", &preamble, &options).unwrap();
        assert_eq!(samples, vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn test_capture_stitches_raw_chunks() {
        let preamble = preamble_text(0, 5);
        let options = CaptureOptions {
            format: WaveformFormat::Byte,
            chunk_points: 2,
            ..Default::default()
        };
        // Three chunks: 2 + 2 + 1 points.
        let mut mock = MockTransport::new(vec![
            preamble.into_bytes(),
            block(&[128, 129]),
            block(&[130, 131]),
            block(&[132]),
        ]);

        let waveform = capture(&mut mock, &options).unwrap();
        assert_eq!(waveform.len(), 5);
        assert_eq!(waveform.chunks, 3);
        // y_increment is 0.01 V/code with a zero origin, so code 128 -> 1.28 V.
        assert_eq!(waveform.samples, vec![1.28, 1.29, 1.3, 1.31, 1.32]);
        // It stopped first, selected the source, and walked STAR/STOP windows.
        assert!(mock.sent.contains(&":STOP".to_string()));
        assert!(mock.sent.contains(&":WAV:SOUR CHAN1".to_string()));
        assert!(mock.sent.contains(&":WAV:STAR 1".to_string()));
        assert!(mock.sent.contains(&":WAV:STOP 2".to_string()));
        assert!(mock.sent.contains(&":WAV:STAR 3".to_string()));
        assert!(mock.sent.contains(&":WAV:STOP 4".to_string()));
        assert!(mock.sent.contains(&":WAV:STAR 5".to_string()));
        assert!(mock.sent.contains(&":WAV:STOP 5".to_string()));
    }

    #[test]
    fn test_capture_ascii_uses_a_text_sized_byte_budget() {
        let preamble = preamble_text(2, 3);
        let options = CaptureOptions {
            format: WaveformFormat::Ascii,
            chunk_points: 3,
            ..Default::default()
        };
        // Each ASCII sample is several bytes ("-1.23e-3,"). A one-byte-per-point
        // budget would reject this valid capture on the first chunk.
        let payload = b"-1.23e-3,4.56,0.0";
        let mut mock = MockTransport::new(vec![preamble.into_bytes(), block(payload)]);
        let waveform = capture(&mut mock, &options).unwrap();
        assert_eq!(waveform.len(), 3);
    }

    #[test]
    fn test_capture_rejects_zero_points() {
        let options = CaptureOptions::default();
        let mut mock = MockTransport::new(vec![b"0,0,0,1,1,0,0,1,0,0".to_vec()]);
        let err = capture(&mut mock, &options).unwrap_err();
        assert!(matches!(err, Error::Malformed(_)));
    }

    #[test]
    fn test_capture_rejects_bad_block() {
        let options = CaptureOptions {
            format: WaveformFormat::Byte,
            ..Default::default()
        };
        let mut mock = MockTransport::new(vec![
            // 11 payload bytes, so the preamble must admit at least that many
            // points for the passthrough path to stay under the byte cap.
            preamble_text(0, 12).into_bytes(),
            b"not a block".to_vec(),
        ]);
        // A non-block payload is passed through by the parser, so force a
        // malformed header instead.
        let mut mock2 = MockTransport::new(vec![preamble_text(0, 1).into_bytes(), b"#x".to_vec()]);
        assert!(capture(&mut mock, &options).is_ok());
        assert!(capture(&mut mock2, &options).is_err());
    }

    #[test]
    fn test_time_and_pairs() {
        let waveform = Waveform {
            source: "CHAN1".to_string(),
            mode: WaveformMode::Raw,
            format: WaveformFormat::Byte,
            preamble: WaveformPreamble {
                format_code: 0,
                type_code: 2,
                points: 2,
                count: 1,
                x_increment: 0.5,
                x_origin: 1.0,
                x_reference: 0.0,
                y_increment: 1.0,
                y_origin: 0.0,
                y_reference: 0.0,
            },
            samples: vec![10.0, 11.0],
            chunks: 1,
        };
        assert_eq!(waveform.time_at(0), 1.0);
        assert_eq!(waveform.time_at(1), 1.5);
        let pairs: Vec<_> = waveform.pairs().collect();
        assert_eq!(pairs, vec![(1.0, 10.0), (1.5, 11.0)]);
    }

    #[test]
    fn test_write_npy_roundtrip_header() {
        let dir = std::env::temp_dir().join(format!(
            "omariglol-npy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wave.npy");

        let waveform = Waveform {
            source: "CHAN1".to_string(),
            mode: WaveformMode::Raw,
            format: WaveformFormat::Byte,
            preamble: WaveformPreamble {
                format_code: 0,
                type_code: 2,
                points: 2,
                count: 1,
                x_increment: 1.0,
                x_origin: 0.0,
                x_reference: 0.0,
                y_increment: 1.0,
                y_origin: 0.0,
                y_reference: 0.0,
            },
            samples: vec![1.0, 2.0],
            chunks: 1,
        };
        waveform.write_npy(&path).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"\x93NUMPY"));
        // Pull the header length out of the v1.0 prefix.
        let header_len = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
        let header = std::str::from_utf8(&bytes[10..10 + header_len]).unwrap();
        assert!(header.contains("'shape': (2, 2)"));
        // 10 magic/version/length bytes + header + 2 rows * 2 columns * 8 bytes.
        assert_eq!(bytes.len(), 10 + header_len + 2 * 2 * 8);
        // Total header length is a multiple of 64.
        assert_eq!((10 + header_len) % 64, 0);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_write_csv_and_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "omariglol-csv-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let waveform = Waveform {
            source: "CHAN2".to_string(),
            mode: WaveformMode::Raw,
            format: WaveformFormat::Word,
            preamble: WaveformPreamble {
                format_code: 1,
                type_code: 2,
                points: 1,
                count: 1,
                x_increment: 1e-6,
                x_origin: 0.0,
                x_reference: 0.0,
                y_increment: 1.0,
                y_origin: 0.0,
                y_reference: 0.0,
            },
            samples: vec![0.5],
            chunks: 1,
        };
        let csv = dir.join("wave.csv");
        let meta = dir.join("wave.json");
        waveform.write_csv(&csv).unwrap();
        waveform.write_metadata(&meta).unwrap();

        let csv_text = std::fs::read_to_string(&csv).unwrap();
        assert!(csv_text.starts_with("time_s,voltage_v\n"));
        assert!(csv_text.contains("5.000000000e-1"));

        let meta_text = std::fs::read_to_string(&meta).unwrap();
        assert!(meta_text.contains("\"source\": \"CHAN2\""));
        assert!(meta_text.contains("\"points\": 1"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_digital_trace_packs_and_bounds() {
        let mut trace = DigitalTrace::new(0, 70);
        for i in 0..100 {
            // Only the first 70 pushes are accepted.
            assert_eq!(trace.push(i % 3 == 0), i < 70);
        }
        assert_eq!(trace.len(), 70);
        assert!(trace.is_full());
        assert_eq!(trace.get(0), Some(true));
        assert_eq!(trace.get(1), Some(false));
        assert_eq!(trace.get(70), None);
        // 70 samples fit in two words (16 bytes), not 70.
        assert_eq!(trace.bytes_used(), 2 * 8);
        assert!(trace.bytes_used() < trace.len());
    }

    #[test]
    fn test_digital_trace_crosses_word_boundary() {
        let mut trace = DigitalTrace::new(2, 130);
        for i in 0..130 {
            trace.push(i == 63 || i == 64 || i == 129);
        }
        // Samples 63 and 64 live in different words.
        assert_eq!(trace.get(63), Some(true));
        assert_eq!(trace.get(64), Some(true));
        assert_eq!(trace.get(65), Some(false));
        assert_eq!(trace.get(129), Some(true));
        assert_eq!(trace.to_levels().len(), 130);
    }

    #[test]
    fn test_digital_trace_from_levels_truncates() {
        let levels = [true, false, true, true];
        let trace = DigitalTrace::from_levels(1, &levels, 2);
        assert_eq!(trace.to_levels(), vec![true, false]);
        assert_eq!(trace.channel(), 1);
        assert_eq!(trace.max_samples(), 2);
        // A zero limit accepts nothing.
        let mut empty = DigitalTrace::new(0, 0);
        assert!(!empty.push(true));
        assert!(empty.is_empty());
        assert!(empty.is_full());
    }

    #[test]
    fn test_digital_waveform_fans_out_and_bounds() {
        // Bit 0 is channel 0, bit 1 is channel 1.
        let waveform =
            DigitalWaveform::from_interleaved(&[0b01, 0b10, 0b11, 0b00], 1_000_000, 2, 3);
        assert_eq!(waveform.len(), 3);
        assert!(waveform.is_full());
        assert_eq!(
            waveform.channel(0).unwrap().to_levels(),
            vec![true, false, true]
        );
        assert_eq!(
            waveform.channel(1).unwrap().to_levels(),
            vec![false, true, true]
        );
        assert!(waveform.channel(2).is_none());
        assert!((waveform.duration_secs() - 3e-6).abs() < 1e-12);
    }

    #[test]
    fn test_digital_waveform_zero_limit_and_serde() {
        let mut waveform = DigitalWaveform::new(1000, 4, 0);
        assert!(!waveform.push(0xFF));
        assert!(waveform.is_empty());
        assert!(waveform.is_full());
        assert_eq!(waveform.duration_secs(), 0.0);

        let waveform = DigitalWaveform::from_interleaved(&[0b1010, 0b0101], 500_000, 4, 16);
        let json = serde_json::to_string(&waveform).unwrap();
        let back: DigitalWaveform = serde_json::from_str(&json).unwrap();
        assert_eq!(back, waveform);
    }

    #[test]
    fn test_render_constant_and_transitions() {
        // ch0 is constantly high; ch1 alternates.
        let waveform = DigitalWaveform::from_interleaved(&[0b01, 0b11, 0b01, 0b11], 1000, 2, 16);
        let render = waveform.render(2);
        assert_eq!(render.width, 2);
        assert_eq!(render.samples, 4);
        assert_eq!(render.traces.len(), 2);
        assert_eq!(
            render.traces[0].columns,
            vec![
                RenderColumn {
                    high: true,
                    low: false
                };
                2
            ]
        );
        assert_eq!(
            render.traces[1].columns,
            vec![
                RenderColumn {
                    high: true,
                    low: true
                };
                2
            ]
        );
        assert!(render.traces[1].columns[0].is_transition());
        assert_eq!(render.traces[0].columns[0].level(), Some(true));
        assert_eq!(render.traces[1].columns[0].level(), None);
    }

    #[test]
    fn test_render_width_clamps_and_empty_renders_nothing() {
        let waveform = DigitalWaveform::from_interleaved(&[0b01, 0b01, 0b01], 1000, 1, 16);
        // More columns than samples: one column per sample.
        assert_eq!(waveform.render(99).width, 3);
        // At least one column.
        assert_eq!(waveform.render(0).width, 1);

        let empty = DigitalWaveform::new(1000, 2, 16);
        let render = empty.render(8);
        assert_eq!(render.width, 0);
        assert_eq!(render.samples, 0);
        assert_eq!(render.traces.len(), 2);
        assert!(render.traces.iter().all(|trace| trace.columns.is_empty()));
    }

    #[test]
    fn test_render_serde_round_trip() {
        let waveform = DigitalWaveform::from_interleaved(&[0b01, 0b10, 0b11], 500_000, 2, 16);
        let render = waveform.render(3);
        let json = serde_json::to_string(&render).unwrap();
        let back: DigitalRender = serde_json::from_str(&json).unwrap();
        assert_eq!(back, render);
    }

    #[test]
    fn test_render_window_shows_a_subrange() {
        // ch0: 0,1,0,1,0,1,0,1
        let waveform = DigitalWaveform::from_interleaved(
            &[0b00, 0b01, 0b00, 0b01, 0b00, 0b01, 0b00, 0b01],
            1000,
            1,
            16,
        );
        let render = waveform.render_window(2, 6, 4, Some(3));
        assert_eq!(render.start, 2);
        assert_eq!(render.end, 6);
        assert_eq!(render.samples, 8);
        assert_eq!(render.window(), 4);
        assert_eq!(render.width, 4);
        assert_eq!(render.trigger, Some(3));
        assert!(render.contains(3));
        assert!(!render.contains(6));
        // Samples 2..6 are 0,1,0,1: one column each.
        assert_eq!(
            render.traces[0]
                .columns
                .iter()
                .map(RenderColumn::level)
                .collect::<Vec<_>>(),
            vec![Some(false), Some(true), Some(false), Some(true)]
        );
    }

    #[test]
    fn test_render_window_clamps() {
        let waveform = DigitalWaveform::from_interleaved(&[0b01, 0b01, 0b01, 0b01], 1000, 1, 16);
        // A start past the end is pulled to the last sample.
        let render = waveform.render_window(99, 99, 10, None);
        assert_eq!((render.start, render.end), (3, 4));
        // More columns than the window: one column per sample.
        assert_eq!(waveform.render_window(0, 2, 99, None).width, 2);
        // Zero columns still yields one.
        assert_eq!(waveform.render_window(0, 4, 0, None).width, 1);
        // An empty capture keeps its traces but has no window.
        let empty = DigitalWaveform::new(1000, 2, 8);
        let render = empty.render_window(0, 4, 8, Some(1));
        assert_eq!((render.start, render.end, render.width), (0, 0, 0));
        assert_eq!(render.traces.len(), 2);
    }

    /// An analog waveform with one millisecond spacing.
    fn analog(samples: Vec<f64>) -> Waveform {
        Waveform {
            source: "CHAN1".to_string(),
            mode: WaveformMode::Raw,
            format: WaveformFormat::Ascii,
            preamble: WaveformPreamble {
                format_code: 2,
                type_code: 0,
                points: samples.len() as u64,
                count: 1,
                x_increment: 1e-3,
                x_origin: 0.0,
                x_reference: 0.0,
                y_increment: 1.0,
                y_origin: 0.0,
                y_reference: 0.0,
            },
            samples,
            chunks: 1,
        }
    }

    #[test]
    fn test_render_analog_min_max() {
        let waveform = analog(vec![0.0, 1.0, 0.0, 1.0, 2.0]);
        let render = waveform.render(3);
        // column = i * 3 / 5 → 0, 0, 1, 1, 2
        assert_eq!(render.width, 3);
        assert_eq!(render.samples, 5);
        assert_eq!(
            render.traces[0].columns[0],
            AnalogColumn { min: 0.0, max: 1.0 }
        );
        assert_eq!(
            render.traces[0].columns[1],
            AnalogColumn { min: 0.0, max: 1.0 }
        );
        assert_eq!(
            render.traces[0].columns[2],
            AnalogColumn { min: 2.0, max: 2.0 }
        );
        assert_eq!((render.min, render.max), (0.0, 2.0));
        assert!((render.sample_rate_hz - 1000.0).abs() < 1e-9);
        assert_eq!(render.window(), 5);
        assert_eq!(render.traces[0].columns[0].mid(), 0.5);
    }

    #[test]
    fn test_render_analog_clamps_and_handles_non_finite() {
        let waveform = analog(vec![1.0, f64::NAN, 3.0, 5.0]);
        let render = waveform.render_window(1, 3, 10);
        assert_eq!((render.start, render.end), (1, 3));
        assert_eq!(render.width, 2);
        // The NaN column is flat zero; the 3.0 one is exact.
        assert_eq!(
            render.traces[0].columns[0],
            AnalogColumn { min: 0.0, max: 0.0 }
        );
        assert_eq!(
            render.traces[0].columns[1],
            AnalogColumn { min: 3.0, max: 3.0 }
        );

        // A start past the end is pulled to the last sample.
        let render = waveform.render_window(99, 99, 5);
        assert_eq!((render.start, render.end), (3, 4));
        // Zero columns still yields one.
        assert_eq!(waveform.render_window(0, 4, 0).width, 1);

        let empty = analog(Vec::new());
        let render = empty.render(8);
        assert_eq!((render.start, render.end, render.width), (0, 0, 0));
        assert_eq!((render.min, render.max), (0.0, 0.0));
        assert_eq!(render.traces.len(), 1);
    }

    #[test]
    fn test_csv_round_trip() {
        let path = std::env::temp_dir().join(format!(
            "omariglol-analog-{}-{}.csv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let waveform = analog(vec![0.0, 1.5, -2.0]);
        waveform.write_csv(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed = Waveform::from_csv(&text).unwrap();
        assert_eq!(parsed.samples, waveform.samples);
        assert!((parsed.preamble.x_increment - waveform.preamble.x_increment).abs() < 1e-12);
        assert_eq!(parsed.source, "csv");
        std::fs::remove_file(&path).ok();

        // A headerless single row works.
        assert!(Waveform::from_csv("0.0,1.0\n").is_ok());
        // An empty file and a malformed row are rejected.
        assert!(Waveform::from_csv("time_s,voltage_v\n").is_err());
        assert!(Waveform::from_csv("0.0,1.0\nnonsense\n").is_err());
    }

    #[test]
    fn test_render_builder_emits_columns_in_order() {
        let mut builder = DigitalRenderBuilder::new(1000, 1, 4, 8);
        // Two samples fill column 0 (both levels seen).
        assert_eq!(builder.push(&[0b0, 0b1]), 2);
        let block = builder.take_block().expect("column 0");
        assert_eq!((block.from_column, block.to_column), (0, 1));
        assert_eq!(
            block.traces[0].columns[0],
            RenderColumn {
                high: true,
                low: true
            }
        );
        assert!(builder.take_block().is_none());

        // Two more fill column 1 (all low).
        assert_eq!(builder.push(&[0b0, 0b0]), 2);
        let block = builder.take_block().expect("column 1");
        assert_eq!((block.from_column, block.to_column), (1, 2));
        assert_eq!(
            block.traces[0].columns[0],
            RenderColumn {
                high: false,
                low: true
            }
        );

        // The last four samples fill columns 2 and 3 (all high).
        assert_eq!(builder.push(&[0b1, 0b1, 0b1, 0b1]), 4);
        let block = builder.take_block().expect("columns 2..4");
        assert_eq!((block.from_column, block.to_column), (2, 4));
        assert_eq!(block.samples, 8);
        assert!(
            block.traces[0]
                .columns
                .iter()
                .all(|column| column.high && !column.low)
        );
        // Full: nothing more is accepted or emitted.
        assert_eq!(builder.push(&[0xFF; 4]), 0);
        assert!(builder.take_block().is_none());

        // The incremental result matches a one-shot render.
        let waveform = DigitalWaveform::from_interleaved(
            &[0b0, 0b1, 0b0, 0b0, 0b1, 0b1, 0b1, 0b1],
            1000,
            1,
            8,
        );
        assert_eq!(builder.finish(), waveform.render(4));
    }

    #[test]
    fn test_render_builder_two_channels() {
        let mut builder = DigitalRenderBuilder::new(1_000_000, 2, 2, 2);
        builder.push(&[0b01]);
        let block = builder.take_block().unwrap();
        assert!(block.traces[0].columns[0].high);
        assert!(!block.traces[0].columns[0].low);
        assert!(!block.traces[1].columns[0].high);
        assert!(block.traces[1].columns[0].low);

        builder.push(&[0b10]);
        let block = builder.take_block().unwrap();
        assert_eq!((block.from_column, block.to_column), (1, 2));
        assert!(!block.traces[0].columns[0].high);
        assert!(block.traces[0].columns[0].low);
        assert!(block.traces[1].columns[0].high);
        assert!(!block.traces[1].columns[0].low);
    }

    #[test]
    fn test_render_builder_clamps_width_to_total() {
        let builder = DigitalRenderBuilder::new(1, 1, 99, 4);
        assert_eq!(builder.finish().width, 4);
        let mut empty = DigitalRenderBuilder::new(1, 1, 4, 0);
        assert_eq!(empty.push(&[0xFF]), 0);
        assert!(empty.take_block().is_none());
    }
}
