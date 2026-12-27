import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions, Device, LightController } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackPromise,
  deviceDisplayName,
  fetchFallbackField,
  getLightDevicesOrReport,
  parseIntensityOptionOrExit,
  queryNodeConfig,
  runDeviceAction,
  unwrapDataRecord,
} from '../cmdUtils.js';

export function registerColor(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  addStandardOptions(
    program
      .command('color [color] [device]')
      .description(
        'Set or get color by name or hex code (e.g., "red", "#ff0000"). Omit device or use "all" for all lights.'
      )
  )
    .option('-i, --intensity <value>', 'Set intensity (0-100)')
    .option('-g, --get', 'Get current color status')
    .action(asyncCommand(handleColor(deps)));
}

function readNum(record: Record<string, unknown>, ...keys: string[]): number | undefined {
  for (const key of keys) {
    const val = record[key];
    if (typeof val === 'number' && Number.isFinite(val)) return val;
  }
  return undefined;
}

async function printDeviceColor(device: Device, controller: LightController): Promise<void> {
  const nodeId = device.node_id;
  if (!nodeId) return;

  const { success, message, data } = await queryNodeConfig(controller, nodeId);
  if (!success && device.backend === 'ble') {
    throw new Error(message);
  }

  const displayName = deviceDisplayName(device);
  const config = success ? unwrapDataRecord(data) : {};

  const h = readNum(config, 'hue', 'h');
  const s = readNum(config, 'saturation', 'sat', 's');
  let i = readNum(config, 'intensity', 'int', 'i');
  let cct = readNum(config, 'cct');

  const isFiniteNum = (v: unknown): v is number => typeof v === 'number' && Number.isFinite(v);
  if (h === undefined && s === undefined && cct === undefined) {
    cct = await fetchFallbackField((cb) => controller.getCCT(nodeId, cb), 'cct', isFiniteNum);
    const fetchedIntensity = await fetchFallbackField(
      (cb) => controller.getIntensity(nodeId, cb),
      'intensity',
      isFiniteNum
    );
    if (fetchedIntensity !== undefined) i = fetchedIntensity;
  }

  const parts: string[] = [];
  if (h !== undefined && s !== undefined) {
    parts.push(`HSI(${h}, ${s}, ${i !== undefined ? i / 10 : '?'})`);
  } else if (cct !== undefined) {
    parts.push(`CCT: ${cct}K`);
  }

  if (i !== undefined && (parts.length === 0 || !parts[0].includes('HSI'))) {
    parts.push(`Intensity: ${i / 10}%`);
  }

  if (parts.length === 0) {
    if (!success) {
      process.exitCode = 1;
      console.error(chalk.red(`✗ ${displayName}: Failed to get color: ${message}`));
      return;
    }
    parts.push('Unknown state');
  }

  console.log(chalk.green(`✓ ${displayName}: ${parts.join(', ')}`));
}

function handleColor(deps: CommandDeps) {
  return async (colorStr: string | undefined, deviceQuery: string | undefined, options: CommandOptions) => {
    if (options.get) {
      const targetDevice = deviceQuery ?? colorStr;

      return runDeviceAction(
        {
          deps,
          options,
          deviceQuery: targetDevice,
          actionName: 'get color',
        },
        (device, controller) => printDeviceColor(device, controller),
        async (controller) => {
          const lightDevices = getLightDevicesOrReport(controller);
          if (!lightDevices) return;

          for (const device of lightDevices) {
            await printDeviceColor(device, controller);
          }
        }
      );
    }

    if (!colorStr) {
      console.error(chalk.red("error: missing required argument 'color'"));
      process.exit(1);
    }

    const color = colorStr;
    const intensity = parseIntensityOptionOrExit(options.intensity);

    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: 'set color',
        onSuccess: (device: Device) => {
          let msg = `✓ ${deviceDisplayName(device)} color set to ${color}`;
          if (intensity !== undefined) {
            msg += ` at ${intensity / 10}% intensity`;
          }
          return msg;
        },
      },
      (device, controller) => {
        return commandCallbackPromise((callback) =>
          controller.setColor(device.node_id as string, color, intensity, callback)
        );
      },
      async (controller) => {
        await controller.setColorForAllLights(color, intensity, (success, message) => {
          if (!success) {
            process.exitCode = 1;
            console.error(`✗ Failed to set color: ${message}`);
          }
        });
      }
    );
  };
}

export default registerColor;
