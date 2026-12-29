import type { Config } from '../config.js';

export const DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS = 60;

export interface CircadianLightResult {
  key: string;
  kelvin: number;
  brightness: number;
  outcome: string;
}

/** State of the circadian loop that runs inside the BLE daemon (`circadianDaemon` in the config). */
export interface DaemonCircadianState {
  enabled: boolean;
  intervalSeconds: number;
  curve: string;
  running: boolean;
  lastRunAt?: string;
  lastTarget?: { cct: number; intensity: number };
  lastLights?: CircadianLightResult[];
  lastError?: string;
}

/** The daemon runner's settings, or undefined when an external launchd/systemd service runs auto-cct instead. */
export function daemonCircadianSettings(
  config: Readonly<Config> | null
): { enabled: boolean; intervalSeconds: number } | undefined {
  const value = config?.circadianDaemon;
  if (!value) return undefined;
  return {
    enabled: value.enabled,
    intervalSeconds: value.intervalSeconds ?? DAEMON_CIRCADIAN_DEFAULT_INTERVAL_SECONDS,
  };
}
