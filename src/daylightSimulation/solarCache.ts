import SunCalc from 'suncalc';

const { getPosition, getTimes } = SunCalc;

const SOLAR_RAD = Math.PI / 180;
const SOLAR_DAY_MS = 86_400_000;
const SOLAR_J1970 = 2_440_588;
const SOLAR_J2000 = 2_451_545;
const SOLAR_J0 = 0.0009;

function solarCycle(ms: number, lon: number): number {
  const lw = SOLAR_RAD * -lon;
  const d = ms / SOLAR_DAY_MS - 0.5 + SOLAR_J1970 - SOLAR_J2000;
  return Math.round(d - SOLAR_J0 - lw / (2 * Math.PI));
}

export interface SolarDayEntry {
  times: SunCalc.GetTimesResult;
  maxAltitude: number | undefined;
}

export interface SolarPointContext {
  times: SunCalc.GetTimesResult;
  maxAltitude?: number;
  getAltitude?: () => number;
}

/**
 * Per-location cache of SunCalc solar-day boundaries (`getTimes`) and daily peak altitude
 * (`getPosition(solarNoon)`), keyed by SunCalc's integer Julian solar cycle so multi-point
 * schedules stay bit-for-bit identical even across solar midnight.
 */
export class SolarDayCache {
  private readonly byCycle = new Map<number, SolarDayEntry>();

  constructor(
    public readonly lat: number,
    public readonly lon: number
  ) {}

  seed(date: Date, times: SunCalc.GetTimesResult): SolarDayEntry {
    const cycle = solarCycle(date.getTime(), this.lon);
    const existing = this.byCycle.get(cycle);
    if (existing) return existing;
    const noon = times.solarNoon;
    const maxAltitude =
      noon instanceof Date && !Number.isNaN(noon.getTime())
        ? getPosition(noon, this.lat, this.lon).altitude
        : undefined;
    const entry: SolarDayEntry = { times, maxAltitude };
    this.byCycle.set(cycle, entry);
    return entry;
  }

  getDay(date: Date): SolarDayEntry {
    const cycle = solarCycle(date.getTime(), this.lon);
    let entry = this.byCycle.get(cycle);
    if (!entry) {
      const times = getTimes(date, this.lat, this.lon);
      const noon = times.solarNoon;
      const maxAltitude =
        noon instanceof Date && !Number.isNaN(noon.getTime())
          ? getPosition(noon, this.lat, this.lon).altitude
          : undefined;
      entry = { times, maxAltitude };
      this.byCycle.set(cycle, entry);
    }
    return entry;
  }

  pointContext(date: Date): SolarPointContext {
    const day = this.getDay(date);
    let cachedAltitude: number | undefined;
    return {
      times: day.times,
      maxAltitude: day.maxAltitude,
      getAltitude: () => {
        if (cachedAltitude === undefined) {
          cachedAltitude = getPosition(date, this.lat, this.lon).altitude;
        }
        return cachedAltitude;
      },
    };
  }
}
