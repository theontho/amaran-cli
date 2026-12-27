import { Command } from 'commander';
import { vi } from 'vitest';
import registerCommands from '../commands.js';
import type { CommandDeps, Config, LightController } from '../deviceControl/types.js';

type StubControllerMethods = Partial<{
  [K in keyof LightController]: LightController[K];
}>;

/**
 * Builds typed Commander dependencies around a lightweight mock controller stub.
 */
export function createStubCommandDeps(
  controllerStub: StubControllerMethods,
  overrides: Partial<CommandDeps> = {}
): CommandDeps {
  return {
    createController: async () => controllerStub as LightController,
    findDevice: () => null,
    asyncCommand:
      <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
      (...args: T) =>
        fn(...args),
    loadConfig: (): Config => ({}),
    ...overrides,
  };
}

/**
 * Creates a Commander instance with exitOverride enabled and all CLI commands registered.
 */
export function createTestProgram(
  controllerStub: StubControllerMethods,
  overrides: Partial<CommandDeps> = {}
): { program: Command; deps: CommandDeps } {
  const program = new Command();
  program.exitOverride();
  const deps = createStubCommandDeps(controllerStub, overrides);
  registerCommands(program, deps);
  return { program, deps };
}

/**
 * Spies on globalThis.fetch so tests never issue real network requests.
 */
export function spyUnexpectedFetch(message = 'Unexpected live network fetch in unit test') {
  return vi.spyOn(globalThis, 'fetch').mockRejectedValue(new Error(message));
}

/**
 * Spies on globalThis.fetch to return JSON payloads deterministically.
 */
export function spyJsonFetch(payload: unknown) {
  return vi
    .spyOn(globalThis, 'fetch')
    .mockImplementation(async () => new Response(JSON.stringify(payload), { status: 200 }));
}
