import type { WeatherOptions } from './types.js';

const VALID_PRECIPITATION = new Set<NonNullable<WeatherOptions['precipitation']>>(['none', 'rain', 'snow', 'drizzle']);

export function parseStrictNumber(value: string, label: string): number {
  const trimmed = value.trim();
  if (!/^-?(?:\d+|\d*\.\d+)$/.test(trimmed)) {
    throw new Error(`${label} must be a number`);
  }
  return Number(trimmed);
}

export function parseStrictInteger(value: string, label: string): number {
  const trimmed = value.trim();
  if (!/^-?\d+$/.test(trimmed)) {
    throw new Error(`${label} must be an integer`);
  }
  const parsed = Number(trimmed);
  if (!Number.isSafeInteger(parsed)) {
    throw new Error(`${label} must be a valid integer`);
  }
  return parsed;
}

export function parsePositiveStrictNumber(value: string, label: string): number {
  const parsed = parseStrictNumber(value, label);
  if (!Number.isFinite(parsed) || parsed <= 0) {
    throw new Error(`${label} must be a positive number`);
  }
  return parsed;
}

export function parsePrecipitation(value: string | undefined): WeatherOptions['precipitation'] | undefined {
  if (value === undefined) return undefined;
  const normalized = value.trim().toLowerCase();
  if (!VALID_PRECIPITATION.has(normalized as NonNullable<WeatherOptions['precipitation']>)) {
    throw new Error('precipitation must be one of: none, rain, snow, drizzle');
  }
  return normalized as NonNullable<WeatherOptions['precipitation']>;
}

export function escapeXmlText(value: string): string {
  return value
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&apos;');
}

export function parseCloudCover(value: string | number | undefined): number | undefined {
  if (value === undefined) return undefined;
  if (typeof value === 'number') return validateCloudCover(value);

  const trimmed = value.trim();
  if (trimmed.endsWith('%')) {
    return validateCloudCover(parseStrictNumber(trimmed.slice(0, -1), 'cloud-cover') / 100);
  }
  return validateCloudCover(parseStrictNumber(trimmed, 'cloud-cover'));
}

function validateCloudCover(value: number): number {
  if (!Number.isFinite(value) || value < 0 || value > 1) {
    throw new RangeError('cloud-cover must be between 0 and 1, or between 0% and 100%');
  }
  return value;
}
