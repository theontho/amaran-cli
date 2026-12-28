import { setTimeout as delay } from 'node:timers/promises';
import type { Peripheral } from '@abandonware/noble';
import { deadline } from './async.js';
import { BleUnavailableError } from './availability.js';

export interface UnprovisionedDevice {
  id: string;
  uuid: string;
  oobInformation: string;
  name?: string;
  rssi?: number;
}
export function provisioningAdvertisement(data: Buffer): { uuid: string; oobInformation: string } | undefined {
  if (data.length !== 18 && data.length !== 22) return undefined;
  return { uuid: data.subarray(0, 16).toString('hex'), oobInformation: data.subarray(16, 18).toString('hex') };
}
/**
 * noble's HCI bindings keep every advertising address ever heard in `Gap._discoveries` and never evict it. Phones and
 * other devices rotate random addresses, so a long-running daemon that rescans while lights are unpowered grows without
 * bound (143k entries and ~110 MB after 45 days on a Pi). The cache only merges scan responses within one scan, so it is
 * safe to drop once scanning has stopped.
 */
export function clearScanCache(noble: unknown): void {
  const gap = (noble as { _bindings?: { _gap?: { _discoveries?: unknown } } } | undefined)?._bindings?._gap;
  if (gap && typeof gap._discoveries === 'object' && gap._discoveries !== null) gap._discoveries = {};
}

export async function ensureBluetoothPoweredOn(
  noble: {
    _state: string;
    on(event: string, listener: (state: string) => void): unknown;
    removeListener(event: string, listener: (state: string) => void): unknown;
  },
  signal?: AbortSignal
): Promise<void> {
  signal?.throwIfAborted();
  if (noble._state === 'poweredOn') return;
  if (['poweredOff', 'unauthorized', 'unsupported'].includes(noble._state)) {
    throw new BleUnavailableError(`Bluetooth is ${noble._state}`);
  }
  let stateListener: ((state: string) => void) | undefined;
  let abortListener: (() => void) | undefined;
  try {
    await deadline(
      new Promise<void>((resolve, reject) => {
        stateListener = (state) => {
          if (state === 'poweredOn') resolve();
          else if (state === 'unauthorized' || state === 'unsupported' || state === 'poweredOff')
            reject(new BleUnavailableError(`Bluetooth is ${state}`));
        };
        if (signal) {
          abortListener = () =>
            reject(signal.reason instanceof Error ? signal.reason : new Error(String(signal.reason)));
          signal.addEventListener('abort', abortListener, { once: true });
        }
        noble.on('stateChange', stateListener);
        if (noble._state === 'poweredOn') resolve();
        else if (['poweredOff', 'unauthorized', 'unsupported'].includes(noble._state))
          reject(new BleUnavailableError(`Bluetooth is ${noble._state}`));
      }),
      10_000,
      'Bluetooth adapter initialization (check macOS Privacy & Security > Bluetooth permission for Node)'
    );
  } finally {
    if (stateListener) noble.removeListener('stateChange', stateListener);
    if (abortListener && signal) signal.removeEventListener('abort', abortListener);
  }
}

export async function discoverUnprovisioned(): Promise<UnprovisionedDevice[]> {
  const { default: noble } = await import('@abandonware/noble');
  await ensureBluetoothPoweredOn(noble);
  const devices = new Map<string, UnprovisionedDevice>();
  const discover = (peripheral: Peripheral) => {
    for (const service of peripheral.advertisement.serviceData ?? []) {
      if (service.uuid !== '1827') continue;
      const data = provisioningAdvertisement(service.data);
      if (!data) continue;
      devices.set(data.uuid, {
        ...data,
        id: peripheral.id,
        name: peripheral.advertisement.localName,
        rssi: peripheral.rssi === 127 ? undefined : peripheral.rssi,
      });
    }
  };
  let scanCleanupRequired = false;
  let started = false;
  let stopFailure: unknown;
  noble.on('discover', discover);
  try {
    scanCleanupRequired = true;
    await deadline(noble.startScanningAsync(['1827'], true), 5000, 'Provisioning scan start');
    started = true;
    await delay(5000);
  } finally {
    noble.removeListener('discover', discover);
    if (scanCleanupRequired) {
      try {
        await deadline(noble.stopScanningAsync(), 3000, 'Provisioning scan stop');
      } catch (err) {
        if (started) stopFailure = err;
      } finally {
        clearScanCache(noble);
      }
    }
  }
  if (stopFailure !== undefined) throw stopFailure;
  return [...devices.values()];
}
