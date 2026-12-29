import { mkdtempSync, readFileSync, rmSync, statSync, utimesSync } from 'node:fs';
import http, { type IncomingMessage } from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { Readable } from 'node:stream';
import { setTimeout as delay } from 'node:timers/promises';
import { Command } from 'commander';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { BleUnavailableError, type ConnectionStatus } from '../ble/availability.js';
import { kelvinToHSI } from '../ble/colors.js';
import { capabilities, type MeshLink, VerifiedController, validateAction } from '../ble/controller.js';
import { cmac, MeshCrypto } from '../ble/crypto.js';
import { DashboardStore } from '../ble/dashboard.js';
import { EFFECTS, effectPacket } from '../ble/effects.js';
import { LocalLibrary, type SteadyHistory } from '../ble/library.js';
import { packet } from '../ble/packets.js';
import { bodyOf, createBleServer } from '../ble/server.js';
import { decodeProductInfo } from '../ble/settings.js';
import { atomicJson, type MeshConfig, MeshConfigSchema, SequenceStore } from '../ble/storage.js';
import {
  brightnessPacket,
  cctPacket,
  decodeFan,
  decodeState,
  FAN_MODES,
  type FanState,
  type FixtureState,
  fanPacket,
  hsiPacket,
  parseFanMode,
  powerPacket,
  readStatePacket,
} from '../ble/telink.js';
import { interpolateState } from '../ble/transitions.js';
import { ProxyAssembler, proxyFragments } from '../ble/transport.js';
import { commandCallbackResult, getAppliedNumber, getLightDevices } from '../commands/cmdUtils.js';
import registerCct from '../commands/deviceControl/cct.js';
import registerFan from '../commands/deviceControl/fan.js';
import type { CircadianDashboardStatus } from '../daylightSimulation/dashboardStatus.js';
import BleHttpController from '../deviceControl/bleHttpControl.js';

// Public Bluetooth Mesh specification test keys; never real fixture credentials.
const config: MeshConfig = {
  netKey: '7dd7364cd842ad18c17c2b820c84c3d6',
  appKey: '63964771734fbd76e3b40519d1d94a48',
  source: 32766,
  lights: [
    { key: 'desk', name: '200x desk', address: 6, mac: '', model: '200x-s' },
    { key: 'back', name: '150c back', address: 10, mac: '', model: '150c' },
  ],
};
const initial: FixtureState = {
  sleep: true,
  intensity: 10,
  mode: 'cct',
  cct: 3200,
  gm: 0,
  observedAt: new Date().toISOString(),
};
const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
  vi.restoreAllMocks();
});

const fastControllerOptions = {
  delayMs: (_ms: number, signal?: AbortSignal) => {
    signal?.throwIfAborted();
    return Promise.resolve();
  },
};

function fastController(meshConfig: MeshConfig, link: MeshLink, history?: LocalLibrary): VerifiedController {
  return new VerifiedController(meshConfig, link, history, fastControllerOptions);
}

function cancellableController(meshConfig: MeshConfig, link: MeshLink): VerifiedController {
  return new VerifiedController(meshConfig, link, undefined, {
    delayMs: (ms: number, signal?: AbortSignal) => delay(Math.min(ms, 40), undefined, { signal }),
  });
}

function fakeLink() {
  const states = new Map(config.lights.map((light) => [light.address, { ...initial }]));
  const fans = new Map<number, FanState>(
    config.lights.map((light) => [
      light.address,
      {
        mode: 1,
        speed: 1000,
        temperature: 35,
        highTemperature: false,
        supported: {
          smart: true,
          medium: true,
          high: false,
          max: false,
          silent: false,
          low: false,
          off: false,
          manual: false,
        },
      },
    ])
  );
  const readyListeners = new Set<(ready: boolean) => void>();
  const link = {
    ready: true,
    states,
    fans,
    get state() {
      const state = states.get(6);
      if (!state) throw new Error('Missing fixture');
      return state;
    },
    subscribeReady(listener: (ready: boolean) => void) {
      readyListeners.add(listener);
      return () => readyListeners.delete(listener);
    },
    setReady(ready: boolean) {
      link.ready = ready;
      for (const listener of [...readyListeners]) listener(ready);
    },
    connect: vi.fn(async () => {
      link.setReady(true);
    }),
    disconnect: vi.fn(async () => {
      link.setReady(false);
    }),
    readState: vi.fn(async (address: number) => {
      const state = states.get(address);
      if (!state) throw new Error('Missing fixture');
      return { ...state, observedAt: new Date().toISOString() };
    }),
    readFan: vi.fn(async (address: number) => {
      const fan = fans.get(address);
      if (!fan) throw new Error('Missing fan');
      return structuredClone(fan);
    }),
    send: vi.fn(async (address: number, payload: Buffer) => {
      const targets = address === 0xffff ? config.lights.map((light) => light.address) : [address];
      for (const target of targets) {
        const state = states.get(target);
        if (!state) throw new Error('Unknown fake fixture');
        const bits = payload.readBigUInt64LE() | (BigInt(payload[8]) << 64n);
        const intensity = Number((bits >> 62n) & 1023n);
        switch (payload[9]) {
          case 0x8c:
            state.sleep = !payload[8];
            break;
          case 0x8f:
            state.intensity = intensity;
            break;
          case 0x82:
          case 0x81:
          case 0x87: {
            const reply = Buffer.from(payload);
            reply[9] &= 127;
            reply[1] |= 1;
            reply[0] = reply.subarray(1).reduce((sum, byte) => sum + byte, 0) & 255;
            const decoded = decodeState(reply);
            if (!decoded) throw new Error('No fake decoded state');
            states.set(target, decoded);
            break;
          }
          case 0x89: {
            const fan = fans.get(target);
            if (!fan) throw new Error('No fake fan');
            fan.mode = payload[8];
            fan.speed = fan.mode === FAN_MODES.manual ? payload.readUInt16LE(6) : fan.mode === FAN_MODES.off ? 0 : 1500;
            break;
          }
        }
      }
    }),
  };
  return link satisfies MeshLink;
}

describe('mesh cryptography and proxy framing', () => {
  const crypto = new MeshCrypto(config.netKey, config.appKey);
  it('matches NIST CMAC and Bluetooth key derivation vectors', () => {
    const key = Buffer.from('2b7e151628aed2a6abf7158809cf4f3c', 'hex');
    expect(cmac(key, Buffer.alloc(0)).toString('hex')).toBe('bb1d6929e95937287fa37d129b756746');
    expect(cmac(key, Buffer.from('6bc1bee22e409f96e93d7e117393172a', 'hex')).toString('hex')).toBe(
      '070a16b46b4d4144f79bdd9dd04a287c'
    );
    expect(crypto.nid).toBe(0x68);
    expect(crypto.networkId.toString('hex')).toBe('3ecaff672f673370');
    expect(crypto.aid).toBe(0x26);
  });
  it.each([false, true])('authenticates network PDUs (proxy=%s)', (proxy) => {
    const message = {
      source: 32766,
      destination: proxy ? 0 : 6,
      sequence: 128,
      iv: 0,
      control: proxy,
      transport: Buffer.from([0, 0]),
    };
    const encoded = crypto.network(message, proxy);
    expect(crypto.readNetwork(encoded, 0, proxy)).toEqual(message);
    encoded[encoded.length - 1] ^= 1;
    expect(() => crypto.readNetwork(encoded, 0, proxy)).toThrow();
  });
  it('authenticates application data and the correct destination', () => {
    const message = { source: 6, destination: 1, sequence: 555, iv: 0, control: false, transport: Buffer.alloc(0) };
    const access = Buffer.concat([Buffer.from([0x26]), readStatePacket()]);
    const lower = crypto.access(access, 555, 6, 1, 0);
    expect(crypto.readAccess(lower.subarray(1), message)).toEqual(access);
    expect(() => crypto.readAccess(lower.subarray(1), { ...message, destination: 32766 })).toThrow();
  });
  it('only selects advertisements from the configured network', () => {
    expect(crypto.matchesAdvertisement(Buffer.concat([Buffer.from([0]), crypto.networkId]), [6])).toBe(true);
    expect(crypto.matchesAdvertisement(Buffer.alloc(9), [6])).toBe(false);
    expect(() => crypto.readBeacon(Buffer.alloc(22))).toThrow();
  });
  it('reassembles BLE proxy fragments and rejects orphan continuations', () => {
    const data = Buffer.alloc(66, 42);
    const fragments = proxyFragments(0, data);
    expect(fragments.every((fragment) => fragment.length <= 20)).toBe(true);
    const assembler = new ProxyAssembler();
    const results = fragments.map((fragment) => assembler.push(fragment));
    expect(results.at(-1)).toEqual({ type: 0, data });
    expect(() => new ProxyAssembler().push(fragments[1])).toThrow('Unexpected proxy continuation');
  });
});

describe('actual Amaran packet encoding', () => {
  it('encodes SDK-compatible power and read requests', () => {
    expect(powerPacket(true).toString('hex')).toBe('8d00000000000000018c');
    expect(powerPacket(false).toString('hex')).toBe('8c00000000000000008c');
    expect(readStatePacket().toString('hex')).toBe('0e00000000000000000e');
  });
  it('uses ten-kelvin CCT units and preserves tenth-percent brightness', () => {
    const packet = cctPacket(3200, 10);
    const bits = packet.readBigUInt64LE() | (BigInt(packet[8]) << 64n);
    expect(Number((bits >> 52n) & 1023n)).toBe(320);
    expect(Number((bits >> 62n) & 1023n)).toBe(10);
    expect(packet[4]).toBe(0);
    expect(brightnessPacket(1)[7]).toBe(64);
  });
  it('decodes hardware-captured on/off and CCT replies', () => {
    expect(decodeState(Buffer.from('da010000004001940202', 'hex'))).toMatchObject({
      sleep: false,
      intensity: 10,
      cct: 3200,
      mode: 'cct',
    });
    expect(decodeState(Buffer.from('d9000000004001940202', 'hex'))).toMatchObject({
      sleep: true,
      intensity: 10,
      cct: 3200,
    });
    expect(decodeState(Buffer.from('8d0000000040a1a80202', 'hex'))).toMatchObject({ sleep: true, cct: 6500 });
  });
  it('rejects corrupt replies and nonfinite or out-of-range commands', () => {
    expect(() => decodeState(Buffer.alloc(10, 1))).toThrow('checksum');
    for (const value of [NaN, Infinity, -1, 1001]) expect(() => brightnessPacket(value)).toThrow();
    expect(() => cctPacket(12000, 10)).toThrow();
    expect(() => hsiPacket(361, 100, 10)).toThrow();
  });
  it('encodes neutral G/M as index ten, not the old full-magenta index zero', () => {
    expect(cctPacket(3200, 10, 0).toString('hex')).toBe('59000000004001940282');
    for (const gm of [-100, -30, 0, 30, 100]) {
      const packet = cctPacket(3200, 10, gm);
      expect(Number((packet.readBigUInt64LE() >> 45n) & 127n)).toBe(gm / 10 + 10);
    }
  });
  it.each(Object.entries(EFFECTS))('uses native wire ID for %s and round-trips active parameters', (name, id) => {
    const effect = Object.keys(EFFECTS).find((key) => key === name);
    if (!effect || !Object.hasOwn(EFFECTS, effect)) throw new Error('Unknown effect');
    const options = {
      effect: name as keyof typeof EFFECTS,
      intensity: 20,
      frequency: 1,
      speed: 2,
      trigger: 2 as const,
      cct: 3200,
      gm: 30,
      palette: 0,
    };
    const packet = effectPacket(options);
    expect(packet[8]).toBe(id);
    expect(packet[9]).toBe(0x87);
    expect(decodeState(packet)).toMatchObject({
      mode: 'effect',
      effect: name,
      intensity: 20,
      frequency: 1,
      ...(['lightning', 'faulty-bulb', 'pulsing', 'strobe', 'explosion'].includes(name) ? { trigger: 2 } : {}),
    });
  });
  it.each([2300, 10000])('keeps a Ray 120c native CCT of %iK in every effect', (kelvin) => {
    for (const effect of Object.keys(EFFECTS) as (keyof typeof EFFECTS)[]) {
      const packet = effectPacket({
        effect,
        intensity: 20,
        frequency: 1,
        speed: 2,
        trigger: 1,
        cct: kelvin,
        gm: 0,
        palette: 0,
      });
      const state = decodeState(packet);
      expect(state?.effect).toBe(effect);
      if (state?.cct !== undefined) expect(state.cct).toBe(kelvin);
    }
  });
  it('encodes the separate HSI effect layout without CCT/G/M overlap', () => {
    const packet = effectPacket({
      effect: 'pulsing',
      intensity: 20,
      frequency: 1,
      speed: 2,
      trigger: 2,
      cct: 3200,
      gm: 0,
      palette: 0,
      hue: 120,
      saturation: 90,
    });
    expect(decodeState(packet)).toMatchObject({
      effect: 'pulsing',
      hue: 120,
      sat: 90,
      speed: 2,
      trigger: 2,
      intensity: 20,
      frequency: 1,
    });
    expect(decodeState(packet)?.cct).toBeUndefined();
    expect(decodeState(packet)?.gm).toBeUndefined();
  });
  it('decodes fan telemetry and rejects unknown or inherited-property mode names', () => {
    const packet = Buffer.alloc(10);
    packet[3] = 0x40;
    packet[4] = 4;
    packet[5] = 35;
    packet.writeUInt16LE(1200, 6);
    packet[8] = 1;
    packet[9] = 9;
    packet[0] = packet.subarray(1).reduce((sum, byte) => sum + byte, 0) & 255;
    expect(decodeFan(packet)).toMatchObject({
      mode: 1,
      speed: 1200,
      temperature: 35,
      supported: { smart: true, medium: true },
    });
    expect(fanPacket('smart')[8]).toBe(1);
    expect(fanPacket('medium')[8]).toBe(5);
    for (const mode of ['auto', '__proto__', 'toString', -1, 8, 0.5, NaN]) expect(() => parseFanMode(mode)).toThrow();
  });
  it('encodes all native modes and the SDK manual-RPM field without truncation', () => {
    for (const [name, code] of Object.entries(FAN_MODES)) {
      expect(parseFanMode(` ${name.toUpperCase()} `)).toBe(name);
      expect(parseFanMode(code)).toBe(name);
      expect(parseFanMode(String(code))).toBe(name);
      const packet = fanPacket(parseFanMode(name), name === 'manual' ? 2200 : undefined);
      expect(packet[8]).toBe(code);
      expect(packet[9]).toBe(0x89);
    }
    expect(fanPacket('manual', 2200).toString('hex')).toBe('29000000000098080089');
    expect(fanPacket('off').toString('hex')).toBe('8c000000000000000389');
    expect(fanPacket('manual', 65535).readUInt16LE(6)).toBe(65535);
    for (const rpm of [undefined, -1, 65536, 0.5, NaN, Infinity]) expect(() => fanPacket('manual', rpm)).toThrow();
    expect(() => fanPacket('smart', 0)).toThrow('only valid');
  });
});

describe('persistent mesh sequence identity', () => {
  function directory() {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-sequence-test-'));
    dirs.push(directory);
    atomicJson(path.join(directory, 'sequence.json'), { networkId: 'test', source: 32766, next: 0 });
    return directory;
  }
  it('reserves counters before use and never reuses them after restart', () => {
    const dir = directory();
    const first = new SequenceStore(dir, 'test', 32766);
    expect(first.take()).toBe(0);
    expect(JSON.parse(readFileSync(path.join(dir, 'sequence.json'), 'utf8')).next).toBe(128);
    expect(() => new SequenceStore(dir, 'test', 32766)).toThrow('locked');
    first.close();
    const next = new SequenceStore(dir, 'test', 32766);
    expect(next.take()).toBe(128);
    next.close();
  });
  it('fails closed on identity mismatch, missing state and counter exhaustion', () => {
    const dir = directory();
    expect(() => new SequenceStore(dir, 'other', 32766)).toThrow('identity changed');
    atomicJson(path.join(dir, 'sequence.json'), { networkId: 'test', source: 32766, next: 0x1000000 });
    const exhausted = new SequenceStore(dir, 'test', 32766);
    expect(() => exhausted.take()).toThrow('exhausted');
    exhausted.close();
    rmSync(path.join(dir, 'sequence.json'));
    expect(() => new SequenceStore(dir, 'test', 32766)).toThrow('missing');
  });
  it('rejects overlapping fixture and controller addresses', () => {
    expect(() => MeshConfigSchema.parse({ ...config, source: 7 })).toThrow();
    expect(() => MeshConfigSchema.parse({ ...config, source: 1 })).toThrow();
    expect(() => MeshConfigSchema.parse({ ...config, lights: [config.lights[0], config.lights[0]] })).toThrow();
  });
});

describe('verified command execution', () => {
  it('simulates sub-minimum CCT with HSI and automatically sleeps unsupported fixtures', async () => {
    expect(kelvinToHSI(2500)).toEqual({ hue: 33, saturation: 36 });
    expect(kelvinToHSI(2400)).toEqual({ hue: 33, saturation: 36 });
    expect(kelvinToHSI(2200)).toEqual({ hue: 32, saturation: 47 });
    expect(kelvinToHSI(2000)).toEqual({ hue: 31, saturation: 58 });
    expect(kelvinToHSI(1500)).toEqual({ hue: 30, saturation: 72 });
    expect(kelvinToHSI(1200)).toEqual({ hue: 31, saturation: 84 });
    expect(kelvinToHSI(1000)).toEqual({ hue: 32, saturation: 90 });
    // The Ray 120c has its own camera-matched table.
    expect(kelvinToHSI(1000, 'ray-120c')).toEqual({ hue: 16, saturation: 99 });
    expect(kelvinToHSI(2200, 'ray-120c')).toEqual({ hue: 28, saturation: 89 });
    expect(kelvinToHSI(1000, '150c')).toEqual({ hue: 32, saturation: 90 });
    expect(kelvinToHSI(7500)).toEqual({ hue: 200, saturation: 20 });
    expect(kelvinToHSI(9000)).toEqual({ hue: 210, saturation: 20 });
    expect(kelvinToHSI(12000)).toEqual({ hue: 220, saturation: 20 });
    expect(kelvinToHSI(20000)).toEqual({ hue: 220, saturation: 24 });

    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-automatic-off-'));
    dirs.push(directory);
    const link = fakeLink();
    const desk = link.states.get(6);
    const back = link.states.get(10);
    if (!desk || !back) throw new Error('Missing fixtures');
    desk.sleep = false;
    back.sleep = false;
    const controller = fastController(config, link, new LocalLibrary(directory));

    await expect(controller.automaticCct('desk', { kelvin: 9000, brightness: 100 })).resolves.toMatchObject({
      skipped: false,
      strategy: 'cct',
      state: { sleep: false, mode: 'cct', cct: 6500, intensity: 1000 },
    });
    await expect(controller.automaticCct('desk', { kelvin: 2500, brightness: 5 })).resolves.toMatchObject({
      skipped: false,
      strategy: 'off',
      state: { sleep: true, mode: 'cct', cct: 2700, intensity: 50 },
    });
    expect(link.states.get(6)).toMatchObject({ sleep: true, mode: 'cct', cct: 2700, intensity: 50 });

    // Even if an automatic-off fixture was asleep at a warmer/cooler CCT with 0% brightness, it updates to cct_min.
    const sleepingDesk = link.states.get(6);
    if (!sleepingDesk) throw new Error('Missing desk state');
    sleepingDesk.cct = 4200;
    sleepingDesk.intensity = 0;
    await expect(controller.automaticCct('desk', { kelvin: 1500, brightness: 0 })).resolves.toMatchObject({
      skipped: false,
      strategy: 'off',
      state: { sleep: true, mode: 'cct', cct: 2700, intensity: 0 },
    });
    expect(link.states.get(6)).toMatchObject({ sleep: true, mode: 'cct', cct: 2700, intensity: 0 });
    await expect(controller.automaticCct('back', { kelvin: 2000, brightness: 5 })).resolves.toMatchObject({
      skipped: false,
      strategy: 'hsi',
      state: { sleep: false, mode: 'hsi', hue: 31, sat: 58, intensity: 50 },
    });
    await expect(controller.automaticCct('back', { kelvin: 9000, brightness: 5 })).resolves.toMatchObject({
      skipped: false,
      strategy: 'hsi',
      state: { sleep: false, mode: 'hsi', hue: 210, sat: 20, intensity: 50 },
    });

    const restarted = fastController(config, link, new LocalLibrary(directory));
    await expect(restarted.automaticCct('desk', { kelvin: 3000, brightness: 5 })).resolves.toMatchObject({
      skipped: false,
      strategy: 'cct',
      state: { sleep: false, mode: 'cct', cct: 3000 },
    });

    const manualLink = fakeLink();
    const manualBack = manualLink.states.get(10);
    if (!manualBack) throw new Error('Missing 150c');
    manualBack.sleep = false;
    const manual = fastController(config, manualLink);
    await expect(manual.execute('back', 'simulated-cct', { kelvin: 1500, brightness: 4 })).resolves.toMatchObject({
      sleep: false,
      mode: 'hsi',
      hue: 30,
      sat: 72,
      intensity: 40,
    });
    await expect(manual.execute('back', 'simulated-cct', { kelvin: 20000, brightness: 4 })).resolves.toMatchObject({
      sleep: false,
      mode: 'hsi',
      hue: 220,
      sat: 24,
      intensity: 40,
    });
    expect(manual.overrideStatus(['back']).back).toBeGreaterThan(0);
    await expect(manual.execute('desk', 'simulated-cct', { kelvin: 2000 })).rejects.toThrow(
      'does not support simulated CCT'
    );
  });

  it('persists manual overrides and checks them atomically before automatic CCT', async () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-override-'));
    dirs.push(directory);
    const link = fakeLink();
    const controller = fastController(config, link, new LocalLibrary(directory));
    const results = await Promise.all([
      controller.execute('back', 'hsi', { hue: 120, saturation: 100, brightness: 1 }),
      controller.automaticCct('back', { kelvin: 5600, brightness: 5 }),
    ]);
    expect(results[1]).toMatchObject({ skipped: true, reason: 'manual-override' });
    expect(link.states.get(10)?.mode).toBe('hsi');
    const restarted = fastController(config, link, new LocalLibrary(directory));
    await expect(restarted.automaticCct('back', { kelvin: 5600 })).resolves.toMatchObject({ skipped: true });
    await restarted.override(['back'], 0);
    await expect(restarted.automaticCct('back', { kelvin: 5600 })).resolves.toMatchObject({
      skipped: false,
      state: { cct: 5600 },
    });
    expect(restarted.overrideStatus(['back']).back).toBe(0);
    await restarted.override(['back'], 1);
    const now = Date.now();
    vi.spyOn(Date, 'now').mockReturnValue(now + 61_000);
    expect(restarted.overrideStatus(['back']).back).toBe(0);

    // No-expiry manual override persists across restart and long time advances.
    restarted.setManualOverrideMinutes(null);
    await restarted.execute('back', 'brightness', { value: 20 });
    expect(restarted.overrideStatus(['back']).back).toBe(Number.MAX_SAFE_INTEGER);
    vi.spyOn(Date, 'now').mockReturnValue(now + 30 * 86_400_000);
    expect(restarted.overrideStatus(['back']).back).toBe(Number.MAX_SAFE_INTEGER);
    const reloaded = fastController(config, link, new LocalLibrary(directory));
    expect(reloaded.overrideStatus(['back']).back).toBe(Number.MAX_SAFE_INTEGER);
    await reloaded.override(['back'], 0);
    expect(reloaded.overrideStatus(['back']).back).toBe(0);
  });
  it('skips automatic changes for sleeping, stopped-cooling and thermally protected fixtures', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await expect(controller.automaticCct('desk', { kelvin: 3200 })).resolves.toMatchObject({
      skipped: true,
      reason: 'light-off',
    });
    link.state.sleep = false;
    const fan = link.fans.get(6);
    if (!fan) throw new Error('No fan');
    fan.mode = 3;
    await expect(controller.automaticCct('desk', { kelvin: 3200 })).resolves.toMatchObject({
      skipped: true,
      reason: 'stopped-cooling',
    });
    fan.highTemperature = true;
    await expect(controller.automaticCct('desk', { kelvin: 3200 })).resolves.toMatchObject({
      skipped: true,
      reason: 'thermal-protection',
    });
    expect(link.send).not.toHaveBeenCalled();
  });
  it('captures fan profiles and restores sleeping scenes without flashing their remembered brightness', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    const snapshot = await controller.snapshot();
    expect(snapshot.back.fan).toEqual({ mode: 'smart' });
    await controller.fan('back', 'medium');
    link.send.mockClear();
    await controller.restore(snapshot);
    expect(link.fans.get(10)?.mode).toBe(1);
    const cctWrites = link.send.mock.calls.filter(([, data]) => data[9] === 0x82);
    for (const [, data] of cctWrites)
      expect(Number(((data.readBigUInt64LE() | (BigInt(data[8]) << 64n)) >> 62n) & 1023n)).toBe(0);
    expect(link.state).toMatchObject({ sleep: true, intensity: 10 });
  });
  it('stops effects for a logical group while preserving each fixture previous mode and power', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await controller.execute('back', 'hsi', { hue: 120, saturation: 100, brightness: 1 });
    await controller.execute('desk', 'effect', { name: 'pulsing', brightness: 0 });
    await controller.execute('back', 'effect', { name: 'pulsing', brightness: 0 });
    const restored = await controller.batch(['desk', 'back'], 'effect-stop', {});
    expect(restored.states.desk).toMatchObject({ mode: 'cct', sleep: true, intensity: 10 });
    expect(restored.states.back).toMatchObject({ mode: 'hsi', sleep: false, hue: 120 });
  });
  it('interpolates CCT/tint and shortest-path hue, crossing color modes through zero', () => {
    const from = { ...initial, sleep: false, mode: 'hsi' as const, hue: 350, sat: 100 };
    expect(interpolateState(from, { ...from, hue: 10 }, 0.5)).toMatchObject({ hue: 0 });
    expect(interpolateState({ ...initial, gm: -20 }, { ...initial, cct: 5200, gm: 20 }, 0.5)).toMatchObject({
      cct: 4200,
      gm: 0,
    });
    expect(interpolateState({ ...initial, sleep: false }, from, 0.5).intensity).toBe(0);
  });
  it('transitions steady settings and rejects unsupported target groups before writes', async () => {
    const link = fakeLink();
    link.state.sleep = false;
    const controller = fastController(config, link);
    await expect(controller.transition(['desk', 'back'], 'hsi', { hue: 120, saturation: 100 }, 1)).rejects.toThrow(
      'does not support'
    );
    expect(link.send).not.toHaveBeenCalled();
    await expect(controller.transition(['desk'], 'cct', { kelvin: 4500, brightness: 2 }, 1)).resolves.toMatchObject({
      states: { desk: { cct: 4500, intensity: 20, sleep: false } },
    });
    await expect(controller.transition(['back'], 'hsi', { hue: 120, saturation: 100 }, 1)).resolves.toMatchObject({
      states: { back: { mode: 'hsi', hue: 120, sleep: true } },
    });
  });
  it('cancels a transition without restoring its target or sending later frames', async () => {
    const link = fakeLink();
    const controller = cancellableController(config, link);
    const cancel = new AbortController();
    const operation = controller.transition(['desk'], 'cct', { kelvin: 5600 }, 1, cancel.signal);
    setTimeout(() => cancel.abort(), 5);
    await expect(operation).rejects.toThrow('intermediate settings');
    expect(link.send).not.toHaveBeenCalled();
  });
  it('renames local groups without changing their identity or membership', () => {
    const library = new LocalLibrary();
    const group = library.createGroup('Old');
    library.updateGroup(group.id, 'desk', false);
    expect(library.renameGroup(group.id, 'New')).toEqual({ ...group, name: 'New', members: ['desk'] });
    library.createGroup('Other');
    expect(() => library.renameGroup(group.id, 'OTHER')).toThrow('already exists');
  });
  it('decodes native product/version fields without inventing a semantic firmware version', () => {
    const data = packet(0, (12n << 16n) | (11n << 22n) | (13n << 28n) | (65n << 43n) | (27n << 50n) | (39n << 66n));
    expect(decodeProductInfo(data)).toMatchObject({
      driverHardware: 12,
      controllerSoftware: 11,
      controllerHardware: 13,
      protocolVersion: 39,
      cctMin: 2700,
      cctMax: 6500,
    });
    data[0] ^= 1;
    expect(() => decodeProductInfo(data)).toThrow('checksum');
  });
  it('sends trigger requests once and distinguishes settings verification from an event acknowledgement', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await controller.execute('desk', 'effect', { name: 'lightning', brightness: 0 });
    link.send.mockClear();
    const result = await controller.execute('desk', 'effect-trigger', {});
    expect(result).toMatchObject({
      effect: 'lightning',
      intensity: 0,
      triggerRequest: { sent: true, eventConfirmed: false },
    });
    expect(link.send).toHaveBeenCalledOnce();
    expect(Number((link.send.mock.calls[0][1].readBigUInt64LE() >> 31n) & 3n)).toBe(1);
    const send = link.send.getMockImplementation();
    if (!send) throw new Error('No send');
    link.send.mockImplementation(async (address, data) => {
      await send(address, data);
      link.readState.mockRejectedValue(new Error('lost reply'));
    });
    link.send.mockClear();
    await expect(controller.execute('desk', 'effect-trigger', {})).rejects.toThrow('not retried');
    expect(link.send).toHaveBeenCalledOnce();
  });
  it('reports a common applied value for groups without inventing one for mixed results', () => {
    expect(getAppliedNumber({ states: { desk: { cct: 4500 }, front: { cct: 4500 } } }, 'cct')).toBe(4500);
    expect(getAppliedNumber({ states: { desk: { cct: 4500 }, front: { cct: 3200 } } }, 'cct')).toBeUndefined();
    expect(getAppliedNumber({ intensity: 20 }, 'intensity')).toBe(20);
  });
  it('preserves 150c tint across CCT changes and rejects tint on 200x before any traffic', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await expect(controller.execute('back', 'gm', { value: 32 })).resolves.toMatchObject({
      gm: 30,
      cct: 3200,
      intensity: 10,
    });
    await expect(controller.execute('back', 'cct', { kelvin: 5600 })).resolves.toMatchObject({ gm: 30, cct: 5600 });
    const count = link.send.mock.calls.length;
    await expect(controller.execute('desk', 'gm', { value: 0 })).rejects.toThrow('does not support G/M');
    expect(link.send).toHaveBeenCalledTimes(count);
  });
  it('clamps relative controls and maps named colors through actual HSI', async () => {
    const controller = fastController(config, fakeLink());
    await expect(controller.execute('desk', 'increment-brightness', { delta: -10 })).resolves.toMatchObject({
      intensity: 0,
    });
    await expect(controller.execute('desk', 'increment-cct', { delta: 5000 })).resolves.toMatchObject({ cct: 6500 });
    await expect(controller.execute('back', 'color', { color: '#0f0', brightness: 1 })).resolves.toMatchObject({
      mode: 'hsi',
      hue: 120,
      sat: 100,
    });
    await expect(controller.execute('back', 'gm', { value: 0 })).rejects.toThrow('CCT mode');
  });
  it('prevalidates the whole batch, broadcasts once, and reports actual states', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await expect(controller.batch(['back', 'desk'], 'hsi', { hue: 120, saturation: 100 })).rejects.toThrow(
      'does not support'
    );
    expect(link.send).not.toHaveBeenCalled();
    await expect(controller.batch(['back'], 'brightness', { value: 2 }, true)).rejects.toThrow('whole mesh');
    const result = await controller.batch(['desk', 'back'], 'brightness', { value: 2 }, true);
    expect(result.delivery).toBe('mesh-broadcast');
    expect(link.send).toHaveBeenCalledTimes(1);
    expect(link.send.mock.calls[0][0]).toBe(0xffff);
    expect(Object.values(result.states).map((state) => state.intensity)).toEqual([20, 20]);
  });
  it('rejects unequal broadcast settings before writes and repairs missing batch delivery', async () => {
    const link = fakeLink();
    link.state.intensity = 30;
    const controller = fastController(config, link);
    await expect(controller.batch(['desk', 'back'], 'cct', { kelvin: 3200 }, true)).rejects.toThrow('identical');
    expect(link.send).not.toHaveBeenCalled();
    link.send.mockResolvedValueOnce(undefined);
    await expect(controller.batch(['desk', 'back'], 'brightness', { value: 2 }, true)).resolves.toMatchObject({
      states: { desk: { intensity: 20 }, back: { intensity: 20 } },
    });
    expect(link.send.mock.calls.map(([address]) => address)).toEqual([0xffff, 6, 10]);
  });
  it('enables advertised profiles on both models and refuses unsupported or thermally locked changes', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await expect(controller.fan('back', 'off')).rejects.toThrow('does not advertise');
    await expect(controller.fan('desk', 'max')).rejects.toThrow('does not advertise');
    expect(link.send).not.toHaveBeenCalled();
    await expect(controller.fan('back', ' Medium ')).resolves.toMatchObject({
      mode: 5,
      modeName: 'medium',
      allowedModes: ['smart', 'medium'],
    });
    await expect(controller.fan('desk', 'medium')).resolves.toMatchObject({ mode: 5, speed: 1500 });
    const fan = link.fans.get(6);
    if (!fan) throw new Error('No test fan');
    fan.highTemperature = true;
    await expect(controller.fan('desk', 'medium')).rejects.toThrow('Thermal protection');
    await expect(controller.fan('desk', 'smart')).rejects.toThrow('Thermal protection');
    await expect(controller.fan('desk')).resolves.toMatchObject({ highTemperature: true, allowedModes: [] });
  });
  it('preserves native effect parameters during changes and restores saved steady state after restart', async () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-library-test-'));
    dirs.push(directory);
    const link = fakeLink();
    const controller = fastController(config, link, new LocalLibrary(directory));
    await expect(
      controller.execute('back', 'effect', {
        name: 'pulsing',
        hue: 120,
        saturation: 90,
        frequency: 1,
        speed: 4,
        brightness: 2,
      })
    ).resolves.toMatchObject({ mode: 'effect', hue: 120, sat: 90, speed: 4 });
    await expect(controller.execute('back', 'effect-intensity', { value: 3 })).resolves.toMatchObject({
      hue: 120,
      sat: 90,
      speed: 4,
      intensity: 30,
    });
    await expect(controller.execute('back', 'effect-speed', { value: 7 })).resolves.toMatchObject({
      frequency: 7,
      speed: 4,
    });
    await expect(controller.execute('back', 'effect-animation-speed', { value: 2 })).resolves.toMatchObject({
      frequency: 7,
      speed: 2,
    });
    await controller.execute('back', 'effect', { name: 'fire', brightness: 2, frequency: 1 });
    const writes = link.send.mock.calls.length;
    await expect(controller.execute('back', 'effect-animation-speed', { value: 2 })).rejects.toThrow(
      'no animation speed'
    );
    expect(link.send).toHaveBeenCalledTimes(writes);
    const restarted = fastController(config, link, new LocalLibrary(directory));
    await expect(restarted.execute('back', 'effect-stop', {})).resolves.toMatchObject({
      mode: 'cct',
      cct: 3200,
      gm: 0,
      intensity: 10,
      sleep: true,
    });
    const count = link.send.mock.calls.length;
    await restarted.execute('back', 'effect-stop', {});
    expect(link.send).toHaveBeenCalledTimes(count);
  });
  it('accepts zero RPM as telemetry rather than falsely diagnosing an unverified profile', async () => {
    const link = fakeLink();
    const send = link.send.getMockImplementation();
    if (!send) throw new Error('Missing fake send');
    link.send.mockImplementation(async (address, payload) => {
      await send(address, payload);
      const fan = link.fans.get(address);
      if (fan && payload[9] === 0x89 && payload[8] === 5) fan.speed = 0;
    });
    const controller = fastController(config, link);
    for (const key of ['desk', 'back']) {
      await expect(controller.fan(key, 'medium')).resolves.toMatchObject({
        mode: 5,
        speed: 0,
        rpmStatus: 'zero-reported',
      });
      await expect(controller.fan(key, '5')).resolves.toMatchObject({ mode: 5, speed: 0 });
    }
    expect(link.send.mock.calls.map(([, payload]) => payload[8])).toEqual([5, 5]);
    expect(link.readState).not.toHaveBeenCalled();
  });
  it('supports all eight native modes when the fixture advertises them', async () => {
    const link = fakeLink();
    const fan = link.fans.get(10);
    if (!fan) throw new Error('Missing test fan');
    for (const name of Object.keys(FAN_MODES)) fan.supported[parseFanMode(name)] = true;
    const controller = fastController(config, link);
    expect((await controller.fan('back')).allowedModes).toEqual(Object.keys(FAN_MODES));
    for (const [name, code] of Object.entries(FAN_MODES)) {
      await expect(
        controller.fan('back', code, undefined, name === 'manual' ? 2200 : undefined)
      ).resolves.toMatchObject({ mode: code, modeName: name });
    }
    expect(link.send.mock.calls.every(([, payload]) => payload[9] === 0x89)).toBe(true);
    expect(link.states.get(10)).toMatchObject(initial);
  });
  it('requires explicit manual RPM and refuses stopped cooling while LEDs emit light', async () => {
    const link = fakeLink();
    const fan = link.fans.get(6);
    if (!fan) throw new Error('Missing test fan');
    fan.supported.manual = true;
    fan.supported.off = true;
    link.state.sleep = false;
    const controller = fastController(config, link);
    await expect(controller.fan('desk', 'manual')).rejects.toThrow('explicit RPM');
    await expect(controller.fan('desk', 'smart', undefined, 2200)).rejects.toThrow('only valid');
    await expect(controller.fan('desk', undefined, undefined, 2200)).rejects.toThrow('requires manual');
    await expect(controller.fan('desk', 'off')).rejects.toThrow('stopped cooling');
    await expect(controller.fan('desk', 'manual', undefined, 0)).rejects.toThrow('stopped cooling');
    expect(link.send).not.toHaveBeenCalled();
    link.state.intensity = 0;
    await expect(controller.fan('desk', 'manual', undefined, 0)).resolves.toMatchObject({ mode: 0, speed: 0 });
    await expect(controller.fan('desk', 'off')).resolves.toMatchObject({ mode: 3, speed: 0 });
  });
  it('checks manual RPM as well as mode and restores Smart after a mismatched speed', async () => {
    const link = fakeLink();
    const fan = link.fans.get(10);
    if (!fan) throw new Error('Missing test fan');
    fan.supported.manual = true;
    const send = link.send.getMockImplementation();
    if (!send) throw new Error('Missing test send');
    link.send.mockImplementation(async (address, payload) => {
      await send(address, payload);
      if (payload[8] === 0) fan.speed = 1200;
    });
    await expect(fastController(config, link).fan('back', 'manual', undefined, 2200)).rejects.toThrow(
      'mode/RPM did not verify'
    );
    expect(fan.mode).toBe(1);
    expect(link.send.mock.calls.map(([, payload]) => payload[8])).toEqual([0, 1]);
  });
  it('prevalidates stopped-cooling requests for the entire batch', async () => {
    const link = fakeLink();
    for (const fan of link.fans.values()) fan.supported.off = true;
    const back = link.states.get(10);
    if (!back) throw new Error('Missing test state');
    back.sleep = false;
    await expect(fastController(config, link).fans(['desk', 'back'], 'off')).rejects.toThrow('stopped cooling');
    expect(link.send).not.toHaveBeenCalled();
  });
  it('prevalidates every fan target before writes and reports partial delivery explicitly', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    const back = link.fans.get(10);
    if (!back) throw new Error('Missing test fan');
    back.supported.medium = false;
    await expect(controller.fans(['desk', 'back'], 'medium')).rejects.toThrow('does not advertise');
    expect(link.send).not.toHaveBeenCalled();
    back.supported.medium = true;
    back.highTemperature = true;
    await expect(controller.fans(['desk', 'back'], 'medium')).rejects.toThrow('Thermal protection');
    expect(link.send).not.toHaveBeenCalled();
    back.highTemperature = false;
    const send = link.send.getMockImplementation();
    if (!send) throw new Error('Missing test send');
    link.send.mockImplementation(async (address, payload) => {
      if (address === 10) throw new Error('write failed');
      await send(address, payload);
    });
    await expect(controller.fans(['desk', 'back'], 'medium')).rejects.toThrow('verified targets: desk');
    expect(link.fans.get(6)?.mode).toBe(5);
    expect(back.mode).toBe(1);
  });
  it('stops on a thermal trip without trying to restart the fan or lamp', async () => {
    const link = fakeLink();
    const send = link.send.getMockImplementation();
    if (!send) throw new Error('Missing test send');
    link.send.mockImplementation(async (address, payload) => {
      await send(address, payload);
      const fan = link.fans.get(address);
      if (fan) fan.highTemperature = true;
    });
    await expect(fastController(config, link).fan('back', 'medium')).rejects.toThrow('Thermal protection');
    expect(link.send.mock.calls.map(([, payload]) => payload[9])).toEqual([0x89]);
  });
  it('recovers genuine mode mismatches to Smart without substituting success', async () => {
    const link = fakeLink();
    const send = link.send.getMockImplementation();
    if (!send) throw new Error('Missing test send');
    link.send.mockImplementation(async (address, payload) => {
      await send(address, payload);
      const fan = link.fans.get(address);
      if (fan && payload[8] === 5) fan.mode = 4;
    });
    await expect(fastController(config, link).fan('desk', 'medium')).rejects.toThrow(
      'Smart automatic cooling is confirmed'
    );
    expect(link.fans.get(6)?.mode).toBe(1);
    expect(link.send.mock.calls.map(([, payload]) => payload[8])).toEqual([5, 1]);
  });
  it('does not run Smart recovery if a subsequent read discovers thermal protection', async () => {
    const link = fakeLink();
    const fan = link.fans.get(6);
    if (!fan) throw new Error('Missing test fan');
    link.send.mockImplementation(async () => {
      fan.mode = 4;
    });
    let reads = 0;
    // 1 pre-read + 5 verification reads = 6; the 7th read is the recovery probe before Smart recovery.
    link.readFan.mockImplementation(async () => ({ ...fan, highTemperature: ++reads >= 7 }));
    await expect(fastController(config, link).fan('desk', 'medium')).rejects.toThrow('Thermal protection');
    expect(link.send).toHaveBeenCalledOnce();
  });
  it('retries fan reads and rejects cancelled or empty operations before mutation', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    link.readFan.mockRejectedValueOnce(new Error('disconnected'));
    await expect(controller.fan('back')).resolves.toMatchObject({ mode: 1, rpmStatus: 'rotation-reported' });
    expect(link.connect).not.toHaveBeenCalled();
    await expect(controller.fans([], 'medium')).rejects.toThrow('nonempty');
    await expect(controller.fans(['back', 'back'], 'medium')).rejects.toThrow('unique');
    const cancel = new AbortController();
    cancel.abort();
    await expect(controller.fans(['back'], 'medium', cancel.signal)).rejects.toThrow();
    expect(link.send).not.toHaveBeenCalled();
  });
  it('reports failed cooling recovery without touching power or intensity', async () => {
    const link = fakeLink();
    const fan = link.fans.get(6);
    if (!fan) throw new Error('Missing test fan');
    link.send.mockImplementation(async () => {
      fan.mode = 4;
    });
    await expect(fastController(config, link).fan('desk', 'medium')).rejects.toThrow('recovery could not be verified');
    expect(link.send.mock.calls.map(([, payload]) => payload[9])).toEqual([0x89, 0x89]);
  });
  it('cancels remaining fan targets and only performs safe recovery after an in-flight write', async () => {
    const link = fakeLink();
    const send = link.send.getMockImplementation();
    if (!send) throw new Error('Missing test send');
    const cancel = new AbortController();
    link.send.mockImplementation(async (address, payload) => {
      await send(address, payload);
      if (payload[8] === 5) cancel.abort();
    });
    await expect(fastController(config, link).fans(['desk', 'back'], 'medium', cancel.signal)).rejects.toThrow(
      'Fan batch stopped'
    );
    expect(link.send.mock.calls.map(([address, payload]) => [address, payload[8]])).toEqual([
      [6, 5],
      [6, 1],
    ]);
    expect(link.fans.get(10)?.mode).toBe(1);
  });
  it('rejects malformed fan telemetry instead of replacing it with zero RPM', async () => {
    const link = fakeLink();
    const fan = link.fans.get(10);
    if (!fan) throw new Error('Missing test fan');
    link.readFan.mockResolvedValue({ ...fan, speed: -1 });
    await expect(fastController(config, link).fan('back', 'medium')).rejects.toThrow();
    expect(link.send).not.toHaveBeenCalled();
  });
  it('rejects unsupported effect variants and meaningless parameters before traffic', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    for (const args of [
      { name: 'strobe' },
      { name: 'fire', kelvin: 3200 },
      { name: 'fire', speed: 2 },
      { name: 'pulsing', hue: 120, saturation: 100, gm: 0 },
    ]) {
      await expect(controller.execute('back', 'effect', args)).rejects.toThrow();
    }
    expect(link.send).not.toHaveBeenCalled();
  });
  it('fades at bounded cadence, preserves power, and cancels before more writes', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await expect(controller.fade(['desk', 'back'], 2, 0.5)).resolves.toMatchObject({
      states: { desk: { intensity: 20, sleep: true }, back: { intensity: 20, sleep: true } },
    });
    const cancel = new AbortController();
    const operation = cancellableController(config, link).fade(['desk'], 5, 1, cancel.signal);
    setTimeout(() => cancel.abort(), 5);
    await expect(operation).rejects.toThrow('intermediate brightness');
    expect(link.state.intensity).toBe(20);
    expect(link.send).toHaveBeenCalledTimes(2);
  });
  it('persists local libraries and rejects incompatible preset recalls before changing any fixture', async () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-library-test-'));
    dirs.push(directory);
    const library = new LocalLibrary(directory);
    const group = library.createGroup('Work');
    library.updateGroup(group.id, 'desk', false);
    library.save('scenes', 'Evening', { desk: initial, back: initial });
    const loaded = new LocalLibrary(directory);
    expect(loaded.group('work').members).toEqual(['desk']);
    expect(loaded.find('scenes', 'evening').states.back.gm).toBe(0);
    expect(() => loaded.save('presets', 'Bad', { desk: initial, back: initial })).toThrow('exactly one');
    const link = fakeLink();
    const controller = fastController(config, link);
    await expect(
      controller.restore({ back: initial, desk: { ...initial, mode: 'hsi', hue: 120, sat: 100 } })
    ).rejects.toThrow('does not support');
    await expect(controller.restore({ desk: { ...initial, gm: 30 } })).rejects.toThrow('non-neutral G/M');
    expect(link.send).not.toHaveBeenCalled();
    expect((await controller.snapshot()).desk.gm).toBeUndefined();
    loaded.delete('scenes', 'Evening');
    expect(new LocalLibrary(directory).list('scenes')).toEqual([]);
  });
  it('validates model capabilities before sending anything', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    expect(capabilities(config.lights[0])).toMatchObject({ hsi_support: false, cct_min: 2700, cct_max: 6500 });
    await expect(controller.execute('desk', 'hsi', { hue: 0, saturation: 100, brightness: 1 })).rejects.toThrow(
      'does not support'
    );
    await expect(controller.execute('desk', 'cct', { kelvin: 7500 })).rejects.toThrow('6500');
    expect(() => validateAction(config.lights[0], 'cct', { kelvin: 3200, gm: 50 })).toThrow('does not support G/M');
    expect(link.send).not.toHaveBeenCalled();
    expect(link.readState).not.toHaveBeenCalled();
  });
  it('accepts the Ray 120c as a colour fixture with its wider native range', () => {
    const ray = { key: 'ray', name: 'Ray 120c', mac: '', address: 12, model: 'ray-120c' as const };
    expect(MeshConfigSchema.parse({ ...config, lights: [...config.lights, ray] }).lights.at(-1)?.model).toBe(
      'ray-120c'
    );
    expect(capabilities(ray)).toMatchObject({ hsi_support: true, gm_support: true, cct_min: 2300, cct_max: 10000 });
    expect(() => validateAction(ray, 'cct', { kelvin: 10000, gm: 20 })).not.toThrow();
    expect(() => validateAction(ray, 'cct', { kelvin: 2200 })).toThrow('2300');
  });
  it('preserves actual brightness when CCT omits brightness', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await expect(controller.execute('desk', 'cct', { kelvin: 5600 })).resolves.toMatchObject({
      intensity: 10,
      sleep: false,
      cct: 5600,
    });
    expect(link.readState).toHaveBeenCalledTimes(2);
  });
  it('quantizes fractional requests to the fixtures whole-percent dimming resolution', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await expect(controller.execute('desk', 'brightness', { value: 1.2 })).resolves.toMatchObject({ intensity: 10 });
    await expect(controller.execute('back', 'cct', { kelvin: 4542, brightness: 1.8 })).resolves.toMatchObject({
      intensity: 20,
      cct: 4500,
    });
  });
  it('serializes concurrent commands and toggles against fresh state', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    const results = await Promise.all([
      controller.execute('desk', 'toggle', {}),
      controller.execute('desk', 'toggle', {}),
    ]);
    expect(results.map((state) => state.sleep)).toEqual([false, true]);
  });
  it('retries the current proxy before reconnecting after failed state reads', async () => {
    const link = fakeLink();
    vi.mocked(link.readState).mockRejectedValueOnce(new Error('disconnected'));
    await expect(fastController(config, link).execute('desk', 'state', {})).resolves.toMatchObject({
      ...initial,
      observedAt: expect.any(String),
    });
    expect(link.connect).not.toHaveBeenCalled();

    vi.mocked(link.readState)
      .mockRejectedValueOnce(new Error('disconnected'))
      .mockRejectedValueOnce(new Error('still disconnected'));
    await expect(fastController(config, link).execute('desk', 'state', {})).resolves.toMatchObject({
      ...initial,
      observedAt: expect.any(String),
    });
    expect(link.connect).toHaveBeenCalledOnce();
  });
  it('keeps a proxy that relays for other fixtures when one fixture is silent', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await controller.execute('back', 'state', {});
    const answer = vi.mocked(link.readState).getMockImplementation() as
      | ((address: number) => ReturnType<typeof link.readState>)
      | undefined;
    // The desk is switched off at the wall.
    vi.mocked(link.readState).mockImplementation(async (address: number) => {
      if (address === 6) throw new Error('BLE access response timed out');
      if (!answer) throw new Error('No readState implementation');
      return answer(address);
    });
    await expect(controller.execute('desk', 'state', {})).rejects.toThrow('timed out');
    expect(link.disconnect).not.toHaveBeenCalled();
    expect(link.connect).not.toHaveBeenCalled();
    await expect(controller.execute('back', 'on', {})).resolves.toMatchObject({ sleep: false });
  });
  it('gives up on a command whose readback goes silent without reconnecting a proven proxy', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await controller.execute('back', 'state', {});
    const answer = vi.mocked(link.readState).getMockImplementation() as
      | ((address: number) => ReturnType<typeof link.readState>)
      | undefined;
    const send = vi.mocked(link.send).getMockImplementation() as
      | ((address: number, payload: Uint8Array) => ReturnType<typeof link.send>)
      | undefined;
    let silent = false;
    vi.mocked(link.send).mockImplementation(async (address, payload) => {
      await send?.(address, payload);
      if (address === 6) silent = true;
    });
    vi.mocked(link.readState).mockImplementation(async (address: number) => {
      if (address === 6 && silent) throw new Error('BLE access response timed out');
      if (!answer) throw new Error('No readState implementation');
      return answer(address);
    });
    await expect(controller.execute('desk', 'on', {})).rejects.toThrow('Unable to verify 200x desk');
    expect(link.send).toHaveBeenCalledTimes(2);
    expect(link.disconnect).not.toHaveBeenCalled();
  });
  it('reads fixtures that answered first in snapshots and keeps the requested order', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await controller.execute('back', 'state', {});
    vi.mocked(link.readState).mockClear();
    const states = await controller.snapshot(['desk', 'back'], false);
    expect(vi.mocked(link.readState).mock.calls.map(([address]) => address)).toEqual([10, 6]);
    expect(Object.keys(states)).toEqual(['desk', 'back']);
  });
  it('gives a cooling fixture a single read attempt', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await controller.execute('back', 'state', {});
    const answer = vi.mocked(link.readState).getMockImplementation() as
      | ((address: number) => ReturnType<typeof link.readState>)
      | undefined;
    vi.mocked(link.readState).mockImplementation(async (address: number) => {
      if (address === 6) throw new Error('BLE access response timed out');
      if (!answer) throw new Error('No readState implementation');
      return answer(address);
    });
    await expect(controller.execute('desk', 'state', {})).rejects.toThrow('timed out');
    const reads = vi.mocked(link.readState).mock.calls.length;
    await expect(controller.execute('desk', 'state', {})).rejects.toThrow('timed out');
    expect(vi.mocked(link.readState).mock.calls.length).toBe(reads + 1);
  });
  it('does not let replies through an earlier connection vouch for a new one', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    await controller.execute('back', 'state', {});
    link.ready = false;
    vi.mocked(link.readState).mockRejectedValue(new Error('BLE access response timed out'));
    await expect(controller.execute('desk', 'state', {})).rejects.toThrow('timed out');
    expect(link.disconnect).toHaveBeenCalledOnce();
  });
  it('lets a silent fixture force at most one reconnect per cooldown', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    vi.mocked(link.readState).mockRejectedValue(new Error('BLE access response timed out'));
    await expect(controller.execute('desk', 'state', {})).rejects.toThrow('timed out');
    expect(link.disconnect).toHaveBeenCalledOnce();
    for (let i = 0; i < 3; i++) await expect(controller.execute('desk', 'state', {})).rejects.toThrow('timed out');
    expect(link.disconnect).toHaveBeenCalledOnce();
  });
  it('lets silent fixtures force at most one reconnect a minute between them', async () => {
    const link = fakeLink();
    const controller = fastController(config, link);
    vi.mocked(link.readState).mockRejectedValue(new Error('BLE access response timed out'));
    await expect(controller.execute('desk', 'state', {})).rejects.toThrow('timed out');
    await expect(controller.execute('back', 'state', {})).rejects.toThrow('timed out');
    expect(link.disconnect).toHaveBeenCalledOnce();
  });
  it('never reports success when writes do not change the actual fixture', async () => {
    const link = fakeLink();
    vi.mocked(link.send).mockResolvedValue(undefined);
    await expect(fastController(config, link).execute('desk', 'on', {})).rejects.toThrow('Unable to verify');
    expect(link.send).toHaveBeenCalledTimes(3);
  });
  it('does not apply requests cancelled before execution', async () => {
    const link = fakeLink();
    const cancel = new AbortController();
    cancel.abort();
    await expect(fastController(config, link).execute('desk', 'on', {}, cancel.signal)).rejects.toThrow();
    expect(link.send).not.toHaveBeenCalled();
  });
  it('does not replay queued manual commands after a failed connection and accepts fresh work on restoration', async () => {
    const link = fakeLink();
    link.ready = false;
    link.connect.mockRejectedValueOnce(new Error('No powered proxy'));
    const controller = fastController(config, link);
    const results = await Promise.allSettled([
      controller.execute('desk', 'state', {}),
      controller.execute('desk', 'on', {}),
    ]);
    expect(results.every((result) => result.status === 'rejected')).toBe(true);
    expect(link.connect).toHaveBeenCalledOnce();
    expect(link.send).not.toHaveBeenCalled();
    await expect(controller.execute('desk', 'on', {})).resolves.toMatchObject({ sleep: false });
    expect(link.send).toHaveBeenCalledOnce();
  });
  it('rejects requests promptly during offline backoff instead of filling the command queue', async () => {
    const link = Object.assign(fakeLink(), {
      connectionStatus: {
        state: 'offline' as const,
        nextRetryAt: Date.now() + 30_000,
        lastError: 'No powered proxy',
        resetRequired: false,
      },
    });
    link.ready = false;
    const controller = fastController(config, link);
    const results = await Promise.allSettled(Array.from({ length: 32 }, () => controller.execute('desk', 'on', {})));
    for (const result of results) {
      expect(result.status).toBe('rejected');
      if (result.status === 'rejected') expect(result.reason).toBeInstanceOf(BleUnavailableError);
    }
    expect(link.connect).not.toHaveBeenCalled();
    expect(link.send).not.toHaveBeenCalled();
  });
  it('coalesces blocked dashboard polls while serving the page and health independently, then recovers fresh readback', async () => {
    const link = fakeLink();
    link.ready = false;
    let restore: () => void = () => {
      throw new Error('Connection not started');
    };
    link.connect.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          restore = () => {
            link.ready = true;
            resolve();
          };
        })
    );
    const controller = fastController(config, link);
    const server = createBleServer(controller, undefined, { dashboardReadbackTimeoutMs: 50 });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing server address');
    const url = `http://127.0.0.1:${address.port}`;
    try {
      const polls = Array.from({ length: 8 }, () => fetch(`${url}/dashboard/status`));
      await vi.waitFor(() => expect(link.connect).toHaveBeenCalledOnce());
      const start = Date.now();
      const staticResponses = await Promise.all(
        ['/dashboard', '/dashboard.js', '/dashboard.css', '/health', '/dashboard/settings'].map((route) =>
          fetch(url + route)
        )
      );
      expect(Date.now() - start).toBeLessThan(1000);
      expect(staticResponses.every((response) => response.status === 200)).toBe(true);
      expect(await staticResponses[3].json()).toMatchObject({ connected: false });
      const responses = await Promise.all(polls);
      expect(responses.every((response) => response.status === 503)).toBe(true);
      expect(link.connect).toHaveBeenCalledOnce();
      restore();
      await vi.waitFor(() => expect(link.readFan).toHaveBeenCalledTimes(2));
      const live = await (await fetch(`${url}/dashboard/status`)).json();
      expect(live).toMatchObject({ verified: true, result: { connected: true, lighting: { desk: {}, back: {} } } });
    } finally {
      restore();
      await controller.stop();
      await new Promise<void>((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())));
    }
  });
  it('reconnects and refreshes the dashboard after power returns without a browser or control commands', async () => {
    vi.useFakeTimers();
    const link = fakeLink();
    link.ready = false;
    link.connect.mockRejectedValueOnce(new BleUnavailableError('No powered proxy'));
    const controller = fastController(config, link);
    const dashboard = new DashboardStore();
    const server = createBleServer(controller, undefined, { dashboard, monitor: true });
    try {
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
      await vi.advanceTimersByTimeAsync(0);
      expect(dashboard.getStatus()).toBeUndefined();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(dashboard.getStatus()).toMatchObject({ connected: true, lighting: { desk: {}, back: {} } });
      expect(link.connect).toHaveBeenCalledTimes(2);
      expect(link.send).not.toHaveBeenCalled();
    } finally {
      server.stopMonitoring();
      await controller.stop();
      await new Promise<void>((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())));
      vi.useRealTimers();
    }
  });
  it('serves truthful state and model capabilities through the existing CLI client', async () => {
    const link = fakeLink();
    const circadianStatus = {
      generatedAt: '2026-09-13T22:30:00.000Z',
      service: {
        runner: 'service' as const,
        installed: true,
        loaded: true,
        active: true,
        healthy: true,
        intervalSeconds: 60,
        curve: 'cie-daylight',
        weatherConfigured: false,
        lastRunAt: '2026-09-13T22:29:38.000Z',
        lastTarget: { cct: 6002, intensity: 25 },
      },
      settings: {
        enabled: true,
        intervalSeconds: 60,
        curve: 'cie-daylight',
        weather: false,
        cctMin: 1700,
        cctMax: 6500,
        extendCctBelowNative: true,
        extendCctAboveNative: true,
        intensityMin: 5,
        intensityMax: 25,
        circadianMaxByLight: {},
        manualOverrideMinutes: 30,
      },
      current: {
        time: '2026-09-13T22:30:00.000Z',
        cct: 6000,
        intensity: 25,
        curve: 'cie-daylight',
        weatherActive: false,
        weatherSource: 'none',
      },
      schedule: {
        date: '2026-09-13',
        timeZone: 'America/Los_Angeles',
        intervalMinutes: 15,
        intensityLimit: 25,
        points: [
          {
            time: '2026-09-13T07:00:00.000Z',
            cct: 2000,
            intensity: 5,
            appliedIntensity: 5,
            sunlightLux: 0,
            systemCapacityLux: 9500,
          },
          {
            time: '2026-09-14T07:00:00.000Z',
            cct: 2000,
            intensity: 5,
            appliedIntensity: 5,
            sunlightLux: 0,
            systemCapacityLux: 9500,
          },
        ],
      },
    } satisfies CircadianDashboardStatus;
    const updateCircadianSettings = vi.fn(async () => circadianStatus);
    const server = createBleServer(fastController(config, link), undefined, {
      circadianStatus: async () => circadianStatus,
      updateCircadianSettings,
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing server address');
    try {
      const url = `http://127.0.0.1:${address.port}`;
      const client = await BleHttpController.connect(url);
      await expect(commandCallbackResult((callback) => client.saveScene('Baseline', callback))).resolves.toMatchObject({
        data: { name: 'Baseline', states: { back: { gm: 0 } } },
      });
      await commandCallbackResult((callback) => client.createGroup('Work', callback));
      await commandCallbackResult((callback) => client.addToGroup('Work', 'desk', callback));
      const withGroups = await BleHttpController.connect(url);
      expect(getLightDevices(withGroups.getDevices())).toHaveLength(2);
      const group = withGroups.getDevices().find((device) => device.device_type === 'ble-group');
      if (!group?.node_id) throw new Error('Missing logical group');
      await commandCallbackResult((callback) => withGroups.setIntensity(group.node_id as string, 20, callback));
      expect(link.state.intensity).toBe(20);
      expect(link.states.get(10)?.intensity).toBe(10);
      await expect(
        commandCallbackResult((callback) => withGroups.getNodeConfig(group.node_id as string, callback))
      ).resolves.toMatchObject({
        data: { work_mode: 'group', member_states: { desk: { intensity: 20, cct: 3200 } } },
      });
      await commandCallbackResult((callback) => client.recallScene('Baseline', callback));
      expect(link.state.intensity).toBe(10);
      await expect(
        commandCallbackResult((callback) => client.setHSI('back', 120, 100, 10, 3200, 0, callback))
      ).rejects.toThrow('basic HSI');
      await expect(commandCallbackResult((callback) => client.getFanInfo('back', callback))).resolves.toMatchObject({
        mode: 1,
        temperature: 35,
      });
      await expect(
        commandCallbackResult((callback) => withGroups.fanStates([group.node_id as string, 'desk'], 'medium', callback))
      ).resolves.toMatchObject({
        states: { desk: { mode: 5, modeName: 'medium' } },
      });
      expect(link.fans.get(10)?.mode).toBe(1);
      await expect(
        commandCallbackResult((callback) => withGroups.getFanInfo(group.node_id as string, callback))
      ).resolves.toMatchObject({ states: { desk: { mode: 5 } } });
      await expect(
        commandCallbackResult((callback) => withGroups.setFanMode(group.node_id as string, 1, callback))
      ).resolves.toMatchObject({ states: { desk: { mode: 1 } } });
      await expect(
        commandCallbackResult((callback) => withGroups.getFanSpeed(group.node_id as string, callback))
      ).rejects.toThrow('separate fan states');
      const fanProgram = new Command();
      registerFan(fanProgram, {
        createController: async () => withGroups,
        findDevice: (controller, query) => controller.getDevices().find((device) => device.node_id === query) ?? null,
        asyncCommand: (fn) => fn,
      });
      const fanOutput = vi.spyOn(console, 'log').mockImplementation(() => undefined);
      await fanProgram.parseAsync(['node', 'test', 'fan', 'mode', 'all', 'medium', '--backend', 'ble', '--json']);
      const fanJson = JSON.parse(String(fanOutput.mock.calls.at(-1)?.[0]));
      expect(fanJson.states).toMatchObject({ desk: { mode: 5 }, back: { mode: 5 } });
      await fanProgram.parseAsync(['node', 'test', 'fan', 'info', '--backend', 'ble', '--json']);
      expect(JSON.parse(String(fanOutput.mock.calls.at(-1)?.[0])).states.back.allowedModes).toEqual([
        'smart',
        'medium',
      ]);
      fanOutput.mockRestore();
      const allFans = await (await fetch(`${url}/fans`)).json();
      expect(allFans).toMatchObject({
        ok: true,
        verified: true,
        result: { states: { desk: { mode: 5 }, back: { mode: 5 } } },
      });
      const groupFans = await (await fetch(`${url}/lights/${encodeURIComponent(group.node_id)}/fan`)).json();
      expect(Object.keys(groupFans.result.states)).toEqual(['desk']);
      const badFans = await fetch(`${url}/fans`, { method: 'POST', body: JSON.stringify({ targets: [] }) });
      expect(badFans.status).toBe(400);
      const data = await new Promise((resolve, reject) =>
        client.getNodeConfig('desk', (ok, message, result) => (ok ? resolve(result) : reject(new Error(message))))
      );
      expect(data).toMatchObject({ data: { sleep: true, intensity: 10, cct: 3200, hsi_support: false } });
      await new Promise<void>((resolve, reject) =>
        client.setCCT('desk', 5600, undefined, (ok, message) => (ok ? resolve() : reject(new Error(message))))
      );
      expect(link.state).toMatchObject({ cct: 5600, intensity: 10, sleep: false });
      const bad = await fetch(`${url}/lights/desk/hsi`, {
        method: 'POST',
        body: JSON.stringify({ hue: 0, saturation: 100, brightness: 1 }),
      });
      expect(bad.status).toBe(400);
      expect(await bad.json()).toMatchObject({ ok: false });
      expect((await fetch(url, { headers: { origin: 'https://example.com' } })).status).toBe(403);
      const dashboard = await fetch(`${url}/dashboard`);
      expect(dashboard.headers.get('content-security-policy')).toContain("default-src 'self'");
      const dashboardMarkup = (await dashboard.text()).toLowerCase();
      expect(dashboardMarkup).toContain('direct bluetooth mesh');
      expect(dashboardMarkup).toContain('circadian service');
      expect(dashboardMarkup).toContain('hover or slide over the graph');
      expect(dashboardMarkup).toContain('href="/favicon.svg"');
      const favicon = await fetch(`${url}/favicon.svg`);
      expect(favicon.headers.get('content-type')).toContain('image/svg+xml');
      expect(await favicon.text()).toContain('<svg');
      expect(
        (
          await fetch(`${url}/dashboard/settings`, {
            method: 'POST',
            headers: { origin: url },
            body: JSON.stringify({ title: 'Studio lights' }),
          })
        ).status
      ).toBe(200);
      const dashboardStatus = await (await fetch(`${url}/dashboard/status`)).json();
      expect(dashboardStatus).toMatchObject({
        ok: true,
        verified: true,
        result: { connected: true, lighting: { desk: {}, back: {} }, fans: { desk: {}, back: {} } },
      });
      expect(await (await fetch(`${url}/dashboard/status-cache`)).json()).toMatchObject({
        ok: true,
        result: dashboardStatus.result,
      });
      const circadianStatus = await (await fetch(`${url}/dashboard/circadian`)).json();
      expect(circadianStatus).toMatchObject({
        ok: true,
        result: {
          service: { active: true, lastTarget: { cct: 6002, intensity: 25 } },
          current: { weatherActive: false },
          schedule: { intervalMinutes: 15, intensityLimit: 25 },
        },
      });
      expect(circadianStatus.result.schedule.points[0]).toMatchObject({
        sunlightLux: 0,
        systemCapacityLux: 9500,
      });
      const updatedCircadianStatus = await (
        await fetch(`${url}/dashboard/circadian/settings`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ curve: 'physics', weather: true }),
        })
      ).json();
      expect(updatedCircadianStatus).toMatchObject({ ok: true, result: { settings: { curve: 'cie-daylight' } } });
      expect(updateCircadianSettings).toHaveBeenCalledWith({ curve: 'physics', weather: true });
      const program = new Command();
      registerCct(program, {
        createController: async () => client,
        findDevice: (controller, query) => controller.getDevices().find((device) => device.node_id === query) ?? null,
        asyncCommand: (fn) => fn,
      });
      const previousExit = process.exitCode;
      try {
        await program.parseAsync(['node', 'test', 'cct', '7500', '--backend', 'ble']);
        expect(process.exitCode).toBe(1);
      } finally {
        process.exitCode = previousExit;
      }
      const output = vi.spyOn(console, 'log').mockImplementation(() => undefined);
      await program.parseAsync(['node', 'test', 'cct', '4542', 'desk', '--backend', 'ble']);
      expect(output).toHaveBeenCalledWith(expect.stringContaining('4500K (rounded from 4542K)'));
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
  it('wires extended modes and manual RPM through fixture/group/all APIs and the CLI', async () => {
    const link = fakeLink();
    for (const fan of link.fans.values())
      for (const name of Object.keys(FAN_MODES)) fan.supported[parseFanMode(name)] = true;
    const library = new LocalLibrary();
    const group = library.createGroup('Fans');
    for (const key of ['desk', 'back']) library.updateGroup(group.id, key, false);
    const server = createBleServer(fastController(config, link), library);
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing server address');
    try {
      const url = `http://127.0.0.1:${address.port}`;
      const client = await BleHttpController.connect(url);
      await commandCallbackResult((callback) => client.fanStates([group.id], 'silent', callback));
      await expect(
        commandCallbackResult((callback) => client.setFanSpeed('back', 2200, callback))
      ).resolves.toMatchObject({ states: { back: { mode: 0, speed: 2200 } } });
      const posted = await fetch(`${url}/lights/desk/fan`, {
        method: 'POST',
        body: JSON.stringify({ mode: 0, rpm: 1800 }),
      });
      expect(await posted.json()).toMatchObject({ ok: true, verified: true, result: { mode: 0, speed: 1800 } });
      const program = new Command();
      registerFan(program, {
        createController: async () => client,
        findDevice: (controller, key) => controller.getDevices().find((device) => device.node_id === key) ?? null,
        asyncCommand: (fn) => fn,
      });
      const output = vi.spyOn(console, 'log').mockImplementation(() => undefined);
      await program.parseAsync([
        'node',
        'test',
        'fan',
        'mode',
        group.id,
        'manual',
        '--rpm',
        '2200',
        '--json',
        '--backend',
        'ble',
      ]);
      expect(JSON.parse(String(output.mock.calls.at(-1)?.[0])).states).toMatchObject({
        desk: { mode: 0, speed: 2200 },
        back: { mode: 0, speed: 2200 },
      });
      await program.parseAsync(['node', 'test', 'fan', 'speed', 'all', '2400', '--json', '--backend', 'ble']);
      expect(JSON.parse(String(output.mock.calls.at(-1)?.[0])).states).toMatchObject({
        desk: { mode: 0, speed: 2400 },
        back: { mode: 0, speed: 2400 },
      });
      await expect(
        program.parseAsync(['node', 'test', 'fan', 'mode', 'back', 'manual', '--backend', 'ble'])
      ).rejects.toThrow('explicit RPM');
      expect(link.send.mock.calls.every(([, payload]) => payload[9] === 0x89)).toBe(true);
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
  it('exposes overrides, product reads and persistent library updates through the client', async () => {
    const link = fakeLink();
    Object.assign(link, {
      readProductInfo: vi.fn(async () => ({
        driverSoftware: 0,
        driverHardware: 12,
        controllerSoftware: 11,
        controllerHardware: 13,
        cctMin: 2700,
        cctMax: 6500,
        protocolVersion: 39,
        effects: { manual: true, music: true, picker: true, program: true, touchbar: true },
      })),
    });
    const library = new LocalLibrary();
    const server = createBleServer(fastController(config, link, library), library);
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('No test address');
    try {
      const client = await BleHttpController.connect(`http://127.0.0.1:${address.port}`);
      await expect(commandCallbackResult((cb) => client.getProductInfo('desk', cb))).resolves.toMatchObject({
        data: { controllerSoftware: 11, protocolVersion: 39 },
      });
      await commandCallbackResult((cb) => client.setCCT('back', 3200, 10, cb));
      await expect(commandCallbackResult((cb) => client.setAutomaticCCT('back', 5600, 10, cb))).resolves.toMatchObject({
        skipped: true,
      });
      await commandCallbackResult((cb) => client.overrides(['back'], 0, cb));
      await expect(commandCallbackResult((cb) => client.setAutomaticCCT('back', 5600, 10, cb))).resolves.toMatchObject({
        skipped: false,
      });
      await commandCallbackResult((cb) => client.createGroup('Before', cb));
      await commandCallbackResult((cb) => client.addToGroup('Before', 'back', cb));
      await commandCallbackResult((cb) => client.renameGroup('Before', 'After', cb));
      expect(library.group('After').members).toEqual(['back']);
      await commandCallbackResult((cb) => client.saveSaved('scenes', 'Back only', [library.group('After').id], cb));
      expect(Object.keys(library.find('scenes', 'Back only').states)).toEqual(['back']);
      await commandCallbackResult((cb) => client.replaceSaved('scenes', 'Back only', 'All now', 'all', cb));
      expect(Object.keys(library.find('scenes', 'All now').states)).toEqual(['desk', 'back']);
      await commandCallbackResult((cb) => client.savePreset('back', 'Old preset', cb));
      await commandCallbackResult((cb) => client.updateSaved('presets', 'Old preset', 'New preset', cb));
      expect(library.find('presets', 'New preset').states.back.fan).toEqual({ mode: 'smart' });
      await commandCallbackResult((cb) => client.saveQuickshot('Old quickshot', cb));
      await commandCallbackResult((cb) => client.updateSaved('quickshots', 'Old quickshot', 'New quickshot', cb));
      expect(library.find('quickshots', 'New quickshot').states.back.cct).toBe(5600);
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
  it('supports optional API key auth (Bearer + dashboard session cookie) and SSE /events push', async () => {
    const link = fakeLink();
    const library = new LocalLibrary();
    const server = createBleServer(fastController(config, link, library), library, { apiKey: 'secret-token' });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('No test address');
    const base = `http://127.0.0.1:${address.port}`;
    try {
      // Unauthenticated API call is rejected with 401, while dashboard HTML remains reachable.
      const unauth = await fetch(`${base}/health`);
      expect(unauth.status).toBe(401);
      expect(await unauth.json()).toMatchObject({ ok: false, authRequired: true });
      expect((await fetch(`${base}/dashboard`)).status).toBe(200);

      // Bearer token succeeds.
      const authed = await fetch(`${base}/health`, { headers: { authorization: 'Bearer secret-token' } });
      expect(authed.status).toBe(200);
      expect(await authed.json()).toMatchObject({ ok: true, features: { events: true } });

      // Dashboard session cookie exchange via /dashboard/auth.
      const badLogin = await fetch(`${base}/dashboard/auth`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ apiKey: 'wrong' }),
      });
      expect(badLogin.status).toBe(401);

      const login = await fetch(`${base}/dashboard/auth`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ apiKey: 'secret-token' }),
      });
      expect(login.status).toBe(200);
      const cookie = login.headers.get('set-cookie')?.split(';')[0] ?? '';
      expect(cookie).toContain('amaran_session=');
      expect((await fetch(`${base}/health`, { headers: { cookie } })).status).toBe(200);

      // SSE /events streams an initial frame and broadcasts live mutations.
      const ac = new AbortController();
      const streamRes = await fetch(`${base}/events`, { headers: { cookie }, signal: ac.signal });
      expect(streamRes.status).toBe(200);
      expect(streamRes.headers.get('content-type')).toContain('text/event-stream');
      const reader = streamRes.body?.getReader();
      if (!reader) throw new Error('Expected SSE reader');
      const first = new TextDecoder().decode((await reader.read()).value);
      expect(first).toContain(': connected');

      await fetch(`${base}/lights/desk/on`, {
        method: 'POST',
        headers: { 'content-type': 'application/json', cookie },
        body: '{}',
      });
      const second = new TextDecoder().decode((await reader.read()).value);
      expect(second).toContain('event: changed');
      ac.abort();
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
  it('persists disconnected fixtures, skips them in circadian/polling/bulk ops, and verifies live reconnect', async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-disconnect-'));
    dirs.push(dir);
    const link = fakeLink();
    const desk = link.states.get(6);
    const back = link.states.get(10);
    if (!desk || !back) throw new Error('Missing fixtures');
    desk.sleep = false;
    back.sleep = false;
    const library = new LocalLibrary(dir);
    const controller = fastController(config, link, library);
    const server = createBleServer(controller, library);
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('No test address');
    const base = `http://127.0.0.1:${address.port}`;
    try {
      const client = await BleHttpController.connect(base);
      const disconnected = await commandCallbackResult((cb) => client.disconnectLight('desk', cb));
      expect(disconnected).toMatchObject({ key: 'desk', disconnected: true });

      // Persists in library.json across restarts.
      expect(new LocalLibrary(dir).isDisconnected('desk')).toBe(true);
      expect(new LocalLibrary(dir).disconnectedKeys()).toEqual(['desk']);

      // /health advertises disconnected flag and deviceDisconnect feature.
      const health = (await commandCallbackResult((cb) => client.getHealth(cb))) as {
        data: { features: Record<string, boolean>; lights: { key: string; disconnected: boolean }[] };
      };
      expect(health.data.features.deviceDisconnect).toBe(true);
      expect(health.data.lights.find((l) => l.key === 'desk')?.disconnected).toBe(true);
      expect(health.data.lights.find((l) => l.key === 'back')?.disconnected).toBe(false);

      // Automatic CCT skips disconnected fixture with zero BLE reads/sends.
      link.readState.mockClear();
      link.send.mockClear();
      await expect(commandCallbackResult((cb) => client.setAutomaticCCT('desk', 4500, 500, cb))).resolves.toMatchObject(
        { skipped: true, reason: 'disconnected' }
      );
      expect(link.readState).not.toHaveBeenCalled();
      expect(link.send).not.toHaveBeenCalled();

      // Explicit single-fixture commands fail fast.
      await expect(commandCallbackResult((cb) => client.turnLightOn('desk', cb))).rejects.toThrow(
        'marked disconnected'
      );

      // Bulk "all" and /dashboard/status skip desk without touching address 6.
      const batch = await commandCallbackResult((cb) => client.batch('all', 'off', {}, false, cb));
      expect(batch).toMatchObject({ states: { back: { sleep: true } } });
      expect((batch as { states: Record<string, unknown> }).states.desk).toBeUndefined();
      const dash = await fetch(`${base}/dashboard/status`).then((r) => r.json());
      expect(dash.ok).toBe(true);
      expect(dash.result.lighting.desk).toBeUndefined();
      expect(dash.result.lighting.back).toBeDefined();

      // Live reconnect fails while fixture is unreachable and stays disconnected.
      link.readState.mockRejectedValueOnce(new Error('timeout'));
      link.readState.mockRejectedValueOnce(new Error('timeout'));
      link.readState.mockRejectedValueOnce(new Error('timeout'));
      await expect(commandCallbackResult((cb) => client.reconnectLight('desk', false, cb))).rejects.toThrow('--force');
      expect(library.isDisconnected('desk')).toBe(true);

      // Live reconnect succeeds once the fixture answers.
      const reconnected = await commandCallbackResult((cb) => client.reconnectLight('desk', false, cb));
      expect(reconnected).toMatchObject({ key: 'desk', disconnected: false, verified: true });
      expect(library.isDisconnected('desk')).toBe(false);

      // Force reconnect clears away state without live BLE read.
      await commandCallbackResult((cb) => client.disconnectLight('desk', cb));
      link.readState.mockClear();
      const forced = await commandCallbackResult((cb) => client.reconnectLight('desk', true, cb));
      expect(forced).toMatchObject({ key: 'desk', disconnected: false, verified: false });
      expect(link.readState).not.toHaveBeenCalled();
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
  it('supports GET /health?wait=<ms> readiness wakeup and POST /dashboard/circadian/tick', async () => {
    const link = fakeLink();
    link.setReady(false);
    const tickStatus = {
      service: { active: true, running: false, intervalSeconds: 60 },
      settings: {
        mode: 'in-daemon',
        curve: 'cie-daylight',
        locationSource: 'manual',
        coordinates: null,
        curveBounds: {
          cieDaylight: { startKelvin: 2000, endKelvin: 6500 },
          adaptiveDaylight: { startKelvin: 2000, endKelvin: 6500 },
          physics: { startKelvin: 2000, endKelvin: 6500 },
        },
        weatherEnabled: false,
        weatherLocation: null,
        adaptiveBrightnessEnabled: false,
        manualOverrideMinutes: 30,
        intensityLimits: { globalMax: 100, byLight: {} },
      },
      schedule: {
        date: '2026-09-13',
        curve: 'cie-daylight',
        intervalMinutes: 15,
        intensityLimit: 100,
        weather: null,
        sunTimes: null,
        points: [],
      },
    } as unknown as CircadianDashboardStatus;
    const circadianTick = vi.fn(async () => tickStatus);
    const server = createBleServer(fastController(config, link), undefined, { circadianTick });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing server address');
    const base = `http://127.0.0.1:${address.port}`;
    try {
      const client = await BleHttpController.connect(base);
      const invalid = await fetch(`${base}/health?wait=abc`);
      expect(invalid.status).toBe(400);

      const timeoutHealth = (await commandCallbackResult((cb) => client.waitReady(20, cb))) as {
        data: { connected: boolean; features: { circadianTick: boolean } };
      };
      expect(timeoutHealth.data.connected).toBe(false);
      expect(timeoutHealth.data.features.circadianTick).toBe(true);

      setTimeout(() => {
        link.setReady(true);
      }, 10);
      const readyHealth = (await commandCallbackResult((cb) => client.waitReady(5000, cb))) as {
        data: { connected: boolean };
      };
      expect(readyHealth.data.connected).toBe(true);

      const ticked = await commandCallbackResult((cb) => client.triggerCircadianTick(cb));
      expect(ticked).toMatchObject({ service: { active: true } });
      expect(circadianTick).toHaveBeenCalledOnce();
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  it('short-circuits steady-state automaticCct writes while preserving thermal and cooling safety', async () => {
    const link = fakeLink();
    const desk = link.states.get(6);
    const back = link.states.get(10);
    if (!desk || !back) throw new Error('Missing fixtures');
    desk.sleep = false;
    desk.mode = 'cct';
    desk.cct = 5600;
    desk.intensity = 500;
    back.sleep = false;
    back.mode = 'hsi';
    back.hue = 31;
    back.sat = 58;
    back.intensity = 50;

    const delays: number[] = [];
    const controller = new VerifiedController(config, link, undefined, {
      delayMs: (ms) => {
        delays.push(ms);
        return Promise.resolve();
      },
    });

    // Exact CCT steady-state match: 0 sends, 0 settle sleeps, 1 readState, 1 readFan
    const cctResult = await controller.automaticCct('desk', { kelvin: 5600, brightness: 50 });
    expect(cctResult).toMatchObject({
      skipped: false,
      strategy: 'cct',
      state: { sleep: false, mode: 'cct', cct: 5600, intensity: 500 },
    });
    expect(link.send).not.toHaveBeenCalled();
    expect(link.readState).toHaveBeenCalledTimes(1);
    expect(link.readFan).toHaveBeenCalledTimes(1);
    expect(delays).toEqual([]);

    // Exact HSI steady-state match (2000K on 150c => hue 31, sat 58): 0 sends, 0 settle sleeps
    link.readState.mockClear();
    link.readFan.mockClear();
    const hsiResult = await controller.automaticCct('back', { kelvin: 2000, brightness: 5 });
    expect(hsiResult).toMatchObject({
      skipped: false,
      strategy: 'hsi',
      state: { sleep: false, mode: 'hsi', hue: 31, sat: 58, intensity: 50 },
    });
    expect(link.send).not.toHaveBeenCalled();
    expect(link.readState).toHaveBeenCalledTimes(1);
    expect(link.readFan).toHaveBeenCalledTimes(1);
    expect(delays).toEqual([]);

    // Fan safety is still enforced on steady-state matches (thermal-protection and stopped-cooling).
    const deskFan = link.fans.get(6);
    if (!deskFan) throw new Error('Missing desk fan');
    deskFan.highTemperature = true;
    await expect(controller.automaticCct('desk', { kelvin: 5600, brightness: 50 })).resolves.toMatchObject({
      skipped: true,
      reason: 'thermal-protection',
    });
    deskFan.highTemperature = false;
    deskFan.mode = FAN_MODES.off;
    await expect(controller.automaticCct('desk', { kelvin: 5600, brightness: 50 })).resolves.toMatchObject({
      skipped: true,
      reason: 'stopped-cooling',
    });
    expect(link.send).not.toHaveBeenCalled();
  });

  it('batches multi-light restoreNow into one settle sleep per phase and retries mismatched readbacks', async () => {
    const fourConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'l1', name: 'Light 1', address: 6, mac: '', model: '200x-s' },
        { key: 'l2', name: 'Light 2', address: 10, mac: '', model: '150c' },
        { key: 'l3', name: 'Light 3', address: 14, mac: '', model: '200x-s' },
        { key: 'l4', name: 'Light 4', address: 18, mac: '', model: '150c' },
      ],
    };
    const states = new Map(fourConfig.lights.map((light) => [light.address, { ...initial, sleep: false }]));
    const delays: number[] = [];
    let dropOnceOnL2 = true;
    const link: MeshLink = {
      ready: true,
      connect: vi.fn(async () => undefined),
      disconnect: vi.fn(async () => undefined),
      readState: vi.fn(async (address: number) => {
        const s = states.get(address);
        if (!s) throw new Error('Missing');
        return { ...s, observedAt: new Date().toISOString() };
      }),
      send: vi.fn(async (address: number, payload: Buffer) => {
        if (address === 10 && payload[9] === 0x82 && dropOnceOnL2) {
          dropOnceOnL2 = false;
          return; // Simulate dropped packet on first burst write
        }
        const s = states.get(address);
        if (!s) throw new Error('Missing');
        const bits = payload.readBigUInt64LE() | (BigInt(payload[8]) << 64n);
        const intensity = Number((bits >> 62n) & 1023n);
        if (payload[9] === 0x8c) s.sleep = !payload[8];
        else if (payload[9] === 0x8f) s.intensity = intensity;
        else if (payload[9] === 0x82 || payload[9] === 0x81 || payload[9] === 0x87) {
          const reply = Buffer.from(payload);
          reply[9] &= 127;
          reply[1] |= 1;
          reply[0] = reply.subarray(1).reduce((sum, byte) => sum + byte, 0) & 255;
          const decoded = decodeState(reply);
          if (decoded) states.set(address, decoded);
        }
      }),
    };
    const controller = new VerifiedController(fourConfig, link, undefined, {
      delayMs: (ms) => {
        delays.push(ms);
        return Promise.resolve();
      },
    });

    // Awake 4-light restore with 1 dropped packet: 1 burst settle sleep + 1 single-light retry sleep = 2 (not 4+)
    const awakeScene: Record<string, FixtureState> = Object.fromEntries(
      fourConfig.lights.map((l) => [
        l.key,
        { sleep: false, mode: 'cct' as const, cct: 4500, intensity: 600, gm: 0, observedAt: new Date().toISOString() },
      ])
    );
    const awakeRestored = await controller.restore(awakeScene);
    expect(Object.keys(awakeRestored)).toEqual(['l1', 'l2', 'l3', 'l4']);
    for (const light of fourConfig.lights) {
      expect(awakeRestored[light.key]).toMatchObject({ sleep: false, cct: 4500, intensity: 600 });
    }
    expect(delays).toEqual([200, 200]);

    // Sleeping 4-light restore with intensity > 0: 3 batched phase sleeps (not 12!) and zero bright flashes
    delays.length = 0;
    (link.send as ReturnType<typeof vi.fn>).mockClear();
    const sleepingScene: Record<string, FixtureState> = Object.fromEntries(
      fourConfig.lights.map((l) => [
        l.key,
        { sleep: true, mode: 'cct' as const, cct: 3200, intensity: 250, gm: 0, observedAt: new Date().toISOString() },
      ])
    );
    const sleepRestored = await controller.restore(sleepingScene);
    for (const light of fourConfig.lights) {
      expect(sleepRestored[light.key]).toMatchObject({ sleep: true, cct: 3200, intensity: 250 });
    }
    expect(delays).toEqual([200, 200, 200]);
    const cctWrites = (link.send as ReturnType<typeof vi.fn>).mock.calls.filter(([, p]) => (p as Buffer)[9] === 0x82);
    for (const [, p] of cctWrites) {
      const buf = p as Buffer;
      expect(Number(((buf.readBigUInt64LE() | (BigInt(buf[8]) << 64n)) >> 62n) & 1023n)).toBe(0);
    }
  });

  it('isolates silent lights in TS dashboardSnapshot, skips cooling lights, and recovers when online', async () => {
    const link = fakeLink();
    let deskSilent = true;
    const origReadState = link.readState.getMockImplementation();
    link.readState.mockImplementation(async (address: number) => {
      if (address === 6 && deskSilent) throw new Error('BLE access response timed out');
      if (!origReadState) throw new Error('Missing mock');
      return origReadState(address);
    });
    const controller = fastController(config, link);
    const server = createBleServer(controller);
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const address = server.address();
    if (!address || typeof address === 'string') throw new Error('Missing server address');
    const base = `http://127.0.0.1:${address.port}`;
    try {
      // Poll 1: desk fails, back still succeeds and dashboard stays 200 OK.
      const poll1 = await fetch(`${base}/dashboard/status`);
      expect(poll1.status).toBe(200);
      const body1 = (await poll1.json()) as {
        ok: boolean;
        verified: boolean;
        result: { connected: boolean; lighting: Record<string, FixtureState>; fans: Record<string, FanState> };
      };
      expect(body1).toMatchObject({ ok: true, verified: true, result: { connected: true } });
      expect(body1.result.lighting.desk).toBeUndefined();
      expect(body1.result.lighting.back).toBeDefined();
      expect(body1.result.fans.back).toBeDefined();
      expect(controller.isCooling('desk')).toBe(true);
      expect(controller.orderKeys(['desk', 'back'])).toEqual(['back', 'desk']);

      // Poll 2 (within cooldown): desk is skipped completely without any BLE probe!
      link.readState.mockClear();
      const poll2 = await fetch(`${base}/dashboard/status`);
      expect(poll2.status).toBe(200);
      expect(link.readState.mock.calls.map(([addr]) => addr)).toEqual([10]);

      // Advance past cooldown and bring desk back online -> Poll 3 recovers desk cleanly.
      deskSilent = false;
      const now = performance.now();
      vi.spyOn(performance, 'now').mockReturnValue(now + 130_000);
      expect(controller.isCooling('desk')).toBe(false);
      expect(controller.wasSilent('desk')).toBe(true);
      const poll3 = await fetch(`${base}/dashboard/status`);
      expect(poll3.status).toBe(200);
      const body3 = (await poll3.json()) as { result: { lighting: Record<string, FixtureState> } };
      expect(body3.result.lighting.desk).toBeDefined();
      expect(body3.result.lighting.back).toBeDefined();
      expect(controller.wasSilent('desk')).toBe(false);
    } finally {
      await controller.stop();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
});

describe('LocalLibrary runtime dirty-checking and batched persistence', () => {
  it('skips disk rewrites for no-op saveSteady, setOverride, and setAutomaticOff', () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-lib-dirty-'));
    dirs.push(dir);
    const lib = new LocalLibrary(dir);
    const file = path.join(dir, 'library.json');
    const sentinel = new Date('2000-01-01T00:00:00.000Z');
    const resetMtime = () => utimesSync(file, sentinel, sentinel);

    lib.saveSteady('desk', {
      sleep: false,
      intensity: 500,
      mode: 'cct',
      cct: 4200,
      gm: 0,
      observedAt: '2026-01-01T12:00:00.000Z',
    });
    lib.setOverride('desk', 123456);
    lib.setAutomaticOff('back', true);
    resetMtime();

    // Differing only in observedAt must not rewrite library.json.
    lib.saveSteady('desk', {
      sleep: false,
      intensity: 500,
      mode: 'cct',
      cct: 4200,
      gm: 0,
      observedAt: '2026-01-01T12:05:00.000Z',
    });
    expect(statSync(file).mtimeMs).toBe(sentinel.getTime());
    expect(JSON.parse(readFileSync(file, 'utf8')).steady.desk.observedAt).toBe('2026-01-01T12:00:00.000Z');

    // No-op override and automaticOff mutations must not rewrite library.json.
    lib.setOverride('desk', 123456);
    lib.setAutomaticOff('back', true);
    lib.setAutomaticOff('desk', false);
    expect(statSync(file).mtimeMs).toBe(sentinel.getTime());

    // Actual lighting change persists to disk and survives reload.
    lib.saveSteady('desk', {
      sleep: false,
      intensity: 600,
      mode: 'cct',
      cct: 4200,
      gm: 0,
      observedAt: '2026-01-01T12:06:00.000Z',
    });
    expect(statSync(file).mtimeMs).toBeGreaterThan(sentinel.getTime());
    const reloaded = new LocalLibrary(dir);
    expect(reloaded.getSteady('desk')?.intensity).toBe(600);
    expect(reloaded.getOverride('desk')).toBe(123456);
    expect(reloaded.getAutomaticOff('back')).toBe(true);
  });

  it('batches disk commits across hold, batch, transition, and preserves steady states on mid-transition abort', async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-lib-batch-'));
    dirs.push(dir);
    const lib = new LocalLibrary(dir);
    const link = fakeLink();
    for (const light of config.lights) {
      const state = link.states.get(light.address);
      if (state) state.sleep = false;
    }
    const ctrl = fastController(config, link, lib);
    const updateSpy = vi.spyOn(lib, 'updateRuntime');

    await ctrl.override(['desk', 'back'], 30);
    expect(updateSpy).toHaveBeenCalledTimes(1);

    updateSpy.mockClear();
    await ctrl.batch(['desk', 'back'], 'cct', { kelvin: 4000, brightness: 50 });
    expect(updateSpy).toHaveBeenCalledTimes(1);

    updateSpy.mockClear();
    await ctrl.transition(['desk', 'back'], 'cct', { kelvin: 5000, brightness: 60 }, 5);
    // 1 commit before frame loop (steadyStarts + hold) + restoreNow hold + restoreNow steadyBatch (at most 3, never 10*2+!).
    expect(updateSpy.mock.calls.length).toBeLessThanOrEqual(3);

    const reloaded = new LocalLibrary(dir);
    expect(reloaded.getOverride('desk')).toBeGreaterThan(0);
    expect(reloaded.getOverride('back')).toBeGreaterThan(0);
    expect(reloaded.getSteady('desk')?.cct).toBeDefined();
    expect(reloaded.getSteady('back')?.cct).toBeDefined();

    // Mid-transition abort still leaves pre-transition steady state persisted on disk.
    const abortDir = mkdtempSync(path.join(tmpdir(), 'amaran-lib-abort-'));
    dirs.push(abortDir);
    const abortLib = new LocalLibrary(abortDir);
    const abortLink = fakeLink();
    for (const light of config.lights) {
      const state = abortLink.states.get(light.address);
      if (state) {
        state.sleep = false;
        state.cct = 3200;
      }
    }
    const abort = new AbortController();
    let sends = 0;
    const origSend = abortLink.send;
    abortLink.send = vi.fn(async (address: number, payload: Buffer) => {
      sends++;
      if (sends === 3) abort.abort(new Error('mid-transition drop'));
      return origSend(address, payload);
    });
    const abortCtrl = fastController(config, abortLink, abortLib);
    await expect(
      abortCtrl.transition(['desk', 'back'], 'cct', { kelvin: 5600, brightness: 80 }, 5, abort.signal)
    ).rejects.toThrow('Transition interrupted');
    const reloadedAbort = new LocalLibrary(abortDir);
    expect(reloadedAbort.getSteady('desk')?.cct).toBe(3200);
    expect(reloadedAbort.getSteady('back')?.cct).toBe(3200);
  });

  it('quantizes automatic hold persistence while keeping explicit override exact-ms precision', async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-hold-quant-'));
    dirs.push(dir);
    const lib = new LocalLibrary(dir);
    const file = path.join(dir, 'library.json');
    const link = fakeLink();
    for (const light of config.lights) {
      const state = link.states.get(light.address);
      if (state) {
        state.sleep = false;
        state.intensity = 500;
      }
    }
    const ctrl = fastController(config, link, lib);
    const sentinel = new Date('2000-01-01T00:00:00.000Z');
    const resetMtime = () => utimesSync(file, sentinel, sentinel);

    let now = 1_700_000_000_000;
    vi.spyOn(Date, 'now').mockImplementation(() => now);

    // First manual command writes override (t0 + 30m) + steady state once.
    await ctrl.execute('desk', 'brightness', { value: 50 });
    const firstExpiry = lib.getOverride('desk');
    expect(firstExpiry).toBe(now + 30 * 60_000);
    resetMtime();

    // Rapid repeated commands within the 60s quantize window must NOT rewrite library.json.
    for (let i = 0; i < 20; i++) {
      now += 500;
      await ctrl.execute('desk', 'brightness', { value: 50 });
    }
    expect(statSync(file).mtimeMs).toBe(sentinel.getTime());
    expect(lib.getOverride('desk')).toBe(firstExpiry);

    // Once >= 60s elapses, automatic hold advances and persists.
    now += 55_000;
    await ctrl.execute('desk', 'brightness', { value: 50 });
    expect(statSync(file).mtimeMs).toBeGreaterThan(sentinel.getTime());
    const advancedExpiry = lib.getOverride('desk');
    expect(advancedExpiry).toBe(now + 30 * 60_000);

    // Never shortens an existing longer explicit override.
    await ctrl.override(['desk'], 120);
    const longExpiry = lib.getOverride('desk');
    expect(longExpiry).toBe(now + 120 * 60_000);
    resetMtime();
    now += 120_000;
    await ctrl.execute('desk', 'brightness', { value: 50 });
    expect(lib.getOverride('desk')).toBe(longExpiry);
    expect(statSync(file).mtimeMs).toBe(sentinel.getTime());

    // Explicit override(replace=true) always persists exact ms precision immediately, even +500ms later.
    now += 500;
    await ctrl.override(['desk'], 10);
    expect(lib.getOverride('desk')).toBe(now + 10 * 60_000);
    expect(statSync(file).mtimeMs).toBeGreaterThan(sentinel.getTime());

    // Short hold uses durationMs / 4 quantize threshold and refreshes immediately once expired.
    ctrl.setManualOverrideMinutes(0.2); // 12_000ms -> quantizeGap = 3_000ms
    await ctrl.override(['desk'], 0);
    await ctrl.execute('desk', 'brightness', { value: 50 });
    const shortExpiry = lib.getOverride('desk');
    expect(shortExpiry).toBe(now + 12_000);
    resetMtime();
    now += 2_000;
    await ctrl.execute('desk', 'brightness', { value: 50 });
    expect(lib.getOverride('desk')).toBe(shortExpiry);
    expect(statSync(file).mtimeMs).toBe(sentinel.getTime());
    // Expire the short hold -> next command persists immediately.
    now += 15_000;
    await ctrl.execute('desk', 'brightness', { value: 50 });
    expect(lib.getOverride('desk')).toBe(now + 12_000);
    expect(statSync(file).mtimeMs).toBeGreaterThan(sentinel.getTime());
  });

  it('skips steady persistence on 2Hz media program frames and restores snapshot cleanly on mid-run stop', async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-prog-zerofsync-'));
    dirs.push(dir);
    const lib = new LocalLibrary(dir);
    const file = path.join(dir, 'library.json');
    const link = fakeLink();
    for (const light of config.lights) {
      const state = link.states.get(light.address);
      if (state) {
        state.sleep = false;
        state.cct = 4300;
        state.intensity = 400;
      }
    }
    const ctrl = fastController(config, link, lib);
    // Pre-seed steady state on disk.
    await ctrl.batch(['desk', 'back'], 'cct', { kelvin: 4300, brightness: 40 });
    const steadyBefore = lib.getSteady('desk');

    const { Programs } = await import('../ble/programs.js');
    const programs = new Programs(ctrl, () => ['desk', 'back'], { timeScale: 0.01 });
    const job = await programs.start({
      kind: 'audio',
      targets: 'all',
      duration: 600,
      source: { kind: 'samples', media: 'audio' },
    });
    const waitUntil = async (pred: () => boolean) => {
      const end = Date.now() + 4000;
      while (!pred()) {
        if (Date.now() > end) throw new Error('Timed out');
        await new Promise((r) => setTimeout(r, 2));
      }
    };
    await waitUntil(() => programs.get(job.id).state === 'running');

    const sentinel = new Date('2000-01-01T00:00:00.000Z');
    utimesSync(file, sentinel, sentinel);

    for (let i = 0; i < 6; i++) {
      programs.sample(job.id, { rms: ((i % 5) + 1) / 5 });
      await waitUntil(() => programs.get(job.id).frames >= i + 1);
    }

    // Zero library.json writes during media frames, and prior steady state was not overwritten.
    expect(statSync(file).mtimeMs).toBe(sentinel.getTime());
    expect(lib.getSteady('desk')?.intensity).toBe(steadyBefore?.intensity);

    // Mid-run stop restores the pre-program snapshot cleanly.
    const stopped = await programs.stop(job.id);
    expect(stopped.state).toBe('cancelled');
    expect(link.states.get(6)?.cct).toBe(4300);
    expect(link.states.get(6)?.intensity).toBe(400);
    expect(link.states.get(10)?.cct).toBe(4300);
    expect(link.states.get(10)?.intensity).toBe(400);
    await programs.close();
  });

  it('skips disk rewrites in LocalLibrary.setNativeGroup when native configuration is unchanged', () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-lib-native-noop-'));
    dirs.push(dir);
    const lib = new LocalLibrary(dir);
    const file = path.join(dir, 'library.json');
    const group = lib.createGroup('Studio');
    lib.updateGroup(group.id, 'desk', false);
    lib.setNativeGroup(group.id, { address: 0xc100, status: 'pending', managed: ['desk'] });

    const sentinel = new Date('2000-01-01T00:00:00.000Z');
    utimesSync(file, sentinel, sentinel);
    lib.setNativeGroup(group.id, { address: 0xc100, status: 'pending', managed: ['desk'] });
    expect(statSync(file).mtimeMs).toBe(sentinel.getTime());

    lib.setNativeGroup(group.id, { address: 0xc100, status: 'ready', managed: ['desk'] });
    expect(statSync(file).mtimeMs).toBeGreaterThan(sentinel.getTime());
  });
});

describe('PR 12 batched auto-cct, scene fan batching, and pipelined productInfoBatch', () => {
  it('serves POST /auto-cct with single disk commit, safety skips, and partial offline isolation', async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-autocct-batch-'));
    dirs.push(dir);
    const fourConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'l1', name: 'Light 1', mac: '', address: 6, model: '200x-s' },
        { key: 'l2', name: 'Light 2', mac: '', address: 10, model: '150c' },
        { key: 'l3', name: 'Light 3', mac: '', address: 14, model: '200x-s' },
        { key: 'l4', name: 'Light 4', mac: '', address: 18, model: '150c' },
        { key: 'l5', name: 'Light 5', mac: '', address: 22, model: '200x-s' },
      ],
    };
    const states = new Map<number, FixtureState>(
      fourConfig.lights.map((light) => [
        light.address,
        {
          sleep: false,
          intensity: 400,
          mode: 'cct',
          cct: 3200,
          gm: light.model === '150c' ? 0 : undefined,
          observedAt: new Date().toISOString(),
        },
      ])
    );
    const fans = new Map<number, FanState>(
      fourConfig.lights.map((light) => [
        light.address,
        {
          mode: light.key === 'l3' ? FAN_MODES.off : FAN_MODES.smart,
          speed: light.key === 'l3' ? 0 : 1200,
          temperature: light.key === 'l4' ? 90 : 38,
          highTemperature: light.key === 'l4',
          supported: {
            silent: true,
            low: true,
            medium: true,
            high: true,
            off: true,
            max: true,
            smart: true,
            manual: true,
          },
        },
      ])
    );
    const link: MeshLink = {
      ready: true,
      connect: vi.fn(async () => undefined),
      disconnect: vi.fn(async () => undefined),
      readState: vi.fn(async (address: number) => {
        if (address === 22) throw new Error('BLE access response timed out');
        const s = states.get(address);
        if (!s) throw new Error('Missing');
        return { ...s, observedAt: new Date().toISOString() };
      }),
      readFan: vi.fn(async (address: number) => {
        const f = fans.get(address);
        if (!f) throw new Error('Missing');
        return structuredClone(f);
      }),
      send: vi.fn(async (address: number, payload: Buffer) => {
        const s = states.get(address);
        if (!s) return;
        if (payload[9] === 0x82 || payload[9] === 0x81) {
          const reply = Buffer.from(payload);
          reply[9] &= 127;
          reply[1] |= 1;
          reply[0] = reply.subarray(1).reduce((sum, byte) => sum + byte, 0) & 255;
          const decoded = decodeState(reply);
          if (decoded) states.set(address, decoded);
        }
      }),
    };
    const lib = new LocalLibrary(dir);
    const updateSpy = vi.spyOn(lib, 'updateRuntime');
    const ctrl = fastController(fourConfig, link, lib);
    const server = createBleServer(ctrl, lib);
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const addr = server.address();
    if (!addr || typeof addr === 'string') throw new Error('Missing server address');
    const base = `http://127.0.0.1:${addr.port}`;
    try {
      const health = (await (await fetch(`${base}/health`)).json()) as {
        features: Record<string, boolean>;
      };
      expect(health.features.automaticCctBatch).toBe(true);

      const resp = await fetch(`${base}/auto-cct`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          targets: [
            { key: 'l1', kelvin: 5000, brightness: 60 },
            { key: 'l2', kelvin: 2000, brightness: 20 },
            { key: 'l3', kelvin: 5000, brightness: 60 },
            { key: 'l4', kelvin: 5000, brightness: 60 },
            { key: 'l5', kelvin: 5000, brightness: 60 },
          ],
        }),
      });
      expect(resp.status).toBe(200);
      const body = (await resp.json()) as {
        ok: boolean;
        verified: boolean;
        result: { results: Record<string, Record<string, unknown>> };
      };
      expect(body.ok).toBe(true);
      expect(body.verified).toBe(true);
      expect(Object.keys(body.result.results)).toEqual(['l1', 'l2', 'l3', 'l4', 'l5']);
      expect(body.result.results.l1).toMatchObject({ skipped: false, strategy: 'cct', state: { cct: 5000 } });
      expect(body.result.results.l2).toMatchObject({ skipped: false, strategy: 'hsi' });
      expect(body.result.results.l3).toEqual({ skipped: true, reason: 'stopped-cooling' });
      expect(body.result.results.l4).toEqual({ skipped: true, reason: 'thermal-protection' });
      expect(body.result.results.l5).toMatchObject({ error: expect.stringContaining('timed out') });
      expect(updateSpy).toHaveBeenCalledTimes(1);
    } finally {
      await ctrl.stop();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  it('batches scene fan restore, skips non-effect pre-reads, and enforces thermal protection + Smart recovery', async () => {
    const fourConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'l1', name: 'Light 1', mac: '', address: 6, model: '200x-s' },
        { key: 'l2', name: 'Light 2', mac: '', address: 10, model: '150c' },
        { key: 'l3', name: 'Light 3', mac: '', address: 14, model: '200x-s' },
        { key: 'l4', name: 'Light 4', mac: '', address: 18, model: '150c' },
      ],
    };
    const states = new Map<number, FixtureState>(
      fourConfig.lights.map((light) => [
        light.address,
        {
          sleep: false,
          intensity: 400,
          mode: 'cct',
          cct: 3200,
          gm: light.model === '150c' ? 0 : undefined,
          observedAt: new Date().toISOString(),
        },
      ])
    );
    const fans = new Map<number, FanState>(
      fourConfig.lights.map((light) => [
        light.address,
        {
          mode: FAN_MODES.smart,
          speed: 1200,
          temperature: 38,
          highTemperature: false,
          supported: {
            silent: true,
            low: true,
            medium: true,
            high: true,
            off: true,
            max: true,
            smart: true,
            manual: true,
          },
        },
      ])
    );
    const delays: number[] = [];
    let rejectFanAddress: number | undefined;
    const link: MeshLink = {
      ready: true,
      connect: vi.fn(async () => undefined),
      disconnect: vi.fn(async () => undefined),
      readState: vi.fn(async (address: number) => {
        const s = states.get(address);
        if (!s) throw new Error('Missing');
        return { ...s, observedAt: new Date().toISOString() };
      }),
      readFan: vi.fn(async (address: number) => {
        const f = fans.get(address);
        if (!f) throw new Error('Missing');
        return structuredClone(f);
      }),
      send: vi.fn(async (address: number, payload: Buffer) => {
        const s = states.get(address);
        if (!s) return;
        if (payload[9] === 0x89) {
          const f = fans.get(address);
          if (f && address !== rejectFanAddress && !f.highTemperature) {
            f.mode = payload[8];
            f.speed = payload[8] === FAN_MODES.off ? 0 : 1200;
          }
          return;
        }
        if (payload[9] === 0x8c) s.sleep = !payload[8];
        else if (payload[9] === 0x82) {
          const reply = Buffer.from(payload);
          reply[9] &= 127;
          reply[1] |= 1;
          reply[0] = reply.subarray(1).reduce((sum, byte) => sum + byte, 0) & 255;
          const decoded = decodeState(reply);
          if (decoded) states.set(address, decoded);
        }
      }),
    };
    const lib = new LocalLibrary();
    const ctrl = new VerifiedController(fourConfig, link, lib, {
      delayMs: (ms) => {
        delays.push(ms);
        return Promise.resolve();
      },
    });

    // smart -> silent: 1 shared 300ms fan settle + 1 shared 200ms lighting settle, 0 pre-read readState calls!
    const scene = Object.fromEntries(
      fourConfig.lights.map((light) => [
        light.key,
        {
          sleep: false,
          intensity: 600,
          mode: 'cct' as const,
          cct: 4500,
          gm: light.model === '150c' ? 0 : undefined,
          observedAt: new Date().toISOString(),
          fan: { mode: 'silent' as const },
        },
      ])
    );
    await ctrl.restore(scene);
    expect(delays).toEqual([300, 200]);
    expect(vi.mocked(link.readState)).toHaveBeenCalledTimes(4); // verify only, zero pre-reads!
    expect(lib.getSteady('l1')?.cct).toBe(4500);

    // silent -> silent (no-op fan): 0 fan writes and 0 300ms sleeps!
    delays.length = 0;
    vi.mocked(link.send).mockClear();
    await ctrl.restore(scene);
    expect(delays).toEqual([200]);
    expect(vi.mocked(link.send).mock.calls.filter(([, p]) => (p as Buffer)[9] === 0x89)).toHaveLength(0);

    // Thermal protection refuses batched fan restore without attempting Smart recovery.
    const hotFan = fans.get(10);
    if (hotFan) hotFan.highTemperature = true;
    await expect(ctrl.restore(scene)).rejects.toThrow('Thermal protection');
    if (hotFan) hotFan.highTemperature = false;

    // Unverified fan change triggers Smart automatic cooling recovery.
    rejectFanAddress = 14;
    const highScene = Object.fromEntries(
      fourConfig.lights.map((light) => [light.key, { ...scene[light.key], fan: { mode: 'high' as const } }])
    );
    const l3Fan = fans.get(14);
    if (l3Fan) l3Fan.mode = FAN_MODES.smart;
    await expect(ctrl.restore(highScene)).rejects.toThrow('Smart automatic cooling is confirmed');
  });

  it('serves GET /lights/group:.../info and GET /lights/all/info via productInfoBatch', async () => {
    const link = fakeLink();
    Object.assign(link, {
      readProductInfo: vi.fn(async () => ({
        driverSoftware: 0,
        driverHardware: 12,
        controllerSoftware: 11,
        controllerHardware: 13,
        cctMin: 2700,
        cctMax: 6500,
        protocolVersion: 39,
        effects: { manual: true, music: true, picker: true, program: true, touchbar: true },
      })),
    });
    const ctrl = fastController(config, link);
    const lib = new LocalLibrary();
    const group = lib.createGroup('Studio');
    lib.updateGroup(group.id, 'desk', false);
    lib.updateGroup(group.id, 'back', false);
    const server = createBleServer(ctrl, lib);
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const addr = server.address();
    if (!addr || typeof addr === 'string') throw new Error('Missing server address');
    const base = `http://127.0.0.1:${addr.port}`;
    try {
      const groupResp = (await (await fetch(`${base}/lights/${encodeURIComponent(group.id)}/info`)).json()) as {
        ok: boolean;
        verified: boolean;
        result: Record<string, unknown>;
      };
      expect(groupResp.ok).toBe(true);
      expect(groupResp.verified).toBe(true);
      expect(Object.keys(groupResp.result)).toEqual(['desk', 'back']);

      const allResp = (await (await fetch(`${base}/lights/all/info`)).json()) as {
        ok: boolean;
        verified: boolean;
        result: Record<string, unknown>;
      };
      expect(allResp.ok).toBe(true);
      expect(allResp.verified).toBe(true);
      expect(Object.keys(allResp.result)).toEqual(['desk', 'back']);
    } finally {
      await ctrl.stop();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  it('rejects stopped-cooling restore when LEDs are emitting (off and manual 0 RPM) without sending fan packets', async () => {
    const link = fakeLink();
    for (const light of config.lights) {
      const fan = link.fans.get(light.address);
      if (fan) {
        fan.supported.off = true;
        fan.supported.manual = true;
      }
      const state = link.states.get(light.address);
      if (state) {
        state.sleep = false;
        state.intensity = 800;
      }
    }
    const ctrl = fastController(config, link);

    await expect(
      ctrl.restore({
        desk: {
          sleep: false,
          intensity: 800,
          mode: 'cct',
          cct: 4500,
          observedAt: new Date().toISOString(),
          fan: { mode: 'off' },
        },
      })
    ).rejects.toThrow('stopped cooling');
    expect(link.send.mock.calls.filter(([, p]) => p[9] === 0x89)).toHaveLength(0);

    await expect(
      ctrl.restore({
        desk: {
          sleep: false,
          intensity: 800,
          mode: 'cct',
          cct: 4500,
          observedAt: new Date().toISOString(),
          fan: { mode: 'manual', rpm: 0 },
        },
      })
    ).rejects.toThrow('stopped cooling');
    expect(link.send.mock.calls.filter(([, p]) => p[9] === 0x89)).toHaveLength(0);

    // Sleeping scene with stopped cooling succeeds with zero extra readState calls beyond lighting verification.
    link.readState.mockClear();
    link.send.mockClear();
    await ctrl.restore({
      desk: {
        sleep: true,
        intensity: 800,
        mode: 'cct',
        cct: 4500,
        observedAt: new Date().toISOString(),
        fan: { mode: 'off' },
      },
    });
    expect(link.fans.get(6)?.mode).toBe(FAN_MODES.off);
    // 3 lighting verify reads (phase1 cct@0, power off, sleep brightness=800), zero extra stopped-fan lighting reads.
    expect(link.readState).toHaveBeenCalledTimes(3);
  });

  it('recovers sibling fixtures to Smart on multi-light verification failure, thermal error, and mid-settle abort', async () => {
    const makePairLink = () => {
      const link = fakeLink();
      for (const light of config.lights) {
        const state = link.states.get(light.address);
        if (state) state.sleep = false;
        const fan = link.fans.get(light.address);
        if (fan) {
          fan.supported.high = true;
          fan.supported.silent = true;
          fan.supported.medium = true;
          fan.supported.smart = true;
        }
      }
      return link;
    };
    const sceneWithFan = (mode: 'high' | 'silent') =>
      Object.fromEntries(
        config.lights.map((light) => [
          light.key,
          {
            sleep: false,
            intensity: 500,
            mode: 'cct' as const,
            cct: 4500,
            gm: light.model === '150c' ? 0 : undefined,
            observedAt: new Date().toISOString(),
            fan: { mode },
          },
        ])
      );

    // (a) Light A and Light B both fail verification: BOTH must receive Smart recovery.
    {
      const link = makePairLink();
      for (const light of config.lights) {
        const fan = link.fans.get(light.address);
        if (fan) fan.mode = FAN_MODES.medium;
      }
      const origSend = link.send.getMockImplementation();
      if (!origSend) throw new Error('Missing send');
      link.send.mockImplementation(async (address: number, payload: Buffer) => {
        if (payload[9] === 0x89 && payload[8] === FAN_MODES.high) return;
        await origSend(address, payload);
      });
      const ctrl = fastController(config, link);
      await expect(ctrl.restore(sceneWithFan('high'))).rejects.toThrow('Smart automatic cooling is confirmed');
      const smartSends = link.send.mock.calls
        .filter(([, p]) => p[9] === 0x89 && p[8] === FAN_MODES.smart)
        .map(([address]) => address);
      expect(smartSends).toEqual([6, 10]);
      expect(link.fans.get(6)?.mode).toBe(FAN_MODES.smart);
      expect(link.fans.get(10)?.mode).toBe(FAN_MODES.smart);
    }

    // (b) Light A hits highTemperature thermal error while Light B fails verification:
    // Light B still receives Smart recovery, Light A is untouched, and FanThermalError is thrown.
    {
      const link = makePairLink();
      for (const light of config.lights) {
        const fan = link.fans.get(light.address);
        if (fan) fan.mode = FAN_MODES.medium;
      }
      const origSend = link.send.getMockImplementation();
      if (!origSend) throw new Error('Missing send');
      link.send.mockImplementation(async (address: number, payload: Buffer) => {
        if (payload[9] === 0x89 && payload[8] === FAN_MODES.high) {
          if (address === 6) {
            const fan = link.fans.get(6);
            if (fan) fan.highTemperature = true;
          }
          return;
        }
        await origSend(address, payload);
      });
      const ctrl = fastController(config, link);
      await expect(ctrl.restore(sceneWithFan('high'))).rejects.toThrow('Thermal protection');
      const smartSends = link.send.mock.calls
        .filter(([, p]) => p[9] === 0x89 && p[8] === FAN_MODES.smart)
        .map(([address]) => address);
      expect(smartSends).toEqual([10]);
      expect(link.fans.get(10)?.mode).toBe(FAN_MODES.smart);
    }

    // (c) Signal aborts during the 300ms settle after sending to 2 lights:
    // BOTH lights receive Smart recovery before abort error is returned.
    {
      const link = makePairLink();
      const abort = new AbortController();
      const ctrl = new VerifiedController(config, link, undefined, {
        delayMs: (ms: number, sig?: AbortSignal) => {
          if (ms === 300 && sig) {
            abort.abort(new Error('aborted during settle'));
            sig.throwIfAborted();
          }
          return Promise.resolve();
        },
      });
      await expect(ctrl.restore(sceneWithFan('silent'), abort.signal)).rejects.toThrow(
        /aborted during settle.*Smart automatic cooling is confirmed/
      );
      const smartSends = link.send.mock.calls
        .filter(([, p]) => p[9] === 0x89 && p[8] === FAN_MODES.smart)
        .map(([address]) => address);
      expect(smartSends).toEqual([6, 10]);
      expect(link.fans.get(6)?.mode).toBe(FAN_MODES.smart);
      expect(link.fans.get(10)?.mode).toBe(FAN_MODES.smart);
    }
  });

  it('commits pending automaticOff and steady updates to library.json on early abort or BleUnavailableError', async () => {
    const mixedConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'l1', name: 'White 1', address: 6, mac: '', model: '200x-s' },
        { key: 'l2', name: 'Color 2', address: 10, mac: '', model: '150c' },
      ],
    };

    for (const mode of ['abort', 'unavailable'] as const) {
      const dir = mkdtempSync(path.join(tmpdir(), `amaran-autocct-commit-${mode}-`));
      dirs.push(dir);
      const lib = new LocalLibrary(dir);
      const link = fakeLink();
      for (const light of mixedConfig.lights) {
        const state = link.states.get(light.address);
        if (state) {
          state.sleep = false;
          state.cct = 4000;
          state.intensity = 500;
        }
      }
      const abort = new AbortController();
      const origSend = link.send.getMockImplementation();
      if (!origSend) throw new Error('Missing send');
      link.send.mockImplementation(async (address: number, payload: Buffer) => {
        if (address === 10) {
          if (mode === 'abort') {
            abort.abort(new Error('cancelled on light 2'));
            throw abort.signal.reason;
          }
          throw new BleUnavailableError('Bluetooth adapter offline', 1000);
        }
        await origSend(address, payload);
      });

      const ctrl = fastController(mixedConfig, link, lib);
      const call = ctrl.automaticCctBatch(
        [
          { key: 'l1', kelvin: 2000, brightness: 50 },
          { key: 'l2', kelvin: 2000, brightness: 50 },
        ],
        abort.signal
      );
      if (mode === 'abort') {
        await expect(call).rejects.toThrow('cancelled on light 2');
      } else {
        await expect(call).rejects.toBeInstanceOf(BleUnavailableError);
      }

      const persisted = JSON.parse(readFileSync(path.join(dir, 'library.json'), 'utf8')) as {
        automaticOff?: Record<string, boolean>;
      };
      expect(persisted.automaticOff?.l1).toBe(true);
      const reloaded = new LocalLibrary(dir);
      expect(reloaded.getAutomaticOff('l1')).toBe(true);
    }
  });

  it('shuts down immediately with open SSE and /health?wait= clients while letting in-flight mutations finish', async () => {
    const link = fakeLink();
    link.ready = false;
    const library = new LocalLibrary();
    const controller = fastController(config, link, library);
    const server = createBleServer(controller, library, { monitor: false });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const port = (server.address() as { port: number }).port;

    // 1. Open SSE /events client and confirm initial frame.
    let sseEnded = false;
    const sseReq = await new Promise<import('node:http').ClientRequest>((resolve, reject) => {
      const req = http.get({ hostname: '127.0.0.1', port, path: '/events' }, (res) => {
        res.once('data', () => {
          res.on('end', () => {
            sseEnded = true;
          });
          res.resume();
          resolve(req);
        });
      });
      req.once('error', reject);
    });

    // 2. Open pending /health?wait=30000 client.
    const waitPromise = new Promise<{ status: number; body: string }>((resolve, reject) => {
      const req = http.get({ hostname: '127.0.0.1', port, path: '/health?wait=30000' }, (res) => {
        const chunks: Buffer[] = [];
        res.on('data', (c: Buffer) => chunks.push(c));
        res.on('end', () => resolve({ status: res.statusCode ?? 0, body: Buffer.concat(chunks).toString('utf8') }));
      });
      req.once('error', reject);
    });
    await new Promise((r) => setTimeout(r, 30));

    // 3. Shutdown must finish quickly (<500ms), closing SSE and completing /health?wait=.
    const t0 = performance.now();
    server.stopMonitoring();
    const closePromise = new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve()))
    );
    server.closeIdleConnections();
    await closePromise;
    expect(performance.now() - t0).toBeLessThan(500);
    const waitResp = await waitPromise;
    expect(waitResp.status).toBe(200);
    expect(JSON.parse(waitResp.body)).toMatchObject({ ok: true, connected: false });
    expect(sseEnded).toBe(true);
    sseReq.destroy();

    // 4. Verify an in-flight mutation finishes cleanly while SSE closes immediately during graceful shutdown.
    const slowLink = fakeLink();
    let enteredSend!: () => void;
    const sendStarted = new Promise<void>((resolve) => {
      enteredSend = resolve;
    });
    const origSend = slowLink.send;
    slowLink.send = vi.fn(async (address: number, payload: Buffer) => {
      enteredSend();
      await new Promise((r) => setTimeout(r, 120));
      return origSend(address, payload);
    });
    const slowServer = createBleServer(fastController(config, slowLink, new LocalLibrary()), new LocalLibrary(), {
      monitor: false,
    });
    await new Promise<void>((resolve) => slowServer.listen(0, '127.0.0.1', resolve));
    const slowPort = (slowServer.address() as { port: number }).port;

    let slowSseClosedAt = 0;
    const slowSsePromise = new Promise<void>((resolve, reject) => {
      const req = http.get({ hostname: '127.0.0.1', port: slowPort, path: '/events' }, (res) => {
        res.once('data', () => {
          res.on('end', () => {
            slowSseClosedAt = performance.now();
          });
          res.resume();
          resolve();
        });
      });
      req.once('error', reject);
    });
    await slowSsePromise;

    const postPromise = new Promise<{ status: number; body: string }>((resolve, reject) => {
      const req = http.request(
        {
          hostname: '127.0.0.1',
          port: slowPort,
          method: 'POST',
          path: '/lights/desk/on',
          headers: { 'content-type': 'application/json', 'content-length': 2 },
        },
        (res) => {
          const chunks: Buffer[] = [];
          res.on('data', (c: Buffer) => chunks.push(c));
          res.on('end', () => resolve({ status: res.statusCode ?? 0, body: Buffer.concat(chunks).toString('utf8') }));
        }
      );
      req.once('error', reject);
      req.end('{}');
    });
    await sendStarted;

    const shutStart = performance.now();
    slowServer.stopMonitoring();
    const slowClosed = new Promise<void>((resolve, reject) =>
      slowServer.close((error) => (error ? reject(error) : resolve()))
    );
    slowServer.closeIdleConnections();

    const postResp = await postPromise;
    await slowClosed;
    expect(postResp.status).toBe(200);
    expect(JSON.parse(postResp.body)).toMatchObject({ ok: true, verified: true });
    expect(slowSseClosedAt - shutStart).toBeLessThan(80);
    expect(performance.now() - shutStart).toBeLessThan(1000);
  });

  it('invalidates pre-serialized JSON snapshot caches immediately on every mutation and preserves defensive clones', async () => {
    const link = Object.assign(fakeLink(), { connectionStatus: undefined as ConnectionStatus | undefined });
    const library = new LocalLibrary();
    const dashboard = new DashboardStore(
      undefined,
      config.lights.map((l) => l.key)
    );
    const controller = fastController(config, link, library);
    const server = createBleServer(controller, library, { dashboard, monitor: false });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const base = `http://127.0.0.1:${(server.address() as { port: number }).port}`;
    try {
      const getJson = async (p: string) => (await fetch(`${base}${p}`)).json() as Promise<Record<string, unknown>>;
      const postJson = async (p: string, body: unknown) =>
        (
          await fetch(`${base}${p}`, {
            method: 'POST',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify(body),
          })
        ).json() as Promise<Record<string, unknown>>;

      // Prime all cached endpoints.
      expect(await getJson('/health')).toMatchObject({ ok: true, connected: true, groups: [] });
      expect(await getJson('/dashboard/settings')).toMatchObject({ ok: true, result: { title: 'Amaran Control' } });
      expect(await getJson('/library/scenes')).toMatchObject({ ok: true, result: [] });
      expect(await getJson('/groups')).toMatchObject({ ok: true, result: [] });

      // Defensive clone check: mutating public getters must not corrupt cached HTTP responses.
      const settingsClone = dashboard.getSettings();
      settingsClone.title = 'MUTATED';
      expect(await getJson('/dashboard/settings')).toMatchObject({ result: { title: 'Amaran Control' } });

      // 1. Settings mutation invalidates /dashboard/settings.
      await postJson('/dashboard/settings', { title: 'Studio B' });
      expect(await getJson('/dashboard/settings')).toMatchObject({ result: { title: 'Studio B' } });

      // 2. Dashboard status mutation (changed & unchanged-timestamp) invalidates /dashboard/status-cache and /events.
      const mkStatus = (intensity: number, ts: string) => ({
        version: 1 as const,
        updatedAt: ts,
        connected: true,
        lighting: {
          desk: { sleep: false, intensity, mode: 'cct' as const, cct: 4500, observedAt: ts },
        },
        fans: {},
        simulatedCct: { desk: null },
        estimatedLux: { desk: 2500 },
      });
      const saved1 = dashboard.saveStatus(mkStatus(400, '2026-01-01T12:00:00.000Z'));
      saved1.lighting.desk.intensity = 999; // Mutating return value must not corrupt store or cache.
      expect(await getJson('/dashboard/status-cache')).toMatchObject({
        result: { updatedAt: '2026-01-01T12:00:00.000Z', lighting: { desk: { intensity: 400 } } },
      });
      dashboard.saveStatus(mkStatus(400, '2026-01-01T12:00:10.000Z'));
      expect(await getJson('/dashboard/status-cache')).toMatchObject({
        result: { updatedAt: '2026-01-01T12:00:10.000Z', lighting: { desk: { intensity: 400 } } },
      });
      dashboard.saveStatus(mkStatus(800, '2026-01-01T12:00:20.000Z'));
      expect(await getJson('/dashboard/status-cache')).toMatchObject({
        result: { updatedAt: '2026-01-01T12:00:20.000Z', lighting: { desk: { intensity: 800 } } },
      });
      const firstSseFrame = await new Promise<string>((resolve, reject) => {
        const req = http.get(`${base}/events`, (res) => {
          res.once('data', (chunk: Buffer) => {
            req.destroy();
            resolve(chunk.toString('utf8'));
          });
        });
        req.once('error', reject);
      });
      expect(firstSseFrame).toContain('event: status\n');
      expect(firstSseFrame).toContain('"intensity":800');

      // 3. Library scene save, delete, and import invalidate /library/scenes.
      const sceneResp = (await postJson('/library/scenes', { name: 'Warm' })) as { result: { id: string } };
      expect((await getJson('/library/scenes')).result).toHaveLength(1);
      const listClone = library.list('scenes');
      listClone[0].name = 'MUTATED';
      expect(((await getJson('/library/scenes')).result as { name: string }[])[0].name).toBe('Warm');
      await fetch(`${base}/library/scenes/${sceneResp.result.id}`, { method: 'DELETE' });
      expect((await getJson('/library/scenes')).result).toHaveLength(0);

      // 4. Group create/members/rename/delete invalidate /groups and /health.
      const grpResp = (await postJson('/groups', { name: 'KeyGroup' })) as { result: { id: string } };
      expect((await getJson('/groups')).result).toMatchObject([{ name: 'KeyGroup', members: [] }]);
      expect((await getJson('/health')).groups).toMatchObject([{ name: 'KeyGroup', members: [] }]);
      await postJson(`/groups/${grpResp.result.id}/members`, { member: 'desk' });
      expect((await getJson('/groups')).result).toMatchObject([{ members: ['desk'] }]);
      expect((await getJson('/health')).groups).toMatchObject([{ members: ['desk'] }]);
      await postJson(`/groups/${grpResp.result.id}/rename`, { name: 'MainGroup' });
      expect((await getJson('/groups')).result).toMatchObject([{ name: 'MainGroup' }]);
      expect((await getJson('/health')).groups).toMatchObject([{ name: 'MainGroup' }]);
      await fetch(`${base}/groups/${grpResp.result.id}`, { method: 'DELETE' });
      expect((await getJson('/groups')).result).toEqual([]);
      expect((await getJson('/health')).groups).toEqual([]);

      // 5. Library import invalidates /library/scenes, /groups, and /health.
      library.importLibrary(
        {
          groups: [{ id: 'group:imp', name: 'Imported', members: ['desk'] }],
          entries: [
            {
              collection: 'scenes',
              entry: {
                id: 'scene-imp',
                name: 'Imported Scene',
                states: {
                  desk: {
                    sleep: false,
                    intensity: 500,
                    mode: 'cct',
                    cct: 5000,
                    observedAt: '2026-01-01T12:00:00.000Z',
                  },
                },
              },
            },
          ],
        },
        true,
        true
      );
      expect((await getJson('/library/scenes')).result).toMatchObject([{ name: 'Imported Scene' }]);
      expect((await getJson('/groups')).result).toMatchObject([{ name: 'Imported' }]);
      expect((await getJson('/health')).groups).toMatchObject([{ name: 'Imported' }]);

      // 6. Light disconnect / reconnect invalidates /health.
      await postJson('/lights/desk/disconnect', {});
      expect(((await getJson('/health')).lights as { key: string; disconnected: boolean }[])[0].disconnected).toBe(
        true
      );
      await postJson('/lights/desk/reconnect', { force: true });
      expect(((await getJson('/health')).lights as { key: string; disconnected: boolean }[])[0].disconnected).toBe(
        false
      );

      // 7. BLE ready & in-place connectionStatus mutations invalidate /health.
      link.ready = false;
      link.connectionStatus = { state: 'offline', nextRetryAt: 9999, lastError: 'adapter lost', resetRequired: false };
      expect(await getJson('/health')).toMatchObject({
        connected: false,
        connection: { state: 'offline', lastError: 'adapter lost' },
      });
      link.connectionStatus.state = 'recovering';
      expect(await getJson('/health')).toMatchObject({
        connected: false,
        connection: { state: 'recovering' },
      });
      link.ready = true;
      link.connectionStatus.state = 'connected';
      expect(await getJson('/health')).toMatchObject({
        connected: true,
        connection: { state: 'connected' },
      });
    } finally {
      server.stopMonitoring();
      server.close();
      server.closeAllConnections();
    }
  });

  it('handles empty, single-chunk, multi-chunk, oversized, malformed, and non-object request bodies', async () => {
    const link = fakeLink();
    const server = createBleServer(fastController(config, link, new LocalLibrary()), new LocalLibrary(), {
      monitor: false,
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const port = (server.address() as { port: number }).port;
    const rawPost = (p: string, chunks: string[]) =>
      new Promise<{ status: number; body: Record<string, unknown> }>((resolve, reject) => {
        const req = http.request(
          { hostname: '127.0.0.1', port, method: 'POST', path: p, headers: { 'content-type': 'application/json' } },
          (res) => {
            const out: Buffer[] = [];
            res.on('data', (c: Buffer) => out.push(c));
            res.on('end', () =>
              resolve({ status: res.statusCode ?? 0, body: JSON.parse(Buffer.concat(out).toString('utf8')) })
            );
          }
        );
        req.once('error', reject);
        (async () => {
          for (const chunk of chunks) {
            req.write(chunk);
            if (chunks.length > 1) await new Promise((r) => setTimeout(r, 5));
          }
          req.end();
        })().catch(reject);
      });

    try {
      // Empty body
      const empty = await rawPost('/lights/desk/on', []);
      expect(empty.status).toBe(200);
      expect(empty.body).toMatchObject({ ok: true, verified: true });

      // Single-chunk body
      const single = await rawPost('/batch', [JSON.stringify({ targets: ['desk'], action: 'on', args: {} })]);
      expect(single.status).toBe(200);
      expect(single.body).toMatchObject({ ok: true, verified: true });

      // Multi-chunk body split across 3 writes
      const multi = await rawPost('/batch', ['{"targets":', '["desk"],"action":"on",', '"args":{}}']);
      expect(multi.status).toBe(200);
      expect(multi.body).toMatchObject({ ok: true, verified: true });

      // Oversized body (> 4096 bytes)
      const oversized = await rawPost('/batch', [`{"targets":["desk"],"action":"${'a'.repeat(5000)}","args":{}}`]);
      expect(oversized.status).toBe(400);
      expect(String(oversized.body.error)).toContain('Request body exceeds 4096 bytes');

      // Malformed JSON
      const malformed = await rawPost('/batch', ['{not valid json']);
      expect(malformed.status).toBe(400);
      expect(malformed.body.ok).toBe(false);

      // Non-object JSON (array & null)
      const arr = await rawPost('/batch', ['[1,2,3]']);
      expect(arr.status).toBe(400);
      expect(String(arr.body.error)).toContain('Expected a JSON object');

      const nil = await rawPost('/batch', ['null']);
      expect(nil.status).toBe(400);
      expect(String(nil.body.error)).toContain('Expected a JSON object');
    } finally {
      server.stopMonitoring();
      server.close();
      server.closeAllConnections();
    }
  });

  it('rejects bodyOf immediately on premature request destruction without aborted/error events', async () => {
    const partial = Object.assign(new Readable({ read: () => undefined }), {
      complete: false,
    }) as unknown as IncomingMessage;
    const pending = bodyOf(partial);
    (partial as unknown as Readable).push('{"targets":["desk"');
    (partial as unknown as Readable).destroy();
    await expect(pending).rejects.toThrow('Request aborted');
    expect(partial.listenerCount('data')).toBe(0);
    expect(partial.listenerCount('end')).toBe(0);
    expect(partial.listenerCount('error')).toBe(0);
    expect(partial.listenerCount('aborted')).toBe(0);
    expect(partial.listenerCount('close')).toBe(0);

    const alreadyDestroyed = Object.assign(new Readable({ read: () => undefined }), {
      complete: false,
    }) as unknown as IncomingMessage;
    (alreadyDestroyed as unknown as Readable).destroy();
    await expect(bodyOf(alreadyDestroyed)).rejects.toThrow('Request aborted');
    expect(alreadyDestroyed.listenerCount('close')).toBe(0);
  });

  it('responds with Connection: close when GET /events arrives during shutdown', async () => {
    const server = createBleServer(fastController(config, fakeLink(), new LocalLibrary()), new LocalLibrary(), {
      monitor: false,
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const port = (server.address() as { port: number }).port;
    try {
      server.closeStreams();
      const response = await new Promise<{ status: number; connection: string | undefined; body: string }>(
        (resolve, reject) => {
          const req = http.get(`http://127.0.0.1:${port}/events`, (res) => {
            const chunks: Buffer[] = [];
            res.on('data', (chunk: Buffer) => chunks.push(chunk));
            res.on('end', () =>
              resolve({
                status: res.statusCode ?? 0,
                connection: res.headers.connection,
                body: Buffer.concat(chunks).toString('utf8'),
              })
            );
          });
          req.once('error', reject);
        }
      );
      expect(response.status).toBe(200);
      expect(response.connection).toBe('close');
      expect(response.body).toBe('');
    } finally {
      server.close();
      server.closeAllConnections();
    }
  });

  it('supports batched multi-light preset recall and rejects invalid or incompatible targets before any write', async () => {
    const link = fakeLink();
    for (const light of config.lights) {
      const state = link.states.get(light.address);
      if (state) state.sleep = false;
    }
    const lib = new LocalLibrary();
    lib.save('presets', 'Warm', {
      desk: { sleep: false, intensity: 600, mode: 'cct', cct: 4500, gm: 0, observedAt: new Date().toISOString() },
    });
    lib.save('presets', 'Teal', {
      back: { sleep: false, intensity: 500, mode: 'hsi', hue: 180, sat: 100, observedAt: new Date().toISOString() },
    });
    lib.save('scenes', 'Both', {
      desk: { sleep: false, intensity: 400, mode: 'cct', cct: 3200, gm: 0, observedAt: new Date().toISOString() },
      back: { sleep: false, intensity: 400, mode: 'cct', cct: 3200, gm: 0, observedAt: new Date().toISOString() },
    });
    const ctrl = fastController(config, link, lib);
    const restoreSpy = vi.spyOn(ctrl, 'restore');
    const transitionSpy = vi.spyOn(ctrl, 'transitionScene');
    const server = createBleServer(ctrl, lib);
    const call = async (method: string, route: string, body?: unknown) => {
      const { EventEmitter } = await import('node:events');
      const { Readable } = await import('node:stream');
      return new Promise<{ status: number; json: Record<string, unknown> }>((resolve) => {
        const raw = body === undefined ? '' : JSON.stringify(body);
        const req = Object.assign(Readable.from(raw ? [Buffer.from(raw)] : []), {
          method,
          url: route,
          headers: { host: '127.0.0.1:2708', ...(raw ? { 'content-type': 'application/json' } : {}) },
          setTimeout: () => undefined,
        });
        let status = 200;
        const chunks: Buffer[] = [];
        const res = Object.assign(new EventEmitter(), {
          destroyed: false,
          writableEnded: false,
          setTimeout: () => undefined,
          setHeader: () => undefined,
          writeHead: (code: number) => {
            status = code;
          },
          write: (chunk: string | Buffer) => {
            chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
            return true;
          },
          end: (chunk?: string | Buffer) => {
            if (chunk !== undefined) chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
            res.writableEnded = true;
            res.emit('close');
            resolve({ status, json: JSON.parse(Buffer.concat(chunks).toString('utf8')) });
          },
        });
        server.emit('request', req, res);
      });
    };

    try {
      const health = await call('GET', '/health');
      expect((health.json.features as Record<string, boolean>).presetBatchRecall).toBe(true);

      // Steady batched recall expands the single preset into ONE controller.restore call.
      const steady = await call('POST', '/library/presets/warm/recall', { targets: ['desk', 'back'] });
      expect(steady.status).toBe(200);
      expect(restoreSpy).toHaveBeenCalledTimes(1);
      expect(link.states.get(6)?.cct).toBe(4500);
      expect(link.states.get(10)?.cct).toBe(4500);

      // Synchronized transition batched recall uses ONE controller.transitionScene call.
      const trans = await call('POST', '/library/presets/warm/recall', { targets: ['desk', 'back'], seconds: 1 });
      expect(trans.status).toBe(200);
      expect(transitionSpy).toHaveBeenCalledTimes(1);

      // Bad conditions: target + targets mutually exclusive (400), empty targets (400), scene retarget (400).
      const both = await call('POST', '/library/presets/warm/recall', { target: 'desk', targets: ['back'] });
      expect(both.status).toBe(400);
      expect(String(both.json.error)).toContain('not both');

      const empty = await call('POST', '/library/presets/warm/recall', { targets: [] });
      expect(empty.status).toBe(400);

      const sceneRetarget = await call('POST', '/library/scenes/both/recall', { targets: ['desk', 'back'] });
      expect(sceneRetarget.status).toBe(400);
      expect(String(sceneRetarget.json.error)).toContain('single-fixture preset');

      // Incompatible destination fixture (HSI preset onto bi-color desk) & nonexistent target:
      // rejected BEFORE any BLE write AND without cancelling running programs on valid targets!
      const prog = await call('POST', '/programs', {
        kind: 'timeline',
        targets: ['back'],
        duration: 20,
        steps: [{ at: 0, action: 'on', args: {} }],
      });
      expect(prog.status).toBe(202);
      const jobId = (prog.json.result as { id: string }).id;
      await vi.waitFor(async () => {
        const st = await call('GET', `/programs/${jobId}`);
        expect((st.json.result as { state: string }).state).toBe('running');
      });

      link.send.mockClear();
      const badTarget = await call('POST', '/library/presets/teal/recall', { targets: ['back', 'desk'] });
      expect(badTarget.status).toBe(400);
      expect(String(badTarget.json.error)).toContain('200x desk');
      expect(link.send).not.toHaveBeenCalled();
      const stillRunningAfterIncompatible = await call('GET', `/programs/${jobId}`);
      expect((stillRunningAfterIncompatible.json.result as { state: string }).state).toBe('running');

      const missingTarget = await call('POST', '/library/presets/warm/recall', { targets: ['back', 'nonexistent'] });
      expect(missingTarget.status).toBe(400);
      const stillRunningAfterMissing = await call('GET', `/programs/${jobId}`);
      expect((stillRunningAfterMissing.json.result as { state: string }).state).toBe('running');
    } finally {
      await server.stopPrograms();
    }
  });

  it('caches pre-serialized circadian status/table responses with 16-entry LRU, singleflight, and invalidation', async () => {
    const link = fakeLink();
    const ctrl = fastController(config, link);
    let statusCalls = 0;
    let tableCalls = 0;
    let version = 0;
    let failNextUpdate = false;
    let failNextTick = false;
    let enteredMutator: Promise<void> | undefined;
    let signalEnteredMutator: (() => void) | undefined;
    let updateGate: Promise<void> | undefined;
    let releaseUpdateGate: (() => void) | undefined;
    let releaseGate: (() => void) | undefined;
    const gate = new Promise<void>((resolve) => {
      releaseGate = resolve;
    });
    const makeStatus = () =>
      ({
        generatedAt: '2026-06-21T12:00:00.000Z',
        service: {
          runner: 'daemon',
          installed: true,
          loaded: true,
          active: true,
          healthy: true,
          intervalSeconds: 60,
          weatherConfigured: false,
        },
        settings: {
          enabled: true,
          intervalSeconds: 60,
          curve: `curve-v${version}`,
          weather: false,
          cctMin: 2700,
          cctMax: 6500,
          extendCctBelowNative: true,
          extendCctAboveNative: true,
          intensityMin: 5,
          intensityMax: 100,
          circadianMaxByLight: {},
          manualOverrideMinutes: 30,
        },
      }) as unknown as CircadianDashboardStatus;

    const server = createBleServer(ctrl, new LocalLibrary(), {
      circadianStatus: async () => {
        statusCalls++;
        return makeStatus();
      },
      circadianTable: async (params) => {
        const call = ++tableCalls;
        if (params.get('gated') === '1') await gate;
        return {
          date: params.get('date') ?? '2026-06-21',
          timeZone: 'UTC',
          location: { label: 'Test', source: 'config' },
          intervalMinutes: Number(params.get('interval') ?? 30),
          activeCurve: `curve-v${version}`,
          intensityMin: 5,
          intensityLimit: 100,
          weather: { active: false, mode: 'clear' as const },
          sunTimes: [],
          curves: [],
          rows: [],
          call,
        } as unknown as Awaited<
          ReturnType<typeof import('../daylightSimulation/dashboardStatus.js').getCircadianScheduleTable>
        >;
      },
      updateCircadianSettings: async () => {
        signalEnteredMutator?.();
        if (updateGate) await updateGate;
        if (failNextUpdate) {
          failNextUpdate = false;
          throw new Error('simulated settings failure');
        }
        version++;
        return makeStatus();
      },
      circadianTick: async () => {
        signalEnteredMutator?.();
        if (updateGate) await updateGate;
        if (failNextTick) {
          failNextTick = false;
          throw new Error('simulated tick failure');
        }
        version++;
        return makeStatus();
      },
    });

    const call = async (method: string, route: string, body?: unknown) => {
      const { EventEmitter } = await import('node:events');
      const { Readable } = await import('node:stream');
      return new Promise<{ status: number; json: Record<string, unknown> }>((resolve) => {
        const raw = body === undefined ? '' : JSON.stringify(body);
        const req = Object.assign(Readable.from(raw ? [Buffer.from(raw)] : []), {
          method,
          url: route,
          headers: { host: '127.0.0.1:2708', ...(raw ? { 'content-type': 'application/json' } : {}) },
          setTimeout: () => undefined,
        });
        let status = 200;
        const chunks: Buffer[] = [];
        const res = Object.assign(new EventEmitter(), {
          destroyed: false,
          writableEnded: false,
          setTimeout: () => undefined,
          setHeader: () => undefined,
          writeHead: (code: number) => {
            status = code;
          },
          write: (chunk: string | Buffer) => {
            chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
            return true;
          },
          end: (chunk?: string | Buffer) => {
            if (chunk !== undefined) chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
            res.writableEnded = true;
            res.emit('close');
            resolve({ status, json: JSON.parse(Buffer.concat(chunks).toString('utf8')) });
          },
        });
        server.emit('request', req, res);
      });
    };

    try {
      // Status hits are cached
      await call('GET', '/dashboard/circadian');
      await call('GET', '/dashboard/circadian');
      expect(statusCalls).toBe(1);

      // Reordered query params share the exact same canonical table cache key
      await call('GET', '/dashboard/circadian/table?interval=30&date=2026-06-21');
      await call('GET', '/dashboard/circadian/table?date=2026-06-21&interval=30');
      expect(tableCalls).toBe(1);

      // 10 concurrent cold misses coalesce into 1 compute call
      const beforeConc = tableCalls;
      const concurrent = Array.from({ length: 10 }, () =>
        call('GET', '/dashboard/circadian/table?date=2026-06-22&gated=1')
      );
      releaseGate?.();
      const responses = await Promise.all(concurrent);
      expect(responses.every((r) => r.status === 200)).toBe(true);
      expect(tableCalls - beforeConc).toBe(1);

      // Bounded 16-entry LRU: fill 16 keys, touch key 0 (MRU), add key 16 -> evicts key 1, keeps key 0
      const beforeLru = tableCalls;
      for (let i = 1; i <= 16; i++) {
        await call('GET', `/dashboard/circadian/table?date=2026-07-${String(i).padStart(2, '0')}`);
      }
      expect(tableCalls - beforeLru).toBe(16);
      await call('GET', '/dashboard/circadian/table?date=2026-07-01');
      expect(tableCalls - beforeLru).toBe(16);
      await call('GET', '/dashboard/circadian/table?date=2026-07-17');
      expect(tableCalls - beforeLru).toBe(17);
      await call('GET', '/dashboard/circadian/table?date=2026-07-01');
      expect(tableCalls - beforeLru).toBe(17);
      await call('GET', '/dashboard/circadian/table?date=2026-07-02');
      expect(tableCalls - beforeLru).toBe(18);

      // Settings update invalidates both status and table caches
      const updated = await call('POST', '/dashboard/circadian/settings', { curve: 'physics' });
      expect((updated.json.result as { settings: { curve: string } }).settings.curve).toBe('curve-v1');
      const statusAfterSettings = await call('GET', '/dashboard/circadian');
      expect((statusAfterSettings.json.result as { settings: { curve: string } }).settings.curve).toBe('curve-v1');
      expect(statusCalls).toBe(1);
      const tableAfterSettings = await call('GET', '/dashboard/circadian/table?date=2026-07-01');
      expect((tableAfterSettings.json.result as { activeCurve: string }).activeCurve).toBe('curve-v1');

      // Tick also invalidates both status and table caches
      await call('POST', '/dashboard/circadian/tick', {});
      const tableAfterTick = await call('GET', '/dashboard/circadian/table?date=2026-07-01');
      expect((tableAfterTick.json.result as { activeCurve: string }).activeCurve).toBe('curve-v2');

      // Failed settings update and failed tick still invalidate entries populated while in-flight
      failNextUpdate = true;
      enteredMutator = new Promise<void>((resolve) => {
        signalEnteredMutator = resolve;
      });
      updateGate = new Promise<void>((resolve) => {
        releaseUpdateGate = resolve;
      });
      const failingSettings = call('POST', '/dashboard/circadian/settings', { curve: 'broken' });
      await enteredMutator;
      const statusBeforeFail = statusCalls;
      const tableBeforeFail = tableCalls;
      await call('GET', '/dashboard/circadian');
      await call('GET', '/dashboard/circadian/table?date=2026-07-01');
      expect(statusCalls).toBe(statusBeforeFail + 1);
      expect(tableCalls).toBe(tableBeforeFail + 1);
      releaseUpdateGate?.();
      updateGate = undefined;
      expect((await failingSettings).status).toBe(400);
      await call('GET', '/dashboard/circadian');
      await call('GET', '/dashboard/circadian/table?date=2026-07-01');
      expect(statusCalls).toBe(statusBeforeFail + 2);
      expect(tableCalls).toBe(tableBeforeFail + 2);

      failNextTick = true;
      enteredMutator = new Promise<void>((resolve) => {
        signalEnteredMutator = resolve;
      });
      updateGate = new Promise<void>((resolve) => {
        releaseUpdateGate = resolve;
      });
      const failingTick = call('POST', '/dashboard/circadian/tick', {});
      await enteredMutator;
      const statusBeforeTickFail = statusCalls;
      const tableBeforeTickFail = tableCalls;
      await call('GET', '/dashboard/circadian');
      await call('GET', '/dashboard/circadian/table?date=2026-07-01');
      expect(statusCalls).toBe(statusBeforeTickFail + 1);
      expect(tableCalls).toBe(tableBeforeTickFail + 1);
      releaseUpdateGate?.();
      updateGate = undefined;
      expect((await failingTick).status).toBe(400);
      await call('GET', '/dashboard/circadian');
      await call('GET', '/dashboard/circadian/table?date=2026-07-01');
      expect(statusCalls).toBe(statusBeforeTickFail + 2);
      expect(tableCalls).toBe(tableBeforeTickFail + 2);
    } finally {
      await server.stopPrograms();
    }
  });

  it('follows same-origin and relative redirects while stripping auth on cross-origin redirects', async () => {
    const authHeaders: Array<string | undefined> = [];
    const targetServer = http.createServer((req, res) => {
      authHeaders.push(req.headers.authorization);
      if (req.url === '/redirected-health') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            daemon: true,
            protocolVersion: 2,
            connected: true,
            features: { state: true, verifiedCommands: true },
            lights: [
              {
                key: 'desk',
                name: 'Desk',
                mac: '00:11:22:33:44:55',
                address: 6,
                model: '200x-s',
                capabilities: { cct_min: 2700, cct_max: 6500, hsi_support: false },
              },
            ],
          })
        );
        return;
      }
      res.writeHead(404);
      res.end('{}');
    });
    await new Promise<void>((r) => targetServer.listen(0, '127.0.0.1', r));
    const targetPort = (targetServer.address() as { port: number }).port;

    const proxyServer = http.createServer((req, res) => {
      if (req.url === '/') {
        res.writeHead(302, { location: '/v2/health' });
        res.end();
        return;
      }
      if (req.url === '/v2/health') {
        authHeaders.push(`same-origin:${req.headers.authorization ?? 'none'}`);
        res.writeHead(307, { location: `http://127.0.0.1:${targetPort}/redirected-health` });
        res.end();
        return;
      }
      if (req.url === '/dashboard/status') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, result: { connected: true, lighting: {} } }));
        return;
      }
      res.writeHead(404);
      res.end('{}');
    });
    await new Promise<void>((r) => proxyServer.listen(0, '127.0.0.1', r));
    const proxyPort = (proxyServer.address() as { port: number }).port;

    try {
      const ctrl = await BleHttpController.connect(`http://127.0.0.1:${proxyPort}`, 'secret-key');
      expect(ctrl.getDevices()).toHaveLength(1);
      expect(authHeaders).toEqual(['same-origin:Bearer secret-key', undefined]);
    } finally {
      await new Promise<void>((r) => targetServer.close(() => r()));
      await new Promise<void>((r) => proxyServer.close(() => r()));
    }
  });
});

describe('PR 19: wake dual-stack, transitionNow stopped-fan batching, and white-only dusk batching', () => {
  it('wires link.wake() for explicit user actions and GET /dashboard/status while preserving backoff for background callers', async () => {
    const link = fakeLink();
    let wakes = 0;
    let nextRetryAt = Date.now() + 30_000;
    let wakeClearsBackoff = true;
    const wakeableLink: MeshLink = Object.assign(link, {
      wake() {
        wakes++;
        if (wakeClearsBackoff) nextRetryAt = 0;
      },
      readProductInfo: vi.fn(async () => ({
        driverSoftware: 1,
        driverHardware: 1,
        controllerSoftware: 1,
        controllerHardware: 1,
        protocolVersion: 1,
        cctMin: 2700,
        cctMax: 6500,
        effects: { manual: true, music: false, picker: false, program: false, touchbar: false },
      })),
    });
    Object.defineProperty(wakeableLink, 'connectionStatus', {
      configurable: true,
      get() {
        return {
          state: link.ready ? ('connected' as const) : ('offline' as const),
          nextRetryAt,
          lastError: link.ready ? undefined : 'No powered mesh proxy',
          resetRequired: false,
        };
      },
    });
    const setOffline = () => {
      link.ready = false;
      nextRetryAt = Date.now() + 30_000;
    };
    link.connect.mockImplementation(async () => {
      if (Date.now() < nextRetryAt) throw new BleUnavailableError('No powered mesh proxy', nextRetryAt - Date.now());
      link.ready = true;
      nextRetryAt = 0;
    });

    const controller = fastController(config, wakeableLink);

    // Background callers MUST NOT wake offline backoff.
    setOffline();
    await expect(controller.automaticCctScheduledBatch([{ key: 'desk', body: { kelvin: 4000 } }])).rejects.toThrow(
      BleUnavailableError
    );
    expect(wakes).toBe(0);

    setOffline();
    await expect(controller.dashboardSnapshot(['desk'], undefined, { background: true })).rejects.toThrow(
      BleUnavailableError
    );
    expect(wakes).toBe(0);

    // Explicit controller operations wake backoff and succeed immediately.
    setOffline();
    await expect(controller.execute('desk', 'on', {})).resolves.toMatchObject({ sleep: false });
    expect(wakes).toBe(1);

    setOffline();
    await expect(controller.batch(['desk'], 'brightness', { value: 25 })).resolves.toMatchObject({
      delivery: 'batched-unicast',
    });
    expect(wakes).toBe(2);

    setOffline();
    await expect(controller.productInfo('desk')).resolves.toBeDefined();
    expect(wakes).toBe(3);

    setOffline();
    await expect(controller.productInfoBatch(['desk', 'back'])).resolves.toHaveProperty('desk');
    expect(wakes).toBe(4);

    setOffline();
    await expect(controller.fans(['desk'])).resolves.toHaveProperty('desk');
    expect(wakes).toBe(5);

    setOffline();
    await expect(controller.snapshot(['desk'], false)).resolves.toHaveProperty('desk');
    expect(wakes).toBe(6);

    setOffline();
    await expect(controller.automaticCctBatch([{ key: 'desk', kelvin: 4000 }])).resolves.toHaveProperty('desk');
    expect(wakes).toBe(7);

    // HTTP server: explicit GET /dashboard/status wakes, while background monitor does NOT.
    wakeClearsBackoff = true;
    const server = createBleServer(controller, new LocalLibrary(), { monitor: false });
    await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
    const port = (server.address() as { port: number }).port;
    try {
      setOffline();
      const before = wakes;
      const resp = await fetch(`http://127.0.0.1:${port}/dashboard/status`);
      expect(resp.status).toBe(200);
      expect(wakes).toBeGreaterThan(before);
    } finally {
      await server.stopPrograms();
      await new Promise<void>((r) => server.close(() => r()));
    }
  });

  it('batches transitionNow stopped-fan tails into one 300ms settle sleep while enforcing thermal and LED safety', async () => {
    const fourConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'l1', name: 'L1', address: 6, mac: '', model: '200x' },
        { key: 'l2', name: 'L2', address: 10, mac: '', model: '200x' },
        { key: 'l3', name: 'L3', address: 14, mac: '', model: '200x' },
        { key: 'l4', name: 'L4', address: 18, mac: '', model: '200x' },
      ],
    };
    const link = fakeLink();
    for (const light of fourConfig.lights) {
      link.states.set(light.address, {
        sleep: false,
        intensity: 400,
        mode: 'cct',
        cct: 5000,
        observedAt: new Date().toISOString(),
      });
      link.fans.set(light.address, {
        mode: FAN_MODES.smart,
        speed: 1200,
        temperature: 34,
        highTemperature: false,
        supported: {
          silent: true,
          low: true,
          medium: true,
          high: true,
          off: true,
          max: true,
          smart: true,
          manual: true,
        },
      });
    }
    const delays: number[] = [];
    const controller = new VerifiedController(fourConfig, link, undefined, {
      delayMs: async (ms) => {
        delays.push(ms);
      },
    });
    const targets: Record<string, FixtureState> = {};
    for (const light of fourConfig.lights) {
      targets[light.key] = {
        sleep: true,
        intensity: 0,
        mode: 'cct',
        cct: 5000,
        fan: { mode: 'off' },
        observedAt: new Date().toISOString(),
      };
    }

    const res = await controller.transitionScene(targets, 0.5);
    expect(delays.filter((ms) => ms === 300)).toHaveLength(1);
    expect(link.readFan).toHaveBeenCalledTimes(12); // 4 initial + 4 fresh post-fade pre-stop + 4 batched verify
    for (const light of fourConfig.lights) {
      expect(res.states[light.key].sleep).toBe(true);
      expect(res.states[light.key].fan).toEqual({ mode: 'off' });
      expect(link.fans.get(light.address)?.mode).toBe(FAN_MODES.off);
    }

    // Safety: rejecting stopped fan on an emitting scene never sends a fan-off packet.
    const sendsBefore = link.send.mock.calls.length;
    await expect(
      controller.transitionScene(
        {
          l1: {
            sleep: false,
            intensity: 300,
            mode: 'cct',
            cct: 5000,
            fan: { mode: 'off' },
            observedAt: new Date().toISOString(),
          },
        },
        0.5
      )
    ).rejects.toThrow(/Stopped fan cannot accompany an emitting scene/);
    expect(link.send.mock.calls.length).toBe(sendsBefore);
  });

  it('batches white-only dusk park+off in automaticCctScheduledBatch & automaticCctBatch with 1 fsync and isolates faults', async () => {
    const fourWhiteConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'w1', name: 'White 1', address: 6, mac: '', model: '200x' },
        { key: 'w2', name: 'White 2', address: 10, mac: '', model: '200x' },
        { key: 'w3', name: 'White 3', address: 14, mac: '', model: '200x' },
        { key: 'w4', name: 'White 4', address: 18, mac: '', model: '200x' },
      ],
    };

    for (const mode of ['scheduled', 'batch'] as const) {
      const link = fakeLink();
      for (const light of fourWhiteConfig.lights) {
        link.states.set(light.address, {
          sleep: false,
          intensity: 500,
          mode: 'cct',
          cct: 5600,
          observedAt: new Date().toISOString(),
        });
      }
      let runtimeWrites = 0;
      const autoOff = new Set<string>();
      const steady = new Map<string, FixtureState>();
      const history: SteadyHistory = {
        getSteady: (k) => steady.get(k),
        saveSteady: (k, s) => {
          runtimeWrites++;
          steady.set(k, s);
        },
        getAutomaticOff: (k) => autoOff.has(k),
        setAutomaticOff: (k, v) => {
          runtimeWrites++;
          if (v) autoOff.add(k);
          else autoOff.delete(k);
        },
        updateRuntime: (patch) => {
          runtimeWrites++;
          if (patch.steady) for (const [k, v] of Object.entries(patch.steady)) steady.set(k, v);
          if (patch.automaticOff) {
            for (const [k, v] of Object.entries(patch.automaticOff)) {
              if (v) autoOff.add(k);
              else autoOff.delete(k);
            }
          }
        },
      };
      const delays: number[] = [];
      const controller = new VerifiedController(fourWhiteConfig, link, history, {
        delayMs: async (ms) => {
          delays.push(ms);
        },
      });

      if (mode === 'scheduled') {
        const out = await controller.automaticCctScheduledBatch(
          fourWhiteConfig.lights.map((l) => ({ key: l.key, body: { kelvin: 2000, brightness: 20 } }))
        );
        for (const l of fourWhiteConfig.lights) {
          expect(out[l.key]).toMatchObject({ ok: true, result: { skipped: false, strategy: 'off' } });
          expect(link.states.get(l.address)?.cct).toBe(2700);
          expect(link.states.get(l.address)?.sleep).toBe(true);
          expect(autoOff.has(l.key)).toBe(true);
        }
      } else {
        const out = await controller.automaticCctBatch(
          fourWhiteConfig.lights.map((l) => ({ key: l.key, kelvin: 2000, brightness: 20 }))
        );
        for (const l of fourWhiteConfig.lights) {
          expect(out[l.key]).toMatchObject({ skipped: false, strategy: 'off' });
          expect(link.states.get(l.address)?.cct).toBe(2700);
          expect(link.states.get(l.address)?.sleep).toBe(true);
          expect(autoOff.has(l.key)).toBe(true);
        }
      }
      // 1 shared 200ms settle for park + 1 shared 200ms settle for off (not 2*N = 8!).
      expect(delays.filter((ms) => ms === 200)).toHaveLength(2);
      // Single batched runtime commit (1 fsync instead of 3*N = 12!).
      expect(runtimeWrites).toBe(1);
    }

    // Fault isolation: if w2 fails park write, w2 STILL powers off + sets automaticOff, reports error for w2,
    // while w1/w3/w4 all succeed cleanly.
    const faultLink = fakeLink();
    for (const light of fourWhiteConfig.lights) {
      faultLink.states.set(light.address, {
        sleep: false,
        intensity: 500,
        mode: 'cct',
        cct: 5600,
        observedAt: new Date().toISOString(),
      });
    }
    const origSend = faultLink.send.getMockImplementation();
    if (!origSend) throw new Error('missing send');
    faultLink.send.mockImplementation(async (address: number, payload: Buffer) => {
      // Fail CCT park (0x82) for w2 (address 10), allow power-off (0x8c)
      if (address === 10 && payload[9] === 0x82) {
        throw new Error('simulated park write failure');
      }
      await origSend(address, payload);
    });
    const autoOffFault = new Set<string>();
    const faultHistory: SteadyHistory = {
      getSteady: () => undefined,
      saveSteady: () => undefined,
      getAutomaticOff: (k) => autoOffFault.has(k),
      setAutomaticOff: (k, v) => {
        if (v) autoOffFault.add(k);
        else autoOffFault.delete(k);
      },
      updateRuntime: (patch) => {
        if (patch.automaticOff) {
          for (const [k, v] of Object.entries(patch.automaticOff)) {
            if (v) autoOffFault.add(k);
            else autoOffFault.delete(k);
          }
        }
      },
    };
    const faultCtrl = new VerifiedController(fourWhiteConfig, faultLink, faultHistory, {
      delayMs: async () => undefined,
    });
    const faultOut = await faultCtrl.automaticCctBatch(
      fourWhiteConfig.lights.map((l) => ({ key: l.key, kelvin: 2000, brightness: 20 }))
    );
    expect(faultOut.w1).toMatchObject({ skipped: false, strategy: 'off' });
    expect(faultOut.w3).toMatchObject({ skipped: false, strategy: 'off' });
    expect(faultOut.w4).toMatchObject({ skipped: false, strategy: 'off' });
    expect('error' in faultOut.w2).toBe(true);
    expect(faultLink.states.get(10)?.sleep).toBe(true);
    expect(autoOffFault.has('w2')).toBe(true);
  });

  it('persists automaticOff for white-only lights verified in parallel fastVerify when a sibling fails with BleUnavailableError or abort', async () => {
    const twoWhiteConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'l1', name: 'White 1', address: 6, mac: '', model: '200x-s' },
        { key: 'l2', name: 'White 2', address: 10, mac: '', model: '200x-s' },
      ],
    };

    for (const mode of ['unavailable', 'abort'] as const) {
      const dir = mkdtempSync(path.join(tmpdir(), `amaran-fastverify-off-${mode}-`));
      dirs.push(dir);
      const lib = new LocalLibrary(dir);
      const link = fakeLink();
      for (const light of twoWhiteConfig.lights) {
        const state = link.states.get(light.address);
        if (state) {
          state.sleep = false;
          state.cct = 2700; // already parked at cct_min so batch goes straight to offPrepared
          state.intensity = 500;
        }
      }
      const abort = new AbortController();
      const origReadState = link.readState.getMockImplementation();
      if (!origReadState) throw new Error('Missing readState');
      let l2Reads = 0;
      link.readState.mockImplementation(async (address: number) => {
        if (address === 10) {
          l2Reads++;
          if (l2Reads === 2) {
            // 1st read is Phase 1 pre-read; 2nd read is offPrepared fastVerify
            if (mode === 'abort') {
              // Let l1 fastVerify settle first before aborting on l2
              await Promise.resolve();
              abort.abort(new Error('aborted during off fastVerify'));
              throw abort.signal.reason;
            }
            throw new BleUnavailableError('BLE link lost during off fastVerify', 1000);
          }
        }
        return origReadState(address);
      });

      const ctrl = fastController(twoWhiteConfig, link, lib);
      const call = ctrl.automaticCctBatch(
        [
          { key: 'l1', kelvin: 2000, brightness: 50 },
          { key: 'l2', kelvin: 2000, brightness: 50 },
        ],
        abort.signal
      );
      if (mode === 'abort') {
        await expect(call).rejects.toThrow('aborted during off fastVerify');
      } else {
        await expect(call).rejects.toBeInstanceOf(BleUnavailableError);
      }

      const persisted = JSON.parse(readFileSync(path.join(dir, 'library.json'), 'utf8')) as {
        automaticOff?: Record<string, boolean>;
      };
      expect(persisted.automaticOff?.l1).toBe(true);
      const reloaded = new LocalLibrary(dir);
      expect(reloaded.getAutomaticOff('l1')).toBe(true);
    }
  });

  it('refreshes fan telemetry after transitionNow fade and blocks stopped cooling if thermal protection activates mid-fade', async () => {
    const twoConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'l1', name: 'L1', address: 6, mac: '', model: '200x' },
        { key: 'l2', name: 'L2', address: 10, mac: '', model: '200x' },
      ],
    };
    const link = fakeLink();
    for (const light of twoConfig.lights) {
      link.states.set(light.address, {
        sleep: false,
        intensity: 400,
        mode: 'cct',
        cct: 5000,
        observedAt: new Date().toISOString(),
      });
      link.fans.set(light.address, {
        mode: FAN_MODES.smart,
        speed: 1200,
        temperature: 34,
        highTemperature: false,
        supported: {
          silent: true,
          low: true,
          medium: true,
          high: true,
          off: true,
          max: true,
          smart: true,
          manual: true,
        },
      });
    }
    const origSend = link.send.getMockImplementation();
    if (!origSend) throw new Error('Missing send');
    const fanStopSends: number[] = [];
    link.send.mockImplementation(async (address: number, payload: Buffer) => {
      if (payload[9] === 0x89) fanStopSends.push(address);
      await origSend(address, payload);
      // Simulate thermal protection tripping on l2 during the lighting fade!
      if (address === 10 && payload[9] === 0x82) {
        const fan = link.fans.get(10);
        if (fan) fan.highTemperature = true;
      }
    });

    const controller = fastController(twoConfig, link);
    const targets: Record<string, FixtureState> = {};
    for (const light of twoConfig.lights) {
      targets[light.key] = {
        sleep: true,
        intensity: 0,
        mode: 'cct',
        cct: 5000,
        fan: { mode: 'off' },
        observedAt: new Date().toISOString(),
      };
    }

    await expect(controller.transitionScene(targets, 0.5)).rejects.toThrow(/Thermal protection is active/);
    expect(fanStopSends).toEqual([]);
  });

  it('reconciles partially sent off commands on mid-send cancellation and BleUnavailableError without marking unsent lights', async () => {
    const twoWhiteConfig: MeshConfig = {
      ...config,
      lights: [
        { key: 'l1', name: 'White 1', address: 6, mac: '', model: '200x-s' },
        { key: 'l2', name: 'White 2', address: 10, mac: '', model: '200x-s' },
      ],
    };

    for (const mode of ['abort', 'unavailable'] as const) {
      const dir = mkdtempSync(path.join(tmpdir(), `amaran-midsend-off-${mode}-`));
      dirs.push(dir);
      const lib = new LocalLibrary(dir);
      const link = fakeLink();
      for (const light of twoWhiteConfig.lights) {
        const state = link.states.get(light.address);
        if (state) {
          state.sleep = false;
          state.cct = 2700; // already parked so batch enters offPrepared directly
          state.intensity = 500;
        }
      }
      const abort = new AbortController();
      const origSend = link.send.getMockImplementation();
      if (!origSend) throw new Error('Missing send');
      link.send.mockImplementation(async (address: number, payload: Buffer) => {
        if (address === 10 && payload[9] === 0x8c) {
          if (mode === 'abort') {
            abort.abort(new Error('cancelled mid-send on l2'));
            throw abort.signal.reason;
          }
          link.ready = false;
          throw new BleUnavailableError('BLE link dropped mid-send on l2', 1000);
        }
        await origSend(address, payload);
      });

      const ctrl = fastController(twoWhiteConfig, link, lib);
      const call = ctrl.automaticCctBatch(
        [
          { key: 'l1', kelvin: 2000, brightness: 50 },
          { key: 'l2', kelvin: 2000, brightness: 50 },
        ],
        abort.signal
      );
      if (mode === 'abort') {
        await expect(call).rejects.toThrow('cancelled mid-send on l2');
      } else {
        await expect(call).rejects.toBeInstanceOf(BleUnavailableError);
      }

      const persisted = JSON.parse(readFileSync(path.join(dir, 'library.json'), 'utf8')) as {
        automaticOff?: Record<string, boolean>;
        steady?: Record<string, FixtureState>;
      };
      expect(persisted.automaticOff?.l1).toBe(true);
      expect(persisted.automaticOff?.l2).toBeUndefined();
      expect(persisted.steady?.l1?.cct).toBe(2700);
      const reloaded = new LocalLibrary(dir);
      expect(reloaded.getAutomaticOff('l1')).toBe(true);
      expect(reloaded.getAutomaticOff('l2')).toBe(false);
    }
  });
});
