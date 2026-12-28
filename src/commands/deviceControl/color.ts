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

function formatColorLine(displayName: string, config: Record<string, unknown>): string {
  const h = (config.hue as number | undefined) ?? (config.h as number | undefined);
  const s =
    (config.saturation as number | undefined) ?? (config.sat as number | undefined) ?? (config.s as number | undefined);
  const i =
    (config.intensity as number | undefined) ?? (config.int as number | undefined) ?? (config.i as number | undefined);
  const cct = config.cct as number | undefined;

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
    parts.push('Unknown state');
  }

  return `✓ ${displayName}: ${parts.join(', ')}`;
}

async function fetchColorConfig(device: Device, controller: LightController): Promise<Record<string, unknown>> {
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
      const cct = config.cct as number | undefined;

      // BLE /lights/:id/state already returns the complete fixture state; skip redundant fallback reads.
      if (h === undefined && s === undefined && cct === undefined && device.backend !== 'ble') {
        await Promise.all([
          new Promise<void>((r) => {
            controller.getCCT(device.node_id as string, (ok, _msg, d) => {
              if (ok) {
                const inner = (d as Record<string, unknown>)?.data ?? d;
                const val =
                  typeof inner === 'number' ? inner : ((inner as Record<string, unknown>)?.cct as number | undefined);
                if (val !== undefined) config.cct = val;
              }
              r();
            });
          }),
          new Promise<void>((r) => {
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
          }),
        ]);
      }

      resolve(config);
    });
  });
}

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

function handleColor(deps: CommandDeps) {
  return async (colorStr: string | undefined, deviceQuery: string | undefined, options: CommandOptions) => {
    // Handle get mode
    if (options.get) {
      // Argument shifting: if only one arg provided and it might be a device (or if colorStr is undefined)
      // For color command, if user types `color -g mydevice`, colorStr will be "mydevice".
      // If user types `color -g`, colorStr is undefined.
      let targetDevice = deviceQuery;
      if (!targetDevice && colorStr) {
        // If colorStr does not look like a color (hex/name) but might be a device?
        // Actually, if fetching, we don't care about color arg. So whatever is passed is likely the device or ignored.
        // It's safer to treat the first arg as device if getting.
        targetDevice = colorStr;
      }

      return runDeviceAction(
        {
          deps,
          options,
          deviceQuery: targetDevice,
          actionName: 'get color',
        },
        async (device, controller) => {
          const displayName = device.device_name || device.name || device.id || device.node_id || 'Unknown';
          const config = await fetchColorConfig(device, controller);
          console.log(chalk.green(formatColorLine(displayName, config)));
        },
        async (controller) => {
          // Apply to all devices loop
          const devices = controller.getDevices();
          if (devices.length === 0) {
            console.log(chalk.yellow('No devices found'));
            return;
          }
          // Filter for light devices only
          const lightDevices = getLightDevices(devices);

          if (lightDevices.length === 0) {
            console.log(chalk.yellow('No light devices found'));
            return;
          }

          const fetched = await fetchAllLightStates(
            controller,
            lightDevices,
            (bulk) => bulk,
            (device) => fetchColorConfig(device, controller)
          );

          let firstError: Error | undefined;
          for (const entry of fetched) {
            const displayName =
              entry.device.device_name || entry.device.name || entry.device.id || entry.device.node_id || 'Unknown';
            if (entry.kind === 'disconnected') {
              console.log(chalk.yellow(`⚠ ${displayName}: Disconnected (away)`));
            } else if (entry.kind === 'unreachable') {
              console.log(chalk.yellow(`⚠ ${displayName}: Unreachable (silent/cooling)`));
            } else if (entry.kind === 'error') {
              firstError ??= entry.error;
            } else {
              console.log(chalk.green(formatColorLine(displayName, entry.data)));
            }
          }
          if (firstError) {
            throw firstError;
          }
        }
      );
    }

    // Set mode (original logic)
    if (!colorStr) {
      console.error(chalk.red("error: missing required argument 'color'"));
      process.exit(1);
    }

    const color = colorStr;
    let intensity: number | undefined;
    if (options.intensity) {
      intensity = parseInt(options.intensity as string, 10);
      if (Number.isNaN(intensity) || intensity < 0 || intensity > 100) {
        console.error(chalk.red('Intensity must be a number between 0 and 100'));
        process.exit(1);
      }
      intensity = intensity * 10;
    }

    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: 'set color',
        onSuccess: (device: Device) => {
          const displayName = device.device_name || device.name || device.id || device.node_id || 'Unknown';
          let msg = `✓ ${displayName} color set to ${color}`;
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
