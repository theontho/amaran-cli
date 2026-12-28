import chalk from 'chalk';
import type { Command } from 'commander';
import type {
  CommandCallback,
  CommandDeps,
  CommandOptions,
  Device,
  LightController,
} from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackPromise,
  commandCallbackResult,
  deviceDisplayName,
  fetchAllLightStates,
  getLightDevicesOrReport,
  runDeviceAction,
} from '../cmdUtils.js';

function formatPowerLine(displayName: string, data: unknown): string {
  // Handle potential nesting: { data: { data: false } } or { data: { sleep: false } }
  let state = data;
  if (state && typeof state === 'object' && 'data' in state) {
    const innerData = (state as { data: unknown }).data;
    if (typeof innerData === 'boolean') {
      state = { sleep: innerData };
    } else {
      state = innerData;
    }
  }

  // biome-ignore lint/suspicious/noExplicitAny: Data from server is dynamic
  const s = state as any;
  // sleep = true means OFF, sleep = false means ON
  const sleepVal = typeof state === 'boolean' ? state : s?.sleep;
  const status = sleepVal === undefined ? 'Unknown' : sleepVal ? 'OFF' : 'ON';

  return `✓ ${displayName}: ${status}`;
}

export function registerPower(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  addStandardOptions(
    program.command('on [device]').description('Turn a light on or get status (or all lights if no device specified)')
  )
    .option('-g, --get', 'Get current status instead of turning on')
    .action(
      asyncCommand(
        handlePowerAction(deps, {
          allowGet: true,
          actionName: 'turn on light',
          verb: 'turned on',
          single: (controller, nodeId, cb) => controller.turnLightOn(nodeId, cb),
          all: (controller, cb) => controller.turnOnAllLights(cb),
        })
      )
    );

  addStandardOptions(
    program.command('off [device]').description('Turn a light off or get status (or all lights if no device specified)')
  )
    .option('-g, --get', 'Get current status instead of turning off')
    .action(
      asyncCommand(
        handlePowerAction(deps, {
          allowGet: true,
          actionName: 'turn off light',
          verb: 'turned off',
          single: (controller, nodeId, cb) => controller.turnLightOff(nodeId, cb),
          all: (controller, cb) => controller.turnOffAllLights(cb),
        })
      )
    );

  addStandardOptions(
    program.command('toggle [device]').description('Toggle a light on/off (or all lights if no device specified)')
  ).action(
    asyncCommand(
      handlePowerAction(deps, {
        allowGet: false,
        actionName: 'toggle light',
        verb: 'toggled',
        single: (controller, nodeId, cb) => controller.toggleLight(nodeId, cb),
        all: (controller, cb) => controller.toggleAllLights(cb),
      })
    )
  );
}

function readSleepValue(data: unknown): boolean | undefined {
  let state = data;
  if (state && typeof state === 'object' && 'data' in state) {
    state = (state as { data: unknown }).data;
  }
  if (typeof state === 'boolean') return state;
  if (state && typeof state === 'object' && 'sleep' in state) {
    const sleep = (state as { sleep?: unknown }).sleep;
    return typeof sleep === 'boolean' ? sleep : undefined;
  }
  return undefined;
}

async function printPowerStatus(device: Device, controller: LightController): Promise<void> {
  const nodeId = device.node_id;
  if (!nodeId) return;

  await new Promise<void>((resolve, reject) => {
    try {
      controller.getLightSleepStatus(nodeId, (success, message, data) => {
        const displayName = deviceDisplayName(device);
        if (!success) {
          process.exitCode = 1;
          console.error(chalk.red(`✗ ${displayName}: Failed to get status: ${message}`));
          resolve();
          return;
        }

        const sleepVal = readSleepValue(data);
        // sleep = true means OFF, sleep = false means ON
        const status = sleepVal === undefined ? 'Unknown' : sleepVal ? 'OFF' : 'ON';
        console.log(chalk.green(`✓ ${displayName}: ${status}`));
        resolve();
      });
    } catch (error) {
      reject(error);
    }
  });
}

async function getPowerStatus(deps: CommandDeps, deviceQuery: string | undefined, options: CommandOptions) {
  return runDeviceAction(
    {
      deps,
      options,
      deviceQuery,
      actionName: 'get power status',
    },
    (device, controller) => printPowerStatus(device, controller),
    async (controller) => {
      const lightDevices = getLightDevicesOrReport(controller);
      if (!lightDevices) return;

      const fetched = await fetchAllLightStates(
        controller,
        lightDevices,
        (bulk) => bulk,
        (device) => commandCallbackResult((cb) => controller.getLightSleepStatus(device.node_id, cb))
      );

      for (const entry of fetched) {
        const displayName = deviceDisplayName(entry.device);
        if (entry.kind === 'disconnected') {
          console.log(chalk.yellow(`⚠ ${displayName}: Disconnected (away)`));
        } else if (entry.kind === 'unreachable') {
          console.log(chalk.yellow(`⚠ ${displayName}: Unreachable (silent/cooling)`));
        } else if (entry.kind === 'error') {
          process.exitCode = 1;
          console.error(chalk.red(`✗ ${displayName}: Failed to get status: ${entry.error.message}`));
        } else {
          console.log(chalk.green(formatPowerLine(displayName, entry.data)));
        }
      }
    }
  );
}

interface PowerActionConfig {
  allowGet: boolean;
  actionName: string;
  verb: string;
  single: (controller: LightController, nodeId: string, cb: CommandCallback) => void;
  all: (controller: LightController, cb: CommandCallback) => Promise<void>;
}

function handlePowerAction(deps: CommandDeps, config: PowerActionConfig) {
  return async (deviceQuery: string | undefined, options: CommandOptions) => {
    if (config.allowGet && options.get) {
      return getPowerStatus(deps, deviceQuery, options);
    }
    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: config.actionName,
        onSuccess: (device: Device) => `✓ ${deviceDisplayName(device)} ${config.verb}`,
      },
      (device, controller) => {
        return commandCallbackPromise((callback) => config.single(controller, device.node_id as string, callback));
      },
      async (controller) => {
        await config.all(controller, (success, message) => {
          if (!success) {
            process.exitCode = 1;
            console.error(`✗ Failed to ${config.actionName}: ${message}`);
          }
        });
      }
    );
  };
}

export default registerPower;
