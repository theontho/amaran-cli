import chalk from 'chalk';
import type { Command } from 'commander';
import { EXTERNAL_FETCH_TIMEOUT_MS } from '../../daylightSimulation/constants.js';
import type { CommandDeps } from '../../deviceControl/types.js';
import { parseStrictNumber } from '../parseUtils.js';

export function registerWeather(program: Command, deps: CommandDeps) {
  const { asyncCommand } = deps;

  program
    .command('weather')
    .description('Get current weather for location and its effect on lighting')
    .option('-y, --lat <latitude>', 'Manual latitude (-90 to 90)')
    .option('-x, --lon <longitude>', 'Manual longitude (-180 to 180)')
    .option('-i, --ip <ip>', 'Override IP address for geoip lookup')
    .option('--privacy-off', 'Show full IP address and precise coordinates', false)
    .option('-d, --debug', 'Enable debug mode')
    .option('--json', 'Print machine-readable JSON output')
    .action(asyncCommand(handleWeather(deps)));
}

function handleWeather(deps: CommandDeps) {
  const { loadConfig } = deps;

  return async (options: {
    lat?: string;
    lon?: string;
    ip?: string;
    debug?: boolean;
    privacyOff: boolean;
    json?: boolean;
  }) => {
    const { privacyOff } = options;
    const geoipUtil = await import('../../daylightSimulation/geoipUtil.js');
    const { getWeatherData, isOpenMeteoResponse } = await import('../../daylightSimulation/weatherUtil.js');
    const { formatLocation } = await import('../../daylightSimulation/privacyUtil.js');

    let lat: number | undefined;
    let lon: number | undefined;
    let source = '';

    // 1. Check CLI options
    if (options.lat !== undefined && options.lon !== undefined) {
      try {
        lat = parseStrictNumber(options.lat, 'Latitude');
        lon = parseStrictNumber(options.lon, 'Longitude');
      } catch (error) {
        console.error(chalk.red((error as Error).message));
        process.exit(1);
      }
      if (lat < -90 || lat > 90) {
        console.error(chalk.red('Latitude must be between -90 and 90'));
        process.exit(1);
      }
      if (lon < -180 || lon > 180) {
        console.error(chalk.red('Longitude must be between -180 and 180'));
        process.exit(1);
      }
      source = 'manual';
    }
    // 2. Check config
    else if (loadConfig) {
      const config = loadConfig();
      if (typeof config?.latitude === 'number' && typeof config?.longitude === 'number') {
        lat = config.latitude;
        lon = config.longitude;
        source = 'config';
      }
    }

    // 3. Check GeoIP
    if (lat === undefined || lon === undefined) {
      const lookupFn = Object.hasOwn(geoipUtil, 'lookupLocationFromIP') ? geoipUtil.lookupLocationFromIP : undefined;
      if (typeof lookupFn === 'function') {
        const location = await lookupFn(options.ip);
        if (location?.ll) {
          [lat, lon] = location.ll;
          source = `geoip (${options.ip || location.ip || 'auto'})`;
        }
      } else {
        let ip = options.ip;
        if (!ip) {
          try {
            const res = await fetch('https://api.ipify.org?format=json', {
              signal: AbortSignal.timeout(EXTERNAL_FETCH_TIMEOUT_MS),
            });
            const data = await res.json();
            ip = data.ip;
          } catch (_err) {
            ip = '127.0.0.1';
          }
        }
        const location = geoipUtil.getLocationFromIP(ip);
        if (location?.ll) {
          [lat, lon] = location.ll;
          source = `geoip (${ip})`;
        }
      }
    }

    if (lat === undefined || lon === undefined) {
      console.error(chalk.red('Could not determine location. Use --lat and --lon or configure defaults.'));
      process.exit(1);
    }

    const weather = await getWeatherData(lat, lon, new Date(), options.debug);
    const wttrCurrent =
      weather.raw && !isOpenMeteoResponse(weather.raw) ? weather.raw.current_condition?.[0] : undefined;
    const description = weather.description || wttrCurrent?.weatherDesc?.[0]?.value;
    const tempC = weather.temp_C || wttrCurrent?.temp_C;

    if (options.json) {
      console.log(
        JSON.stringify(
          {
            location: formatLocation(lat, lon, source, privacyOff),
            source: weather.source,
            description: description ?? null,
            tempC: tempC ?? null,
            effectiveTime: weather.effectiveTime ?? null,
            dataTimestamp: weather.dataTimestamp ?? null,
            cloudCover: weather.cloudCover ?? 0,
            precipitation: weather.precipitation ?? 'none',
          },
          null,
          2
        )
      );
      return;
    }

    console.log(chalk.blue(`Weather for ${formatLocation(lat, lon, source, privacyOff)}`));
    if (description || tempC) {
      console.log(chalk.gray(`  Current: ${description || 'Unknown'}, ${tempC || '?'}°C`));
    }

    const now = new Date();
    console.log(chalk.gray(`  Current Time: ${now.toLocaleTimeString()}`));

    const sourceDesc =
      weather.source === 'api'
        ? weather.raw && isOpenMeteoResponse(weather.raw)
          ? 'Open-Meteo API (Current Condition)'
          : 'wttr.in API (Current Condition)'
        : weather.source === 'forecast'
          ? 'Hourly Forecast (Cache)'
          : 'Cache (Current Condition)';
    console.log(chalk.gray(`  Source: ${sourceDesc}`));

    if (weather.effectiveTime) {
      const timeInfo = [weather.effectiveTime];
      if (weather.dataTimestamp) {
        const diffMs = now.getTime() - weather.dataTimestamp;
        const diffMins = Math.round(Math.abs(diffMs) / 60000);
        const relativeStr = diffMs >= 0 ? `${diffMins}m ago` : `in ${diffMins}m`;
        timeInfo.push(`(${relativeStr})`);
      }
      console.log(chalk.gray(`  Weather Time: ${timeInfo.join(' ')}`));
    }
    console.log(chalk.blue('  Lighting Parameters:'));
    console.log(chalk.gray(`    Cloud Cover: ${Math.round((weather.cloudCover ?? 0) * 100)}%`));
    console.log(chalk.gray(`    Precipitation: ${weather.precipitation ?? 'none'}`));

    if (options.debug && weather.raw) {
      const fullCurrent = isOpenMeteoResponse(weather.raw) ? weather.raw.current : weather.raw.current_condition[0];
      console.log(chalk.gray('  Full data:'), JSON.stringify(fullCurrent, null, 2));
    }
  };
}

export default registerWeather;
