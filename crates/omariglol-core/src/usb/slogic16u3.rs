//! Sipeed SLogic16U3 stub: identify the device, refuse capture honestly.
//!
//! The SLogic16U3 is a 16-channel logic analyzer whose acquisition runs over a
//! proprietary USB3 protocol. That protocol is not implemented here, so the
//! device is recognised (discovery and the UI can show it) and every capture
//! operation returns a clear not-yet-implemented error.
//!
//! Identification uses the USB product/manufacturer strings. The USB ids are
//! deliberately not hard-coded: they have not been confirmed on hardware, and
//! a wrong id would mislabel an unrelated device.

use crate::capture::{CaptureMetadata, CaptureSource, CapturedSamples, not_implemented};
use crate::error::Result;
use crate::usb::UsbDeviceInfo;

/// The device's display name.
pub const NAME: &str = "Sipeed SLogic16U3";

/// True when `info` looks like an SLogic16U3 from its descriptor strings.
///
/// Matches a product string containing `SLogic16U3` (case-insensitive), or a
/// Sipeed manufacturer string together with an `SLogic` product.
pub fn identify(info: &UsbDeviceInfo) -> bool {
    let product = info.product.as_deref().unwrap_or_default();
    let product_lower = product.to_ascii_lowercase();
    if product_lower.contains("slogic16u3") {
        return true;
    }
    let manufacturer = info.manufacturer.as_deref().unwrap_or_default();
    manufacturer.to_ascii_lowercase().contains("sipeed") && product_lower.contains("slogic")
}

/// A recognised SLogic16U3 that cannot capture yet.
#[derive(Debug, Clone)]
pub struct SLogic16U3 {
    /// Serial or bus/address label of the device this stub stands for.
    label: String,
}

impl SLogic16U3 {
    /// Recognise a device, if it is an SLogic16U3.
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

impl CaptureSource for SLogic16U3 {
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

    fn info(manufacturer: Option<&str>, product: Option<&str>) -> UsbDeviceInfo {
        UsbDeviceInfo {
            id: UsbId::new(0x1234, 0x5678),
            bus: 1,
            address: 5,
            serial: None,
            manufacturer: manufacturer.map(str::to_string),
            product: product.map(str::to_string),
            interface_number: 0,
            is_usbtmc: false,
            is_daq: false,
        }
    }

    #[test]
    fn test_identify_from_strings() {
        assert!(identify(&info(Some("Sipeed"), Some("SLogic16U3"))));
        assert!(identify(&info(None, Some("slogic16u3 analyzer"))));
        assert!(identify(&info(Some("Sipeed"), Some("SLogic Analyzer"))));
        // The exact model in the product string is enough on its own.
        assert!(identify(&info(Some("Acme"), Some("SLogic16U3"))));
        // A Sipeed device that is not a logic analyzer is not claimed.
        assert!(!identify(&info(Some("Sipeed"), Some("USB Serial"))));
        assert!(!identify(&info(None, None)));
    }

    #[test]
    fn test_stub_refuses_capture_clearly() {
        let mut stub =
            SLogic16U3::from_device(&info(Some("Sipeed"), Some("SLogic16U3"))).expect("recognised");
        // No serial: labelled by bus/address.
        assert_eq!(stub.label(), "bus 1 address 5");
        assert_eq!(stub.name(), NAME);
        let err = stub.start().unwrap_err().to_string();
        assert!(err.contains(NAME));
        assert!(err.contains("not implemented"));
        assert!(stub.metadata().is_err());
        assert!(stub.read_samples(16).is_err());
        assert!(stub.stop().is_err());
    }
}
