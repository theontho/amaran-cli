import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { calculateCurrentCCT } from '../daylightSimulation/currentCct.js';
import {
  GEOIP_MAX_CACHE_ENTRIES,
  geoipCachePath,
  getGeoipCacheStatsForTests,
  lookupLocationFromIP,
  resetGeoipCacheForTests,
} from '../daylightSimulation/geoipUtil.js';

const sfPayload = {
  success: true,
  ip: '203.0.113.10',
  city: 'San Francisco',
  region: 'California',
  country_code: 'US',
  latitude: 37.7749,
  longitude: -122.4194,
};

describe('geoip single-hop lookup & TTL cache', () => {
  let root: string;
  const env = { ...process.env };

  beforeEach(() => {
    root = mkdtempSync(path.join(tmpdir(), 'amaran-geoip-'));
    process.env.HOME = path.join(root, 'home');
    process.env.AMARAN_CLI_CONFIG_DIR = path.join(root, 'config');
    mkdirSync(process.env.HOME);
    resetGeoipCacheForTests();
  });

  afterEach(() => {
    resetGeoipCacheForTests();
    vi.unstubAllGlobals();
    process.env = { ...env };
    rmSync(root, { recursive: true, force: true });
  });

  it('resolves self-location via single-hop ipwho.is, caches to disk, and never loads geoip-lite', async () => {
    const fetch = vi.fn(async (url: string) => {
      expect(url).toBe('https://ipwho.is/');
      return new Response(JSON.stringify(sfPayload));
    });
    vi.stubGlobal('fetch', fetch);

    const results = [];
    for (let i = 0; i < 5; i++) {
      results.push(
        await calculateCurrentCCT(
          { time: new Date('2025-06-21T16:00:00Z'), weather: false },
          { loadConfig: () => ({}) }
        )
      );
    }

    expect(fetch).toHaveBeenCalledTimes(1);
    expect(existsSync(geoipCachePath())).toBe(true);
    expect(results[0].lat).toBeCloseTo(37.7749);
    expect(results[0].lon).toBeCloseTo(-122.4194);
    expect(results[0].source).toBe('geoip (203.0.113.10)');

    const req = createRequire(import.meta.url);
    expect(Object.keys(req.cache).some((id) => id.includes('geoip-lite'))).toBe(false);
  });

  it('skips loopback explicit IPs without network requests and supports explicit public IPs', async () => {
    const fetch = vi.fn(async (url: string) => {
      expect(url).toBe('https://ipwho.is/8.8.8.8');
      return new Response(
        JSON.stringify({
          success: true,
          ip: '8.8.8.8',
          city: 'Mountain View',
          region: 'California',
          country_code: 'US',
          latitude: 37.386,
          longitude: -122.0838,
        })
      );
    });
    vi.stubGlobal('fetch', fetch);

    expect(await lookupLocationFromIP('127.0.0.1')).toBeNull();
    expect(await lookupLocationFromIP('::1')).toBeNull();
    expect(await lookupLocationFromIP('localhost')).toBeNull();
    expect(fetch).not.toHaveBeenCalled();

    const loc = await lookupLocationFromIP('8.8.8.8');
    expect(loc).toMatchObject({
      city: 'Mountain View',
      country: 'US',
      ip: '8.8.8.8',
      ll: [37.386, -122.0838],
    });
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('coalesces concurrent cold lookups into a single HTTPS request', async () => {
    let calls = 0;
    const fetch = vi.fn(() => {
      calls += 1;
      return new Promise<Response>((resolve) => setTimeout(() => resolve(new Response(JSON.stringify(sfPayload))), 30));
    });
    vi.stubGlobal('fetch', fetch);

    const results = await Promise.all(Array.from({ length: 10 }, () => lookupLocationFromIP()));
    expect(calls).toBe(1);
    for (const loc of results) {
      expect(loc?.ll).toEqual([37.7749, -122.4194]);
    }
  });

  it('invalidates the in-memory geoip cache on external disk edit or deletion', async () => {
    const fetch = vi.fn(async () => new Response(JSON.stringify(sfPayload)));
    vi.stubGlobal('fetch', fetch);

    const first = await lookupLocationFromIP();
    expect(first?.ll).toEqual([37.7749, -122.4194]);

    const cacheFile = geoipCachePath();
    writeFileSync(
      cacheFile,
      JSON.stringify({
        entries: {
          self: {
            timestamp: Date.now(),
            location: { ip: '198.51.100.5', city: 'New York', country: 'US', ll: [40.7128, -74.006] },
          },
        },
      })
    );
    const future = new Date(Date.now() + 5000);
    utimesSync(cacheFile, future, future);

    const edited = await lookupLocationFromIP();
    expect(edited?.ll).toEqual([40.7128, -74.006]);
    expect(fetch).toHaveBeenCalledTimes(1);

    rmSync(cacheFile);
    const refetched = await lookupLocationFromIP();
    expect(refetched?.ll).toEqual([37.7749, -122.4194]);
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it('backs off repeated offline geoip failures and bypasses backoff on forceRefresh', async () => {
    let calls = 0;
    const fetch = vi.fn(async () => {
      calls += 1;
      throw new Error('offline');
    });
    vi.stubGlobal('fetch', fetch);

    for (let i = 0; i < 5; i++) {
      expect(await lookupLocationFromIP()).toBeNull();
    }
    expect(calls).toBe(1);

    expect(await lookupLocationFromIP(undefined, { forceRefresh: true })).toBeNull();
    expect(calls).toBe(2);
  });

  it('rejects prototype-polluting keys and handles toString/constructor/__proto__ safely', async () => {
    const cacheFile = geoipCachePath();
    mkdirSync(path.dirname(cacheFile), { recursive: true });
    // Poison disk cache JSON with __proto__, constructor, prototype, and a valid entry
    writeFileSync(
      cacheFile,
      `{"entries":{"__proto__":{"timestamp":${Date.now()},"location":{"ll":[1,1],"city":"Poison"}},"constructor":{"timestamp":${Date.now()},"location":{"ll":[2,2],"city":"Poison"}},"prototype":{"timestamp":${Date.now()},"location":{"ll":[3,3],"city":"Poison"}},"8.8.8.8":{"timestamp":${Date.now()},"location":{"ll":[37.386,-122.0838],"city":"Mountain View"}}}}`
    );

    // Valid entry is still served from disk cache
    const valid = await lookupLocationFromIP('8.8.8.8', {
      fetchJson: async () => {
        throw new Error('should not fetch cached 8.8.8.8');
      },
    });
    expect(valid?.ll).toEqual([37.386, -122.0838]);

    // Object.prototype must remain completely untouched
    expect(({} as Record<string, unknown>).timestamp).toBeUndefined();
    expect(({} as Record<string, unknown>).location).toBeUndefined();

    // Looking up __proto__, constructor, prototype, or toString must never hit Object.prototype
    // or serve the poisoned disk entries.
    const fetchJson = vi.fn(async () => ({ success: false }));
    expect(await lookupLocationFromIP('__proto__', { fetchJson })).toBeNull();
    expect(await lookupLocationFromIP('constructor', { fetchJson })).toBeNull();
    expect(await lookupLocationFromIP('prototype', { fetchJson })).toBeNull();
    expect(await lookupLocationFromIP('toString', { fetchJson })).toBeNull();
    expect(fetchJson).toHaveBeenCalledTimes(4);

    // Even if a fetcher returns data for __proto__/constructor, those keys are never persisted to JSON
    const okFetch = vi.fn(async () => sfPayload);
    await lookupLocationFromIP('__proto__', { fetchJson: okFetch, forceRefresh: true });
    await lookupLocationFromIP('constructor', { fetchJson: okFetch, forceRefresh: true });
    await lookupLocationFromIP('1.1.1.1', { fetchJson: okFetch, forceRefresh: true });
    const rawSaved = readFileSync(cacheFile, 'utf8');
    expect(rawSaved).not.toContain('"__proto__"');
    expect(rawSaved).not.toContain('"constructor"');
    expect(rawSaved).not.toContain('"prototype"');
    expect(rawSaved).toContain('"1.1.1.1"');
  });

  it('invalidates the geoip cache on immediate same-size racy-mtime external edit', async () => {
    const fetch = vi.fn(async () => new Response(JSON.stringify(sfPayload)));
    vi.stubGlobal('fetch', fetch);

    const first = await lookupLocationFromIP();
    expect(first?.ll).toEqual([37.7749, -122.4194]);

    // Overwrite immediately in-place with the exact same byte length (37.7749 -> 47.7749) and no mtime bump
    const cacheFile = geoipCachePath();
    const before = readFileSync(cacheFile, 'utf8');
    const replaced = before.replace('37.7749', '47.7749');
    expect(replaced.length).toBe(before.length);
    writeFileSync(cacheFile, replaced);

    const second = await lookupLocationFromIP();
    expect(second?.ll).toEqual([47.7749, -122.4194]);
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('enforces bounded caps on disk entries, fallback memory, and negative backoff caches', async () => {
    const total = GEOIP_MAX_CACHE_ENTRIES + 20;
    const okFetch = vi.fn(async (url: string) => ({
      ...sfPayload,
      ip: url.split('/').pop(),
    }));
    for (let i = 0; i < total; i++) {
      await lookupLocationFromIP(`198.51.100.${i}`, { fetchJson: okFetch });
    }
    expect(getGeoipCacheStatsForTests().diskEntryCount).toBeLessThanOrEqual(GEOIP_MAX_CACHE_ENTRIES);

    // Trigger fallback memory cache by making config path unwritable (regular file instead of directory)
    const blockedConfig = path.join(root, 'blocked-config');
    writeFileSync(blockedConfig, 'not-a-directory');
    process.env.AMARAN_CLI_CONFIG_DIR = blockedConfig;
    for (let i = 0; i < total; i++) {
      await lookupLocationFromIP(`198.51.101.${i}`, { fetchJson: okFetch });
    }
    expect(getGeoipCacheStatsForTests().fallbackCount).toBeLessThanOrEqual(GEOIP_MAX_CACHE_ENTRIES);

    // Trigger negative backoff across > cap distinct IPs
    const failFetch = vi.fn(async () => {
      throw new Error('offline');
    });
    for (let i = 0; i < total; i++) {
      await lookupLocationFromIP(`198.51.102.${i}`, { fetchJson: failFetch });
    }
    expect(getGeoipCacheStatsForTests().negativeBackoffCount).toBeLessThanOrEqual(GEOIP_MAX_CACHE_ENTRIES);
  });
});
