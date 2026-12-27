import * as fs from 'node:fs';
import { createRequire } from 'node:module';
import * as path from 'node:path';
import type geoipLite from 'geoip-lite';
import { getConfigDir } from '../config.js';
import { EXTERNAL_FETCH_TIMEOUT_MS } from './constants.js';

// geoip-lite reads its ~110 MB database into memory as soon as it is loaded, so only load it if
// someone explicitly calls the legacy synchronous getLocationFromIP() helper.
const require = createRequire(import.meta.url);
let geoip: typeof geoipLite | undefined;

export const GEOIP_CACHE_TTL_MS = 4 * 60 * 60 * 1000; // 4 hours
const GEOIP_NEGATIVE_BACKOFF_MS = 2 * 60 * 1000; // 2 minutes

export interface Location {
  city?: string;
  region?: string;
  country?: string;
  ll?: [number, number]; // [latitude, longitude]
  ip?: string;
}

export interface LookupLocationOptions {
  timeoutMs?: number;
  forceRefresh?: boolean;
  fetchJson?: (url: string) => Promise<unknown>;
}

interface GeoIpCacheEntry {
  timestamp: number;
  location: Location;
}

interface GeoIpCacheDocument {
  entries: Record<string, GeoIpCacheEntry>;
}

interface DiskGeoIpCache {
  filePath: string;
  mtimeMs: number;
  size: number;
  entries: Record<string, GeoIpCacheEntry>;
}

interface NegativeBackoffEntry {
  until: number;
  fetchRef: unknown;
}

let memoryDiskCache: DiskGeoIpCache | undefined;
const memoryFallbackCache = new Map<string, GeoIpCacheEntry>();
const inFlightLookups = new Map<string, Promise<Location | null>>();
const negativeBackoff = new Map<string, NegativeBackoffEntry>();

export function resetGeoipCacheForTests(): void {
  memoryDiskCache = undefined;
  memoryFallbackCache.clear();
  inFlightLookups.clear();
  negativeBackoff.clear();
}

export function geoipCachePath(): string {
  return path.join(getConfigDir(), 'geoip-cache.json');
}

export function isLocalIp(ip?: string): boolean {
  const trimmed = ip?.trim();
  if (!trimmed) return true;
  if (trimmed === '127.0.0.1' || trimmed === '::1' || trimmed === 'localhost') return true;
  if (/^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(trimmed)) return true;
  return false;
}

export function ipwhoisUrl(ip?: string): string {
  const trimmed = ip?.trim();
  return trimmed ? `https://ipwho.is/${encodeURIComponent(trimmed)}` : 'https://ipwho.is/';
}

export function parseIpwhoisResponse(data: unknown, requestedIp?: string): Location | null {
  if (!data || typeof data !== 'object') return null;
  const record = data as Record<string, unknown>;
  if (record.success === false) return null;
  const lat = record.latitude;
  const lon = record.longitude;
  if (typeof lat !== 'number' || typeof lon !== 'number' || !Number.isFinite(lat) || !Number.isFinite(lon)) {
    return null;
  }
  if (lat < -90 || lat > 90 || lon < -180 || lon > 180) {
    return null;
  }
  const text = (key: string): string | undefined => {
    const value = record[key];
    if (typeof value !== 'string') return undefined;
    const trimmed = value.trim();
    return trimmed.length > 0 ? trimmed : undefined;
  };
  return {
    city: text('city'),
    region: text('region'),
    country: text('country_code') ?? text('country'),
    ll: [lat, lon],
    ip: text('ip') ?? requestedIp?.trim(),
  };
}

function isValidLocation(value: unknown): value is Location {
  if (!value || typeof value !== 'object') return false;
  const loc = value as Partial<Location>;
  return (
    Array.isArray(loc.ll) &&
    loc.ll.length === 2 &&
    typeof loc.ll[0] === 'number' &&
    Number.isFinite(loc.ll[0]) &&
    loc.ll[0] >= -90 &&
    loc.ll[0] <= 90 &&
    typeof loc.ll[1] === 'number' &&
    Number.isFinite(loc.ll[1]) &&
    loc.ll[1] >= -180 &&
    loc.ll[1] <= 180
  );
}

function statFile(filePath: string): { mtimeMs: number; size: number } | undefined {
  try {
    const stat = fs.statSync(filePath);
    return { mtimeMs: stat.mtimeMs, size: stat.size };
  } catch {
    return undefined;
  }
}

function readGeoipCacheEntries(filePath: string): Record<string, GeoIpCacheEntry> {
  const stat = statFile(filePath);
  if (!stat) {
    if (memoryDiskCache?.filePath === filePath) {
      memoryDiskCache = undefined;
    }
    return {};
  }
  if (
    memoryDiskCache &&
    memoryDiskCache.filePath === filePath &&
    memoryDiskCache.mtimeMs === stat.mtimeMs &&
    memoryDiskCache.size === stat.size
  ) {
    return memoryDiskCache.entries;
  }
  try {
    const parsed = JSON.parse(fs.readFileSync(filePath, 'utf8')) as Partial<GeoIpCacheDocument>;
    const rawEntries =
      parsed && typeof parsed === 'object' && parsed.entries && typeof parsed.entries === 'object'
        ? parsed.entries
        : {};
    const validEntries: Record<string, GeoIpCacheEntry> = {};
    for (const [key, entry] of Object.entries(rawEntries)) {
      if (
        entry &&
        typeof entry === 'object' &&
        typeof entry.timestamp === 'number' &&
        Number.isFinite(entry.timestamp) &&
        isValidLocation(entry.location)
      ) {
        validEntries[key] = { timestamp: entry.timestamp, location: entry.location };
      }
    }
    memoryDiskCache = { filePath, mtimeMs: stat.mtimeMs, size: stat.size, entries: validEntries };
    return validEntries;
  } catch {
    return {};
  }
}

function writeGeoipCacheEntry(
  filePath: string,
  scopeKey: string,
  key: string,
  timestamp: number,
  location: Location
): void {
  try {
    const existing = readGeoipCacheEntries(filePath);
    const now = Date.now();
    const next: Record<string, GeoIpCacheEntry> = {};
    for (const [entryKey, entry] of Object.entries(existing)) {
      if (now - entry.timestamp < GEOIP_CACHE_TTL_MS) {
        next[entryKey] = entry;
      }
    }
    next[key] = { timestamp, location };
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    fs.writeFileSync(filePath, JSON.stringify({ entries: next }));
    const stat = statFile(filePath);
    if (stat) {
      memoryDiskCache = { filePath, mtimeMs: stat.mtimeMs, size: stat.size, entries: next };
    }
    memoryFallbackCache.delete(scopeKey);
  } catch {
    // Best-effort cache write; keep an in-memory TTL entry when the config directory is read-only.
    memoryFallbackCache.set(scopeKey, { timestamp, location });
  }
}

async function defaultFetchJson(url: string, timeoutMs: number): Promise<unknown> {
  const response = await fetch(url, {
    headers: { 'User-Agent': 'amaran-cli' },
    signal: AbortSignal.timeout(timeoutMs),
  });
  if (!response.ok) {
    throw new Error(`HTTP ${response.status} while fetching ${url}`);
  }
  const text = await response.text();
  if (!text) {
    throw new Error(`Empty JSON response while fetching ${url}`);
  }
  return JSON.parse(text);
}

/**
 * Zero-RSS IP geolocation via single-hop HTTPS (`https://ipwho.is/` or `https://ipwho.is/<ip>`),
 * backed by a 4-hour disk + in-memory cache, in-flight request coalescing, and 2-minute offline backoff.
 */
export async function lookupLocationFromIP(ip?: string, options?: LookupLocationOptions): Promise<Location | null> {
  const explicitIp = ip?.trim();
  if (explicitIp !== undefined && explicitIp.length > 0 && isLocalIp(explicitIp)) {
    return null;
  }

  const cacheFile = geoipCachePath();
  const key = explicitIp && explicitIp.length > 0 ? explicitIp : 'self';
  const scopeKey = `${cacheFile}:${key}`;
  const forceRefresh = options?.forceRefresh === true;
  const fetchRef: unknown = options?.fetchJson ?? globalThis.fetch;

  if (!forceRefresh) {
    const entries = readGeoipCacheEntries(cacheFile);
    const cached = entries[key] ?? memoryFallbackCache.get(scopeKey);
    if (cached && Date.now() - cached.timestamp < GEOIP_CACHE_TTL_MS) {
      negativeBackoff.delete(scopeKey);
      return cached.location;
    }

    const backoff = negativeBackoff.get(scopeKey);
    if (backoff) {
      if (backoff.fetchRef === fetchRef && Date.now() < backoff.until) {
        return null;
      }
      negativeBackoff.delete(scopeKey);
    }
  }

  let inFlight = inFlightLookups.get(scopeKey);
  if (!inFlight) {
    const timeoutMs = options?.timeoutMs ?? EXTERNAL_FETCH_TIMEOUT_MS;
    const url = ipwhoisUrl(explicitIp);
    const fetcher = options?.fetchJson ?? ((targetUrl: string) => defaultFetchJson(targetUrl, timeoutMs));
    inFlight = fetcher(url)
      .then((data) => {
        const location = parseIpwhoisResponse(data, explicitIp);
        if (!location) {
          negativeBackoff.set(scopeKey, { until: Date.now() + GEOIP_NEGATIVE_BACKOFF_MS, fetchRef });
          return null;
        }
        negativeBackoff.delete(scopeKey);
        writeGeoipCacheEntry(cacheFile, scopeKey, key, Date.now(), location);
        return location;
      })
      .catch(() => {
        negativeBackoff.set(scopeKey, { until: Date.now() + GEOIP_NEGATIVE_BACKOFF_MS, fetchRef });
        return null;
      })
      .finally(() => {
        if (inFlightLookups.get(scopeKey) === inFlight) {
          inFlightLookups.delete(scopeKey);
        }
      });
    inFlightLookups.set(scopeKey, inFlight);
  }

  return inFlight;
}

/**
 * Legacy synchronous IP geolocation backed by `geoip-lite` (~110 MB RSS when loaded).
 * Prefer {@link lookupLocationFromIP} for zero-RSS cached HTTPS geolocation.
 */
export function getLocationFromIP(ip?: string): Location | null {
  if (!ip || isLocalIp(ip)) {
    return null;
  }
  geoip ??= require('geoip-lite') as typeof geoipLite;
  const geo = geoip.lookup(ip);
  if (!geo) return null;
  return {
    city: geo.city,
    region: geo.region,
    country: geo.country,
    ll: geo.ll as [number, number],
    ip,
  };
}
