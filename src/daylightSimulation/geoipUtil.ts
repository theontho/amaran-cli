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
export const GEOIP_MAX_CACHE_ENTRIES = 64;
const GEOIP_NEGATIVE_BACKOFF_MS = 2 * 60 * 1000; // 2 minutes
const RACY_MTIME_COARSE_NS = 1_100_000_000n; // 1100ms for whole-second filesystem timestamps
const RACY_MTIME_FINE_NS = 25_000_000n; // 25ms for sub-second filesystem timestamps
const FORBIDDEN_CACHE_KEYS = new Set(['__proto__', 'constructor', 'prototype']);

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

interface FileSignature {
  ino: bigint;
  mtimeNs: bigint;
  size: bigint;
}

interface DiskGeoIpCache {
  filePath: string;
  sig: FileSignature;
  racy: boolean;
  entries: Map<string, GeoIpCacheEntry>;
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

export function getGeoipCacheStatsForTests(): {
  diskEntryCount: number;
  fallbackCount: number;
  negativeBackoffCount: number;
} {
  return {
    diskEntryCount: memoryDiskCache?.entries.size ?? 0,
    fallbackCount: memoryFallbackCache.size,
    negativeBackoffCount: negativeBackoff.size,
  };
}

function isSafeCacheKey(key: string): boolean {
  return key.length > 0 && !FORBIDDEN_CACHE_KEYS.has(key);
}

function isRacyMtime(mtimeNs: bigint, observedAtNs: bigint): boolean {
  const subsec = ((mtimeNs % 1_000_000_000n) + 1_000_000_000n) % 1_000_000_000n;
  const guardNs = subsec === 0n ? RACY_MTIME_COARSE_NS : RACY_MTIME_FINE_NS;
  return observedAtNs - mtimeNs < guardNs;
}

function pruneGeoipEntries(entries: Map<string, GeoIpCacheEntry>, now: number): void {
  for (const [entryKey, entry] of entries) {
    if (now - entry.timestamp >= GEOIP_CACHE_TTL_MS) {
      entries.delete(entryKey);
    }
  }
  while (entries.size > GEOIP_MAX_CACHE_ENTRIES) {
    let oldestKey: string | undefined;
    let oldestTs = Number.POSITIVE_INFINITY;
    for (const [entryKey, entry] of entries) {
      if (entry.timestamp < oldestTs) {
        oldestTs = entry.timestamp;
        oldestKey = entryKey;
      }
    }
    if (oldestKey === undefined) break;
    entries.delete(oldestKey);
  }
}

function recordNegativeBackoff(scopeKey: string, entry: NegativeBackoffEntry, now: number): void {
  for (const [k, existing] of negativeBackoff) {
    if (now >= existing.until) {
      negativeBackoff.delete(k);
    }
  }
  negativeBackoff.set(scopeKey, entry);
  while (negativeBackoff.size > GEOIP_MAX_CACHE_ENTRIES) {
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
    if (!Object.hasOwn(record, key)) return undefined;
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

function statFile(filePath: string): FileSignature | undefined {
  try {
    const stat = fs.statSync(filePath, { bigint: true });
    return { ino: stat.ino, mtimeNs: stat.mtimeNs, size: stat.size };
  } catch {
    return undefined;
  }
}

function readGeoipCacheEntries(filePath: string): Map<string, GeoIpCacheEntry> {
  const stat = statFile(filePath);
  if (!stat) {
    if (memoryDiskCache?.filePath === filePath) {
      memoryDiskCache = undefined;
    }
    return new Map();
  }
  const observedAtNs = BigInt(Date.now()) * 1_000_000n;
  if (
    memoryDiskCache &&
    memoryDiskCache.filePath === filePath &&
    memoryDiskCache.sig.ino === stat.ino &&
    memoryDiskCache.sig.mtimeNs === stat.mtimeNs &&
    memoryDiskCache.sig.size === stat.size &&
    !memoryDiskCache.racy &&
    !isRacyMtime(stat.mtimeNs, observedAtNs)
  ) {
    return memoryDiskCache.entries;
  }
  try {
    const parsed = JSON.parse(fs.readFileSync(filePath, 'utf8')) as Partial<GeoIpCacheDocument>;
    const rawEntries =
      parsed && typeof parsed === 'object' && parsed.entries && typeof parsed.entries === 'object'
        ? parsed.entries
        : undefined;
    const validEntries = new Map<string, GeoIpCacheEntry>();
    if (rawEntries && !Array.isArray(rawEntries)) {
      for (const [key, entry] of Object.entries(rawEntries)) {
        if (!isSafeCacheKey(key)) continue;
        if (
          entry &&
          typeof entry === 'object' &&
          typeof entry.timestamp === 'number' &&
          Number.isFinite(entry.timestamp) &&
          isValidLocation(entry.location)
        ) {
          validEntries.set(key, { timestamp: entry.timestamp, location: entry.location });
        }
      }
    }
    pruneGeoipEntries(validEntries, Date.now());
    memoryDiskCache = {
      filePath,
      sig: stat,
      racy: isRacyMtime(stat.mtimeNs, observedAtNs),
      entries: validEntries,
    };
    return validEntries;
  } catch {
    return new Map();
  }
}

function writeGeoipCacheEntry(
  filePath: string,
  scopeKey: string,
  key: string,
  timestamp: number,
  location: Location
): void {
  if (!isSafeCacheKey(key)) {
    return;
  }
  const now = Date.now();
  try {
    const next = new Map(readGeoipCacheEntries(filePath));
    next.set(key, { timestamp, location });
    pruneGeoipEntries(next, now);
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
    fs.writeFileSync(filePath, JSON.stringify({ entries: Object.fromEntries(next) }));
    const stat = statFile(filePath);
    if (stat) {
      const observedAtNs = BigInt(Date.now()) * 1_000_000n;
      memoryDiskCache = {
        filePath,
        sig: stat,
        racy: isRacyMtime(stat.mtimeNs, observedAtNs),
        entries: next,
      };
    }
    memoryFallbackCache.delete(scopeKey);
  } catch {
    // Best-effort cache write; keep an in-memory TTL entry when the config directory is read-only.
    memoryFallbackCache.set(scopeKey, { timestamp, location });
    pruneGeoipEntries(memoryFallbackCache, now);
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
    const now = Date.now();
    const entries = readGeoipCacheEntries(cacheFile);
    const cached = (isSafeCacheKey(key) ? entries.get(key) : undefined) ?? memoryFallbackCache.get(scopeKey);
    if (cached && now - cached.timestamp < GEOIP_CACHE_TTL_MS) {
      negativeBackoff.delete(scopeKey);
      return cached.location;
    }
    if (cached && now - cached.timestamp >= GEOIP_CACHE_TTL_MS) {
      memoryFallbackCache.delete(scopeKey);
    }

    const backoff = negativeBackoff.get(scopeKey);
    if (backoff) {
      if (backoff.fetchRef === fetchRef && now < backoff.until) {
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
          const now = Date.now();
          recordNegativeBackoff(scopeKey, { until: now + GEOIP_NEGATIVE_BACKOFF_MS, fetchRef }, now);
          return null;
        }
        negativeBackoff.delete(scopeKey);
        writeGeoipCacheEntry(cacheFile, scopeKey, key, Date.now(), location);
        return location;
      })
      .catch(() => {
        const now = Date.now();
        recordNegativeBackoff(scopeKey, { until: now + GEOIP_NEGATIVE_BACKOFF_MS, fetchRef }, now);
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
