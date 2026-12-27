import { execFileSync } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';
import { clearScanCache } from '../ble/provisioning.js';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');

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
});
