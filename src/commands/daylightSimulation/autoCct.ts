import chalk from 'chalk';
import type { Command } from 'commander';
import { CURVE_HELP_TEXT, DEFAULT_CURVE } from '../../daylightSimulation/constants.js';
import type { CurrentCCTResult } from '../../daylightSimulation/currentCct.js';
import type { WeatherOptions } from '../../daylightSimulation/types.js';
import { commandThrottleDelayMs } from '../../deviceControl/constants.js';
import type { CommandDeps } from '../../deviceControl/types.js';
import { commandCallbackPromise, isLightDevice } from '../cmdUtils.js';
import { parseStrictNumber } from '../parseUtils.js';

export function registerAutoCct(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  program
    .command('auto-cct [device]')
    .usage('[device] [options]')
    .description('Set CCT for lights (or specific device) based on current location and time (geoip)')
    .option('-b, --backend <backend>', 'Light backend: ble (default) or desktop; websocket is an alias')
    .option('-u, --url <url>', 'Backend URL (BLE HTTP or Desktop WebSocket)')
    .option('-c, --client-id <id>', 'Client ID')
    .option('-d, --debug', 'Enable debug mode')
    .option('-i, --ip <ip>', 'Override IP address for geoip lookup')
    .option('-y, --lat <latitude>', 'Manual latitude (-90 to 90)')
    .option('-x, --lon <longitude>', 'Manual longitude (-180 to 180)')
    .option('-t, --time <time>', 'Manual time (ISO 8601 format, e.g., 2025-10-26T14:30:00)')
    .option('-C, --curve <curve>', CURVE_HELP_TEXT, DEFAULT_CURVE)
    .option('-L, --max-lux <value>', 'Max lux output for scaling intensity')
    .option('--cloud-cover <value>', 'Cloud cover (0-1), e.g. 0.5 for 50% clouds')
    .option('--precipitation <type>', 'Precipitation type: none, rain, snow, drizzle')
    .option('--weather', 'Automatically fetch weather from wttr.in and apply modifiers')
    .option('--privacy-off', 'Show full IP address and precise coordinates', false)
    .action(asyncCommand(handleAutoCct(deps)));
}

export function automaticCctForDevice(
  target: number,
  backend: unknown,
  minimum: number | undefined,
  maximum: number | undefined,
  config: { extendCctBelowNative?: boolean; extendCctAboveNative?: boolean }
): number {
  if (backend !== 'ble') return Math.min(maximum ?? target, Math.max(minimum ?? target, target));
  if (minimum !== undefined && target < minimum && config.extendCctBelowNative === false) return minimum;
  if (maximum !== undefined && target > maximum && config.extendCctAboveNative === false) return maximum;
  return target;
}

function handleAutoCct(deps: CommandDeps) {
  const { createController, loadConfig, findDevice } = deps;

  return async (deviceQuery: string | undefined, optionsRaw: Record<string, unknown>) => {
    const options = optionsRaw as {
      url?: string;
      backend?: 'ble' | 'desktop' | 'websocket';
      clientId?: string;
      debug?: boolean;
      ip?: string;
      lat?: string;
      lon?: string;
      time?: string;
      curve?: string;
      maxLux?: string;
      cloudCover?: string;
      precipitation?: string;
      weather?: boolean;
      privacyOff: boolean;
    };
    let lat: number | undefined;
    let lon: number | undefined;
    let time = new Date();

    if (options.time) {
      time = new Date(options.time);
      if (Number.isNaN(time.getTime())) {
        console.error(chalk.red('Invalid time format. Use ISO 8601 format (e.g., 2025-10-26T14:30:00)'));
        process.exit(1);
      }
    }

    if (options.lat !== undefined) {
      try {
        lat = parseStrictNumber(options.lat, 'Latitude');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
    }
    if (options.lon !== undefined) {
      try {
        lon = parseStrictNumber(options.lon, 'Longitude');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
    }

    const [{ calculateCurrentCCT }, { formatLocation }] = await Promise.all([
      import('../../daylightSimulation/currentCct.js'),
      import('../../daylightSimulation/privacyUtil.js'),
    ]);

    let calculation: CurrentCCTResult;
    try {
      calculation = await calculateCurrentCCT(
        {
          lat,
          lon,
          ip: options.ip,
          time,
          curve: options.curve,
          maxLux: options.maxLux,
          cloudCover: options.cloudCover,
          precipitation: options.precipitation as WeatherOptions['precipitation'] | undefined,
          weather: options.weather,
          debug: options.debug,
        },
        { loadConfig }
      );
    } catch (error) {
      console.error(chalk.red((error as Error).message));
      process.exit(1);
    }

    for (const warning of calculation.warnings) {
      console.warn(chalk.yellow(warning));
    }

    if (options.debug && calculation.weatherSource === 'auto' && calculation.weatherOptions) {
      console.log(
        chalk.gray(
          `  Auto-weather: cloudCover=${calculation.weatherOptions.cloudCover}, precipitation=${calculation.weatherOptions.precipitation} (from ${calculation.weatherDataSource})`
        )
      );
    }

    const controller = await createController(options.url, options.clientId, options.debug, options.backend);
    const { result, percent } = calculation;
    const config = loadConfig?.() ?? {};

    console.log(chalk.blue(`Setting CCT to ${result.cct}K at ${percent}% for active lights`));
    console.log(
      chalk.gray(
        `  Location: ${formatLocation(calculation.lat, calculation.lon, calculation.source, options.privacyOff)}`
      )
    );
    const formattedDate = time.toLocaleDateString(undefined, {
      weekday: 'long',
      year: 'numeric',
      month: 'long',
      day: 'numeric',
    });
    const formattedTime = time.toLocaleTimeString(undefined, {
      hour: '2-digit',
      minute: '2-digit',
      second: '2-digit',
    });
    console.log(chalk.gray(`  Time: ${formattedDate}, ${formattedTime}`));
    console.log(chalk.gray(`  Curve: ${calculation.curveType.toLowerCase()}`));
    console.log(chalk.gray(`  Mode: ${calculation.modeDescription}`));
    if (calculation.effectiveMaxLux !== undefined && result.lightOutput !== undefined) {
      const originalLux = Math.round(calculation.originalResult?.lightOutput || 0);
      console.log(chalk.gray(`  Target Output: ${Math.round(result.lightOutput)} lux (original: ${originalLux} lux)`));
    }
    if (options.cloudCover || options.precipitation) {
      const weatherInfo = [];
      if (options.cloudCover) weatherInfo.push(`Clouds: ${options.cloudCover}`);
      if (options.precipitation) weatherInfo.push(`Precip: ${options.precipitation}`);
      console.log(chalk.gray(`  Weather: ${weatherInfo.join(', ')}`));
    } else if (calculation.weatherSource === 'auto' && calculation.weatherOptions) {
      const weatherInfo = [];
      if (calculation.weatherOptions.cloudCover !== undefined) {
        weatherInfo.push(`Clouds: ${calculation.weatherOptions.cloudCover}`);
      }
      if (calculation.weatherOptions.precipitation) {
        weatherInfo.push(`Precip: ${calculation.weatherOptions.precipitation}`);
      }
      console.log(chalk.gray(`  Weather (Auto): ${weatherInfo.join(', ')}`));
    }

    let candidateDevices: unknown[] = [];
    if (deviceQuery && deviceQuery.toLowerCase() !== 'all') {
      const device = findDevice(controller, deviceQuery);
      if (!device) {
        console.error(chalk.red(`Device "${deviceQuery}" not found`));
        await controller.disconnect();
        process.exit(1);
      }
      candidateDevices = [device];
    } else {
      candidateDevices = controller.getDevices?.() ?? [];
    }

    type LightDevice = {
      node_id: string;
      device_name?: string;
      name?: string;
      id?: string;
      [key: string]: unknown;
    };

    const lightDevices = candidateDevices.filter((device): device is LightDevice =>
      isLightDevice(device as LightDevice)
    );

    if (lightDevices.length === 0) {
      console.log(chalk.yellow('No light devices found; skipping auto CCT update.'));
      await controller.disconnect();
      return;
    }

    const waitMs = commandThrottleDelayMs();
    const offDevices: LightDevice[] = [];
    const disconnectedDevices: LightDevice[] = [];
    const activeDevices: LightDevice[] = [];

    const hasSleep = (o: unknown): o is { sleep: unknown } =>
      typeof o === 'object' && o !== null && 'sleep' in (o as Record<string, unknown>);

    const getSleepStatus = async (nodeId: string): Promise<boolean | undefined> => {
      return new Promise((resolve) => {
        let settled = false;
        const onReply = (success: boolean, _message: string, data?: unknown) => {
          if (settled) return;
          settled = true;
          clearTimeout(timeout);
          if (!success) {
            resolve(undefined);
            return;
          }
          // Normalize various possible representations of sleep state
          if (data) {
            if (hasSleep(data)) {
              const v = (data as { sleep: unknown }).sleep;
              if (typeof v === 'boolean') {
                resolve(v);
                return;
              }
              if (typeof v === 'number') {
                resolve(v !== 0);
                return;
              }
              if (typeof v === 'string') {
                const s = v.trim().toLowerCase();
                resolve(s === 'true' || s === '1' || s === 'on' || s === 'sleep');
                return;
              }
            }
            const inner = (data as { data?: unknown }).data;
            if (typeof inner === 'boolean') {
              resolve(inner);
              return;
            }
            if (typeof inner === 'number') {
              resolve(inner !== 0);
              return;
            }
            if (typeof inner === 'string') {
              const s = inner.trim().toLowerCase();
              resolve(s === 'true' || s === '1' || s === 'on' || s === 'sleep');
              return;
            }
            if (hasSleep(inner)) {
              const v = (inner as { sleep: unknown }).sleep;
              if (typeof v === 'boolean') {
                resolve(v);
                return;
              }
              if (typeof v === 'number') {
                resolve(v !== 0);
                return;
              }
              if (typeof v === 'string') {
                const s = v.trim().toLowerCase();
                resolve(s === 'true' || s === '1' || s === 'on' || s === 'sleep');
                return;
              }
            }
          }
          resolve(undefined);
        };
        const timeout = setTimeout(() => {
          if (!settled) {
            settled = true;
            controller.cancelCommandCallback?.(onReply);
            resolve(undefined);
          }
        }, 3000);

        controller.getLightSleepStatus?.(nodeId, onReply);
      });
    };

    const sleepChecks = await Promise.all(
      lightDevices.map(async (device) => {
        if (device.backend === 'ble') {
          const isDisconnected = device.disconnected === true;
          return { device, active: !isDisconnected, disconnected: isDisconnected };
        }
        const sleep = await getSleepStatus(device.node_id as string);
        return { device, active: sleep === false, disconnected: false };
      })
    );
    for (const { device, active, disconnected } of sleepChecks) {
      if (disconnected) {
        disconnectedDevices.push(device);
      } else if (active) {
        activeDevices.push(device);
      } else {
        offDevices.push(device);
      }
    }

    if (activeDevices.length === 0) {
      if (disconnectedDevices.length > 0 && offDevices.length === 0) {
        console.log(chalk.yellow('All discovered lights are disconnected; nothing to update.'));
      } else {
        console.log(chalk.yellow('All discovered lights are off; nothing to update.'));
      }
      if (offDevices.length > 0) {
        console.log(chalk.gray(`  Skipped ${offDevices.length} light(s) to avoid turning them on.`));
      }
      if (disconnectedDevices.length > 0) {
        console.log(chalk.gray(`  Skipped ${disconnectedDevices.length} disconnected light(s).`));
      }
      await controller.disconnect();
      return;
    }

    const skippedParts: string[] = [];
    if (offDevices.length) skippedParts.push(`skipped ${offDevices.length} off light(s)`);
    if (disconnectedDevices.length) skippedParts.push(`skipped ${disconnectedDevices.length} disconnected light(s)`);
    console.log(
      chalk.gray(
        `  Updating ${activeDevices.length} light(s)${skippedParts.length ? `, ${skippedParts.join(', ')}` : ''}`
      )
    );

    const planned = activeDevices.map((device) => {
      const displayName =
        typeof device.device_name === 'string'
          ? device.device_name
          : typeof device.name === 'string'
            ? device.name
            : typeof device.id === 'string'
              ? device.id
              : device.node_id;
      const capabilities =
        device.capabilities && typeof device.capabilities === 'object'
          ? (device.capabilities as Record<string, unknown>)
          : undefined;
      const minimumCct =
        typeof capabilities?.cct_min === 'number' && Number.isFinite(capabilities.cct_min)
          ? capabilities.cct_min
          : undefined;
      const maximumCct =
        typeof capabilities?.cct_max === 'number' && Number.isFinite(capabilities.cct_max)
          ? capabilities.cct_max
          : undefined;
      const deviceCct = automaticCctForDevice(result.cct, device.backend, minimumCct, maximumCct, config);
      const devicePercent = Math.min(percent, config.circadianMaxByLight?.[device.node_id] ?? 100);
      return { device, displayName, deviceCct, devicePercent };
    });

    const allBle = planned.every((entry) => entry.device.backend === 'ble');
    const batchResults =
      allBle && planned.length > 1 && controller.applyAutomaticCctBatch
        ? await controller.applyAutomaticCctBatch(
            planned.map((entry) => ({
              key: entry.device.node_id,
              cct: entry.deviceCct,
              intensity: entry.devicePercent * 10,
            }))
          )
        : null;

    if (batchResults) {
      for (const { device, displayName, deviceCct, devicePercent } of planned) {
        console.log(`  Setting ${displayName} (${device.node_id}) to ${deviceCct}K at ${devicePercent}%`);
        const entry = batchResults[device.node_id];
        if (!entry || !entry.ok) {
          await controller.disconnect();
          throw new Error(entry?.message || `Automatic CCT failed for ${displayName}`);
        }
        if (entry.data && typeof entry.data === 'object' && 'skipped' in entry.data && entry.data.skipped === true) {
          console.log(chalk.gray(`  ${displayName}: ${entry.message}`));
        }
      }
      await controller.disconnect();
      return;
    }

    for (let i = 0; i < planned.length; i++) {
      const { device, displayName, deviceCct, devicePercent } = planned[i];

      console.log(`  Setting ${displayName} (${device.node_id}) to ${deviceCct}K at ${devicePercent}%`);
      const set = controller.setAutomaticCCT?.bind(controller) ?? controller.setCCT.bind(controller);
      await commandCallbackPromise((callback) =>
        set(device.node_id, deviceCct, devicePercent * 10, (ok, message, data) => {
          if (ok && data && typeof data === 'object' && 'skipped' in data && data.skipped === true)
            console.log(chalk.gray(`  ${displayName}: ${message}`));
          callback(ok, message, data);
        })
      );
      if (i < planned.length - 1 && device.backend !== 'ble' && waitMs > 0) {
        await new Promise((resolve) => setTimeout(resolve, waitMs));
      }
    }
    await controller.disconnect();
  };
}

export default registerAutoCct;
