// Regenerates the Desktop library import vectors from the TypeScript implementation (deterministic seed).
// Run from the repository root: npx tsx rust/crates/amaran-ble/tests/fixtures/generate.ts rust/crates/amaran-ble/tests/fixtures
//
// zod validation messages are JSON dumps of the issues; they are replaced with `<schema>` so the Rust test
// only checks that the same record failed validation, not the exact zod wording.

import { writeFileSync } from 'node:fs';
import path from 'node:path';
import { ZodError } from 'zod';
import { desktopEffectState, desktopState, planDesktopImport } from '../../../../../src/ble/desktopLibrary.js';
import { type LibraryImport, LocalLibrary } from '../../../../../src/ble/library.js';
import type { MeshConfig, MeshLight } from '../../../../../src/ble/storage.js';

const out = process.argv[2];
let seed = 0x5eed1234;
function rnd(): number {
  seed |= 0;
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
}
const ri = (n: number) => Math.floor(rnd() * n);
const pick = <T>(items: readonly T[]): T => items[ri(items.length)];

const schema = (message: string) => message.replace(/\[\n {2}\{[\s\S]*?\n\]/g, '<schema>');
function attempt<T>(f: () => T): { ok: T } | { error: string } {
  try {
    return { ok: JSON.parse(JSON.stringify(f())) };
  } catch (e) {
    return { error: e instanceof ZodError ? '<schema>' : schema((e as Error).message) };
  }
}

const lights: MeshLight[] = [
  { key: 'back', name: 'Back', mac: '00:00:00:12:34:56', address: 10, model: '150c' },
  { key: 'desk', name: 'Desk', mac: '00:00:00:65:43:21', address: 6, model: '200x-s' },
  { key: 'fill', name: 'Fill', mac: 'A4C138AABBCC', address: 14, model: '200x' },
  { key: 'ray', name: 'Ray', mac: 'a4-c1-38-01-02-03', address: 18, model: 'ray-120c' },
];
const config = (keys: string[]): MeshConfig => ({
  netKey: '0'.repeat(32),
  appKey: '1'.repeat(32),
  source: 32766,
  lights: keys.map((key) => lights.find((light) => light.key === key) as MeshLight),
});

// ---------- desktopState ----------
const stateCases: unknown[] = [];
const fixed = [
  [0, { cct: 5600, gm: 100, intensity: 680, sleep: true }],
  [0, { cct: 3200, gm: 70, intensity: 13, sleep: false }],
  [0, { cct: 3249, gm: 95, intensity: 15, sleep: false }],
  [0, { cct: 3250, gm: 105, intensity: 1000, sleep: false }],
  [0, { cct: 3200, intensity: 10, sleep: false }],
  [0, { cct: 3200, gm: 201, intensity: 10, sleep: false }],
  [0, { cct: 2200, gm: 100, intensity: 10, sleep: false }],
  [0, { cct: 10000, gm: 100, intensity: 10, sleep: false }],
  [0, { gm: 100, intensity: 10, sleep: false }],
  [0, { cct: 3200, gm: 100, intensity: 10.5, sleep: false }],
  [0, { cct: 3200, gm: 100, intensity: 1001, sleep: false }],
  [0, { cct: 3200, gm: 100, intensity: 10, sleep: false, extra: 1 }],
  [0, { cct: 3200, gm: 100, intensity: 10 }],
  [0, 'nope'],
  [1, { hue: 120, sat: 80, intensity: 500, sleep: false }],
  [1, { hue: 360, saturation: 100, intensity: 0, sleep: true }],
  [1, { hue: 361, sat: 80, intensity: 500, sleep: false }],
  [1, { hue: 120, intensity: 500, sleep: false }],
  [1, { cct: 3200, gm: 100, intensity: 500, sleep: false }],
  [2, { cct: 3200, gm: 100, intensity: 500, sleep: false }],
  [7, {}],
] as const;
for (const light of lights)
  for (const [mode, value] of fixed) {
    stateCases.push({
      light: light.key,
      mode,
      value,
      updated: 123,
      result: attempt(() => desktopState(light, mode, value, 123)),
    });
  }
for (let i = 0; i < 120; i++) {
  const light = pick(lights);
  const mode = pick([0, 0, 1, 1, 3]);
  const value: Record<string, unknown> = { intensity: ri(1100), sleep: rnd() < 0.3 };
  if (mode !== 1 || rnd() < 0.2) value.cct = 1800 + ri(9000) + (rnd() < 0.3 ? 0.5 : 0);
  if (rnd() < 0.85) value.gm = ri(220);
  if (mode !== 0 || rnd() < 0.2) {
    value.hue = ri(370);
    value[rnd() < 0.5 ? 'sat' : 'saturation'] = ri(105);
  }
  const updated = 1_700_000_000_000 + ri(100_000_000) * 1000;
  stateCases.push({
    light: light.key,
    mode,
    value,
    updated,
    result: attempt(() => desktopState(light, mode, value, updated)),
  });
}

// ---------- desktopEffectState ----------
const effectFields: Record<number, string[]> = {
  4: ['cct', 'gm'],
  5: ['speed', 'trigger_mode', 'cct', 'gm'],
  6: ['cct_type'],
  8: ['cct_type'],
  9: ['trigger_mode', 'effect_mode', 'cct', 'gm', 'hue', 'sat'],
  10: ['trigger_mode', 'effect_mode', 'cct', 'gm', 'hue', 'sat'],
  11: ['speed', 'trigger_mode', 'effect_mode', 'cct', 'gm', 'hue', 'sat'],
  12: ['speed', 'trigger_mode', 'effect_mode', 'cct', 'gm', 'hue', 'sat'],
  14: ['color'],
  16: ['sat'],
  17: ['type'],
};
const fieldValue = (field: string): number => {
  switch (field) {
    case 'cct':
      return 2000 + ri(9000);
    case 'gm':
      return pick([100, 100, 100, 95, 104, 105, 70, 130, 0, 200, 201]);
    case 'hue':
      return ri(365);
    case 'sat':
      return ri(104);
    case 'speed':
      return ri(12);
    case 'trigger_mode':
      return ri(4);
    case 'effect_mode':
      return ri(2);
    default:
      return ri(4);
  }
};
const effectCases: unknown[] = [];
for (let i = 0; i < 400; i++) {
  const light = pick(lights);
  const type = rnd() < 0.05 ? pick([1, 3, 7, 13, 15, 18]) : pick(Object.keys(effectFields).map(Number));
  const value: Record<string, unknown> = {
    sleep: rnd() < 0.3,
    intensity: rnd() < 0.05 ? 101 : ri(101),
    frequency: rnd() < 0.05 ? 0 : 1 + ri(10),
  };
  for (const field of effectFields[type] ?? []) if (rnd() > 0.03) value[field] = fieldValue(field);
  if (rnd() < 0.03) value.extra = 1;
  const updated = 1_700_000_000_000 + ri(100_000_000) * 1000;
  effectCases.push({
    light: light.key,
    type,
    value,
    updated,
    result: attempt(() => desktopEffectState(light, type, value, updated)),
  });
}

// ---------- planDesktopImport ----------
type Rows = Record<string, unknown[]>;
const empty = (): Rows => ({
  fixtures: [],
  scenes: [],
  scene_detail: [],
  groups: [],
  group_detail: [],
  quick_shots: [],
  quickshot_detail: [],
  presets: [],
});
const planCases: unknown[] = [];
const plan = (name: string, keys: string[], prefix: string | undefined, rows: Rows) => {
  const read = (_database: string, sql: string) => rows[sql.split(' FROM ')[1]];
  const result = attempt(() => planDesktopImport('unused', config(keys), prefix, read));
  if ('ok' in result) {
    const report = result.ok as { errors: string[] };
    report.errors = report.errors.map(schema);
  }
  planCases.push({ name, lights: keys, prefix: prefix ?? null, rows, result });
};

plan('quickshot and workspace', ['back'], 'Imported', {
  ...empty(),
  fixtures: [{ uuid: 'aa', mac_address: lights[0].mac, code: '400J5' }],
  scenes: [{ uuid: 'bb', name: 'Studio', update_time: 123 }],
  scene_detail: [{ scene_uuid: 'bb', node_name: '400J5-123456' }],
  quick_shots: [{ uuid: 'cc', name: 'Night', update_time: 123 }],
  quickshot_detail: [
    {
      quick_shot_id: 'cc',
      node_name: '400J5-123456',
      light_mode: 0,
      parameters: '{"gm":100,"cct":2700,"intensity":10,"sleep":false}',
      update_time: 123,
    },
  ],
});
plan('unmapped quickshot fixture', ['back'], 'Imported', {
  ...empty(),
  fixtures: [{ uuid: 'aa', mac_address: lights[0].mac, code: '400J5' }],
  quick_shots: [{ uuid: 'cc', name: 'Night', update_time: 123 }],
  quickshot_detail: [{ quick_shot_id: 'cc', node_name: 'unknown', light_mode: 0, parameters: '{}', update_time: 123 }],
});
const effectRows = [
  [4, 'Paparazzi', { sleep: false, intensity: 50, frequency: 5, cct: 2500, gm: 70 }],
  [5, 'Lightning', { sleep: false, intensity: 51, frequency: 4, speed: 6, trigger_mode: 2, cct: 3200, gm: 100 }],
  [6, 'TV', { sleep: false, intensity: 52, frequency: 3, cct_type: 2 }],
  [8, 'Fire', { sleep: false, intensity: 53, frequency: 2, cct_type: 1 }],
  [
    9,
    'Strobe',
    { sleep: false, intensity: 54, frequency: 6, trigger_mode: 1, effect_mode: 0, cct: 3200, gm: 100, hue: 100, sat: 60 },
  ],
  [
    10,
    'Explosion',
    { sleep: true, intensity: 55, frequency: 7, trigger_mode: 2, effect_mode: 0, cct: 5600, gm: 100, hue: 110, sat: 61 },
  ],
  [
    11,
    'Faulty',
    {
      sleep: false,
      intensity: 56,
      frequency: 8,
      speed: 7,
      trigger_mode: 2,
      effect_mode: 1,
      cct: 4300,
      gm: 100,
      hue: 120,
      sat: 80,
    },
  ],
  [
    12,
    'Pulsing',
    {
      sleep: false,
      intensity: 57,
      frequency: 9,
      speed: 8,
      trigger_mode: 0,
      effect_mode: 0,
      cct: 4500,
      gm: 100,
      hue: 130,
      sat: 70,
    },
  ],
  [14, 'Cop car', { sleep: false, intensity: 58, frequency: 5, color: 2 }],
  [16, 'Party', { sleep: false, intensity: 59, frequency: 4, sat: 66 }],
  [17, 'Fireworks', { sleep: false, intensity: 60, frequency: 3, type: 1 }],
] as const;
plan('every effect preset type', ['desk', 'back'], 'Desktop', {
  ...empty(),
  fixtures: [
    { uuid: 'aa', mac_address: lights[1].mac, code: '400Q5' },
    { uuid: 'ab', mac_address: lights[0].mac, code: '400J5' },
  ],
  presets: effectRows.map(([type, name, data], index) => ({
    id: `${index + 1}`,
    category: 2,
    type,
    name,
    data: JSON.stringify(data),
    update_time: 1000 + index,
  })),
});
plan('duplicate names and unsupported presets', ['back'], 'Imported', {
  ...empty(),
  fixtures: [{ uuid: 'aa', mac_address: lights[0].mac, code: '400J5' }],
  presets: [
    {
      id: 'a1',
      category: 2,
      type: 4,
      name: 'Effect',
      data: '{"sleep":false,"intensity":50,"frequency":5,"cct":2500,"gm":100}',
      update_time: 1,
    },
    {
      id: 'a2',
      category: 2,
      type: 4,
      name: ' Effect ',
      data: '{"sleep":false,"intensity":50,"frequency":5,"cct":2500,"gm":100}',
      update_time: 2,
    },
    { id: 'a3', category: 2, type: 3, name: 'Club', data: '{}', update_time: 3 },
    { id: 'a4', category: 1, type: 1, name: 'Color', data: '{}', update_time: 4 },
    { id: 'a5', category: 2, type: 4, name: 'Bad', data: '{"sleep":false}', update_time: 5 },
  ],
});
plan('no fixtures configured', [], 'Desktop', {
  ...empty(),
  presets: [{ id: 'a1', category: 2, type: 17, name: 'F', data: '{}', update_time: null }],
});
plan('sorted presets and long names', ['fill', 'ray'], 'A long prefix for import tests', {
  ...empty(),
  presets: [
    ...[3, 1, null, 2, 1].map((time, index) => ({
      id: `b${5 - index}`,
      category: 2,
      type: 6,
      name: 'X'.repeat(60),
      data: `{"sleep":false,"intensity":${10 + index},"frequency":3,"cct_type":1}`,
      update_time: time,
    })),
    {
      id: 'c1',
      category: 2,
      type: 16,
      name: 'Party',
      data: '{"sleep":false,"intensity":20,"frequency":3,"sat":50}',
      update_time: 9,
    },
    {
      id: 'c2',
      category: 2,
      type: 4,
      name: 'Tinted',
      data: '{"sleep":false,"intensity":20,"frequency":3,"cct":3200,"gm":130}',
      update_time: 10,
    },
  ],
});
plan('groups and workspaces', ['back', 'desk', 'fill'], 'Desktop', {
  ...empty(),
  fixtures: [
    { uuid: 'AA-01', mac_address: '00:00:00:12:34:56', code: '400J5' },
    { uuid: 'aa02', mac_address: '00000065-4321', code: '400q5' },
    { uuid: 'aa03', mac_address: 'A4:C1:38:AA:BB:CC', code: '400Q5' },
    { uuid: 'aa04', mac_address: '11:22:33:44:55:66', code: '400Q5' },
  ],
  scenes: [
    { uuid: 'B1-B1', name: 'Studio', update_time: 1 },
    { uuid: 'b2', name: 'Broken', update_time: 2 },
    { uuid: 'b3', name: 'Empty', update_time: 3 },
  ],
  scene_detail: [
    { scene_uuid: 'b1b1', node_name: '400J5-123456' },
    { scene_uuid: 'b1b1', node_name: 'aa01' },
    { scene_uuid: 'B1-B1', node_name: '400Q5-654321' },
    { scene_uuid: 'b2', node_name: '400Q5-445566' },
  ],
  groups: [
    { uuid: 'c1', name: 'Key', scene_uuid: 'B1-B1', update_time: 1 },
    { uuid: 'c2', name: 'Loose', scene_uuid: 'ff', update_time: 2 },
    { uuid: 'c3', name: 'Implicit', scene_uuid: 'b1b1', update_time: 3 },
    { uuid: 'c4', name: 'Missing', scene_uuid: 'b1b1', update_time: 4 },
  ],
  group_detail: [
    { group_uuid: 'c1', node_name: '400Q5-AABBCC' },
    { group_uuid: 'c1', node_name: '400q5-aabbcc' },
    { group_uuid: 'c2', node_name: 'AA02' },
    { group_uuid: 'c4', node_name: '400Q5-000000' },
  ],
  quick_shots: [
    { uuid: 'd1', name: 'Warm', update_time: 1_745_945_502_000 },
    { uuid: 'd2', name: 'Duplicate', update_time: 1_745_945_502_000 },
    { uuid: 'd3', name: 'Empty', update_time: 1_745_945_502_000 },
    { uuid: 'd4', name: 'Colour', update_time: 1_745_945_502_000 },
    { uuid: 'd5', name: 'Bad mode', update_time: 1_745_945_502_000 },
  ],
  quickshot_detail: [
    {
      quick_shot_id: 'd1',
      node_name: '400J5-123456',
      light_mode: 0,
      parameters: '{"gm": 100, "cct": 5600, "intensity": 680, "sleep": true}',
      update_time: 0,
    },
    {
      quick_shot_id: 'd1',
      node_name: '400Q5-654321',
      light_mode: 0,
      parameters: '{"gm": 10, "cct": 2700, "intensity": 610, "sleep": false}',
      update_time: 1_746_482_760_000,
    },
    {
      quick_shot_id: 'd2',
      node_name: '400J5-123456',
      light_mode: 0,
      parameters: '{"gm": 100, "cct": 5600, "intensity": 680, "sleep": true}',
      update_time: 1,
    },
    {
      quick_shot_id: 'd2',
      node_name: 'AA01',
      light_mode: 0,
      parameters: '{"gm": 100, "cct": 5600, "intensity": 680, "sleep": true}',
      update_time: 1,
    },
    {
      quick_shot_id: 'd4',
      node_name: '400J5-123456',
      light_mode: 1,
      parameters: '{"hue": 200, "sat": 40, "intensity": 300, "sleep": false}',
      update_time: 1,
    },
    {
      quick_shot_id: 'd5',
      node_name: '400Q5-AABBCC',
      light_mode: 1,
      parameters: '{"hue": 200, "sat": 40, "intensity": 300, "sleep": false}',
      update_time: 1,
    },
  ],
});
plan('empty prefix', ['back'], '  ', empty());
plan('long prefix', ['back'], 'P'.repeat(31), empty());
plan('default prefix', ['back'], undefined, {
  ...empty(),
  quick_shots: [{ uuid: 'cc', name: 'Night', update_time: 123 }],
});
plan('invalid uuid', ['back'], 'Desktop', {
  ...empty(),
  fixtures: [{ uuid: 'not-hex', mac_address: lights[0].mac, code: '400J5' }],
});
plan('missing column', ['back'], 'Desktop', { ...empty(), scenes: [{ uuid: 'aa', name: 'x' }] });

// ---------- LocalLibrary.importLibrary ----------
const state = (cct: number) => ({
  sleep: false,
  intensity: 500,
  mode: 'cct' as const,
  cct,
  observedAt: '2026-01-01T00:00:00.000Z',
});
const importPlan = (name: string, cct = 3200): LibraryImport => ({
  groups: [{ id: 'group:desktop:a', name: `${name} group`, members: ['back'] }],
  entries: [
    { collection: 'quickshots', entry: { id: 'desktop:quickshot:a', name: `${name} shot`, states: { back: state(cct) } } },
    { collection: 'presets', entry: { id: 'desktop:preset:a', name: ` ${name} preset `, states: { back: state(cct) } } },
  ],
});
const library = new LocalLibrary();
const libraryCases: readonly [LibraryImport, boolean, boolean][] = [
  [importPlan('A'), false, false],
  [importPlan('A'), true, false],
  [importPlan('A'), true, false],
  [importPlan('A', 4000), false, false],
  [importPlan('A', 4000), true, true],
  [importPlan('B'), true, false],
  [importPlan('B'), true, true],
  [{ groups: [{ id: 'group:other', name: 'b group', members: [] }], entries: [] }, false, false],
  [
    {
      groups: [],
      entries: [
        { collection: 'scenes', entry: { id: 's1', name: 'Same', states: { back: state(3200) } } },
        { collection: 'scenes', entry: { id: 's2', name: 'same', states: { back: state(3200) } } },
      ],
    },
    false,
    false,
  ],
];
const libraryResults = libraryCases.map(([step, apply, replace]) => ({
  plan: step,
  apply,
  replace,
  result: attempt(() => library.importLibrary(step, apply, replace)),
  after: { groups: library.groups(), presets: library.list('presets'), quickshots: library.list('quickshots') },
}));

writeFileSync(
  path.join(out, 'desktop.json'),
  `${JSON.stringify({ states: stateCases, effects: effectCases, plans: planCases, library: libraryResults })}\n`
);
