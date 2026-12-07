import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Config } from '../config.js';
import { updateCircadianDashboardSettings } from '../daylightSimulation/dashboardSettings.js';
import { getCircadianDashboardStatus } from '../daylightSimulation/dashboardStatus.js';

const roots: string[] = [];

afterEach(() => {
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

describe('circadian dashboard settings', () => {
  it('merges per-light caps without changing other lights or the global bounds', async () => {
    let config: Config = { intensityMin: 5, intensityMax: 50, circadianMaxByLight: { desk: 25, front: 40 } };
    const deps = {
      platform: 'win32' as const,
      fixtureKeys: ['desk', 'front', 'back'],
      loadConfig: () => config,
      saveConfig: (value: Config) => {
        config = value;
      },
    };
    await updateCircadianDashboardSettings({ circadianMaxByLight: { desk: 0, back: 12 } }, deps);
    expect(config).toMatchObject({
      intensityMin: 5,
      intensityMax: 50,
      circadianMaxByLight: { desk: 0, front: 40, back: 12 },
    });
    await updateCircadianDashboardSettings({ circadianMaxByLight: { desk: 100 } }, deps);
    expect(config.circadianMaxByLight).toEqual({ desk: 100, front: 40, back: 12 });
  });

  it.each([
    { missing: 25 },
    { desk: -1 },
    { desk: 101 },
    { desk: 12.5 },
    { desk: '25' },
  ])('rejects invalid per-light caps before saving: %j', async (circadianMaxByLight) => {
    const saveConfig = vi.fn();
    await expect(
      updateCircadianDashboardSettings(
        { circadianMaxByLight },
        { loadConfig: () => ({}), saveConfig, fixtureKeys: ['desk'] }
      )
    ).rejects.toThrow();
    expect(saveConfig).not.toHaveBeenCalled();
  });

  it('persists settings and reloads an installed service when launch arguments change', async () => {
    const homeDir = mkdtempSync(path.join(tmpdir(), 'amaran-circadian-settings-'));
    roots.push(homeDir);
    const agents = path.join(homeDir, 'Library', 'LaunchAgents');
    mkdirSync(agents, { recursive: true });
    const plistPath = path.join(agents, 'com.hmmfn.amaran.circadian-service.plist');
    writeFileSync(
      plistPath,
      '<key>ProgramArguments</key><array><string>node</string><string>cli</string><string>auto-cct</string><string>--curve</string><string>cie-daylight</string></array><key>StartInterval</key><integer>60</integer>'
    );
    const saveConfig = vi.fn();
    const runLaunchctl = vi.fn(async () => undefined);

    await updateCircadianDashboardSettings(
      {
        enabled: true,
        intervalSeconds: 120,
        curve: 'physics',
        weather: true,
        cctMin: 2200,
        cctMax: 6500,
        extendCctBelowNative: false,
        extendCctAboveNative: false,
        intensityMin: 3,
        intensityMax: 25,
        latitude: 38.5,
        longitude: -122.5,
      },
      {
        platform: 'darwin',
        homeDir,
        loadConfig: () => ({ backend: 'ble', bleApiKey: 'preserved' }),
        saveConfig,
        isServiceLoaded: async () => true,
        runLaunchctl,
      }
    );

    expect(saveConfig).toHaveBeenCalledWith({
      backend: 'ble',
      bleApiKey: 'preserved',
      defaultCurve: 'physics',
      weather: true,
      cctMin: 2200,
      cctMax: 6500,
      extendCctBelowNative: false,
      extendCctAboveNative: false,
      intensityMin: 3,
      intensityMax: 25,
      latitude: 38.5,
      longitude: -122.5,
    } satisfies Config);
    expect(readFileSync(plistPath, 'utf8')).toContain('<string>--curve</string><string>physics</string>');
    expect(readFileSync(plistPath, 'utf8')).toContain('<key>StartInterval</key><integer>120</integer>');
    expect(runLaunchctl).toHaveBeenNthCalledWith(1, ['unload', plistPath]);
    expect(runLaunchctl).toHaveBeenNthCalledWith(2, ['load', plistPath]);
  });

  it('rejects inconsistent bounds before saving', async () => {
    const saveConfig = vi.fn();
    await expect(
      updateCircadianDashboardSettings(
        { cctMin: 7000, cctMax: 3000 },
        {
          loadConfig: () => ({}),
          saveConfig,
        }
      )
    ).rejects.toThrow('cctMin must be <= cctMax');
    expect(saveConfig).not.toHaveBeenCalled();
  });

  it('persistently disables an installed service', async () => {
    const homeDir = mkdtempSync(path.join(tmpdir(), 'amaran-circadian-settings-'));
    roots.push(homeDir);
    const agents = path.join(homeDir, 'Library', 'LaunchAgents');
    mkdirSync(agents, { recursive: true });
    const plistPath = path.join(agents, 'com.hmmfn.amaran.circadian-service.plist');
    writeFileSync(
      plistPath,
      '<string>--curve</string><string>cie-daylight</string><key>StartInterval</key><integer>60</integer>'
    );
    const runLaunchctl = vi.fn(async () => undefined);

    await updateCircadianDashboardSettings(
      { enabled: false },
      {
        platform: 'darwin',
        homeDir,
        loadConfig: () => ({}),
        saveConfig: vi.fn(),
        isServiceLoaded: async () => true,
        runLaunchctl,
      }
    );

    expect(runLaunchctl).toHaveBeenCalledWith(['unload', '-w', plistPath]);
  });

  it('updates and controls a Linux user systemd timer', async () => {
    const homeDir = mkdtempSync(path.join(tmpdir(), 'amaran-circadian-settings-'));
    roots.push(homeDir);
    const unitDirectory = path.join(homeDir, '.config', 'systemd', 'user');
    mkdirSync(unitDirectory, { recursive: true });
    const servicePath = path.join(unitDirectory, 'amaran-circadian.service');
    const timerPath = path.join(unitDirectory, 'amaran-circadian.timer');
    writeFileSync(
      servicePath,
      '[Service]\nExecStart=/usr/local/bin/amaran-cli auto-cct --backend ble --service-mode --curve cie-daylight\n'
    );
    writeFileSync(timerPath, '[Timer]\nOnBootSec=45s\nOnUnitActiveSec=60s\n');
    const runSystemctl = vi.fn(async () => undefined);

    await updateCircadianDashboardSettings(
      { enabled: true, intervalSeconds: 120, curve: 'physics' },
      {
        platform: 'linux',
        homeDir,
        loadConfig: () => ({ backend: 'ble' }),
        saveConfig: vi.fn(),
        isSystemdTimerActive: async () => true,
        runSystemctl,
      }
    );

    expect(readFileSync(servicePath, 'utf8')).toContain('--curve physics');
    expect(readFileSync(timerPath, 'utf8')).toContain('OnActiveSec=45s');
    expect(readFileSync(timerPath, 'utf8')).not.toContain('OnBootSec=');
    expect(readFileSync(timerPath, 'utf8')).toContain('OnUnitActiveSec=120s');
    expect(runSystemctl).toHaveBeenNthCalledWith(1, ['daemon-reload']);
    expect(runSystemctl).toHaveBeenNthCalledWith(2, ['restart', 'amaran-circadian.timer']);
  });

  it('reads the last target from the previous log generation right after a rotation', async () => {
    const homeDir = mkdtempSync(path.join(tmpdir(), 'amaran-circadian-settings-'));
    roots.push(homeDir);
    const unitDirectory = path.join(homeDir, '.config', 'systemd', 'user');
    const logDirectory = path.join(homeDir, '.config', 'amaran-cli');
    mkdirSync(unitDirectory, { recursive: true });
    mkdirSync(logDirectory, { recursive: true });
    writeFileSync(
      path.join(unitDirectory, 'amaran-circadian.service'),
      '[Service]\nExecStart=/usr/local/bin/amaran-cli auto-cct --backend ble --service-mode --curve cie-daylight\n'
    );
    writeFileSync(path.join(unitDirectory, 'amaran-circadian.timer'), '[Timer]\nOnUnitActiveSec=60s\n');
    writeFileSync(
      path.join(logDirectory, 'circadian.log.1'),
      '[2026-12-07T06:00:00.000Z] Setting CCT to 3200K at 40% for active lights\n'
    );
    writeFileSync(
      path.join(logDirectory, 'circadian.log'),
      '[2026-12-07T06:01:00.000Z] Circadian lighting service started\n'
    );

    const status = await getCircadianDashboardStatus({
      platform: 'linux',
      homeDir,
      now: new Date('2026-12-07T06:01:05.000Z'),
      loadConfig: () => ({ backend: 'ble', latitude: 37.8, longitude: -122.4 }),
      isSystemdTimerActive: async () => true,
    });

    expect(status.service.lastRunAt).toBe('2026-12-07T06:00:00.000Z');
    expect(status.service.lastTarget).toEqual({ cct: 3200, intensity: 40 });
    expect(status.service.healthy).toBe(true);
  });

  it('stores daemon-runner settings in the config without touching launchd or systemd', async () => {
    let config: Config = { backend: 'ble', circadianDaemon: { enabled: true, intervalSeconds: 60 } };
    const homeDir = mkdtempSync(path.join(tmpdir(), 'amaran-circadian-settings-'));
    roots.push(homeDir);
    const runSystemctl = vi.fn(async () => undefined);
    const runLaunchctl = vi.fn(async () => undefined);

    await updateCircadianDashboardSettings(
      { enabled: false, intervalSeconds: 300, curve: 'physics' },
      {
        platform: 'linux',
        homeDir,
        loadConfig: () => config,
        saveConfig: (value) => {
          config = value;
        },
        runSystemctl,
        runLaunchctl,
      }
    );

    expect(config.circadianDaemon).toEqual({ enabled: false, intervalSeconds: 300 });
    expect(config.defaultCurve).toBe('physics');
    expect(runSystemctl).not.toHaveBeenCalled();
    expect(runLaunchctl).not.toHaveBeenCalled();
  });

  it('reports the daemon runner state on the dashboard', async () => {
    const config: Config = {
      backend: 'ble',
      latitude: 37.8,
      longitude: -122.4,
      circadianDaemon: { enabled: true, intervalSeconds: 120 },
    };

    const status = await getCircadianDashboardStatus({
      platform: 'linux',
      homeDir: '/nonexistent',
      now: new Date('2026-12-07T18:01:00.000Z'),
      loadConfig: () => config,
      daemonCircadian: () => ({
        enabled: true,
        intervalSeconds: 120,
        lastRunAt: '2026-12-07T18:00:00.000Z',
        lastTarget: { cct: 4800, intensity: 72 },
        lastError: 'desk: BLE access response timed out',
      }),
      isSystemdTimerActive: async () => {
        throw new Error('systemd must not be queried in daemon mode');
      },
    });

    expect(status.service).toMatchObject({
      runner: 'daemon',
      installed: true,
      loaded: true,
      healthy: true,
      intervalSeconds: 120,
      lastRunAt: '2026-12-07T18:00:00.000Z',
      lastTarget: { cct: 4800, intensity: 72 },
      lastError: 'desk: BLE access response timed out',
    });
    expect(status.settings).toMatchObject({ enabled: true, intervalSeconds: 120 });
  });
});
