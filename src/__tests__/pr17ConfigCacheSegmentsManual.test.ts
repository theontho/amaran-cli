import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { VerifiedController } from '../ble/controller.js';
import type { MeshCrypto } from '../ble/crypto.js';
import { desktopEffectState, planDesktopImport } from '../ble/desktopLibrary.js';
import { LocalLibrary } from '../ble/library.js';
import { createBleServer } from '../ble/server.js';
import type { MeshConfig, MeshLight, SequenceStore } from '../ble/storage.js';
import { MeshTransport, proxyFragments } from '../ble/transport.js';
import {
  CONFIG_DIR_ENV,
  ConfigSchema,
  invalidateConfigCache,
  loadConfig,
  loadConfigReadOnly,
  normalizeConfig,
  saveConfig,
} from '../config.js';

const NET_KEY = '7dd7364cd842ad18c17c2b820c84c3d6';
const APP_KEY = '63964771734fbd76e3b40519d1d94a48';

function setPastMtime(filePath: string, msAgo = 5_000): void {
  const past = new Date(Date.now() - msAgo);
  utimesSync(filePath, past, past);
}

describe('PR 17: config cache & zero-copy validator', () => {
  let root: string;
  const savedEnv = { ...process.env };

  beforeEach(() => {
    root = mkdtempSync(path.join(tmpdir(), 'amaran-pr17-cfg-'));
    process.env[CONFIG_DIR_ENV] = path.join(root, 'cfg');
    mkdirSync(process.env[CONFIG_DIR_ENV], { recursive: true });
    invalidateConfigCache();
  });

  afterEach(() => {
    invalidateConfigCache();
    process.env = { ...savedEnv };
    rmSync(root, { recursive: true, force: true });
  });

  it('caches deeply-frozen read-only snapshots and returns isolated mutable clones from loadConfig()', () => {
    const cfgPath = path.join(process.env[CONFIG_DIR_ENV] as string, 'config.json');
    writeFileSync(
      cfgPath,
      JSON.stringify({
        backend: 'ble',
        latitude: 37.7749,
        longitude: -122.4194,
        cctMin: 2700,
        cctMax: 6500,
        maxLuxByLight: {
          desk: { '2700': 4650, '5600': 6700 },
        },
        circadianDaemon: { enabled: true, intervalSeconds: 60 },
      })
    );
    setPastMtime(cfgPath);

    const ro1 = loadConfigReadOnly();
    const ro2 = loadConfigReadOnly();
    expect(ro1).not.toBeNull();
    expect(ro2).toBe(ro1);
    expect(Object.isFrozen(ro1)).toBe(true);
    expect(Object.isFrozen(ro1?.maxLuxByLight)).toBe(true);
    expect(Object.isFrozen(ro1?.maxLuxByLight?.desk)).toBe(true);

    const mut1 = loadConfig();
    const mut2 = loadConfig();
    expect(mut1).toEqual(ro1);
    expect(mut1).not.toBe(ro1);
    expect(mut1).not.toBe(mut2);
    expect(Object.isFrozen(mut1)).toBe(false);
    (mut1 as Record<string, unknown>).cctMin = 3200;
    expect(loadConfigReadOnly()?.cctMin).toBe(2700);
  });

  it('invalidates immediately on same-size racy-mtime external edit and on saveConfig()', () => {
    const cfgPath = path.join(process.env[CONFIG_DIR_ENV] as string, 'config.json');
    const v1 = '{"cctMin":2700}';
    const v2 = '{"cctMin":3200}';
    expect(v1.length).toBe(v2.length);

    // Write freshly (within racy window), load, then immediately overwrite with identical byte length.
    writeFileSync(cfgPath, v1);
    expect(loadConfigReadOnly()?.cctMin).toBe(2700);

    writeFileSync(cfgPath, v2);
    expect(loadConfigReadOnly()?.cctMin).toBe(3200);

    // Age file to populate cache, then invalidate via saveConfig().
    setPastMtime(cfgPath);
    const cached = loadConfigReadOnly();
    expect(cached?.cctMin).toBe(3200);
    expect(loadConfigReadOnly()).toBe(cached);

    saveConfig({ cctMin: 4000, cctMax: 6500 });
    expect(loadConfigReadOnly()?.cctMin).toBe(4000);
  });

  it('handles AMARAN_CLI_CONFIG_DIR switches, deletion, and bounded 16-entry eviction cleanly', () => {
    const dirs: string[] = [];
    for (let i = 0; i < 20; i++) {
      const dir = path.join(root, `dir-${i}`);
      mkdirSync(dir, { recursive: true });
      const file = path.join(dir, 'config.json');
      writeFileSync(file, JSON.stringify({ cctMin: 2700 + i * 100 }));
      setPastMtime(file);
      dirs.push(dir);
    }

    for (let i = 0; i < 20; i++) {
      process.env[CONFIG_DIR_ENV] = dirs[i];
      expect(loadConfigReadOnly()?.cctMin).toBe(2700 + i * 100);
    }
    // Entry 0 was evicted (>16), reloading still returns exact value and re-populates.
    process.env[CONFIG_DIR_ENV] = dirs[0];
    expect(loadConfigReadOnly()?.cctMin).toBe(2700);

    // Deleting config.json immediately returns null.
    rmSync(path.join(dirs[0], 'config.json'));
    expect(loadConfigReadOnly()).toBeNull();
    expect(loadConfig()).toBeNull();
  });

  it('preserves legacy ~/.amaran-cli.json fallback when config.json is created or deleted', () => {
    const fakeHome = path.join(root, 'legacy-home');
    mkdirSync(fakeHome, { recursive: true });
    const legacyPath = path.join(fakeHome, '.amaran-cli.json');
    writeFileSync(legacyPath, JSON.stringify({ cctMin: 2800 }));
    setPastMtime(legacyPath);

    const configUrl = pathToFileURL(path.resolve('src/config.ts')).href;
    const script = `
      import { mkdirSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
      import { dirname } from 'node:path';
      const mod = await import(${JSON.stringify(configUrl)});
      const a = mod.loadConfigReadOnly();
      const b = mod.loadConfigReadOnly();
      if (a !== b || a?.cctMin !== 2800) throw new Error('expected cached legacy 2800');
      const primary = mod.getConfigPath();
      mkdirSync(dirname(primary), { recursive: true });
      writeFileSync(primary, JSON.stringify({ cctMin: 3500 }));
      const past = new Date(Date.now() - 5000);
      utimesSync(primary, past, past);
      const c = mod.loadConfigReadOnly();
      if (c?.cctMin !== 3500) throw new Error('expected primary 3500, got ' + c?.cctMin);
      rmSync(primary);
      const d = mod.loadConfigReadOnly();
      if (d?.cctMin !== 2800) throw new Error('expected legacy fallback 2800 after delete, got ' + d?.cctMin);
    `;
    const env: NodeJS.ProcessEnv = {
      ...process.env,
      HOME: fakeHome,
      USERPROFILE: fakeHome,
      APPDATA: path.join(fakeHome, 'AppData', 'Roaming'),
      XDG_CONFIG_HOME: path.join(fakeHome, '.config'),
    };
    delete env[CONFIG_DIR_ENV];
    execFileSync(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], {
      env,
      stdio: 'pipe',
    });
  });

  it('preserves exact Zod error parity and normalization fallback on malformed or non-normalized configs', () => {
    const cfgPath = path.join(process.env[CONFIG_DIR_ENV] as string, 'config.json');
    const badInputs: unknown[] = [
      { latitude: 'not-a-number' },
      { latitude: 95 },
      { backend: 'invalid' },
      { cctMin: 5000, cctMax: 3000 },
      { intensityMin: 80, intensityMax: 20 },
      { circadianDaemon: { enabled: true, extra: 1 } },
      { circadianDaemon: { intervalSeconds: 60 } },
      { maxLux: { abc: 100 } },
      { maxLux: { '0': 100 } },
      { maxLuxByModel: { unknown: 100 } },
      { circadianMaxByLight: { desk: 12.5 } },
      [],
    ];

    for (const bad of badInputs) {
      let zodMessage = '';
      try {
        ConfigSchema.parse(bad);
      } catch (error) {
        zodMessage = (error as Error).message;
      }
      writeFileSync(cfgPath, JSON.stringify(bad));
      expect(() => loadConfigReadOnly()).toThrow(`Failed to load config from ${cfgPath}: ${zodMessage}`);
    }

    // Non-normalized keys / untrimmed strings must fall back to ConfigSchema.parse and normalize identically.
    const nonNormalized = {
      wsUrl: ' ws://localhost:1234 ',
      maxLux: { '02700': 5000, ' 5600 ': 8000 },
      modifierByLight: { ' desk ': ' hyper-reflector ' },
      customUnknownKey: { nested: [1, 2, 3] },
    };
    const expected = ConfigSchema.parse(nonNormalized);
    expect(normalizeConfig(nonNormalized as never)).toEqual(expected);
    writeFileSync(cfgPath, JSON.stringify(nonNormalized));
    expect(loadConfig()).toEqual(expected);
  });

  it('matches ConfigSchema.parse() for __proto__ keys and null-prototype objects', () => {
    const cfgPath = path.join(process.env[CONFIG_DIR_ENV] as string, 'config.json');

    const topProtoRaw = '{"__proto__":{"polluted":1},"latitude":37}';
    const topProtoExpected = ConfigSchema.parse(JSON.parse(topProtoRaw));
    const topProtoNorm = normalizeConfig(JSON.parse(topProtoRaw));
    expect(topProtoNorm).toEqual(topProtoExpected);
    expect(Object.hasOwn(topProtoNorm, '__proto__')).toBe(Object.hasOwn(topProtoExpected, '__proto__'));
    expect(Object.getPrototypeOf(topProtoNorm)).toBe(Object.prototype);
    writeFileSync(cfgPath, topProtoRaw);
    const topProtoLoaded = loadConfigReadOnly();
    expect(topProtoLoaded).toEqual(topProtoExpected);
    expect(Object.hasOwn(topProtoLoaded as object, '__proto__')).toBe(Object.hasOwn(topProtoExpected, '__proto__'));

    const nestedProtoRaw =
      '{"circadianMaxByLight":{"__proto__":50,"a":10},"maxLuxByLight":{"__proto__":5000,"a":4000},"modifierByLight":{"__proto__":"bare","a":"bare"}}';
    const nestedProtoExpected = ConfigSchema.parse(JSON.parse(nestedProtoRaw));
    const nestedProtoNorm = normalizeConfig(JSON.parse(nestedProtoRaw));
    expect(nestedProtoNorm).toEqual(nestedProtoExpected);
    expect(Object.hasOwn(nestedProtoNorm.circadianMaxByLight as object, '__proto__')).toBe(
      Object.hasOwn(nestedProtoExpected.circadianMaxByLight as object, '__proto__')
    );
    expect(Object.hasOwn(nestedProtoNorm.maxLuxByLight as object, '__proto__')).toBe(
      Object.hasOwn(nestedProtoExpected.maxLuxByLight as object, '__proto__')
    );
    expect(Object.hasOwn(nestedProtoNorm.modifierByLight as object, '__proto__')).toBe(
      Object.hasOwn(nestedProtoExpected.modifierByLight as object, '__proto__')
    );
    writeFileSync(cfgPath, nestedProtoRaw);
    const nestedProtoLoaded = loadConfigReadOnly();
    expect(nestedProtoLoaded).toEqual(nestedProtoExpected);
    expect(Object.hasOwn(nestedProtoLoaded?.circadianMaxByLight as object, '__proto__')).toBe(
      Object.hasOwn(nestedProtoExpected.circadianMaxByLight as object, '__proto__')
    );

    const nullProtoInput = Object.assign(Object.create(null), { latitude: 10 });
    const nullProtoExpected = ConfigSchema.parse(nullProtoInput);
    const nullProtoNorm = normalizeConfig(nullProtoInput);
    expect(nullProtoNorm).toEqual(nullProtoExpected);
    expect(Object.getPrototypeOf(nullProtoNorm)).toBe(Object.prototype);
  });

  it('losslessly clones passthrough non-finite numbers (e.g. 1e400 -> Infinity) in both cached and racy loadConfig()', () => {
    const cfgPath = path.join(process.env[CONFIG_DIR_ENV] as string, 'config.json');
    writeFileSync(cfgPath, '{"extension": 1e400, "negZero": -0, "nested": [-1e400]}');

    // Uncached / racy-mtime read
    const roRacy = loadConfigReadOnly() as Record<string, unknown>;
    const mutRacy = loadConfig() as Record<string, unknown>;
    expect(roRacy.extension).toBe(Number.POSITIVE_INFINITY);
    expect(mutRacy.extension).toBe(Number.POSITIVE_INFINITY);
    expect(Object.is(mutRacy.negZero, -0)).toBe(true);
    expect((mutRacy.nested as number[])[0]).toBe(Number.NEGATIVE_INFINITY);

    // Aged / cached read
    setPastMtime(cfgPath);
    const roCached = loadConfigReadOnly() as Record<string, unknown>;
    const mutCached = loadConfig() as Record<string, unknown>;
    expect(roCached.extension).toBe(Number.POSITIVE_INFINITY);
    expect(mutCached.extension).toBe(Number.POSITIVE_INFINITY);
    expect(Object.is(mutCached.negZero, -0)).toBe(true);
    expect((mutCached.nested as number[])[0]).toBe(Number.NEGATIVE_INFINITY);
    // Returned clone is still mutable and isolated from cached snapshot.
    mutCached.extension = 42;
    expect((loadConfigReadOnly() as Record<string, unknown>).extension).toBe(Number.POSITIVE_INFINITY);
  });

  it('handles deeply nested passthrough arrays without stack overflow in both loadConfigReadOnly() and loadConfig()', () => {
    const cfgPath = path.join(process.env[CONFIG_DIR_ENV] as string, 'config.json');
    const depth = 5000;
    writeFileSync(cfgPath, `{"extension":${'['.repeat(depth)}0${']'.repeat(depth)}}`);
    setPastMtime(cfgPath);

    const ro = loadConfigReadOnly() as Record<string, unknown>;
    const mut = loadConfig() as Record<string, unknown>;
    expect(ro).not.toBeNull();
    expect(mut).not.toBeNull();
    let curRo: unknown = ro.extension;
    let curMut: unknown = mut.extension;
    for (let i = 0; i < depth; i++) {
      curRo = (curRo as unknown[])[0];
      curMut = (curMut as unknown[])[0];
    }
    expect(curRo).toBe(0);
    expect(curMut).toBe(0);
    // Mutating the deeply nested clone does not mutate the cached read-only snapshot.
    mut.extension = [];
    expect(Array.isArray((loadConfigReadOnly() as Record<string, unknown>).extension)).toBe(true);
    expect(((loadConfigReadOnly() as Record<string, unknown>).extension as unknown[]).length).toBe(1);
  });

  it('invalidates cached config on same-size in-place rewrite with restored mtime via ctimeNs', () => {
    const cfgPath = path.join(process.env[CONFIG_DIR_ENV] as string, 'config.json');
    const past = new Date(Date.now() - 120_000);
    writeFileSync(cfgPath, '{"cctMin":2700}');
    utimesSync(cfgPath, past, past);
    expect(loadConfigReadOnly()?.cctMin).toBe(2700);

    // Same-size in-place rewrite restoring the exact same old mtime still advances ctimeNs.
    writeFileSync(cfgPath, '{"cctMin":3200}');
    utimesSync(cfgPath, past, past);
    expect(loadConfigReadOnly()?.cctMin).toBe(3200);
  });
});

describe('PR 17: MeshTransport O(1) bounded segmented reassembly', () => {
  function makeSegmentedFragment(
    crypto: MeshCrypto,
    opts: { source: number; sequence: number; zero: number; index: number; count: number; payload: Buffer }
  ): Buffer {
    const lower = Buffer.alloc(4 + opts.payload.length);
    lower[0] = 0x80 | 0x40 | crypto.aid;
    lower[1] = (opts.zero >> 6) & 0x7f;
    lower[2] = ((opts.zero & 0x3f) << 2) | ((opts.index >> 3) & 3);
    lower[3] = ((opts.index & 7) << 5) | ((opts.count - 1) & 31);
    opts.payload.copy(lower, 4);
    const net = crypto.network(
      { destination: 32766, transport: lower, control: false, sequence: opts.sequence, source: opts.source, iv: 0 },
      false
    );
    return proxyFragments(0, net, 64)[0];
  }

  function makeTransport(lights: MeshLight[]) {
    const cfg: MeshConfig = { netKey: NET_KEY, appKey: APP_KEY, source: 32766, lights };
    const fakeSeq = { take: () => 1 } as unknown as SequenceStore;
    const transport = new MeshTransport(cfg, fakeSeq, false);
    (transport as unknown as { iv: number }).iv = 0;
    return transport;
  }

  afterEach(() => {
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('rejects out-of-bounds segment index >= count BEFORE inserting into segments map', () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const transport = makeTransport([{ key: 'desk', name: 'Desk', mac: '', address: 10, model: '200x' }]);
    const badFragment = makeSegmentedFragment(transport.crypto, {
      source: 10,
      sequence: 5,
      zero: 5,
      index: 3, // out-of-bounds for count=2
      count: 2,
      payload: Buffer.alloc(12, 1),
    });

    (transport as unknown as { notify: (buf: Buffer) => void }).notify(badFragment);
    const segments = (transport as unknown as { segments: Map<string, unknown> }).segments;
    expect(segments.size).toBe(0);
  });

  it('caps pending segments at 128 and still cleanly reassembles the newest valid 2-segment access PDU', () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const transport = makeTransport([{ key: 'desk', name: 'Desk', mac: '', address: 10, model: '200x' }]);
    const notify = (transport as unknown as { notify: (buf: Buffer) => void }).notify;
    const segments = (transport as unknown as { segments: Map<string, unknown> }).segments;

    // Flood 200 distinct incomplete 2-segment messages.
    for (let i = 1; i <= 200; i++) {
      const frag = makeSegmentedFragment(transport.crypto, {
        source: 10,
        sequence: i,
        zero: i,
        index: 0,
        count: 2,
        payload: Buffer.alloc(12, i & 0xff),
      });
      notify(frag);
    }
    expect(segments.size).toBe(128);

    // Now send a real 2-segment encrypted access PDU (11 bytes plaintext + 4-byte MIC = 15 bytes -> 2 segments of 12+3).
    const seqAuth = 500;
    const accessPlain = Buffer.from('260102030405060708090a', 'hex');
    const upperEncrypted = transport.crypto.access(accessPlain, seqAuth, 10, 32766, 0).subarray(1);
    const part0 = upperEncrypted.subarray(0, 12);
    const part1 = upperEncrypted.subarray(12);

    const received: Buffer[] = [];
    (transport as unknown as { events: { on: (e: string, cb: (m: { data: Buffer }) => void) => void } }).events.on(
      'access',
      (msg) => received.push(msg.data)
    );

    notify(
      makeSegmentedFragment(transport.crypto, {
        source: 10,
        sequence: seqAuth,
        zero: seqAuth,
        index: 0,
        count: 2,
        payload: part0,
      })
    );
    expect(segments.size).toBe(128);
    notify(
      makeSegmentedFragment(transport.crypto, {
        source: 10,
        sequence: seqAuth + 1,
        zero: seqAuth,
        index: 1,
        count: 2,
        payload: part1,
      })
    );
    expect(received).toHaveLength(1);
    expect(received[0]).toEqual(accessPlain);
    expect(segments.size).toBe(127);
  });

  it('expires stale entries in insertion order and preserves unexpired ones', () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date('2026-06-01T00:00:00Z'));
    const transport = makeTransport([{ key: 'desk', name: 'Desk', mac: '', address: 10, model: '200x' }]);
    const notify = (transport as unknown as { notify: (buf: Buffer) => void }).notify;
    const segments = (transport as unknown as { segments: Map<string, unknown> }).segments;

    notify(
      makeSegmentedFragment(transport.crypto, {
        source: 10,
        sequence: 1,
        zero: 1,
        index: 0,
        count: 2,
        payload: Buffer.alloc(12, 1),
      })
    );
    vi.advanceTimersByTime(6_000);
    notify(
      makeSegmentedFragment(transport.crypto, {
        source: 10,
        sequence: 2,
        zero: 2,
        index: 0,
        count: 2,
        payload: Buffer.alloc(12, 2),
      })
    );
    expect(segments.size).toBe(2);

    // Advance another 5s (total 11s since #1, 5s since #2): #1 expires, #2 remains.
    vi.advanceTimersByTime(5_000);
    notify(
      makeSegmentedFragment(transport.crypto, {
        source: 10,
        sequence: 3,
        zero: 3,
        index: 0,
        count: 2,
        payload: Buffer.alloc(12, 3),
      })
    );
    expect(segments.size).toBe(2);
    expect(segments.has('10:0:1:app')).toBe(false);
    expect(segments.has('10:0:2:app')).toBe(true);
    expect(segments.has('10:0:3:app')).toBe(true);
  });
});

describe('PR 17: server.manual() O(1) lookup + per-model validation dedup', () => {
  let tmpDir: string;

  beforeEach(() => {
    tmpDir = mkdtempSync(path.join(tmpdir(), 'amaran-pr17-srv-'));
  });

  afterEach(() => {
    vi.restoreAllMocks();
    rmSync(tmpDir, { recursive: true, force: true });
  });

  async function postJson(
    port: number,
    route: string,
    body: unknown
  ): Promise<{ status: number; body: Record<string, unknown> }> {
    const raw = Buffer.from(JSON.stringify(body));
    return new Promise((resolve, reject) => {
      const req = http.request(
        {
          hostname: '127.0.0.1',
          port,
          path: route,
          method: 'POST',
          headers: { 'content-type': 'application/json', 'content-length': raw.length },
        },
        (res) => {
          let text = '';
          res.setEncoding('utf8');
          res.on('data', (chunk) => {
            text += chunk;
          });
          res.on('end', () => resolve({ status: res.statusCode ?? 0, body: JSON.parse(text) }));
        }
      );
      req.on('error', reject);
      req.end(raw);
    });
  }

  it('catches unknown fixtures after valid fixtures of the same model and preserves first-failing light name', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const meshConfig: MeshConfig = {
      netKey: NET_KEY,
      appKey: APP_KEY,
      source: 32766,
      lights: [
        { key: 'color-1', name: 'Color One', mac: '00:00:00:00:00:01', address: 10, model: '150c' },
        { key: 'color-2', name: 'Color Two', mac: '00:00:00:00:00:02', address: 11, model: '150c' },
        { key: 'white-1', name: 'White First', mac: '00:00:00:00:00:03', address: 12, model: '200x' },
        { key: 'white-2', name: 'White Second', mac: '00:00:00:00:00:04', address: 13, model: '200x' },
      ],
    };
    const fakeLink = {
      ready: true,
      connect: async () => undefined,
      disconnect: async () => undefined,
      send: async () => undefined,
      readState: async () => ({
        sleep: false,
        intensity: 500,
        mode: 'cct' as const,
        cct: 4000,
        observedAt: new Date().toISOString(),
      }),
    };
    const controller = new VerifiedController(meshConfig, fakeLink);
    const library = new LocalLibrary(tmpDir);
    const server = createBleServer(controller, library, { monitor: false });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const port = (server.address() as { port: number }).port;

    try {
      // Unknown fixture AFTER valid fixtures of the same model must still fail with exact message.
      const unknownAfterValid = await postJson(port, '/batch', {
        targets: ['color-1', 'color-2', 'does-not-exist'],
        action: 'cct',
        args: { kelvin: 4000 },
      });
      expect(unknownAfterValid.status).toBe(400);
      expect(unknownAfterValid.body.error).toBe('Unknown fixture does-not-exist');

      // First failing fixture of model '200x' in `keys` order is reported by name.
      const firstFailingOrder = await postJson(port, '/batch', {
        targets: ['color-1', 'color-2', 'white-2', 'white-1'],
        action: 'hsi',
        args: { hue: 120, saturation: 80 },
      });
      expect(firstFailingOrder.status).toBe(400);
      expect(firstFailingOrder.body.error).toBe('White Second does not support HSI');

      // Controller lightByKey tracks dynamic lights replacement.
      meshConfig.lights = [
        ...meshConfig.lights,
        { key: 'color-3', name: 'Color Three', mac: '00:00:00:00:00:05', address: 14, model: 'ray-120c' },
      ];
      expect(controller.lightByKey('color-3')?.name).toBe('Color Three');
    } finally {
      server.closeStreams();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
});

describe('PR 17: Desktop SQLite unreproducible effect preset error-path dedup', () => {
  it('produces byte-identical errors even when fixture names collide with effect/model/error substrings', () => {
    const trickyLights: MeshLight[] = [
      { key: 'l0', name: 'cop-car', mac: 'AA:BB:CC:DD:00:00', address: 10, model: '200x' },
      { key: 'l1', name: '200x', mac: 'AA:BB:CC:DD:00:01', address: 11, model: '200x' },
      { key: 'l2', name: 'CCT', mac: 'AA:BB:CC:DD:00:02', address: 12, model: '200x' },
      { key: 'l3', name: 'does', mac: 'AA:BB:CC:DD:00:03', address: 13, model: '200x-s' },
      { key: 'l4', name: '', mac: 'AA:BB:CC:DD:00:04', address: 14, model: '200x-s' },
      { key: 'l5', name: '$1$&', mac: 'AA:BB:CC:DD:00:05', address: 15, model: '200x' },
    ];
    const cfg: MeshConfig = { netKey: NET_KEY, appKey: APP_KEY, source: 32766, lights: trickyLights };

    const presets = [
      {
        id: '00000000000000000000000000000001',
        category: 2,
        type: 14, // cop-car (unsupported on white lights)
        name: 'Police',
        data: JSON.stringify({ sleep: false, intensity: 50, frequency: 5, color: 1 }),
        update_time: 1000,
      },
      {
        id: '00000000000000000000000000000002',
        category: 2,
        type: 4, // paparazzi with out-of-range CCT
        name: 'TooCold',
        data: JSON.stringify({ sleep: false, intensity: 50, frequency: 5, cct: 9000, gm: 100 }),
        update_time: 1001,
      },
      {
        id: '00000000000000000000000000000003',
        category: 2,
        type: 4, // paparazzi with non-neutral G/M
        name: 'Tinted',
        data: JSON.stringify({ sleep: false, intensity: 50, frequency: 5, cct: 3200, gm: 150 }),
        update_time: 1002,
      },
      {
        id: '00000000000000000000000000000004',
        category: 2,
        type: 99, // unsupported desktop effect type (no light.name in error)
        name: 'UnknownType',
        data: JSON.stringify({ sleep: false, intensity: 50, frequency: 5 }),
        update_time: 1003,
      },
      {
        id: '00000000000000000000000000000005',
        category: 2,
        type: 14, // JSON-escaped NUL sentinel inside unrecognized field name -> must bypass template
        name: 'SentinelPayload',
        data: '{"sleep":false,"intensity":50,"frequency":5,"color":0,"\\u0000__AMARAN_LIGHT_NAME__\\u0000":1}',
        update_time: 1004,
      },
    ];

    const report = planDesktopImport('fake.db', cfg, 'Desktop', (_db, q) =>
      q.includes('FROM presets') ? presets : []
    );
    expect(report.errors).toHaveLength(presets.length);

    // Compare byte-for-byte against direct per-light desktopEffectState() calls!
    const expectedErrors = presets.map((preset) => {
      const data = JSON.parse(preset.data);
      const failures = trickyLights.map((light) => {
        try {
          desktopEffectState(light, preset.type, data, preset.update_time);
          return '';
        } catch (error) {
          return `${light.key}: ${(error as Error).message}`;
        }
      });
      return `Effect preset ${preset.name}: No configured fixture can reproduce it (${failures.join('; ')})`;
    });

    expect(report.errors).toEqual(expectedErrors);
    // Explicitly assert JSON-escaped sentinel key is NOT corrupted with fixture names.
    expect(report.errors[4]).toContain('\\u0000__AMARAN_LIGHT_NAME__\\u0000');
    expect(report.errors[4]).not.toContain("'cop-car'");
    expect(report.errors[4]).not.toContain("'200x'");
    expect(createHash('sha256').update(report.errors.join('\n')).digest('hex')).toBe(
      createHash('sha256').update(expectedErrors.join('\n')).digest('hex')
    );

    // Empty lights config still reports "no fixtures configured".
    const emptyReport = planDesktopImport('fake.db', { ...cfg, lights: [] }, 'Desktop', (_db, q) =>
      q.includes('FROM presets') ? [presets[0]] : []
    );
    expect(emptyReport.errors).toEqual([
      'Effect preset Police: No configured fixture can reproduce it (no fixtures configured)',
    ]);
  });
});
