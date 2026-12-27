//! The clap command tree. It mirrors `src/cli.ts` and `src/commands/**`: the same command
//! names, aliases, positional arguments, option flags, defaults and help strings.

use clap::{Args, CommandFactory, Parser, Subcommand};

use crate::config::DEFAULT_CURVE;

/// The npm package version (see `build.rs`).
pub const VERSION: &str = env!("AMARAN_CLI_VERSION");

const BACKEND_HELP: &str = "Light backend: ble (default) or desktop; websocket is an alias";
const URL_HELP: &str = "Backend URL (BLE HTTP or Desktop WebSocket)";
const CURVE_HELP: &str = "Curve type (hann, wider-middle-small, wider-middle-medium, wider-middle-large, cie-daylight, sun-altitude, perez-daylight, physics, blackbody, hazy)";

#[derive(Parser, Debug)]
#[command(
    name = "amaran-cli",
    about = "Control Aputure Amaran lights through Amaran Desktop or the verified local Bluetooth Mesh daemon, with circadian automation.",
    disable_version_flag = true,
    disable_help_subcommand = false,
    args_override_self = true
)]
pub struct Cli {
    /// output the current version
    #[arg(short = 'v', long = "version", global = true)]
    pub version: bool,

    /// Internal flag for being run from background service
    #[arg(long = "service-mode", global = true)]
    pub service_mode: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

/// `addStandardOptions`.
#[derive(Args, Debug, Clone, Default)]
pub struct StdOpts {
    #[arg(short = 'b', long, value_name = "backend", help = BACKEND_HELP, allow_hyphen_values = true)]
    pub backend: Option<String>,
    #[arg(short = 'u', long, value_name = "url", help = URL_HELP, allow_hyphen_values = true)]
    pub url: Option<String>,
    /// Client ID
    #[arg(
        short = 'c',
        long = "client-id",
        value_name = "id",
        allow_hyphen_values = true
    )]
    pub client_id: Option<String>,
    /// Enable debug mode
    #[arg(short = 'd', long)]
    pub debug: bool,
    /// Print machine-readable JSON output where supported
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Set CCT for lights (or specific device) based on current location and time (geoip)
    #[command(name = "auto-cct")]
    AutoCct(AutoCctArgs),
    /// Direct Bluetooth Mesh setup and verified local daemon
    Ble {
        #[command(subcommand)]
        command: BleCommand,
    },
    #[command(
        about = r#"Set or get color temperature in Kelvin (1000-20000). Omit device or use "all" for all lights."#
    )]
    Cct(CctArgs),
    #[command(
        about = r##"Set or get color by name or hex code (e.g., "red", "#ff0000"). Omit device or use "all" for all lights."##
    )]
    Color(ColorArgs),
    /// Generate shell completion scripts (bash, zsh, fish, elvish, powershell)
    Completions {
        /// Target shell
        shell: clap_complete::Shell,
    },
    /// Configure light backend and other settings
    Config(ConfigArgs),
    /// Amaran Desktop compatibility and vendor lifecycle commands
    Desktop {
        #[command(subcommand)]
        command: DesktopCommand,
    },
    /// Native lighting effects (flashing effects should be used cautiously)
    Effect {
        #[command(subcommand)]
        command: EffectCommand,
    },
    /// Native fan profiles and thermal telemetry for fixtures, groups or all
    Fan {
        #[command(subcommand)]
        command: FanCommand,
    },
    /// Manage device groups
    Group {
        #[command(subcommand)]
        command: GroupCommand,
    },
    #[command(
        about = r#"Set or get HSI color (hue: 0-360, saturation: 0-100, intensity: 0-100). Omit device or use "all" for all lights."#
    )]
    Hsi(HsiArgs),
    /// Get detailed device info
    Info(DeviceArgs),
    #[command(
        about = r#"Set or get light intensity (0-100). Omit device or use "all" for all lights."#
    )]
    Intensity(IntensityArgs),
    /// List all available lights
    #[command(visible_alias = "ls")]
    List(StdOnly),
    /// Turn a light off or get status (or all lights if no device specified)
    Off(PowerArgs),
    /// Turn a light on or get status (or all lights if no device specified)
    On(PowerArgs),
    /// Manage and recall presets
    Preset {
        #[command(subcommand)]
        command: PresetCommand,
    },
    /// Manage quickshots
    Quickshot {
        #[command(subcommand)]
        command: QuickshotCommand,
    },
    /// Manage scenes
    Scene {
        #[command(subcommand)]
        command: SceneCommand,
    },
    /// Commands for viewing and simulating light schedules
    Schedule {
        #[command(subcommand)]
        command: ScheduleCommand,
    },
    /// Manage auto-cct circadian lighting background service
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    #[command(about = "Get the current status of light(s). Omit device to show all.")]
    Status(DeviceArgs),
    /// Toggle a light on/off (or all lights if no device specified)
    Toggle(DeviceArgs),
    /// Get current weather for location and its effect on lighting
    Weather(WeatherArgs),
}

#[derive(Args, Debug, Clone)]
pub struct StdOnly {
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone)]
pub struct DeviceArgs {
    pub device: Option<String>,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone)]
pub struct RequiredDevice {
    pub device: String,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone)]
pub struct PowerArgs {
    pub device: Option<String>,
    /// Get current status instead of changing power
    #[arg(short = 'g', long)]
    pub get: bool,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone)]
pub struct IntensityArgs {
    #[arg(allow_negative_numbers = true)]
    pub value: Option<String>,
    pub device: Option<String>,
    /// Get current intensity instead of setting
    #[arg(short = 'g', long)]
    pub get: bool,
    /// Apply a signed brightness change in percentage points, clamped to 0-100
    #[arg(long)]
    pub relative: bool,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone)]
pub struct CctArgs {
    #[arg(allow_negative_numbers = true)]
    pub temperature: Option<String>,
    pub device: Option<String>,
    /// Also set intensity (0-100)
    #[arg(short = 'i', long, value_name = "value", allow_hyphen_values = true)]
    pub intensity: Option<String>,
    /// Get current CCT and intensity instead of setting
    #[arg(short = 'g', long)]
    pub get: bool,
    /// Apply a signed Kelvin change within each fixture range (requires CCT mode)
    #[arg(long)]
    pub relative: bool,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone)]
pub struct HsiArgs {
    #[arg(allow_negative_numbers = true)]
    pub hue: Option<String>,
    #[arg(allow_negative_numbers = true)]
    pub saturation: Option<String>,
    #[arg(allow_negative_numbers = true)]
    pub intensity: Option<String>,
    pub device: Option<String>,
    /// Get current HSI color instead of setting
    #[arg(short = 'g', long)]
    pub get: bool,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone)]
pub struct ColorArgs {
    pub color: Option<String>,
    pub device: Option<String>,
    /// Set intensity (0-100)
    #[arg(short = 'i', long, value_name = "value", allow_hyphen_values = true)]
    pub intensity: Option<String>,
    /// Get current color status
    #[arg(short = 'g', long)]
    pub get: bool,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ConfigArgs {
    /// Default backend: ble or desktop; websocket is a desktop alias
    #[arg(short = 'b', long, value_name = "backend", allow_hyphen_values = true)]
    pub backend: Option<String>,
    /// WebSocket URL (default: ws://localhost:60124)
    #[arg(short = 'u', long, value_name = "url", allow_hyphen_values = true)]
    pub url: Option<String>,
    /// BLE HTTP daemon URL (default: http://localhost:2708)
    #[arg(long = "ble-url", value_name = "url", allow_hyphen_values = true)]
    pub ble_url: Option<String>,
    /// BLE HTTP daemon API key
    #[arg(long = "ble-api-key", value_name = "key", allow_hyphen_values = true)]
    pub ble_api_key: Option<String>,
    /// Client ID (default: amaran-cli)
    #[arg(
        short = 'c',
        long = "client-id",
        value_name = "id",
        allow_hyphen_values = true
    )]
    pub client_id: Option<String>,
    /// Enable debug mode
    #[arg(short = 'd', long, value_name = "boolean", allow_hyphen_values = true)]
    pub debug: Option<String>,
    /// Default latitude for auto-cct (overrides geoip)
    #[arg(long, value_name = "latitude", allow_hyphen_values = true)]
    pub lat: Option<String>,
    /// Default longitude for auto-cct (overrides geoip)
    #[arg(long, value_name = "longitude", allow_hyphen_values = true)]
    pub lon: Option<String>,
    /// Minimum CCT for auto-cct in Kelvin (default: 2000)
    #[arg(long = "cct-min", value_name = "kelvin", allow_hyphen_values = true)]
    pub cct_min: Option<String>,
    /// Maximum CCT for auto-cct in Kelvin (default: 6500)
    #[arg(long = "cct-max", value_name = "kelvin", allow_hyphen_values = true)]
    pub cct_max: Option<String>,
    /// Minimum intensity for auto-cct in percent (default: 5)
    #[arg(
        long = "intensity-min",
        value_name = "percent",
        allow_hyphen_values = true
    )]
    pub intensity_min: Option<String>,
    /// Maximum intensity for auto-cct in percent (default: 100)
    #[arg(
        long = "intensity-max",
        value_name = "percent",
        allow_hyphen_values = true
    )]
    pub intensity_max: Option<String>,
    /// Per-light auto-cct intensity caps (0-100%; 100 removes the cap)
    #[arg(long = "circadian-service-max", value_name = "key=percent", num_args = 1.., action = clap::ArgAction::Append)]
    pub circadian_service_max: Option<Vec<String>>,
    /// Who runs auto-cct: "daemon" (inside the BLE daemon) or "service" (external launchd/systemd timer)
    #[arg(
        long = "circadian-runner",
        value_name = "runner",
        allow_hyphen_values = true
    )]
    pub circadian_runner: Option<String>,
    /// Seconds between daemon circadian runs (10-86400, default: 60)
    #[arg(
        long = "circadian-interval",
        value_name = "seconds",
        allow_hyphen_values = true
    )]
    pub circadian_interval: Option<String>,
    #[arg(long = "default-curve", value_name = "curve", help = CURVE_HELP, allow_hyphen_values = true)]
    pub default_curve: Option<String>,
    /// Automatically start Amaran desktop app on connection failure (default: true)
    #[arg(
        long = "auto-start-app",
        value_name = "boolean",
        allow_hyphen_values = true
    )]
    pub auto_start_app: Option<String>,
    /// Maximum lux number or Kelvin map, e.g. 2700:8000,5600:10000
    #[arg(long = "max-lux", value_name = "value", allow_hyphen_values = true)]
    pub max_lux: Option<String>,
    /// Enable automatic weather fetching for auto-cct (default: false)
    #[arg(long, value_name = "boolean", allow_hyphen_values = true)]
    pub weather: Option<String>,
    /// Show full coordinates and sensitive data
    #[arg(long = "privacy-off")]
    pub privacy_off: bool,
    /// Show current configuration
    #[arg(long)]
    pub show: bool,
    /// Print machine-readable JSON output (with --show)
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum DesktopCommand {
    /// Discover and save the local Amaran Desktop WebSocket endpoint
    Discover {
        /// Enable debug output
        #[arg(short = 'd', long)]
        debug: bool,
    },
    /// Amaran Desktop firmware management
    Firmware {
        #[command(subcommand)]
        command: FirmwareCommand,
    },
}

#[derive(Subcommand, Debug)]
pub enum FirmwareCommand {
    /// Start a vendor firmware update through Amaran Desktop
    Update {
        device: String,
        /// Amaran Desktop WebSocket URL
        #[arg(short = 'u', long, value_name = "url", allow_hyphen_values = true)]
        url: Option<String>,
        /// Client ID
        #[arg(
            short = 'c',
            long = "client-id",
            value_name = "id",
            allow_hyphen_values = true
        )]
        client_id: Option<String>,
        /// Enable debug mode
        #[arg(short = 'd', long)]
        debug: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum EffectCommand {
    /// Set native animation speed (0-10) for lightning, faulty-bulb or pulsing
    #[command(name = "animation-speed")]
    AnimationSpeed(DeviceValue),
    /// Start a native effect with validated effect-specific parameters
    Custom {
        device: String,
        effect_name: String,
        /// Effect parameters: brightness, frequency, speed, trigger, kelvin, gm, palette, hue, saturation
        #[arg(
            long,
            value_name = "json",
            default_value = "{}",
            allow_hyphen_values = true
        )]
        params: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Set effect intensity (legacy API units 0-1000)
    Intensity(DeviceValue),
    /// List native effects; availability varies by fixture
    List(StdOnly),
    /// Start a native effect, optionally setting brightness in percent
    Set {
        device: String,
        effect_type: String,
        /// Brightness 0-100; omitted preserves current output
        #[arg(short = 'i', long, value_name = "percent", allow_hyphen_values = true)]
        intensity: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Set native effect frequency (1-10)
    Speed(DeviceValue),
    /// Restore pre-effect CCT/HSI, brightness and power (BLE)
    Stop(RequiredDevice),
    /// Send one native trigger request; fixture event acknowledgement is unavailable
    #[command(visible_alias = "retrigger")]
    Trigger(RequiredDevice),
}

#[derive(Args, Debug, Clone)]
pub struct DeviceValue {
    pub device: String,
    #[arg(allow_negative_numbers = true)]
    pub value: String,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Subcommand, Debug)]
pub enum FanCommand {
    /// Read fan mode, reported RPM, temperature and protection status; defaults to all
    Info {
        device: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// manual=0, smart=1, max=2, off=3, high=4, medium=5, low=6, silent=7; requires advertised support
    Mode {
        device: String,
        mode: String,
        /// Required for manual mode: integer 0-65535; zero requires LEDs off
        #[arg(long, value_name = "rpm", allow_hyphen_values = true)]
        rpm: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Select manual mode with the requested RPM (0-65535); requires advertised manual support
    Speed {
        device: String,
        #[arg(allow_negative_numbers = true)]
        speed: String,
        #[command(flatten)]
        std: StdOpts,
    },
}

#[derive(Subcommand, Debug)]
pub enum GroupCommand {
    /// Add a device to a group
    Add {
        group_id: String,
        node_id: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Create a new group
    Create {
        name: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Delete a group
    Delete {
        id: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// List all groups
    List(StdOnly),
    /// Enable, sync or disable verified native mesh subscriptions
    Native {
        id: String,
        action: String,
        /// Unused mesh group address (decimal or 0xhex); otherwise allocated
        #[arg(long, value_name = "address", allow_hyphen_values = true)]
        address: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Remove a device from a group
    Remove {
        group_id: String,
        node_id: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Rename a local BLE group without changing membership
    Rename {
        id: String,
        name: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Show local membership and native subscription metadata
    Show {
        id: String,
        #[command(flatten)]
        std: StdOpts,
    },
}

#[derive(Args, Debug, Clone)]
pub struct FadeOpt {
    /// Transition to a steady preset over 0.5-20 seconds
    #[arg(long, value_name = "seconds", allow_hyphen_values = true)]
    pub fade: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum PresetCommand {
    /// Delete a local BLE preset
    Delete {
        id: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// List all available presets
    List(StdOnly),
    /// Recall a preset on a device
    Recall {
        device: String,
        preset_id: String,
        #[command(flatten)]
        fade: FadeOpt,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Save a single-fixture local BLE preset
    Save {
        device: String,
        name: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Set a preset on a device (alias for recall)
    Set {
        device: String,
        preset_id: String,
        #[command(flatten)]
        fade: FadeOpt,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Show the stored fixture, fan and effect state
    Show {
        id: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Replace a local preset with its fixture current state
    Update {
        id: String,
        /// New name
        #[arg(long, value_name = "name", allow_hyphen_values = true)]
        name: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
}

#[derive(Subcommand, Debug)]
pub enum QuickshotCommand {
    /// delete a local BLE quickshot
    Delete {
        #[arg(value_name = "name-or-id")]
        value: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// List all available quickshots
    List(StdOnly),
    /// save a local BLE quickshot
    Save {
        #[arg(value_name = "name-or-id")]
        value: String,
        /// Comma-separated fixture keys/group IDs; defaults to all
        #[arg(long, value_name = "keys", allow_hyphen_values = true)]
        targets: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Apply a quickshot
    Set {
        id: String,
        /// Transition to a steady quickshot over 0.5-20 seconds
        #[arg(long, value_name = "seconds", allow_hyphen_values = true)]
        fade: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Show every stored fixture, fan and effect state
    Show {
        id: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Replace a local quickshot with current fixture states
    Update {
        id: String,
        /// New name
        #[arg(long, value_name = "name", allow_hyphen_values = true)]
        name: Option<String>,
        /// Replace with these fixture keys/group IDs
        #[arg(long, value_name = "keys", allow_hyphen_values = true)]
        targets: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
}

#[derive(Subcommand, Debug)]
pub enum SceneCommand {
    /// Delete a scene
    Delete {
        id: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// List all saved scenes
    List(StdOnly),
    /// Recall a saved scene
    Recall {
        id: String,
        /// Crossfade to a steady local BLE scene
        #[arg(long, value_name = "seconds", allow_hyphen_values = true)]
        fade: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Save current state as a scene
    Save {
        name: String,
        /// Comma-separated fixture keys/group IDs; defaults to all
        #[arg(long, value_name = "keys", allow_hyphen_values = true)]
        targets: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Show every stored fixture, fan and effect state
    Show {
        id: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Update a scene
    Update {
        id: String,
        /// New name for the scene
        #[arg(short = 'n', long, value_name = "name", allow_hyphen_values = true)]
        name: Option<String>,
        /// Replace with these fixture keys/group IDs
        #[arg(long, value_name = "keys", allow_hyphen_values = true)]
        targets: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
}

/// Options shared by the daemon-run lighting programs (`common()` in program.ts).
#[derive(Args, Debug, Clone)]
pub struct ProgramOpts {
    /// Comma-separated fixture keys/group IDs or all
    #[arg(long, value_name = "keys", allow_hyphen_values = true)]
    pub targets: Option<String>,
    /// Return the daemon-owned job ID without waiting
    #[arg(long)]
    pub background: bool,
    /// Keep final settings instead of restoring the initial state
    #[arg(long = "no-restore")]
    pub no_restore: bool,
    #[command(flatten)]
    pub std: StdOpts,
}

#[derive(Args, Debug, Clone)]
pub struct MediaOpts {
    /// Maximum run duration, 1-1200 seconds
    #[arg(
        long,
        value_name = "seconds",
        default_value = "30",
        allow_hyphen_values = true
    )]
    pub seconds: String,
    /// Maximum brightness
    #[arg(
        long,
        value_name = "percent",
        default_value = "100",
        allow_hyphen_values = true
    )]
    pub max: String,
    /// Audio sensitivity
    #[arg(
        long,
        value_name = "gain",
        default_value = "3",
        allow_hyphen_values = true
    )]
    pub gain: String,
}

#[derive(Subcommand, Debug)]
pub enum BleCommand {
    /// Drive brightness from a local audio file, without uploading audio
    Audio {
        file: String,
        #[command(flatten)]
        media: MediaOpts,
        #[command(flatten)]
        program: ProgramOpts,
    },
    /// Print or open the local direct-BLE web dashboard
    Dashboard {
        /// Open the dashboard in the default browser
        #[arg(long)]
        open: bool,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Host-paced 0.5-20s brightness fade; preserves power state and verifies endpoints
    Fade {
        #[arg(allow_negative_numbers = true)]
        brightness: String,
        #[arg(allow_negative_numbers = true)]
        seconds: String,
        /// Comma-separated fixture keys or all
        #[arg(
            long,
            value_name = "keys",
            default_value = "all",
            allow_hyphen_values = true
        )]
        targets: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Prevalidated group control; explicit broadcast reaches the entire provisioned mesh
    Batch {
        action: String,
        /// Comma-separated fixture keys or all
        #[arg(
            long,
            value_name = "keys",
            default_value = "all",
            allow_hyphen_values = true
        )]
        targets: String,
        /// Action arguments; brightness is percent
        #[arg(
            long,
            value_name = "json",
            default_value = "{}",
            allow_hyphen_values = true
        )]
        args: String,
        /// Use mesh-wide broadcast instead of burst unicast
        #[arg(long)]
        broadcast: bool,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Mark a fixture disconnected (away) so polling, circadian and bulk commands skip it
    Disconnect {
        /// Fixture key or name
        device: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// 150c CCT tint: -100 magenta to +100 green, steps of 10
    Gm {
        device: String,
        #[arg(allow_negative_numbers = true)]
        value: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Show daemon connectivity, feature flags and fixture capabilities
    Health(StdOnly),
    /// Wait until the BLE daemon has an authenticated mesh proxy connection
    #[command(name = "wait-ready")]
    WaitReady {
        /// Maximum wait in seconds (0-60)
        #[arg(long, value_name = "seconds", default_value = "30")]
        timeout: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Run one immediate circadian calculation and update cycle inside the daemon
    #[command(name = "circadian-tick")]
    CircadianTick(StdOnly),
    /// Import a private lights.json from the previous BLE project (once)
    Import {
        config: String,
        /// Dedicated unused controller unicast address (never the desktop source)
        #[arg(
            long,
            value_name = "address",
            default_value = "32766",
            allow_hyphen_values = true
        )]
        source: String,
    },
    /// Preview or import Desktop effect presets, quickshots, and workspace groups; never applies lighting
    #[command(name = "import-desktop")]
    ImportDesktop {
        database: String,
        /// Apply the validated import plan
        #[arg(long)]
        apply: bool,
        /// Allow replacement of previously imported records
        #[arg(long)]
        replace: bool,
        /// Explicitly import valid entries despite reported unsupported records
        #[arg(long = "allow-partial")]
        allow_partial: bool,
        /// Imported record name prefix
        #[arg(
            long,
            value_name = "prefix",
            default_value = "Desktop",
            allow_hyphen_values = true
        )]
        prefix: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Read native firmware/protocol identifiers and reported product capabilities
    Info(DeviceArgs),
    /// List, inspect or stop a running lighting program
    Jobs {
        action: String,
        id: Option<String>,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Native mesh configuration (no OTA or key rotation)
    Mesh {
        #[command(subcommand)]
        command: MeshCommand,
    },
    /// Bridge the local BLE daemon to MQTT with Home Assistant autodiscovery
    Mqtt {
        /// MQTT broker host[:port] or mqtt(s):// URL (or AMARAN_MQTT_BROKER)
        #[arg(long, value_name = "broker")]
        broker: Option<String>,
        /// MQTT username (or AMARAN_MQTT_USERNAME)
        #[arg(long, value_name = "user")]
        username: Option<String>,
        /// MQTT password (or AMARAN_MQTT_PASSWORD)
        #[arg(long, value_name = "pass")]
        password: Option<String>,
        /// MQTT client ID
        #[arg(long = "mqtt-client-id", default_value = "amaran-cli")]
        mqtt_client_id: String,
        /// Base MQTT topic prefix
        #[arg(long = "topic-prefix", default_value = "amaran")]
        topic_prefix: String,
        /// Home Assistant MQTT discovery prefix
        #[arg(long = "discovery-prefix", default_value = "homeassistant")]
        discovery_prefix: String,
        /// State poll interval in seconds
        #[arg(long = "poll-seconds", default_value_t = 10)]
        poll_seconds: u64,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Explicitly capture local microphone audio to drive brightness; macOS permission required
    Microphone {
        device: Option<String>,
        #[command(flatten)]
        media: MediaOpts,
        #[command(flatten)]
        program: ProgramOpts,
    },
    /// Hold, resume or inspect circadian control for selected fixtures
    Override {
        action: String,
        /// Comma-separated fixture keys/group IDs or all
        #[arg(
            long,
            value_name = "keys",
            default_value = "all",
            allow_hyphen_values = true
        )]
        targets: String,
        /// Manual hold duration in minutes (1-525600) or "never" for no expiry
        #[arg(
            long,
            value_name = "minutes",
            default_value = "30",
            allow_hyphen_values = true
        )]
        minutes: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Drive HSI from a local image or live camera; no images are uploaded
    Picker {
        /// HSI-capable fixture keys/group IDs
        #[arg(long, value_name = "keys", required = true, allow_hyphen_values = true)]
        targets: String,
        /// Use a local image instead of the camera
        #[arg(long, value_name = "file", allow_hyphen_values = true)]
        image: Option<String>,
        /// Live camera index (default 0)
        #[arg(long, value_name = "index", allow_hyphen_values = true)]
        camera: Option<String>,
        /// Optional pixel crop
        #[arg(long, value_name = "x,y,width,height", allow_hyphen_values = true)]
        region: Option<String>,
        /// Maximum run duration, 1-1200 seconds
        #[arg(
            long,
            value_name = "seconds",
            default_value = "30",
            allow_hyphen_values = true
        )]
        seconds: String,
        /// Output brightness
        #[arg(
            long,
            value_name = "percent",
            default_value = "100",
            allow_hyphen_values = true
        )]
        max: String,
        /// Return the daemon-owned job ID without waiting
        #[arg(long)]
        background: bool,
        /// Keep final settings instead of restoring the initial state
        #[arg(long = "no-restore")]
        no_restore: bool,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Run a validated JSON lighting timeline; at most two cues per second
    Program {
        file: String,
        #[command(flatten)]
        program: ProgramOpts,
    },
    /// Reconnect a previously disconnected fixture (verifies live BLE readback unless --force is set)
    Reconnect {
        /// Fixture key or name
        device: String,
        /// Reconnect without verifying live BLE readback
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Run a foreground, loopback-only BLE daemon; quit Amaran Desktop first
    Serve {
        /// Local HTTP port
        #[arg(
            long,
            value_name = "port",
            default_value = "2708",
            allow_hyphen_values = true
        )]
        port: String,
        /// Directory containing static dashboard files (overrides AMARAN_DASHBOARD_DIR)
        #[arg(long = "dashboard-dir", value_name = "dir")]
        dashboard_dir: Option<std::path::PathBuf>,
        /// Log authenticated protocol traffic (no mesh keys)
        #[arg(short = 'd', long)]
        debug: bool,
    },
    /// Manage the macOS user daemon: install, start, stop or status
    Service { action: String },
    /// Fade CCT, HSI or brightness; cross-mode fades pass through zero output
    Transition {
        action: String,
        #[arg(allow_negative_numbers = true)]
        seconds: String,
        /// Comma-separated fixture keys/group IDs or all
        #[arg(
            long,
            value_name = "keys",
            default_value = "all",
            allow_hyphen_values = true
        )]
        targets: String,
        /// Target settings (same arguments as the corresponding BLE action)
        #[arg(
            long,
            value_name = "json",
            default_value = "{}",
            allow_hyphen_values = true
        )]
        args: String,
        #[command(flatten)]
        std: StdOpts,
    },
}

#[derive(Subcommand, Debug)]
pub enum MeshCommand {
    /// Read-only scan for unprovisioned Mesh devices; does not pair or reset anything
    Discover(StdOnly),
    /// Import matching Device Keys privately after authenticated read-only verification
    #[command(name = "import-keys")]
    ImportKeys {
        database: String,
        #[command(flatten)]
        std: StdOpts,
    },
    /// Read live composition, app bindings, subscriptions and key-refresh phase
    Inspect(StdOnly),
    /// Provision a new fixture directly over Bluetooth (stop any daemon using this
    /// adapter first) and copy a template fixture's AppKey bindings and groups
    Provision {
        /// Device UUID from `ble mesh discover` (hex, or a unique prefix)
        #[arg(long)]
        uuid: String,
        /// Fixture key for mesh.json
        #[arg(long)]
        key: String,
        /// Display name
        #[arg(long)]
        name: String,
        /// Fixture model: 200x, 200x-s, 150c or ray-120c
        #[arg(long)]
        model: String,
        /// Existing fixture whose bindings and subscriptions are copied
        #[arg(long)]
        template: String,
        /// Primary unicast address (default: next free)
        #[arg(long)]
        address: Option<u16>,
        /// Bluetooth address to record in mesh.json
        #[arg(long, default_value = "")]
        mac: String,
        /// Comma-separated group addresses (hex) to subscribe instead of the template's
        #[arg(long)]
        groups: Option<String>,
        /// Comma-separated unicast addresses of other senders (e.g. the daemon's source)
        /// that must not be assigned
        #[arg(long, value_delimiter = ',')]
        reserve: Vec<u16>,
        /// BLE state directory holding mesh.json and sequence.json
        #[arg(long)]
        dir: Option<String>,
        #[arg(long)]
        debug: bool,
    },
    /// Read a fixture's AppKey bindings and subscriptions directly over Bluetooth
    Template {
        key: String,
        /// BLE state directory holding mesh.json and sequence.json
        #[arg(long)]
        dir: Option<String>,
        #[arg(long)]
        debug: bool,
    },
}

#[derive(Args, Debug, Clone)]
pub struct AutoCctArgs {
    pub device: Option<String>,
    #[command(flatten)]
    pub std: StdOpts,
    /// Override IP address for geoip lookup
    #[arg(short = 'i', long, value_name = "ip", allow_hyphen_values = true)]
    pub ip: Option<String>,
    /// Manual latitude (-90 to 90)
    #[arg(short = 'y', long, value_name = "latitude", allow_hyphen_values = true)]
    pub lat: Option<String>,
    /// Manual longitude (-180 to 180)
    #[arg(
        short = 'x',
        long,
        value_name = "longitude",
        allow_hyphen_values = true
    )]
    pub lon: Option<String>,
    /// Manual time (ISO 8601 format, e.g., 2025-10-26T14:30:00)
    #[arg(short = 't', long, value_name = "time", allow_hyphen_values = true)]
    pub time: Option<String>,
    #[arg(short = 'C', long, value_name = "curve", help = CURVE_HELP, default_value = DEFAULT_CURVE, allow_hyphen_values = true)]
    pub curve: String,
    /// Max lux output for scaling intensity
    #[arg(
        short = 'L',
        long = "max-lux",
        value_name = "value",
        allow_hyphen_values = true
    )]
    pub max_lux: Option<String>,
    /// Cloud cover (0-1), e.g. 0.5 for 50% clouds
    #[arg(long = "cloud-cover", value_name = "value", allow_hyphen_values = true)]
    pub cloud_cover: Option<String>,
    /// Precipitation type: none, rain, snow, drizzle
    #[arg(long, value_name = "type", allow_hyphen_values = true)]
    pub precipitation: Option<String>,
    /// Automatically fetch weather from wttr.in and apply modifiers
    #[arg(long)]
    pub weather: bool,
    /// Show full IP address and precise coordinates
    #[arg(long = "privacy-off")]
    pub privacy_off: bool,
}

#[derive(Subcommand, Debug)]
pub enum ScheduleCommand {
    /// Generate a graph of the auto-cct schedule
    Graph {
        /// Manual latitude (-90 to 90)
        #[arg(short = 'y', long, value_name = "latitude", allow_hyphen_values = true)]
        lat: Option<String>,
        /// Manual longitude (-180 to 180)
        #[arg(
            short = 'x',
            long,
            value_name = "longitude",
            allow_hyphen_values = true
        )]
        lon: Option<String>,
        /// Date to preview (ISO format, e.g., 2025-10-26)
        #[arg(short = 'd', long, value_name = "date", allow_hyphen_values = true)]
        date: Option<String>,
        #[arg(short = 'C', long, value_name = "curve", help = CURVE_HELP, allow_hyphen_values = true)]
        curve: Option<String>,
        /// Simulation peak in lux (scales the whole day)
        #[arg(
            short = 'L',
            long = "max-lux",
            value_name = "value",
            allow_hyphen_values = true
        )]
        max_lux: Option<String>,
        /// Output filename (default: schedule-<date>.png)
        #[arg(short = 'o', long, value_name = "filename", allow_hyphen_values = true)]
        output: Option<String>,
        /// Image width in pixels (default: 1200)
        #[arg(
            short = 'W',
            long,
            value_name = "width",
            default_value = "1200",
            allow_hyphen_values = true
        )]
        width: String,
        /// Image height in pixels (default: 600)
        #[arg(
            short = 'H',
            long,
            value_name = "height",
            default_value = "600",
            allow_hyphen_values = true
        )]
        height: String,
        /// Metrics to graph: cct, intensity, lux, both, or all (default: both)
        #[arg(
            short = 'm',
            long,
            value_name = "type",
            default_value = "both",
            allow_hyphen_values = true
        )]
        metrics: String,
        /// Cloud cover (0-1)
        #[arg(long = "cloud-cover", value_name = "value", allow_hyphen_values = true)]
        cloud_cover: Option<String>,
        /// Precipitation type
        #[arg(long, value_name = "type", allow_hyphen_values = true)]
        precipitation: Option<String>,
    },
    /// Preview auto-cct schedule from sunrise to sunset
    Print {
        /// Manual latitude (-90 to 90)
        #[arg(short = 'y', long, value_name = "latitude", allow_hyphen_values = true)]
        lat: Option<String>,
        /// Manual longitude (-180 to 180)
        #[arg(
            short = 'x',
            long,
            value_name = "longitude",
            allow_hyphen_values = true
        )]
        lon: Option<String>,
        /// Date to preview (ISO format, e.g., 2025-10-26)
        #[arg(short = 'd', long, value_name = "date", allow_hyphen_values = true)]
        date: Option<String>,
        /// Minutes between schedule entries (default: 30)
        #[arg(
            short = 'i',
            long,
            value_name = "minutes",
            default_value = "30",
            allow_hyphen_values = true
        )]
        interval: String,
        #[arg(short = 'C', long, value_name = "curve", help = CURVE_HELP, default_value = DEFAULT_CURVE, allow_hyphen_values = true)]
        curve: String,
        /// Simulation peak in lux (scales the whole day)
        #[arg(
            short = 'L',
            long = "max-lux",
            value_name = "value",
            allow_hyphen_values = true
        )]
        max_lux: Option<String>,
        /// Output as CSV format
        #[arg(short = 'c', long)]
        csv: bool,
        /// Output result to a file
        #[arg(short = 'o', long, value_name = "file", allow_hyphen_values = true)]
        output: Option<String>,
        /// Cloud cover (0-1)
        #[arg(long = "cloud-cover", value_name = "value", allow_hyphen_values = true)]
        cloud_cover: Option<String>,
        /// Precipitation type
        #[arg(long, value_name = "type", allow_hyphen_values = true)]
        precipitation: Option<String>,
        /// Show full IP address and precise coordinates
        #[arg(long = "privacy-off")]
        privacy_off: bool,
    },
    /// Simulate a CCT schedule curve in real-time on a specific device
    Simulate {
        /// Device name, ID, or node_id to control
        device: String,
        #[command(flatten)]
        std: StdOpts,
        /// Manual latitude (-90 to 90)
        #[arg(long, value_name = "latitude", allow_hyphen_values = true)]
        lat: Option<String>,
        /// Manual longitude (-180 to 180)
        #[arg(long, value_name = "longitude", allow_hyphen_values = true)]
        lon: Option<String>,
        #[arg(short = 'C', long, value_name = "curve", help = CURVE_HELP, default_value = DEFAULT_CURVE, allow_hyphen_values = true)]
        curve: String,
        /// Simulation peak in lux (scales the whole day)
        #[arg(
            short = 'L',
            long = "max-lux",
            value_name = "value",
            allow_hyphen_values = true
        )]
        max_lux: Option<String>,
        /// Simulation duration to compress full day (default: 10 seconds)
        #[arg(
            long,
            value_name = "seconds",
            default_value = "10",
            allow_hyphen_values = true
        )]
        duration: String,
        /// Cloud cover (0-1)
        #[arg(long = "cloud-cover", value_name = "value", allow_hyphen_values = true)]
        cloud_cover: Option<String>,
        /// Precipitation type
        #[arg(long, value_name = "type", allow_hyphen_values = true)]
        precipitation: Option<String>,
        /// Show full IP address and precise coordinates
        #[arg(long = "privacy-off")]
        privacy_off: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum ServiceCommand {
    /// Install auto-cct as a circadian lighting background service (runs every minute)
    Install {
        /// Interval in seconds (default: 60)
        #[arg(
            short = 'i',
            long,
            value_name = "seconds",
            default_value = "60",
            allow_hyphen_values = true
        )]
        interval: String,
        #[arg(
            short = 'C',
            long,
            value_name = "curve",
            help = "Curve type (hann, wider-middle-small, wider-middle-medium, wider-middle-large, cie-daylight, sun-altitude, perez-daylight, physics, blackbody, hazy) (default: cie-daylight)",
            default_value = DEFAULT_CURVE,
            allow_hyphen_values = true
        )]
        curve: String,
    },
    /// Show circadian lighting service logs
    Logs {
        /// Follow log output
        #[arg(short = 'f', long)]
        follow: bool,
        /// Show error logs instead
        #[arg(short = 'e', long)]
        errors: bool,
    },
    /// Start circadian lighting service
    Start,
    /// Check circadian lighting service status
    Status,
    /// Stop circadian lighting service
    Stop,
    /// Uninstall circadian lighting background service
    Uninstall,
}

#[derive(Args, Debug, Clone)]
pub struct WeatherArgs {
    /// Manual latitude (-90 to 90)
    #[arg(short = 'y', long, value_name = "latitude", allow_hyphen_values = true)]
    pub lat: Option<String>,
    /// Manual longitude (-180 to 180)
    #[arg(
        short = 'x',
        long,
        value_name = "longitude",
        allow_hyphen_values = true
    )]
    pub lon: Option<String>,
    /// Override IP address for geoip lookup
    #[arg(short = 'i', long, value_name = "ip", allow_hyphen_values = true)]
    pub ip: Option<String>,
    /// Show full IP address and precise coordinates
    #[arg(long = "privacy-off")]
    pub privacy_off: bool,
    /// Enable debug mode
    #[arg(short = 'd', long)]
    pub debug: bool,
    /// Print machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

// ---------------------------------------------------------------------------------------------
// Help decoration: header, per-command notes/examples (HELP_DETAILS in cli.ts) and footer.
// ---------------------------------------------------------------------------------------------

struct HelpDetails {
    notes: &'static [&'static str],
    examples: &'static [&'static str],
}

fn help_details(path: &str) -> Option<HelpDetails> {
    let details = match path {
        "" => HelpDetails {
            notes: &[
                "Direct BLE is the default backend. Use --backend desktop for Amaran Desktop; --backend websocket remains a compatibility alias.",
            ],
            examples: &[
                "amaran-cli status",
                "amaran-cli cct 5000 all --intensity 80",
                "amaran-cli color \"#ff6400\" back --intensity 20",
                "amaran-cli ble dashboard --open",
                "amaran-cli list --backend desktop",
            ],
        },
        "ble" => HelpDetails {
            notes: &[
                "Direct BLE commands use the loopback daemon. Hardware writes require matching readback; library imports never apply lighting.",
            ],
            examples: &[
                "amaran-cli ble health",
                "amaran-cli ble dashboard --open",
                "amaran-cli ble import-desktop \"/path/to/amaran.db\"",
                "amaran-cli ble batch brightness --targets all --args '{\"value\":50}'",
            ],
        },
        "desktop" => HelpDetails {
            notes: &[
                "These commands explicitly require Amaran Desktop. Ordinary light control uses direct BLE by default.",
                "Firmware availability checks are not exposed because the Desktop protocol does not provide a reliable check through this CLI.",
            ],
            examples: &[
                "amaran-cli desktop discover",
                "amaran-cli desktop firmware update desk",
                "amaran-cli desktop firmware update desk --url ws://localhost:60124",
            ],
        },
        "desktop discover" => HelpDetails {
            notes: &[
                "Finds Amaran Desktop with lsof and saves its WebSocket URL for explicit Desktop-backend use.",
            ],
            examples: &[
                "amaran-cli desktop discover",
                "amaran-cli desktop discover --debug",
            ],
        },
        "desktop firmware update" => HelpDetails {
            notes: &[
                "This always uses the Amaran Desktop backend; the direct BLE daemon intentionally does not implement OTA updates.",
            ],
            examples: &["amaran-cli desktop firmware update desk"],
        },
        "ble dashboard" => HelpDetails {
            notes: &[
                "The dashboard is loopback-only and uses the same verified API as the CLI.",
                "Estimated lux uses maxLuxByModel for the fixture model, then falls back to maxLux.",
                "The circadian panel reports service health, latest target, applied readback, weather state, and an interactive daily schedule.",
            ],
            examples: &[
                "amaran-cli ble dashboard",
                "amaran-cli ble dashboard --open",
            ],
        },
        "ble import-desktop" => HelpDetails {
            notes: &[
                "Preview is the default and never changes lights or the local library.",
                "Effect presets, quickshots, and explicit workspace groups are validated before --apply. Use --replace only to update a previous import.",
                "Supported effects: Paparazzi, Lightning, TV, Fire, Strobe, Explosion, Faulty Bulb, Pulsing, Cop Car, Party Lights, and Fireworks.",
            ],
            examples: &[
                "amaran-cli ble import-desktop \"/path/to/amaran.db\"",
                "amaran-cli ble import-desktop \"/path/to/amaran.db\" --apply",
                "amaran-cli ble import-desktop \"/path/to/amaran.db\" --apply --replace",
            ],
        },
        "config" => HelpDetails {
            notes: &[
                "--max-lux accepts a positive number or a Kelvin map such as 2700:8000,5600:10000.",
                "Per-model dashboard curves use maxLuxByModel in config.json with 200x, 200x-s, 150c, or ray-120c keys.",
            ],
            examples: &[
                "amaran-cli config --backend ble --ble-url http://localhost:2708",
                "amaran-cli config --max-lux \"2700:8000,5600:10000\"",
                "amaran-cli config --show",
            ],
        },
        "effect" => HelpDetails {
            notes: &[
                "Effect frequency and animation speed are separate fields. animation-speed is supported by Lightning, Faulty Bulb, and Pulsing.",
                "Trigger requests are sent once because fixtures do not acknowledge the physical transient event.",
            ],
            examples: &[
                "amaran-cli effect list",
                "amaran-cli effect custom back pulsing --params '{\"brightness\":20,\"frequency\":5,\"speed\":4,\"hue\":120,\"saturation\":80}'",
                "amaran-cli effect animation-speed back 4",
                "amaran-cli effect stop all",
            ],
        },
        "preset" => HelpDetails {
            notes: &[
                "Presets store one fixture state but may be retargeted at recall; the destination fixture is validated before any write.",
                "Desktop effect presets imported with ble import-desktop appear in this library.",
            ],
            examples: &[
                "amaran-cli preset list",
                "amaran-cli preset show \"Desktop: Effect 01\"",
                "amaran-cli preset recall back \"Desktop: Effect 01\"",
            ],
        },
        _ => return None,
    };
    Some(details)
}

const HELP_TEMPLATE: &str =
    "{before-help}Usage: {usage}\n\nDescription: {about}\n\n{all-args}{after-help}";

fn decorate(mut cmd: clap::Command, path: &str) -> clap::Command {
    let mut after = String::new();
    if let Some(details) = help_details(path) {
        if !details.notes.is_empty() {
            after.push_str("Notes:\n");
            for note in details.notes {
                after.push_str(&format!("  {note}\n"));
            }
        }
        if !details.examples.is_empty() {
            if !after.is_empty() {
                after.push('\n');
            }
            after.push_str("Examples:\n");
            for example in details.examples {
                after.push_str(&format!("  $ {example}\n"));
            }
        }
    }
    if !after.is_empty() {
        after.push('\n');
    }
    after.push_str("Run amaran-cli <command> --help for more information about a command.");
    let names: Vec<String> = cmd
        .get_subcommands()
        .map(|s| s.get_name().to_string())
        .collect();
    for name in names {
        let child_path = if path.is_empty() {
            name.clone()
        } else {
            format!("{path} {name}")
        };
        cmd = cmd.mut_subcommand(&name, |sub| decorate(sub, &child_path));
    }
    cmd.before_help(format!("Amaran Light Control CLI - v{VERSION}"))
        .help_template(HELP_TEMPLATE)
        .after_help(after)
        .allow_negative_numbers(true)
}

/// The fully decorated clap command.
pub fn command() -> clap::Command {
    decorate(Cli::command(), "")
        .mut_subcommand("on", |c| {
            c.mut_arg("get", |a| {
                a.help("Get current status instead of turning on")
            })
        })
        .mut_subcommand("off", |c| {
            c.mut_arg("get", |a| {
                a.help("Get current status instead of turning off")
            })
        })
}
