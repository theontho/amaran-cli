import { describe, expect, it, vi } from 'vitest';
import { BleUnavailableError } from '../ble/availability.js';
import { CircadianScheduler, type CircadianSchedulerDeps } from '../ble/circadianScheduler.js';
import type { MeshLight } from '../ble/storage.js';
import type { Config } from '../config.js';

const lights: MeshLight[] = [
  { key: 'desk', name: '200x desk', address: 2, mac: '', model: '200x' },
  { key: 'back', name: '150c back', address: 10, mac: '', model: '150c' },
];

type Calculate = NonNullable<CircadianSchedulerDeps['calculate']>;
const target = (cct: number, percent: number) =>
  vi.fn(async () => ({ result: { cct }, percent }) as unknown as Awaited<ReturnType<Calculate>>);

function harness(config: Config, overrides: Partial<CircadianSchedulerDeps> = {}) {
  const timers: Array<{ callback: () => void; ms: number }> = [];
  const log = vi.fn();
  const automaticCct = vi.fn(async () => ({ skipped: false as const, strategy: 'cct' }));
  const scheduler = new CircadianScheduler({
    controller: { automaticCct },
    lights,
    loadConfig: () => config,
    calculate: target(2400, 40),
    now: () => new Date('2026-12-07T18:00:00.000Z'),
    log,
    setTimer: (callback, ms) => {
      timers.push({ callback, ms });
      return timers.length as unknown as NodeJS.Timeout;
    },
    clearTimer: () => undefined,
    ...overrides,
  });
  return { scheduler, automaticCct, log, timers };
}

describe('CircadianScheduler', () => {
  it('applies native CCT limits and per-light caps through the automatic-CCT path', async () => {
    const { scheduler, automaticCct } = harness({
      circadianDaemon: { enabled: true },
      extendCctBelowNative: false,
      circadianMaxByLight: { back: 25 },
    });

    await scheduler.runOnce();

    expect(automaticCct).toHaveBeenNthCalledWith(1, 'desk', { kelvin: 2700, brightness: 40 }, expect.any(AbortSignal));
    expect(automaticCct).toHaveBeenNthCalledWith(2, 'back', { kelvin: 2500, brightness: 25 }, expect.any(AbortSignal));
    expect(scheduler.state()).toMatchObject({
      enabled: true,
      intervalSeconds: 60,
      lastRunAt: '2026-12-07T18:00:00.000Z',
      lastTarget: { cct: 2400, intensity: 40 },
      lastLights: [
        { key: 'desk', kelvin: 2700, brightness: 40, outcome: 'cct' },
        { key: 'back', kelvin: 2500, brightness: 25, outcome: 'cct' },
      ],
    });
    expect(scheduler.state().lastError).toBeUndefined();
  });

  it('keeps updating other lights when one fails, and records skips', async () => {
    const automaticCct = vi
      .fn()
      .mockRejectedValueOnce(new Error('BLE access response timed out'))
      .mockResolvedValueOnce({ skipped: true, reason: 'manual-override' });
    const { scheduler } = harness({ circadianDaemon: { enabled: true } }, { controller: { automaticCct } });

    await expect(scheduler.runOnce()).resolves.toBeUndefined();

    expect(automaticCct).toHaveBeenCalledTimes(2);
    expect(scheduler.state()).toMatchObject({
      lastError: 'desk: BLE access response timed out',
      lastLights: [
        { key: 'desk', outcome: 'failed (BLE access response timed out)' },
        { key: 'back', outcome: 'skipped (manual-override)' },
      ],
    });
  });

  it('records a calculation failure without throwing or touching lights', async () => {
    const calculate = vi.fn(async () => {
      throw new Error('Latitude and longitude are required');
    }) as unknown as Calculate;
    const { scheduler, automaticCct, log } = harness({ circadianDaemon: { enabled: true } }, { calculate });

    await scheduler.runOnce();

    expect(automaticCct).not.toHaveBeenCalled();
    expect(scheduler.state().lastError).toBe('Latitude and longitude are required');
    expect(log).toHaveBeenCalledWith('Circadian run failed: Latitude and longitude are required');
  });

  it('logs only when the outcome changes', async () => {
    const calculate = target(2400, 40);
    const { scheduler, log } = harness({ circadianDaemon: { enabled: true } }, { calculate });

    await scheduler.runOnce();
    await scheduler.runOnce();
    calculate.mockResolvedValueOnce({ result: { cct: 2500 }, percent: 42 } as never);
    await scheduler.runOnce();

    expect(log.mock.calls.map(([line]) => line)).toEqual([
      'Circadian: 2400K at 40% → desk cct, back cct',
      'Circadian: 2500K at 42% → desk cct, back cct',
    ]);
  });

  it('does not run while disabled and re-checks the config every 30 seconds', async () => {
    const { scheduler, automaticCct, timers } = harness({ circadianDaemon: { enabled: false } });

    scheduler.start();
    expect(timers[0].ms).toBe(5000);
    timers[0].callback();
    await vi.waitFor(() => expect(timers).toHaveLength(2));

    expect(automaticCct).not.toHaveBeenCalled();
    expect(timers[1].ms).toBe(30_000);
  });

  it('runs on the configured interval once enabled', async () => {
    const config: Config = { circadianDaemon: { enabled: false } };
    const { scheduler, automaticCct, timers } = harness(config);
    scheduler.start();

    config.circadianDaemon = { enabled: true, intervalSeconds: 120 };
    scheduler.refresh();
    expect(timers.at(-1)?.ms).toBe(0);
    timers.at(-1)?.callback();
    await vi.waitFor(() => expect(timers.at(-1)?.ms).toBe(120_000));

    expect(automaticCct).toHaveBeenCalledTimes(2);
  });

  it('treats a config without circadianDaemon as disabled', () => {
    const { scheduler } = harness({});
    expect(scheduler.state()).toMatchObject({ enabled: false, intervalSeconds: 60 });
  });

  it('aborts an in-flight run when stopped', async () => {
    let seen: AbortSignal | undefined;
    const automaticCct = vi.fn(
      (_key: string, _body: Record<string, unknown>, signal?: AbortSignal) =>
        new Promise<never>((_resolve, reject) => {
          seen = signal;
          signal?.addEventListener('abort', () => reject(new Error('aborted')));
        })
    );
    const { scheduler, log } = harness({ circadianDaemon: { enabled: true } }, { controller: { automaticCct } });

    const run = scheduler.runOnce();
    await vi.waitFor(() => expect(seen).toBeDefined());
    await scheduler.stop();
    await run;

    expect(seen?.aborted).toBe(true);
    expect(automaticCct).toHaveBeenCalledTimes(1);
    expect(log).not.toHaveBeenCalled();
  });

  it('keeps the loop alive when the config cannot be read', async () => {
    let broken = false;
    const config: Config = { circadianDaemon: { enabled: true, intervalSeconds: 90 } };
    const { scheduler, automaticCct, timers, log } = harness(config, {
      loadConfig: () => {
        if (broken) throw new Error('Failed to load config: Unexpected end of JSON input');
        return config;
      },
    });
    scheduler.start();
    timers[0].callback();
    await vi.waitFor(() => expect(timers).toHaveLength(2));

    broken = true;
    timers[1].callback();
    await vi.waitFor(() => expect(timers).toHaveLength(3));

    expect(timers[2].ms).toBe(90_000);
    expect(automaticCct).toHaveBeenCalledTimes(2);
    expect(log).toHaveBeenLastCalledWith('Circadian run failed: Failed to load config: Unexpected end of JSON input');
  });

  it('orders reachable lights first, skips cooling lights, re-probes after cooldown, and preserves config order', async () => {
    const orderKeys = vi.fn(() => ['back', 'desk']);
    let deskCooling = true;
    let deskWasSilent = true;
    const automaticCct = vi.fn(async (key: string) => {
      if (key === 'desk') {
        deskWasSilent = false;
      }
      return { skipped: false as const, strategy: 'cct' };
    });
    const { scheduler, log } = harness(
      { circadianDaemon: { enabled: true } },
      {
        controller: {
          automaticCct,
          orderKeys,
          isCooling: (key) => key === 'desk' && deskCooling,
          wasSilent: (key) => key === 'desk' && deskWasSilent,
        },
      }
    );

    // Tick 1: desk is cooling -> skipped without probing BLE, back updated first, results stay in config order [desk, back].
    await scheduler.runOnce();
    expect(automaticCct.mock.calls.map(([k]) => k)).toEqual(['back']);
    expect(scheduler.state().lastLights?.map((l) => [l.key, l.outcome])).toEqual([
      ['desk', 'skipped (unreachable-cooldown)'],
      ['back', 'cct'],
    ]);
    expect(log).toHaveBeenLastCalledWith('Circadian: 2400K at 40% → desk skipped (unreachable-cooldown), back cct');

    // Tick 2: cooldown expired -> back probed first, then desk re-probed and recovers!
    deskCooling = false;
    automaticCct.mockClear();
    await scheduler.runOnce();
    expect(automaticCct.mock.calls.map(([k]) => k)).toEqual(['back', 'desk']);
    expect(scheduler.state().lastLights?.map((l) => [l.key, l.outcome])).toEqual([
      ['desk', 'cct'],
      ['back', 'cct'],
    ]);
  });

  it('breaks early when BLE reports unavailable without probing remaining lights', async () => {
    const automaticCct = vi.fn().mockRejectedValueOnce(new BleUnavailableError('Bluetooth adapter is off', 5000));
    const { scheduler } = harness({ circadianDaemon: { enabled: true } }, { controller: { automaticCct } });

    await scheduler.runOnce();

    expect(automaticCct).toHaveBeenCalledTimes(1);
    expect(scheduler.state()).toMatchObject({
      lastError: 'desk: Bluetooth adapter is off',
      lastLights: [
        { key: 'desk', outcome: 'failed (Bluetooth adapter is off)' },
        { key: 'back', outcome: 'skipped (ble-unavailable)' },
      ],
    });
  });
});
