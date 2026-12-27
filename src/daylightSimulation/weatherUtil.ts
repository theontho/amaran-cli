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
export const WEATHER_MAX_CACHE_ENTRIES = 64;
const CACHE_TTL_MS = 4 * 60 * 60 * 1000; // 4 hours
const NEGATIVE_BACKOFF_MS = 2 * 60 * 1000; // 2 minutes
const HEDGE_DELAY_CAP_MS = 2_500;
const HEDGE_DELAY_RATIO = 0.35;
const RACY_MTIME_COARSE_NS = 1_100_000_000n; // 1100ms for whole-second filesystem timestamps
const RACY_MTIME_FINE_NS = 25_000_000n; // 25ms for sub-second filesystem timestamps

interface FileSignature {
  ino: bigint;
  mtimeNs: bigint;
  size: bigint;
}

interface DiskCacheEntry {
  sig: FileSignature;
  racy: boolean;
  lastUsed: number;
  cache: WeatherCache;
}

interface NegativeBackoffEntry {
  until: number;
  fetchRef: typeof globalThis.fetch;
}

const diskCacheMap = new Map<string, DiskCacheEntry>();
const inFlightFetches = new Map<string, Promise<{ data: WeatherDocument; fetchedAt: number }>>();
const negativeBackoff = new Map<string, NegativeBackoffEntry>();

export function resetWeatherCacheForTests(): void {
  diskCacheMap.clear();
  inFlightFetches.clear();
  negativeBackoff.clear();
}

export function getWeatherCacheStatsForTests(): {
  diskCacheCount: number;
  negativeBackoffCount: number;
} {
  return {
    diskCacheCount: diskCacheMap.size,
    negativeBackoffCount: negativeBackoff.size,
  };
}

function weatherScopeKey(cacheFile: string, lat: number, lon: number): string {
  return `${cacheFile}:${lat.toFixed(2)},${lon.toFixed(2)}`;
}

function isRacyMtime(mtimeNs: bigint, observedAtNs: bigint): boolean {
  const subsec = ((mtimeNs % 1_000_000_000n) + 1_000_000_000n) % 1_000_000_000n;
  const guardNs = subsec === 0n ? RACY_MTIME_COARSE_NS : RACY_MTIME_FINE_NS;
  return observedAtNs - mtimeNs < guardNs;
}

function statCacheFile(file: string): FileSignature | undefined {
  try {
    const stat = fs.statSync(file, { bigint: true });
    return { ino: stat.ino, mtimeNs: stat.mtimeNs, size: stat.size };
  } catch {
    return undefined;
  }
}

function storeDiskCacheEntry(file: string, entry: DiskCacheEntry): void {
  diskCacheMap.set(file, entry);
  while (diskCacheMap.size > WEATHER_MAX_CACHE_ENTRIES) {
    let oldestFile: string | undefined;
    let oldestUsed = Number.POSITIVE_INFINITY;
    for (const [candidate, cached] of diskCacheMap) {
      if (cached.lastUsed < oldestUsed) {
        oldestUsed = cached.lastUsed;
        oldestFile = candidate;
      }
    }
    if (oldestFile === undefined) break;
    diskCacheMap.delete(oldestFile);
  }
}

function recordNegativeBackoff(scopeKey: string, entry: NegativeBackoffEntry, now: number): void {
  for (const [k, existing] of negativeBackoff) {
    if (now >= existing.until) {
      negativeBackoff.delete(k);
    }
  }
  negativeBackoff.set(scopeKey, entry);
  while (negativeBackoff.size > WEATHER_MAX_CACHE_ENTRIES) {
    let earliestKey: string | undefined;
    let earliestUntil = Number.POSITIVE_INFINITY;
    for (const [k, existing] of negativeBackoff) {
      if (existing.until < earliestUntil) {
        earliestUntil = existing.until;
        earliestKey = k;
      }
    }
    if (earliestKey === undefined) break;
    negativeBackoff.delete(earliestKey);
  }
}

function readWeatherCache(): WeatherCache | undefined {
  const candidates = [weatherCachePath(), legacyWeatherCachePath()];
  for (const file of candidates) {
    const stat = statCacheFile(file);
    if (!stat) {
      diskCacheMap.delete(file);
      continue;
    }
    const nowMs = Date.now();
    const observedAtNs = BigInt(nowMs) * 1_000_000n;
    const cached = diskCacheMap.get(file);
    if (
      cached &&
      cached.sig.ino === stat.ino &&
      cached.sig.mtimeNs === stat.mtimeNs &&
      cached.sig.size === stat.size &&
      !cached.racy &&
      !isRacyMtime(stat.mtimeNs, observedAtNs)
    ) {
      cached.lastUsed = nowMs;
      return cached.cache;
    }
    const content = fs.readFileSync(file, 'utf8');
    const cache: WeatherCache = JSON.parse(content);
    if (!isWeatherDocument(cache.data)) {
      throw new Error('Invalid weather cache format');
    }
    storeDiskCacheEntry(file, {
      sig: stat,
      racy: isRacyMtime(stat.mtimeNs, observedAtNs),
      lastUsed: nowMs,
      cache,
    });
    return cache;
  }
  return undefined;
}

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

async function fetchOpenMeteo(
  lat: number,
  lon: number,
  signal: AbortSignal,
  debug: boolean
): Promise<OpenMeteoResponse> {
  const url = `https://api.open-meteo.com/v1/forecast?latitude=${lat}&longitude=${lon}&current=cloud_cover,weather_code,temperature_2m&hourly=cloud_cover,weather_code,temperature_2m&forecast_days=2&timezone=UTC`;
  if (debug) console.log(`Fetching weather from Open-Meteo for ${lat},${lon}...`);
  const response = await fetch(url, {
    headers: { 'User-Agent': 'amaran-cli' },
    signal,
  });
  if (!response.ok) throw new Error(`Open-Meteo returned ${response.status}`);
  const data = await response.json();
  if (!isOpenMeteoResponse(data)) throw new Error('Open-Meteo returned an unexpected response');
  return data;
}

async function fetchWttr(lat: number, lon: number, signal: AbortSignal, debug: boolean): Promise<WttrResponse> {
  if (debug) console.log(`Fetching weather from wttr.in for ${lat},${lon}...`);
  const response = await fetch(`https://wttr.in/${lat},${lon}?format=j1`, {
    headers: { 'User-Agent': 'amaran-cli' },
    signal,
  });
  if (!response.ok) throw new Error(`Weather API returned ${response.status}`);
  const data = await response.json();
  if (!isWttrResponse(data)) throw new Error('Weather API returned an unexpected response');
  return data;
}

async function fetchLiveWeather(lat: number, lon: number, timeoutMs: number, debug: boolean): Promise<WeatherDocument> {
  const boundedTimeout = Math.max(1, timeoutMs);
  const hedgeDelayMs = Math.max(1, Math.min(Math.floor(boundedTimeout * HEDGE_DELAY_RATIO), HEDGE_DELAY_CAP_MS));
  const primaryController = new AbortController();
  const fallbackController = new AbortController();

  let deadlineTimer: NodeJS.Timeout | undefined;
  let hedgeTimer: NodeJS.Timeout | undefined;

  const deadlineExceeded = () => primaryController.signal.aborted && fallbackController.signal.aborted;

  return new Promise<WeatherDocument>((resolve, reject) => {
    let settled = false;
    let fallbackStarted = false;
    let pendingCount = 1;
    let lastError: unknown;

    const cleanup = () => {
      if (deadlineTimer) clearTimeout(deadlineTimer);
      if (hedgeTimer) clearTimeout(hedgeTimer);
      deadlineTimer = undefined;
      hedgeTimer = undefined;
    };

    const finishOk = (doc: WeatherDocument, winner: 'primary' | 'fallback') => {
      if (settled) return;
      settled = true;
      cleanup();
      if (winner === 'primary') {
        fallbackController.abort();
      } else {
        primaryController.abort();
      }
      resolve(doc);
    };

    const finishErr = (err: unknown) => {
      if (settled) return;
      settled = true;
      cleanup();
      primaryController.abort();
      fallbackController.abort();
      reject(err);
    };

    const startFallback = () => {
      if (settled || fallbackStarted || deadlineExceeded()) return;
      fallbackStarted = true;
      pendingCount += 1;
      fetchWttr(lat, lon, fallbackController.signal, debug).then(
        (doc) => finishOk(doc, 'fallback'),
        (err) => {
          lastError = err;
          pendingCount -= 1;
          if (pendingCount === 0) {
            finishErr(lastError);
          }
        }
      );
    };

    deadlineTimer = setTimeout(() => {
      primaryController.abort();
      fallbackController.abort();
      finishErr(new DOMException(`Weather request timed out after ${boundedTimeout}ms`, 'TimeoutError'));
    }, boundedTimeout);

    if (boundedTimeout > 1) {
      hedgeTimer = setTimeout(() => {
        if (debug) console.log(`Open-Meteo slow after ${hedgeDelayMs}ms, hedging with wttr.in...`);
        startFallback();
      }, hedgeDelayMs);
    }

    fetchOpenMeteo(lat, lon, primaryController.signal, debug).then(
      (doc) => finishOk(doc, 'primary'),
      (err) => {
        lastError = err;
        pendingCount -= 1;
        if (settled) return;
        if (hedgeTimer) {
          clearTimeout(hedgeTimer);
          hedgeTimer = undefined;
        }
        if (debug) console.error('Open-Meteo failed, trying wttr.in fallback:', err);
        if (!fallbackStarted && !deadlineExceeded()) {
          startFallback();
        } else if (pendingCount === 0) {
          finishErr(lastError);
        }
      }
    );
  });
}

export interface WeatherFetchOptions {
  forceRefresh?: boolean;
}

function expiredFallback(
  cache: WeatherCache | undefined,
  lat: number,
  lon: number,
  date: Date,
  debug: boolean
): WeatherOptions & {
  raw?: WeatherDocument;
  source: 'api' | 'cache' | 'forecast';
  description?: string;
  effectiveTime?: string;
  dataTimestamp?: number;
  temp_C?: string;
} {
  if (cache) {
    const isSameLocation = Math.abs(cache.lat - lat) < 0.1 && Math.abs(cache.lon - lon) < 0.1;
    if (isSameLocation) {
      if (debug) console.log('API failed, using expired cache for same location');
      const forecast = forecastFromDocument(cache.data, date);
      return { ...forecast, raw: cache.data, source: 'forecast' };
    }
  }
  return { cloudCover: 0, precipitation: 'none', source: 'cache' };
}

export async function getWeatherData(
  lat: number,
  lon: number,
  date: Date = new Date(),
  debug = false,
  timeoutMs = EXTERNAL_FETCH_TIMEOUT_MS,
  fetchOptions?: WeatherFetchOptions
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
  const cacheFile = weatherCachePath();
  const scopeKey = weatherScopeKey(cacheFile, lat, lon);
  const forceRefresh = fetchOptions?.forceRefresh === true;

  // Check cache first (unless forceRefresh)
  let diskCache: WeatherCache | undefined;
  try {
    diskCache = readWeatherCache();
    if (!forceRefresh && diskCache) {
      const now = Date.now();
      const isRecent = now - diskCache.timestamp < CACHE_TTL_MS;
      const isSameLocation = Math.abs(diskCache.lat - lat) < 0.1 && Math.abs(diskCache.lon - lon) < 0.1;

      if (isRecent && isSameLocation) {
        negativeBackoff.delete(scopeKey);
        if (debug) console.log('Using cached weather data');

        const ageMs = Math.abs(date.getTime() - diskCache.timestamp);
        if (ageMs > 60 * 60 * 1000) {
          if (debug) console.log(`Cache is ${Math.round(ageMs / 60000)}m old, using hourly forecast`);
          const forecast = forecastFromDocument(diskCache.data, date);
          return { ...forecast, raw: diskCache.data, source: 'forecast' };
        }

        return currentFromDocument(diskCache.data, 'cache', diskCache.timestamp);
      }
    }
  } catch (err) {
    if (debug) console.error('Error reading weather cache:', err);
  }

  // Short negative-result backoff so offline networks don't stall every circadian tick / dashboard poll.
  const backoff = negativeBackoff.get(scopeKey);
  if (!forceRefresh && backoff) {
    if (backoff.fetchRef === globalThis.fetch && Date.now() < backoff.until) {
      if (debug) console.log('Skipping weather fetch during negative backoff');
      return expiredFallback(diskCache, lat, lon, date, debug);
    }
    negativeBackoff.delete(scopeKey);
  }

  // Coalesce concurrent cold-cache fetches for the same cache path and location.
  let inFlight = inFlightFetches.get(scopeKey);
  if (!inFlight) {
    const fetchRef = globalThis.fetch;
    inFlight = fetchLiveWeather(lat, lon, timeoutMs, debug)
      .then((data) => {
        const fetchedAt = Date.now();
        negativeBackoff.delete(scopeKey);
        const cacheObj: WeatherCache = {
          lat,
          lon,
          timestamp: fetchedAt,
          data,
        };
        try {
          fs.mkdirSync(path.dirname(cacheFile), { recursive: true });
          fs.writeFileSync(cacheFile, JSON.stringify(cacheObj));
          const stat = statCacheFile(cacheFile);
          if (stat) {
            const nowMs = Date.now();
            const observedAtNs = BigInt(nowMs) * 1_000_000n;
            storeDiskCacheEntry(cacheFile, {
              sig: stat,
              racy: isRacyMtime(stat.mtimeNs, observedAtNs),
              lastUsed: nowMs,
              cache: cacheObj,
            });
          }
        } catch (writeError) {
          if (debug) console.error('Could not write weather cache:', writeError);
        }
        return { data, fetchedAt };
      })
      .catch((err) => {
        const now = Date.now();
        recordNegativeBackoff(scopeKey, { until: now + NEGATIVE_BACKOFF_MS, fetchRef }, now);
        throw err;
      })
      .finally(() => {
        if (inFlightFetches.get(scopeKey) === inFlight) {
          inFlightFetches.delete(scopeKey);
        }
      });
    inFlightFetches.set(scopeKey, inFlight);
  }

  try {
    const { data, fetchedAt } = await inFlight;
    return currentFromDocument(data, 'api', fetchedAt);
  } catch (err) {
    if (debug) console.error('Weather API failed:', err);

    // Last resort: try expired cache if location matches
    if (!diskCache) {
      try {
        diskCache = readWeatherCache();
      } catch (_innerErr) {
        // Ignore inner error
      }
    }
    return expiredFallback(diskCache, lat, lon, date, debug);
  }
}
