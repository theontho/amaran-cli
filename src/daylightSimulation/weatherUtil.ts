import * as fs from 'node:fs';
import { homedir } from 'node:os';
import * as path from 'node:path';
import { getConfigDir } from '../config.js';
import { EXTERNAL_FETCH_TIMEOUT_MS } from './constants.js';
import type { WeatherOptions } from './types.js';

/** Writable for sandboxed services (ProtectHome=read-only plus ReadWritePaths for the config directory). */
export function weatherCachePath(): string {
  return path.join(getConfigDir(), 'weather-cache.json');
}
/** Read-only fallback for caches written by older versions. */
function legacyWeatherCachePath(): string {
  return path.join(process.env.HOME || homedir(), '.amaran-cli-weather.json');
}
function readWeatherCacheFile(): string | undefined {
  for (const file of [weatherCachePath(), legacyWeatherCachePath()]) {
    if (fs.existsSync(file)) return fs.readFileSync(file, 'utf8');
  }
  return undefined;
}
const CACHE_TTL_MS = 4 * 60 * 60 * 1000; // 4 hours

interface OpenMeteoResponse {
  current: {
    time: string;
    cloud_cover: number;
    weather_code: number;
    temperature_2m?: number;
  };
  hourly: {
    time: string[];
    cloud_cover: number[];
    weather_code: number[];
    temperature_2m?: number[];
  };
  [key: string]: unknown;
}

interface WttrResponse {
  current_condition: Array<{
    weatherCode: string;
    temp_C: string;
    weatherDesc: Array<{ value: string }>;
    // wttr.in stopped sending localObsDateTime in late 2026; observation_time (UTC, e.g. "03:12 PM") remains.
    localObsDateTime?: string;
    observation_time?: string;
    [key: string]: unknown;
  }>;
  weather: Array<{
    date: string;
    hourly: Array<{
      time: string;
      weatherCode: string;
      tempC: string;
      weatherDesc: Array<{ value: string }>;
      [key: string]: unknown;
    }>;
  }>;
  [key: string]: unknown;
}

type WeatherDocument = OpenMeteoResponse | WttrResponse;

interface WeatherCache {
  lat: number;
  lon: number;
  timestamp: number;
  data: WeatherDocument;
}

function hasWeatherDescription(value: unknown): value is Array<{ value: string }> {
  return Array.isArray(value) && value.length > 0 && typeof value[0]?.value === 'string';
}

function observationTime(current: WttrResponse['current_condition'][number]): string | undefined {
  if (typeof current.localObsDateTime === 'string') return current.localObsDateTime;
  return typeof current.observation_time === 'string' ? `${current.observation_time} UTC` : undefined;
}

export function isOpenMeteoResponse(data: unknown): data is OpenMeteoResponse {
  if (!data || typeof data !== 'object') return false;
  const candidate = data as Partial<OpenMeteoResponse>;
  return (
    typeof candidate.current?.time === 'string' &&
    typeof candidate.current?.cloud_cover === 'number' &&
    typeof candidate.current?.weather_code === 'number' &&
    Array.isArray(candidate.hourly?.time) &&
    candidate.hourly.time.length > 0 &&
    Array.isArray(candidate.hourly?.cloud_cover) &&
    Array.isArray(candidate.hourly?.weather_code) &&
    candidate.hourly.time.length === candidate.hourly.cloud_cover.length &&
    candidate.hourly.time.length === candidate.hourly.weather_code.length
  );
}

function isWttrResponse(data: unknown): data is WttrResponse {
  if (!data || typeof data !== 'object') return false;
  const candidate = data as Partial<WttrResponse>;
  const current = candidate.current_condition?.[0];
  return (
    Array.isArray(candidate.current_condition) &&
    typeof current?.weatherCode === 'string' &&
    typeof current.temp_C === 'string' &&
    hasWeatherDescription(current.weatherDesc) &&
    Array.isArray(candidate.weather) &&
    candidate.weather.every(
      (day) =>
        typeof day.date === 'string' &&
        Array.isArray(day.hourly) &&
        day.hourly.length > 0 &&
        day.hourly.every(
          (hour) =>
            typeof hour.time === 'string' &&
            typeof hour.weatherCode === 'string' &&
            typeof hour.tempC === 'string' &&
            hasWeatherDescription(hour.weatherDesc)
        )
    )
  );
}

function isWeatherDocument(data: unknown): data is WeatherDocument {
  return isOpenMeteoResponse(data) || isWttrResponse(data);
}

/**
 * WMO Weather Code Mapping (Open-Meteo) to Precipitation and human-readable description.
 */
export function mapWmoCode(code: number): {
  precipitation: NonNullable<WeatherOptions['precipitation']>;
  description: string;
} {
  if (code === 0) return { precipitation: 'none', description: 'Clear sky' };
  if (code === 1) return { precipitation: 'none', description: 'Mainly clear' };
  if (code === 2) return { precipitation: 'none', description: 'Partly cloudy' };
  if (code === 3) return { precipitation: 'none', description: 'Overcast' };
  if (code === 45) return { precipitation: 'none', description: 'Fog' };
  if (code === 48) return { precipitation: 'none', description: 'Depositing rime fog' };
  if ([51, 53, 55].includes(code)) return { precipitation: 'drizzle', description: 'Drizzle' };
  if ([56, 57].includes(code)) return { precipitation: 'drizzle', description: 'Freezing drizzle' };
  if ([61, 63, 65].includes(code)) return { precipitation: 'rain', description: 'Rain' };
  if ([66, 67].includes(code)) return { precipitation: 'rain', description: 'Freezing rain' };
  if ([71, 73, 75, 77].includes(code)) return { precipitation: 'snow', description: 'Snow' };
  if ([80, 81, 82].includes(code)) return { precipitation: 'rain', description: 'Rain showers' };
  if ([85, 86].includes(code)) return { precipitation: 'snow', description: 'Snow showers' };
  if (code === 95) return { precipitation: 'rain', description: 'Thunderstorm' };
  if ([96, 99].includes(code)) return { precipitation: 'rain', description: 'Thunderstorm with hail' };
  return { precipitation: 'none', description: 'Unknown' };
}

/**
 * WWO Weather Code Mapping (wttr.in) to Cloud Cover and Precipitation.
 */
function mapWeatherCode(code: string): WeatherOptions {
  const c = parseInt(code, 10);

  let cloudCover = 0;
  let precipitation: WeatherOptions['precipitation'] = 'none';

  if ([395, 392, 371, 368, 338, 335, 332, 329, 326, 323, 230, 227, 179].includes(c)) {
    precipitation = 'snow';
  } else if ([389, 386, 359, 356, 353, 308, 305, 302, 299, 296, 293, 176].includes(c)) {
    precipitation = 'rain';
  } else if ([284, 281, 266, 263, 185, 182, 143].includes(c)) {
    precipitation = 'drizzle';
  }

  if ([122, 143, 248, 260].includes(c)) {
    cloudCover = 1.0;
  } else if ([119, 200, 308, 338].includes(c)) {
    cloudCover = 0.8;
  } else if ([116].includes(c)) {
    cloudCover = 0.4;
  } else if ([113].includes(c)) {
    cloudCover = 0.0;
  } else if (precipitation !== 'none') {
    cloudCover = 0.9;
  }

  return { cloudCover, precipitation };
}

function parseUtcIso(value: string): number {
  const hasZone = /Z$|[+-]\d{2}:\d{2}$/.test(value);
  return Date.parse(hasZone ? value : `${value}Z`);
}

function localDateString(date: Date): string {
  const year = date.getFullYear();
  const month = String(date.getMonth() + 1).padStart(2, '0');
  const day = String(date.getDate()).padStart(2, '0');
  return `${year}-${month}-${day}`;
}

function openMeteoCurrent(
  data: OpenMeteoResponse,
  source: 'api' | 'cache',
  dataTimestamp: number
): WeatherOptions & {
  raw?: WeatherDocument;
  source: 'api' | 'cache' | 'forecast';
  description?: string;
  effectiveTime?: string;
  dataTimestamp?: number;
  temp_C?: string;
} {
  const cloudCover = Math.max(0, Math.min(1, data.current.cloud_cover / 100));
  const { precipitation, description } = mapWmoCode(data.current.weather_code);
  return {
    cloudCover,
    precipitation,
    raw: data,
    source,
    description,
    effectiveTime: `${data.current.time} UTC`,
    dataTimestamp,
    temp_C: data.current.temperature_2m !== undefined ? String(Math.round(data.current.temperature_2m)) : undefined,
  };
}

function openMeteoForTime(
  data: OpenMeteoResponse,
  date: Date
): WeatherOptions & { temp_C?: string; description?: string; effectiveTime?: string; dataTimestamp?: number } {
  const targetMs = date.getTime();
  let bestIdx = 0;
  let minDiff = Number.POSITIVE_INFINITY;
  let bestTs: number | undefined;
  for (let i = 0; i < data.hourly.time.length; i++) {
    const slotMs = parseUtcIso(data.hourly.time[i]);
    if (!Number.isFinite(slotMs)) continue;
    const diff = Math.abs(slotMs - targetMs);
    if (diff < minDiff) {
      minDiff = diff;
      bestIdx = i;
      bestTs = slotMs;
    }
  }
  const cloudCover = Math.max(0, Math.min(1, (data.hourly.cloud_cover[bestIdx] ?? 0) / 100));
  const { precipitation, description } = mapWmoCode(data.hourly.weather_code[bestIdx] ?? 0);
  const temp = data.hourly.temperature_2m?.[bestIdx];
  return {
    cloudCover,
    precipitation,
    description,
    effectiveTime: `Forecast for ${data.hourly.time[bestIdx]} UTC`,
    dataTimestamp: bestTs,
    temp_C: temp !== undefined ? String(Math.round(temp)) : undefined,
  };
}

function wttrForTime(
  data: WttrResponse,
  date: Date
): WeatherOptions & { temp_C?: string; description?: string; effectiveTime?: string; dataTimestamp?: number } {
  // Use the local calendar date alongside local hours so day & hour stay in the same timezone.
  const dateStr = localDateString(date);
  const day = data.weather.find((w) => w.date === dateStr);

  if (!day) {
    const options = mapWeatherCode(data.current_condition[0].weatherCode);
    return {
      ...options,
      temp_C: data.current_condition[0].temp_C,
      description: data.current_condition[0].weatherDesc[0].value,
    };
  }

  const targetHour = date.getHours() * 100 + date.getMinutes();
  let bestHour = day.hourly[0];
  let minDiff = Number.POSITIVE_INFINITY;

  for (const h of day.hourly) {
    const parsed = parseInt(h.time, 10);
    if (!Number.isFinite(parsed)) continue;
    const diff = Math.abs(parsed - targetHour);
    if (diff < minDiff) {
      minDiff = diff;
      bestHour = h;
    }
  }

  const options = mapWeatherCode(bestHour.weatherCode);
  return {
    ...options,
    temp_C: bestHour.tempC,
    description: bestHour.weatherDesc[0].value,
    effectiveTime: `Forecast for ${bestHour.time.padStart(4, '0').slice(0, 2)}:00`,
    dataTimestamp: new Date(`${dateStr}T${bestHour.time.padStart(4, '0').replace(/(..)(..)/, '$1:$2')}:00`).getTime(),
  };
}

function currentFromDocument(
  data: WeatherDocument,
  source: 'api' | 'cache',
  dataTimestamp: number
): WeatherOptions & {
  raw?: WeatherDocument;
  source: 'api' | 'cache' | 'forecast';
  description?: string;
  effectiveTime?: string;
  dataTimestamp?: number;
  temp_C?: string;
} {
  if (isOpenMeteoResponse(data)) {
    return openMeteoCurrent(data, source, dataTimestamp);
  }
  const options = mapWeatherCode(data.current_condition[0].weatherCode);
  return {
    ...options,
    raw: data,
    source,
    description: data.current_condition[0].weatherDesc[0].value,
    effectiveTime: observationTime(data.current_condition[0]),
    dataTimestamp,
  };
}

function forecastFromDocument(data: WeatherDocument, date: Date) {
  return isOpenMeteoResponse(data) ? openMeteoForTime(data, date) : wttrForTime(data, date);
}

async function fetchOpenMeteo(lat: number, lon: number, timeoutMs: number, debug: boolean): Promise<OpenMeteoResponse> {
  const url = `https://api.open-meteo.com/v1/forecast?latitude=${lat}&longitude=${lon}&current=cloud_cover,weather_code,temperature_2m&hourly=cloud_cover,weather_code,temperature_2m&forecast_days=2&timezone=UTC`;
  if (debug) console.log(`Fetching weather from Open-Meteo for ${lat},${lon}...`);
  const response = await fetch(url, {
    headers: { 'User-Agent': 'amaran-cli' },
    signal: AbortSignal.timeout(timeoutMs),
  });
  if (!response.ok) throw new Error(`Open-Meteo returned ${response.status}`);
  const data = await response.json();
  if (!isOpenMeteoResponse(data)) throw new Error('Open-Meteo returned an unexpected response');
  return data;
}

async function fetchWttr(lat: number, lon: number, timeoutMs: number, debug: boolean): Promise<WttrResponse> {
  if (debug) console.log(`Fetching weather from wttr.in for ${lat},${lon}...`);
  const response = await fetch(`https://wttr.in/${lat},${lon}?format=j1`, {
    headers: { 'User-Agent': 'amaran-cli' },
    signal: AbortSignal.timeout(timeoutMs),
  });
  if (!response.ok) throw new Error(`Weather API returned ${response.status}`);
  const data = await response.json();
  if (!isWttrResponse(data)) throw new Error('Weather API returned an unexpected response');
  return data;
}

async function fetchLiveWeather(lat: number, lon: number, timeoutMs: number, debug: boolean): Promise<WeatherDocument> {
  const deadlineAt = Date.now() + timeoutMs;
  try {
    return await fetchOpenMeteo(lat, lon, timeoutMs, debug);
  } catch (primaryError) {
    if (debug) console.error('Open-Meteo failed, trying wttr.in fallback:', primaryError);
    const remaining = deadlineAt - Date.now();
    if (remaining <= 0) throw primaryError;
    return await fetchWttr(lat, lon, remaining, debug);
  }
}

export async function getWeatherData(
  lat: number,
  lon: number,
  date: Date = new Date(),
  debug = false,
  timeoutMs = EXTERNAL_FETCH_TIMEOUT_MS
): Promise<
  WeatherOptions & {
    raw?: WeatherDocument;
    source: 'api' | 'cache' | 'forecast';
    description?: string;
    effectiveTime?: string;
    dataTimestamp?: number;
    temp_C?: string;
  }
> {
  // Check cache first
  try {
    const cacheContent = readWeatherCacheFile();
    if (cacheContent !== undefined) {
      const cache: WeatherCache = JSON.parse(cacheContent);
      if (!isWeatherDocument(cache.data)) {
        throw new Error('Invalid weather cache format');
      }

      const now = Date.now();
      const isRecent = now - cache.timestamp < CACHE_TTL_MS;
      const isSameLocation = Math.abs(cache.lat - lat) < 0.1 && Math.abs(cache.lon - lon) < 0.1;

      if (isRecent && isSameLocation) {
        if (debug) console.log('Using cached weather data');

        const ageMs = Math.abs(date.getTime() - cache.timestamp);
        if (ageMs > 60 * 60 * 1000) {
          if (debug) console.log(`Cache is ${Math.round(ageMs / 60000)}m old, using hourly forecast`);
          const forecast = forecastFromDocument(cache.data, date);
          return { ...forecast, raw: cache.data, source: 'forecast' };
        }

        return currentFromDocument(cache.data, 'cache', cache.timestamp);
      }
    }
  } catch (err) {
    if (debug) console.error('Error reading weather cache:', err);
  }

  // Try live providers (Open-Meteo primary, wttr.in fallback)
  try {
    const data = await fetchLiveWeather(lat, lon, timeoutMs, debug);
    const now = Date.now();
    const cacheObj: WeatherCache = {
      lat,
      lon,
      timestamp: now,
      data,
    };
    try {
      fs.mkdirSync(path.dirname(weatherCachePath()), { recursive: true });
      fs.writeFileSync(weatherCachePath(), JSON.stringify(cacheObj));
    } catch (writeError) {
      if (debug) console.error('Could not write weather cache:', writeError);
    }

    return currentFromDocument(data, 'api', now);
  } catch (err) {
    if (debug) console.error('Weather API failed:', err);

    // Last resort: try expired cache if location matches
    try {
      const cacheContent = readWeatherCacheFile();
      if (cacheContent !== undefined) {
        const cache: WeatherCache = JSON.parse(cacheContent);
        if (!isWeatherDocument(cache.data)) {
          throw new Error('Invalid weather cache format');
        }
        const isSameLocation = Math.abs(cache.lat - lat) < 0.1 && Math.abs(cache.lon - lon) < 0.1;

        if (isSameLocation) {
          if (debug) console.log('API failed, using expired cache for same location');
          const forecast = forecastFromDocument(cache.data, date);
          return { ...forecast, raw: cache.data, source: 'forecast' };
        }
      }
    } catch (_innerErr) {
      // Ignore inner error
    }

    return { cloudCover: 0, precipitation: 'none', source: 'cache' };
  }
}
