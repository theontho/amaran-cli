import { mkdtempSync, rmSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { MESH_PIPELINE_WIDTH, mapBounded } from '../ble/async.js';
import { CircadianScheduler } from '../ble/circadianScheduler.js';
import { VerifiedController } from '../ble/controller.js';
import { aesBlock, cmac, MeshCrypto } from '../ble/crypto.js';
import { LocalLibrary } from '../ble/library.js';
import { NativeGroups } from '../ble/nativeGroups.js';
import { createBleServer } from '../ble/server.js';
import { atomicJson, type MeshConfig, SequenceStore } from '../ble/storage.js';
import { FAN_MODES, type FanState, type FixtureState } from '../ble/telink.js';
import { MeshTransport } from '../ble/transport.js';

const NET_KEY = '7dd7364cd842ad18c17c2b820c84c3d6';
const APP_KEY = '63964771734fbd76e3b40519d1d94a48';
const NETWORK_ID = '3ecaff672f673370';

const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
  vi.restoreAllMocks();
  vi.useRealTimers();
});

function makeConfig(n: number, allColor = false): MeshConfig {
  return {
    netKey: NET_KEY,
    appKey: APP_KEY,
    source: 32766,
    lights: Array.from({ length: n }, (_, i) => ({
      key: `light-${i + 1}`,
      name: `Light ${i + 1}`,
      address: 10 + i,
      mac: `AA:BB:CC:DD:EE:${(i + 1).toString(16).padStart(2, '0')}`,
      model: allColor || i % 2 === 0 ? '150c' : '200x-s',
      deviceKey: '00112233445566778899aabbccddeeff',
    })),
  };
}

function makeTrackedLink(config: MeshConfig, rttMs = 15, opts: { offline?: Set<number>; initialSleep?: boolean } = {}) {
  const states = new Map<number, FixtureState>();
  const fans = new Map<number, FanState>();
  const offline = opts.offline ?? new Set<number>();
  for (const light of config.lights) {
    states.set(light.address, {
      sleep: opts.initialSleep ?? false,
      intensity: 500,
      mode: 'cct',
      cct: 4000,
      gm: light.model === '150c' ? 0 : undefined,
      observedAt: '2026-01-01T00:00:00.000Z',
    });
    fans.set(light.address, {
      mode: FAN_MODES.smart,
      speed: 1000,
      temperature: 35,
      highTemperature: false,
      supported: { manual: true, smart: true, max: true, off: true, high: true, medium: true, low: true, silent: true },
    });
  }
  let inFlightReads = 0;
  let maxInFlightReads = 0;
  let stateReads = 0;
  let fanReads = 0;
  let writes = 0;
  const readyListeners = new Set<(ready: boolean) => void>();
  const link = {
    ready: true,
    states,
    fans,
    get stateReads() {
      return stateReads;
    },
    get fanReads() {
      return fanReads;
    },
    get writes() {
      return writes;
    },
    get maxInFlightReads() {
      return maxInFlightReads;
    },
    resetCounters() {
      stateReads = 0;
      fanReads = 0;
      writes = 0;
      maxInFlightReads = 0;
    },
    subscribeReady(listener: (ready: boolean) => void) {
      readyListeners.add(listener);
      return () => {
        readyListeners.delete(listener);
      };
    },
    connect: vi.fn(async () => {
      link.ready = true;
      for (const listener of [...readyListeners]) listener(true);
    }),
    disconnect: vi.fn(async () => {
      link.ready = false;
      for (const listener of [...readyListeners]) listener(false);
    }),
    send: vi.fn(async (address: number, payload: Buffer) => {
      writes++;
      const targets = address === 0xffff ? config.lights.map((l) => l.address) : [address];
      const op = payload[9];
      const bits = payload.readBigUInt64LE() | (BigInt(payload[8]) << 64n);
      const field = (offset: bigint, mask: bigint) => Number((bits >> offset) & mask);
      for (const addr of targets) {
        if (offline.has(addr)) continue;
        const st = states.get(addr);
        const fn = fans.get(addr);
        if (!st || !fn) continue;
        if (op === 0x8c) st.sleep = field(64n, 1n) === 0;
        else if (op === 0x8f) st.intensity = field(62n, 1023n);
        else if (op === 0x82) {
          st.sleep = false;
          st.mode = 'cct';
          st.intensity = field(62n, 1023n);
          st.cct = field(52n, 1023n) * 10;
          if (st.gm !== undefined) st.gm = (field(45n, 127n) - 10) * 10;
        } else if (op === 0x81) {
          st.sleep = false;
          st.mode = 'hsi';
          st.intensity = field(62n, 1023n);
          st.hue = field(53n, 511n);
          st.sat = field(46n, 127n);
        } else if (op === 0x89) {
          fn.mode = field(64n, 255n);
          fn.speed = field(48n, 65535n);
        }
      }
    }),
    readState: vi.fn(async (address: number) => {
      stateReads++;
      inFlightReads++;
      if (inFlightReads > maxInFlightReads) maxInFlightReads = inFlightReads;
      try {
        if (rttMs > 0) await delay(rttMs);
        if (offline.has(address)) throw new Error('BLE access response timed out');
        const state = states.get(address);
        if (!state) throw new Error(`Missing fixture ${address}`);
        return { ...state, observedAt: new Date().toISOString() };
      } finally {
        inFlightReads--;
      }
    }),
    readFan: vi.fn(async (address: number) => {
      fanReads++;
      if (rttMs > 0) await delay(rttMs);
      if (offline.has(address)) throw new Error('BLE access response timed out');
      const fan = fans.get(address);
      if (!fan) throw new Error(`Missing fan ${address}`);
      return { ...fan, supported: { ...fan.supported } };
    }),
  };
  return link;
}

describe('PR 9 BLE pipeline, crypto reuse, library saves, and server safety', () => {
  it('reuses persistent OpenSSL AES-128-ECB ciphers with bit-exact CMAC, advertisement, beacon, and network PDU parity', () => {
    const crypto = new MeshCrypto(NET_KEY, APP_KEY);
    // Reference CMAC using one-shot aesBlock (RFC 4493) across empty, partial, single, and multi-block messages
    const referenceCmac = (key: Buffer, msg: Buffer): Buffer => {
      const dbl = (b: Buffer) => {
        const out = Buffer.alloc(16);
        for (let i = 0; i < 16; i++) out[i] = (b[i] << 1) | ((b[i + 1] ?? 0) >> 7);
        if (b[0] & 128) out[15] ^= 0x87;
        return out;
      };
      const k1 = dbl(aesBlock(key, Buffer.alloc(16)));
      const k2 = dbl(k1);
      const complete = msg.length > 0 && msg.length % 16 === 0;
      const count = Math.max(1, Math.ceil(msg.length / 16));
      let state: Buffer = Buffer.alloc(16);
      for (let i = 0; i < count; i++) {
        const block = Buffer.alloc(16);
        msg.copy(block, 0, i * 16, (i + 1) * 16);
        if (i === count - 1) {
          if (!complete) block[msg.length % 16] = 128;
          const sub = complete ? k1 : k2;
          for (let j = 0; j < 16; j++) block[j] ^= sub[j];
        }
        for (let j = 0; j < 16; j++) block[j] ^= state[j];
        state = aesBlock(key, block);
      }
      return state;
    };

    const testKey = Buffer.from(NET_KEY, 'hex');
    for (const len of [0, 1, 13, 15, 16, 17, 32, 33]) {
      const msg = Buffer.alloc(len, len + 7);
      expect(cmac(testKey, msg)).toEqual(referenceCmac(testKey, msg));
    }

    // Verify repeated matchesAdvertisement and readBeacon calls remain bit-exact and stateless
    const s1 = (t: string) => referenceCmac(Buffer.alloc(16), Buffer.from(t));
    const beaconKey = referenceCmac(referenceCmac(s1('nkbk'), testKey), Buffer.from('id128\x01'));
    const identityKey = referenceCmac(referenceCmac(s1('nkik'), testKey), Buffer.from('id128\x01'));

    for (const iv of [0, 1, 42, 0x12345678]) {
      const body = Buffer.alloc(14);
      body[0] = 1;
      body[1] = 0;
      crypto.networkId.copy(body, 2);
      body.writeUInt32BE(iv, 10);
      const sig = referenceCmac(beaconKey, body.subarray(1, 14)).subarray(0, 8);
      expect(crypto.readBeacon(Buffer.concat([body, sig]))).toBe(iv);
    }

    const addrs = Array.from({ length: 20 }, (_, i) => 10 + i);
    for (const targetAddr of [10, 19, 29]) {
      const rand = Buffer.from([1, 2, 3, 4, 5, 6, 7, targetAddr]);
      const input = Buffer.alloc(16);
      rand.copy(input, 6);
      input.writeUInt16BE(targetAddr, 14);
      const hash = aesBlock(identityKey, input).subarray(8);
      const adv = Buffer.concat([Buffer.from([1]), hash, rand]);
      expect(crypto.matchesAdvertisement(adv, addrs)).toBe(true);
      expect(crypto.matchesAdvertisement(adv, [99, 100])).toBe(false);
    }

    // Verify network PDU round-trip across multiple sequential calls (persistent privacy ECB)
    for (let seq = 1; seq <= 20; seq++) {
      const pdu = crypto.network({
        source: 32766,
        destination: 10 + (seq % 5),
        sequence: seq,
        iv: seq % 3,
        control: false,
        transport: Buffer.from([0x40 | crypto.aid, 1, 2, 3, 4, 5, 6, 7]),
      });
      const decoded = crypto.readNetwork(pdu, seq % 3);
      expect(decoded.sequence).toBe(seq);
      expect(decoded.destination).toBe(10 + (seq % 5));
    }
  });

  it('validates incrementally in LocalLibrary, enforces 128-entry cap, and indexes importLibrary accurately', () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-lib-inc-'));
    dirs.push(dir);
    const lib = new LocalLibrary(dir);
    const state: FixtureState = {
      sleep: false,
      intensity: 500,
      mode: 'cct',
      cct: 5000,
      gm: 0,
      observedAt: '2026-01-01T12:00:00.000Z',
    };
    for (let i = 0; i < 128; i++) {
      lib.save('scenes', `Scene ${i}`, { 'light-1': state });
    }
    expect(() => lib.save('scenes', 'Scene 128', { 'light-1': state })).toThrow();
    // Updating an existing entry at cap succeeds
    const updated = lib.save('scenes', 'Scene 0 Updated', { 'light-1': { ...state, cct: 4200 } }, 'Scene 0');
    expect(updated.name).toBe('Scene 0 Updated');
    // Deleting frees a slot
    lib.delete('scenes', 'Scene 1');
    expect(lib.list('scenes')).toHaveLength(127);

    // Import conflict, dry-run, unchanged, replace
    const existing = lib.find('scenes', 'Scene 0 Updated');
    const dry = lib.importLibrary(
      {
        groups: [{ id: 'group:g1', name: 'Desk Group', members: ['light-1'] }],
        entries: [{ collection: 'scenes', entry: existing }],
      },
      false,
      false
    );
    expect(dry).toEqual({ applied: false, created: 1, updated: 0, unchanged: 1 });
    expect(lib.groups()).toHaveLength(0);

    const applied = lib.importLibrary(
      {
        groups: [{ id: 'group:g1', name: 'Desk Group', members: ['light-1'] }],
        entries: [
          { collection: 'scenes', entry: { ...existing, states: { 'light-1': { ...state, cct: 4600 } } } },
          {
            collection: 'presets',
            entry: { id: 'p-1', name: 'Warm Preset', states: { 'light-1': state } },
          },
        ],
      },
      true,
      true
    );
    expect(applied).toEqual({ applied: true, created: 2, updated: 1, unchanged: 0 });
    const reloaded = new LocalLibrary(dir);
    expect(reloaded.groups().map((g) => g.name)).toEqual(['Desk Group']);
    expect(reloaded.find('scenes', 'Scene 0 Updated').states['light-1'].cct).toBe(4600);
    expect(reloaded.find('presets', 'Warm Preset').id).toBe('p-1');
  });

  it('skips redundant pre-reads in batch() for self-contained actions while preserving pre-reads for relative/effect actions', async () => {
    const cfg = makeConfig(12, true);
    const link = makeTrackedLink(cfg, 10);
    link.ready = false;
    const lib = new LocalLibrary();
    const updateSpy = vi.spyOn(lib, 'updateRuntime');
    const ctrl = new VerifiedController(cfg, link, lib, { delayMs: async () => undefined });
    const keys = cfg.lights.map((l) => l.key);

    // Explicit CCT with brightness + gm on color models -> 0 pre-reads, connects automatically, 1 disk commit!
    await ctrl.batch(keys, 'cct', { kelvin: 5200, brightness: 70, gm: 0 });
    expect(link.connect).toHaveBeenCalledOnce();
    expect(link.stateReads).toBe(12); // verify readback only, ZERO pre-reads!
    expect(link.maxInFlightReads).toBeGreaterThan(1);
    expect(link.maxInFlightReads).toBeLessThanOrEqual(MESH_PIPELINE_WIDTH);
    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(lib.getSteady('light-1')?.cct).toBe(5200);

    // Self-contained on / off / brightness / explicit HSI -> 0 pre-reads
    link.resetCounters();
    await ctrl.batch(keys, 'brightness', { value: 30 });
    expect(link.stateReads).toBe(12);

    link.resetCounters();
    await ctrl.batch(keys, 'hsi', { hue: 180, saturation: 80, brightness: 40 });
    expect(link.stateReads).toBe(12);

    // Relative / omitted-param actions MUST still pre-read!
    link.resetCounters();
    await ctrl.batch(keys, 'toggle', {});
    expect(link.stateReads).toBe(24); // 12 pre-reads + 12 verify reads

    link.resetCounters();
    await ctrl.batch(keys, 'cct', { kelvin: 4800 }); // omitted brightness & gm -> pre-read required
    expect(link.stateReads).toBe(24);
  });

  it('pipelines dashboardSnapshot, snapshot, NativeGroups.inspect, POST /fans, transitionNow, and automaticCctBatch with bounded concurrency', async () => {
    const cfg = makeConfig(12);
    const keys = cfg.lights.map((l) => l.key);
    const sleepCalls: number[] = [];
    const link = makeTrackedLink(cfg, 10);
    const lib = new LocalLibrary();
    const updateSpy = vi.spyOn(lib, 'updateRuntime');
    const ctrl = new VerifiedController(cfg, link, lib, {
      delayMs: async (ms) => {
        sleepCalls.push(ms);
      },
    });

    // 1. dashboardSnapshot preserves deterministic order & bounds concurrency
    const dash = await ctrl.dashboardSnapshot();
    expect(Object.keys(dash.lighting)).toEqual(keys);
    expect(Object.keys(dash.fans)).toEqual(keys);
    expect(link.maxInFlightReads).toBeGreaterThan(1);
    expect(link.maxInFlightReads).toBeLessThanOrEqual(MESH_PIPELINE_WIDTH);

    // 2. snapshot preserves deterministic order & bounds concurrency
    link.resetCounters();
    const snap = await ctrl.snapshot();
    expect(Object.keys(snap)).toEqual(keys);
    expect(link.maxInFlightReads).toBeGreaterThan(1);
    expect(link.maxInFlightReads).toBeLessThanOrEqual(MESH_PIPELINE_WIDTH);

    // 3. Batched fans() uses ONE shared 300ms sleep and 2 fan reads per light (pre-read + verify)
    link.resetCounters();
    sleepCalls.length = 0;
    const fanRes = await ctrl.fans(keys, 'silent');
    expect(Object.keys(fanRes)).toEqual(keys);
    expect(fanRes['light-1'].mode).toBe(FAN_MODES.silent);
    expect(link.fanReads).toBe(24);
    expect(sleepCalls).toEqual([300]);

    // 4. transitionNow() direct verify tail avoids redundant restoreNow writes/fan-reads
    link.resetCounters();
    sleepCalls.length = 0;
    const trans = await ctrl.transition(keys, 'cct', { kelvin: 5000, brightness: 80 }, 0.5);
    expect(Object.keys(trans.states)).toEqual(keys);
    expect(link.writes).toBe(12); // 1 step = 12 writes (not 24!)
    expect(link.fanReads).toBe(12); // pre-check once (not 24!)
    expect(link.stateReads).toBe(24); // pre-read + direct verify (not 36!)

    // 5. CircadianScheduler uses automaticCctBatch: 1 disk commit & 1 shared 200ms sleep
    await ctrl.override(keys, 0);
    link.resetCounters();
    sleepCalls.length = 0;
    updateSpy.mockClear();
    const sched = new CircadianScheduler({
      controller: ctrl,
      lights: cfg.lights,
      loadConfig: () => ({ circadianDaemon: { enabled: true, intervalSeconds: 60 } }),
      calculate: async () => ({ result: { cct: 4400 }, percent: 60 }) as never,
      log: () => undefined,
    });
    await sched.runOnce();
    expect(sched.state().lastLights?.map((l) => l.key)).toEqual(keys);
    expect(sched.state().lastLights?.every((l) => l.outcome === 'cct')).toBe(true);
    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(sleepCalls).toEqual([200]);

    // 6. NativeGroups.inspect pipelines with bounded concurrency and preserves light order
    let cfgInFlight = 0;
    let maxCfgInFlight = 0;
    const ng = new NativeGroups(
      cfg,
      {
        configuration: async (address, request) => {
          cfgInFlight++;
          if (cfgInFlight > maxCfgInFlight) maxCfgInFlight = cfgInFlight;
          await delay(8);
          cfgInFlight--;
          if (request[0] === 0x80 && request[1] === 0x08)
            return Buffer.from([
              0x02, 0x00, 0x11, 0x02, 0x01, 0x00, 0x02, 0x00, 0x0a, 0x00, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
              0x10,
            ]);
          if (request[0] === 0x80 && request[1] === 0x4b) {
            const b = Buffer.alloc(9);
            b[0] = 0x80;
            b[1] = 0x4c;
            b.writeUInt16LE(address, 3);
            b.writeUInt16LE(0x1000, 5);
            return b;
          }
          if (request[0] === 0x80 && request[1] === 0x29) {
            const b = Buffer.alloc(7);
            b[0] = 0x80;
            b[1] = 0x2a;
            b.writeUInt16LE(address, 3);
            b.writeUInt16LE(0x1000, 5);
            return b;
          }
          return Buffer.from([0x80, 0x17, 0x00, 0x00, 0x00, 0x00]);
        },
      },
      new LocalLibrary()
    );
    const inspected = await ng.inspect();
    expect(inspected.map((item) => item.key)).toEqual(keys);
    expect(maxCfgInFlight).toBeGreaterThan(1);
  });

  it('gates idle 10s monitor polling when 0 clients are connected and wakes immediately on SSE connect', async () => {
    vi.useFakeTimers();
    const cfg = makeConfig(2);
    const link = makeTrackedLink(cfg, 0);
    const ctrl = new VerifiedController(cfg, link, undefined, { delayMs: async () => undefined });
    const server = createBleServer(ctrl, new LocalLibrary(), { monitor: true });
    await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
    try {
      // Startup initial refresh runs once
      await vi.advanceTimersByTimeAsync(10);
      expect(link.stateReads).toBe(2);

      // 30s with 0 SSE clients and 0 dashboard HTTP reads -> ZERO idle BLE polls!
      await vi.advanceTimersByTimeAsync(30_000);
      expect(link.stateReads).toBe(2);
    } finally {
      server.stopMonitoring();
      await ctrl.stop();
      await new Promise<void>((r) => server.close(() => r()));
      vi.useRealTimers();
    }

    // Real-timer check: connecting /events wakes idle monitor immediately
    const link2 = makeTrackedLink(cfg, 5);
    const ctrl2 = new VerifiedController(cfg, link2, undefined, { delayMs: async () => undefined });
    const server2 = createBleServer(ctrl2, new LocalLibrary(), { monitor: true });
    await new Promise<void>((r) => server2.listen(0, '127.0.0.1', r));
    const port = (server2.address() as net.AddressInfo).port;
    const ac = new AbortController();
    try {
      await vi.waitFor(() => expect(link2.stateReads).toBe(2));
      const beforeSse = link2.stateReads;
      const res = await fetch(`http://127.0.0.1:${port}/events`, { signal: ac.signal });
      expect(res.status).toBe(200);
      await vi.waitFor(() => expect(link2.stateReads).toBeGreaterThan(beforeSse), { timeout: 1000 });
      ac.abort();
    } finally {
      server2.stopMonitoring();
      await ctrl2.stop();
      await new Promise<void>((r) => server2.close(() => r()));
    }
  });

  it('multiplexes /health?wait without MaxListenersExceededWarning and evicts stalled SSE clients', async () => {
    const warnings: string[] = [];
    const onWarning = (w: Error) => warnings.push(`${w.name}: ${w.message}`);
    process.on('warning', onWarning);

    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-health-'));
    dirs.push(dir);
    atomicJson(path.join(dir, 'sequence.json'), { networkId: NETWORK_ID, source: 32766, next: 128 });
    const cfg = makeConfig(20);
    const seqs = new SequenceStore(dir, NETWORK_ID, cfg.source);
    const transport = new MeshTransport(cfg, seqs);
    const ctrl = new VerifiedController(cfg, transport);
    const server = createBleServer(ctrl, new LocalLibrary(), { monitor: false });
    await new Promise<void>((r) => server.listen(0, '127.0.0.1', r));
    const port = (server.address() as net.AddressInfo).port;
    try {
      await Promise.all(
        Array.from({ length: 20 }, () => fetch(`http://127.0.0.1:${port}/health?wait=80`).then((r) => r.text()))
      );
      await delay(30);
      expect(warnings.filter((w) => w.includes('MaxListeners'))).toEqual([]);
    } finally {
      process.off('warning', onWarning);
      await new Promise<void>((r) => server.close(() => r()));
      seqs.close();
    }

    // Stalled SSE client eviction test
    const link = makeTrackedLink(cfg, 0);
    const ctrl2 = new VerifiedController(cfg, link, undefined, { delayMs: async () => undefined });
    const server2 = createBleServer(ctrl2, new LocalLibrary(), { monitor: false });
    let sseRes: import('node:http').ServerResponse | undefined;
    server2.on('request', (req, res) => {
      if (req.url === '/events') sseRes = res;
    });
    await new Promise<void>((r) => server2.listen(0, '127.0.0.1', r));
    const port2 = (server2.address() as net.AddressInfo).port;
    const sock = net.createConnection(port2, '127.0.0.1');
    try {
      await new Promise<void>((r) => sock.once('connect', r));
      sock.pause();
      sock.write(`GET /events HTTP/1.1\r\nHost: 127.0.0.1:${port2}\r\n\r\n`);
      await vi.waitFor(() => expect(sseRes).toBeDefined());
      for (let i = 0; i < 2000; i++) {
        await fetch(`http://127.0.0.1:${port2}/dashboard/status`).then((r) => r.text());
        if (sseRes?.destroyed) break;
      }
      expect(sseRes?.destroyed).toBe(true);
    } finally {
      sock.destroy();
      await ctrl2.stop();
      await new Promise<void>((r) => server2.close(() => r()));
    }
  });

  it('respects abort signals and deterministic ordering in mapBounded', async () => {
    const out = await mapBounded([3, 1, 2, 4], 2, async (n) => {
      await delay(n * 5);
      return n * 10;
    });
    expect(out).toEqual([30, 10, 20, 40]);

    const ac = new AbortController();
    ac.abort(new Error('stop'));
    await expect(mapBounded([1, 2, 3], 2, async (n) => n, ac.signal)).rejects.toThrow('stop');
  });

  it('pre-reads simulated-cct when brightness or native-range gm is omitted so fixture brightness is preserved', async () => {
    const cfg = makeConfig(2, true);
    const link = makeTrackedLink(cfg, 0);
    for (const light of cfg.lights) {
      link.states.set(light.address, {
        sleep: false,
        intensity: 700,
        mode: 'cct',
        cct: 4000,
        gm: 30,
        observedAt: '2026-01-01T00:00:00.000Z',
      });
    }
    const ctrl = new VerifiedController(cfg, link, new LocalLibrary(), { delayMs: async () => undefined });

    // Below native CCT range with brightness omitted -> MUST pre-read and preserve 70% (700), NOT zero it!
    link.resetCounters();
    const res = await ctrl.batch(['light-1'], 'simulated-cct', { kelvin: 2200 });
    expect(res.states['light-1'].mode).toBe('hsi');
    expect(res.states['light-1'].intensity).toBe(700);
    expect(link.stateReads).toBe(2); // 1 pre-read + 1 verify read

    // Native CCT range with explicit brightness but omitted gm on color fixture -> MUST pre-read and preserve gm=30!
    link.resetCounters();
    const nativeOmittedGm = await ctrl.batch(['light-2'], 'simulated-cct', { kelvin: 4500, brightness: 80 });
    expect(nativeOmittedGm.states['light-2'].mode).toBe('cct');
    expect(nativeOmittedGm.states['light-2'].intensity).toBe(800);
    expect(nativeOmittedGm.states['light-2'].gm).toBe(30);
    expect(link.stateReads).toBe(2);

    // Below native CCT range with explicit brightness skips pre-read (HSI does not use gm -> 1 verify read only)
    link.resetCounters();
    const hsiExplicit = await ctrl.batch(['light-2'], 'simulated-cct', { kelvin: 2200, brightness: 60 });
    expect(hsiExplicit.states['light-2'].mode).toBe('hsi');
    expect(hsiExplicit.states['light-2'].intensity).toBe(600);
    expect(link.stateReads).toBe(1);
  });

  it('propagates non-target thermal/recovery failures and rejects when sendFailure leaves unsent fan targets', async () => {
    // (1a) Target L1 recovers while non-target L2 hits FanThermalError during pending recovery -> MUST reject!
    const cfg2 = makeConfig(2, true);
    const linkThermal = makeTrackedLink(cfg2, 0);
    const ctrlThermal = new VerifiedController(cfg2, linkThermal, undefined, { delayMs: async () => undefined });
    let l1ReadCount = 0;
    let l2ReadCount = 0;
    const baseSendThermal = linkThermal.send.getMockImplementation();
    linkThermal.send.mockImplementation(async (address, payload) => {
      if (payload[9] === 0x89) return; // Don't immediately change fan mode so polling fails/loops into recovery
      if (baseSendThermal) await baseSendThermal(address, payload);
    });
    linkThermal.readFan.mockImplementation(async (address) => {
      const fan = linkThermal.fans.get(address);
      if (!fan) throw new Error(`Missing test fan ${address}`);
      if (address === 10) {
        l1ReadCount++;
        if (l1ReadCount === 1) return { ...fan, supported: { ...fan.supported } }; // pre-read: smart
        if (l1ReadCount <= 3) throw new Error('transient L1 fan read error'); // triggers firstFailure on L1
        return { ...fan, mode: FAN_MODES.silent, supported: { ...fan.supported } }; // L1 recovers in recovery!
      }
      l2ReadCount++;
      if (l2ReadCount === 1) return { ...fan, supported: { ...fan.supported } }; // pre-read: smart
      if (l2ReadCount === 2) return { ...fan, mode: FAN_MODES.smart, supported: { ...fan.supported } }; // unverified
      return { ...fan, highTemperature: true, supported: { ...fan.supported } }; // L2 thermal trip in recovery!
    });
    await expect(ctrlThermal.fans(['light-1', 'light-2'], 'silent')).rejects.toThrow(
      /Fan batch stopped at light-2; verified targets: light-1\..*Thermal protection/
    );

    // (1b) Target L1 recovers while non-target L2 fails recovery (non-thermal) -> MUST reject!
    const linkRecFail = makeTrackedLink(cfg2, 0);
    const ctrlRecFail = new VerifiedController(cfg2, linkRecFail, undefined, { delayMs: async () => undefined });
    let r1 = 0;
    let r2 = 0;
    linkRecFail.send.mockImplementation(async () => undefined);
    linkRecFail.readFan.mockImplementation(async (address) => {
      const fan = linkRecFail.fans.get(address);
      if (!fan) throw new Error(`Missing test fan ${address}`);
      if (address === 10) {
        r1++;
        if (r1 === 1) return { ...fan, supported: { ...fan.supported } };
        if (r1 <= 3) throw new Error('transient L1 fan read error');
        return { ...fan, mode: FAN_MODES.silent, supported: { ...fan.supported } }; // L1 recovers!
      }
      r2++;
      if (r2 === 1) return { ...fan, supported: { ...fan.supported } };
      return { ...fan, mode: FAN_MODES.medium, supported: { ...fan.supported } }; // L2 stuck -> recovery fails!
    });
    await expect(ctrlRecFail.fans(['light-1', 'light-2'], 'silent')).rejects.toThrow(
      /Fan batch stopped at light-2; verified targets: light-1\./
    );

    // (2) sendFailure at L2 leaving L3 unsent while L2 recovers -> MUST reject instead of returning stale L3!
    const cfg3 = makeConfig(3, true);
    const linkUnsent = makeTrackedLink(cfg3, 0);
    const ctrlUnsent = new VerifiedController(cfg3, linkUnsent, undefined, { delayMs: async () => undefined });
    const baseSendUnsent = linkUnsent.send.getMockImplementation();
    if (!baseSendUnsent) throw new Error('Missing mock send');
    const sentFanAddrs: number[] = [];
    linkUnsent.send.mockImplementation(async (address, payload) => {
      if (payload[9] === 0x89) sentFanAddrs.push(address);
      if (address === 11 && payload[9] === 0x89) {
        // Fixture actually applied silent, but GATT write timed out so loop broke before L3!
        await baseSendUnsent(address, payload);
        throw new Error('BLE write timed out');
      }
      await baseSendUnsent(address, payload);
    });
    await expect(ctrlUnsent.fans(['light-1', 'light-2', 'light-3'], 'silent')).rejects.toThrow(
      /remaining targets were not updated: light-3/
    );
    expect(sentFanAddrs).toEqual([10, 11]); // L3 (addr 12) was never sent
    expect(linkUnsent.fans.get(12)?.mode).toBe(FAN_MODES.smart);
  });

  it('does not persist manual override holds when batch("on") fails due to disconnected BLE and never masks BLE errors', async () => {
    const dir = mkdtempSync(path.join(tmpdir(), 'amaran-disc-hold-'));
    dirs.push(dir);
    const lib = new LocalLibrary(dir);
    const cfg = makeConfig(2, true);
    const link = makeTrackedLink(cfg, 0);
    link.ready = false;
    link.connect.mockRejectedValue(new Error('Bluetooth adapter is offline'));
    const ctrl = new VerifiedController(cfg, link, lib, { delayMs: async () => undefined });

    await expect(ctrl.batch(['light-1', 'light-2'], 'on', {})).rejects.toThrow('Bluetooth adapter is offline');
    expect(ctrl.overrideStatus(['light-1', 'light-2'])).toEqual({ 'light-1': 0, 'light-2': 0 });
    expect(lib.getOverride('light-1')).toBeUndefined();
    expect(lib.getOverride('light-2')).toBeUndefined();
    expect(link.send).not.toHaveBeenCalled();

    // If hold() throws inside finally after a mid-batch send failure, the original BLE error must not be masked!
    link.ready = true;
    link.send.mockRejectedValueOnce(new Error('primary BLE send error'));
    vi.spyOn(lib, 'updateRuntime').mockImplementation(() => {
      throw new Error('disk full');
    });
    await expect(ctrl.batch(['light-1', 'light-2'], 'on', {})).rejects.toThrow('primary BLE send error');
  });

  it('isolates per-light planAutomaticTarget errors in automaticCctBatch without aborting other lights', async () => {
    const cfg = makeConfig(2, true);
    const link = makeTrackedLink(cfg, 0);
    const ctrl = new VerifiedController(cfg, link, new LocalLibrary(), { delayMs: async () => undefined });

    // light-1 has invalid gm (throws inside planAutomaticTarget); light-2 is valid and must still succeed!
    const outcomes = await ctrl.automaticCctScheduledBatch([
      { key: 'light-1', body: { kelvin: 4400, brightness: 60, gm: 999 } },
      { key: 'light-2', body: { kelvin: 4400, brightness: 60 } },
    ]);
    expect(outcomes['light-1'].ok).toBe(false);
    expect(outcomes['light-2'].ok).toBe(true);
    if (outcomes['light-2'].ok && !outcomes['light-2'].result.skipped) {
      expect(outcomes['light-2'].result.state.cct).toBe(4400);
    } else {
      throw new Error('Expected light-2 to apply CCT');
    }
  });
});
