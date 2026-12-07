import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { getWeatherData, weatherCachePath } from '../daylightSimulation/weatherUtil.js';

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

describe('weather cache', () => {
  let root: string;
  const env = { ...process.env };

  beforeEach(() => {
    root = mkdtempSync(path.join(tmpdir(), 'amaran-weather-'));
    process.env.HOME = path.join(root, 'home');
    process.env.AMARAN_CLI_CONFIG_DIR = path.join(root, 'config');
    mkdirSync(process.env.HOME);
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    process.env = { ...env };
    rmSync(root, { recursive: true, force: true });
  });

  it('caches in the config directory and serves later runs without fetching', async () => {
    const fetch = vi.fn(async () => new Response(JSON.stringify(cloudy)));
    vi.stubGlobal('fetch', fetch);

    expect((await getWeatherData(37.8, -122.4)).source).toBe('api');
    expect(existsSync(weatherCachePath())).toBe(true);
    expect((await getWeatherData(37.8, -122.4)).source).toBe('cache');
    expect(fetch).toHaveBeenCalledTimes(1);
  });

  it('accepts the current wttr.in format without localObsDateTime', async () => {
    const [current] = cloudy.current_condition;
    const { localObsDateTime: _dropped, ...rest } = current;
    const response = { ...cloudy, current_condition: [{ ...rest, observation_time: '03:12 PM' }] };
    vi.stubGlobal('fetch', async () => new Response(JSON.stringify(response)));

    const weather = await getWeatherData(37.8, -122.4);

    expect(weather.source).toBe('api');
    expect(weather.description).toBe('Overcast');
    expect(weather.effectiveTime).toBe('03:12 PM UTC');
  });

  it('keeps fetched weather when the cache cannot be written', async () => {
    writeFileSync(path.join(root, 'config'), 'not a directory');
    vi.stubGlobal('fetch', async () => new Response(JSON.stringify(cloudy)));

    const weather = await getWeatherData(37.8, -122.4);

    expect(weather.source).toBe('api');
    expect(weather.description).toBe('Overcast');
    expect(weather.cloudCover).toBeGreaterThan(0);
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

  it('still reads a cache written by older versions to the home directory', async () => {
    writeFileSync(
      path.join(process.env.HOME as string, '.amaran-cli-weather.json'),
      JSON.stringify({ lat: 37.8, lon: -122.4, timestamp: Date.now(), data: cloudy })
    );
    const fetch = vi.fn();
    vi.stubGlobal('fetch', fetch);

    expect((await getWeatherData(37.8, -122.4)).source).toBe('cache');
    expect(fetch).not.toHaveBeenCalled();
  });
});
