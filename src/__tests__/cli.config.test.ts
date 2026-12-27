import { spawn } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { CONFIG_DIR_ENV } from '../config.js';

function newestSourceMtimeMs(dir: string): number {
  let latest = 0;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === '__tests__' || entry.name === 'test') continue;
    const fullPath = join(dir, entry.name);
    if (entry.isDirectory()) {
      latest = Math.max(latest, newestSourceMtimeMs(fullPath));
    } else if (entry.name.endsWith('.ts')) {
      latest = Math.max(latest, statSync(fullPath).mtimeMs);
    }
  }
  return latest;
}

function resolveCliEntrypoint(): string[] {
  const builtPath = join(process.cwd(), 'dist', 'cli.js');
  if (existsSync(builtPath) && statSync(builtPath).mtimeMs >= newestSourceMtimeMs(join(process.cwd(), 'src'))) {
    return [builtPath];
  }
  return ['--import', 'tsx', 'src/cli.ts'];
}

const BUILT_OR_DEV_ENTRY = resolveCliEntrypoint();

interface SpawnResult {
  status: number | null;
  stdout: string;
  stderr: string;
}

function spawnCli(entrypoint: string[], args: string[], configDir: string): Promise<SpawnResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [...entrypoint, ...args], {
      env: {
        ...process.env,
        [CONFIG_DIR_ENV]: configDir,
        FORCE_COLOR: '0',
        NODE_ENV: 'test',
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout.setEncoding('utf8');
    child.stderr.setEncoding('utf8');
    child.stdout.on('data', (chunk: string) => {
      stdout += chunk;
    });
    child.stderr.on('data', (chunk: string) => {
      stderr += chunk;
    });
    child.on('error', reject);
    child.on('close', (status) => resolve({ status, stdout, stderr }));
  });
}

function runCli(args: string[], configDir: string) {
  return spawnCli(BUILT_OR_DEV_ENTRY, args, configDir);
}

function runDevCli(args: string[], configDir: string) {
  return spawnCli(['--import', 'tsx', 'src/cli.ts'], args, configDir);
}

async function withConfigDir(fn: (configDir: string, configPath: string) => Promise<void>): Promise<void> {
  mkdirSync('.test-storage', { recursive: true });
  const configDir = mkdtempSync(join(process.cwd(), '.test-storage', 'cli-config-'));
  const configPath = join(configDir, 'config.json');
  try {
    await fn(configDir, configPath);
  } finally {
    rmSync(configDir, { recursive: true, force: true });
  }
}

describe.concurrent('CLI config integration', () => {
  it('shows help output', () =>
    withConfigDir(async (configDir) => {
      const proc = await runDevCli(['--help'], configDir);

      expect(proc.status).toBe(0);
      expect(proc.stdout).toContain('Amaran Light Control CLI - v');
      expect(proc.stdout).toContain('(dev)');
      expect(proc.stdout).toContain('Usage: amaran-cli');
    }));

  it('shows version output', () =>
    withConfigDir(async (configDir) => {
      const proc = await runCli(['--version'], configDir);

      expect(proc.status).toBe(0);
      expect(proc.stdout.trim()).toMatch(/^\d+\.\d+\.\d+$/);
    }));

  it('saves configuration to an isolated platform config file', () =>
    withConfigDir(async (configDir, configPath) => {
      const proc = await runCli(['config', '--lat', '37.7749', '--lon', '-122.4194', '--debug', 'true'], configDir);

      expect(proc.status).toBe(0);
      expect(proc.stdout).toContain('Configuration saved successfully');
      expect(existsSync(configPath)).toBe(true);

      const config = JSON.parse(readFileSync(configPath, 'utf8'));
      expect(config.latitude).toBe(37.7749);
      expect(config.longitude).toBe(-122.4194);
      expect(config.debug).toBe(true);
    }));

  it('saves BLE backend configuration', () =>
    withConfigDir(async (configDir, configPath) => {
      const proc = await runCli(
        ['config', '--backend', 'ble', '--ble-url', 'http://localhost:2708', '--ble-api-key', 'test-key'],
        configDir
      );

      expect(proc.status).toBe(0);
      expect(proc.stdout).toContain('Backend: ble');
      expect(proc.stdout).toContain('BLE HTTP URL: http://localhost:2708');
      expect(proc.stdout).toContain('BLE HTTP API key: configured');

      const config = JSON.parse(readFileSync(configPath, 'utf8'));
      expect(config.backend).toBe('ble');
      expect(config.bleUrl).toBe('http://localhost:2708');
      expect(config.bleApiKey).toBe('test-key');
    }));

  it('persists and merges per-light circadian caps independently of the global maximum', () =>
    withConfigDir(async (configDir, configPath) => {
      const first = await runCli(
        ['config', '--intensity-max', '50', '--circadian-service-max', 'desk=25', 'front=40'],
        configDir
      );
      expect(first.status).toBe(0);
      const next = await runCli(['config', '--circadian-service-max', 'desk=0', 'back=12'], configDir);
      expect(next.status).toBe(0);
      expect(JSON.parse(readFileSync(configPath, 'utf8'))).toMatchObject({
        intensityMax: 50,
        circadianMaxByLight: { desk: 0, front: 40, back: 12 },
      });
    }));

  it.each([
    'desk=101',
    'desk=-1',
    'desk=12.5',
    'desk=25junk',
    'desk',
    '=25',
  ])('rejects an invalid circadian cap without saving: %s', (value) =>
    withConfigDir(async (configDir, configPath) => {
      const proc = await runCli(['config', '--circadian-service-max', value], configDir);
      expect(proc.status).not.toBe(0);
      expect(proc.stderr).toMatch(/Circadian service max/i);
      expect(existsSync(configPath)).toBe(false);
    }));

  it('switches the circadian runner between the daemon and an external service', () =>
    withConfigDir(async (configDir, configPath) => {
      const daemon = await runCli(['config', '--circadian-runner', 'daemon', '--circadian-interval', '120'], configDir);
      expect(daemon.status).toBe(0);
      expect(daemon.stdout).toContain('amaran-circadian.timer');
      expect(JSON.parse(readFileSync(configPath, 'utf8')).circadianDaemon).toEqual({
        enabled: true,
        intervalSeconds: 120,
      });

      const service = await runCli(['config', '--circadian-runner', 'service'], configDir);
      expect(service.status).toBe(0);
      expect(JSON.parse(readFileSync(configPath, 'utf8')).circadianDaemon).toBeUndefined();
    }));

  it.each([
    [['--circadian-runner', 'cron'], /daemon" or "service/],
    [['--circadian-interval', '60'], /--circadian-runner daemon first/],
    [['--circadian-runner', 'daemon', '--circadian-interval', '5'], /between 10 and 86400/],
  ])('rejects invalid circadian runner options without saving: %j', (args, message) =>
    withConfigDir(async (configDir, configPath) => {
      const proc = await runCli(['config', ...args], configDir);
      expect(proc.status).not.toBe(0);
      expect(proc.stderr).toMatch(message);
      expect(existsSync(configPath)).toBe(false);
    }));

  it('uses the configured BLE backend for commands without --backend', () =>
    withConfigDir(async (configDir, configPath) => {
      mkdirSync(configDir, { recursive: true });
      writeFileSync(
        configPath,
        JSON.stringify({
          backend: 'ble',
          wsUrl: 'ws://127.0.0.1:1',
          bleUrl: 'http://127.0.0.1:1',
          autoStartApp: false,
        })
      );

      const proc = await runCli(['list'], configDir);
      const output = `${proc.stdout}${proc.stderr}`;

      expect(output).toContain('Unable to reach BLE backend at http://127.0.0.1:1/');
    }));

  it('defaults to BLE when configuration does not select a backend', () =>
    withConfigDir(async (configDir, configPath) => {
      mkdirSync(configDir, { recursive: true });
      writeFileSync(configPath, JSON.stringify({ bleUrl: 'http://127.0.0.1:1', autoStartApp: false }));

      const proc = await runCli(['list'], configDir);
      const output = `${proc.stdout}${proc.stderr}`;

      expect(output).toContain('Unable to reach BLE backend at http://127.0.0.1:1/');
      expect(output).not.toContain('WebSocket connection failed');
    }));

  it('accepts desktop as the explicit Amaran Desktop backend', () =>
    withConfigDir(async (configDir, configPath) => {
      mkdirSync(configDir, { recursive: true });
      writeFileSync(
        configPath,
        JSON.stringify({
          backend: 'ble',
          wsUrl: 'ws://127.0.0.1:1',
          bleUrl: 'http://127.0.0.1:2',
          autoStartApp: false,
        })
      );

      const proc = await runCli(['list', '--backend', 'desktop'], configDir);
      const output = `${proc.stdout}${proc.stderr}`;

      expect(output).toContain('WebSocket connection failed');
      expect(output).not.toContain('Unable to reach BLE backend');
    }));

  it('persists desktop as the default backend', () =>
    withConfigDir(async (configDir, configPath) => {
      const proc = await runCli(['config', '--backend', 'desktop'], configDir);

      expect(proc.status).toBe(0);
      expect(JSON.parse(readFileSync(configPath, 'utf8')).backend).toBe('desktop');
    }));

  it('fails fast on invalid persisted configuration', () =>
    withConfigDir(async (configDir, configPath) => {
      mkdirSync(configDir, { recursive: true });
      writeFileSync(configPath, JSON.stringify({ latitude: 200 }));

      const proc = await runCli(['config', '--show'], configDir);

      expect(proc.status).toBe(1);
      expect(proc.stderr).toContain('Failed to load config');
    }));

  it('exits non-zero when config save fails', () =>
    withConfigDir(async (configDir) => {
      rmSync(configDir, { recursive: true, force: true });
      writeFileSync(configDir, 'not a directory');

      const proc = await runCli(['config', '--debug', 'true'], configDir);

      expect(proc.status).toBe(1);
      expect(proc.stderr).toContain('Error saving configuration');
    }));
});
