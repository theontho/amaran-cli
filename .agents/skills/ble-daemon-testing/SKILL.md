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

A single fixture unplugged at the wall must never force the shared BLE mesh proxy into a reconnect loop, while a genuinely dead or unproven proxy must still reconnect. Model this directly after `src/ble/controller.ts` with two maps keyed by fixture address:

- `lastHeard: Map<address, timestamp>` — per-connection reply timestamps (cleared on every connect/reconnect).
- `silent: Map<address, { until: timestamp; misses: number }>` — persistent across reconnects (cooldown `min(60_000 * 2 ** (misses - 1), 120_000)` ms; deleted as soon as the fixture answers).

Use four small helpers (kept simple — avoid duplicating timing branches):

1. `onConnected()` — called whenever `link.connect()` runs (including when `link.ready` was `false`): `this.lastHeard.clear()` (keep `silent` cooldowns).
2. `onHeard(addr)` — `const t = this.now(); this.lastHeard.set(addr, t); this.silent.delete(addr);`
3. `onMissed(addr)` — `const t = this.now(); const cur = this.silent.get(addr); if (cur && t < cur.until) return; const misses = (cur?.misses ?? 0) + 1; const ms = Math.min(60_000 * 2 ** (misses - 1), 120_000); this.silent.set(addr, { until: t + ms, misses });`
4. `mayReconnectFor(addr)` — enforces the controller's shared 1/min forced-reconnect limit (`forcedAt`): `const t = this.now(); if (this.forcedAt !== undefined && t - this.forcedAt < 60_000) return false; const proven = [...this.lastHeard].some(([other, at]) => other !== addr && t - at <= 300_000); const cooling = (this.silent.get(addr)?.until ?? 0) > t; return !proven && !cooling;`

Read flow:

- **Single read (`readOne(addr)`)**: call `ensureConnected()` (running `onConnected()` if it connects). Give cooling fixtures **1** read attempt and non-cooling fixtures **2** attempts. On reply, call `onHeard(addr)` and return. After attempts fail: exclude consecutive proxy write timeouts (two consecutive GATT write timeouts mean the proxy link itself is wedged, so reconnect even if another fixture recently answered or the target is cooling); otherwise check `mayReconnectFor(addr)` *before* `onMissed(addr)` and if true, record `forcedAt = this.now()`, `disconnect()`, `connect()` (calling `onConnected()`), retry `readState(addr)` once (if that succeeds, `onHeard(addr)` and return). On final failure, call `onMissed(addr)` and rethrow.
- **Batch read (`readAll(addresses)`)**: partition `addresses` into (a) heard on the current connection (most recent `lastHeard` first), (b) unheard & non-cooling, and (c) cooling last. Read in that order into a temporary map/list, then populate the returned `states` `Map` in the **caller's requested `addresses` order** and collect `{ address, error }` in `failures` without aborting healthy fixtures.

## 2. Clocks & Fast Deterministic Tests

- **Never sleep in real time** inside tests (`setTimeout`, `delay(200..500)`, or fixed polling loops).
- Inject optional timing hooks in constructors (`options?: { delayMs?: (ms: number, signal?: AbortSignal) => Promise<void>; now?: () => number; timeScale?: number }`) and keep real production defaults (`delay`, `Date.now`) when options are omitted.
- Avoid monkey-patching Node ESM builtins (`node:timers/promises`); use dependency injection or Vitest fake timers.
- In Vitest fake-timer tests, attach `.rejects.toThrow(...)` *before* awaiting `vi.advanceTimersByTimeAsync(...)` to avoid unhandled promise rejections.
- In Rust (`rust/crates/amaran-ble/src/clock.rs`), use `monotonic_ms()` for durations, fades, timelines, and backoff, and `now_ms()` for persisted wall-clock expiries.
- Always test against fake `MeshLink` doubles and isolated `AMARAN_CLI_CONFIG_DIR` temp dirs — never real Bluetooth hardware or real user config.
