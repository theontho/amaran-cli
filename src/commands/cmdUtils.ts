import chalk from 'chalk';
import type { Command } from 'commander';
import type BleHttpController from '../deviceControl/bleHttpControl.js';
import type { CommandCallback, CommandDeps, CommandOptions, Device, LightController } from '../deviceControl/types.js';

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

/**
 * Options for runDeviceAction
 */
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

  try {
    if (!deviceQuery || deviceQuery.toLowerCase() === 'all') {
      await allAction(controller);
      return;
    }

    const device = findDevice(controller, deviceQuery);
    if (!device) {
      console.error(chalk.red(`Device "${deviceQuery}" not found`));
      process.exit(1);
    }

    if (!device.node_id) {
      console.error(chalk.red(`Device "${deviceQuery}" has no node_id`));
      process.exit(1);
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
  }
}
