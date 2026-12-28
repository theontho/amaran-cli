import chalk from 'chalk';
import type { Command } from 'commander';
import { VALIDATION_RANGES } from '../../deviceControl/constants.js';
import type { CommandDeps, CommandOptions, Device, LightController } from '../../deviceControl/types.js';
import {
  addStandardOptions,
  commandCallbackPromise,
  commandCallbackResult,
  deviceDisplayName,
  fetchAllLightStates,
  getAppliedNumber,
  getLightDevicesOrReport,
  parseIntensityOptionOrExit,
  parseNumberInRangeOrExit,
  runDeviceAction,
} from '../cmdUtils.js';

function formatCctLine(displayName: string, data: unknown): string {
  // Handle potential nesting: { data: { data: 1700 } } or { data: { cct: 1700 } }
  let state = data;
  if (state && typeof state === 'object' && 'data' in state) {
    const innerData = (state as { data: unknown }).data;
    // If nested data is just a number, that's our CCT
    if (typeof innerData === 'number') {
      state = { cct: innerData };
    } else {
      state = innerData;
    }
  }

  // biome-ignore lint/suspicious/noExplicitAny: Data from server is dynamic
  const s = state as any;
  // Some servers return the value directly or in a 'cct' property
  const cctValue = typeof state === 'number' ? state : s?.cct;

  let output = `✓ ${displayName}: ${cctValue || 'unknown'}K`;
  if (s?.intensity !== undefined) {
    output += ` at ${s.intensity / 10}% intensity`;
  }
  return output;
}

export function registerCct(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  addStandardOptions(
    program
      .command('cct [temperature] [device]')
      .usage('[temperature] [device] [options]')
      .description(
        `Set or get color temperature in Kelvin (${VALIDATION_RANGES.cct.min}-${VALIDATION_RANGES.cct.max}). Omit device or use "all" for all lights.`
      )
  )
    .option(
      '-i, --intensity <value>',
      `Also set intensity (${VALIDATION_RANGES.intensity.min}-${VALIDATION_RANGES.intensity.max})`
    )
    .option('-g, --get', 'Get current CCT and intensity instead of setting')
    .option('--relative', 'Apply a signed Kelvin change within each fixture range (requires CCT mode)')
    .action(asyncCommand(handleCct(deps)));
}

function readCctState(data: unknown): { cct?: number; intensity?: number } {
  let state = data;
  if (state && typeof state === 'object' && 'data' in state) {
    state = (state as { data: unknown }).data;
  }
  if (typeof state === 'number') return { cct: state };
  if (state && typeof state === 'object') {
    const record = state as Record<string, unknown>;
    return {
      cct: typeof record.cct === 'number' && Number.isFinite(record.cct) ? record.cct : undefined,
      intensity:
        typeof record.intensity === 'number' && Number.isFinite(record.intensity) ? record.intensity : undefined,
    };
  }
  return {};
}

async function printDeviceCct(device: Device, controller: LightController): Promise<void> {
  const nodeId = device.node_id;
  if (!nodeId) return;

  await new Promise<void>((resolve, reject) => {
    try {
      controller.getCCT(nodeId, (success, message, data) => {
        const displayName = deviceDisplayName(device);
        if (!success) {
          process.exitCode = 1;
          console.error(chalk.red(`✗ ${displayName}: Failed to get CCT: ${message}`));
          resolve();
          return;
        }

        const { cct, intensity } = readCctState(data);
        let output = `✓ ${displayName}: ${cct ?? 'unknown'}K`;
        if (intensity !== undefined) {
          output += ` at ${intensity / 10}% intensity`;
        }
        console.log(chalk.green(output));
        resolve();
      });
    } catch (error) {
      reject(error);
    }
  });
}

function handleCct(deps: CommandDeps) {
  return async (tempStr: string | undefined, deviceQuery: string | undefined, options: CommandOptions) => {
    if (options.get) {
      const targetDevice = deviceQuery ?? tempStr;

      return runDeviceAction(
        {
          deps,
          options,
          deviceQuery: targetDevice,
          actionName: 'get temperature',
        },
        (device, controller) => printDeviceCct(device, controller),
        async (controller) => {
          const lightDevices = getLightDevicesOrReport(controller);
          if (!lightDevices) return;

          const fetched = await fetchAllLightStates(
            controller,
            lightDevices,
            (bulk) => bulk,
            (device) => commandCallbackResult((cb) => controller.getCCT(device.node_id, cb))
          );

          for (const entry of fetched) {
            const displayName = deviceDisplayName(entry.device);
            if (entry.kind === 'disconnected') {
              console.log(chalk.yellow(`⚠ ${displayName}: Disconnected (away)`));
            } else if (entry.kind === 'unreachable') {
              console.log(chalk.yellow(`⚠ ${displayName}: Unreachable (silent/cooling)`));
            } else if (entry.kind === 'error') {
              process.exitCode = 1;
              console.error(chalk.red(`✗ ${displayName}: Failed to get CCT: ${entry.error.message}`));
            } else {
              console.log(chalk.green(formatCctLine(displayName, entry.data)));
            }
          }
        }
      );
    }

    if (tempStr === undefined || tempStr === '') {
      console.error(chalk.red('Error: temperature is required unless using --get'));
      process.exit(1);
    }

    const minCct = options.relative ? -7500 : VALIDATION_RANGES.cct.min;
    const maxCct = options.relative ? 7500 : VALIDATION_RANGES.cct.max;
    const cctErr = options.relative
      ? 'Relative CCT must be between -7500K and 7500K'
      : `Temperature must be between ${VALIDATION_RANGES.cct.min}K and ${VALIDATION_RANGES.cct.max}K`;
    const temperature = parseNumberInRangeOrExit(tempStr, minCct, maxCct, cctErr);
    const intensity = parseIntensityOptionOrExit(options.intensity);

    let appliedTemperature = temperature;
    let appliedIntensity = intensity;
    let observedTemperature = false;
    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: 'set temperature',
        onSuccess: (device: Device) => {
          const displayName = deviceDisplayName(device);
          let msg = options.relative
            ? `✓ ${displayName} temperature adjusted${observedTemperature ? ` to ${appliedTemperature}K` : ''} (relative request ${temperature}K)`
            : `✓ ${displayName} temperature set to ${appliedTemperature}K`;
          if (!options.relative && appliedTemperature !== temperature) msg += ` (rounded from ${temperature}K)`;
          if (intensity !== undefined) {
            msg += ` at ${(appliedIntensity ?? intensity) / 10}% intensity`;
          }
          return msg;
        },
      },
      (device, controller) => {
        return commandCallbackPromise((callback) => {
          const apply = options.relative
            ? controller.incrementCCT.bind(controller)
            : controller.setCCT.bind(controller);
          apply(device.node_id as string, temperature, intensity, (success, message, data) => {
            if (success && device.backend === 'ble' && data && typeof data === 'object') {
              const cct = getAppliedNumber(data, 'cct');
              if (cct !== undefined) {
                appliedTemperature = cct;
                observedTemperature = true;
              }
              appliedIntensity = getAppliedNumber(data, 'intensity') ?? appliedIntensity;
            }
            callback(success, message, data);
          });
        });
      },
      async (controller) => {
        const apply = options.relative
          ? controller.incrementCCTForAllLights.bind(controller)
          : controller.setCCTAndIntensityForAllLights.bind(controller);
        await apply(temperature, intensity, (success, message) => {
          if (!success) {
            process.exitCode = 1;
            console.error(`✗ Failed to set temperature: ${message}`);
          }
        });
      }
    );
  };
}

export default registerCct;
