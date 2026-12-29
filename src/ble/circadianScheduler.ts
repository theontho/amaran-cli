import { automaticCctForDevice } from '../commands/daylightSimulation/autoCct.js';
import type { Config } from '../config.js';
import { DEFAULT_CURVE } from '../daylightSimulation/constants.js';
import { calculateCurrentCCT } from '../daylightSimulation/currentCct.js';
import {
  type CircadianLightResult,
  DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS,
  type DaemonCircadianState,
  daemonCircadianSettings,
} from '../daylightSimulation/daemonCircadianSettings.js';
import { BleUnavailableError } from './availability.js';
import { type AutomaticCctBatchOutcome, capabilities } from './controller.js';
import type { MeshLight } from './storage.js';

/** How often a disabled scheduler re-reads the config, so `config --circadian-daemon true` applies without a restart. */
const DISABLED_POLL_MS = 30_000;
const FIRST_RUN_DELAY_MS = 5_000;

type AutomaticResult = { skipped: true; reason: string } | { skipped: false; strategy: string };

export interface CircadianSchedulerDeps {
  controller: {
    automaticCct(key: string, body: Record<string, unknown>, signal?: AbortSignal): Promise<AutomaticResult>;
    automaticCctScheduledBatch?(
      targets: Array<{ key: string; body: Record<string, unknown> }>,
      signal?: AbortSignal
    ): Promise<Record<string, AutomaticCctBatchOutcome>>;
    orderKeys?(keys: string[]): string[];
    isCooling?(key: string): boolean;
    wasSilent?(key: string): boolean;
  };
  lights: MeshLight[];
  loadConfig: () => Readonly<Config> | null;
  calculate?: typeof calculateCurrentCCT;
  now?: () => Date;
  log?: (message: string) => void;
  setTimer?: (callback: () => void, ms: number) => NodeJS.Timeout;
  clearTimer?: (timer: NodeJS.Timeout) => void;
}

/**
 * Runs the auto-cct loop inside the BLE daemon instead of spawning `amaran-cli auto-cct` from a timer every minute.
 * It applies the same per-light rules as the CLI (native CCT extension, per-light caps) through the controller's
 * automatic-CCT path, which already skips manual overrides, lights that are off and fixtures that are overheating.
 */
export class CircadianScheduler {
  private timer: NodeJS.Timeout | undefined;
  private inFlight: Promise<void> | undefined;
  private abort: AbortController | undefined;
  private stopped = false;
  private lastSummary: string | undefined;
  private silentCursor = 0;
  private readonly status: DaemonCircadianState = {
    enabled: false,
    intervalSeconds: DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS,
    curve: DEFAULT_CURVE,
    running: false,
  };

  constructor(private readonly deps: CircadianSchedulerDeps) {}

  start(): void {
    this.stopped = false;
    this.schedule(FIRST_RUN_DELAY_MS);
  }

  /** Re-read the settings now, e.g. after the dashboard changed them, and run promptly if newly enabled. */
  refresh(): void {
    if (this.stopped) return;
    const wasEnabled = this.status.enabled;
    this.readSettings();
    if (this.status.enabled && !wasEnabled) this.schedule(0);
    else if (!this.inFlight) this.schedule(this.status.enabled ? this.status.intervalSeconds * 1000 : DISABLED_POLL_MS);
  }

  async stop(): Promise<void> {
    this.stopped = true;
    if (this.timer) (this.deps.clearTimer ?? clearTimeout)(this.timer);
    this.timer = undefined;
    this.abort?.abort(new Error('Circadian scheduler stopped'));
    await this.inFlight?.catch(() => undefined);
  }

  state(): DaemonCircadianState {
    this.readSettings();
    return { ...this.status, lastLights: this.status.lastLights?.map((light) => ({ ...light })) };
  }

  /** Apply the current circadian target once. Never throws: failures are recorded in the state and logged once. */
  async runOnce(): Promise<void> {
    if (this.inFlight) return this.inFlight;
    this.inFlight = this.apply().finally(() => {
      this.inFlight = undefined;
    });
    return this.inFlight;
  }

  private schedule(ms: number): void {
    if (this.stopped) return;
    if (this.timer) (this.deps.clearTimer ?? clearTimeout)(this.timer);
    this.timer = (this.deps.setTimer ?? setTimeout)(() => void this.tick(), ms);
  }

  private async tick(): Promise<void> {
    this.timer = undefined;
    try {
      this.readSettings();
      if (this.status.enabled) await this.runOnce();
    } catch (error) {
      // An unreadable config (e.g. mid-edit) must not crash the daemon or stop the loop; keep the last settings.
      this.status.lastError = (error as Error).message;
      this.report(`Circadian run failed: ${this.status.lastError}`);
    } finally {
      this.schedule(this.status.enabled ? this.status.intervalSeconds * 1000 : DISABLED_POLL_MS);
    }
  }

  private readSettings(): Readonly<Config> {
    const config = this.deps.loadConfig() ?? {};
    const settings = daemonCircadianSettings(config);
    this.status.enabled = settings?.enabled ?? false;
    this.status.intervalSeconds = settings?.intervalSeconds ?? DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS;
    this.status.curve = config.defaultCurve ?? DEFAULT_CURVE;
    return config;
  }

  private async apply(): Promise<void> {
    const now = (this.deps.now ?? (() => new Date()))();
    const abort = new AbortController();
    this.abort = abort;
    this.status.running = true;
    try {
      const config = this.readSettings();
      const calculation = await (this.deps.calculate ?? calculateCurrentCCT)(
        { time: now, curve: this.status.curve },
        { loadConfig: () => config }
      );
      const orderedKeys = this.deps.controller.orderKeys
        ? this.deps.controller.orderKeys(this.deps.lights.map((light) => light.key))
        : this.deps.lights.map((light) => light.key);
      const lightsByKey = new Map(this.deps.lights.map((light) => [light.key, light]));
      const rawOrdered = orderedKeys
        .map((key) => lightsByKey.get(key))
        .filter((light): light is MeshLight => light !== undefined);
      const isCoolingKey = (key: string) => this.deps.controller.isCooling?.(key) ?? false;
      const wasSilentKey = (key: string) => this.deps.controller.wasSilent?.(key) ?? false;
      const nonSilent = rawOrdered.filter((light) => !wasSilentKey(light.key));
      const expiredSilent = rawOrdered.filter((light) => wasSilentKey(light.key) && !isCoolingKey(light.key));
      const coolingSilent = rawOrdered.filter((light) => isCoolingKey(light.key));
      const offset = expiredSilent.length > 0 ? this.silentCursor % expiredSilent.length : 0;
      const rotatedExpired =
        offset > 0 ? [...expiredSilent.slice(offset), ...expiredSilent.slice(0, offset)] : expiredSilent;
      const orderedLights = [...nonSilent, ...rotatedExpired, ...coolingSilent];
      const resultsByKey = new Map<string, CircadianLightResult>();
      const failures: string[] = [];
      let anyAnswered = false;
      let reprobedSilentFailed = false;
      let bleUnavailable = false;
      const targetFor = (light: MeshLight) => {
        const caps = capabilities(light);
        const kelvin = automaticCctForDevice(calculation.result.cct, 'ble', caps.cct_min, caps.cct_max, config);
        const brightness = Math.min(calculation.percent, config.circadianMaxByLight?.[light.key] ?? 100);
        return { kelvin, brightness };
      };

      const remainingSequential: MeshLight[] = [];
      if (this.deps.controller.automaticCctScheduledBatch && nonSilent.length > 0) {
        abort.signal.throwIfAborted();
        const planned = nonSilent.map((light) => ({ light, ...targetFor(light) }));
        const batchOutcomes = await this.deps.controller.automaticCctScheduledBatch(
          planned.map(({ light, kelvin, brightness }) => ({ key: light.key, body: { kelvin, brightness } })),
          abort.signal
        );
        for (const { light, kelvin, brightness } of planned) {
          const outcome = batchOutcomes[light.key];
          if (!outcome) continue;
          if (outcome.ok) {
            const result = outcome.result;
            if (
              !result.skipped ||
              (result.reason !== 'disconnected' &&
                result.reason !== 'manual-override' &&
                result.reason !== 'ble-unavailable')
            ) {
              anyAnswered = true;
            }
            if (result.skipped && result.reason === 'ble-unavailable') {
              bleUnavailable = true;
            }
            resultsByKey.set(light.key, {
              key: light.key,
              kelvin,
              brightness,
              outcome: result.skipped ? `skipped (${result.reason})` : result.strategy,
            });
          } else {
            const error = outcome.error;
            if (abort.signal.aborted) throw error;
            const message = error.message;
            failures.push(`${light.key}: ${message}`);
            resultsByKey.set(light.key, { key: light.key, kelvin, brightness, outcome: `failed (${message})` });
            if (error instanceof BleUnavailableError) bleUnavailable = true;
          }
        }
        remainingSequential.push(...rotatedExpired, ...coolingSilent);
      } else {
        remainingSequential.push(...orderedLights);
      }

      for (const light of remainingSequential) {
        abort.signal.throwIfAborted();
        const { kelvin, brightness } = targetFor(light);
        if (bleUnavailable) {
          resultsByKey.set(light.key, {
            key: light.key,
            kelvin,
            brightness,
            outcome: 'skipped (ble-unavailable)',
          });
          continue;
        }
        if (this.deps.controller.isCooling?.(light.key)) {
          resultsByKey.set(light.key, {
            key: light.key,
            kelvin,
            brightness,
            outcome: 'skipped (unreachable-cooldown)',
          });
          continue;
        }
        const wasSilent = this.deps.controller.wasSilent?.(light.key) ?? false;
        if (anyAnswered && wasSilent && reprobedSilentFailed) {
          resultsByKey.set(light.key, {
            key: light.key,
            kelvin,
            brightness,
            outcome: 'skipped (unreachable-cooldown)',
          });
          continue;
        }
        try {
          const result = await this.deps.controller.automaticCct(light.key, { kelvin, brightness }, abort.signal);
          if (!result.skipped || (result.reason !== 'disconnected' && result.reason !== 'manual-override')) {
            anyAnswered = true;
          }
          resultsByKey.set(light.key, {
            key: light.key,
            kelvin,
            brightness,
            outcome: result.skipped ? `skipped (${result.reason})` : result.strategy,
          });
        } catch (error) {
          if (abort.signal.aborted) throw error;
          const message = (error as Error).message;
          failures.push(`${light.key}: ${message}`);
          resultsByKey.set(light.key, { key: light.key, kelvin, brightness, outcome: `failed (${message})` });
          if (error instanceof BleUnavailableError) {
            bleUnavailable = true;
          } else if (wasSilent) {
            reprobedSilentFailed = true;
          }
        }
      }
      if (reprobedSilentFailed) {
        this.silentCursor += 1;
      }
      const results: CircadianLightResult[] = this.deps.lights
        .map((light) => resultsByKey.get(light.key))
        .filter((entry): entry is CircadianLightResult => entry !== undefined);
      this.status.lastRunAt = now.toISOString();
      this.status.lastTarget = { cct: calculation.result.cct, intensity: calculation.percent };
      this.status.lastLights = results;
      this.status.lastError = failures.length ? failures.join('; ') : undefined;
      this.report(
        `Circadian: ${calculation.result.cct}K at ${calculation.percent}% → ${results
          .map((light) => `${light.key} ${light.outcome}`)
          .join(', ')}`
      );
    } catch (error) {
      if (abort.signal.aborted && this.stopped) return;
      this.status.lastError = (error as Error).message;
      this.report(`Circadian run failed: ${this.status.lastError}`);
    } finally {
      this.status.running = false;
      if (this.abort === abort) this.abort = undefined;
    }
  }

  /** Log only when the outcome changes, so a steady target does not write a line every minute. */
  private report(summary: string): void {
    if (summary === this.lastSummary) return;
    this.lastSummary = summary;
    (this.deps.log ?? console.log)(summary);
  }
}
