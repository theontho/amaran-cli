import { Command } from 'commander';
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import registerCommands from '../../commands.js';
import LightController from '../../deviceControl/lightControl.js';
import type { Device, LightController as LightControllerType } from '../../deviceControl/types.js';
import { MockLightServer } from '../../test/MockLightServer.js';

const TEST_PORT = 8091; // Use a different port to avoid conflicts
const WS_URL = `ws://localhost:${TEST_PORT}`;

describe('New CLI Commands Integration Tests', () => {
  let server: MockLightServer;

  beforeAll(async () => {
    server = new MockLightServer(TEST_PORT);
    await server.ready;
  });

  afterAll(async () => {
    await new Promise<void>((resolve) => {
      server.close(() => resolve());
    });
  });

  beforeEach(() => {
    server.resetState();
    vi.clearAllMocks();
  });

  const createDeps = () => {
    const controller = new LightController(WS_URL, 'test-cli-new', undefined, false);
    return {
      createController: async () => {
        await new Promise<void>((resolve, reject) => {
          const ws = controller.getWebSocket();
          const fetchDevices = () => {
            controller.getDeviceList((success) => {
              if (success) resolve();
              else reject(new Error('Failed to fetch devices'));
            });
          };

          if (ws.readyState === 1) {
            fetchDevices();
          } else {
            ws.once('open', fetchDevices);
            ws.once('error', reject);
            setTimeout(() => reject(new Error('Timeout connecting')), 2000);
          }
        });
        return controller;
      },
      findDevice: (ctrl: LightControllerType, deviceQuery: string) => {
        const devices = ctrl.getDevices();
        let device = devices.find((d: Device) => d.node_id === deviceQuery || d.id === deviceQuery);
        if (!device) {
          const q = deviceQuery.toLowerCase();
          device = devices.find((d: Device) => {
            const nm = (d.device_name || d.name || '').toLowerCase();
            return nm.includes(q);
          });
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
    };
  };

  it('should list scenes', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'scene', 'list']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('No scenes found'));
      },
      { timeout: 1000, interval: 5 }
    );
    consoleSpy.mockRestore();
  });

  it('should save a scene', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'scene', 'save', 'MyScene']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Scene "MyScene" saved successfully'));
      },
      { timeout: 1000, interval: 5 }
    );
    consoleSpy.mockRestore();
  });

  it('should recall a scene', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'scene', 'recall', 'scene-123']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Scene scene-123 recalled successfully'));
      },
      { timeout: 1000, interval: 5 }
    );
    consoleSpy.mockRestore();
  });

  it('should create a group', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'group', 'create', 'A']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Group "A" created successfully'));
      },
      { timeout: 1000, interval: 5 }
    );
    consoleSpy.mockRestore();
  });

  it('should set fan mode', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'fan', 'mode', '400J5-F2C008', '1']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Fan mode set to 1'));
        expect(server.getDeviceState('400J5-F2C008')?.fan_mode).toBe(1);
      },
      { timeout: 1000, interval: 5 }
    );

    consoleSpy.mockRestore();
  });

  it('should set effect', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'effect', 'set', '400J5-F2C008', 'fire']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Effect fire set'));
        const state = server.getDeviceState('400J5-F2C008');
        expect(state?.work_mode).toBe('EFFECT');
        expect(state?.effect_type).toBe('fire');
      },
      { timeout: 1000, interval: 5 }
    );

    consoleSpy.mockRestore();
  });

  it('should update firmware only through the explicit desktop namespace', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'desktop', 'firmware', 'update', '400J5-F2C008']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(
          expect.stringContaining('Firmware update started through Amaran Desktop:'),
          expect.anything()
        );
      },
      { timeout: 1000, interval: 5 }
    );

    consoleSpy.mockRestore();
  });

  it('should apply quickshot', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'quickshot', 'set', 'qs-999']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Quickshot qs-999 applied'));
      },
      { timeout: 1000, interval: 5 }
    );
    consoleSpy.mockRestore();
  });

  it('should recall preset', async () => {
    const program = new Command();
    program.exitOverride();
    const deps = createDeps();
    registerCommands(program, deps);

    const consoleSpy = vi.spyOn(console, 'log').mockImplementation(() => {
      /* no-op */
    });

    await program.parseAsync(['node', 'test', 'preset', 'recall', '400J5-F2C008', 'p1']);
    await vi.waitFor(
      () => {
        expect(consoleSpy).toHaveBeenCalledWith(expect.stringContaining('Preset p1 recalled'));
      },
      { timeout: 1000, interval: 5 }
    );
    consoleSpy.mockRestore();
  });
});
