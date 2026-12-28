import { Command } from 'commander';
import { afterEach, describe, expect, it, vi } from 'vitest';
import registerConfig from '../commands/deviceControl/config.js';
import type { CommandDeps } from '../deviceControl/types.js';

function createConfigProgram(saveConfig: NonNullable<CommandDeps['saveConfig']>) {
  const program = new Command();
  program.exitOverride();
  const deps: CommandDeps = {
    createController: async () => {
      throw new Error('Unexpected createController call');
    },
    findDevice: () => null,
    asyncCommand:
      <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
      (...args: T) =>
        fn(...args),
    loadConfig: () => ({}),
    saveConfig,
  };
  registerConfig(program, deps);
  return program;
}

describe('config command max-lux', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('should save max-lux when valid number provided', async () => {
    const saveConfig = vi.fn();
    const program = createConfigProgram(saveConfig);

    await program.parseAsync(['node', 'test', 'config', '--max-lux', '10000']);

    expect(saveConfig).toHaveBeenCalledWith(
      expect.objectContaining({ maxLux: 10000 }),
      expect.arrayContaining([expect.stringContaining('Max Lux: 10000')])
    );
  });

  it('should error when max-lux is not a positive number', async () => {
    const saveConfig = vi.fn();
    const consoleSpy = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    vi.spyOn(process, 'exit').mockImplementation((code) => {
      throw new Error(`Process exit: ${code}`);
    });

    const program = createConfigProgram(saveConfig);

    await expect(program.parseAsync(['node', 'test', 'config', '--max-lux', 'invalid'])).rejects.toThrow();
    expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('max-lux must be a positive number'));

    await expect(program.parseAsync(['node', 'test', 'config', '--max-lux', '-100'])).rejects.toThrow();
  });
});
