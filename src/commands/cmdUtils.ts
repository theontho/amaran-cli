import chalk from 'chalk';
import type { Command } from 'commander';
import type BleHttpController from '../deviceControl/bleHttpControl.js';
import { VALIDATION_RANGES } from '../deviceControl/constants.js';
import type {
  CommandCallback,
  CommandDeps,
  CommandOptions,
  Device,
  LightBackend,
  LightController,
} from '../deviceControl/types.js';
import { parseStrictInteger, parseStrictNumber } from './parseUtils.js';

const BLE_HTTP_CONTROLLER_BRAND = Symbol.for('amaran-light-cli.BleHttpController');
const LIGHT_NODE_PATTERN = /^[A-Z0-9]+-[A-Z0-9]+$/i;

export function isLightDevice(device: Device): boolean {
  if (device.device_type === 'ble-group') return false;
  return (
    (typeof device.node_id === 'string' && LIGHT_NODE_PATTERN.test(device.node_id)) ||
    device.backend === 'ble' ||
    device.device_type === 'ble-light'
  );
}

export function getLightDevices(devices: Device[]): Device[] {
  return devices.filter(isLightDevice);
}

export function deviceDisplayName(device: Device): string {
  return device.device_name || device.name || device.id || device.node_id || 'Unknown';
}

export function getLightDevicesOrReport(controller: LightController, suffix = ''): Device[] | null {
  const devices = controller.getDevices();
  if (devices.length === 0) {
    console.log(chalk.yellow(`No devices found${suffix}`));
    return null;
  }

  const lightDevices = getLightDevices(devices);
  if (lightDevices.length === 0) {
    console.log(chalk.yellow(`No light devices found${suffix}`));
    return null;
  }

  return lightDevices;
}

export type BulkOrPerLightEntry<T> =
  | { device: Device & { node_id: string }; kind: 'disconnected' }
  | { device: Device & { node_id: string }; kind: 'unreachable' }
  | { device: Device & { node_id: string }; kind: 'ok'; data: T }
  | { device: Device & { node_id: string }; kind: 'error'; error: Error };

/**
 * Fetch per-light state for `--get all` commands using a single bulk `/dashboard/status` call
 * on BLE (when supported and >1 connected light), concurrent WS reads on Desktop, or serialized
 * per-light fallback on BLE daemons without bulk status (staying well under the daemon's 16-entry queue).
 */
export async function fetchAllLightStates<T>(
  controller: LightController,
  lightDevices: Device[],
  fromBulk: (config: Record<string, unknown>, device: Device & { node_id: string }) => T,
  fetchOne: (device: Device & { node_id: string }) => Promise<T>
): Promise<BulkOrPerLightEntry<T>[]> {
  const targets = lightDevices.filter((device): device is Device & { node_id: string } => Boolean(device.node_id));
  const connectedTargets = targets.filter((device) => device.disconnected !== true);

  const bulkConfigs =
    connectedTargets.length > 0 && controller.getBulkNodeConfigs
      ? await controller.getBulkNodeConfigs(connectedTargets)
      : null;

  const readTarget = async (device: Device & { node_id: string }): Promise<BulkOrPerLightEntry<T>> => {
    if (device.disconnected === true) {
      return { device, kind: 'disconnected' };
    }
    if (bulkConfigs !== null) {
      const bulk = bulkConfigs.get(device.node_id);
      return bulk ? { device, kind: 'ok', data: fromBulk(bulk, device) } : { device, kind: 'unreachable' };
    }
    try {
      const data = await fetchOne(device);
      return { device, kind: 'ok', data };
    } catch (error) {
      return { device, kind: 'error', error: error instanceof Error ? error : new Error(String(error)) };
    }
  };

  if (bulkConfigs !== null || !connectedTargets.some((d) => d.backend === 'ble')) {
    return Promise.all(targets.map((device) => readTarget(device)));
  }

  const fetched: BulkOrPerLightEntry<T>[] = [];
  for (const device of targets) {
    fetched.push(await readTarget(device));
  }
  return fetched;
}

export async function mapWithConcurrency<T, R>(
  items: readonly T[],
  limit: number,
  worker: (item: T, index: number) => Promise<R>
): Promise<R[]> {
  if (items.length === 0) return [];
  const results = new Array<R>(items.length);
  const concurrency = Math.max(1, Math.min(limit, items.length));
  let nextIndex = 0;
  let failed = false;

  const runWorker = async () => {
    while (!failed) {
      const current = nextIndex;
      nextIndex++;
      if (current >= items.length) return;
      try {
        results[current] = await worker(items[current], current);
      } catch (error) {
        failed = true;
        throw error;
      }
    }
  };

  await Promise.all(Array.from({ length: concurrency }, () => runWorker()));
  return results;
}

export function commandCallbackPromise(register: (callback: CommandCallback) => void): Promise<void> {
  return commandCallbackResult(register).then(() => undefined);
}

export function commandCallbackResult(register: (callback: CommandCallback) => void | Promise<void>): Promise<unknown> {
  return new Promise((resolve, reject) => {
    const pending = register((success, message, data) => (success ? resolve(data) : reject(new Error(message))));
    pending?.catch(reject);
  });
}

export function isBleHttpController(controller: unknown): controller is BleHttpController {
  return (
    typeof controller === 'object' &&
    controller !== null &&
    (controller as Record<PropertyKey, unknown>)[BLE_HTTP_CONTROLLER_BRAND] === true
  );
}

export function requireBleController(controller: LightController): BleHttpController {
  if (!isBleHttpController(controller)) throw new Error('This operation requires --backend ble');
  return controller;
}

export function getAppliedNumber(data: unknown, field: 'cct' | 'intensity'): number | undefined {
  if (!data || typeof data !== 'object') return undefined;
  const states =
    'states' in data && data.states && typeof data.states === 'object' ? Object.values(data.states) : [data];
  const values = states.map((state) =>
    state && typeof state === 'object' ? (state as Record<string, unknown>)[field] : undefined
  );
  const first = values[0];
  return typeof first === 'number' && Number.isFinite(first) && values.every((value) => value === first)
    ? first
    : undefined;
}

export function failValidation(message: string): never {
  console.error(chalk.red(message));
  process.exit(1);
}

export function parseNumberInRangeOrExit(
  raw: string,
  min: number,
  max: number,
  errorMessage: string,
  integer = false
): number {
  try {
    const val = integer ? parseStrictInteger(raw, 'Value') : parseStrictNumber(raw, 'Value');
    if (val >= min && val <= max) return val;
  } catch {
    // Reported via failValidation below
  }
  failValidation(errorMessage);
}

export function parseIntensityOptionOrExit(value: unknown): number | undefined {
  if (value === undefined) return undefined;
  const errMsg = `Intensity must be a number between ${VALIDATION_RANGES.intensity.min} and ${VALIDATION_RANGES.intensity.max}`;
  if (typeof value !== 'string') failValidation(errMsg);
  return parseNumberInRangeOrExit(value, VALIDATION_RANGES.intensity.min, VALIDATION_RANGES.intensity.max, errMsg) * 10;
}

export async function runWithController<T>(
  deps: CommandDeps,
  options: CommandOptions,
  fn: (controller: LightController) => Promise<T>,
  backendOverride?: LightBackend
): Promise<T> {
  const controller = await deps.createController(
    options.url,
    options.clientId,
    options.debug,
    backendOverride ?? options.backend
  );
  try {
    return await fn(controller);
  } finally {
    await controller.disconnect();
  }
}

export async function runJsonCommand(
  deps: CommandDeps,
  options: CommandOptions,
  invoke: (controller: LightController, callback: CommandCallback) => void | Promise<void>,
  backendOverride?: LightBackend
): Promise<void> {
  await runWithController(
    deps,
    options,
    async (controller) => {
      const result = await commandCallbackResult((cb) => invoke(controller, cb));
      console.log(JSON.stringify(result, null, 2));
    },
    backendOverride
  );
}

export async function runBleJsonCommand(
  deps: CommandDeps,
  options: CommandOptions,
  invoke: (ble: BleHttpController, callback: CommandCallback) => void | Promise<void>,
  useOptionsBackend = false
): Promise<void> {
  await runJsonCommand(
    deps,
    options,
    (controller, cb) => invoke(requireBleController(controller), cb),
    useOptionsBackend ? undefined : 'ble'
  );
}

export async function runControllerAction(
  deps: CommandDeps,
  options: CommandOptions,
  invoke: (controller: LightController, callback: CommandCallback) => void | Promise<void>,
  onSuccess: (data: unknown) => void,
  errorPrefix: string
): Promise<void> {
  await runWithController(deps, options, async (controller) => {
    await new Promise<void>((resolve, reject) => {
      try {
        const pending = invoke(controller, (success, message, data) => {
          if (success) {
            onSuccess(data);
          } else {
            process.exitCode = 1;
            console.error(chalk.red(`${errorPrefix}: ${message}`));
          }
          resolve();
        });
        pending?.catch(reject);
      } catch (error) {
        reject(error);
      }
    });
  });
}

export async function runLibraryListCommand(
  deps: CommandDeps,
  options: CommandOptions,
  invoke: (controller: LightController, callback: CommandCallback) => void | Promise<void>,
  config: {
    errorPrefix: string;
    emptyMessage?: string;
    header: string;
    fallbackIdKey?: string;
    jsonOnly?: boolean;
  }
): Promise<void> {
  await runControllerAction(
    deps,
    options,
    invoke,
    (data) => {
      const payload = data && typeof data === 'object' && 'data' in data ? (data as { data: unknown }).data : data;
      if (config.jsonOnly) {
        console.log(chalk.blue(config.header));
        console.log(JSON.stringify(payload ?? [], null, 2));
        return;
      }
      const items = Array.isArray(payload) ? payload : [];
      if (items.length === 0) {
        console.log(chalk.yellow(config.emptyMessage ?? 'None found'));
        return;
      }
      console.log(chalk.blue(config.header));
      items.forEach((raw, index) => {
        const item = raw && typeof raw === 'object' ? (raw as Record<string, unknown>) : {};
        const name = typeof item.name === 'string' && item.name ? item.name : 'Unnamed';
        const fallbackId = config.fallbackIdKey ? item[config.fallbackIdKey] : undefined;
        const id = item.id ?? fallbackId ?? '?';
        console.log(`${index + 1}. ${chalk.green(name)} (${chalk.gray(String(id))})`);
      });
    },
    config.errorPrefix
  );
}

export function unwrapDataRecord(data: unknown): Record<string, unknown> {
  if (data && typeof data === 'object') {
    const record = data as Record<string, unknown>;
    if (record.data && typeof record.data === 'object') {
      return record.data as Record<string, unknown>;
    }
    return record;
  }
  return {};
}

export function queryNodeConfig(
  controller: LightController,
  nodeId: string
): Promise<{ success: boolean; message: string; data: unknown }> {
  return new Promise((resolve, reject) => {
    try {
      controller.getNodeConfig(nodeId, (success, message, data) => {
        resolve({ success, message, data });
      });
    } catch (error) {
      reject(error);
    }
  });
}

export function fetchFallbackField<T>(
  invoke: (callback: CommandCallback) => void,
  field: string,
  isValue: (val: unknown) => val is T
): Promise<T | undefined> {
  return new Promise((resolve, reject) => {
    try {
      invoke((ok, _msg, d) => {
        if (!ok) {
          resolve(undefined);
          return;
        }
        const inner = d && typeof d === 'object' && 'data' in d ? (d as Record<string, unknown>).data : d;
        if (isValue(inner)) {
          resolve(inner);
          return;
        }
        if (inner && typeof inner === 'object' && field in inner) {
          const val = (inner as Record<string, unknown>)[field];
          if (isValue(val)) {
            resolve(val);
            return;
          }
        }
        resolve(undefined);
      });
    } catch (error) {
      reject(error);
    }
  });
}

/**
 * Adds standard options to a commander command
 */
export function addStandardOptions(command: Command): Command {
  return command
    .option('-b, --backend <backend>', 'Light backend: ble (default) or desktop; websocket is an alias')
    .option('-u, --url <url>', 'Backend URL (BLE HTTP or Desktop WebSocket)')
    .option('-c, --client-id <id>', 'Client ID')
    .option('-d, --debug', 'Enable debug mode')
    .option('--json', 'Print machine-readable JSON output where supported');
}

interface DeviceActionOptions {
  deps: CommandDeps;
  options: CommandOptions;
  deviceQuery?: string;
  actionName: string;
  onSuccess?: (device: Device) => string;
}

/**
 * Common pattern for connecting, finding devices, executing an action, and disconnecting
 */
export async function runDeviceAction(
  { deps, options, deviceQuery, actionName, onSuccess }: DeviceActionOptions,
  action: (device: Device, controller: LightController) => void | Promise<void>,
  allAction: (controller: LightController) => void | Promise<void>
) {
  const { createController, findDevice } = deps;
  const controller = await createController(options.url, options.clientId, options.debug, options.backend);
  let exitCode: number | undefined;

  try {
    if (!deviceQuery || deviceQuery.toLowerCase() === 'all') {
      await allAction(controller);
      return;
    }

    const device = findDevice(controller, deviceQuery);
    if (!device) {
      console.error(chalk.red(`Device "${deviceQuery}" not found`));
      exitCode = 1;
      return;
    }

    if (!device.node_id) {
      console.error(chalk.red(`Device "${deviceQuery}" has no node_id`));
      exitCode = 1;
      return;
    }

    await action(device, controller);

    if (onSuccess) {
      console.log(chalk.green(onSuccess(device)));
    }
  } catch (error) {
    console.error(chalk.red(`✗ Failed to ${actionName}: ${(error as Error).message}`));
    throw error;
  } finally {
    await controller.disconnect();
    if (exitCode !== undefined) {
      process.exit(exitCode);
    }
  }
}
