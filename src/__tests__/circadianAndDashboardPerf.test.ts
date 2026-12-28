import { EventEmitter } from 'node:events';
import { mkdirSync, mkdtempSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import type { IncomingMessage, ServerResponse } from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { gunzipSync } from 'node:zlib';
import { afterEach, describe, expect, it } from 'vitest';
import { colorToHSI, inferSimulatedKelvin, kelvinToHSI, SIMULATED_CCT_MAX, SIMULATED_CCT_MIN } from '../ble/colors.js';
import { type MeshLink, VerifiedController } from '../ble/controller.js';
import { readDashboardAsset, readDashboardAssetEntry } from '../ble/dashboard.js';
import { LocalLibrary } from '../ble/library.js';
import { createBleServer } from '../ble/server.js';
import type { MeshConfig } from '../ble/storage.js';
import type { Config } from '../config.js';
import { CurveType, calculateCCT, SolarDayCache } from '../daylightSimulation/cctUtil.js';
import { calculateCurrentCCT } from '../daylightSimulation/currentCct.js';
import { getCircadianDashboardStatus, getCircadianScheduleTable } from '../daylightSimulation/dashboardStatus.js';
import { interpolateMaxLux } from '../daylightSimulation/mathUtil.js';
import { ScheduleMaker } from '../daylightSimulation/scheduleMaker.js';
import { textSchedule } from '../daylightSimulation/textSchedule.js';

const tempDirs: string[] = [];

afterEach(() => {
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function invokeServer(
  server: ReturnType<typeof createBleServer>,
  urlPath: string,
  headers: Record<string, string> = {}
): Promise<{ status: number; headers: Record<string, string>; body: Buffer }> {
  return new Promise((resolve) => {
    const req = Object.assign(new EventEmitter(), {
      method: 'GET',
      url: urlPath,
      headers: { host: '127.0.0.1:2708', ...headers },
      setTimeout() {
        return this;
      },
    }) as unknown as IncomingMessage;
    const chunks: Buffer[] = [];
    let status = 200;
    const resHeaders: Record<string, string> = {};
    const res = Object.assign(new EventEmitter(), {
      destroyed: false,
      writableEnded: false,
      setTimeout() {
        return this;
      },
      writeHead(code: number, hdrs: Record<string, string> = {}) {
        status = code;
        for (const [k, v] of Object.entries(hdrs)) resHeaders[k.toLowerCase()] = v;
        return this;
      },
      write(chunk?: string | Buffer) {
        if (chunk !== undefined) chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
        return true;
      },
      end(chunk?: string | Buffer) {
        if (chunk !== undefined) chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
        this.writableEnded = true;
        resolve({ status, headers: resHeaders, body: Buffer.concat(chunks) });
      },
    }) as unknown as ServerResponse;
    server.emit('request', req, res);
  });
}

describe('10WH circadian, color, and dashboard HTTP optimizations', () => {
  it('hoisted SolarDayCache produces bit-for-bit identical results to uncached calculateCCT across all curves and solar midnight', async () => {
    const lat = 37.7852;
    const lon = -122.3874;
    const maxLux = { 2700: 9500, 3200: 11200, 4300: 13500, 5600: 15000, 6500: 14630 };
    const cfg: Config = {
      latitude: lat,
      longitude: lon,
      intensityMin: 5,
      intensityMax: 25,
      maxLux,
    };
    const maker = new ScheduleMaker({ loadConfig: () => cfg });
    const start = new Date('2026-06-21T00:00:00.000Z');
    const end = new Date('2026-06-22T06:00:00.000Z');
    const schedule = await maker.makeSchedule({
      date: '2026-06-21',
      startTime: start,
      endTime: end,
      intervalMinutes: 60,
      curves: 'all',
      cloudCover: 0.35,
      precipitation: 'rain',
    });

    const opts = {
      intensityMinPct: 5,
      intensityMaxPct: 25,
      maxLux,
      weather: { cloudCover: 0.35, precipitation: 'rain' as const },
    };
    for (const point of schedule.points) {
      for (const curveKey of schedule.curves) {
        const expected = calculateCCT(lat, lon, point.time, opts, CurveType[curveKey as keyof typeof CurveType]);
        expect(point.values.get(curveKey)).toEqual(expected);
      }
    }

    // Also verify SolarDayCache handles multiple solar cycles directly.
    const cache = new SolarDayCache(lat, lon);
    const d1 = new Date('2026-06-21T07:00:00.000Z');
    const d2 = new Date('2026-06-21T19:00:00.000Z');
    const d3 = new Date('2026-06-22T19:00:00.000Z');
    for (const d of [d1, d2, d3]) {
      const ctx = cache.pointContext(d);
      expect(calculateCCT(lat, lon, d, opts, CurveType.PHYSICS, ctx)).toEqual(
        calculateCCT(lat, lon, d, opts, CurveType.PHYSICS)
      );
    }
  });

  it('keeps calculateCurrentCCT originalResult identical with and without limitMaxLux', async () => {
    const config: Config = {
      latitude: 37.7852,
      longitude: -122.3874,
      intensityMin: 5,
      intensityMax: 80,
      maxLux: { 2700: 9500, 5600: 15000 },
    };
    const time = new Date('2026-06-21T19:00:00.000Z');
    const withoutLimit = await calculateCurrentCCT({ time }, { loadConfig: () => config });
    expect(withoutLimit.originalResult).toEqual(withoutLimit.result);
    expect(withoutLimit.originalResult).not.toBe(withoutLimit.result);

    const withLimit = await calculateCurrentCCT({ time, maxLux: '5000' }, { loadConfig: () => config });
    expect(withLimit.limitMaxLux).toBe(5000);
    expect(withLimit.originalResult).toEqual(withoutLimit.result);
    expect(withLimit.result.lightOutput).not.toEqual(withLimit.originalResult?.lightOutput);
  });

  it('caches interpolateMaxLux sorting without changing boundary or NaN handling', () => {
    const unsorted = { 6500: 9000, 2700: 8000, 5600: 10000 };
    expect(interpolateMaxLux(4150, unsorted)).toBeCloseTo(9000);
    expect(interpolateMaxLux(4150, unsorted)).toBeCloseTo(9000);
    expect(interpolateMaxLux(1000, unsorted)).toBe(8000);
    expect(interpolateMaxLux(9000, unsorted)).toBe(9000);
    expect(interpolateMaxLux(4000, {})).toBe(0);
    expect(interpolateMaxLux(4000, { 3200: 7500 })).toBe(7500);
  });

  it('matches calculateCurrentCCT for dashboardStatus daily schedule with and without maxLux, and invalidates cache on config or day changes', async () => {
    const baseNow = new Date('2026-09-13T20:00:00.000Z');
    const daemonView = () => ({
      enabled: true,
      intervalSeconds: 60,
      lastRunAt: '2026-09-13T19:59:30.000Z',
      lastTarget: { cct: 5400, intensity: 25 },
    });

    for (const maxLux of [undefined, { 2700: 9500, 5600: 15000 }]) {
      const cfg: Config = {
        latitude: 37.7852,
        longitude: -122.3874,
        defaultCurve: 'cie-daylight',
        intensityMin: 5,
        intensityMax: 25,
        maxLux,
        weather: false,
        circadianDaemon: { enabled: true, intervalSeconds: 60 },
      };
      const status1 = await getCircadianDashboardStatus({
        homeDir: '/nonexistent',
        now: baseNow,
        platform: 'darwin',
        loadConfig: () => cfg,
        daemonCircadian: daemonView,
      });
      const status2 = await getCircadianDashboardStatus({
        homeDir: '/nonexistent',
        now: new Date(baseNow.getTime() + 10_000),
        platform: 'darwin',
        loadConfig: () => cfg,
        daemonCircadian: daemonView,
      });
      expect(status2.schedule).toEqual(status1.schedule);

      // Verify sampled schedule points (midnight, morning, noon, evening) match direct calculateCurrentCCT.
      const uncappedCfg: Config = { ...cfg, intensityMax: 100 };
      for (const idx of [0, 32, 48, 64, 96]) {
        const pt = status1.schedule?.points[idx];
        expect(pt).toBeDefined();
        const t = new Date(pt?.time ?? '');
        const nat = await calculateCurrentCCT(
          { lat: cfg.latitude, lon: cfg.longitude, time: t, curve: 'cie-daylight', weather: false },
          { loadConfig: () => uncappedCfg }
        );
        const app = await calculateCurrentCCT(
          { lat: cfg.latitude, lon: cfg.longitude, time: t, curve: 'cie-daylight', weather: false },
          { loadConfig: () => cfg }
        );
        expect(pt?.cct).toBe(nat.result.cct);
        expect(pt?.intensity).toBe(nat.percent);
        expect(pt?.appliedIntensity).toBe(app.percent);
        expect(pt?.systemCapacityLux).toBe(nat.effectiveMaxLux);
      }

      // Changing intensityMax invalidates the cached schedule.
      const higherCap = await getCircadianDashboardStatus({
        homeDir: '/nonexistent',
        now: new Date(baseNow.getTime() + 20_000),
        platform: 'darwin',
        loadConfig: () => ({ ...cfg, intensityMax: 60 }),
        daemonCircadian: daemonView,
      });
      expect(higherCap.schedule?.intensityLimit).toBe(60);
      expect(Math.max(...(higherCap.schedule?.points.map((p) => p.appliedIntensity) ?? []))).toBeGreaterThan(25);
    }
  });

  it('formats textSchedule times identically to toLocaleTimeString across single and multi-curve output', async () => {
    const maker = new ScheduleMaker({ loadConfig: () => ({ latitude: 37.7852, longitude: -122.3874 }) });
    const multi = await maker.makeSchedule({ date: '2026-06-21', intervalMinutes: 60, curves: 'hann,cie-daylight' });
    const rendered = textSchedule(multi, { interval: '60', stripAnsi: true });
    for (const point of multi.points) {
      const expectedTime = point.time.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
      expect(rendered).toContain(expectedTime);
    }
    const single = await maker.makeSchedule({ date: '2026-06-21', intervalMinutes: 120, curves: 'cie-daylight' });
    const renderedSingle = textSchedule(single, { interval: '120', stripAnsi: true });
    for (const point of single.points) {
      const expectedTime = point.time.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' });
      expect(renderedSingle).toContain(expectedTime);
    }
  });

  it('matches reference kelvinToHSI (2501..7499K) and inferSimulatedKelvin across the full 360x101 hue/sat grid', () => {
    // 1. Mid-range kelvinToHSI direct RGB->HSI parity vs hex roundtrip.
    for (let k = 2501; k <= 7499; k++) {
      const temp = k / 100;
      const red = temp <= 66 ? 255 : 329.698727446 * (temp - 60) ** -0.1332047592;
      const green =
        temp <= 66 ? 99.4708025861 * Math.log(temp) - 161.1195681661 : 288.1221695283 * (temp - 60) ** -0.0755148492;
      const blue = temp >= 66 ? 255 : temp <= 19 ? 0 : 138.5177312231 * Math.log(temp - 10) - 305.0447927307;
      const hex = [red, green, blue]
        .map((v) =>
          Math.max(0, Math.min(255, Math.round(v)))
            .toString(16)
            .padStart(2, '0')
        )
        .join('');
      expect(kelvinToHSI(k)).toEqual(colorToHSI(hex));
    }

    // 2. Full 360 x 101 grid equivalence for 150c and ray-120c.
    const low150 = [
      { kelvin: 1000, hue: 32, saturation: 90 },
      { kelvin: 1200, hue: 31, saturation: 84 },
      { kelvin: 1500, hue: 30, saturation: 72 },
      { kelvin: 2000, hue: 31, saturation: 58 },
      { kelvin: 2200, hue: 32, saturation: 47 },
      { kelvin: 2400, hue: 33, saturation: 36 },
      { kelvin: 2500, hue: 33, saturation: 36 },
    ];
    const lowRay = [
      { kelvin: 1000, hue: 16, saturation: 99 },
      { kelvin: 1200, hue: 17, saturation: 98 },
      { kelvin: 1500, hue: 20, saturation: 97 },
      { kelvin: 2000, hue: 24, saturation: 93 },
      { kelvin: 2200, hue: 28, saturation: 89 },
      { kelvin: 2500, hue: 30, saturation: 86 },
    ];
    const high = [
      { kelvin: 7500, hue: 200, saturation: 20 },
      { kelvin: 9000, hue: 210, saturation: 20 },
      { kelvin: 12000, hue: 220, saturation: 20 },
      { kelvin: 16000, hue: 220, saturation: 22 },
      { kelvin: 20000, hue: 220, saturation: 24 },
    ];
    const grid150 = new Map<number, { hue: number; saturation: number }>();
    const gridRay = new Map<number, { hue: number; saturation: number }>();
    for (let k = SIMULATED_CCT_MIN; k <= SIMULATED_CCT_MAX; k += 100) {
      grid150.set(k, kelvinToHSI(k));
      gridRay.set(k, kelvinToHSI(k, 'ray-120c'));
    }
    const brute = (
      hue: number,
      sat: number,
      nativeMin: number,
      nativeMax: number,
      model?: string
    ): number | undefined => {
      const anchors = [...(model === 'ray-120c' ? lowRay : low150), ...high];
      const anchor = anchors.find(
        (c) => (c.kelvin < nativeMin || c.kelvin > nativeMax) && c.hue === hue && c.saturation === sat
      );
      if (anchor) return anchor.kelvin;
      const grid = model === 'ray-120c' ? gridRay : grid150;
      let best: { kelvin: number; distance: number } | undefined;
      for (let k = SIMULATED_CCT_MIN; k <= SIMULATED_CCT_MAX; k += 100) {
        if (k >= nativeMin && k <= nativeMax) continue;
        const t = grid.get(k);
        if (!t) continue;
        const d = Math.abs(t.hue - hue) + Math.abs(t.saturation - sat);
        if (!best || d < best.distance) best = { kelvin: k, distance: d };
      }
      if (best?.distance === 0) return best.kelvin;
      return model === 'ray-120c' ? brute(hue, sat, nativeMin, nativeMax) : undefined;
    };

    for (let hue = 0; hue < 360; hue++) {
      for (let sat = 0; sat <= 100; sat++) {
        expect(inferSimulatedKelvin(hue, sat, 2500, 7500, '150c')).toBe(brute(hue, sat, 2500, 7500, '150c'));
        expect(inferSimulatedKelvin(hue, sat, 2300, 10000, 'ray-120c')).toBe(brute(hue, sat, 2300, 10000, 'ray-120c'));
      }
    }

    // Edge cases: non-integer / out-of-bounds
    expect(inferSimulatedKelvin(undefined, 50, 2500, 7500)).toBeUndefined();
    expect(inferSimulatedKelvin(-1, 50, 2500, 7500)).toBeUndefined();
    expect(inferSimulatedKelvin(360, 50, 2500, 7500)).toBeUndefined();
    expect(inferSimulatedKelvin(32, 101, 2500, 7500)).toBeUndefined();
    expect(inferSimulatedKelvin(32.5, 90, 2500, 7500)).toBeUndefined();
  });

  it('serves cached static assets with ETag/304, gzip, live mtime invalidation, and resilient header parsing (200 lights)', async () => {
    const customDir = mkdtempSync(path.join(tmpdir(), 'amaran-dash-http-'));
    tempDirs.push(customDir);
    mkdirSync(path.join(customDir, 'fonts'), { recursive: true });
    const bigJs = `// dashboard v1\n${'console.log("hello world");\n'.repeat(120)}`;
    const jsPath = path.join(customDir, 'dashboard.js');
    writeFileSync(jsPath, bigJs);
    writeFileSync(path.join(customDir, 'dashboard.html'), '<!doctype html><p>v1</p>');
    writeFileSync(
      path.join(customDir, 'fonts', 'atkinson-hyperlegible-next-latin-400.woff2'),
      Buffer.from('wOF2mockfontdata')
    );
    // Backdate mtime so the first read settles into the non-racy cache path.
    const oldTime = new Date(Date.now() - 60_000);
    utimesSync(jsPath, oldTime, oldTime);

    const lights = Array.from({ length: 200 }, (_, i) => ({
      key: `light-${i}`,
      name: `Studio Light ${i}`,
      address: 10 + i,
      mac: `AA:BB:CC:DD:${String(Math.floor(i / 256)).padStart(2, '0')}:${String(i % 256).padStart(2, '0')}`,
      model: (i % 3 === 0 ? '150c' : i % 3 === 1 ? 'ray-120c' : '200x-s') as '150c' | 'ray-120c' | '200x-s',
    }));
    const meshConfig: MeshConfig = {
      netKey: '7dd7364cd842ad18c17c2b820c84c3d6',
      appKey: '63964771734fbd76e3b40519d1d94a48',
      source: 32766,
      lights,
    };
    const fakeLink: MeshLink = {
      ready: true,
      connect: async () => undefined,
      disconnect: async () => undefined,
      send: async () => undefined,
      readState: async () => ({
        sleep: false,
        intensity: 500,
        mode: 'cct',
        cct: 4500,
        observedAt: new Date().toISOString(),
      }),
    };
    const controller = new VerifiedController(meshConfig, fakeLink, new LocalLibrary());
    const cfg: Config = { latitude: 37.7852, longitude: -122.3874, intensityMin: 5, intensityMax: 25 };
    const server = createBleServer(controller, new LocalLibrary(), {
      dashboardDir: customDir,
      circadianTable: (params) => getCircadianScheduleTable(params, { loadConfig: () => cfg }),
    });

    // 1. Plain GET returns ETag, Vary, Cache-Control: no-store, uncompressed body.
    const plain = await invokeServer(server, '/dashboard.js');
    expect(plain.status).toBe(200);
    expect(plain.headers['cache-control']).toBe('no-store');
    expect(plain.headers.vary).toBe('Accept-Encoding');
    expect(plain.headers['content-encoding']).toBeUndefined();
    expect(plain.headers.etag).toMatch(/^W\/"[0-9a-f]{32}"$/);
    expect(plain.body.toString('utf8')).toBe(bigJs);

    // 2. If-None-Match returns 304 Not Modified with empty body (exact, strong, multi-tag, wildcard).
    const strongTag = plain.headers.etag.slice(2);
    for (const inm of [plain.headers.etag, strongTag, `"other", ${plain.headers.etag}`, '*']) {
      const hit304 = await invokeServer(server, '/dashboard.js', { 'if-none-match': inm });
      expect(hit304.status).toBe(304);
      expect(hit304.body.length).toBe(0);
      expect(hit304.headers.etag).toBe(plain.headers.etag);
    }

    // 3. Garbage / mismatched If-None-Match returns 200 OK cleanly.
    for (const inm of ['', ',,,', '"wrong"', 'W/"0000"', 'not-an-etag']) {
      const miss = await invokeServer(server, '/dashboard.js', { 'if-none-match': inm });
      expect(miss.status).toBe(200);
      expect(miss.body.toString('utf8')).toBe(bigJs);
    }

    // 4. Accept-Encoding: gzip returns pre-compressed gzip payload; gzip;q=0 and garbage return plain.
    const gzipped = await invokeServer(server, '/dashboard.js', { 'accept-encoding': 'br, gzip;q=0.8' });
    expect(gzipped.status).toBe(200);
    expect(gzipped.headers['content-encoding']).toBe('gzip');
    expect(gzipped.body.length).toBeLessThan(plain.body.length);
    expect(gunzipSync(gzipped.body).toString('utf8')).toBe(bigJs);

    for (const badAe of ['gzip;q=0', 'gzip;q=0.000', 'gzip;q=bogus', 'br, deflate', ';;;garbage;;;']) {
      const res = await invokeServer(server, '/dashboard.js', { 'accept-encoding': badAe });
      expect(res.status).toBe(200);
      expect(res.headers['content-encoding']).toBeUndefined();
      expect(res.body.toString('utf8')).toBe(bigJs);
    }

    // 5. Binary font asset is NOT gzipped, still supports ETag & 304.
    const font = await invokeServer(server, '/fonts/atkinson-hyperlegible-next-latin-400.woff2', {
      'accept-encoding': 'gzip',
    });
    expect(font.status).toBe(200);
    expect(font.headers['content-encoding']).toBeUndefined();
    expect(font.headers['cache-control']).toBe('public, max-age=31536000, immutable');
    const font304 = await invokeServer(server, '/fonts/atkinson-hyperlegible-next-latin-400.woff2', {
      'if-none-match': font.headers.etag,
    });
    expect(font304.status).toBe(304);

    // 6. Live disk edit while server is running invalidates cache & ETag immediately!
    const bigJsV2 = `// dashboard v2\n${'console.log("hello world");\n'.repeat(120)}`;
    writeFileSync(jsPath, bigJsV2);
    expect(readDashboardAsset('dashboard.js', customDir)).toBe(bigJsV2);
    const updated = await invokeServer(server, '/dashboard.js', { 'if-none-match': plain.headers.etag });
    expect(updated.status).toBe(200);
    expect(updated.headers.etag).not.toBe(plain.headers.etag);
    expect(updated.body.toString('utf8')).toBe(bigJsV2);
    expect(readDashboardAssetEntry('dashboard.js', customDir).etag).toBe(updated.headers.etag);

    // 7. Large JSON payloads (/health with 200 lights, /dashboard/circadian/table) compress cleanly with gzip.
    const healthPlain = await invokeServer(server, '/health');
    const healthGzip = await invokeServer(server, '/health', { 'accept-encoding': 'gzip' });
    expect(healthPlain.headers['content-encoding']).toBeUndefined();
    expect(healthGzip.headers['content-encoding']).toBe('gzip');
    expect(healthGzip.headers.vary).toBe('Accept-Encoding');
    expect(healthGzip.body.length).toBeLessThan(healthPlain.body.length / 10);
    expect(gunzipSync(healthGzip.body).equals(healthPlain.body)).toBe(true);

    const tablePlain = await invokeServer(server, '/dashboard/circadian/table?date=2026-06-21&interval=30&curves=all');
    const tableGzip = await invokeServer(server, '/dashboard/circadian/table?date=2026-06-21&interval=30&curves=all', {
      'accept-encoding': 'gzip',
    });
    expect(tableGzip.headers['content-encoding']).toBe('gzip');
    expect(tableGzip.body.length).toBeLessThan(tablePlain.body.length / 4);
    expect(gunzipSync(tableGzip.body).equals(tablePlain.body)).toBe(true);
  });

  it('recomputes interpolateMaxLux when calibration map mutates and disables clamping for empty maxLux maps', async () => {
    const mutable: Record<number, number> = { 2700: 8000, 5600: 10000 };
    expect(interpolateMaxLux(2700, mutable)).toBe(8000);
    mutable[2700] = 4000;
    expect(interpolateMaxLux(2700, mutable)).toBe(4000);

    const cfg: Config = {
      latitude: 37.7749,
      longitude: -122.4194,
      locationName: 'Test City',
      locationSource: 'manual',
      defaultCurve: 'hann',
      intensityMin: 0,
      intensityMax: 50,
      maxLux: {},
      weather: false,
      circadianDaemon: { enabled: true, intervalSeconds: 60 },
    };
    const dash = await getCircadianDashboardStatus({
      homeDir: '/nonexistent',
      now: new Date('2026-06-21T19:30:00.000Z'),
      platform: 'darwin',
      loadConfig: () => cfg,
    });
    const midDayPoint = dash.schedule?.points.find((p) => p.intensity >= 55 && p.intensity <= 90);
    expect(midDayPoint).toBeDefined();
    // With empty maxLux: {} (zero effective capacity), peak intensity at 50% cap
    // scales by intensityMaxPct rather than clamping the 100%-peak natural curve at 50%.
    expect(midDayPoint?.appliedIntensity).toBeCloseTo((midDayPoint?.intensity ?? 0) / 2, 1);
  });
});
