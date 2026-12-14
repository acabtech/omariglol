# USB capture: logic analyzers, DAQ stubs and hotplug

Not every USB instrument is a SCPI instrument. A logic analyzer streams sample
blocks, and a DAQ card has its own register protocol. `omariglol-core` gives
that second kind its own shape instead of forcing it through the SCPI
machinery.

## The capture model

`crates/omariglol-core/src/capture.rs` defines:

- `CaptureSource` — the trait a streaming device implements: `metadata`,
  `start`, `read_samples(max_samples)` and `stop`.
- `CaptureMetadata` — channel count, sample rate and an optional expected
  sample count.
- `CapturedSamples` — a **bounded** block of interleaved samples, one byte per
  time step with bit `n` for channel `n`. `channel(n)` deinterleaves a single
  channel on demand. Blocks are capped at `DEFAULT_MAX_SAMPLES` (1 Mi) so a
  runaway device cannot exhaust memory.

The SCPI `ScpiTransport` path is untouched: capture devices use this trait, not
that one.

## SUMP protocol core

`crates/omariglol-core/src/usb/sump.rs` implements the protocol half of the
public SUMP specification:

- command encoding (reset, arm, id, metadata, divider, read/delay, flags,
  trigger mask and values),
- sample-rate conversion against a device base clock,
- metadata token parsing (string, big-endian `u32` and `u8` tokens, unknown
  tokens skipped),
- raw and run-length-encoded sample decoding.

It is unit-tested against synthetic wire data. The USB transport and the
end-to-end capture from a Saleae clone still need the device on the bench.

## Device stubs

Two devices are recognised but cannot capture yet:

| Device | Identification | Capture |
| --- | --- | --- |
| NI USB-6001 | NI vendor id `0x3923` + product string `USB-6001` | clear not-implemented error |
| Sipeed SLogic16U3 | product string `SLogic16U3` (or Sipeed + `SLogic`) | clear not-implemented error |

`usb::ni6001` and `usb::slogic16u3` implement `CaptureSource` by returning a
not-yet-implemented error from every operation. They appear in discovery and
the UI labelled by name, with driver kind `stub`, rather than timing out or
sending guessed bytes. Their product ids are deliberately not hard-coded: they
have not been confirmed on hardware, and a wrong id would mislabel an
unrelated device.

## Hotplug

`usb::hotplug` watches the bus by re-enumerating and diffing snapshots:

```rust
let mut monitor = HotplugMonitor::from_current();
for event in monitor.poll() {
    println!("{}", event.describe()); // "arrived NI USB-6009"
}
```

Identity is the serial number when present, so a replug that changes the bus
address is still the same device; without a serial the bus/address pair is
used. The CLI exposes it directly:

```bash
riglol usb watch                      # until interrupted
riglol usb watch --interval-ms 100 --count 10 --json
```

`riglol usb list` shows every attached device with its driver kind
(`usbtmc`, `daq`, `stub` or `-`).
