# Amaran Desktop WebSocket API — Remaining Gaps

This document tracks remaining gaps in the **Amaran Desktop WebSocket backend** (`--backend desktop`) compared to the official OpenAPI spec (https://tools.sidus.link/openapi/docs/protocol).

> **Note:** The default **direct Bluetooth Mesh daemon** (`--backend ble`) already implements verified state readback, bounded retries, command batching, real-time SSE (`/events`), per-fixture presets/scenes/quickshots, and native effects.

## Desktop WebSocket Backend Notes

1. **Error Handling**:
   - [x] Timeout handling for commands
   - [/] Error code mapping and user-facing messages
   - [ ] Automatic retry logic for transient Desktop WebSocket failures

2. **Known Desktop Limitations**:
   - Some Desktop commands are not supported on all fixture models or Desktop app versions.
   - Desktop does not push unsolicited fixture state change events over its local WebSocket API.
