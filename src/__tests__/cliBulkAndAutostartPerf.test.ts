import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';
import { Command } from 'commander';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { WebSocketServer } from 'ws';
import registerAutoCct from '../commands/daylightSimulation/autoCct.js';
import registerPrintSchedule from '../commands/daylightSimulation/printSchedule.js';
import { readFileTail, readLastLogLines } from '../commands/daylightSimulation/service.js';
import registerSimulateSchedule from '../commands/daylightSimulation/simulateSchedule.js';
import registerBle from '../commands/deviceControl/ble.js';
import registerCct from '../commands/deviceControl/cct.js';
import registerColor from '../commands/deviceControl/color.js';
import registerEffect from '../commands/deviceControl/effect.js';
import registerFan from '../commands/deviceControl/fan.js';
import registerHsi from '../commands/deviceControl/hsi.js';
import registerIntensity from '../commands/deviceControl/intensity.js';
import registerPower from '../commands/deviceControl/power.js';
import { streamProgramSamples } from '../commands/deviceControl/program.js';
import { graphSchedule } from '../daylightSimulation/graphSchedule.js';
import { ScheduleMaker } from '../daylightSimulation/scheduleMaker.js';
import * as textScheduleMod from '../daylightSimulation/textSchedule.js';
import { waitForDesktopWebSocket } from '../deviceControl/autostart.js';
import BleHttpController from '../deviceControl/bleHttpControl.js';
import LightController from '../deviceControl/lightControl.js';
import type { CommandDeps, Device, LightController as LightControllerType } from '../deviceControl/types.js';

function createBleDeps(baseUrl: string): CommandDeps {
  return {
    createController: async (url) => BleHttpController.connect(url || baseUrl),
    findDevice: (controller: LightControllerType, query: string): Device | null =>
      controller.getDevices().find((d) => d.node_id === query || d.id === query) ?? null,
    asyncCommand:
      <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
      (...args: T) =>
        fn(...args),
    loadConfig: () => ({ bleUrl: baseUrl }),
  };
}

describe('BLE bulk --get all, effect batching, and bounded ble info', () => {
  let server: http.Server | undefined;
  let baseUrl = '';
  const requests: Array<{ method: string; path: string; body?: unknown }> = [];

  afterEach(async () => {
    if (server) {
      server.closeAllConnections?.();
      await new Promise<void>((resolve) => server?.close(() => resolve()));
      server = undefined;
    }
    requests.length = 0;
  });

  async function startMockBle(options: {
    count?: number;
    disconnectedKeys?: string[];
    dashboardStatus?: boolean;
    failDashboardStatus?: boolean;
    dropAfterHealth?: boolean;
    batch?: boolean;
    sparse?: boolean;
    infoDelayMs?: number;
    onInfoConcurrency?: (current: number) => void;
    allInfoStatus?: number;
    allInfoError?: string;
    allInfoRawBody?: string;
  }) {
    const count = options.count ?? 3;
    const disconnectedSet = new Set(options.disconnectedKeys ?? []);
    const lights = Array.from({ length: count }, (_, i) => {
      const key = `light-${i + 1}`;
      return {
        key,
        name: `Light ${i + 1}`,
        model: '150c',
        disconnected: disconnectedSet.has(key),
        capabilities: { cct_support: true, cct_min: 2500, cct_max: 7500, hsi_support: true },
      };
    });
    const states: Record<string, Record<string, unknown>> = {};
    for (const l of lights) {
      if (l.disconnected) continue;
      states[l.key] = options.sparse
        ? { sleep: false, intensity: 400, mode: 'effect', effect: 'fire', observedAt: '2026-01-01T00:00:00Z' }
        : { sleep: false, intensity: 500, mode: 'cct', cct: 4800, observedAt: '2026-01-01T00:00:00Z' };
    }

    let inFlightInfo = 0;
    server = http.createServer(async (req, res) => {
      const p = (req.url || '/').split('?')[0];
      let body: unknown;
      if (req.method === 'POST') {
        const chunks: Buffer[] = [];
        for await (const c of req) chunks.push(Buffer.from(c));
        const raw = Buffer.concat(chunks).toString('utf8');
        body = raw ? JSON.parse(raw) : undefined;
      }
      requests.push({ method: req.method || 'GET', path: p, body });

      if (p === '/') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            daemon: true,
            protocolVersion: 2,
            connected: true,
            features: {
              state: true,
              dashboardStatus: options.dashboardStatus ?? true,
              batch: options.batch ?? true,
              effects: true,
              productInfo: true,
            },
            lights,
            groups: [],
          })
        );
        return;
      }

      if (options.dropAfterHealth) {
        req.socket.destroy();
        return;
      }

      if (p === '/dashboard/status') {
        if (options.failDashboardStatus) {
          res.writeHead(503, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: false, error: 'Temporarily unavailable' }));
          return;
        }
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            verified: true,
            result: { version: 1, updatedAt: '2026-01-01T00:00:00Z', connected: true, lighting: states, fans: {} },
          })
        );
        return;
      }

      if (p === '/batch' && req.method === 'POST') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, verified: true, result: { ok: true } }));
        return;
      }

      if (p.startsWith('/lights/') && p.endsWith('/state')) {
        const key = decodeURIComponent(p.slice('/lights/'.length, -'/state'.length));
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, result: states[key] }));
        return;
      }

      if (p.startsWith('/lights/') && p.endsWith('/info')) {
        const key = decodeURIComponent(p.slice('/lights/'.length, -'/info'.length));
        if (key === 'all') {
          if (options.allInfoStatus && options.allInfoStatus !== 200) {
            if (options.allInfoRawBody !== undefined) {
              res.writeHead(options.allInfoStatus, { 'content-type': 'text/plain' });
              res.end(options.allInfoRawBody);
              return;
            }
            res.writeHead(options.allInfoStatus, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ ok: false, error: options.allInfoError ?? 'Not found' }));
            return;
          }
          if (options.infoDelayMs) {
            await new Promise((r) => setTimeout(r, options.infoDelayMs));
          }
          const result: Record<string, unknown> = {};
          for (const l of lights) {
            if (!l.disconnected) result[l.key] = { key: l.key, firmware: '2.0.0' };
          }
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: true, verified: true, result }));
          return;
        }
        inFlightInfo++;
        options.onInfoConcurrency?.(inFlightInfo);
        if (options.infoDelayMs) {
          await new Promise((r) => setTimeout(r, options.infoDelayMs));
        }
        inFlightInfo--;
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, result: { key, firmware: '2.0.0' } }));
        return;
      }

      if (p.startsWith('/lights/') && req.method === 'POST') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, verified: true, result: { ok: true } }));
        return;
      }

      res.writeHead(404, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error: 'not found' }));
    });

    await new Promise<void>((resolve) => server?.listen(0, '127.0.0.1', resolve));
    const addr = server.address();
    if (!addr || typeof addr !== 'object') throw new Error('expected HTTP address');
    baseUrl = `http://127.0.0.1:${addr.port}`;
  }

  it.each([
    { name: 'cct', reg: registerCct, argv: ['cct', '--get', 'all'], expectLine: '4800K at 50% intensity' },
    { name: 'intensity', reg: registerIntensity, argv: ['intensity', '--get', 'all'], expectLine: '50%' },
    { name: 'on', reg: registerPower, argv: ['on', '--get', 'all'], expectLine: 'ON' },
    { name: 'off', reg: registerPower, argv: ['off', '--get', 'all'], expectLine: 'ON' },
    { name: 'hsi', reg: registerHsi, argv: ['hsi', '--get', 'all'], expectLine: 'Intensity: 50% (HSI unknown)' },
    { name: 'color', reg: registerColor, argv: ['color', '--get', 'all'], expectLine: 'Intensity: 40%' },
  ])('uses 1 bulk /dashboard/status call for $name --get all and skips disconnected lights', async ({
    name,
    reg,
    argv,
    expectLine,
  }) => {
    await startMockBle({ count: 3, disconnectedKeys: ['light-2'], sparse: name === 'color' });
    const program = new Command();
    program.exitOverride();
    reg(program, createBleDeps(baseUrl));

    const logs: string[] = [];
    const spy = vi.spyOn(console, 'log').mockImplementation((...args) => logs.push(args.join(' ')));
    try {
      await program.parseAsync(['node', 'test', ...argv, '--backend', 'ble', '--url', baseUrl]);
      expect(requests.map((r) => r.path)).toEqual(['/', '/dashboard/status']);
      expect(logs[0]).toContain('Light 1');
      expect(logs[0]).toContain(expectLine);
      expect(logs[1]).toContain('Light 2');
      expect(logs[1]).toContain('Disconnected (away)');
      expect(logs[2]).toContain('Light 3');
      expect(logs[2]).toContain(expectLine);
    } finally {
      spy.mockRestore();
    }
  });

  it('skips /dashboard/status for single BLE light and skips fallback double/triple reads on hsi and color', async () => {
    await startMockBle({ count: 1, sparse: true });
    const spy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      const p1 = new Command();
      p1.exitOverride();
      registerHsi(p1, createBleDeps(baseUrl));
      await p1.parseAsync(['node', 'test', 'hsi', '--get', 'all', '--backend', 'ble', '--url', baseUrl]);
      expect(requests.map((r) => r.path)).toEqual(['/', '/lights/light-1/state']);

      requests.length = 0;
      const p2 = new Command();
      p2.exitOverride();
      registerColor(p2, createBleDeps(baseUrl));
      await p2.parseAsync(['node', 'test', 'color', '--get', 'all', '--backend', 'ble', '--url', baseUrl]);
      expect(requests.map((r) => r.path)).toEqual(['/', '/lights/light-1/state']);
    } finally {
      spy.mockRestore();
    }
  });

  it('falls back to per-light state reads on /dashboard/status 503 and surfaces dropped connections cleanly', async () => {
    await startMockBle({ count: 2, failDashboardStatus: true, sparse: true });
    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    try {
      const p1 = new Command();
      p1.exitOverride();
      registerColor(p1, createBleDeps(baseUrl));
      await p1.parseAsync(['node', 'test', 'color', '--get', 'all', '--backend', 'ble', '--url', baseUrl]);
      expect(requests.map((r) => r.path)).toEqual([
        '/',
        '/dashboard/status',
        '/lights/light-1/state',
        '/lights/light-2/state',
      ]);
    } finally {
      logSpy.mockRestore();
      errSpy.mockRestore();
    }

    await new Promise<void>((r) => server?.close(() => r()));
    server = undefined;
    requests.length = 0;

    await startMockBle({ count: 2, dropAfterHealth: true });
    const logSpy2 = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const errSpy2 = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    try {
      const p2 = new Command();
      p2.exitOverride();
      registerCct(p2, createBleDeps(baseUrl));
      await expect(
        p2.parseAsync(['node', 'test', 'cct', '--get', 'all', '--backend', 'ble', '--url', baseUrl])
      ).rejects.toThrow(/Unable to reach BLE backend/);
    } finally {
      logSpy2.mockRestore();
      errSpy2.mockRestore();
    }
  });

  it('routes effect speed, animation-speed, and intensity all through /batch (converting intensity to percent)', async () => {
    await startMockBle({ count: 4, batch: true });
    const spy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      const program = new Command();
      program.exitOverride();
      registerEffect(program, createBleDeps(baseUrl));

      await program.parseAsync(['node', 'test', 'effect', 'speed', 'all', '7', '--url', baseUrl]);
      expect(requests.at(-1)).toEqual({
        method: 'POST',
        path: '/batch',
        body: { targets: 'all', action: 'effect-speed', args: { value: 7 }, broadcast: false },
      });

      await program.parseAsync(['node', 'test', 'effect', 'animation-speed', 'all', '4', '--url', baseUrl]);
      expect(requests.at(-1)).toEqual({
        method: 'POST',
        path: '/batch',
        body: { targets: 'all', action: 'effect-animation-speed', args: { value: 4 }, broadcast: false },
      });

      await program.parseAsync(['node', 'test', 'effect', 'intensity', 'all', '500', '--url', baseUrl]);
      expect(requests.at(-1)).toEqual({
        method: 'POST',
        path: '/batch',
        body: { targets: 'all', action: 'effect-intensity', args: { value: 50 }, broadcast: false },
      });
    } finally {
      spy.mockRestore();
    }
  });

  it('routes ble info (all) through 1 GET /lights/all/info call and preserves output format and order', async () => {
    await startMockBle({ count: 10, batch: true, disconnectedKeys: ['light-3'] });
    const program = new Command();
    program.exitOverride();
    registerBle(program, createBleDeps(baseUrl));

    const printed: Array<[string, string]> = [];
    const spy = vi.spyOn(console, 'log').mockImplementation((first: unknown, second: unknown) => {
      printed.push([String(first), String(second)]);
    });
    try {
      await program.parseAsync(['node', 'test', 'ble', 'info', '--url', baseUrl]);
      expect(requests.map((r) => r.path)).toEqual(['/', '/lights/all/info']);
      const expectedIds = Array.from({ length: 10 }, (_, i) => `light-${i + 1}`).filter((id) => id !== 'light-3');
      expect(printed.map(([id]) => id)).toEqual(expectedIds);
      expect(JSON.parse(printed[0][1])).toEqual({ data: { key: 'light-1', firmware: '2.0.0' } });
    } finally {
      spy.mockRestore();
    }
  });

  it('falls back cleanly to bounded per-light /lights/:id/info on legacy daemons (no batch, 404/405, 400 Unknown fixture) and propagates 503', async () => {
    let peakConcurrency = 0;
    await startMockBle({
      count: 10,
      batch: false,
      infoDelayMs: 25,
      onInfoConcurrency: (c) => {
        if (c > peakConcurrency) peakConcurrency = c;
      },
    });
    const program = new Command();
    program.exitOverride();
    registerBle(program, createBleDeps(baseUrl));
    const printedIds: string[] = [];
    const spy = vi.spyOn(console, 'log').mockImplementation((first: unknown) => {
      printedIds.push(String(first));
    });
    try {
      await program.parseAsync(['node', 'test', 'ble', 'info', '--url', baseUrl]);
      expect(requests.filter((r) => r.path === '/lights/all/info')).toHaveLength(0);
      expect(peakConcurrency).toBeGreaterThan(1);
      expect(peakConcurrency).toBeLessThanOrEqual(6);
      expect(printedIds).toEqual(Array.from({ length: 10 }, (_, i) => `light-${i + 1}`));
    } finally {
      spy.mockRestore();
      await new Promise<void>((r) => server?.close(() => r()));
      server = undefined;
      requests.length = 0;
    }

    for (const [status, error, rawBody] of [
      [404, 'Unknown BLE API route', undefined],
      [405, 'Method not allowed', undefined],
      [400, 'Unknown fixture: all', undefined],
      [404, undefined, 'Not Found'],
      [405, undefined, ''],
    ] as const) {
      await startMockBle({
        count: 3,
        batch: true,
        allInfoStatus: status,
        allInfoError: error,
        allInfoRawBody: rawBody,
      });
      const p = new Command();
      p.exitOverride();
      registerBle(p, createBleDeps(baseUrl));
      const ids: string[] = [];
      const logSpy = vi.spyOn(console, 'log').mockImplementation((first: unknown) => ids.push(String(first)));
      try {
        await p.parseAsync(['node', 'test', 'ble', 'info', '--url', baseUrl]);
        expect(requests.map((r) => r.path)).toEqual([
          '/',
          '/lights/all/info',
          '/lights/light-1/info',
          '/lights/light-2/info',
          '/lights/light-3/info',
        ]);
        expect(ids).toEqual(['light-1', 'light-2', 'light-3']);
      } finally {
        logSpy.mockRestore();
        await new Promise<void>((r) => server?.close(() => r()));
        server = undefined;
        requests.length = 0;
      }
    }

    await startMockBle({ count: 4, batch: true, allInfoStatus: 503, allInfoError: 'Bluetooth is offline' });
    const p503 = new Command();
    p503.exitOverride();
    registerBle(p503, createBleDeps(baseUrl));
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    try {
      await expect(p503.parseAsync(['node', 'test', 'ble', 'info', '--url', baseUrl])).rejects.toThrow(
        /Bluetooth is offline/
      );
      expect(requests.map((r) => r.path)).toEqual(['/', '/lights/all/info']);
    } finally {
      errSpy.mockRestore();
    }
  });
});

describe('Desktop WS parallel --get all, fan info, and auto-cct getSleepStatus', () => {
  it('runs Desktop fan info and --get all concurrently while preserving device order', async () => {
    const devices = Array.from({ length: 5 }, (_, i) => ({
      node_id: `400J5-L000${i + 1}`,
      device_name: `Light ${i + 1}`,
    }));
    const wss = new WebSocketServer({ host: '127.0.0.1', port: 0 });
    await new Promise<void>((resolve) => wss.once('listening', () => resolve()));
    const addr = wss.address();
    if (!addr || typeof addr !== 'object') throw new Error('expected WS address');

    wss.on('connection', (ws) => {
      ws.on('message', async (raw) => {
        const cmd = JSON.parse(raw.toString()) as { type: string; node_id?: string };
        if (cmd.type === 'get_device_list') {
          ws.send(JSON.stringify({ code: 0, message: 'OK', request: { type: cmd.type }, data: { data: devices } }));
          return;
        }
        await new Promise((r) => setTimeout(r, 40));
        const data =
          cmd.type === 'get_fan_mode'
            ? 1
            : cmd.type === 'get_fan_speed'
              ? 1200
              : cmd.type === 'get_cct'
                ? { cct: 5000, intensity: 600 }
                : {};
        ws.send(
          JSON.stringify({
            code: 0,
            message: 'OK',
            request: { type: cmd.type, node_id: cmd.node_id },
            node_id: cmd.node_id,
            data,
          })
        );
      });
    });

    const createWs = async () => {
      const c = new LightController(`ws://127.0.0.1:${addr.port}`, 'test', undefined, false);
      await new Promise<void>((resolve, reject) => c.getDeviceList((ok, m) => (ok ? resolve() : reject(new Error(m)))));
      return c;
    };
    const deps: CommandDeps = {
      createController: createWs,
      findDevice: () => null,
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: () => ({}),
    };

    const logs: string[] = [];
    const spy = vi.spyOn(console, 'log').mockImplementation((...args) => logs.push(args.join(' ')));
    try {
      const fanProgram = new Command();
      fanProgram.exitOverride();
      registerFan(fanProgram, deps);
      const t0 = performance.now();
      await fanProgram.parseAsync(['node', 'test', 'fan', 'info']);
      const fanMs = performance.now() - t0;
      // 5 lights * 2 sequential calls * 40ms would be >= 400ms; parallel should be ~40-150ms
      expect(fanMs).toBeLessThan(260);
      expect(logs.filter((l) => l.includes('Fan Information for'))).toEqual(
        devices.map((d) => expect.stringContaining(d.device_name))
      );

      logs.length = 0;
      const cctProgram = new Command();
      cctProgram.exitOverride();
      registerCct(cctProgram, deps);
      const t1 = performance.now();
      await cctProgram.parseAsync(['node', 'test', 'cct', '--get', 'all']);
      const cctMs = performance.now() - t1;
      expect(cctMs).toBeLessThan(180);
      expect(logs).toEqual(devices.map((d) => expect.stringContaining(d.device_name)));
    } finally {
      spy.mockRestore();
      for (const c of wss.clients) c.terminate();
      await new Promise<void>((resolve) => wss.close(() => resolve()));
    }
  });

  it('checks Desktop auto-cct getSleepStatus concurrently across lights', async () => {
    const dispatched: string[] = [];
    const resolvers: Array<() => void> = [];
    const setCCT = vi.fn((_id: string, _c: number, _i: number, cb?: (ok: boolean, msg: string) => void) =>
      cb?.(true, 'ok')
    );
    const controllerStub = {
      getDevices: () => [
        { node_id: '400J5-A0001', device_name: 'L1' },
        { node_id: '400J5-A0002', device_name: 'L2' },
        { node_id: '400J5-A0003', device_name: 'L3' },
      ],
      getLightSleepStatus: (id: string, cb: (ok: boolean, msg: string, data?: unknown) => void) => {
        dispatched.push(id);
        resolvers.push(() => cb(true, 'ok', { sleep: id === '400J5-A0002' }));
        if (dispatched.length === 3) {
          for (const resolve of resolvers) resolve();
        }
      },
      setCCT,
      disconnect: async () => undefined,
    };
    vi.stubEnv('AMARAN_DESKTOP_THROTTLE_MS', '0');
    const spy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      const program = new Command();
      program.exitOverride();
      registerAutoCct(program, {
        createController: async () => controllerStub as unknown as LightControllerType,
        findDevice: () => null,
        asyncCommand:
          <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
          (...args: T) =>
            fn(...args),
        loadConfig: () => ({}),
      });
      await program.parseAsync([
        'node',
        'test',
        'auto-cct',
        '--lat',
        '40.7',
        '--lon',
        '-74',
        '--time',
        '2025-06-21T12:00:00Z',
      ]);
      // All 3 sleep status calls must have been dispatched concurrently before any resolved!
      expect(dispatched).toEqual(['400J5-A0001', '400J5-A0002', '400J5-A0003']);
      expect(setCCT).toHaveBeenCalledTimes(2);
    } finally {
      spy.mockRestore();
      vi.unstubAllEnvs();
    }
  });
});

describe('Desktop autostart readiness poll (mocked discovery, no lsof)', () => {
  it('discovers immediately on already-running rotated port', async () => {
    const sleeps: number[] = [];
    const found = await waitForDesktopWebSocket(async () => ({ url: 'ws://127.0.0.1:60129', port: 60129 }), {
      maxWaitMs: 5000,
      sleep: async (ms) => {
        sleeps.push(ms);
      },
    });
    expect(found).toEqual({ url: 'ws://127.0.0.1:60129', port: 60129 });
    expect(sleeps).toEqual([]);
  });

  it('uses 50 -> 100 -> 200ms backoff for cold start and times out cleanly if app never starts', async () => {
    let clock = 0;
    const sleeps: number[] = [];
    const found = await waitForDesktopWebSocket(async () => (clock >= 300 ? { url: 'ws://127.0.0.1:60130' } : null), {
      maxWaitMs: 5000,
      now: () => clock,
      sleep: async (ms) => {
        sleeps.push(ms);
        clock += ms;
      },
    });
    expect(found).toEqual({ url: 'ws://127.0.0.1:60130' });
    expect(sleeps).toEqual([50, 100, 200]);

    // Never starts -> clean bounded timeout at 5000ms
    clock = 0;
    const timeoutSleeps: number[] = [];
    const missing = await waitForDesktopWebSocket(async () => null, {
      maxWaitMs: 5000,
      now: () => clock,
      sleep: async (ms) => {
        timeoutSleeps.push(ms);
        clock += ms;
      },
    });
    expect(missing).toBeNull();
    expect(clock).toBe(5000);
    expect(timeoutSleeps.slice(0, 4)).toEqual([50, 100, 200, 200]);
  });
});

describe('Pure-JS graphSchedule PNG renderer', () => {
  it('renders valid PNGs with accurate IHDR dimensions and valid zlib IDAT across all metrics and curve modes', async () => {
    const maker = new ScheduleMaker({});
    const sched = await maker.makeSchedule({
      lat: '40.7',
      lon: '-74',
      date: '2025-06-21',
      intervalMinutes: 15,
      curves: 'hann,cie-daylight',
      includeSpecialTimes: false,
      bufferMinutes: 30,
    });

    for (const metrics of ['both', 'cct', 'intensity', 'lux', 'all'] as const) {
      const png = await graphSchedule(sched, { width: 640, height: 320, metrics });
      // PNG magic header
      expect(png.subarray(0, 8)).toEqual(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
      // IHDR dimensions
      expect(png.subarray(12, 16).toString('ascii')).toBe('IHDR');
      expect(png.readUInt32BE(16)).toBe(640);
      expect(png.readUInt32BE(20)).toBe(320);

      // Parse chunks, verify CRCs and inflate IDAT
      const idats: Buffer[] = [];
      let offset = 8;
      while (offset < png.length) {
        const len = png.readUInt32BE(offset);
        const type = png.subarray(offset + 4, offset + 8).toString('ascii');
        const data = png.subarray(offset + 8, offset + 8 + len);
        const expectedCrc = png.readUInt32BE(offset + 8 + len);
        if (typeof zlib.crc32 === 'function') {
          expect(zlib.crc32(png.subarray(offset + 4, offset + 8 + len)) >>> 0).toBe(expectedCrc);
        }
        if (type === 'IDAT') idats.push(data);
        offset += 12 + len;
      }
      const raw = zlib.inflateSync(Buffer.concat(idats));
      expect(raw.length).toBe(320 * (1 + 640 * 3));
      // Confirm non-white pixels were rendered (curves, grid, text)
      let nonWhite = 0;
      for (let y = 0; y < 320; y++) {
        const rowOff = y * (1 + 640 * 3) + 1;
        for (let i = 0; i < 640 * 3; i += 3) {
          if (raw[rowOff + i] !== 255 || raw[rowOff + i + 1] !== 255 || raw[rowOff + i + 2] !== 255) {
            nonWhite++;
          }
        }
      }
      expect(nonWhite).toBeGreaterThan(2000);
    }
  });

  it('normalizes Unicode whitespace (U+202F, U+00A0, U+2009) to ASCII spaces with zero ? fallback glyphs', async () => {
    const maker = new ScheduleMaker({});
    const baseSched = await maker.makeSchedule({
      lat: '40.7',
      lon: '-74',
      date: '2025-06-21',
      intervalMinutes: 60,
      curves: 'hann',
      includeSpecialTimes: false,
      bufferMinutes: 0,
    });

    const renderWithLabels = async (labelFn: (hour: number) => string, curveName = 'hann') => {
      const sched = {
        ...baseSched,
        curves: [curveName],
        points: baseSched.points.map((p) => ({
          ...p,
          values: new Map([[curveName, p.values.get('hann') ?? { cct: 5000, intensity: 500, lightOutput: 1000 }]]),
        })),
      };
      const spy = vi.spyOn(Date.prototype, 'toLocaleTimeString').mockImplementation(function (this: Date) {
        return labelFn(this.getHours());
      });
      try {
        return await graphSchedule(sched, { width: 640, height: 320, metrics: 'both' });
      } finally {
        spy.mockRestore();
      }
    };

    const asciiPng = await renderWithLabels((h) => `${String(h).padStart(2, '0')}:00 AM`, 'hann test curve');
    const unicodeSpacePng = await renderWithLabels(
      (h) => `${String(h).padStart(2, '0')}:00${h % 3 === 0 ? '\u202f' : h % 3 === 1 ? '\u00a0' : '\u2009'}AM`,
      'hann\u202ftest\u00a0curve'
    );
    const questionMarkPng = await renderWithLabels((h) => `${String(h).padStart(2, '0')}:00?AM`, 'hann?test?curve');

    expect(unicodeSpacePng).toEqual(asciiPng);
    expect(unicodeSpacePng).not.toEqual(questionMarkPng);
  });

  it('clamps fractional positive dimensions to at least 1x1 so PNG IHDR is always valid', async () => {
    const maker = new ScheduleMaker({});
    const sched = await maker.makeSchedule({
      lat: '40.7',
      lon: '-74',
      date: '2025-06-21',
      intervalMinutes: 120,
      curves: 'hann',
      includeSpecialTimes: false,
    });

    const png = await graphSchedule(sched, { width: 0.2, height: 0.2, metrics: 'cct' });
    expect(png.subarray(0, 8)).toEqual(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
    expect(png.subarray(12, 16).toString('ascii')).toBe('IHDR');
    expect(png.readUInt32BE(16)).toBe(1);
    expect(png.readUInt32BE(20)).toBe(1);
  });
});

describe('ScheduleMaker validation guards', () => {
  it.each([
    0,
    -1,
    Number.NaN,
    Number.POSITIVE_INFINITY,
    Number.NEGATIVE_INFINITY,
  ])('rejects non-positive or non-finite simulationSteps (%s) without hanging', async (badSteps) => {
    const maker = new ScheduleMaker({});
    await expect(
      maker.makeSchedule({
        lat: '40.7',
        lon: '-74',
        date: '2025-06-21',
        simulationSteps: badSteps,
        includeSpecialTimes: false,
      })
    ).rejects.toThrow(/positive finite/);
  });

  it.each([
    0,
    -5,
    Number.NaN,
    Number.POSITIVE_INFINITY,
  ])('rejects non-positive or non-finite intervalMinutes (%s) without hanging', async (badInterval) => {
    const maker = new ScheduleMaker({});
    await expect(
      maker.makeSchedule({
        lat: '40.7',
        lon: '-74',
        date: '2025-06-21',
        intervalMinutes: badInterval,
        includeSpecialTimes: false,
      })
    ).rejects.toThrow(/positive finite/);
  });
});

describe('Redundant double-work elimination & service log tail read', () => {
  it('calls makeSchedule once in simulateSchedule and textSchedule once in printSchedule --output', async () => {
    const makeSpy = vi.spyOn(ScheduleMaker.prototype, 'makeSchedule');
    const setCCT = vi.fn((_id: string, _c: number, _i: number, cb?: (ok: boolean, msg: string) => void) =>
      cb?.(true, 'ok')
    );
    const controllerStub = {
      getDevices: () => [{ node_id: '400J5-F2C008', device_name: 'Key Light' }],
      turnLightOn: (_id: string, cb?: (ok: boolean, msg: string) => void) => cb?.(true, 'ok'),
      setCCT,
      disconnect: async () => undefined,
    };

    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const writeSpy = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    try {
      const simProgram = new Command();
      simProgram.exitOverride();
      registerSimulateSchedule(simProgram, {
        createController: async () => controllerStub as unknown as LightControllerType,
        findDevice: () => ({ node_id: '400J5-F2C008', device_name: 'Key Light' }),
        asyncCommand:
          <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
          (...args: T) =>
            fn(...args),
        loadConfig: () => ({}),
        sleep: async () => undefined,
      });
      await simProgram.parseAsync([
        'node',
        'test',
        'simulate',
        'Key Light',
        '--lat',
        '40.7',
        '--lon',
        '-74',
        '--duration',
        '1',
      ]);
      expect(makeSpy).toHaveBeenCalledTimes(1);

      const textSpy = vi.spyOn(textScheduleMod, 'textSchedule');
      const tmpOut = path.join(os.tmpdir(), `amaran-print-test-${Date.now()}.txt`);
      try {
        const printProgram = new Command();
        printProgram.exitOverride();
        registerPrintSchedule(printProgram, {
          createController: async () => controllerStub as unknown as LightControllerType,
          findDevice: () => null,
          asyncCommand:
            <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
            (...args: T) =>
              fn(...args),
          loadConfig: () => ({}),
        });
        await printProgram.parseAsync([
          'node',
          'test',
          'print',
          '--lat',
          '40.7',
          '--lon',
          '-74',
          '--date',
          '2025-06-21',
          '--output',
          tmpOut,
        ]);
        expect(textSpy).toHaveBeenCalledTimes(1);
        expect(fs.readFileSync(tmpOut, 'utf8')).toContain('CCT');
      } finally {
        if (fs.existsSync(tmpOut)) fs.unlinkSync(tmpOut);
        textSpy.mockRestore();
      }
    } finally {
      makeSpy.mockRestore();
      logSpy.mockRestore();
      writeSpy.mockRestore();
    }
  });

  it('reads only the tail of large service logs and returns exact last lines', () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'amaran-log-tail-'));
    try {
      const emptyFile = path.join(tmpDir, 'empty.log');
      fs.writeFileSync(emptyFile, '');
      expect(readFileTail(emptyFile)).toBe('');
      expect(readLastLogLines(emptyFile, 3)).toEqual([]);

      const bigFile = path.join(tmpDir, 'big.log');
      const filler = `${'[2026-01-01T00:00:00Z] filler log entry line\n'.repeat(4000)}`;
      fs.writeFileSync(bigFile, `${filler}tail-line-1\ntail-line-2\ntail-line-3\n`);
      expect(fs.statSync(bigFile).size).toBeGreaterThan(100_000);
      expect(readLastLogLines(bigFile, 3)).toEqual(['tail-line-1', 'tail-line-2', 'tail-line-3']);
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  });

  it('streams live program samples without redundant GET /programs/:id calls and stops cleanly on completion', async () => {
    const getPrograms = vi.fn(
      async (_id: string | undefined, cb?: (ok: boolean, msg: string, data?: unknown) => void) => {
        cb?.(true, 'OK', { data: { id: 'job-1', state: 'completed' } });
      }
    );
    let accepted = 0;
    const programSample = vi.fn(
      async (
        _id: string,
        _sample: Record<string, unknown>,
        cb?: (ok: boolean, msg: string, data?: unknown) => void
      ) => {
        if (accepted < 3) {
          accepted++;
          cb?.(true, 'OK', { data: { accepted: true } });
        } else {
          cb?.(false, 'Program is not accepting live samples');
        }
      }
    );

    async function* samples() {
      for (let i = 0; i < 5; i++) {
        yield { rms: 0.5 };
      }
    }

    const finalStatus = await streamProgramSamples(
      { getPrograms, programSample },
      { id: 'job-1', state: 'running' },
      samples()
    );
    expect(finalStatus.state).toBe('completed');
    expect(programSample).toHaveBeenCalledTimes(4); // 3 accepted + 1 rejected after completion
    expect(getPrograms).toHaveBeenCalledTimes(1); // Only fetched ONCE on POST error, not before every sample!
  });
});
