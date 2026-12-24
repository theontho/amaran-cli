import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { manageBleService, renderSystemdBleUnit } from '../ble/service.js';

describe('manageBleService (macOS launchd & Linux systemd)', () => {
  const dirs: string[] = [];
  afterEach(() => {
    for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
  });

  it('installs, starts, stops, inspects, and uninstalls a Linux user systemd unit', async () => {
    const root = mkdtempSync(path.join(tmpdir(), 'amaran-ble-svc-'));
    dirs.push(root);
    const fakeCli = path.join(root, 'cli.js');
    writeFileSync(fakeCli, '// stub');
    const calls: Array<[string, string[]]> = [];
    const deps = {
      platform: 'linux' as const,
      homeDir: root,
      xdgConfigHome: path.join(root, 'xdg'),
      configDir: path.join(root, 'cfg'),
      execPath: '/usr/bin/node',
      cliPath: fakeCli,
      runOk: vi.fn((program: string, args: string[]) => {
        calls.push([program, args]);
      }),
      runSuccess: vi.fn((program: string, args: string[]) => {
        calls.push([program, args]);
        return true;
      }),
      waitForReady: vi.fn(async () => undefined),
    };

    await manageBleService('install', deps);
    const unitFile = path.join(root, 'xdg', 'systemd', 'user', 'amaran-ble.service');
    expect(existsSync(unitFile)).toBe(true);
    const unit = readFileSync(unitFile, 'utf8');
    expect(unit).toContain(`ExecStart=/usr/bin/node ${fakeCli} ble serve`);
    expect(unit).toContain(`Environment=AMARAN_CLI_CONFIG_DIR=${path.join(root, 'cfg')}`);
    expect(calls).toEqual([
      ['systemctl', ['--user', 'daemon-reload']],
      ['systemctl', ['--user', 'enable', '--now', 'amaran-ble.service']],
    ]);

    await expect(manageBleService('install', deps)).rejects.toThrow('already exists');

    await manageBleService('start', deps);
    await manageBleService('status', deps);
    await manageBleService('stop', deps);
    await manageBleService('uninstall', deps);
    expect(existsSync(unitFile)).toBe(false);
  });

  it('quotes spaces in systemd ExecStart paths', () => {
    const unit = renderSystemdBleUnit(['/opt/my node/bin/node', '/srv/app dir/cli.js', 'ble', 'serve'], '/tmp/a b');
    expect(unit).toContain('ExecStart="/opt/my node/bin/node" "/srv/app dir/cli.js" ble serve');
    expect(unit).toContain('Environment="AMARAN_CLI_CONFIG_DIR=/tmp/a b"');
  });

  it('rejects unsupported platforms and invalid actions', async () => {
    await expect(manageBleService('status', { platform: 'win32' })).rejects.toThrow('macOS (launchd) and Linux');
    await expect(manageBleService('restart', { platform: 'linux' })).rejects.toThrow('uninstall');
  });
});
