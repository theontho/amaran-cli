import type { Command } from 'commander';
import type { CommandDeps } from './deviceControl/types.js';

type CommandRegistrar = (program: Command, deps: CommandDeps) => void;
type CommandLoader = () => Promise<{ default: CommandRegistrar }>;

const loadPower: CommandLoader = () => import('./commands/deviceControl/power.js');
const loadList: CommandLoader = () => import('./commands/deviceControl/list.js');

/**
 * Lazy loaders for single top-level subcommands (and their aliases).
 * Commands that need the full command tree (such as `completions`, `help`,
 * `--help`, or unknown commands) intentionally fall back to `registerCommands()`.
 */
export const COMMAND_LOADERS: Readonly<Record<string, CommandLoader>> = {
  config: () => import('./commands/deviceControl/config.js'),
  ble: () => import('./commands/deviceControl/ble.js'),
  'auto-cct': () => import('./commands/daylightSimulation/autoCct.js'),
  schedule: () => import('./commands/daylightSimulation/schedule.js'),
  desktop: () => import('./commands/deviceControl/desktop.js'),
  list: loadList,
  ls: loadList,
  on: loadPower,
  off: loadPower,
  toggle: loadPower,
  intensity: () => import('./commands/deviceControl/intensity.js'),
  cct: () => import('./commands/deviceControl/cct.js'),
  hsi: () => import('./commands/deviceControl/hsi.js'),
  color: () => import('./commands/deviceControl/color.js'),
  status: () => import('./commands/deviceControl/status.js'),
  service: () => import('./commands/daylightSimulation/service.js'),
  weather: () => import('./commands/daylightSimulation/weather.js'),
  scene: () => import('./commands/deviceControl/scene.js'),
  group: () => import('./commands/deviceControl/group.js'),
  preset: () => import('./commands/deviceControl/preset.js'),
  quickshot: () => import('./commands/deviceControl/quickshot.js'),
  fan: () => import('./commands/deviceControl/fan.js'),
  effect: () => import('./commands/deviceControl/effect.js'),
  info: () => import('./commands/deviceControl/info.js'),
};

export async function registerCommandByName(name: string, program: Command, deps: CommandDeps): Promise<boolean> {
  if (!Object.hasOwn(COMMAND_LOADERS, name)) return false;
  const mod = await COMMAND_LOADERS[name]();
  mod.default(program, deps);
  return true;
}
