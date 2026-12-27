import { parseStrictNumber } from '../daylightSimulation/parseUtils.js';

export {
  escapeXmlText,
  parseStrictInteger,
  parseStrictNumber,
} from '../daylightSimulation/parseUtils.js';

export function parseBooleanString(value: string, label: string): boolean {
  const normalized = value.toLowerCase().trim();
  if (normalized === 'true' || normalized === '1' || normalized === 'yes' || normalized === 'on') return true;
  if (normalized === 'false' || normalized === '0' || normalized === 'no' || normalized === 'off') return false;
  throw new Error(`${label} must be true or false`);
}

export function parseTargetList(value: unknown): 'all' | string[] {
  if (value === undefined || String(value).trim().toLowerCase() === 'all') return 'all';
  const keys = String(value)
    .split(',')
    .map((key) => key.trim())
    .filter(Boolean);
  if (!keys.length) throw new Error('Targets must contain at least one fixture or group');
  return keys;
}

export function parseOptionalTargetList(value: unknown): 'all' | string[] | undefined {
  if (value === undefined) return undefined;
  return parseTargetList(value);
}

export function parseFadeSeconds(raw: unknown): number {
  const seconds = parseStrictNumber(String(raw), 'fade');
  if (seconds < 0.5 || seconds > 20) {
    throw new Error('Fade duration must be between 0.5 and 20 seconds');
  }
  return seconds;
}

export function parseMeshGroupAddress(raw: unknown): number | undefined {
  if (raw === undefined) return undefined;
  const trimmed = String(raw).trim();
  if (!/^(?:0x[0-9a-f]+|\d+)$/i.test(trimmed)) {
    throw new Error('Mesh group address must be a decimal or 0x hex integer (0xc000-0xfeff)');
  }
  const address = Number(trimmed);
  if (!Number.isInteger(address) || address < 0xc000 || address > 0xfeff) {
    throw new Error('Mesh group address must be an integer between 0xc000 and 0xfeff');
  }
  return address;
}

export function parseBackendOption(raw: string): 'ble' | 'desktop' | 'websocket' {
  const backend = raw.trim().toLowerCase();
  if (backend !== 'ble' && backend !== 'desktop' && backend !== 'websocket') {
    throw new Error('Backend must be "ble" or "desktop" ("websocket" remains an alias)');
  }
  return backend;
}
