import chalk from 'chalk';
import type { Command } from 'commander';
import { getConfigPath, getConfigReadPath } from '../../config.js';
import { CURVE_HELP_TEXT } from '../../daylightSimulation/constants.js';
import { formatCoordinate } from '../../daylightSimulation/privacyUtil.js';
import type { CommandDeps, Config } from '../../deviceControl/types.js';
import { parseBooleanString, parseStrictInteger, parseStrictNumber } from '../parseUtils.js';

interface ConfigOptions {
  backend?: string;
  url?: string;
  bleUrl?: string;
  bleApiKey?: string;
  clientId?: string;
  debug?: string;
  lat?: string;
  lon?: string;
  cctMin?: string;
  cctMax?: string;
  intensityMin?: string;
  intensityMax?: string;
  circadianServiceMax?: string[];
  circadianRunner?: string;
  circadianInterval?: string;
  defaultCurve?: string;
  autoStartApp?: string;
  maxLux?: string;
  weather?: string;
  privacyOff: boolean;
  show?: boolean;
  json?: boolean;
}

export default function registerConfig(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  program
    .command('config')
    .description('Configure light backend and other settings')
    .option('-b, --backend <backend>', 'Default backend: ble or desktop; websocket is a desktop alias')
    .option('-u, --url <url>', 'WebSocket URL (default: ws://localhost:60124)')
    .option('--ble-url <url>', 'BLE HTTP daemon URL (default: http://localhost:2708)')
    .option('--ble-api-key <key>', 'BLE HTTP daemon API key')
    .option('-c, --client-id <id>', 'Client ID (default: amaran-cli)')
    .option('-d, --debug <boolean>', 'Enable debug mode')
    .option('--lat <latitude>', 'Default latitude for auto-cct (overrides geoip)')
    .option('--lon <longitude>', 'Default longitude for auto-cct (overrides geoip)')
    .option('--cct-min <kelvin>', 'Minimum CCT for auto-cct in Kelvin (default: 2000)')
    .option('--cct-max <kelvin>', 'Maximum CCT for auto-cct in Kelvin (default: 6500)')
    .option('--intensity-min <percent>', 'Minimum intensity for auto-cct in percent (default: 5)')
    .option('--intensity-max <percent>', 'Maximum intensity for auto-cct in percent (default: 100)')
    .option(
      '--circadian-service-max <key=percent...>',
      'Per-light auto-cct intensity caps (0-100%; 100 removes the cap)'
    )
    .option(
      '--circadian-runner <runner>',
      'Who runs auto-cct: "daemon" (inside the BLE daemon) or "service" (external launchd/systemd timer)'
    )
    .option('--circadian-interval <seconds>', 'Seconds between daemon circadian runs (10-86400, default: 60)')
    .option('--default-curve <curve>', CURVE_HELP_TEXT)
    .option(
      '--auto-start-app <boolean>',
      'Automatically start Amaran desktop app on connection failure (default: true)'
    )
    .option('--max-lux <value>', 'Maximum lux number or Kelvin map, e.g. 2700:8000,5600:10000')
    .option('--weather <boolean>', 'Enable automatic weather fetching for auto-cct (default: false)')
    .option('--privacy-off', 'Show full coordinates and sensitive data', false)
    .option('--show', 'Show current configuration')
    .option('--json', 'Print machine-readable JSON output (with --show)')
    .action(asyncCommand(handleConfig(deps)));
}

function handleConfig(deps: CommandDeps) {
  const { loadConfig, saveConfig } = deps;
  if (!loadConfig) {
    throw new Error('loadConfig dependency is required');
  }

  return async (options: ConfigOptions) => {
    const hasSetOptions =
      options.backend !== undefined ||
      options.url !== undefined ||
      options.bleUrl !== undefined ||
      options.bleApiKey !== undefined ||
      options.clientId !== undefined ||
      options.debug !== undefined ||
      options.lat !== undefined ||
      options.lon !== undefined ||
      options.cctMin !== undefined ||
      options.cctMax !== undefined ||
      options.intensityMin !== undefined ||
      options.intensityMax !== undefined ||
      options.circadianServiceMax !== undefined ||
      options.circadianRunner !== undefined ||
      options.circadianInterval !== undefined ||
      options.defaultCurve !== undefined ||
      options.autoStartApp !== undefined ||
      options.maxLux !== undefined ||
      options.weather !== undefined;

    if (options.show || !hasSetOptions) {
      const config = loadConfig() || {};
      const privacyOff = options.privacyOff === true;

      const displayConfig = { ...config };
      if (typeof displayConfig.latitude === 'number') {
        (displayConfig.latitude as unknown as string) = formatCoordinate(displayConfig.latitude, privacyOff);
      }
      if (typeof displayConfig.longitude === 'number') {
        (displayConfig.longitude as unknown as string) = formatCoordinate(displayConfig.longitude, privacyOff);
      }

      if (options.json) {
        console.log(JSON.stringify(displayConfig, null, 2));
        return;
      }

      const readPath = getConfigReadPath();
      console.log(chalk.blue('Current configuration:'));
      console.log(chalk.gray(`Config path: ${readPath ?? getConfigPath()}`));
      if (readPath && readPath !== getConfigPath() && Object.keys(config).length > 0) {
        console.log(chalk.gray(`Run any config update to migrate this file to ${getConfigPath()}.`));
      }

      console.log(JSON.stringify(displayConfig, null, 2));
      return;
    }

    const config: Config = loadConfig() || {};
    const changes: string[] = [];

    if (options.backend !== undefined) {
      const backend = options.backend.trim().toLowerCase();
      if (backend !== 'ble' && backend !== 'desktop' && backend !== 'websocket') {
        console.error(chalk.red('Backend must be "ble" or "desktop" ("websocket" remains an alias)'));
        process.exit(1);
      }
      config.backend = backend;
      changes.push(`Backend: ${backend}`);
    }
    if (options.url) {
      config.wsUrl = options.url;
      changes.push(`WebSocket URL: ${options.url}`);
    }
    if (options.bleUrl) {
      config.bleUrl = options.bleUrl;
      changes.push(`BLE HTTP URL: ${options.bleUrl}`);
    }
    if (options.bleApiKey !== undefined) {
      config.bleApiKey = options.bleApiKey;
      changes.push('BLE HTTP API key: configured');
    }
    if (options.clientId) {
      config.clientId = options.clientId;
      changes.push(`Client ID: ${options.clientId}`);
    }
    if (options.debug !== undefined) {
      const value = options.debug;
      if (typeof value === 'boolean') {
        config.debug = value;
      } else {
        try {
          config.debug = parseBooleanString(value, 'debug');
        } catch (error) {
          console.error(chalk.red((error as Error).message));
          process.exit(1);
        }
      }
      changes.push(`Debug mode: ${config.debug ? 'enabled' : 'disabled'}`);
    }
    if (options.lat !== undefined) {
      let lat: number;
      try {
        lat = parseStrictNumber(options.lat, 'Latitude');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
      if (Number.isNaN(lat) || lat < -90 || lat > 90) {
        console.error(chalk.red('Latitude must be between -90 and 90'));
        process.exit(1);
      }
      config.latitude = lat;
      changes.push(`Latitude: ${lat}`);
    }
    if (options.lon !== undefined) {
      let lon: number;
      try {
        lon = parseStrictNumber(options.lon, 'Longitude');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
      if (Number.isNaN(lon) || lon < -180 || lon > 180) {
        console.error(chalk.red('Longitude must be between -180 and 180'));
        process.exit(1);
      }
      config.longitude = lon;
      changes.push(`Longitude: ${lon}`);
    }

    // Bounds validation helpers
    const clamp = (v: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, v));
    if (options.cctMin !== undefined) {
      let k: number;
      try {
        k = parseStrictInteger(options.cctMin, 'cct-min');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
      config.cctMin = clamp(k, 1000, 20000);
      changes.push(`CCT minimum: ${config.cctMin}K`);
    }
    if (options.cctMax !== undefined) {
      let k: number;
      try {
        k = parseStrictInteger(options.cctMax, 'cct-max');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
      config.cctMax = clamp(k, 1000, 20000);
      changes.push(`CCT maximum: ${config.cctMax}K`);
    }
    if (options.intensityMin !== undefined) {
      let p: number;
      try {
        p = parseStrictNumber(options.intensityMin, 'intensity-min');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
      config.intensityMin = clamp(p, 0, 100);
      changes.push(`Intensity minimum: ${config.intensityMin}%`);
    }
    if (options.intensityMax !== undefined) {
      let p: number;
      try {
        p = parseStrictNumber(options.intensityMax, 'intensity-max');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
      config.intensityMax = clamp(p, 0, 100);
      changes.push(`Intensity maximum: ${config.intensityMax}%`);
    }

    if (options.circadianServiceMax !== undefined) {
      const limits = { ...config.circadianMaxByLight };
      for (const entry of options.circadianServiceMax) {
        const match = /^([^=\s]+)=(.+)$/.exec(entry);
        if (!match) throw new Error('Circadian service max must use key=percent, e.g. desk=25');
        const percent = parseStrictInteger(match[2], 'Circadian service max');
        if (percent < 0 || percent > 100) throw new Error('Circadian service max must be between 0 and 100');
        limits[match[1]] = percent;
        changes.push(`Circadian service max (${match[1]}): ${percent}%`);
      }
      config.circadianMaxByLight = limits;
    }

    if (options.circadianRunner !== undefined) {
      const runner = options.circadianRunner.trim().toLowerCase();
      if (runner === 'daemon') {
        config.circadianDaemon = { ...config.circadianDaemon, enabled: true };
        changes.push('Circadian runner: BLE daemon');
        changes.push(
          'Stop the external circadian timer so lights are not updated twice (e.g. `amaran-cli service uninstall` ' +
            'or `systemctl --user disable --now amaran-circadian.timer`). A running daemon picks this up within 30s.'
        );
      } else if (runner === 'service') {
        config.circadianDaemon = undefined;
        changes.push('Circadian runner: external service (launchd/systemd timer)');
      } else {
        console.error(chalk.red('Circadian runner must be "daemon" or "service"'));
        process.exit(1);
      }
    }

    if (options.circadianInterval !== undefined) {
      if (!config.circadianDaemon) {
        console.error(
          chalk.red('--circadian-interval applies to the daemon runner; set --circadian-runner daemon first')
        );
        process.exit(1);
      }
      const seconds = parseStrictInteger(options.circadianInterval, 'circadian-interval');
      if (seconds < 10 || seconds > 86400) {
        console.error(chalk.red('Circadian interval must be between 10 and 86400 seconds'));
        process.exit(1);
      }
      config.circadianDaemon = { ...config.circadianDaemon, intervalSeconds: seconds };
      changes.push(`Circadian interval: ${seconds}s`);
    }

    // Handle default curve option
    if (options.defaultCurve !== undefined) {
      // dynamic import for ESM
      const { parseCurveType } = await import('../../daylightSimulation/cctUtil.js');
      try {
        parseCurveType(options.defaultCurve);
        config.defaultCurve = options.defaultCurve;
        changes.push(`Default curve: ${config.defaultCurve}`);
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
    }

    // Handle auto-start-app option
    if (options.autoStartApp !== undefined) {
      const value = options.autoStartApp;
      if (typeof value === 'boolean') {
        config.autoStartApp = value;
      } else {
        try {
          config.autoStartApp = parseBooleanString(value, 'auto-start-app');
        } catch (error) {
          console.error(chalk.red((error as Error).message));
          process.exit(1);
        }
      }
      changes.push(`Auto-start app: ${config.autoStartApp ? 'enabled' : 'disabled'}`);
    }

    // Handle max-lux option
    if (options.maxLux !== undefined) {
      let valid = false;
      const luxVal = options.maxLux;

      // Try as simple number
      let luxNum: number;
      try {
        luxNum = parseStrictNumber(luxVal, 'max-lux');
      } catch (_error) {
        luxNum = Number.NaN;
      }
      if (!Number.isNaN(luxNum) && luxNum > 0 && !luxVal.includes(':')) {
        config.maxLux = luxNum;
        changes.push(`Max Lux: ${luxNum}`);
        valid = true;
      } else {
        // Try as map
        const { parseMaxLuxMap } = await import('../../daylightSimulation/mathUtil.js');
        const map = parseMaxLuxMap(luxVal);
        if (map) {
          config.maxLux = map;
          changes.push(`Max Lux Map: ${JSON.stringify(map)}`);
          valid = true;
        }
      }

      if (!valid) {
        console.error(chalk.red('max-lux must be a positive number OR a map string like "2700:8000,5600:10000"'));
        process.exit(1);
      }
    }

    // Handle weather option
    if (options.weather !== undefined) {
      const value = options.weather;
      if (typeof value === 'boolean') {
        config.weather = value;
      } else {
        try {
          config.weather = parseBooleanString(value as string, 'weather');
        } catch (error) {
          console.error(chalk.red((error as Error).message));
          process.exit(1);
        }
      }
      changes.push(`Default weather enabled: ${config.weather ? 'enabled' : 'disabled'}`);
    }

    // Ensure logical ordering if both sides provided
    if (
      config.cctMin !== undefined &&
      config.cctMax !== undefined &&
      config.cctMin !== null &&
      config.cctMax !== null &&
      config.cctMin > config.cctMax
    ) {
      console.error(chalk.red('cct-min must be <= cct-max'));
      process.exit(1);
    }
    if (
      config.intensityMin !== undefined &&
      config.intensityMin !== null &&
      config.intensityMax !== undefined &&
      config.intensityMax !== null &&
      config.intensityMin > config.intensityMax
    ) {
      console.error(chalk.red('intensity-min must be <= intensity-max'));
      process.exit(1);
    }

    if (typeof saveConfig === 'function') {
      saveConfig(config, changes);
    } else {
      throw new Error('saveConfig dependency is required');
    }
  };
}
