//! The discovery engine: multi-strategy discovery with a TTL cache
//! (discovery subsystem).
//!
//! The engine composes the low-level strategies in [`crate::discovery`] and
//! [`crate::netconfig`] into a single, cache-backed operation:
//!
//! 1. Detect the network configuration (subnet, gateway, VLAN, link-local).
//! 2. Run the broadcast and mDNS strategies, which find instruments that
//!    advertise themselves.
//! 3. Scan the local subnet (and any extra hosts) with direct SCPI `*IDN?`
//!    probes over TCP, in parallel.
//! 4. Fold everything into a [`DiscoveryCache`] with a configurable TTL.
//!
//! ## Incremental re-discovery
//!
//! When `incremental` is set, hosts whose cache entry is still fresh are
//! skipped, so a repeated scan only probes what is new or expired. This is what
//! keeps a periodic re-discovery from flooding the subnet with broadcast and
//! connect traffic.
//!
//! ## Concurrency
//!
//! The cache is behind an `Arc<Mutex<…>>`, so several workspaces can share one
//! engine and its cache. The engine itself is stateless apart from the cache,
//! and every strategy is bounded by a timeout, so a run always terminates.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::device::{Device, DiscoveryMethod};
use crate::discovery::{
    self, DEFAULT_SCAN_CONCURRENCY, PROBE_TIMEOUT, ProbeResult, SCPI_PROBE_PORTS,
};
use crate::driver::InstrumentDriver;
use crate::netconfig::{self, NetworkConfig};
use crate::workspace::now_millis;

/// The default cache TTL, in seconds.
pub const DEFAULT_TTL_SECS: u64 = 300;

/// The default cap on hosts scanned in one run, so a `/8` cannot run forever.
pub const DEFAULT_MAX_HOSTS: usize = 1024;

/// Cached metadata about a discovered instrument.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedInstrument {
    /// The discovered device.
    pub device: Device,
    /// The `*IDN?` string, when the instrument answered a probe.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub idn: String,
    /// The vendor, parsed from the IDN.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vendor: String,
    /// The model, parsed from the IDN.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// The serial number, parsed from the IDN.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub serial: String,
    /// The named operations the instrument's driver exposes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// The VLAN the instrument was found on, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vlan: Option<u16>,
    /// When the entry was recorded, in milliseconds since the epoch.
    pub discovered_ms: u64,
    /// The entry's time-to-live, in seconds.
    pub ttl_secs: u64,
}

impl CachedInstrument {
    /// Build a cache entry from a TCP probe result.
    pub fn from_probe(result: &ProbeResult, vlan: Option<u16>, ttl_secs: u64) -> Self {
        let driver = InstrumentDriver::from_idn(&result.idn);
        CachedInstrument {
            device: result.device.clone(),
            idn: result.idn.clone(),
            vendor: driver.vendor,
            model: driver.model,
            serial: idn_serial(&result.idn),
            capabilities: driver
                .commands
                .iter()
                .map(|command| command.name.clone())
                .collect(),
            vlan,
            discovered_ms: now_millis(),
            ttl_secs,
        }
    }

    /// Build a cache entry from a device found by broadcast or mDNS.
    ///
    /// These strategies do not return an IDN, so the metadata is left empty
    /// until a later probe fills it in.
    pub fn from_device(device: Device, vlan: Option<u16>, ttl_secs: u64) -> Self {
        CachedInstrument {
            device,
            idn: String::new(),
            vendor: String::new(),
            model: String::new(),
            serial: String::new(),
            capabilities: Vec::new(),
            vlan,
            discovered_ms: now_millis(),
            ttl_secs,
        }
    }

    /// Build a cache entry from an enumerated USB instrument.
    ///
    /// USBTMC devices are described by their USB descriptors rather than by an
    /// `*IDN?` response: opening the interface just to identify the instrument
    /// would claim it and, on some scopes, disable the LAN SCPI channel. The
    /// product and serial strings are the closest descriptor-derived match for
    /// the model and serial fields used by network entries.
    pub fn from_usb(info: &crate::usb::UsbDeviceInfo, ttl_secs: u64) -> Self {
        let mut device = Device::usb(info.selector());
        device.method = DiscoveryMethod::Usb;
        CachedInstrument {
            device,
            idn: String::new(),
            vendor: info.manufacturer.clone().unwrap_or_default(),
            model: info.product.clone().unwrap_or_default(),
            serial: info.serial.clone().unwrap_or_default(),
            capabilities: Vec::new(),
            vlan: None,
            discovered_ms: now_millis(),
            ttl_secs,
        }
    }

    /// True when the entry is still within its TTL.
    pub fn is_fresh(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.discovered_ms) < self.ttl_secs.saturating_mul(1000)
    }

    /// True when the model contains `needle` (case-insensitive).
    pub fn matches_model(&self, needle: &str) -> bool {
        self.model
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase())
    }

    /// True when the entry exposes a named capability.
    pub fn has_capability(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }

    /// The instrument's address.
    pub fn address(&self) -> IpAddr {
        self.device.address
    }

    /// The address as a user can type it back in: an IP for network
    /// instruments, or the `usb:...` selector for a USB instrument.
    pub fn display_address(&self) -> String {
        self.device.display_address()
    }

    /// The cache key: the USB selector when present, otherwise the address.
    pub fn key(&self) -> String {
        match &self.device.usb {
            Some(selector) => selector.to_string(),
            None => self.device.address.to_string(),
        }
    }
}

/// Extract the serial number (the third comma-separated field) from an IDN.
fn idn_serial(idn: &str) -> String {
    idn.split(',')
        .nth(2)
        .map(|serial| serial.trim().to_string())
        .unwrap_or_default()
}

/// A TTL cache of discovered instruments, keyed by address or USB selector.
#[derive(Debug, Clone)]
pub struct DiscoveryCache {
    entries: HashMap<String, CachedInstrument>,
    default_ttl_secs: u64,
}

impl DiscoveryCache {
    /// A cache with the given default TTL.
    pub fn new(default_ttl_secs: u64) -> Self {
        DiscoveryCache {
            entries: HashMap::new(),
            default_ttl_secs,
        }
    }

    /// The default TTL, in seconds.
    pub fn default_ttl_secs(&self) -> u64 {
        self.default_ttl_secs
    }

    /// Insert or replace an entry.
    pub fn insert(&mut self, entry: CachedInstrument) {
        self.entries.insert(entry.key(), entry);
    }

    /// Insert an entry, preserving richer metadata already cached under the
    /// same key.
    ///
    /// Broadcast/mDNS and USB entries carry little or no identity metadata:
    /// [`CachedInstrument::from_device`] leaves `idn`/`vendor`/`model`/`serial`/
    /// `capabilities` empty. When a direct probe has already populated the same
    /// key, those fields must survive the fold-in; only the freshness fields
    /// (`discovered_ms`/`ttl_secs`) and any newly learned device details are
    /// refreshed. Returns the entry as stored, so callers can emit the merged
    /// result rather than the metadata-poor input.
    pub fn insert_merging(&mut self, mut entry: CachedInstrument) -> CachedInstrument {
        if let Some(existing) = self.entries.get(&entry.key()) {
            if entry.idn.is_empty() {
                entry.idn = existing.idn.clone();
            }
            if entry.vendor.is_empty() {
                entry.vendor = existing.vendor.clone();
            }
            if entry.model.is_empty() {
                entry.model = existing.model.clone();
            }
            if entry.serial.is_empty() {
                entry.serial = existing.serial.clone();
            }
            if entry.capabilities.is_empty() {
                entry.capabilities = existing.capabilities.clone();
            }
            if entry.vlan.is_none() {
                entry.vlan = existing.vlan;
            }
            // Preserve connection details the probe learned (ports, hostname,
            // mDNS name) when the advertised entry does not carry them.
            if entry.device.hostname.is_none() {
                entry.device.hostname = existing.device.hostname.clone();
            }
            if entry.device.vxi11_port.is_none() {
                entry.device.vxi11_port = existing.device.vxi11_port;
            }
            if entry.device.raw_port.is_none() {
                entry.device.raw_port = existing.device.raw_port;
            }
            if entry.device.mdns_name.is_none() {
                entry.device.mdns_name = existing.device.mdns_name.clone();
            }
        }
        self.entries.insert(entry.key(), entry.clone());
        entry
    }

    /// The fresh entry for an address, if any.
    pub fn get(&self, address: IpAddr) -> Option<&CachedInstrument> {
        self.entries
            .get(&address.to_string())
            .filter(|entry| entry.is_fresh(now_millis()))
    }

    /// The fresh entry for an arbitrary cache key, such as a USB selector.
    pub fn get_by_key(&self, key: &str) -> Option<&CachedInstrument> {
        self.entries
            .get(key)
            .filter(|entry| entry.is_fresh(now_millis()))
    }

    /// The entry for an address regardless of freshness.
    pub fn get_any(&self, address: IpAddr) -> Option<&CachedInstrument> {
        self.entries.get(&address.to_string())
    }

    /// Every fresh entry.
    pub fn fresh(&self) -> Vec<&CachedInstrument> {
        let now = now_millis();
        self.entries
            .values()
            .filter(|entry| entry.is_fresh(now))
            .collect()
    }

    /// Every entry, fresh or not.
    pub fn all(&self) -> Vec<&CachedInstrument> {
        self.entries.values().collect()
    }

    /// The addresses whose entries are still fresh.
    pub fn fresh_addresses(&self) -> Vec<IpAddr> {
        let now = now_millis();
        self.entries
            .values()
            .filter(|entry| entry.is_fresh(now))
            .map(|entry| entry.device.address)
            .collect()
    }

    /// Remove expired entries, returning how many were dropped.
    pub fn evict_expired(&mut self) -> usize {
        let now = now_millis();
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.is_fresh(now));
        before - self.entries.len()
    }

    /// Entries whose model contains `needle`.
    pub fn find_by_model(&self, needle: &str) -> Vec<&CachedInstrument> {
        self.entries
            .values()
            .filter(|entry| entry.matches_model(needle))
            .collect()
    }

    /// Entries that expose a named capability.
    pub fn find_by_capability(&self, capability: &str) -> Vec<&CachedInstrument> {
        self.entries
            .values()
            .filter(|entry| entry.has_capability(capability))
            .collect()
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Remove one entry by cache key (`CachedInstrument::key`).
    ///
    /// Returns whether an entry was present. This is the per-instrument
    /// counterpart to [`Self::clear`], so a mis-detected device can be
    /// forgotten without discarding every other result.
    pub fn remove(&mut self, key: &str) -> bool {
        self.entries.remove(key).is_some()
    }

    /// Remove every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

impl Default for DiscoveryCache {
    fn default() -> Self {
        DiscoveryCache::new(DEFAULT_TTL_SECS)
    }
}

/// Which strategies a discovery run uses.
#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    /// Run the VXI-11 broadcast strategy.
    pub use_broadcast: bool,
    /// Run the mDNS/DNS-SD strategy.
    pub use_mdns: bool,
    /// Scan the local subnet with direct TCP probes.
    pub scan_subnet: bool,
    /// Additional hosts to probe (static addresses, other subnets).
    pub extra_hosts: Vec<IpAddr>,
    /// The ports to probe.
    pub ports: Vec<u16>,
    /// The per-host probe timeout.
    pub probe_timeout: Duration,
    /// The broadcast/mDNS listen window.
    pub listen_timeout: Duration,
    /// The number of scan worker threads.
    pub concurrency: usize,
    /// The TTL applied to new cache entries.
    pub ttl_secs: u64,
    /// Skip hosts whose cache entry is still fresh.
    pub incremental: bool,
    /// The maximum number of hosts to scan.
    pub max_hosts: usize,
    /// Enumerate USB (USBTMC) instruments attached to this machine.
    pub use_usb: bool,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        DiscoveryOptions {
            use_broadcast: true,
            use_mdns: true,
            scan_subnet: true,
            extra_hosts: Vec::new(),
            ports: SCPI_PROBE_PORTS.to_vec(),
            probe_timeout: PROBE_TIMEOUT,
            listen_timeout: Duration::from_secs(3),
            concurrency: DEFAULT_SCAN_CONCURRENCY,
            ttl_secs: DEFAULT_TTL_SECS,
            incremental: true,
            max_hosts: DEFAULT_MAX_HOSTS,
            use_usb: true,
        }
    }
}

/// A structured event emitted during a discovery run.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum DiscoveryEvent {
    /// The run started, listing the strategies in use.
    Started { strategies: Vec<String> },
    /// The network configuration was detected.
    NetworkDetected { config: NetworkConfig },
    /// An instrument was found (or refreshed).
    InstrumentFound { instrument: CachedInstrument },
    /// Scan progress.
    Progress { probed: usize, total: usize },
    /// The run finished.
    Finished { found: usize, elapsed_ms: f64 },
}

/// The outcome of a discovery run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryReport {
    /// The detected network configuration.
    pub config: NetworkConfig,
    /// The instruments found or refreshed, fresh first.
    pub found: Vec<CachedInstrument>,
    /// How many hosts were probed.
    pub probed_hosts: usize,
    /// How many hosts were skipped before probing, either because their
    /// address family is not supported by the direct scanner or because
    /// their cache entry is fresh.
    pub skipped_hosts: usize,
    /// How long the run took, in milliseconds.
    pub elapsed_ms: f64,
    /// The strategies that ran.
    pub strategies: Vec<String>,
}

/// The discovery engine, owning a shared cache.
#[derive(Clone)]
pub struct DiscoveryEngine {
    cache: Arc<Mutex<DiscoveryCache>>,
}

impl DiscoveryEngine {
    /// An engine with a fresh cache and the given default TTL.
    pub fn new(ttl_secs: u64) -> Self {
        DiscoveryEngine {
            cache: Arc::new(Mutex::new(DiscoveryCache::new(ttl_secs))),
        }
    }

    /// An engine sharing an existing cache, so several workspaces see the same
    /// results.
    pub fn with_cache(cache: Arc<Mutex<DiscoveryCache>>) -> Self {
        DiscoveryEngine { cache }
    }

    /// The shared cache.
    pub fn cache(&self) -> Arc<Mutex<DiscoveryCache>> {
        Arc::clone(&self.cache)
    }

    /// Run discovery, emitting structured events as it goes.
    ///
    /// The callback is invoked from the calling thread and from scan worker
    /// threads, so it must be `Send + Sync`.
    pub fn run(
        &self,
        options: &DiscoveryOptions,
        on_event: impl Fn(DiscoveryEvent) + Send + Sync + 'static,
    ) -> DiscoveryReport {
        let start = Instant::now();
        let on_event = Arc::new(on_event);

        let mut strategies = Vec::new();
        if options.use_broadcast {
            strategies.push("vxi11-broadcast".to_string());
        }
        if options.use_mdns {
            strategies.push("mdns".to_string());
        }
        if options.scan_subnet {
            strategies.push("subnet-scan".to_string());
        }
        if !options.extra_hosts.is_empty() {
            strategies.push("static-hosts".to_string());
        }
        if options.use_usb && crate::usb::is_enabled() {
            strategies.push("usb".to_string());
        }
        on_event(DiscoveryEvent::Started {
            strategies: strategies.clone(),
        });

        // 1. Detect the network configuration.
        let config = netconfig::detect();
        on_event(DiscoveryEvent::NetworkDetected {
            config: config.clone(),
        });
        let vlan = config.primary.as_ref().and_then(|interface| interface.vlan);

        // 2. Broadcast and mDNS, which find self-advertising instruments.
        //
        // Each listens for a fixed window, so they run on their own background
        // threads while the subnet scan proceeds on this one. All three overlap,
        // which keeps a full scan within the performance budget instead of
        // paying each listen window and the scan back to back.
        let listen_timeout = options.listen_timeout;
        let broadcast_handle = options.use_broadcast.then(|| {
            std::thread::spawn(move || {
                discovery::discover_vxi11(listen_timeout).unwrap_or_default()
            })
        });
        let mdns_handle = options.use_mdns.then(|| {
            std::thread::spawn(move || discovery::discover_mdns(listen_timeout).unwrap_or_default())
        });
        // USB enumeration is independent of the network and cannot be
        // broadcast, so it runs on its own thread alongside the scan.
        let usb_handle = (options.use_usb && crate::usb::is_enabled())
            .then(|| std::thread::spawn(crate::usb::enumerate));

        // 3. Build the host list for direct probing.
        let mut hosts: Vec<IpAddr> = Vec::new();
        if options.scan_subnet {
            for host in config.candidate_hosts(options.max_hosts) {
                hosts.push(IpAddr::V4(host));
            }
        }
        hosts.extend(options.extra_hosts.iter().copied());

        // 4. Drop hosts the IPv4-only direct scanner cannot probe, then skip
        // hosts whose cache entry is still fresh.
        let mut skipped = 0usize;
        let before_family = hosts.len();
        hosts.retain(|host| matches!(host, IpAddr::V4(_)));
        skipped += before_family - hosts.len();
        if options.incremental {
            let fresh = self.cache.lock().unwrap().fresh_addresses();
            let before = hosts.len();
            hosts.retain(|host| !fresh.contains(host));
            skipped += before - hosts.len();
        }

        let ipv4_hosts: Vec<std::net::Ipv4Addr> = hosts
            .iter()
            .filter_map(|host| match host {
                IpAddr::V4(ip) => Some(*ip),
                IpAddr::V6(_) => None,
            })
            .collect();
        let total = ipv4_hosts.len();
        let probed = Arc::new(Mutex::new(0usize));
        let cache = self.cache.clone();
        let on_found = {
            let on_event = Arc::clone(&on_event);
            let ttl = options.ttl_secs;
            move |result: &ProbeResult| {
                let entry = CachedInstrument::from_probe(result, vlan, ttl);
                cache.lock().unwrap().insert(entry.clone());
                on_event(DiscoveryEvent::InstrumentFound { instrument: entry });
            }
        };
        let on_probe = {
            let on_event = Arc::clone(&on_event);
            let probed = Arc::clone(&probed);
            move |_host: &std::net::Ipv4Addr| {
                let mut count = probed.lock().unwrap();
                *count += 1;
                on_event(DiscoveryEvent::Progress {
                    probed: *count,
                    total,
                });
            }
        };

        discovery::scan_hosts(
            &ipv4_hosts,
            &options.ports,
            options.probe_timeout,
            options.concurrency,
            on_found,
            on_probe,
        );

        // 4b. Fold in the broadcast/mDNS/USB results once they have finished.
        let mut advertised: Vec<Device> = Vec::new();
        if let Some(handle) = broadcast_handle
            && let Ok(devices) = handle.join()
        {
            advertised = discovery::merge_devices(advertised, devices);
        }
        if let Some(handle) = mdns_handle
            && let Ok(devices) = handle.join()
        {
            advertised = discovery::merge_devices(advertised, devices);
        }

        let mut discovered: Vec<CachedInstrument> = advertised
            .into_iter()
            .map(|device| CachedInstrument::from_device(device, vlan, options.ttl_secs))
            .collect();
        if let Some(handle) = usb_handle
            && let Ok(devices) = handle.join()
        {
            discovered.extend(devices.into_iter().filter_map(|info| {
                let is_nanodla_bootloader = info.id.vendor == 0x1d50 && info.id.product == 0x608c;
                // Fold in three kinds of USB device: a USBTMC SCPI instrument,
                // a nanoDLA waiting for its firmware to load, and a first-class
                // non-SCPI device recognised by id (the NI USB-6009 DAQ). The
                // latter carries no SCPI capabilities but is still listed and
                // labelled so it appears as a discovered instrument.
                if info.is_usbtmc || is_nanodla_bootloader || info.is_daq {
                    Some(CachedInstrument::from_usb(&info, options.ttl_secs))
                } else {
                    None
                }
            }));
        }
        if !discovered.is_empty() {
            let mut cache = self.cache.lock().unwrap();
            for entry in discovered {
                // Merge rather than overwrite: an advertised/USB entry must not
                // clobber the identity and capabilities a probe already filled
                // in for the same key. Emit the merged entry so the UI keeps the
                // richer metadata it received moments earlier in the same scan.
                let merged = cache.insert_merging(entry);
                on_event(DiscoveryEvent::InstrumentFound { instrument: merged });
            }
        }

        // 5. Evict expired entries and collect the fresh set.
        let found = {
            let mut cache = self.cache.lock().unwrap();
            cache.evict_expired();
            cache
                .fresh()
                .into_iter()
                .cloned()
                .collect::<Vec<CachedInstrument>>()
        };

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        on_event(DiscoveryEvent::Finished {
            found: found.len(),
            elapsed_ms,
        });

        let probed_hosts = *probed.lock().unwrap();
        DiscoveryReport {
            config,
            found,
            probed_hosts,
            skipped_hosts: skipped,
            elapsed_ms,
            strategies,
        }
    }
}

impl Default for DiscoveryEngine {
    fn default() -> Self {
        DiscoveryEngine::new(DEFAULT_TTL_SECS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DiscoveryMethod;
    use std::net::Ipv4Addr;

    fn probe(address: &str, idn: &str) -> ProbeResult {
        let mut device = Device::manual(address.parse().unwrap());
        device.method = DiscoveryMethod::ScpiTcp;
        device.raw_port = Some(5025);
        ProbeResult {
            device,
            idn: idn.to_string(),
        }
    }

    fn usb_info(serial: &str, product: &str) -> crate::usb::UsbDeviceInfo {
        crate::usb::UsbDeviceInfo {
            id: crate::usb::UsbId::new(0x1AB1, 0x04CE),
            bus: 1,
            address: 7,
            serial: Some(serial.to_string()),
            manufacturer: Some("RIGOL TECHNOLOGIES".to_string()),
            product: Some(product.to_string()),
            interface_number: 0,
            is_usbtmc: true,
            is_daq: false,
        }
    }

    fn daq_info() -> crate::usb::UsbDeviceInfo {
        crate::usb::UsbDeviceInfo {
            id: crate::usb::UsbId::new(0x3923, 0x717b),
            bus: 1,
            address: 90,
            serial: Some("0x12345678".to_string()),
            manufacturer: Some("National Instruments".to_string()),
            product: Some("USB-6009".to_string()),
            interface_number: 0,
            is_usbtmc: false,
            is_daq: true,
        }
    }

    #[test]
    fn test_cached_instrument_from_usb() {
        let entry = CachedInstrument::from_usb(&usb_info("DS1ZA1", "DS1000Z Series"), 300);
        assert_eq!(entry.vendor, "RIGOL TECHNOLOGIES");
        assert_eq!(entry.model, "DS1000Z Series");
        assert_eq!(entry.serial, "DS1ZA1");
        assert_eq!(entry.device.method, DiscoveryMethod::Usb);
        assert!(entry.device.usb.is_some());
        assert!(entry.idn.is_empty());
        assert_eq!(entry.display_address(), "usb:0x1AB1:0x04CE:DS1ZA1");
    }

    #[test]
    fn test_cached_instrument_from_daq_usb() {
        // A non-SCPI DAQ device folds into discovery by descriptor alone: no
        // IDN, no capabilities, and an identity built from the USB strings.
        let entry = CachedInstrument::from_usb(&daq_info(), 300);
        assert_eq!(entry.vendor, "National Instruments");
        assert_eq!(entry.model, "USB-6009");
        assert_eq!(entry.serial, "0x12345678");
        assert!(entry.idn.is_empty());
        assert!(entry.capabilities.is_empty());
        assert_eq!(entry.device.method, DiscoveryMethod::Usb);
        assert_eq!(entry.display_address(), "usb:0x3923:0x717B:0x12345678");
    }

    #[test]
    fn test_cache_keys_usb_by_selector() {
        let mut cache = DiscoveryCache::new(300);
        cache.insert(CachedInstrument::from_usb(
            &usb_info("AAA", "DS1000Z Series"),
            300,
        ));
        cache.insert(CachedInstrument::from_usb(
            &usb_info("BBB", "DS1000Z Series"),
            300,
        ));
        assert_eq!(cache.len(), 2);
        assert!(cache.get_by_key("usb:0x1AB1:0x04CE:AAA").is_some());
        assert!(cache.get_by_key("usb:0x1AB1:0x04CE:BBB").is_some());
    }

    #[test]
    fn test_cache_remove_one_entry() {
        let mut cache = DiscoveryCache::new(300);
        cache.insert(CachedInstrument::from_probe(
            &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,SN,1.0"),
            None,
            300,
        ));
        cache.insert(CachedInstrument::from_probe(
            &probe("192.168.1.51", "RIGOL TECHNOLOGIES,DS1054Z,SN2,1.0"),
            None,
            300,
        ));
        assert!(cache.remove("192.168.1.50"));
        assert_eq!(cache.len(), 1);
        assert!(cache.get_any("192.168.1.50".parse().unwrap()).is_none());
        assert!(cache.get_any("192.168.1.51".parse().unwrap()).is_some());
        assert!(!cache.remove("192.168.1.50"));
    }

    #[test]
    fn test_cached_instrument_from_probe() {
        let entry = CachedInstrument::from_probe(
            &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,DS1ZA123,1.0"),
            Some(100),
            300,
        );
        assert_eq!(entry.vendor, "RIGOL TECHNOLOGIES");
        assert_eq!(entry.model, "DS1054Z");
        assert_eq!(entry.serial, "DS1ZA123");
        assert_eq!(entry.vlan, Some(100));
        assert!(entry.has_capability("run"));
        assert!(entry.has_capability("measure_vpp"));
        assert!(entry.matches_model("ds1054"));
        assert!(!entry.matches_model("keysight"));
    }

    #[test]
    fn test_cached_instrument_freshness() {
        let mut entry = CachedInstrument::from_probe(
            &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,SN,1.0"),
            None,
            10,
        );
        let now = entry.discovered_ms;
        assert!(entry.is_fresh(now));
        assert!(entry.is_fresh(now + 9_000));
        assert!(!entry.is_fresh(now + 11_000));
        entry.ttl_secs = 0;
        assert!(!entry.is_fresh(now));
    }

    #[test]
    fn test_cache_insert_and_get() {
        let mut cache = DiscoveryCache::new(300);
        let entry = CachedInstrument::from_probe(
            &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,SN,1.0"),
            None,
            300,
        );
        let address = entry.device.address;
        cache.insert(entry);
        assert_eq!(cache.len(), 1);
        assert!(cache.get(address).is_some());
        assert!(cache.get("10.0.0.1".parse().unwrap()).is_none());
    }

    #[test]
    fn test_cache_merge_preserves_probed_metadata() {
        let mut cache = DiscoveryCache::new(300);
        // A direct probe fills in identity and capabilities.
        cache.insert(CachedInstrument::from_probe(
            &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,DS1ZA123,1.0"),
            Some(100),
            300,
        ));

        // A later broadcast/mDNS fold-in for the same address carries no IDN.
        let mut advertised_device = Device::manual("192.168.1.50".parse().unwrap());
        advertised_device.method = DiscoveryMethod::Vxi11Broadcast;
        advertised_device.hostname = Some("scope.local".to_string());
        let advertised = CachedInstrument::from_device(advertised_device, None, 300);
        let merged = cache.insert_merging(advertised);

        // The rich metadata must survive; the newly learned hostname is kept.
        assert_eq!(merged.idn, "RIGOL TECHNOLOGIES,DS1054Z,DS1ZA123,1.0");
        assert_eq!(merged.model, "DS1054Z");
        assert_eq!(merged.serial, "DS1ZA123");
        assert_eq!(merged.vlan, Some(100));
        assert!(merged.has_capability("run"));
        assert_eq!(merged.device.hostname.as_deref(), Some("scope.local"));
        // The probe's raw port is preserved even though the advertised entry
        // did not carry one.
        assert_eq!(merged.device.raw_port, Some(5025));

        let stored = cache.get("192.168.1.50".parse().unwrap()).unwrap();
        assert_eq!(stored.model, "DS1054Z");
        assert!(stored.has_capability("run"));
    }

    #[test]
    fn test_cache_merge_keeps_probe_when_advertised_first() {
        let mut cache = DiscoveryCache::new(300);
        // Advertised entry first (metadata-poor), then a probe fills it in.
        let mut advertised_device = Device::manual("192.168.1.51".parse().unwrap());
        advertised_device.method = DiscoveryMethod::Vxi11Broadcast;
        cache.insert_merging(CachedInstrument::from_device(advertised_device, None, 300));

        let merged = cache.insert_merging(CachedInstrument::from_probe(
            &probe("192.168.1.51", "KEYSIGHT TECHNOLOGIES,34401A,MY123,1.0"),
            None,
            300,
        ));
        assert_eq!(merged.model, "34401A");
        assert_eq!(merged.serial, "MY123");
        assert!(merged.has_capability("measure_voltage"));
    }

    #[test]
    fn test_cache_find_by_model_and_capability() {
        let mut cache = DiscoveryCache::new(300);
        cache.insert(CachedInstrument::from_probe(
            &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,SN,1.0"),
            None,
            300,
        ));
        cache.insert(CachedInstrument::from_probe(
            &probe("192.168.1.51", "KEYSIGHT TECHNOLOGIES,34401A,SN,1.0"),
            None,
            300,
        ));
        assert_eq!(cache.find_by_model("ds1054").len(), 1);
        assert_eq!(cache.find_by_model("34401").len(), 1);
        assert_eq!(cache.find_by_capability("run").len(), 1);
        assert_eq!(cache.find_by_capability("measure_voltage").len(), 1);
    }

    #[test]
    fn test_cache_evict_expired() {
        let mut cache = DiscoveryCache::new(300);
        let mut entry = CachedInstrument::from_probe(
            &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,SN,1.0"),
            None,
            300,
        );
        // Backdate the entry so it is expired.
        entry.discovered_ms = 0;
        entry.ttl_secs = 1;
        cache.insert(entry);
        assert_eq!(cache.evict_expired(), 1);
        assert!(cache.is_empty());
    }

    #[test]
    fn test_cache_clear() {
        let mut cache = DiscoveryCache::new(300);
        cache.insert(CachedInstrument::from_probe(
            &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,SN,1.0"),
            None,
            300,
        ));
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn test_engine_run_with_no_strategies() {
        let engine = DiscoveryEngine::new(300);
        let options = DiscoveryOptions {
            use_broadcast: false,
            use_mdns: false,
            scan_subnet: false,
            use_usb: false,
            extra_hosts: Vec::new(),
            ..Default::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let report = engine.run(&options, move |event| {
            sink.lock().unwrap().push(event);
        });
        assert!(report.strategies.is_empty());
        assert_eq!(report.probed_hosts, 0);
        let events = events.lock().unwrap();
        // Started, NetworkDetected and Finished are always emitted.
        assert!(events.len() >= 3);
    }

    #[test]
    fn test_engine_probes_static_hosts() {
        let engine = DiscoveryEngine::new(300);
        // A loopback address with no instrument: the probe must fail quietly.
        let options = DiscoveryOptions {
            use_broadcast: false,
            use_mdns: false,
            scan_subnet: false,
            // Keep the suite hermetic: an attached USBTMC instrument would
            // otherwise be merged into `found` regardless of the static host.
            use_usb: false,
            extra_hosts: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
            probe_timeout: Duration::from_millis(50),
            concurrency: 1,
            ..Default::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let report = engine.run(&options, move |event| {
            sink.lock().unwrap().push(event);
        });
        assert_eq!(report.probed_hosts, 1);
        assert!(report.found.is_empty());
        // Progress tracks hosts probed, not instruments found, so the one
        // unresponsive host must still advance it to completion.
        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            DiscoveryEvent::Progress {
                probed: 1,
                total: 1
            }
        )));
    }

    #[test]
    fn test_engine_ipv6_extra_hosts_are_skipped_not_probed() {
        let engine = DiscoveryEngine::new(300);
        let options = DiscoveryOptions {
            use_broadcast: false,
            use_mdns: false,
            scan_subnet: false,
            use_usb: false,
            extra_hosts: vec![
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
                IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            ],
            probe_timeout: Duration::from_millis(50),
            concurrency: 1,
            ..Default::default()
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let report = engine.run(&options, move |event| {
            sink.lock().unwrap().push(event);
        });
        assert_eq!(report.probed_hosts, 1);
        assert_eq!(report.skipped_hosts, 1);
        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            DiscoveryEvent::Progress {
                probed: 1,
                total: 1
            }
        )));

        // With only IPv6 extras there is nothing to probe, and the report
        // must not claim otherwise.
        let options = DiscoveryOptions {
            extra_hosts: vec![IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)],
            ..options
        };
        let report = engine.run(&options, |_| {});
        assert_eq!(report.probed_hosts, 0);
        assert_eq!(report.skipped_hosts, 1);
    }

    #[test]
    fn test_engine_incremental_skips_fresh() {
        let engine = DiscoveryEngine::new(300);
        // Seed the cache with a fresh entry for the host we are about to scan.
        {
            let cache_handle = engine.cache();
            let mut cache = cache_handle.lock().unwrap();
            cache.insert(CachedInstrument::from_probe(
                &probe("127.0.0.1", "RIGOL TECHNOLOGIES,DS1054Z,SN,1.0"),
                None,
                300,
            ));
        }
        let options = DiscoveryOptions {
            use_broadcast: false,
            use_mdns: false,
            scan_subnet: false,
            use_usb: false,
            extra_hosts: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
            probe_timeout: Duration::from_millis(50),
            concurrency: 1,
            incremental: true,
            ..Default::default()
        };
        let report = engine.run(&options, |_| {});
        assert_eq!(report.probed_hosts, 0);
        assert_eq!(report.skipped_hosts, 1);
    }

    #[test]
    fn test_engine_shared_cache() {
        let cache = Arc::new(Mutex::new(DiscoveryCache::new(300)));
        let a = DiscoveryEngine::with_cache(cache.clone());
        let b = DiscoveryEngine::with_cache(cache.clone());
        a.cache()
            .lock()
            .unwrap()
            .insert(CachedInstrument::from_probe(
                &probe("192.168.1.50", "RIGOL TECHNOLOGIES,DS1054Z,SN,1.0"),
                None,
                300,
            ));
        assert_eq!(b.cache().lock().unwrap().len(), 1);
    }
}
