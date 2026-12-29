import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join } from 'node:path';
import { z } from 'zod';

export const CONFIG_DIR_ENV = 'AMARAN_CLI_CONFIG_DIR';
export const APP_NAME = 'amaran-cli';

const legacyConfigPath = join(homedir(), '.amaran-cli.json');

export const MaxLuxCalibrationSchema = z.union([
  z.number().positive(),
  z.record(z.string(), z.number().positive()).transform((value, ctx) => {
    const normalized: Record<string, number> = {};
    let hasError = false;
    for (const [key, entry] of Object.entries(value)) {
      const trimmed = key.trim();
      const kelvin = trimmed.length > 0 ? Number(trimmed) : Number.NaN;
      if (!Number.isFinite(kelvin) || kelvin <= 0) {
        ctx.addIssue({
          code: z.ZodIssueCode.custom,
          path: [key],
          message: `Invalid maxLux color temperature: ${key}`,
        });
        hasError = true;
        continue;
      }
      normalized[String(kelvin)] = entry;
    }
    return hasError ? z.NEVER : normalized;
  }),
]);
export type MaxLuxCalibration = z.infer<typeof MaxLuxCalibrationSchema>;

/**
 * Built-in full-output lux at 1 m per fixture model, from the manufacturer's
 * bare-head ("no accessory") photometrics (see docs/PHOTOMETRICS.md); the 150c curve also covers its
 * calibrated simulated range. `maxLuxByModel` in config.json overrides these,
 * and they take precedence over the model-agnostic `maxLux`.
 */
export const DEFAULT_MAX_LUX_BY_MODEL: Readonly<Record<'200x' | '200x-s' | '150c' | 'ray-120c', MaxLuxCalibration>> = {
  '200x': { '2700': 4650, '3200': 5650, '4300': 5670, '5600': 6700, '6500': 5950 },
  '200x-s': { '2700': 4930, '3200': 5630, '4300': 5980, '5600': 6400, '6500': 6060 },
  '150c': {
    '1000': 1730,
    '1200': 1930,
    '1500': 2280,
    '2000': 3400,
    '2200': 4170,
    '2400': 4280,
    '2500': 4160,
    '3200': 4610,
    '4300': 5120,
    '5600': 5300,
    '7500': 5600,
    '7600': 5090,
    '9000': 4980,
    '12000': 4850,
    '16000': 4570,
    '20000': 4360,
  },
  'ray-120c': { '2300': 4770, '3200': 6850, '4300': 6770, '5600': 6520, '6500': 6370, '10000': 5830 },
};

/**
 * Built-in 1 m modifier photometric curves from docs/PHOTOMETRICS.md, keyed by model and modifier name.
 */
export const MODIFIER_LUX_BY_MODEL: Readonly<
  Record<'200x' | '200x-s' | '150c' | 'ray-120c', Readonly<Record<string, MaxLuxCalibration>>>
> = {
  '200x': {
    'hyper-reflector': { '2700': 34600, '3200': 42300, '4300': 43100, '5600': 51600, '6500': 46800 },
  },
  '200x-s': {
    'hyper-reflector': { '2700': 35000, '3200': 40200, '4300': 42600, '5600': 45400, '6500': 42900 },
  },
  '150c': {
    'hyper-reflector': { '2500': 12380, '3200': 13680, '4300': 15110, '5600': 15610, '7500': 16510 },
    'fresnel-2x-flood': { '2500': 13020, '3200': 14420, '4300': 15960, '5600': 16580, '7500': 17490 },
    'fresnel-2x-spot': { '2500': 26340, '3200': 29120, '4300': 32300, '5600': 33500, '7500': 35300 },
    'spotlight-se-19': { '2500': 18740, '3200': 20470, '4300': 22160, '5600': 22330, '7500': 23910 },
    'spotlight-se-36': { '2500': 6150, '3200': 6680, '4300': 7210, '5600': 7260, '7500': 7760 },
  },
  'ray-120c': {
    'octa-dome-30': { '2300': 1968, '3200': 2497, '4300': 2470, '5600': 2378, '6500': 2326, '10000': 2128 },
    'mini-reflector': { '2300': 24500, '3200': 35600, '4300': 35400, '5600': 34000, '6500': 33300, '10000': 30500 },
    'mini-fresnel-spot-15': {
      '2300': 29900,
      '3200': 43100,
      '4300': 42600,
      '5600': 41100,
      '6500': 40200,
      '10000': 36800,
    },
    'mini-fresnel-flood-30': {
      '2300': 11540,
      '3200': 16620,
      '4300': 16480,
      '5600': 15840,
      '6500': 15520,
      '10000': 14190,
    },
  },
};

export function modifierLuxFor(
  model: '200x' | '200x-s' | '150c' | 'ray-120c',
  modifier: string
): MaxLuxCalibration | undefined {
  const normalized = modifier.trim().toLowerCase();
  if (normalized === 'bare') return DEFAULT_MAX_LUX_BY_MODEL[model];
  return MODIFIER_LUX_BY_MODEL[model]?.[normalized];
}

export const ConfigSchema = z
  .object({
    backend: z.enum(['ble', 'desktop', 'websocket']).optional(),
    wsUrl: z.string().trim().min(1).optional(),
    bleUrl: z.string().trim().min(1).optional(),
    bleApiKey: z.string().optional(),
    clientId: z.string().trim().min(1).optional(),
    debug: z.boolean().optional(),
    latitude: z.number().min(-90).max(90).optional(),
    longitude: z.number().min(-180).max(180).optional(),
    defaultCurve: z.string().trim().min(1).optional(),
    cctMin: z.number().min(1000).max(20000).optional(),
    cctMax: z.number().min(1000).max(20000).optional(),
    extendCctBelowNative: z.boolean().optional(),
    extendCctAboveNative: z.boolean().optional(),
    intensityMin: z.number().min(0).max(100).optional(),
    intensityMax: z.number().min(0).max(100).optional(),
    circadianMaxByLight: z.record(z.string().trim().min(1), z.number().int().min(0).max(100)).optional(),
    // Manual override hold duration in minutes after manual fixture changes; null means no expiry (indefinite).
    circadianManualOverrideMinutes: z.number().min(0).max(525600).nullable().optional(),
    // When set, the BLE daemon runs the circadian loop itself instead of an external launchd/systemd timer.
    circadianDaemon: z
      .object({
        enabled: z.boolean(),
        intervalSeconds: z.number().int().min(10).max(86400).optional(),
      })
      .strict()
      .optional(),
    autoStartApp: z.boolean().optional(),
    maxLux: MaxLuxCalibrationSchema.optional(),
    maxLuxByModel: z
      .object({
        '200x': MaxLuxCalibrationSchema.optional(),
        '200x-s': MaxLuxCalibrationSchema.optional(),
        '150c': MaxLuxCalibrationSchema.optional(),
        'ray-120c': MaxLuxCalibrationSchema.optional(),
      })
      .strict()
      .optional(),
    maxLuxByLight: z.record(z.string().trim().min(1), MaxLuxCalibrationSchema).optional(),
    modifierByLight: z.record(z.string().trim().min(1), z.string().trim().min(1)).optional(),
    weather: z.boolean().optional(),
  })
  .passthrough()
  .superRefine((config, ctx) => {
    if (config.cctMin !== undefined && config.cctMax !== undefined && config.cctMin > config.cctMax) {
      ctx.addIssue({ code: z.ZodIssueCode.custom, path: ['cctMin'], message: 'cctMin must be <= cctMax' });
    }
    if (
      config.intensityMin !== undefined &&
      config.intensityMax !== undefined &&
      config.intensityMin > config.intensityMax
    ) {
      ctx.addIssue({
        code: z.ZodIssueCode.custom,
        path: ['intensityMin'],
        message: 'intensityMin must be <= intensityMax',
      });
    }
  });

export type Config = z.infer<typeof ConfigSchema>;

const CONFIG_CACHE_MAX = 16;
const RACY_MTIME_COARSE_NS = 1_100_000_000n;
const RACY_MTIME_FINE_NS = 25_000_000n;

interface ConfigStatStamp {
  mtimeNs: bigint;
  ctimeNs: bigint;
  size: bigint;
  ino: bigint;
}

interface CachedConfigEntry {
  stamp: ConfigStatStamp;
  frozen: Readonly<Config>;
  jsonSafe: boolean;
  serialized?: string;
}

const configCache = new Map<string, CachedConfigEntry>();

export function invalidateConfigCache(path?: string): void {
  if (path !== undefined) {
    configCache.delete(path);
  } else {
    configCache.clear();
  }
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return false;
  return Object.getPrototypeOf(value) === Object.prototype;
}

function isTrimmedNonEmpty(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0 && value.trim() === value;
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

function isValidNormalizedMaxLux(value: unknown): boolean {
  if (typeof value === 'number') return Number.isFinite(value) && value > 0;
  if (!isPlainObject(value)) return false;
  for (const key in value) {
    if (!Object.hasOwn(value, key)) continue;
    const entry = value[key];
    if (typeof entry !== 'number' || !Number.isFinite(entry) || entry <= 0) return false;
    if (key.length === 0 || key.trim() !== key) return false;
    const kelvin = Number(key);
    if (!Number.isFinite(kelvin) || kelvin <= 0 || String(kelvin) !== key) return false;
  }
  return true;
}

function isValidNormalizedConfig(data: unknown): data is Config {
  if (!isPlainObject(data)) return false;
  let cctMin: number | undefined;
  let cctMax: number | undefined;
  let intensityMin: number | undefined;
  let intensityMax: number | undefined;

  for (const key in data) {
    if (!Object.hasOwn(data, key)) continue;
    if (key === '__proto__') return false;
    const v = data[key];
    switch (key) {
      case 'backend':
        if (v !== 'ble' && v !== 'desktop' && v !== 'websocket') return false;
        break;
      case 'wsUrl':
      case 'bleUrl':
      case 'clientId':
      case 'defaultCurve':
        if (!isTrimmedNonEmpty(v)) return false;
        break;
      case 'bleApiKey':
        if (typeof v !== 'string') return false;
        break;
      case 'debug':
      case 'extendCctBelowNative':
      case 'extendCctAboveNative':
      case 'autoStartApp':
      case 'weather':
        if (typeof v !== 'boolean') return false;
        break;
      case 'latitude':
        if (!isFiniteNumber(v) || v < -90 || v > 90) return false;
        break;
      case 'longitude':
        if (!isFiniteNumber(v) || v < -180 || v > 180) return false;
        break;
      case 'cctMin':
        if (!isFiniteNumber(v) || v < 1000 || v > 20000) return false;
        cctMin = v;
        break;
      case 'cctMax':
        if (!isFiniteNumber(v) || v < 1000 || v > 20000) return false;
        cctMax = v;
        break;
      case 'intensityMin':
        if (!isFiniteNumber(v) || v < 0 || v > 100) return false;
        intensityMin = v;
        break;
      case 'intensityMax':
        if (!isFiniteNumber(v) || v < 0 || v > 100) return false;
        intensityMax = v;
        break;
      case 'circadianMaxByLight':
        if (!isPlainObject(v)) return false;
        for (const k in v) {
          if (!Object.hasOwn(v, k)) continue;
          if (k === '__proto__' || !isTrimmedNonEmpty(k)) return false;
          const cap = v[k];
          if (typeof cap !== 'number' || !Number.isInteger(cap) || cap < 0 || cap > 100) return false;
        }
        break;
      case 'circadianManualOverrideMinutes':
        if (v !== null && (!isFiniteNumber(v) || v < 0 || v > 525600)) return false;
        break;
      case 'circadianDaemon': {
        if (!isPlainObject(v)) return false;
        if (!Object.hasOwn(v, 'enabled') || typeof v.enabled !== 'boolean') return false;
        for (const k in v) {
          if (!Object.hasOwn(v, k)) continue;
          if (k === 'enabled') continue;
          if (k === 'intervalSeconds') {
            const iv = v[k];
            if (typeof iv !== 'number' || !Number.isInteger(iv) || iv < 10 || iv > 86400) return false;
          } else {
            return false;
          }
        }
        break;
      }
      case 'maxLux':
        if (!isValidNormalizedMaxLux(v)) return false;
        break;
      case 'maxLuxByModel':
        if (!isPlainObject(v)) return false;
        for (const k in v) {
          if (!Object.hasOwn(v, k)) continue;
          if (k !== '200x' && k !== '200x-s' && k !== '150c' && k !== 'ray-120c') return false;
          if (!isValidNormalizedMaxLux(v[k])) return false;
        }
        break;
      case 'maxLuxByLight':
        if (!isPlainObject(v)) return false;
        for (const k in v) {
          if (!Object.hasOwn(v, k)) continue;
          if (k === '__proto__' || !isTrimmedNonEmpty(k) || !isValidNormalizedMaxLux(v[k])) return false;
        }
        break;
      case 'modifierByLight':
        if (!isPlainObject(v)) return false;
        for (const k in v) {
          if (!Object.hasOwn(v, k)) continue;
          if (k === '__proto__' || !isTrimmedNonEmpty(k) || !isTrimmedNonEmpty(v[k])) return false;
        }
        break;
      default:
        // Unknown keys pass through via ConfigSchema.passthrough().
        break;
    }
  }

  if (cctMin !== undefined && cctMax !== undefined && cctMin > cctMax) return false;
  if (intensityMin !== undefined && intensityMax !== undefined && intensityMin > intensityMax) return false;
  return true;
}

function parseConfigFast(data: unknown): Config {
  if (isValidNormalizedConfig(data)) return data;
  return ConfigSchema.parse(data);
}

function deepFreezeAndCheckJsonSafe(root: unknown): boolean {
  let jsonSafe = true;
  const stack: unknown[] = [root];
  while (stack.length > 0) {
    const value = stack.pop();
    if (typeof value === 'number') {
      if (!Number.isFinite(value) || Object.is(value, -0)) jsonSafe = false;
      continue;
    }
    if (value === null || typeof value !== 'object') continue;
    if (!Object.isFrozen(value)) Object.freeze(value);
    if (Array.isArray(value)) {
      for (let i = 0; i < value.length; i++) {
        stack.push(value[i]);
      }
    } else {
      const obj = value as Record<string, unknown>;
      for (const key in obj) {
        if (!Object.hasOwn(obj, key)) continue;
        stack.push(obj[key]);
      }
    }
  }
  return jsonSafe;
}

function cloneValueIterative<T>(root: T): T {
  if (root === null || typeof root !== 'object') return root;
  const clonedRoot: unknown = Array.isArray(root) ? new Array(root.length) : {};
  const stack: Array<{ src: unknown; dst: unknown }> = [{ src: root, dst: clonedRoot }];
  while (stack.length > 0) {
    const frame = stack.pop();
    if (!frame) break;
    const { src, dst } = frame;
    if (Array.isArray(src)) {
      const dstArr = dst as unknown[];
      for (let i = 0; i < src.length; i++) {
        const item = src[i];
        if (item !== null && typeof item === 'object') {
          const child: unknown = Array.isArray(item) ? new Array(item.length) : {};
          dstArr[i] = child;
          stack.push({ src: item, dst: child });
        } else {
          dstArr[i] = item;
        }
      }
    } else {
      const srcObj = src as Record<string, unknown>;
      const dstObj = dst as Record<string, unknown>;
      for (const key in srcObj) {
        if (!Object.hasOwn(srcObj, key)) continue;
        const val = srcObj[key];
        if (val !== null && typeof val === 'object') {
          const child: unknown = Array.isArray(val) ? new Array(val.length) : {};
          dstObj[key] = child;
          stack.push({ src: val, dst: child });
        } else {
          dstObj[key] = val;
        }
      }
    }
  }
  return clonedRoot as T;
}

function cloneConfig(entry: CachedConfigEntry): Config {
  if (!entry.jsonSafe) {
    try {
      return structuredClone(entry.frozen) as Config;
    } catch {
      return cloneValueIterative(entry.frozen) as Config;
    }
  }
  try {
    if (entry.serialized === undefined) {
      entry.serialized = JSON.stringify(entry.frozen);
    }
    return JSON.parse(entry.serialized) as Config;
  } catch {
    return cloneValueIterative(entry.frozen) as Config;
  }
}

function cloneFrozenConfig(frozen: Readonly<Config>, jsonSafe: boolean): Config {
  if (!jsonSafe) {
    try {
      return structuredClone(frozen) as Config;
    } catch {
      return cloneValueIterative(frozen) as Config;
    }
  }
  try {
    return JSON.parse(JSON.stringify(frozen)) as Config;
  } catch {
    return cloneValueIterative(frozen) as Config;
  }
}

function isRacyMtime(mtimeNs: bigint, observedAtNs: bigint): boolean {
  const subsec = ((mtimeNs % 1_000_000_000n) + 1_000_000_000n) % 1_000_000_000n;
  const guardNs = subsec === 0n ? RACY_MTIME_COARSE_NS : RACY_MTIME_FINE_NS;
  return observedAtNs - mtimeNs < guardNs;
}

function statConfigStamp(path: string): { stamp: ConfigStatStamp } | 'missing' | 'unstatable' {
  try {
    const stat = statSync(path, { bigint: true });
    return { stamp: { mtimeNs: stat.mtimeNs, ctimeNs: stat.ctimeNs, size: stat.size, ino: stat.ino } };
  } catch (error) {
    const code = (error as NodeJS.ErrnoException | undefined)?.code;
    if (code === 'ENOENT' || code === 'ENOTDIR' || code === 'EACCES' || code === 'EPERM') return 'missing';
    // Match `existsSync()` semantics when `statSync` is unavailable/mocked or returns another error.
    return existsSync(path) ? 'unstatable' : 'missing';
  }
}

function resolveConfigReadTarget(): { path: string; stamp?: ConfigStatStamp } | null {
  const configPath = getConfigPath();
  const primary = statConfigStamp(configPath);
  if (primary === 'unstatable') return { path: configPath };
  if (primary !== 'missing') return { path: configPath, stamp: primary.stamp };
  configCache.delete(configPath);

  if (!process.env[CONFIG_DIR_ENV]) {
    const legacy = statConfigStamp(legacyConfigPath);
    if (legacy === 'unstatable') return { path: legacyConfigPath };
    if (legacy !== 'missing') return { path: legacyConfigPath, stamp: legacy.stamp };
    configCache.delete(legacyConfigPath);
  }
  return null;
}

function storeCachedConfig(path: string, entry: CachedConfigEntry): void {
  configCache.delete(path);
  while (configCache.size >= CONFIG_CACHE_MAX) {
    const oldest = configCache.keys().next().value;
    if (oldest === undefined) break;
    configCache.delete(oldest);
  }
  configCache.set(path, entry);
}

export function normalizeConfig(config: Config): Config {
  return parseConfigFast(config);
}

export function getConfigDir(): string {
  const override = process.env[CONFIG_DIR_ENV];
  if (override) return override;

  if (process.platform === 'darwin') return join(homedir(), 'Library', 'Application Support', APP_NAME);
  if (process.platform === 'win32') return join(process.env.APPDATA || join(homedir(), 'AppData', 'Roaming'), APP_NAME);
  return join(process.env.XDG_CONFIG_HOME || join(homedir(), '.config'), APP_NAME);
}

export function getConfigPath(): string {
  return join(getConfigDir(), 'config.json');
}

export function getLegacyConfigPath(): string {
  return legacyConfigPath;
}

export function getConfigReadPath(): string | null {
  const configPath = getConfigPath();
  if (existsSync(configPath)) return configPath;
  if (!process.env[CONFIG_DIR_ENV] && existsSync(legacyConfigPath)) return legacyConfigPath;
  return null;
}

function loadConfigEntry(): { frozen: Readonly<Config>; jsonSafe: boolean; entry?: CachedConfigEntry } | null {
  const target = resolveConfigReadTarget();
  if (!target) return null;
  const { path, stamp } = target;
  const observedAtNs = BigInt(Date.now()) * 1_000_000n;
  const racy = stamp ? isRacyMtime(stamp.mtimeNs, observedAtNs) : true;

  if (stamp && !racy) {
    const cached = configCache.get(path);
    if (
      cached &&
      cached.stamp.mtimeNs === stamp.mtimeNs &&
      cached.stamp.ctimeNs === stamp.ctimeNs &&
      cached.stamp.size === stamp.size &&
      cached.stamp.ino === stamp.ino
    ) {
      configCache.delete(path);
      configCache.set(path, cached);
      return { frozen: cached.frozen, jsonSafe: cached.jsonSafe, entry: cached };
    }
  }

  try {
    const data = JSON.parse(readFileSync(path, 'utf8')) as unknown;
    const validated = parseConfigFast(data);
    const jsonSafe = deepFreezeAndCheckJsonSafe(validated);
    const frozen = validated as Readonly<Config>;
    if (stamp && !racy) {
      const entry: CachedConfigEntry = { stamp, frozen, jsonSafe };
      storeCachedConfig(path, entry);
      return { frozen, jsonSafe, entry };
    }
    configCache.delete(path);
    return { frozen, jsonSafe };
  } catch (error) {
    configCache.delete(path);
    const detail = error instanceof Error ? error.message : String(error);
    throw new Error(`Failed to load config from ${path}: ${detail}`);
  }
}

/**
 * Loads the persisted config as a deeply-frozen read-only snapshot backed by a bounded
 * `(path, mtimeNs, size, ino)` cache with racy-mtime protection. Hot read-only callers
 * should prefer this over `loadConfig()` to avoid cloning large calibration curves.
 */
export function loadConfigReadOnly(): Readonly<Config> | null {
  return loadConfigEntry()?.frozen ?? null;
}

export function loadConfig(): Config | null {
  const loaded = loadConfigEntry();
  if (!loaded) return null;
  return loaded.entry ? cloneConfig(loaded.entry) : cloneFrozenConfig(loaded.frozen, loaded.jsonSafe);
}

export function saveConfig(config: Config): void {
  const path = getConfigPath();
  const dir = dirname(path);
  mkdirSync(dir, { recursive: true, mode: 0o700 });

  const validated = parseConfigFast(config);
  const tempPath = join(dir, `.config.${process.pid}.${Date.now()}.tmp`);
  try {
    writeFileSync(tempPath, `${JSON.stringify(validated, null, 2)}\n`, { mode: 0o600 });
    renameSync(tempPath, path);
    configCache.delete(path);
  } catch (error) {
    rmSync(tempPath, { force: true });
    throw error;
  }
}
