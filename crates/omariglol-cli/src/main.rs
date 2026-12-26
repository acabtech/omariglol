//! The `riglol` command-line interface.
//!
//! Subcommands mirror `lxi-tools` so that muscle memory transfers directly.
//!
//! ## Status
//!
//! **Implemented (M8).** `discover`, `scpi`, `screenshot`, `benchmark` and
//! `run` are all wired: the first four to `omariglol-core`, and `run` to the
//! embedded Python engine in `omariglol-script` (M9).

use std::io::{BufRead, IsTerminal, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand};

use omariglol_core::autoscale;
use omariglol_core::benchmark::{self, BenchmarkOptions, BenchmarkReport};
use omariglol_core::device::{Device, Target, Transport};
use omariglol_core::discovery_engine::{
    CachedInstrument, DiscoveryEngine, DiscoveryEvent, DiscoveryOptions,
};
use omariglol_core::driver::InstrumentDriver;
use omariglol_core::measure;
use omariglol_core::netconfig;
use omariglol_core::screenshot;
use omariglol_core::snippets::SnippetLibrary;
use omariglol_core::transport::{self, Session, parse_address, to_hex};
use omariglol_core::workspace::{InstrumentUpdate, Workspace, WorkspaceId, WorkspaceManager};
use omariglol_script::{ScriptEngine, ScriptEvent, ScriptOptions};

/// Process-wide verbosity, set once from the global `-v` flag.
static VERBOSITY: AtomicU8 = AtomicU8::new(0);

/// Current verbosity level.
fn verbosity() -> u8 {
    VERBOSITY.load(Ordering::Relaxed)
}

/// Print a diagnostic to stderr when the verbosity level is high enough.
macro_rules! vlog {
    ($level:expr, $($arg:tt)*) => {
        if verbosity() >= $level {
            eprintln!($($arg)*);
        }
    };
}

/// Talk to LXI / SCPI test instruments over VXI-11 or raw TCP.
#[derive(Debug, Parser)]
#[command(
    name = "riglol",
    version,
    about = "Talk to LXI / SCPI test instruments",
    long_about = "A native reimplementation of lxi-tools with Python scripting \
                  and Omarchy theming.\n\n\
                  Instruments are addressed by IPv4 address or hostname.",
    propagate_version = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Increase log verbosity (-v, -vv).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    pub verbose: u8,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Find LXI instruments on the network.
    Discover(DiscoverArgs),

    /// Send a SCPI command, or start an interactive session.
    Scpi(ScpiArgs),

    /// Capture an instrument's screen to an image file.
    Screenshot(ScreenshotArgs),

    /// Compare two screenshots and report what changed.
    ScreenshotDiff(ScreenshotDiffArgs),

    /// Capture a scope's waveform memory to a file (.npy by default).
    Capture(CaptureArgs),

    /// Measure SCPI round-trip performance.
    Benchmark(BenchmarkArgs),

    /// Run a Python measurement script.
    Run(RunArgs),

    /// Save, inspect and run reusable Python snippets.
    Snippet(SnippetArgs),

    /// Show the driver (command surface) for an instrument.
    Driver(DriverArgs),

    /// Manage saved workspaces.
    Workspace(WorkspaceArgs),

    /// Measure every instrument in a workspace at once.
    Measure(MeasureArgs),

    /// Autoscale every instrument in a workspace that supports it.
    Autoscale(AutoscaleArgs),

    /// List and inspect instruments attached over USB.
    Usb(UsbArgs),

    /// Manage data-driven instrument profiles.
    Profile(ProfileArgs),

    /// Run or talk to the headless daemon that shares instrument connections.
    #[cfg(unix)]
    Daemon(DaemonArgs),
}

#[derive(Debug, Args)]
pub struct DiscoverArgs {
    /// Also browse mDNS/DNS-SD, finding instruments the broadcast misses.
    #[arg(long)]
    pub mdns: bool,

    /// How long to listen, in seconds.
    #[arg(long, default_value_t = 3, value_name = "SECONDS")]
    pub timeout: u64,

    /// Emit JSON instead of a table, for scripting.
    #[arg(long)]
    pub json: bool,

    /// Scan the local subnet with direct SCPI `*IDN?` probes over TCP.
    ///
    /// This is the default; the flag is kept for explicitness.
    #[arg(long)]
    pub scan: bool,

    /// Skip the subnet scan and only use broadcast and mDNS.
    #[arg(long)]
    pub no_scan: bool,

    /// Skip USB (USBTMC) enumeration.
    #[arg(long)]
    pub no_usb: bool,

    /// Additional hosts to probe, repeatable (e.g. --host 192.168.1.50).
    #[arg(long = "host", value_name = "ADDRESS")]
    pub hosts: Vec<String>,

    /// Cache TTL in seconds.
    #[arg(long, default_value_t = 300, value_name = "SECONDS")]
    pub ttl: u64,

    /// Probe every host, ignoring the cache.
    #[arg(long)]
    pub no_incremental: bool,

    /// Add every discovered instrument to the active workspace.
    ///
    /// Creates a default workspace when there is no active one, so a fresh
    /// install can detect then measure without a separate setup step.
    #[arg(long)]
    pub add: bool,

    /// Add discovered instruments to this workspace (name or id) instead of
    /// the active one. Only meaningful together with `--add`.
    #[arg(long, value_name = "NAME", requires = "add")]
    pub workspace: Option<String>,
}

#[derive(Debug, Args)]
pub struct DriverArgs {
    /// Instrument address.
    #[arg(value_name = "ADDRESS")]
    pub address: String,

    /// Use the raw TCP socket instead of VXI-11.
    #[arg(long)]
    pub raw: bool,

    /// Talk to a USB (USBTMC) instrument; the address is `usb:VVVV:PPPP[:SERIAL]`.
    #[arg(long, conflicts_with = "raw")]
    pub usb: bool,

    /// Use HiSLIP (IVI-6.1) on port 4880.
    #[arg(long, conflicts_with_all = ["raw", "usb"])]
    pub hislip: bool,

    /// Override the port.
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Socket timeout in seconds.
    #[arg(long, default_value_t = 3, value_name = "SECONDS")]
    pub timeout: u64,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct MeasureArgs {
    /// The workspace to measure (name or id). Defaults to the active one.
    #[arg(long, value_name = "NAME")]
    pub workspace: Option<String>,

    /// Override the measurement query for every instrument.
    #[arg(long, value_name = "COMMAND")]
    pub command: Option<String>,

    /// Measure only this instrument (id, label or address).
    #[arg(long, value_name = "INSTRUMENT")]
    pub instrument: Option<String>,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct AutoscaleArgs {
    /// The workspace to autoscale (name or id). Defaults to the active one.
    #[arg(long, value_name = "NAME")]
    pub workspace: Option<String>,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct WorkspaceArgs {
    #[command(subcommand)]
    pub command: WorkspaceCommand,
}

#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    /// List saved workspaces, marking the active one.
    List {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Create a new workspace and make it active.
    Create {
        /// The workspace name.
        #[arg(value_name = "NAME")]
        name: String,
    },

    /// Show a workspace's instruments and artifacts.
    Show {
        /// The workspace name or id. Defaults to the active one.
        #[arg(value_name = "NAME")]
        name: Option<String>,

        /// Emit the workspace as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Make a workspace the active one.
    Use {
        /// The workspace name or id.
        #[arg(value_name = "NAME")]
        name: String,
    },

    /// Add an instrument to a workspace.
    Add {
        /// Instrument address, e.g. 192.168.1.50 or usb:0x1AB1:0x04CE.
        #[arg(value_name = "ADDRESS")]
        address: String,

        /// Use the raw TCP socket instead of VXI-11.
        #[arg(long)]
        raw: bool,

        /// Talk to a USB (USBTMC) instrument.
        #[arg(long, conflicts_with = "raw")]
        usb: bool,

        /// Talk to the instrument over HiSLIP (IVI-6.1).
        #[arg(long, conflicts_with_all = ["raw", "usb"])]
        hislip: bool,

        /// Override the port.
        #[arg(long, value_name = "PORT")]
        port: Option<u16>,

        /// Socket timeout in seconds.
        #[arg(long, default_value_t = 3, value_name = "SECONDS")]
        timeout: u64,

        /// The workspace name or id. Defaults to the active one.
        #[arg(long, value_name = "NAME")]
        workspace: Option<String>,
    },

    /// Remove an instrument from a workspace.
    Remove {
        /// Instrument id, label or address.
        #[arg(value_name = "INSTRUMENT")]
        instrument: String,

        /// Do not ask for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,

        /// The workspace name or id. Defaults to the active one.
        #[arg(long, value_name = "NAME")]
        workspace: Option<String>,
    },

    /// Edit an instrument that is already in a workspace.
    Edit {
        /// Instrument id, label or address.
        #[arg(value_name = "INSTRUMENT")]
        instrument: String,

        /// Set a display label (an empty string restores the derived one).
        #[arg(long, value_name = "LABEL")]
        label: Option<String>,

        /// Switch the instrument to VXI-11.
        #[arg(long, conflicts_with_all = ["raw", "usb"])]
        vxi11: bool,

        /// Switch the instrument to the raw TCP socket.
        #[arg(long, conflicts_with_all = ["vxi11", "usb"])]
        raw: bool,

        /// Switch the instrument to USB (USBTMC).
        #[arg(long, conflicts_with_all = ["vxi11", "raw"])]
        usb: bool,

        /// Switch the instrument to HiSLIP (IVI-6.1).
        #[arg(long, conflicts_with_all = ["vxi11", "raw", "usb"])]
        hislip: bool,

        /// Override the port.
        #[arg(long, value_name = "PORT")]
        port: Option<u16>,

        /// Clear the port override back to the transport default.
        #[arg(long, conflicts_with = "port")]
        clear_port: bool,

        /// Socket timeout in seconds.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,

        /// The workspace name or id. Defaults to the active one.
        #[arg(long, value_name = "NAME")]
        workspace: Option<String>,
    },

    /// Rename a workspace.
    Rename {
        /// The current workspace name or id.
        #[arg(value_name = "NAME")]
        name: String,

        /// The new name.
        #[arg(value_name = "NEW_NAME")]
        new_name: String,
    },

    /// Delete a workspace and its saved instruments.
    Delete {
        /// The workspace name or id.
        #[arg(value_name = "NAME")]
        name: String,

        /// Do not ask for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct ScpiArgs {
    /// Instrument address, e.g. 192.168.1.50 or scope.local.
    #[arg(value_name = "ADDRESS")]
    pub address: String,

    /// SCPI commands to send. Omit to start an interactive session.
    #[arg(value_name = "COMMAND", trailing_var_arg = true)]
    pub commands: Vec<String>,

    /// Use the raw TCP socket instead of VXI-11.
    #[arg(long)]
    pub raw: bool,

    /// Talk to a USB (USBTMC) instrument; the address is `usb:VVVV:PPPP[:SERIAL]`.
    #[arg(long, conflicts_with = "raw")]
    pub usb: bool,

    /// Use HiSLIP (IVI-6.1) on port 4880.
    #[arg(long, conflicts_with_all = ["raw", "usb"])]
    pub hislip: bool,

    /// Override the port.
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Print responses as hex, which matters for binary blocks.
    #[arg(long)]
    pub hex: bool,

    /// Socket timeout in seconds.
    #[arg(long, default_value_t = 3, value_name = "SECONDS")]
    pub timeout: u64,
}

#[derive(Debug, Args)]
pub struct ScreenshotArgs {
    /// Instrument address.
    #[arg(value_name = "ADDRESS")]
    pub address: String,

    /// Where to write the image.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,

    /// Use the raw TCP socket (the default; kept for explicitness).
    #[arg(long, conflicts_with = "vxi11")]
    pub raw: bool,

    /// Use VXI-11 instead of the default raw TCP socket.
    #[arg(long)]
    pub vxi11: bool,

    /// Capture from a USB (USBTMC) instrument.
    #[arg(long, conflicts_with_all = ["raw", "vxi11"])]
    pub usb: bool,

    /// Capture over HiSLIP (IVI-6.1) on port 4880.
    #[arg(long, conflicts_with_all = ["raw", "vxi11", "usb"])]
    pub hislip: bool,

    /// Override the port (e.g. 5555 for Rigol's raw SCPI socket).
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Override the capture query, for instruments without a built-in profile.
    #[arg(long, value_name = "COMMAND")]
    pub command: Option<String>,

    /// Socket timeout in seconds.
    #[arg(long, default_value_t = 3, value_name = "SECONDS")]
    pub timeout: u64,
}

#[derive(Debug, Args)]
pub struct ScreenshotDiffArgs {
    /// The baseline image (PNG, BMP or JPEG).
    #[arg(value_name = "BEFORE")]
    pub before: PathBuf,

    /// The new image.
    #[arg(value_name = "AFTER")]
    pub after: PathBuf,

    /// Largest per-channel delta still treated as equal.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub threshold: u8,

    /// Write the rendered diff (changed pixels in red) to this PNG.
    #[arg(long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Emit JSON instead of a summary.
    #[arg(long)]
    pub json: bool,

    /// Exit with status 1 when the images differ, for regression runs.
    #[arg(long)]
    pub fail_on_diff: bool,
}

#[derive(Debug, Args)]
pub struct CaptureArgs {
    /// Instrument address, e.g. 192.168.1.50 or usb:0x1AB1:0x04CE.
    #[arg(value_name = "ADDRESS")]
    pub address: String,

    /// Where to write the capture. The extension is not required; `.npy` is
    /// appended for a NumPy array, `.csv` when `--csv` is given.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,

    /// Waveform source, e.g. CHAN1..CHAN4, MATH or a reference channel.
    #[arg(long, default_value = "CHAN1", value_name = "SOURCE")]
    pub source: String,

    /// Acquisition mode: `raw` (full memory, needs a stopped scope), `norm`
    /// (screen memory) or `max` (peak-detect envelope).
    #[arg(long, value_enum, default_value_t = CaptureMode::Raw)]
    pub mode: CaptureMode,

    /// SCPI data format for `:WAV:FORM`.
    #[arg(long, value_enum, default_value_t = CaptureDataFormat::Word)]
    pub data_format: CaptureDataFormat,

    /// Point count for `norm`/`max` modes. Ignored for `raw`, which reads the
    /// whole memory reported by the preamble.
    #[arg(long, value_name = "N")]
    pub points: Option<u64>,

    /// Maximum points per `:WAV:DATA?` transfer. The DS1000Z caps a RAW read at
    /// 250000, which is the default.
    #[arg(long, default_value_t = 250_000, value_name = "N")]
    pub chunk_points: u64,

    /// Byte order of a 16-bit WORD payload. Try `big` if the values look
    /// byte-swapped (pinned to the rails).
    #[arg(long, value_enum, default_value_t = CaptureWordOrder::Little)]
    pub word_order: CaptureWordOrder,

    /// Do not stop the instrument first. Only valid when it is already stopped;
    /// RAW mode requires a stopped scope.
    #[arg(long)]
    pub no_stop: bool,

    /// Write two-column CSV (`time_s,voltage_v`) instead of a NumPy `.npy`.
    #[arg(long)]
    pub csv: bool,

    /// Do not write the `<file>.json` metadata sidecar.
    #[arg(long)]
    pub no_metadata: bool,

    /// Use the raw TCP socket instead of VXI-11.
    #[arg(long)]
    pub raw: bool,

    /// Talk to a USB (USBTMC) instrument; the address is `usb:VVVV:PPPP[:SERIAL]`.
    #[arg(long, conflicts_with = "raw")]
    pub usb: bool,

    /// Use HiSLIP (IVI-6.1) on port 4880.
    #[arg(long, conflicts_with_all = ["raw", "usb"])]
    pub hislip: bool,

    /// Override the port.
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Socket timeout in seconds.
    #[arg(long, default_value_t = 10, value_name = "SECONDS")]
    pub timeout: u64,

    /// Print a summary as JSON on stdout.
    #[arg(long)]
    pub json: bool,
}

/// The `--mode` choices for `riglol capture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CaptureMode {
    Raw,
    Norm,
    Max,
}

impl From<CaptureMode> for omariglol_core::WaveformMode {
    fn from(mode: CaptureMode) -> Self {
        match mode {
            CaptureMode::Raw => Self::Raw,
            CaptureMode::Norm => Self::Normal,
            CaptureMode::Max => Self::Maximum,
        }
    }
}

/// The `--data-format` choices for `riglol capture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CaptureDataFormat {
    Word,
    Byte,
    Ascii,
}

impl From<CaptureDataFormat> for omariglol_core::WaveformFormat {
    fn from(format: CaptureDataFormat) -> Self {
        match format {
            CaptureDataFormat::Word => Self::Word,
            CaptureDataFormat::Byte => Self::Byte,
            CaptureDataFormat::Ascii => Self::Ascii,
        }
    }
}

/// The `--word-order` choices for `riglol capture`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CaptureWordOrder {
    Little,
    Big,
}

impl From<CaptureWordOrder> for omariglol_core::WordByteOrder {
    fn from(order: CaptureWordOrder) -> Self {
        match order {
            CaptureWordOrder::Little => Self::Little,
            CaptureWordOrder::Big => Self::Big,
        }
    }
}

#[derive(Debug, Args)]
pub struct BenchmarkArgs {
    /// Instrument address.
    #[arg(value_name = "ADDRESS")]
    pub address: String,

    /// Number of round trips.
    #[arg(short, long, default_value_t = 25, value_name = "N")]
    pub count: usize,

    /// The query to repeat.
    #[arg(long, default_value = "*IDN?", value_name = "COMMAND")]
    pub command: String,

    /// Use the raw TCP socket instead of VXI-11.
    #[arg(long)]
    pub raw: bool,

    /// Talk to a USB (USBTMC) instrument; the address is `usb:VVVV:PPPP[:SERIAL]`.
    #[arg(long, conflicts_with = "raw")]
    pub usb: bool,

    /// Use HiSLIP (IVI-6.1) on port 4880.
    #[arg(long, conflicts_with_all = ["raw", "usb"])]
    pub hislip: bool,

    /// Override the port (e.g. 5555 for Rigol's raw SCPI socket).
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Emit JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// The Python script to execute.
    #[arg(value_name = "SCRIPT")]
    pub script: PathBuf,

    /// Arguments passed through to the script as sys.argv.
    #[arg(value_name = "ARGS", trailing_var_arg = true)]
    pub args: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SnippetArgs {
    #[command(subcommand)]
    pub command: SnippetCommand,
}

#[derive(Debug, Subcommand)]
pub enum SnippetCommand {
    /// List saved snippets.
    List {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Save a new snippet.
    Add {
        /// Unique snippet name.
        #[arg(value_name = "NAME")]
        name: String,

        /// One-line description.
        #[arg(long)]
        description: Option<String>,

        /// The Python source, inline.
        #[arg(long, conflicts_with = "file")]
        code: Option<String>,

        /// Read the Python source from a file.
        #[arg(long, value_name = "FILE", conflicts_with = "code")]
        file: Option<PathBuf>,
    },

    /// Show a snippet's source.
    Show {
        /// Snippet name or id.
        #[arg(value_name = "NAME")]
        name: String,

        /// Emit JSON instead of the source alone.
        #[arg(long)]
        json: bool,
    },

    /// Change a snippet's code, description or name.
    Edit {
        /// Snippet name or id.
        #[arg(value_name = "NAME")]
        name: String,

        /// New unique name.
        #[arg(long)]
        rename: Option<String>,

        /// New description (an empty value clears it).
        #[arg(long)]
        description: Option<String>,

        /// The new Python source, inline.
        #[arg(long, conflicts_with = "file")]
        code: Option<String>,

        /// Read the new Python source from a file.
        #[arg(long, value_name = "FILE", conflicts_with = "code")]
        file: Option<PathBuf>,
    },

    /// Delete a snippet.
    Remove {
        /// Snippet name or id.
        #[arg(value_name = "NAME")]
        name: String,

        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },

    /// Run a saved snippet as a Python script.
    Run {
        /// Snippet name or id.
        #[arg(value_name = "NAME")]
        name: String,

        /// Arguments passed through to the script as sys.argv.
        #[arg(value_name = "ARGS", trailing_var_arg = true)]
        args: Vec<String>,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    VERBOSITY.store(cli.verbose, Ordering::Relaxed);
    match cli.command {
        Command::Discover(args) => cmd_discover(args),
        Command::Scpi(args) => cmd_scpi(args),
        Command::Screenshot(args) => cmd_screenshot(args),
        Command::ScreenshotDiff(args) => cmd_screenshot_diff(args),
        Command::Capture(args) => cmd_capture(args),
        Command::Benchmark(args) => cmd_benchmark(args),
        Command::Run(args) => cmd_run(args),
        Command::Snippet(args) => cmd_snippet(args),
        Command::Driver(args) => cmd_driver(args),
        Command::Workspace(args) => cmd_workspace(args),
        Command::Measure(args) => cmd_measure(args),
        Command::Autoscale(args) => cmd_autoscale(args),
        Command::Usb(args) => cmd_usb(args),
        Command::Profile(args) => cmd_profile(args),
        #[cfg(unix)]
        Command::Daemon(args) => cmd_daemon(args),
    }
}

#[derive(Debug, Args)]
pub struct UsbArgs {
    #[command(subcommand)]
    pub command: UsbCommand,
}

#[derive(Debug, Args)]
pub struct ProfileArgs {
    #[command(subcommand)]
    pub command: ProfileAction,
}

#[derive(Debug, Subcommand)]
pub enum ProfileAction {
    /// List saved instrument profiles.
    List {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Show one profile by name or *IDN?.
    Show {
        /// Profile name, or an *IDN? string to match.
        #[arg(value_name = "NAME")]
        name: String,

        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Validate and save a profile JSON file.
    Add {
        /// The profile document to add.
        #[arg(value_name = "FILE")]
        file: PathBuf,
    },

    /// Delete a saved profile.
    Remove {
        /// The profile name.
        #[arg(value_name = "NAME")]
        name: String,

        /// Do not ask for confirmation.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum UsbCommand {
    /// List USB instruments and whether each exposes a USBTMC interface.
    List {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Watch the USB bus and print devices arriving and leaving.
    Watch {
        /// Poll interval in milliseconds.
        #[arg(long, default_value_t = 500, value_name = "MS")]
        interval_ms: u64,
        /// Stop after this many polls. 0 watches until interrupted.
        #[arg(long, default_value_t = 0, value_name = "N")]
        count: u64,
        /// Emit one JSON object per event instead of a line of text.
        #[arg(long)]
        json: bool,
    },
}

// ---------------------------------------------------------------------------
// discover
// ---------------------------------------------------------------------------

fn cmd_discover(args: DiscoverArgs) -> anyhow::Result<()> {
    // Discovery always runs the full engine: broadcast and mDNS find
    // self-advertising instruments, and the subnet scan finds the rest. The
    // strategies run concurrently, so a full scan stays within budget.
    cmd_discover_scan(args)
}

/// Run the multi-strategy discovery engine, including a subnet scan.
fn cmd_discover_scan(args: DiscoverArgs) -> anyhow::Result<()> {
    let config = netconfig::detect();
    match &config.primary {
        Some(interface) => vlog!(
            1,
            "network: {}/{} on {}{}",
            interface.address,
            interface.prefix_len,
            interface.name,
            interface
                .vlan
                .map(|vlan| format!(" (vlan {vlan})"))
                .unwrap_or_default()
        ),
        None => vlog!(1, "network: offline"),
    }

    let extra_hosts: Vec<IpAddr> = args
        .hosts
        .iter()
        .filter_map(|host| host.parse().ok())
        .collect();
    let options = DiscoveryOptions {
        use_broadcast: true,
        use_mdns: args.mdns,
        scan_subnet: !args.no_scan,
        extra_hosts,
        ttl_secs: args.ttl,
        incremental: !args.no_incremental,
        listen_timeout: Duration::from_secs(args.timeout),
        use_usb: !args.no_usb,
        ..Default::default()
    };

    let engine = DiscoveryEngine::new(args.ttl);
    let report = engine.run(&options, |event| {
        if verbosity() >= 1
            && let DiscoveryEvent::InstrumentFound { instrument } = event
        {
            eprintln!(
                "  found {} at {}",
                dash_if_empty(&instrument.model),
                instrument.display_address()
            );
        }
    });

    vlog!(
        1,
        "probed {} host(s), skipped {}, found {} in {:.0} ms",
        report.probed_hosts,
        report.skipped_hosts,
        report.found.len(),
        report.elapsed_ms
    );

    if args.add {
        add_discovered_to_workspace(&report.found, args.workspace.as_deref())?;
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_cached_table(&report.found);
    }
    Ok(())
}

/// Persist discovered instruments to a workspace.
///
/// The panel's "measure all" reads a workspace, not the discovery cache, so
/// detected instruments have to be added before they can be measured. Adding
/// is idempotent: [`Workspace::add_instrument`] keys on the instrument id, so
/// re-detecting the same device leaves the workspace unchanged. `workspace`
/// selects by name or id; when omitted the active workspace is used, and a
/// `Default` one is created if the manager has none yet so the
/// detect-then-measure flow works on a fresh install.
fn add_discovered_to_workspace(
    found: &[CachedInstrument],
    workspace: Option<&str>,
) -> anyhow::Result<()> {
    if found.is_empty() {
        return Ok(());
    }

    let dir = workspace_dir();
    let mut manager = WorkspaceManager::with_dir(&dir);
    manager.load_all()?;

    let id = match workspace {
        Some(name) => manager
            .list()
            .iter()
            .find(|workspace| workspace.name == name || workspace.id.as_str() == name)
            .map(|workspace| workspace.id.clone())
            .ok_or_else(|| anyhow::anyhow!("no workspace '{name}' in {}", dir.display()))?,
        None => {
            if manager.active().is_none() {
                if let Some(id) = manager.list().first().map(|workspace| workspace.id.clone()) {
                    manager.open(&id);
                } else {
                    manager.create("Default")?;
                }
            }
            manager
                .active_id()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no active workspace"))?
        }
    };

    let (name, added) = {
        let workspace = manager
            .get_mut(&id)
            .ok_or_else(|| anyhow::anyhow!("active workspace disappeared"))?;
        let before = workspace.instruments.len();
        for instrument in found {
            workspace.add_instrument(instrument.device.clone());
        }
        (workspace.name.clone(), workspace.instruments.len() - before)
    };
    manager.save(&id)?;

    // stderr, so `--json` still emits a single clean JSON document on stdout.
    eprintln!("added {added} new instrument(s) to workspace '{name}'");
    Ok(())
}

/// Render cached discovery results as an aligned table.
fn print_cached_table(instruments: &[CachedInstrument]) {
    if instruments.is_empty() {
        println!("No instruments found.");
        return;
    }
    let headers = ["ADDRESS", "MODEL", "SERIAL", "VLAN", "METHOD"];
    let rows: Vec<Vec<String>> = instruments
        .iter()
        .map(|instrument| {
            vec![
                instrument.display_address(),
                dash_if_empty(&instrument.model),
                dash_if_empty(&instrument.serial),
                instrument
                    .vlan
                    .map(|vlan| vlan.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                instrument.device.method.to_string(),
            ]
        })
        .collect();
    print_table(&headers, &rows);
}

/// Render a string, or `-` when it is empty.
fn dash_if_empty(value: &str) -> String {
    if value.is_empty() {
        "-".to_string()
    } else {
        value.to_string()
    }
}

/// Print a simple left-aligned table with a header and a rule.
fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.len());
            }
        }
    }

    let render = |cells: &[String]| -> String {
        let mut line = String::new();
        for (i, cell) in cells.iter().enumerate() {
            if i > 0 {
                line.push_str("  ");
            }
            line.push_str(&format!("{:<width$}", cell, width = widths[i]));
        }
        line.trim_end().to_string()
    };

    let header_cells: Vec<String> = headers.iter().map(|h| h.to_string()).collect();
    println!("{}", render(&header_cells));
    let rule: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    println!("{}", render(&rule));
    for row in rows {
        println!("{}", render(row));
    }
}

// ---------------------------------------------------------------------------
// scpi
// ---------------------------------------------------------------------------

fn cmd_scpi(args: ScpiArgs) -> anyhow::Result<()> {
    let mut session = open_session(
        &args.address,
        select_transport(&args.address, args.raw, args.usb, args.hislip),
        args.port,
        args.timeout,
    )?;
    vlog!(1, "connected: {}", session.description());

    if args.commands.is_empty() {
        interactive(&mut session, args.hex)?;
    } else {
        for command in &args.commands {
            run_command(&mut session, command, args.hex)?;
        }
    }
    Ok(())
}

/// Pick the transport for a command that defaults to VXI-11.
///
/// A `usb:...` address is enough on its own: requiring `--usb` as well was
/// pure ceremony. An explicit `--raw` still wins over the prefix inference.
fn select_transport(address: &str, raw: bool, usb: bool, hislip: bool) -> Transport {
    if usb || (!raw && address.trim_start().starts_with("usb:")) {
        Transport::Usb
    } else if hislip {
        Transport::HiSlip
    } else if raw {
        Transport::Raw
    } else {
        Transport::Vxi11
    }
}

/// Open a session for an address, applying the transport, port and timeout.
fn open_session(
    address: &str,
    transport_kind: Transport,
    port: Option<u16>,
    timeout_secs: u64,
) -> anyhow::Result<Session> {
    let device = Device::from_address(address, transport_kind)?;
    let mut target = Target::from_device(&device, transport_kind)
        .with_timeout(Duration::from_secs(timeout_secs));
    if let Some(port) = port {
        target = target.with_port(port);
    }
    vlog!(
        1,
        "opening {} to {} (port {})",
        transport_kind,
        device.label(),
        target.effective_port()
    );
    Ok(Session::open(target)?)
}

/// Whether a SCPI command expects a response.
///
/// The query indicator belongs to the command header, not the end of the line:
/// `:MEAS:VPP? CHAN1` is a query even though it ends in a parameter. Missing
/// this leaves the response unread, which then poisons the next query on a
/// stream transport such as USBTMC.
fn is_query(command: &str) -> bool {
    command.split(';').any(|part| {
        part.split_whitespace()
            .next()
            .is_some_and(|header| header.contains('?'))
    })
}

/// Send one command. A query prints its response; a write does not. `--hex`
/// renders the raw response bytes.
fn run_command(session: &mut Session, command: &str, hex: bool) -> anyhow::Result<()> {
    let command = command.trim();
    if command.is_empty() {
        return Ok(());
    }

    if is_query(command) {
        let bytes = session.query_raw(command)?;
        if hex {
            println!("{}", to_hex(&bytes));
        } else {
            println!("{}", String::from_utf8_lossy(&bytes).trim());
        }
    } else {
        session.send(command)?;
    }
    Ok(())
}

/// Read commands from stdin until EOF or `quit`/`exit`.
fn interactive(session: &mut Session, hex: bool) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut stdout = std::io::stdout();

    loop {
        print!("> ");
        stdout.flush()?;

        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            // EOF (Ctrl-D).
            println!();
            break;
        }

        let command = line.trim();
        if command.is_empty() {
            continue;
        }
        if command == "quit" || command == "exit" {
            break;
        }

        if let Err(err) = run_command(session, command, hex) {
            eprintln!("error: {err}");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// screenshot
// ---------------------------------------------------------------------------

fn cmd_screenshot(args: ScreenshotArgs) -> anyhow::Result<()> {
    let timeout = Duration::from_secs(args.timeout);

    let usb_address = args.address.trim_start().starts_with("usb:");
    if args.usb || (usb_address && !args.raw && !args.vxi11) {
        // USBTMC carries the same IEEE-488.2 block as the network transports.
        let device = Device::from_address(&args.address, Transport::Usb)?;
        let target = Target::from_device(&device, Transport::Usb).with_timeout(timeout);
        let mut transport = transport::open(&target)?;
        return finish_screenshot(transport.as_mut(), &args);
    }

    let ip = parse_address(&args.address)?;
    // An explicit transport or port is honoured exactly as requested.
    if args.raw || args.vxi11 || args.port.is_some() {
        let transport_kind = match (args.raw, args.vxi11) {
            (_, true) => Transport::Vxi11,
            _ => Transport::Raw,
        };
        let mut target = Target::new(ip, transport_kind).with_timeout(timeout);
        if let Some(port) = args.port {
            target = target.with_port(port);
        }
        let mut transport = transport::open(&target)?;
        return finish_screenshot(transport.as_mut(), &args);
    }

    // No explicit transport: use raw TCP first, because it streams the image at
    // TCP speed. Some instruments disable raw SCPI (or reserve it for another
    // interface) while VXI-11 still works, so fall back rather than fail.
    match screenshot::open_default_transport(ip, timeout) {
        Ok(mut transport) => match finish_screenshot(transport.as_mut(), &args) {
            Ok(()) => return Ok(()),
            Err(err) => vlog!(1, "raw screenshot failed ({err}); retrying over VXI-11"),
        },
        Err(err) => vlog!(
            1,
            "raw screenshot unavailable ({err}); retrying over VXI-11"
        ),
    }

    let target = Target::new(ip, Transport::Vxi11).with_timeout(timeout);
    let mut transport = transport::open(&target)?;
    finish_screenshot(transport.as_mut(), &args)
}

/// Query the identity, capture the screen, and write it to `args.file`.
fn finish_screenshot(
    transport: &mut dyn transport::ScpiTransport,
    args: &ScreenshotArgs,
) -> anyhow::Result<()> {
    vlog!(1, "connected: {}", transport.description());

    let idn_bytes = transport.query("*IDN?")?;
    let idn = String::from_utf8_lossy(&idn_bytes).trim().to_string();
    vlog!(1, "instrument: {idn}");

    let shot = screenshot::capture(transport, &idn, args.command.as_deref())?;
    std::fs::write(&args.file, &shot.data)?;

    println!(
        "wrote {} ({} bytes, {}, profile {})",
        args.file.display(),
        shot.data.len(),
        shot.format.extension(),
        shot.profile
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// screenshot-diff
// ---------------------------------------------------------------------------

/// Compare two screenshots and report what changed.
///
/// Decoding and comparison live in [`omariglol_core::screenshot_diff`]; this
/// function reads the files, prints the summary and optionally writes the
/// rendered diff.
fn cmd_screenshot_diff(args: ScreenshotDiffArgs) -> anyhow::Result<()> {
    let before = std::fs::read(&args.before)?;
    let after = std::fs::read(&args.after)?;
    let diff = omariglol_core::diff_images(&before, &after, args.threshold)?;

    if let Some(output) = &args.output {
        std::fs::write(output, diff.to_png()?)?;
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&diff)?);
    } else {
        println!("size:      {}x{}", diff.width, diff.height);
        println!(
            "changed:   {} / {} pixels ({:.3}%)",
            diff.changed_pixels,
            diff.total_pixels,
            diff.changed_fraction * 100.0
        );
        println!("max delta: {}", diff.max_delta);
        match &diff.changed_region {
            Some(region) => println!(
                "region:    {}x{} at ({}, {})",
                region.width, region.height, region.x, region.y
            ),
            None => println!("region:    none"),
        }
        if let Some(output) = &args.output {
            println!("wrote      {}", output.display());
        }
    }

    if args.fail_on_diff && !diff.is_identical() {
        std::process::exit(1);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// capture
// ---------------------------------------------------------------------------

/// Capture a scope's waveform memory and write it to a file.
///
/// The chunk stitching, preamble decoding and file writers live in
/// [`omariglol_core::waveform`]; this function only resolves the transport and
/// reports what happened. A capture is written as a NumPy `.npy` by default so
/// an agent can analyse it with `numpy.load()` instead of streaming every sample
/// through its context.
fn cmd_capture(args: CaptureArgs) -> anyhow::Result<()> {
    let mut session = open_session(
        &args.address,
        select_transport(&args.address, args.raw, args.usb, args.hislip),
        args.port,
        args.timeout,
    )?;
    vlog!(1, "connected: {}", session.description());

    let options = omariglol_core::CaptureOptions {
        source: args.source.clone(),
        mode: args.mode.into(),
        format: args.data_format.into(),
        points: args.points,
        chunk_points: args.chunk_points,
        word_byte_order: args.word_order.into(),
        stop_first: !args.no_stop,
    };

    let waveform = omariglol_core::capture_waveform(session.transport_mut(), &options)?;

    // Resolve the output path: honour an explicit .npy/.csv extension, otherwise
    // append the one that matches the chosen encoding.
    let default_ext = if args.csv { "csv" } else { "npy" };
    let file = match args.file.extension().and_then(|ext| ext.to_str()) {
        Some("npy") | Some("csv") => args.file.clone(),
        _ => args.file.with_extension(default_ext),
    };

    let is_npy = file.extension().and_then(|ext| ext.to_str()) == Some("npy");
    if is_npy {
        waveform.write_npy(&file)?;
    } else {
        waveform.write_csv(&file)?;
    }

    if !args.no_metadata {
        let meta_path = file.with_extension("json");
        waveform.write_metadata(&meta_path)?;
        vlog!(1, "wrote metadata to {}", meta_path.display());
    }

    if args.json {
        let summary = serde_json::json!({
            "file": file.display().to_string(),
            "source": waveform.source,
            "mode": waveform.mode,
            "format": waveform.format,
            "points": waveform.len(),
            "chunks": waveform.chunks,
            "x_increment": waveform.preamble.x_increment,
            "y_increment": waveform.preamble.y_increment,
        });
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "wrote {} ({} points from {} chunk(s), {} format, {} mode)",
            file.display(),
            waveform.len(),
            waveform.chunks,
            waveform.format.mnemonic(),
            waveform.mode.mnemonic(),
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// benchmark
// ---------------------------------------------------------------------------

fn cmd_benchmark(args: BenchmarkArgs) -> anyhow::Result<()> {
    let transport_kind = select_transport(&args.address, args.raw, args.usb, args.hislip);
    let device = Device::from_address(&args.address, transport_kind)?;
    let mut target =
        Target::from_device(&device, transport_kind).with_timeout(Duration::from_secs(3));
    if let Some(port) = args.port {
        target = target.with_port(port);
    }

    let mut transport = transport::open(&target)?;
    vlog!(1, "connected: {}", transport.description());

    let options = BenchmarkOptions {
        command: args.command.clone(),
        iterations: args.count,
        ..Default::default()
    };

    let json = args.json;
    let total = args.count;
    let report = benchmark::run(transport.as_mut(), &options, |iteration, sample_ms| {
        if !json {
            eprint!("\r  {iteration}/{total} ({sample_ms:.2} ms)");
        }
    })?;
    if !json {
        eprintln!();
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_benchmark_table(&report);
    }
    Ok(())
}

/// Render a benchmark report as a two-column table.
fn print_benchmark_table(report: &BenchmarkReport) {
    let rows: Vec<Vec<String>> = vec![
        vec!["command".to_string(), report.command.clone()],
        vec!["iterations".to_string(), report.iterations.to_string()],
        vec!["failures".to_string(), report.failures.to_string()],
        vec![
            "elapsed".to_string(),
            format!("{:.2} ms", report.elapsed_ms),
        ],
        vec!["min".to_string(), format!("{:.3} ms", report.min_ms)],
        vec!["max".to_string(), format!("{:.3} ms", report.max_ms)],
        vec!["mean".to_string(), format!("{:.3} ms", report.mean_ms)],
        vec!["median".to_string(), format!("{:.3} ms", report.median_ms)],
        vec!["p95".to_string(), format!("{:.3} ms", report.p95_ms)],
        vec!["stddev".to_string(), format!("{:.3} ms", report.stddev_ms)],
        vec![
            "throughput".to_string(),
            format!("{:.1} msg/s", report.messages_per_second),
        ],
        vec![
            "bandwidth".to_string(),
            format!("{:.2} KiB/s", report.kbytes_per_second()),
        ],
        vec!["bytes".to_string(), report.bytes_received.to_string()],
    ];
    print_table(&["METRIC", "VALUE"], &rows);
}

// ---------------------------------------------------------------------------
// usb
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// Socket path (default: $XDG_RUNTIME_DIR/riglol.sock).
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,

    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[cfg(unix)]
#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Run the daemon in the foreground, sharing instrument connections.
    Serve,

    /// Send SCPI commands through a running daemon.
    Scpi {
        /// Instrument address, e.g. 192.168.1.50 or usb:0x1AB1:0x04CE.
        #[arg(value_name = "ADDRESS")]
        address: String,

        /// SCPI commands to send. Omit to start an interactive session.
        #[arg(value_name = "COMMAND", trailing_var_arg = true)]
        commands: Vec<String>,

        /// Open the address over the raw TCP socket.
        #[arg(long)]
        raw: bool,

        /// Open the address over USBTMC.
        #[arg(long, conflicts_with = "raw")]
        usb: bool,

        /// Open the address over HiSLIP (IVI-6.1).
        #[arg(long, conflicts_with_all = ["raw", "usb"])]
        hislip: bool,

        /// Override the port.
        #[arg(long, value_name = "PORT")]
        port: Option<u16>,

        /// Socket timeout in seconds for a newly opened session.
        #[arg(long, default_value_t = 3, value_name = "SECONDS")]
        timeout: u64,

        /// Print responses as hex.
        #[arg(long)]
        hex: bool,
    },

    /// List the instruments a running daemon holds open.
    List {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },

    /// Close one instrument in a running daemon.
    Close {
        /// The address the client opened it with.
        #[arg(value_name = "ADDRESS")]
        address: String,
    },

    /// Ask a running daemon to stop.
    Stop,
}

/// List USB instruments, or watch the bus for hotplug events.
fn cmd_usb(args: UsbArgs) -> anyhow::Result<()> {
    match args.command {
        UsbCommand::List { json } => {
            let devices = omariglol_core::usb::enumerate();
            if json {
                println!("{}", serde_json::to_string_pretty(&devices)?);
            } else if devices.is_empty() {
                println!("no USB devices found (rebuild with the `usb` feature to enumerate)");
            } else {
                println!(
                    "{:<10} {:<4} {:<5} {:<6} {:<8} LABEL",
                    "ID", "BUS", "ADDR", "IFACE", "DRIVER"
                );
                for device in devices {
                    println!(
                        "{:04x}:{:04x}  {:>3}  {:>4}  {:>5}  {:<8} {}",
                        device.id.vendor,
                        device.id.product,
                        device.bus,
                        device.address,
                        device.interface_number,
                        device.driver_kind(),
                        device.label(),
                    );
                }
            }
        }
        UsbCommand::Watch {
            interval_ms,
            count,
            json,
        } => {
            // Start from the current bus state so the first poll reports real
            // changes, not every attached device.
            let mut monitor = omariglol_core::HotplugMonitor::from_current();
            let mut polls = 0u64;
            loop {
                std::thread::sleep(Duration::from_millis(interval_ms));
                for event in monitor.poll() {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string(&serde_json::json!({
                                "event": event.kind(),
                                "device": event.device(),
                            }))?
                        );
                    } else {
                        println!("{}", event.describe());
                    }
                }
                polls += 1;
                if count != 0 && polls >= count {
                    break;
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// profile
// ---------------------------------------------------------------------------

/// Manage the data-driven instrument profile database in
/// `~/.config/omariglol/profiles`.
fn cmd_profile(args: ProfileArgs) -> anyhow::Result<()> {
    use omariglol_core::profiles::{InstrumentProfile, ProfileDatabase};

    let mut database = ProfileDatabase::open_default()?;
    match args.command {
        ProfileAction::List { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(database.list())?);
            } else if database.list().is_empty() {
                println!(
                    "no profiles saved in {}",
                    ProfileDatabase::default_dir().display()
                );
            } else {
                println!(
                    "{:<24} {:<18} {:<18} PREFIXES",
                    "NAME", "TYPE", "MANUFACTURER"
                );
                for profile in database.list() {
                    println!(
                        "{:<24} {:<18} {:<18} {}",
                        profile.name,
                        profile.instrument_type.label(),
                        profile.manufacturer,
                        profile.idn_prefixes.join(", "),
                    );
                }
            }
        }
        ProfileAction::Show { name, json } => {
            // Accept a name or something that looks like an *IDN? string.
            let profile = database
                .get(&name)
                .or_else(|| database.find_by_idn(&name))
                .ok_or_else(|| anyhow::anyhow!("no profile '{name}'"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(profile)?);
            } else {
                println!("name:         {}", profile.name);
                println!("manufacturer: {}", profile.manufacturer);
                println!("type:         {}", profile.instrument_type.label());
                println!("prefixes:     {}", profile.idn_prefixes.join(", "));
                if let Some(notes) = &profile.notes {
                    println!("notes:        {notes}");
                }
                println!();
                let rows: Vec<Vec<String>> = profile
                    .commands
                    .iter()
                    .map(|command| {
                        vec![
                            command.name.clone(),
                            command.scpi.clone(),
                            if command.query { "query" } else { "write" }.to_string(),
                            command.group.clone(),
                            command.description.clone(),
                        ]
                    })
                    .collect();
                print_table(&["COMMAND", "SCPI", "KIND", "GROUP", "DESCRIPTION"], &rows);
            }
        }
        ProfileAction::Add { file } => {
            let text = std::fs::read_to_string(&file)?;
            let profile: InstrumentProfile = serde_json::from_str(&text)?;
            let name = profile.name.clone();
            database.add(profile)?;
            println!("saved profile '{name}'");
        }
        ProfileAction::Remove { name, yes } => {
            let label = database
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("no profile '{name}'"))?
                .name
                .clone();
            confirm_destructive(&format!("remove profile '{label}'"), yes)?;
            database.remove(&name)?;
            println!("removed profile '{label}'");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// daemon
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn cmd_daemon(args: DaemonArgs) -> anyhow::Result<()> {
    use omariglol_core::daemon::{Daemon, DaemonClient, InstrumentOpener, default_socket_path};

    let socket = args.socket.unwrap_or_else(default_socket_path);
    match args.command {
        DaemonCommand::Serve => {
            let daemon = Daemon::bind(&socket, Box::new(InstrumentOpener))?;
            println!("riglol daemon listening on {}", socket.display());
            daemon.run()?;
        }
        DaemonCommand::Scpi {
            address,
            commands,
            raw,
            usb,
            hislip,
            port,
            timeout,
            hex,
        } => {
            let mut client = DaemonClient::connect(&socket)?;
            let transport = if usb {
                Some("usb")
            } else if hislip {
                Some("hislip")
            } else if raw {
                Some("raw")
            } else {
                None
            };
            client.open(&address, transport, port, Duration::from_secs(timeout))?;
            if commands.is_empty() {
                daemon_interactive(&mut client, &address, hex)?;
            } else {
                for command in &commands {
                    daemon_run_command(&mut client, &address, command, hex)?;
                }
            }
        }
        DaemonCommand::List { json } => {
            let mut client = DaemonClient::connect(&socket)?;
            let sessions = client.list()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else if sessions.is_empty() {
                println!("no instruments open on {}", socket.display());
            } else {
                println!("{:<24} DESCRIPTION", "ADDRESS");
                for session in sessions {
                    println!("{:<24} {}", session.address, session.description);
                }
            }
        }
        DaemonCommand::Close { address } => {
            let mut client = DaemonClient::connect(&socket)?;
            println!("{}", client.close(&address)?);
        }
        DaemonCommand::Stop => {
            let mut client = DaemonClient::connect(&socket)?;
            client.shutdown()?;
            println!("stopped daemon on {}", socket.display());
        }
    }
    Ok(())
}

/// One SCPI command through the daemon: a query prints its response, a write
/// prints nothing. Mirrors [`run_command`] for a daemon client.
#[cfg(unix)]
fn daemon_run_command(
    client: &mut omariglol_core::DaemonClient,
    address: &str,
    command: &str,
    hex: bool,
) -> anyhow::Result<()> {
    let command = command.trim();
    if command.is_empty() {
        return Ok(());
    }
    if is_query(command) {
        let bytes = client.query_raw(address, command)?;
        if hex {
            println!("{}", to_hex(&bytes));
        } else {
            println!("{}", String::from_utf8_lossy(&bytes).trim());
        }
    } else {
        client.write(address, command)?;
    }
    Ok(())
}

/// Interactive SCPI over a daemon connection, like [`interactive`].
#[cfg(unix)]
fn daemon_interactive(
    client: &mut omariglol_core::DaemonClient,
    address: &str,
    hex: bool,
) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let command = line.trim();
        if matches!(command, "quit" | "exit") {
            break;
        }
        daemon_run_command(client, address, command, hex)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

fn cmd_run(args: RunArgs) -> anyhow::Result<()> {
    run_script(&args.script, &args.args)
}

/// Run a Python script file with the embedded engine, snapshotting the
/// instruments afterwards and mirroring a non-zero `sys.exit()` code.
fn run_script(script: &Path, args: &[String]) -> anyhow::Result<()> {
    let mut engine = ScriptEngine::new()?;
    let options = ScriptOptions {
        args: args.to_vec(),
        ..Default::default()
    };

    vlog!(1, "running {}", script.display());
    let result = engine.run_file(script, &options, |event| match event {
        ScriptEvent::Stdout { text } => {
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
        ScriptEvent::Stderr { text } => {
            eprint!("{text}");
            let _ = std::io::stderr().flush();
        }
        ScriptEvent::Sample { series, value } => {
            vlog!(1, "[sample] {series} = {value}");
        }
        ScriptEvent::Status { message } => {
            vlog!(1, "[status] {message}");
        }
    })?;

    vlog!(1, "finished in {:.1} ms", result.duration_ms);

    // The script branch of the panel trigger still snapshots the instruments;
    // the captures are grouped under the script's name for easy comparison.
    snapshot_after_script(script);

    // Mirror CPython: a non-zero `sys.exit()` code becomes the process status.
    if let Some(code) = result.exit_code {
        if code != 0 {
            std::process::exit(code);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// snippet
// ---------------------------------------------------------------------------

/// The snippet library root: `~/.config/omariglol/snippets`.
fn snippet_dir() -> PathBuf {
    SnippetLibrary::default_dir()
}

fn load_snippet_library() -> anyhow::Result<SnippetLibrary> {
    Ok(SnippetLibrary::open_default()?)
}

/// Snippet source from `--code`, a `--file`, or stdin.
fn snippet_code(code: Option<String>, file: Option<&Path>) -> anyhow::Result<String> {
    if let Some(code) = code {
        return Ok(code);
    }
    if let Some(file) = file {
        return Ok(std::fs::read_to_string(file)?);
    }
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

fn cmd_snippet(args: SnippetArgs) -> anyhow::Result<()> {
    let mut library = load_snippet_library()?;
    match args.command {
        SnippetCommand::List { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(library.list())?);
                return Ok(());
            }
            if library.list().is_empty() {
                println!("no snippets saved in {}", snippet_dir().display());
                return Ok(());
            }
            println!("{:<28} {:<24} {:>6} DESCRIPTION", "ID", "NAME", "LINES");
            for snippet in library.list() {
                println!(
                    "{:<28} {:<24} {:>6} {}",
                    snippet.id,
                    snippet.name,
                    snippet.code.lines().count(),
                    snippet.description.as_deref().unwrap_or(""),
                );
            }
        }
        SnippetCommand::Add {
            name,
            description,
            code,
            file,
        } => {
            let code = snippet_code(code, file.as_deref())?;
            let id = library.add(name.clone(), code)?;
            if let Some(description) = description {
                library.set_description(&id, Some(description))?;
            }
            println!("saved snippet '{name}' ({id})");
        }
        SnippetCommand::Show { name, json } => {
            let snippet = library
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("no snippet '{name}'"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(snippet)?);
            } else {
                print!("{}", snippet.code);
                if !snippet.code.ends_with('\n') {
                    println!();
                }
            }
        }
        SnippetCommand::Edit {
            name,
            rename,
            description,
            code,
            file,
        } => {
            // Resolve the id first: a rename would make the old name stale.
            let id = library
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("no snippet '{name}'"))?
                .id
                .clone();
            let new_code = if code.is_some() || file.is_some() {
                Some(snippet_code(code, file.as_deref())?)
            } else {
                None
            };
            if let Some(rename) = rename {
                library.rename(&id, rename)?;
            }
            if let Some(description) = description {
                library.set_description(&id, Some(description))?;
            }
            if let Some(new_code) = new_code {
                library.update_code(&id, new_code)?;
            }
            println!("updated snippet '{name}'");
        }
        SnippetCommand::Remove { name, yes } => {
            let label = library
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("no snippet '{name}'"))?
                .name
                .clone();
            confirm_destructive(&format!("remove snippet '{label}'"), yes)?;
            library.remove(&name)?;
            println!("removed snippet '{label}'");
        }
        SnippetCommand::Run { name, args } => {
            let snippet = library
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("no snippet '{name}'"))?;
            let code = snippet.code.clone();
            let label = snippet.name.clone();
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir()
                .join(format!("riglol-snippet-{}-{unique}.py", std::process::id()));
            std::fs::write(&path, code)?;
            vlog!(1, "running snippet '{}' as {}", label, path.display());
            let result = run_script(&path, &args);
            let _ = std::fs::remove_file(&path);
            result?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// driver
// ---------------------------------------------------------------------------

fn cmd_driver(args: DriverArgs) -> anyhow::Result<()> {
    let mut session = open_session(
        &args.address,
        select_transport(&args.address, args.raw, args.usb, args.hislip),
        args.port,
        args.timeout,
    )?;
    let idn = session.identify()?;
    let database = omariglol_core::ProfileDatabase::open_default()?;
    let driver = InstrumentDriver::from_idn_with_database(&idn, &database);

    if args.json {
        println!("{}", serde_json::to_string_pretty(&driver)?);
        return Ok(());
    }

    println!("instrument: {idn}");
    println!("type:       {}", driver.instrument_type.label());
    if let Some(profile) = &driver.profile {
        println!("profile:    {profile}");
    }
    if let Some(screenshot) = &driver.screenshot_profile {
        println!("screenshot: {screenshot}");
    }
    println!();

    let rows: Vec<Vec<String>> = driver
        .commands
        .iter()
        .map(|command| {
            vec![
                command.group.clone(),
                command.name.clone(),
                command.scpi.clone(),
                if command.query { "query" } else { "write" }.to_string(),
                command.description.clone(),
            ]
        })
        .collect();
    print_table(&["GROUP", "NAME", "SCPI", "KIND", "DESCRIPTION"], &rows);
    Ok(())
}

// ---------------------------------------------------------------------------
// workspace
// ---------------------------------------------------------------------------

/// The directory workspaces are persisted to, matching the desktop app.
fn workspace_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("omariglol")
            .join("workspaces");
    }
    PathBuf::from("omariglol-workspaces")
}

/// The snapshot root: `~/Documents/omariglol`.
fn snapshot_root() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join("Documents").join("omariglol");
    }
    PathBuf::from("omariglol-snapshots")
}

/// A filesystem-safe timestamp for the "measure all" snapshot folder.
fn snapshot_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    secs.to_string()
}

/// A millisecond timestamp for individual snapshot files.
///
/// Milliseconds keep several instruments captured in one script run from
/// overwriting each other.
fn snapshot_file_timestamp() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    millis.to_string()
}

/// Strip characters that would make an instrument label unsafe as a filename.
fn safe_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "instrument".to_string()
    } else {
        trimmed
    }
}

/// Escape a value for a CSV cell.
fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Write detected measurements as a one-row CSV, with the timestamp as the
/// first column and each measurement mnemonic as a column name.
fn write_measurement_csv(
    path: &Path,
    timestamp: &str,
    measurements: &[measure::DetectedMeasurement],
) -> std::io::Result<()> {
    let mut out = String::from("timestamp");
    for measurement in measurements {
        out.push(',');
        out.push_str(&csv_escape(&measurement.abbreviation));
    }
    out.push('\n');
    out.push_str(timestamp);
    for measurement in measurements {
        out.push(',');
        out.push_str(&csv_escape(&measurement.value));
    }
    out.push('\n');
    std::fs::write(path, out)
}

/// Capture a screenshot and a measurement CSV for every workspace instrument.
///
/// Measurements are collected first over a transport opened through
/// [`screenshot::open_default_transport`], which probes the vendor raw SCPI
/// ports — raw TCP is the fastest way to pull the image. That session is then
/// closed and the image is captured over a *fresh* connection.
///
/// The two sessions are kept separate on purpose: a measurement query can time
/// out while the instrument still answers late (e.g. an unavailable reading is
/// sent after the read deadline). That stale reply stays buffered on the socket
/// and the next read returns it, so reusing one connection for the binary image
/// read writes a measurement value (a few text bytes) as the PNG — the
/// "empty black snapshot" bug.
///
/// Each pair is named `<instrument>-<timestamp>.<ext>` and
/// `<instrument>-<timestamp>.csv`, so a multi-device run keeps every reading
/// distinguishable within the shared folder. Failures are reported on stderr
/// and never abort the loop.
fn capture_workspace_snapshots(workspace: &Workspace, dir: &Path) {
    if workspace.instruments.is_empty() {
        return;
    }
    if let Err(err) = std::fs::create_dir_all(dir) {
        eprintln!("snapshot: cannot create {}: {err}", dir.display());
        return;
    }

    for instrument in &workspace.instruments {
        let label = safe_component(&instrument.label());
        let timeout = instrument.config.timeout();

        let mut transport = match screenshot::open_transport_for_device(
            &instrument.device,
            instrument.config.transport,
            instrument.config.port,
            timeout,
        ) {
            Ok(transport) => transport,
            Err(err) => {
                eprintln!("snapshot: {}: {err}", instrument.label());
                continue;
            }
        };

        let idn = match transport.query("*IDN?") {
            Ok(raw) => String::from_utf8_lossy(&raw).trim().to_string(),
            Err(err) => {
                eprintln!("snapshot: {}: {err}", instrument.label());
                continue;
            }
        };

        let measurements = measure::collect_measurements(transport.as_mut(), &idn);

        // Close the measurement session before reading the image. Dropping the
        // transport also discards any late measurement reply still buffered on
        // the socket, which would otherwise be mistaken for the image block.
        drop(transport);

        let shot = match screenshot::capture_from_device(
            &instrument.device,
            instrument.config.transport,
            instrument.config.port,
            timeout,
            None,
        ) {
            Ok(shot) => shot,
            Err(err) => {
                eprintln!("snapshot: {}: {err}", instrument.label());
                continue;
            }
        };

        let timestamp = snapshot_file_timestamp();
        let stem = format!("{label}-{timestamp}");

        let image_path = dir.join(format!("{stem}.{}", shot.format.extension()));
        match std::fs::write(&image_path, &shot.data) {
            Ok(()) => eprintln!("snapshot: wrote {}", image_path.display()),
            Err(err) => eprintln!("snapshot: {}: {err}", image_path.display()),
        }

        let csv_path = dir.join(format!("{stem}.csv"));
        match write_measurement_csv(&csv_path, &timestamp, &measurements) {
            Ok(()) => eprintln!(
                "snapshot: wrote {} ({} measurement(s))",
                csv_path.display(),
                measurements.len()
            ),
            Err(err) => eprintln!("snapshot: {}: {err}", csv_path.display()),
        }
    }
}

/// Snapshot the active workspace into a folder named after the script.
///
/// `riglol run` is the "script is loaded" branch of the panel trigger, so its
/// captures are grouped under the script's stem rather than a timestamp.
fn snapshot_after_script(script: &Path) {
    let mut manager = WorkspaceManager::with_dir(workspace_dir());
    if manager.load_all().is_err() {
        return;
    }
    let Some(workspace) = manager.active() else {
        return;
    };

    let name = script
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("script");
    let dir = snapshot_root().join(safe_component(name));
    capture_workspace_snapshots(workspace, &dir);
}

/// Resolve a workspace by name or id, defaulting to the active one.
fn resolve_workspace_id(
    manager: &WorkspaceManager,
    name: Option<&str>,
    dir: &Path,
) -> anyhow::Result<WorkspaceId> {
    match name {
        Some(name) => {
            let matches: Vec<&Workspace> = manager
                .list()
                .iter()
                .filter(|workspace| workspace.name == name || workspace.id.as_str() == name)
                .collect();
            match matches.as_slice() {
                [] => Err(anyhow::anyhow!(
                    "no workspace '{name}' in {}",
                    dir.display()
                )),
                [workspace] => Ok(workspace.id.clone()),
                // Two workspaces may share a display name; picking the first
                // would silently operate on the wrong one.
                many => {
                    let ids: Vec<String> = many
                        .iter()
                        .map(|workspace| workspace.id.to_string())
                        .collect();
                    Err(anyhow::anyhow!(
                        "workspace name '{name}' is ambiguous ({} matches); use one of the ids: {}",
                        many.len(),
                        ids.join(", ")
                    ))
                }
            }
        }
        None => manager.active_id().cloned().ok_or_else(|| {
            anyhow::anyhow!(
                "no active workspace in {}; create one with `riglol workspace create <name>`",
                dir.display()
            )
        }),
    }
}

/// Ask before a destructive workspace command.
///
/// A terminal gets a y/N prompt; a script must pass `--yes`, so piped stdin can
/// never answer by accident.
fn confirm_destructive(what: &str, yes: bool) -> anyhow::Result<()> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("refusing to {what} without --yes (no terminal to confirm on)");
    }
    eprint!("{what}? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        anyhow::bail!("aborted")
    }
}

fn cmd_workspace(args: WorkspaceArgs) -> anyhow::Result<()> {
    let dir = workspace_dir();
    let mut manager = WorkspaceManager::with_dir(&dir);
    manager.load_all()?;

    match args.command {
        WorkspaceCommand::List { json } => {
            if json {
                let items: Vec<serde_json::Value> = manager
                    .list()
                    .iter()
                    .map(|workspace| {
                        serde_json::json!({
                            "id": workspace.id.to_string(),
                            "name": workspace.name,
                            "instruments": workspace.instruments.len(),
                            "connected": workspace.connected_count(),
                            "active": manager.active_id() == Some(&workspace.id),
                            "modified_ms": workspace.modified_ms,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
                return Ok(());
            }
            if manager.list().is_empty() {
                println!("No workspaces in {}.", dir.display());
                return Ok(());
            }
            let active = manager.active_id().cloned();
            let rows: Vec<Vec<String>> = manager
                .list()
                .iter()
                .map(|workspace| {
                    vec![
                        if active.as_ref() == Some(&workspace.id) {
                            "*".to_string()
                        } else {
                            String::new()
                        },
                        workspace.id.to_string(),
                        workspace.name.clone(),
                        workspace.instruments.len().to_string(),
                        workspace.connected_count().to_string(),
                    ]
                })
                .collect();
            print_table(&["ACTIVE", "ID", "NAME", "INSTRUMENTS", "CONNECTED"], &rows);
        }
        WorkspaceCommand::Create { name } => {
            let id = manager.create(name)?;
            manager.save(&id)?;
            println!("created {id} in {}", dir.display());
        }
        WorkspaceCommand::Show { name, json } => {
            let id = resolve_workspace_id(&manager, name.as_deref(), &dir)?;
            let workspace = manager
                .get(&id)
                .ok_or_else(|| anyhow::anyhow!("no workspace '{id}' in {}", dir.display()))?;
            if json {
                println!("{}", serde_json::to_string_pretty(workspace)?);
                return Ok(());
            }
            let active = manager.active_id() == Some(&workspace.id);
            println!(
                "workspace: {} ({}){}",
                workspace.name,
                workspace.id,
                if active { " [active]" } else { "" }
            );
            println!("instruments: {}", workspace.instruments.len());
            if !workspace.instruments.is_empty() {
                let rows: Vec<Vec<String>> = workspace
                    .instruments
                    .iter()
                    .map(|instrument| {
                        vec![
                            instrument.id.to_string(),
                            instrument.label(),
                            instrument.state.to_string(),
                            instrument.idn.clone().unwrap_or_else(|| "-".to_string()),
                        ]
                    })
                    .collect();
                print_table(&["ID", "LABEL", "STATE", "IDN"], &rows);
            }
            println!("presets: {}", workspace.presets.len());
            println!("rules: {}", workspace.rules.len());
            println!("triggers: {}", workspace.triggers.len());
            println!("timeline events: {}", workspace.timeline.len());
        }
        WorkspaceCommand::Use { name } => {
            let id = resolve_workspace_id(&manager, Some(&name), &dir)?;
            manager.open(&id);
            let workspace = manager.get(&id).expect("resolved above");
            println!("active workspace: {} ({})", workspace.name, workspace.id);
        }
        WorkspaceCommand::Add {
            address,
            raw,
            usb,
            hislip,
            port,
            timeout,
            workspace,
        } => {
            let id = resolve_workspace_id(&manager, workspace.as_deref(), &dir)?;
            let transport = select_transport(&address, raw, usb, hislip);
            let mut device = Device::from_address(&address, transport)?;
            match transport {
                Transport::Vxi11 => device.vxi11_port = port,
                Transport::Raw => device.raw_port = port,
                Transport::HiSlip | Transport::Usb => {}
            }
            let target = manager.get_mut(&id).expect("resolved above");
            let instrument_id =
                target.add_instrument_configured(device, transport, port, timeout)?;
            let name = target.name.clone();
            manager.save(&id)?;
            println!("added {instrument_id} to '{name}'");
        }
        WorkspaceCommand::Remove {
            instrument,
            yes,
            workspace,
        } => {
            let id = resolve_workspace_id(&manager, workspace.as_deref(), &dir)?;
            let target = manager.get_mut(&id).expect("resolved above");
            let instrument_id = target
                .instruments
                .iter()
                .find(|candidate| {
                    candidate.id.as_str() == instrument
                        || candidate.label() == instrument
                        || candidate.device.display_address() == instrument
                })
                .map(|candidate| candidate.id.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no instrument '{instrument}' in workspace '{}'",
                        target.name
                    )
                })?;
            let name = target.name.clone();
            confirm_destructive(&format!("remove {instrument_id} from '{name}'"), yes)?;
            target.remove_instrument(&instrument_id);
            manager.save(&id)?;
            println!("removed {instrument_id} from '{name}'");
        }
        WorkspaceCommand::Edit {
            instrument,
            label,
            vxi11,
            raw,
            usb,
            hislip,
            port,
            clear_port,
            timeout,
            workspace,
        } => {
            if label.is_none()
                && !vxi11
                && !raw
                && !usb
                && !hislip
                && port.is_none()
                && !clear_port
                && timeout.is_none()
            {
                anyhow::bail!(
                    "nothing to change; pass --label, --vxi11/--raw/--hislip/--usb, --port, --clear-port or --timeout"
                );
            }
            let id = resolve_workspace_id(&manager, workspace.as_deref(), &dir)?;
            let target = manager.get_mut(&id).expect("resolved above");
            let instrument_id = target
                .instruments
                .iter()
                .find(|candidate| {
                    candidate.id.as_str() == instrument
                        || candidate.label() == instrument
                        || candidate.device.display_address() == instrument
                })
                .map(|candidate| candidate.id.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no instrument '{instrument}' in workspace '{}'",
                        target.name
                    )
                })?;
            let transport = if vxi11 {
                Some(Transport::Vxi11)
            } else if hislip {
                Some(Transport::HiSlip)
            } else if raw {
                Some(Transport::Raw)
            } else if usb {
                Some(Transport::Usb)
            } else {
                None
            };
            let update = InstrumentUpdate {
                label: label.map(|label| {
                    if label.trim().is_empty() {
                        None
                    } else {
                        Some(label)
                    }
                }),
                transport,
                port,
                clear_port,
                timeout_secs: timeout,
            };
            let name = target.name.clone();
            let new_id = target
                .update_instrument(&instrument_id, &update)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "could not update '{instrument}' (unknown instrument, an id collision, or a transport the device does not support)"
                    )
                })?;
            manager.save(&id)?;
            println!("updated {new_id} in '{name}'");
        }
        WorkspaceCommand::Rename { name, new_name } => {
            let id = resolve_workspace_id(&manager, Some(&name), &dir)?;
            let new_name = new_name.trim().to_string();
            if new_name.is_empty() {
                anyhow::bail!("workspace name cannot be empty");
            }
            if manager
                .list()
                .iter()
                .any(|workspace| workspace.id != id && workspace.name == new_name)
            {
                anyhow::bail!("a workspace named '{new_name}' already exists");
            }
            let target = manager.get_mut(&id).expect("resolved above");
            let old_name = target.name.clone();
            target.name = new_name.clone();
            target.touch();
            manager.save(&id)?;
            println!("renamed '{old_name}' to '{new_name}'");
        }
        WorkspaceCommand::Delete { name, yes } => {
            let id = resolve_workspace_id(&manager, Some(&name), &dir)?;
            let label = manager
                .get(&id)
                .map(|workspace| workspace.name.clone())
                .unwrap_or_else(|| id.to_string());
            confirm_destructive(&format!("delete workspace '{label}' ({id})"), yes)?;
            if !manager.delete(&id) {
                anyhow::bail!("no workspace '{name}' in {}", dir.display());
            }
            println!("deleted '{label}' ({id})");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// measure
// ---------------------------------------------------------------------------

/// Measure every instrument in a workspace at once.
///
/// The fan-out lives in `omariglol-core` so the CLI, the desktop app and the
/// Omarchy shell plugin share one implementation. See
/// `plans/omarchy-integration.md` §3.
/// Narrow a workspace to one instrument, selected by id, label or address.
fn select_instruments(workspace: &Workspace, selector: &str) -> anyhow::Result<Workspace> {
    let mut filtered = workspace.clone();
    filtered.instruments.retain(|instrument| {
        instrument.id.as_str() == selector
            || instrument.label() == selector
            || instrument.device.display_address() == selector
    });
    if filtered.instruments.is_empty() {
        anyhow::bail!(
            "no instrument '{selector}' in workspace '{}'",
            workspace.name
        );
    }
    Ok(filtered)
}

fn cmd_measure(args: MeasureArgs) -> anyhow::Result<()> {
    let dir = workspace_dir();
    let mut manager = WorkspaceManager::with_dir(&dir);
    manager.load_all()?;

    let workspace = match &args.workspace {
        Some(name) => manager
            .list()
            .iter()
            .find(|workspace| &workspace.name == name || workspace.id.as_str() == name)
            .ok_or_else(|| anyhow::anyhow!("no workspace '{name}' in {}", dir.display()))?,
        None => manager.active().ok_or_else(|| {
            anyhow::anyhow!(
                "no workspace in {}; create one with `riglol workspace create <name>`",
                dir.display()
            )
        })?,
    };

    if workspace.instruments.is_empty() {
        anyhow::bail!("workspace '{}' has no instruments", workspace.name);
    }

    // Narrowing clones the workspace; the manager's copy is only read.
    let narrowed;
    let workspace = match &args.instrument {
        Some(selector) => {
            narrowed = select_instruments(workspace, selector)?;
            &narrowed
        }
        None => workspace,
    };

    vlog!(
        1,
        "measuring {} instrument(s) in '{}'",
        workspace.instruments.len(),
        workspace.name
    );
    let report = measure::measure_workspace(workspace, args.command.as_deref());

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_measure_table(&report);
    }

    // Snapshot every instrument after measuring. The panel runs with `--json`,
    // so progress goes to stderr and never corrupts the JSON on stdout.
    let dir = snapshot_root().join(snapshot_timestamp());
    capture_workspace_snapshots(workspace, &dir);

    // A report where nothing answered is a failure for a script or CI, even
    // though the command itself completed.
    if report.measured() > 0 && report.succeeded() == 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// Render a measure report as a table plus a one-line summary.
fn print_measure_table(report: &measure::MeasureReport) {
    let rows: Vec<Vec<String>> = report
        .results
        .iter()
        .map(|result| {
            let value = match (&result.value, &result.error) {
                (_, Some(error)) => format!("! {error}"),
                (Some(value), None) => value.clone(),
                (None, None) => "-".to_string(),
            };
            vec![
                result.label.clone(),
                result.instrument_type.label().to_string(),
                result.command.clone(),
                value,
                format!("{:.1} ms", result.elapsed_ms),
            ]
        })
        .collect();
    print_table(&["INSTRUMENT", "TYPE", "COMMAND", "VALUE", "TIME"], &rows);
    println!(
        "\n{} measured, {} ok, {} failed in {:.0} ms",
        report.measured(),
        report.succeeded(),
        report.failed(),
        report.elapsed_ms
    );
}

// ---------------------------------------------------------------------------
// autoscale
// ---------------------------------------------------------------------------

/// Autoscale every instrument in a workspace that supports it.
fn cmd_autoscale(args: AutoscaleArgs) -> anyhow::Result<()> {
    let dir = workspace_dir();
    let mut manager = WorkspaceManager::with_dir(&dir);
    manager.load_all()?;

    let workspace = match &args.workspace {
        Some(name) => manager
            .list()
            .iter()
            .find(|workspace| &workspace.name == name || workspace.id.as_str() == name)
            .ok_or_else(|| anyhow::anyhow!("no workspace '{name}' in {}", dir.display()))?,
        None => manager.active().ok_or_else(|| {
            anyhow::anyhow!(
                "no workspace in {}; create one with `riglol workspace create <name>`",
                dir.display()
            )
        })?,
    };

    if workspace.instruments.is_empty() {
        anyhow::bail!("workspace '{}' has no instruments", workspace.name);
    }

    vlog!(
        1,
        "autoscaling {} instrument(s) in '{}'",
        workspace.instruments.len(),
        workspace.name
    );
    let report = autoscale::autoscale_workspace(workspace);

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_autoscale_table(&report);
    }

    // Every instrument that was attempted failed: signal it to the caller.
    if !report.results.is_empty() && report.failed() == report.results.len() {
        std::process::exit(1);
    }
    Ok(())
}

/// Render an autoscale report as a table plus a one-line summary.
fn print_autoscale_table(report: &autoscale::AutoscaleReport) {
    let rows: Vec<Vec<String>> = report
        .results
        .iter()
        .map(|result| {
            let status = match (&result.error, result.executed) {
                (Some(error), _) => format!("! {error}"),
                (None, true) => "autoscaled".to_string(),
                (None, false) => "not supported".to_string(),
            };
            vec![
                result.label.clone(),
                result.instrument_type.label().to_string(),
                status,
                format!("{:.1} ms", result.elapsed_ms),
            ]
        })
        .collect();
    print_table(&["INSTRUMENT", "TYPE", "STATUS", "TIME"], &rows);
    println!(
        "\n{} autoscaled, {} skipped, {} failed in {:.0} ms",
        report.executed(),
        report.skipped(),
        report.failed(),
        report.elapsed_ms
    );
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command, UsbCommand, is_query, select_instruments, select_transport};
    use clap::Parser;
    use omariglol_core::device::{Device, Transport};
    use omariglol_core::workspace::Workspace;

    #[test]
    fn test_usb_watch_args_parse() {
        let cli = Cli::try_parse_from([
            "riglol",
            "usb",
            "watch",
            "--interval-ms",
            "100",
            "--count",
            "2",
            "--json",
        ])
        .expect("watch args parse");
        let Command::Usb(args) = cli.command else {
            panic!("expected the usb command");
        };
        let UsbCommand::Watch {
            interval_ms,
            count,
            json,
        } = args.command
        else {
            panic!("expected the watch subcommand");
        };
        assert_eq!(interval_ms, 100);
        assert_eq!(count, 2);
        assert!(json);
    }

    #[cfg(unix)]
    #[test]
    fn test_daemon_args_parse() {
        let cli = Cli::try_parse_from([
            "riglol",
            "daemon",
            "--socket",
            "/tmp/riglol.sock",
            "scpi",
            "--raw",
            "192.168.1.50",
            "*IDN?",
            ":RUN",
        ])
        .expect("daemon args parse");
        let Command::Daemon(args) = cli.command else {
            panic!("expected the daemon command");
        };
        assert_eq!(
            args.socket.as_deref(),
            Some(std::path::Path::new("/tmp/riglol.sock"))
        );
        let super::DaemonCommand::Scpi {
            address,
            commands,
            raw,
            usb,
            ..
        } = args.command
        else {
            panic!("expected the daemon scpi subcommand");
        };
        assert_eq!(address, "192.168.1.50");
        assert_eq!(commands, vec!["*IDN?", ":RUN"]);
        assert!(raw);
        assert!(!usb);
    }

    #[test]
    fn test_profile_args_parse() {
        let cli = Cli::try_parse_from(["riglol", "profile", "show", "Acme", "--json"])
            .expect("profile args parse");
        let Command::Profile(args) = cli.command else {
            panic!("expected the profile command");
        };
        let super::ProfileAction::Show { name, json } = args.command else {
            panic!("expected the show subcommand");
        };
        assert_eq!(name, "Acme");
        assert!(json);
    }

    #[test]
    fn test_select_instruments_narrows_by_address_and_rejects_unknown() {
        let mut workspace = Workspace::new("Bench");
        workspace.add_instrument(Device::manual("192.168.1.50".parse().unwrap()));
        workspace.add_instrument(Device::manual("192.168.1.51".parse().unwrap()));

        let one = select_instruments(&workspace, "192.168.1.51").unwrap();
        assert_eq!(one.instruments.len(), 1);
        assert_eq!(one.instruments[0].device.display_address(), "192.168.1.51");

        assert!(select_instruments(&workspace, "192.168.1.99").is_err());
    }

    #[test]
    fn test_usb_prefix_selects_usb_transport() {
        assert_eq!(
            select_transport("usb:0x1AB1:0x04CE", false, false, false),
            Transport::Usb
        );
        assert_eq!(
            select_transport("192.168.1.50", false, false, false),
            Transport::Vxi11
        );
        assert_eq!(
            select_transport("192.168.1.50", true, false, false),
            Transport::Raw
        );
        assert_eq!(
            select_transport("192.168.1.50", false, false, true),
            Transport::HiSlip
        );
        // An explicit raw request still wins over the prefix.
        assert_eq!(
            select_transport("usb:0x1AB1:0x04CE", true, false, false),
            Transport::Raw
        );
    }

    #[test]
    fn test_query_detection_plain() {
        assert!(is_query("*IDN?"));
        assert!(is_query(":CHAN1:SCAL?"));
    }

    #[test]
    fn test_query_detection_with_parameter() {
        assert!(is_query(":MEAS:VPP? CHAN1"));
        assert!(is_query(":MEAS:FREQ? CHAN1"));
    }

    #[test]
    fn test_query_detection_compound() {
        assert!(is_query(":CHAN1:SCAL?;:CHAN2:SCAL?"));
        assert!(is_query(":CHAN1:DISP ON;:CHAN1:SCAL?"));
    }

    #[test]
    fn test_write_detection() {
        assert!(!is_query(":RUN"));
        assert!(!is_query(":CHAN1:DISP ON"));
        assert!(!is_query(":CHAN1:LABEL 'READY?'"));
    }
}
