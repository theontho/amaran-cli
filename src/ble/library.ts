import { randomUUID } from 'node:crypto';
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { z } from 'zod';
import { effectName } from './effects.js';
import { FanSettingSchema } from './fan.js';
import { atomicJson } from './storage.js';
import type { FixtureState } from './telink.js';

export const SavedStateSchema = z
  .object({
    sleep: z.boolean(),
    intensity: z.number().int().min(0).max(1000),
    mode: z.enum(['cct', 'hsi', 'effect']),
    cct: z.number().int().min(2300).max(10000).optional(),
    gm: z.number().min(-100).max(100).optional(),
    hue: z.number().min(0).max(360).optional(),
    sat: z.number().min(0).max(100).optional(),
    effect: z.string().transform(effectName).optional(),
    frequency: z.number().min(1).max(10).optional(),
    speed: z.number().int().min(0).max(10).optional(),
    trigger: z.union([z.literal(0), z.literal(1), z.literal(2)]).optional(),
    palette: z.number().min(0).max(2).optional(),
    observedAt: z.string().datetime(),
    fan: FanSettingSchema.optional(),
  })
  .strict()
  .superRefine((state, context) => {
    if (
      (state.mode === 'cct' && state.cct === undefined) ||
      (state.mode === 'hsi' && (state.hue === undefined || state.sat === undefined)) ||
      (state.mode === 'effect' && (!state.effect || state.frequency === undefined))
    ) {
      context.addIssue({ code: 'custom', message: 'Saved state is missing active-mode parameters' });
    }
  });
const Name = z.string().trim().min(1).max(80);
const Entry = z.object({ id: z.string(), name: Name, states: z.record(SavedStateSchema) });
const Group = z.object({
  id: z.string(),
  name: Name,
  members: z.array(z.string()).max(128),
  native: z
    .object({
      address: z.number().int().min(0xc000).max(0xfeff),
      status: z.enum(['pending', 'ready']),
      managed: z.array(z.string()).min(1),
    })
    .optional(),
});
export type LightingGroup = z.infer<typeof Group>;
const Schema = z.object({
  version: z.literal(1),
  scenes: z.array(Entry).max(128),
  presets: z.array(Entry).max(128),
  quickshots: z.array(Entry).max(128),
  groups: z.array(Group).max(128),
  steady: z.record(SavedStateSchema),
  overrides: z.record(z.number().int().nonnegative()).default({}),
  automaticOff: z.record(z.boolean()).default({}),
  disconnected: z.record(z.boolean()).default({}),
});
export type LibraryCollection = 'scenes' | 'presets' | 'quickshots';
export type LibraryEntry = z.infer<typeof Entry>;
export interface LibraryImport {
  groups: { id: string; name: string; members: string[] }[];
  entries: { collection: LibraryCollection; entry: LibraryEntry }[];
}
const OverrideExpirySchema = z.number().int().nonnegative();
const FlagSchema = z.boolean();

function sameNativeGroup(a: LightingGroup['native'], b: LightingGroup['native']): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    a.address === b.address &&
    a.status === b.status &&
    a.managed.length === b.managed.length &&
    a.managed.every((key, index) => key === b.managed[index])
  );
}

export function sameFixtureState(a: FixtureState, b: FixtureState): boolean {
  return (
    a.sleep === b.sleep &&
    a.intensity === b.intensity &&
    a.mode === b.mode &&
    a.cct === b.cct &&
    a.gm === b.gm &&
    a.hue === b.hue &&
    a.sat === b.sat &&
    a.effect === b.effect &&
    a.frequency === b.frequency &&
    a.speed === b.speed &&
    a.trigger === b.trigger &&
    a.palette === b.palette &&
    a.fan?.mode === b.fan?.mode &&
    a.fan?.rpm === b.fan?.rpm
  );
}

export interface RuntimeUpdate {
  steady?: Record<string, FixtureState>;
  overrides?: Record<string, number>;
  automaticOff?: Record<string, boolean>;
  disconnected?: Record<string, boolean>;
}

export interface SteadyHistory {
  getSteady(key: string): FixtureState | undefined;
  saveSteady(key: string, state: FixtureState): void;
  saveSteadyBatch?(states: Record<string, FixtureState>): void;
  getOverride?(key: string): number | undefined;
  setOverride?(key: string, until: number): void;
  getAutomaticOff?(key: string): boolean;
  setAutomaticOff?(key: string, off: boolean): void;
  isDisconnected?(key: string): boolean;
  setDisconnected?(key: string, disconnected: boolean): void;
  updateRuntime?(patch: RuntimeUpdate): void;
}

const MAX_COLLECTION_ENTRIES = 128;
const CollectionLengthSchema = z.array(z.unknown()).max(MAX_COLLECTION_ENTRIES);

export class LocalLibrary implements SteadyHistory {
  private data: z.infer<typeof Schema> = {
    version: 1,
    scenes: [],
    presets: [],
    quickshots: [],
    groups: [],
    steady: {},
    overrides: {},
    automaticOff: {},
    disconnected: {},
  };
  private readonly filename?: string;
  private generation = 1;
  private _healthGeneration = 1;
  private listJsonCache: Partial<Record<LibraryCollection, { generation: number; buffer: Buffer }>> = {};
  private groupsJsonCache?: { generation: number; buffer: Buffer };
  constructor(directory?: string) {
    if (directory) {
      this.filename = path.join(directory, 'library.json');
      if (existsSync(this.filename)) this.data = Schema.parse(JSON.parse(readFileSync(this.filename, 'utf8')));
    }
  }
  get healthGeneration(): number {
    return this._healthGeneration;
  }
  private commitStructural(next: z.infer<typeof Schema>): void {
    if (this.filename) atomicJson(this.filename, next);
    this.data = next;
    this.generation++;
    this._healthGeneration++;
    this.listJsonCache = {};
    this.groupsJsonCache = undefined;
  }
  private commitRuntime(next: z.infer<typeof Schema>, disconnectedChanged: boolean): void {
    if (this.filename) atomicJson(this.filename, next);
    this.data = next;
    if (disconnectedChanged) this._healthGeneration++;
  }
  private assertLimit(items: readonly unknown[]): void {
    if (items.length > MAX_COLLECTION_ENTRIES) CollectionLengthSchema.parse(items);
  }
  list(collection: LibraryCollection): LibraryEntry[] {
    return structuredClone(this.data[collection]);
  }
  /** Pre-serialized immutable `{"ok":true,"result":[...]}` JSON payload for `GET /library/<collection>`. */
  listJson(collection: LibraryCollection): Buffer {
    const cached = this.listJsonCache[collection];
    if (cached && cached.generation === this.generation) return cached.buffer;
    const buffer = Buffer.from(JSON.stringify({ ok: true, result: this.data[collection] }), 'utf8');
    this.listJsonCache[collection] = { generation: this.generation, buffer };
    return buffer;
  }
  find(collection: LibraryCollection, key: string): LibraryEntry {
    const entry = this.data[collection].find(
      (item) => item.id === key || item.name.toLowerCase() === key.toLowerCase()
    );
    if (!entry) throw new Error(`Unknown ${collection} entry: ${key}`);
    return structuredClone(entry);
  }
  save(collection: LibraryCollection, name: unknown, states: Record<string, FixtureState>, key?: string): LibraryEntry {
    const normalized = Name.parse(name);
    const lower = normalized.toLowerCase();
    const existing = key === undefined ? undefined : this.find(collection, key);
    const stateKeys = Object.keys(states);
    if (!stateKeys.length) throw new Error('Cannot save an empty lighting state');
    if (collection === 'presets' && stateKeys.length !== 1)
      throw new Error('A preset stores exactly one fixture state');
    const items = this.data[collection];
    for (const item of items) {
      if (item.name.toLowerCase() === lower && item.id !== existing?.id)
        throw new Error(`Name already exists: ${normalized}`);
    }
    const entry = Entry.parse({ id: existing?.id ?? randomUUID(), name: normalized, states });
    const nextItems = [...items.filter((item) => item.id !== entry.id), entry];
    this.assertLimit(nextItems);
    this.commitStructural({ ...this.data, [collection]: nextItems });
    return structuredClone(entry);
  }
  delete(collection: LibraryCollection, key: string): void {
    const entry = this.find(collection, key);
    const nextItems = this.data[collection].filter((item) => item.id !== entry.id);
    this.commitStructural({ ...this.data, [collection]: nextItems });
  }
  groups(): z.infer<typeof Group>[] {
    return structuredClone(this.data.groups);
  }
  /** Pre-serialized immutable `{"ok":true,"result":[...]}` JSON payload for `GET /groups`. */
  groupsJson(): Buffer {
    if (this.groupsJsonCache && this.groupsJsonCache.generation === this.generation) {
      return this.groupsJsonCache.buffer;
    }
    const buffer = Buffer.from(JSON.stringify({ ok: true, result: this.data.groups }), 'utf8');
    this.groupsJsonCache = { generation: this.generation, buffer };
    return buffer;
  }
  group(key: string): z.infer<typeof Group> {
    const group = this.data.groups.find((item) => item.id === key || item.name.toLowerCase() === key.toLowerCase());
    if (!group) throw new Error(`Unknown group: ${key}`);
    return structuredClone(group);
  }
  createGroup(name: unknown): z.infer<typeof Group> {
    const normalized = Name.parse(name);
    if (this.data.groups.some((item) => item.name.toLowerCase() === normalized.toLowerCase()))
      throw new Error(`Group name already exists: ${normalized}`);
    const group = Group.parse({ id: `group:${randomUUID()}`, name: normalized, members: [] });
    const nextGroups = [...this.data.groups, group];
    this.assertLimit(nextGroups);
    this.commitStructural({ ...this.data, groups: nextGroups });
    return structuredClone(group);
  }
  deleteGroup(key: string): void {
    const group = this.group(key);
    if (group.native) throw new Error('Disable native subscriptions before deleting the group');
    this.commitStructural({ ...this.data, groups: this.data.groups.filter((item) => item.id !== group.id) });
  }
  renameGroup(key: string, name: unknown): z.infer<typeof Group> {
    const group = this.group(key);
    const normalized = Name.parse(name);
    if (this.data.groups.some((item) => item.id !== group.id && item.name.toLowerCase() === normalized.toLowerCase()))
      throw new Error(`Group name already exists: ${normalized}`);
    const updated = Group.parse({ ...group, name: normalized });
    this.commitStructural({
      ...this.data,
      groups: this.data.groups.map((item) => (item.id === updated.id ? updated : item)),
    });
    return structuredClone(updated);
  }
  updateGroup(key: string, member: string, remove: boolean): void {
    const group = this.group(key);
    if (group.native?.status === 'ready')
      throw new Error('Native membership changes must be synchronized with the fixtures');
    if (remove && !group.members.includes(member)) throw new Error(`${member} is not in ${group.name}`);
    const members = remove ? group.members.filter((item) => item !== member) : [...new Set([...group.members, member])];
    const updated = Group.parse({ ...group, members });
    this.commitStructural({
      ...this.data,
      groups: this.data.groups.map((item) => (item.id === updated.id ? updated : item)),
    });
  }
  setNativeGroup(key: string, native: LightingGroup['native']): LightingGroup {
    const group = this.group(key);
    if (sameNativeGroup(group.native, native)) return structuredClone(group);
    const updated = Group.parse({ ...group, native });
    this.commitStructural({
      ...this.data,
      groups: this.data.groups.map((item) => (item.id === updated.id ? updated : item)),
    });
    return structuredClone(updated);
  }
  importLibrary(plan: LibraryImport, apply: boolean, replace = false) {
    let created = 0;
    let updated = 0;
    let unchanged = 0;
    const makeMerger = <T extends { id: string; name: string }>(initial: readonly T[]) => {
      const items = [...initial];
      const byId = new Map<string, number>();
      const byName = new Map<string, string>();
      for (let i = 0; i < items.length; i++) {
        byId.set(items[i].id, i);
        byName.set(items[i].name.toLowerCase(), items[i].id);
      }
      return {
        items,
        byId,
        merge(incoming: T) {
          const lower = incoming.name.toLowerCase();
          const conflictId = byName.get(lower);
          if (conflictId !== undefined && conflictId !== incoming.id)
            throw new Error(`Import name conflicts with a local item: ${incoming.name}`);
          const existingIdx = byId.get(incoming.id);
          const existing = existingIdx === undefined ? undefined : items[existingIdx];
          if (existing && JSON.stringify(existing) === JSON.stringify(incoming)) {
            unchanged++;
            return;
          }
          if (existing && !replace)
            throw new Error(`Import would update ${incoming.name}; explicitly enable replacement`);
          if (existingIdx !== undefined && existing) {
            updated++;
            byName.delete(existing.name.toLowerCase());
            items.splice(existingIdx, 1);
            // Re-index shifted entries only when replacing an existing item.
            for (let i = existingIdx; i < items.length; i++) byId.set(items[i].id, i);
          } else {
            created++;
          }
          byId.set(incoming.id, items.length);
          byName.set(lower, incoming.id);
          items.push(incoming);
        },
      };
    };

    const groupsMerger = makeMerger(this.data.groups);
    for (const incoming of plan.groups) {
      const existingIdx = groupsMerger.byId.get(incoming.id);
      if (existingIdx !== undefined && groupsMerger.items[existingIdx].native)
        throw new Error(`Disable native subscriptions before replacing imported group ${incoming.name}`);
      groupsMerger.merge(Group.parse(incoming));
    }

    const collectionMergers: Record<LibraryCollection, ReturnType<typeof makeMerger<LibraryEntry>>> = {
      scenes: makeMerger(this.data.scenes),
      presets: makeMerger(this.data.presets),
      quickshots: makeMerger(this.data.quickshots),
    };
    for (const { collection, entry } of plan.entries) {
      collectionMergers[collection].merge(Entry.parse(entry));
    }

    this.assertLimit(groupsMerger.items);
    this.assertLimit(collectionMergers.scenes.items);
    this.assertLimit(collectionMergers.presets.items);
    this.assertLimit(collectionMergers.quickshots.items);

    if (apply) {
      this.commitStructural({
        ...this.data,
        groups: groupsMerger.items,
        scenes: collectionMergers.scenes.items,
        presets: collectionMergers.presets.items,
        quickshots: collectionMergers.quickshots.items,
      });
    }
    return { applied: apply, created, updated, unchanged };
  }
  getSteady(key: string): FixtureState | undefined {
    return this.data.steady[key] ? structuredClone(this.data.steady[key]) : undefined;
  }
  updateRuntime(patch: RuntimeUpdate): void {
    const parsedSteady: [string, z.infer<typeof SavedStateSchema>][] = [];
    if (patch.steady) {
      for (const [key, state] of Object.entries(patch.steady)) {
        parsedSteady.push([key, SavedStateSchema.parse(state)]);
      }
    }
    const parsedOverrides: [string, number][] = [];
    if (patch.overrides) {
      for (const [key, until] of Object.entries(patch.overrides)) {
        parsedOverrides.push([key, OverrideExpirySchema.parse(until)]);
      }
    }
    const parsedAutomaticOff: [string, boolean][] = [];
    if (patch.automaticOff) {
      for (const [key, off] of Object.entries(patch.automaticOff)) {
        parsedAutomaticOff.push([key, FlagSchema.parse(off)]);
      }
    }
    const parsedDisconnected: [string, boolean][] = [];
    if (patch.disconnected) {
      for (const [key, disconnected] of Object.entries(patch.disconnected)) {
        parsedDisconnected.push([key, FlagSchema.parse(disconnected)]);
      }
    }

    let steady: Record<string, z.infer<typeof SavedStateSchema>> | undefined;
    for (const [key, state] of parsedSteady) {
      const existing = this.data.steady[key];
      if (!existing || !sameFixtureState(existing, state)) {
        steady ??= { ...this.data.steady };
        steady[key] = state;
      }
    }
    let overrides: Record<string, number> | undefined;
    for (const [key, until] of parsedOverrides) {
      if (this.data.overrides[key] !== until) {
        overrides ??= { ...this.data.overrides };
        overrides[key] = until;
      }
    }
    let automaticOff: Record<string, boolean> | undefined;
    for (const [key, off] of parsedAutomaticOff) {
      const changed = off ? this.data.automaticOff[key] !== true : Object.hasOwn(this.data.automaticOff, key);
      if (changed) {
        automaticOff ??= { ...this.data.automaticOff };
        if (off) automaticOff[key] = true;
        else delete automaticOff[key];
      }
    }
    let disconnected: Record<string, boolean> | undefined;
    for (const [key, value] of parsedDisconnected) {
      const changed = value ? this.data.disconnected[key] !== true : Object.hasOwn(this.data.disconnected, key);
      if (changed) {
        disconnected ??= { ...this.data.disconnected };
        if (value) disconnected[key] = true;
        else delete disconnected[key];
      }
    }

    if (!steady && !overrides && !automaticOff && !disconnected) return;
    this.commitRuntime(
      {
        ...this.data,
        ...(steady ? { steady } : {}),
        ...(overrides ? { overrides } : {}),
        ...(automaticOff ? { automaticOff } : {}),
        ...(disconnected ? { disconnected } : {}),
      },
      !!disconnected
    );
  }
  saveSteady(key: string, state: FixtureState): void {
    this.updateRuntime({ steady: { [key]: state } });
  }
  saveSteadyBatch(states: Record<string, FixtureState>): void {
    this.updateRuntime({ steady: states });
  }
  getOverride(key: string): number | undefined {
    return this.data.overrides[key];
  }
  setOverride(key: string, until: number): void {
    this.updateRuntime({ overrides: { [key]: until } });
  }
  setOverridesBatch(overrides: Record<string, number>): void {
    this.updateRuntime({ overrides });
  }
  getAutomaticOff(key: string): boolean {
    return this.data.automaticOff[key] === true;
  }
  setAutomaticOff(key: string, off: boolean): void {
    this.updateRuntime({ automaticOff: { [key]: off } });
  }
  isDisconnected(key: string): boolean {
    return this.data.disconnected[key] === true;
  }
  setDisconnected(key: string, disconnected: boolean): void {
    this.updateRuntime({ disconnected: { [key]: disconnected } });
  }
  disconnectedKeys(): string[] {
    return Object.entries(this.data.disconnected)
      .filter(([, disconnected]) => disconnected)
      .map(([key]) => key);
  }
}
