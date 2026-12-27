import { execFile } from 'node:child_process';
import { closeSync, existsSync, fstatSync, openSync, readFileSync, readSync } from 'node:fs';
import { homedir } from 'node:os';
import path from 'node:path';
import { promisify } from 'node:util';
import type { Config } from '../config.js';
import { CCT_DEFAULTS, CURVE_METADATA, DEFAULT_CURVE, SPECIAL_TIME_CONFIG } from './constants.js';
import { calculateCurrentCCT } from './currentCct.js';
import { type DaemonCircadianState, daemonCircadianSettings } from './daemonCircadianSettings.js';
import { formatLocation } from './privacyUtil.js';
import { ScheduleMaker } from './scheduleMaker.js';
import { CurveType } from './types.js';

const execFileAsync = promisify(execFile);
export const SERVICE_LABEL = 'com.hmmfn.amaran.circadian-service';
export const SYSTEMD_SERVICE = 'amaran-circadian.service';
export const SYSTEMD_TIMER = 'amaran-circadian.timer';

export interface CircadianSchedulePoint {
  time: string;
  cct: number;
  intensity: number;
  appliedIntensity: number;
  lightOutput?: number;
  sunlightLux?: number;
  systemCapacityLux?: number;
}

export interface CircadianDashboardStatus {
  generatedAt: string;
  service: {
    /** `daemon` when the BLE daemon runs the loop itself, `service` for an external launchd/systemd timer. */
    runner: 'daemon' | 'service';
    installed: boolean;
    loaded: boolean;
    active: boolean;
    healthy: boolean;
    intervalSeconds: number;
    curve?: string;
    weatherConfigured: boolean;
    lastRunAt?: string;
    lastTarget?: {
      cct: number;
      intensity: number;
    };
    lastError?: string;
  };
  settings: {
    enabled: boolean;
    intervalSeconds: number;
    curve: string;
    weather: boolean;
    latitude?: number;
    longitude?: number;
    cctMin: number;
    cctMax: number;
    extendCctBelowNative: boolean;
    extendCctAboveNative: boolean;
    intensityMin: number;
    intensityMax: number;
    circadianMaxByLight: Record<string, number>;
    manualOverrideMinutes: number | null;
  };
  current?: {
    time: string;
    cct: number;
    intensity: number;
    curve: string;
    weatherActive: boolean;
    weatherSource: 'auto' | 'manual' | 'none';
    weatherDataSource?: string;
    cloudCover?: number;
    precipitation?: string;
    weatherEffect?: {
      cctDelta: number;
      intensityDelta: number;
      sunlightLuxDelta?: number;
    };
  };
  schedule?: {
    date: string;
    timeZone: string;
    intervalMinutes: number;
    intensityLimit: number;
    points: CircadianSchedulePoint[];
  };
  calculationError?: string;
}

interface CircadianDashboardDeps {
  homeDir?: string;
  now?: Date;
  platform?: NodeJS.Platform;
  loadConfig: () => Config | null;
  isServiceLoaded?: () => Promise<boolean>;
  isSystemdTimerActive?: () => Promise<boolean>;
  readSystemdLog?: () => Promise<string>;
  /** Live state of the in-daemon scheduler, used when `circadianDaemon` is configured. */
  daemonCircadian?: () => DaemonCircadianView;
}

type DaemonCircadianView = Pick<
  DaemonCircadianState,
  'enabled' | 'intervalSeconds' | 'lastRunAt' | 'lastTarget' | 'lastError'
>;

export async function getCircadianDashboardStatus(deps: CircadianDashboardDeps): Promise<CircadianDashboardStatus> {
  const now = deps.now ?? new Date();
  const homeDir = deps.homeDir ?? homedir();
  const platform = deps.platform ?? process.platform;
  const daemonSettings = daemonCircadianSettings(deps.loadConfig());
  const daemon: DaemonCircadianView | undefined = daemonSettings
    ? (deps.daemonCircadian?.() ?? daemonSettings)
    : undefined;
  const serviceState = daemon
    ? { installed: true, loaded: daemon.enabled, intervalSeconds: daemon.intervalSeconds, args: [], log: '' }
    : platform === 'linux'
      ? await readSystemdState(homeDir, deps)
      : await readLaunchdState(homeDir, deps);
  const { installed, loaded, intervalSeconds, args, log } = serviceState;
  const latest = daemon
    ? daemon.lastRunAt && daemon.lastTarget
      ? { time: daemon.lastRunAt, ...daemon.lastTarget }
      : undefined
    : parseLatestTarget(log);
  const recent =
    latest !== undefined &&
    now.getTime() - new Date(latest.time).getTime() <= Math.max(intervalSeconds * 3 * 1000, 180_000);
  const config = deps.loadConfig() ?? {};
  const curve = optionValue(args, '--curve') ?? config.defaultCurve;
  const weatherConfigured = args.includes('--weather') || config.weather === true;
  const result: CircadianDashboardStatus = {
    generatedAt: now.toISOString(),
    service: {
      runner: daemon ? 'daemon' : 'service',
      installed,
      loaded,
      active: loaded,
      healthy: loaded && recent,
      intervalSeconds,
      curve,
      weatherConfigured,
      ...(latest
        ? {
            lastRunAt: latest.time,
            lastTarget: { cct: latest.cct, intensity: latest.intensity },
          }
        : {}),
      ...(daemon?.lastError ? { lastError: daemon.lastError } : {}),
    },
    settings: {
      enabled: loaded,
      intervalSeconds,
      curve: curve ?? DEFAULT_CURVE,
      weather: weatherConfigured,
      latitude: config.latitude,
      longitude: config.longitude,
      cctMin: config.cctMin ?? CCT_DEFAULTS.cctMinK,
      cctMax: config.cctMax ?? CCT_DEFAULTS.cctMaxK,
      extendCctBelowNative: config.extendCctBelowNative !== false,
      extendCctAboveNative: config.extendCctAboveNative !== false,
      intensityMin: config.intensityMin ?? CCT_DEFAULTS.intensityMinPct,
      intensityMax: config.intensityMax ?? CCT_DEFAULTS.intensityMaxPct,
      circadianMaxByLight: config.circadianMaxByLight ?? {},
      manualOverrideMinutes:
        config.circadianManualOverrideMinutes === undefined ? 30 : config.circadianManualOverrideMinutes,
    },
  };

  try {
    const current = await calculateCurrentCCT(
      {
        time: now,
        curve,
        weather: weatherConfigured,
      },
      { loadConfig: () => config }
    );
    const clearWeather =
      current.weatherSource !== 'none'
        ? await calculateCurrentCCT(
            {
              lat: current.lat,
              lon: current.lon,
              time: now,
              curve,
              weather: false,
            },
            { loadConfig: () => config }
          )
        : undefined;
    result.current = {
      time: now.toISOString(),
      cct: current.result.cct,
      intensity: current.percent,
      curve: current.curveType.toLowerCase().replaceAll('_', '-'),
      weatherActive: current.weatherSource !== 'none',
      weatherSource: current.weatherSource,
      weatherDataSource: current.weatherDataSource,
      cloudCover: current.weatherOptions?.cloudCover,
      precipitation: current.weatherOptions?.precipitation,
      ...(clearWeather
        ? {
            weatherEffect: {
              cctDelta: current.result.cct - clearWeather.result.cct,
              intensityDelta: Math.round((current.percent - clearWeather.percent) * 10) / 10,
              ...(current.result.lightOutput !== undefined && clearWeather.result.lightOutput !== undefined
                ? { sunlightLuxDelta: Math.round(current.result.lightOutput - clearWeather.result.lightOutput) }
                : {}),
            },
          }
        : {}),
    };

    const intervalMinutes = 15;
    const start = new Date(now.getFullYear(), now.getMonth(), now.getDate());
    const end = new Date(start);
    end.setDate(end.getDate() + 1);
    const points: CircadianSchedulePoint[] = [];
    const uncappedConfig: Config = { ...config, intensityMax: 100 };
    for (let time = start.getTime(); time <= end.getTime(); time += intervalMinutes * 60_000) {
      const options = {
        lat: current.lat,
        lon: current.lon,
        time: new Date(time),
        curve,
        weather: false,
        cloudCover: current.weatherOptions?.cloudCover,
        precipitation: current.weatherOptions?.precipitation,
      };
      const natural = await calculateCurrentCCT(options, { loadConfig: () => uncappedConfig });
      const applied = await calculateCurrentCCT(
        {
          ...options,
        },
        { loadConfig: () => config }
      );
      points.push({
        time: new Date(time).toISOString(),
        cct: natural.result.cct,
        intensity: natural.percent,
        appliedIntensity: applied.percent,
        lightOutput: natural.result.lightOutput,
        sunlightLux: natural.result.lightOutput,
        systemCapacityLux: natural.effectiveMaxLux,
      });
    }
    result.schedule = {
      date: localDate(start),
      timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      intervalMinutes,
      intensityLimit: config.intensityMax ?? 100,
      points,
    };
  } catch (error) {
    result.calculationError = error instanceof Error ? error.message : String(error);
  }

  return result;
}

async function readLaunchdState(homeDir: string, deps: CircadianDashboardDeps) {
  const plistPath = path.join(homeDir, 'Library', 'LaunchAgents', `${SERVICE_LABEL}.plist`);
  const logPath = path.join(homeDir, 'Library', 'Logs', 'amaran-circadian-service.log');
  const installed = existsSync(plistPath);
  const plist = installed ? readFileSync(plistPath, 'utf8') : '';
  return {
    installed,
    loaded: installed && (await (deps.isServiceLoaded ?? isServiceLoaded)()),
    intervalSeconds: parseInteger(plist, 'StartInterval') ?? 60,
    args: parseProgramArguments(plist),
    log: readTail(logPath),
  };
}

async function readSystemdState(homeDir: string, deps: CircadianDashboardDeps) {
  const unitDirectory = path.join(homeDir, '.config', 'systemd', 'user');
  const servicePath = path.join(unitDirectory, SYSTEMD_SERVICE);
  const timerPath = path.join(unitDirectory, SYSTEMD_TIMER);
  const logPath = path.join(homeDir, '.config', 'amaran-cli', 'circadian.log');
  const installed = existsSync(servicePath) && existsSync(timerPath);
  const service = installed ? readFileSync(servicePath, 'utf8') : '';
  const timer = installed ? readFileSync(timerPath, 'utf8') : '';
  return {
    installed,
    loaded: installed && (await (deps.isSystemdTimerActive ?? isSystemdTimerActive)()),
    intervalSeconds: parseSystemdInterval(timer) ?? 60,
    args: parseSystemdArguments(service),
    log: !installed
      ? ''
      : deps.readSystemdLog
        ? await deps.readSystemdLog()
        : existsSync(logPath)
          ? readTail(logPath)
          : await readSystemdLog(),
  };
}

export async function isServiceLoaded(): Promise<boolean> {
  if (process.platform !== 'darwin') return false;
  try {
    const { stdout } = await execFileAsync('launchctl', ['list']);
    return stdout.includes(SERVICE_LABEL);
  } catch {
    return false;
  }
}

export async function isSystemdTimerActive(): Promise<boolean> {
  try {
    await execFileAsync('systemctl', ['--user', 'is-active', '--quiet', SYSTEMD_TIMER]);
    return true;
  } catch {
    return false;
  }
}

async function readSystemdLog(): Promise<string> {
  try {
    const { stdout } = await execFileAsync('journalctl', [
      '--user',
      '-u',
      SYSTEMD_SERVICE,
      '-n',
      '200',
      '--no-pager',
      '-o',
      'cat',
    ]);
    return stdout;
  } catch {
    return '';
  }
}

function parseProgramArguments(plist: string): string[] {
  const block = /<key>ProgramArguments<\/key>\s*<array>(.*?)<\/array>/s.exec(plist)?.[1] ?? '';
  return [...block.matchAll(/<string>(.*?)<\/string>/g)].map((match) => match[1]);
}

function parseSystemdArguments(service: string): string[] {
  const command = /^ExecStart=(.+)$/m.exec(service)?.[1] ?? '';
  return command.trim().split(/\s+/).filter(Boolean);
}

export function parseInteger(plist: string, key: string): number | undefined {
  const value = new RegExp(`<key>${key}</key>\\s*<integer>(\\d+)</integer>`).exec(plist)?.[1];
  return value === undefined ? undefined : Number(value);
}

export function parseSystemdInterval(timer: string): number | undefined {
  const value = /^OnUnitActiveSec=(\d+)s$/m.exec(timer)?.[1];
  return value === undefined ? undefined : Number(value);
}

function optionValue(args: string[], option: string): string | undefined {
  const index = args.indexOf(option);
  return index >= 0 ? args[index + 1] : undefined;
}

function parseLatestTarget(log: string): { time: string; cct: number; intensity: number } | undefined {
  const pattern = /^\[([^\]]+)\]\s+Setting CCT to (\d+)K at ([\d.]+)% for active lights$/gm;
  let latest: RegExpExecArray | null = null;
  for (let match = pattern.exec(log); match; match = pattern.exec(log)) latest = match;
  if (!latest) return undefined;
  return {
    time: latest[1],
    cct: Number(latest[2]),
    intensity: Number(latest[3]),
  };
}

function readTail(file: string, maximum = 256 * 1024): string {
  // Right after a rotation the live log may not yet contain the last target; prepend the previous generation.
  const current = readFileTail(file, maximum);
  const previous = `${file}.1`;
  const currentBytes = Buffer.byteLength(current);
  if (currentBytes >= maximum) return current;
  return readFileTail(previous, maximum - currentBytes) + current;
}

function readFileTail(file: string, maximum: number): string {
  if (maximum <= 0) return '';
  let descriptor: number;
  try {
    descriptor = openSync(file, 'r');
  } catch {
    return '';
  }
  try {
    const size = fstatSync(descriptor).size;
    const length = Math.min(size, maximum);
    if (length <= 0) return '';
    const offset = size - length;
    const buffer = Buffer.alloc(length);
    const bytesRead = readSync(descriptor, buffer, 0, length, offset);
    if (bytesRead <= 0) return '';
    let start = 0;
    if (offset > 0) {
      while (start < bytesRead && (buffer[start] & 0xc0) === 0x80) {
        start++;
      }
    }
    return buffer.subarray(start, bytesRead).toString('utf8');
  } catch {
    return '';
  } finally {
    closeSync(descriptor);
  }
}

function localDate(date: Date): string {
  const year = date.getFullYear();
  const month = String(date.getMonth() + 1).padStart(2, '0');
  const day = String(date.getDate()).padStart(2, '0');
  return `${year}-${month}-${day}`;
}

export interface CircadianTableSunTime {
  key: string;
  code: string;
  label: string;
  category: 'night' | 'twilight' | 'sunrise' | 'noon' | 'sunset' | 'other';
  time: string;
}

export interface CircadianTableCurve {
  id: string;
  shortName: string;
  label: string;
}

export interface CircadianTableRow {
  time: string;
  isSpecial: boolean;
  eventKey?: string;
  eventCode?: string;
  eventLabel?: string;
  eventCategory?: string;
  values: Record<string, { cct: number; intensity: number; appliedIntensity: number; lightOutput?: number }>;
}

export interface CircadianScheduleTable {
  date: string;
  timeZone: string;
  location: { label: string; source: string };
  intervalMinutes: number;
  activeCurve: string;
  intensityMin: number;
  intensityLimit: number;
  weather: {
    active: boolean;
    mode: 'live' | 'simulated' | 'clear';
    cloudCover?: number;
    precipitation?: string;
  };
  sunTimes: CircadianTableSunTime[];
  curves: CircadianTableCurve[];
  rows: CircadianTableRow[];
}

function titleCaseEvent(key: string): string {
  return key
    .replace(/([A-Z])/g, ' $1')
    .replace(/^([a-z])/, (c) => c.toUpperCase())
    .trim();
}

function eventMeta(key: string): { code: string; category: CircadianTableSunTime['category'] } {
  const map: Record<string, { code: string; category: CircadianTableSunTime['category'] }> = {
    nightEnd: { code: 'NE', category: 'night' },
    nauticalDawn: { code: 'DN', category: 'twilight' },
    dawn: { code: 'DA', category: 'twilight' },
    sunrise: { code: 'SR', category: 'sunrise' },
    sunriseEnd: { code: 'SE', category: 'sunrise' },
    goldenHourEnd: { code: 'GE', category: 'sunrise' },
    solarNoon: { code: 'SN', category: 'noon' },
    goldenHour: { code: 'GH', category: 'sunset' },
    sunsetStart: { code: 'SB', category: 'sunset' },
    sunset: { code: 'SS', category: 'sunset' },
    dusk: { code: 'DU', category: 'twilight' },
    nauticalDusk: { code: 'ND', category: 'twilight' },
    night: { code: 'NI', category: 'night' },
    nadir: { code: 'NA', category: 'night' },
  };
  return map[key] ?? { code: '', category: 'other' };
}

export async function getCircadianScheduleTable(
  params: URLSearchParams,
  deps: Pick<CircadianDashboardDeps, 'loadConfig' | 'now'>
): Promise<CircadianScheduleTable> {
  const now = deps.now ?? new Date();
  const config = deps.loadConfig() ?? {};
  const activeCurve = config.defaultCurve ?? DEFAULT_CURVE;

  const rawInterval = params.get('interval')?.trim();
  const intervalMinutes = rawInterval ? Number(rawInterval) : 30;
  if (!Number.isFinite(intervalMinutes) || intervalMinutes < 1 || intervalMinutes > 180) {
    throw new Error('interval must be between 1 and 180 minutes');
  }

  const dateParam = params.get('date')?.trim() || undefined;
  if (dateParam && !/^\d{4}-\d{2}-\d{2}$/.test(dateParam)) {
    throw new Error('date must use YYYY-MM-DD format');
  }

  const curvesParam = params.get('curves')?.trim() || 'all';
  const explicitCloud = params.get('cloudCover')?.trim() || undefined;
  const explicitPrecip = params.get('precipitation')?.trim() || undefined;
  const weatherFlag = params.get('weather')?.trim().toLowerCase();

  let cloudCover: number | undefined;
  let precipitation: string | undefined;
  let weatherMode: 'live' | 'simulated' | 'clear' = 'clear';

  if (explicitCloud !== undefined || explicitPrecip !== undefined) {
    weatherMode = 'simulated';
    if (explicitCloud !== undefined) {
      const parsed = Number(explicitCloud.replace(/%$/, ''));
      if (!Number.isFinite(parsed)) throw new Error('cloudCover must be a number between 0 and 1 (or 0-100%)');
      cloudCover = Math.max(0, Math.min(1, explicitCloud.endsWith('%') || parsed > 1 ? parsed / 100 : parsed));
    }
    if (explicitPrecip !== undefined) {
      const norm = explicitPrecip.toLowerCase();
      if (!['none', 'drizzle', 'rain', 'snow'].includes(norm)) {
        throw new Error('precipitation must be none, drizzle, rain, or snow');
      }
      precipitation = norm;
    }
  } else {
    const wantLive =
      weatherFlag === '0' || weatherFlag === 'false'
        ? false
        : weatherFlag === '1' || weatherFlag === 'true'
          ? true
          : config.weather === true;
    if (wantLive) {
      try {
        const current = await calculateCurrentCCT(
          { time: now, curve: activeCurve, weather: true },
          { loadConfig: () => config }
        );
        if (current.weatherOptions) {
          weatherMode = 'live';
          cloudCover = current.weatherOptions.cloudCover;
          precipitation = current.weatherOptions.precipitation;
        }
      } catch {
        // Keep clear sky if live weather is unavailable.
      }
    }
  }

  const uncappedConfig: Config = { ...config, intensityMax: 100 };
  const maker = new ScheduleMaker({ loadConfig: () => uncappedConfig });
  const schedule = await maker.makeSchedule({
    date: dateParam,
    intervalMinutes,
    curves: curvesParam,
    includeSpecialTimes: true,
    cloudCover,
    precipitation,
  });

  const intensityMin = config.intensityMin ?? CCT_DEFAULTS.intensityMinPct;
  const intensityLimit = config.intensityMax ?? CCT_DEFAULTS.intensityMaxPct;

  const sunTimes: CircadianTableSunTime[] = [...SPECIAL_TIME_CONFIG.map((c) => c.key), 'nadir']
    .map((key) => {
      const t = schedule.times[key as keyof typeof schedule.times];
      if (!t || Number.isNaN(t.getTime())) return undefined;
      const meta = eventMeta(key);
      return {
        key,
        code: meta.code,
        label: titleCaseEvent(key),
        category: meta.category,
        time: t.toISOString(),
      };
    })
    .filter((item): item is CircadianTableSunTime => item !== undefined)
    .sort((a, b) => Date.parse(a.time) - Date.parse(b.time));

  const curves: CircadianTableCurve[] = schedule.curves.map((curveKey) => {
    const id = CurveType[curveKey as keyof typeof CurveType] ?? curveKey.toLowerCase().replaceAll('_', '-');
    const meta = CURVE_METADATA[curveKey as keyof typeof CURVE_METADATA];
    return {
      id,
      shortName: meta?.shortName ?? curveKey,
      label: meta?.fullName ?? id,
    };
  });

  const rows: CircadianTableRow[] = schedule.points.map((point) => {
    const values: CircadianTableRow['values'] = {};
    for (const curveKey of schedule.curves) {
      const val = point.values.get(curveKey);
      if (!val) continue;
      const id = CurveType[curveKey as keyof typeof CurveType] ?? curveKey.toLowerCase().replaceAll('_', '-');
      const naturalPct = Math.round((val.intensity / 10) * 10) / 10;
      const appliedPct = Math.round(Math.max(intensityMin, Math.min(intensityLimit, naturalPct)) * 10) / 10;
      values[id] = {
        cct: Math.round(val.cct),
        intensity: naturalPct,
        appliedIntensity: appliedPct,
        ...(val.lightOutput !== undefined ? { lightOutput: Math.round(val.lightOutput) } : {}),
      };
    }
    const eventKey = point.eventName;
    const meta = eventKey ? eventMeta(eventKey) : undefined;
    return {
      time: point.time.toISOString(),
      isSpecial: point.isSpecial,
      ...(eventKey
        ? {
            eventKey,
            eventCode: meta?.code ?? '',
            eventLabel: titleCaseEvent(eventKey),
            eventCategory: meta?.category ?? 'other',
          }
        : {}),
      values,
    };
  });

  return {
    date: dateParam ?? localDate(schedule.date),
    timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    location: {
      label: formatLocation(schedule.lat, schedule.lon, schedule.source, false),
      source: schedule.source,
    },
    intervalMinutes,
    activeCurve,
    intensityMin,
    intensityLimit,
    weather: {
      active: weatherMode !== 'clear',
      mode: weatherMode,
      ...(cloudCover !== undefined ? { cloudCover } : {}),
      ...(precipitation !== undefined ? { precipitation } : {}),
    },
    sunTimes,
    curves,
    rows,
  };
}
