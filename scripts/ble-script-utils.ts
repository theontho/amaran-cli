import { mkdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { z } from 'zod';
import { MeshCrypto } from '../src/ble/crypto.js';
import { SavedStateSchema } from '../src/ble/library.js';
import { loadMeshConfig, type MeshConfig, meshDirectory, SequenceStore } from '../src/ble/storage.js';
import { MeshTransport } from '../src/ble/transport.js';

export const DEFAULT_BLE_URL = process.env.AMARAN_BLE_URL ?? 'http://127.0.0.1:2708';

export type DaemonRequestFn = (route: string, body?: object, method?: string) => Promise<unknown>;
export type OverrideSnapshot = Record<string, number | 'never'>;

export function writeArtifactJson(filePath: string, data: unknown): void {
  mkdirSync(path.dirname(filePath), { recursive: true });
  writeFileSync(filePath, JSON.stringify(data, null, 2), { mode: 0o600 });
}

export async function withMeshTransport<T>(
  fn: (ctx: { config: MeshConfig; transport: MeshTransport }) => Promise<T>,
  options: { config?: MeshConfig; debug?: boolean } = {}
): Promise<T> {
  const config = options.config ?? loadMeshConfig();
  const crypto = new MeshCrypto(config.netKey, config.appKey);
  const sequence = new SequenceStore(meshDirectory(), crypto.networkId.toString('hex'), config.source);
  const transport = new MeshTransport(config, sequence, options.debug);
  try {
    await transport.connect();
    return await fn({ config, transport });
  } finally {
    await transport.disconnect();
    sequence.close();
  }
}

export function createDaemonRequest(base = DEFAULT_BLE_URL, records?: unknown[]): DaemonRequestFn {
  return async function request(route: string, body?: object, method = body ? 'POST' : 'GET'): Promise<unknown> {
    const response = await fetch(`${base}${route}`, {
      method,
      headers: { connection: 'close', ...(body ? { 'content-type': 'application/json' } : {}) },
      ...(body ? { body: JSON.stringify(body) } : {}),
      signal: AbortSignal.timeout(60_000),
    });
    const data = z
      .object({ ok: z.boolean(), result: z.unknown().optional(), error: z.string().optional() })
      .parse(await response.json());
    if (!response.ok || !data.ok) throw new Error(`${route}: ${data.error ?? response.status}`);
    records?.push({ route, body, result: data.result });
    return data.result;
  };
}

export async function readLightState(request: DaemonRequestFn, key: string) {
  return SavedStateSchema.parse(await request(`/lights/${encodeURIComponent(key)}/state`));
}

export async function snapshotOverrides(request: DaemonRequestFn): Promise<OverrideSnapshot> {
  const remaining = z
    .record(z.union([z.number(), z.literal('never')]))
    .parse(await request('/overrides', { targets: 'all' }));
  const now = Date.now();
  return Object.fromEntries(
    Object.entries(remaining).map(([key, ms]) => [key, ms === 'never' ? 'never' : ms > 0 ? now + ms : 0])
  );
}

export async function restoreOverrides(
  request: DaemonRequestFn,
  snapshot: OverrideSnapshot,
  failures: string[]
): Promise<void> {
  for (const [key, until] of Object.entries(snapshot)) {
    try {
      const minutes = until === 'never' ? 'never' : Math.max(0, (until - Date.now()) / 60_000);
      await request('/overrides', { targets: [key], minutes });
    } catch (error) {
      failures.push(`Restore override ${key}: ${error}`);
    }
  }
}
