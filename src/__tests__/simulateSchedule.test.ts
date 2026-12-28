import { Command } from 'commander';
import { afterAll, afterEach, beforeAll, describe, expect, test, vi } from 'vitest';
import registerCommands from '../commands.js';
import type LightController from '../deviceControl/lightControl.js';

// Mock dependencies
vi.mock('../daylightSimulation/geoipUtil', () => ({
  getLocationFromIP: vi.fn(() => ({ ll: [37.7749, -122.4194] })),
}));

// Mock cctUtil to return predictable values
vi.mock('../daylightSimulation/cctUtil', () => ({
  calculateCCT: vi.fn(() => ({ cct: 5600, intensity: 500 })), // 500 = 50%
  parseCurveType: vi.fn(() => 'HANN'),
  CurveType: {
    HANN: 'hann',
  },
}));

describe('simulate-schedule command', () => {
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
    vi.clearAllMocks();
  });

  afterAll(() => {
    global.fetch = originalFetch;
  });

  test('runs simulation and calls setCCT', async () => {
    const setCCT = vi.fn(
      (_: string, _cct: number, _intensity: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'ok');
      }
    );
    const disconnect = vi.fn(async () => Promise.resolve());

    const controllerStub = {
      getDevices: vi.fn(() => [{ node_id: '400J5-F2C008', device_name: 'Key Light' }]),
      getLightSleepStatus: vi.fn(),
      turnLightOn: vi.fn((_: string, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'ok');
      }),
      setCCT,
      disconnect,
    };

    const deps = {
      createController: async () => controllerStub as unknown as LightController,
      findDevice: (_controller: LightController, _deviceQuery: string) => ({
        node_id: '400J5-F2C008',
        device_name: 'Key Light',
      }),
      asyncCommand:
        <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
        (...args: T) =>
          fn(...args),
      loadConfig: () => ({}) as Record<string, unknown>,
      saveWsUrl: undefined,
      sleep: async () => Promise.resolve(),
    };

    const program = new Command();
    program.exitOverride();
    registerCommands(program, deps);

    // Run simulation for 1 second with 200ms interval
    await program.parseAsync(['node', 'test', 'schedule', 'simulate', 'Key Light', '--duration', '1']);

    // Check that turnLightOn and setCCT were called
    expect(controllerStub.turnLightOn).toHaveBeenCalledWith('400J5-F2C008', expect.any(Function));
    expect(setCCT).toHaveBeenCalled();
    const [nodeId, cct, intensity] = setCCT.mock.calls[0];
    expect(nodeId).toBe('400J5-F2C008');
    expect(cct).toBe(5600);
    expect(intensity).toBe(500); // Base intensity without multiplier

    expect(disconnect).toHaveBeenCalled();
  });

  test('routes schedule simulate all on BLE through turnOnAllLights and setCCTAndIntensityForAllLights and skips disconnected lights', async () => {
    const turnOnAllLights = vi.fn(async (cb?: (success: boolean, message: string) => void) => {
      cb?.(true, 'OK');
    });
    const setCCTAndIntensityForAllLights = vi.fn(
      async (_cct: number, _intensity?: number, cb?: (success: boolean, message: string) => void) => {
        cb?.(true, 'OK');
      }
    );
    const turnLightOn = vi.fn();
    const setCCT = vi.fn();
    const disconnect = vi.fn(async () => undefined);

    const bleDevices = Array.from({ length: 20 }, (_, i) => ({
      node_id: `l${i + 1}`,
      device_name: `Light ${i + 1}`,
      device_type: 'ble-light',
      backend: 'ble',
      disconnected: i === 19,
    }));

    const controllerStub = {
      getDevices: vi.fn(() => bleDevices),
      turnOnAllLights,
      setCCTAndIntensityForAllLights,
      turnLightOn,
      setCCT,
      disconnect,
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
      loadConfig: () => ({ cctMin: 2700, cctMax: 6500 }) as Record<string, unknown>,
      sleep: async () => undefined,
    });

    await program.parseAsync(['node', 'test', 'schedule', 'simulate', 'all', '--duration', '1']);

    expect(turnOnAllLights).toHaveBeenCalledTimes(1);
    expect(setCCTAndIntensityForAllLights).toHaveBeenCalled();
    expect(turnLightOn).not.toHaveBeenCalled();
    expect(setCCT).not.toHaveBeenCalled();
    expect(disconnect).toHaveBeenCalledTimes(1);
  });
});
