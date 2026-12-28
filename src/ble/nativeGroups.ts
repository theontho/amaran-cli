import { MESH_PIPELINE_WIDTH, mapBounded } from './async.js';
import {
  type Composition,
  type ConfigurationLink,
  changeSubscription,
  type MeshModel,
  modelBindings,
  readComposition,
  readConfiguration,
  subscriptions,
} from './configuration.js';
import type { LightingGroup, LocalLibrary } from './library.js';
import type { MeshConfig } from './storage.js';

export class NativeGroups {
  constructor(
    private readonly config: MeshConfig,
    private readonly link: ConfigurationLink,
    private readonly library: LocalLibrary
  ) {}

  async inspect() {
    const lights = this.config.lights;
    if (!lights.length) return [];

    // Round 1: pipeline composition and key-refresh phase reads together (bounded W=6).
    const compositions = new Array<Composition>(lights.length);
    const phases = new Array<Buffer>(lights.length);
    const round1Tasks = lights.flatMap((light, index) => [
      { kind: 'composition' as const, light, index },
      { kind: 'phase' as const, light, index },
    ]);
    await mapBounded(round1Tasks, MESH_PIPELINE_WIDTH, async (task) => {
      if (task.kind === 'composition') {
        compositions[task.index] = await readComposition(this.link, task.light.address);
      } else {
        phases[task.index] = await readConfiguration(
          this.link,
          task.light.address,
          Buffer.from([0x80, 0x15, 0, 0]),
          (data) => data.length === 6 && data[0] === 0x80 && data[1] === 0x17 && data.readUInt16LE(3) === 0
        );
      }
    });

    const models = lights.map((light, index) => {
      const model = compositions[index].models.find(
        (item) => item.element === light.address && item.company === undefined && item.model === 0x1000
      );
      if (!model) throw new Error(`${light.name}: no supported, bound native group model`);
      return model;
    });

    // Round 2: pipeline model-binding and subscription reads together (bounded W=6).
    const bindingsList = new Array<number[]>(lights.length);
    const groupsList = new Array<number[]>(lights.length);
    const round2Tasks = lights.flatMap((light, index) => [
      { kind: 'bindings' as const, light, model: models[index] as MeshModel, index },
      { kind: 'subscriptions' as const, light, model: models[index] as MeshModel, index },
    ]);
    await mapBounded(round2Tasks, MESH_PIPELINE_WIDTH, async (task) => {
      if (task.kind === 'bindings') {
        bindingsList[task.index] = await modelBindings(this.link, task.light.address, task.model);
      } else {
        groupsList[task.index] = await subscriptions(this.link, task.light.address, task.model);
      }
    });

    return lights.map((light, index) => {
      if (!bindingsList[index].includes(0)) throw new Error(`${light.name}: no supported, bound native group model`);
      const phase = phases[index];
      if (phase[2] !== 0) throw new Error(`${light.name}: key-refresh phase query failed (${phase[2]})`);
      return {
        key: light.key,
        address: light.address,
        composition: compositions[index],
        model: models[index],
        groups: groupsList[index],
        keyRefreshPhase: phase[5],
      };
    });
  }

  async enable(key: string, address?: number): Promise<LightingGroup> {
    let group = this.library.group(key);
    if (!group.members.length) throw new Error('A native group needs fixture members');
    if (group.native) throw new Error('Group already has native configuration; use sync or disable');
    const actual = await this.inspect();
    if (actual.some((item) => item.keyRefreshPhase !== 0))
      throw new Error('Cannot configure groups during mesh key refresh');
    const used = new Set([
      ...actual.flatMap((item) => item.groups),
      ...this.library.groups().flatMap((item) => (item.native ? [item.native.address] : [])),
    ]);
    let selected = address ?? 0xc100;
    if (address === undefined) while (used.has(selected) && selected <= 0xfeff) selected++;
    if (!Number.isInteger(selected) || selected < 0xc000 || selected > 0xfeff || used.has(selected))
      throw new Error('Choose an unused group address in 0xc000-0xfeff');
    for (const member of group.members)
      if (!actual.some((item) => item.key === member)) throw new Error(`Unknown member ${member}`);
    group = this.library.setNativeGroup(group.id, {
      address: selected,
      status: 'pending',
      managed: actual.map((item) => item.key),
    });
    return this.sync(group.id, actual);
  }

  async sync(key: string, actual?: Awaited<ReturnType<NativeGroups['inspect']>>): Promise<LightingGroup> {
    const group = this.library.group(key);
    if (!group.native) throw new Error('Group has no native configuration');
    const native = group.native;
    this.library.setNativeGroup(group.id, { ...native, status: 'pending' });
    const observations = actual ?? (await this.inspect());
    if (observations.some((item) => item.keyRefreshPhase !== 0))
      throw new Error('Cannot configure groups during mesh key refresh');
    for (const member of [...native.managed, ...group.members])
      if (!observations.some((item) => item.key === member))
        throw new Error(`Native group member ${member} is unavailable`);
    for (const item of observations) {
      if (!native.managed.includes(item.key) && item.groups.includes(native.address))
        throw new Error(`Unmanaged fixture ${item.key} already uses this group address`);
    }
    const managed = [...new Set([...native.managed, ...group.members])];
    this.library.setNativeGroup(group.id, { ...native, managed, status: 'pending' });
    const changes = observations
      .filter((item) => managed.includes(item.key))
      .flatMap((item) => {
        const desired = group.members.includes(item.key);
        return item.groups.includes(native.address) !== desired ? [{ item, remove: !desired }] : [];
      });
    await mapBounded(changes, MESH_PIPELINE_WIDTH, ({ item, remove }) =>
      changeSubscription(this.link, item.address, item.model, native.address, remove)
    );
    return this.library.setNativeGroup(group.id, { ...native, managed, status: 'ready' });
  }

  async member(key: string, member: string, remove: boolean): Promise<LightingGroup> {
    const group = this.library.group(key);
    if (!group.native) throw new Error('Group is not native');
    if (!this.config.lights.some((light) => light.key === member)) throw new Error(`Unknown fixture ${member}`);
    if (remove && !group.members.includes(member)) throw new Error(`${member} is not in ${group.name}`);
    this.library.setNativeGroup(group.id, { ...group.native, status: 'pending' });
    this.library.updateGroup(group.id, member, remove);
    return this.sync(group.id);
  }

  async disable(key: string): Promise<LightingGroup> {
    const group = this.library.group(key);
    if (!group.native) return group;
    const native = group.native;
    this.library.setNativeGroup(group.id, { ...native, status: 'pending' });
    const observations = await this.inspect();
    if (observations.some((item) => item.keyRefreshPhase !== 0))
      throw new Error('Cannot configure groups during mesh key refresh');
    const toRemove = [];
    for (const member of native.managed) {
      const item = observations.find((entry) => entry.key === member);
      if (!item) throw new Error(`Cannot remove subscription from missing fixture ${member}`);
      if (item.groups.includes(native.address)) toRemove.push(item);
    }
    await mapBounded(toRemove, MESH_PIPELINE_WIDTH, (item) =>
      changeSubscription(this.link, item.address, item.model, native.address, true)
    );
    return this.library.setNativeGroup(group.id, undefined);
  }
}
