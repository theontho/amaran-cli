import { ERROR_MESSAGES, EXTERNAL_FETCH_TIMEOUT_MS, VALIDATION_RANGES } from './constants.js';
import { getLocationFromIP, type Location } from './geoipUtil.js';
import { parseStrictNumber } from './parseUtils.js';
import type { CircadianConfig } from './types.js';

export interface LocationInput {
  lat?: number | string;
  lon?: number | string;
  ip?: string;
}

export interface ResolveLocationDeps {
  loadConfig?: () => CircadianConfig | null;
  fetchJson?: (url: string) => Promise<unknown>;
  getLocationFromIP?: (ip?: string) => Location | null;
}

export function validateLocation(lat: number, lon: number): void {
  if (!Number.isFinite(lat) || lat < VALIDATION_RANGES.latitude.min || lat > VALIDATION_RANGES.latitude.max) {
    throw new Error(ERROR_MESSAGES.invalidLatitude);
  }
  if (!Number.isFinite(lon) || lon < VALIDATION_RANGES.longitude.min || lon > VALIDATION_RANGES.longitude.max) {
    throw new Error(ERROR_MESSAGES.invalidLongitude);
  }
}

export async function resolveLocation(
  options: LocationInput,
  deps: ResolveLocationDeps = {},
  unavailableMessage: string = ERROR_MESSAGES.locationUnavailable
): Promise<{ lat: number; lon: number; source: string }> {
  if (options.lat !== undefined || options.lon !== undefined) {
    if (options.lat === undefined || options.lon === undefined) {
      throw new Error('Use both --lat and --lon to specify a manual location.');
    }
    const lat = typeof options.lat === 'string' ? parseStrictNumber(options.lat, 'Latitude') : options.lat;
    const lon = typeof options.lon === 'string' ? parseStrictNumber(options.lon, 'Longitude') : options.lon;
    validateLocation(lat, lon);
    return { lat, lon, source: 'manual' };
  }

  const config = deps.loadConfig?.();
  if (typeof config?.latitude === 'number' && typeof config?.longitude === 'number') {
    validateLocation(config.latitude, config.longitude);
    return { lat: config.latitude, lon: config.longitude, source: 'config' };
  }

  let ip = options.ip;
  let fetchError: unknown;
  if (!ip) {
    try {
      const data = await (deps.fetchJson ?? fetchJson)('https://api.ipify.org?format=json');
      ip = readIp(data);
      if (!ip) {
        fetchError = new Error('Public IP lookup returned no IP address');
        ip = '127.0.0.1';
      }
    } catch (err) {
      fetchError = err;
      ip = '127.0.0.1';
    }
  }

  const location = (deps.getLocationFromIP ?? getLocationFromIP)(ip);
  if (!location?.ll) {
    throw new Error(unavailableMessage, fetchError !== undefined ? { cause: fetchError } : undefined);
  }

  const [lat, lon] = location.ll;
  validateLocation(lat, lon);
  return { lat, lon, source: `geoip (${ip})` };
}

async function fetchJson(url: string): Promise<unknown> {
  const response = await fetch(url, { signal: AbortSignal.timeout(EXTERNAL_FETCH_TIMEOUT_MS) });
  const body = await response.text();
  if (!response.ok) {
    throw new Error(`HTTP ${response.status} ${response.statusText} while fetching ${url}`);
  }
  if (!body) {
    throw new Error(`Empty JSON response while fetching ${url}`);
  }
  try {
    return JSON.parse(body);
  } catch (error) {
    throw new Error(`Invalid JSON response while fetching ${url}: ${(error as Error).message}`);
  }
}

function readIp(data: unknown): string | undefined {
  if (!data || typeof data !== 'object') return undefined;
  const ip = (data as { ip?: unknown }).ip;
  return typeof ip === 'string' ? ip : undefined;
}
