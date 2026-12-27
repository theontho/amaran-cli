import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';
import type { Config, LightController } from '../deviceControl/types.js';
import { createTestProgram, spyUnexpectedFetch } from './cliTestUtils.js';

describe('auto-cct max-lux logic', () => {
  let fetchSpy: ReturnType<typeof spyUnexpectedFetch>;

  const setCCT = vi.fn<LightController['setCCT']>((_id, _cct, _intensity, cb) => cb?.(true, 'ok'));
  const disconnect = vi.fn(async () => undefined);

  async function runAutoCct(args: string[], config: Config = {}) {
    const { program } = createTestProgram(
      {
        getDevices: () => [{ node_id: '400J5-F2C008', device_name: 'Test Light' }],
        getLightSleepStatus: (_id, cb) => setImmediate(() => cb?.(true, 'ok', { sleep: false })),
        setCCT,
        disconnect,
      },
      { loadConfig: () => config }
    );
    await program.parseAsync(['node', 'test', 'auto-cct', '--lat', '0', '--lon', '0', ...args]);
  }

  beforeEach(() => {
    fetchSpy = spyUnexpectedFetch();
    setCCT.mockClear();
    disconnect.mockClear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  test('uses standard intensity when no max-lux provided', async () => {
    await runAutoCct(['--time', '2024-03-21T12:00:00Z']);

    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 5484, 996, expect.any(Function));
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  test('uses CLI max-lux as both simulation peak and fallback capacity when uncalibrated', async () => {
    await runAutoCct(['--time', '2024-03-21T08:00:00Z', '--max-lux', '200000']);

    // At 08:00Z (moderate sun altitude), normalized daily ratio (~59194/109881) sets ~53.9% -> 539
    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 4264, 539, expect.any(Function));
  });

  test('uses max-lux scaling from config', async () => {
    await runAutoCct(['--time', '2024-03-21T12:00:00Z'], { maxLux: 200000 });

    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 5484, 547, expect.any(Function));
  });

  test('CLI option overrides simulation peak against calibrated config max-lux', async () => {
    await runAutoCct(['--time', '2024-03-21T12:00:00Z', '--max-lux', '100000'], { maxLux: 200000 });

    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 5484, 498, expect.any(Function));
  });

  test('clamps night output to minimum intensity even when max-lux is set', async () => {
    await runAutoCct(['--time', '2024-03-21T00:00:00Z', '--max-lux', '200000']);

    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 1700, 50, expect.any(Function));
  });

  test('clamps intensity to 100% if lux exceeds calibrated max-lux', async () => {
    await runAutoCct(['--time', '2024-03-21T12:00:00Z'], { maxLux: 5000 });

    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 5484, 1000, expect.any(Function));
  });

  test('respects intensityMin even when max-lux scaling would fall below it', async () => {
    await runAutoCct(['--time', '2024-03-21T12:00:00Z'], { intensityMin: 10, maxLux: 10_000_000 });

    expect(setCCT).toHaveBeenCalledWith('400J5-F2C008', 5484, 100, expect.any(Function));
  });
});
