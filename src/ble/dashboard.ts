import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { z } from 'zod';
import type { MaxLuxCalibration } from '../config.js';
import { interpolateMaxLux } from '../daylightSimulation/mathUtil.js';
import { inferSimulatedKelvin } from './colors.js';
import { FanStateSchema } from './fan.js';
import { SavedStateSchema } from './library.js';
import { atomicJson } from './storage.js';
import type { FixtureState } from './telink.js';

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

export class DashboardStore {
  private settings: DashboardSettings;
  private status?: DashboardStatus;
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
    if (this.statusFile && existsSync(this.statusFile))
      this.status = DashboardStatusSchema.parse(JSON.parse(readFileSync(this.statusFile, 'utf8')));
    this.settings = this.normalizeOrder(this.settings, fixtureKeys);
    if (this.settingsFile && (!settingsExisted || JSON.stringify(persistedSettings) !== JSON.stringify(this.settings)))
      atomicJson(this.settingsFile, this.settings);
  }

  getSettings(): DashboardSettings {
    return structuredClone(this.settings);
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
    if (this.settingsFile) atomicJson(this.settingsFile, this.settings);
    return this.getSettings();
  }

  getStatus(): DashboardStatus | undefined {
    return this.status ? structuredClone(this.status) : undefined;
  }

  saveStatus(value: DashboardStatus): DashboardStatus {
    this.status = DashboardStatusSchema.parse(value);
    if (this.statusFile) atomicJson(this.statusFile, this.status);
    return structuredClone(this.status);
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

export function readDashboardAsset(name: DashboardAsset, overrideDir?: string): string {
  const dir = resolveDashboardDir(overrideDir);
  const file = path.join(dir, name);
  if (!existsSync(file)) {
    throw new Error(`Dashboard asset ${name} not found in ${dir} (set --dashboard-dir or ${DASHBOARD_DIR_ENV})`);
  }
  return readFileSync(file, 'utf8');
}

export function readDashboardBinaryAsset(name: DashboardBinaryAsset, overrideDir?: string): Buffer {
  const dir = resolveDashboardDir(overrideDir);
  const file = path.join(dir, name);
  if (!existsSync(file)) {
    throw new Error(`Dashboard asset ${name} not found in ${dir} (set --dashboard-dir or ${DASHBOARD_DIR_ENV})`);
  }
  return readFileSync(file);
}
