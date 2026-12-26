# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
semantic versioning.

## [Unreleased]

### Added

- **Desktop daemon panel.** The app can start and stop its own daemon
  (`DaemonSupervisor` in Tauri state), list the sessions it shares, close one,
  and send SCPI through `DaemonClient` with a transport and timeout. The panel
  shows the socket while running and defaults to
  `$XDG_RUNTIME_DIR/riglol.sock`.
- **Live waveform streaming in Omawave.** `DigitalRenderBuilder` maps samples
  onto a fixed column grid from the expected capture length and hands out
  completed columns in order as `RenderBlock`s; `CaptureSession::pump_block`
  returns the raw block alongside the bounded append. The Tauri capture
  command emits `capture:block` per completed block while a full capture runs,
  and the Omawave canvas appends them so the waveform draws as it arrives
  (windowed re-renders do not stream, and late blocks cannot overwrite the
  final render).
- **Omawave, the digital capture view.** A streaming `CaptureSession` (with a
  file-backed `FileCaptureSource`) feeds the bounded digital model, a
  downsampled render model turns it into per-column high/low bands, and the
  desktop Omawave panel streams a raw sample file with `capture:progress`
  events, draws each channel on a canvas with a time ruler and channel labels,
  and places a cursor on click. The Tauri command is `capture_render_file`.
- **Omawave analog traces.** `Waveform::render_window` gives an analog capture
  the same windowed treatment as a digital one: per-column min/max ranges plus
  the overall value range, with `Waveform::from_csv` reopening the
  `time_s,voltage_v` CSV that `riglol capture --csv` writes. The Omawave panel
  switches between digital sample files and analog CSVs, and the canvas draws
  analog traces as a min/max envelope with a trend line on a voltage scale
  (`waveform_render_file` Tauri command).
- **Omawave zoom, pan and trigger marker.** `DigitalWaveform::render_window`
  renders any sample window into a fixed column count, carrying an optional
  trigger index; the Omawave view re-renders that window on wheel zoom,
  drag-pan, pan/zoom buttons and Fit, and draws the trigger as a dashed marker.
  A cursor can be marked as the trigger and cleared again.
- **Instrument profile database.** `ProfileDatabase` loads data-driven
  profiles from `~/.config/omariglol/profiles/*.json`: a name, `*IDN?`
  prefixes, instrument type, notes and a named command surface. `riglol
  profile list|show|add|remove` manages them, and `riglol driver` plus the
  desktop instrument views consult the database when no compiled profile
  matches (longest prefix wins, user profiles can override broader ones).
  Profiles are validated, persisted one file per profile, and corrupt or
  duplicate files are skipped on load.
- **LXI event subscription and the VXI-11 abort channel.**
  `Vxi11Transport::wait_event(timeout)` waits for a service request, reads the
  status byte and, when the event summary bit is set, the standard event
  register (`*ESR?`, cleared by the read), decoded into `LxiEvent` with
  `LxiEventReason` values (operation complete, query/device/execution/command
  error, user request, power on). `Vxi11Transport::abort()` calls
  `device_abort` on the advertised abort (async) channel port. Tested with the
  fake VXI-11 RPC server extended to answer `device_readstb`, `*ESR?` and a
  second abort-channel service.
- **LXI `*SRQ` subscription** over the VXI-11 interrupt channel:
  `Vxi11Transport::subscribe_srq(handle)` advertises a local interrupt
  listener with `create_intr_chan` and enables it with `device_enable_srq`;
  `wait_srq(timeout)` receives the instrument's one-way `device_intr_srq`
  call and verifies the echoed handle; `unsubscribe_srq()` disables and tears
  the channel down (also on drop). Tested against a fake VXI-11 RPC server
  that connects back to the advertised port, plus the XDR encoders and the
  interrupt-call parser.
- **HiSLIP transport** (IVI-6.1, synchronized mode): `Transport::HiSlip` and
  `--hislip` on the SCPI-facing CLI commands, a handshake over the synchronous
  and asynchronous channels, `Data`/`DataEnd` message reassembly with the
  `MessageID` counter, and clear refusals for overlapped, mandatory-encryption
  and TLS-required servers. Tested against an in-process fake HiSLIP server
  (handshake, multi-chunk and binary responses, writes, refusals, malformed
  headers).
- **Screenshot diffing** for regression runs: `riglol screenshot-diff before
  after [--threshold N] [--output diff.png] [--json] [--fail-on-diff]` decodes
  PNG/BMP/JPEG, compares pixel by pixel and reports the changed count,
  fraction, largest channel delta and the bounding box of the change. The
  rendered diff marks changed pixels in red. Size mismatches are an error, not
  a silent overlap comparison.
- **Bounded digital traces** in the waveform model: `DigitalTrace` packs one
  channel's levels 64 to a `u64` word and refuses samples past its limit, and
  `DigitalWaveform` fans interleaved sample bytes out to per-channel traces
  with a shared timebase. `CapturedSamples::to_digital` bridges a raw capture
  into it. Memory is explicit: at most `max_samples / 8` bytes per channel.
- **Headless daemon.** `riglol daemon serve|scpi|list|close|stop` shares
  instrument sessions across clients over a Unix socket
  (`$XDG_RUNTIME_DIR/riglol.sock` by default). The core `Daemon`/`DaemonClient`
  speak newline-delimited JSON, reuse an address's session instead of reopening
  it, serialize traffic per session, replace stale sockets and refuse live
  ones. The broker is unit-tested against a fake instrument backend.
- **Python `connect()` through the daemon.** `omariglol.connect(address,
  daemon=socket)` (or `OMARIGLOL_DAEMON`) proxies every instrument method to the
  daemon, so several scripts share one session; `daemon=""` opts out for one
  connection.
- **Script library.** `riglol snippet list|add|show|edit|remove|run` saves
  named Python snippets under `~/.config/omariglol/snippets` and runs them
  through the embedded engine. The core `SnippetLibrary` is the same store the
  desktop and daemon can use, with unique names, corrupt-file-tolerant loading
  and one JSON file per snippet.
- **Snippet library in the desktop Script panel.** A strip above the editor
  lists saved snippets, loads one into the editor, saves the current source
  under a name (add or update) and deletes the selected one, backed by the
  `snippet_list`/`snippet_save`/`snippet_remove` Tauri commands.
- **USB capture scaffolding for non-SCPI instruments.** A `CaptureSource`
  trait with bounded sample blocks (`capture`), the SUMP protocol core
  (command encoding, metadata parsing, sample and run-length decoding) and
  stubs for the NI USB-6001 and Sipeed SLogic16U3 that identify the device
  from its descriptors and return a clear not-yet-implemented error instead of
  guessing at a protocol that is not implemented.
- **USB hotplug detection.** A polling `HotplugMonitor` diffs enumerations
  (identity by serial, falling back to bus/address), exposed as
  `riglol usb watch [--interval-ms MS] [--count N] [--json]`.
- **Workspace rename** in the desktop Workspace panel (`workspace_rename`),
  matching what the CLI already offered.
- The Omarchy inline editor now accepts a free-form label, timeout and port in
  addition to the preset chips.

### Fixed

- The Omarchy panel's instrument removal now passes `--yes`, so the CLI's
  confirmation guard no longer rejects the panel's own two-tap confirmation.
- Desktop undo refuses to restore a stale snapshot: an edit or connection made
  after the undoable action is never silently reverted.
- The desktop Workspace editor validates the port (`1..=65535`) and timeout
  before saving, and stays open when the save fails. Editing the transport,
  port or timeout closes any live connection so the next connect uses the new
  target, and a transport the device does not support is rejected.
- `riglol workspace edit` with no options now reports that there is nothing to
  change instead of rewriting the workspace unchanged.
- `Workspace.create()` in Python writes the workspace to disk immediately, and
  instrument handles read the live label instead of a cached one.
- Re-keying an instrument now merges preset commands that already targeted the
  new id instead of overwriting them.
- The Omarchy documentation no longer claims Detect adds what it finds.
- `riglol workspace` no longer silently picks the first of two workspaces that
  share a name; the ambiguous case reports the matching ids. Renaming to an
  empty or already-used name is rejected, in the CLI and the desktop alike, and
  a failed create or rename keeps the typed name instead of clearing it.
- The Omarchy panel shows a script's stderr line on failure instead of only its
  exit code, and a successful per-instrument measure clears an earlier error.
- The Python example and module docs call `run.wait("*OPC?", scope)` in the
  order the API actually accepts.
- The roadmap no longer has two `0.1.7` sections; waveform capture is listed
  under `0.1.6`, where it shipped.
- Batch and single-instrument SCPI commands no longer hold the global session
  map lock across network I/O: each connection has its own mutex, so a slow or
  timed-out instrument cannot stall commands against the others. The daemon's
  `open` handler likewise connects outside the map lock.
- Creating a workspace now trims the name and rejects empty or duplicate names,
  the same rules as renaming. `add_instrument_configured` also rejects a
  transport that cannot reach the device and clamps a zero timeout to one
  second.
- ASCII waveform captures use a realistic per-point byte budget instead of one
  byte per sample, so valid text captures no longer fail the chunk-size guard.
- Intel HEX firmware parsing reads records from the correct offset, so every
  count, address, type and data field is no longer nibble-shifted.
- A definite-length block's trailing terminator is consumed even when it
  arrives in a later TCP segment, so the next query no longer sees an empty
  line.

## [0.2.1] — 2026-12-13

### Added

- **Post-add instrument configuration** on every surface: an inline editor in
  the desktop Workspace panel, `riglol workspace edit`, the inline editor in
  the Omarchy panel, and `Workspace.configure()` plus `label`/`transport`/
  `port`/`timeout` setters in Python. Changing the transport re-keys the
  instrument and moves preset, rule and trigger references with it.
- **One-step undo** in the desktop app for instrument removal, workspace
  deletion and clearing the discovery cache.
- **Python `Workspace` autosave**, a `with Workspace.open(...)` context manager,
  and `connect=False` on `add_instrument` to register without connecting.
- **Per-row Add in the Omarchy panel**: Detect is now read-only and nothing
  enters the workspace without a tap.
- **Per-instrument Measure** in the Omarchy panel, backed by
  `riglol measure --instrument <id, label or address>`; the session lasts for
  that command, so the panel never claims a persistent connection.
- **`riglol workspace edit`**, and confirmation for `workspace remove`/`delete`
  (a y/N prompt on a terminal, `--yes` in scripts).

### Fixed

- Python `add_instrument` now honours the transport it was asked for instead of
  the one inferred from the device's advertised ports.
- Python `remove_instrument` refuses to drop a connected instrument unless it
  is disconnected first or `force=True` is passed.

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
