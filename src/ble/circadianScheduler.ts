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
import { capabilities } from './controller.js';
import type { MeshLight } from './storage.js';

/** How often a disabled scheduler re-reads the config, so `config --circadian-daemon true` applies without a restart. */
const DISABLED_POLL_MS = 30_000;
const FIRST_RUN_DELAY_MS = 5_000;

type AutomaticResult = { skipped: true; reason: string } | { skipped: false; strategy: string };

export interface CircadianSchedulerDeps {
  controller: {
    automaticCct(key: string, body: Record<string, unknown>, signal?: AbortSignal): Promise<AutomaticResult>;
    orderKeys?(keys: string[]): string[];
  };
  lights: MeshLight[];
  loadConfig: () => Config | null;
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

  private readSettings(): Config {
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
      const byKey = new Map(this.deps.lights.map((light) => [light.key, light]));
      const orderedKeys =
        this.deps.controller.orderKeys?.(this.deps.lights.map((light) => light.key)) ??
        this.deps.lights.map((light) => light.key);
      const outcomes = new Map<string, CircadianLightResult>();
      const failures: string[] = [];
      const targetFor = (light: MeshLight) => {
        const caps = capabilities(light);
        const kelvin = automaticCctForDevice(calculation.result.cct, 'ble', caps.cct_min, caps.cct_max, config);
        const brightness = Math.min(calculation.percent, config.circadianMaxByLight?.[light.key] ?? 100);
        return { kelvin, brightness };
      };
      for (let index = 0; index < orderedKeys.length; index++) {
        const light = byKey.get(orderedKeys[index]);
        if (!light) continue;
        abort.signal.throwIfAborted();
        const { kelvin, brightness } = targetFor(light);
        try {
          const result = await this.deps.controller.automaticCct(light.key, { kelvin, brightness }, abort.signal);
          outcomes.set(light.key, {
            key: light.key,
            kelvin,
            brightness,
            outcome: result.skipped ? `skipped (${result.reason})` : result.strategy,
          });
        } catch (error) {
          if (abort.signal.aborted) throw error;
          if (error instanceof BleUnavailableError) {
            failures.push(error.message);
            for (const remainingKey of orderedKeys.slice(index)) {
              const remaining = byKey.get(remainingKey);
              if (!remaining) continue;
              const remTarget = targetFor(remaining);
              outcomes.set(remaining.key, {
                key: remaining.key,
                kelvin: remTarget.kelvin,
                brightness: remTarget.brightness,
                outcome: 'skipped (offline)',
              });
            }
            break;
          }
          const message = (error as Error).message;
          failures.push(`${light.key}: ${message}`);
          outcomes.set(light.key, { key: light.key, kelvin, brightness, outcome: `failed (${message})` });
        }
      }
      const results: CircadianLightResult[] = this.deps.lights.flatMap((light) => {
        const entry = outcomes.get(light.key);
        return entry ? [entry] : [];
      });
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
