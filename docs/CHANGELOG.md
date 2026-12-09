## Unreleased

## [1.15.0] - 2026-12-09

- **Dashboard redesign**: The web dashboard is split into Lights, Circadian, Effects & scenes and System tabs. Fixture cards show a swatch of each light's actual colour, the quick controls gain Kelvin presets and gradient, hue and colour pickers, circadian settings are grouped with switch toggles, and actions report through toasts. It has a new icon.
- **Dashboard targeting**: Live status shows on every tab, with chips to apply the controls to all lights, any set of lights or a group's members. Commands are planned per light: lights that can't do an action are skipped instead of failing the whole batch, Kelvin outside a light's range is simulated on colour lights and clamped on the rest, and G/M goes only where supported. Each panel notes how the selected lights differ.
- **Dashboard effects**: The "Use 150c HSI variant" checkbox is replaced by a Tint choice for effects with a colour form (faulty bulb, pulsing), used by every colour fixture. Effect fields only appear when the effect uses them.
- **Dashboard files**: Both daemons serve the dashboard from a shared `dashboard/` folder, read on each request (`--dashboard-dir` or `AMARAN_DASHBOARD_DIR` to override). The Rust binary also has it built in, used when no folder is found; release archives and the npm package include the folder.
- **crates.io**: The Rust CLI is published to crates.io (`cargo install amaran-cli`), with its library crates `amaran-mesh`, `amaran-circadian` and `amaran-ble`; each release publishes them through trusted publishing.
- **Manual overrides**: The hold after a manual change is configurable (`circadianManualOverrideMinutes`, also in the dashboard) and can be set to never expire; `ble override hold --minutes never` holds until resumed. Holds can last up to a year.
- **Circadian**: When the target is below a white-only fixture's range, the fixture is parked at its minimum CCT, never brighter than it was, before it is switched off, so it wakes warm. Power-off is still attempted if that write fails.

## [1.14.0] - 2026-12-08

- **Rust binaries**: Each GitHub release now carries prebuilt Rust `amaran-cli` binaries for macOS (Apple silicon and Intel) and Linux (x86_64 and arm64, including Raspberry Pi OS), with SHA-256 checksums.
- **Rust port**: The Rust CLI now supports the Amaran Desktop (WebSocket) backend (`--backend desktop`, the `websocket` alias, or `backend: "desktop"` in the config) for every command the Node.js CLI supports on it, plus `desktop discover` and `desktop firmware update`. Connection failures start Amaran Desktop and rediscover its port as before, unless `autoStartApp` is `false`. `effect set all` now sends the effect to every light on this backend; the Node.js CLI closed the connection after the first light answered. A command Amaran Desktop never acknowledges, or one cut off by a closed connection, now fails with a non-zero exit instead of reporting success.
- **Rust live capture**: `ble microphone` and `ble picker --camera` now work in the Rust CLI. As in the Node CLI, capture runs locally with ffmpeg (macOS AVFoundation) and only the reduced samples are sent to the daemon, so the daemon can run on another machine. When ffmpeg fails, the error now carries ffmpeg's own message (for example a camera permission error) instead of only its exit code.
- **Rust port**: The Rust daemon now imports the Amaran Desktop library (`ble import-desktop`): quickshots, workspaces, groups and effect presets, with the same preview, `--apply`, `--replace`, `--allow-partial` and `--prefix` behaviour as the TypeScript daemon. Its `/health` now reports `desktopImport`. Golden vectors from the TypeScript importer check the output.
- **Ray 120c night colours**: Simulated CCT below the Ray 120c's native 2300K now uses its own camera-matched HSI table, so night mode reaches the same deep orange as the 150c instead of a pale peach. Other fixtures keep the existing table.

## [1.13.0] - 2026-12-07

- **Rust port**: Added a Rust implementation of the CLI, circadian engine and BLE daemon (`rust/`), with the same config files and output. Not yet ported: the Amaran Desktop backend, `desktop discover` and firmware updates, live microphone and camera capture, and IP geolocation (set a location with `--lat`/`--lon` or `config --lat --lon`). It is checked against the TypeScript code with golden vectors and translated test suites. It runs on Linux through BlueZ, without taking `hci0` down. See `rust/README.md`.
- **Provisioning**: The Rust CLI provisions factory-fresh fixtures over PB-GATT without Amaran Desktop (`ble mesh provision`, `ble mesh template`). It copies a template fixture's AppKey bindings and group subscriptions, saves the Device Key before the light joins the mesh, refuses ambiguous UUID prefixes and fixtures with more than two elements, and can reserve another sender's source address (`--reserve`).
- **Dashboard**: Every fixture model has built-in lux photometrics (manufacturer bare-head figures at 1 m; the 150c's also cover its simulated range), so a fixture without a `maxLuxByModel` entry no longer borrows another model's curve through `maxLux`. `maxLuxByModel` still overrides them. `docs/PHOTOMETRICS.md` collects published 1 m figures for amaran fixtures and accessories.
- **Fixtures**: Added the Amaran Ray 120c (`ray-120c`), a colour fixture with a native 2300–10000K range, to both CLIs, the daemon and native effects.
- **Circadian**: `config --circadian-runner daemon` runs the circadian loop inside the BLE daemon instead of starting a process every minute.
- **Circadian**: Added per-light service brightness caps (`circadianMaxByLight`, `config --circadian-service-max desk=25`), also editable from each dashboard fixture card.
- **Circadian**: Colour fixtures simulate colour temperatures below their native range with calibrated HSI output (amber at the warm extreme), and simulated 7500–20000K is available. Fixtures that cannot reach a target sleep instead; persisted options control extending below and above each fixture's native range. 200x fixtures keep their native ceiling above 6500K.
- **Dashboard**: Calibrated per-fixture lux targets, a 150c slider extended to 1000K with simulated values labelled, colour-matched graph tooltip markers, and Linux user-systemd status and settings for the circadian service.
- **Reliability**: Amaran power outages and stuck Bluetooth connections are handled with bounded reconnect backoff, stale-command expiry and supervised adapter recovery. Transient BLE reads are retried on the current proxy before reconnecting, and the dashboard stays responsive while the mesh reconnects.
- **Fix**: The BLE daemon no longer grows without bound from noble's advertisement cache, and CLI startup is lighter.
- **Fix**: Circadian service logs are rotated past 5 MB, and the weather cache works under the systemd sandbox.
- **Fix**: Weather, public-IP and sunrise requests time out after 10 s, so a stalled service cannot hang `auto-cct`.
- **Fix**: wttr.in responses without `localObsDateTime` are accepted again, instead of silently falling back to clear skies.

## [1.12.0] - 2026-09-13

- **Breaking change**: Direct BLE is now the default command backend.
- **Direct BLE**: Added authenticated Bluetooth Mesh transport with persisted source/sequence state, replay protection, verified fixture readback, and loopback-only daemon/service management.
- **Lighting**: Added verified power, brightness, CCT, 150c G/M and HSI, relative adjustments, transitions, broadcast/batch control, groups, scenes, presets, quickshots, native effects, and effect restoration.
- **Cooling**: Added all native fan command modes, explicit manual RPM encoding, advertised-capability checks, thermal-lockout handling, and readback verification.
- **Mesh**: Added native group subscriptions, mesh inspection, unprovisioned discovery, Device Key import, and safe local library persistence.
- **Programs**: Added timelines and bounded local audio, image, camera, and microphone-driven lighting programs.
- **Desktop migration**: Added retargetable import for quickshots, workspaces, and all eleven supported legacy effect-preset types.
- **Feature**: Added `--backend desktop` as the explicit Amaran Desktop WebSocket backend.
- **Compatibility**: `--backend websocket` and existing `backend: "websocket"` configuration remain supported aliases.
- **Service**: Newly installed circadian LaunchAgents explicitly run `auto-cct --backend ble`.
- **CLI**: Moved WebSocket discovery and vendor firmware updating under the explicit `desktop` namespace.
- **Fix**: Removed `firmware check`, which read generic device information and incorrectly reported that firmware was current.
- **Dashboard**: Added circadian service health, latest target/applied output, weather state, and an interactive daily Kelvin/intensity/lux graph.
- **Dashboard**: Fixed the circadian intensity graph to use a full 0–100% axis and mark the configured ceiling with a dotted line.
- **Dashboard**: Kept the natural intensity curve visible above the service ceiling and added uncapped/applied values to graph tooltips.
- **Dashboard**: Added modeled actual-sunlight lux and measured system-capacity curves so daylight can visibly exceed fixture output.
- **Dashboard**: Added persistent circadian service controls for enablement, interval, curve, weather, location, Kelvin bounds, and intensity bounds, with immediate graph recalculation and clear-sky weather deltas.
- **Dashboard**: Added a local SVG favicon and per-model lux calibration support for 200x, 200x S, and 150c fixtures.
- **Fix**: Clamp automatic CCT per BLE fixture capability so broad dashboard schedule bounds cannot block all service updates.
- **Release**: Authenticate npm publication with the repository publishing token while retaining signed provenance.

## [1.11.2] - 2026-07-25

- **Fix**: Default command execution uses the WebSocket backend unless `--backend ble` is explicitly provided.
- **Fix**: BLE HTTP connectivity failures now show a clear backend-unreachable error instead of raw `fetch failed`.
- **Fix**: npm publish workflow no longer installs an incompatible `npm@latest` on Node 20.

## [1.11.1] - 2026-07-25

- **Fix**: Default command execution now uses the WebSocket backend unless `--backend ble` is explicitly provided.
- **Fix**: BLE HTTP connectivity failures now show a clear backend-unreachable error instead of raw `fetch failed`.
- **Test**: Added regression coverage for default-backend behavior and BLE fetch-failure messaging.

## [1.11.0] - 2026-05-03

- **Feature**: Added public library entrypoints for the root SDK, device control APIs, circadian scheduling utilities, command registration, and CLI embedding.
- **Feature**: Made `ScheduleMaker` usable as a standalone library API without requiring full CLI dependency wiring.
- **Fix**: Corrected `cct --get <device>` and `intensity --get <device>` so they target the named device instead of all lights.
- **Docs**: Added README examples for importing and using the package as a library.
- **Test**: Added package export smoke coverage and getter-targeting regression tests.

## [1.9.0] - 2025-12-24

- **Feature**: Consolidated all schedule-related commands (`print-schedule`, `graph-schedule`, `simulate-schedule`) under a unified `schedule` namespace:
  - `schedule print`: Display a table of the day's circadian values.
  - `schedule graph`: Generate a visual graph of the lighting curve.
  - `schedule simulate`: Run a high-speed simulation of the schedule on your physical lights.
- **Feature**: Added `-g, --get` support to `on`, `off`, `cct`, `hsi`, and `color` commands to retrieve current device status.
- **Feature**: Enhanced `info` command to support all devices when no device name is provided.
- **Feature**: Added privacy redaction for location data in service logs.
- **Improvement**: Replaced `info device` with a more direct `info` command structure.
- **Improvement**: Better alignment and formatting for CLI help output and auto-cct time display.
- **Fix**: Resolved issue where HSI retrieval was failing or hanging.
- **Fix**: Improved `schedule simulate` to ensure lights are turned on before starting the simulation.
- **Fix**: Corrected intensity clamping logic for `auto-cct` with `maxLux` settings.

## [1.8.1] - 2025-12-23

- **Fix**: Resolved issue where max/min intensity boundaries were not being respected when `maxLux` setting was active.

## [1.8.0] - 2025-12-22

- **Feature**: Added global timestamp logging for service runs to improve traceability.
- **Refactor**: Centralized curve data and metadata for better consistency across the CLI.
- **Breaking Change**: Removed `intensityMultiplier` per-light configuration (superseded by `maxLux` mapping).
- **Cleanup**: General codebase refactoring and type safety improvements.

## [1.7.0] - 2025-12-21

- **Feature**: Added Weather Modifiers (`--cloud-cover`, `--precipitation`) to `auto-cct` and schedule commands for realistic simulation of weather conditions.
- **Feature**: Enhanced Max Lux Mapping to support CCT-dependent values and interpolation (e.g., `--max-lux "2700:8000, 5600:10000"`).
- **Doc**: Comprehensive README updates including new weather and advanced max lux features.

## [1.6.0] - 2025-12-21

- **Feature**: Implemented Group Management commands (`create-group`, `delete-group`, `list-groups`, `group-control`).
- **Feature**: Added Quickshot functionality (`quickshot`, `save-quickshot`, `delete-quickshot`, `list-quickshots`).
- **Feature**: Added `lightOutput` parameter to sunlight curves for seasonal lux variation.
- **Improvement**: Added `intensity` control to more device commands.
- **Refactor**: Major refactoring of `lightControl` module for better maintainability.
- **Refactor**: Moved `graphSchedule` logic to `daylightSimulation` directory.
- **Fix**: Resolved CLI hang issues after device commands.
- **Doc**: Updated API documentation and usage guides.

## [1.5.0] - 2025-12-21

- **Refactor**: Major architectural improvements and code reorganization.
    - Centralized daylight simulation logic into `ScheduleMaker` and `Schedule` objects.
    - Modularized CCT utilities into specialized sub-modules for better maintainability.
    - Separated rendering logic into dedicated `textSchedule` and `graphSchedule` modules.
    - Standardized device control commands using a shared execution utility.
- **Feature**: Added `-C, --curves` option to specify subsets of curves in `print-schedule` and `graph-schedule`.
- **Feature**: Added CSV export support to the `print-schedule` command.
- **Improvement**: Optimized `graph-schedule` by automatically trimming inactive periods for cleaner visualization.
- **Improvement**: Enhanced `print-schedule` table with shortened headers and better formatting for small terminals.
- **Fix**: Resolved issue where the CLI would hang after executing device control commands.
- **Fix**: Improved WebSocket connection management and closing logic.
- **Chore**: Migrated to Biome for faster linting and formatting.
- **Chore**: Integrated ESLint for better deprecation tracking in TypeScript.

## [1.4.0] - 2025-12-15

- **Feature**: Added `graph-schedule` command to generate visual graphs of the lighting schedule.

## [1.3.6] - 2025-12-14

- **Fix**: Updated workflow to use latest `npm` version for better OIDC support.

## [1.3.5] - 2025-12-14

- **Fix**: Re-applied `registry-url` configuration fix (previous attempt in v1.3.4 failed to update workflow).

## [1.3.4] - 2025-12-14

- **Fix**: Restored `registry-url` configuration (required for OIDC `ENEEDAUTH` fix).

## [1.3.3] - 2025-12-14

- **Fix**: Removed conflicting `registry-url` configuration to enable OIDC authentication.

## [1.3.2] - 2025-12-14

- **Fix**: Updated release workflow to use NPM Trusted Publishing (OIDC) instead of auth tokens.

## [1.3.1] - 2025-12-14

- **Fix**: Resolved timezone issue in integration tests causing CI failures.

## [1.3.0] - 2025-12-14

- **Breaking**: Migrated project to ESM (`type: module`).
- **Breaking**: Migrated testing framework from Jest to Vitest.
- **Feature**: Added `intensityMultiplier` support to `auto-cct`.
- **Feature**: `auto-cct` command now accepts a device argument (defaults to 'all').
- **Refactor**: Renamed `schedule` command to `print-schedule`.
- **Fix**: Resolved `suncalc` import issues.
- **Fix**: Improved CLI output styling for light mode terminals.
- **Chore**: Comprehensive linting and formatting fixes.

## [1.1.4] - 2025-11-02

- test token config

## [1.1.3] - 2025-11-02

- curve config and refactors

## [1.1.2] - 2025-11-01

- Enhanced CLI help output and documentation

## [1.1.0] - 2025-10-31

- Added more curves for auto-cct
- Improved schedule table display with all curves
- Better range for start/stop times for curves
- Added simulation of full day curve in seconds
- Added auto-start for the desktop app if closed
- Added more special times in schedule (e.g., Nautical Dawn)
- Various tests and refactoring

## [1.0.3] - 2025-10-30

- Initial stable release with full CLI functionality
- WebSocket control for Aputure Amaran lights
- Auto-CCT circadian lighting feature
- Service automation for continuous lighting adjustment
