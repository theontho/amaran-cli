import { existsSync, mkdirSync, mkdtempSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { calculateCurrentCCT } from '../daylightSimulation/currentCct.js';
import { geoipCachePath, lookupLocationFromIP, resetGeoipCacheForTests } from '../daylightSimulation/geoipUtil.js';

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
});
