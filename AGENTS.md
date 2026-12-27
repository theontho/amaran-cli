# Repository Notes

## Commands

- Install dependencies with `npm ci`.
- Run formatting and lint checks with `npm run check`.
- Run deprecation linting with `npm run lint:deprecations` (or `npm run lint:deprecations:fast` for multi-worker ESLint).
- Run Rust checks and tests with `npm run rust:check` and `npm run rust:test`.
- Type-check with `npm run typecheck`.
- Build with `npm run build`.
- Run tests with `npm test`.
- Run the full local gate with `npm run verify`.

## CLI Config

- Runtime config is stored at the platform config path returned by `src/config.ts`.
- Set `AMARAN_CLI_CONFIG_DIR` for tests or isolated manual runs.
- The legacy `~/.amaran-cli.json` file is still read when no new config file exists, but writes go to the platform config path.

## Development Notes

- Keep CLI behavior testable without touching real user config.
- Prefer small, focused changes and preserve the existing Commander command structure.
- Do not remove legacy config support unless a migration plan is explicitly requested.

## Compute & Agent Workflow Hygiene

- **Keep Cargo invocations `--workspace`-consistent**: Avoid alternating `cargo test -p <crate>` with `cargo clippy --workspace --all-targets`. Varying the target set changes feature unification across workspace crates and forces unnecessary full recompiles (~26s) and duplicate artifacts in `rust/target/debug/deps`.
- **Iterate narrow, verify broad**: During edit loops, prefer targeted runs (`./node_modules/.bin/vitest run <file>` or `npm test -- <file>` to skip `npx` startup overhead, `cargo test --workspace -- <filter>`, `npm run check`, `npm run typecheck`, `npm run verify:fast`, `npm run rust:check`, `npm run rust:test`) and reserve full `npm run verify` and `cargo clippy --workspace --all-targets -- -D warnings` for final validation before committing/pushing.
- **Right-size `agent-coord` leases**: Measured `amaran-cli` packaging peaks are `< 1` core and `< 1 GB` RAM; avoid over-reserving `4` cores / `4 GB` unless running a full release build under heavy load.
- **Bound Vitest workers on shared hosts**: `vitest.config.ts` honors `VITEST_MAX_WORKERS` or `COMPUTE_LEASE_CORES` and caps default workers at `min(4, max(2, floor(cpus / 2)))` to limit concurrent Node worker memory and CPU contention.
