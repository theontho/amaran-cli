export type CctLuxMap = Record<number, number>;

type SortedMaxLuxPoints = readonly { cct: number; lux: number }[];
const sortedMaxLuxCache = new WeakMap<object, SortedMaxLuxPoints>();

function getSortedMaxLuxPoints(map: CctLuxMap | Record<string, number>): SortedMaxLuxPoints {
  const cached = sortedMaxLuxCache.get(map);
  if (cached !== undefined) return cached;

  const points: { cct: number; lux: number }[] = [];
  for (const [k, v] of Object.entries(map)) {
    const cct = Number(k);
    const lux = Number(v);
    if (!Number.isNaN(cct) && !Number.isNaN(lux)) {
      points.push({ cct, lux });
    }
  }
  points.sort((a, b) => a.cct - b.cct);
  sortedMaxLuxCache.set(map, points);
  return points;
}

/**
 * Parses a string in the format "CCT:LUX,CCT:LUX" into a map.
 * Example: "2700:8000,5600:10000" -> { 2700: 8000, 5600: 10000 }
 */
export function parseMaxLuxMap(input: string): CctLuxMap | null {
  if (!input || !input.includes(':')) return null;

  const map: CctLuxMap = {};
  const pairs = input.split(',');

  for (const pair of pairs) {
    const [cctStr, luxStr] = pair.split(':');
    if (cctStr === undefined || luxStr === undefined || pair.split(':').length !== 2) {
      return null;
    }

    const cct = parseInt(cctStr.trim(), 10);
    const lux = parseFloat(luxStr.trim());

    if (Number.isNaN(cct) || Number.isNaN(lux) || cct <= 0 || lux <= 0) {
      return null;
    }

    map[cct] = lux;
  }

  return Object.keys(map).length > 0 ? map : null;
}

/**
 * Interpolates the max lux for a specific CCT using a map of calibration points.
 * Uses linear interpolation between the two closest points.
 * Clamps to the nearest boundary if outside the range.
 */
export function interpolateMaxLux(cct: number, map: CctLuxMap | Record<string, number>): number {
  const points = getSortedMaxLuxPoints(map);

  if (points.length === 0) return 0;
  if (points.length === 1) return points[0].lux;

  // Exact match or out of bounds (low)
  if (cct <= points[0].cct) return points[0].lux;
  // Out of bounds (high)
  if (cct >= points[points.length - 1].cct) return points[points.length - 1].lux;

  // Find surrounding points
  for (let i = 0; i < points.length - 1; i++) {
    const p1 = points[i];
    const p2 = points[i + 1];

    if (cct >= p1.cct && cct <= p2.cct) {
      // Linear interpolation
      // y = y1 + (x - x1) * (y2 - y1) / (x2 - x1)
      const t = (cct - p1.cct) / (p2.cct - p1.cct);
      return p1.lux + t * (p2.lux - p1.lux);
    }
  }

  return points[points.length - 1].lux; // Should be covered by high bound check, but safe fallback
}
