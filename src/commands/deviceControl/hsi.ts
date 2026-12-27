import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions, Device, LightController } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackPromise,
  fetchAllLightStates,
  getLightDevices,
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
  return new Promise((resolve) => {
    controller.getNodeConfig(device.node_id as string, async (_success, _message, data) => {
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
      // If getting, handle potential argument shifting
      // If only the first arg is provided, it's likely the device name
      let targetDevice = deviceQuery;
      if (!targetDevice && hueStr && !satStr && !intStr) {
        targetDevice = hueStr;
      }

      return runDeviceAction(
        {
          deps,
          options,
          deviceQuery: targetDevice,
          actionName: 'get HSI color',
        },
        async (device, controller) => {
          const displayName = device.device_name || device.name || device.id || device.node_id || 'Unknown';
          const config = await fetchHsiConfig(device, controller);
          console.log(chalk.green(formatHsiLine(displayName, config)));
        },
        async (controller) => {
          const devices = controller.getDevices();
          if (devices.length === 0) {
            console.log(chalk.yellow('No devices found'));
            return;
          }

          // Filter for light devices only, skipping groups like 'ALL'
          const lightDevices = getLightDevices(devices);

          if (lightDevices.length === 0) {
            console.log(chalk.yellow('No light devices found'));
            return;
          }

          const fetched = await fetchAllLightStates(
            controller,
            lightDevices,
            (bulk) => bulk,
            (device) => fetchHsiConfig(device, controller)
          );

          for (const entry of fetched) {
            const displayName =
              entry.device.device_name || entry.device.name || entry.device.id || entry.device.node_id || 'Unknown';
            if (entry.kind === 'disconnected') {
              console.log(chalk.yellow(`⚠ ${displayName}: Disconnected (away)`));
            } else if (entry.kind === 'unreachable') {
              console.log(chalk.yellow(`⚠ ${displayName}: Unreachable (silent/cooling)`));
            } else if (entry.kind === 'error') {
              console.error(chalk.red(`✗ ${displayName}: Failed to get HSI color: ${entry.error.message}`));
            } else {
              console.log(chalk.green(formatHsiLine(displayName, entry.data)));
            }
          }
        }
      );
    }

    if (!hueStr || !satStr || !intStr) {
      console.error(chalk.red('Hue, saturation, and intensity are required unless using --get'));
      process.exit(1);
    }

    const hue = parseInt(hueStr, 10);
    const saturation = parseInt(satStr, 10);
    const intensity = parseInt(intStr, 10);

    if (Number.isNaN(hue) || hue < 0 || hue > 360) {
      console.error(chalk.red('Hue must be between 0 and 360'));
      process.exit(1);
    }
    if (Number.isNaN(saturation) || saturation < 0 || saturation > 100) {
      console.error(chalk.red('Saturation must be between 0 and 100'));
      process.exit(1);
    }
    if (Number.isNaN(intensity) || intensity < 0 || intensity > 100) {
      console.error(chalk.red('Intensity must be between 0 and 100'));
      process.exit(1);
    }

    const apiIntensity = intensity * 10;

    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: 'set HSI color',
        onSuccess: (device: Device) =>
          `✓ ${device.device_name || device.name || device.id || device.node_id || 'Unknown'} color set to H:${hue} S:${saturation} I:${intensity}`,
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
