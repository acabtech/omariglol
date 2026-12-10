//! DAQ backends — data-acquisition devices that are not SCPI instruments.
//!
//! The USB layer speaks USBTMC, which is a SCPI transport; a DAQ device such
//! as the NI USB-6009 is neither, so it gets its own module tier. The frame
//! grammar implemented here is a Rust port of
//! [librenidaq](https://github.com/brrrassica/librenidaq)'s verified
//! transport (`src/usb6009.c`), whose behavior is byte-identical to
//! NI-DAQmx against committed captures — see librenidaq's
//! `docs/technical/wire-protocol.md`.
//!
//! Feature-gated like `usb`: without the `daq` cargo feature the module
//! still compiles and [`Usb6009::open`] reports the capability as
//! unsupported.

#[cfg(feature = "daq")]
pub mod usb6009;

#[cfg(feature = "daq")]
pub use usb6009::{USB_6009_ID, Usb6009, enumerate};
