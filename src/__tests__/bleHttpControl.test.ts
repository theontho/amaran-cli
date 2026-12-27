import { execFile } from 'node:child_process';
import http from 'node:http';
import { promisify } from 'node:util';
import { Command } from 'commander';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { commandCallbackResult, getLightDevices } from '../commands/cmdUtils.js';
import registerAutoCct from '../commands/daylightSimulation/autoCct.js';
import BleHttpController, { trimTrailingSlashes } from '../deviceControl/bleHttpControl.js';
import type { CommandDeps } from '../deviceControl/types.js';

const execFileAsync = promisify(execFile);

describe('BleHttpController', () => {
  let server: http.Server;
  let baseUrl: string;
  const requests: Array<{ method?: string; url?: string; body: unknown; authorization?: string }> = [];
  const waitForRequests = async (count: number) => {
    const deadline = Date.now() + 1000;
    while (requests.length < count && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
  };

  beforeEach(async () => {
    requests.length = 0;
    server = http.createServer(async (req, res) => {
      const chunks: Buffer[] = [];
      for await (const chunk of req) {
        chunks.push(Buffer.from(chunk));
      }
      const rawBody = Buffer.concat(chunks).toString('utf8');
      requests.push({
        method: req.method,
        url: req.url,
        body: rawBody ? JSON.parse(rawBody) : undefined,
        authorization: req.headers.authorization,
      });

      if (req.url === '/' && req.method === 'GET') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            daemon: true,
            protocolVersion: 2,
            connected: true,
            features: { library: true, meshConfig: true, effects: true },
            lights: [
              { key: 'key', name: 'Key Light', mac: 'A4:C1:38:13:41:38', address: 2 },
              { key: 'back', name: 'Back Light', mac: 'A4:C1:38:13:30:86', address: 4 },
            ],
          })
        );
        return;
      }

      if (req.url === '/lights/key/off' && req.method === 'POST') {
        res.writeHead(204);
        res.end();
        return;
      }

      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true, result: 'ok' }));
    });

    await new Promise<void>((resolve) => {
      server.listen(0, '127.0.0.1', resolve);
    });
    const address = server.address();
    if (typeof address !== 'object' || !address) {
      throw new Error('test server did not provide an address');
    }
    baseUrl = `http://127.0.0.1:${address.port}`;
  });

  afterEach(async () => {
    await new Promise<void>((resolve, reject) => {
      server.close((error) => (error ? reject(error) : resolve()));
    });
  });

  it('loads BLE daemon lights as CLI light devices', async () => {
    const controller = await BleHttpController.connect(baseUrl);

    expect(controller.getDevices()).toMatchObject([
      {
        node_id: 'key',
        id: 'key',
        device_name: 'Key Light',
        device_type: 'ble-light',
        backend: 'ble',
      },
      {
        node_id: 'back',
        id: 'back',
        device_name: 'Back Light',
        device_type: 'ble-light',
        backend: 'ble',
      },
    ]);
    expect(getLightDevices(controller.getDevices())).toHaveLength(2);
  });

  it('exposes daemon health and detailed local records through read-only methods', async () => {
    const controller = await BleHttpController.connect(baseUrl);

    const health = await new Promise<unknown>((resolve, reject) =>
      controller.getHealth((success, message, data) => (success ? resolve(data) : reject(new Error(message))))
    );
    const group = await new Promise<unknown>((resolve, reject) =>
      controller.getGroup('group:work', (success, message, data) =>
        success ? resolve(data) : reject(new Error(message))
      )
    );
    const scene = await new Promise<unknown>((resolve, reject) =>
      controller.getSaved('scenes', 'Evening', (success, message, data) =>
        success ? resolve(data) : reject(new Error(message))
      )
    );

    expect(health).toMatchObject({
      data: { daemon: true, protocolVersion: 2, connected: true, features: { library: true, meshConfig: true } },
    });
    expect(group).toEqual({ data: 'ok' });
    expect(scene).toEqual({ data: 'ok' });
    expect(requests).toContainEqual({
      method: 'GET',
      url: '/groups/group%3Awork',
      body: undefined,
      authorization: undefined,
    });
    expect(requests).toContainEqual({
      method: 'GET',
      url: '/library/scenes/Evening',
      body: undefined,
      authorization: undefined,
    });
  });

  it('sends supported commands to the BLE HTTP API', async () => {
    const controller = await BleHttpController.connect(baseUrl, 'test-key');

    await controller.setCCTAndIntensityForAllLights(5600, 750);
    controller.setIntensity('key', 250);
    controller.turnLightOff('key');
    await waitForRequests(5);

    expect(requests).toContainEqual({
      method: 'POST',
      url: '/lights/key/cct',
      body: { kelvin: 5600, brightness: 75 },
      authorization: 'Bearer test-key',
    });

    expect(requests).toContainEqual({
      method: 'POST',
      url: '/lights/back/cct',
      body: { kelvin: 5600, brightness: 75 },
      authorization: 'Bearer test-key',
    });
    expect(requests).toContainEqual({
      method: 'POST',
      url: '/lights/key/brightness',
      body: { value: 25 },
      authorization: 'Bearer test-key',
    });
    expect(requests).toContainEqual({
      method: 'POST',
      url: '/lights/key/off',
      body: {},
      authorization: 'Bearer test-key',
    });
  });

  it('routes effect animation, target selection and saved-state transitions', async () => {
    const controller = await BleHttpController.connect(baseUrl);

    await commandCallbackResult((callback) => controller.setEffectAnimationSpeed('back', 4, callback));
    await commandCallbackResult((callback) => controller.saveSaved('scenes', 'Work', ['key'], callback));
    await commandCallbackResult((callback) =>
      controller.replaceSaved('quickshots', 'Workday', undefined, 'all', callback)
    );
    await commandCallbackResult((callback) =>
      controller.recallSaved('presets', 'Portrait', { target: 'back', seconds: 2 }, callback)
    );

    expect(requests).toContainEqual({
      method: 'POST',
      url: '/lights/back/effect-animation-speed',
      body: { value: 4 },
      authorization: undefined,
    });
    expect(requests).toContainEqual({
      method: 'POST',
      url: '/library/scenes',
      body: { name: 'Work', keys: ['key'] },
      authorization: undefined,
    });
    expect(requests).toContainEqual({
      method: 'POST',
      url: '/library/quickshots/Workday',
      body: { keys: 'all' },
      authorization: undefined,
    });
    expect(requests).toContainEqual({
      method: 'POST',
      url: '/library/presets/Portrait/recall',
      body: { target: 'back', seconds: 2 },
      authorization: undefined,
    });
  });

  it('supports auto-cct updates through the BLE backend', async () => {
    const deps: CommandDeps = {
      createController: async (url) => BleHttpController.connect(url),
      findDevice: (controller, deviceQuery) => {
        return (
          controller.getDevices().find((device) => device.node_id === deviceQuery || device.id === deviceQuery) ?? null
        );
      },
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: () => ({}),
    };
    const program = new Command();
    program.exitOverride();
    registerAutoCct(program, deps);

    await program.parseAsync([
      'node',
      'test',
      'auto-cct',
      'key',
      '--backend',
      'ble',
      '--url',
      baseUrl,
      '--lat',
      '40.7128',
      '--lon',
      '-74.0060',
      '--time',
      '2025-06-21T12:00:00-04:00',
    ]);

    expect(requests).toContainEqual({
      method: 'POST',
      url: '/lights/key/cct',
      body: { kelvin: expect.any(Number), brightness: expect.any(Number) },
      authorization: undefined,
    });
  });

  it('surfaces a friendly error when the BLE backend fetch fails', async () => {
    const fetchSpy = vi.spyOn(global, 'fetch').mockRejectedValue(new TypeError('fetch failed'));
    const controller = new BleHttpController(baseUrl);

    await new Promise<void>((resolve) => {
      controller.getDeviceList((success, message) => {
        expect(success).toBe(false);
        expect(message).toContain('Unable to reach BLE backend');
        expect(message).toContain('Make sure the BLE service is running');
        resolve();
      });
    });

    fetchSpy.mockRestore();
  });

  it('routes toggleAllLights through /batch when batch and toggle features are supported', async () => {
    const batchServer = http.createServer(async (req, res) => {
      const chunks: Buffer[] = [];
      for await (const chunk of req) chunks.push(Buffer.from(chunk));
      const rawBody = Buffer.concat(chunks).toString('utf8');
      requests.push({
        method: req.method,
        url: req.url,
        body: rawBody ? JSON.parse(rawBody) : undefined,
        authorization: req.headers.authorization,
      });
      if (req.url === '/' && req.method === 'GET') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            daemon: true,
            protocolVersion: 2,
            connected: true,
            features: { batch: true, toggle: true, verifiedCommands: true },
            lights: [
              { key: 'key', name: 'Key Light', address: 2 },
              { key: 'back', name: 'Back Light', address: 4 },
            ],
          })
        );
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true, verified: true, result: { delivery: 'batched-unicast', states: {} } }));
    });
    await new Promise<void>((resolve) => batchServer.listen(0, '127.0.0.1', resolve));
    const addr = batchServer.address();
    if (!addr || typeof addr === 'string') throw new Error('No address');
    try {
      const controller = await BleHttpController.connect(`http://127.0.0.1:${addr.port}`);
      requests.length = 0;
      await commandCallbackResult((cb) => controller.toggleAllLights(cb));
      expect(requests).toEqual([
        {
          method: 'POST',
          url: '/batch',
          body: { targets: 'all', action: 'toggle', args: {}, broadcast: false },
          authorization: undefined,
        },
      ]);
    } finally {
      await new Promise<void>((resolve) => batchServer.close(() => resolve()));
    }
  });

  it('reuses keep-alive TCP sockets across requests and cleanly tears down on disconnect', async () => {
    let connectionCount = 0;
    const kaServer = http.createServer((req, res) => {
      req.resume();
      req.on('end', () => {
        if (req.url === '/' && req.method === 'GET') {
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(
            JSON.stringify({
              ok: true,
              daemon: true,
              protocolVersion: 2,
              connected: true,
              features: {},
              lights: [{ key: 'key', name: 'Key Light', address: 2 }],
            })
          );
          return;
        }
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, result: 'ok' }));
      });
    });
    kaServer.on('connection', () => {
      connectionCount += 1;
    });
    await new Promise<void>((resolve) => kaServer.listen(0, '127.0.0.1', resolve));
    const addr = kaServer.address();
    if (!addr || typeof addr === 'string') throw new Error('No address');

    const controller = await BleHttpController.connect(`http://127.0.0.1:${addr.port}`);
    try {
      await commandCallbackResult((cb) => controller.getHealth(cb));
      await commandCallbackResult((cb) => controller.setCCT('key', 5000, 500, cb));
      await commandCallbackResult((cb) => controller.setIntensity('key', 300, cb));
      expect(connectionCount).toBe(1);
    } finally {
      await controller.disconnect();
      await new Promise<void>((resolve) => kaServer.close(() => resolve()));
    }
  });

  it('reports friendly errors on connection refusal, dropped sockets, and request timeouts', async () => {
    // 1. Connection refused on an unbound port
    const closedServer = http.createServer();
    await new Promise<void>((resolve) => closedServer.listen(0, '127.0.0.1', resolve));
    const closedAddr = closedServer.address();
    if (!closedAddr || typeof closedAddr === 'string') throw new Error('No address');
    const unusedPort = closedAddr.port;
    await new Promise<void>((resolve) => closedServer.close(() => resolve()));

    await expect(BleHttpController.connect(`http://127.0.0.1:${unusedPort}`)).rejects.toThrow(
      /Unable to reach BLE backend .* Make sure the BLE service is running\./
    );

    // 2. Dropped connection mid-request
    const dropServer = http.createServer((req) => {
      req.socket.destroy();
    });
    await new Promise<void>((resolve) => dropServer.listen(0, '127.0.0.1', resolve));
    const dropAddr = dropServer.address();
    if (!dropAddr || typeof dropAddr === 'string') throw new Error('No address');
    try {
      await expect(BleHttpController.connect(`http://127.0.0.1:${dropAddr.port}`)).rejects.toThrow(
        /Unable to reach BLE backend/
      );
    } finally {
      await new Promise<void>((resolve) => dropServer.close(() => resolve()));
    }

    // 3. Timeout on hanging response
    const hangServer = http.createServer((_req, _res) => {
      // Intentionally never responds
    });
    await new Promise<void>((resolve) => hangServer.listen(0, '127.0.0.1', resolve));
    const hangAddr = hangServer.address();
    if (!hangAddr || typeof hangAddr === 'string') throw new Error('No address');
    const controller = new BleHttpController(`http://127.0.0.1:${hangAddr.port}`);
    try {
      await expect(
        (controller as unknown as { request: (p: string, i: RequestInit, t: number) => Promise<unknown> }).request(
          '/',
          { method: 'GET' },
          60
        )
      ).rejects.toThrow(/BLE backend request timed out after 60ms/);
    } finally {
      await controller.disconnect();
      hangServer.closeAllConnections();
      await new Promise<void>((resolve) => hangServer.close(() => resolve()));
    }
  });

  it('rejects immediately instead of hanging when a server destroys the socket mid-body', async () => {
    const midDropServer = http.createServer((_req, res) => {
      res.writeHead(200, { 'content-type': 'application/json', 'content-length': '200' });
      res.write('{"ok":true,"partial":');
      setTimeout(() => {
        res.socket?.destroy();
      }, 20);
    });
    await new Promise<void>((resolve) => midDropServer.listen(0, '127.0.0.1', resolve));
    const addr = midDropServer.address();
    if (!addr || typeof addr === 'string') throw new Error('No address');

    const controller = new BleHttpController(`http://127.0.0.1:${addr.port}`);
    try {
      const started = Date.now();
      await expect(
        (controller as unknown as { request: (p: string, i: RequestInit, t: number) => Promise<unknown> }).request(
          '/',
          { method: 'GET' },
          10_000
        )
      ).rejects.toThrow(/Unable to reach BLE backend/);
      expect(Date.now() - started).toBeLessThan(2_000);
    } finally {
      await controller.disconnect();
      midDropServer.closeAllConnections();
      await new Promise<void>((resolve) => midDropServer.close(() => resolve()));
    }
  });

  it('exits child process promptly without hanging on idle keep-alive sockets even without disconnect()', async () => {
    const script = `
      import BleHttpController from './src/deviceControl/bleHttpControl.ts';
      const ctrl = await BleHttpController.connect(${JSON.stringify(baseUrl)});
      await new Promise((resolve, reject) => ctrl.setCCT('key', 5000, 500, (ok, msg) => (ok ? resolve() : reject(new Error(msg)))));
      console.log('DONE');
    `;
    const started = Date.now();
    const { stdout } = await execFileAsync(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], {
      cwd: process.cwd(),
      encoding: 'utf8',
      timeout: 5_000,
    });
    expect(stdout.trim()).toBe('DONE');
    expect(Date.now() - started).toBeLessThan(4_000);
  });
});

describe('trimTrailingSlashes', () => {
  it('removes trailing slashes without changing the rest of the URL', () => {
    expect(trimTrailingSlashes('http://localhost:2708/')).toBe('http://localhost:2708');
    expect(trimTrailingSlashes('http://localhost:2708///')).toBe('http://localhost:2708');
    expect(trimTrailingSlashes('http://localhost:2708')).toBe('http://localhost:2708');
    expect(trimTrailingSlashes('')).toBe('');
  });
});
