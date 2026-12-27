import { Command } from 'commander';
import { afterAll, afterEach, beforeAll, beforeEach, vi } from 'vitest';
import registerCommands from '../../commands.js';
import LightController from '../../deviceControl/lightControl.js';
import type { CommandDeps, Device, LightController as LightControllerType } from '../../deviceControl/types.js';
import { MockLightServer } from '../../test/MockLightServer.js';

export function setupCliIntegrationSuite(port: number, clientId: string) {
  const wsUrl = `ws://localhost:${port}`;
  let server: MockLightServer;
  const createdControllers: LightController[] = [];

  beforeAll(async () => {
    server = new MockLightServer(port);
    await server.ready;
  });

  afterAll(async () => {
    await new Promise<void>((resolve, reject) => {
      server.close((err) => (err ? reject(err) : resolve()));
    });
  });

  beforeEach(() => {
    server.resetState();
    vi.clearAllMocks();
  });

  afterEach(async () => {
    while (createdControllers.length > 0) {
      const controller = createdControllers.pop();
      if (controller) {
        await controller.disconnect();
      }
    }
    vi.restoreAllMocks();
  });

  const createDeps = (overrides: Partial<CommandDeps> = {}): CommandDeps => ({
    createController: async () => {
      const controller = await new Promise<LightController>((resolve, reject) => {
        let settled = false;
        let nextController: LightController | undefined;
        let wsRef: ReturnType<LightController['getWebSocket']> | undefined;

        const cleanup = () => {
          clearTimeout(timeout);
          wsRef?.off('error', onError);
        };

        const onError = (err: Error) => {
          if (settled) return;
          settled = true;
          cleanup();
          reject(err);
        };

        const timeout = setTimeout(() => {
          if (settled) return;
          settled = true;
          cleanup();
          void nextController?.disconnect();
          reject(new Error('Timeout connecting to mock server'));
        }, 2000);

        nextController = new LightController(
          wsUrl,
          clientId,
          () => {
            if (settled || !nextController) return;
            settled = true;
            cleanup();
            resolve(nextController);
          },
          false
        );
        createdControllers.push(nextController);
        wsRef = nextController.getWebSocket();
        wsRef.once('error', onError);
      });
      return controller;
    },
    findDevice: (ctrl: LightControllerType, deviceQuery: string) => {
      const devices = ctrl.getDevices();
      let device = devices.find((d: Device) => d.node_id === deviceQuery || d.id === deviceQuery);
      if (!device) {
        const q = deviceQuery.toLowerCase();
        device = devices.find((d: Device) => (d.device_name || d.name || '').toLowerCase().includes(q));
      }
      return device || null;
    },
    asyncCommand:
      <T extends unknown[]>(fn: (...args: T) => Promise<void>) =>
      (...args: T) =>
        fn(...args),
    loadConfig: () => ({}),
    saveWsUrl: vi.fn(),
    saveConfig: vi.fn(),
    ...overrides,
  });

  const runCli = async (args: string[], overrides: Partial<CommandDeps> = {}) => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps(overrides);
    registerCommands(program, deps);
    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    await program.parseAsync(['node', 'test', ...args]);
    return { consoleSpy, deps };
  };

  return {
    createDeps,
    runCli,
    get server() {
      return server;
    },
  };
}
