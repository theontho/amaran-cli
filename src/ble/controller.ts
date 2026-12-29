import { setTimeout as delay } from 'node:timers/promises';
import { DeadlineError, deadline, MESH_PIPELINE_WIDTH, mapBounded } from './async.js';
import { BleUnavailableError, type ConnectionStatus } from './availability.js';
import { colorToHSI, kelvinToHSI, SIMULATED_CCT_MAX, SIMULATED_CCT_MIN } from './colors.js';
import { readComposition } from './configuration.js';
import { desktopDeviceKeys } from './desktop.js';
import {
  COLOR_EFFECTS,
  type EffectOptions,
  effectName,
  effectPacket,
  TRIGGER_EFFECTS,
  WHITE_EFFECTS,
} from './effects.js';
import { describeFan, FanSettingSchema, FanStateSchema } from './fan.js';
import type { LocalLibrary, RuntimeUpdate, SteadyHistory } from './library.js';
import { NativeGroups } from './nativeGroups.js';
import { numberInRange } from './packets.js';
import type { UnprovisionedDevice } from './provisioning.js';
import type { ProductInfo } from './settings.js';
import type { MeshConfig, MeshLight } from './storage.js';
import {
  brightnessPacket,
  cctPacket,
  FAN_MODES,
  type FanMode,
  type FanState,
  type FixtureState,
  fanPacket,
  hsiPacket,
  parseFanMode,
  powerPacket,
  validateFanRpm,
} from './telink.js';
import { interpolateState } from './transitions.js';

/**
 * How long a reply from another fixture proves that the current proxy relays. Longer than the circadian cycle,
 * since fixtures that are still powered may only be heard once a cycle while silent ones time out.
 */
const PROXY_PROVEN_MS = 300_000;
/** Minimum gap between reconnects forced by a fixture's silence. */
const FORCED_GAP_MS = 60_000;
/** Cooldown for a fixture that stopped answering: doubles per miss after a cooldown ends, capped. */
const SILENT_MIN_MS = 60_000;
const SILENT_MAX_MS = 120_000;

function isProxyWriteTimeout(error: unknown): boolean {
  return error instanceof DeadlineError && error.label === 'BLE write';
}

/** `states` in the order of `lights` (reads may happen in another order). */
function inOrder<T>(lights: { key: string }[], states: Record<string, T>): Record<string, T> {
  const ordered: Record<string, T> = {};
  for (const light of lights) if (light.key in states) ordered[light.key] = states[light.key];
  return { ...ordered, ...states };
}
export interface MeshLink {
  readonly ready: boolean;
  readonly connectionStatus?: ConnectionStatus;
  subscribeReady?(listener: (ready: boolean) => void): () => void;
  wake?(): void;
  connect(): Promise<void>;
  disconnect(): Promise<void>;
  send(address: number, payload: Buffer): Promise<void>;
  readState(address: number): Promise<FixtureState>;
  readFan?(address: number): Promise<FanState>;
  readProductInfo?(address: number): Promise<ProductInfo>;
  configuration?(address: number, request: Buffer, accept: (data: Buffer) => boolean): Promise<Buffer>;
  discoverUnprovisioned?(): Promise<UnprovisionedDevice[]>;
}

/** Full-colour fixtures (HSI, G/M and colour effects). */
export function isColorModel(model: MeshLight['model']): boolean {
  return model === '150c' || model === 'ray-120c';
}

const CCT_RANGE: Record<MeshLight['model'], [number, number]> = {
  '200x': [2700, 6500],
  '200x-s': [2700, 6500],
  '150c': [2500, 7500],
  'ray-120c': [2300, 10000],
};

export function capabilities(light: MeshLight) {
  const color = isColorModel(light.model);
  return {
    cct_support: true,
    cct_min: CCT_RANGE[light.model][0],
    cct_max: CCT_RANGE[light.model][1],
    cct_step: 100,
    hsi_support: color,
    rgb_support: false,
    advanced_hsi_support: false,
    gm_support: color,
    gm_min: -100,
    gm_max: 100,
    gm_step: 10,
    fan_support: true,
    fan_policy: 'native-profile',
    intensity_step: 10,
    effects: color ? COLOR_EFFECTS : WHITE_EFFECTS,
  };
}

const ARGUMENTS: Record<string, string[]> = {
  state: [],
  on: [],
  off: [],
  toggle: [],
  brightness: ['value'],
  'increment-brightness': ['delta'],
  'increment-cct': ['delta', 'brightness'],
  cct: ['kelvin', 'brightness', 'gm'],
  'simulated-cct': ['kelvin', 'brightness'],
  gm: ['value'],
  hsi: ['hue', 'saturation', 'brightness'],
  color: ['color', 'brightness'],
  effect: ['name', 'brightness', 'frequency', 'speed', 'trigger', 'kelvin', 'gm', 'palette', 'hue', 'saturation'],
  'effect-speed': ['value'],
  'effect-animation-speed': ['value'],
  'effect-intensity': ['value'],
  'effect-stop': [],
  'effect-trigger': [],
};

export function validateAction(light: MeshLight, action: string, body: Record<string, unknown>): void {
  if (!Object.hasOwn(ARGUMENTS, action)) throw new Error(`Unsupported BLE action: ${action}`);
  for (const key of Object.keys(body))
    if (!ARGUMENTS[action].includes(key)) throw new Error(`Unsupported ${action} argument: ${key}`);
  const caps = capabilities(light);
  if (action === 'brightness' || action === 'effect-intensity') numberInRange(body.value, 'brightness', 0, 100);
  if (action === 'increment-brightness') numberInRange(body.delta, 'brightness delta', -100, 100);
  if (action === 'increment-cct') numberInRange(body.delta, 'CCT delta', -7500, 7500);
  if (action === 'simulated-cct') {
    if (!caps.hsi_support) throw new Error(`${light.name} does not support simulated CCT`);
    numberInRange(body.kelvin, `${light.name} simulated CCT`, SIMULATED_CCT_MIN, SIMULATED_CCT_MAX);
  } else if (action === 'cct' || body.kelvin !== undefined) {
    numberInRange(body.kelvin, `${light.name} CCT`, caps.cct_min, caps.cct_max);
  }
  if (action === 'gm' || body.gm !== undefined) {
    if (!caps.gm_support) throw new Error(`${light.name} does not support G/M`);
    numberInRange(action === 'gm' ? body.value : body.gm, 'G/M', -100, 100);
  }
  if (action === 'hsi' || action === 'color') {
    if (!caps.hsi_support) throw new Error(`${light.name} does not support HSI`);
    if (action === 'color') colorToHSI(body.color);
    else {
      numberInRange(body.hue, 'hue', 0, 360);
      numberInRange(body.saturation, 'saturation', 0, 100);
    }
  }
  if (action === 'effect') {
    const name = effectName(body.name);
    if (!caps.effects.includes(name)) throw new Error(`${light.name} does not support ${name}`);
    const tint = ['paparazzi', 'lightning', 'faulty-bulb', 'pulsing', 'strobe', 'explosion'].includes(name);
    if (!tint && (body.kelvin !== undefined || body.gm !== undefined))
      throw new Error(`${name} uses a palette, not CCT/G/M parameters`);
    if (body.palette !== undefined && !['tv', 'fire', 'fireworks', 'cop-car'].includes(name))
      throw new Error(`${name} has no palette parameter`);
    if (body.hue !== undefined || (body.saturation !== undefined && name !== 'party-lights')) {
      if (!caps.hsi_support || !['faulty-bulb', 'pulsing'].includes(name))
        throw new Error(`${light.name} does not support HSI ${name}`);
      numberInRange(body.hue, 'hue', 0, 360);
      numberInRange(body.saturation, 'saturation', 0, 100);
      if (body.kelvin !== undefined || body.gm !== undefined)
        throw new Error('An HSI effect cannot also specify CCT/G/M');
    }
    if (body.saturation !== undefined) numberInRange(body.saturation, 'saturation', 0, 100);
    if (body.speed !== undefined) {
      if (!['lightning', 'faulty-bulb', 'pulsing'].includes(name))
        throw new Error(`${name} has no animation speed parameter`);
      numberInRange(body.speed, 'animation speed', 0, 10);
    }
    if (body.trigger !== undefined) {
      if (!TRIGGER_EFFECTS.includes(name)) throw new Error(`${name} has no trigger mode`);
      numberInRange(body.trigger, 'trigger mode', 0, 2);
      if (!Number.isInteger(body.trigger)) throw new Error('Trigger mode must be an integer');
    }
  }
  if (action === 'effect-speed') numberInRange(body.value, 'effect frequency', 1, 10);
  if (action === 'effect-animation-speed') numberInRange(body.value, 'effect animation speed', 0, 10);
  if (body.frequency !== undefined) numberInRange(body.frequency, 'frequency', 1, 10);
  if (body.palette !== undefined) numberInRange(body.palette, 'palette', 0, 2);
  if (body.brightness !== undefined) numberInRange(body.brightness, 'brightness', 0, 100);
}

interface Prepared {
  light: MeshLight;
  payload: Buffer;
  expected: Partial<FixtureState>;
}
export interface BatchOptions {
  persistSteady?: boolean;
}
export interface BatchResult {
  delivery: 'mesh-broadcast' | 'native-group' | 'batched-unicast';
  states: Record<string, FixtureState>;
  triggerRequest?: { sent: true; eventConfirmed: false };
}
export interface CommandState extends FixtureState {
  triggerRequest?: { sent: true; eventConfirmed: false };
}
export type AutomaticCctResult =
  | { skipped: true; reason: string }
  | { skipped: false; strategy: 'cct' | 'hsi' | 'off'; state: FixtureState };
export type AutomaticCctBatchOutcome = { ok: true; result: AutomaticCctResult } | { ok: false; error: Error };
export interface AutomaticCctTarget {
  key: string;
  kelvin: number;
  brightness?: number;
  gm?: number;
}
export type AutomaticCctSkipReason =
  | 'disconnected'
  | 'manual-override'
  | 'light-off'
  | 'thermal-protection'
  | 'stopped-cooling';
export type AutomaticCctOutcome =
  | { skipped: true; reason: AutomaticCctSkipReason }
  | { skipped: false; strategy: 'cct' | 'hsi' | 'off'; state: FixtureState };
export type AutomaticCctBatchItem = AutomaticCctOutcome | { error: string };

class FanThermalError extends Error {
  constructor(light: MeshLight) {
    super(
      `${light.name}: Thermal protection is active; allow the fixture to cool. No fan or light restart was attempted.`
    );
  }
}

export const NO_EXPIRY = Number.MAX_SAFE_INTEGER;
export const DEFAULT_MANUAL_OVERRIDE_MINUTES = 30;
export const MAX_OVERRIDE_MINUTES = 525_600;

export class VerifiedController {
  private queue: Promise<void> = Promise.resolve();
  private queued = 0;
  private stopping = false;
  private connectionEpoch = 0;
  private readonly steadyStates = new Map<string, FixtureState>();
  private readonly manualOverrides = new Map<string, number>();
  private defaultManualOverrideMinutes: number | null = DEFAULT_MANUAL_OVERRIDE_MINUTES;
  private readonly automaticOff = new Set<string>();
  private readonly disconnected = new Set<string>();
  private cachedLightsRef?: MeshLight[];
  private cachedLightsLen = -1;
  private lightsByKey = new Map<string, MeshLight>();
  private _healthGeneration = 1;

  get healthGeneration(): number {
    return this._healthGeneration;
  }

  constructor(
    readonly config: MeshConfig,
    readonly link: MeshLink,
    private readonly history?: SteadyHistory,
    private readonly options?: { delayMs?: (ms: number, signal?: AbortSignal) => Promise<void> }
  ) {}

  private lightMap(): Map<string, MeshLight> {
    if (this.cachedLightsRef !== this.config.lights || this.cachedLightsLen !== this.config.lights.length) {
      this.cachedLightsRef = this.config.lights;
      this.cachedLightsLen = this.config.lights.length;
      this.lightsByKey = new Map(this.config.lights.map((light) => [light.key, light]));
    }
    return this.lightsByKey;
  }

  lightByKey(key: string): MeshLight | undefined {
    return this.lightMap().get(key);
  }

  private async ensureLinkReady(): Promise<void> {
    if (!this.link.ready) {
      try {
        await this.link.connect();
        this.connected();
      } catch (error) {
        throw error instanceof BleUnavailableError
          ? error
          : new BleUnavailableError((error as Error).message, 0, { cause: error });
      }
    }
  }

  private wait(ms: number, signal?: AbortSignal): Promise<void> {
    if (this.options?.delayMs) return this.options.delayMs(ms, signal);
    return delay(ms, undefined, { signal });
  }

  async importDeviceKeys(database: string, persist: (config: MeshConfig) => void): Promise<number> {
    return this.serialize(
      async () => {
        if (!this.link.configuration) throw new Error('Native configuration transport is unavailable');
        const candidate = desktopDeviceKeys(database, this.config);
        const previous = this.config.lights;
        this.config.lights = candidate.lights;
        this._healthGeneration++;
        try {
          const configuration = this.link.configuration.bind(this.link);
          await mapBounded(candidate.lights, MESH_PIPELINE_WIDTH, (light) =>
            readComposition({ configuration }, light.address)
          );
          persist(this.config);
        } catch (error) {
          this.config.lights = previous;
          this._healthGeneration++;
          throw error;
        }
        return candidate.lights.length;
      },
      undefined,
      true
    );
  }

  async nativeGroup(
    library: LocalLibrary,
    key: string | undefined,
    action: 'inspect' | 'enable' | 'sync' | 'disable' | 'add' | 'remove',
    value?: number | string
  ) {
    return this.serialize(
      async () => {
        if (!this.link.configuration) throw new Error('Native configuration transport is unavailable');
        const groups = new NativeGroups(
          this.config,
          { configuration: this.link.configuration.bind(this.link) },
          library
        );
        if (action === 'inspect') return groups.inspect();
        if (!key) throw new Error('Native group ID is required');
        if (action === 'enable') return groups.enable(key, typeof value === 'number' ? value : undefined);
        if (action === 'disable') return groups.disable(key);
        if (action === 'add' || action === 'remove') {
          if (typeof value !== 'string') throw new Error('Member key is required');
          return groups.member(key, value, action === 'remove');
        }
        return groups.sync(key);
      },
      undefined,
      true
    );
  }

  async discoverUnprovisioned(): Promise<UnprovisionedDevice[]> {
    if (!this.link.discoverUnprovisioned) throw new Error('Provisioning discovery is unavailable');
    const scan = this.link.discoverUnprovisioned.bind(this.link);
    return this.serialize(scan, undefined, true);
  }

  private light(key: string): MeshLight {
    const light = this.lightMap().get(key);
    if (!light) throw new Error(`Unknown fixture: ${key}`);
    return light;
  }
  isDisconnected(key: string): boolean {
    return this.history?.isDisconnected?.(key) ?? this.disconnected.has(key);
  }
  private setDisconnected(key: string, disconnected: boolean): void {
    if (disconnected) this.disconnected.add(key);
    else this.disconnected.delete(key);
    this.history?.setDisconnected?.(key, disconnected);
    this._healthGeneration++;
  }
  connectedLightKeys(): string[] {
    return this.config.lights.filter((light) => !this.isDisconnected(light.key)).map((light) => light.key);
  }
  disconnectedLightKeys(): string[] {
    return this.config.lights.filter((light) => this.isDisconnected(light.key)).map((light) => light.key);
  }
  private ensureConnected(light: MeshLight): void {
    if (this.isDisconnected(light.key)) {
      throw new Error(`${light.name} (${light.key}) is marked disconnected (away); reconnect it first`);
    }
  }
  private connectedLights(keys: string[]): MeshLight[] {
    return keys.map((key) => {
      const light = this.light(key);
      this.ensureConnected(light);
      return light;
    });
  }
  private clearReach(address: number): void {
    this.silent.delete(address);
    this.heardAt.delete(address);
  }
  disconnectLight(key: string): { key: string; name: string; disconnected: true } {
    const light = this.light(key);
    this.clearReach(light.address);
    this.setDisconnected(light.key, true);
    return { key: light.key, name: light.name, disconnected: true };
  }
  async reconnectLight(
    key: string,
    force = false,
    signal?: AbortSignal
  ): Promise<{ key: string; name: string; disconnected: false; verified: boolean; state?: FixtureState }> {
    const light = this.light(key);
    this.clearReach(light.address);
    if (force) {
      this.setDisconnected(light.key, false);
      return { key: light.key, name: light.name, disconnected: false, verified: false };
    }
    return this.serialize(
      async () => {
        let state: FixtureState;
        try {
          state = await this.readWithReconnect(light.address, signal);
        } catch (error) {
          if (error instanceof BleUnavailableError) throw error;
          throw new Error(
            `Could not reach ${light.name} (${light.key}) over BLE (${(error as Error).message}); make sure it is powered on and in range, or reconnect with --force`,
            { cause: error }
          );
        }
        this.setDisconnected(light.key, false);
        return { key: light.key, name: light.name, disconnected: false, verified: true, state };
      },
      signal,
      true
    );
  }
  getManualOverrideMinutes(): number | null {
    return this.defaultManualOverrideMinutes;
  }
  setManualOverrideMinutes(minutes: number | null): void {
    if (minutes !== null) numberInRange(minutes, 'manual override minutes', 0, MAX_OVERRIDE_MINUTES);
    this.defaultManualOverrideMinutes = minutes;
  }
  private hold(
    keys: string[],
    minutes: number | null = this.defaultManualOverrideMinutes,
    replace = false,
    clearAutomaticOff = true,
    steady?: Record<string, FixtureState>
  ): void {
    const now = Date.now();
    const durationMs = minutes === null || minutes === 0 ? 0 : Math.round(minutes * 60_000);
    const until = minutes === null ? NO_EXPIRY : minutes === 0 ? 0 : now + durationMs;
    const quantizeGap = !replace && durationMs > 0 ? Math.min(60_000, Math.floor(durationMs / 4)) : 0;
    const nextOverrides: Record<string, number> = {};
    const persistOverrides: Record<string, number> = {};
    const automaticOff: Record<string, boolean> = {};
    for (const key of keys) {
      if (clearAutomaticOff && this.isAutomaticOff(key)) automaticOff[key] = false;
      const stored = this.history?.getOverride?.(key);
      const current = stored ?? this.manualOverrides.get(key) ?? 0;
      let next: number;
      if (replace) {
        next = until;
      } else if (minutes === null) {
        next = NO_EXPIRY;
      } else if (durationMs === 0) {
        next = current;
      } else if (current === 0 || current < now || until - current >= quantizeGap) {
        next = Math.max(until, current);
      } else {
        next = current;
      }
      nextOverrides[key] = next;
      if (replace || stored !== next) persistOverrides[key] = next;
    }
    const hasSteady = Boolean(steady && Object.keys(steady).length);
    const hasOverrides = Object.keys(persistOverrides).length > 0;
    const hasAutomaticOff = Object.keys(automaticOff).length > 0;
    if (this.history?.updateRuntime) {
      if (hasSteady || hasOverrides || hasAutomaticOff) {
        const patch: RuntimeUpdate = {};
        if (hasSteady && steady) patch.steady = steady;
        if (hasOverrides) patch.overrides = persistOverrides;
        if (hasAutomaticOff) patch.automaticOff = automaticOff;
        this.history.updateRuntime(patch);
      }
    } else {
      if (hasSteady && steady) {
        if (this.history?.saveSteadyBatch) this.history.saveSteadyBatch(steady);
        else for (const [key, state] of Object.entries(steady)) this.history?.saveSteady(key, state);
      }
      for (const key of keys) {
        if (clearAutomaticOff && this.isAutomaticOff(key)) this.history?.setAutomaticOff?.(key, false);
        if (Object.hasOwn(persistOverrides, key)) this.history?.setOverride?.(key, persistOverrides[key]);
      }
    }
    if (steady) {
      for (const [key, state] of Object.entries(steady)) this.steadyStates.set(key, state);
    }
    for (const key of keys) {
      if (clearAutomaticOff) this.automaticOff.delete(key);
      this.manualOverrides.set(key, nextOverrides[key]);
    }
  }
  private commitRuntimeBatch(steady: Record<string, FixtureState>, automaticOff: Record<string, boolean>): void {
    const steadyEntries = Object.entries(steady);
    const autoOffEntries = Object.entries(automaticOff);
    if (!steadyEntries.length && !autoOffEntries.length) return;
    if (this.history?.updateRuntime) {
      this.history.updateRuntime({
        ...(steadyEntries.length ? { steady } : {}),
        ...(autoOffEntries.length ? { automaticOff } : {}),
      });
    } else {
      if (steadyEntries.length) {
        if (this.history?.saveSteadyBatch) this.history.saveSteadyBatch(steady);
        else for (const [key, state] of steadyEntries) this.history?.saveSteady(key, state);
      }
      for (const [key, off] of autoOffEntries) this.history?.setAutomaticOff?.(key, off);
    }
    for (const [key, state] of steadyEntries) this.steadyStates.set(key, state);
    for (const [key, off] of autoOffEntries) {
      if (off) this.automaticOff.add(key);
      else this.automaticOff.delete(key);
    }
  }
  private persistSteadyBatch(steady: Record<string, FixtureState>): void {
    const entries = Object.entries(steady);
    if (!entries.length) return;
    if (this.history?.updateRuntime) this.history.updateRuntime({ steady });
    else if (this.history?.saveSteadyBatch) this.history.saveSteadyBatch(steady);
    else for (const [key, state] of entries) this.history?.saveSteady(key, state);
    for (const [key, state] of entries) this.steadyStates.set(key, state);
  }
  private isAutomaticOff(key: string): boolean {
    return this.history?.getAutomaticOff?.(key) ?? this.automaticOff.has(key);
  }
  private setAutomaticOff(key: string, off: boolean): void {
    if (this.isAutomaticOff(key) === off) return;
    this.history?.setAutomaticOff?.(key, off);
    if (off) this.automaticOff.add(key);
    else this.automaticOff.delete(key);
  }
  private rememberSteady(light: MeshLight, previous: FixtureState): void {
    if (previous.mode === 'effect') return;
    this.history?.saveSteady(light.key, previous);
    this.steadyStates.set(light.key, previous);
  }
  overrideStatus(keys: string[]): Record<string, number> {
    for (const key of keys) this.light(key);
    return Object.fromEntries(
      keys.map((key) => {
        const stored = this.history?.getOverride?.(key) ?? this.manualOverrides.get(key) ?? 0;
        return [key, stored >= NO_EXPIRY ? NO_EXPIRY : Math.max(0, stored - Date.now())];
      })
    );
  }
  async override(keys: string[], minutes: number | null, signal?: AbortSignal): Promise<Record<string, number>> {
    if (!keys.length) throw new Error('Override requires targets');
    for (const key of keys) this.light(key);
    if (minutes !== null) numberInRange(minutes, 'override minutes', 0, MAX_OVERRIDE_MINUTES);
    return this.serialize(async () => {
      this.hold(keys, minutes, true, false);
      return this.overrideStatus(keys);
    }, signal);
  }
  async restoreOverrides(
    overrides: Record<string, number | null>,
    signal?: AbortSignal
  ): Promise<Record<string, number>> {
    const entries = Object.entries(overrides);
    if (!entries.length) throw new Error('Override requires targets');
    for (const [key, minutes] of entries) {
      this.light(key);
      if (minutes !== null) numberInRange(minutes, 'override minutes', 0, MAX_OVERRIDE_MINUTES);
    }
    return this.serialize(async () => {
      const now = Date.now();
      const updates: Record<string, number> = {};
      for (const [key, minutes] of entries) {
        updates[key] = minutes === null ? NO_EXPIRY : minutes === 0 ? 0 : now + Math.round(minutes * 60_000);
      }
      if (this.history?.updateRuntime) {
        this.history.updateRuntime({ overrides: updates });
      } else {
        for (const [key, expires] of Object.entries(updates)) this.history?.setOverride?.(key, expires);
      }
      for (const [key, expires] of Object.entries(updates)) {
        this.manualOverrides.set(key, expires);
      }
      return this.overrideStatus(entries.map(([key]) => key));
    }, signal);
  }
  async reserveControl(keys: string[], minutes: number, signal?: AbortSignal): Promise<void> {
    if (!keys.length) throw new Error('Control reservation requires targets');
    for (const key of keys) this.light(key);
    numberInRange(minutes, 'control reservation minutes', 1, 1440);
    await this.serialize(async () => {
      this.hold(keys, minutes);
    }, signal);
  }
  private async applyPreparedBatchIsolated(
    items: Prepared[],
    signal: AbortSignal | undefined,
    propagateUnavailable: boolean,
    onVerified?: (key: string, state: FixtureState) => void,
    onPartialSendUnverified?: (key: string) => void
  ): Promise<Map<string, { ok: true; state: FixtureState } | { ok: false; error: Error }>> {
    const outcomes = new Map<string, { ok: true; state: FixtureState } | { ok: false; error: Error }>();
    if (!items.length) return outcomes;
    const shouldRethrow = (error: unknown) =>
      Boolean(signal?.aborted) || (propagateUnavailable && error instanceof BleUnavailableError);

    if (items.length === 1) {
      const item = items[0];
      try {
        const state = await this.apply(item, signal);
        onVerified?.(item.light.key, state);
        outcomes.set(item.light.key, { ok: true, state });
      } catch (error) {
        if (shouldRethrow(error)) throw error;
        outcomes.set(item.light.key, {
          ok: false,
          error: error instanceof Error ? error : new Error(String(error)),
        });
      }
      return outcomes;
    }

    const reconcilePartialSent = async (sent: Prepared[], fatalError: unknown, waitedSettle: boolean) => {
      if (!sent.length || (!onVerified && !onPartialSendUnverified)) return;
      if (!(fatalError instanceof BleUnavailableError) && this.link.ready && onVerified) {
        if (!waitedSettle) {
          await this.wait(200).catch(() => undefined);
        }
        await mapBounded(sent, MESH_PIPELINE_WIDTH, async (item) => {
          if (!this.link.ready) {
            onPartialSendUnverified?.(item.light.key);
            return;
          }
          try {
            const observed = await deadline(this.link.readState(item.light.address), 1500, 'Cleanup readback');
            if (this.matches(observed, item.expected)) {
              this.heard(item.light.address);
              onVerified(item.light.key, observed);
            }
          } catch {
            onPartialSendUnverified?.(item.light.key);
          }
        });
      } else if (onPartialSendUnverified) {
        for (const item of sent) {
          onPartialSendUnverified(item.light.key);
        }
      }
    };

    const sentKeys = new Set<string>();
    const sentItems: Prepared[] = [];
    try {
      await this.ensureLinkReady();
      for (const item of items) {
        signal?.throwIfAborted();
        await this.link.send(item.light.address, item.payload);
        sentKeys.add(item.light.key);
        sentItems.push(item);
      }
    } catch (error) {
      if (shouldRethrow(error)) {
        await reconcilePartialSent(sentItems, error, false);
        throw error;
      }
    }
    if (sentKeys.size > 0) {
      try {
        await this.wait(200, signal);
      } catch (error) {
        await reconcilePartialSent(sentItems, error, true);
        throw error;
      }
    }

    const fastVerify = await mapBounded(
      items,
      MESH_PIPELINE_WIDTH,
      async (item) => {
        if (!sentKeys.has(item.light.key) || !this.link.ready) return { kind: 'retry' as const };
        try {
          const observed = await this.link.readState(item.light.address);
          if (this.matches(observed, item.expected)) {
            this.heard(item.light.address);
            onVerified?.(item.light.key, observed);
            return { kind: 'ok' as const, state: observed };
          }
          return { kind: 'retry' as const };
        } catch (error) {
          if (signal?.aborted) throw error;
          if (shouldRethrow(error)) return { kind: 'fatal' as const, error };
          return { kind: 'retry' as const };
        }
      },
      signal
    );

    let fatalError: unknown;
    let hasFatalError = false;
    const retryItems: Prepared[] = [];
    for (let i = 0; i < items.length; i++) {
      const item = items[i];
      const verified = fastVerify[i];
      if (verified.kind === 'ok') {
        outcomes.set(item.light.key, { ok: true, state: verified.state });
      } else if (verified.kind === 'fatal') {
        if (!hasFatalError) {
          fatalError = verified.error;
          hasFatalError = true;
        }
      } else {
        retryItems.push(item);
      }
    }
    if (hasFatalError) throw fatalError;
    for (const item of retryItems) {
      try {
        const state = await this.apply(item, signal);
        onVerified?.(item.light.key, state);
        outcomes.set(item.light.key, { ok: true, state });
      } catch (error) {
        if (shouldRethrow(error)) throw error;
        outcomes.set(item.light.key, {
          ok: false,
          error: error instanceof Error ? error : new Error(String(error)),
        });
      }
    }
    return outcomes;
  }

  /**
   * Batched white-only dusk park (`cct_min`) + power-off across multiple fixtures:
   * pipelines park and off phases (1 shared 200ms settle + W=6 verify per phase),
   * preserves single-light fallback & per-light error isolation, never raises LED
   * brightness on protected fixtures, and accumulates steady/automaticOff updates
   * into the caller's batch patch for a single disk commit.
   */
  private async applyAutomaticWhiteOffBatch(
    items: Array<{ light: MeshLight; body: Record<string, unknown>; state: FixtureState }>,
    pendingSteady: Record<string, FixtureState>,
    pendingAutoOff: Record<string, boolean>,
    signal: AbortSignal | undefined,
    propagateUnavailable: boolean
  ): Promise<Map<string, AutomaticCctBatchOutcome>> {
    const outcomes = new Map<string, AutomaticCctBatchOutcome>();
    if (!items.length) return outcomes;

    interface Entry {
      light: MeshLight;
      body: Record<string, unknown>;
      latest: FixtureState;
      wasAwake: boolean;
      needsParkFromSleep: boolean;
      cctError?: Error;
      failed?: boolean;
    }

    const entries: Entry[] = [];
    const parkPrepared: Prepared[] = [];
    const parkEntryByKey = new Map<string, Entry>();

    for (const { light, body, state } of items) {
      const caps = capabilities(light);
      const needsMinCct = state.mode !== 'cct' || state.cct !== caps.cct_min;
      const wasAwake = !state.sleep;
      const needsParkFromSleep = state.sleep && needsMinCct && (state.intensity === 0 || body.brightness === 0);
      const entry: Entry = { light, body, latest: state, wasAwake, needsParkFromSleep };
      entries.push(entry);

      if (wasAwake && needsMinCct) {
        const current = state.intensity / 10;
        const brightness = typeof body.brightness === 'number' ? Math.min(current, body.brightness) : current;
        if (state.mode !== 'effect') pendingSteady[light.key] = state;
        try {
          parkPrepared.push(this.preparePacket(light, 'cct', { ...body, kelvin: caps.cct_min, brightness }, state));
          parkEntryByKey.set(light.key, entry);
        } catch (error) {
          entry.cctError = error instanceof Error ? error : new Error(String(error));
        }
      } else if (needsParkFromSleep) {
        if (state.mode !== 'effect') pendingSteady[light.key] = state;
        try {
          parkPrepared.push(this.preparePacket(light, 'cct', { ...body, kelvin: caps.cct_min, brightness: 0 }, state));
          parkEntryByKey.set(light.key, entry);
        } catch (error) {
          entry.failed = true;
          outcomes.set(light.key, {
            ok: false,
            error: error instanceof Error ? error : new Error(String(error)),
          });
        }
      }
    }

    if (parkPrepared.length) {
      const parkResults = await this.applyPreparedBatchIsolated(parkPrepared, signal, propagateUnavailable);
      for (const [key, res] of parkResults) {
        const entry = parkEntryByKey.get(key);
        if (!entry) continue;
        if (res.ok) {
          entry.latest = res.state;
        } else if (entry.wasAwake) {
          // Power-off is still attempted even if the cct_min park write failed.
          entry.cctError = res.error;
        } else {
          entry.failed = true;
          outcomes.set(key, { ok: false, error: res.error });
        }
      }
    }

    const offPrepared: Prepared[] = [];
    const offEntryByKey = new Map<string, Entry>();
    for (const entry of entries) {
      if (entry.failed) continue;
      if (entry.wasAwake || entry.needsParkFromSleep) {
        if (entry.latest.mode !== 'effect') pendingSteady[entry.light.key] = entry.latest;
        offPrepared.push(this.preparePacket(entry.light, 'off', {}, entry.latest));
        offEntryByKey.set(entry.light.key, entry);
      }
    }

    if (offPrepared.length) {
      const markAutoOff = (key: string) => {
        if (!this.isAutomaticOff(key)) pendingAutoOff[key] = true;
      };
      const offResults = await this.applyPreparedBatchIsolated(
        offPrepared,
        signal,
        propagateUnavailable,
        markAutoOff,
        markAutoOff
      );
      for (const [key, res] of offResults) {
        const entry = offEntryByKey.get(key);
        if (!entry) continue;
        if (res.ok) {
          entry.latest = res.state;
          if (!this.isAutomaticOff(key)) pendingAutoOff[key] = true;
          if (entry.cctError) {
            outcomes.set(key, { ok: false, error: entry.cctError });
          } else {
            outcomes.set(key, {
              ok: true,
              result: { skipped: false as const, strategy: 'off' as const, state: { ...entry.latest, sleep: true } },
            });
          }
        } else {
          outcomes.set(key, { ok: false, error: res.error });
        }
      }
    }

    for (const entry of entries) {
      if (entry.failed || offEntryByKey.has(entry.light.key)) continue;
      if (!this.isAutomaticOff(entry.light.key)) pendingAutoOff[entry.light.key] = true;
      outcomes.set(entry.light.key, {
        ok: true,
        result: { skipped: false as const, strategy: 'off' as const, state: { ...entry.latest, sleep: true } },
      });
    }

    return outcomes;
  }

  private async applyAutomaticWhiteOff(
    light: MeshLight,
    body: Record<string, unknown>,
    state: FixtureState,
    signal?: AbortSignal
  ): Promise<AutomaticCctResult> {
    const caps = capabilities(light);
    let latest = state;
    const needsMinCct = latest.mode !== 'cct' || latest.cct !== caps.cct_min;
    if (!latest.sleep) {
      // Park at the minimum CCT before switching off, never raising the output: a protected
      // fixture skips the thermal and cooling checks on this path. Power-off is attempted
      // even if that write fails, and the write's error is reported afterwards.
      let cctError: unknown;
      if (needsMinCct) {
        const current = latest.intensity / 10;
        const brightness = typeof body.brightness === 'number' ? Math.min(current, body.brightness) : current;
        try {
          latest = await this.apply(
            this.prepare(light, 'cct', { ...body, kelvin: caps.cct_min, brightness }, latest),
            signal
          );
        } catch (error) {
          cctError = error;
        }
      }
      latest = await this.apply(this.prepare(light, 'off', {}, latest), signal);
      if (cctError !== undefined) {
        this.setAutomaticOff(light.key, true);
        throw cctError instanceof Error ? cctError : new Error(String(cctError));
      }
    } else if (needsMinCct && (latest.intensity === 0 || body.brightness === 0)) {
      latest = await this.apply(
        this.prepare(light, 'cct', { ...body, kelvin: caps.cct_min, brightness: 0 }, latest),
        signal
      );
      latest = await this.apply(this.prepare(light, 'off', {}, latest), signal);
    }
    this.setAutomaticOff(light.key, true);
    return { skipped: false as const, strategy: 'off' as const, state: { ...latest, sleep: true } };
  }

  private planAutomaticTarget(
    light: MeshLight,
    kelvin: number,
    body: Record<string, unknown>,
    state: FixtureState
  ): { strategy: 'cct' | 'hsi'; expected: Partial<FixtureState>; prepared: Prepared } {
    const caps = capabilities(light);
    const strategy =
      caps.hsi_support && (kelvin < caps.cct_min || kelvin > caps.cct_max) ? ('hsi' as const) : ('cct' as const);
    const targetIntensity =
      body.brightness === undefined
        ? state.intensity
        : Math.round(numberInRange(body.brightness, 'brightness', 0, 100)) * 10;
    const expected: Partial<FixtureState> = { sleep: false, intensity: targetIntensity };
    let hsiTarget: { hue: number; saturation: number } | undefined;
    if (strategy === 'hsi') {
      hsiTarget = kelvinToHSI(kelvin, light.model);
      expected.mode = 'hsi';
      expected.hue = Math.round(numberInRange(hsiTarget.hue, 'hue', 0, 360)) % 360;
      expected.sat = Math.round(numberInRange(hsiTarget.saturation, 'saturation', 0, 100));
    } else {
      expected.mode = 'cct';
      expected.cct =
        Math.round(numberInRange(Math.min(kelvin, caps.cct_max), 'CCT', caps.cct_min, caps.cct_max) / 100) * 100;
      if (caps.gm_support) {
        expected.gm = Math.round(numberInRange(body.gm ?? state.gm ?? 0, 'G/M', -100, 100) / 10) * 10;
      }
    }
    const prepared =
      strategy === 'hsi'
        ? this.preparePacket(light, 'hsi', { ...hsiTarget, brightness: body.brightness }, state)
        : this.preparePacket(light, 'cct', { ...body, kelvin: Math.min(kelvin, caps.cct_max) }, state);
    return { strategy, expected, prepared };
  }

  async automaticCct(key: string, body: Record<string, unknown>, signal?: AbortSignal): Promise<AutomaticCctResult> {
    const light = this.light(key);
    const kelvin = numberInRange(body.kelvin, 'simulated CCT', SIMULATED_CCT_MIN, SIMULATED_CCT_MAX);
    if (body.brightness !== undefined) numberInRange(body.brightness, 'brightness', 0, 100);
    if (this.isDisconnected(light.key)) return { skipped: true as const, reason: 'disconnected' };
    return this.serialize(async () => {
      if (this.overrideStatus([key])[key] > 0) return { skipped: true as const, reason: 'manual-override' };
      const state = await this.readWithReconnect(light.address, signal);
      const wasAutomaticOff = this.isAutomaticOff(key);
      if (state.sleep && !wasAutomaticOff) return { skipped: true as const, reason: 'light-off' };
      const caps = capabilities(light);
      if (kelvin < caps.cct_min && !caps.hsi_support) {
        return this.applyAutomaticWhiteOff(light, body, state, signal);
      }
      const fan = await this.readFanWithReconnect(light.address, signal);
      if (fan.highTemperature) return { skipped: true as const, reason: 'thermal-protection' };
      if (fan.mode === FAN_MODES.off || (fan.mode === FAN_MODES.manual && fan.speed === 0))
        return { skipped: true as const, reason: 'stopped-cooling' };
      const { strategy, expected, prepared } = this.planAutomaticTarget(light, kelvin, body, state);
      if (this.matches(state, expected)) {
        this.rememberSteady(light, state);
        this.setAutomaticOff(key, false);
        return { skipped: false as const, strategy, state };
      }
      this.rememberSteady(light, state);
      const applied = await this.apply(prepared, signal);
      this.setAutomaticOff(key, false);
      return { skipped: false as const, strategy, state: applied };
    }, signal);
  }

  /**
   * Batched circadian automatic-CCT update: pipelines state+fan pre-reads, commits steady-state
   * history in a single disk write, burst-sends changing fixtures, shares one 200ms settle sleep,
   * and pipelines verification readbacks while isolating per-fixture errors.
   */
  async automaticCctScheduledBatch(
    targets: Array<{ key: string; body: Record<string, unknown> }>,
    signal?: AbortSignal
  ): Promise<Record<string, AutomaticCctBatchOutcome>> {
    if (!targets.length) return {};
    const outcomes: Record<string, AutomaticCctBatchOutcome> = {};
    const active: Array<{ light: MeshLight; kelvin: number; body: Record<string, unknown> }> = [];
    for (const item of targets) {
      try {
        const light = this.light(item.key);
        const kelvin = numberInRange(item.body.kelvin, 'simulated CCT', SIMULATED_CCT_MIN, SIMULATED_CCT_MAX);
        if (item.body.brightness !== undefined) numberInRange(item.body.brightness, 'brightness', 0, 100);
        if (this.isDisconnected(light.key)) {
          outcomes[item.key] = { ok: true, result: { skipped: true, reason: 'disconnected' } };
          continue;
        }
        active.push({ light, kelvin, body: item.body });
      } catch (error) {
        outcomes[item.key] = { ok: false, error: error instanceof Error ? error : new Error(String(error)) };
      }
    }
    if (!active.length) return outcomes;

    await this.serialize(async () => {
      const toProbe: typeof active = [];
      for (const item of active) {
        if (this.overrideStatus([item.light.key])[item.light.key] > 0) {
          outcomes[item.light.key] = { ok: true, result: { skipped: true, reason: 'manual-override' } };
        } else {
          toProbe.push(item);
        }
      }
      if (!toProbe.length) return;
      signal?.throwIfAborted();
      try {
        await this.ensureLinkReady();
      } catch (error) {
        const err = error instanceof Error ? error : new Error(String(error));
        outcomes[toProbe[0].light.key] = { ok: false, error: err };
        for (let i = 1; i < toProbe.length; i++) {
          outcomes[toProbe[i].light.key] = { ok: true, result: { skipped: true, reason: 'ble-unavailable' } };
        }
        return;
      }

      const readFan = this.link.readFan?.bind(this.link);
      type PreReadResult =
        | { ok: true; state: FixtureState; fan?: FanState; fanError?: unknown }
        | { ok: false; error: Error };
      const preReads = await mapBounded(
        toProbe,
        MESH_PIPELINE_WIDTH,
        async ({ light, kelvin }): Promise<PreReadResult> => {
          const caps = capabilities(light);
          const needsWhiteOff = kelvin < caps.cct_min && !caps.hsi_support;
          const statePromise = this.readWithReconnect(light.address, signal);
          const fanPromise =
            !needsWhiteOff && readFan
              ? readFan(light.address).then(
                  (raw) => ({ ok: true as const, fan: describeFan(FanStateSchema.parse(raw)) }),
                  (error: unknown) => ({ ok: false as const, error })
                )
              : Promise.resolve(undefined);
          try {
            const [state, fanOutcome] = await Promise.all([statePromise, fanPromise]);
            if (fanOutcome && !fanOutcome.ok) {
              return { ok: true, state, fanError: fanOutcome.error };
            }
            return { ok: true, state, fan: fanOutcome?.fan };
          } catch (error) {
            if (signal?.aborted) throw error;
            return { ok: false, error: error instanceof Error ? error : new Error(String(error)) };
          }
        },
        signal
      );

      const steadyBatch: Record<string, FixtureState> = {};
      const clearAutoOff: Record<string, boolean> = {};
      const toApply: Array<{ light: MeshLight; strategy: 'cct' | 'hsi'; prepared: Prepared }> = [];
      const whiteOffItems: Array<{ light: MeshLight; body: Record<string, unknown>; state: FixtureState }> = [];

      for (let i = 0; i < toProbe.length; i++) {
        const { light, kelvin, body } = toProbe[i];
        const pre = preReads[i];
        if (!pre.ok) {
          outcomes[light.key] = { ok: false, error: pre.error };
          continue;
        }
        const state = pre.state;
        const wasAutomaticOff = this.isAutomaticOff(light.key);
        if (state.sleep && !wasAutomaticOff) {
          outcomes[light.key] = { ok: true, result: { skipped: true, reason: 'light-off' } };
          continue;
        }
        const caps = capabilities(light);
        if (kelvin < caps.cct_min && !caps.hsi_support) {
          whiteOffItems.push({ light, body, state });
          continue;
        }
        let fan = pre.fan;
        if (!fan) {
          try {
            fan = await this.readFanWithReconnect(light.address, signal);
          } catch (error) {
            if (signal?.aborted) throw error;
            outcomes[light.key] = { ok: false, error: error instanceof Error ? error : new Error(String(error)) };
            continue;
          }
        }
        if (fan.highTemperature) {
          outcomes[light.key] = { ok: true, result: { skipped: true, reason: 'thermal-protection' } };
          continue;
        }
        if (fan.mode === FAN_MODES.off || (fan.mode === FAN_MODES.manual && fan.speed === 0)) {
          outcomes[light.key] = { ok: true, result: { skipped: true, reason: 'stopped-cooling' } };
          continue;
        }
        let planned: ReturnType<VerifiedController['planAutomaticTarget']>;
        try {
          planned = this.planAutomaticTarget(light, kelvin, body, state);
        } catch (error) {
          outcomes[light.key] = { ok: false, error: error instanceof Error ? error : new Error(String(error)) };
          continue;
        }
        const { strategy, expected, prepared } = planned;
        if (state.mode !== 'effect') steadyBatch[light.key] = state;
        if (this.matches(state, expected)) {
          if (wasAutomaticOff) clearAutoOff[light.key] = false;
          outcomes[light.key] = { ok: true, result: { skipped: false, strategy, state } };
          continue;
        }
        toApply.push({ light, strategy, prepared });
      }

      // Single batched runtime commit for steady states + already-matching automaticOff clears.
      if (Object.keys(steadyBatch).length || Object.keys(clearAutoOff).length) {
        if (this.history?.updateRuntime) {
          this.history.updateRuntime({
            ...(Object.keys(steadyBatch).length ? { steady: steadyBatch } : {}),
            ...(Object.keys(clearAutoOff).length ? { automaticOff: clearAutoOff } : {}),
          });
        } else {
          this.persistSteadyBatch(steadyBatch);
          for (const key of Object.keys(clearAutoOff)) this.history?.setAutomaticOff?.(key, false);
        }
        for (const [key, state] of Object.entries(steadyBatch)) this.steadyStates.set(key, state);
        for (const key of Object.keys(clearAutoOff)) this.automaticOff.delete(key);
      }

      const postSteady: Record<string, FixtureState> = {};
      const postAutoOff: Record<string, boolean> = {};
      let postThrew = false;
      try {
        if (toApply.length) {
          const sent = new Set<string>();
          try {
            await this.ensureLinkReady();
            for (const item of toApply) {
              signal?.throwIfAborted();
              await this.link.send(item.light.address, item.prepared.payload);
              sent.add(item.light.key);
            }
          } catch (error) {
            if (signal?.aborted) throw error;
          }
          if (sent.size > 0) await this.wait(200, signal);

          const verifyPass = await mapBounded(
            toApply,
            MESH_PIPELINE_WIDTH,
            async (item) => {
              if (!sent.has(item.light.key) || !this.link.ready) return { verified: false as const };
              try {
                const observed = await this.link.readState(item.light.address);
                if (this.matches(observed, item.prepared.expected)) {
                  this.heard(item.light.address);
                  return { verified: true as const, state: observed };
                }
                return { verified: false as const };
              } catch (error) {
                if (signal?.aborted) throw error;
                return { verified: false as const };
              }
            },
            signal
          );

          for (let i = 0; i < toApply.length; i++) {
            const item = toApply[i];
            const verified = verifyPass[i];
            if (verified.verified) {
              if (this.isAutomaticOff(item.light.key)) postAutoOff[item.light.key] = false;
              outcomes[item.light.key] = {
                ok: true,
                result: { skipped: false, strategy: item.strategy, state: verified.state },
              };
            } else {
              try {
                const applied = await this.apply(item.prepared, signal);
                if (this.isAutomaticOff(item.light.key)) postAutoOff[item.light.key] = false;
                outcomes[item.light.key] = {
                  ok: true,
                  result: { skipped: false, strategy: item.strategy, state: applied },
                };
              } catch (error) {
                if (signal?.aborted) throw error;
                outcomes[item.light.key] = {
                  ok: false,
                  error: error instanceof Error ? error : new Error(String(error)),
                };
              }
            }
          }
        }

        if (whiteOffItems.length) {
          const whiteOutcomes = await this.applyAutomaticWhiteOffBatch(
            whiteOffItems,
            postSteady,
            postAutoOff,
            signal,
            false
          );
          for (const [key, outcome] of whiteOutcomes) {
            outcomes[key] = outcome;
          }
        }
      } catch (error) {
        postThrew = true;
        throw error;
      } finally {
        if (postThrew) {
          try {
            this.commitRuntimeBatch(postSteady, postAutoOff);
          } catch {
            // Preserve the thrown abort error while best-effort persisting mesh state.
          }
        } else {
          this.commitRuntimeBatch(postSteady, postAutoOff);
        }
      }
    }, signal);

    return outcomes;
  }

  async automaticCctBatch(
    targets: AutomaticCctTarget[],
    signal?: AbortSignal
  ): Promise<Record<string, AutomaticCctBatchItem>> {
    if (!targets.length) throw new Error('Automatic CCT batch requires nonempty targets');
    const seen = new Set<string>();
    const validated = targets.map((target) => {
      if (seen.has(target.key)) throw new Error(`Duplicate automatic CCT target: ${target.key}`);
      seen.add(target.key);
      const light = this.light(target.key);
      const kelvin = numberInRange(target.kelvin, 'simulated CCT', SIMULATED_CCT_MIN, SIMULATED_CCT_MAX);
      const brightness =
        target.brightness === undefined ? undefined : numberInRange(target.brightness, 'brightness', 0, 100);
      const gm = target.gm === undefined ? undefined : numberInRange(target.gm, 'G/M', -100, 100);
      return { light, kelvin, brightness, gm };
    });
    const targetLights = validated.map((item) => item.light);
    return this.serialize(
      async () => {
        const results: Record<string, AutomaticCctBatchItem> = {};
        const pendingSteady: Record<string, FixtureState> = {};
        const pendingAutoOff: Record<string, boolean> = {};
        const overrides = this.overrideStatus(targetLights.map((light) => light.key));
        const eligible: typeof validated = [];
        for (const item of validated) {
          if (this.isDisconnected(item.light.key)) {
            results[item.light.key] = { skipped: true, reason: 'disconnected' };
          } else if (overrides[item.light.key] > 0) {
            results[item.light.key] = { skipped: true, reason: 'manual-override' };
          } else {
            eligible.push(item);
          }
        }
        if (!eligible.length) return inOrder(targetLights, results);

        if (!this.link.ready) {
          try {
            await this.link.connect();
            this.connected();
          } catch (error) {
            throw error instanceof BleUnavailableError
              ? error
              : new BleUnavailableError((error as Error).message, 0, { cause: error });
          }
        }

        let threw = false;
        try {
          // Phase 1: pipelined state reads (reachable lights first so proxy is proven before silent lights time out).
          const byKey = new Map(eligible.map((item) => [item.light.key, item]));
          const orderedEligible = this.byReach(eligible.map((item) => item.light)).map(
            (light) => byKey.get(light.key) as (typeof eligible)[number]
          );
          const stateByKey = new Map<string, FixtureState>();
          await mapBounded(orderedEligible, MESH_PIPELINE_WIDTH, async (item) => {
            try {
              stateByKey.set(item.light.key, await this.readWithReconnect(item.light.address, signal));
            } catch (error) {
              if (signal?.aborted || error instanceof BleUnavailableError) throw error;
              results[item.light.key] = { error: error instanceof Error ? error.message : String(error) };
            }
          });

          const offQueue: Array<{ item: (typeof validated)[number]; state: FixtureState }> = [];
          const fanReadQueue: Array<{ item: (typeof validated)[number]; state: FixtureState }> = [];
          for (const item of eligible) {
            const state = stateByKey.get(item.light.key);
            if (!state) continue;
            const wasAutomaticOff = this.isAutomaticOff(item.light.key);
            if (state.sleep && !wasAutomaticOff) {
              results[item.light.key] = { skipped: true, reason: 'light-off' };
              continue;
            }
            const caps = capabilities(item.light);
            if (item.kelvin < caps.cct_min && !caps.hsi_support) {
              offQueue.push({ item, state });
            } else {
              fanReadQueue.push({ item, state });
            }
          }

          // Phase 2: pipelined fan reads for lights that will stay awake / turn on.
          const fanByKey = new Map<string, FanState>();
          if (fanReadQueue.length) {
            await mapBounded(fanReadQueue, MESH_PIPELINE_WIDTH, async ({ item }) => {
              try {
                fanByKey.set(item.light.key, await this.readFanWithReconnect(item.light.address, signal));
              } catch (error) {
                if (signal?.aborted || error instanceof BleUnavailableError) throw error;
                results[item.light.key] = { error: error instanceof Error ? error.message : String(error) };
              }
            });
          }

          const writeQueue: Array<{
            item: (typeof validated)[number];
            strategy: 'cct' | 'hsi';
            prepared: Prepared;
          }> = [];
          for (const { item, state } of fanReadQueue) {
            const fan = fanByKey.get(item.light.key);
            if (!fan) continue;
            if (fan.highTemperature) {
              results[item.light.key] = { skipped: true, reason: 'thermal-protection' };
              continue;
            }
            if (fan.mode === FAN_MODES.off || (fan.mode === FAN_MODES.manual && fan.speed === 0)) {
              results[item.light.key] = { skipped: true, reason: 'stopped-cooling' };
              continue;
            }
            const caps = capabilities(item.light);
            const strategy =
              caps.hsi_support && (item.kelvin < caps.cct_min || item.kelvin > caps.cct_max)
                ? ('hsi' as const)
                : ('cct' as const);
            const targetIntensity = item.brightness === undefined ? state.intensity : Math.round(item.brightness) * 10;
            const expected: Partial<FixtureState> = { sleep: false, intensity: targetIntensity };
            let hsiTarget: { hue: number; saturation: number } | undefined;
            if (strategy === 'hsi') {
              hsiTarget = kelvinToHSI(item.kelvin, item.light.model);
              expected.mode = 'hsi';
              expected.hue = Math.round(numberInRange(hsiTarget.hue, 'hue', 0, 360)) % 360;
              expected.sat = Math.round(numberInRange(hsiTarget.saturation, 'saturation', 0, 100));
            } else {
              expected.mode = 'cct';
              expected.cct =
                Math.round(
                  numberInRange(Math.min(item.kelvin, caps.cct_max), 'CCT', caps.cct_min, caps.cct_max) / 100
                ) * 100;
              if (caps.gm_support) {
                expected.gm = Math.round(numberInRange(item.gm ?? state.gm ?? 0, 'G/M', -100, 100) / 10) * 10;
              }
            }
            if (this.matches(state, expected)) {
              if (state.mode !== 'effect') pendingSteady[item.light.key] = state;
              if (this.isAutomaticOff(item.light.key)) pendingAutoOff[item.light.key] = false;
              results[item.light.key] = { skipped: false, strategy, state };
              continue;
            }
            if (state.mode !== 'effect') pendingSteady[item.light.key] = state;
            const body: Record<string, unknown> = {
              kelvin: item.kelvin,
              ...(item.brightness === undefined ? {} : { brightness: item.brightness }),
              ...(item.gm === undefined ? {} : { gm: item.gm }),
            };
            const prepared =
              strategy === 'hsi'
                ? this.preparePacket(item.light, 'hsi', { ...hsiTarget, brightness: item.brightness }, state)
                : this.preparePacket(
                    item.light,
                    'cct',
                    { ...body, kelvin: Math.min(item.kelvin, caps.cct_max) },
                    state
                  );
            writeQueue.push({ item, strategy, prepared });
          }

          // Phase 3: white-only fixtures below native CCT range (batched park at cct_min + power off).
          if (offQueue.length) {
            const whiteOutcomes = await this.applyAutomaticWhiteOffBatch(
              offQueue.map(({ item, state }) => ({
                light: item.light,
                body: {
                  kelvin: item.kelvin,
                  ...(item.brightness === undefined ? {} : { brightness: item.brightness }),
                  ...(item.gm === undefined ? {} : { gm: item.gm }),
                },
                state,
              })),
              pendingSteady,
              pendingAutoOff,
              signal,
              true
            );
            for (const [key, outcome] of whiteOutcomes) {
              if (outcome.ok) {
                results[key] = outcome.result as AutomaticCctOutcome;
              } else {
                results[key] = { error: outcome.error.message };
              }
            }
          }

          // Phase 4: burst-send changing targets, one shared 200ms settle sleep, pipelined verify.
          if (writeQueue.length === 1) {
            const entry = writeQueue[0];
            try {
              const applied = await this.apply(entry.prepared, signal);
              if (this.isAutomaticOff(entry.item.light.key)) pendingAutoOff[entry.item.light.key] = false;
              results[entry.item.light.key] = { skipped: false, strategy: entry.strategy, state: applied };
            } catch (error) {
              if (signal?.aborted || error instanceof BleUnavailableError) throw error;
              results[entry.item.light.key] = { error: error instanceof Error ? error.message : String(error) };
            }
          } else if (writeQueue.length > 1) {
            const sentKeys = new Set<string>();
            try {
              if (!this.link.ready) {
                await this.link.connect();
                this.connected();
              }
              for (const entry of writeQueue) {
                signal?.throwIfAborted();
                await this.link.send(entry.prepared.light.address, entry.prepared.payload);
                sentKeys.add(entry.item.light.key);
              }
            } catch (error) {
              if (signal?.aborted || error instanceof BleUnavailableError) throw error;
            }
            if (sentKeys.size > 0) await this.wait(200, signal);

            const retryQueue: typeof writeQueue = [];
            const sentEntries = writeQueue.filter((entry) => sentKeys.has(entry.item.light.key));
            const unsentEntries = writeQueue.filter((entry) => !sentKeys.has(entry.item.light.key));
            const verifiedMap = new Map<string, FixtureState>();
            await mapBounded(sentEntries, MESH_PIPELINE_WIDTH, async (entry) => {
              try {
                const observed = await this.readWithReconnect(entry.prepared.light.address, signal);
                if (this.matches(observed, entry.prepared.expected)) {
                  verifiedMap.set(entry.item.light.key, observed);
                }
              } catch (error) {
                if (signal?.aborted || error instanceof BleUnavailableError) throw error;
              }
            });
            for (const entry of writeQueue) {
              const verified = verifiedMap.get(entry.item.light.key);
              if (verified) {
                if (this.isAutomaticOff(entry.item.light.key)) pendingAutoOff[entry.item.light.key] = false;
                results[entry.item.light.key] = { skipped: false, strategy: entry.strategy, state: verified };
              } else {
                retryQueue.push(entry);
              }
            }
            for (const entry of unsentEntries) {
              if (!retryQueue.includes(entry)) retryQueue.push(entry);
            }
            for (const entry of retryQueue) {
              try {
                const applied = await this.apply(entry.prepared, signal);
                if (this.isAutomaticOff(entry.item.light.key)) pendingAutoOff[entry.item.light.key] = false;
                results[entry.item.light.key] = { skipped: false, strategy: entry.strategy, state: applied };
              } catch (error) {
                if (signal?.aborted || error instanceof BleUnavailableError) throw error;
                results[entry.item.light.key] = { error: error instanceof Error ? error.message : String(error) };
              }
            }
          }
        } catch (error) {
          threw = true;
          throw error;
        } finally {
          // Phase 5: single batched disk commit for all steady-state and automaticOff updates.
          if (threw) {
            try {
              this.commitRuntimeBatch(pendingSteady, pendingAutoOff);
            } catch {
              // Preserve the thrown abort / BleUnavailableError while best-effort persisting mesh state.
            }
          } else {
            this.commitRuntimeBatch(pendingSteady, pendingAutoOff);
          }
        }
        return inOrder(targetLights, results);
      },
      signal,
      true
    );
  }
  async productInfo(key: string): Promise<ProductInfo> {
    const light = this.light(key);
    this.ensureConnected(light);
    if (!this.link.readProductInfo) throw new Error('Product information readback is unavailable');
    const read = this.link.readProductInfo.bind(this.link);
    return this.serialize(() => this.telemetryWithReconnect(light.address, () => read(light.address)), undefined, true);
  }
  async productInfoBatch(keys: string[], signal?: AbortSignal): Promise<Record<string, ProductInfo>> {
    if (!keys.length || new Set(keys).size !== keys.length)
      throw new Error('Product information batch requires unique, nonempty targets');
    const lights = this.connectedLights(keys);
    if (!this.link.readProductInfo) throw new Error('Product information readback is unavailable');
    const read = this.link.readProductInfo.bind(this.link);
    return this.serialize(
      async () => {
        const ordered = this.byReach(lights);
        const entries = await mapBounded(
          ordered,
          MESH_PIPELINE_WIDTH,
          async (light) =>
            [light.key, await this.telemetryWithReconnect(light.address, () => read(light.address), signal)] as const
        );
        return inOrder(lights, Object.fromEntries(entries));
      },
      signal,
      true
    );
  }

  private serialize<T>(work: () => Promise<T>, signal?: AbortSignal, wake = false): Promise<T> {
    if (this.stopping) return Promise.reject(new Error('BLE daemon is stopping'));
    if (wake) this.link.wake?.();
    const availability = this.link.connectionStatus;
    if (availability && (availability.resetRequired || Date.now() < availability.nextRetryAt))
      return Promise.reject(
        new BleUnavailableError(availability.lastError ?? 'Bluetooth is offline', availability.nextRetryAt - Date.now())
      );
    if (this.queued >= 16) return Promise.reject(new Error('BLE command queue is full'));
    const expires = Date.now() + 45_000;
    const epoch = this.connectionEpoch;
    this.queued++;
    const operation = this.queue.then(async () => {
      if (this.stopping || Date.now() > expires) throw new Error('BLE command expired before execution');
      if (epoch !== this.connectionEpoch)
        throw new BleUnavailableError(
          'BLE connection changed; submit a new request instead of replaying queued commands'
        );
      signal?.throwIfAborted();
      try {
        return await work();
      } catch (error) {
        if (error instanceof BleUnavailableError || !this.link.ready) this.connectionEpoch++;
        throw error;
      }
    });
    this.queue = operation.then(
      () => {
        this.queued--;
      },
      () => {
        this.queued--;
      }
    );
    return operation;
  }

  async execute(
    key: string,
    action: string,
    body: Record<string, unknown>,
    signal?: AbortSignal
  ): Promise<CommandState> {
    const light = this.light(key);
    this.ensureConnected(light);
    validateAction(light, action, body);
    return this.serialize(
      async () => {
        const previous = await this.readWithReconnect(light.address, signal);
        if (action === 'state') return previous;
        if (action === 'effect-stop' && previous.mode !== 'effect') return previous;
        const prepared = this.preparePacket(light, action, body, previous);
        this.hold(
          [key],
          this.defaultManualOverrideMinutes,
          false,
          true,
          previous.mode !== 'effect' ? { [key]: previous } : undefined
        );
        if (action === 'effect-trigger') {
          signal?.throwIfAborted();
          await this.link.send(light.address, prepared.payload);
          try {
            const observed = await this.readWithReconnect(light.address, signal);
            if (!this.matches(observed, prepared.expected)) throw new Error('Effect settings readback mismatch');
            return { ...observed, triggerRequest: { sent: true, eventConfirmed: false } };
          } catch (error) {
            throw new Error(`Trigger may have been delivered; not retried: ${(error as Error).message}`, {
              cause: error,
            });
          }
        }
        const state = await this.apply(prepared, signal);
        const steady = this.steadyStates.get(key) ?? this.history?.getSteady(key);
        if (action === 'effect-stop' && steady?.sleep && !state.sleep) {
          return this.apply({ light, payload: powerPacket(false), expected: { sleep: true } }, signal);
        }
        return state;
      },
      signal,
      true
    );
  }

  private needsPreRead(light: MeshLight, action: string, body: Record<string, unknown>): boolean {
    if (action === 'on' || action === 'off' || action === 'brightness') return false;
    if (action === 'hsi' || action === 'color') return body.brightness === undefined;
    const caps = capabilities(light);
    if (action === 'cct') return body.brightness === undefined || (caps.gm_support && body.gm === undefined);
    if (action === 'simulated-cct') {
      if (body.brightness === undefined) return true;
      const kelvin = Number(body.kelvin);
      return caps.gm_support && body.gm === undefined && kelvin >= caps.cct_min && kelvin <= caps.cct_max;
    }
    return true;
  }

  async batch(
    keys: string[],
    action: string,
    body: Record<string, unknown>,
    broadcast = false,
    signal?: AbortSignal,
    groupAddress?: number,
    options?: BatchOptions
  ): Promise<BatchResult> {
    if (!keys.length || new Set(keys).size !== keys.length)
      throw new Error('Batch requires unique, nonempty fixture targets');
    const lights = this.connectedLights(keys);
    for (const light of lights) validateAction(light, action, body);
    if (action === 'state') throw new Error('Use a snapshot for grouped state reads');
    if (action === 'effect-stop') {
      if (broadcast) throw new Error('Effect restoration cannot use one broadcast payload');
      const states = await this.stopEffects(keys, signal);
      return { delivery: 'batched-unicast', states };
    }
    if (broadcast && lights.length !== this.connectedLightKeys().length)
      throw new Error('Broadcast addresses the whole mesh, not a subset group');
    const persistSteady = options?.persistSteady !== false || action === 'effect';
    return this.serialize(
      async () => {
        const dummyPrevious: FixtureState = { sleep: false, intensity: 0, mode: 'cct', observedAt: '' };
        const preReadLights: MeshLight[] = [];
        const skippedKeys = new Set<string>();
        for (const light of lights) {
          if (this.needsPreRead(light, action, body)) preReadLights.push(light);
          else skippedKeys.add(light.key);
        }
        const previousByKey = new Map<string, FixtureState>();
        const steadyBatch: Record<string, FixtureState> = {};
        if (preReadLights.length) {
          await this.ensureLinkReady();
          const preStates = await mapBounded(
            preReadLights,
            MESH_PIPELINE_WIDTH,
            (light) => this.readWithReconnect(light.address, signal),
            signal
          );
          for (let i = 0; i < preReadLights.length; i++) {
            const light = preReadLights[i];
            const previous = preStates[i];
            previousByKey.set(light.key, previous);
            if (persistSteady && previous.mode !== 'effect') steadyBatch[light.key] = previous;
          }
        }
        const prepared: Prepared[] = lights.map((light) =>
          this.preparePacket(light, action, body, previousByKey.get(light.key) ?? dummyPrevious)
        );
        if (broadcast && !prepared.every((item) => item.payload.equals(prepared[0].payload))) {
          throw new Error(
            'Broadcast needs identical applied settings; specify brightness and compatible parameters explicitly'
          );
        }
        signal?.throwIfAborted();
        const native = groupAddress !== undefined && prepared.every((item) => item.payload.equals(prepared[0].payload));
        if (
          groupAddress !== undefined &&
          (!Number.isInteger(groupAddress) || groupAddress < 0xc000 || groupAddress > 0xfeff)
        )
          throw new Error('Invalid native group address');

        await this.ensureLinkReady();
        signal?.throwIfAborted();

        const deferHold = skippedKeys.size > 0;
        if (!deferHold) {
          this.hold(keys, this.defaultManualOverrideMinutes, false, true, persistSteady ? steadyBatch : undefined);
        }

        const states: Record<string, FixtureState> = {};
        const failures: string[] = [];
        let attemptedSend = false;
        let failed = false;
        try {
          try {
            if (broadcast) {
              attemptedSend = true;
              await this.link.send(0xffff, prepared[0].payload);
            } else if (native) {
              attemptedSend = true;
              await this.link.send(groupAddress, prepared[0].payload);
            } else {
              for (const item of prepared) {
                signal?.throwIfAborted();
                attemptedSend = true;
                await this.link.send(item.light.address, item.payload);
              }
            }
          } catch (error) {
            throw new Error(`Batch delivery interrupted; some lights may have changed: ${(error as Error).message}`, {
              cause: error,
            });
          }
          await this.wait(200, signal);
          const fastReadbacks = await mapBounded(
            prepared,
            MESH_PIPELINE_WIDTH,
            async (item) => {
              if (!this.link.ready) return { ok: false as const };
              try {
                const observed = await this.link.readState(item.light.address);
                this.heard(item.light.address);
                return { ok: true as const, observed };
              } catch (error) {
                if (signal?.aborted) throw error;
                return { ok: false as const };
              }
            },
            signal
          );
          for (let i = 0; i < prepared.length; i++) {
            const item = prepared[i];
            const fast = fastReadbacks[i];
            try {
              let finalState: FixtureState;
              if (fast.ok && this.matches(fast.observed, item.expected)) {
                finalState = fast.observed;
              } else if (action === 'effect-trigger') {
                const observed = fast.ok ? fast.observed : await this.readWithReconnect(item.light.address, signal);
                if (!this.matches(observed, item.expected))
                  throw new Error('Trigger settings mismatch; event not retried');
                finalState = observed;
              } else {
                finalState = await this.apply(item, signal);
              }
              states[item.light.key] = finalState;
              if (persistSteady && skippedKeys.has(item.light.key) && finalState.mode !== 'effect') {
                steadyBatch[item.light.key] = finalState;
              }
            } catch (error) {
              failures.push(`${item.light.name}: ${(error as Error).message}`);
            }
          }
        } catch (error) {
          failed = true;
          throw error;
        } finally {
          if (deferHold && attemptedSend) {
            if (failed) {
              try {
                this.hold(
                  keys,
                  this.defaultManualOverrideMinutes,
                  false,
                  true,
                  persistSteady ? steadyBatch : undefined
                );
              } catch {
                // Never mask a thrown BLE batch error with a secondary hold persistence error.
              }
            } else {
              this.hold(keys, this.defaultManualOverrideMinutes, false, true, persistSteady ? steadyBatch : undefined);
            }
          }
        }
        if (failures.length)
          throw new Error(`Partial batch failure (other lights may have changed): ${failures.join('; ')}`);
        return {
          delivery: broadcast ? 'mesh-broadcast' : native ? 'native-group' : 'batched-unicast',
          states,
          ...(action === 'effect-trigger'
            ? { triggerRequest: { sent: true as const, eventConfirmed: false as const } }
            : {}),
        };
      },
      signal,
      true
    );
  }

  async snapshot(
    keys = this.connectedLightKeys(),
    includeFans = true,
    signal?: AbortSignal
  ): Promise<Record<string, FixtureState>> {
    if (!keys.length || new Set(keys).size !== keys.length)
      throw new Error('Snapshot requires unique, nonempty targets');
    const lights = this.connectedLights(keys);
    return this.serialize(
      async () => {
        await this.ensureLinkReady();
        const ordered = this.byReach(lights);
        const entries = await mapBounded(
          ordered,
          MESH_PIPELINE_WIDTH,
          async (light) => {
            const [state, fan] = includeFans
              ? await Promise.all([
                  this.readWithReconnect(light.address, signal),
                  this.readFanWithReconnect(light.address, signal),
                ])
              : [await this.readWithReconnect(light.address, signal), undefined];
            if (!capabilities(light).gm_support) state.gm = undefined;
            if (fan) {
              const mode = parseFanMode(fan.mode);
              if (mode === 'manual')
                throw new Error(`${light.name}: cannot infer a manual fan setpoint from current RPM`);
              state.fan = { mode };
            }
            return [light.key, state] as const;
          },
          signal
        );
        const result: Record<string, FixtureState> = {};
        for (const [key, state] of entries) result[key] = state;
        return inOrder(lights, result);
      },
      signal,
      true
    );
  }

  async stopEffects(keys: string[], signal?: AbortSignal): Promise<Record<string, FixtureState>> {
    if (!keys.length || new Set(keys).size !== keys.length) throw new Error('Effect stop requires unique targets');
    const lights = this.connectedLights(keys);
    return this.serialize(
      async () => {
        const observed = await mapBounded(lights, MESH_PIPELINE_WIDTH, (light) =>
          this.readWithReconnect(light.address, signal)
        );
        const states: Record<string, FixtureState> = {};
        const restore: Record<string, FixtureState> = {};
        for (let i = 0; i < lights.length; i++) {
          const light = lights[i];
          const state = observed[i];
          states[light.key] = state;
          if (state.mode !== 'effect') continue;
          const prior = this.steadyStates.get(light.key) ?? this.history?.getSteady(light.key);
          if (!prior) throw new Error(`${light.key}: no pre-effect state; explicitly select CCT or HSI`);
          restore[light.key] = prior;
        }
        return Object.keys(restore).length ? { ...states, ...(await this.restoreNow(restore, signal)) } : states;
      },
      signal,
      true
    );
  }

  async restore(states: Record<string, FixtureState>, signal?: AbortSignal): Promise<Record<string, FixtureState>> {
    return this.serialize(() => this.restoreNow(states, signal), signal, true);
  }

  private planRestore(states: Record<string, FixtureState>) {
    const entries = Object.entries(states);
    if (!entries.length) throw new Error('Saved lighting state is empty');
    return entries.map(([key, state]) => {
      const light = this.light(key);
      this.ensureConnected(light);
      if (state.fan) {
        FanSettingSchema.parse(state.fan);
        validateFanRpm(state.fan.mode, state.fan.rpm);
        if (
          (state.fan.mode === 'off' || (state.fan.mode === 'manual' && state.fan.rpm === 0)) &&
          !state.sleep &&
          state.intensity > 0
        )
          throw new Error(`${light.name}: saved stopped cooling is incompatible with emitting LEDs`);
      }
      if (!capabilities(light).gm_support && state.gm !== undefined && state.gm !== 0)
        throw new Error(`${light.name} cannot reproduce a preset with non-neutral G/M`);
      const action = state.mode === 'effect' ? 'effect' : state.mode;
      const body: Record<string, unknown> =
        state.mode === 'hsi'
          ? { hue: state.hue, saturation: state.sat, brightness: state.intensity / 10 }
          : state.mode === 'effect'
            ? {
                name: state.effect,
                brightness: state.intensity / 10,
                frequency: state.frequency,
                ...(state.speed === undefined ? {} : { speed: state.speed }),
                ...(state.trigger === undefined ? {} : { trigger: state.trigger }),
                ...(state.cct === undefined ? {} : { kelvin: state.cct }),
                ...(state.palette === undefined ? {} : { palette: state.palette }),
                ...(state.hue === undefined ? {} : { hue: state.hue }),
                ...(state.sat === undefined ? {} : { saturation: state.sat }),
              }
            : { kelvin: state.cct, brightness: state.intensity / 10 };
      if (isColorModel(light.model) && state.mode !== 'hsi' && state.gm !== undefined) body.gm = state.gm;
      validateAction(light, action, body);
      return { light, action, body, state };
    });
  }

  validateRecall(states: Record<string, FixtureState>, seconds?: number): void {
    if (seconds === undefined) {
      this.planRestore(states);
      return;
    }
    numberInRange(seconds, 'transition seconds', 0.5, 20);
    const lights = this.connectedLights(Object.keys(states));
    if (!lights.length) throw new Error('Scene transition requires targets');
    for (const light of lights) {
      const to = states[light.key];
      validateAction(light, to.mode, this.steadyBody(light, to));
      if (!capabilities(light).gm_support && to.gm !== undefined && to.gm !== 0)
        throw new Error('Target fixture does not support G/M');
      if (to.fan) {
        FanSettingSchema.parse(to.fan);
        if ((to.fan.mode === 'off' || (to.fan.mode === 'manual' && to.fan.rpm === 0)) && !to.sleep && to.intensity > 0)
          throw new Error('Stopped fan cannot accompany an emitting scene');
      }
    }
  }

  private async restoreNow(
    states: Record<string, FixtureState>,
    signal?: AbortSignal
  ): Promise<Record<string, FixtureState>> {
    const entries = Object.entries(states);
    const actions = this.planRestore(states);
    const result: Record<string, FixtureState> = {};
    const fanActions = actions.filter((item) => item.state.fan !== undefined);
    const initialFans = new Map<string, FanState>();
    if (fanActions.length) {
      await this.ensureLinkReady();
      const readFans = await mapBounded(
        fanActions,
        MESH_PIPELINE_WIDTH,
        ({ light }) => this.readFanWithReconnect(light.address, signal),
        signal
      );
      for (let i = 0; i < fanActions.length; i++) {
        const { light, state } = fanActions[i];
        const fan = readFans[i];
        if (fan.highTemperature) throw new FanThermalError(light);
        if (state.fan && !fan.supported[state.fan.mode])
          throw new Error(`${light.name} does not advertise ${state.fan.mode} fan mode`);
        initialFans.set(light.key, fan);
      }
    }
    this.hold(entries.map(([key]) => key));

    const nonStoppedFans = fanActions
      .filter(({ state }) => {
        const fan = state.fan;
        return fan !== undefined && fan.mode !== 'off' && !(fan.mode === 'manual' && fan.rpm === 0);
      })
      .map(({ light, state }) => ({
        light,
        desired: (state.fan as NonNullable<FixtureState['fan']>).mode,
        rpm: (state.fan as NonNullable<FixtureState['fan']>).rpm,
      }));
    if (nonStoppedFans.length) {
      await this.applyFansBatch(nonStoppedFans, initialFans, signal);
    }

    const phase1: Prepared[] = [];
    const preEffectSteady: Record<string, FixtureState> = {};
    const effectActions = actions.filter(({ state }) => state.mode === 'effect');
    const beforeByKey = new Map<string, FixtureState>();
    try {
      if (effectActions.length) {
        await this.ensureLinkReady();
        const beforeStates = await mapBounded(
          effectActions,
          MESH_PIPELINE_WIDTH,
          ({ light }) => this.readWithReconnect(light.address, signal),
          signal
        );
        for (let i = 0; i < effectActions.length; i++) {
          const { light } = effectActions[i];
          const before = beforeStates[i];
          beforeByKey.set(light.key, before);
          if (before.mode !== 'effect') {
            this.steadyStates.set(light.key, before);
            preEffectSteady[light.key] = before;
          }
        }
      }
      for (const { light, action, body, state } of actions) {
        const previous = beforeByKey.get(light.key) ?? state;
        phase1.push(this.preparePacket(light, action, state.sleep ? { ...body, brightness: 0 } : body, previous));
      }
    } finally {
      this.persistSteadyBatch(preEffectSteady);
    }
    Object.assign(result, await this.applyBatch(phase1, signal));

    const powerItems: Prepared[] = [];
    for (const { light, state } of actions) {
      if (result[light.key].sleep !== state.sleep) {
        powerItems.push({
          light,
          payload: powerPacket(!state.sleep),
          expected: { sleep: state.sleep },
        });
      }
    }
    if (powerItems.length) Object.assign(result, await this.applyBatch(powerItems, signal));

    const sleepBrightnessItems: Prepared[] = [];
    for (const { light, state } of actions) {
      if (state.sleep && state.intensity !== 0) {
        sleepBrightnessItems.push({
          light,
          payload: brightnessPacket(state.intensity),
          expected: { sleep: true, intensity: state.intensity },
        });
      }
    }
    if (sleepBrightnessItems.length) Object.assign(result, await this.applyBatch(sleepBrightnessItems, signal));

    const postSteady: Record<string, FixtureState> = {};
    for (const { light, state } of actions) {
      if (state.mode !== 'effect' && result[light.key]?.mode !== 'effect') {
        postSteady[light.key] = result[light.key];
      }
    }
    this.persistSteadyBatch(postSteady);

    const stoppedFans = fanActions
      .filter(({ state }) => {
        const fan = state.fan;
        return fan !== undefined && (fan.mode === 'off' || (fan.mode === 'manual' && fan.rpm === 0));
      })
      .map(({ light, state }) => ({
        light,
        desired: (state.fan as NonNullable<FixtureState['fan']>).mode,
        rpm: (state.fan as NonNullable<FixtureState['fan']>).rpm,
      }));
    if (stoppedFans.length) {
      for (const { light } of stoppedFans) {
        const observed = result[light.key];
        if (!observed || (!observed.sleep && observed.intensity > 0)) {
          throw new Error(
            `${light.name}: switch the LEDs off or set brightness to zero before requesting stopped cooling`
          );
        }
      }
      await this.applyFansBatch(stoppedFans, initialFans, signal, result);
    }
    for (const { light, state } of actions) {
      if (state.fan) result[light.key].fan = state.fan;
    }
    return inOrder(
      actions.map((item) => item.light),
      result
    );
  }

  private async applyBatch(items: Prepared[], signal?: AbortSignal): Promise<Record<string, FixtureState>> {
    if (!items.length) return {};
    if (items.length === 1) {
      return { [items[0].light.key]: await this.apply(items[0], signal) };
    }
    const sentKeys = new Set<string>();
    try {
      if (!this.link.ready) {
        await this.link.connect();
        this.connected();
      }
      for (const item of items) {
        signal?.throwIfAborted();
        await this.link.send(item.light.address, item.payload);
        sentKeys.add(item.light.key);
      }
    } catch (error) {
      if (signal?.aborted) throw error;
    }
    if (sentKeys.size > 0) await this.wait(200, signal);
    const fastVerify = await mapBounded(
      items,
      MESH_PIPELINE_WIDTH,
      async (item) => {
        if (!sentKeys.has(item.light.key) || !this.link.ready) return { ok: false as const };
        try {
          const observed = await this.link.readState(item.light.address);
          if (this.matches(observed, item.expected)) {
            this.heard(item.light.address);
            return { ok: true as const, state: observed };
          }
          return { ok: false as const };
        } catch (error) {
          if (signal?.aborted) throw error;
          return { ok: false as const };
        }
      },
      signal
    );
    const states: Record<string, FixtureState> = {};
    for (let i = 0; i < items.length; i++) {
      const item = items[i];
      signal?.throwIfAborted();
      const verified = fastVerify[i];
      if (verified.ok) {
        states[item.light.key] = verified.state;
      } else {
        states[item.light.key] = await this.apply(item, signal);
      }
    }
    return states;
  }

  async fade(keys: string[], brightness: unknown, seconds: unknown, signal?: AbortSignal): Promise<BatchResult> {
    const target = Math.round(numberInRange(brightness, 'brightness', 0, 100)) * 10;
    const duration = numberInRange(seconds, 'fade duration in seconds', 0.5, 20) * 1000;
    if (!keys.length || new Set(keys).size !== keys.length) throw new Error('Fade requires unique, nonempty targets');
    const lights = this.connectedLights(keys);
    return this.serialize(
      async () => {
        await this.ensureLinkReady();
        const readStates = await mapBounded(
          lights,
          MESH_PIPELINE_WIDTH,
          (light) => this.readWithReconnect(light.address, signal),
          signal
        );
        const starts = lights.map((light, index) => {
          const state = readStates[index];
          if (state.mode === 'effect') throw new Error('Stop native effects before starting a brightness fade');
          return { light, state };
        });
        const steps = Math.ceil(duration / 500);
        this.hold(keys);
        const start = Date.now();
        const states: Record<string, FixtureState> = {};
        try {
          for (let step = 1; step <= steps; step++) {
            await this.wait(Math.max(0, start + (duration * step) / steps - Date.now()), signal);
            for (const { light, state } of starts) {
              signal?.throwIfAborted();
              const intensity = Math.round((state.intensity + ((target - state.intensity) * step) / steps) / 10) * 10;
              await this.link.send(light.address, brightnessPacket(intensity));
            }
          }
          const fastVerify = await mapBounded(
            starts,
            MESH_PIPELINE_WIDTH,
            async ({ light, state }) => {
              const expected = { intensity: target, sleep: state.sleep };
              if (!this.link.ready) return { ok: false as const, expected };
              try {
                const observed = await this.link.readState(light.address);
                if (this.matches(observed, expected)) {
                  this.heard(light.address);
                  return { ok: true as const, observed, expected };
                }
                return { ok: false as const, expected };
              } catch (error) {
                if (signal?.aborted) throw error;
                return { ok: false as const, expected };
              }
            },
            signal
          );
          for (let i = 0; i < starts.length; i++) {
            const { light } = starts[i];
            const v = fastVerify[i];
            states[light.key] = v.ok
              ? v.observed
              : await this.apply({ light, payload: brightnessPacket(target), expected: v.expected }, signal);
          }
        } catch (error) {
          throw new Error(`Fade interrupted; lights may be at intermediate brightness: ${(error as Error).message}`, {
            cause: error,
          });
        }
        return { delivery: 'batched-unicast', states };
      },
      signal,
      true
    );
  }

  async transition(
    keys: string[],
    action: string,
    body: Record<string, unknown>,
    seconds: number,
    signal?: AbortSignal
  ): Promise<BatchResult> {
    if (!['cct', 'hsi', 'brightness'].includes(action)) throw new Error('Transitions support cct, hsi or brightness');
    if (!keys.length || new Set(keys).size !== keys.length) throw new Error('Transition requires unique targets');
    const lights = this.connectedLights(keys);
    for (const light of lights) validateAction(light, action, body);
    return this.serialize(
      async () => {
        await this.ensureLinkReady();
        const readStates = await mapBounded(
          lights,
          MESH_PIPELINE_WIDTH,
          (light) => this.readWithReconnect(light.address, signal),
          signal
        );
        const starts: Record<string, FixtureState> = {};
        const targets: Record<string, FixtureState> = {};
        for (let i = 0; i < lights.length; i++) {
          const light = lights[i];
          const state = readStates[i];
          starts[light.key] = state;
          targets[light.key] = {
            ...state,
            ...this.preparePacket(light, action, body, state).expected,
            sleep: state.sleep,
          };
          if (!capabilities(light).gm_support) targets[light.key].gm = undefined;
        }
        return this.transitionNow(starts, targets, seconds, signal);
      },
      signal,
      true
    );
  }

  async transitionScene(
    targets: Record<string, FixtureState>,
    seconds: number,
    signal?: AbortSignal
  ): Promise<BatchResult> {
    const lights = this.connectedLights(Object.keys(targets));
    if (!lights.length) throw new Error('Scene transition requires targets');
    return this.serialize(
      async () => {
        await this.ensureLinkReady();
        const readStates = await mapBounded(
          lights,
          MESH_PIPELINE_WIDTH,
          (light) => this.readWithReconnect(light.address, signal),
          signal
        );
        const starts: Record<string, FixtureState> = {};
        for (let i = 0; i < lights.length; i++) starts[lights[i].key] = readStates[i];
        return this.transitionNow(starts, targets, seconds, signal);
      },
      signal,
      true
    );
  }

  private steadyBody(light: MeshLight, state: FixtureState): Record<string, unknown> {
    if (state.mode === 'effect') throw new Error('Stop native effects before a transition');
    return state.mode === 'hsi'
      ? { hue: state.hue, saturation: state.sat, brightness: state.intensity / 10 }
      : {
          kelvin: state.cct,
          brightness: state.intensity / 10,
          ...(capabilities(light).gm_support ? { gm: state.gm ?? 0 } : {}),
        };
  }

  private async transitionNow(
    starts: Record<string, FixtureState>,
    targets: Record<string, FixtureState>,
    seconds: number,
    signal?: AbortSignal
  ): Promise<BatchResult> {
    const duration = numberInRange(seconds, 'transition seconds', 0.5, 20) * 1000;
    const lights = Object.keys(targets).map((key) => this.light(key));
    for (const light of lights) {
      const from = starts[light.key],
        to = targets[light.key];
      validateAction(light, to.mode, this.steadyBody(light, to));
      this.steadyBody(light, from);
      if (from.mode !== to.mode && duration < 1000)
        throw new Error('Cross-mode transitions require at least one second');
      if (!capabilities(light).gm_support && to.gm !== undefined && to.gm !== 0)
        throw new Error('Target fixture does not support G/M');
      if (to.fan) {
        FanSettingSchema.parse(to.fan);
        validateFanRpm(to.fan.mode, to.fan.rpm);
        if ((to.fan.mode === 'off' || (to.fan.mode === 'manual' && to.fan.rpm === 0)) && !to.sleep && to.intensity > 0)
          throw new Error('Stopped fan cannot accompany an emitting scene');
      }
    }
    await this.ensureLinkReady();
    const initialFans = new Map<string, FanState>();
    const observedFans = await mapBounded(
      lights,
      MESH_PIPELINE_WIDTH,
      (light) => this.readFanWithReconnect(light.address, signal),
      signal
    );
    for (let i = 0; i < lights.length; i++) {
      const light = lights[i];
      const from = starts[light.key],
        to = targets[light.key];
      const fan = observedFans[i];
      if (fan.highTemperature) throw new FanThermalError(light);
      if (to.fan && !fan.supported[to.fan.mode])
        throw new Error(`${light.name} does not advertise ${to.fan.mode} fan mode`);
      if (
        (fan.mode === FAN_MODES.off || (fan.mode === FAN_MODES.manual && fan.speed === 0)) &&
        ((!from.sleep && from.intensity > 0) || (!to.sleep && to.intensity > 0)) &&
        (!to.fan || to.fan.mode === 'off' || (to.fan.mode === 'manual' && to.fan.rpm === 0))
      )
        throw new Error(`${light.name}: select a cooling profile before increasing output`);
      initialFans.set(light.key, fan);
    }
    signal?.throwIfAborted();
    const steadyStarts: Record<string, FixtureState> = {};
    for (const light of lights) {
      const from = starts[light.key];
      if (from.mode !== 'effect') steadyStarts[light.key] = from;
    }
    this.hold(
      lights.map((light) => light.key),
      this.defaultManualOverrideMinutes,
      false,
      true,
      steadyStarts
    );
    const nonStoppedFans = lights.flatMap((light) => {
      const fan = targets[light.key].fan;
      if (!fan || fan.mode === 'off' || (fan.mode === 'manual' && fan.rpm === 0)) return [];
      return [{ light, desired: fan.mode, rpm: fan.rpm }];
    });
    if (nonStoppedFans.length) {
      await this.applyFansBatch(nonStoppedFans, initialFans, signal);
    }
    const steps = Math.ceil(duration / 500),
      start = Date.now();
    try {
      const finalPrepared: Prepared[] = lights.map((light) => {
        const to = targets[light.key];
        const body = this.steadyBody(light, to);
        return this.preparePacket(light, to.mode, to.sleep ? { ...body, brightness: 0 } : body, starts[light.key]);
      });
      for (let step = 1; step <= steps; step++) {
        await this.wait(Math.max(0, start + (duration * step) / steps - Date.now()), signal);
        for (let i = 0; i < lights.length; i++) {
          signal?.throwIfAborted();
          const light = lights[i];
          let payload: Buffer;
          if (step === steps) {
            payload = finalPrepared[i].payload;
          } else {
            const frame = interpolateState(starts[light.key], targets[light.key], step / steps);
            payload = this.preparePacket(light, frame.mode, this.steadyBody(light, frame), starts[light.key]).payload;
          }
          await this.link.send(light.address, payload);
        }
      }
      // Direct verify tail: final step already sent the target steady frame, so wait once and verify directly.
      await this.wait(200, signal);
      const fastVerify = await mapBounded(
        finalPrepared,
        MESH_PIPELINE_WIDTH,
        async (item) => {
          if (!this.link.ready) return { ok: false as const };
          try {
            const observed = await this.link.readState(item.light.address);
            if (this.matches(observed, item.expected)) {
              this.heard(item.light.address);
              return { ok: true as const, state: observed };
            }
            return { ok: false as const };
          } catch (error) {
            if (signal?.aborted) throw error;
            return { ok: false as const };
          }
        },
        signal
      );
      const result: Record<string, FixtureState> = {};
      for (let i = 0; i < finalPrepared.length; i++) {
        const item = finalPrepared[i];
        const verified = fastVerify[i];
        result[item.light.key] = verified.ok ? verified.state : await this.apply(item, signal);
      }

      const powerItems: Prepared[] = [];
      for (const light of lights) {
        const to = targets[light.key];
        if (result[light.key].sleep !== to.sleep) {
          powerItems.push({
            light,
            payload: powerPacket(!to.sleep),
            expected: { sleep: to.sleep },
          });
        }
      }
      if (powerItems.length) Object.assign(result, await this.applyBatch(powerItems, signal));

      const sleepBrightnessItems: Prepared[] = [];
      for (const light of lights) {
        const to = targets[light.key];
        if (to.sleep && to.intensity !== 0) {
          sleepBrightnessItems.push({
            light,
            payload: brightnessPacket(to.intensity),
            expected: { sleep: true, intensity: to.intensity },
          });
        }
      }
      if (sleepBrightnessItems.length) Object.assign(result, await this.applyBatch(sleepBrightnessItems, signal));

      const stoppedFans = lights.flatMap((light) => {
        const fan = targets[light.key].fan;
        if (!fan || (fan.mode !== 'off' && !(fan.mode === 'manual' && fan.rpm === 0))) return [];
        return [{ light, desired: fan.mode, rpm: fan.rpm }];
      });
      if (stoppedFans.length) {
        for (const { light } of stoppedFans) {
          const observed = result[light.key];
          if (!observed || (!observed.sleep && observed.intensity > 0)) {
            throw new Error(
              `${light.name}: switch the LEDs off or set brightness to zero before requesting stopped cooling`
            );
          }
        }
        // Re-read fan telemetry after the transition fade (up to 20s) so thermal
        // protection activated mid-fade blocks stopped cooling before any fan write.
        const freshObserved = await mapBounded(
          stoppedFans,
          MESH_PIPELINE_WIDTH,
          ({ light }) => this.readFanWithReconnect(light.address, signal),
          signal
        );
        const freshFans = new Map<string, FanState>();
        for (let i = 0; i < stoppedFans.length; i++) {
          freshFans.set(stoppedFans[i].light.key, freshObserved[i]);
        }
        await this.applyFansBatch(stoppedFans, freshFans, signal, result);
      }
      for (const light of lights) {
        const fan = targets[light.key].fan;
        if (fan) result[light.key].fan = fan;
      }
      return { delivery: 'batched-unicast', states: inOrder(lights, result) };
    } catch (error) {
      throw new Error(`Transition interrupted; fixtures may be at intermediate settings: ${(error as Error).message}`, {
        cause: error,
      });
    }
  }

  async fan(key: string, mode?: unknown, signal?: AbortSignal, rpm?: unknown): Promise<FanState> {
    const states = await this.fans([key], mode, signal, rpm);
    return states[key];
  }

  async fans(keys: string[], mode?: unknown, signal?: AbortSignal, rpm?: unknown): Promise<Record<string, FanState>> {
    if (!keys.length || new Set(keys).size !== keys.length)
      throw new Error('Fan control requires unique, nonempty targets');
    const lights = this.connectedLights(keys);
    const desired = mode === undefined ? undefined : parseFanMode(mode);
    if (desired === undefined && rpm !== undefined) throw new Error('RPM requires manual fan mode');
    const speed = desired === undefined ? undefined : validateFanRpm(desired, rpm);
    return this.serialize(
      async () => {
        await this.ensureLinkReady();
        const ordered = desired === undefined ? this.byReach(lights) : lights;
        const needsStopCheck = desired === 'off' || (desired === 'manual' && speed === 0);
        const preReads = await mapBounded(
          ordered,
          MESH_PIPELINE_WIDTH,
          async (light) => {
            const [fan, lighting] = needsStopCheck
              ? await Promise.all([
                  this.readFanWithReconnect(light.address, signal),
                  this.readWithReconnect(light.address, signal),
                ])
              : [await this.readFanWithReconnect(light.address, signal), undefined];
            return { light, fan, lighting };
          },
          signal
        );

        const states: Record<string, FanState> = {};
        for (const { light, fan, lighting } of preReads) {
          states[light.key] = fan;
          if (desired !== undefined) {
            if (fan.highTemperature) throw new FanThermalError(light);
            if (!fan.supported[desired]) throw new Error(`${light.name} does not advertise ${desired} fan mode`);
            if (needsStopCheck && lighting && !lighting.sleep && lighting.intensity > 0) {
              throw new Error(
                `${light.name}: switch the LEDs off or set brightness to zero before requesting stopped cooling`
              );
            }
          }
        }
        if (desired === undefined) return inOrder(lights, states);

        const toChange = lights.filter(
          (light) => desired === 'manual' || !this.fanMatches(states[light.key], desired, speed)
        );
        if (!toChange.length) return inOrder(lights, states);

        const packetBytes = fanPacket(desired, speed);
        const verified = new Set<string>(lights.filter((l) => !toChange.includes(l)).map((l) => l.key));
        const wrapFanError = (light: MeshLight, error: unknown): never => {
          if (lights.length === 1) throw error;
          const done = lights.filter((l) => verified.has(l.key)).map((l) => l.key);
          throw new Error(
            `Fan batch stopped at ${light.key}; verified targets: ${done.join(', ') || 'none'}. Some profiles may have changed. ${(error as Error).message}`,
            { cause: error }
          );
        };

        const sent: MeshLight[] = [];
        let sendFailure: { light: MeshLight; error: unknown; aborted: boolean } | undefined;
        for (const light of toChange) {
          if (signal?.aborted) {
            const reason: unknown = signal.reason;
            sendFailure = {
              light: sent[sent.length - 1] ?? light,
              error: reason instanceof Error ? reason : new Error(String(reason ?? 'Aborted')),
              aborted: true,
            };
            break;
          }
          try {
            await this.link.send(light.address, packetBytes);
            sent.push(light);
          } catch (error) {
            sendFailure = { light, error, aborted: Boolean(signal?.aborted) };
            break;
          }
        }

        if (sendFailure?.aborted) {
          // Recover every in-flight light that already received a fan write, without touching unsent targets.
          let firstRecoveredErr: { light: MeshLight; error: unknown } | undefined;
          for (const light of sent) {
            try {
              states[light.key] = await this.recoverFanAfterFailure(light, desired, speed, sendFailure.error, signal);
              verified.add(light.key);
            } catch (recoveredError) {
              if (recoveredError instanceof FanThermalError) wrapFanError(light, recoveredError);
              firstRecoveredErr ??= { light, error: recoveredError };
            }
          }
          if (firstRecoveredErr) wrapFanError(firstRecoveredErr.light, firstRecoveredErr.error);
          wrapFanError(sendFailure.light, sendFailure.error);
        }

        const sentCount = sent.length;
        let pending = [...sent];
        let firstFailure: { light: MeshLight; error: unknown } | undefined;
        for (let attempt = 0; attempt < 5 && pending.length > 0; attempt++) {
          try {
            await this.wait(300, signal);
          } catch (error) {
            firstFailure = { light: pending[0], error };
            break;
          }
          const readbacks = await mapBounded(
            pending,
            MESH_PIPELINE_WIDTH,
            async (light) => {
              try {
                const observed = await this.readFanWithReconnect(light.address, signal);
                return { ok: true as const, light, observed };
              } catch (error) {
                return { ok: false as const, light, error };
              }
            },
            signal
          );
          const nextPending: MeshLight[] = [];
          for (const item of readbacks) {
            if (!item.ok) {
              firstFailure ??= { light: item.light, error: item.error };
              nextPending.push(item.light);
              continue;
            }
            if (item.observed.highTemperature) {
              wrapFanError(item.light, new FanThermalError(item.light));
            }
            if (this.fanMatches(item.observed, desired, speed)) {
              states[item.light.key] = item.observed;
              verified.add(item.light.key);
            } else {
              nextPending.push(item.light);
            }
          }
          pending = nextPending;
          if (firstFailure) break;
        }

        if (sendFailure) {
          let firstPendingErr: { light: MeshLight; error: unknown } | undefined;
          for (const light of pending) {
            const err =
              firstFailure?.light === light
                ? firstFailure.error
                : new Error(`${light.name} fan ${desired === 'manual' ? 'mode/RPM' : 'mode'} did not verify`);
            try {
              states[light.key] = await this.recoverFanAfterFailure(light, desired, speed, err, signal);
              verified.add(light.key);
            } catch (recoveredError) {
              if (recoveredError instanceof FanThermalError) wrapFanError(light, recoveredError);
              firstPendingErr ??= { light, error: recoveredError };
            }
          }
          pending = [];
          try {
            states[sendFailure.light.key] = await this.recoverFanAfterFailure(
              sendFailure.light,
              desired,
              speed,
              sendFailure.error,
              signal
            );
            verified.add(sendFailure.light.key);
          } catch (recoveredError) {
            wrapFanError(sendFailure.light, recoveredError);
          }
          if (firstPendingErr) {
            wrapFanError(firstPendingErr.light, firstPendingErr.error);
          }
          const unsentKeys = toChange.slice(sentCount + 1).map((l) => l.key);
          if (unsentKeys.length > 0) {
            wrapFanError(
              sendFailure.light,
              new Error(
                `${(sendFailure.error as Error).message}; remaining targets were not updated: ${unsentKeys.join(', ')}`,
                { cause: sendFailure.error }
              )
            );
          }
        }

        if (pending.length > 0) {
          const target = firstFailure?.light ?? pending[0];
          const cause =
            firstFailure?.error ??
            new Error(`${target.name} fan ${desired === 'manual' ? 'mode/RPM' : 'mode'} did not verify`);
          let targetErr: { error: unknown } | undefined;
          let firstOtherErr: { light: MeshLight; error: unknown } | undefined;
          for (const light of pending) {
            const err =
              light === target
                ? cause
                : new Error(`${light.name} fan ${desired === 'manual' ? 'mode/RPM' : 'mode'} did not verify`);
            try {
              states[light.key] = await this.recoverFanAfterFailure(light, desired, speed, err, signal);
              verified.add(light.key);
            } catch (recoveredError) {
              if (recoveredError instanceof FanThermalError) wrapFanError(light, recoveredError);
              if (light === target) targetErr = { error: recoveredError };
              else firstOtherErr ??= { light, error: recoveredError };
            }
          }
          if (targetErr) wrapFanError(target, targetErr.error);
          if (firstOtherErr) wrapFanError(firstOtherErr.light, firstOtherErr.error);
          const unverified = pending.find((light) => !verified.has(light.key));
          if (unverified) {
            wrapFanError(
              unverified,
              unverified === target
                ? cause
                : new Error(`${unverified.name} fan ${desired === 'manual' ? 'mode/RPM' : 'mode'} did not verify`)
            );
          }
        }
        return inOrder(lights, states);
      },
      signal,
      true
    );
  }

  private async recoverFanAfterFailure(
    light: MeshLight,
    desired: FanMode,
    rpm: number | undefined,
    error: unknown,
    signal?: AbortSignal
  ): Promise<FanState> {
    if (error instanceof FanThermalError) throw error;
    let recovery: FanState;
    try {
      recovery = await this.readFanWithReconnect(light.address);
      if (recovery.highTemperature) throw new FanThermalError(light);
      if (this.fanMatches(recovery, desired, rpm) && !signal?.aborted) return recovery;
      if (!recovery.supported.smart) throw new Error('Smart recovery is not advertised');
      if (recovery.mode !== FAN_MODES.smart) {
        await this.link.send(light.address, fanPacket('smart'));
        await this.wait(300);
        recovery = await this.readFanWithReconnect(light.address);
        if (recovery.highTemperature) throw new FanThermalError(light);
        if (recovery.mode !== FAN_MODES.smart) throw new Error('Smart cooling readback mismatch');
      }
    } catch (failure) {
      if (failure instanceof FanThermalError) throw failure;
      throw new AggregateError(
        [error, failure],
        `${light.name}: fan change and recovery could not be verified; inspect the fixture`
      );
    }
    throw new Error(`${(error as Error).message}; Smart automatic cooling is confirmed`, { cause: error });
  }

  private async validateFan(
    light: MeshLight,
    desired: FanMode,
    state: FanState,
    rpm?: number,
    signal?: AbortSignal
  ): Promise<void> {
    if (state.highTemperature) throw new FanThermalError(light);
    if (!state.supported[desired]) throw new Error(`${light.name} does not advertise ${desired} fan mode`);
    if (desired === 'off' || (desired === 'manual' && rpm === 0)) {
      const lighting = await this.readWithReconnect(light.address, signal);
      if (!lighting.sleep && lighting.intensity > 0)
        throw new Error(
          `${light.name}: switch the LEDs off or set brightness to zero before requesting stopped cooling`
        );
    }
  }

  private fanMatches(state: FanState, desired: FanMode, rpm?: number): boolean {
    return state.mode === FAN_MODES[desired] && (desired !== 'manual' || state.speed === rpm);
  }

  private async recoverFanToSmart(
    light: MeshLight,
    desired: FanMode,
    rpm: number | undefined,
    error: unknown,
    signal?: AbortSignal
  ): Promise<FanState> {
    if (error instanceof FanThermalError) throw error;
    let recovery: FanState;
    try {
      recovery = await this.readFanWithReconnect(light.address);
      if (recovery.highTemperature) throw new FanThermalError(light);
      if (this.fanMatches(recovery, desired, rpm) && !signal?.aborted) return recovery;
      if (!recovery.supported.smart) throw new Error('Smart recovery is not advertised');
      if (recovery.mode !== FAN_MODES.smart) {
        await this.link.send(light.address, fanPacket('smart'));
        await this.wait(300);
        recovery = await this.readFanWithReconnect(light.address);
        if (recovery.highTemperature) throw new FanThermalError(light);
        if (recovery.mode !== FAN_MODES.smart) throw new Error('Smart cooling readback mismatch');
      }
    } catch (failure) {
      if (failure instanceof FanThermalError) throw failure;
      throw new AggregateError(
        [error, failure],
        `${light.name}: fan change and recovery could not be verified; inspect the fixture`
      );
    }
    throw new Error(`${(error as Error).message}; Smart automatic cooling is confirmed`, { cause: error });
  }

  private async applyFansBatch(
    items: Array<{ light: MeshLight; desired: FanMode; rpm?: number }>,
    initialFans: Map<string, FanState>,
    signal?: AbortSignal,
    verifiedLighting?: Record<string, FixtureState>
  ): Promise<Record<string, FanState>> {
    if (!items.length) return {};
    const verified: Record<string, FanState> = {};
    const changing: Array<{ light: MeshLight; desired: FanMode; rpm?: number }> = [];
    for (const item of items) {
      const initial = initialFans.get(item.light.key) ?? (await this.readFanWithReconnect(item.light.address, signal));
      if (initial.highTemperature) throw new FanThermalError(item.light);
      if (!initial.supported[item.desired])
        throw new Error(`${item.light.name} does not advertise ${item.desired} fan mode`);
      if (item.desired === 'off' || (item.desired === 'manual' && item.rpm === 0)) {
        const observed = verifiedLighting?.[item.light.key];
        if (observed) {
          if (!observed.sleep && observed.intensity > 0) {
            throw new Error(
              `${item.light.name}: switch the LEDs off or set brightness to zero before requesting stopped cooling`
            );
          }
        } else {
          await this.validateFan(item.light, item.desired, initial, item.rpm, signal);
        }
      }
      if (item.desired !== 'manual' && this.fanMatches(initial, item.desired)) {
        verified[item.light.key] = initial;
      } else {
        changing.push(item);
      }
    }
    if (!changing.length) return verified;

    const prepared = changing.map((item) => ({
      ...item,
      packet: fanPacket(item.desired, item.rpm),
    }));
    signal?.throwIfAborted();
    if (!this.link.ready) {
      await this.link.connect();
      this.connected();
    }
    const sentKeys = new Set<string>();
    const sendErrors = new Map<string, unknown>();
    const readErrors = new Map<string, unknown>();
    const retryErrors = new Map<string, unknown>();
    const thermalKeys = new Set<string>();
    let thermalError: FanThermalError | undefined;
    let abortedError: unknown;
    let hasAbortedError = false;
    let firstError: unknown;
    let hasFirstError = false;

    for (const item of prepared) {
      try {
        signal?.throwIfAborted();
      } catch (error) {
        abortedError = error;
        hasAbortedError = true;
        break;
      }
      try {
        await this.link.send(item.light.address, item.packet);
        sentKeys.add(item.light.key);
      } catch (error) {
        sendErrors.set(item.light.key, error);
        if (signal?.aborted) {
          if (!hasAbortedError) {
            abortedError = error;
            hasAbortedError = true;
          }
          break;
        }
      }
    }
    if (!hasAbortedError && sentKeys.size > 0) {
      try {
        await this.wait(300, signal);
      } catch (error) {
        abortedError = error;
        hasAbortedError = true;
      }
    }

    if (!hasAbortedError && sentKeys.size > 0) {
      const sentItems = prepared.filter((item) => sentKeys.has(item.light.key));
      try {
        await mapBounded(sentItems, MESH_PIPELINE_WIDTH, async (item) => {
          if (signal?.aborted) {
            if (!hasAbortedError) {
              abortedError = signal.reason ?? new Error('The operation was aborted');
              hasAbortedError = true;
            }
            return;
          }
          try {
            const state = await this.readFanWithReconnect(item.light.address, signal);
            if (state.highTemperature) {
              thermalKeys.add(item.light.key);
              thermalError ??= new FanThermalError(item.light);
              return;
            }
            if (this.fanMatches(state, item.desired, item.rpm)) {
              verified[item.light.key] = state;
            }
          } catch (error) {
            if (signal?.aborted) {
              if (!hasAbortedError) {
                abortedError = error;
                hasAbortedError = true;
              }
              return;
            }
            readErrors.set(item.light.key, error);
          }
        });
      } catch (error) {
        if (!hasAbortedError) {
          abortedError = error;
          hasAbortedError = true;
        }
      }
    }

    if (!hasAbortedError && !thermalError) {
      for (const item of prepared) {
        if (
          verified[item.light.key] ||
          thermalKeys.has(item.light.key) ||
          !sentKeys.has(item.light.key) ||
          sendErrors.has(item.light.key) ||
          readErrors.has(item.light.key)
        ) {
          continue;
        }
        try {
          let matched: FanState | undefined;
          for (let attempt = 1; attempt < 5; attempt++) {
            await this.wait(300, signal);
            const state = await this.readFanWithReconnect(item.light.address, signal);
            if (state.highTemperature) throw new FanThermalError(item.light);
            if (this.fanMatches(state, item.desired, item.rpm)) {
              matched = state;
              break;
            }
          }
          if (!matched) {
            throw new Error(`${item.light.name} fan ${item.desired === 'manual' ? 'mode/RPM' : 'mode'} did not verify`);
          }
          verified[item.light.key] = matched;
        } catch (error) {
          if (error instanceof FanThermalError) {
            thermalKeys.add(item.light.key);
            thermalError ??= error;
            break;
          }
          if (signal?.aborted) {
            if (!hasAbortedError) {
              abortedError = error;
              hasAbortedError = true;
            }
            break;
          }
          retryErrors.set(item.light.key, error);
        }
      }
    }

    for (const item of prepared) {
      if (verified[item.light.key] || thermalKeys.has(item.light.key)) continue;
      if (!sentKeys.has(item.light.key) && !sendErrors.has(item.light.key)) continue;
      const rawCause = sendErrors.has(item.light.key)
        ? sendErrors.get(item.light.key)
        : readErrors.has(item.light.key)
          ? readErrors.get(item.light.key)
          : retryErrors.has(item.light.key)
            ? retryErrors.get(item.light.key)
            : hasAbortedError
              ? abortedError
              : new Error(`${item.light.name} fan ${item.desired === 'manual' ? 'mode/RPM' : 'mode'} did not verify`);
      const cause = rawCause instanceof Error ? rawCause : new Error(String(rawCause));
      try {
        verified[item.light.key] = await this.recoverFanToSmart(item.light, item.desired, item.rpm, cause, signal);
      } catch (error) {
        if (error instanceof FanThermalError) {
          thermalError ??= error;
        } else if (!hasFirstError) {
          firstError = error;
          hasFirstError = true;
        }
      }
    }

    if (thermalError) throw thermalError;
    if (hasFirstError) throw firstError;
    if (hasAbortedError) throw abortedError;
    return verified;
  }

  private prepare(light: MeshLight, action: string, body: Record<string, unknown>, previous: FixtureState): Prepared {
    this.rememberSteady(light, previous);
    return this.preparePacket(light, action, body, previous);
  }

  private preparePacket(
    light: MeshLight,
    action: string,
    body: Record<string, unknown>,
    previous: FixtureState
  ): Prepared {
    const caps = capabilities(light);
    if (action === 'effect-stop') {
      const steady = this.steadyStates.get(light.key) ?? this.history?.getSteady(light.key);
      if (!steady)
        throw new Error('Previous steady state is unavailable; explicitly select CCT or HSI to stop the effect');
      return this.preparePacket(
        light,
        steady.mode,
        steady.mode === 'hsi'
          ? { hue: steady.hue, saturation: steady.sat, brightness: steady.intensity / 10 }
          : {
              kelvin: steady.cct,
              brightness: steady.intensity / 10,
              ...(caps.gm_support ? { gm: steady.gm ?? 0 } : {}),
            },
        previous
      );
    }
    if (action === 'increment-brightness')
      return this.preparePacket(
        light,
        'brightness',
        {
          value: Math.max(0, Math.min(100, previous.intensity / 10 + numberInRange(body.delta, 'delta', -100, 100))),
        },
        previous
      );
    if (action === 'increment-cct') {
      if (previous.mode !== 'cct' || previous.cct === undefined)
        throw new Error('Relative CCT requires an active CCT setting');
      return this.preparePacket(
        light,
        'cct',
        {
          kelvin: Math.max(
            caps.cct_min,
            Math.min(caps.cct_max, previous.cct + numberInRange(body.delta, 'delta', -7500, 7500))
          ),
          ...(body.brightness === undefined ? {} : { brightness: body.brightness }),
        },
        previous
      );
    }
    if (action === 'gm') {
      if (previous.mode !== 'cct')
        throw new Error('G/M adjustment is supported in CCT mode; advanced HSI tint is not supported by the 150c');
      return this.preparePacket(light, 'cct', { kelvin: previous.cct, gm: body.value }, previous);
    }
    if (action === 'simulated-cct') {
      const kelvin = numberInRange(body.kelvin, 'simulated CCT', SIMULATED_CCT_MIN, SIMULATED_CCT_MAX);
      if (kelvin >= caps.cct_min && kelvin <= caps.cct_max) return this.preparePacket(light, 'cct', body, previous);
      return this.preparePacket(
        light,
        'hsi',
        { ...kelvinToHSI(kelvin, light.model), brightness: body.brightness },
        previous
      );
    }
    if (action === 'color')
      return this.preparePacket(
        light,
        'hsi',
        { ...colorToHSI(body.color), ...(body.brightness === undefined ? {} : { brightness: body.brightness }) },
        previous
      );
    if (['effect-speed', 'effect-animation-speed', 'effect-intensity', 'effect-trigger'].includes(action)) {
      if (previous.mode !== 'effect' || !previous.effect) throw new Error('No native effect is active');
      if (action === 'effect-trigger' && (previous.sleep || !TRIGGER_EFFECTS.includes(previous.effect)))
        throw new Error('Trigger requires an awake lightning, faulty-bulb, pulsing, strobe or explosion effect');
      if (action === 'effect-animation-speed' && !['lightning', 'faulty-bulb', 'pulsing'].includes(previous.effect))
        throw new Error(`${previous.effect} has no animation speed parameter`);
      return this.preparePacket(
        light,
        'effect',
        {
          name: previous.effect,
          frequency: action === 'effect-speed' ? body.value : previous.frequency,
          speed: action === 'effect-animation-speed' ? body.value : previous.speed,
          brightness: action === 'effect-intensity' ? body.value : previous.intensity / 10,
          ...(previous.cct === undefined ? {} : { kelvin: previous.cct }),
          ...(previous.palette === undefined ? {} : { palette: previous.palette }),
          ...(previous.hue === undefined ? {} : { hue: previous.hue }),
          ...(previous.sat === undefined ? {} : { saturation: previous.sat }),
          ...(action === 'effect-trigger' ? { _trigger: true } : {}),
        },
        previous
      );
    }
    const expected: Partial<FixtureState> = {};
    let payload: Buffer;
    if (action === 'on' || action === 'off' || action === 'toggle') {
      expected.sleep = action === 'toggle' ? !previous.sleep : action === 'off';
      payload = powerPacket(!expected.sleep);
    } else if (action === 'brightness') {
      expected.intensity = Math.round(numberInRange(body.value, 'brightness', 0, 100)) * 10;
      payload = brightnessPacket(expected.intensity);
    } else {
      expected.sleep = false;
      expected.intensity =
        body.brightness === undefined
          ? previous.intensity
          : Math.round(numberInRange(body.brightness, 'brightness', 0, 100)) * 10;
      if (action === 'cct') {
        expected.mode = 'cct';
        expected.cct = Math.round(numberInRange(body.kelvin, 'CCT', caps.cct_min, caps.cct_max) / 100) * 100;
        const gm = caps.gm_support
          ? Math.round(numberInRange(body.gm ?? previous.gm ?? 0, 'G/M', -100, 100) / 10) * 10
          : 0;
        if (caps.gm_support) expected.gm = gm;
        payload = cctPacket(expected.cct, expected.intensity, gm);
      } else if (action === 'hsi') {
        expected.mode = 'hsi';
        expected.hue = Math.round(numberInRange(body.hue, 'hue', 0, 360)) % 360;
        expected.sat = Math.round(numberInRange(body.saturation, 'saturation', 0, 100));
        payload = hsiPacket(expected.hue, expected.sat, expected.intensity);
      } else if (action === 'effect') {
        const effect = effectName(body.name);
        const options: EffectOptions = {
          effect,
          intensity: expected.intensity,
          frequency: Math.round(numberInRange(body.frequency ?? previous.frequency ?? 1, 'frequency', 1, 10)),
          speed: Math.round(numberInRange(body.speed ?? previous.speed ?? 0, 'animation speed', 0, 10)),
          ...(body._trigger === true
            ? { trigger: 1 as const }
            : body.trigger === undefined
              ? {}
              : { trigger: Math.round(numberInRange(body.trigger, 'trigger mode', 0, 2)) as 0 | 1 | 2 }),
          cct:
            Math.round(numberInRange(body.kelvin ?? previous.cct ?? 3200, 'CCT', caps.cct_min, caps.cct_max) / 100) *
            100,
          gm: caps.gm_support ? Math.round(numberInRange(body.gm ?? previous.gm ?? 0, 'G/M', -100, 100) / 10) * 10 : 0,
          palette: Math.round(numberInRange(body.palette ?? previous.palette ?? 0, 'palette', 0, 2)),
          ...(body.hue === undefined ? {} : { hue: Math.round(numberInRange(body.hue, 'hue', 0, 360)) % 360 }),
          ...(body.saturation === undefined
            ? {}
            : { saturation: Math.round(numberInRange(body.saturation, 'saturation', 0, 100)) }),
        };
        payload = effectPacket(options);
        Object.assign(expected, { mode: 'effect', effect, frequency: options.frequency });
        if (options.hue !== undefined) {
          expected.hue = options.hue;
          expected.sat = options.saturation;
        } else if (['paparazzi', 'lightning', 'faulty-bulb', 'pulsing', 'strobe', 'explosion'].includes(effect)) {
          expected.cct = options.cct;
          if (caps.gm_support) expected.gm = options.gm;
        }
        if (['lightning', 'faulty-bulb', 'pulsing'].includes(effect)) expected.speed = options.speed;
        if (options.trigger !== undefined) expected.trigger = options.trigger;
        if (['tv', 'fire', 'fireworks', 'cop-car'].includes(effect)) expected.palette = options.palette;
        if (effect === 'party-lights') expected.sat = options.saturation ?? 100;
      } else throw new Error(`Unsupported action: ${action}`);
    }
    return { light, payload, expected };
  }

  private matches(state: FixtureState, expected: Partial<FixtureState>): boolean {
    return Object.entries(expected).every(([field, value]) => state[field as keyof FixtureState] === value);
  }

  /** When each fixture last answered (monotonic ms). */
  private readonly heardAt = new Map<number, number>();
  /** Fixtures that stopped answering: cooldown end and consecutive misses. */
  private readonly silent = new Map<number, { until: number; misses: number }>();
  /** When a fixture's silence last replaced the proxy connection. */
  private forcedAt?: number;

  /**
   * `lights` in the order to read them: those that answered most recently first, never-silent before
   * previously-silent, and those cooling down after a miss last. Reading a fixture that answers first
   * proves the proxy before a silent one can time out.
   */
  private byReach<T extends { address: number }>(lights: T[]): T[] {
    const now = performance.now();
    const rank = (light: T) => ({
      cooling: (this.silent.get(light.address)?.until ?? 0) > now ? 1 : 0,
      wasSilent: this.silent.has(light.address) ? 1 : 0,
      heard: this.heardAt.get(light.address) ?? Number.NEGATIVE_INFINITY,
    });
    return [...lights].sort((a, b) => {
      const x = rank(a);
      const y = rank(b);
      return (
        x.cooling - y.cooling || x.wasSilent - y.wasSilent || (y.heard === x.heard ? 0 : y.heard > x.heard ? 1 : -1)
      );
    });
  }

  private isCoolingAddress(address: number): boolean {
    return (this.silent.get(address)?.until ?? 0) > performance.now();
  }

  /** Orders fixture keys by reachability: reachable first, cooling-down silent fixtures last. */
  orderKeys(keys: string[]): string[] {
    const byKey = this.lightMap();
    const known: MeshLight[] = [];
    const unknown: string[] = [];
    for (const key of keys) {
      const light = byKey.get(key);
      if (light) known.push(light);
      else unknown.push(key);
    }
    return [...this.byReach(known).map((light) => light.key), ...unknown];
  }

  /** Whether a fixture is currently in silent-fixture cooldown after earlier misses. */
  isCooling(key: string): boolean {
    const light = this.lightMap().get(key);
    return light ? this.isCoolingAddress(light.address) : false;
  }

  /** Whether a fixture previously went silent and has not answered since. */
  wasSilent(key: string): boolean {
    const light = this.lightMap().get(key);
    return light ? this.silent.has(light.address) : false;
  }

  private async probeOnce<T>(
    address: number,
    timeoutMs: number,
    signal: AbortSignal | undefined,
    read: () => Promise<T>,
    recordReach = true
  ): Promise<T> {
    signal?.throwIfAborted();
    if (!this.link.ready) {
      await this.ensureLinkReady();
    }
    signal?.throwIfAborted();
    try {
      const value = await deadline(read(), timeoutMs, 'Fixture readback');
      if (recordReach) this.heard(address);
      return value;
    } catch (error) {
      if (recordReach && !signal?.aborted && !(error instanceof BleUnavailableError) && !isProxyWriteTimeout(error)) {
        this.missed(address);
      }
      throw error;
    }
  }

  /**
   * Best-effort readback for the live dashboard: reads reachable fixtures first in bounded
   * pipelined chunks (yielding the BLE queue between chunks so user commands preempt promptly),
   * skips silent fixtures that are cooling down once at least one fixture answered, and succeeds
   * as long as at least one fixture responds.
   */
  async dashboardSnapshot(
    keys = this.connectedLightKeys(),
    signal?: AbortSignal,
    options?: { background?: boolean }
  ): Promise<{ lighting: Record<string, FixtureState>; fans: Record<string, FanState> }> {
    if (!keys.length || new Set(keys).size !== keys.length)
      throw new Error('Snapshot requires unique, nonempty targets');
    const lights = this.connectedLights(keys);
    if (!options?.background && !this.stopping) this.link.wake?.();
    const lighting: Record<string, FixtureState> = {};
    const fans: Record<string, FanState> = {};
    let lastError: unknown;
    const ordered = this.byReach(lights);
    const canReconnectBefore = ordered.some((light) => this.mayReconnectFor(light.address));

    const nonSilent: MeshLight[] = [];
    const expiredSilent: MeshLight[] = [];
    const coolingSilent: MeshLight[] = [];
    for (const light of ordered) {
      if (!this.silent.has(light.address)) nonSilent.push(light);
      else if (this.isCoolingAddress(light.address)) coolingSilent.push(light);
      else expiredSilent.push(light);
    }

    const runChunk = async (chunk: MeshLight[], timeoutMs: number, parallelFan: boolean): Promise<boolean> => {
      if (!chunk.length) return true;
      signal?.throwIfAborted();
      try {
        const outcomes = await this.serialize(async () => {
          await this.ensureLinkReady();
          const readFan = this.link.readFan?.bind(this.link);
          const results = await Promise.all(
            chunk.map(async (light) => {
              const fanPromise =
                parallelFan && readFan
                  ? this.probeOnce(
                      light.address,
                      timeoutMs,
                      signal,
                      async () => describeFan(FanStateSchema.parse(await readFan(light.address))),
                      false
                    ).catch(() => undefined)
                  : undefined;
              try {
                const state = await this.probeOnce(
                  light.address,
                  timeoutMs,
                  signal,
                  () => this.link.readState(light.address),
                  true
                );
                if (!capabilities(light).gm_support) state.gm = undefined;
                let fan: FanState | undefined;
                if (fanPromise) {
                  fan = await fanPromise;
                } else if (readFan) {
                  fan = await this.probeOnce(
                    light.address,
                    2500,
                    signal,
                    async () => describeFan(FanStateSchema.parse(await readFan(light.address))),
                    false
                  ).catch(() => undefined);
                }
                return { kind: 'ok' as const, light, state, fan };
              } catch (error) {
                if (isProxyWriteTimeout(error)) {
                  return { kind: 'write-timeout' as const, light, error };
                }
                if (signal?.aborted || error instanceof BleUnavailableError || !this.link.ready) {
                  return { kind: 'fatal' as const, light, error };
                }
                return { kind: 'miss' as const, light, error };
              }
            })
          );
          const writeTimeout = results.find((r) => r.kind === 'write-timeout');
          if (writeTimeout) {
            await this.link.disconnect();
            throw writeTimeout.error;
          }
          const okCount = results.filter((r) => r.kind === 'ok').length;
          const fatal = results.find((r) => r.kind === 'fatal');
          if (fatal && okCount === 0) throw fatal.error;
          return results;
        }, signal);
        let sawFatal = false;
        for (const outcome of outcomes) {
          if (outcome.kind === 'ok') {
            lighting[outcome.light.key] = outcome.state;
            if (outcome.fan) fans[outcome.light.key] = outcome.fan;
          } else {
            lastError = outcome.error;
            if (outcome.kind === 'fatal') sawFatal = true;
          }
        }
        return !sawFatal;
      } catch (error) {
        lastError = error;
        if (Object.keys(lighting).length > 0) return false;
        throw error;
      }
    };

    let keepGoing = true;
    for (let i = 0; i < nonSilent.length && keepGoing; i += MESH_PIPELINE_WIDTH) {
      keepGoing = await runChunk(nonSilent.slice(i, i + MESH_PIPELINE_WIDTH), 2500, true);
    }

    if (keepGoing && expiredSilent.length) {
      if (Object.keys(lighting).length > 0) {
        // Re-probe at most one expired-silent fixture once reachable fixtures answered.
        await runChunk([expiredSilent[0]], 1200, false);
      } else {
        for (let i = 0; i < expiredSilent.length && keepGoing; i += MESH_PIPELINE_WIDTH) {
          keepGoing = await runChunk(expiredSilent.slice(i, i + MESH_PIPELINE_WIDTH), 2500, false);
          if (Object.keys(lighting).length > 0) break;
        }
      }
    }

    if (keepGoing && Object.keys(lighting).length === 0 && coolingSilent.length) {
      for (let i = 0; i < coolingSilent.length && keepGoing; i += MESH_PIPELINE_WIDTH) {
        keepGoing = await runChunk(coolingSilent.slice(i, i + MESH_PIPELINE_WIDTH), 2500, false);
        if (Object.keys(lighting).length > 0) break;
      }
    }

    if (Object.keys(lighting).length === 0) {
      const canForceGap = () => this.forcedAt === undefined || performance.now() - this.forcedAt >= FORCED_GAP_MS;
      if (this.link.ready && canReconnectBefore && canForceGap()) {
        await this.serialize(async () => {
          if (this.link.ready && canReconnectBefore && canForceGap()) {
            this.forcedAt = performance.now();
            await this.link.disconnect();
          }
        }, signal).catch(() => undefined);
      }
      throw lastError ?? new Error('No fixtures responded');
    }
    return { lighting: inOrder(lights, lighting), fans: inOrder(lights, fans) };
  }

  /** A new proxy connection: replies through the previous one prove nothing about it. Cooldowns stay. */
  private connected() {
    this.heardAt.clear();
  }

  private heard(address: number) {
    this.heardAt.set(address, performance.now());
    this.silent.delete(address);
  }

  /** Records a miss. Misses during a cooldown do not extend it; a miss after it ends doubles the next one. */
  private missed(address: number) {
    const now = performance.now();
    const current = this.silent.get(address);
    if (current && now < current.until) return;
    const misses = (current?.misses ?? 0) + 1;
    const cooldown = Math.min(SILENT_MIN_MS * 2 ** Math.min(misses - 1, 4), SILENT_MAX_MS);
    this.silent.set(address, { until: now + cooldown, misses });
  }

  /**
   * Whether a failure to reach `address` justifies replacing the proxy connection: not when another fixture
   * answered recently (the proxy relays), and not while `address` is cooling down after earlier misses. A fixture
   * switched off at the wall would otherwise make the daemon reconnect in a loop.
   */
  private mayReconnectFor(address: number): boolean {
    const now = performance.now();
    // At most once a minute, so the fixtures still powered get a chance to answer on the new connection.
    if (this.forcedAt !== undefined && now - this.forcedAt < FORCED_GAP_MS) return false;
    const proven = [...this.heardAt].some(([other, at]) => other !== address && now - at < PROXY_PROVEN_MS);
    const cooling = (this.silent.get(address)?.until ?? 0) > now;
    return !proven && !cooling;
  }

  private async apply(item: Prepared, signal?: AbortSignal): Promise<FixtureState> {
    let lastError: unknown;
    for (let attempt = 0; attempt < 3; attempt++) {
      signal?.throwIfAborted();
      try {
        if (!this.link.ready) {
          await this.link.connect();
          this.connected();
        }
        signal?.throwIfAborted();
        await this.link.send(item.light.address, item.payload);
        await this.wait(200, signal);
        const state = await this.link.readState(item.light.address);
        if (this.matches(state, item.expected)) {
          this.heard(item.light.address);
          return state;
        }
        throw new Error(
          `Fixture readback mismatch: wanted ${JSON.stringify(item.expected)}, observed ${JSON.stringify(state)}`
        );
      } catch (error) {
        if (signal?.aborted || error instanceof BleUnavailableError) throw error;
        lastError = error;
        console.error(`${item.light.name} attempt ${attempt + 1}/3 failed: ${(error as Error).message}`);
        const mismatch = (error as Error).message.startsWith('Fixture readback mismatch');
        if (attempt < 2) {
          // The proxy relays for other fixtures; this one is silent.
          if (attempt > 0 && this.link.ready && !mismatch && !this.mayReconnectFor(item.light.address)) break;
          if (attempt > 0 || !this.link.ready) {
            if (this.link.ready) this.forcedAt = performance.now();
            await this.link.disconnect();
          }
          await this.wait(300, signal);
        }
      }
    }
    if (!(lastError as Error).message.startsWith('Fixture readback mismatch')) this.missed(item.light.address);
    throw new Error(`Unable to verify ${item.light.name}: ${(lastError as Error).message}`);
  }

  private async readWithReconnect(address: number, signal?: AbortSignal): Promise<FixtureState> {
    return this.telemetryWithReconnect(address, () => this.link.readState(address), signal);
  }

  private async readFanWithReconnect(address: number, signal?: AbortSignal): Promise<FanState> {
    if (!this.link.readFan) throw new Error('Fan readback is unavailable');
    const readFan = this.link.readFan.bind(this.link);
    return this.telemetryWithReconnect(
      address,
      async () => describeFan(FanStateSchema.parse(await readFan(address))),
      signal
    );
  }

  private async telemetryWithReconnect<T>(address: number, read: () => Promise<T>, signal?: AbortSignal): Promise<T> {
    // A fixture cooling down after a miss gets a single attempt, so a few fixtures without power don't hold up reads
    // of the ones that answer.
    const attempts = (this.silent.get(address)?.until ?? 0) > performance.now() ? 1 : 3;
    for (let attempt = 0; attempt < attempts; attempt++) {
      signal?.throwIfAborted();
      if (!this.link.ready) {
        try {
          await this.link.connect();
          this.connected();
        } catch (error) {
          throw error instanceof BleUnavailableError
            ? error
            : new BleUnavailableError((error as Error).message, 0, { cause: error });
        }
      }
      try {
        signal?.throwIfAborted();
        const value = await read();
        this.heard(address);
        return value;
      } catch (error) {
        if (signal?.aborted) throw error;
        if (attempt === attempts - 1) {
          this.missed(address);
          throw error;
        }
        if (attempt === 0 && this.link.ready) {
          console.error(`BLE telemetry read failed; retrying current proxy: ${(error as Error).message}`);
          await this.wait(200, signal);
        } else if (this.link.ready && !this.mayReconnectFor(address)) {
          // The proxy relays for other fixtures; this one is silent.
          this.missed(address);
          throw error;
        } else {
          console.error(`BLE telemetry retry failed; reconnecting: ${(error as Error).message}`);
          if (this.link.ready) this.forcedAt = performance.now();
          await this.link.disconnect();
        }
      }
    }
    throw new Error('BLE telemetry retries exhausted');
  }

  async stop(): Promise<void> {
    this.stopping = true;
    await this.queue;
    await this.link.disconnect();
  }
}
