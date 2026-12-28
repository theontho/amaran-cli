import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions, Device, LightController } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackPromise,
  commandCallbackResult,
  deviceDisplayName,
  fetchAllLightStates,
  getAppliedNumber,
  getLightDevicesOrReport,
  parseNumberInRangeOrExit,
  runDeviceAction,
} from '../cmdUtils.js';

function formatIntensityLine(displayName: string, data: unknown): string {
  // Handle potential nesting: { data: { data: 500 } }
  let state = data;
  if (state && typeof state === 'object' && 'data' in state) {
    state = (state as { data: unknown }).data;
  }

  // biome-ignore lint/suspicious/noExplicitAny: Data from server is dynamic
  const s = state as any;
  // Some servers return the value directly
  const intensityVal = typeof state === 'number' ? state : s?.intensity;
  const displayIntensity = typeof intensityVal === 'number' ? intensityVal / 10 : 'unknown';

  return `✓ ${displayName}: ${displayIntensity}%`;
}

export function registerIntensity(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  addStandardOptions(
    program
      .command('intensity [value] [device]')
      .description('Set or get light intensity (0-100). Omit device or use "all" for all lights.')
  )
    .option('-g, --get', 'Get current intensity instead of setting')
    .option('--relative', 'Apply a signed brightness change in percentage points, clamped to 0-100')
    .action(asyncCommand(handleIntensity(deps)));
}

function readIntensityValue(data: unknown): number | undefined {
  let state = data;
  if (state && typeof state === 'object' && 'data' in state) {
    state = (state as { data: unknown }).data;
  }
  if (typeof state === 'number') return state;
  if (state && typeof state === 'object' && 'intensity' in state) {
    const val = (state as { intensity?: unknown }).intensity;
    return typeof val === 'number' ? val : undefined;
  }
  return undefined;
}

async function printDeviceIntensity(device: Device, controller: LightController): Promise<void> {
  const nodeId = device.node_id;
  if (!nodeId) return;

  await new Promise<void>((resolve, reject) => {
    try {
      controller.getIntensity(nodeId, (success, message, data) => {
        const displayName = deviceDisplayName(device);
        if (!success) {
          process.exitCode = 1;
          console.error(chalk.red(`✗ ${displayName}: Failed to get intensity: ${message}`));
          resolve();
          return;
        }

        const intensityVal = readIntensityValue(data);
        const displayIntensity =
          typeof intensityVal === 'number' && Number.isFinite(intensityVal) ? intensityVal / 10 : 'unknown';
        console.log(chalk.green(`✓ ${displayName}: ${displayIntensity}%`));
        resolve();
      });
    } catch (error) {
      reject(error);
    }
  });
}

function handleIntensity(deps: CommandDeps) {
  return async (intensityStr: string | undefined, deviceQuery: string | undefined, options: CommandOptions) => {
    if (options.get) {
      const targetDevice = deviceQuery ?? intensityStr;

      return runDeviceAction(
        {
          deps,
          options,
          deviceQuery: targetDevice,
          actionName: 'get intensity',
        },
        (device, controller) => printDeviceIntensity(device, controller),
        async (controller) => {
          const lightDevices = getLightDevicesOrReport(controller);
          if (!lightDevices) return;

          const fetched = await fetchAllLightStates(
            controller,
            lightDevices,
            (bulk) => bulk,
            (device) => commandCallbackResult((cb) => controller.getIntensity(device.node_id, cb))
          );

          for (const entry of fetched) {
            const displayName = deviceDisplayName(entry.device);
            if (entry.kind === 'disconnected') {
              console.log(chalk.yellow(`⚠ ${displayName}: Disconnected (away)`));
            } else if (entry.kind === 'unreachable') {
              console.log(chalk.yellow(`⚠ ${displayName}: Unreachable (silent/cooling)`));
            } else if (entry.kind === 'error') {
              process.exitCode = 1;
              console.error(chalk.red(`✗ ${displayName}: Failed to get intensity: ${entry.error.message}`));
            } else {
              console.log(chalk.green(formatIntensityLine(displayName, entry.data)));
            }
          }
        }
      );
    }

    if (intensityStr === undefined || intensityStr === '') {
      console.error(chalk.red('Error: value is required unless using --get'));
      process.exit(1);
    }

    const min = options.relative ? -100 : 0;
    const errMsg = options.relative
      ? 'Relative intensity must be between -100 and 100'
      : 'Intensity must be a number between 0 and 100';
    const intensity = parseNumberInRangeOrExit(intensityStr, min, 100, errMsg);

    // Convert 0-100 user input to 0-1000 API range
    const apiIntensity = intensity * 10;
    let appliedIntensity: number | undefined;

    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: 'set intensity',
        onSuccess: (device: Device) => {
          const name = deviceDisplayName(device);
          return options.relative
            ? `✓ ${name} intensity adjusted${appliedIntensity === undefined ? '' : ` to ${appliedIntensity}%`} (relative request ${intensity}%)`
            : `✓ ${name} intensity set to ${appliedIntensity ?? intensity}%`;
        },
      },
      (device, controller) => {
        return commandCallbackPromise((callback) => {
          const apply = options.relative
            ? controller.incrementIntensity.bind(controller)
            : controller.setIntensity.bind(controller);
          apply(device.node_id as string, apiIntensity, (success, message, data) => {
            const observed = success ? getAppliedNumber(data, 'intensity') : undefined;
            if (observed !== undefined) appliedIntensity = observed / 10;
            callback(success, message, data);
          });
        });
      },
      async (controller) => {
        const apply = options.relative
          ? controller.incrementIntensityForAllLights.bind(controller)
          : controller.setIntensityForAllLights.bind(controller);
        await apply(apiIntensity, (success, message) => {
          if (!success) {
            process.exitCode = 1;
            console.error(`✗ Failed to set intensity: ${message}`);
          }
        });
      }
    );
  };
}

export default registerIntensity;
