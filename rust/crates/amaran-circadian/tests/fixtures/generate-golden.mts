// Golden vector generator for the Rust amaran-circadian port.
// Run: cd /Users/mac/src/amaran-cli && TZ=America/New_York npx tsx <this file> <out.json>
import { mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import SunCalc from '/Users/mac/src/amaran-cli/node_modules/suncalc/suncalc.js';
import { automaticCctForDevice } from '/Users/mac/src/amaran-cli/src/commands/daylightSimulation/autoCct.js';
import { calculateCCT, CurveType } from '/Users/mac/src/amaran-cli/src/daylightSimulation/cctUtil.js';
import { calculateCurrentCCT } from '/Users/mac/src/amaran-cli/src/daylightSimulation/currentCct.js';
import {
  CURVE_FUNCTIONS,
  calculateRealisticBlackbodyDaylight,
  calculateRealisticCIEDaylight,
  calculateRealisticHazyDaylight,
  calculateRealisticPerezDaylight,
  calculateRealisticPhysicsDaylight,
  calculateRealisticSunAltitude,
} from '/Users/mac/src/amaran-cli/src/daylightSimulation/curves/index.js';
import { interpolateMaxLux, parseMaxLuxMap } from '/Users/mac/src/amaran-cli/src/daylightSimulation/mathUtil.js';
import { parseCloudCover, parseStrictNumber } from '/Users/mac/src/amaran-cli/src/daylightSimulation/parseUtils.js';
import { formatCoordinate, formatLocation, formatSource } from '/Users/mac/src/amaran-cli/src/daylightSimulation/privacyUtil.js';
import { ScheduleMaker } from '/Users/mac/src/amaran-cli/src/daylightSimulation/scheduleMaker.js';
import { textSchedule } from '/Users/mac/src/amaran-cli/src/daylightSimulation/textSchedule.js';

const out: Record<string, unknown> = { tz: process.env.TZ };
const ms = (d: Date | undefined | null) => (d && !Number.isNaN(d.getTime()) ? d.getTime() : null);
const res = (r: { cct: number; intensity: number; lightOutput?: number; maxDailyOutput?: number }) => [
  r.cct,
  r.intensity,
  r.lightOutput ?? null,
  r.maxDailyOutput ?? null,
];
const tryCall = <T>(f: () => T): { ok: T } | { err: string } => {
  try {
    return { ok: f() };
  } catch (e) {
    return { err: (e as Error).message };
  }
};

const locations: [number, number][] = [
  [40.7128, -74.006],
  [51.5074, -0.1278],
  [-33.8688, 151.2093],
  [-0.18, -78.47],
  [69.65, 18.96],
  [78.22, 15.65],
  [-77.85, 166.67],
  [64.15, -21.94],
  [0, 0],
  [89.9, 0],
  [-89.9, 0],
  [60, -180],
  [-45, 180],
  [37.7749, -122.4194],
];
const dates = ['2024-03-20', '2024-06-21', '2024-09-22', '2024-12-21', '2025-01-15', '2025-11-02', '2026-07-04'];

// 1. SunCalc
const sun: unknown[] = [];
for (const [lat, lon] of locations) {
  for (const d of dates) {
    for (let m = 0; m < 24 * 60; m += 173) {
      const t = Date.parse(`${d}T00:00:00Z`) + m * 60000 + 12345;
      const date = new Date(t);
      const times = SunCalc.getTimes(date, lat, lon);
      const pos = SunCalc.getPosition(date, lat, lon);
      sun.push({
        t,
        lat,
        lon,
        times: Object.fromEntries(Object.entries(times).map(([k, v]) => [k, ms(v as Date)])),
        altitude: pos.altitude,
        azimuth: pos.azimuth,
      });
    }
  }
}
out.sun = sun;

// 2. Curves
const curveVals: unknown[] = [];
for (let i = 0; i <= 200; i++) {
  const x = i / 200 + (i % 7) * 1e-5;
  const vals: Record<string, number> = {};
  for (const [k, f] of Object.entries(CURVE_FUNCTIONS)) vals[k] = f(x);
  curveVals.push({ x, vals });
}
out.curves = curveVals;

const realistic: unknown[] = [];
const maxAlts = [-20, -6, -3, 0, 4, 12, 25, 47, 66, 89.5];
for (let a = -90; a <= 90; a += 1.37) {
  for (const maxDeg of maxAlts) {
    const alt = (a * Math.PI) / 180;
    const max = (maxDeg * Math.PI) / 180;
    realistic.push({
      alt,
      max,
      sun: calculateRealisticSunAltitude(alt, max),
      cie: calculateRealisticCIEDaylight(alt, max),
      perez: calculateRealisticPerezDaylight(alt, max),
      physics: calculateRealisticPhysicsDaylight(alt, max),
      physics30: calculateRealisticPhysicsDaylight(alt, max, { cloudCover: 0.3 }),
      physics100: calculateRealisticPhysicsDaylight(alt, max, { cloudCover: 1.7 }),
      blackbody: calculateRealisticBlackbodyDaylight(alt, max),
      hazy: calculateRealisticHazyDaylight(alt, max),
    });
  }
}
out.realistic = realistic;

// 3. calculateCCT
const presets: Record<string, unknown>[] = [
  {},
  { cctMinK: 2700, cctMaxK: 6500, intensityMinPct: 10, intensityMaxPct: 80 },
  { weather: { cloudCover: 0.5, precipitation: 'rain' } },
  { weather: { cloudCover: 1, precipitation: 'snow' }, maxLux: 20000 },
  { maxLux: { 2700: 8000, 5600: 10000, 6500: 9000 } },
  { simulationMaxLux: 5000, maxLux: 10000 },
  { cctMinK: 7000, cctMaxK: 2000, intensityMinPct: 120, intensityMaxPct: -5 },
  { weather: { precipitation: 'drizzle' }, simulationMaxLux: 800 },
  { weather: {} },
  { cctMinK: 2700.5, maxLux: { '2700': 5000 } },
  { weather: { cloudCover: 0.25 }, cctMinK: 500, cctMaxK: 30000 },
  { simulationMaxLux: 3000 },
  { intensityMinPct: 0.04, intensityMaxPct: 33.35, maxLux: { 3000: 4000, 2000: 1000 } },
];
const curveValues = Object.values(CurveType);
const cct: unknown[] = [];
let idx = 0;
for (const [lat, lon] of locations) {
  for (const d of dates) {
    for (let m = 0; m < 24 * 60; m += 97) {
      const t = Date.parse(`${d}T00:00:00Z`) + m * 60000 + (m % 5) * 777;
      for (const curve of curveValues) {
        const preset = presets[idx++ % presets.length];
        cct.push({ lat, lon, t, curve, preset: (idx - 1) % presets.length, result: res(calculateCCT(lat, lon, new Date(t), preset as never, curve)) });
      }
    }
  }
}
out.presets = presets;
out.cct = cct;

// Exact sun-time boundaries (the TS tests probe these)
const edges: unknown[] = [];
for (const [lat, lon] of locations) {
  for (const d of dates) {
    const times = SunCalc.getTimes(new Date(`${d}T12:00:00Z`), lat, lon);
    for (const key of ['nightEnd', 'night', 'sunrise', 'sunset', 'solarNoon']) {
      const tt = ms(times[key as keyof typeof times]);
      if (tt === null) continue;
      for (const delta of [-1, 0, 1]) {
        for (const curve of curveValues) {
          edges.push({ lat, lon, t: tt + delta, curve, result: res(calculateCCT(lat, lon, new Date(tt + delta), {}, curve)) });
        }
      }
    }
  }
}
out.edges = edges;

// 4. calculateCurrentCCT
const configs: Record<string, unknown>[] = [
  {},
  { latitude: 51.5, longitude: -0.12, defaultCurve: 'hann', cctMin: 2200, cctMax: 6000, intensityMin: 3, intensityMax: 90 },
  { latitude: -33.87, longitude: 151.2, defaultCurve: 'nope', maxLux: 12000 },
  { latitude: 40.7, longitude: -74, maxLux: { '2700': 8000, '5600': 10000 }, intensityMin: 50, intensityMax: 10 },
  { latitude: 69.65, longitude: 18.96, defaultCurve: 'PHYSICS', cctMin: 900, cctMax: 25000, intensityMax: 150 },
  { latitude: 40.7, longitude: -74, maxLux: 5000, weather: false },
];
const ccOptions: Record<string, unknown>[] = [
  {},
  { lat: 40.7128, lon: -74.006 },
  { curve: 'wider-middle' },
  { maxLux: '8000' },
  { maxLux: '2700:8000,5600:10000' },
  { cloudCover: '40%', precipitation: 'rain' },
  { cloudCover: 0.9 },
  { precipitation: 'snow', curve: 'blackbody', maxLux: '1234.5' },
  { maxLux: 'abc' },
  { maxLux: '-5' },
  { lat: 95, lon: 0 },
  { lat: 10 },
  { curve: 'bogus' },
  { cloudCover: '150%' },
  { lat: -12.5, lon: 130.8, curve: 'perez-daylight', maxLux: '0.5' },
  { maxLux: '2700:0' },
];
const current: unknown[] = [];
for (const cfg of configs) {
  for (const opt of ccOptions) {
    for (const t of ['2025-06-21T06:30:00Z', '2025-06-21T16:00:00Z', '2025-12-21T21:15:00Z', '2025-03-01T11:11:11Z']) {
      let r: unknown;
      try {
        const c = await calculateCurrentCCT(
          { ...(opt as object), time: new Date(t) },
          {
            loadConfig: () => cfg as never,
            fetchJson: async () => {
              throw new Error('offline');
            },
            getLocationFromIP: () => null,
          }
        );
        r = {
          ok: {
            lat: c.lat,
            lon: c.lon,
            source: c.source,
            curveType: c.curveType,
            result: res(c.result),
            percent: c.percent,
            modeDescription: c.modeDescription,
            weatherOptions: c.weatherOptions ?? null,
            weatherSource: c.weatherSource,
            systemMaxLux: c.systemMaxLux ?? null,
            limitMaxLux: c.limitMaxLux ?? null,
            effectiveMaxLux: c.effectiveMaxLux ?? null,
            originalResult: c.originalResult ? res(c.originalResult) : null,
            warnings: c.warnings,
          },
        };
      } catch (e) {
        r = { err: (e as Error).message };
      }
      current.push({ config: cfg, options: opt, t, r });
    }
  }
}
out.current = current;

// Auto weather through an injected provider
const weatherCurrent: unknown[] = [];
for (const w of [
  { cloudCover: 0.4, precipitation: 'none' },
  { cloudCover: 0.9, precipitation: 'rain' },
  { cloudCover: 1, precipitation: 'drizzle' },
]) {
  const c = await calculateCurrentCCT(
    { lat: 40.7128, lon: -74.006, weather: true, time: new Date('2025-06-21T15:00:00Z') },
    { getWeatherData: (async () => ({ ...w, source: 'api' })) as never }
  );
  weatherCurrent.push({ weather: w, result: res(c.result), percent: c.percent, weatherSource: c.weatherSource, weatherDataSource: c.weatherDataSource });
}
out.weatherCurrent = weatherCurrent;

// 5. parse helpers
out.parseMaxLuxMap = [
  '2700:8000, 5600:10000, 6500:9000',
  'invalid',
  '2700:abc',
  '2700:8000',
  '2700abc:8000xyz',
  ' 27.9 : 1e3 ',
  '2700:8000,2700:9000',
  '2700:8000,',
  '0:100',
  '2700:-1',
  '2700:8000:1',
  '6500:Infinity',
  ':',
  '',
  '-0x10:5',
  '3000:.5,2000:5.',
].map((s) => ({ input: s, output: parseMaxLuxMap(s) }));
const interpMaps = [{ 2700: 8000, 5600: 10000, 6500: 9000 }, { 3000: 1 }, {}, { '2700': 5000, '6500.5': 7000.25 }];
const interp: unknown[] = [];
for (const m of interpMaps) for (let c = 1000; c <= 8000; c += 137) interp.push({ map: m, cct: c, out: interpolateMaxLux(c, m) });
out.interpolate = interp;
out.parseStrictNumber = ['1', '-1', '1.5', '.5', '-.5', '5.', ' 12 ', 'abc', '1e3', '+1', '', '0x10', '00012', '-0'].map((s) => ({ input: s, r: tryCall(() => parseStrictNumber(s, 'value')) }));
out.parseCloudCover = ['0.5', '50%', '1', '0', '1.5', '150%', '-0.1', 'abc', ' 25 % ', '25 %', '100%', '.75', '%'].map((s) => ({ input: s, r: tryCall(() => parseCloudCover(s)) }));
out.privacy = [
  [40.7128, -74.006, 'manual'],
  [-33.86, 151.2, 'geoip (203.0.113.45)'],
  [0.5, -0.5, 'geoip (unknown)'],
  [-0.5, 2.5, 'config'],
  [12.34567, -98.76543, 'geoip (1.2.3.4) and 5.6.7.8'],
].map(([lat, lon, src]) => ({
  lat,
  lon,
  src,
  coordOff: formatCoordinate(lat as number, true),
  coordOn: formatCoordinate(lat as number),
  srcOn: formatSource(src as string),
  locOn: formatLocation(lat as number, lon as number, src as string),
  locOff: formatLocation(lat as number, lon as number, src as string, true),
}));

// 6. automaticCctForDevice
const autoCases: unknown[] = [];
for (const target of [1500, 2700, 4000, 6500, 9000])
  for (const backend of ['ble', 'desktop', undefined])
    for (const [min, max] of [[2700, 6500], [undefined, 6500], [2700, undefined], [undefined, undefined]])
      for (const cfg of [{}, { extendCctBelowNative: false }, { extendCctAboveNative: false }, { extendCctBelowNative: false, extendCctAboveNative: false }, { extendCctBelowNative: true, extendCctAboveNative: true }])
        autoCases.push({ target, backend: backend ?? null, min: min ?? null, max: max ?? null, cfg, out: automaticCctForDevice(target, backend, min, max, cfg) });
out.autoCct = autoCases;

// 7. Schedules + text
const scheduleCases: { opts: Record<string, unknown>; cfg: Record<string, unknown> }[] = [
  { opts: { lat: '40.7128', lon: '-74.006', date: '2025-06-21', intervalMinutes: 120 }, cfg: {} },
  { opts: { lat: '40.7128', lon: '-74.006', date: '2025-06-21', intervalMinutes: 120 }, cfg: { defaultCurve: 'invalid' } },
  { opts: { lat: '51.5', lon: '-0.12', date: '2024-12-21T10:00:00', curves: 'all', intervalMinutes: 45 }, cfg: { cctMin: 2000, maxLux: 9000 } },
  { opts: { lat: '-33.87', lon: '151.2', date: '2024-03-20', curves: 'hann, physics,hann', cloudCover: '30%', precipitation: 'rain' }, cfg: {} },
  { opts: { lat: '69.65', lon: '18.96', date: '2024-06-21', curves: 'cie-daylight,sun-altitude', intervalMinutes: 90, bufferMinutes: 10 }, cfg: {} },
  { opts: { lat: '78.22', lon: '15.65', date: '2024-12-21', curves: 'blackbody', intervalMinutes: 60 }, cfg: {} },
  { opts: { lat: '40.7abc', lon: '-74', date: '2025-01-15T00:00:00Z', curves: 'wider-middle-large', maxLuxLimit: 4000, includeSpecialTimes: false }, cfg: { latitude: 1, longitude: 2, intensityMin: 20 } },
  { opts: { date: '2025-11-02', curves: 'hazy,ALL', intervalMinutes: 30 }, cfg: { latitude: 37.77, longitude: -122.42, maxLux: { '2700': 8000, '5600': 10000 } } },
  { opts: { lat: '0', lon: '0', date: '2024-09-22', curves: 'perez-daylight', intervalMinutes: 7.3, startTime: '2024-09-22T05:00:00Z', endTime: '2024-09-22T07:00:00Z' }, cfg: { defaultCurve: 'hann' } },
  { opts: { lat: '0', lon: '0', date: 'garbage' }, cfg: {} },
  { opts: { lat: '95', lon: '0' }, cfg: {} },
  { opts: { lat: '10', lon: '10', date: '2025-06-21', curves: 'nope' }, cfg: {} },
];
const schedules: unknown[] = [];
for (const { opts, cfg } of scheduleCases) {
  const o: Record<string, unknown> = { ...opts };
  if (typeof o.startTime === 'string') o.startTime = new Date(o.startTime);
  if (typeof o.endTime === 'string') o.endTime = new Date(o.endTime);
  try {
    const s = await new ScheduleMaker({ loadConfig: () => cfg as never }).makeSchedule(o as never);
    schedules.push({
      opts,
      cfg,
      ok: {
        lat: s.lat,
        lon: s.lon,
        date: s.date.getTime(),
        source: s.source,
        curves: s.curves,
        times: Object.fromEntries(Object.entries(s.times).map(([k, v]) => [k, ms(v)])),
        points: s.points.map((p) => ({
          time: p.time.getTime(),
          isSpecial: p.isSpecial,
          eventName: p.eventName ?? null,
          values: Object.fromEntries([...p.values.entries()].map(([k, v]) => [k, res(v)])),
        })),
      },
      text: {
        csv: textSchedule(s, { csv: true }),
        plain: textSchedule(s, { stripAnsi: true, interval: String(opts.intervalMinutes ?? '30') }),
        plainPrivacyOff: textSchedule(s, { stripAnsi: true, privacyOff: true, interval: '1' }),
        plainNoInterval: textSchedule(s, { stripAnsi: true }),
      },
    });
  } catch (e) {
    schedules.push({ opts, cfg, err: (e as Error).message });
  }
}
out.schedules = schedules;

// 8. Weather cache (forecast + code mapping) via real getWeatherData with a stubbed fetch
const root = mkdtempSync(path.join(tmpdir(), 'amaran-vec-'));
process.env.AMARAN_CLI_CONFIG_DIR = path.join(root, 'config');
process.env.HOME = path.join(root, 'home');
mkdirSync(process.env.AMARAN_CLI_CONFIG_DIR, { recursive: true });
mkdirSync(process.env.HOME, { recursive: true });
const { getWeatherData, weatherCachePath } = await import('/Users/mac/src/amaran-cli/src/daylightSimulation/weatherUtil.js');
globalThis.fetch = (async () => {
  throw new Error('offline');
}) as never;
const codes = ['113', '116', '119', '122', '143', '176', '179', '182', '185', '200', '227', '230', '248', '260', '263', '266', '281', '284', '293', '296', '299', '302', '305', '308', '311', '314', '317', '320', '323', '326', '329', '332', '335', '338', '350', '353', '356', '359', '362', '365', '368', '371', '374', '377', '386', '389', '392', '395', 'abc', '113x', ' 116', '0'];
const mkData = (code: string, days: { date: string; hourly: { time: string; code: string }[] }[]) => ({
  current_condition: [{ weatherCode: code, temp_C: '7', weatherDesc: [{ value: `desc ${code}` }], localObsDateTime: '2026-12-07 06:00 AM' }],
  weather: days.map((d) => ({
    date: d.date,
    hourly: d.hourly.map((h) => ({ time: h.time, weatherCode: h.code, tempC: `t${h.time}`, weatherDesc: [{ value: `hour ${h.time}` }] })),
  })),
});
const weatherVecs: unknown[] = [];
const hourly = ['0', '300', '600', '900', '1200', '1500', '1800', '2100'].map((time, i) => ({ time, code: codes[(i * 7) % codes.length] }));
for (const code of codes) {
  const now = Date.now();
  const cache = { lat: 37.8, lon: -122.4, timestamp: now - 1000, data: mkData(code, []) };
  writeFileSync(weatherCachePath(), JSON.stringify(cache));
  const w = await getWeatherData(37.8, -122.4, new Date(now));
  weatherVecs.push({ cache, now, date: now, lat: 37.8, lon: -122.4, result: { ...w, raw: undefined } });
}
// forecast selection: cache 2h old, many request times
for (const dateIso of ['2026-12-07T00:10:00Z', '2026-12-07T04:44:00Z', '2026-12-07T13:31:00Z', '2026-12-07T23:59:00Z', '2026-12-08T02:00:00Z', '2026-12-08T19:20:00Z', '2026-12-09T12:00:00Z', '2026-12-06T22:00:00Z']) {
  const date = Date.parse(dateIso);
  const now = Date.now();
  const cache = {
    lat: 10,
    lon: 20,
    timestamp: now - 2 * 3600 * 1000,
    data: mkData('113', [
      { date: '2026-12-07', hourly },
      { date: '2026-12-08', hourly: hourly.slice(2, 5).reverse() },
      { date: '2026-12-06', hourly: [{ time: 'x', code: '122' }, { time: '1500', code: '338' }] },
    ]),
  };
  writeFileSync(weatherCachePath(), JSON.stringify(cache));
  const w = await getWeatherData(10.05, 19.95, new Date(date));
  weatherVecs.push({ cache, now, date, lat: 10.05, lon: 19.95, result: { ...w, raw: undefined } });
  // expired cache (5h) + offline API -> forecast from expired cache
  const expired = { ...cache, timestamp: now - 5 * 3600 * 1000 };
  writeFileSync(weatherCachePath(), JSON.stringify(expired));
  const w2 = await getWeatherData(10.05, 19.95, new Date(date));
  weatherVecs.push({ cache: expired, now, date, lat: 10.05, lon: 19.95, result: { ...w2, raw: undefined } });
  // different location + offline -> default
  const w3 = await getWeatherData(11, 19.95, new Date(date));
  weatherVecs.push({ cache: expired, now, date, lat: 11, lon: 19.95, result: { ...w3, raw: undefined } });
}
out.weather = weatherVecs;

if (process.env.SUBSET) {
  for (const k of Object.keys(out)) if (!['tz', 'schedules', 'weather'].includes(k)) delete out[k];
}
writeFileSync(process.argv[2], JSON.stringify(out));
console.log('wrote', process.argv[2]);
