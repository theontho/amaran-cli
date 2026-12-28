import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  getWeatherCacheStatsForTests,
  getWeatherData,
  resetWeatherCacheForTests,
  WEATHER_MAX_CACHE_ENTRIES,
  weatherCachePath,
} from '../daylightSimulation/weatherUtil.js';

const openMeteoCloudy = {
  current: {
    time: '2026-12-07T06:00',
    cloud_cover: 65,
    weather_code: 3,
    temperature_2m: 12.4,
  },
  hourly: {
    time: ['2026-12-07T06:00', '2026-12-07T09:00'],
    cloud_cover: [65, 85],
    weather_code: [3, 61],
    temperature_2m: [12.4, 10.2],
  },
};

const cloudy = {
  current_condition: [
    { weatherCode: '122', temp_C: '12', weatherDesc: [{ value: 'Overcast' }], localObsDateTime: '2026-12-07 06:00 AM' },
  ],
  weather: [
    {
      date: '2026-12-07',
      hourly: [{ time: '0', weatherCode: '122', tempC: '12', weatherDesc: [{ value: 'Overcast' }] }],
    },
  ],
};

describe('weather cache & providers', () => {
  let root: string;
  const env = { ...process.env };

  beforeEach(() => {
    root = mkdtempSync(path.join(tmpdir(), 'amaran-weather-'));
    process.env.HOME = path.join(root, 'home');
    process.env.AMARAN_CLI_CONFIG_DIR = path.join(root, 'config');
    mkdirSync(process.env.HOME);
  });
  afterEach(() => {
    resetWeatherCacheForTests();
    vi.unstubAllGlobals();
    process.env = { ...env };
    rmSync(root, { recursive: true, force: true });
  });

  it('uses Open-Meteo smooth cloud cover and caches in the config directory', async () => {
    const fetch = vi.fn(async (url: string) => {
      expect(url).toContain('api.open-meteo.com/v1/forecast');
      return new Response(JSON.stringify(openMeteoCloudy));
    });
    vi.stubGlobal('fetch', fetch);

    const first = await getWeatherData(37.8, -122.4);
    expect(first.source).toBe('api');
    expect(first.cloudCover).toBeCloseTo(0.65);
    expect(first.precipitation).toBe('none');
    expect(first.description).toBe('Overcast');
    expect(existsSync(weatherCachePath())).toBe(true);

    const second = await getWeatherData(37.8, -122.4);
    expect(second.source).toBe('cache');
    expect(second.cloudCover).toBeCloseTo(0.65);
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('falls back to wttr.in when Open-Meteo fails, including formats without localObsDateTime', async () => {
    const [current] = cloudy.current_condition;
    const { localObsDateTime: _dropped, ...rest } = current;
    const wttrResponse = { ...cloudy, current_condition: [{ ...rest, observation_time: '03:12 PM' }] };
    const fetch = vi.fn(async (url: string) => {
      if (url.includes('open-meteo')) return new Response('upstream error', { status: 503 });
      return new Response(JSON.stringify(wttrResponse));
    });
    vi.stubGlobal('fetch', fetch);

    const weather = await getWeatherData(37.8, -122.4);

    expect(weather.source).toBe('api');
    expect(weather.description).toBe('Overcast');
    expect(weather.effectiveTime).toBe('03:12 PM UTC');
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it('keeps fetched weather when the cache cannot be written', async () => {
    writeFileSync(path.join(root, 'config'), 'not a directory');
    vi.stubGlobal('fetch', async () => new Response(JSON.stringify(openMeteoCloudy)));

    const weather = await getWeatherData(37.8, -122.4);

    expect(weather.source).toBe('api');
    expect(weather.description).toBe('Overcast');
    expect(weather.cloudCover).toBeCloseTo(0.65);
  });

  it('gives up on a weather service that accepts the connection but never answers', async () => {
    const fetch = vi.fn(
      (_url: string, init?: RequestInit) =>
        new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => reject(new Error('aborted')));
        })
    );
    vi.stubGlobal('fetch', fetch);

    const started = Date.now();
    const weather = await getWeatherData(37.8, -122.4, new Date(), false, 50);

    expect(Date.now() - started).toBeLessThan(2000);
    expect(fetch.mock.calls[0][1]?.signal).toBeInstanceOf(AbortSignal);
    expect(weather).toMatchObject({ cloudCover: 0, precipitation: 'none' });
  });

  it('still reads a legacy wttr.in cache written to the home directory', async () => {
    writeFileSync(
      path.join(process.env.HOME as string, '.amaran-cli-weather.json'),
      JSON.stringify({ lat: 37.8, lon: -122.4, timestamp: Date.now(), data: cloudy })
    );
    const fetch = vi.fn();
    vi.stubGlobal('fetch', fetch);

    expect((await getWeatherData(37.8, -122.4)).source).toBe('cache');
    expect(fetch).not.toHaveBeenCalled();
  });

  it('hedges to wttr.in and returns live weather when Open-Meteo hangs', async () => {
    let openMeteoCalls = 0;
    let wttrCalls = 0;
    const fetch = vi.fn((url: string, init?: RequestInit) => {
      if (url.includes('open-meteo')) {
        openMeteoCalls += 1;
        return new Promise<Response>((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')));
        });
      }
      wttrCalls += 1;
      return new Promise<Response>((resolve) => setTimeout(() => resolve(new Response(JSON.stringify(cloudy))), 20));
    });
    vi.stubGlobal('fetch', fetch);

    const started = Date.now();
    const weather = await getWeatherData(37.8, -122.4, new Date(), false, 400);
    const elapsed = Date.now() - started;

    expect(openMeteoCalls).toBe(1);
    expect(wttrCalls).toBe(1);
    expect(weather.source).toBe('api');
    expect(weather.description).toBe('Overcast');
    expect(weather.cloudCover).toBeCloseTo(1.0);
    expect(elapsed).toBeLessThan(350);
  });

  it('coalesces concurrent cold-cache weather fetches into one network request', async () => {
    let calls = 0;
    const fetch = vi.fn(() => {
      calls += 1;
      return new Promise<Response>((resolve) =>
        setTimeout(() => resolve(new Response(JSON.stringify(openMeteoCloudy))), 40)
      );
    });
    vi.stubGlobal('fetch', fetch);

    const results = await Promise.all(Array.from({ length: 10 }, () => getWeatherData(37.8, -122.4)));

    expect(calls).toBe(1);
    for (const result of results) {
      expect(result.cloudCover).toBeCloseTo(0.65);
    }
  });

  it('invalidates the in-memory weather cache immediately on external file edit or deletion', async () => {
    const fetch = vi.fn(async () => new Response(JSON.stringify(openMeteoCloudy)));
    vi.stubGlobal('fetch', fetch);

    const first = await getWeatherData(37.8, -122.4);
    expect(first.cloudCover).toBeCloseTo(0.65);

    // Externally edit cache file with different cloud cover and bumped mtime
    const updated = {
      ...openMeteoCloudy,
      current: { ...openMeteoCloudy.current, cloud_cover: 20 },
    };
    const cacheFile = weatherCachePath();
    writeFileSync(cacheFile, JSON.stringify({ lat: 37.8, lon: -122.4, timestamp: Date.now(), data: updated }));
    const future = new Date(Date.now() + 5000);
    utimesSync(cacheFile, future, future);

    const afterEdit = await getWeatherData(37.8, -122.4);
    expect(afterEdit.source).toBe('cache');
    expect(afterEdit.cloudCover).toBeCloseTo(0.2);
    expect(fetch).toHaveBeenCalledTimes(1);

    // Delete cache file -> immediately refetches
    rmSync(cacheFile);
    const afterDelete = await getWeatherData(37.8, -122.4);
    expect(afterDelete.source).toBe('api');
    expect(afterDelete.cloudCover).toBeCloseTo(0.65);
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it('backs off repeated offline fetches and allows forceRefresh to bypass', async () => {
    let calls = 0;
    const fetch = vi.fn(async () => {
      calls += 1;
      throw new Error('network unreachable');
    });
    vi.stubGlobal('fetch', fetch);

    for (let i = 0; i < 5; i++) {
      const res = await getWeatherData(37.8, -122.4, new Date(), false, 100);
      expect(res).toMatchObject({ cloudCover: 0, precipitation: 'none', source: 'cache' });
    }
    // First attempt tries Open-Meteo + wttr.in fallback (2 calls); next 4 calls hit backoff (0 calls).
    expect(calls).toBe(2);

    // Explicit forceRefresh bypasses negative backoff
    await getWeatherData(37.8, -122.4, new Date(), false, 100, { forceRefresh: true });
    expect(calls).toBe(4);
  });

  it('invalidates the weather cache on immediate same-size racy-mtime external edit', async () => {
    const fetch = vi.fn(async () => new Response(JSON.stringify(openMeteoCloudy)));
    vi.stubGlobal('fetch', fetch);

    const first = await getWeatherData(37.8, -122.4);
    expect(first.cloudCover).toBeCloseTo(0.65);

    // Overwrite immediately in-place with the exact same byte length (65 -> 25) and no mtime bump
    const cacheFile = weatherCachePath();
    const before = readFileSync(cacheFile, 'utf8');
    const replaced = before.replace('"cloud_cover":65', '"cloud_cover":25').replace('[65,', '[25,');
    expect(replaced.length).toBe(before.length);
    writeFileSync(cacheFile, replaced);

    const second = await getWeatherData(37.8, -122.4);
    expect(second.source).toBe('cache');
    expect(second.cloudCover).toBeCloseTo(0.25);
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('enforces bounded caps on disk cache and negative backoff maps', async () => {
    const total = WEATHER_MAX_CACHE_ENTRIES + 20;
    const okFetch = vi.fn(async () => new Response(JSON.stringify(openMeteoCloudy)));
    vi.stubGlobal('fetch', okFetch);

    for (let i = 0; i < total; i++) {
      process.env.AMARAN_CLI_CONFIG_DIR = path.join(root, `cfg-${i}`);
      await getWeatherData(37.8, -122.4);
    }
    expect(getWeatherCacheStatsForTests().diskCacheCount).toBeLessThanOrEqual(WEATHER_MAX_CACHE_ENTRIES);

    const failFetch = vi.fn(async () => {
      throw new Error('offline');
    });
    vi.stubGlobal('fetch', failFetch);
    process.env.AMARAN_CLI_CONFIG_DIR = path.join(root, 'cfg-offline');
    for (let i = 0; i < total; i++) {
      await getWeatherData(10 + i * 0.2, -120, new Date(), false, 100);
    }
    expect(getWeatherCacheStatsForTests().negativeBackoffCount).toBeLessThanOrEqual(WEATHER_MAX_CACHE_ENTRIES);
  });
});
