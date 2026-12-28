const COLORS: Record<string, string> = {
  red: 'ff0000',
  green: '008000',
  lime: '00ff00',
  blue: '0000ff',
  white: 'ffffff',
  yellow: 'ffff00',
  cyan: '00ffff',
  aqua: '00ffff',
  magenta: 'ff00ff',
  fuchsia: 'ff00ff',
  orange: 'ffa500',
  purple: '800080',
  pink: 'ffc0cb',
  violet: 'ee82ee',
  teal: '008080',
};

function rgbBytesToHSI(rByte: number, gByte: number, bByte: number): { hue: number; saturation: number } {
  const r = rByte / 255;
  const g = gByte / 255;
  const b = bByte / 255;
  const max = Math.max(r, g, b);
  const min = Math.min(r, g, b);
  if (max === 0) throw new Error('Black has no hue; use intensity 0 or off instead');
  const delta = max - min;
  let hue = 0;
  if (delta !== 0) {
    if (max === r) hue = ((g - b) / delta) % 6;
    else if (max === g) hue = (b - r) / delta + 2;
    else hue = (r - g) / delta + 4;
    hue *= 60;
  }
  return { hue: Math.round((hue + 360) % 360) % 360, saturation: Math.round((delta / max) * 100) };
}

export function colorToHSI(value: unknown): { hue: number; saturation: number } {
  if (typeof value !== 'string') throw new Error('Color must be a name or #RRGGBB');
  let hex = COLORS[value.toLowerCase()] ?? value.replace(/^#/, '');
  if (/^[0-9a-f]{3}$/i.test(hex)) hex = [...hex].map((c) => c + c).join('');
  if (!/^[0-9a-f]{6}$/i.test(hex)) throw new Error(`Unsupported color: ${value}`);
  return rgbBytesToHSI(parseInt(hex.slice(0, 2), 16), parseInt(hex.slice(2, 4), 16), parseInt(hex.slice(4, 6), 16));
}

export const SIMULATED_CCT_MIN = 1000;
export const SIMULATED_CCT_MAX = 20000;

const LOW_CCT_ANCHORS = [
  { kelvin: 1000, hue: 32, saturation: 90 },
  { kelvin: 1200, hue: 31, saturation: 84 },
  { kelvin: 1500, hue: 30, saturation: 72 },
  { kelvin: 2000, hue: 31, saturation: 58 },
  { kelvin: 2200, hue: 32, saturation: 47 },
  { kelvin: 2400, hue: 33, saturation: 36 },
  { kelvin: 2500, hue: 33, saturation: 36 },
];

// The Ray 120c renders the same HSI command much less saturated than the 150c
// (hue 32 at 90% looks nearly white), so it has its own table, camera-matched
// to the 150c's appearance at each simulated temperature with both lights in
// one frame.
const RAY_LOW_CCT_ANCHORS = [
  { kelvin: 1000, hue: 16, saturation: 99 },
  { kelvin: 1200, hue: 17, saturation: 98 },
  { kelvin: 1500, hue: 20, saturation: 97 },
  { kelvin: 2000, hue: 24, saturation: 93 },
  { kelvin: 2200, hue: 28, saturation: 89 },
  { kelvin: 2500, hue: 30, saturation: 86 },
];

function lowAnchors(model?: string) {
  return model === 'ray-120c' ? RAY_LOW_CCT_ANCHORS : LOW_CCT_ANCHORS;
}

const HIGH_CCT_ANCHORS = [
  { kelvin: 7500, hue: 200, saturation: 20 },
  { kelvin: 9000, hue: 210, saturation: 20 },
  { kelvin: 12000, hue: 220, saturation: 20 },
  { kelvin: 16000, hue: 220, saturation: 22 },
  { kelvin: 20000, hue: 220, saturation: 24 },
];

function interpolateAnchors(
  kelvin: number,
  anchors: { kelvin: number; hue: number; saturation: number }[]
): { hue: number; saturation: number } {
  const upper = anchors.findIndex((anchor) => anchor.kelvin >= kelvin);
  if (upper <= 0) return { hue: anchors[0].hue, saturation: anchors[0].saturation };
  const left = anchors[upper - 1];
  const right = anchors[upper];
  const fraction = (kelvin - left.kelvin) / (right.kelvin - left.kelvin);
  return {
    hue: Math.round(left.hue + (right.hue - left.hue) * fraction),
    saturation: Math.round(left.saturation + (right.saturation - left.saturation) * fraction),
  };
}

/** HSI approximating `kelvin`; `model` selects a fixture-specific calibration (default: the 150c's). */
export function kelvinToHSI(kelvin: number, model?: string): { hue: number; saturation: number } {
  if (!Number.isFinite(kelvin) || kelvin < SIMULATED_CCT_MIN || kelvin > SIMULATED_CCT_MAX)
    throw new Error(`Simulated CCT must be a finite number between ${SIMULATED_CCT_MIN} and ${SIMULATED_CCT_MAX}`);
  if (kelvin <= 2500) {
    // Camera-matched to native 2500K, with an amber floor that avoids red-only output at the lowest settings.
    return interpolateAnchors(kelvin, lowAnchors(model));
  }
  if (kelvin >= 7500) return interpolateAnchors(kelvin, HIGH_CCT_ANCHORS);
  const temperature = kelvin / 100;
  const red = temperature <= 66 ? 255 : 329.698727446 * (temperature - 60) ** -0.1332047592;
  const green =
    temperature <= 66
      ? 99.4708025861 * Math.log(temperature) - 161.1195681661
      : 288.1221695283 * (temperature - 60) ** -0.0755148492;
  const blue =
    temperature >= 66 ? 255 : temperature <= 19 ? 0 : 138.5177312231 * Math.log(temperature - 10) - 305.0447927307;
  const rByte = Math.max(0, Math.min(255, Math.round(red)));
  const gByte = Math.max(0, Math.min(255, Math.round(green)));
  const bByte = Math.max(0, Math.min(255, Math.round(blue)));
  return rgbBytesToHSI(rByte, gByte, bByte);
}

interface ReverseKelvinTable {
  anchors: Map<number, number[]>;
  grid: Map<number, number[]>;
}

let defaultReverseTable: ReverseKelvinTable | undefined;
let rayReverseTable: ReverseKelvinTable | undefined;

function hsiKey(hue: number, saturation: number): number {
  return hue * 101 + saturation;
}

function buildReverseTable(model?: string): ReverseKelvinTable {
  const anchors = new Map<number, number[]>();
  for (const candidate of [...lowAnchors(model), ...HIGH_CCT_ANCHORS]) {
    const key = hsiKey(candidate.hue, candidate.saturation);
    const list = anchors.get(key);
    if (list) list.push(candidate.kelvin);
    else anchors.set(key, [candidate.kelvin]);
  }
  const grid = new Map<number, number[]>();
  for (let kelvin = SIMULATED_CCT_MIN; kelvin <= SIMULATED_CCT_MAX; kelvin += 100) {
    const target = kelvinToHSI(kelvin, model);
    const key = hsiKey(target.hue, target.saturation);
    const list = grid.get(key);
    if (list) list.push(kelvin);
    else grid.set(key, [kelvin]);
  }
  return { anchors, grid };
}

function lookupReverseTable(
  table: ReverseKelvinTable,
  key: number,
  nativeMin: number,
  nativeMax: number
): number | undefined {
  const anchorMatches = table.anchors.get(key);
  if (anchorMatches) {
    for (let i = 0; i < anchorMatches.length; i++) {
      const k = anchorMatches[i];
      if (k < nativeMin || k > nativeMax) return k;
    }
  }
  const gridMatches = table.grid.get(key);
  if (gridMatches) {
    for (let i = 0; i < gridMatches.length; i++) {
      const k = gridMatches[i];
      if (k < nativeMin || k > nativeMax) return k;
    }
  }
  return undefined;
}

export function inferSimulatedKelvin(
  hue: number | undefined,
  saturation: number | undefined,
  nativeMin: number,
  nativeMax: number,
  model?: string
): number | undefined {
  if (
    hue === undefined ||
    saturation === undefined ||
    !Number.isInteger(hue) ||
    !Number.isInteger(saturation) ||
    hue < 0 ||
    hue >= 360 ||
    saturation < 0 ||
    saturation > 100
  ) {
    return undefined;
  }
  const key = hsiKey(hue, saturation);
  const isRay = lowAnchors(model) !== LOW_CCT_ANCHORS;
  if (isRay) {
    if (!rayReverseTable) rayReverseTable = buildReverseTable(model);
    const hit = lookupReverseTable(rayReverseTable, key, nativeMin, nativeMax);
    if (hit !== undefined) return hit;
  }
  if (!defaultReverseTable) defaultReverseTable = buildReverseTable();
  return lookupReverseTable(defaultReverseTable, key, nativeMin, nativeMax);
}
