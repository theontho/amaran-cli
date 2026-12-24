# amaran-cli (Rust port)

A Cargo workspace that ports the TypeScript CLI, the circadian engine and the
direct-BLE daemon to Rust. The binary is called `amaran-cli` and accepts the same
commands, options, config files and output as the Node.js CLI.

| Crate | Contents |
| --- | --- |
| `amaran-mesh` | Bluetooth Mesh crypto, fixture packets, state decoding, `mesh.json` and sequence-store compatibility |
| `amaran-circadian` | Daylight curves, sun position, schedules, weather and per-light targets |
| `amaran-ble` | btleplug transport, `VerifiedController`, the loopback HTTP API and dashboard, daemon startup and shutdown |
| `amaran-cli` | The clap CLI, config handling, the HTTP client for the daemon, the Amaran Desktop WebSocket client, and `ble serve` with the in-daemon circadian scheduler |

Dependencies point one way only: `amaran-cli` → `amaran-ble` → `amaran-mesh`,
and `amaran-cli` → `amaran-circadian`. The circadian scheduler lives in
`amaran-cli` (`src/circadian_scheduler.rs`, `src/dashboard_status.rs`,
`src/ble_daemon.rs`), because it needs the CLI config, and plugs into the daemon
through `amaran_ble::circadian::CircadianService`.

## Build and install

Each [GitHub release](https://github.com/theontho/amaran-cli/releases) has
prebuilt binaries for macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`)
and Linux (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, which also
runs on 64-bit Raspberry Pi OS):

```sh
tag=v1.15.0 target=aarch64-unknown-linux-gnu
curl -LO https://github.com/theontho/amaran-cli/releases/download/$tag/amaran-cli-$tag-$target.tar.gz
tar -xzf amaran-cli-$tag-$target.tar.gz
sudo install amaran-cli-$tag-$target/amaran-cli /usr/local/bin/
```

The binary has the web dashboard built in. To customise it, copy the archive's
`dashboard/` folder to `/usr/local/share/amaran-cli/dashboard` (or next to the
binary) and edit it there: `ble serve` reads `dashboard/` next to the binary,
then `../share/amaran-cli/dashboard`, the working directory and the source
tree, on each request, so edits show up on the next browser reload.
`--dashboard-dir` or `AMARAN_DASHBOARD_DIR` names a folder explicitly.

On macOS, a downloaded binary is quarantined; clear it with
`xattr -d com.apple.quarantine amaran-cli` (or build from source).

Or install it from [crates.io](https://crates.io/crates/amaran-cli):

```sh
cargo install amaran-cli
```

To build from source:

```sh
# from a checkout
cargo install --path rust/crates/amaran-cli
# or straight from GitHub
cargo install --git https://github.com/theontho/amaran-cli amaran-cli
```

This installs `~/.cargo/bin/amaran-cli`. It has the same name as the Node.js CLI,
so check which one comes first on `PATH` (or call it by its full path).

On Linux, btleplug uses BlueZ over D-Bus, so the build needs the D-Bus headers:

```sh
sudo apt install libdbus-1-dev pkg-config
```

The daemon needs a running `bluetoothd`. Its user also needs permission to use
BlueZ over the system bus. On Debian and Raspberry Pi OS that means membership
of the `bluetooth` group.

To type-check the Linux Bluetooth backend from macOS without the Debian
headers, point pkg-config at a stub `dbus-1.pc` (it only has to declare
`Version: 1.14`). Checking does not link, so the stub is enough:

```sh
PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_LIBDIR=/path/to/stub-dir \
  cargo check -p amaran-ble --target x86_64-unknown-linux-gnu
```

`amaran-cli` compiles C/assembly crypto for TLS (`ring` only) and embedded SQLite (`rusqlite` bundled), so building from source on Linux needs a C compiler (`build-essential` on Debian/Ubuntu).

## Running the daemon

```sh
amaran-cli ble import lights.json        # once: writes <config>/ble/mesh.json and sequence.json
amaran-cli ble serve --port 2708         # foreground, loopback only
amaran-cli ble service install           # macOS LaunchAgent (install|start|stop|status)
```

`ble serve` runs the circadian loop itself when the config has
`circadianDaemon` (`amaran-cli config --circadian-runner daemon`). The first run
happens 5 s after startup, then every `intervalSeconds` (10–86400, default 60).
A disabled loop re-reads the config every 30 s, and a change made from the
dashboard applies at once. The daemon logs a `Circadian: …` line only when the
outcome changes. With `--service-mode`, every line gets an ISO timestamp and
oversized service logs are rotated, as in the Node.js CLI.

When the native Bluetooth stack is stuck, the daemon logs
`BLE native transport is stuck; exiting for supervised adapter recovery: …` and
exits with status 1 so that its service manager restarts it.

### Linux systemd

[`scripts/amaran-ble-rust.conf`](scripts/amaran-ble-rust.conf) is a drop-in for
an existing system-level `amaran-ble.service`. Install it as
`/etc/systemd/system/amaran-ble.service.d/rust.conf`, set its `ExecStart` to the
Rust binary, then run `systemctl daemon-reload` and restart the service.

Do **not** use the Node.js drop-in
[`../scripts/amaran-ble-recovery.conf`](../scripts/amaran-ble-recovery.conf)
with the Rust daemon. That drop-in takes `hci0` down for noble's exclusive HCI
user channel. The Rust drop-in does the following instead:

- keeps `hci0` up and managed by `bluetoothd`;
- unsets `HCI_CHANNEL_USER`;
- keeps the `rfkill unblock` and `hciconfig hci0 up` pre-steps;
- keeps `Restart=on-failure`.

A sandboxed unit must still allow `AF_UNIX`, so the daemon can reach
`/run/dbus/system_bus_socket`.

## Adding a new fixture

The Rust CLI can add a new, factory-fresh light to the mesh without Amaran
Desktop. It talks to the radio directly, so run it on a machine near the light,
and never with the same `ble` directory as a running daemon:

```sh
amaran-cli ble mesh discover                       # via the daemon: lists unprovisioned UUIDs
amaran-cli ble mesh template desk --dir DIR        # read-only: an existing light's bindings and groups
amaran-cli ble mesh provision --uuid 3430313635 --key ray --name "Ray 120c" \
  --model ray-120c --template desk --groups c000,cfff --dir DIR
```

`provision` uses No-OOB PB-GATT provisioning. It saves the new Device Key to
`DIR/mesh.json` before doing anything else, then adds the AppKey, binds it to
the light's models and copies the template's group subscriptions. Pass
`--groups` to choose the groups instead. Afterwards, add the new light's entry
to the daemon's `mesh.json` and restart the daemon.

To provision from a second machine while the daemon keeps running, give that
machine a copy of `mesh.json` with a different `source` address and its own
`sequence.json`. Two senders must never share a source address and sequence
counter. Pass the daemon's source as `--reserve 32766` so the new light is
never given it. `mesh.json` gives each fixture two unicast addresses, so
`provision` refuses a light with more than two elements before it joins the
mesh.

Supported models are `200x`, `200x-s`, `150c` and `ray-120c`. The Ray 120c is a
colour fixture with a native range of 2300–10000K.

## What is ported

Ported:

- every command that talks to the daemon over HTTP;
- the Amaran Desktop (WebSocket) backend (`--backend desktop`, `websocket` or
  `backend: "desktop"` in the config) for every command the Node.js CLI supports
  on it, including autostart and rediscovery after a failed connection, plus
  `desktop discover` and `desktop firmware update`. `wss:` and `https:` URLs
  use TLS with the system's root certificates. Commands that need the daemon
  fail with `This operation requires --backend ble`, as in the Node.js CLI.
  Unlike the Node.js CLI, a command Amaran Desktop never acknowledges (within
  5 s for all-light commands, or because the connection closed) fails with a
  non-zero exit instead of being reported as done;
- `config`;
- the circadian commands (`auto-cct`, `schedule`, the service and weather commands);
- the full BLE daemon (`ble serve`), including the in-daemon circadian
  scheduler and the dashboard's circadian status and settings routes;
- `ble service` (both macOS `launchd` and Linux user `systemd`, including `uninstall`) and `ble import`;
- `ble mqtt` (MQTT + Home Assistant autodiscovery bridge over the local BLE daemon);
- `completions` (`bash`, `zsh`, `fish`, `elvish`, `powershell`) and `--json` output across core commands;
- real-time SSE (`/events`) push updates and optional API-key auth (`Bearer` + dashboard session cookie);
- Open-Meteo weather (primary, smooth hourly cloud cover %) with `wttr.in` fallback and live HTTPS IP geolocation (`ipwho.is`);
- per-fixture lux calibration (`maxLuxByLight`) and built-in modifier presets (`modifierByLight`);
- the Amaran Desktop library import (`ble import-desktop`, `POST /desktop/import`), reading the Desktop SQLite database directly in-process via embedded read-only `rusqlite` (no external `sqlite3` binary required).

## Known differences

The Desktop library import reports the same records, names, states, errors and
warnings as TypeScript, with two exceptions:

- Schema and JSON errors in a Desktop record are short messages such as
  `intensity: Required`, rather than zod's JSON dump of the issues.
- A fractional Desktop HSI hue or saturation is stored rounded to a whole
  number. The fixtures only take whole values, so the light output is the same.

## Parity and tests

Behaviour is checked against the TypeScript implementation rather than
re-specified:

- **Golden vectors.** Scripts under `crates/*/tests/fixtures/` (run with `tsx`)
  generate the vectors from the TypeScript code. They cover the mesh crypto and
  packets (`amaran-mesh/tests/*_vectors.rs`), the circadian math
  (`amaran-circadian/tests/golden.rs`) and the Desktop library import
  (`amaran-ble/tests/desktop_import.rs`). Integers must match exactly. Floats are
  compared to within 1e-12 relative.
- **Ported test suites.** The Vitest suites are translated test by test. For
  example, `amaran-cli/tests/circadian_scheduler.rs` is
  `circadianScheduler.test.ts`, with the same fake controller, timers and
  expectations.
- **CLI output.** `amaran-cli/tests/*.rs` run the binary against a fake daemon
  and temp config directories (`AMARAN_CLI_CONFIG_DIR`). They compare stdout,
  stderr and exit codes with the Node.js CLI's output.
- **Amaran Desktop.** `amaran-cli/tests/desktop.rs` runs the binary against
  `tests/common/mock_light_server.rs`, a port of `src/test/MockLightServer.ts`.
  Each run disables autostart and puts a fake `lsof` on `PATH`, so no test
  starts or finds a real Amaran Desktop.
- **Daemon end to end.** `amaran-ble/tests/daemon.rs` and
  `amaran-cli/tests/ble_daemon.rs` run the real daemon over a fake Bluetooth
  adapter. No test touches real Bluetooth, a running daemon or the user's
  config.

```sh
cd rust
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
