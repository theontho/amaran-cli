import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import type net from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { manageBleService, renderSystemdBleUnit, waitForDaemonReady } from '../ble/service.js';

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

describe('waitForDaemonReady (/health?wait)', () => {
  it('uses /health?wait= to wake immediately in a single HTTP request', async () => {
    let ready = false;
    let requests = 0;
    let seenWaitParam: string | null = null;
    const waiters = new Set<() => void>();
    const timer = setTimeout(() => {
      ready = true;
      for (const fn of [...waiters]) fn();
      waiters.clear();
    }, 120);

    const server = http.createServer(async (req, res) => {
      requests++;
      const url = new URL(req.url ?? '/', 'http://127.0.0.1');
      seenWaitParam = url.searchParams.get('wait');
      const rawWait = Number(seenWaitParam ?? 0);
      const waitMs = Number.isFinite(rawWait) ? Math.min(Math.max(0, rawWait), 10_000) : 0;
      if (waitMs > 0 && !ready) {
        await new Promise<void>((resolve) => {
          const t = setTimeout(() => {
            waiters.delete(onReady);
            resolve();
          }, waitMs);
          const onReady = () => {
            clearTimeout(t);
            resolve();
          };
          waiters.add(onReady);
        });
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: ready,
          features: { verifiedCommands: true },
          lights: [{ key: 'desk' }],
        })
      );
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const { port } = server.address() as net.AddressInfo;

    try {
      const start = Date.now();
      await waitForDaemonReady('test hint', { baseUrl: `http://127.0.0.1:${port}`, timeoutMs: 5000 });
      const elapsed = Date.now() - start;
      expect(requests).toBe(1);
      expect(Number(seenWaitParam)).toBeGreaterThan(0);
      expect(elapsed).toBeLessThan(800);
    } finally {
      clearTimeout(timer);
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  it('retries initial ECONNREFUSED until the daemon binds its socket', async () => {
    const probe = http.createServer();
    await new Promise<void>((resolve) => probe.listen(0, '127.0.0.1', resolve));
    const { port } = probe.address() as net.AddressInfo;
    await new Promise<void>((resolve) => probe.close(() => resolve()));

    const delayedServer = http.createServer((_req, res) => {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: true,
          features: { verifiedCommands: true },
          lights: [{ key: 'desk' }],
        })
      );
    });

    const startServer = (async () => {
      await delay(120);
      await new Promise<void>((resolve) => delayedServer.listen(port, '127.0.0.1', resolve));
    })();

    try {
      const start = Date.now();
      await waitForDaemonReady('test hint', {
        baseUrl: `http://127.0.0.1:${port}`,
        timeoutMs: 5000,
        initialRetryDelayMs: 40,
        maxRetryDelayMs: 200,
      });
      await startServer;
      expect(Date.now() - start).toBeLessThan(1000);
    } finally {
      await startServer.catch(() => undefined);
      await new Promise<void>((resolve) => delayedServer.close(() => resolve()));
    }
  });

  it('backs off gracefully when a legacy daemon ignores ?wait= and returns connected: false immediately', async () => {
    let requests = 0;
    const server = http.createServer((_req, res) => {
      requests++;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: requests >= 3,
          features: { verifiedCommands: true },
          lights: [{ key: 'desk' }],
        })
      );
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    const { port } = server.address() as net.AddressInfo;

    try {
      const start = Date.now();
      await waitForDaemonReady('test hint', {
        baseUrl: `http://127.0.0.1:${port}`,
        timeoutMs: 5000,
        initialRetryDelayMs: 50,
        maxRetryDelayMs: 200,
      });
      expect(requests).toBe(3);
      // 50ms + 100ms backoff prevents busy-spinning.
      expect(Date.now() - start).toBeGreaterThanOrEqual(100);
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });
});
