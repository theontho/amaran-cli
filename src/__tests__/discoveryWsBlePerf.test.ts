import http from 'node:http';
import net from 'node:net';
import { Command } from 'commander';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { WebSocketServer } from 'ws';
import registerBle from '../commands/deviceControl/ble.js';
import registerInfo from '../commands/deviceControl/info.js';
import registerStatus from '../commands/deviceControl/status.js';
import BleHttpController from '../deviceControl/bleHttpControl.js';
import { type PortCandidate, probeCandidates } from '../deviceControl/discovery.js';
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

describe('Parallel Desktop WS discovery', () => {
  const closers: Array<() => Promise<void>> = [];

  afterEach(async () => {
    while (closers.length > 0) {
      await closers.pop()?.();
    }
  });

  async function startStallingServer() {
    const sockets = new Set<net.Socket>();
    const server = net.createServer((socket) => {
      sockets.add(socket);
      socket.resume();
      socket.on('close', () => sockets.delete(socket));
      socket.on('error', () => sockets.delete(socket));
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address !== 'object') throw new Error('expected TCP address');
    closers.push(async () => {
      for (const s of sockets) s.destroy();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    });
    return { port: address.port, openSockets: () => sockets.size };
  }

  async function startResettingServer() {
    const server = net.createServer((socket) => {
      socket.once('data', () => socket.destroy());
      socket.on('error', () => undefined);
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address !== 'object') throw new Error('expected TCP address');
    closers.push(async () => {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    });
    return { port: address.port };
  }

  async function startWsServer() {
    const wss = new WebSocketServer({ host: '127.0.0.1', port: 0 });
    await new Promise<void>((resolve) => wss.once('listening', () => resolve()));
    const address = wss.address();
    if (!address || typeof address !== 'object') throw new Error('expected WS address');
    closers.push(async () => {
      for (const c of wss.clients) c.terminate();
      await new Promise<void>((resolve) => wss.close(() => resolve()));
    });
    return { port: address.port, wss };
  }

  it('probes stalling ports in parallel with the winning WS port and closes losing sockets promptly', async () => {
    const stallers = await Promise.all([startStallingServer(), startStallingServer(), startStallingServer()]);
    const ws = await startWsServer();

    const candidates: PortCandidate[] = [
      ...stallers.map((s) => ({ port: s.port, process: 'amaran', iface: '127.0.0.1' as const })),
      { port: ws.port, process: 'amaran', iface: '127.0.0.1' },
    ];

    const start = Date.now();
    const found = await probeCandidates(candidates, '127.0.0.1', 1200);
    const elapsed = Date.now() - start;

    expect(found).toEqual({
      url: `ws://127.0.0.1:${ws.port}`,
      port: ws.port,
      process: 'amaran',
    });
    expect(elapsed).toBeLessThan(800);

    // Non-winning stalling probes must close their TCP sockets promptly on win.
    const deadline = Date.now() + 500;
    while (stallers.some((s) => s.openSockets() > 0) && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 10));
    }
    for (const s of stallers) {
      expect(s.openSockets()).toBe(0);
    }
  });

  it('times out all stalling ports in parallel with zero leaked sockets', async () => {
    const stallers = await Promise.all([startStallingServer(), startStallingServer(), startStallingServer()]);
    const candidates: PortCandidate[] = stallers.map((s) => ({
      port: s.port,
      process: 'amaran',
      iface: '127.0.0.1',
    }));

    const start = Date.now();
    const found = await probeCandidates(candidates, '127.0.0.1', 250);
    const elapsed = Date.now() - start;

    expect(found).toBeNull();
    // Parallel timeout should stay close to 1x timeout, far below 3x (750ms).
    expect(elapsed).toBeLessThan(600);

    const deadline = Date.now() + 500;
    while (stallers.some((s) => s.openSockets() > 0) && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 10));
    }
    for (const s of stallers) {
      expect(s.openSockets()).toBe(0);
    }
  });

  it('returns null promptly when all ports reset mid-handshake', async () => {
    const resetters = await Promise.all([startResettingServer(), startResettingServer()]);
    const candidates: PortCandidate[] = resetters.map((r) => ({
      port: r.port,
      process: 'amaran',
      iface: '127.0.0.1',
    }));

    const start = Date.now();
    const found = await probeCandidates(candidates, '127.0.0.1', 1200);
    const elapsed = Date.now() - start;

    expect(found).toBeNull();
    expect(elapsed).toBeLessThan(600);
  });
});

describe('Desktop WS init storm elimination & parallel status', () => {
  it('sends a single get_device_list on connect with no unsolicited scene or node_config storm', async () => {
    const receivedTypes: string[] = [];
    const wss = new WebSocketServer({ host: '127.0.0.1', port: 0 });
    await new Promise<void>((resolve) => wss.once('listening', () => resolve()));
    const address = wss.address();
    if (!address || typeof address !== 'object') throw new Error('expected WS address');

    const devices = Array.from({ length: 10 }, (_, i) => ({
      node_id: `400J5-L000${i}`,
      device_name: `Light ${i}`,
    }));

    wss.on('connection', (ws) => {
      ws.on('message', (raw) => {
        const cmd = JSON.parse(raw.toString()) as { type: string; node_id?: string };
        receivedTypes.push(cmd.type);
        ws.send(
          JSON.stringify({
            code: 0,
            message: 'OK',
            request: { type: cmd.type, node_id: cmd.node_id },
            node_id: cmd.node_id,
            data: cmd.type === 'get_device_list' ? { data: devices } : {},
          })
        );
      });
    });

    try {
      const controller = new LightController(`ws://127.0.0.1:${address.port}`, 'test-cli', undefined, false);
      await new Promise<void>((resolve, reject) => {
        controller.getDeviceList((ok, msg) => (ok ? resolve() : reject(new Error(msg))));
      });
      await new Promise((r) => setTimeout(r, 50));
      await controller.disconnect();

      expect(receivedTypes).toEqual(['get_device_list']);
    } finally {
      for (const c of wss.clients) c.terminate();
      await new Promise<void>((resolve) => wss.close(() => resolve()));
    }
  });
});

describe('BLE status, info, and health request efficiency', () => {
  let server: http.Server | undefined;
  let baseUrl = '';
  const requestPaths: string[] = [];

  afterEach(async () => {
    if (server) {
      server.closeAllConnections?.();
      await new Promise<void>((resolve) => server?.close(() => resolve()));
      server = undefined;
    }
    requestPaths.length = 0;
  });

  async function startFakeBle(options: {
    dashboardStatus: boolean;
    dropAfterHealth?: boolean;
    singleLight?: boolean;
    failDashboardStatus?: boolean;
  }) {
    const lights = [
      {
        key: 'key',
        name: 'Key Light',
        model: '200x-s',
        capabilities: { cct_support: true, cct_min: 2500, cct_max: 7500, hsi_support: false },
      },
      ...(options.singleLight
        ? []
        : [
            {
              key: 'accent',
              name: 'Accent Light',
              model: '150c',
              capabilities: { cct_support: true, cct_min: 2500, cct_max: 7500, hsi_support: true, gm_support: true },
            },
          ]),
    ];
    const states: Record<string, Record<string, unknown>> = {
      key: { sleep: false, intensity: 500, mode: 'cct', cct: 5000, observedAt: '2026-01-01T00:00:00Z' },
      accent: { sleep: false, intensity: 300, mode: 'hsi', hue: 240, sat: 90, observedAt: '2026-01-01T00:00:00Z' },
    };

    server = http.createServer((req, res) => {
      const pathOnly = (req.url || '/').split('?')[0];
      requestPaths.push(pathOnly);

      if (pathOnly === '/') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            daemon: true,
            protocolVersion: 2,
            connected: true,
            features: {
              state: true,
              dashboardStatus: options.dashboardStatus,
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

      if (pathOnly === '/dashboard/status' && options.dashboardStatus) {
        if (options.failDashboardStatus) {
          res.writeHead(503, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: false, error: 'Dashboard readback timed out' }));
          return;
        }
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            verified: true,
            result: {
              version: 1,
              updatedAt: '2026-01-01T00:00:00Z',
              connected: true,
              lighting: states,
              fans: {},
              simulatedCct: {},
              estimatedLux: {},
            },
          })
        );
        return;
      }

      if (pathOnly.startsWith('/lights/') && pathOnly.endsWith('/state')) {
        const key = decodeURIComponent(pathOnly.slice('/lights/'.length, -'/state'.length));
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, result: states[key] }));
        return;
      }

      res.writeHead(404, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error: 'not found' }));
    });

    await new Promise<void>((resolve) => server?.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address !== 'object') throw new Error('expected HTTP address');
    baseUrl = `http://127.0.0.1:${address.port}`;
  }

  it('skips fallback HSI double-read on BLE status (1 state request per light when dashboardStatus is absent)', async () => {
    await startFakeBle({ dashboardStatus: false });
    const program = new Command();
    program.exitOverride();
    registerStatus(program, createBleDeps(baseUrl));

    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      await program.parseAsync(['node', 'test', 'status', '--backend', 'ble', '--url', baseUrl]);
      expect(requestPaths).toEqual(['/', '/lights/key/state', '/lights/accent/state']);
      expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('HSI: Hue:240° Sat:90%'));
    } finally {
      logSpy.mockRestore();
    }
  });

  it('uses single bulk /dashboard/status for BLE status all when supported', async () => {
    await startFakeBle({ dashboardStatus: true });
    const program = new Command();
    program.exitOverride();
    registerStatus(program, createBleDeps(baseUrl));

    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      await program.parseAsync(['node', 'test', 'status', '--backend', 'ble', '--url', baseUrl]);
      expect(requestPaths).toEqual(['/', '/dashboard/status']);
      expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('Temperature: 5000K'));
      expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('HSI: Hue:240° Sat:90%'));
    } finally {
      logSpy.mockRestore();
    }
  });

  it('performs zero live BLE reads for info (1 GET / total)', async () => {
    await startFakeBle({ dashboardStatus: true });
    const program = new Command();
    program.exitOverride();
    registerInfo(program, createBleDeps(baseUrl));

    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      await program.parseAsync(['node', 'test', 'info', '--backend', 'ble', '--url', baseUrl]);
      expect(requestPaths).toEqual(['/']);
      expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('Capabilities for Key Light (key):'));
      expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('Capabilities for Accent Light (accent):'));
    } finally {
      logSpy.mockRestore();
    }
  });

  it('makes a single GET / for ble health, ble dashboard, and already-connected ble wait-ready', async () => {
    await startFakeBle({ dashboardStatus: true });
    const program = new Command();
    program.exitOverride();
    registerBle(program, createBleDeps(baseUrl));

    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      await program.parseAsync(['node', 'test', 'ble', 'health', '--url', baseUrl]);
      expect(requestPaths).toEqual(['/']);

      requestPaths.length = 0;
      await program.parseAsync(['node', 'test', 'ble', 'dashboard', '--url', baseUrl]);
      expect(requestPaths).toEqual(['/']);

      requestPaths.length = 0;
      await program.parseAsync(['node', 'test', 'ble', 'wait-ready', '--url', baseUrl]);
      expect(requestPaths).toEqual(['/']);
    } finally {
      logSpy.mockRestore();
    }
  });

  it('surfaces a clean error when the BLE daemon drops connection mid-status', async () => {
    await startFakeBle({ dashboardStatus: true, dropAfterHealth: true });
    const program = new Command();
    program.exitOverride();
    registerStatus(program, createBleDeps(baseUrl));

    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      await expect(
        program.parseAsync(['node', 'test', 'status', '--backend', 'ble', '--url', baseUrl])
      ).rejects.toThrow(/Unable to reach BLE backend/);
    } finally {
      errSpy.mockRestore();
      logSpy.mockRestore();
    }
  });

  it('skips /dashboard/status for a single connected light and uses 1 /lights/:id/state call', async () => {
    await startFakeBle({ dashboardStatus: true, singleLight: true });
    const program = new Command();
    program.exitOverride();
    registerStatus(program, createBleDeps(baseUrl));

    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      await program.parseAsync(['node', 'test', 'status', '--backend', 'ble', '--url', baseUrl]);
      expect(requestPaths).toEqual(['/', '/lights/key/state']);
      expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('Temperature: 5000K'));
    } finally {
      logSpy.mockRestore();
    }
  });

  it('falls back to per-light /lights/:id/state when /dashboard/status returns 503', async () => {
    await startFakeBle({ dashboardStatus: true, failDashboardStatus: true });
    const program = new Command();
    program.exitOverride();
    registerStatus(program, createBleDeps(baseUrl));

    const logSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    try {
      await program.parseAsync(['node', 'test', 'status', '--backend', 'ble', '--url', baseUrl]);
      expect(requestPaths).toEqual(['/', '/dashboard/status', '/lights/key/state', '/lights/accent/state']);
      expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('Temperature: 5000K'));
      expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('HSI: Hue:240° Sat:90%'));
    } finally {
      logSpy.mockRestore();
    }
  });
});
