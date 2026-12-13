# DAQ support: NI USB-6009 (via librenidaq)

The USB-6009 is *not* an SCPI instrument, so it does not fit omariglol's
VXI-11 / raw-TCP / USBTMC transports. It gets a first-class **DAQ backend**
in the core, built on [librenidaq](https://github.com/brrrassica/librenidaq)
— a clean-room reimplementation of the NI-DAQmx C ABI whose USB-6009 wire
grammar is verified byte-identical to NI's against committed captures.

Decision (2026-12): **Rust core backend first**; scripting and GUI/plugin
surfaces follow on top of it.

## Approach

The Rust core reuses its existing `rusb` (libusb-1.0) layer
(`crates/omariglol-core/src/usb/`) and ports librenidaq's frame grammar —
`[u16 flags][u16 total][u16 total-4][payload]`, big-endian, plus the AO/AI
command templates — rather than dlopening `libnidaqmx.so`. No C FFI, no
SONAME conflicts; omariglol's existing USB udev/permission plumbing applies
unchanged. librenidaq remains the C/Python-facing ABI-compatible library
and the reference implementation the Rust port is diffed against.

## Planned changes in omariglol

All feature-gated like the existing `usb` feature:

1. **New module `crates/omariglol-core/src/daq/`** (behind a `daq` cargo
   feature):
   - `usb6009.rs` — the frame grammar ported to Rust on the existing
     `UsbHandle`: open + 300 ms settle, AO on-demand write
     (DAC codes = 813.25·V − 9.25 per-channel model), AI on-demand read +
     volts fit, finite timed acquisition (u32 divisor = 24 MHz/rate,
     1–2-channel template), digital port read/write, counter read.
   - `task.rs` — the small task/channel state machine (create/commit
     rules, range envelopes, lazy AO range enforcement, refusals) matching
     librenidaq's
     [device guide](https://brrrassica.github.io/librenidaq/guide/hardware/).
   - NI-compatible error codes surfaced through omariglol's `Error` type.
2. **`Transport::Daq` + `Target::Daq { serial }`** in `device.rs`; dispatch
   in `transport/mod.rs`.
3. **Discovery**: list USB-6009 devices (`3923:717b`) alongside USBTMC
   instruments, with serial and friendly name.
4. **Driver layer** (`driver.rs`): a `Usb6009Driver` presenting the same
   primitives SCPI drivers present (identity, read/write value, acquire,
   set analog out, count edges), so the timeline, `measure`, and
   `waveform` modules consume DAQ data without special cases.
5. **Scripting**: `omariglol.connect_daq(serial)` returning a handle with
   `read_ai`, `write_ao`, `read_di`, `write_do`, `count_edges`, `acquire`.
6. **Packaging**: `scripts/99-omariglol-usb.rules` gains `3923:717b`; the
   doctor script learns the check.
7. **GUI/plugin** (later): the Tauri app and Omarchy bar widget treat the
   DAQ as a device row.

## Phasing

| Phase | Content | Gate |
|---|---|---|
| 1 | Core `daq` module + `Transport::Daq` + AO/AI on-demand | Rust primitives byte-match librenidaq's frames on the same actions |
| 2 | Timed acquisition + digital + counter | librenidaq conformance-script parity |
| 3 | Discovery + driver + scripting bindings | device shows up in `riglol discover` |
| 4 | GUI/plugin surfaces, packaging/doctor | — |

**Status (2026-12-11): phase 1 shipped for AO, AI, DIO and counter on
demand.** `crates/omariglol-core/src/daq/` exists behind the `daq` cargo
feature (default on), and the CLI has `riglol daq list`, `riglol daq set
<ao0|ao1> <volts>`, `riglol daq read` (one on-demand ai0 reading, printed
as volts + raw ADC code), `riglol daq dio read|write|dir` (digital
port0), and `riglol daq count --reads N` (ctr0 edge counting).

The AO gate passed in round 10; the AI gate passed in round 11
(`tools/conformance.py --ai N` on the librenidaq side): 95 EP1 frames
byte-identical across the two backends, EP2 ADC codes within loopback
noise. The AI template's ARM frame (`00 14 02 03`) gets no EP1 ACK — its
response is the 2-byte ADC result itself on EP2 IN, exactly as librenidaq
captured it. The DIO gate passed in round 12 (`tools/conformance.py
--dio`): 12 EP1 frames byte-identical, including the extended read ACK
carrying the port value. The counter gate passed in round 13
(`tools/conformance.py --counter N`): 12 EP1 frames byte-identical,
count ACKs included (PFI0 unwired, so nonzero counts are not gated).

One deviation from the original plan: instead of a `Transport::Daq` variant
on the SCPI `Target`/`Session` machinery, the DAQ backend stands beside it
— the USB-6009 is not an SCPI instrument, and a `Target` whose address is
an `IpAddr` would be a lie. A proper discovery/target story comes with
phase 3. Nonzero counter counts (PFI0 wiring) remain in the backlog.

The byte-match gates keep the clean-room rule intact: nothing enters the
Rust core that was not already proven by committed librenidaq captures.
The full librenidaq-side view:
[integration plan](https://brrrassica.github.io/librenidaq/technical/integration-omariglol/).
