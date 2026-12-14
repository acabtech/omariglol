//! USB hotplug: notice devices arriving and leaving.
//!
//! The core is blocking, so hotplug is a polling monitor rather than a
//! callback thread: [`HotplugMonitor::poll`] re-enumerates the bus and diffs the
//! result against the previous snapshot. The diff itself is a pure function
//! ([`diff`]), which is what makes the behaviour testable without hardware.
//!
//! A device's identity is its serial number when it has one, because a replug
//! changes the bus address. Without a serial the bus/address pair is the best
//! available identity, so a device that moves address appears as a departure
//! plus an arrival rather than being silently confused with another device.

use crate::usb::UsbDeviceInfo;

/// A device arriving on or leaving the bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotplugEvent {
    /// A device was plugged in (or re-enumerated).
    Arrived(UsbDeviceInfo),
    /// A device was unplugged.
    Left(UsbDeviceInfo),
}

impl HotplugEvent {
    /// The device the event is about.
    pub fn device(&self) -> &UsbDeviceInfo {
        match self {
            HotplugEvent::Arrived(device) | HotplugEvent::Left(device) => device,
        }
    }

    /// `"arrived"` or `"left"`.
    pub fn kind(&self) -> &'static str {
        match self {
            HotplugEvent::Arrived(_) => "arrived",
            HotplugEvent::Left(_) => "left",
        }
    }

    /// A one-line human description.
    pub fn describe(&self) -> String {
        format!("{} {}", self.kind(), self.device().label())
    }
}

/// Stable identity of a device across polls.
pub fn identity(info: &UsbDeviceInfo) -> String {
    match &info.serial {
        Some(serial) => format!(
            "{:04x}:{:04x}:serial:{serial}",
            info.id.vendor, info.id.product
        ),
        None => format!(
            "{:04x}:{:04x}:bus{}:addr{}",
            info.id.vendor, info.id.product, info.bus, info.address
        ),
    }
}

/// Compare two enumerations.
///
/// Arrivals keep the current enumeration's order and departures the previous
/// one's, so the output is deterministic for a given pair of snapshots.
pub fn diff(previous: &[UsbDeviceInfo], current: &[UsbDeviceInfo]) -> Vec<HotplugEvent> {
    let current_keys: Vec<String> = current.iter().map(identity).collect();
    let previous_keys: Vec<String> = previous.iter().map(identity).collect();

    let mut events = Vec::new();
    for (device, key) in current.iter().zip(&current_keys) {
        if !previous_keys.contains(key) {
            events.push(HotplugEvent::Arrived(device.clone()));
        }
    }
    for (device, key) in previous.iter().zip(&previous_keys) {
        if !current_keys.contains(key) {
            events.push(HotplugEvent::Left(device.clone()));
        }
    }
    events
}

/// A polling hotplug monitor over the USB bus.
#[derive(Debug, Default)]
pub struct HotplugMonitor {
    previous: Vec<UsbDeviceInfo>,
}

impl HotplugMonitor {
    /// Start from an empty snapshot, so the first poll reports every attached
    /// device as arrived.
    pub fn new() -> Self {
        Self::default()
    }

    /// Start from the current bus state, so the first poll reports only real
    /// changes.
    pub fn from_current() -> Self {
        Self {
            previous: crate::usb::enumerate(),
        }
    }

    /// Re-enumerate and report what changed since the last poll.
    pub fn poll(&mut self) -> Vec<HotplugEvent> {
        let current = crate::usb::enumerate();
        self.poll_with(current)
    }

    /// Diff an explicit snapshot against the last one, then remember it.
    ///
    /// This is the testable half of [`poll`](Self::poll); callers with a
    /// snapshot from another source (a test, a cached discovery result) can
    /// feed it in directly.
    pub fn poll_with(&mut self, current: Vec<UsbDeviceInfo>) -> Vec<HotplugEvent> {
        let events = diff(&self.previous, &current);
        self.previous = current;
        events
    }

    /// The last snapshot.
    pub fn snapshot(&self) -> &[UsbDeviceInfo] {
        &self.previous
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb::UsbId;

    fn device(vendor: u16, product: u16, address: u8, serial: Option<&str>) -> UsbDeviceInfo {
        UsbDeviceInfo {
            id: UsbId::new(vendor, product),
            bus: 1,
            address,
            serial: serial.map(str::to_string),
            manufacturer: None,
            product: None,
            interface_number: 0,
            is_usbtmc: false,
            is_daq: false,
        }
    }

    #[test]
    fn test_identity_prefers_serial() {
        // Same device, new address: the serial keeps the identity stable.
        let before = device(0x1AB1, 0x04CE, 7, Some("DS1ZA123"));
        let after = device(0x1AB1, 0x04CE, 9, Some("DS1ZA123"));
        assert_eq!(identity(&before), identity(&after));
        // Without a serial, the address is part of the identity.
        let before = device(0x1AB1, 0x04CE, 7, None);
        let after = device(0x1AB1, 0x04CE, 9, None);
        assert_ne!(identity(&before), identity(&after));
    }

    #[test]
    fn test_diff_arrival_and_departure() {
        let scope = device(0x1AB1, 0x04CE, 7, Some("DS1ZA123"));
        let daq = device(0x3923, 0x717b, 9, Some("0x12"));
        let events = diff(std::slice::from_ref(&scope), std::slice::from_ref(&daq));
        assert_eq!(
            events,
            vec![
                HotplugEvent::Arrived(daq.clone()),
                HotplugEvent::Left(scope)
            ]
        );
        assert_eq!(events[0].kind(), "arrived");
        assert_eq!(events[1].kind(), "left");
    }

    #[test]
    fn test_diff_unchanged_is_empty() {
        let scope = device(0x1AB1, 0x04CE, 7, Some("DS1ZA123"));
        assert!(diff(std::slice::from_ref(&scope), std::slice::from_ref(&scope)).is_empty());
        assert!(diff(&[], &[]).is_empty());
    }

    #[test]
    fn test_monitor_reports_each_change_once() {
        let scope = device(0x1AB1, 0x04CE, 7, Some("DS1ZA123"));
        let daq = device(0x3923, 0x717b, 9, Some("0x12"));
        let mut monitor = HotplugMonitor::new();
        // First poll: everything attached arrives.
        assert_eq!(
            monitor.poll_with(vec![scope.clone()]),
            vec![HotplugEvent::Arrived(scope.clone())]
        );
        // Second poll: nothing changed.
        assert!(monitor.poll_with(vec![scope.clone()]).is_empty());
        // Third poll: the DAQ appears.
        assert_eq!(
            monitor.poll_with(vec![scope.clone(), daq.clone()]),
            vec![HotplugEvent::Arrived(daq.clone())]
        );
        // Fourth poll: the scope leaves.
        assert_eq!(
            monitor.poll_with(vec![daq.clone()]),
            vec![HotplugEvent::Left(scope)]
        );
        assert_eq!(monitor.snapshot().len(), 1);
    }

    #[test]
    fn test_event_description() {
        let scope = device(0x1AB1, 0x04CE, 7, Some("DS1ZA123"));
        let event = HotplugEvent::Arrived(scope);
        assert!(event.describe().starts_with("arrived "));
        assert_eq!(event.device().id.product, 0x04CE);
    }
}
