// Regenerates the JSON vectors from the TypeScript implementation (deterministic seed).
// Run from the repository root: npx tsx rust/crates/amaran-mesh/tests/fixtures/generate.ts rust/crates/amaran-mesh/tests/fixtures

import { writeFileSync } from 'node:fs';
import path from 'node:path';
import { aesBlock, cmac, encrypt, MeshCrypto, nonce } from '../../../../../src/ble/crypto.js';
import { packet } from '../../../../../src/ble/packets.js';
import * as telink from '../../../../../src/ble/telink.js';
import type { FixtureState } from '../../../../../src/ble/telink.js';
import { EFFECTS, effectPacket, effectName } from '../../../../../src/ble/effects.js';
import { colorToHSI, kelvinToHSI, inferSimulatedKelvin } from '../../../../../src/ble/colors.js';
import { interpolateState } from '../../../../../src/ble/transitions.js';
import { composition } from '../../../../../src/ble/configuration.js';
import { decodeProductInfo } from '../../../../../src/ble/settings.js';
import { proxyFragments } from '../../../../../src/ble/transport.js';
import { decodeAudio, decodeImage } from '../../../../../src/ble/media.js';
import { describeFan } from '../../../../../src/ble/fan.js';

const out = process.argv[2];
let seed = 0x12345678;
function rnd(): number {
  seed |= 0; seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
}
const ri = (n: number) => Math.floor(rnd() * n);
const bytes = (n: number) => Buffer.from(Array.from({ length: n }, () => ri(256)));
const hex = (b: Buffer) => b.toString('hex');
function attempt<T>(f: () => T): { ok: T } | { error: string } {
  try { return { ok: f() }; } catch (e) { return { error: (e as Error).message }; }
}
function strip(s: FixtureState | undefined) {
  if (!s) return null;
  const { observedAt: _observedAt, ...rest } = s;
  return rest;
}
const write = (name: string, data: unknown) => writeFileSync(path.join(out, name), JSON.stringify(data) + '\n');

// ---------- crypto ----------
const cmacKey = bytes(16);
const cmacVectors = Array.from({ length: 50 }, (_, len) => { const m = bytes(len); return { key: hex(cmacKey), message: hex(m), mac: hex(cmac(cmacKey, m)) }; });
const aesVectors = Array.from({ length: 8 }, () => { const k = bytes(16), d = bytes(16); return { key: hex(k), data: hex(d), out: hex(aesBlock(k, d)) }; });
const ccmVectors = [] as unknown[];
for (const mic of [4, 8]) for (let len = 0; len <= 40; len += 3) {
  const k = bytes(16), n = bytes(13), d = bytes(len);
  ccmVectors.push({ key: hex(k), nonce: hex(n), mic, plain: hex(d), cipher: hex(encrypt(k, n, d, mic)) });
}
const nonceVectors = Array.from({ length: 10 }, () => {
  const a = [ri(4), ri(256), ri(0x1000000), ri(0x10000), ri(0x10000), ri(0x100000000)] as const;
  return { args: a, out: hex(nonce(...a)) };
});
const keySets = [
  ['7dd7364cd842ad18c17c2b820c84c3d6', '63964771734fbd76e3b40519d1d94a48'],
  ['00112233445566778899aabbccddeeff', 'FFEEDDCCBBAA99887766554433221100'],
  [hex(bytes(16)), hex(bytes(16))],
  [hex(bytes(16)), hex(bytes(16))],
];
const meshVectors = keySets.map(([net, app]) => {
  const c = new MeshCrypto(net, app) as any;
  const networks = [] as unknown[];
  for (let i = 0; i < 24; i++) {
    const proxy = i % 4 === 3;
    const control = i % 3 === 0;
    const message = { source: 1 + ri(0x7fff), destination: proxy ? 0 : ri(0x10000), sequence: ri(0x1000000), iv: i % 5 === 0 ? 0 : ri(0x100000000), control, transport: bytes(control ? ri(9) : 1 + ri(16)) };
    const pdu = c.network(message, proxy);
    const readSame = attempt(() => { const r = c.readNetwork(pdu, message.iv, proxy); return { ...r, transport: hex(r.transport) }; });
    const readNext = attempt(() => { const r = c.readNetwork(pdu, message.iv + 1, proxy); return { ...r, transport: hex(r.transport) }; });
    networks.push({ message: { ...message, transport: hex(message.transport) }, proxy, pdu: hex(pdu), readSame, readNext });
  }
  const accesses = Array.from({ length: 12 }, () => {
    const data = bytes(ri(13)), seq = ri(0x1000000), src = 1 + ri(0x7fff), dst = ri(0x10000), iv = ri(0x100000000);
    return { data: hex(data), sequence: seq, source: src, destination: dst, iv, out: attempt(() => hex(c.access(data, seq, src, dst, iv))) };
  });
  const deviceKey = hex(bytes(16));
  const deviceAccesses = Array.from({ length: 8 }, () => {
    const data = bytes(ri(13)), seq = ri(0x1000000), src = 1 + ri(0x7fff), dst = ri(0x10000), iv = ri(0x100000000);
    return { data: hex(data), sequence: seq, source: src, destination: dst, iv, out: attempt(() => hex(c.deviceAccess(deviceKey, data, seq, src, dst, iv))) };
  });
  // large-MIC access decrypt vectors (as if segmented): encrypt with nonce aszmic=1
  const largeMic = Array.from({ length: 4 }, () => {
    const data = bytes(1 + ri(30)), seq = ri(0x1000000), src = 1 + ri(0x7fff), dst = ri(0x10000), iv = ri(0x100000000);
    const enc = encrypt(c.application, nonce(1, 128, seq, src, dst, iv), data, 8);
    const message = { source: src, destination: dst, sequence: seq, iv, control: false, transport: Buffer.alloc(0) };
    return { plain: hex(data), cipher: hex(enc), sequence: seq, source: src, destination: dst, iv, read: hex(c.readAccess(enc, message, seq, true)) };
  });
  const beacons = [] as unknown[];
  for (const flags of [0, 1, 2, 3]) {
    const iv = ri(0x100000000);
    const b = Buffer.alloc(22); b[0] = 1; b[1] = flags; c.networkId.copy(b, 2); b.writeUInt32BE(iv, 10);
    cmac(c.beacon, b.subarray(1, 14)).subarray(0, 8).copy(b, 14);
    beacons.push({ data: hex(b), result: attempt(() => c.readBeacon(b)) });
    const bad = Buffer.from(b); bad[21] ^= 1;
    beacons.push({ data: hex(bad), result: attempt(() => c.readBeacon(bad)) });
  }
  const adverts = [] as unknown[];
  for (let i = 0; i < 6; i++) {
    const address = 2 + ri(0x7ffd);
    const random = bytes(8);
    const input = Buffer.alloc(16); random.copy(input, 6); input.writeUInt16BE(address, 14);
    const hash = aesBlock(c.identity, input).subarray(8);
    const adv = Buffer.concat([Buffer.from([1]), hash, random]);
    adverts.push({ data: hex(adv), addresses: [address], matches: c.matchesAdvertisement(adv, [address]) });
    adverts.push({ data: hex(adv), addresses: [address + 1, 5], matches: c.matchesAdvertisement(adv, [address + 1, 5]) });
    adverts.push({ data: hex(adv), addresses: [7, address], matches: c.matchesAdvertisement(adv, [7, address]) });
  }
  adverts.push({ data: hex(Buffer.concat([Buffer.from([0]), c.networkId])), addresses: [], matches: true });
  adverts.push({ data: hex(Buffer.alloc(9)), addresses: [6], matches: c.matchesAdvertisement(Buffer.alloc(9), [6]) });
  return { net, app, nid: c.nid, aid: c.aid, networkId: hex(c.networkId), deviceKey, networks, accesses, deviceAccesses, largeMic, beacons, adverts };
});
write('crypto.json', { cmac: cmacVectors, aes: aesVectors, ccm: ccmVectors, nonce: nonceVectors, mesh: meshVectors,
  badKeys: ['', '00', 'zz'.repeat(16), '0'.repeat(31), '0'.repeat(33)].map((k) => ({ key: k, result: attempt(() => { new MeshCrypto(k, '0'.repeat(32)); return true; }) })) });

// ---------- packets ----------
const pk = [] as unknown[];
const rec = (name: string, args: unknown[], f: () => Buffer) => { const r = attempt(f); pk.push({ name, args, result: 'ok' in r ? { ok: hex(r.ok) } : r }); };
rec('readState', [], telink.readStatePacket); rec('readFan', [], telink.readFanPacket);
rec('power', [true], () => telink.powerPacket(true)); rec('power', [false], () => telink.powerPacket(false));
for (const i of [0, 0.5, 1, 1.5, 2.5, 10, 499.5, 500, 999.4, 999.5, 1000, -0.1, 1000.1, 1023]) rec('brightness', [i], () => telink.brightnessPacket(i));
for (let n = 0; n < 200; n++) {
  const k = 2400 + rnd() * 5300, i = ri(5) === 0 ? ri(1001) + 0.5 : rnd() * 1000, gm = ri(3) === 0 ? (ri(21) - 10) * 10 + 5 : rnd() * 220 - 110;
  rec('cct', [k, i, gm], () => telink.cctPacket(k, i, gm));
}
for (const k of [2500, 2505, 2504.9, 3200, 6500, 7500, 7505]) for (const gm of [-100, -95, -15, -5, 0, 5, 15, 95, 100]) rec('cct', [k, 500, gm], () => telink.cctPacket(k, 500, gm));
for (let n = 0; n < 200; n++) {
  const h = ri(4) === 0 ? ri(361) + 0.5 : rnd() * 370 - 5, s = ri(4) === 0 ? ri(101) + 0.5 : rnd() * 105, i = rnd() * 1000;
  rec('hsi', [h, s, i], () => telink.hsiPacket(h, s, i));
}
for (const h of [0, 359.4, 359.5, 360]) rec('hsi', [h, 100, 1000], () => telink.hsiPacket(h, 100, 1000));
for (const [mode] of Object.entries(telink.FAN_MODES)) for (const rpm of [undefined, 0, 1, 2200, 65535, 65536, 0.5, -1]) rec('fan', [mode, rpm ?? null], () => telink.fanPacket(mode as telink.FanMode, rpm));
const effects = [] as unknown[];
for (const name of Object.keys(EFFECTS)) for (let n = 0; n < 40; n++) {
  const o: any = { effect: name, intensity: rnd() * 1000, frequency: 1 + rnd() * 9, speed: rnd() * 10, cct: 2500 + rnd() * 5000, gm: rnd() * 200 - 100, palette: rnd() * 2 };
  if (n % 3 === 0) o.trigger = ri(3);
  if (n % 4 === 1) { o.hue = rnd() * 360; o.saturation = rnd() * 100; }
  if (n % 7 === 2) o.saturation = rnd() * 100;
  if (n % 11 === 5) o.intensity = 1000.5;
  if (n % 13 === 6) o.trigger = 1.5;
  if (n % 17 === 7) o.palette = 3;
  const r = attempt(() => effectPacket(o));
  effects.push({ options: o, result: 'ok' in r ? { ok: hex(r.ok) } : r, decoded: 'ok' in r ? attempt(() => strip(telink.decodeState(r.ok))) : null });
}
// decode random packets
const decodes = [] as unknown[];
for (let n = 0; n < 600; n++) {
  const d = bytes(10);
  const t = [1, 2, 7, 0x81, 0x82, 0x87, 9, 0x89, 0, 3][n % 10];
  d[9] = t;
  if (t === 7 || t === 0x87) d[8] = [1, 2, 3, 5, 6, 7, 8, 9, 11, 13, 14, 4][ri(12)];
  if (n % 5 === 0) d[7] &= 0x1f; // more variant 0/1 effects
  if (n % 3 !== 0) d[5] &= 0xfb; // clear extended-CCT bit 42 often
  if (n % 50 !== 0) d[0] = d.subarray(1).reduce((a, b) => a + b, 0) & 255;
  decodes.push({ data: hex(d), state: attempt(() => strip(telink.decodeState(d))), fan: attempt(() => { const f = telink.decodeFan(d); return f ? describeFan(f) : null; }), fanRaw: attempt(() => telink.decodeFan(d) ?? null), product: attempt(() => decodeProductInfo(d) ?? null) });
}
for (const d of [Buffer.alloc(9), Buffer.alloc(11)]) decodes.push({ data: hex(d), state: attempt(() => strip(telink.decodeState(d))), fan: attempt(() => telink.decodeFan(d) ?? null), fanRaw: attempt(() => telink.decodeFan(d) ?? null), product: attempt(() => decodeProductInfo(d) ?? null) });
const fanModes = ['manual', ' Smart ', 'MAX', '3', '04', '7', '8', 'auto', '__proto__', 'toString', '', ' ', '1.0', '٣'].map((v) => ({ value: v, result: attempt(() => telink.parseFanMode(v)) }));
const fanNums = [0, 1, 2, 3, 4, 5, 6, 7, 8, -1, 0.5, NaN].map((v) => ({ value: Number.isNaN(v) ? null : v, result: attempt(() => telink.parseFanMode(v)) }));
const packetBits = Array.from({ length: 30 }, () => { const b = (BigInt(ri(0x100000000)) << 40n) | (BigInt(ri(0x100000000)) << 8n) | BigInt(ri(256)) | (BigInt(ri(0x10000)) << 72n); const t = ri(256); return { type: t, bits: b.toString(), out: hex(packet(t, b)) }; });
write('packets.json', { packets: pk, effects, decodes, fanModes, fanNums, packetBits,
  effectNames: ['fire', 'FAULTY_BULB', 'Cop_Car', 'party-lights', 'nope', 'constructor', ''].map((v) => ({ value: v, result: attempt(() => effectName(v)) })) });

// ---------- colors ----------
const kelvins = [] as unknown[];
for (let k = 1000; k <= 20000; k += 7) kelvins.push([k, kelvinToHSI(k)]);
for (let n = 0; n < 400; n++) { const k = 1000 + rnd() * 19000; kelvins.push([k, kelvinToHSI(k)]); }
for (const k of [1000, 2500, 2500.5, 6600, 6599.99, 7499.9, 7500, 20000]) kelvins.push([k, kelvinToHSI(k)]);
const colorInputs = ['red', 'GREEN', 'lime', 'blue', 'white', 'yellow', 'cyan', 'aqua', 'magenta', 'fuchsia', 'orange', 'purple', 'pink', 'violet', 'teal', '#fff', 'abc', '#ABCDEF', '##abcdef', '000000', '#000', 'black', 'constructor', '#12345', '#1234567', 'gggggg', ''];
for (let n = 0; n < 300; n++) colorInputs.push('#' + hex(bytes(3)));
const colors = colorInputs.map((c) => ({ value: c, result: attempt(() => colorToHSI(c)) }));
const infers = [] as unknown[];
const ranges = [[2500, 7500], [2700, 6500]];
for (const [lo, hi] of ranges) {
  for (let k = 1000; k <= 20000; k += 100) { const t = kelvinToHSI(k); infers.push({ hue: t.hue, sat: t.saturation, min: lo, max: hi, out: inferSimulatedKelvin(t.hue, t.saturation, lo, hi) ?? null }); }
  for (let n = 0; n < 60; n++) { const h = ri(360), s = ri(101); infers.push({ hue: h, sat: s, min: lo, max: hi, out: inferSimulatedKelvin(h, s, lo, hi) ?? null }); }
}
write('colors.json', { kelvins, colors, infers, kelvinErrors: [999, 20001, NaN].map((k) => ({ value: Number.isNaN(k) ? null : k, result: attempt(() => kelvinToHSI(k)) })) });

// ---------- transitions ----------
const randState = (): FixtureState => {
  const mode = (['cct', 'hsi', 'effect'] as const)[ri(10) === 0 ? 2 : ri(2)];
  const s: FixtureState = { sleep: ri(3) === 0, intensity: ri(1001), mode, observedAt: 'x' };
  if (mode === 'cct') { if (ri(15)) s.cct = 2500 + ri(51) * 100; if (ri(3)) s.gm = (ri(21) - 10) * 10; }
  if (mode === 'hsi') { if (ri(15)) s.hue = ri(360); if (ri(15)) s.sat = ri(101); }
  if (mode === 'effect') { s.effect = 'fire'; }
  if (ri(5) === 0) { s.fan = { mode: 'smart' }; }
  return s;
};
const transitions = Array.from({ length: 600 }, () => { const a = randState(), b = randState(); const f = [0, 0.25, 0.5, 0.49999, 1][ri(5)]; const fr = ri(2) ? f : rnd(); return { from: a, to: b, fraction: fr, result: attempt(() => strip(interpolateState(a, b, fr))) }; });
write('transitions.json', transitions);

// ---------- configuration / product / proxy / media ----------
const raw = Buffer.from('020011020102333369000A0000000A01000002000300001002100410061007100013011311020000', 'hex');
const comps = [] as unknown[];
for (let cut = 0; cut <= raw.length; cut++) comps.push({ data: hex(raw.subarray(0, cut)), primary: 6, result: attempt(() => composition(raw.subarray(0, cut), 6)) });
for (let n = 0; n < 80; n++) { const d = bytes(12 + ri(30)); d[0] = 2; d[1] = n % 9 === 0 ? 1 : 0; for (let o = 12; o + 3 < d.length; o += 4) { d[o + 2] = ri(4); d[o + 3] = ri(2); } comps.push({ data: hex(d), primary: n, result: attempt(() => composition(d, n)) }); }
const proxies = [] as unknown[];
for (let len = 0; len <= 80; len += 1) for (const size of [19, 7]) { const d = bytes(len); const t = ri(4); proxies.push({ type: t, size, data: hex(d), fragments: proxyFragments(t, d, size).map(hex) }); }
const audio = [] as unknown[];
for (let n = 0; n < 40; n++) { const count = n === 0 ? 0 : 1 + ri(50); const d = Buffer.alloc(count * 4 + (n === 1 ? 2 : 0)); for (let i = 0; i + 4 <= d.length; i += 4) d.writeFloatLE((rnd() * 2 - 1) * (n % 5 === 4 ? 4 : 1), i); if (n === 2) d.writeFloatLE(NaN, 0); if (n === 3) d.writeFloatLE(Infinity, 4); audio.push({ data: hex(d), result: attempt(() => decodeAudio(d)) }); }
const image = [] as unknown[];
for (let n = 0; n < 40; n++) { const d = bytes(n === 0 ? 0 : n === 1 ? 4 : 3 * (1 + ri(400))); image.push({ data: hex(d), result: attempt(() => decodeImage(d)) }); }
write('misc.json', { compositions: comps, proxies, audio, image });
console.log('ok');
