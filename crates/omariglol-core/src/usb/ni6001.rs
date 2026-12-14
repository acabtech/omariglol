//! NI USB-6001 stub: identify the device, refuse capture honestly.
//!
//! The USB-6001 is a multifunction DAQ like the USB-6009, but its acquisition
//! protocol is not implemented here. It is recognised so discovery and the UI
//! can show it, and every capture operation returns a clear
//! not-yet-implemented error instead of timing out or sending guessed bytes.
//!
//! Identification uses the National Instruments vendor id plus the USB product
//! string. The product id is deliberately not hard-coded: it has not been
//! confirmed on hardware, and a wrong id would mislabel some other NI device.

use crate::capture::{CaptureMetadata, CaptureSource, CapturedSamples, not_implemented};
use crate::error::Result;
use crate::usb::UsbDeviceInfo;

/// National Instruments' USB vendor id (also used by the USB-6009).
pub const VENDOR: u16 = 0x3923;

/// The device's display name.
pub const NAME: &str = "NI USB-6001";

/// True when `info` looks like a USB-6001 from its descriptors.
///
/// Matches the NI vendor id and a product string starting with `USB-6001`
/// (NI devices report e.g. `USB-6001`). A device without a readable product
/// string is not claimed, because the vendor id alone covers many NI devices.
pub fn identify(info: &UsbDeviceInfo) -> bool {
    info.id.vendor == VENDOR
        && info
            .product
            .as_deref()
            .is_some_and(|product| product.starts_with("USB-6001"))
}

/// A recognised USB-6001 that cannot capture yet.
#[derive(Debug, Clone)]
pub struct Ni6001 {
    /// Serial or bus/address label of the device this stub stands for.
    label: String,
}

impl Ni6001 {
    /// Recognise a device, if it is a USB-6001.
    pub fn from_device(info: &UsbDeviceInfo) -> Option<Self> {
        identify(info).then(|| Self {
            label: info
                .serial
                .clone()
                .unwrap_or_else(|| format!("bus {} address {}", info.bus, info.address)),
        })
    }

    /// The serial (or bus/address) of the recognised device.
    pub fn label(&self) -> &str {
        &self.label
    }
}

impl CaptureSource for Ni6001 {
    fn name(&self) -> &str {
        NAME
    }

    fn metadata(&self) -> Result<CaptureMetadata> {
        Err(not_implemented(NAME))
    }

    fn start(&mut self) -> Result<()> {
        Err(not_implemented(NAME))
    }

    fn read_samples(&mut self, _max_samples: usize) -> Result<CapturedSamples> {
        Err(not_implemented(NAME))
    }

    fn stop(&mut self) -> Result<()> {
        Err(not_implemented(NAME))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb::UsbId;

    fn info(vendor: u16, product_id: u16, product: Option<&str>) -> UsbDeviceInfo {
        UsbDeviceInfo {
            id: UsbId::new(vendor, product_id),
            bus: 1,
            address: 5,
            serial: Some("0x1234".to_string()),
            manufacturer: Some("National Instruments".to_string()),
            product: product.map(str::to_string),
            interface_number: 0,
            is_usbtmc: false,
            is_daq: false,
        }
    }

    #[test]
    fn test_identify_requires_ni_vendor_and_name() {
        assert!(identify(&info(VENDOR, 0x1234, Some("USB-6001"))));
        // Another vendor with the same product string is not an NI device.
        assert!(!identify(&info(0x1234, 0x1234, Some("USB-6001"))));
        // An NI device with a different product is not a 6001.
        assert!(!identify(&info(VENDOR, 0x717b, Some("USB-6009"))));
        // No product string: the vendor id alone is not enough.
        assert!(!identify(&info(VENDOR, 0x1234, None)));
    }

    #[test]
    fn test_stub_refuses_capture_clearly() {
        let device = info(VENDOR, 0x1234, Some("USB-6001"));
        let mut stub = Ni6001::from_device(&device).expect("recognised");
        assert_eq!(stub.label(), "0x1234");
        assert_eq!(stub.name(), NAME);
        let err = stub.start().unwrap_err().to_string();
        assert!(err.contains(NAME));
        assert!(err.contains("not implemented"));
        assert!(stub.metadata().is_err());
        assert!(stub.read_samples(16).is_err());
        assert!(stub.stop().is_err());
    }
}
