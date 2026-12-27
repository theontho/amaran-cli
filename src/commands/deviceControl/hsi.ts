import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions, Device, LightController } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackPromise,
  deviceDisplayName,
  failValidation,
  fetchFallbackField,
  getLightDevicesOrReport,
  parseNumberInRangeOrExit,
  queryNodeConfig,
  runDeviceAction,
  unwrapDataRecord,
} from '../cmdUtils.js';

export function registerHsi(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  addStandardOptions(
    program
      .command('hsi [hue] [saturation] [intensity] [device]')
      .description(
        'Set or get HSI color (hue: 0-360, saturation: 0-100, intensity: 0-100). Omit device or use "all" for all lights.'
      )
  )
    .option('-g, --get', 'Get current HSI color instead of setting')
    .action(asyncCommand(handleHsi(deps)));
}

function readNum(record: Record<string, unknown>, ...keys: string[]): number | undefined {
  for (const key of keys) {
    const val = record[key];
    if (typeof val === 'number' && Number.isFinite(val)) return val;
  }
  return undefined;
}

async function printDeviceHsi(device: Device, controller: LightController): Promise<void> {
  const nodeId = device.node_id;
  if (!nodeId) return;

  const { success, message, data } = await queryNodeConfig(controller, nodeId);
  const displayName = deviceDisplayName(device);

  if (!success && device.backend === 'ble') {
    process.exitCode = 1;
    console.error(chalk.red(`✗ ${displayName}: Failed to get HSI color: ${message}`));
    return;
  }

  const config = success ? unwrapDataRecord(data) : {};
  const h = readNum(config, 'hue', 'h');
  const s = readNum(config, 'saturation', 'sat', 's');
  let i = readNum(config, 'intensity', 'int', 'i');

  const isFiniteNum = (v: unknown): v is number => typeof v === 'number' && Number.isFinite(v);
  if (h === undefined && s === undefined) {
    const fetchedIntensity = await fetchFallbackField(
      (cb) => controller.getIntensity(nodeId, cb),
      'intensity',
      isFiniteNum
    );
    if (fetchedIntensity !== undefined) i = fetchedIntensity;
  }

  if (!success && h === undefined && s === undefined && i === undefined) {
    process.exitCode = 1;
    console.error(chalk.red(`✗ ${displayName}: Failed to get HSI color: ${message}`));
    return;
  }

  let output = `✓ ${displayName}: `;
  if (h !== undefined && s !== undefined) {
    output += `H:${h} S:${s} I:${i !== undefined ? i / 10 : '?'}`;
  } else if (i !== undefined) {
    output += `Intensity: ${i / 10}% (HSI unknown)`;
  } else {
    output += 'Unknown state';
  }

  console.log(chalk.green(output));
}

function handleHsi(deps: CommandDeps) {
  return async (
    hueStr: string | undefined,
    satStr: string | undefined,
    intStr: string | undefined,
    deviceQuery: string | undefined,
    options: CommandOptions
  ) => {
    if (options.get) {
      if (satStr !== undefined || intStr !== undefined || deviceQuery !== undefined) {
        failValidation('Unexpected positional arguments with --get; usage: hsi --get [device]');
      }

      return runDeviceAction(
        {
          deps,
          options,
          deviceQuery: hueStr,
          actionName: 'get HSI color',
        },
        (device, controller) => printDeviceHsi(device, controller),
        async (controller) => {
          const lightDevices = getLightDevicesOrReport(controller);
          if (!lightDevices) return;

          for (const device of lightDevices) {
            await printDeviceHsi(device, controller);
          }
        }
      );
    }

    if (!hueStr || !satStr || !intStr) {
      failValidation('Hue, saturation, and intensity are required unless using --get');
    }

    const [hue, saturation, intensity] = (
      [
        [hueStr, 360, 'Hue must be between 0 and 360'],
        [satStr, 100, 'Saturation must be between 0 and 100'],
        [intStr, 100, 'Intensity must be between 0 and 100'],
      ] as const
    ).map(([raw, max, msg]) => parseNumberInRangeOrExit(raw, 0, max, msg, true));

    const apiIntensity = intensity * 10;

    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: 'set HSI color',
        onSuccess: (device: Device) =>
          `✓ ${deviceDisplayName(device)} color set to H:${hue} S:${saturation} I:${intensity}`,
      },
      (device, controller) => {
        return commandCallbackPromise((callback) =>
          controller.setHSI(device.node_id as string, hue, saturation, apiIntensity, undefined, undefined, callback)
        );
      },
      async (controller) => {
        await controller.setHSIForAllLights(hue, saturation, apiIntensity, undefined, undefined, (success, message) => {
          if (!success) {
            process.exitCode = 1;
            console.error(`✗ Failed to set HSI color: ${message}`);
          }
        });
      }
    );
  };
}

export default registerHsi;
