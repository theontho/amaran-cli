import { createRequire } from 'node:module';
import type geoipLite from 'geoip-lite';

// geoip-lite reads its ~110 MB database into memory as soon as it is loaded, so load it only for an actual lookup.
const require = createRequire(import.meta.url);
let geoip: typeof geoipLite | undefined;

export interface Location {
  city?: string;
  region?: string;
  country?: string;
  ll?: [number, number]; // [latitude, longitude]
}

export function getLocationFromIP(ip?: string): Location | null {
  // If no IP provided, use public IP via external service or fallback to localhost
  // geoip-lite works best with public IPs
  if (!ip || ip === '127.0.0.1' || ip === '::1') {
    // Try to get public IP via external service
    // For now, fallback to null
    return null;
  }
  geoip ??= require('geoip-lite') as typeof geoipLite;
  const geo = geoip.lookup(ip);
  if (!geo) return null;
  return {
    city: geo.city,
    region: geo.region,
    country: geo.country,
    ll: geo.ll as [number, number],
  };
}
