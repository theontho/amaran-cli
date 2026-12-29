import { z } from 'zod';
import { capabilities, isColorModel, validateAction } from './controller.js';
import { type DesktopQueryReader, desktopRows, withDesktopDatabase } from './desktop.js';
import { type LibraryImport, SavedStateSchema } from './library.js';
import type { MeshConfig, MeshLight } from './storage.js';
import type { FixtureState } from './telink.js';

const ID_RE = /^[0-9a-f-]+$/i;
const MIN_ISO_YEAR_MS = -62_167_219_200_000; // 0000-01-01T00:00:00.000Z
const MAX_ISO_YEAR_MS = 253_402_300_799_999; // 9999-12-31T23:59:59.999Z
const MODEL_ERROR_NAME_SENTINEL = '\u0000__AMARAN_LIGHT_NAME__\u0000';

type ModelErrorTemplate =
  | { kind: 'fixed'; message: string }
  | { kind: 'single'; prefix: string; suffix: string }
  | { kind: 'parts'; parts: string[] };

function buildModelErrorTemplate(message: string): ModelErrorTemplate {
  const first = message.indexOf(MODEL_ERROR_NAME_SENTINEL);
  if (first === -1) return { kind: 'fixed', message };
  const afterFirst = first + MODEL_ERROR_NAME_SENTINEL.length;
  if (message.indexOf(MODEL_ERROR_NAME_SENTINEL, afterFirst) === -1) {
    return { kind: 'single', prefix: message.slice(0, first), suffix: message.slice(afterFirst) };
  }
  return { kind: 'parts', parts: message.split(MODEL_ERROR_NAME_SENTINEL) };
}

function formatModelError(template: ModelErrorTemplate, lightName: string): string {
  if (template.kind === 'fixed') return template.message;
  if (template.kind === 'single') return `${template.prefix}${lightName}${template.suffix}`;
  return template.parts.join(lightName);
}

const CCT_BOUNDS: Record<MeshLight['model'], readonly [number, number]> = {
  '200x': [2700, 6500],
  '200x-s': [2700, 6500],
  '150c': [2500, 7500],
  'ray-120c': [2300, 10000],
};

const Id = z
  .string()
  .regex(ID_RE)
  .transform((value) => value.replaceAll('-', '').toLowerCase());
const Named = z.object({ uuid: Id, name: z.string(), update_time: z.number() });
const FixtureRow = z.object({ uuid: Id, mac_address: z.string(), code: z.string() });
const SceneDetailRow = z.object({ scene_uuid: Id, node_name: z.string() });
const GroupRow = Named.extend({ scene_uuid: z.string() });
const GroupDetailRow = z.object({ group_uuid: Id, node_name: z.string() });
const ShotDetailRow = z.object({
  quick_shot_id: Id,
  node_name: z.string(),
  light_mode: z.number().int(),
  parameters: z.string(),
  update_time: z.number(),
});
const PresetRow = z.object({
  id: Id,
  category: z.number().int(),
  type: z.number().int(),
  name: z.string().trim().min(1),
  data: z.string(),
  update_time: z.number().nullable(),
});
const PrefixSchema = z.string().trim().min(1).max(30);
const FixtureRowsSchema = z.array(FixtureRow);
const NamedRowsSchema = z.array(Named);
const SceneDetailRowsSchema = z.array(SceneDetailRow);
const GroupRowsSchema = z.array(GroupRow);
const GroupDetailRowsSchema = z.array(GroupDetailRow);
const ShotDetailRowsSchema = z.array(ShotDetailRow);
const PresetRowsSchema = z.array(PresetRow);

const Params = z
  .object({
    cct: z.number().optional(),
    gm: z.number().optional(),
    intensity: z.number().int().min(0).max(1000),
    sleep: z.boolean(),
    hue: z.number().optional(),
    sat: z.number().optional(),
    saturation: z.number().optional(),
  })
  .strict();
const EffectBase = {
  sleep: z.boolean(),
  intensity: z.number().int().min(0).max(100),
  frequency: z.number().int().min(1).max(10),
};
const EffectCct = {
  cct: z.number().int(),
  gm: z.number().min(0).max(200),
};
const EffectHsi = {
  hue: z.number().min(0).max(360),
  sat: z.number().min(0).max(100),
};
const Trigger = {
  trigger_mode: z.union([z.literal(0), z.literal(1), z.literal(2)]),
};
const EffectMode = {
  effect_mode: z.union([z.literal(0), z.literal(1)]),
};

const DesktopEffects = {
  4: {
    effect: 'paparazzi',
    schema: z.object({ ...EffectBase, ...EffectCct }).strict(),
  },
  5: {
    effect: 'lightning',
    schema: z.object({ ...EffectBase, speed: z.number().int().min(0).max(10), ...Trigger, ...EffectCct }).strict(),
  },
  6: {
    effect: 'tv',
    schema: z.object({ ...EffectBase, cct_type: z.number().int().min(0).max(2) }).strict(),
  },
  8: {
    effect: 'fire',
    schema: z.object({ ...EffectBase, cct_type: z.number().int().min(0).max(2) }).strict(),
  },
  9: {
    effect: 'strobe',
    schema: z.object({ ...EffectBase, ...Trigger, ...EffectMode, ...EffectCct, ...EffectHsi }).strict(),
  },
  10: {
    effect: 'explosion',
    schema: z.object({ ...EffectBase, ...Trigger, ...EffectMode, ...EffectCct, ...EffectHsi }).strict(),
  },
  11: {
    effect: 'faulty-bulb',
    schema: z
      .object({
        ...EffectBase,
        speed: z.number().int().min(0).max(10),
        ...Trigger,
        ...EffectMode,
        ...EffectCct,
        ...EffectHsi,
      })
      .strict(),
  },
  12: {
    effect: 'pulsing',
    schema: z
      .object({
        ...EffectBase,
        speed: z.number().int().min(0).max(10),
        ...Trigger,
        ...EffectMode,
        ...EffectCct,
        ...EffectHsi,
      })
      .strict(),
  },
  14: {
    effect: 'cop-car',
    schema: z.object({ ...EffectBase, color: z.number().int().min(0).max(2) }).strict(),
  },
  16: {
    effect: 'party-lights',
    schema: z.object({ ...EffectBase, sat: z.number().min(0).max(100) }).strict(),
  },
  17: {
    effect: 'fireworks',
    schema: z.object({ ...EffectBase, type: z.number().int().min(0).max(2) }).strict(),
  },
} as const;

type ParsedParams = z.infer<typeof Params>;
type ParsedFixture = z.infer<typeof FixtureRow>;
type ParsedNamed = z.infer<typeof Named>;
type ParsedGroup = z.infer<typeof GroupRow>;
type ParsedShotDetail = z.infer<typeof ShotDetailRow>;
type ParsedPreset = z.infer<typeof PresetRow>;

function normalizeId(value: unknown): string | undefined {
  if (typeof value !== 'string' || !ID_RE.test(value)) return undefined;
  return value.replaceAll('-', '').toLowerCase();
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

function isInt(value: unknown): value is number {
  return typeof value === 'number' && Number.isInteger(value);
}

function compactMac(value: string): string {
  return value.replace(/[^0-9a-f]/gi, '').toUpperCase();
}

function parseParamsFast(value: unknown): ParsedParams {
  if (isPlainRecord(value)) {
    let cct: number | undefined;
    let gm: number | undefined;
    let intensity: number | undefined;
    let sleep: boolean | undefined;
    let hue: number | undefined;
    let sat: number | undefined;
    let saturation: number | undefined;
    let valid = true;
    for (const key in value) {
      const v = value[key];
      switch (key) {
        case 'cct':
          if (v !== undefined) {
            if (!isFiniteNumber(v)) valid = false;
            else cct = v;
          }
          break;
        case 'gm':
          if (v !== undefined) {
            if (!isFiniteNumber(v)) valid = false;
            else gm = v;
          }
          break;
        case 'intensity':
          if (!isInt(v) || v < 0 || v > 1000) valid = false;
          else intensity = v;
          break;
        case 'sleep':
          if (typeof v !== 'boolean') valid = false;
          else sleep = v;
          break;
        case 'hue':
          if (v !== undefined) {
            if (!isFiniteNumber(v)) valid = false;
            else hue = v;
          }
          break;
        case 'sat':
          if (v !== undefined) {
            if (!isFiniteNumber(v)) valid = false;
            else sat = v;
          }
          break;
        case 'saturation':
          if (v !== undefined) {
            if (!isFiniteNumber(v)) valid = false;
            else saturation = v;
          }
          break;
        default:
          valid = false;
      }
      if (!valid) break;
    }
    if (valid && intensity !== undefined && sleep !== undefined) {
      return { cct, gm, intensity, sleep, hue, sat, saturation };
    }
  }
  return Params.parse(value);
}

function effectTint(gm: number): number {
  return Math.round((gm - 100) / 10) * 10;
}

function finalizeState(state: FixtureState, updated: number): z.infer<typeof SavedStateSchema> {
  if (updated >= MIN_ISO_YEAR_MS && updated <= MAX_ISO_YEAR_MS) {
    return state as z.infer<typeof SavedStateSchema>;
  }
  return SavedStateSchema.parse(state);
}

export function desktopEffectState(
  light: MeshLight,
  type: number,
  value: unknown,
  updated: number
): z.infer<typeof SavedStateSchema> {
  const definition = DesktopEffects[type as keyof typeof DesktopEffects];
  if (!definition) throw new Error(`Unsupported Desktop effect type ${type}`);
  const data = definition.schema.parse(value) as Record<string, number | boolean>;
  const observedAt = new Date(updated).toISOString();
  const sleep = data.sleep as boolean;
  const intensity = (data.intensity as number) * 10;
  const frequency = data.frequency as number;
  const speed = 'speed' in data ? (data.speed as number) : undefined;
  const trigger = 'trigger_mode' in data ? (data.trigger_mode as 0 | 1 | 2) : undefined;
  let cct: number | undefined;
  let gm: number | undefined;
  let hue: number | undefined;
  let sat: number | undefined;
  if ('effect_mode' in data && data.effect_mode === 1) {
    hue = data.hue as number;
    sat = data.sat as number;
  } else if ('cct' in data) {
    cct = Math.round((data.cct as number) / 100) * 100;
    const tint = effectTint(data.gm as number);
    if (capabilities(light).gm_support) gm = tint;
    else if (tint !== 0) throw new Error(`${light.name} cannot reproduce non-neutral G/M`);
  }
  const palette =
    'cct_type' in data
      ? (data.cct_type as number)
      : 'color' in data
        ? (data.color as number)
        : 'type' in data
          ? (data.type as number)
          : undefined;
  if (definition.effect === 'party-lights') sat = data.sat as number;
  const state: FixtureState = {
    sleep,
    intensity,
    mode: 'effect',
    ...(cct === undefined ? {} : { cct }),
    ...(gm === undefined ? {} : { gm }),
    ...(hue === undefined ? {} : { hue }),
    ...(sat === undefined ? {} : { sat }),
    effect: definition.effect,
    frequency,
    ...(speed === undefined ? {} : { speed }),
    ...(trigger === undefined ? {} : { trigger }),
    ...(palette === undefined ? {} : { palette }),
    observedAt,
  };
  const body: Record<string, unknown> = {
    name: state.effect,
    brightness: state.intensity / 10,
    frequency: state.frequency,
    ...(speed === undefined ? {} : { speed }),
    ...(trigger === undefined ? {} : { trigger }),
    ...(cct === undefined ? {} : { kelvin: cct }),
    ...(gm === undefined ? {} : { gm }),
    ...(hue === undefined ? {} : { hue }),
    ...(sat === undefined ? {} : { saturation: sat }),
    ...(palette === undefined ? {} : { palette }),
  };
  validateAction(light, 'effect', body);
  return finalizeState(state, updated);
}

export function desktopState(
  light: MeshLight,
  mode: number,
  value: unknown,
  updated: number
): z.infer<typeof SavedStateSchema> {
  const data = parseParamsFast(value);
  const observedAt = new Date(updated).toISOString();
  const intensity = Math.round(data.intensity / 10) * 10;
  let state: FixtureState;
  if (mode === 0 && data.cct !== undefined) {
    const cct = Math.round(data.cct / 100) * 100;
    let gm: number | undefined;
    if (isColorModel(light.model)) {
      if (data.gm === undefined || data.gm < 0 || data.gm > 200)
        throw new Error('Expected Desktop tint in 0-200 units');
      gm = Math.round((data.gm - 100) / 10) * 10;
    }
    state = {
      sleep: data.sleep,
      intensity,
      mode: 'cct',
      cct,
      ...(gm === undefined ? {} : { gm }),
      observedAt,
    };
    const [cctMin, cctMax] = CCT_BOUNDS[light.model];
    if (cct < cctMin || cct > cctMax) {
      validateAction(light, 'cct', {
        kelvin: cct,
        brightness: intensity / 10,
        ...(gm === undefined ? {} : { gm }),
      });
    }
  } else if (mode === 1 && data.hue !== undefined && (data.sat ?? data.saturation) !== undefined) {
    const sat = data.sat ?? data.saturation;
    state = { sleep: data.sleep, intensity, mode: 'hsi', hue: data.hue, sat, observedAt };
    if (!isColorModel(light.model) || data.hue < 0 || data.hue > 360 || (sat as number) < 0 || (sat as number) > 100) {
      validateAction(light, 'hsi', { hue: state.hue, saturation: state.sat, brightness: intensity / 10 });
    }
  } else throw new Error(`Unsupported Desktop light mode ${mode}; no settings guessed`);
  return finalizeState(state, updated);
}

function parseFixturesFast(raw: unknown[]): ParsedFixture[] {
  if (Array.isArray(raw)) {
    const out: ParsedFixture[] = new Array(raw.length);
    let ok = true;
    for (let i = 0; i < raw.length; i++) {
      const row = raw[i];
      if (!isPlainRecord(row)) {
        ok = false;
        break;
      }
      const uuid = normalizeId(row.uuid);
      if (uuid === undefined || typeof row.mac_address !== 'string' || typeof row.code !== 'string') {
        ok = false;
        break;
      }
      out[i] = { uuid, mac_address: row.mac_address, code: row.code };
    }
    if (ok) return out;
  }
  return FixtureRowsSchema.parse(raw);
}

function parseNamedFast(raw: unknown[]): ParsedNamed[] {
  if (Array.isArray(raw)) {
    const out: ParsedNamed[] = new Array(raw.length);
    let ok = true;
    for (let i = 0; i < raw.length; i++) {
      const row = raw[i];
      if (!isPlainRecord(row)) {
        ok = false;
        break;
      }
      const uuid = normalizeId(row.uuid);
      if (uuid === undefined || typeof row.name !== 'string' || !isFiniteNumber(row.update_time)) {
        ok = false;
        break;
      }
      out[i] = { uuid, name: row.name, update_time: row.update_time };
    }
    if (ok) return out;
  }
  return NamedRowsSchema.parse(raw);
}

function parseMemberIndexFast(
  raw: unknown[],
  ownerField: 'scene_uuid' | 'group_uuid',
  fallbackSchema: typeof SceneDetailRowsSchema | typeof GroupDetailRowsSchema
): Map<string, string[]> {
  if (Array.isArray(raw)) {
    const index = new Map<string, string[]>();
    let ok = true;
    for (let i = 0; i < raw.length; i++) {
      const row = raw[i];
      if (!isPlainRecord(row)) {
        ok = false;
        break;
      }
      const owner = normalizeId(row[ownerField]);
      if (owner === undefined || typeof row.node_name !== 'string') {
        ok = false;
        break;
      }
      let list = index.get(owner);
      if (!list) {
        list = [];
        index.set(owner, list);
      }
      list.push(row.node_name);
    }
    if (ok) return index;
  }
  const rows = fallbackSchema.parse(raw);
  const index = new Map<string, string[]>();
  for (const row of rows as Array<Record<string, string>>) {
    const owner = row[ownerField];
    let list = index.get(owner);
    if (!list) {
      list = [];
      index.set(owner, list);
    }
    list.push(row.node_name);
  }
  return index;
}

function parseGroupsFast(raw: unknown[]): ParsedGroup[] {
  if (Array.isArray(raw)) {
    const out: ParsedGroup[] = new Array(raw.length);
    let ok = true;
    for (let i = 0; i < raw.length; i++) {
      const row = raw[i];
      if (!isPlainRecord(row)) {
        ok = false;
        break;
      }
      const uuid = normalizeId(row.uuid);
      if (
        uuid === undefined ||
        typeof row.name !== 'string' ||
        !isFiniteNumber(row.update_time) ||
        typeof row.scene_uuid !== 'string'
      ) {
        ok = false;
        break;
      }
      out[i] = { uuid, name: row.name, update_time: row.update_time, scene_uuid: row.scene_uuid };
    }
    if (ok) return out;
  }
  return GroupRowsSchema.parse(raw);
}

function parseShotDetailsIndexFast(raw: unknown[]): Map<string, ParsedShotDetail[]> {
  if (Array.isArray(raw)) {
    const index = new Map<string, ParsedShotDetail[]>();
    let ok = true;
    for (let i = 0; i < raw.length; i++) {
      const row = raw[i];
      if (!isPlainRecord(row)) {
        ok = false;
        break;
      }
      const quickShotId = normalizeId(row.quick_shot_id);
      if (
        quickShotId === undefined ||
        typeof row.node_name !== 'string' ||
        !isInt(row.light_mode) ||
        typeof row.parameters !== 'string' ||
        !isFiniteNumber(row.update_time)
      ) {
        ok = false;
        break;
      }
      let list = index.get(quickShotId);
      if (!list) {
        list = [];
        index.set(quickShotId, list);
      }
      list.push({
        quick_shot_id: quickShotId,
        node_name: row.node_name,
        light_mode: row.light_mode,
        parameters: row.parameters,
        update_time: row.update_time,
      });
    }
    if (ok) return index;
  }
  const rows = ShotDetailRowsSchema.parse(raw);
  const index = new Map<string, ParsedShotDetail[]>();
  for (const row of rows) {
    let list = index.get(row.quick_shot_id);
    if (!list) {
      list = [];
      index.set(row.quick_shot_id, list);
    }
    list.push(row);
  }
  return index;
}

function parsePresetsFast(raw: unknown[]): ParsedPreset[] {
  if (Array.isArray(raw)) {
    const out: ParsedPreset[] = new Array(raw.length);
    let ok = true;
    for (let i = 0; i < raw.length; i++) {
      const row = raw[i];
      if (!isPlainRecord(row)) {
        ok = false;
        break;
      }
      const id = normalizeId(row.id);
      const name = typeof row.name === 'string' ? row.name.trim() : '';
      const updateTime = row.update_time;
      if (
        id === undefined ||
        !isInt(row.category) ||
        !isInt(row.type) ||
        name.length === 0 ||
        typeof row.data !== 'string' ||
        (updateTime !== null && !isFiniteNumber(updateTime))
      ) {
        ok = false;
        break;
      }
      out[i] = {
        id,
        category: row.category,
        type: row.type,
        name,
        data: row.data,
        update_time: updateTime,
      };
    }
    if (ok) return out;
  }
  return PresetRowsSchema.parse(raw);
}

function planDesktopImportWith(config: MeshConfig, prefix: string, read: DesktopQueryReader) {
  const cleanPrefix = prefix.trim();
  const fixtures = parseFixturesFast(read('SELECT uuid, mac_address, code FROM fixtures'));
  const lightByMac = new Map<string, MeshLight>();
  for (const item of config.lights) {
    const compact = compactMac(item.mac);
    if (!lightByMac.has(compact)) lightByMac.set(compact, item);
  }
  const mapping = new Map<string, MeshLight>();
  for (const fixture of fixtures) {
    const compact = compactMac(fixture.mac_address);
    const light = lightByMac.get(compact);
    if (light) {
      mapping.set(`${fixture.code}-${compact.slice(-6)}`.toUpperCase(), light);
      mapping.set(fixture.uuid.toUpperCase(), light);
    }
  }
  const sceneRows = parseNamedFast(read('SELECT uuid, name, update_time FROM scenes'));
  const sceneByUuid = new Map<string, ParsedNamed>();
  for (const scene of sceneRows) {
    if (!sceneByUuid.has(scene.uuid)) sceneByUuid.set(scene.uuid, scene);
  }
  const sceneDetailsByScene = parseMemberIndexFast(
    read('SELECT scene_uuid, node_name FROM scene_detail'),
    'scene_uuid',
    SceneDetailRowsSchema
  );
  const groups = parseGroupsFast(read('SELECT uuid, name, scene_uuid, update_time FROM groups'));
  const groupDetailsByGroup = parseMemberIndexFast(
    read('SELECT group_uuid, node_name FROM group_detail'),
    'group_uuid',
    GroupDetailRowsSchema
  );
  const shots = parseNamedFast(read('SELECT uuid, name, update_time FROM quick_shots'));
  const detailsByShot = parseShotDetailsIndexFast(
    read('SELECT quick_shot_id, node_name, light_mode, parameters, update_time FROM quickshot_detail')
  );
  const presets = parsePresetsFast(
    read(
      "SELECT id, category, type, name, CASE WHEN category = 2 THEN data ELSE '' END AS data, update_time FROM presets"
    )
  ).sort((a, b) => (a.update_time ?? 0) - (b.update_time ?? 0) || a.id.localeCompare(b.id));
  const errors: string[] = [];
  const warnings = [
    'Desktop scenes are workspaces, not lighting snapshots; they are imported as local groups. Native subscriptions and fan profiles are not changed.',
  ];
  const plan: LibraryImport = { groups: [], entries: [] };
  const groupNames = new Set<string>();
  const quickshotNames = new Set<string>();
  const presetNames = new Set<string>();
  const nextDuplicateByUsed = new WeakMap<Set<string>, Map<string, number>>();
  const importedName = (used: Set<string>, name: string): string => {
    const trimmed = name.trim();
    const base = trimmed ? `${cleanPrefix}: ${trimmed}` : cleanPrefix;
    const trimmedBase = base.slice(0, 80).trim();
    let candidate = trimmedBase;
    const baseKey = trimmedBase.toLowerCase();
    let lower = baseKey;
    if (used.has(lower)) {
      let nextDuplicateByBase = nextDuplicateByUsed.get(used);
      if (!nextDuplicateByBase) {
        nextDuplicateByBase = new Map();
        nextDuplicateByUsed.set(used, nextDuplicateByBase);
      }
      const canReuseCounter = baseKey.length === trimmedBase.length;
      let duplicate = canReuseCounter ? (nextDuplicateByBase.get(baseKey) ?? 2) : 2;
      while (used.has(lower)) {
        const suffix = ` (${duplicate})`;
        const head = base.slice(0, 80 - suffix.length).trimEnd();
        candidate = `${head}${suffix}`.trim();
        lower = candidate.toLowerCase();
        duplicate++;
      }
      if (canReuseCounter) nextDuplicateByBase.set(baseKey, duplicate);
    }
    used.add(lower);
    return candidate;
  };
  const resolve = (names: string[]): string[] => {
    const seen = new Set<string>();
    const out: string[] = [];
    for (const name of names) {
      const light = mapping.get(name.toUpperCase());
      if (!light) throw new Error(`Unmapped fixture ${name}`);
      if (!seen.has(light.key)) {
        seen.add(light.key);
        out.push(light.key);
      }
    }
    return out;
  };
  for (const scene of sceneRows) {
    try {
      plan.groups.push({
        id: `group:desktop:scene:${scene.uuid}`,
        name: importedName(groupNames, `workspace ${scene.name}`),
        members: resolve(sceneDetailsByScene.get(scene.uuid) ?? []),
      });
    } catch (error) {
      errors.push(`Workspace ${scene.name}: ${(error as Error).message}`);
    }
  }
  for (const group of groups) {
    try {
      const workspace = sceneByUuid.get(group.scene_uuid.replaceAll('-', '').toLowerCase());
      const members = groupDetailsByGroup.get(group.uuid);
      if (!members?.length) {
        warnings.push(`Skipped empty or implicit Desktop group ${group.name}; membership was not guessed`);
        continue;
      }
      plan.groups.push({
        id: `group:desktop:group:${group.uuid}`,
        name: importedName(groupNames, `${workspace ? `${workspace.name} / ` : ''}${group.name}`),
        members: resolve(members),
      });
    } catch (error) {
      errors.push(`Group ${group.name}: ${(error as Error).message}`);
    }
  }
  for (const shot of shots) {
    try {
      const states: Record<string, z.infer<typeof SavedStateSchema>> = {};
      const rows = detailsByShot.get(shot.uuid);
      if (!rows?.length) throw new Error('No fixture states');
      for (const row of rows) {
        const light = mapping.get(row.node_name.toUpperCase());
        if (!light) throw new Error(`Unmapped fixture ${row.node_name}`);
        if (states[light.key]) throw new Error(`Duplicate fixture ${light.key}`);
        states[light.key] = desktopState(
          light,
          row.light_mode,
          JSON.parse(row.parameters),
          row.update_time || shot.update_time
        );
      }
      plan.entries.push({
        collection: 'quickshots',
        entry: { id: `desktop:quickshot:${shot.uuid}`, name: importedName(quickshotNames, shot.name), states },
      });
    } catch (error) {
      errors.push(`Quickshot ${shot.name}: ${(error as Error).message}`);
    }
  }
  const firstLightByModel: Array<{ light: MeshLight; probe: MeshLight }> = [];
  const seenModels = new Set<MeshLight['model']>();
  for (const light of config.lights) {
    if (!seenModels.has(light.model)) {
      seenModels.add(light.model);
      firstLightByModel.push({ light, probe: { ...light, name: MODEL_ERROR_NAME_SENTINEL } });
    }
  }
  const modelErrorTemplates = new Map<MeshLight['model'], ModelErrorTemplate>();
  for (const preset of presets) {
    if (preset.category !== 2) {
      warnings.push(`Skipped Desktop preset ${preset.name}: category ${preset.category} is not an effect preset`);
      continue;
    }
    try {
      const data = JSON.parse(preset.data);
      const updated = preset.update_time ?? 0;
      const canUseTemplate = !preset.data.includes('__AMARAN_LIGHT_NAME__') && !preset.data.includes('\\u');
      modelErrorTemplates.clear();
      let selected: { light: MeshLight; state: z.infer<typeof SavedStateSchema> } | undefined;
      for (const entry of firstLightByModel) {
        try {
          selected = {
            light: entry.light,
            state: desktopEffectState(canUseTemplate ? entry.probe : entry.light, preset.type, data, updated),
          };
          break;
        } catch (error) {
          if (canUseTemplate) {
            const msg = error instanceof Error ? error.message : String(error);
            modelErrorTemplates.set(entry.light.model, buildModelErrorTemplate(msg));
          }
        }
      }
      if (!selected) {
        const failures: string[] = [];
        if (canUseTemplate) {
          for (const light of config.lights) {
            const template = modelErrorTemplates.get(light.model);
            if (template) {
              failures.push(`${light.key}: ${formatModelError(template, light.name)}`);
            } else {
              try {
                desktopEffectState(light, preset.type, data, updated);
              } catch (error) {
                failures.push(`${light.key}: ${(error as Error).message}`);
              }
            }
          }
        } else {
          for (const light of config.lights) {
            try {
              desktopEffectState(light, preset.type, data, updated);
            } catch (error) {
              failures.push(`${light.key}: ${(error as Error).message}`);
            }
          }
        }
        throw new Error(`No configured fixture can reproduce it (${failures.join('; ') || 'no fixtures configured'})`);
      }
      plan.entries.push({
        collection: 'presets',
        entry: {
          id: `desktop:preset:${preset.id}`,
          name: importedName(presetNames, preset.name),
          states: { [selected.light.key]: selected.state },
        },
      });
    } catch (error) {
      errors.push(`Effect preset ${preset.name}: ${(error as Error).message}`);
    }
  }
  return { plan, errors, warnings };
}

export function planDesktopImport(
  database: string,
  config: MeshConfig,
  prefix = 'Desktop',
  read?: (database: string, query: string) => unknown[]
) {
  PrefixSchema.parse(prefix);
  if (read && read !== desktopRows) {
    return planDesktopImportWith(config, prefix, (query) => read(database, query));
  }
  return withDesktopDatabase(database, (query) => planDesktopImportWith(config, prefix, query));
}
