import { readFileSync, realpathSync } from 'node:fs';
import { setTimeout as delay } from 'node:timers/promises';
import type { Command } from 'commander';
import { z } from 'zod';
import type BleHttpController from '../../deviceControl/bleHttpControl.js';
import type { CommandCallback, CommandDeps, CommandOptions } from '../../deviceControl/types.js';
import { addStandardOptions, commandCallbackResult, requireBleController, runBleJsonCommand } from '../cmdUtils.js';
import { parseTargetList } from '../parseUtils.js';

const Status = z
  .object({
    id: z.string(),
    state: z.enum(['preparing', 'running', 'restoring', 'completed', 'cancelled', 'failed']),
    error: z.string().optional(),
  })
  .passthrough();
const StatusEnvelope = z.object({ data: Status });

export type ProgramStatus = z.infer<typeof Status>;

/**
 * Push live media samples to a running program without a redundant `GET /programs/:id`
 * before each sample. The daemon rejects `POST /programs/:id/sample` immediately if the
 * job is no longer accepting samples, at which point we fetch status once to confirm.
 */
export async function streamProgramSamples(
  ble: Pick<BleHttpController, 'getPrograms' | 'programSample'>,
  initialStatus: ProgramStatus,
  samples: AsyncIterable<Record<string, unknown>>
): Promise<ProgramStatus> {
  let status = initialStatus;
  if (!['preparing', 'running'].includes(status.state)) return status;
  for await (const sample of samples) {
    try {
      await commandCallbackResult((cb) => ble.programSample(status.id, sample, cb));
    } catch (error) {
      status = StatusEnvelope.parse(await commandCallbackResult((cb) => ble.getPrograms(status.id, cb))).data;
      if (!['preparing', 'running'].includes(status.state)) break;
      throw error;
    }
  }
  return status;
}

const ACTIVE_PROGRAM_STATES = new Set<ProgramStatus['state']>(['preparing', 'running', 'restoring']);
const PROGRAM_WAIT_MS = 30_000;
const LEGACY_POLL_FALLBACK_MS = 500;

async function abortableDelay(ms: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return;
  try {
    await delay(ms, undefined, signal ? { signal } : undefined);
  } catch (error) {
    if (signal?.aborted || (error instanceof Error && error.name === 'AbortError')) return;
    throw error;
  }
}

function shouldFallbackFromWait(httpStatus: number | undefined, message: string): boolean {
  if (httpStatus === 404) return true;
  if (httpStatus === 400) {
    return !message.startsWith('Unknown program ') || message.includes('?wait=');
  }
  return false;
}

/**
 * Wait for a running program to reach a terminal state using event-driven
 * `GET /programs/:id?wait=<ms>`, with automatic 500ms sleep fallback for legacy
 * daemons that ignore or reject `?wait=` and immediate abort on SIGINT/SIGTERM.
 */
export async function waitForProgram(
  ble: Pick<BleHttpController, 'getPrograms' | 'stopProgram'> & Partial<Pick<BleHttpController, 'waitProgram'>>,
  initialStatus: ProgramStatus,
  options: {
    signal?: AbortSignal;
    isInterrupted?: () => boolean;
    waitMs?: number;
    legacyPollMs?: number;
  } = {}
): Promise<ProgramStatus> {
  const parseStatus = async (invoke: (cb: CommandCallback) => void) =>
    StatusEnvelope.parse(await commandCallbackResult(invoke)).data;
  const waitMs = options.waitMs ?? PROGRAM_WAIT_MS;
  const legacyPollMs = options.legacyPollMs ?? LEGACY_POLL_FALLBACK_MS;
  const fastReturnThresholdMs = Math.min(Math.floor(waitMs / 2), 1000);
  const isInterrupted = () => Boolean(options.isInterrupted?.() || options.signal?.aborted);
  let status = initialStatus;
  let useWait = typeof ble.waitProgram === 'function';

  while (ACTIVE_PROGRAM_STATES.has(status.state)) {
    if (isInterrupted()) {
      status = await parseStatus((cb) => ble.stopProgram(status.id, cb));
      break;
    }
    if (useWait && ble.waitProgram) {
      const waitFn = ble.waitProgram.bind(ble);
      const startedAt = Date.now();
      const outcome = await new Promise<
        { ok: true; data: unknown } | { ok: false; message: string; httpStatus?: number }
      >((resolve) => {
        waitFn(status.id, waitMs, options.signal, (success, message, data) => {
          if (success) {
            resolve({ ok: true, data });
          } else {
            const httpStatus =
              data && typeof data === 'object' && typeof (data as { httpStatus?: unknown }).httpStatus === 'number'
                ? (data as { httpStatus: number }).httpStatus
                : undefined;
            resolve({ ok: false, message, httpStatus });
          }
        });
      });
      if (outcome.ok) {
        status = StatusEnvelope.parse(outcome.data).data;
        if (
          ACTIVE_PROGRAM_STATES.has(status.state) &&
          !isInterrupted() &&
          Date.now() - startedAt < fastReturnThresholdMs
        ) {
          await abortableDelay(legacyPollMs, options.signal);
        }
        continue;
      }
      if (isInterrupted()) continue;
      if (shouldFallbackFromWait(outcome.httpStatus, outcome.message)) {
        useWait = false;
      } else {
        throw new Error(outcome.message);
      }
    }
    await abortableDelay(legacyPollMs, options.signal);
    if (isInterrupted()) continue;
    status = await parseStatus((cb) => ble.getPrograms(status.id, cb));
  }
  return status;
}

async function run(deps: CommandDeps, options: CommandOptions, body: Record<string, unknown>) {
  const { MediaSourceSchema, mediaCommand, mediaSamples } = await import('../../ble/media.js');
  const source = body.source === undefined ? undefined : MediaSourceSchema.parse(body.source);
  const localSource = source && (source.kind === 'camera' || source.kind === 'microphone') ? source : undefined;
  if (localSource && options.background)
    throw new Error('Live camera/microphone capture stays with this CLI; use files or timelines for background jobs');
  // Check the capture before starting the job: starting it replaces any program already running on the targets.
  if (localSource) mediaCommand(localSource);
  const capture = new AbortController();
  const waitAbort = new AbortController();
  const controller = await deps.createController(options.url, options.clientId, options.debug, 'ble');
  const ble = requireBleController(controller);
  const parseStatus = async (invoke: (cb: CommandCallback) => void) =>
    StatusEnvelope.parse(await commandCallbackResult(invoke)).data;
  let interrupted = false;
  const interrupt = () => {
    interrupted = true;
    capture.abort(new Error('CLI capture interrupted'));
    waitAbort.abort(new Error('CLI program wait interrupted'));
  };
  process.once('SIGINT', interrupt);
  process.once('SIGTERM', interrupt);
  try {
    const request = localSource
      ? { ...body, source: { kind: 'samples', media: localSource.kind === 'camera' ? 'image' : 'audio' } }
      : body;
    let status = await parseStatus((cb) => ble.startProgram(request, cb));
    if (interrupted) {
      await commandCallbackResult((cb) => ble.stopProgram(status.id, cb));
      process.exitCode = 130;
      return;
    }
    if (options.background) {
      console.log(JSON.stringify(status, null, 2));
      return;
    }
    if (localSource) {
      try {
        status = await streamProgramSamples(ble, status, mediaSamples(localSource, capture.signal));
      } catch (error) {
        if (!interrupted) {
          await commandCallbackResult((cb) => ble.stopProgram(status.id, cb));
          throw error;
        }
      }
    }
    status = await waitForProgram(ble, status, {
      signal: waitAbort.signal,
      isInterrupted: () => interrupted,
    });
    console.log(JSON.stringify(status, null, 2));
    if (status.state === 'failed') throw new Error(status.error ?? 'Program failed');
    if (status.state === 'cancelled') process.exitCode = interrupted ? 130 : 1;
  } finally {
    capture.abort(new Error('CLI capture ended'));
    waitAbort.abort(new Error('CLI program ended'));
    process.removeListener('SIGINT', interrupt);
    process.removeListener('SIGTERM', interrupt);
    await controller.disconnect();
  }
}

function common(command: Command): Command {
  if (!command.options.some((option) => option.long === '--targets'))
    command.option('--targets <keys>', 'Comma-separated fixture keys/group IDs or all');
  return addStandardOptions(
    command
      .option('--background', 'Return the daemon-owned job ID without waiting')
      .option('--no-restore', 'Keep final settings instead of restoring the initial state')
  );
}
export function registerPrograms(ble: Command, deps: CommandDeps) {
  common(
    ble.command('program <file>').description('Run a validated JSON lighting timeline; at most two cues per second')
  ).action(
    deps.asyncCommand(async (file: string, options: CommandOptions) => {
      const data = z.record(z.unknown()).parse(JSON.parse(readFileSync(file, 'utf8')));
      await run(deps, options, {
        ...data,
        kind: 'timeline',
        targets: options.targets === undefined ? (data.targets ?? 'all') : parseTargetList(options.targets),
        restore: options.restore === false ? false : (data.restore ?? true),
      });
    })
  );
  common(
    ble
      .command('audio <file>')
      .description('Drive brightness from a local audio file, without uploading audio')
      .option('--seconds <seconds>', 'Maximum run duration, 1-1200 seconds', '30')
      .option('--max <percent>', 'Maximum brightness', '100')
      .option('--gain <gain>', 'Audio sensitivity', '3')
  ).action(
    deps.asyncCommand(async (file: string, options: CommandOptions) => {
      await run(deps, options, {
        kind: 'audio',
        targets: parseTargetList(options.targets),
        source: { kind: 'audio-file', file: realpathSync(file) },
        duration: Number(options.seconds),
        maxBrightness: Number(options.max),
        gain: Number(options.gain),
        restore: options.restore,
      });
    })
  );
  common(
    ble
      .command('microphone [device]')
      .description('Explicitly capture local microphone audio to drive brightness; macOS permission required')
      .option('--seconds <seconds>', 'Maximum run duration, 1-1200 seconds', '30')
      .option('--max <percent>', 'Maximum brightness', '100')
      .option('--gain <gain>', 'Audio sensitivity', '3')
  ).action(
    deps.asyncCommand(async (device: string | undefined, options: CommandOptions) => {
      await run(deps, options, {
        kind: 'audio',
        targets: parseTargetList(options.targets),
        source: { kind: 'microphone', device: Number(device ?? 0) },
        duration: Number(options.seconds),
        maxBrightness: Number(options.max),
        gain: Number(options.gain),
        restore: options.restore,
      });
    })
  );
  common(
    ble
      .command('picker')
      .description('Drive HSI from a local image or live camera; no images are uploaded')
      .requiredOption('--targets <keys>', 'HSI-capable fixture keys/group IDs')
      .option('--image <file>', 'Use a local image instead of the camera')
      .option('--camera <index>', 'Live camera index (default 0)')
      .option('--region <x,y,width,height>', 'Optional pixel crop')
      .option('--seconds <seconds>', 'Maximum run duration, 1-1200 seconds', '30')
      .option('--max <percent>', 'Output brightness', '100')
  ).action(
    deps.asyncCommand(async (options: CommandOptions) => {
      if (options.image && options.camera) throw new Error('Choose an image or a camera, not both');
      let region: { x: number; y: number; width: number; height: number } | undefined;
      if (options.region !== undefined) {
        const values = String(options.region)
          .split(',')
          .map((value) => value.trim());
        if (values.length !== 4 || values.some((value) => !/^\d+$/.test(value)))
          throw new Error('Region must be x,y,width,height integers');
        const [x, y, width, height] = values.map(Number);
        region = { x, y, width, height };
      }
      const source = options.image
        ? { kind: 'image-file', file: realpathSync(String(options.image)), region }
        : { kind: 'camera', device: Number(options.camera ?? 0), region };
      await run(deps, options, {
        kind: 'picker',
        targets: parseTargetList(options.targets),
        source,
        duration: Number(options.seconds),
        maxBrightness: Number(options.max),
        restore: options.restore,
      });
    })
  );
  addStandardOptions(
    ble.command('jobs <action> [id]').description('List, inspect or stop a running lighting program')
  ).action(
    deps.asyncCommand(async (action: string, id: string | undefined, options: CommandOptions) => {
      if (!['list', 'status', 'stop'].includes(action) || (action !== 'list' && !id))
        throw new Error('Use jobs list, jobs status ID, or jobs stop ID');
      await runBleJsonCommand(deps, options, (api, cb) =>
        action === 'stop' ? api.stopProgram(id ?? '', cb) : api.getPrograms(action === 'list' ? undefined : id, cb)
      );
    })
  );
}
