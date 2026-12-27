import zlib from 'node:zlib';
import type { Schedule } from './scheduleMaker.js';

export interface GraphScheduleOptions {
  width?: number;
  height?: number;
  metrics?: 'cct' | 'intensity' | 'lux' | 'both' | 'all';
}

type Rgb = readonly [number, number, number];
type SeriesKind = 'intensity' | 'cct' | 'lux';

interface ChartSeries {
  label: string;
  color: Rgb;
  dashed: boolean;
  kind: SeriesKind;
  data: number[];
}

const COLORS: readonly Rgb[] = [
  [54, 162, 235], // Blue
  [255, 99, 132], // Red
  [75, 192, 192], // Teal
  [255, 205, 86], // Yellow
  [153, 102, 255], // Purple
  [255, 159, 64], // Orange
  [75, 192, 75], // Green
  [255, 0, 255], // Magenta
];

const TEXT_COLOR: Rgb = [102, 102, 102];
const GRID_COLOR: Rgb = [225, 225, 225];
const AXIS_COLOR: Rgb = [120, 120, 120];
const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
const UNICODE_SPACE_RE = /[\u00a0\u202f\u2009]/g;

function normalizeText(text: string): string {
  return text.replace(UNICODE_SPACE_RE, ' ');
}

// Crisp 5x7 ASCII bitmap font (each glyph is 7 rows of 5-bit masks, MSB on the left).
const FONT_5X7: Record<string, readonly number[]> = {
  ' ': [0, 0, 0, 0, 0, 0, 0],
  '!': [4, 4, 4, 4, 4, 0, 4],
  '"': [10, 10, 0, 0, 0, 0, 0],
  '#': [10, 31, 10, 10, 31, 10, 0],
  $: [4, 15, 20, 14, 5, 30, 4],
  '%': [25, 25, 2, 4, 8, 19, 19],
  '&': [12, 18, 20, 8, 21, 18, 13],
  "'": [4, 4, 0, 0, 0, 0, 0],
  '(': [2, 4, 8, 8, 8, 4, 2],
  ')': [8, 4, 2, 2, 2, 4, 8],
  '*': [0, 4, 21, 14, 21, 4, 0],
  '+': [0, 4, 4, 31, 4, 4, 0],
  ',': [0, 0, 0, 0, 4, 4, 8],
  '-': [0, 0, 0, 31, 0, 0, 0],
  '.': [0, 0, 0, 0, 0, 12, 12],
  '/': [1, 2, 2, 4, 8, 8, 16],
  '0': [14, 17, 19, 21, 25, 17, 14],
  '1': [4, 12, 4, 4, 4, 4, 14],
  '2': [14, 17, 1, 2, 4, 8, 31],
  '3': [31, 2, 4, 2, 1, 17, 14],
  '4': [2, 6, 10, 18, 31, 2, 2],
  '5': [31, 16, 30, 1, 1, 17, 14],
  '6': [6, 8, 16, 30, 17, 17, 14],
  '7': [31, 1, 2, 4, 8, 8, 8],
  '8': [14, 17, 17, 14, 17, 17, 14],
  '9': [14, 17, 17, 15, 1, 2, 12],
  ':': [0, 12, 12, 0, 12, 12, 0],
  ';': [0, 12, 12, 0, 12, 4, 8],
  '<': [2, 4, 8, 16, 8, 4, 2],
  '=': [0, 0, 31, 0, 31, 0, 0],
  '>': [8, 4, 2, 1, 2, 4, 8],
  '?': [14, 17, 1, 2, 4, 0, 4],
  '@': [14, 17, 23, 21, 23, 16, 14],
  A: [14, 17, 17, 31, 17, 17, 17],
  B: [30, 17, 17, 30, 17, 17, 30],
  C: [14, 17, 16, 16, 16, 17, 14],
  D: [30, 17, 17, 17, 17, 17, 30],
  E: [31, 16, 16, 30, 16, 16, 31],
  F: [31, 16, 16, 30, 16, 16, 16],
  G: [14, 17, 16, 23, 17, 17, 15],
  H: [17, 17, 17, 31, 17, 17, 17],
  I: [14, 4, 4, 4, 4, 4, 14],
  J: [7, 2, 2, 2, 2, 18, 12],
  K: [17, 18, 20, 24, 20, 18, 17],
  L: [16, 16, 16, 16, 16, 16, 31],
  M: [17, 27, 21, 21, 17, 17, 17],
  N: [17, 17, 25, 21, 19, 17, 17],
  O: [14, 17, 17, 17, 17, 17, 14],
  P: [30, 17, 17, 30, 16, 16, 16],
  Q: [14, 17, 17, 17, 21, 18, 13],
  R: [30, 17, 17, 30, 20, 18, 17],
  S: [15, 16, 16, 14, 1, 1, 30],
  T: [31, 4, 4, 4, 4, 4, 4],
  U: [17, 17, 17, 17, 17, 17, 14],
  V: [17, 17, 17, 17, 17, 10, 4],
  W: [17, 17, 17, 21, 21, 27, 17],
  X: [17, 17, 10, 4, 10, 17, 17],
  Y: [17, 17, 10, 4, 4, 4, 4],
  Z: [31, 1, 2, 4, 8, 16, 31],
  '[': [14, 8, 8, 8, 8, 8, 14],
  '\\': [16, 8, 8, 4, 2, 2, 1],
  ']': [14, 2, 2, 2, 2, 2, 14],
  '^': [4, 10, 17, 0, 0, 0, 0],
  _: [0, 0, 0, 0, 0, 0, 31],
  '`': [8, 4, 0, 0, 0, 0, 0],
  a: [0, 0, 14, 1, 15, 17, 15],
  b: [16, 16, 22, 25, 17, 17, 30],
  c: [0, 0, 14, 16, 16, 17, 14],
  d: [1, 1, 13, 19, 17, 17, 15],
  e: [0, 0, 14, 17, 31, 16, 14],
  f: [6, 9, 8, 28, 8, 8, 8],
  g: [0, 15, 17, 17, 15, 1, 14],
  h: [16, 16, 22, 25, 17, 17, 17],
  i: [4, 0, 12, 4, 4, 4, 14],
  j: [2, 0, 6, 2, 2, 18, 12],
  k: [16, 16, 18, 20, 24, 20, 18],
  l: [12, 4, 4, 4, 4, 4, 14],
  m: [0, 0, 26, 21, 21, 21, 17],
  n: [0, 0, 22, 25, 17, 17, 17],
  o: [0, 0, 14, 17, 17, 17, 14],
  p: [0, 0, 30, 17, 30, 16, 16],
  q: [0, 0, 13, 19, 15, 1, 1],
  r: [0, 0, 22, 25, 16, 16, 16],
  s: [0, 0, 14, 16, 14, 1, 30],
  t: [8, 8, 28, 8, 8, 9, 6],
  u: [0, 0, 17, 17, 17, 19, 13],
  v: [0, 0, 17, 17, 17, 10, 4],
  w: [0, 0, 17, 17, 21, 21, 10],
  x: [0, 0, 17, 10, 4, 10, 17],
  y: [0, 0, 17, 17, 15, 1, 14],
  z: [0, 0, 31, 2, 4, 8, 31],
  '{': [2, 4, 4, 8, 4, 4, 2],
  '|': [4, 4, 4, 4, 4, 4, 4],
  '}': [8, 4, 4, 2, 4, 4, 8],
  '~': [0, 0, 8, 21, 2, 0, 0],
};

let crcTable: Uint32Array | undefined;

function crc32Bytes(buf: Buffer): number {
  if (typeof zlib.crc32 === 'function') {
    return zlib.crc32(buf) >>> 0;
  }
  if (!crcTable) {
    crcTable = new Uint32Array(256);
    for (let n = 0; n < 256; n++) {
      let c = n;
      for (let k = 0; k < 8; k++) {
        c = (c & 1) !== 0 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
      }
      crcTable[n] = c >>> 0;
    }
  }
  let crc = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    crc = crcTable[(crc ^ buf[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function pngChunk(type: string, data: Buffer): Buffer {
  const chunk = Buffer.allocUnsafe(12 + data.length);
  chunk.writeUInt32BE(data.length, 0);
  chunk.write(type, 4, 4, 'ascii');
  data.copy(chunk, 8);
  const crc = crc32Bytes(chunk.subarray(4, 8 + data.length));
  chunk.writeUInt32BE(crc, 8 + data.length);
  return chunk;
}

class Canvas2D {
  readonly width: number;
  readonly height: number;
  readonly stride: number;
  readonly raw: Buffer;

  constructor(width: number, height: number) {
    this.width = width;
    this.height = height;
    this.stride = 1 + width * 3;
    this.raw = Buffer.allocUnsafe(height * this.stride);
    this.raw.fill(255);
    for (let y = 0; y < height; y++) {
      this.raw[y * this.stride] = 0; // PNG filter type 0 (None)
    }
  }

  blendPixel(x: number, y: number, r: number, g: number, b: number, alpha: number): void {
    if (x < 0 || x >= this.width || y < 0 || y >= this.height || alpha <= 0) return;
    const off = y * this.stride + 1 + x * 3;
    if (alpha >= 1) {
      this.raw[off] = r;
      this.raw[off + 1] = g;
      this.raw[off + 2] = b;
      return;
    }
    const inv = 1 - alpha;
    this.raw[off] = Math.round(this.raw[off] * inv + r * alpha);
    this.raw[off + 1] = Math.round(this.raw[off + 1] * inv + g * alpha);
    this.raw[off + 2] = Math.round(this.raw[off + 2] * inv + b * alpha);
  }

  fillRect(x: number, y: number, w: number, h: number, color: Rgb): void {
    const x0 = Math.max(0, Math.floor(x));
    const y0 = Math.max(0, Math.floor(y));
    const x1 = Math.min(this.width, Math.ceil(x + w));
    const y1 = Math.min(this.height, Math.ceil(y + h));
    const [r, g, b] = color;
    for (let py = y0; py < y1; py++) {
      let off = py * this.stride + 1 + x0 * 3;
      for (let px = x0; px < x1; px++) {
        this.raw[off] = r;
        this.raw[off + 1] = g;
        this.raw[off + 2] = b;
        off += 3;
      }
    }
  }

  strokeRect(x: number, y: number, w: number, h: number, color: Rgb, thickness = 1): void {
    this.fillRect(x, y, w, thickness, color);
    this.fillRect(x, y + h - thickness, w, thickness, color);
    this.fillRect(x, y, thickness, h, color);
    this.fillRect(x + w - thickness, y, thickness, h, color);
  }

  hLine(x0: number, x1: number, y: number, color: Rgb): void {
    const py = Math.round(y);
    if (py < 0 || py >= this.height) return;
    const start = Math.max(0, Math.round(Math.min(x0, x1)));
    const end = Math.min(this.width - 1, Math.round(Math.max(x0, x1)));
    const [r, g, b] = color;
    let off = py * this.stride + 1 + start * 3;
    for (let px = start; px <= end; px++) {
      this.raw[off] = r;
      this.raw[off + 1] = g;
      this.raw[off + 2] = b;
      off += 3;
    }
  }

  vLine(x: number, y0: number, y1: number, color: Rgb): void {
    const px = Math.round(x);
    if (px < 0 || px >= this.width) return;
    const start = Math.max(0, Math.round(Math.min(y0, y1)));
    const end = Math.min(this.height - 1, Math.round(Math.max(y0, y1)));
    const [r, g, b] = color;
    let off = start * this.stride + 1 + px * 3;
    for (let py = start; py <= end; py++) {
      this.raw[off] = r;
      this.raw[off + 1] = g;
      this.raw[off + 2] = b;
      off += this.stride;
    }
  }

  drawSegmentAA(
    x0: number,
    y0: number,
    x1: number,
    y1: number,
    color: Rgb,
    lineWidth: number,
    clip: { left: number; top: number; right: number; bottom: number }
  ): void {
    const dx = x1 - x0;
    const dy = y1 - y0;
    const lenSq = dx * dx + dy * dy;
    const halfW = lineWidth * 0.5;
    const pad = Math.ceil(halfW + 1);
    const minX = Math.max(clip.left, Math.floor(Math.min(x0, x1)) - pad);
    const maxX = Math.min(clip.right, Math.ceil(Math.max(x0, x1)) + pad);
    const minY = Math.max(clip.top, Math.floor(Math.min(y0, y1)) - pad);
    const maxY = Math.min(clip.bottom, Math.ceil(Math.max(y0, y1)) + pad);
    const [r, g, b] = color;
    const radius = halfW + 0.5;
    const radiusSq = radius * radius;

    for (let py = minY; py <= maxY; py++) {
      const cy = py + 0.5;
      for (let px = minX; px <= maxX; px++) {
        const cx = px + 0.5;
        let t = 0;
        if (lenSq > 1e-9) {
          t = ((cx - x0) * dx + (cy - y0) * dy) / lenSq;
          if (t < 0) t = 0;
          else if (t > 1) t = 1;
        }
        const ex = cx - (x0 + t * dx);
        const ey = cy - (y0 + t * dy);
        const distSq = ex * ex + ey * ey;
        if (distSq >= radiusSq) continue;
        const alpha = radius - Math.sqrt(distSq);
        this.blendPixel(px, py, r, g, b, alpha >= 1 ? 1 : alpha);
      }
    }
  }

  drawPolyline(
    xs: Float64Array,
    ys: Float64Array,
    color: Rgb,
    lineWidth: number,
    dashed: boolean,
    clip: { left: number; top: number; right: number; bottom: number }
  ): void {
    const n = xs.length;
    if (n < 2) return;
    let dashPos = 0;
    const dashLen = 6;
    const gapLen = 5;
    const period = dashLen + gapLen;

    for (let i = 0; i < n - 1; i++) {
      const x0 = xs[i];
      const y0 = ys[i];
      const x1 = xs[i + 1];
      const y1 = ys[i + 1];
      if (!Number.isFinite(x0) || !Number.isFinite(y0) || !Number.isFinite(x1) || !Number.isFinite(y1)) {
        continue;
      }
      if (!dashed) {
        this.drawSegmentAA(x0, y0, x1, y1, color, lineWidth, clip);
        continue;
      }
      const segLen = Math.hypot(x1 - x0, y1 - y0);
      if (segLen < 1e-6) continue;
      let offset = 0;
      while (offset < segLen) {
        const phase = dashPos % period;
        const inDash = phase < dashLen;
        const step = Math.min(segLen - offset, inDash ? dashLen - phase : period - phase);
        if (inDash) {
          const t0 = offset / segLen;
          const t1 = (offset + step) / segLen;
          this.drawSegmentAA(
            x0 + (x1 - x0) * t0,
            y0 + (y1 - y0) * t0,
            x0 + (x1 - x0) * t1,
            y0 + (y1 - y0) * t1,
            color,
            lineWidth,
            clip
          );
        }
        offset += step;
        dashPos += step;
      }
    }
  }

  measureText(text: string, scale = 1): number {
    const normalized = normalizeText(text);
    if (!normalized) return 0;
    return normalized.length * 6 * scale - scale;
  }

  drawText(text: string, x: number, y: number, color: Rgb, scale = 1): void {
    const normalized = normalizeText(text);
    const startX = Math.round(x);
    const startY = Math.round(y);
    const [r, g, b] = color;
    for (let i = 0; i < normalized.length; i++) {
      const glyph = FONT_5X7[normalized[i]] ?? FONT_5X7['?'];
      const gx = startX + i * 6 * scale;
      for (let row = 0; row < 7; row++) {
        const bits = glyph[row];
        if (bits === 0) continue;
        for (let col = 0; col < 5; col++) {
          if ((bits & (1 << (4 - col))) === 0) continue;
          const px = gx + col * scale;
          const py = startY + row * scale;
          if (scale === 1) {
            this.blendPixel(px, py, r, g, b, 1);
          } else {
            this.fillRect(px, py, scale, scale, color);
          }
        }
      }
    }
  }

  drawTextVertical(text: string, centerX: number, centerY: number, color: Rgb, direction: 'ccw' | 'cw'): void {
    const normalized = normalizeText(text);
    const textW = this.measureText(normalized, 1);
    const halfW = Math.floor(textW / 2);
    const halfH = 3;
    const [r, g, b] = color;
    for (let i = 0; i < normalized.length; i++) {
      const glyph = FONT_5X7[normalized[i]] ?? FONT_5X7['?'];
      const localX = i * 6 - halfW;
      for (let row = 0; row < 7; row++) {
        const bits = glyph[row];
        if (bits === 0) continue;
        const localY = row - halfH;
        for (let col = 0; col < 5; col++) {
          if ((bits & (1 << (4 - col))) === 0) continue;
          const ox = localX + col;
          const oy = localY;
          const px = direction === 'ccw' ? Math.round(centerX + oy) : Math.round(centerX - oy);
          const py = direction === 'ccw' ? Math.round(centerY - ox) : Math.round(centerY + ox);
          this.blendPixel(px, py, r, g, b, 1);
        }
      }
    }
  }

  toPng(): Buffer {
    const ihdr = Buffer.allocUnsafe(13);
    ihdr.writeUInt32BE(this.width, 0);
    ihdr.writeUInt32BE(this.height, 4);
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // RGB
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace

    const idatData = zlib.deflateSync(this.raw, { level: 3 });
    return Buffer.concat([
      PNG_SIGNATURE,
      pngChunk('IHDR', ihdr),
      pngChunk('IDAT', idatData),
      pngChunk('IEND', Buffer.alloc(0)),
    ]);
  }
}

function niceStep(raw: number): number {
  if (raw <= 0 || !Number.isFinite(raw)) return 1;
  const mag = 10 ** Math.floor(Math.log10(raw));
  const frac = raw / mag;
  const nice = frac <= 1 ? 1 : frac <= 2 ? 2 : frac <= 5 ? 5 : 10;
  return nice * mag;
}

function computeYRange(kind: SeriesKind, series: readonly ChartSeries[]): { min: number; max: number; step: number } {
  let lo = Number.POSITIVE_INFINITY;
  let hi = Number.NEGATIVE_INFINITY;
  for (const s of series) {
    for (const v of s.data) {
      if (Number.isFinite(v)) {
        if (v < lo) lo = v;
        if (v > hi) hi = v;
      }
    }
  }
  if (!Number.isFinite(lo) || !Number.isFinite(hi)) {
    return { min: 0, max: 100, step: 20 };
  }
  if (kind === 'intensity') {
    return { min: 0, max: 100, step: 20 };
  }
  if (kind === 'cct') {
    const min = Math.floor(lo / 500) * 500;
    const rawMax = Math.max(min + 500, Math.ceil(hi / 500) * 500);
    const step = niceStep((rawMax - min) / 5);
    const max = min + Math.ceil((rawMax - min) / step) * step;
    return { min, max, step };
  }
  const step = niceStep(hi / 5);
  return { min: 0, max: Math.max(step, Math.ceil(hi / step) * step), step };
}

function axisTitle(kind: SeriesKind): string {
  if (kind === 'intensity') return 'Intensity (%)';
  if (kind === 'cct') return 'CCT (K)';
  return 'Light Output (Lux)';
}

function formatTick(value: number): string {
  const rounded = Math.round(value * 1000) / 1000;
  return String(Object.is(rounded, -0) ? 0 : rounded);
}

function drawLegend(canvas: Canvas2D, series: readonly ChartSeries[], startY: number): number {
  const boxW = 28;
  const boxH = 8;
  const gap = 12;
  const items = series.map((s) => ({
    series: s,
    width: boxW + 6 + canvas.measureText(s.label, 1) + gap,
  }));

  const rows: Array<typeof items> = [[]];
  let rowW = 0;
  const maxW = Math.max(100, canvas.width - 24);
  for (const item of items) {
    if (rowW + item.width > maxW && rows[rows.length - 1].length > 0) {
      rows.push([]);
      rowW = 0;
    }
    rowW += item.width;
    rows[rows.length - 1].push(item);
  }

  const rowH = 16;
  let y = startY;
  for (const row of rows) {
    const total = row.reduce((sum, item) => sum + item.width, 0) - gap;
    let x = Math.max(12, Math.floor((canvas.width - total) / 2));
    for (const item of row) {
      canvas.strokeRect(x, y, boxW, boxH, item.series.color, 2);
      canvas.drawText(item.series.label, x + boxW + 6, y + 1, TEXT_COLOR, 1);
      x += item.width;
    }
    y += rowH;
  }
  return y + 6;
}

function drawPanel(
  canvas: Canvas2D,
  top: number,
  height: number,
  series: readonly ChartSeries[],
  labels: readonly string[],
  kinds: readonly SeriesKind[]
): void {
  const primary = kinds[0];
  if (!primary) return;
  const secondary = kinds[1];

  const leftPad = 68;
  const rightPad = secondary ? 68 : 24;
  const topPad = 10;
  const bottomPad = 32;

  const plotLeft = leftPad;
  const plotRight = Math.max(plotLeft + 20, canvas.width - rightPad);
  const plotTop = Math.round(top + topPad);
  const plotBottom = Math.max(plotTop + 20, Math.round(top + height - bottomPad));
  const plotW = plotRight - plotLeft;
  const plotH = plotBottom - plotTop;

  const primarySeries = series.filter((s) => s.kind === primary);
  const secondarySeries = secondary ? series.filter((s) => s.kind === secondary) : [];

  const pRange = computeYRange(primary, primarySeries);
  const sRange = secondary ? computeYRange(secondary, secondarySeries) : undefined;

  // Horizontal gridlines + left Y ticks
  const tickCount = Math.max(1, Math.round((pRange.max - pRange.min) / pRange.step));
  for (let i = 0; i <= tickCount; i++) {
    const v = pRange.min + i * pRange.step;
    const ratio = (v - pRange.min) / (pRange.max - pRange.min || 1);
    const py = Math.round(plotBottom - ratio * plotH);
    canvas.hLine(plotLeft, plotRight, py, GRID_COLOR);
    canvas.hLine(plotLeft - 4, plotLeft, py, AXIS_COLOR);
    const label = formatTick(v);
    const tw = canvas.measureText(label, 1);
    canvas.drawText(label, plotLeft - 8 - tw, py - 3, TEXT_COLOR, 1);
  }

  // Right Y ticks (if secondary axis)
  if (secondary && sRange) {
    const sCount = Math.max(1, Math.round((sRange.max - sRange.min) / sRange.step));
    for (let i = 0; i <= sCount; i++) {
      const v = sRange.min + i * sRange.step;
      const ratio = (v - sRange.min) / (sRange.max - sRange.min || 1);
      const py = Math.round(plotBottom - ratio * plotH);
      canvas.hLine(plotRight, plotRight + 4, py, AXIS_COLOR);
      canvas.drawText(formatTick(v), plotRight + 8, py - 3, TEXT_COLOR, 1);
    }
  }

  // Hourly vertical gridlines + X labels (thinned so they never overlap)
  const n = Math.max(2, labels.length);
  const xScale = plotW / (n - 1);
  const hourIndices: number[] = [];
  for (let i = 0; i < labels.length; i++) {
    if (labels[i]) hourIndices.push(i);
  }
  const fit = Math.max(1, Math.floor(plotW / 70));
  const stride = Math.max(1, Math.ceil(hourIndices.length / fit));
  for (let i = 0; i < hourIndices.length; i += stride) {
    const idx = hourIndices[i];
    const px = Math.round(plotLeft + idx * xScale);
    canvas.vLine(px, plotTop, plotBottom, GRID_COLOR);
    canvas.vLine(px, plotBottom, plotBottom + 4, AXIS_COLOR);
    const label = labels[idx];
    const tw = canvas.measureText(label, 1);
    const lx = Math.max(2, Math.min(canvas.width - tw - 2, Math.round(px - tw / 2)));
    canvas.drawText(label, lx, plotBottom + 8, TEXT_COLOR, 1);
  }

  // Axis frame lines
  canvas.vLine(plotLeft, plotTop, plotBottom, AXIS_COLOR);
  canvas.hLine(plotLeft, plotRight, plotBottom, AXIS_COLOR);
  if (secondary) {
    canvas.vLine(plotRight, plotTop, plotBottom, AXIS_COLOR);
  }

  // Axis titles
  canvas.drawTextVertical(axisTitle(primary), 16, Math.round((plotTop + plotBottom) / 2), TEXT_COLOR, 'ccw');
  if (secondary) {
    canvas.drawTextVertical(
      axisTitle(secondary),
      canvas.width - 16,
      Math.round((plotTop + plotBottom) / 2),
      TEXT_COLOR,
      'cw'
    );
  }

  // Plot series curves
  const clip = { left: plotLeft, top: plotTop, right: plotRight, bottom: plotBottom };
  const plotSeries = (items: readonly ChartSeries[], range: { min: number; max: number }) => {
    const span = range.max - range.min || 1;
    for (const s of items) {
      const len = s.data.length;
      if (len < 2) continue;
      const xs = new Float64Array(len);
      const ys = new Float64Array(len);
      for (let i = 0; i < len; i++) {
        xs[i] = plotLeft + i * xScale;
        ys[i] = plotBottom - ((s.data[i] - range.min) / span) * plotH;
      }
      canvas.drawPolyline(xs, ys, s.color, 2, s.dashed, clip);
    }
  };

  plotSeries(primarySeries, pRange);
  if (secondary && sRange) {
    plotSeries(secondarySeries, sRange);
  }
}

export async function graphSchedule(schedule: Schedule, options: GraphScheduleOptions = {}): Promise<Buffer> {
  const rawWidth = options.width ?? 1200;
  const rawHeight = options.height ?? 600;
  const width = Number.isFinite(rawWidth) && rawWidth > 0 ? Math.max(1, Math.min(16384, Math.round(rawWidth))) : 1200;
  const height =
    Number.isFinite(rawHeight) && rawHeight > 0 ? Math.max(1, Math.min(16384, Math.round(rawHeight))) : 600;
  const metrics = options.metrics || 'both';

  const series: ChartSeries[] = [];
  const labels: string[] = schedule.points.map((p) => {
    if (p.time.getMinutes() === 0) {
      return normalizeText(p.time.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' }));
    }
    return '';
  });

  const showIntensity = metrics === 'intensity' || metrics === 'both' || metrics === 'all';
  const showCct = metrics === 'cct' || metrics === 'both' || metrics === 'all';
  const showLux = metrics === 'lux' || metrics === 'all';

  schedule.curves.forEach((curve, index) => {
    const multi = schedule.curves.length > 1;
    const color = multi ? COLORS[index % COLORS.length] : COLORS[0];
    const cctColor = multi ? COLORS[(index + 1) % COLORS.length] : COLORS[1];
    const luxColor = multi ? COLORS[(index + 2) % COLORS.length] : COLORS[6];

    if (showIntensity) {
      series.push({
        label: multi ? `${curve} (Int)` : 'Intensity (%)',
        color,
        dashed: showIntensity && showCct,
        kind: 'intensity',
        data: schedule.points.map((p) => (p.values.get(curve)?.intensity ?? 0) / 10),
      });
    }

    if (showCct) {
      series.push({
        label: multi ? `${curve} (CCT)` : 'CCT (K)',
        color: cctColor,
        dashed: false,
        kind: 'cct',
        data: schedule.points.map((p) => p.values.get(curve)?.cct ?? 0),
      });
    }

    if (showLux) {
      series.push({
        label: multi ? `${curve} (Lux)` : 'Light Output (Lux)',
        color: luxColor,
        dashed: false,
        kind: 'lux',
        data: schedule.points.map((p) => p.values.get(curve)?.lightOutput ?? 0),
      });
    }
  });

  const titleCurve =
    schedule.curves.length > 1 ? (schedule.curves.length === 7 ? 'All Curves' : 'Multiple Curves') : schedule.curves[0];
  const titleText = `Schedule: ${schedule.date.toDateString()} (Lat: ${schedule.lat.toFixed(2)}, Lon: ${schedule.lon.toFixed(2)}) - Curve: ${titleCurve}`;

  const canvas = new Canvas2D(width, height);
  const titleScale = canvas.measureText(titleText, 2) <= width - 24 ? 2 : 1;
  const titleW = canvas.measureText(titleText, titleScale);
  canvas.drawText(titleText, Math.max(8, Math.floor((width - titleW) / 2)), 12, TEXT_COLOR, titleScale);

  const legendStartY = 12 + 7 * titleScale + 10;
  const bodyTop = series.length > 0 ? drawLegend(canvas, series, legendStartY) : legendStartY;
  const bodyHeight = Math.max(40, height - bodyTop - 6);

  if (metrics === 'all') {
    const topH = Math.floor((bodyHeight * 3) / 5);
    const botH = bodyHeight - topH;
    drawPanel(canvas, bodyTop, topH, series, labels, ['intensity', 'cct']);
    drawPanel(canvas, bodyTop + topH, botH, series, labels, ['lux']);
  } else {
    const kinds: SeriesKind[] = (['intensity', 'cct', 'lux'] as const).filter((k) => series.some((s) => s.kind === k));
    drawPanel(canvas, bodyTop, bodyHeight, series, labels, kinds);
  }

  return canvas.toPng();
}
