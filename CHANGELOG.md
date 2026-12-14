# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
semantic versioning.

## [0.2.0] — 2026-12-13

Complete instrument lifecycle and a shell that follows its own design.

### Added

- **Full workspace lifecycle in the CLI.** `riglol workspace` now has `use`,
  `add`, `remove`, `rename` and `delete` alongside `list`, `create` and `show`;
  `list`/`show` gained `--json`, and the active workspace is marked.
- **`Workspace.remove_instrument()`** in the Python API, the counterpart to
  `add_instrument()`, closing the session and cleaning presets, rules and
  triggers that referenced it.
- **Per-instrument removal from the Discovery cache** in the desktop app, next
  to the existing clear-all.
- **Instrument removal in the Omarchy panel**, so network detection is
  reversible without leaving the shell.
- **Command palette** (`Ctrl+K`) and **activity drawer** (`Ctrl+\``) in the
  desktop shell, with the drawer trapping and restoring focus.
- **Driver operation filter** in the Instrument panel.
- **Confirmation step** for destructive actions (remove instrument, delete
  workspace, clear discovery cache).

### Changed

- The desktop app persists structural workspace changes (add/remove instrument,
  trigger edges) immediately instead of waiting for the Save button.
- The active workspace is remembered across restarts.
- A `usb:...` address selects the USB transport on its own; `--usb` is no
  longer required as well.
- The rail highlights the view currently in the viewport, lists the Instrument
  panel, and remembers pin/auto-expand preferences.
- The starter script in the Script panel is runnable as-is.
- Cached discovery rows already in the workspace say so instead of offering a
  duplicate Add.

### Fixed

- Instrument ids no longer disagree with an explicitly requested transport
  (a VXI-11 instrument could be stored as `raw:...`).
- Saved connection state is reset on load, so a restart cannot show an
  instrument as connected with no session behind it.
- Benchmark **Cancel** stops the run instead of only stopping the chart.
- Every error alert carries its recovery hint, and the stale "Open one from
  Search" copy is gone.
- `riglol measure`/`autoscale` exit non-zero when nothing succeeded.
- VXI-11 and USBTMC receive now enforce the same 32 MiB `MAX_RESPONSE` cap as
  raw TCP, so a device that never signals end-of-message cannot exhaust memory
  (#34, #35).
- Waveform capture validates the point count in the instrument preamble and
  caps the accumulated payload bytes, so a malformed `:WAV:PRE?` response cannot
  drive an unbounded chunk loop (#40).

## [0.1.9] — 2026-11-17

First-class detection and identity for non-SCPI USB instruments, starting with
the NI USB-6009.

### Added

- **NI USB-6009 is a first-class USB device.** The National Instruments
  USB-6009 multifunction I/O card (`3923:717b`) is now recognised by its USB
  vendor/product id, listed by `riglol usb list` with a `daq` driver kind, and
  folded into discovery — even though it speaks no SCPI and exposes no USBTMC
  interface. It is labelled as a *data acquisition device*
  (`InstrumentType::DataAcquisition`) and deliberately carries an empty SCPI
  command surface. A udev rule grants unprivileged enumeration. Detection and
  identity only for now; no DAQ I/O.
- **Descriptor-based USB device registry.** A new `USB_DEVICE_PROFILES` table
  in `omariglol-core` classifies non-SCPI USB instruments by `vendor:product`
  — the descriptor analogue of the IDN-keyed `DRIVER_PROFILES`.

### Added

- **First DAQ backend: NI USB-6009.** A feature-gated `daq` module in
  `omariglol-core` (`crates/omariglol-core/src/daq/`), a Rust port of
  [librenidaq](https://github.com/brrrassica/librenidaq)'s verified USB-6009
  frame grammar (clean-room, byte-identical to NI-DAQmx against committed
  captures). Shipped for on-demand analog output: `riglol daq list` and
  `riglol daq set ao0|ao1 <volts>` (with the device's lazy [0, 5] envelope
  and NI-compatible error codes). Gate: the same six-write sequence through
  the Rust backend and librenidaq's C shim produced byte-identical usbmon
  captures.
- **On-demand analog input on the USB-6009** (`riglol daq read`): the
  captured 16-command AI template ported to Rust, including the ARM-frame
  subtlety (`00 14 02 03` gets no EP1 ACK — its response is the 2-byte ADC
  result itself on EP2 IN) and librenidaq's measured loopback volts fit.
  Gate: `tools/conformance.py --ai N` on the librenidaq side — 95 EP1
  frames byte-identical across the two backends, ADC codes within
  loopback noise.
- **Digital I/O on the USB-6009** (`riglol daq dio read|write|dir`): the
  captured port0 primitives ported to Rust (`dio_read_port`,
  `dio_write_port`, `dio_set_dir`). The read response is the extended
  10-byte ACK carrying the whole-port value at byte 8 (line masking stays
  host-side); write and direction use the standard ACK. Gate:
  `tools/conformance.py --dio` on the librenidaq side drives direction
  `ff` → write `0f` → read → write `a5` → read → direction `f0` (all lines
  output during reads, so read-back is deterministic) — 12 EP1 frames
  byte-identical across the two backends.
- **Counter input on the USB-6009** (`riglol daq count --reads N`): the
  captured ctr0 primitives ported to Rust (`ci_start`, `ci_read_count`,
  `ci_stop`). Start is the arm + go pair; each scalar read's extended ACK
  carries the 32-bit count little-endian at bytes 6..9; stop is a single
  command. Gate: `tools/conformance.py --counter N` on the librenidaq
  side starts ctr0, takes N reads and stops (PFI0 is unwired, so counts
  read 0 on both sides and only the frames are gated) — 12 EP1 frames
  byte-identical across the two backends.

### Fixed

- **DAQ command ACKs are now length-exact.** `Usb6009::cmd` accepted any
  ACK that started with the standard 6-byte payload; librenidaq's
  `nidaq_usb6009_cmd` requires exactly 6 bytes, so a longer (extended)
  ACK now reports `-5005` instead of being silently treated as success.
- **A failed USB-6009 interface claim reattaches the kernel driver.**
  Previously a busy device left the kernel driver detached after the open
  error; now it is reattached before the error is returned.

## [0.1.8] — 2026-11-17

Redesigned desktop and plugin UI, USB backend hardening, and the two reported
transport/scripting bugs.

### Added

- **Honest status dot in the Omarchy panel.** Each instrument result row now
  shows a coloured dot paired with an always-visible text word (`ok`/`idle`/
  `error`) beside the reading, honoring DESIGN.md §2 (never colour-only). The
  `statusWord`/`statusColor`/`statusFill` helpers drive both the word and the dot.
- **nanoDLA FX2 bootloader support** in the USB backend, with USB descriptor
  strings sanitised so non-ASCII product/serial fields cannot abort enumeration.

### Changed

- **Desktop web UI redesigned.** `src/styles.css` and `src/App.tsx` reworked to
  the codesigned shell (icon rail, topbar, focus strip, surface groups).
- **Plugin `Model.js` and discovery engine updated** to match the redesign and
  resume autoscale handling.

### Fixed

- **Raw transport surfaces truncated reads.** A truncated definite-length block
  now returns `UnexpectedEof` instead of silently yielding a short payload (#21).
- **Sub-second timeouts are preserved on reconnect.** The script engine rounds
  up positive sub-second instrument timeouts when persisting config, so a
  reconnect no longer stores zero (#22).
- **CI repairs a corrupted cached Rust toolchain** on the self-hosted runners
  before installing, avoiding stale-toolchain failures.

## [0.1.7] — 2026-11-15

### Changed

- **Omarchy bar widget/panel refactored (Codesign).** Reworked `omarchy/plugin/BarWidget.qml`
  and `omarchy/plugin/Panel.qml` into standalone QML with direct `riglol` process integration
  via `Model.js`.

### Fixed

- **Trigger replacement no longer reports a false cycle.** `Workspace::add_trigger`
  validates the candidate edge against the graph with the same-id trigger
  excluded, matching the replace-by-id semantics of presets and rules.
- **Deleting a workspace closes its instrument connections.** `workspace_delete`
  now drops the sessions belonging to that workspace (unless another workspace
  still references the instrument) instead of leaking sockets until exit.
- **Batch results no longer conflate errors with device output.**
  `instrument_batch_write` and `instrument_batch_query` return a tagged
  `BatchResult` (`{ status: "ok", value }` or `{ status: "error", kind, message }`)
  and start every instrument task before awaiting any of them. The `api.ts`
  types document the new contract.

## [0.1.6] — 2026-11-10

Waveform capture: full-memory reads with chunk stitching and NumPy output.

### Added

- **`riglol capture`** — full-memory waveform capture. It stops the scope, reads
  the `:WAV:PRE?` preamble, walks the acquisition memory in 250 000-point
  windows via `:WAV:STAR`/`:WAV:STOP`, stitches the chunk payloads and converts
  raw codes to volts. The DS1054Z `:WAV:MODE RAW` path otherwise only works
  while stopped and returns at most 250 k points per read.
- **NumPy/CSV output.** `capture` writes a float64 `.npy` array of shape
  `(n, 2)` (`time_s`, `voltage_v`) plus a JSON metadata sidecar, so an agent can
  `numpy.load()` the capture instead of streaming every sample through its
  context. `--csv` writes the two columns as text instead.
- `omariglol-core::waveform` module (`CaptureOptions`, `Waveform`,
  `WaveformPreamble`, `WaveformMode`, `WaveformFormat`, `WordByteOrder`) shared
  by every frontend.
- `docs/waveform-capture.md` documenting the RAW-mode constraints, chunking,
  formats and the CLI.

## [0.1.5] — 2026-11-04

Patch release fixing plugin installation and the three reported transport and
query bugs.

### Added

- NanoVNA USBFix driver profile. A NanoVNA-H running the USBTMC firmware from
  [acabtech/NanoVNAUSBFix](https://github.com/acabtech/NanoVNAUSBFix) is
  classified as a vector network analyzer and exposes sweep, acquisition,
  frequency, S11/S21 data and stock-shell escape-hatch operations.
- `examples/scpi/19_nanovna.sh` and `docs/nanovna.md`.
- A repository-root `manifest.json` whose entry point is
  `omarchy/plugin/BarWidget.qml`, so `omarchy plugin add` accepts both the git
  URL and a checkout path.

### Fixed

- **Screenshot IPC ignored the instrument's transport.** The desktop app always
  dialed raw TCP at the stored address. It now calls `capture_from_device`, so
  USB instruments open over USBTMC, VXI-11-only instruments stay on VXI-11, and
  the `*IDN?` is queried directly instead of relying on a cached value.
- **Parametrised SCPI queries in the console.** The frontend now inspects the
  command header, matching the CLI, so `:MEAS:VPP? CHAN1` is sent as a query
  instead of a write and its reply cannot poison the next query.
- **Workspace reconnect dropped USB selectors.** `Workspace::connect` now uses
  `Target::from_device`, preserving the USB selector and VXI-11 device name.

### Changed

- Documentation now describes installing the shell plugin from the repository
  root or directly from `omarchy/plugin/`.

## [0.1.4] — 2026-11-02

Release hardening after end-to-end testing of 0.1.3 on a Rigol DS1054Z over
USBTMC.

### Changed

- Internal version references now consistently say 0.1.4.

### Fixed

- **SCPI queries with parameters.** `riglol scpi` decided whether to read a
  response with `ends_with('?')`, so `:MEAS:VPP? CHAN1` was sent as a write. The
  unread reply then desynchronised the next query on USBTMC. Query detection now
  inspects the command header, including semicolon-separated compounds.
- `measure` reporting the Rigol `9.9E37` sentinel as a 38-digit integer in its
  error text; the original instrument reply is now preserved.
- Static-host discovery tests were not hermetic: an attached USBTMC instrument
  was merged into `found` even when the test only exercised network probes.
- `examples/scpi/18_usb.sh` now resolves the repository's `bin/riglol` like the
  other examples, and is executable.
- ShellCheck warnings in `scripts/doctor.sh` and `scripts/install-usb-udev.sh`.
- Formatting and Clippy lints that failed under current stable Rust.

### Verified

- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test --workspace`, `cargo build --release --locked`.
- USB round-trip coverage on a DS1054Z: parameter queries, interactive mode,
  multi-query sessions, `measure`, `autoscale`, screenshots, `benchmark`,
  `driver`, `usb list`, `discover --add`, and Python scripts.
- `npm run build`, the Tauri shell `cargo check`, the documentation site build
  and ShellCheck over all shell examples.

## [0.1.3] — 2026-10-30

SCPI over USB (USBTMC) plus non-disruptive LXI discovery.

### Added

- **USB / USBTMC transport.** `UsbId`, `UsbSelector`, libusb enumeration, the
  USBTMC framing transport, `Transport::Usb`, and
  `usb:0xVVVV:0xPPPP[:SERIAL|BUS.ADDR]` addressing.
- **USB in the CLI.** `riglol scpi|screenshot|benchmark|driver --usb` and
  `riglol usb list`.
- **USB in discovery.** `riglol discover` enumerates attached USBTMC
  instruments, merges them with network results, and supports `--no-usb`.
  USB entries are keyed by selector rather than the unspecified IP address.
- **Non-disruptive LXI detection.** Discovery falls back to a unicast UDP
  portmapper `GETPORT` for VXI-11 `DEVICE_CORE`, so an instrument is identified
  without creating a link or opening a raw socket. Measured in
  [`docs/spikes/M0-portmapper-detection.md`](docs/spikes/M0-portmapper-detection.md).
- **Future-scope scaffold.** A `DriverProfile` registry in
  `omariglol-core::driver` makes a new instrument family a table entry rather
  than a change to the generic path.
- **USB-aware workspace fan-out.** `measure`, `autoscale`, snapshots and `run`
  capture over USBTMC when the workspace instrument is a USB device.

### Changed

- `discover` reports the USB selector in its address column and uses the
  selector for instrument ids, eliminating `0.0.0.0` collisions.
- `measure` and `autoscale` report the selector for USB instruments.
- Unavailable measurements (the Rigol `9.9E37` sentinel) are no longer rendered
  as a 38-digit value.
- `screenshot` falls back from raw TCP to VXI-11 automatically when no explicit
  transport is given.
- VXI-11 reads rely on the `END` reason bit rather than a terminator character.
- Internal version references now consistently say 0.1.3.

### Fixed

- **`PMAP_DUMP` decoding.** XDR encodes a `pmaplist` with a presence boolean
  *before* each element; the parser read it after, misaligning every field. This
  also broke broadcast discovery.
- Workspace snapshots for USB instruments, which previously tried to connect to
  `0.0.0.0` over TCP.
- USB instrument ids and discovery cache entries collapsing onto one address.

### Verified

- Full USB and LXI round-trip coverage on a Rigol DS1054Z: identify, writes,
  measurements, waveform transfer, driver surface, benchmark, screenshots,
  workspace measure/autoscale and script snapshots.
- `cargo test -p omariglol-core` and `cargo check --workspace`.

### Known limitations

- The DS1054Z firmware disables LAN SCPI while USB is attached; the transports
  are discovered independently but cannot run SCPI simultaneously on this unit.
- Portmapper-detected LXI instruments show an empty model/serial in `discover`
  because no `*IDN?` is requested during the scan. USB entries use USB
  descriptors.
- VXI-11 is noticeably slower than USBTMC on this instrument (~0.6 s vs ~0.5 ms
  per query); screenshot transfer over VXI-11 is also slower.
