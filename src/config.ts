import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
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

export function normalizeConfig(config: Config): Config {
  return ConfigSchema.parse(config);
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

export function loadConfig(): Config | null {
  const path = getConfigReadPath();
  if (!path) return null;

  try {
    const data = JSON.parse(readFileSync(path, 'utf8')) as unknown;
    return ConfigSchema.parse(data);
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error);
    throw new Error(`Failed to load config from ${path}: ${detail}`);
  }
}

export function saveConfig(config: Config): void {
  const path = getConfigPath();
  const dir = dirname(path);
  mkdirSync(dir, { recursive: true, mode: 0o700 });

  const validated = ConfigSchema.parse(config);
  const tempPath = join(dir, `.config.${process.pid}.${Date.now()}.tmp`);
  try {
    writeFileSync(tempPath, `${JSON.stringify(validated, null, 2)}\n`, { mode: 0o600 });
    renameSync(tempPath, path);
  } catch (error) {
    rmSync(tempPath, { force: true });
    throw error;
  }
}
