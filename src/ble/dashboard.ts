import { createHash } from 'node:crypto';
import { type BigIntStats, existsSync, readFileSync, statSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';
import { z } from 'zod';
import type { MaxLuxCalibration } from '../config.js';
import { interpolateMaxLux } from '../daylightSimulation/mathUtil.js';
import { inferSimulatedKelvin } from './colors.js';
import { FanStateSchema } from './fan.js';
import { SavedStateSchema, sameFixtureState } from './library.js';
import { atomicJson } from './storage.js';
import type { FanState, FixtureState } from './telink.js';

export const DashboardFontSchema = z.enum(['system', 'atkinson-hyperlegible']);
export type DashboardFont = z.infer<typeof DashboardFontSchema>;

export const DashboardSettingsSchema = z
  .object({
    version: z.literal(1),
    title: z.string().trim().min(1).max(80),
    refreshSeconds: z.number().int().min(5).max(300),
    defaultTransitionSeconds: z.number().min(0.5).max(20),
    fixtureOrder: z.array(z.string()).max(128),
    fixtureLabels: z.record(z.string().trim().min(1).max(80)),
    font: DashboardFontSchema.default('system'),
    maxBrightness: z.number().min(0).max(100).optional(),
  })
  .strict()
  .transform(({ maxBrightness: _legacyMaxBrightness, ...settings }) => settings);

export const DashboardStatusSchema = z
  .object({
    version: z.literal(1),
    updatedAt: z.string().datetime(),
    connected: z.boolean(),
    lighting: z.record(SavedStateSchema),
    fans: z.record(FanStateSchema),
    simulatedCct: z.record(z.number().int().min(1000).max(20000).nullable()).default({}),
    estimatedLux: z.record(z.number().nonnegative().nullable()).default({}),
  })
  .strict();

export type DashboardSettings = z.infer<typeof DashboardSettingsSchema>;
export type DashboardStatus = z.infer<typeof DashboardStatusSchema>;

export function fullOutputLux(calibration: MaxLuxCalibration | undefined, kelvin: number): number | null {
  if (calibration === undefined) return null;
  return typeof calibration === 'number' ? calibration : interpolateMaxLux(kelvin, calibration);
}

export function brightnessForLux(
  calibration: MaxLuxCalibration | undefined,
  kelvin: number,
  targetLux: number
): number | null {
  const fullOutput = fullOutputLux(calibration, kelvin);
  if (fullOutput === null || fullOutput <= 0) return null;
  return Math.max(0, Math.min(100, Math.round((targetLux / fullOutput) * 100)));
}

export function estimateLux(
  calibration: MaxLuxCalibration | undefined,
  state: FixtureState,
  simulatedCct?: number
): number | null {
  if (state.sleep) return 0;
  const kelvin = state.mode === 'cct' ? state.cct : state.mode === 'hsi' ? simulatedCct : undefined;
  if (kelvin === undefined) return null;
  const fullOutput = fullOutputLux(calibration, kelvin);
  if (fullOutput === null) return null;
  return Math.round((fullOutput * state.intensity) / 1000);
}

export function simulatedCctForState(
  state: FixtureState,
  nativeMin: number,
  nativeMax: number,
  model?: string
): number | undefined {
  return state.mode === 'hsi' ? inferSimulatedKelvin(state.hue, state.sat, nativeMin, nativeMax, model) : undefined;
}

const defaults = (keys: string[]): DashboardSettings => ({
  version: 1,
  title: 'Amaran Control',
  refreshSeconds: 10,
  defaultTransitionSeconds: 2,
  fixtureOrder: keys,
  fixtureLabels: {},
  font: 'system',
});

const ISO_DATETIME_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$/;
const DASHBOARD_STATUS_KEYS = new Set([
  'version',
  'updatedAt',
  'connected',
  'lighting',
  'fans',
  'simulatedCct',
  'estimatedLux',
]);
const SAVED_STATE_KEYS = new Set([
  'sleep',
  'intensity',
  'mode',
  'cct',
  'gm',
  'hue',
  'sat',
  'effect',
  'frequency',
  'speed',
  'trigger',
  'palette',
  'observedAt',
  'fan',
]);

function sameStringArray(a: readonly string[] | undefined, b: readonly string[] | undefined): boolean {
  if (a === b) return true;
  if (!a || !b || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

function sameFanState(a: FanState, b: FanState): boolean {
  if (!b || typeof b !== 'object' || !b.supported || typeof b.supported !== 'object') return false;
  return (
    a.mode === b.mode &&
    a.speed === b.speed &&
    a.temperature === b.temperature &&
    a.highTemperature === b.highTemperature &&
    a.modeName === b.modeName &&
    a.rpmStatus === b.rpmStatus &&
    a.supported.silent === b.supported.silent &&
    a.supported.low === b.supported.low &&
    a.supported.medium === b.supported.medium &&
    a.supported.high === b.supported.high &&
    a.supported.off === b.supported.off &&
    a.supported.max === b.supported.max &&
    a.supported.smart === b.supported.smart &&
    a.supported.manual === b.supported.manual &&
    sameStringArray(a.allowedModes, b.allowedModes)
  );
}

function sameRecord<T>(a: Record<string, T>, b: Record<string, T> | undefined, eq: (x: T, y: T) => boolean): boolean {
  if (!b || typeof b !== 'object' || Array.isArray(b)) return false;
  const aKeys = Object.keys(a);
  const bKeys = Object.keys(b);
  if (aKeys.length !== bKeys.length) return false;
  for (let i = 0; i < aKeys.length; i++) {
    const key = aKeys[i];
    if (key !== bKeys[i] || !eq(a[key], b[key])) return false;
  }
  return true;
}

function sameSavedState(a: FixtureState, b: FixtureState): boolean {
  if (!b || typeof b !== 'object' || Array.isArray(b)) return false;
  if (typeof b.observedAt !== 'string' || !ISO_DATETIME_RE.test(b.observedAt)) return false;
  for (const key of Object.keys(b)) if (!SAVED_STATE_KEYS.has(key)) return false;
  if (b.fan !== undefined) {
    if (!b.fan || typeof b.fan !== 'object' || Array.isArray(b.fan)) return false;
    for (const key of Object.keys(b.fan)) if (key !== 'mode' && key !== 'rpm') return false;
  }
  return sameFixtureState(a, b);
}

/**
 * Whether two dashboard snapshots have identical lighting, fan, lux and
 * connectivity state (ignoring `updatedAt` and per-fixture `observedAt`).
 */
export function sameDashboardSnapshot(a: DashboardStatus, b: DashboardStatus): boolean {
  if (!b || typeof b !== 'object' || Array.isArray(b)) return false;
  for (const key of Object.keys(b)) if (!DASHBOARD_STATUS_KEYS.has(key)) return false;
  if (typeof b.updatedAt !== 'string' || !ISO_DATETIME_RE.test(b.updatedAt)) return false;
  return (
    a.version === b.version &&
    a.connected === b.connected &&
    sameRecord(a.lighting, b.lighting, sameSavedState) &&
    sameRecord(a.fans, b.fans, sameFanState) &&
    sameRecord(a.simulatedCct, b.simulatedCct ?? {}, (x, y) => x === y) &&
    sameRecord(a.estimatedLux, b.estimatedLux ?? {}, (x, y) => x === y)
  );
}

function cloneFixtureState(state: FixtureState): FixtureState {
  return state.fan ? { ...state, fan: { ...state.fan } } : { ...state };
}

function cloneFanState(fan: FanState): FanState {
  return {
    ...fan,
    supported: { ...fan.supported },
    ...(fan.allowedModes ? { allowedModes: [...fan.allowedModes] } : {}),
  };
}

function cloneDashboardStatus(status: DashboardStatus): DashboardStatus {
  const lighting: Record<string, FixtureState> = {};
  for (const [key, state] of Object.entries(status.lighting)) {
    lighting[key] = cloneFixtureState(state);
  }
  const fans: Record<string, FanState> = {};
  for (const [key, fan] of Object.entries(status.fans)) {
    fans[key] = cloneFanState(fan);
  }
  return {
    version: 1,
    updatedAt: status.updatedAt,
    connected: status.connected,
    lighting,
    fans,
    simulatedCct: { ...(status.simulatedCct ?? {}) },
    estimatedLux: { ...(status.estimatedLux ?? {}) },
  };
}

export class DashboardStore {
  private settings: DashboardSettings;
  private status?: DashboardStatus;
  private persistedStatus?: DashboardStatus;
  private settingsGeneration = 1;
  private statusGeneration = 1;
  private settingsJsonCache?: { generation: number; buffer: Buffer };
  private statusJsonCache?: { generation: number; buffer: Buffer };
  private statusSseFrameCache?: { generation: number; buffer: Buffer };
  private readonly settingsFile?: string;
  private readonly statusFile?: string;

  constructor(directory?: string, fixtureKeys: string[] = []) {
    this.settingsFile = directory ? path.join(directory, 'dashboard-settings.json') : undefined;
    this.statusFile = directory ? path.join(directory, 'dashboard-status.json') : undefined;
    const settingsExisted = !!this.settingsFile && existsSync(this.settingsFile);
    const persistedSettings =
      settingsExisted && this.settingsFile
        ? (JSON.parse(readFileSync(this.settingsFile, 'utf8')) as unknown)
        : undefined;
    this.settings =
      persistedSettings === undefined ? defaults(fixtureKeys) : DashboardSettingsSchema.parse(persistedSettings);
    if (this.statusFile && existsSync(this.statusFile)) {
      this.status = DashboardStatusSchema.parse(JSON.parse(readFileSync(this.statusFile, 'utf8')));
      this.persistedStatus = this.status;
    }
    this.settings = this.normalizeOrder(this.settings, fixtureKeys);
    if (this.settingsFile && (!settingsExisted || JSON.stringify(persistedSettings) !== JSON.stringify(this.settings)))
      atomicJson(this.settingsFile, this.settings);
  }

  getSettings(): DashboardSettings {
    return structuredClone(this.settings);
  }

  /** Pre-serialized immutable `{"ok":true,"result":...}` JSON payload for `GET /dashboard/settings`. */
  getSettingsJson(): Buffer {
    if (this.settingsJsonCache && this.settingsJsonCache.generation === this.settingsGeneration) {
      return this.settingsJsonCache.buffer;
    }
    const buffer = Buffer.from(JSON.stringify({ ok: true, result: this.settings }), 'utf8');
    this.settingsJsonCache = { generation: this.settingsGeneration, buffer };
    return buffer;
  }

  updateSettings(value: unknown, fixtureKeys: string[]): DashboardSettings {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
      throw new Error('Expected a settings object');
    }
    const next = DashboardSettingsSchema.parse({ ...this.settings, ...value, version: 1 });
    const allowed = new Set(fixtureKeys);
    if (next.fixtureOrder.some((key) => !allowed.has(key))) throw new Error('Fixture order contains an unknown key');
    if (new Set(next.fixtureOrder).size !== next.fixtureOrder.length)
      throw new Error('Fixture order contains duplicate keys');
    for (const key of Object.keys(next.fixtureLabels))
      if (!allowed.has(key)) throw new Error(`Fixture label contains unknown key: ${key}`);
    this.settings = this.normalizeOrder(next, fixtureKeys);
    this.settingsGeneration++;
    this.settingsJsonCache = undefined;
    if (this.settingsFile) atomicJson(this.settingsFile, this.settings);
    return this.getSettings();
  }

  getStatus(): DashboardStatus | undefined {
    return this.status ? structuredClone(this.status) : undefined;
  }

  /** Pre-serialized immutable `{"ok":true,"result":...}` JSON payload for `GET /dashboard/status-cache`. */
  getStatusJson(): Buffer | undefined {
    if (!this.status) return undefined;
    if (this.statusJsonCache && this.statusJsonCache.generation === this.statusGeneration) {
      return this.statusJsonCache.buffer;
    }
    const buffer = Buffer.from(JSON.stringify({ ok: true, result: this.status }), 'utf8');
    this.statusJsonCache = { generation: this.statusGeneration, buffer };
    return buffer;
  }

  /** Pre-serialized immutable `event: status\ndata: ...\n\n` SSE frame for `/events`. */
  getStatusSseFrame(): Buffer | undefined {
    if (!this.status) return undefined;
    if (this.statusSseFrameCache && this.statusSseFrameCache.generation === this.statusGeneration) {
      return this.statusSseFrameCache.buffer;
    }
    const buffer = Buffer.from(`event: status\ndata: ${JSON.stringify(this.status)}\n\n`, 'utf8');
    this.statusSseFrameCache = { generation: this.statusGeneration, buffer };
    return buffer;
  }

  saveStatus(value: DashboardStatus): DashboardStatus {
    if (this.persistedStatus && sameDashboardSnapshot(this.persistedStatus, value)) {
      const normalized = cloneDashboardStatus(value);
      this.status = normalized;
      this.statusGeneration++;
      this.statusJsonCache = undefined;
      this.statusSseFrameCache = undefined;
      return cloneDashboardStatus(normalized);
    }
    const parsed = DashboardStatusSchema.parse(value);
    if (this.statusFile) atomicJson(this.statusFile, parsed);
    this.status = parsed;
    this.persistedStatus = parsed;
    this.statusGeneration++;
    this.statusJsonCache = undefined;
    this.statusSseFrameCache = undefined;
    return cloneDashboardStatus(parsed);
  }

  private normalizeOrder(settings: DashboardSettings, fixtureKeys: string[]): DashboardSettings {
    const allowed = new Set(fixtureKeys);
    return {
      ...settings,
      fixtureOrder: [
        ...settings.fixtureOrder.filter((key) => allowed.has(key)),
        ...fixtureKeys.filter((key) => !settings.fixtureOrder.includes(key)),
      ],
      fixtureLabels: Object.fromEntries(Object.entries(settings.fixtureLabels).filter(([key]) => allowed.has(key))),
    };
  }
}

export const DASHBOARD_DIR_ENV = 'AMARAN_DASHBOARD_DIR';

export type DashboardAsset = 'dashboard.html' | 'dashboard.css' | 'dashboard.js' | 'favicon.svg';
export type DashboardBinaryAsset =
  | 'fonts/atkinson-hyperlegible-next-latin-400.woff2'
  | 'fonts/atkinson-hyperlegible-next-latin-700.woff2';

const PACKAGE_DASHBOARD_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../dashboard');

export function resolveDashboardDir(overrideDir?: string): string {
  const configured = overrideDir?.trim() || process.env[DASHBOARD_DIR_ENV]?.trim();
  if (configured) return configured;
  return PACKAGE_DASHBOARD_DIR;
}

export interface CachedDashboardAsset {
  bytes: Buffer;
  text: string;
  etag: string;
  gzip?: Buffer;
}

export interface CachedDashboardBinaryAsset {
  bytes: Buffer;
  etag: string;
}

interface AssetCacheEntry {
  mtimeNs: bigint;
  size: bigint;
  ino: bigint;
  bytes: Buffer;
  text?: string;
  etag: string;
  gzip?: Buffer;
}

const ASSET_CACHE_MAX = 64;
const assetCache = new Map<string, AssetCacheEntry>();

function computeAssetEtag(bytes: Buffer): string {
  const hash = createHash('sha256').update(bytes).digest('hex').slice(0, 32);
  return `W/"${hash}"`;
}

function readCachedAssetEntry(file: string, name: string, dir: string, compressible: boolean): AssetCacheEntry {
  let stat: BigIntStats;
  try {
    stat = statSync(file, { bigint: true });
  } catch {
    assetCache.delete(file);
    throw new Error(`Dashboard asset ${name} not found in ${dir} (set --dashboard-dir or ${DASHBOARD_DIR_ENV})`);
  }

  const mtimeMs = Number(stat.mtimeNs / 1_000_000n);
  const racyWindowMs = stat.mtimeNs % 1_000_000_000n === 0n ? 1100 : 25;
  const isRacy = Math.abs(Date.now() - mtimeMs) < racyWindowMs;
  const cached = assetCache.get(file);

  if (!isRacy && cached && cached.mtimeNs === stat.mtimeNs && cached.size === stat.size && cached.ino === stat.ino) {
    return cached;
  }

  const bytes = readFileSync(file);
  if (cached && bytes.equals(cached.bytes)) {
    cached.mtimeNs = stat.mtimeNs;
    cached.size = stat.size;
    cached.ino = stat.ino;
    return cached;
  }

  const etag = computeAssetEtag(bytes);
  let gzip: Buffer | undefined;
  if (compressible) {
    const compressed = gzipSync(bytes, { level: 6 });
    if (compressed.length < bytes.length) gzip = compressed;
  }

  const entry: AssetCacheEntry = {
    mtimeNs: stat.mtimeNs,
    size: stat.size,
    ino: stat.ino,
    bytes,
    text: compressible ? bytes.toString('utf8') : undefined,
    etag,
    gzip,
  };
  if (assetCache.size >= ASSET_CACHE_MAX) {
    const oldest = assetCache.keys().next().value;
    if (oldest !== undefined) assetCache.delete(oldest);
  }
  assetCache.set(file, entry);
  return entry;
}

export function readDashboardAssetEntry(name: DashboardAsset, overrideDir?: string): CachedDashboardAsset {
  const dir = resolveDashboardDir(overrideDir);
  const file = path.join(dir, name);
  const entry = readCachedAssetEntry(file, name, dir, true);
  if (entry.text === undefined) entry.text = entry.bytes.toString('utf8');
  return {
    bytes: entry.bytes,
    text: entry.text,
    etag: entry.etag,
    gzip: entry.gzip,
  };
}

export function readDashboardBinaryAssetEntry(
  name: DashboardBinaryAsset,
  overrideDir?: string
): CachedDashboardBinaryAsset {
  const dir = resolveDashboardDir(overrideDir);
  const file = path.join(dir, name);
  const entry = readCachedAssetEntry(file, name, dir, false);
  return {
    bytes: entry.bytes,
    etag: entry.etag,
  };
}

export function readDashboardAsset(name: DashboardAsset, overrideDir?: string): string {
  return readDashboardAssetEntry(name, overrideDir).text;
}

export function readDashboardBinaryAsset(name: DashboardBinaryAsset, overrideDir?: string): Buffer {
  return readDashboardBinaryAssetEntry(name, overrideDir).bytes;
}
