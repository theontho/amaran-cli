import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { getConfigDir } from '../config.js';

const LABEL = 'com.amaran-cli.ble';
const SYSTEMD_UNIT = 'amaran-ble.service';
const VALID_ACTIONS = ['install', 'start', 'stop', 'status', 'uninstall'] as const;
type BleServiceAction = (typeof VALID_ACTIONS)[number];

const xml = (value: string): string =>
  value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;').replaceAll('"', '&quot;');

export function systemdQuote(value: string): string {
  if (value.length > 0 && /^[A-Za-z0-9\-_./:=@]+$/.test(value)) return value;
  return `"${value.replaceAll('\\', '\\\\').replaceAll('"', '\\"').replaceAll('\n', '\\n')}"`;
}

export function renderSystemdBleUnit(program: string[], configDir: string): string {
  const execStart = program.map(systemdQuote).join(' ');
  const envValue = systemdQuote(`AMARAN_CLI_CONFIG_DIR=${configDir}`);
  return [
    '[Unit]',
    'Description=Amaran direct Bluetooth Mesh daemon',
    'After=bluetooth.target network-online.target',
    'Wants=bluetooth.target',
    '',
    '[Service]',
    'Type=simple',
    `ExecStart=${execStart}`,
    `Environment=${envValue}`,
    'Restart=on-failure',
    'RestartSec=10',
    '',
    '[Install]',
    'WantedBy=default.target',
    '',
  ].join('\n');
}

export interface BleServiceDeps {
  platform?: NodeJS.Platform;
  homeDir?: string;
  xdgConfigHome?: string;
  configDir?: string;
  uid?: number;
  execPath?: string;
  cliPath?: string;
  runOk?: (program: string, args: string[]) => void;
  runSuccess?: (program: string, args: string[]) => boolean;
  waitForReady?: () => Promise<void>;
}

const defaultRunOk = (program: string, args: string[]) => {
  execFileSync(program, args, { stdio: 'inherit' });
};

const defaultRunSuccess = (program: string, args: string[]): boolean => {
  const status = spawnSync(program, args, { encoding: 'utf8' });
  if (status.error) throw status.error;
  return status.status === 0;
};

export interface WaitForDaemonReadyOptions {
  baseUrl?: string;
  timeoutMs?: number;
  chunkWaitMs?: number;
  initialRetryDelayMs?: number;
  maxRetryDelayMs?: number;
}

export async function waitForDaemonReady(hint: string, options: WaitForDaemonReadyOptions = {}): Promise<void> {
  const baseUrl = (options.baseUrl ?? 'http://127.0.0.1:2708').replace(/\/+$/, '');
  const timeoutMs = Math.max(1, options.timeoutMs ?? 75_000);
  const maxChunkWaitMs = Math.max(1, Math.min(60_000, options.chunkWaitMs ?? 15_000));
  const initialRetryDelayMs = Math.max(10, options.initialRetryDelayMs ?? 50);
  const maxRetryDelayMs = Math.max(initialRetryDelayMs, options.maxRetryDelayMs ?? 500);
  const deadline = Date.now() + timeoutMs;

  let retryDelayMs = initialRetryDelayMs;
  let error: unknown = new Error('BLE daemon is not ready');

  while (Date.now() < deadline) {
    const remainingMs = deadline - Date.now();
    if (remainingMs <= 0) break;
    const waitMs = Math.max(1, Math.min(remainingMs, maxChunkWaitMs));
    const fetchTimeoutMs = Math.min(remainingMs, waitMs + 5_000);
    const reqStart = Date.now();
    let shouldBackoff = true;
    try {
      const response = await fetch(`${baseUrl}/health?wait=${waitMs}`, {
        signal: AbortSignal.timeout(fetchTimeoutMs),
      });
      const health = (await response.json()) as {
        connected?: boolean;
        features?: { verifiedCommands?: boolean };
        lights?: unknown[];
      };
      if (response.ok && health.connected && health.features?.verifiedCommands) {
        if (Date.now() > deadline) {
          error = new Error('Timed out waiting for BLE daemon readiness');
          break;
        }
        console.log(`BLE service is running with verified control for ${health.lights?.length ?? 0} fixtures.`);
        return;
      }
      error = new Error('BLE daemon is not ready');
      // If the daemon honored ?wait= (held the request rather than returning immediately), retry immediately.
      if (Date.now() - reqStart >= Math.min(waitMs, 250)) {
        shouldBackoff = false;
        retryDelayMs = initialRetryDelayMs;
      }
    } catch (failure) {
      error = failure;
    }

    if (shouldBackoff) {
      const sleepMs = Math.min(retryDelayMs, Math.max(0, deadline - Date.now()));
      if (sleepMs <= 0) break;
      await delay(sleepMs);
      retryDelayMs = Math.min(maxRetryDelayMs, retryDelayMs * 2);
    }
  }
  throw new Error(`BLE service did not become ready: ${(error as Error).message}. ${hint}`);
}

export async function manageBleService(action: string, deps: BleServiceDeps = {}): Promise<void> {
  const platform = deps.platform ?? process.platform;
  if (platform !== 'darwin' && platform !== 'linux') {
    throw new Error('BLE service management is supported on macOS (launchd) and Linux (systemd)');
  }
  if (!VALID_ACTIONS.includes(action as BleServiceAction)) {
    throw new Error('Service action must be install, start, stop, status or uninstall');
  }
  const homeDir = deps.homeDir ?? os.homedir();
  const configDir = deps.configDir ?? getConfigDir();
  const execPath = deps.execPath ?? process.execPath;
  const cliPath = deps.cliPath ?? fileURLToPath(new URL('../cli.js', import.meta.url));
  const runOk = deps.runOk ?? defaultRunOk;
  const runSuccess = deps.runSuccess ?? defaultRunSuccess;

  if (platform === 'darwin') {
    const uid = deps.uid ?? process.getuid?.();
    if (uid === undefined) throw new Error('Unable to determine user ID');
    const domain = `gui/${uid}`;
    const target = `${domain}/${LABEL}`;
    const filename = path.join(homeDir, 'Library/LaunchAgents', `${LABEL}.plist`);
    if (action === 'install') {
      if (!existsSync(cliPath)) throw new Error('Build first, then run node dist/cli.js ble service install');
      if (existsSync(filename)) throw new Error(`BLE LaunchAgent already exists: ${filename}. Use ble service start.`);
      const logs = path.join(homeDir, 'Library/Logs/amaran-cli');
      mkdirSync(logs, { recursive: true, mode: 0o700 });
      mkdirSync(path.dirname(filename), { recursive: true });
      writeFileSync(
        filename,
        `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>${LABEL}</string>
<key>ProgramArguments</key><array><string>${xml(execPath)}</string><string>${xml(cliPath)}</string><string>ble</string><string>serve</string></array>
<key>EnvironmentVariables</key><dict><key>AMARAN_CLI_CONFIG_DIR</key><string>${xml(configDir)}</string></dict>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ThrottleInterval</key><integer>10</integer>
<key>StandardOutPath</key><string>${xml(path.join(logs, 'ble.log'))}</string>
<key>StandardErrorPath</key><string>${xml(path.join(logs, 'ble-error.log'))}</string>
</dict></plist>
`,
        { mode: 0o600, flag: 'wx' }
      );
      runOk('launchctl', ['bootstrap', domain, filename]);
    } else if (action === 'start') {
      if (!existsSync(filename)) throw new Error('BLE service is not installed');
      runOk(
        'launchctl',
        runSuccess('launchctl', ['print', target]) ? ['kickstart', target] : ['bootstrap', domain, filename]
      );
    } else if (action === 'stop') {
      runOk('launchctl', ['bootout', target]);
      return;
    } else if (action === 'status') {
      runOk('launchctl', ['print', target]);
      return;
    } else {
      try {
        runSuccess('launchctl', ['bootout', target]);
      } catch {
        // Ignore if not loaded.
      }
      rmSync(filename, { force: true });
      console.log('BLE service uninstalled.');
      return;
    }
    await (deps.waitForReady ?? (() => waitForDaemonReady('Inspect ~/Library/Logs/amaran-cli/ble-error.log')))();
    return;
  }

  // Linux systemd --user
  const xdgBase = deps.xdgConfigHome || process.env.XDG_CONFIG_HOME || path.join(homeDir, '.config');
  const unitPath = path.join(xdgBase, 'systemd', 'user', SYSTEMD_UNIT);
  if (action === 'install') {
    if (!existsSync(cliPath)) throw new Error('Build first, then run node dist/cli.js ble service install');
    if (existsSync(unitPath)) throw new Error(`BLE systemd unit already exists: ${unitPath}. Use ble service start.`);
    mkdirSync(path.dirname(unitPath), { recursive: true });
    writeFileSync(unitPath, renderSystemdBleUnit([execPath, cliPath, 'ble', 'serve'], configDir), {
      mode: 0o600,
      flag: 'wx',
    });
    runOk('systemctl', ['--user', 'daemon-reload']);
    runOk('systemctl', ['--user', 'enable', '--now', SYSTEMD_UNIT]);
  } else if (action === 'start') {
    if (!existsSync(unitPath)) throw new Error('BLE service is not installed');
    runOk('systemctl', ['--user', 'start', SYSTEMD_UNIT]);
  } else if (action === 'stop') {
    runOk('systemctl', ['--user', 'stop', SYSTEMD_UNIT]);
    return;
  } else if (action === 'status') {
    runOk('systemctl', ['--user', 'status', '--no-pager', SYSTEMD_UNIT]);
    return;
  } else {
    try {
      runSuccess('systemctl', ['--user', 'disable', '--now', SYSTEMD_UNIT]);
    } catch {
      // Ignore if not active.
    }
    rmSync(unitPath, { force: true });
    try {
      runSuccess('systemctl', ['--user', 'daemon-reload']);
    } catch {
      // Ignore reload failures during uninstall.
    }
    console.log('BLE service uninstalled.');
    return;
  }
  await (deps.waitForReady ?? (() => waitForDaemonReady('Inspect `journalctl --user -u amaran-ble.service`')))();
}
