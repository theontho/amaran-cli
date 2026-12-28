import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions, Device, LightController } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackPromise,
  deviceDisplayName,
  failValidation,
  fetchAllLightStates,
  getLightDevicesOrReport,
  parseNumberInRangeOrExit,
  runDeviceAction,
} from '../cmdUtils.js';

function formatHsiLine(displayName: string, config: Record<string, unknown>): string {
  const h = (config.hue as number | undefined) ?? (config.h as number | undefined);
  const s =
    (config.saturation as number | undefined) ?? (config.sat as number | undefined) ?? (config.s as number | undefined);
  const i =
    (config.intensity as number | undefined) ?? (config.int as number | undefined) ?? (config.i as number | undefined);

  let output = `✓ ${displayName}: `;
  if (h !== undefined && s !== undefined) {
    output += `H:${h} S:${s} I:${i !== undefined ? i / 10 : '?'}`;
  } else if (i !== undefined) {
    output += `Intensity: ${i / 10}% (HSI unknown)`;
  } else {
    output += 'Unknown state';
  }
  return output;
}

async function fetchHsiConfig(device: Device, controller: LightController): Promise<Record<string, unknown>> {
  return new Promise((resolve, reject) => {
    controller.getNodeConfig(device.node_id as string, async (success, message, data) => {
      if (!success && device.backend === 'ble') {
        reject(new Error(message));
        return;
      }

      const config = {
        ...(((data as Record<string, unknown>)?.data as Record<string, unknown>) ||
          (data as Record<string, unknown>) ||
          {}),
      };

      const h = (config.hue as number | undefined) ?? (config.h as number | undefined);
      const s =
        (config.saturation as number | undefined) ??
        (config.sat as number | undefined) ??
        (config.s as number | undefined);

      // BLE /lights/:id/state already returns the complete fixture state; skip redundant fallback reads.
      if (h === undefined && s === undefined && device.backend !== 'ble') {
        await new Promise<void>((r) => {
          controller.getIntensity(device.node_id as string, (ok, _msg, d) => {
            if (ok) {
              const inner = (d as Record<string, unknown>)?.data ?? d;
              const val =
                typeof inner === 'number'
                  ? inner
                  : ((inner as Record<string, unknown>)?.intensity as number | undefined);
              if (val !== undefined) config.intensity = val;
            }
            r();
          });
        });
      }

      resolve(config);
    });
  });
}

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
        async (device, controller) => {
          const displayName = deviceDisplayName(device);
          try {
            const config = await fetchHsiConfig(device, controller);
            console.log(chalk.green(formatHsiLine(displayName, config)));
          } catch (error) {
            process.exitCode = 1;
            console.error(chalk.red(`✗ ${displayName}: Failed to get HSI color: ${(error as Error).message}`));
          }
        },
        async (controller) => {
          const lightDevices = getLightDevicesOrReport(controller);
          if (!lightDevices) return;

          const fetched = await fetchAllLightStates(
            controller,
            lightDevices,
            (bulk) => bulk,
            (device) => fetchHsiConfig(device, controller)
          );

          for (const entry of fetched) {
            const displayName = deviceDisplayName(entry.device);
            if (entry.kind === 'disconnected') {
              console.log(chalk.yellow(`⚠ ${displayName}: Disconnected (away)`));
            } else if (entry.kind === 'unreachable') {
              console.log(chalk.yellow(`⚠ ${displayName}: Unreachable (silent/cooling)`));
            } else if (entry.kind === 'error') {
              process.exitCode = 1;
              console.error(chalk.red(`✗ ${displayName}: Failed to get HSI color: ${entry.error.message}`));
            } else {
              console.log(chalk.green(formatHsiLine(displayName, entry.data)));
            }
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
