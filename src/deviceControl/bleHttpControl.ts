import http from 'node:http';
import type https from 'node:https';
import { z } from 'zod';
import { FanStateSchema, FanStatesSchema } from '../ble/fan.js';
import { parseFanMode, validateFanRpm } from '../ble/telink.js';
import type {
  AutomaticCctBatchEntry,
  AutomaticCctBatchRequestItem,
  CommandArgs,
  CommandCallback,
  Device,
} from './types.js';

const DEFAULT_GLOBAL_FETCH = globalThis.fetch;

const UnknownRecordSchema = z.record(z.unknown());
const DashboardLightingResultSchema = z.object({ lighting: UnknownRecordSchema.optional() });
const AutoCctResultSchema = z.discriminatedUnion('skipped', [
  z.object({
    skipped: z.literal(true),
    reason: z.enum(['disconnected', 'manual-override', 'light-off', 'thermal-protection', 'stopped-cooling']),
  }),
  z.object({ skipped: z.literal(false), strategy: z.enum(['cct', 'hsi', 'off']), state: z.unknown() }),
]);
const BleLightsArraySchema = z.array(
  z
    .object({
      key: z.string().min(1),
      name: z.string().min(1),
      mac: z.string().optional(),
      address: z.number().optional(),
      model: z.string().optional(),
      disconnected: z.boolean().optional(),
      capabilities: UnknownRecordSchema.optional(),
    })
    .passthrough()
);
const BleFeaturesSchema = z.record(z.boolean());
const BleGroupsArraySchema = z.array(z.object({ id: z.string(), name: z.string(), members: z.array(z.string()) }));
const BleLightStateSchema = z.object({
  sleep: z.boolean(),
  intensity: z.number().min(0).max(1000),
  mode: z.enum(['cct', 'hsi', 'effect']),
  cct: z.number().optional(),
  gm: z.number().optional(),
  hue: z.number().optional(),
  sat: z.number().optional(),
  effect: z.string().optional(),
  frequency: z.number().optional(),
  speed: z.number().optional(),
  palette: z.number().optional(),
  observedAt: z.string(),
});
const COMMAND_FEATURE_MAP: Record<string, string> = {
  gm: 'gm',
  fan: 'fan',
  color: 'color',
  effect: 'effects',
  'effect-speed': 'effects',
  'effect-animation-speed': 'effects',
  'effect-intensity': 'effects',
  'effect-stop': 'effects',
  'effect-trigger': 'effectTrigger',
  'increment-cct': 'relative',
  'increment-brightness': 'relative',
};
const UNREACHABLE_ERROR_CODES = new Set([
  'ECONNREFUSED',
  'ECONNRESET',
  'ECONNABORTED',
  'EHOSTUNREACH',
  'ENETUNREACH',
  'ENOTFOUND',
  'EPIPE',
  'ETIMEDOUT',
]);

interface BleLight {
  key: string;
  name: string;
  mac?: string;
  address?: number;
  model?: string;
  disconnected?: boolean;
  capabilities?: Record<string, unknown>;
}

interface BleLightsResponse {
  ok?: boolean;
  daemon?: boolean;
  protocolVersion?: number;
  connected?: boolean;
  lights?: BleLight[];
  error?: string;
  features?: Record<string, boolean | undefined>;
  groups?: { id: string; name: string; members: string[] }[];
}

interface BleCommandResponse {
  ok?: boolean;
  verified?: boolean;
  result?: unknown;
  error?: string;
}

const DEFAULT_BLE_URL = 'http://localhost:2708';
const REQUEST_TIMEOUT_MS = 60_000;
const UNSUPPORTED_MESSAGE = 'Command is not supported by the BLE backend';

export const BLE_HTTP_CONTROLLER_BRAND = Symbol.for('amaran-light-cli.BleHttpController');

export class BleHttpStatusError extends Error {
  readonly status: number;

  constructor(message: string, status: number) {
    super(message);
    this.name = 'BleHttpStatusError';
    this.status = status;
  }
}

export default class BleHttpController {
  readonly [BLE_HTTP_CONTROLLER_BRAND] = true;
  private readonly baseUrl: string;
  private readonly apiKey?: string;
  private devices: Device[] = [];
  private features: NonNullable<BleLightsResponse['features']> = {};
  private initialHealth?: BleLightsResponse;
  private httpAgent?: http.Agent;
  private httpsAgent?: https.Agent;

  constructor(baseUrl = DEFAULT_BLE_URL, apiKey?: string) {
    this.baseUrl = trimTrailingSlashes(baseUrl);
    this.apiKey = apiKey;
  }

  static async connect(baseUrl?: string, apiKey?: string): Promise<BleHttpController> {
    const controller = new BleHttpController(baseUrl, apiKey);
    try {
      await controller.refreshDevices();
    } catch (error) {
      await controller.disconnect();
      throw error;
    }
    return controller;
  }

  public async disconnect(): Promise<void> {
    this.httpAgent?.destroy();
    this.httpAgent = undefined;
    this.httpsAgent?.destroy();
    this.httpsAgent = undefined;
  }

  public getDevices(): Device[] {
    return this.devices;
  }

  public getInitialHealth(): BleLightsResponse | undefined {
    return this.initialHealth;
  }

  public getDeviceCapabilities(nodeId: string, callback?: CommandCallback): void {
    const device = this.devices.find((entry) => entry.node_id === nodeId || entry.id === nodeId);
    if (!device) {
      callback?.(false, `Device "${nodeId}" not found`);
      return;
    }
    const capabilities = typeof device.capabilities === 'object' && device.capabilities ? device.capabilities : {};
    callback?.(true, 'OK', { data: { ...device, ...capabilities } });
  }

  public async getBulkNodeConfigs(devices: Device[]): Promise<Map<string, Record<string, unknown>> | null> {
    const activeCount = devices.filter((device) => Boolean(device.node_id) && device.disconnected !== true).length;
    if (!this.features.state || !this.features.dashboardStatus || activeCount <= 1) {
      return null;
    }
    let response: BleCommandResponse;
    try {
      response = await this.request<BleCommandResponse>('/dashboard/status', { method: 'GET' });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (message.startsWith('Unable to reach BLE backend') || message.startsWith('BLE backend request timed out')) {
        throw error;
      }
      return null;
    }
    if (response.ok !== true) {
      return null;
    }
    const result = DashboardLightingResultSchema.parse(response.result ?? {});
    const lighting = result.lighting ?? {};
    const configs = new Map<string, Record<string, unknown>>();

    for (const device of devices) {
      const nodeId = device.node_id;
      if (!nodeId || device.disconnected === true) continue;
      if (Object.hasOwn(lighting, nodeId) && lighting[nodeId] !== undefined && lighting[nodeId] !== null) {
        const capabilities = typeof device.capabilities === 'object' && device.capabilities ? device.capabilities : {};
        configs.set(nodeId, { ...device, ...capabilities, ...this.stateRecord(lighting[nodeId]) });
      }
    }

    return configs;
  }

  public getFixtureList(callback?: CommandCallback) {
    this.getDeviceList(callback);
  }

  public getDeviceList(callback?: CommandCallback) {
    this.refreshDevices()
      .then(() => callback?.(true, 'OK', { data: this.devices }))
      .catch((error) => callback?.(false, (error as Error).message));
  }

  public async getHealth(callback?: CommandCallback) {
    try {
      const response = await this.request<BleLightsResponse>('/', { method: 'GET' });
      if (response.ok !== true) throw new Error(response.error || 'BLE backend returned an error');
      callback?.(true, 'OK', { data: response });
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }

  public async waitReady(waitMs: number, callback?: CommandCallback) {
    try {
      const bounded = Number.isFinite(waitMs) ? Math.max(0, Math.min(60_000, Math.round(waitMs))) : 0;
      const response = await this.request<BleLightsResponse>(
        `/health?wait=${bounded}`,
        { method: 'GET' },
        Math.max(REQUEST_TIMEOUT_MS, bounded + 5_000)
      );
      if (response.ok !== true) throw new Error(response.error || 'BLE backend returned an error');
      callback?.(true, 'OK', { data: response });
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }

  public async triggerCircadianTick(callback?: CommandCallback) {
    try {
      const response = await this.request<BleCommandResponse>('/dashboard/circadian/tick', {
        method: 'POST',
        body: '{}',
      });
      if (response.ok !== true) throw new Error(response.error || 'BLE backend returned an error');
      callback?.(true, 'OK', response.result);
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }

  public turnLightOn(nodeId: string, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'on', undefined, callback);
  }

  public turnLightOff(nodeId: string, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'off', undefined, callback);
  }

  public async turnOnAllLights(callback?: CommandCallback) {
    await this.postEachLightCommand('on', {}, callback);
  }

  public async turnOffAllLights(callback?: CommandCallback) {
    await this.postEachLightCommand('off', {}, callback);
  }

  public setIntensity(nodeId: string, intensity: number, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'brightness', { value: this.apiIntensityToPercent(intensity) }, callback);
  }

  public async setIntensityForAllLights(intensity: number, callback?: CommandCallback) {
    await this.postEachLightCommand('brightness', { value: this.apiIntensityToPercent(intensity) }, callback);
  }

  public setCCT(nodeId: string, cct: number, intensity?: number, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'cct', this.cctBody(cct, intensity), callback);
  }
  public async setAutomaticCCT(
    nodeId: string,
    cct: number,
    intensity: number,
    callback?: CommandCallback
  ): Promise<void> {
    if (!this.features.automaticCct) {
      await this.setCCT(nodeId, cct, intensity, callback);
      return;
    }
    try {
      const response = await this.request<BleCommandResponse>(`/lights/${encodeURIComponent(nodeId)}/auto-cct`, {
        method: 'POST',
        body: JSON.stringify(this.cctBody(cct, intensity)),
      });
      if (response.ok !== true) throw new Error(response.error || 'Automatic CCT failed');
      const result = AutoCctResultSchema.parse(response.result);
      if (!result.skipped && response.verified !== true) throw new Error('Automatic CCT was not verified');
      if (!result.skipped) {
        const state = this.stateRecord(result.state);
        if (
          (result.strategy === 'cct' && (state.mode !== 'cct' || typeof state.cct !== 'number')) ||
          (result.strategy === 'hsi' &&
            (state.mode !== 'hsi' || typeof state.hue !== 'number' || typeof state.sat !== 'number')) ||
          (result.strategy === 'off' && state.sleep !== true)
        )
          throw new Error('Automatic color-temperature control returned invalid state');
      }
      callback?.(
        true,
        result.skipped
          ? `Skipped: ${result.reason}`
          : result.strategy === 'hsi'
            ? 'OK: simulated with HSI'
            : result.strategy === 'off'
              ? 'OK: turned off below native CCT range'
              : 'OK',
        result
      );
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }
  public async applyAutomaticCctBatch(
    targets: AutomaticCctBatchRequestItem[]
  ): Promise<Record<string, AutomaticCctBatchEntry> | null> {
    if (!this.features.automaticCctBatch || targets.length === 0) {
      return null;
    }
    const payload = {
      targets: targets.map((target) => ({
        key: target.key,
        ...this.cctBody(target.cct, target.intensity),
      })),
    };
    const response = await this.request<BleCommandResponse>('/auto-cct', {
      method: 'POST',
      body: JSON.stringify(payload),
    });
    if (response.ok !== true) throw new Error(response.error || 'Automatic CCT batch failed');
    const itemSchema = z.union([
      z.object({
        skipped: z.literal(true),
        reason: z.enum(['disconnected', 'manual-override', 'light-off', 'thermal-protection', 'stopped-cooling']),
      }),
      z.object({ skipped: z.literal(false), strategy: z.enum(['cct', 'hsi', 'off']), state: z.unknown() }),
      z.object({ error: z.string() }),
    ]);
    const parsed = z.object({ results: z.record(itemSchema) }).parse(response.result);
    const hasApplied = Object.values(parsed.results).some((entry) => !('error' in entry) && !entry.skipped);
    if (hasApplied && response.verified !== true) throw new Error('Automatic CCT was not verified');
    const out: Record<string, AutomaticCctBatchEntry> = {};
    for (const target of targets) {
      const entry = parsed.results[target.key];
      if (!entry) {
        out[target.key] = { ok: false, message: `Missing automatic CCT result for ${target.key}` };
        continue;
      }
      if ('error' in entry) {
        out[target.key] = { ok: false, message: entry.error };
        continue;
      }
      if (entry.skipped) {
        out[target.key] = { ok: true, message: `Skipped: ${entry.reason}`, data: entry };
        continue;
      }
      const state = this.stateRecord(entry.state);
      if (
        (entry.strategy === 'cct' && (state.mode !== 'cct' || typeof state.cct !== 'number')) ||
        (entry.strategy === 'hsi' &&
          (state.mode !== 'hsi' || typeof state.hue !== 'number' || typeof state.sat !== 'number')) ||
        (entry.strategy === 'off' && state.sleep !== true)
      ) {
        throw new Error('Automatic color-temperature control returned invalid state');
      }
      out[target.key] = {
        ok: true,
        message:
          entry.strategy === 'hsi'
            ? 'OK: simulated with HSI'
            : entry.strategy === 'off'
              ? 'OK: turned off below native CCT range'
              : 'OK',
        data: entry,
      };
    }
    return out;
  }

  public overrides(
    targets: 'all' | string[],
    minutes: number | 'never' | null | undefined,
    callback?: CommandCallback
  ) {
    return this.libraryRequest(
      '/overrides',
      'POST',
      { targets, ...(minutes === undefined ? {} : { minutes }) },
      callback
    );
  }
  public getProductInfo(nodeId: string, callback?: CommandCallback) {
    return this.libraryRequest(`/lights/${encodeURIComponent(nodeId)}/info`, 'GET', undefined, callback);
  }
  public async getAllProductInfo(deviceIds: string[]): Promise<Record<string, unknown> | null> {
    if (!deviceIds.length || !this.features.productInfo || !this.features.batch) {
      return null;
    }
    let response: BleCommandResponse;
    try {
      response = await this.request<BleCommandResponse>('/lights/all/info', { method: 'GET' });
    } catch (error) {
      if (
        error instanceof BleHttpStatusError &&
        (error.status === 404 ||
          error.status === 405 ||
          (error.status === 400 && error.message.includes('Unknown fixture')))
      ) {
        return null;
      }
      throw error;
    }
    if (response.ok !== true) {
      if (response.error?.includes('Unknown fixture')) return null;
      throw new Error(response.error || 'BLE library operation failed');
    }
    const result = response.result;
    if (!result || typeof result !== 'object' || Array.isArray(result)) {
      return null;
    }
    const record = result as Record<string, unknown>;
    for (const id of deviceIds) {
      if (
        !Object.hasOwn(record, id) ||
        record[id] === null ||
        typeof record[id] !== 'object' ||
        Array.isArray(record[id])
      ) {
        return null;
      }
    }
    return record;
  }
  public async disconnectLight(nodeId: string, callback?: CommandCallback): Promise<void> {
    if (!this.features.deviceDisconnect) {
      this.unsupported(callback);
      return;
    }
    try {
      const response = await this.request<BleCommandResponse>(`/lights/${encodeURIComponent(nodeId)}/disconnect`, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      if (response.ok !== true) throw new Error(response.error || 'BLE backend returned an error');
      callback?.(true, 'OK', response.result);
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }
  public async reconnectLight(nodeId: string, force = false, callback?: CommandCallback): Promise<void> {
    if (!this.features.deviceDisconnect) {
      this.unsupported(callback);
      return;
    }
    try {
      const response = await this.request<BleCommandResponse>(`/lights/${encodeURIComponent(nodeId)}/reconnect`, {
        method: 'POST',
        body: JSON.stringify(force ? { force: true } : {}),
      });
      if (response.ok !== true) throw new Error(response.error || 'BLE backend returned an error');
      if (!force && this.features.verifiedCommands && response.verified !== true)
        throw new Error('BLE daemon did not verify reconnect');
      callback?.(true, 'OK', response.result);
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }
  public renameGroup(groupId: string, name: string, callback?: CommandCallback) {
    return this.libraryRequest(`/groups/${encodeURIComponent(groupId)}/rename`, 'POST', { name }, callback);
  }
  public getGroup(groupId: string, callback?: CommandCallback) {
    return this.libraryRequest(`/groups/${encodeURIComponent(groupId)}`, 'GET', undefined, callback);
  }
  public nativeGroup(
    groupId: string,
    action: 'enable' | 'sync' | 'disable',
    address: number | undefined,
    callback?: CommandCallback
  ) {
    return this.libraryRequest(
      `/groups/${encodeURIComponent(groupId)}/native`,
      'POST',
      { action, ...(address === undefined ? {} : { address }) },
      callback
    );
  }
  public inspectMesh(callback?: CommandCallback) {
    return this.libraryRequest('/mesh/inspect', 'GET', undefined, callback);
  }
  public discoverUnprovisioned(callback?: CommandCallback) {
    return this.libraryRequest('/mesh/discover', 'GET', undefined, callback);
  }
  public importDeviceKeys(database: string, callback?: CommandCallback) {
    return this.libraryRequest('/mesh/keys', 'POST', { database }, callback);
  }
  public importDesktop(
    database: string,
    options: { apply: boolean; replace: boolean; allowPartial: boolean; prefix: string },
    callback?: CommandCallback
  ) {
    return this.libraryRequest('/desktop/import', 'POST', { database, ...options }, callback);
  }
  public startProgram(program: Record<string, unknown>, callback?: CommandCallback) {
    return this.libraryRequest('/programs', 'POST', program, callback);
  }
  public getPrograms(id: string | undefined, callback?: CommandCallback) {
    return this.libraryRequest(id ? `/programs/${encodeURIComponent(id)}` : '/programs', 'GET', undefined, callback);
  }
  public async waitProgram(
    id: string,
    waitMs: number,
    signal?: AbortSignal,
    callback?: CommandCallback
  ): Promise<void> {
    if (!this.features.programs) {
      this.unsupported(callback);
      return;
    }
    const bounded = Number.isFinite(waitMs) ? Math.max(0, Math.min(60_000, Math.round(waitMs))) : 0;
    try {
      const response = await this.request<BleCommandResponse>(
        `/programs/${encodeURIComponent(id)}?wait=${bounded}`,
        { method: 'GET', ...(signal ? { signal } : {}) },
        Math.max(REQUEST_TIMEOUT_MS, bounded + 5_000)
      );
      if (response.ok !== true) throw new Error(response.error || 'BLE library operation failed');
      callback?.(true, 'OK', { data: response.result });
    } catch (error) {
      const httpStatus = error instanceof BleHttpStatusError ? error.status : undefined;
      callback?.(false, (error as Error).message, httpStatus !== undefined ? { httpStatus } : undefined);
    }
  }
  public stopProgram(id: string, callback?: CommandCallback) {
    return this.libraryRequest(`/programs/${encodeURIComponent(id)}`, 'DELETE', undefined, callback);
  }
  public programSample(id: string, sample: Record<string, unknown>, callback?: CommandCallback) {
    return this.libraryRequest(`/programs/${encodeURIComponent(id)}/sample`, 'POST', sample, callback);
  }
  public updateSaved(
    collection: 'presets' | 'quickshots',
    key: string,
    name: string | undefined,
    callback?: CommandCallback
  ) {
    return this.libraryRequest(
      `/library/${collection}/${encodeURIComponent(key)}`,
      'POST',
      { ...(name === undefined ? {} : { name }) },
      callback
    );
  }
  public replaceSaved(
    collection: 'scenes' | 'presets' | 'quickshots',
    key: string,
    name: string | undefined,
    keys: 'all' | string[] | undefined,
    callback?: CommandCallback
  ) {
    return this.libraryRequest(
      `/library/${collection}/${encodeURIComponent(key)}`,
      'POST',
      { ...(name === undefined ? {} : { name }), ...(keys === undefined ? {} : { keys }) },
      callback
    );
  }
  public saveSaved(
    collection: 'scenes' | 'presets' | 'quickshots',
    name: string,
    keys: 'all' | string[] | undefined,
    callback?: CommandCallback
  ) {
    return this.libraryRequest(
      `/library/${collection}`,
      'POST',
      { name, ...(keys === undefined ? {} : { keys }) },
      callback
    );
  }
  public getSaved(collection: 'scenes' | 'presets' | 'quickshots', key: string, callback?: CommandCallback) {
    return this.libraryRequest(`/library/${collection}/${encodeURIComponent(key)}`, 'GET', undefined, callback);
  }
  public transition(
    targets: 'all' | string[],
    action: string,
    args: Record<string, unknown>,
    seconds: number,
    callback?: CommandCallback
  ) {
    return this.runCommand('/transition', { targets, action, args, seconds }, callback);
  }
  public transitionScene(key: string, seconds: number, callback?: CommandCallback) {
    return this.recallSaved('scenes', key, { seconds }, callback);
  }
  public recallSaved(
    collection: 'scenes' | 'presets' | 'quickshots',
    key: string,
    options: { target?: string; seconds?: number },
    callback?: CommandCallback
  ) {
    return this.runCommand(`/library/${collection}/${encodeURIComponent(key)}/recall`, options, callback);
  }

  public async setCCTAndIntensityForAllLights(cct: number, intensity?: number, callback?: CommandCallback) {
    await this.postEachLightCommand('cct', this.cctBody(cct, intensity), callback);
  }

  public setHSI(
    nodeId: string,
    hue: number,
    sat: number,
    intensity: number,
    cct?: number,
    gm?: number,
    callback?: CommandCallback
  ) {
    if (cct !== undefined || gm !== undefined) {
      callback?.(false, 'The 150c supports basic HSI, not advanced HSI CCT/G/M adjustments');
      return;
    }
    return this.postLightCommand(
      nodeId,
      'hsi',
      { brightness: this.apiIntensityToPercent(intensity), hue, saturation: sat },
      callback
    );
  }

  public async setHSIForAllLights(
    hue: number,
    sat: number,
    intensity: number,
    cct?: number,
    gm?: number,
    callback?: CommandCallback
  ) {
    if (cct !== undefined || gm !== undefined) {
      callback?.(false, 'The 150c supports basic HSI, not advanced HSI CCT/G/M adjustments');
      return;
    }
    await this.postEachLightCommand(
      'hsi',
      { brightness: this.apiIntensityToPercent(intensity), hue, saturation: sat },
      callback
    );
  }

  public async getNodeConfig(nodeId: string, callback?: CommandCallback) {
    const device = this.devices.find((entry) => entry.node_id === nodeId || entry.id === nodeId);
    if (!device) {
      callback?.(false, `Device "${nodeId}" not found`);
      return;
    }
    const capabilities = typeof device.capabilities === 'object' && device.capabilities ? device.capabilities : {};
    if (this.features.state) {
      await this.readState(
        nodeId,
        (success, message, state) => {
          callback?.(
            success,
            message,
            success ? { data: { ...device, ...capabilities, ...UnknownRecordSchema.parse(state) } } : undefined
          );
        },
        true
      );
    } else {
      callback?.(true, 'OK', { data: { ...device, ...capabilities } });
    }
  }

  public getSceneList(callback?: CommandCallback) {
    return this.libraryRequest('/library/scenes', 'GET', undefined, callback);
  }

  public getLightSleepStatus(nodeId: string, callback?: CommandCallback) {
    return this.readState(nodeId, callback);
  }

  public getIntensity(nodeId: string, callback?: CommandCallback) {
    return this.readState(nodeId, callback);
  }

  public getCCT(nodeId: string, callback?: CommandCallback) {
    return this.readState(nodeId, callback);
  }

  public getHSI(nodeId: string, callback?: CommandCallback) {
    return this.readState(nodeId, callback);
  }

  public async toggleAllLights(callback?: CommandCallback) {
    if (!this.features.toggle) {
      this.unsupported(callback);
      return;
    }
    await this.postEachLightCommand('toggle', {}, callback);
  }

  public toggleLight(nodeId: string, callback?: CommandCallback) {
    if (!this.features.toggle) {
      this.unsupported(callback);
      return;
    }
    return this.postLightCommand(nodeId, 'toggle', {}, callback);
  }

  public incrementIntensity(nodeId: string, delta: number, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'increment-brightness', { delta: delta / 10 }, callback);
  }

  public async incrementIntensityForAllLights(delta: number, callback?: CommandCallback) {
    await this.postEachLightCommand('increment-brightness', { delta: delta / 10 }, callback);
  }

  public incrementCCT(nodeId: string, delta: number, intensity?: number, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'increment-cct', { delta, ...this.optionalBrightness(intensity) }, callback);
  }

  public async incrementCCTForAllLights(delta: number, intensity?: number, callback?: CommandCallback) {
    await this.postEachLightCommand('increment-cct', { delta, ...this.optionalBrightness(intensity) }, callback);
  }

  public setColor(nodeId: string, color: string, intensity?: number, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'color', { color, ...this.optionalBrightness(intensity) }, callback);
  }

  public async setColorForAllLights(color: string, intensity?: number, callback?: CommandCallback) {
    await this.postEachLightCommand('color', { color, ...this.optionalBrightness(intensity) }, callback);
  }

  public getRGB(_nodeId: string, callback?: CommandCallback) {
    this.unsupported(callback);
  }

  public setRGB(_nodeId: string, _r: number, _g: number, _b: number, _intensity?: number, callback?: CommandCallback) {
    this.unsupported(callback);
  }

  public getXY(_nodeId: string, callback?: CommandCallback) {
    this.unsupported(callback);
  }

  public setXY(_nodeId: string, _x: number, _y: number, _intensity?: number, callback?: CommandCallback) {
    this.unsupported(callback);
  }

  public getSystemEffect(nodeId: string, callback?: CommandCallback) {
    return this.readState(nodeId, callback);
  }

  public getSystemEffectList(callback?: CommandCallback) {
    return this.libraryRequest('/effects', 'GET', undefined, callback);
  }

  public setSystemEffect(nodeId: string, effectType: string, intensity?: number, callback?: CommandCallback) {
    return this.postLightCommand(
      nodeId,
      'effect',
      { name: effectType, ...this.optionalBrightness(intensity) },
      callback
    );
  }

  public async setSystemEffectForAllLights(effectType: string, intensity?: number, callback?: CommandCallback) {
    await this.postEachLightCommand('effect', { name: effectType, ...this.optionalBrightness(intensity) }, callback);
  }

  public getEffect(nodeId: string, callback?: CommandCallback) {
    return this.readState(nodeId, callback);
  }

  public setEffect(nodeId: string, effectName: string, args?: CommandArgs, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'effect', { ...args, name: effectName }, callback);
  }

  public setEffectSpeed(nodeId: string, speed: number, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'effect-speed', { value: speed }, callback);
  }

  public setEffectAnimationSpeed(nodeId: string, speed: number, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'effect-animation-speed', { value: speed }, callback);
  }

  public setEffectIntensity(nodeId: string, intensity: number, callback?: CommandCallback) {
    return this.postLightCommand(
      nodeId,
      'effect-intensity',
      { value: this.apiIntensityToPercent(intensity) },
      callback
    );
  }

  public getFanMode(nodeId: string, callback?: CommandCallback) {
    return this.fanValue(nodeId, 'mode', callback);
  }

  public async getFanInfo(nodeId: string, callback?: CommandCallback): Promise<void> {
    if (nodeId.startsWith('group:')) return this.fanStates([nodeId], undefined, callback);
    if (!this.features.fan) {
      this.unsupported(callback);
      return;
    }
    try {
      const response = await this.request<BleCommandResponse>(`/lights/${encodeURIComponent(nodeId)}/fan`, {
        method: 'GET',
      });
      if (response.ok !== true) throw new Error(response.error || 'BLE fan query failed');
      const state = FanStateSchema.parse(response.result);
      callback?.(true, 'OK', state);
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }

  public setFanMode(nodeId: string, mode: number, callback?: CommandCallback) {
    if (nodeId.startsWith('group:')) return this.fanStates([nodeId], mode, callback);
    return this.postLightCommand(nodeId, 'fan', { mode }, callback);
  }

  public async fanStates(
    targets: 'all' | string[],
    mode?: string | number,
    callback?: CommandCallback,
    rpm?: number
  ): Promise<void> {
    try {
      if (mode === undefined && rpm !== undefined) throw new Error('RPM requires manual fan mode');
      if (mode !== undefined) validateFanRpm(parseFanMode(mode), rpm);
    } catch (error) {
      callback?.(false, (error as Error).message);
      return;
    }
    if (rpm !== undefined && !this.features.fanManualRpm) {
      callback?.(false, 'Manual RPM control requires the updated BLE daemon');
      return;
    }
    if (!this.features.fanTargets) {
      if (targets !== 'all' && targets.length === 1 && !targets[0].startsWith('group:')) {
        const wrap: CommandCallback = (ok, message, state) => {
          if (!ok) {
            callback?.(false, message);
            return;
          }
          const parsed = FanStateSchema.safeParse(state);
          if (!parsed.success) {
            callback?.(false, parsed.error.message);
            return;
          }
          callback?.(true, message, { states: { [targets[0]]: parsed.data } });
        };
        if (mode !== undefined) {
          await this.postLightCommand(targets[0], 'fan', { mode, ...(rpm === undefined ? {} : { rpm }) }, wrap);
        } else {
          await this.getFanInfo(targets[0], wrap);
        }
      } else callback?.(false, 'Fan group/all control requires the updated BLE daemon');
      return;
    }
    const response = await this.executeCommand('/fans', {
      targets,
      ...(mode === undefined ? {} : { mode }),
      ...(rpm === undefined ? {} : { rpm }),
    });
    if (!response.success) {
      callback?.(false, response.message);
      return;
    }
    const parsed = FanStatesSchema.safeParse(response.data);
    if (!parsed.success) {
      callback?.(false, parsed.error.message);
      return;
    }
    callback?.(true, 'OK', parsed.data);
  }

  public getFanSpeed(nodeId: string, callback?: CommandCallback) {
    return this.fanValue(nodeId, 'speed', callback);
  }

  public setFanSpeed(nodeId: string, speed: number, callback?: CommandCallback) {
    return this.fanStates([nodeId], 'manual', callback, speed);
  }

  public getPresetList(callback?: CommandCallback) {
    return this.libraryRequest('/library/presets', 'GET', undefined, callback);
  }

  public recallPreset(nodeId: string, presetId: string, callback?: CommandCallback) {
    return this.recallSaved('presets', presetId, { target: nodeId }, callback);
  }

  public setPreset(nodeId: string, presetId: string, callback?: CommandCallback) {
    return this.recallPreset(nodeId, presetId, callback);
  }

  public getQuickshotList(callback?: CommandCallback) {
    return this.libraryRequest('/library/quickshots', 'GET', undefined, callback);
  }

  public setQuickshot(quickshotId: string, callback?: CommandCallback) {
    return this.recallSaved('quickshots', quickshotId, {}, callback);
  }

  public saveScene(name: string, callback?: CommandCallback) {
    return this.libraryRequest('/library/scenes', 'POST', { name }, callback);
  }

  public deleteScene(sceneId: string, callback?: CommandCallback) {
    return this.libraryRequest(`/library/scenes/${encodeURIComponent(sceneId)}`, 'DELETE', undefined, callback);
  }

  public recallScene(sceneId: string, callback?: CommandCallback) {
    return this.runCommand(`/library/scenes/${encodeURIComponent(sceneId)}/recall`, {}, callback);
  }

  public updateScene(sceneId: string, name?: string, callback?: CommandCallback) {
    return this.libraryRequest(`/library/scenes/${encodeURIComponent(sceneId)}`, 'POST', { name }, callback);
  }

  public getGroupList(callback?: CommandCallback) {
    return this.libraryRequest('/groups', 'GET', undefined, callback);
  }

  public createGroup(name: string, callback?: CommandCallback) {
    return this.libraryRequest('/groups', 'POST', { name }, callback);
  }

  public deleteGroup(groupId: string, callback?: CommandCallback) {
    return this.libraryRequest(`/groups/${encodeURIComponent(groupId)}`, 'DELETE', undefined, callback);
  }

  public addToGroup(groupId: string, nodeId: string, callback?: CommandCallback) {
    return this.libraryRequest(`/groups/${encodeURIComponent(groupId)}/members`, 'POST', { member: nodeId }, callback);
  }

  public removeFromGroup(groupId: string, nodeId: string, callback?: CommandCallback) {
    return this.libraryRequest(
      `/groups/${encodeURIComponent(groupId)}/members`,
      'POST',
      { member: nodeId, remove: true },
      callback
    );
  }

  public setGM(nodeId: string, value: number, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'gm', { value }, callback);
  }

  public stopEffect(nodeId: string, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'effect-stop', {}, callback);
  }
  public triggerEffect(nodeId: string, callback?: CommandCallback) {
    return this.postLightCommand(nodeId, 'effect-trigger', {}, callback);
  }

  public batch(
    targets: string[] | 'all',
    action: string,
    args: Record<string, unknown>,
    broadcast: boolean,
    callback?: CommandCallback
  ) {
    return this.runCommand('/batch', { targets, action, args, broadcast }, callback);
  }

  public fade(targets: string[] | 'all', brightness: number, seconds: number, callback?: CommandCallback) {
    return this.runCommand('/fade', { targets, brightness, seconds }, callback);
  }

  public savePreset(nodeId: string, name: string, callback?: CommandCallback) {
    return this.libraryRequest('/library/presets', 'POST', { name, keys: [nodeId] }, callback);
  }

  public saveQuickshot(name: string, callback?: CommandCallback) {
    return this.libraryRequest('/library/quickshots', 'POST', { name }, callback);
  }

  public deleteSaved(collection: 'presets' | 'quickshots', key: string, callback?: CommandCallback) {
    return this.libraryRequest(`/library/${collection}/${encodeURIComponent(key)}`, 'DELETE', undefined, callback);
  }

  public getDeviceInfo(nodeId: string, callback?: CommandCallback) {
    this.getNodeConfig(nodeId, callback);
  }

  public updateFirmware(_nodeId: string, callback?: CommandCallback) {
    this.unsupported(callback);
  }

  private async refreshDevices(): Promise<void> {
    const response = await this.request<BleLightsResponse>('/', { method: 'GET' });
    if (response.ok !== true) {
      throw new Error(response.error || 'BLE backend returned an error');
    }
    this.initialHealth = response;
    const lights = BleLightsArraySchema.parse(response.lights);
    this.features = BleFeaturesSchema.parse(response.features ?? {});
    this.devices = lights.map((light) => ({
      ...light,
      id: light.key,
      node_id: light.key,
      device_name: light.name,
      name: light.name,
      device_type: 'ble-light',
      backend: 'ble',
    }));
    const groups = BleGroupsArraySchema.parse(response.groups ?? []);
    this.devices.push(
      ...groups.map((group) => ({
        ...group,
        node_id: group.id,
        device_name: group.name,
        device_type: 'ble-group',
        backend: 'ble',
      }))
    );
  }

  private async postLightCommand(
    nodeId: string,
    command: string,
    body?: Record<string, unknown>,
    callback?: CommandCallback
  ): Promise<void> {
    if (!this.supportsCommand(command)) {
      this.unsupported(callback);
      return;
    }
    await this.runCommand(`/lights/${encodeURIComponent(nodeId)}/${command}`, body ?? {}, callback);
  }

  private async postEachLightCommand(
    command: string,
    body: Record<string, unknown>,
    callback?: CommandCallback
  ): Promise<void> {
    if (!this.supportsCommand(command)) {
      this.unsupported(callback);
      return;
    }
    if (this.features.batch) {
      if (command !== 'toggle') {
        await this.batch('all', command, body, false, callback);
        return;
      }
      const batchResult = await this.executeCommand('/batch', {
        targets: 'all',
        action: command,
        args: body,
        broadcast: false,
      });
      if (batchResult.success) {
        callback?.(true, batchResult.message, batchResult.data);
        return;
      }
      if (
        batchResult.message.includes('delivery interrupted') ||
        batchResult.message.includes('Partial batch failure') ||
        batchResult.message.startsWith('Unable to reach BLE backend') ||
        batchResult.message.startsWith('BLE backend request timed out')
      ) {
        callback?.(false, batchResult.message, batchResult.data);
        return;
      }
    }
    const targets = this.devices.flatMap((device) => {
      if (device.device_type === 'ble-group' || device.disconnected === true) return [];
      const nodeId =
        typeof device.node_id === 'string' ? device.node_id : typeof device.id === 'string' ? device.id : undefined;
      if (!nodeId) return [];
      return [
        {
          nodeId,
          name: String(device.device_name || device.name || device.id || device.node_id || 'Unknown'),
        },
      ];
    });

    if (targets.length === 0) {
      callback?.(false, 'No connected BLE lights available');
      return;
    }

    const failures: string[] = [];
    for (const target of targets) {
      const result = await this.executeCommand(`/lights/${encodeURIComponent(target.nodeId)}/${command}`, body);
      if (!result.success) {
        failures.push(`${String(target.name)}: ${result.message}`);
      }
    }

    if (failures.length > 0) {
      callback?.(false, failures.join('; '));
      return;
    }
    callback?.(true, 'OK');
  }

  private async runCommand(path: string, body: Record<string, unknown>, callback?: CommandCallback): Promise<void> {
    const result = await this.executeCommand(path, body);
    callback?.(result.success, result.message, result.data);
  }

  private async libraryRequest(
    path: string,
    method: string,
    body: Record<string, unknown> | undefined,
    callback?: CommandCallback
  ): Promise<void> {
    const feature = path.startsWith('/programs')
      ? 'programs'
      : path === '/desktop/import'
        ? 'desktopImport'
        : path.startsWith('/mesh/')
          ? 'meshConfig'
          : path === '/effects'
            ? 'effects'
            : path === '/overrides'
              ? 'automaticCct'
              : path.startsWith('/lights/') && path.endsWith('/info')
                ? 'productInfo'
                : 'library';
    if (!this.features[feature]) {
      this.unsupported(callback);
      return;
    }
    try {
      const response = await this.request<BleCommandResponse>(path, {
        method,
        ...(body ? { body: JSON.stringify(body) } : {}),
      });
      if (response.ok !== true) throw new Error(response.error || 'BLE library operation failed');
      callback?.(true, 'OK', { data: response.result });
    } catch (error) {
      const httpStatus = error instanceof BleHttpStatusError ? error.status : undefined;
      callback?.(false, (error as Error).message, httpStatus !== undefined ? { httpStatus } : undefined);
    }
  }

  private async fanValue(nodeId: string, field: 'mode' | 'speed', callback?: CommandCallback): Promise<void> {
    if (nodeId.startsWith('group:')) {
      callback?.(false, 'A group has separate fan states; use fan info for per-fixture telemetry');
      return;
    }
    if (!this.features.fan) {
      this.unsupported(callback);
      return;
    }
    try {
      const response = await this.request<BleCommandResponse>(`/lights/${encodeURIComponent(nodeId)}/fan`, {
        method: 'GET',
      });
      if (response.ok !== true) throw new Error(response.error || 'BLE fan query failed');
      const state = FanStateSchema.parse(response.result);
      callback?.(true, 'OK', state[field]);
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }

  private async executeCommand(
    path: string,
    body: Record<string, unknown>
  ): Promise<{ success: boolean; message: string; data?: unknown }> {
    const feature =
      path === '/transition'
        ? 'transitions'
        : path === '/batch'
          ? 'batch'
          : path === '/fade'
            ? 'fade'
            : path === '/fans'
              ? 'fanTargets'
              : path.startsWith('/library/')
                ? 'library'
                : undefined;
    if (feature && !this.features[feature]) return { success: false, message: UNSUPPORTED_MESSAGE };
    try {
      const response = await this.request<BleCommandResponse>(path, {
        method: 'POST',
        body: JSON.stringify(body),
      });
      if (response.ok !== true) {
        return { success: false, message: response.error || 'BLE backend returned an error' };
      }
      if (this.features.verifiedCommands && response.verified !== true) {
        return { success: false, message: 'BLE daemon did not verify this command' };
      }
      return { success: true, message: 'OK', data: response.result };
    } catch (error) {
      return { success: false, message: (error as Error).message };
    }
  }

  private getHttpAgent(): http.Agent {
    this.httpAgent ??= new http.Agent({
      keepAlive: true,
      keepAliveMsecs: 1000,
      maxSockets: 8,
      maxFreeSockets: 4,
    });
    return this.httpAgent;
  }

  private async getHttpsAgent(): Promise<https.Agent> {
    if (!this.httpsAgent) {
      const httpsModule = await import('node:https');
      this.httpsAgent = new httpsModule.Agent({
        keepAlive: true,
        keepAliveMsecs: 1000,
        maxSockets: 8,
        maxFreeSockets: 4,
      });
    }
    return this.httpsAgent;
  }

  private async nodeHttpRequest(
    url: string,
    method: string,
    headers: Record<string, string>,
    body: string | undefined,
    timeoutMs: number,
    signal?: AbortSignal | null,
    allowReusedSocketRetry = false,
    redirectsRemaining = 5
  ): Promise<{ status: number; raw: string }> {
    const parsedUrl = new URL(url);
    if (parsedUrl.protocol !== 'http:' && parsedUrl.protocol !== 'https:') {
      throw new Error(`Unsupported BLE backend URL protocol: ${parsedUrl.protocol}`);
    }
    const isHttps = parsedUrl.protocol === 'https:';
    const requestFn = isHttps ? (await import('node:https')).request : http.request;
    const agent = isHttps ? await this.getHttpsAgent() : this.getHttpAgent();

    const requestHeaders: Record<string, string> = {
      ...headers,
      connection: 'keep-alive',
    };
    if (body !== undefined) {
      requestHeaders['content-length'] = String(Buffer.byteLength(body, 'utf8'));
    }

    const result = await new Promise<{ status: number; raw: string; location?: string }>((resolve, reject) => {
      if (signal?.aborted) {
        reject(new Error(`BLE backend request aborted: ${url}`));
        return;
      }

      let settled = false;
      let timedOut = false;
      let aborted = false;
      let responseReceived = false;

      const finishResolve = (outcome: { status: number; raw: string; location?: string }) => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve(outcome);
      };

      const finishReject = (err: Error) => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(err);
      };

      const req = requestFn(
        parsedUrl,
        {
          method,
          headers: requestHeaders,
          agent,
        },
        (res) => {
          responseReceived = true;
          const chunks: Buffer[] = [];
          res.on('data', (chunk: Buffer | string) => {
            chunks.push(typeof chunk === 'string' ? Buffer.from(chunk) : chunk);
          });
          res.on('end', () => {
            // Unref idle keep-alive sockets so short-lived CLI processes exit immediately.
            res.socket?.unref();
            const locationHeader = res.headers.location;
            const location = Array.isArray(locationHeader) ? locationHeader[0] : locationHeader;
            finishResolve({
              status: res.statusCode ?? 0,
              raw: Buffer.concat(chunks).toString('utf8'),
              location,
            });
          });
          res.on('error', (err) => {
            res.socket?.unref();
            if (timedOut) {
              finishReject(new Error(`BLE backend request timed out after ${timeoutMs}ms: ${url}`));
            } else if (aborted) {
              finishReject(new Error(`BLE backend request aborted: ${url}`));
            } else {
              finishReject(new Error(this.formatNodeRequestError(url, err)));
            }
          });
          res.on('close', () => {
            if (!settled && !res.complete) {
              res.socket?.unref();
              if (timedOut) {
                finishReject(new Error(`BLE backend request timed out after ${timeoutMs}ms: ${url}`));
              } else if (aborted) {
                finishReject(new Error(`BLE backend request aborted: ${url}`));
              } else {
                finishReject(
                  new Error(this.formatNodeRequestError(url, new Error('response stream closed before completion')))
                );
              }
            }
          });
        }
      );

      req.on('socket', (socket) => {
        socket.ref();
      });

      const onAbort = () => {
        aborted = true;
        req.destroy();
      };
      signal?.addEventListener('abort', onAbort, { once: true });

      const timer = setTimeout(() => {
        timedOut = true;
        req.destroy();
      }, timeoutMs);

      const cleanup = () => {
        clearTimeout(timer);
        signal?.removeEventListener('abort', onAbort);
      };

      req.on('error', (err: NodeJS.ErrnoException) => {
        if (timedOut) {
          finishReject(new Error(`BLE backend request timed out after ${timeoutMs}ms: ${url}`));
          return;
        }
        if (aborted) {
          finishReject(new Error(`BLE backend request aborted: ${url}`));
          return;
        }
        if (
          allowReusedSocketRetry &&
          !responseReceived &&
          req.reusedSocket &&
          (err.code === 'ECONNRESET' || err.code === 'EPIPE')
        ) {
          if (settled) return;
          settled = true;
          cleanup();
          this.nodeHttpRequest(url, method, headers, body, timeoutMs, signal, false, redirectsRemaining).then(
            resolve,
            reject
          );
          return;
        }
        finishReject(new Error(this.formatNodeRequestError(url, err)));
      });

      if (body !== undefined) {
        req.end(body);
      } else {
        req.end();
      }
    });

    if (
      result.location &&
      (result.status === 301 ||
        result.status === 302 ||
        result.status === 303 ||
        result.status === 307 ||
        result.status === 308)
    ) {
      if (redirectsRemaining <= 0) {
        throw new Error(`BLE backend exceeded maximum redirects: ${url}`);
      }
      const nextUrl = new URL(result.location, parsedUrl);
      if (nextUrl.protocol !== 'http:' && nextUrl.protocol !== 'https:') {
        throw new Error(`Unsupported redirect protocol from ${url}: ${nextUrl.protocol}`);
      }
      const nextMethod =
        result.status === 303 || ((result.status === 301 || result.status === 302) && method === 'POST')
          ? 'GET'
          : method;
      const nextBody = nextMethod === 'GET' ? undefined : body;
      const nextHeaders: Record<string, string> = {};
      for (const [k, v] of Object.entries(headers)) {
        const lower = k.toLowerCase();
        if (nextUrl.origin !== parsedUrl.origin && (lower === 'authorization' || lower === 'cookie')) continue;
        if (nextMethod === 'GET' && (lower === 'content-type' || lower === 'content-length')) continue;
        nextHeaders[k] = v;
      }
      return this.nodeHttpRequest(
        nextUrl.toString(),
        nextMethod,
        nextHeaders,
        nextBody,
        timeoutMs,
        signal,
        nextMethod === 'GET',
        redirectsRemaining - 1
      );
    }

    return { status: result.status, raw: result.raw };
  }

  private async request<T>(path: string, init: RequestInit, timeoutMs = REQUEST_TIMEOUT_MS): Promise<T> {
    const headers: Record<string, string> = { ...(init.body ? { 'content-type': 'application/json' } : {}) };
    if (this.apiKey) {
      headers.authorization = `Bearer ${this.apiKey}`;
    }
    const url = `${this.baseUrl}${path}`;

    // Use native node:http(s) keep-alive client by default to avoid lazy-booting undici (+7-8 MB RSS, +20-40ms).
    // If a test replaces/spies on globalThis.fetch, honor the injected fetch so fetch-mock tests keep working.
    if (globalThis.fetch === DEFAULT_GLOBAL_FETCH) {
      const method = (init.method ?? 'GET').toUpperCase();
      const body = typeof init.body === 'string' ? init.body : undefined;
      const { status, raw } = await this.nodeHttpRequest(
        url,
        method,
        headers,
        body,
        timeoutMs,
        init.signal,
        method === 'GET'
      );
      const data = this.parseResponseBody<T>(status === 204 && !raw ? '{"ok":true}' : raw, status, url);
      if (status < 200 || status >= 300) {
        throw new BleHttpStatusError(data.error || `BLE backend HTTP ${status}`, status);
      }
      return data;
    }

    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), timeoutMs);
    const onAbort = () => controller.abort();
    if (init.signal) {
      if (init.signal.aborted) controller.abort();
      else init.signal.addEventListener('abort', onAbort, { once: true });
    }
    try {
      const response = await fetch(url, { ...init, headers, signal: controller.signal });
      const raw = await response.text();
      const data = this.parseResponseBody<T>(
        response.status === 204 && !raw ? '{"ok":true}' : raw,
        response.status,
        url
      );
      if (!response.ok) {
        throw new BleHttpStatusError(data.error || `BLE backend HTTP ${response.status}`, response.status);
      }
      return data;
    } catch (error) {
      if (error instanceof DOMException && error.name === 'AbortError') {
        if (init.signal?.aborted) {
          throw new Error(`BLE backend request aborted: ${url}`);
        }
        throw new Error(`BLE backend request timed out after ${timeoutMs}ms: ${url}`);
      }
      if (error instanceof TypeError) throw new Error(this.formatRequestError(url, error));
      throw error;
    } finally {
      clearTimeout(timeout);
      init.signal?.removeEventListener('abort', onAbort);
    }
  }

  private formatNodeRequestError(url: string, error: NodeJS.ErrnoException): string {
    if (error.code && UNREACHABLE_ERROR_CODES.has(error.code)) {
      return `Unable to reach BLE backend at ${url}. Make sure the BLE service is running.`;
    }
    if (error.message === 'socket hang up') {
      return `Unable to reach BLE backend at ${url}. Make sure the BLE service is running.`;
    }
    return `Unable to reach BLE backend at ${url}: ${error.message}`;
  }

  private formatRequestError(url: string, error: unknown): string {
    if (error instanceof Error) {
      if (error instanceof TypeError && error.message === 'fetch failed') {
        return `Unable to reach BLE backend at ${url}. Make sure the BLE service is running.`;
      }
      return `Unable to reach BLE backend at ${url}: ${error.message}`;
    }
    return `Unable to reach BLE backend at ${url}`;
  }

  private parseResponseBody<T>(raw: string, status: number, url: string): T & { error?: string } {
    if (!raw) {
      const message = `Empty JSON response from BLE backend (${status}) at ${url}`;
      throw status < 200 || status >= 300 ? new BleHttpStatusError(message, status) : new Error(message);
    }
    try {
      return JSON.parse(raw) as T & { error?: string };
    } catch (error) {
      const message = `Invalid JSON response from BLE backend (${status}) at ${url}: ${(error as Error).message}`;
      throw status < 200 || status >= 300 ? new BleHttpStatusError(message, status) : new Error(message);
    }
  }

  private cctBody(cct: number, intensity?: number): Record<string, unknown> {
    return {
      kelvin: cct,
      ...(intensity !== undefined ? { brightness: this.apiIntensityToPercent(intensity) } : {}),
    };
  }

  private optionalBrightness(intensity?: number): Record<string, number> {
    return intensity === undefined ? {} : { brightness: this.apiIntensityToPercent(intensity) };
  }

  private supportsCommand(command: string): boolean {
    return !Object.hasOwn(COMMAND_FEATURE_MAP, command) || this.features[COMMAND_FEATURE_MAP[command]] === true;
  }

  private apiIntensityToPercent(intensity: number): number {
    if (!Number.isFinite(intensity) || intensity < 0 || intensity > 1000)
      throw new Error('Intensity must be between 0 and 1000');
    return intensity / 10;
  }

  private stateRecord(value: unknown): Record<string, unknown> {
    const state = BleLightStateSchema.parse(value);
    return { ...state, work_mode: state.mode, effect_type: state.effect, effect_name: state.effect };
  }

  private async readState(nodeId: string, callback?: CommandCallback, allowGroup = false): Promise<void> {
    if (!this.features.state) {
      callback?.(false, 'State readback is not available from this BLE daemon');
      return;
    }
    const group = this.devices.find((device) => device.node_id === nodeId)?.device_type === 'ble-group';
    if (group && !allowGroup) {
      callback?.(false, 'A group has separate fixture states; use status <group> to inspect its members');
      return;
    }
    try {
      const response = await this.request<BleCommandResponse>(`/lights/${encodeURIComponent(nodeId)}/state`, {
        method: 'GET',
      });
      if (response.ok !== true) throw new Error(response.error || 'BLE state query failed');
      if (group) {
        const members = Object.fromEntries(
          Object.entries(UnknownRecordSchema.parse(response.result)).map(([key, value]) => {
            const device = this.devices.find((entry) => entry.node_id === key);
            const caps = UnknownRecordSchema.parse(device?.capabilities ?? {});
            return [key, { ...caps, ...this.stateRecord(value) }];
          })
        );
        callback?.(true, 'OK', { work_mode: 'group', member_states: members });
      } else callback?.(true, 'OK', this.stateRecord(response.result));
    } catch (error) {
      callback?.(false, (error as Error).message);
    }
  }

  private unsupported(callback?: CommandCallback) {
    callback?.(false, UNSUPPORTED_MESSAGE);
  }
}

Object.defineProperty(BleHttpController.prototype, BLE_HTTP_CONTROLLER_BRAND, { value: true });

export function trimTrailingSlashes(value: string): string {
  let end = value.length;
  while (end > 0 && value[end - 1] === '/') {
    end--;
  }
  return value.slice(0, end);
}
