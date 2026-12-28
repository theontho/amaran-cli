import { Command } from 'commander';
import { vi } from 'vitest';
import { automaticCctForDevice } from '../commands/daylightSimulation/autoCct.js';
import registerCommands from '../commands.js';
import type LightController from '../deviceControl/lightControl.js';
import type { Config } from '../deviceControl/types.js';

vi.mock('../daylightSimulation/geoipUtil', () => ({
  getLocationFromIP: vi.fn(() => ({ ll: [37.7749, -122.4194] })),
}));

vi.mock('../daylightSimulation/cctUtil', () => ({
  calculateCCT: vi.fn(() => ({ cct: 5600, intensity: 500 })),
  parseCurveType: vi.fn(() => 'HANN'),
  CurveType: {
    HANN: 'hann',
    WIDER_MIDDLE_SMALL: 'wider-middle-small',
    WIDER_MIDDLE_MEDIUM: 'wider-middle-medium',
    WIDER_MIDDLE_LARGE: 'wider-middle-large',
    CIE_DAYLIGHT: 'cie-daylight',
    SUN_ALTITUDE: 'sun-altitude',
    PEREZ_DAYLIGHT: 'perez-daylight',
  },
}));

describe('auto-cct command', () => {
  const originalFetch = global.fetch;
  const mockFetch = vi.fn();

  beforeAll(() => {
    mockFetch.mockImplementation(
      async () =>
        ({
          json: async () => ({ ip: '1.2.3.4' }),
        }) as unknown as Response
    );
    global.fetch = mockFetch as unknown as typeof fetch;
  });

  afterEach(() => {
    mockFetch.mockClear();
  });

  afterAll(() => {
    global.fetch = originalFetch;
  });

  test('skips sleeping lights when running auto-cct', async () => {
    const setCCT = vi.fn(
      (_: string, _cct: number, _intensity: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'ok');
      }
    );
    const disconnect = vi.fn(async () => Promise.resolve());

    const sleepState: Record<string, boolean> = {
      '400J5-F2C008': false,
      '400J5-F2C009': true,
    };

    const controllerStub = {
      getDevices: vi.fn(() => [
        { node_id: '400J5-F2C008', device_name: 'On Light' },
        { node_id: '400J5-F2C009', device_name: 'Off Light' },
      ]),
      getLightSleepStatus: vi.fn(
        (nodeId: string, cb: (success: boolean, msg: string, data?: { sleep: boolean }) => void) => {
          setImmediate(() => cb(true, 'ok', { sleep: sleepState[nodeId] }));
        }
      ),
      setCCT,
      disconnect,
    };

    const deps = {
      createController: async () => controllerStub as unknown as LightController,
      findDevice: (_controller: LightController, _deviceQuery: string): null => null,
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: () => ({}) as Record<string, unknown>,
      saveWsUrl: undefined,
    };

    const program = new Command();
    program.exitOverride();
    registerCommands(program, deps);

    await program.parseAsync(['node', 'test', 'auto-cct']);

    expect(setCCT).toHaveBeenCalledTimes(1);
    // auto-cct should pass through calculateCCT result
    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 5600, 500, expect.any(Function));
    expect(disconnect).toHaveBeenCalledTimes(1);
  });

  test('targets specific device when argument is provided', async () => {
    const setCCT = vi.fn(
      (_: string, _cct: number, _intensity: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'ok');
      }
    );
    const disconnect = vi.fn(async () => Promise.resolve());

    const targetDevice = { node_id: '400J5-F2C008', device_name: 'Target Light' };
    const otherDevice = { node_id: '400J5-F2C009', device_name: 'Other Light' };

    const controllerStub = {
      getDevices: vi.fn(() => [targetDevice, otherDevice]),
      getLightSleepStatus: vi.fn(
        (_nodeId: string, cb: (success: boolean, msg: string, data?: { sleep: boolean }) => void) => {
          setImmediate(() => cb(true, 'ok', { sleep: false }));
        }
      ),
      setCCT,
      disconnect,
    };

    const findDeviceMock = vi.fn((_controller: LightController, query: string) => {
      if (query === 'Target') return targetDevice;
      return null;
    });

    const deps = {
      createController: async () => controllerStub as unknown as LightController,
      findDevice: findDeviceMock as unknown as (
        controller: LightController,
        deviceQuery: string
      ) => Record<string, unknown> | null,
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: () => ({}) as Record<string, unknown>,
      saveWsUrl: undefined,
    };

    const program = new Command();
    program.exitOverride();
    registerCommands(program, deps);

    await program.parseAsync(['node', 'test', 'auto-cct', 'Target']);

    expect(findDeviceMock).toHaveBeenCalledWith(controllerStub, 'Target');
    expect(setCCT).toHaveBeenCalledTimes(1);
    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 5600, 500, expect.any(Function));
    expect(disconnect).toHaveBeenCalledTimes(1);
  });

  test.each([
    { limit: undefined, globalMax: 100, expected: 500 },
    { limit: 20, globalMax: 100, expected: 200 },
    { limit: 0, globalMax: 100, expected: 0 },
    { limit: 12, globalMax: 100, expected: 120 },
    { limit: 75, globalMax: 100, expected: 500 },
    { limit: 75, globalMax: 30, expected: 300 },
  ])('applies per-light circadian cap $limit with global maximum $globalMax', async ({
    limit,
    globalMax,
    expected,
  }) => {
    const setAutomaticCCT = vi.fn(
      (_: string, _cct: number, _intensity: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'ok');
      }
    );
    const controllerStub = {
      getDevices: vi.fn(() => [
        {
          node_id: 'desk',
          device_name: 'Desk',
          backend: 'ble',
          capabilities: { cct_min: 2700, cct_max: 5500 },
        },
      ]),
      setAutomaticCCT,
      disconnect: vi.fn(async () => undefined),
    };
    const program = new Command();
    program.exitOverride();
    registerCommands(program, {
      createController: async () => controllerStub as unknown as LightController,
      findDevice: () => null,
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: (): Config => ({
        intensityMax: globalMax,
        circadianMaxByLight: limit === undefined ? { other: 0 } : { desk: limit, other: 0 },
      }),
    });

    await program.parseAsync(['node', 'test', 'auto-cct']);

    expect(setAutomaticCCT).toHaveBeenCalledWith('desk', 5600, expected, expect.any(Function));
  });

  test('optionally clamps BLE targets to each fixture native range', () => {
    expect(automaticCctForDevice(2000, 'ble', 2700, 6500, {})).toBe(2000);
    expect(automaticCctForDevice(9000, 'ble', 2700, 6500, {})).toBe(9000);
    expect(
      automaticCctForDevice(2000, 'ble', 2700, 6500, {
        extendCctBelowNative: false,
        extendCctAboveNative: true,
      })
    ).toBe(2700);
    expect(
      automaticCctForDevice(9000, 'ble', 2700, 6500, {
        extendCctBelowNative: true,
        extendCctAboveNative: false,
      })
    ).toBe(6500);
    expect(automaticCctForDevice(9000, 'desktop', 2700, 6500, {})).toBe(6500);
  });

  test('skips the 250ms inter-light sleep on BLE backend', async () => {
    const setAutomaticCCT = vi.fn(
      (_: string, _cct: number, _intensity: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'OK');
      }
    );
    const controllerStub = {
      getDevices: vi.fn(() => [
        { node_id: 'l1', device_name: 'Light 1', backend: 'ble' },
        { node_id: 'l2', device_name: 'Light 2', backend: 'ble' },
        { node_id: 'l3', device_name: 'Light 3', backend: 'ble' },
        { node_id: 'l4', device_name: 'Light 4', backend: 'ble' },
      ]),
      setAutomaticCCT,
      disconnect: vi.fn(async () => undefined),
    };
    const program = new Command();
    program.exitOverride();
    registerCommands(program, {
      createController: async () => controllerStub as unknown as LightController,
      findDevice: () => null,
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: (): Config => ({}),
    });

    const start = performance.now();
    await program.parseAsync(['node', 'test', 'auto-cct']);
    const elapsedMs = performance.now() - start;

    expect(setAutomaticCCT).toHaveBeenCalledTimes(4);
    expect(elapsedMs).toBeLessThan(200);
  });

  test('uses batched POST /auto-cct when supported, skips disconnected BLE lights, and falls back cleanly on older daemons', async () => {
    const applyAutomaticCctBatch = vi.fn(async (targets: Array<{ key: string }>) =>
      Object.fromEntries(
        targets.map((t) => [
          t.key,
          t.key === 'l2'
            ? { ok: true, message: 'Skipped: light-off', data: { skipped: true, reason: 'light-off' } }
            : { ok: true, message: 'OK', data: { skipped: false, strategy: 'cct' } },
        ])
      )
    );
    const setAutomaticCCT = vi.fn();
    const controllerStub = {
      getDevices: vi.fn(() => [
        { node_id: 'l1', device_name: 'Light 1', backend: 'ble' },
        { node_id: 'l2', device_name: 'Light 2', backend: 'ble' },
        { node_id: 'l3', device_name: 'Away Light', backend: 'ble', disconnected: true },
      ]),
      applyAutomaticCctBatch,
      setAutomaticCCT,
      disconnect: vi.fn(async () => undefined),
    };
    const program = new Command();
    program.exitOverride();
    registerCommands(program, {
      createController: async () => controllerStub as unknown as LightController,
      findDevice: () => null,
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: (): Config => ({}),
    });

    await program.parseAsync(['node', 'test', 'auto-cct']);

    expect(applyAutomaticCctBatch).toHaveBeenCalledTimes(1);
    expect(applyAutomaticCctBatch).toHaveBeenCalledWith([
      { key: 'l1', cct: 5600, intensity: 500 },
      { key: 'l2', cct: 5600, intensity: 500 },
    ]);
    expect(setAutomaticCCT).not.toHaveBeenCalled();

    // Older daemon fallback: applyAutomaticCctBatch returns null -> falls back to setAutomaticCCT per light.
    const fallbackSet = vi.fn(
      (_: string, _cct: number, _intensity: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'OK');
      }
    );
    const legacyStub = {
      getDevices: vi.fn(() => [
        { node_id: 'l1', device_name: 'Light 1', backend: 'ble' },
        { node_id: 'l2', device_name: 'Light 2', backend: 'ble' },
      ]),
      applyAutomaticCctBatch: vi.fn(async () => null),
      setAutomaticCCT: fallbackSet,
      disconnect: vi.fn(async () => undefined),
    };
    const legacyProgram = new Command();
    legacyProgram.exitOverride();
    registerCommands(legacyProgram, {
      createController: async () => legacyStub as unknown as LightController,
      findDevice: () => null,
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: (): Config => ({}),
    });
    await legacyProgram.parseAsync(['node', 'test', 'auto-cct']);
    expect(fallbackSet).toHaveBeenCalledTimes(2);
  });

  test('cancels timed-out Desktop WS get_sleep callback so disconnect does not hang for 5s and handles missing node_id errors', async () => {
    const { WebSocketServer } = await import('ws');
    const { default: RealLightController } = await import('../deviceControl/lightControl.js');
    const wss = new WebSocketServer({ port: 0, host: '127.0.0.1' });
    await new Promise<void>((resolve) => wss.once('listening', resolve));
    const address = wss.address();
    if (!address || typeof address === 'string') throw new Error('Missing WS address');
    wss.on('connection', (ws) => {
      ws.on('message', (raw) => {
        const msg = JSON.parse(raw.toString()) as { type: string; node_id?: string };
        if (msg.type === 'get_device_list') {
          ws.send(
            JSON.stringify({
              code: 0,
              action: 'get_device_list',
              message: 'OK',
              data: {
                data: [
                  { node_id: '400J5-F2C008', device_name: 'Alive Light' },
                  { node_id: '400J5-ERR001', device_name: 'Error Light' },
                  { node_id: '400J5-DEAD01', device_name: 'Silent Light' },
                ],
              },
            })
          );
        } else if (msg.type === 'get_sleep' && msg.node_id === '400J5-F2C008') {
          ws.send(
            JSON.stringify({
              code: 0,
              action: 'get_sleep',
              node_id: '400J5-F2C008',
              message: 'OK',
              data: { sleep: false },
            })
          );
        } else if (msg.type === 'get_sleep' && msg.node_id === '400J5-ERR001') {
          // Error reply intentionally missing node_id!
          ws.send(JSON.stringify({ code: -1, action: 'get_sleep', message: 'Device offline' }));
        } else if (msg.type === 'set_cct') {
          ws.send(
            JSON.stringify({
              code: 0,
              action: 'set_cct',
              node_id: msg.node_id,
              message: 'OK',
              data: {},
            })
          );
        }
      });
    });

    try {
      let disconnectMs = -1;
      const program = new Command();
      program.exitOverride();
      registerCommands(program, {
        createController: async () => {
          const ctrl = await new Promise<InstanceType<typeof RealLightController>>((resolve) => {
            const c = new RealLightController(`ws://127.0.0.1:${address.port}`, 'test', () => resolve(c));
          });
          const origDisconnect = ctrl.disconnect.bind(ctrl);
          ctrl.disconnect = async () => {
            const d0 = performance.now();
            await origDisconnect();
            disconnectMs = performance.now() - d0;
          };
          return ctrl;
        },
        findDevice: () => null,
        asyncCommand:
          <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
          (...args: T) =>
            fn(...args),
        loadConfig: (): Config => ({}),
      });
      await program.parseAsync(['node', 'test', 'auto-cct', '--backend', 'desktop']);
      expect(disconnectMs).toBeGreaterThanOrEqual(0);
      expect(disconnectMs).toBeLessThan(500);
    } finally {
      await new Promise<void>((resolve) => wss.close(() => resolve()));
    }
  }, 15_000);
});
