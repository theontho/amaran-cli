# Repository Notes

## Commands & Verification Gates

- Install dependencies with `npm ci`.
- **Node/TypeScript checks**:
  - `npm run check` — Biome lint & format (single quotes, semicolons, 2-space indent, 120-char width, `noUnusedVariables`).
  - `npm run lint:deprecations` (or `npm run lint:deprecations:fast`) — ESLint `@typescript-eslint/no-deprecated`.
  - `npm run typecheck` / `npm run build` — `tsc --noEmit` / `tsc`.
  - `npm test` — Vitest (runs `./scripts/test.sh`; pass `<file>` to target one suite).
  - `npm run verify` — runs `check`, `lint:deprecations`, `build`, and `test`. **Note: `npm run verify` is Node/TypeScript-only and does NOT run Rust checks or tests.**
  - `npm run verify:fast` — skips `lint:deprecations` and `build`; use during quick inner loops only, not as a final gate.
- **Rust checks** (required whenever `rust/` or `dashboard/` changes):
  - Format after Rust edits inside a subshell `(cd rust && cargo fmt --all)` before running `npm run rust:check` (keeping the shell at repo root for subsequent dashboard checks).
  - `npm run rust:check` — `cd rust && cargo fmt --all --check && cargo clippy --workspace --all-targets --locked -- -D warnings`.
  - `npm run rust:test` — `cd rust && cargo test --workspace --locked` (append `-- <filter>` to run specific tests).
- **Dashboard checks** (enforced by `lefthook.yml`):
  - `node --check dashboard/dashboard.js` — verify browser script syntax.
  - `diff -rq dashboard rust/crates/amaran-ble/dashboard` — verify the Rust-packaged dashboard stays identical to `dashboard/`.

## Dual-Stack TS & Rust Idiom Parity

- Keep JSON wire formats, CLI flags, and behavior in parity between TypeScript (`src/`) and Rust (`rust/crates/`), while writing each stack in its own native language idioms. **Never copy `tsc`/JS quirks into Rust or Rust/CJS quirks into TypeScript.**
- **TypeScript (`src/`)**: `"type": "module"` with `moduleResolution: "NodeNext"` and `strict: true`.
  - Always include explicit `.js` (or `.mjs`) extensions on relative imports (e.g., `import type { FixtureState } from './types.js'`).
  - Use idiomatic `camelCase` fields, string-literal unions, and thrown `Error`s.
- **Rust (`rust/crates/`)**: Edition 2024, MSRV 1.89.
  - Use `snake_case` struct fields and functions — never add `#[allow(non_snake_case)]` or `camelCase` field identifiers; map JSON wire keys to `camelCase` at the serialization boundary (`#[serde(rename_all = "camelCase")]` or wire formatter).
  - Use `std::time::Duration` for internal durations/timeouts (convert to milliseconds only on the wire), typed `enum`s for closed variants, and `Result<T, E>` for validation/fallible paths (avoid `.unwrap()` in library code).
- See `.agents/skills/dual-stack-parity/SKILL.md` for the full dual-stack workflow.

## Dashboard Assets

- `dashboard/dashboard.js` is loaded directly via a classic `<script src="/dashboard.js">` tag (no bundler, not `type="module"`).
- Do **not** put top-level ES `import`/`export` statements or TypeScript syntax in `dashboard/dashboard.js`. Keep shared browser helpers self-contained inside the classic script, validate with `node --check dashboard/dashboard.js`, and keep `dashboard/` and `rust/crates/amaran-ble/dashboard/` identical.

## CLI Config, Subcommands & Privacy

- Runtime config is stored at the platform config path returned by `src/config.ts` / `rust/crates/amaran-cli/src/config.rs`. Optional config getters return `undefined` when a field is unset (matching optional schema fields in `ConfigSchema`).
- Always set `AMARAN_CLI_CONFIG_DIR` to an isolated temp directory in tests, scripts, and manual runs (and restore it in test cleanup). The `amaran-cli` binary has no `--config-dir` flag; wrapper scripts that accept `--config-dir` must export `AMARAN_CLI_CONFIG_DIR` instead of passing it as a CLI flag.
- The legacy `~/.amaran-cli.json` file is still read when `AMARAN_CLI_CONFIG_DIR` is unset and no platform config file exists, but writes always go to the platform/override config path and never overwrite `~/.amaran-cli.json`. Do not remove legacy config support unless a migration plan is explicitly requested.
- Prefer small, focused changes and preserve the existing Commander / Clap command tree. Note nested subcommands:
  - `amaran-cli ble mqtt` (not top-level `amaran-cli mqtt`)
  - `amaran-cli ble daemon`
  - `amaran-cli schedule graph --date <date>` (no `--interval` option)
- **Privacy by default**: Never print raw latitude/longitude coordinates or GeoIP IPv4 addresses by default in either text or `--json` output. Always delegate directly to `src/daylightSimulation/privacyUtil` (`formatCoordinate`, `formatSource`, `formatLocation`) in TS and `amaran_circadian::privacy` (`format_coordinate`, `format_source`, `format_location`) in Rust for both text and JSON fields (do not roll custom redaction regexes), revealing raw values only when `privacyOff` / `--privacy-off` is explicitly enabled.

## Testing, Timers & BLE Fixtures

- **Zero real-time sleeps in tests**: Never wait on real-time `setTimeout`/`delay` sleeps or fixed polling loops in unit/integration tests.
  - Inject optional clock/delay hooks (e.g., `options?.delayMs`, `options?.now`, `options?.timeScale`, `dashboardReadbackTimeoutMs`) into controllers/schedulers so tests pass instant/virtual clocks while default production timing stays unchanged when options are omitted. Do not monkey-patch Node ESM builtins.
  - In Vitest fake-timer tests expecting rejection, attach `expect(promise).rejects.toThrow(...)` *before* calling `await vi.advanceTimersByTimeAsync(...)`.
  - In Rust tests, use `tokio::time::pause()` or env timeout overrides (`AMARAN_DESKTOP_PENDING_TIMEOUT_MS`, `AMARAN_DESKTOP_THROTTLE_MS`).
- **BLE silent-fixture proxy invariants** (see `.agents/skills/ble-daemon-testing/SKILL.md` for full details):
  - Track per-fixture `lastHeard` timestamps on the *current* connection and clear `lastHeard` on connect/reconnect so pre-reconnect replies never vouch for an unproven proxy; keep per-fixture silence cooldowns across reconnects.
  - Do not disconnect/reconnect the proxy when another fixture answered on the current connection (proven proxy) or while the failing fixture is cooling down — except after consecutive proxy write timeouts (which prove the proxy link itself is wedged), subject to the shared 1/min forced-reconnect rate limit (`forcedAt`).
  - Read last-known-good fixtures first and cooling-down fixtures last (giving cooling fixtures a single read attempt), while returning results in the caller's requested order.

## Rust Integration Test Layout & Compute Hygiene

- **Consolidated Rust integration tests**: Keep one integration test binary per crate (`rust/crates/<crate>/tests/integration.rs`). Add new integration test modules under `rust/crates/<crate>/tests/integration/<module>.rs` and register them in `tests/integration.rs` via `#[path = "integration/<module>.rs"] mod <module>;`. Only create standalone `tests/<name>.rs` binaries for tests that mutate process-wide environment variables (such as `ble_daemon.rs` / `ble_daemon_explicit_dir.rs`).
- **Keep Cargo invocations `--workspace`-consistent**: Avoid alternating `cargo test -p <crate>` with `cargo clippy --workspace --all-targets`. Varying the target set changes feature unification across workspace crates and forces unnecessary full recompiles (~26s) and duplicate artifacts in `rust/target/debug/deps`. Always use `--workspace` (with `-- <filter>` to narrow tests).
- **Iterate narrow, verify broad**: During edit loops, prefer targeted runs (`./node_modules/.bin/vitest run <file>` or `npm test -- <file>`, `cargo test --workspace --locked -- <filter>`, `npm run check`, `npm run typecheck`, `npm run verify:fast`) and run full `npm run verify` + `npm run rust:check` + `npm run rust:test` before committing/pushing.
- **Right-size `agent-coord` leases**: Measured `amaran-cli` packaging peaks are `< 1` core and `< 1 GB` RAM; avoid over-reserving `4` cores / `4 GB` unless running a full release build under heavy load.
- **Bound Vitest workers on shared hosts**: `vitest.config.ts` honors `VITEST_MAX_WORKERS` or `COMPUTE_LEASE_CORES` and caps default workers at `min(4, max(2, floor(cpus / 2)))` to limit concurrent Node worker memory and CPU contention.
