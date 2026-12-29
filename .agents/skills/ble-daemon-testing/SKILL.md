---
name: ble-daemon-testing
description: >-
  BLE mesh proxy controller invariants, silent-fixture handling, and fast
  deterministic testing conventions for amaran-cli (TypeScript and Rust).
  Activate when editing BLE controllers, transports, daemons, or BLE tests.
---

# BLE Daemon & Controller Testing Guide

Use this workflow whenever modifying `src/ble/`, `rust/crates/amaran-ble/`, or BLE unit/integration tests.

## 1. Silent-Fixture & Proxy Connection Invariants

A single fixture unplugged at the wall must never force the shared BLE mesh proxy into a reconnect loop, while a genuinely dead or unproven proxy must still reconnect. Model this with three simple maps keyed by fixture address:

- `lastHeard: Map<address, timestamp>` — per-connection reply timestamps (cleared on every connect/reconnect).
- `cooldownUntil: Map<address, timestamp>` and `cooldownMs: Map<address, ms>` — persistent across reconnects (initial `60_000` ms, doubling to `120_000` ms max on misses after cooldown ends; deleted as soon as the fixture answers).

Transitions:

1. **Connect / reconnect (`ensureConnected` / `reconnect`)**: whenever `link.connect()` runs (including when `link.ready` was `false`), **clear `lastHeard`** while keeping `cooldownUntil`/`cooldownMs`. A reply before a disconnect must never vouch for a new, unproven proxy.
2. **Fixture reply**: record `lastHeard.set(addr, now())` and clear its cooldown (`cooldownUntil.delete(addr)`, `cooldownMs.delete(addr)`).
3. **Fixture miss**:
   - A proxy is **proven** if any *other* fixture has `now() - lastHeard.get(other) <= 300_000` on the current connection.
   - A fixture is **cooling** if `now() < (cooldownUntil.get(addr) ?? 0)`.
   - If the fixture is **not** cooling and the proxy is **not** proven, disconnect + reconnect (clearing `lastHeard`) and retry once; otherwise do **not** disconnect the proxy.
   - Record/advance cooldown on failure (if not already cooling, double `cooldownMs` up to `120_000` starting from `60_000` and set `cooldownUntil = now() + nextMs`).
4. **Batch reads (`readAll` / snapshot / fan reads)**:
   - Order reads: (a) fixtures heard on the current connection (most recent first), (b) unknown/unheard non-cooling fixtures, (c) cooling fixtures last.
   - Cooling fixtures get **1 read attempt** (non-cooling get 2 attempts before considering reconnect).
   - Return `states` in the **caller's requested order** and record per-fixture failures without aborting healthy fixtures.

## 2. Clocks & Fast Deterministic Tests

- **Never sleep in real time** inside tests (`setTimeout`, `delay(200..500)`, or fixed polling loops).
- Inject optional timing hooks in constructors (`options?: { delayMs?: (ms: number, signal?: AbortSignal) => Promise<void>; now?: () => number; timeScale?: number }`) and keep real production defaults (`delay`, `Date.now`) when options are omitted.
- Avoid monkey-patching Node ESM builtins (`node:timers/promises`); use dependency injection or Vitest fake timers.
- In Vitest fake-timer tests, attach `.rejects.toThrow(...)` *before* awaiting `vi.advanceTimersByTimeAsync(...)` to avoid unhandled promise rejections.
- In Rust (`rust/crates/amaran-ble/src/clock.rs`), use `monotonic_ms()` for durations, fades, timelines, and backoff, and `now_ms()` for persisted wall-clock expiries.
- Always test against fake `MeshLink` doubles and isolated `AMARAN_CLI_CONFIG_DIR` temp dirs — never real Bluetooth hardware or real user config.
