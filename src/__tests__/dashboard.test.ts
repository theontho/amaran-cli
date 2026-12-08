import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { createContext, Script } from 'node:vm';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  brightnessForLux,
  DashboardStore,
  dashboardCss,
  dashboardFavicon,
  dashboardHtml,
  dashboardJs,
  estimateLux,
  fullOutputLux,
  simulatedCctForState,
} from '../ble/dashboard.js';
import { DEFAULT_MAX_LUX_BY_MODEL } from '../config.js';
import { getCircadianDashboardStatus } from '../daylightSimulation/dashboardStatus.js';

describe('DashboardStore', () => {
  const directories: string[] = [];

  afterEach(() => {
    for (const directory of directories.splice(0)) rmSync(directory, { recursive: true, force: true });
  });

  it('persists validated settings and a timestamped status cache', () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-dashboard-'));
    directories.push(directory);
    const store = new DashboardStore(directory, ['desk', 'back']);

    expect(store.updateSettings({ title: 'Studio', fixtureOrder: ['back'] }, ['desk', 'back'])).toMatchObject({
      title: 'Studio',
      fixtureOrder: ['back', 'desk'],
    });
    store.saveStatus({
      version: 1,
      updatedAt: '2026-01-01T12:00:00.000Z',
      connected: true,
      lighting: {},
      fans: {},
      simulatedCct: {},
      estimatedLux: {},
    });

    expect(new DashboardStore(directory, ['desk', 'back']).getStatus()).toMatchObject({
      updatedAt: '2026-01-01T12:00:00.000Z',
      connected: true,
    });
    expect(JSON.parse(readFileSync(path.join(directory, 'dashboard-settings.json'), 'utf8'))).toMatchObject({
      title: 'Studio',
    });
    expect(JSON.parse(readFileSync(path.join(directory, 'dashboard-status.json'), 'utf8'))).toMatchObject({
      connected: true,
    });
  });

  it('rejects unknown and duplicate fixture registrations', () => {
    const store = new DashboardStore(undefined, ['desk', 'back']);
    expect(() => store.updateSettings({ fixtureOrder: ['missing'] }, ['desk', 'back'])).toThrow('unknown');
    expect(() => store.updateSettings({ fixtureOrder: ['desk', 'desk'] }, ['desk', 'back'])).toThrow('duplicate');
  });

  it('interpolates calibrated CCT output and scales it by live brightness', () => {
    const state = {
      sleep: false,
      intensity: 500,
      mode: 'cct' as const,
      cct: 4500,
      observedAt: '2026-01-01T12:00:00.000Z',
    };
    expect(estimateLux({ 4000: 10000, 5000: 14000 }, state)).toBe(6000);
    expect(estimateLux(8000, { ...state, intensity: 250 })).toBe(2000);
    expect(estimateLux(8000, { ...state, sleep: true })).toBe(0);
    expect(estimateLux(8000, { ...state, mode: 'hsi', hue: 0, sat: 100 })).toBeNull();
    expect(
      estimateLux({ 1000: 1900, 2500: 4160 }, { ...state, mode: 'hsi', hue: 32, sat: 90, intensity: 500 }, 1000)
    ).toBe(950);
    expect(brightnessForLux({ 2500: 4160, 7500: 5600 }, 5000, 2500)).toBe(51);
    expect(brightnessForLux({ 2500: 4160 }, 2500, 9000)).toBe(100);
    expect(simulatedCctForState({ ...state, mode: 'hsi', hue: 210, sat: 20 }, 2500, 7500)).toBe(9000);
    expect(simulatedCctForState({ ...state, mode: 'hsi', hue: 120, sat: 50 }, 2500, 7500)).toBeUndefined();
    expect(simulatedCctForState({ ...state, mode: 'hsi', hue: 20, sat: 97 }, 2300, 10000, 'ray-120c')).toBe(1500);
    // A Ray scene saved with the default table's 1000K colour still reads as 1000K.
    expect(simulatedCctForState({ ...state, mode: 'hsi', hue: 32, sat: 90 }, 2300, 10000, 'ray-120c')).toBe(1000);
  });

  it('reports the loaded circadian service, latest target, weather state, and capped daily schedule', async () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-circadian-dashboard-'));
    directories.push(directory);
    const agents = path.join(directory, 'Library', 'LaunchAgents');
    const logs = path.join(directory, 'Library', 'Logs');
    mkdirSync(agents, { recursive: true });
    mkdirSync(logs, { recursive: true });
    writeFileSync(
      path.join(agents, 'com.hmmfn.amaran.circadian-service.plist'),
      `<plist><dict><key>ProgramArguments</key><array><string>node</string><string>amaran-cli</string><string>auto-cct</string><string>--curve</string><string>cie-daylight</string></array><key>StartInterval</key><integer>60</integer></dict></plist>`
    );
    writeFileSync(
      path.join(logs, 'amaran-circadian-service.log'),
      '[2026-09-13T22:29:38.000Z] Setting CCT to 6002K at 25% for active lights\n'
    );

    const result = await getCircadianDashboardStatus({
      homeDir: directory,
      now: new Date('2026-09-13T22:30:00.000Z'),
      platform: 'darwin',
      isServiceLoaded: async () => true,
      loadConfig: () => ({
        latitude: 37.7852,
        longitude: -122.3874,
        intensityMin: 5,
        intensityMax: 25,
        circadianMaxByLight: { desk: 12, back: 0 },
        maxLux: { 2700: 9500, 5600: 15000, 6500: 14630 },
        weather: false,
      }),
    });

    expect(result.service).toMatchObject({
      installed: true,
      loaded: true,
      active: true,
      healthy: true,
      intervalSeconds: 60,
      curve: 'cie-daylight',
      weatherConfigured: false,
      lastTarget: { cct: 6002, intensity: 25 },
    });
    expect(result.current).toMatchObject({ curve: 'cie-daylight', weatherActive: false });
    expect(result.settings).toMatchObject({
      enabled: true,
      intervalSeconds: 60,
      curve: 'cie-daylight',
      weather: false,
      extendCctBelowNative: true,
      extendCctAboveNative: true,
      intensityMin: 5,
      intensityMax: 25,
      circadianMaxByLight: { desk: 12, back: 0 },
    });
    expect(result.schedule?.points).toHaveLength(97);
    expect(result.schedule?.intensityLimit).toBe(25);
    expect(Math.max(...(result.schedule?.points.map((point) => point.intensity) ?? []))).toBeGreaterThan(25);
    expect(Math.max(...(result.schedule?.points.map((point) => point.appliedIntensity) ?? []))).toBeLessThanOrEqual(25);
    expect(Math.max(...(result.schedule?.points.map((point) => point.sunlightLux ?? 0) ?? []))).toBeGreaterThan(
      Math.max(...(result.schedule?.points.map((point) => point.systemCapacityLux ?? 0) ?? []))
    );
  });

  it('reports a Linux user systemd circadian timer', async () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-circadian-dashboard-'));
    directories.push(directory);
    const units = path.join(directory, '.config', 'systemd', 'user');
    mkdirSync(units, { recursive: true });
    writeFileSync(
      path.join(units, 'amaran-circadian.service'),
      '[Service]\nExecStart=/usr/local/bin/amaran-cli auto-cct --backend ble --service-mode --curve physics\n'
    );
    writeFileSync(path.join(units, 'amaran-circadian.timer'), '[Timer]\nOnUnitActiveSec=120s\n');

    const result = await getCircadianDashboardStatus({
      platform: 'linux',
      homeDir: directory,
      now: new Date('2026-09-13T22:30:00.000Z'),
      isSystemdTimerActive: async () => true,
      readSystemdLog: async () => '[2026-09-13T22:29:38.000Z] Setting CCT to 6002K at 25% for active lights\n',
      loadConfig: () => ({
        latitude: 37.7852,
        longitude: -122.3874,
        intensityMax: 25,
      }),
    });

    expect(result.service).toMatchObject({
      installed: true,
      loaded: true,
      healthy: true,
      intervalSeconds: 120,
      curve: 'physics',
      lastTarget: { cct: 6002, intensity: 25 },
    });
    expect(result.settings.enabled).toBe(true);
  });

  it('ships a parseable interactive circadian dashboard client', () => {
    expect(() => new Script(dashboardJs)).not.toThrow();
    expect(dashboardHtml).toContain('id="circadian-graph"');
    expect(dashboardHtml).toContain('Hover or slide over the graph');
    expect(dashboardHtml).toContain('Actual sunlight lux (modeled)');
    expect(dashboardHtml).toContain('href="/favicon.svg"');
    expect(dashboardFavicon).toContain('<svg');
    expect(dashboardFavicon).toContain('viewBox="0 0 64 64"');
    expect(dashboardHtml).toContain('Save circadian settings');
    expect(dashboardHtml).toContain('Go below fixture Kelvin range');
    expect(dashboardHtml).toContain('Go above fixture Kelvin range');
    expect(dashboardJs).toContain("api('/dashboard/circadian'");
    expect(dashboardJs).toContain("api('/dashboard/circadian/settings'");
    expect(dashboardJs).toContain('onpointermove');
    expect(dashboardJs).toContain('100%</text>');
    expect(dashboardJs).toContain('% service limit</text>');
    expect(dashboardJs).toContain('Service applies ');
    expect(dashboardJs).toContain('Actual sunlight ');
    expect(dashboardJs).toContain('System capacity ');
    expect(dashboardJs).toContain(' vs clear');
    expect(dashboardJs).toContain('graph-tip-row graph-tip-kelvin');
    expect(dashboardCss).toContain('.graph-tip-capacity:before');
    expect(dashboardJs).toContain('AbortSignal.timeout(timeoutMs)');
    expect(dashboardJs).toContain('Promise.allSettled([refreshStatus(),refreshCircadian()])');
    expect(dashboardJs).toContain('light.capabilities.hsi_support?20000:light.capabilities.cct_max');
    expect(dashboardJs).toContain("'Simulated '+simulated+'K'");
    expect(dashboardJs).toContain('value<light.capabilities.cct_min||value>light.capabilities.cct_max');
    expect(dashboardJs).toContain('data-card-lux-target');
    expect(dashboardJs).toContain('brightnessFromLux');
    expect(dashboardJs).toContain('extendCctBelowNative');
    expect(dashboardJs).toContain('extendCctAboveNative');
  });

  it('saves a card cap without sending a lighting command and preserves the saved value on failure', async () => {
    const input = {
      value: '',
      disabled: false,
      onchange: async () => undefined,
      setAttribute: vi.fn(),
      checkValidity: () => Number(input.value) >= 0 && Number(input.value) <= 100,
    };
    const label = { textContent: '', append: vi.fn() };
    const controls = { append: vi.fn() };
    const card = {
      querySelector: (selector: string) =>
        selector === '.card-controls' ? controls : controls.append.mock.calls.length ? input : null,
    };
    const api = vi.fn(async () => ({ settings: { circadianMaxByLight: { desk: 0 } } }));
    const log = vi.fn();
    const context = createContext({
      circadian: { settings: { circadianMaxByLight: { desk: 25 } } },
      health: { lights: [{ key: 'desk' }] },
      $: () => ({ children: [card] }),
      document: { activeElement: null, createElement: (tag: string) => (tag === 'label' ? label : input) },
      api,
      log,
      fixtureName: () => 'Desk',
      renderCircadian: vi.fn(),
    });
    new Script(
      dashboardJs.slice(dashboardJs.indexOf('let circadianMaxSaves='), dashboardJs.indexOf('function renderConnection'))
    ).runInContext(context);
    const render = () => new Script('renderCircadianMaxControls()').runInContext(context);
    render();
    expect(input.value).toBe('25');
    input.value = '101';
    await input.onchange();
    expect(api).not.toHaveBeenCalled();
    expect(log).toHaveBeenLastCalledWith('ERROR: Circadian service max', expect.any(Object));
    input.value = '0';
    await input.onchange();
    expect(api).toHaveBeenCalledExactlyOnceWith('/dashboard/circadian/settings', {
      method: 'POST',
      body: '{"circadianMaxByLight":{"desk":0}}',
    });
    expect(input.value).toBe('0');
    api.mockRejectedValueOnce(new Error('Save failed'));
    input.value = '30';
    await input.onchange();
    expect(input.value).toBe('0');
    expect(input.disabled).toBe(false);
    expect(log).toHaveBeenLastCalledWith('ERROR: Save circadian service max', { error: 'Save failed' });
    new Script('delete circadian.settings.circadianMaxByLight.desk').runInContext(context);
    render();
    expect(input.value).toBe('100');
  });

  it('boots from cached state without awaiting Bluetooth and never overlaps its status polls', async () => {
    const elements = new Map<
      string,
      {
        value: string;
        textContent: string;
        innerHTML: string;
        style: Record<string, string>;
        children: never[];
        options: { value: string }[];
      }
    >();
    const element = (id: string) => {
      let value = elements.get(id);
      if (!value) {
        value = { value: '', textContent: '', innerHTML: '', style: {}, children: [], options: [] };
        elements.set(id, value);
      }
      return value;
    };
    let finishReadback: (response: unknown) => void = () => {
      throw new Error('Readback not started');
    };
    const fetch = vi.fn(async (route: string) => {
      if (route === '/dashboard/status')
        return new Promise((resolve) => {
          finishReadback = resolve;
        });
      if (route === '/dashboard/circadian') throw new Error('Schedule unavailable in offline test');
      const result =
        route === '/dashboard/settings'
          ? { title: 'Studio', refreshSeconds: 10, defaultTransitionSeconds: 2, fixtureOrder: [], fixtureLabels: {} }
          : route === '/health'
            ? { connected: false, connection: { state: 'offline' }, lights: [], groups: [] }
            : { updatedAt: '2026-01-01T12:00:00.000Z', connected: true, lighting: {}, fans: {} };
      return { ok: true, json: async () => ({ ok: true, result }) };
    });
    const interval = vi.fn();
    const context = createContext({
      document: { getElementById: element, querySelectorAll: () => [] },
      fetch,
      AbortSignal,
      setInterval: interval,
      console,
    });
    new Script(dashboardJs).runInContext(context);
    await vi.waitFor(() => expect(interval).toHaveBeenCalledOnce());
    expect(element('connection').textContent).toBe('Offline — waiting for lights');
    expect(element('updated').textContent).toContain('Last known');
    new Script('refreshStatus(); refreshStatus();').runInContext(context);
    expect(fetch.mock.calls.filter(([route]) => route === '/dashboard/status')).toHaveLength(1);
    finishReadback({
      ok: false,
      statusText: 'Unavailable',
      json: async () => ({ ok: false, error: 'Lights powered off' }),
    });
    await vi.waitFor(() => expect(new Script('statusRefreshing').runInContext(context)).toBe(false));
    expect(element('connection').textContent).not.toBe('Connected');
    expect(element('updated').textContent).toContain('Last known');
  });
});

describe('built-in lux photometrics', () => {
  it('covers every fixture model with its own curve', () => {
    expect(Object.keys(DEFAULT_MAX_LUX_BY_MODEL).sort()).toEqual(['150c', '200x', '200x-s', 'ray-120c']);
    expect(fullOutputLux(DEFAULT_MAX_LUX_BY_MODEL['ray-120c'], 5600)).toBe(6520);
    expect(fullOutputLux(DEFAULT_MAX_LUX_BY_MODEL['ray-120c'], 2300)).toBe(4770);
    expect(fullOutputLux(DEFAULT_MAX_LUX_BY_MODEL['ray-120c'], 6500)).toBe(6370);
    expect(fullOutputLux(DEFAULT_MAX_LUX_BY_MODEL['200x-s'], 5600)).toBe(6400);
    expect(fullOutputLux(DEFAULT_MAX_LUX_BY_MODEL['150c'], 7500)).toBe(5600);
    expect(fullOutputLux(DEFAULT_MAX_LUX_BY_MODEL['200x'], 2700)).toBe(4650);
  });
});
