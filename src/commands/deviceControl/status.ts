import chalk from 'chalk';
import type { Command } from 'commander';
import type { CommandDeps, CommandOptions, Device, NodeConfig } from '../../deviceControl/types.js';
import { addStandardOptions, getLightDevices, runDeviceAction } from '../cmdUtils.js';

export function registerStatus(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  addStandardOptions(
    program.command('status [device]').description('Get the current status of light(s). Omit device to show all.')
  ).action(asyncCommand(handleStatus(deps)));
}

function printDeviceStatus(device: Device, config: NodeConfig | undefined) {
  const displayName = device.device_name || device.name || device.id || device.node_id || 'Unknown';
  console.log(chalk.blue(`Status for ${displayName} (${device.node_id}):`));

  if (!config) {
    console.log(chalk.yellow('  No configuration data available.'));
    return;
  }
  if (config.member_states && typeof config.member_states === 'object') {
    for (const [key, value] of Object.entries(config.member_states)) {
      if (value && typeof value === 'object') printDeviceStatus({ node_id: key, name: key }, value as NodeConfig);
    }
    return;
  }

  // Basic State
  const sleep = config.sleep as boolean | undefined;
  // Sleep true = Off, Sleep false = On
  console.log(
    `  State: ${sleep === true ? chalk.red('Off') : sleep === false ? chalk.green('On') : chalk.gray('Unknown')}`
  );

  // Work Mode
  if (config.work_mode) {
    console.log(`  Mode: ${chalk.cyan(config.work_mode)}`);
  }

  // Intensity
  if (config.intensity !== undefined) {
    // API usually returns 0-1000 for 0-100.0%
    const intensity = (config.intensity as number) / 10;
    console.log(`  Intensity: ${intensity}%`);
  }

  // CCT
  if (config.cct !== undefined) {
    console.log(`  Temperature: ${config.cct}K`);
  }
  if (config.gm_support && typeof config.gm === 'number') {
    console.log(`  G/M: ${config.gm > 0 ? '+' : ''}${config.gm}`);
  }

  // HSI
  if (config.hue !== undefined && config.sat !== undefined) {
    console.log(`  HSI: Hue:${config.hue}° Sat:${config.sat}%`);
  }

  // RGB
  if (config.r !== undefined || config.g !== undefined || config.b !== undefined) {
    console.log(`  RGB: R:${config.r ?? 0} G:${config.g ?? 0} B:${config.b ?? 0}`);
  }

  // XY
  if (config.x !== undefined && config.y !== undefined) {
    console.log(`  XY: X:${config.x} Y:${config.y}`);
  }

  // Fan
  if (config.fan_mode !== undefined || config.fan_speed !== undefined) {
    let fanInfo = '  Fan:';
    if (config.fan_mode !== undefined) fanInfo += ` Mode:${config.fan_mode}`;
    if (config.fan_speed !== undefined) fanInfo += ` Speed:${config.fan_speed}`;
    console.log(fanInfo);
  }

  // Effects
  if (config.effect_type) {
    console.log(`  System Effect: ${config.effect_type}`);
  }
  if (config.effect_name && config.effect_name !== config.effect_type) {
    console.log(`  Custom Effect: ${config.effect_name}`);
  }
}

async function fetchDeviceStatus(
  device: Device,
  controller: Parameters<Parameters<typeof runDeviceAction>[1]>[1],
  options: CommandOptions,
  single: boolean
): Promise<Record<string, unknown>> {
  return new Promise((resolve, reject) => {
    const nodeId = device.node_id as string;
    controller.getNodeConfig(nodeId, async (success: boolean, message: string, data?: unknown) => {
      if (!success && device.backend === 'ble') {
        reject(new Error(message));
        return;
      }
      let config: Record<string, unknown> = {};

      if (success) {
        config =
          ((data as Record<string, unknown>)?.data as Record<string, unknown>) ||
          (data as Record<string, unknown>) ||
          {};
      } else if (single && options.debug) {
        console.log(chalk.gray(`getNodeConfig failed/incomplete for ${nodeId}, trying individual getters...`));
      }

      // BLE /lights/:id/state already returns the complete fixture state; skip redundant fallback reads.
      if (device.backend === 'ble' || (single && device.device_type === 'ble-group')) {
        resolve(config);
        return;
      }

      // Fallback: Fetch specific states if missing from Desktop config
      const promises: Promise<void>[] = [];

      // 1. Power State (Sleep)
      if (config.sleep === undefined) {
        promises.push(
          new Promise<void>((r) => {
            controller.getLightSleepStatus(nodeId, (ok, _msg, d) => {
              if (ok) {
                const inner = (d as Record<string, unknown>)?.data ?? d;
                const val = typeof inner === 'boolean' ? inner : (inner as Record<string, unknown>)?.sleep;
                if (val !== undefined) config.sleep = val;
              }
              r();
            });
          })
        );
      }

      // 2. CCT
      if (config.cct === undefined) {
        promises.push(
          new Promise<void>((r) => {
            controller.getCCT(nodeId, (ok, _msg, d) => {
              if (ok) {
                const inner = (d as Record<string, unknown>)?.data ?? d;
                const val = typeof inner === 'number' ? inner : (inner as Record<string, unknown>)?.cct;
                if (val !== undefined) config.cct = val;
              }
              r();
            });
          })
        );
      }

      // 3. Intensity
      const missingIntensity = single
        ? config.intensity === undefined && config.int === undefined && config.i === undefined
        : config.intensity === undefined;
      if (missingIntensity) {
        promises.push(
          new Promise<void>((r) => {
            controller.getIntensity(nodeId, (ok, _msg, d) => {
              if (ok) {
                const inner = (d as Record<string, unknown>)?.data ?? d;
                const val = typeof inner === 'number' ? inner : (inner as Record<string, unknown>)?.intensity;
                if (val !== undefined) config.intensity = val;
              }
              r();
            });
          })
        );
      }

      await Promise.all(promises);
      resolve(config);
    });
  });
}

function handleStatus(deps: CommandDeps) {
  return async (deviceQuery: string | undefined, options: CommandOptions) => {
    return runDeviceAction(
      {
        deps,
        options,
        deviceQuery,
        actionName: 'get status',
      },
      async (device: Device, controller) => {
        const config = await fetchDeviceStatus(device, controller, options, true);
        if (options.json) {
          console.log(JSON.stringify({ device, status: config }, null, 2));
        } else {
          printDeviceStatus(device, config as NodeConfig);
        }
      },
      async (controller) => {
        const devices = controller.getDevices();
        if (devices.length === 0) {
          if (options.json) console.log('[]');
          else console.log(chalk.yellow('No devices found.'));
          return;
        }

        // Filter for valid devices
        const lightDevices = getLightDevices(devices);

        if (lightDevices.length === 0) {
          if (options.json) console.log('[]');
          else console.log(chalk.yellow('No light devices found.'));
          return;
        }

        if (!options.json) {
          console.log(chalk.bold(`Fetching status for ${lightDevices.length} light(s)...`));
        }

        const targets = lightDevices.filter((device): device is Device & { node_id: string } =>
          Boolean(device.node_id)
        );
        const connectedTargets = targets.filter((device) => device.disconnected !== true);

        const bulkConfigs =
          connectedTargets.length > 0 && controller.getBulkNodeConfigs
            ? await controller.getBulkNodeConfigs(connectedTargets)
            : null;

        type StatusEntry =
          | { device: Device & { node_id: string }; kind: 'disconnected' }
          | { device: Device & { node_id: string }; kind: 'unreachable' }
          | { device: Device & { node_id: string }; kind: 'ok'; config: Record<string, unknown> }
          | { device: Device & { node_id: string }; kind: 'error'; error: Error };

        const readTarget = async (device: Device & { node_id: string }): Promise<StatusEntry> => {
          if (device.disconnected === true) {
            return { device, kind: 'disconnected' };
          }
          if (bulkConfigs !== null) {
            const bulk = bulkConfigs.get(device.node_id);
            return bulk ? { device, kind: 'ok', config: bulk } : { device, kind: 'unreachable' };
          }
          try {
            const config = await fetchDeviceStatus(device, controller, options, false);
            return { device, kind: 'ok', config };
          } catch (error) {
            const err = error instanceof Error ? error : new Error(String(error));
            return { device, kind: 'error', error: err };
          }
        };

        let fetched: StatusEntry[];
        if (bulkConfigs !== null || !connectedTargets.some((d) => d.backend === 'ble')) {
          fetched = await Promise.all(targets.map((device) => readTarget(device)));
        } else {
          // Serialize per-light fallback reads on BLE daemons without bulk status so large setups
          // cannot overflow the daemon's 16-entry command queue.
          fetched = [];
          for (const device of targets) {
            fetched.push(await readTarget(device));
          }
        }

        let firstError: Error | undefined;
        const jsonEntries: Array<{ device: Device; status: Record<string, unknown> }> = [];
        for (const entry of fetched) {
          if (entry.kind === 'disconnected') {
            if (options.json) {
              jsonEntries.push({ device: entry.device, status: { disconnected: true } });
            } else {
              const displayName =
                entry.device.device_name || entry.device.name || entry.device.id || entry.device.node_id;
              console.log(chalk.blue(`Status for ${displayName} (${entry.device.node_id}):`));
              console.log(`  State: ${chalk.yellow('Disconnected (away)')}`);
              console.log('');
            }
            continue;
          }
          if (entry.kind === 'unreachable') {
            if (options.json) {
              jsonEntries.push({ device: entry.device, status: { unreachable: true } });
            } else {
              const displayName =
                entry.device.device_name || entry.device.name || entry.device.id || entry.device.node_id;
              console.log(chalk.blue(`Status for ${displayName} (${entry.device.node_id}):`));
              console.log(`  State: ${chalk.yellow('Unreachable (silent/cooling)')}`);
              console.log('');
            }
            continue;
          }
          if (entry.kind === 'error') {
            firstError ??= entry.error;
            if (!options.json) {
              const displayName =
                entry.device.device_name || entry.device.name || entry.device.id || entry.device.node_id;
              console.error(chalk.red(`✗ Failed to get status for ${displayName}: ${entry.error.message}`));
            }
            continue;
          }
          if (options.json) {
            jsonEntries.push({ device: entry.device, status: entry.config });
          } else {
            printDeviceStatus(entry.device, entry.config as NodeConfig);
            console.log(''); // Newline between devices
          }
        }
        if (firstError) {
          throw firstError;
        }
        if (options.json) {
          console.log(JSON.stringify(jsonEntries, null, 2));
        }
      }
    );
  };
}

export default registerStatus;
