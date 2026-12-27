import { execFileSync } from 'node:child_process';
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import os from 'node:os';
import path from 'node:path';
import { describe, expect, it } from 'vitest';
import { desktopDeviceKeys, desktopRows, desktopRowsCli, withDesktopDatabase } from '../ble/desktop.js';
import { desktopEffectState, desktopState, planDesktopImport } from '../ble/desktopLibrary.js';
import { LocalLibrary } from '../ble/library.js';
import type { MeshConfig, MeshLight } from '../ble/storage.js';

const require = createRequire(import.meta.url);

function loadNodeSqliteModule(): { DatabaseSync: typeof import('node:sqlite').DatabaseSync } | null {
  try {
    const mod = require('node:sqlite') as Partial<typeof import('node:sqlite')>;
    return typeof mod.DatabaseSync === 'function'
      ? (mod as { DatabaseSync: typeof import('node:sqlite').DatabaseSync })
      : null;
  } catch {
    return null;
  }
}

const hasSqliteCli = (() => {
  try {
    execFileSync('sqlite3', ['--version'], { stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
})();

function createSqliteDatabase(filename: string, statements: string[]): void {
  const sqlite = loadNodeSqliteModule();
  if (sqlite) {
    const db = new sqlite.DatabaseSync(filename);
    try {
      db.exec('BEGIN');
      for (const sql of statements) db.exec(sql);
      db.exec('COMMIT');
    } finally {
      db.close();
    }
    return;
  }
  if (!hasSqliteCli) {
    throw new Error('Neither node:sqlite nor sqlite3 CLI is available in this test environment');
  }
  execFileSync('sqlite3', [filename], {
    input: `${statements.join(';\n')};\n`,
    encoding: 'utf8',
  });
}

const SCHEMA_SQL = `
  CREATE TABLE mesh (net_key TEXT, app_key TEXT);
  CREATE TABLE fixtures (uuid TEXT, mac_address TEXT, code TEXT, node_address INTEGER, device_key TEXT);
  CREATE TABLE scenes (uuid TEXT, name TEXT, update_time INTEGER);
  CREATE TABLE scene_detail (scene_uuid TEXT, node_name TEXT);
  CREATE TABLE groups (uuid TEXT, name TEXT, scene_uuid TEXT, update_time INTEGER);
  CREATE TABLE group_detail (group_uuid TEXT, node_name TEXT);
  CREATE TABLE quick_shots (uuid TEXT, name TEXT, update_time INTEGER);
  CREATE TABLE quickshot_detail (quick_shot_id TEXT, node_name TEXT, light_mode INTEGER, parameters TEXT, update_time INTEGER);
  CREATE TABLE presets (id TEXT, category INTEGER, type INTEGER, name TEXT, data TEXT, update_time INTEGER);
`;

const light = { key: 'back', name: 'Back', mac: '00:00:00:12:34:56', address: 10, model: '150c' as const };
const desk = { key: 'desk', name: 'Desk', mac: '00:00:00:65:43:21', address: 6, model: '200x-s' as const };
const config: MeshConfig = { netKey: '0'.repeat(32), appKey: '1'.repeat(32), source: 32766, lights: [light] };

describe('Desktop library import', () => {
  it('converts Desktop tint units and preserves sleeping remembered brightness', () => {
    expect(desktopState(light, 0, { cct: 5600, gm: 100, intensity: 680, sleep: true }, 123)).toMatchObject({
      mode: 'cct',
      gm: 0,
      intensity: 680,
      sleep: true,
    });
    expect(desktopState(light, 0, { cct: 3200, gm: 70, intensity: 13, sleep: false }, 123)).toMatchObject({
      gm: -30,
      intensity: 10,
    });
    expect(() => desktopState(light, 7, {}, 123)).toThrow();
    expect(() => desktopState(light, 0, { cct: 3200, intensity: 10, sleep: false }, 123)).toThrow('tint');
  });
  it('maps quickshots and workspaces without importing credentials or applying lights', () => {
    const rows: Record<string, unknown[]> = {
      fixtures: [{ uuid: 'aa', mac_address: light.mac, code: '400J5' }],
      scenes: [{ uuid: 'bb', name: 'Studio', update_time: 123 }],
      scene_detail: [{ scene_uuid: 'bb', node_name: '400J5-123456' }],
      groups: [],
      group_detail: [],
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
      presets: [],
    };
    const read = (_database: string, sql: string) => rows[sql.split(' FROM ')[1]];
    const report = planDesktopImport('unused', config, 'Imported', read);
    expect(report.errors).toEqual([]);
    expect(report.plan.groups[0].members).toEqual(['back']);
    expect(report.plan.entries[0].entry.states.back.gm).toBe(0);
    const library = new LocalLibrary();
    expect(library.importLibrary(report.plan, false)).toMatchObject({ applied: false, created: 2 });
    expect(library.groups()).toEqual([]);
    library.importLibrary(report.plan, true);
    expect(library.importLibrary(report.plan, true)).toMatchObject({ created: 0, unchanged: 2 });
    rows.quickshot_detail = [
      { quick_shot_id: 'cc', node_name: 'unknown', light_mode: 0, parameters: '{}', update_time: 123 },
    ];
    expect(planDesktopImport('unused', config, 'Imported', read).errors[0]).toContain('Unmapped');
  });
  it('imports every supported Desktop effect preset with exact parameter conversion', () => {
    const effectRows = [
      [4, 'Paparazzi', { sleep: false, intensity: 50, frequency: 5, cct: 2500, gm: 70 }],
      [5, 'Lightning', { sleep: false, intensity: 51, frequency: 4, speed: 6, trigger_mode: 2, cct: 3200, gm: 100 }],
      [6, 'TV', { sleep: false, intensity: 52, frequency: 3, cct_type: 2 }],
      [8, 'Fire', { sleep: false, intensity: 53, frequency: 2, cct_type: 1 }],
      [
        9,
        'Strobe',
        {
          sleep: false,
          intensity: 54,
          frequency: 6,
          trigger_mode: 1,
          effect_mode: 0,
          cct: 3200,
          gm: 100,
          hue: 100,
          sat: 60,
        },
      ],
      [
        10,
        'Explosion',
        {
          sleep: true,
          intensity: 55,
          frequency: 7,
          trigger_mode: 2,
          effect_mode: 0,
          cct: 5600,
          gm: 100,
          hue: 110,
          sat: 61,
        },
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
    const rows: Record<string, unknown[]> = {
      fixtures: [
        { uuid: 'aa', mac_address: desk.mac, code: '400Q5' },
        { uuid: 'ab', mac_address: light.mac, code: '400J5' },
      ],
      scenes: [],
      scene_detail: [],
      groups: [],
      group_detail: [],
      quick_shots: [],
      quickshot_detail: [],
      presets: effectRows.map(([type, name, data], index) => ({
        id: `${index + 1}`,
        category: 2,
        type,
        name,
        data: JSON.stringify(data),
        update_time: 1000 + index,
      })),
    };
    const read = (_database: string, sql: string) => rows[sql.split(' FROM ')[1]];
    const report = planDesktopImport('unused', { ...config, lights: [desk, light] }, 'Desktop', read);
    expect(report.errors).toEqual([]);
    const presets = report.plan.entries.filter((item) => item.collection === 'presets');
    expect(presets).toHaveLength(11);
    expect(presets.map((item) => Object.values(item.entry.states)[0].effect)).toEqual([
      'paparazzi',
      'lightning',
      'tv',
      'fire',
      'strobe',
      'explosion',
      'faulty-bulb',
      'pulsing',
      'cop-car',
      'party-lights',
      'fireworks',
    ]);
    expect(presets[0].entry.states.back).toMatchObject({ intensity: 500, cct: 2500, gm: -30 });
    expect(presets[1].entry.states.desk).toMatchObject({ speed: 6, trigger: 2 });
    expect(presets[4].entry.states.desk).toMatchObject({ trigger: 1, cct: 3200 });
    expect(presets[6].entry.states.back).toMatchObject({ hue: 120, sat: 80, speed: 7, trigger: 2 });
    expect(presets[8].entry.states.back).toMatchObject({ palette: 2 });
    expect(presets[9].entry.states.back).toMatchObject({ sat: 66 });
    expect(presets[10].entry.states.desk).toMatchObject({ palette: 1 });
  });
  it('keeps duplicate Desktop names and rejects unrepresentable effect records', () => {
    const rows: Record<string, unknown[]> = {
      fixtures: [{ uuid: 'aa', mac_address: light.mac, code: '400J5' }],
      scenes: [],
      scene_detail: [],
      groups: [],
      group_detail: [],
      quick_shots: [],
      quickshot_detail: [],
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
          name: 'Effect',
          data: '{"sleep":false,"intensity":50,"frequency":5,"cct":2500,"gm":100}',
          update_time: 2,
        },
        { id: 'a3', category: 2, type: 3, name: 'Club', data: '{}', update_time: 3 },
        { id: 'a4', category: 1, type: 1, name: 'Color', data: '{}', update_time: 4 },
      ],
    };
    const read = (_database: string, sql: string) => rows[sql.split(' FROM ')[1]];
    const report = planDesktopImport('unused', config, 'Imported', read);
    expect(report.plan.entries.map((item) => item.entry.name)).toEqual(['Imported: Effect', 'Imported: Effect (2)']);
    expect(report.errors).toEqual([expect.stringContaining('Unsupported Desktop effect type 3')]);
    expect(report.warnings).toContain('Skipped Desktop preset Color: category 1 is not an effect preset');
  });
  it('validates Desktop effect fields against the destination fixture', () => {
    expect(
      desktopEffectState(
        light,
        11,
        {
          sleep: false,
          intensity: 50,
          frequency: 5,
          speed: 4,
          trigger_mode: 1,
          effect_mode: 1,
          cct: 3200,
          gm: 100,
          hue: 240,
          sat: 75,
        },
        123
      )
    ).toMatchObject({ effect: 'faulty-bulb', intensity: 500, speed: 4, trigger: 1, hue: 240, sat: 75 });
    expect(() =>
      desktopEffectState(desk, 4, { sleep: false, intensity: 50, frequency: 5, cct: 3200, gm: 70 }, 123)
    ).toThrow('non-neutral G/M');
  });
  it('does not silently replace local or native records', () => {
    const library = new LocalLibrary();
    const plan = { groups: [{ id: 'group:desktop:test', name: 'Imported', members: ['back'] }], entries: [] };
    library.importLibrary(plan, true);
    expect(() => library.importLibrary({ ...plan, groups: [{ ...plan.groups[0], name: 'Changed' }] }, true)).toThrow(
      'replacement'
    );
    library.setNativeGroup(plan.groups[0].id, { address: 0xc100, managed: ['back'], status: 'ready' });
    expect(() => library.importLibrary(plan, true, true)).toThrow('native subscriptions');
  });

  it('imports a real SQLite database over a single connection and matches CLI fallback', () => {
    if (!loadNodeSqliteModule() && !hasSqliteCli) return;
    const dir = mkdtempSync(path.join(os.tmpdir(), 'amaran-desktop-test-'));
    try {
      const dbPath = path.join(dir, 'desktop.db');
      const devKeyBack = 'a'.repeat(32);
      const devKeyDesk = 'b'.repeat(32);
      createSqliteDatabase(dbPath, [
        SCHEMA_SQL,
        `INSERT INTO mesh VALUES ('${config.netKey}', '${config.appKey}')`,
        `INSERT INTO fixtures VALUES ('aa01', '${desk.mac}', '400Q5', ${desk.address}, '${devKeyDesk}')`,
        `INSERT INTO fixtures VALUES ('aa02', '${light.mac}', '400J5', ${light.address}, '${devKeyBack}')`,
        `INSERT INTO scenes VALUES ('bb-01', 'Studio', 1000)`,
        `INSERT INTO scene_detail VALUES ('bb01', '400Q5-654321'), ('bb01', '400J5-123456')`,
        `INSERT INTO groups VALUES ('cc01', 'Key', 'bb-01', 1000), ('cc02', 'Implicit', 'bb-01', 1001)`,
        `INSERT INTO group_detail VALUES ('cc01', '400J5-123456')`,
        `INSERT INTO quick_shots VALUES ('dd01', 'Evening', 1745000000000)`,
        `INSERT INTO quickshot_detail VALUES ('dd01', '400J5-123456', 0, '{"cct":3200,"gm":80,"intensity":500,"sleep":false}', 1745000001000)`,
        `INSERT INTO quickshot_detail VALUES ('dd01', '400Q5-654321', 0, '{"cct":5600,"intensity":750,"sleep":true}', 0)`,
        `INSERT INTO presets VALUES ('ee01', 2, 14, 'Police', '{"sleep":false,"intensity":50,"frequency":5,"color":1}', 2000)`,
        `INSERT INTO presets VALUES ('ee02', 1, 1, 'NonEffect', '{}', 2001)`,
      ]);
      const multiConfig: MeshConfig = { ...config, lights: [desk, light] };

      const directReport = planDesktopImport(dbPath, multiConfig, 'Desktop');
      if (hasSqliteCli) {
        const cliReport = planDesktopImport(dbPath, multiConfig, 'Desktop', desktopRowsCli);
        expect(directReport).toEqual(cliReport);
      }
      expect(directReport.errors).toEqual([]);
      expect(directReport.warnings).toHaveLength(3);
      expect(directReport.plan.groups).toHaveLength(2);
      expect(directReport.plan.groups[0].members).toEqual(['desk', 'back']);
      expect(directReport.plan.groups[1]).toMatchObject({
        name: 'Desktop: Studio / Key',
        members: ['back'],
      });
      expect(directReport.plan.entries).toHaveLength(2);
      expect(directReport.plan.entries[0].entry.states.back).toMatchObject({ cct: 3200, gm: -20, intensity: 500 });
      expect(directReport.plan.entries[0].entry.states.desk).toMatchObject({
        cct: 5600,
        intensity: 750,
        sleep: true,
        observedAt: new Date(1745000000000).toISOString(),
      });
      expect(directReport.plan.entries[1].entry.states.back).toMatchObject({ effect: 'cop-car', palette: 1 });

      // Read-only permissions on the SQLite file must succeed cleanly.
      chmodSync(dbPath, 0o444);
      expect(planDesktopImport(dbPath, multiConfig, 'Desktop')).toEqual(directReport);

      // Single-connection device key import & helper APIs.
      const keyed = desktopDeviceKeys(dbPath, multiConfig);
      expect(keyed.lights.map((item) => item.deviceKey)).toEqual([devKeyDesk, devKeyBack]);
      expect(desktopRows(dbPath, 'SELECT uuid FROM scenes')).toHaveLength(1);
      expect(withDesktopDatabase(dbPath, (read) => read('SELECT uuid FROM scenes'))).toHaveLength(1);

      expect(() => desktopDeviceKeys(dbPath, { ...multiConfig, netKey: 'f'.repeat(32) })).toThrow(
        'does not match the configured mesh keys'
      );
      expect(() =>
        desktopDeviceKeys(dbPath, {
          ...multiConfig,
          lights: [{ key: 'missing', name: 'Missing', mac: 'ff:ff:ff:ff:ff:ff', address: 99, model: '200x' }],
        })
      ).toThrow('No matching Device Key for Missing');
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('handles corrupt and missing database files cleanly', () => {
    const dir = mkdtempSync(path.join(os.tmpdir(), 'amaran-desktop-bad-'));
    try {
      const corruptPath = path.join(dir, 'corrupt.db');
      writeFileSync(corruptPath, 'not a valid sqlite database');
      expect(() => planDesktopImport(corruptPath, config)).toThrow();
      expect(() => desktopDeviceKeys(corruptPath, config)).toThrow();
      expect(() => planDesktopImport(path.join(dir, 'does-not-exist.db'), config)).toThrow();
      expect(() => desktopDeviceKeys(path.join(dir, 'does-not-exist.db'), config)).toThrow();
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it('normalizes BLOB JSON cells, large integers outside MAX_SAFE_INTEGER, and quickshot fallback rows', () => {
    if (loadNodeSqliteModule() || hasSqliteCli) {
      const dir = mkdtempSync(path.join(os.tmpdir(), 'amaran-desktop-edge-'));
      try {
        const dbPath = path.join(dir, 'edge.db');
        const devKey = 'a'.repeat(32);
        createSqliteDatabase(dbPath, [
          SCHEMA_SQL,
          `INSERT INTO mesh VALUES ('${config.netKey}', '${config.appKey}')`,
          `INSERT INTO fixtures VALUES ('aa02', '${light.mac}', '400J5', ${light.address}, '${devKey}')`,
          `INSERT INTO quick_shots VALUES ('dd01', 'BlobShot', 1745000000000)`,
          `INSERT INTO quickshot_detail VALUES ('dd01', '400J5-123456', 0, CAST('{"cct":3200,"gm":100,"intensity":500,"sleep":false}' AS BLOB), 1745000001000)`,
          `INSERT INTO presets VALUES ('ee02', 1, 1, 'HugeTimeNonEffect', '{}', 9223372036854775807)`,
        ]);
        const report = planDesktopImport(dbPath, config, 'Desktop');
        expect(report.errors).toEqual([]);
        expect(report.plan.entries).toHaveLength(1);
        expect(report.plan.entries[0].entry.states.back).toMatchObject({ cct: 3200, gm: 0, intensity: 500 });
        expect(report.warnings.some((w) => w.includes('HugeTimeNonEffect'))).toBe(true);
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }

    // Also verify quickshot fallback preserves valid quickshots when another row triggers Zod fallback.
    const tables: Record<string, unknown[]> = {
      mesh: [{ net_key: config.netKey, app_key: config.appKey }],
      fixtures: [{ uuid: 'aa02', mac_address: light.mac, code: '400J5', node_address: light.address }],
      scenes: [],
      scene_detail: [],
      groups: [],
      group_detail: [],
      quick_shots: [
        { uuid: 'dd01', name: 'ValidShot', update_time: 1000 },
        { uuid: 'dd02', name: 'InfShot', update_time: 1000 },
      ],
      quickshot_detail: [
        {
          quick_shot_id: 'dd01',
          node_name: '400J5-123456',
          light_mode: 0,
          parameters: '{"cct":4500,"gm":100,"intensity":400,"sleep":false}',
          update_time: 1000,
        },
        {
          quick_shot_id: 'dd02',
          node_name: '400J5-123456',
          light_mode: 0,
          parameters: '{"cct":3200,"gm":100,"intensity":500,"sleep":false}',
          update_time: Number.POSITIVE_INFINITY,
        },
      ],
      presets: [],
    };
    const fallbackReport = planDesktopImport('/unused/desktop.db', config, 'Desktop', (_db, query) => {
      const m = /FROM\s+(\w+)/i.exec(query);
      return m ? (tables[m[1]] ?? []) : [];
    });
    expect(fallbackReport.plan.entries.map((e) => e.entry.name)).toContain('Desktop: ValidShot');
  });

  it('scales cleanly across many fixtures, quickshots, duplicate preset names, and model deduplication', () => {
    const models: MeshLight['model'][] = ['200x', '200x-s', '150c', 'ray-120c'];
    const manyLights: MeshLight[] = [];
    const fixtures: unknown[] = [];
    for (let i = 0; i < 20; i++) {
      const model = models[Math.floor(i / 5)];
      const mac = `a4:c1:38:00:00:${(i + 1).toString(16).padStart(2, '0')}`;
      manyLights.push({
        key: `light_${i}`,
        name: `Light ${i}`,
        mac,
        address: 4 + i * 2,
        model,
      });
      fixtures.push({
        uuid: `f000${i.toString(16).padStart(4, '0')}`,
        mac_address: mac,
        code: model === '150c' || model === 'ray-120c' ? '400J5' : '400Q5',
      });
    }
    const quickShots: unknown[] = [];
    const quickshotDetails: unknown[] = [];
    for (let q = 0; q < 200; q++) {
      const id = `a000${q.toString(16).padStart(4, '0')}`;
      quickShots.push({ uuid: id, name: `Shot ${q}`, update_time: 1745000000000 + q });
      for (let d = 0; d < 5; d++) {
        const lightIdx = (q + d) % 20;
        const macTail = `0000${(lightIdx + 1).toString(16).padStart(2, '0')}`;
        const code = lightIdx >= 10 ? '400J5' : '400Q5';
        quickshotDetails.push({
          quick_shot_id: id,
          node_name: `${code}-${macTail}`,
          light_mode: 0,
          parameters: '{"cct":4500,"gm":100,"intensity":400,"sleep":false}',
          update_time: 1745000000000 + q + d,
        });
      }
    }
    const presets: unknown[] = [
      // Pre-occupy "Desktop: Repeat (2)" to verify O(1) duplicate counter still skips pre-existing collisions.
      {
        id: '00000001',
        category: 2,
        type: 4,
        name: 'Repeat (2)',
        data: '{"sleep":false,"intensity":50,"frequency":5,"cct":3200,"gm":100}',
        update_time: 1,
      },
      // Color-only effect must pick first 150c (light_10), not 200x/200x-s.
      {
        id: '00000002',
        category: 2,
        type: 14,
        name: 'Color Only',
        data: '{"sleep":false,"intensity":50,"frequency":5,"color":2}',
        update_time: 2,
      },
      // 9000K effect must pick first ray-120c (light_15).
      {
        id: '00000003',
        category: 2,
        type: 4,
        name: 'Extreme CCT',
        data: '{"sleep":false,"intensity":50,"frequency":5,"cct":9000,"gm":100}',
        update_time: 3,
      },
      // Unrepresentable 12000K effect must still report every light's failure in order.
      {
        id: '00000004',
        category: 2,
        type: 4,
        name: 'Too Hot',
        data: '{"sleep":false,"intensity":50,"frequency":5,"cct":12000,"gm":100}',
        update_time: 4,
      },
    ];
    for (let i = 0; i < 150; i++) {
      presets.push({
        id: `1000${i.toString(16).padStart(4, '0')}`,
        category: 2,
        type: 4,
        name: 'Repeat',
        data: '{"sleep":false,"intensity":50,"frequency":5,"cct":3200,"gm":100}',
        update_time: 100 + i,
      });
    }
    const rows: Record<string, unknown[]> = {
      fixtures,
      scenes: [],
      scene_detail: [],
      groups: [],
      group_detail: [],
      quick_shots: quickShots,
      quickshot_detail: quickshotDetails,
      presets,
    };
    const read = (_database: string, sql: string) => rows[sql.split(' FROM ')[1]];
    const report = planDesktopImport('unused', { ...config, lights: manyLights }, 'Desktop', read);

    expect(report.errors).toHaveLength(1);
    expect(report.errors[0]).toContain('Effect preset Too Hot:');
    for (const l of manyLights) expect(report.errors[0]).toContain(`${l.key}:`);

    const quickshotEntries = report.plan.entries.filter((e) => e.collection === 'quickshots');
    const presetEntries = report.plan.entries.filter((e) => e.collection === 'presets');
    expect(quickshotEntries).toHaveLength(200);
    expect(presetEntries).toHaveLength(153);
    expect(Object.keys(presetEntries[0].entry.states)).toEqual(['light_0']);
    expect(Object.keys(presetEntries[1].entry.states)).toEqual(['light_10']);
    expect(Object.keys(presetEntries[2].entry.states)).toEqual(['light_15']);

    const repeatNames = presetEntries.slice(3).map((e) => e.entry.name);
    expect(repeatNames[0]).toBe('Desktop: Repeat');
    expect(repeatNames[1]).toBe('Desktop: Repeat (3)');
    expect(repeatNames[repeatNames.length - 1]).toBe('Desktop: Repeat (151)');
    expect(new Set(presetEntries.map((e) => e.entry.name.toLowerCase())).size).toBe(presetEntries.length);
  });

  it('skips non-effect preset blobs in SQLite while preserving byte-identical import output', () => {
    const dir = mkdtempSync(path.join(os.tmpdir(), 'amaran-desktop-blobs-'));
    try {
      const dbPath = path.join(dir, 'desktop.db');
      const hugeNonEffect = JSON.stringify({ thumb: 'X'.repeat(65_536) });
      createSqliteDatabase(dbPath, [
        SCHEMA_SQL,
        `INSERT INTO mesh VALUES ('${config.netKey}', '${config.appKey}')`,
        `INSERT INTO fixtures VALUES ('aa01', '${light.mac}', '400J5', ${light.address}, '${'a'.repeat(32)}')`,
        `INSERT INTO presets VALUES ('ee01', 2, 4, 'Flash', '{"sleep":false,"intensity":50,"frequency":5,"cct":3200,"gm":100}', 1000)`,
        `INSERT INTO presets VALUES ('ee02', 1, 1, 'LargeColorBlob', '${hugeNonEffect}', 1001)`,
        `INSERT INTO presets VALUES ('ee03', 3, 1, 'InvalidJsonNonEffect', 'not-json-at-all', 1002)`,
      ]);
      const report = planDesktopImport(dbPath, config, 'Desktop');
      expect(report.errors).toEqual([]);
      expect(report.plan.entries).toHaveLength(1);
      expect(report.plan.entries[0].entry.name).toBe('Desktop: Flash');
      expect(report.warnings.some((w) => w.includes('LargeColorBlob'))).toBe(true);
      expect(report.warnings.some((w) => w.includes('InvalidJsonNonEffect'))).toBe(true);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
