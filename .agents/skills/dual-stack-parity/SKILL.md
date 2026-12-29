---
name: dual-stack-parity
description: >-
  Dual-stack TypeScript (src/) + Rust (rust/crates/) + classic browser dashboard
  (dashboard/) parity workflow, native language idioms, consolidated Rust
  integration tests, and full pre-push verification gates for amaran-cli.
---

# Dual-Stack Parity & Verification Workflow

Use this workflow whenever implementing or updating features that span TypeScript, Rust, or the web dashboard in `amaran-cli`.

## 1. Keep Wire Parity, Write Native Idioms

Keep JSON wire shapes, CLI subcommands/flags, and runtime semantics identical across TypeScript and Rust without porting language quirks across stacks:

- **TypeScript (`src/`)**:
  - ESM (`"type": "module"`) with `moduleResolution: "NodeNext"`: always use explicit `.js` (or `.mjs`) extensions on relative imports (`import type { ... } from './types.js'`).
  - Idiomatic `camelCase` interfaces/properties, string-literal unions, `strict: true`, and thrown `Error`s for invalid input.
  - Format to Biome conventions (single quotes, semicolons, 2-space indent, 120-char width, no unused variables, no `@deprecated` API calls).
- **Rust (`rust/crates/`)**:
  - Edition 2024, MSRV 1.89.
  - Keep Rust struct fields and functions in `snake_case`; never use `#[allow(non_snake_case)]` or `camelCase` Rust identifiers. Emit `camelCase` keys only at the JSON wire boundary (`#[serde(rename_all = "camelCase")]` or dedicated JSON serialization).
  - Represent durations internally with `std::time::Duration` (convert to milliseconds when serializing to wire JSON).
  - Represent closed sets with typed `enum`s and fallible/validation paths with `Result<T, E>` (no `.unwrap()` in library code).

## 2. Consolidated Rust Integration Tests

- Each workspace crate compiles integration tests into a single binary (`rust/crates/<crate>/tests/integration.rs`).
- Place new integration test modules at `rust/crates/<crate>/tests/integration/<module>.rs` and register them in `rust/crates/<crate>/tests/integration.rs`:
  ```rust
  #[path = "integration/<module>.rs"]
  mod <module>;
  ```
- Do **not** add standalone `tests/<module>.rs` files unless the test mutates process-wide environment variables (e.g. `AMARAN_CLI_CONFIG_DIR` in `ble_daemon.rs`).
- Always invoke Cargo with `--workspace` (never `cargo test -p <crate>`); narrow runs with `cargo test --workspace --locked -- <filter>`.

## 3. Dashboard Classic Script & Sync

- `dashboard/dashboard.js` runs directly in `<script src="/dashboard.js">` without a bundler or `type="module"`. Never add ES `import`/`export` statements or TS syntax there.
- Keep `dashboard/` and `rust/crates/amaran-ble/dashboard/` identical (`diff -rq dashboard rust/crates/amaran-ble/dashboard`).
- Check syntax with `node --check dashboard/dashboard.js`.

## 4. Complete Verification Checklist

`npm run verify` only covers Node/TypeScript (`check`, `lint:deprecations`, `build`, `test`). Before finishing a cross-stack change, run all applicable gates:

1. TypeScript/Node: `npm run verify` (includes Biome `check`, ESLint `lint:deprecations`, `build`, `test`)
2. Rust: `(cd rust && cargo fmt --all)` followed by `npm run rust:check && npm run rust:test`
3. Dashboard (when touched): `node --check dashboard/dashboard.js && diff -rq dashboard rust/crates/amaran-ble/dashboard`
