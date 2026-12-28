import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { Command } from 'commander';
import { describe, expect, it } from 'vitest';
import { clearScanCache } from '../ble/provisioning.js';
import { COMMAND_LOADERS } from '../commandRegistry.js';
import { isBleHttpController, requireBleController } from '../commands/cmdUtils.js';
import registerCommands from '../commands.js';
import BleHttpController from '../deviceControl/bleHttpControl.js';
import type { CommandDeps, LightController } from '../deviceControl/types.js';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const builtCliPath = path.join(root, 'dist', 'cli.js');
const runBuiltTest = existsSync(builtCliPath) ? it : it.skip;

describe('clearScanCache', () => {
  it('drops noble HCI discoveries without touching other binding state', () => {
    const addresses = { peripheral: 'aa:bb' };
    const noble = { _bindings: { _addresses: addresses, _gap: { _discoveries: { 'aa:bb': {}, 'cc:dd': {} } } } };
    clearScanCache(noble);
    expect(noble._bindings._gap._discoveries).toEqual({});
    expect(noble._bindings._addresses).toBe(addresses);
  });

  it('ignores bindings without an HCI discovery cache', () => {
    expect(() => clearScanCache(undefined)).not.toThrow();
    expect(() => clearScanCache({ _bindings: {} })).not.toThrow();
    expect(() => clearScanCache({ _bindings: { _gap: {} } })).not.toThrow();
  });
});

describe('startup footprint', () => {
  it('does not load geoip-lite or chartjs-node-canvas when the auto-cct and daemon modules load', () => {
    const script = `
      import { createRequire } from 'node:module';
      await import('./src/commands/daylightSimulation/autoCct.ts');
      await import('./src/daylightSimulation/dashboardStatus.ts');
      await import('./src/daylightSimulation/graphSchedule.ts');
      const require = createRequire(import.meta.url);
      const loaded = Object.keys(require.cache).filter((id) => /geoip-lite|chartjs-node-canvas/.test(id));
      console.log(JSON.stringify(loaded));
    `;
    const output = execFileSync(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], {
      cwd: root,
      encoding: 'utf8',
    });
    expect(JSON.parse(output.trim().split('\n').at(-1) ?? '[]')).toEqual([]);
  });

  it('does not load ws, geoip-lite, lightControl, discovery, or suncalc on default CLI startup', () => {
    const script = `
      import * as nodeModule from 'node:module';
      const { createRequire, registerHooks } = nodeModule;
      const esmLoaded = [];
      if (typeof registerHooks === 'function') {
        registerHooks({
          load(url, context, nextLoad) {
            esmLoaded.push(url);
            return nextLoad(url, context);
          },
        });
      }
      await import('./src/cli.ts');
      const require = createRequire(import.meta.url);
      const allLoaded = [...esmLoaded, ...Object.keys(require.cache)];
      const forbidden = allLoaded.filter((id) =>
        /(?:[/\\\\]node_modules[/\\\\](?:ws|geoip-lite|chartjs-node-canvas|suncalc)[/\\\\]|[/\\\\]deviceControl[/\\\\](?:lightControl|discovery|autostart)\\.)/.test(
          id
        )
      );
      console.log(JSON.stringify(forbidden));
    `;
    const output = execFileSync(process.execPath, ['--import', 'tsx', '--input-type=module', '-e', script], {
      cwd: root,
      encoding: 'utf8',
    });
    expect(JSON.parse(output.trim().split('\n').at(-1) ?? '[]')).toEqual([]);
  });

  it('matches BleHttpController instances via brand without importing bleHttpControl from cmdUtils', () => {
    const ble = new BleHttpController('http://127.0.0.1:2708');
    expect(isBleHttpController(ble)).toBe(true);
    expect(requireBleController(ble as unknown as LightController)).toBe(ble);

    const protoInstance = Object.create(BleHttpController.prototype) as LightController;
    expect(isBleHttpController(protoInstance)).toBe(true);
    expect(requireBleController(protoInstance)).toBe(protoInstance);

    expect(isBleHttpController(null)).toBe(false);
    expect(isBleHttpController(undefined)).toBe(false);
    expect(isBleHttpController({})).toBe(false);
    expect(() => requireBleController({} as LightController)).toThrow('This operation requires --backend ble');
  });

  it('keeps COMMAND_LOADERS in parity with every top-level command and alias in registerCommands', () => {
    const program = new Command();
    const deps: CommandDeps = {
      createController: async () => ({}) as LightController,
      findDevice: () => null,
      asyncCommand: (fn) => fn,
      saveWsUrl: () => undefined,
      loadConfig: () => null,
      saveConfig: () => undefined,
    };
    registerCommands(program, deps);

    const expected = new Set<string>();
    for (const cmd of program.commands) {
      if (cmd.name() === 'completions') continue;
      expected.add(cmd.name());
      for (const alias of cmd.aliases()) expected.add(alias);
    }

    expect(Object.keys(COMMAND_LOADERS).sort()).toEqual([...expected].sort());
  });

  runBuiltTest('keeps cmdUtils and fan decoupled from BleHttpController and lazy-dispatches CLI commands', () => {
    const pkg = JSON.parse(readFileSync(path.join(root, 'package.json'), 'utf8')) as { version: string };

    const probeCli = (args: string[]) => {
      const hook = `
        import * as nodeModule from 'node:module';
        const loaded = [];
        const hasRegisterHooks = typeof nodeModule.registerHooks === 'function';
        if (hasRegisterHooks) {
          nodeModule.registerHooks({
            load(url, context, nextLoad) {
              if (url.startsWith('file:')) loaded.push(url);
              return nextLoad(url, context);
            },
          });
        }
        const emit = () => process.stderr.write('\\n__LOADED__' + JSON.stringify({ hasRegisterHooks, loaded }) + '\\n');
        const origExit = process.exit.bind(process);
        process.on('beforeExit', emit);
        process.exit = (code) => { emit(); origExit(code); };
      `;
      const hookUrl = `data:text/javascript;base64,${Buffer.from(hook).toString('base64')}`;
      const res = spawnSync(process.execPath, ['--import', hookUrl, builtCliPath, ...args], {
        cwd: root,
        encoding: 'utf8',
        env: { ...process.env, FORCE_COLOR: '0' },
        timeout: 10000,
      });
      expect(res.status).toBe(0);
      const line = res.stderr.split('\n').find((entry) => entry.startsWith('__LOADED__'));
      expect(line).toBeDefined();
      const parsed = JSON.parse((line ?? '').slice('__LOADED__'.length)) as {
        hasRegisterHooks: boolean;
        loaded: string[];
      };
      return { stdout: res.stdout, ...parsed };
    };

    // --version fast path loads only dist/cli.js (no commander, chalk, zod, ws, bleHttpControl, lightControl)
    const ver = probeCli(['--version']);
    expect(ver.stdout.trim()).toBe(pkg.version);
    if (ver.hasRegisterHooks) {
      expect(ver.loaded).toHaveLength(1);
      expect(ver.loaded.some((u) => /commander|chalk|zod|bleHttpControl|lightControl|\/ws\//.test(u))).toBe(false);
    }

    // weather --help loads only weather command (no zod, bleHttpControl, lightControl, ws, or cct)
    const weather = probeCli(['weather', '--help']);
    expect(weather.stdout).toContain('Usage: amaran-cli weather');
    if (weather.hasRegisterHooks) {
      expect(weather.loaded.some((u) => /bleHttpControl|lightControl|\/zod\/|\/ws\/|\/cct\.js$/.test(u))).toBe(false);
    }

    // cct --help loads only cct command + cmdUtils (no zod, bleHttpControl, lightControl, ws, or weather)
    const cct = probeCli(['cct', '--help']);
    expect(cct.stdout).toContain('Usage: amaran-cli cct');
    if (cct.hasRegisterHooks) {
      expect(cct.loaded.some((u) => /bleHttpControl|lightControl|\/zod\/|\/ws\/|\/weather\.js$/.test(u))).toBe(false);
    }
  });
});
