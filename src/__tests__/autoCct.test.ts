import { afterEach, describe, expect, test, vi } from 'vitest';
import { automaticCctForDevice } from '../commands/daylightSimulation/autoCct.js';
import { calculateCCT } from '../daylightSimulation/cctUtil.js';
import * as geoipUtil from '../daylightSimulation/geoipUtil.js';
import type { Config, LightController } from '../deviceControl/types.js';
import { createTestProgram, spyUnexpectedFetch } from './cliTestUtils.js';

describe('auto-cct command', () => {
  afterEach(() => {
    vi.restoreAllMocks();
    process.exitCode = undefined;
  });

  test('resolves IP location via geoip and skips sleeping lights', async () => {
    const fetchSpy = spyUnexpectedFetch();
    const geoSpy = vi
      .spyOn(geoipUtil, 'lookupLocationFromIP')
      .mockResolvedValue({ ll: [37.7749, -122.4194], ip: '1.2.3.4' });
    const setCCT = vi.fn<LightController['setCCT']>((_id, _cct, _intensity, cb) => cb?.(true, 'ok'));
    const disconnect = vi.fn(async () => undefined);
    const sleepState: Record<string, boolean> = { '400J5-F2C008': false, '400J5-F2C009': true };

    const { program } = createTestProgram({
      getDevices: () => [
        { node_id: '400J5-F2C008', device_name: 'On Light' },
        { node_id: '400J5-F2C009', device_name: 'Off Light' },
      ],
      getLightSleepStatus: (nodeId, cb) => {
        setImmediate(() => cb?.(true, 'ok', { sleep: sleepState[nodeId] }));
      },
      setCCT,
      disconnect,
    });

    const fixedIso = '2026-06-21T19:00:00Z';
    const expected = calculateCCT(37.7749, -122.4194, new Date(fixedIso));
    await program.parseAsync(['node', 'test', 'auto-cct', '--time', fixedIso]);

    expect(fetchSpy).not.toHaveBeenCalled();
    expect(geoSpy).toHaveBeenCalledWith(undefined);
    expect(setCCT).toHaveBeenCalledTimes(1);
    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', expected.cct, expected.intensity, expect.any(Function));
    expect(disconnect).toHaveBeenCalledTimes(1);
  });

  test('targets specific device when argument is provided', async () => {
    const fetchSpy = spyUnexpectedFetch();
    const setCCT = vi.fn<LightController['setCCT']>((_id, _cct, _intensity, cb) => cb?.(true, 'ok'));
    const disconnect = vi.fn(async () => undefined);
    const targetDevice = { node_id: '400J5-F2C008', device_name: 'Target Light' };
    const otherDevice = { node_id: '400J5-F2C009', device_name: 'Other Light' };
    const findDeviceMock = vi.fn<(_c: LightController, q: string) => typeof targetDevice | null>((_c, query) =>
      query === 'Target' ? targetDevice : null
    );

    const { program } = createTestProgram(
      {
        getDevices: () => [targetDevice, otherDevice],
        getLightSleepStatus: (_id, cb) => setImmediate(() => cb?.(true, 'ok', { sleep: false })),
        setCCT,
        disconnect,
      },
      { findDevice: findDeviceMock }
    );

    const fixedIso = '2026-06-21T19:00:00Z';
    const expected = calculateCCT(37.7749, -122.4194, new Date(fixedIso));
    await program.parseAsync([
      'node',
      'test',
      'auto-cct',
      'Target',
      '--lat',
      '37.7749',
      '--lon',
      '-122.4194',
      '--time',
      fixedIso,
    ]);

    expect(fetchSpy).not.toHaveBeenCalled();
    expect(findDeviceMock).toHaveBeenCalledWith(expect.any(Object), 'Target');
    expect(setCCT).toHaveBeenCalledTimes(1);
    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', expected.cct, expected.intensity, expect.any(Function));
    expect(disconnect).toHaveBeenCalledTimes(1);
  });

  test.each([
    { limit: undefined, globalMax: 100, expected: 981 },
    { limit: 20, globalMax: 100, expected: 200 },
    { limit: 0, globalMax: 100, expected: 0 },
    { limit: 12, globalMax: 100, expected: 120 },
    { limit: 75, globalMax: 100, expected: 750 },
    { limit: 75, globalMax: 30, expected: 295 },
  ])('applies per-light circadian cap $limit with global maximum $globalMax', async ({
    limit,
    globalMax,
    expected,
  }) => {
    const fetchSpy = spyUnexpectedFetch();
    const setAutomaticCCT = vi.fn<NonNullable<LightController['setAutomaticCCT']>>((_id, _cct, _i, cb) =>
      cb?.(true, 'ok')
    );
    const fixedIso = '2026-06-21T19:00:00Z';
    const expectedCct = calculateCCT(37.7749, -122.4194, new Date(fixedIso)).cct;

    const { program } = createTestProgram(
      {
        getDevices: () => [
          {
            node_id: 'desk',
            device_name: 'Desk',
            backend: 'ble',
            capabilities: { cct_min: 2700, cct_max: 5500 },
          },
        ],
        setAutomaticCCT,
        disconnect: vi.fn(async () => undefined),
      },
      {
        loadConfig: (): Config => ({
          intensityMax: globalMax,
          circadianMaxByLight: limit === undefined ? { other: 0 } : { desk: limit, other: 0 },
        }),
      }
    );

    await program.parseAsync([
      'node',
      'test',
      'auto-cct',
      '--lat',
      '37.7749',
      '--lon',
      '-122.4194',
      '--time',
      fixedIso,
    ]);

    expect(fetchSpy).not.toHaveBeenCalled();
    expect(setAutomaticCCT).toHaveBeenCalledWith('desk', expectedCct, expected, expect.any(Function));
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

  test('continues past an offline light when targeting all lights', async () => {
    spyUnexpectedFetch();
    const setAutomaticCCT = vi.fn<NonNullable<LightController['setAutomaticCCT']>>((nodeId, _cct, _i, cb) => {
      if (nodeId === 'desk') cb?.(false, 'BLE access response timed out');
      else cb?.(true, 'Skipped: offline', { skipped: true, reason: 'offline' });
    });
    const disconnect = vi.fn(async () => undefined);
    const { program } = createTestProgram({
      getDevices: () => [
        { node_id: 'desk', device_name: 'Desk', backend: 'ble' },
        { node_id: 'back', device_name: 'Back', backend: 'ble' },
      ],
      setAutomaticCCT,
      disconnect,
    });

    await program.parseAsync([
      'node',
      'test',
      'auto-cct',
      '--lat',
      '37.7749',
      '--lon',
      '-122.4194',
      '--time',
      '2026-06-21T19:00:00Z',
    ]);

    expect(setAutomaticCCT).toHaveBeenNthCalledWith(
      1,
      'desk',
      expect.any(Number),
      expect.any(Number),
      expect.any(Function)
    );
    expect(setAutomaticCCT).toHaveBeenNthCalledWith(
      2,
      'back',
      expect.any(Number),
      expect.any(Number),
      expect.any(Function)
    );
    expect(disconnect).toHaveBeenCalledTimes(1);
    expect(process.exitCode).toBeUndefined();
  });

  test('rejects when every light fails in all-light auto-cct', async () => {
    spyUnexpectedFetch();
    const setAutomaticCCT = vi.fn<NonNullable<LightController['setAutomaticCCT']>>((_nodeId, _cct, _i, cb) => {
      cb?.(false, 'BLE access response timed out');
    });
    const disconnect = vi.fn(async () => undefined);
    const { program } = createTestProgram({
      getDevices: () => [
        { node_id: 'desk', device_name: 'Desk', backend: 'ble' },
        { node_id: 'back', device_name: 'Back', backend: 'ble' },
      ],
      setAutomaticCCT,
      disconnect,
    });

    await expect(
      program.parseAsync([
        'node',
        'test',
        'auto-cct',
        '--lat',
        '37.7749',
        '--lon',
        '-122.4194',
        '--time',
        '2026-06-21T19:00:00Z',
      ])
    ).rejects.toThrow('BLE access response timed out');
    expect(setAutomaticCCT).toHaveBeenCalledTimes(2);
    expect(disconnect).toHaveBeenCalledTimes(1);
  });

  test('skips the 250ms inter-light sleep on BLE backend', async () => {
    spyUnexpectedFetch();
    const setAutomaticCCT = vi.fn(
      (_: string, _cct: number, _intensity: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'OK');
      }
    );
    const { program } = createTestProgram({
      getDevices: () => [
        { node_id: 'l1', device_name: 'Light 1', backend: 'ble' },
        { node_id: 'l2', device_name: 'Light 2', backend: 'ble' },
        { node_id: 'l3', device_name: 'Light 3', backend: 'ble' },
        { node_id: 'l4', device_name: 'Light 4', backend: 'ble' },
      ],
      setAutomaticCCT,
      disconnect: vi.fn(async () => undefined),
    });

    const start = performance.now();
    await program.parseAsync([
      'node',
      'test',
      'auto-cct',
      '--lat',
      '37.7749',
      '--lon',
      '-122.4194',
      '--time',
      '2026-06-21T19:00:00Z',
    ]);
    const elapsedMs = performance.now() - start;

    expect(setAutomaticCCT).toHaveBeenCalledTimes(4);
    expect(elapsedMs).toBeLessThan(200);
  });

  test('uses batched POST /auto-cct when supported, skips disconnected BLE lights, and falls back cleanly on older daemons', async () => {
    spyUnexpectedFetch();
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
    const { program } = createTestProgram({
      getDevices: () => [
        { node_id: 'l1', device_name: 'Light 1', backend: 'ble' },
        { node_id: 'l2', device_name: 'Light 2', backend: 'ble' },
        { node_id: 'l3', device_name: 'Away Light', backend: 'ble', disconnected: true },
      ],
      applyAutomaticCctBatch,
      setAutomaticCCT,
      disconnect: vi.fn(async () => undefined),
    });

    await program.parseAsync([
      'node',
      'test',
      'auto-cct',
      '--lat',
      '37.7749',
      '--lon',
      '-122.4194',
      '--time',
      '2026-06-21T19:00:00Z',
    ]);

    expect(applyAutomaticCctBatch).toHaveBeenCalledTimes(1);
    expect(applyAutomaticCctBatch).toHaveBeenCalledWith([
      { key: 'l1', cct: expect.any(Number), intensity: expect.any(Number) },
      { key: 'l2', cct: expect.any(Number), intensity: expect.any(Number) },
    ]);
    expect(setAutomaticCCT).not.toHaveBeenCalled();

    const fallbackSet = vi.fn(
      (_: string, _cct: number, _intensity: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'OK');
      }
    );
    const { program: legacyProgram } = createTestProgram({
      getDevices: () => [
        { node_id: 'l1', device_name: 'Light 1', backend: 'ble' },
        { node_id: 'l2', device_name: 'Light 2', backend: 'ble' },
      ],
      applyAutomaticCctBatch: vi.fn(async () => null),
      setAutomaticCCT: fallbackSet,
      disconnect: vi.fn(async () => undefined),
    });
    await legacyProgram.parseAsync([
      'node',
      'test',
      'auto-cct',
      '--lat',
      '37.7749',
      '--lon',
      '-122.4194',
      '--time',
      '2026-06-21T19:00:00Z',
    ]);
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
      const { program } = createTestProgram({} as unknown as LightController);
      const customProgram = new (await import('commander')).Command();
      customProgram.exitOverride();
      const { registerCommands: reg } = await import('../commands.js');
      reg(customProgram, {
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
      await customProgram.parseAsync([
        'node',
        'test',
        'auto-cct',
        '--backend',
        'desktop',
        '--lat',
        '37.7749',
        '--lon',
        '-122.4194',
        '--time',
        '2026-06-21T19:00:00Z',
      ]);
      expect(disconnectMs).toBeGreaterThanOrEqual(0);
      expect(disconnectMs).toBeLessThan(500);
      void program;
    } finally {
      await new Promise<void>((resolve) => wss.close(() => resolve()));
    }
  }, 15_000);
});
