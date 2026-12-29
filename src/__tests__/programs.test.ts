import { afterEach, describe, expect, it, vi } from 'vitest';
import type { BatchResult } from '../ble/controller.js';
import * as media from '../ble/media.js';

afterEach(() => vi.restoreAllMocks());

import { decodeAudio, decodeImage, FrameAssembler, MediaSourceSchema } from '../ble/media.js';
import { ProgramSchema, Programs } from '../ble/programs.js';
import type { MeshConfig } from '../ble/storage.js';
import type { FixtureState } from '../ble/telink.js';

function controller() {
  let state: FixtureState = {
    mode: 'cct',
    cct: 3200,
    gm: 0,
    intensity: 10,
    sleep: false,
    observedAt: new Date().toISOString(),
  };
  const config: MeshConfig = {
    source: 32766,
    netKey: '0'.repeat(32),
    appKey: '1'.repeat(32),
    lights: [{ key: 'back', name: 'Back', mac: '', address: 10, model: '150c' }],
  };
  return {
    config,
    snapshot: vi.fn(async () => ({ back: structuredClone(state) })),
    overrideStatus: () => ({ back: 0 }),
    override: vi.fn(async () => ({ back: 0 })),
    reserveControl: vi.fn(async () => undefined),
    batch: vi.fn(async (_keys: string[], action: string, body: Record<string, unknown>): Promise<BatchResult> => {
      if (action === 'brightness') state.intensity = Number(body.value) * 10;
      return { delivery: 'batched-unicast', states: { back: structuredClone(state) } };
    }),
    restore: vi.fn(async (states: Record<string, FixtureState>) => {
      state = structuredClone(states.back);
      return states;
    }),
    state: () => state,
  };
}
async function waitFor(predicate: () => boolean) {
  const end = Date.now() + 4000;
  while (!predicate()) {
    if (Date.now() > end) throw new Error('Timed out waiting for program');
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
}

const FAST_TIME_SCALE = 0.03;

describe('bounded media programs', () => {
  it('accepts validated numeric samples without capturing devices in the daemon', async () => {
    const control = controller();
    const jobs = new Programs(control, () => ['back'], { timeScale: FAST_TIME_SCALE });
    const job = await jobs.start({
      kind: 'picker',
      targets: 'all',
      duration: 1,
      source: { kind: 'samples', media: 'image' },
    });
    jobs.sample(job.id, { rgb: [0, 255, 0] });
    await waitFor(() => jobs.get(job.id).frames > 0);
    expect(control.batch).toHaveBeenCalledWith(
      ['back'],
      'color',
      { color: '#00ff00', brightness: 100 },
      false,
      expect.any(AbortSignal),
      undefined,
      { persistSteady: false }
    );
    expect(() => jobs.sample(job.id, { rms: 0.5 })).toThrow('kind');
    expect(() => jobs.sample(job.id, { rgb: [0, 256, 0] })).toThrow();
    await waitFor(() => jobs.get(job.id).state === 'completed');
    expect(() => jobs.sample(job.id, { rgb: [0, 255, 0] })).toThrow('not accepting');
    await jobs.close();
  });
  it('starts the media duration after the first frame, not during source initialization', async () => {
    vi.spyOn(media, 'mediaCommand').mockReturnValue({ executable: 'unused', args: [], frameBytes: 4, audio: true });
    vi.spyOn(media, 'mediaSamples').mockImplementation(async function* () {
      await new Promise((resolve) => setTimeout(resolve, 45));
      yield { rms: 0.5 };
    });
    const control = controller();
    const jobs = new Programs(control, () => ['back'], { timeScale: FAST_TIME_SCALE });
    const job = await jobs.start({
      kind: 'audio',
      targets: 'all',
      duration: 1,
      source: { kind: 'microphone', device: 0 },
    });
    await waitFor(() => ['completed', 'failed'].includes(jobs.get(job.id).state));
    expect(jobs.get(job.id)).toMatchObject({ state: 'completed', frames: 1 });
    await jobs.close();
  });
  it('validates cue ordering, source kinds and camera input before operation', () => {
    expect(() =>
      ProgramSchema.parse({
        kind: 'timeline',
        targets: 'all',
        duration: 1,
        steps: [
          { at: 1, action: 'brightness', args: { value: 1 } },
          { at: 0, action: 'off', args: {} },
        ],
      })
    ).toThrow();
    expect(() =>
      ProgramSchema.parse({ kind: 'audio', targets: 'all', source: { kind: 'camera', device: 0 } })
    ).toThrow();
    expect(() => MediaSourceSchema.parse({ kind: 'camera', device: -1 })).toThrow();
  });
  it('decodes RMS and image averages without accepting nonfinite samples', () => {
    const pcm = Buffer.alloc(8);
    pcm.writeFloatLE(0.5);
    pcm.writeFloatLE(-0.5, 4);
    expect(decodeAudio(pcm)).toEqual({ rms: 0.5 });
    // Unaligned subarray (byteOffset % 4 !== 0) matches aligned Float32Array fast path.
    const padded = Buffer.alloc(10);
    pcm.copy(padded, 1);
    expect(decodeAudio(padded.subarray(1, 9))).toEqual({ rms: 0.5 });
    pcm.writeFloatLE(NaN);
    expect(() => decodeAudio(pcm)).toThrow('Nonfinite');
    expect(decodeImage(Buffer.from([0, 255, 0, 255, 0, 0]))).toEqual({ rgb: [128, 128, 0] });
    expect(() => decodeImage(Buffer.from([1, 2]))).toThrow('Invalid RGB frame');

    // FrameAssembler handles split chunks, exact frames, and multi-frame chunks identically.
    const frame1 = Buffer.from([10, 20, 30, 30, 40, 50]);
    const frame2 = Buffer.from([100, 150, 200, 100, 150, 200]);
    const assembler = new FrameAssembler(6, decodeImage);
    expect(assembler.push(frame1.subarray(0, 2))).toBeUndefined();
    expect(assembler.push(frame1.subarray(2, 5))).toBeUndefined();
    expect(assembler.push(Buffer.concat([frame1.subarray(5), frame2.subarray(0, 2)]))).toEqual({
      rgb: [20, 30, 40],
    });
    expect(assembler.push(frame2.subarray(2))).toEqual({ rgb: [100, 150, 200] });
    // Multi-frame single chunk returns latest decoded frame.
    expect(assembler.push(Buffer.concat([frame1, frame2]))).toEqual({ rgb: [100, 150, 200] });
  });
  it('runs a timeline and restores the original settings and override', async () => {
    const control = controller();
    const jobs = new Programs(control, () => ['back'], { timeScale: FAST_TIME_SCALE });
    const job = await jobs.start({
      kind: 'timeline',
      targets: 'all',
      duration: 1,
      steps: [{ at: 0, action: 'brightness', args: { value: 2 } }],
    });
    await waitFor(() => jobs.get(job.id).state === 'completed');
    expect(jobs.get(job.id).frames).toBe(1);
    expect(control.state().intensity).toBe(10);
    expect(control.restore).toHaveBeenCalledOnce();
    expect(control.override).toHaveBeenLastCalledWith(['back'], 0);
    await jobs.close();
  });
  it('manual takeover cancels future cues without restoring over the new intent', async () => {
    const control = controller();
    const jobs = new Programs(control, () => ['back'], { timeScale: FAST_TIME_SCALE });
    const job = await jobs.start({
      kind: 'timeline',
      targets: 'all',
      duration: 2,
      steps: [
        { at: 0, action: 'brightness', args: { value: 2 } },
        { at: 1, action: 'brightness', args: { value: 3 } },
      ],
    });
    await waitFor(() => jobs.get(job.id).frames === 1);
    await jobs.cancelTargets(['back']);
    expect(jobs.get(job.id).state).toBe('cancelled');
    expect(control.batch).toHaveBeenCalledOnce();
    expect(control.restore).not.toHaveBeenCalled();
    await jobs.close();
  });
  it('newer concurrent requests supersede a queued start for the same targets', async () => {
    const control = controller();
    const jobs = new Programs(control, () => ['back'], { timeScale: FAST_TIME_SCALE });
    const program = {
      kind: 'timeline',
      targets: 'all',
      duration: 1,
      steps: [{ at: 0.5, action: 'brightness', args: { value: 2 } }],
    };
    const results = await Promise.allSettled([jobs.start(program), jobs.start(program)]);
    expect(results[0].status).toBe('rejected');
    expect(results[1].status).toBe('fulfilled');
    await jobs.close();
    expect(jobs.list().every((job) => !['running', 'preparing', 'restoring'].includes(job.state))).toBe(true);
  });
  it('surfaces a failed cue and prevents later writes', async () => {
    const control = controller();
    control.batch.mockRejectedValueOnce(new Error('fixture offline'));
    const jobs = new Programs(control, () => ['back'], { timeScale: FAST_TIME_SCALE });
    const job = await jobs.start({
      kind: 'timeline',
      targets: 'all',
      duration: 2,
      steps: [
        { at: 0, action: 'brightness', args: { value: 2 } },
        { at: 1, action: 'brightness', args: { value: 3 } },
      ],
    });
    await waitFor(() => jobs.get(job.id).state === 'failed');
    expect(jobs.get(job.id).error).toContain('fixture offline');
    expect(control.batch).toHaveBeenCalledOnce();
    expect(control.restore).toHaveBeenCalledOnce();
    await jobs.close();
  });
  it('restores prior overrides across multiple fixtures in a single batched call', async () => {
    const baseState: FixtureState = {
      mode: 'cct',
      cct: 3200,
      gm: 0,
      intensity: 100,
      sleep: false,
      observedAt: new Date().toISOString(),
    };
    const multiConfig: MeshConfig = {
      source: 32766,
      netKey: '0'.repeat(32),
      appKey: '1'.repeat(32),
      lights: [
        { key: 'desk', name: 'Desk', mac: '', address: 6, model: '200x-s' },
        { key: 'back', name: 'Back', mac: '', address: 10, model: '150c' },
      ],
    };

    // Uniform prior overrides (all 0) restore in one batched controller.override call.
    const uniformControl = {
      config: multiConfig,
      snapshot: vi.fn(async () => ({ desk: structuredClone(baseState), back: structuredClone(baseState) })),
      overrideStatus: () => ({ desk: 0, back: 0 }),
      override: vi.fn(async () => ({ desk: 0, back: 0 })),
      restoreOverrides: vi.fn(async () => ({ desk: 0, back: 0 })),
      reserveControl: vi.fn(async () => undefined),
      batch: vi.fn(
        async (): Promise<BatchResult> => ({
          delivery: 'batched-unicast',
          states: { desk: structuredClone(baseState), back: structuredClone(baseState) },
        })
      ),
      restore: vi.fn(async (states: Record<string, FixtureState>) => states),
    };
    const uniformJobs = new Programs(uniformControl, () => ['desk', 'back'], { timeScale: FAST_TIME_SCALE });
    const job1 = await uniformJobs.start({
      kind: 'timeline',
      targets: 'all',
      duration: 1,
      steps: [{ at: 0, action: 'brightness', args: { value: 20 } }],
    });
    await waitFor(() => uniformJobs.get(job1.id).state === 'completed');
    expect(uniformControl.override).toHaveBeenCalledExactlyOnceWith(['desk', 'back'], 0);
    await uniformJobs.close();

    // Heterogeneous prior overrides restore in one batched restoreOverrides call.
    const heteroControl = {
      ...uniformControl,
      overrideStatus: () => ({ desk: 600_000, back: 0 }),
      override: vi.fn(async () => ({ desk: 600_000, back: 0 })),
      restoreOverrides: vi.fn(async (_overrides: Record<string, number | null>) => ({ desk: 600_000, back: 0 })),
    };
    const heteroJobs = new Programs(heteroControl, () => ['desk', 'back'], { timeScale: FAST_TIME_SCALE });
    const job2 = await heteroJobs.start({
      kind: 'timeline',
      targets: 'all',
      duration: 1,
      steps: [{ at: 0, action: 'brightness', args: { value: 20 } }],
    });
    await waitFor(() => heteroJobs.get(job2.id).state === 'completed');
    expect(heteroControl.override).not.toHaveBeenCalled();
    expect(heteroControl.restoreOverrides).toHaveBeenCalledOnce();
    const arg = heteroControl.restoreOverrides.mock.calls[0]?.[0];
    expect(arg?.back).toBe(0);
    expect(arg?.desk).toBeGreaterThan(9);
    await heteroJobs.close();

    // Preserves indefinite (null) overrides for single-target and all-indefinite restorations.
    const singleIndefControl = {
      ...uniformControl,
      overrideStatus: () => ({ desk: Number.MAX_SAFE_INTEGER }),
      override: vi.fn(async () => ({ desk: Number.MAX_SAFE_INTEGER })),
    };
    const singleIndefJobs = new Programs(singleIndefControl, () => ['desk'], { timeScale: FAST_TIME_SCALE });
    const job3 = await singleIndefJobs.start({
      kind: 'timeline',
      targets: ['desk'],
      duration: 1,
      steps: [{ at: 0, action: 'brightness', args: { value: 20 } }],
    });
    await waitFor(() => singleIndefJobs.get(job3.id).state === 'completed');
    expect(singleIndefControl.override).toHaveBeenCalledExactlyOnceWith(['desk'], null);
    await singleIndefJobs.close();

    const allIndefControl = {
      ...uniformControl,
      overrideStatus: () => ({ desk: Number.MAX_SAFE_INTEGER, back: Number.MAX_SAFE_INTEGER }),
      override: vi.fn(async () => ({ desk: Number.MAX_SAFE_INTEGER, back: Number.MAX_SAFE_INTEGER })),
    };
    const allIndefJobs = new Programs(allIndefControl, () => ['desk', 'back'], { timeScale: FAST_TIME_SCALE });
    const job4 = await allIndefJobs.start({
      kind: 'timeline',
      targets: 'all',
      duration: 1,
      steps: [{ at: 0, action: 'brightness', args: { value: 20 } }],
    });
    await waitFor(() => allIndefJobs.get(job4.id).state === 'completed');
    expect(allIndefControl.override).toHaveBeenCalledExactlyOnceWith(['desk', 'back'], null);
    await allIndefJobs.close();
  });

  it('deduplicates validation by fixture model while preserving exact first-failing fixture name and unknown-key errors', async () => {
    const baseState: FixtureState = {
      mode: 'cct',
      cct: 3200,
      gm: 0,
      intensity: 100,
      sleep: false,
      observedAt: new Date().toISOString(),
    };
    const mixedConfig: MeshConfig = {
      source: 32766,
      netKey: '0'.repeat(32),
      appKey: '1'.repeat(32),
      lights: [
        { key: 'color-1', name: 'Color One', mac: '', address: 10, model: '150c' },
        { key: 'color-2', name: 'Color Two', mac: '', address: 11, model: '150c' },
        { key: 'desk-1', name: 'Desk First', mac: '', address: 12, model: '200x-s' },
        { key: 'desk-2', name: 'Desk Second', mac: '', address: 13, model: '200x-s' },
      ],
    };
    const ctrl = {
      config: mixedConfig,
      snapshot: vi.fn(async () =>
        Object.fromEntries(mixedConfig.lights.map((l) => [l.key, structuredClone(baseState)]))
      ),
      overrideStatus: () => Object.fromEntries(mixedConfig.lights.map((l) => [l.key, 0])),
      override: vi.fn(async () => Object.fromEntries(mixedConfig.lights.map((l) => [l.key, 0]))),
      reserveControl: vi.fn(async () => undefined),
      batch: vi.fn(
        async (): Promise<BatchResult> => ({
          delivery: 'batched-unicast',
          states: Object.fromEntries(mixedConfig.lights.map((l) => [l.key, structuredClone(baseState)])),
        })
      ),
      restore: vi.fn(async (states: Record<string, FixtureState>) => states),
    };
    const jobs = new Programs(ctrl, (t) => (t === 'all' ? mixedConfig.lights.map((l) => l.key) : t), {
      timeScale: FAST_TIME_SCALE,
    });

    // Mixed-model HSI timeline must fail naming the exact first failing fixture ("Desk First", not "Desk Second").
    await expect(
      jobs.start({
        kind: 'timeline',
        targets: ['color-1', 'color-2', 'desk-1', 'desk-2'],
        duration: 2,
        steps: [{ at: 0, action: 'hsi', args: { hue: 120, saturation: 100, brightness: 50 } }],
      })
    ).rejects.toThrow('Desk First does not support HSI');

    // Unknown fixture after valid same-model fixtures still fails with Unknown fixture.
    await expect(
      jobs.start({
        kind: 'timeline',
        targets: ['color-1', 'color-2', 'missing-light'],
        duration: 2,
        steps: [{ at: 0, action: 'brightness', args: { value: 20 } }],
      })
    ).rejects.toThrow('Unknown fixture missing-light');

    await jobs.close();
  });

  it('cleans up Programs.wait() waiters on timeout, abort, NaN, and completion without leaking closures', async () => {
    const control = controller();
    const jobs = new Programs(control, () => ['back'], { timeScale: 0.2 });
    const job = await jobs.start({
      kind: 'timeline',
      targets: 'all',
      duration: 5,
      restore: false,
      steps: [{ at: 4.5, action: 'brightness', args: { value: 25 } }],
    });
    try {
      // NaN waitMs returns immediately without registering a leaked waiter
      const nanStatus = await jobs.wait(job.id, Number.NaN);
      expect(nanStatus.id).toBe(job.id);
      expect(jobs.waiterCount(job.id)).toBe(0);

      // Repeated short timeouts clean up every waiter immediately
      for (let i = 0; i < 10; i++) {
        await jobs.wait(job.id, 5);
        expect(jobs.waiterCount(job.id)).toBe(0);
      }

      // Aborted waits remove their waiter immediately
      const ac = new AbortController();
      const pending = jobs.wait(job.id, 30_000, ac.signal);
      expect(jobs.waiterCount(job.id)).toBe(1);
      ac.abort();
      await pending;
      expect(jobs.waiterCount(job.id)).toBe(0);

      // Stopping the job wakes active waiters and drains the set to 0
      const activeWait = jobs.wait(job.id, 30_000);
      expect(jobs.waiterCount(job.id)).toBe(1);
      await jobs.stop(job.id);
      const done = await activeWait;
      expect(done.state).toBe('cancelled');
      expect(jobs.waiterCount(job.id)).toBe(0);
    } finally {
      await jobs.close();
    }
  });
});
