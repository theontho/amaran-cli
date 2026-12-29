import { mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, utimesSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { createContext, Script } from 'node:vm';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  brightnessForLux,
  DashboardStore,
  estimateLux,
  fullOutputLux,
  readDashboardAsset,
  readDashboardBinaryAsset,
  simulatedCctForState,
} from '../ble/dashboard.js';

// Read once per test run through the request-time reader the servers use.
const dashboardHtml = readDashboardAsset('dashboard.html');
const dashboardCss = readDashboardAsset('dashboard.css');
const dashboardJs = readDashboardAsset('dashboard.js');
const dashboardFavicon = readDashboardAsset('favicon.svg');

import { ConfigSchema, DEFAULT_MAX_LUX_BY_MODEL, modifierLuxFor } from '../config.js';
import { getCircadianDashboardStatus, getCircadianScheduleTable } from '../daylightSimulation/dashboardStatus.js';

describe('DashboardStore', () => {
  const directories: string[] = [];

  afterEach(() => {
    for (const directory of directories.splice(0)) rmSync(directory, { recursive: true, force: true });
  });

  it('persists validated settings and a timestamped status cache', () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-dashboard-'));
    directories.push(directory);
    const store = new DashboardStore(directory, ['desk', 'back']);

    expect(
      store.updateSettings({ title: 'Studio', fixtureOrder: ['back'], font: 'atkinson-hyperlegible' }, ['desk', 'back'])
    ).toMatchObject({
      title: 'Studio',
      fixtureOrder: ['back', 'desk'],
      font: 'atkinson-hyperlegible',
    });
    expect(() => store.updateSettings({ font: 'comic-sans' }, ['desk', 'back'])).toThrow();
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

  it('skips disk rewrites when saveStatus receives an unchanged snapshot and writes on change', () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'amaran-dashboard-'));
    directories.push(directory);
    const store = new DashboardStore(directory, ['desk', 'back']);
    const statusFile = path.join(directory, 'dashboard-status.json');

    const snapshot = (intensity: number, timestamp: string) => ({
      version: 1 as const,
      updatedAt: timestamp,
      connected: true,
      lighting: {
        desk: {
          sleep: false,
          intensity,
          mode: 'cct' as const,
          cct: 4500,
          observedAt: timestamp,
        },
      },
      fans: {},
      simulatedCct: { desk: null },
      estimatedLux: { desk: 3000 },
    });

    store.saveStatus(snapshot(500, '2026-01-01T12:00:00.000Z'));
    const sentinel = new Date('2000-01-01T00:00:00.000Z');
    utimesSync(statusFile, sentinel, sentinel);

    // Repeating an identical lighting/fan/lux/connected snapshot updates memory without rewriting disk.
    const unchanged = store.saveStatus(snapshot(500, '2026-01-01T12:00:10.000Z'));
    expect(unchanged.updatedAt).toBe('2026-01-01T12:00:10.000Z');
    expect(store.getStatus()?.updatedAt).toBe('2026-01-01T12:00:10.000Z');
    expect(statSync(statusFile).mtimeMs).toBe(sentinel.getTime());
    expect(JSON.parse(readFileSync(statusFile, 'utf8'))).toMatchObject({
      updatedAt: '2026-01-01T12:00:00.000Z',
    });

    // Invalid timestamps or unknown fields are still rejected.
    expect(() => store.saveStatus(snapshot(500, 'not-a-timestamp'))).toThrow();
    expect(() =>
      store.saveStatus({ ...snapshot(500, '2026-01-01T12:00:15.000Z'), extra: 1 } as unknown as ReturnType<
        typeof snapshot
      >)
    ).toThrow();
    expect(statSync(statusFile).mtimeMs).toBe(sentinel.getTime());

    // Once a fixture field changes, dashboard-status.json is persisted again.
    store.saveStatus(snapshot(700, '2026-01-01T12:00:20.000Z'));
    expect(statSync(statusFile).mtimeMs).toBeGreaterThan(sentinel.getTime());
    expect(JSON.parse(readFileSync(statusFile, 'utf8'))).toMatchObject({
      updatedAt: '2026-01-01T12:00:20.000Z',
      lighting: { desk: { intensity: 700 } },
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
    expect(dashboardHtml).toContain('href="/favicon.svg"');
    expect(dashboardFavicon).toContain('<svg');
    expect(dashboardJs).toContain("api('/dashboard/circadian'");
    expect(dashboardJs).toContain("api('/dashboard/circadian/settings'");
    expect(dashboardJs).toContain("new EventSource('/events')");
    expect(dashboardJs).toContain('/dashboard/auth');
    expect(dashboardCss).toContain('.card[data-disconnected="true"]');
    expect(
      readDashboardBinaryAsset('fonts/atkinson-hyperlegible-next-latin-400.woff2').subarray(0, 4).toString('ascii')
    ).toBe('wOF2');
    expect(
      readDashboardBinaryAsset('fonts/atkinson-hyperlegible-next-latin-700.woff2').subarray(0, 4).toString('ascii')
    ).toBe('wOF2');
  });

  it('builds a multi-curve circadian schedule table with sun times and simulated weather', async () => {
    const table = await getCircadianScheduleTable(
      new URLSearchParams({
        date: '2026-06-21',
        interval: '60',
        curves: 'hann,cie-daylight',
        cloudCover: '0.5',
        precipitation: 'rain',
      }),
      {
        loadConfig: () => ({
          latitude: 37.7852,
          longitude: -122.3874,
          defaultCurve: 'cie-daylight',
          intensityMin: 5,
          intensityMax: 25,
        }),
      }
    );

    expect(table.date).toBe('2026-06-21');
    expect(table.intervalMinutes).toBe(60);
    expect(table.activeCurve).toBe('cie-daylight');
    expect(table.intensityLimit).toBe(25);
    expect(table.weather).toMatchObject({ active: true, mode: 'simulated', cloudCover: 0.5, precipitation: 'rain' });
    expect(table.curves.map((c) => c.id)).toEqual(['hann', 'cie-daylight']);
    expect(table.sunTimes.some((s) => s.code === 'SR')).toBe(true);
    expect(table.sunTimes.some((s) => s.code === 'SN')).toBe(true);
    expect(table.sunTimes.some((s) => s.code === 'SS')).toBe(true);
    expect(table.rows.some((r) => r.eventCode === 'SN')).toBe(true);
    const noon = table.rows.find((r) => r.eventCode === 'SN');
    expect(noon?.values['cie-daylight'].appliedIntensity).toBeLessThanOrEqual(25);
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
      dashboardJs.slice(dashboardJs.indexOf('let circadianMaxSaves'), dashboardJs.indexOf('function renderConnection'))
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

  it('loads dashboard assets directly from disk and reflects live edits without rebuilding', () => {
    const assetsDir = path.resolve(import.meta.dirname, '../../dashboard');
    expect(dashboardHtml).toBe(readFileSync(path.join(assetsDir, 'dashboard.html'), 'utf8'));
    expect(dashboardCss).toBe(readFileSync(path.join(assetsDir, 'dashboard.css'), 'utf8'));
    expect(dashboardJs).toBe(readFileSync(path.join(assetsDir, 'dashboard.js'), 'utf8'));
    expect(dashboardFavicon).toBe(readFileSync(path.join(assetsDir, 'favicon.svg'), 'utf8'));

    const customDir = mkdtempSync(path.join(tmpdir(), 'amaran-dashboard-assets-'));
    directories.push(customDir);
    writeFileSync(path.join(customDir, 'dashboard.js'), 'console.log("v1");');
    expect(readDashboardAsset('dashboard.js', customDir)).toBe('console.log("v1");');
    writeFileSync(path.join(customDir, 'dashboard.js'), 'console.log("v2");');
    expect(readDashboardAsset('dashboard.js', customDir)).toBe('console.log("v2");');
  });

  it('reuses slider DOM nodes, coalesces rapid drags to at most one in-flight request, and prevents stale snap-back', async () => {
    type FakeNode = {
      tag: string;
      value: string;
      checked: boolean;
      min: string;
      max: string;
      step: string;
      disabled: boolean;
      textContent: string;
      className: string;
      innerHTML: string;
      children: FakeNode[];
      options: { value: string }[];
      attrs: Map<string, string>;
      cssVars: Map<string, string>;
      style: { setProperty: (name: string, value: string) => void; background?: string };
      setAttribute: (name: string, value: string) => void;
      getAttribute: (name: string) => string | null;
      removeAttribute: (name: string) => void;
      hasAttribute: (name: string) => boolean;
      append: (...nodes: FakeNode[]) => void;
      querySelector: (selector: string) => FakeNode | null;
      querySelectorAll: (selector: string) => FakeNode[];
      onpointerdown?: () => void;
      onkeydown?: () => void;
      onkeyup?: () => void;
      onblur?: () => void;
      oninput?: () => void;
      onchange?: () => void | Promise<void>;
      onclick?: () => void | Promise<void>;
    };

    const makeNode = (tag: string, attrs: Record<string, string> = {}): FakeNode => {
      const attrMap = new Map(Object.entries(attrs));
      const cssVars = new Map<string, string>();
      const node: FakeNode = {
        tag,
        value: attrs.value ?? '',
        checked: false,
        min: attrs.min ?? '',
        max: attrs.max ?? '',
        step: attrs.step ?? '',
        disabled: false,
        textContent: '',
        className: '',
        innerHTML: '',
        children: [],
        options: [],
        attrs: attrMap,
        cssVars,
        style: { setProperty: (name, value) => cssVars.set(name, value) },
        setAttribute: (name, value) => {
          attrMap.set(name, value);
        },
        getAttribute: (name) => attrMap.get(name) ?? null,
        removeAttribute: (name) => {
          attrMap.delete(name);
        },
        hasAttribute: (name) => attrMap.has(name),
        append: (...nodes) => {
          node.children.push(...nodes);
        },
        querySelector: (selector) => node.querySelectorAll(selector)[0] ?? null,
        querySelectorAll: (selector) => {
          const match = (candidate: FakeNode): boolean =>
            selector.split(',').some((part) => {
              const trimmed = part.trim();
              if (trimmed.startsWith('[') && trimmed.endsWith(']')) {
                return candidate.hasAttribute(trimmed.slice(1, -1));
              }
              if (trimmed === 'p.on' || trimmed === 'p.off') {
                return candidate.tag === 'p' && candidate.className === trimmed.slice(2);
              }
              if (trimmed === '.card-controls') return candidate.className === 'card-controls';
              return candidate.tag === trimmed;
            });
          const out: FakeNode[] = [];
          const visit = (parent: FakeNode) => {
            for (const child of parent.children) {
              if (match(child)) out.push(child);
              visit(child);
            }
          };
          visit(node);
          return out;
        },
      };
      return node;
    };

    const elements = new Map<string, FakeNode>();
    const getElement = (id: string) => {
      let node = elements.get(id);
      if (!node) {
        node = makeNode('div');
        if (id === 'brightness') {
          node.min = '0';
          node.max = '100';
          node.value = '5';
        }
        elements.set(id, node);
      }
      return node;
    };
    const root = getElement('fixture-cards');
    Object.defineProperty(root, 'textContent', {
      get: () => '',
      set: (value: string) => {
        if (value === '') root.children.length = 0;
      },
    });

    const createElement = (tag: string): FakeNode => {
      const node = makeNode(tag);
      if (tag === 'article') {
        Object.defineProperty(node, 'innerHTML', {
          get: () => '',
          set: () => {
            const controls = makeNode('div');
            controls.className = 'card-controls';
            controls.append(
              makeNode('input', { 'data-card-brightness': '', min: '0', max: '100', step: '1', value: '0' }),
              makeNode('output', { 'data-card-brightness-output': '' }),
              makeNode('input', { 'data-card-lux-target': '', min: '0', max: '1', step: '1', value: '0' }),
              makeNode('output', { 'data-card-lux-output': '' }),
              makeNode('input', { 'data-card-kelvin': '', min: '2500', max: '7500', step: '100', value: '3200' }),
              makeNode('output', { 'data-card-kelvin-output': '' })
            );
            const circadianWrap = makeNode('label', { 'data-card-circadian-wrap': '' });
            circadianWrap.append(
              makeNode('input', { 'data-card-circadian-follow': '' }),
              makeNode('span', { 'data-card-circadian-label': '' })
            );
            const metrics = makeNode('p', { 'data-card-metrics': '' });
            metrics.append(makeNode('strong', { 'data-card-lux': '' }), makeNode('span', { 'data-card-fan': '' }));
            const away = makeNode('div', { 'data-card-away': '' });
            away.append(
              makeNode('button', { 'data-card-reconnect': '' }),
              makeNode('button', { 'data-card-force-reconnect': '' })
            );
            const footer = makeNode('div', { 'data-card-footer': '' });
            footer.append(makeNode('button', { 'data-card-disconnect': '' }));
            node.children = [
              makeNode('h3', { 'data-card-name': '' }),
              makeNode('p', { 'data-card-meta': '' }),
              makeNode('button', { 'data-card-power': '' }),
              makeNode('p', { 'data-card-summary': '' }),
              metrics,
              circadianWrap,
              controls,
              away,
              footer,
            ];
          },
        });
      }
      return node;
    };

    const windowListeners = new Map<string, Set<() => void>>();
    const fakeWindow = {
      addEventListener: (event: string, listener: () => void) => {
        let set = windowListeners.get(event);
        if (!set) {
          set = new Set();
          windowListeners.set(event, set);
        }
        set.add(listener);
      },
      emit: (event: string) => {
        const set = windowListeners.get(event);
        if (!set) return;
        const listeners = [...set];
        set.clear();
        for (const listener of listeners) listener();
      },
    };

    const timers: Array<{ id: number; at: number; fn: () => void; cleared: boolean }> = [];
    let now = 1_000_000;
    let nextTimerId = 1;
    const fakeSetTimeout = (fn: () => void, ms: number) => {
      const id = nextTimerId++;
      timers.push({ id, at: now + ms, fn, cleared: false });
      return id;
    };
    const fakeClearTimeout = (id: number) => {
      const entry = timers.find((timer) => timer.id === id);
      if (entry) entry.cleared = true;
    };
    const advanceTimers = (ms: number) => {
      now += ms;
      for (;;) {
        const ready = timers.find((timer) => !timer.cleared && timer.at <= now);
        if (!ready) break;
        ready.cleared = true;
        ready.fn();
      }
    };

    const pendingPosts: Array<{
      route: string;
      body: Record<string, unknown>;
      resolve: (result: unknown) => void;
    }> = [];
    const pendingStatusPolls: Array<(result: unknown) => void> = [];
    let pollCallback: (() => void) | undefined;

    const lights = [
      {
        key: 'ray',
        name: 'Ray 120c',
        model: 'ray-120c',
        capabilities: { cct_min: 2300, cct_max: 10000, cct_step: 100, hsi_support: true, effects: ['fire'] },
        luxCalibration: { 2300: 4770, 5600: 6520 },
      },
      {
        key: 'desk',
        name: '200x desk',
        model: '200x-s',
        capabilities: { cct_min: 2700, cct_max: 6500, cct_step: 100, hsi_support: false, effects: ['fire'] },
        luxCalibration: { 2700: 9500, 5600: 15000 },
      },
    ];
    const initialStatus = {
      version: 1,
      updatedAt: '2026-12-09T01:00:00.000Z',
      connected: true,
      lighting: {
        ray: { sleep: false, intensity: 200, mode: 'cct', cct: 4000, gm: 0, observedAt: '2026-12-09T01:00:00.000Z' },
        desk: { sleep: false, intensity: 200, mode: 'cct', cct: 4000, observedAt: '2026-12-09T01:00:00.000Z' },
      },
      fans: {},
      simulatedCct: { ray: null, desk: null },
      estimatedLux: { ray: 1200, desk: 2500 },
    };

    const overrideState: Record<string, number | 'never'> = { ray: 0, desk: 12 * 60_000 };
    const overrideCalls: Array<Record<string, unknown>> = [];

    const autoCctCalls: Array<{ route: string; body: Record<string, unknown> }> = [];
    const fetch = vi.fn(async (route: string, init?: { method?: string; body?: string }) => {
      if (route === '/dashboard/settings') {
        return {
          ok: true,
          json: async () => ({
            ok: true,
            result: {
              title: 'Studio',
              refreshSeconds: 10,
              defaultTransitionSeconds: 2,
              fixtureOrder: ['ray', 'desk'],
              fixtureLabels: {},
            },
          }),
        };
      }
      if (route === '/health') {
        return { ok: true, json: async () => ({ ok: true, connected: true, lights, groups: [] }) };
      }
      if (route === '/dashboard/status-cache') {
        return { ok: true, json: async () => ({ ok: true, result: structuredClone(initialStatus) }) };
      }
      if (route === '/dashboard/circadian') {
        throw new Error('Not needed in slider test');
      }
      if (route === '/dashboard/status') {
        if (
          pendingStatusPolls.length === 0 &&
          fetch.mock.calls.filter(([r]) => r === '/dashboard/status').length === 1
        ) {
          return { ok: true, json: async () => ({ ok: true, result: structuredClone(initialStatus) }) };
        }
        return new Promise((resolve) => {
          pendingStatusPolls.push((result) => resolve({ ok: true, json: async () => ({ ok: true, result }) }));
        });
      }
      if (route === '/overrides' && init?.method === 'POST') {
        const body = JSON.parse(init.body ?? '{}') as {
          targets?: string | string[];
          minutes?: number | 'never' | null;
        };
        overrideCalls.push(body);
        const keys = body.targets === 'all' ? ['ray', 'desk'] : (body.targets ?? []);
        const result: Record<string, number | 'never'> = {};
        for (const key of keys) {
          if (body.minutes === 'never' || body.minutes === null) overrideState[key] = 'never';
          else if (body.minutes !== undefined) overrideState[key] = body.minutes * 60_000;
          result[key] = overrideState[key] ?? 0;
        }
        return { ok: true, json: async () => ({ ok: true, result }) };
      }
      if (init?.method === 'POST' && route.endsWith('/auto-cct')) {
        const body = JSON.parse(init.body ?? '{}') as Record<string, unknown>;
        autoCctCalls.push({ route, body });
        return {
          ok: true,
          json: async () => ({
            ok: true,
            verified: true,
            result: {
              skipped: false,
              strategy: 'hsi',
              state: {
                sleep: false,
                intensity: Math.round(Number(body.brightness ?? 8) * 10),
                mode: 'hsi',
                hue: 16,
                sat: 99,
                observedAt: '2026-12-09T01:00:06.000Z',
              },
            },
          }),
        };
      }
      if (init?.method === 'POST' && route.startsWith('/lights/')) {
        const body = JSON.parse(init.body ?? '{}') as Record<string, unknown>;
        const lightKey = route.split('/')[2];
        return new Promise((resolve) => {
          pendingPosts.push({
            route,
            body,
            resolve: (result) => {
              if (lightKey) {
                const current = overrideState[lightKey];
                overrideState[lightKey] =
                  current === 'never' ? 'never' : Math.max(typeof current === 'number' ? current : 0, 30 * 60_000);
              }
              resolve({ ok: true, json: async () => ({ ok: true, verified: true, result }) });
            },
          });
        });
      }
      throw new Error(`Unexpected route ${route}`);
    });

    class FakeDate extends Date {
      constructor(...args: [] | [string | number | Date]) {
        super(args.length ? (args[0] as string | number | Date) : now);
      }
      static override now() {
        return now;
      }
    }

    const context = createContext({
      document: { getElementById: getElement, querySelectorAll: () => [], createElement, activeElement: null },
      window: fakeWindow,
      fetch,
      AbortSignal,
      Date: FakeDate,
      setTimeout: fakeSetTimeout,
      clearTimeout: fakeClearTimeout,
      setInterval: (fn: () => void) => {
        pollCallback = fn;
        return 1;
      },
      console,
    });

    const mustQuery = (node: FakeNode, selector: string): FakeNode => {
      const found = node.querySelector(selector);
      if (!found) throw new Error(`Missing node matching ${selector}`);
      return found;
    };
    const nextPost = () => {
      const entry = pendingPosts.shift();
      if (!entry) throw new Error('Expected a pending POST request');
      return entry;
    };
    const nextPoll = () => {
      const entry = pendingStatusPolls.shift();
      if (!entry) throw new Error('Expected a pending status poll');
      return entry;
    };

    new Script(dashboardJs).runInContext(context);
    await vi.waitFor(() => expect(pollCallback).toBeDefined());
    await vi.waitFor(() => expect(root.children).toHaveLength(2));

    const rayCard = root.children[0];
    const brightnessInput = mustQuery(rayCard, '[data-card-brightness]');
    const brightnessOutput = mustQuery(rayCard, '[data-card-brightness-output]');
    expect(brightnessInput.value).toBe('20');

    // Re-rendering status reuses the exact same card and slider DOM nodes.
    new Script('renderStatus()').runInContext(context);
    expect(root.children[0]).toBe(rayCard);
    expect(root.children[0].querySelector('[data-card-brightness]')).toBe(brightnessInput);

    // Start dragging brightness: 20 -> 40 (live preview fires) -> 60 -> 80 -> release.
    brightnessInput.onpointerdown?.();
    brightnessInput.value = '40';
    brightnessInput.oninput?.();
    expect(pendingPosts).toHaveLength(0);
    expect(brightnessOutput.getAttribute('data-syncing')).toBe('true');

    // Background interval skips /dashboard/status while a slider is active.
    const pollsBeforeDrag = fetch.mock.calls.filter(([r]) => r === '/dashboard/status').length;
    pollCallback?.();
    expect(fetch.mock.calls.filter(([r]) => r === '/dashboard/status')).toHaveLength(pollsBeforeDrag);

    // After debounce (140ms), exactly one live preview POST fires for 40.
    advanceTimers(150);
    expect(pendingPosts).toHaveLength(1);
    expect(pendingPosts[0]).toMatchObject({ route: '/lights/ray/brightness', body: { value: 40 } });

    // While 40 is in flight, drag through 60 to 80 and release. No second concurrent POST is sent!
    brightnessInput.value = '60';
    brightnessInput.oninput?.();
    advanceTimers(200);
    brightnessInput.value = '80';
    brightnessInput.oninput?.();
    fakeWindow.emit('pointerup');
    brightnessInput.onchange?.();
    expect(pendingPosts).toHaveLength(1);
    expect(brightnessInput.value).toBe('80');

    // When the 40 POST completes, slider must NOT snap back to 40; it drops 60 and sends 80 next.
    nextPost().resolve({
      sleep: false,
      intensity: 400,
      mode: 'cct',
      cct: 4000,
      gm: 0,
      observedAt: '2026-12-09T01:00:01.000Z',
    });
    await vi.waitFor(() => expect(pendingPosts).toHaveLength(1));
    expect(pendingPosts[0]).toMatchObject({ route: '/lights/ray/brightness', body: { value: 80 } });
    expect(brightnessInput.value).toBe('80');
    expect(brightnessOutput.getAttribute('data-syncing')).toBe('true');
    // Slider writes do not trigger full /dashboard/status readbacks.
    expect(fetch.mock.calls.filter(([r]) => r === '/dashboard/status')).toHaveLength(pollsBeforeDrag);

    // Complete 80 POST: slider settles at 80 and clears syncing indicator.
    nextPost().resolve({
      sleep: false,
      intensity: 800,
      mode: 'cct',
      cct: 4000,
      gm: 0,
      observedAt: '2026-12-09T01:00:02.000Z',
    });
    await vi.waitFor(() => expect(brightnessOutput.getAttribute('data-syncing')).toBeNull());
    expect(brightnessInput.value).toBe('80');

    // No duplicate POST if live preview already sent the release value.
    brightnessInput.onpointerdown?.();
    brightnessInput.value = '55';
    brightnessInput.oninput?.();
    advanceTimers(150);
    expect(pendingPosts).toHaveLength(1);
    nextPost().resolve({
      sleep: false,
      intensity: 550,
      mode: 'cct',
      cct: 4000,
      gm: 0,
      observedAt: '2026-12-09T01:00:03.000Z',
    });
    await vi.waitFor(() =>
      expect(new Script("sliderChannel('ray','brightness').inFlight").runInContext(context)).toBe(false)
    );
    fakeWindow.emit('pointerup');
    brightnessInput.onchange?.();
    expect(pendingPosts).toHaveLength(0);

    // Stale in-flight /dashboard/status poll never reverts a newer slider write.
    new Script('refreshStatus()').runInContext(context);
    await vi.waitFor(() => expect(pendingStatusPolls).toHaveLength(1));
    brightnessInput.value = '90';
    brightnessInput.onchange?.();
    await vi.waitFor(() => expect(pendingPosts).toHaveLength(1));
    nextPost().resolve({
      sleep: false,
      intensity: 900,
      mode: 'cct',
      cct: 4000,
      gm: 0,
      observedAt: '2026-12-09T01:00:05.000Z',
    });
    await vi.waitFor(() => expect(brightnessOutput.getAttribute('data-syncing')).toBeNull());
    // Now the older /dashboard/status poll resolves with stale ray=20% and updated desk=50%.
    nextPoll()({
      ...structuredClone(initialStatus),
      lighting: {
        ray: { sleep: false, intensity: 200, mode: 'cct', cct: 4000, gm: 0, observedAt: '2026-12-09T01:00:00.000Z' },
        desk: { sleep: false, intensity: 500, mode: 'cct', cct: 4000, observedAt: '2026-12-09T01:00:04.000Z' },
      },
    });
    await vi.waitFor(() => expect(new Script('statusRefreshing').runInContext(context)).toBe(false));
    expect(brightnessInput.value).toBe('90');
    expect(mustQuery(root.children[1], '[data-card-brightness]').value).toBe('50');

    // Circadian follow checkbox reflects overrides and toggles cleanly per light.
    const rayFollow = mustQuery(rayCard, '[data-card-circadian-follow]');
    const rayFollowLabel = mustQuery(rayCard, '[data-card-circadian-label]');
    const deskFollow = mustQuery(root.children[1], '[data-card-circadian-follow]');
    const deskFollowLabel = mustQuery(root.children[1], '[data-card-circadian-label]');
    // Desk had a 12-minute override from /overrides; ray was just manually adjusted (30m hold).
    expect(deskFollow.checked).toBe(false);
    expect(deskFollowLabel.textContent).toContain('paused 12m');
    expect(rayFollow.checked).toBe(false);
    expect(rayFollowLabel.textContent).toContain('paused 30m');

    // Checking ray's box clears its override (minutes: 0) AND immediately applies the circadian target.
    new Script(
      'circadian={settings:{enabled:true,extendCctBelowNative:true,extendCctAboveNative:false,circadianMaxByLight:{ray:100}},current:{cct:1000,intensity:8}}'
    ).runInContext(context);
    rayFollow.checked = true;
    await rayFollow.onchange?.();
    expect(overrideCalls.at(-1)).toEqual({ targets: ['ray'], minutes: 0 });
    expect(autoCctCalls).toEqual([{ route: '/lights/ray/auto-cct', body: { kelvin: 1000, brightness: 8 } }]);
    expect(brightnessInput.value).toBe('8');
    expect(mustQuery(rayCard, '[data-card-kelvin]').value).toBe('1000');
    expect(rayFollow.checked).toBe(true);
    expect(rayFollowLabel.textContent).toBe('Circadian');

    // Unchecking ray's box pauses circadian with no expiry (minutes: 'never').
    rayFollow.checked = false;
    await rayFollow.onchange?.();
    expect(overrideCalls.at(-1)).toEqual({ targets: ['ray'], minutes: 'never' });
    expect(rayFollow.checked).toBe(false);
    expect(rayFollowLabel.textContent).toContain('paused (no expiry)');

    // Partial readback (1 of 2 lights answering) keeps the answering light controllable
    // and marks only the silent light offline.
    new Script('refreshStatus()').runInContext(context);
    await vi.waitFor(() => expect(pendingStatusPolls).toHaveLength(1));
    nextPoll()({
      version: 1,
      updatedAt: '2026-12-09T01:05:00.000Z',
      connected: true,
      lighting: {
        ray: { sleep: false, intensity: 400, mode: 'cct', cct: 4000, gm: 0, observedAt: '2026-12-09T01:05:00.000Z' },
      },
      fans: {},
      simulatedCct: { ray: null, desk: null },
      estimatedLux: { ray: 2600, desk: null },
    });
    await vi.waitFor(() => expect(new Script('statusRefreshing').runInContext(context)).toBe(false));
    expect(mustQuery(rayCard, '[data-card-power]').disabled).toBe(false);
    expect(mustQuery(rayCard, '[data-card-brightness]').disabled).toBe(false);
    expect(mustQuery(rayCard, '[data-card-kelvin]').disabled).toBe(false);
    const deskCard = root.children[1];
    expect(mustQuery(deskCard, '[data-card-summary]').textContent).toBe('Offline — no response');
    expect(mustQuery(deskCard, '[data-card-power]').disabled).toBe(true);
    expect(mustQuery(deskCard, '[data-card-brightness]').disabled).toBe(true);
    expect(mustQuery(deskCard, '[data-card-kelvin]').disabled).toBe(true);
    expect(new Script('$("connection").textContent').runInContext(context)).toBe('Connected (1/2 lights)');
  });

  it('uses SSE-aware 60s reconcile, suspends polling and SSE after 5s hidden, falls back on SSE drop, and bounds fleet actions', async () => {
    type MiniNode = {
      tag: string;
      value: string;
      checked: boolean;
      min: string;
      max: string;
      step: string;
      disabled: boolean;
      hidden: boolean;
      textContent: string;
      className: string;
      innerHTML: string;
      dataset: Record<string, string>;
      children: MiniNode[];
      options: { value: string }[];
      attrs: Map<string, string>;
      style: { setProperty: () => void; background?: string };
      classList: { add: () => void; remove: () => void };
      setAttribute: (k: string, v: string) => void;
      getAttribute: (k: string) => string | null;
      removeAttribute: (k: string) => void;
      hasAttribute: (k: string) => boolean;
      append: (...nodes: MiniNode[]) => void;
      addEventListener: () => void;
      focus: () => void;
      querySelector: (sel: string) => MiniNode | null;
      querySelectorAll: (sel: string) => MiniNode[];
      onclick?: () => unknown;
      onchange?: () => unknown;
    };

    const makeNode = (tag = 'div', attrs: Record<string, string> = {}): MiniNode => {
      const attrMap = new Map(Object.entries(attrs));
      const node: MiniNode = {
        tag,
        value: attrs.value ?? '',
        checked: false,
        min: attrs.min ?? '0',
        max: attrs.max ?? '100',
        step: attrs.step ?? '1',
        disabled: false,
        hidden: false,
        textContent: '',
        className: '',
        innerHTML: '',
        dataset: {},
        children: [],
        options: [],
        attrs: attrMap,
        style: { setProperty: () => undefined },
        classList: { add: () => undefined, remove: () => undefined },
        setAttribute: (k, v) => {
          attrMap.set(k, String(v));
        },
        getAttribute: (k) => attrMap.get(k) ?? null,
        removeAttribute: (k) => {
          attrMap.delete(k);
        },
        hasAttribute: (k) => attrMap.has(k),
        append: (...nodes) => {
          node.children.push(...nodes);
        },
        addEventListener: () => undefined,
        focus: () => undefined,
        querySelector: (sel) => node.querySelectorAll(sel)[0] ?? null,
        querySelectorAll: (sel) => {
          const match = (c: MiniNode): boolean =>
            sel.split(',').some((p) => {
              const t = p.trim();
              if (t.startsWith('[') && t.endsWith(']')) return c.hasAttribute(t.slice(1, -1));
              if (t === '.card-controls') return c.className === 'card-controls';
              if (t === 'p.on' || t === 'p.off') return c.tag === 'p' && c.className === t.slice(2);
              return c.tag === t;
            });
          const out: MiniNode[] = [];
          const walk = (p: MiniNode) => {
            for (const c of p.children) {
              if (match(c)) out.push(c);
              walk(c);
            }
          };
          walk(node);
          return out;
        },
      };
      return node;
    };

    const makeHarness = (
      lightCount: number,
      features: Record<string, boolean> = {},
      options: { circadianMaxByLight?: Record<string, number> } = {}
    ) => {
      const elements = new Map<string, MiniNode>();
      const getElement = (id: string) => {
        let el = elements.get(id);
        if (!el) {
          el = makeNode('div');
          if (id === 'kelvin') el.value = '4000';
          if (id === 'automatic-brightness') el.value = '50';
          if (id === 'gm') el.value = '0';
          if (id === 'brightness') el.value = '50';
          elements.set(id, el);
        }
        return el;
      };
      const root = getElement('fixture-cards');
      Object.defineProperty(root, 'textContent', {
        get: () => '',
        set: (v: string) => {
          if (v === '') root.children.length = 0;
        },
      });
      const createElement = (tag: string) => {
        const node = makeNode(tag);
        if (tag === 'article') {
          Object.defineProperty(node, 'innerHTML', {
            get: () => '',
            set: () => {
              const controls = makeNode('div');
              controls.className = 'card-controls';
              controls.append(
                makeNode('input', { 'data-card-brightness': '', min: '0', max: '100', step: '1', value: '0' }),
                makeNode('output', { 'data-card-brightness-output': '' }),
                makeNode('input', { 'data-card-lux-target': '', min: '0', max: '1', step: '1', value: '0' }),
                makeNode('output', { 'data-card-lux-output': '' }),
                makeNode('input', { 'data-card-kelvin': '', min: '2500', max: '7500', step: '100', value: '3200' }),
                makeNode('output', { 'data-card-kelvin-output': '' })
              );
              const wrap = makeNode('label', { 'data-card-circadian-wrap': '' });
              wrap.append(
                makeNode('input', { 'data-card-circadian-follow': '' }),
                makeNode('span', { 'data-card-circadian-label': '' })
              );
              const metrics = makeNode('p', { 'data-card-metrics': '' });
              metrics.append(makeNode('strong', { 'data-card-lux': '' }), makeNode('span', { 'data-card-fan': '' }));
              node.children = [
                makeNode('h3', { 'data-card-name': '' }),
                makeNode('p', { 'data-card-meta': '' }),
                makeNode('button', { 'data-card-power': '' }),
                makeNode('p', { 'data-card-summary': '' }),
                metrics,
                wrap,
                controls,
              ];
            },
          });
        }
        return node;
      };

      const lights = Array.from({ length: lightCount }, (_, i) => ({
        key: `l${i + 1}`,
        name: `Light ${i + 1}`,
        model: i % 2 === 0 ? 'ray-120c' : '200x-s',
        capabilities: {
          cct_min: i % 2 === 0 ? 2300 : 2700,
          cct_max: i % 2 === 0 ? 10000 : 6500,
          cct_step: 100,
          hsi_support: i % 2 === 0,
          gm_support: i % 2 === 0,
          effects: ['fire'],
        },
        luxCalibration: { 2300: 4770, 5600: 6520 },
      }));
      const lighting: Record<string, Record<string, unknown>> = Object.fromEntries(
        lights.map((l) => [
          l.key,
          { sleep: false, intensity: 400, mode: 'cct', cct: 4000, gm: 0, observedAt: '2026-12-27T12:00:00.000Z' },
        ])
      );
      const overrides = Object.fromEntries(lights.map((l) => [l.key, 0]));
      const circadianPayload = {
        generatedAt: '2026-12-27T12:00:00.000Z',
        service: { healthy: true, active: true, curve: 'cie-daylight', lastTarget: { cct: 5000, intensity: 25 } },
        current: { cct: 5000, intensity: 25, curve: 'cie-daylight', weatherActive: false },
        settings: {
          enabled: true,
          curve: 'cie-daylight',
          weather: false,
          intervalSeconds: 60,
          cctMin: 2000,
          cctMax: 6500,
          extendCctBelowNative: true,
          extendCctAboveNative: true,
          intensityMin: 5,
          intensityMax: 25,
          manualOverrideMinutes: 30,
          circadianMaxByLight: options.circadianMaxByLight ?? {},
        },
        schedule: { intensityLimit: 25, points: [] },
      };

      let now = 1_000_000;
      let nextId = 1;
      const timeouts = new Map<number, { id: number; at: number; fn: () => void }>();
      const intervals = new Map<number, { id: number; period: number; nextAt: number; fn: () => void }>();

      class FakeDate extends Date {
        constructor(...args: [] | [string | number | Date]) {
          super(args.length ? (args[0] as string | number | Date) : now);
        }
        static override now() {
          return now;
        }
      }

      const sseInstances: Array<{
        closed: boolean;
        onopen?: () => void;
        onerror?: () => void;
        close: () => void;
        emit: (type: string, data: unknown) => void;
      }> = [];
      class FakeEventSource {
        closed = false;
        onopen?: () => void;
        onerror?: () => void;
        private listeners = new Map<string, Array<(e: { data: string }) => void>>();
        constructor(public url: string) {
          sseInstances.push(this);
        }
        addEventListener(type: string, fn: (e: { data: string }) => void) {
          const list = this.listeners.get(type) ?? [];
          list.push(fn);
          this.listeners.set(type, list);
        }
        close() {
          this.closed = true;
        }
        emit(type: string, data: unknown) {
          if (this.closed) return;
          for (const fn of this.listeners.get(type) ?? []) fn({ data: JSON.stringify(data) });
        }
      }

      const tabs = ['lights', 'circadian', 'controls', 'settings'].map((name) => {
        const t = makeNode('button');
        t.dataset = { tab: name };
        return t;
      });
      const docListeners = new Map<string, Array<() => void>>();
      const doc = {
        hidden: false,
        body: {},
        documentElement: { dataset: { view: 'lights' } },
        title: '',
        activeElement: null,
        getElementById: getElement,
        querySelectorAll: (sel: string) => (sel === '[data-tab]' ? tabs : []),
        createElement,
        addEventListener: (type: string, fn: () => void) => {
          const list = docListeners.get(type) ?? [];
          list.push(fn);
          docListeners.set(type, list);
        },
      };

      const routes: string[] = [];
      const requests: Array<{ route: string; method?: string; body?: unknown }> = [];
      let inFlight = 0;
      let peakInFlight = 0;
      let deferred: Array<() => void> | null = null;

      const fetch = vi.fn(async (route: string, init?: { method?: string; body?: string }) => {
        const base = route.split('?')[0];
        const parsedBody = init?.body ? (JSON.parse(init.body) as unknown) : undefined;
        routes.push(base);
        requests.push({ route: base, method: init?.method, body: parsedBody });
        inFlight++;
        if (inFlight > peakInFlight) peakInFlight = inFlight;
        const finish = () => {
          inFlight--;
          let body: unknown = { ok: true, result: {} };
          if (base === '/dashboard/auth') body = { ok: true, result: { authRequired: false, authenticated: true } };
          else if (base === '/dashboard/settings')
            body = {
              ok: true,
              result: {
                title: 'Studio',
                font: 'system',
                refreshSeconds: 10,
                defaultTransitionSeconds: 2,
                fixtureOrder: lights.map((l) => l.key),
                fixtureLabels: {},
              },
            };
          else if (base === '/health') body = { ok: true, connected: true, features, lights, groups: [] };
          else if (base === '/dashboard/status-cache' || base === '/dashboard/status')
            body = {
              ok: true,
              result: {
                version: 1,
                updatedAt: '2026-12-27T12:00:00.000Z',
                connected: true,
                lighting,
                fans: {},
                simulatedCct: {},
                estimatedLux: {},
              },
            };
          else if (base === '/dashboard/circadian') body = { ok: true, result: circadianPayload };
          else if (base === '/overrides') body = { ok: true, result: overrides };
          else if (base === '/auto-cct') {
            const targetList =
              (parsedBody as { targets?: Array<{ key: string; kelvin: number; brightness?: number }> } | undefined)
                ?.targets ?? [];
            const results: Record<string, unknown> = {};
            for (const target of targetList) {
              if (target.key === 'l2') {
                results[target.key] = { error: 'Fixture timeout' };
              } else if (target.key === 'l3') {
                results[target.key] = { skipped: true, reason: 'manual-override' };
              } else {
                const isHsi = target.key === 'l1';
                const nextState = isHsi
                  ? {
                      sleep: false,
                      intensity: Math.round((target.brightness ?? 25) * 10),
                      mode: 'hsi',
                      hue: 20,
                      sat: 90,
                      observedAt: '2026-12-27T12:01:00.000Z',
                    }
                  : {
                      sleep: false,
                      intensity: Math.round((target.brightness ?? 25) * 10),
                      mode: 'cct',
                      cct: target.kelvin,
                      observedAt: '2026-12-27T12:01:00.000Z',
                    };
                lighting[target.key] = nextState;
                results[target.key] = {
                  skipped: false,
                  strategy: isHsi ? 'hsi' : 'cct',
                  state: nextState,
                };
              }
            }
            body = { ok: true, verified: true, result: { results } };
          } else if (base.endsWith('/auto-cct'))
            body = {
              ok: true,
              verified: true,
              result: {
                skipped: false,
                strategy: 'cct',
                state: { sleep: false, intensity: 400, mode: 'cct', cct: 4000, observedAt: '2026-12-27T12:00:00.000Z' },
              },
            };
          return { ok: true, status: 200, json: async () => body };
        };
        if (deferred && (base.startsWith('/lights/') || base === '/auto-cct')) {
          return new Promise((resolve) => {
            deferred?.push(() => resolve(finish()));
          });
        }
        return finish();
      });

      const context = createContext({
        document: doc,
        window: { addEventListener: () => undefined },
        location: { hash: '#lights' },
        history: { replaceState: () => undefined },
        localStorage: { getItem: () => null, setItem: () => undefined },
        URLSearchParams,
        EventSource: FakeEventSource,
        fetch,
        AbortSignal,
        Date: FakeDate,
        setTimeout: (fn: () => void, ms: number) => {
          const id = nextId++;
          timeouts.set(id, { id, at: now + Math.max(0, ms || 0), fn });
          return id;
        },
        clearTimeout: (id: number) => timeouts.delete(id),
        setInterval: (fn: () => void, ms: number) => {
          const id = nextId++;
          const period = Math.max(1, ms || 1);
          intervals.set(id, { id, period, nextAt: now + period, fn });
          return id;
        },
        clearInterval: (id: number) => intervals.delete(id),
        console,
      });

      const flush = async () => {
        for (let i = 0; i < 6; i++) await new Promise((r) => setImmediate(r));
      };
      const advance = async (ms: number) => {
        const target = now + ms;
        for (;;) {
          let nextAt = Number.POSITIVE_INFINITY;
          let kind: 't' | 'i' | null = null;
          let chosenId = -1;
          for (const t of timeouts.values()) {
            if (t.at <= target && t.at < nextAt) {
              nextAt = t.at;
              kind = 't';
              chosenId = t.id;
            }
          }
          for (const iv of intervals.values()) {
            if (iv.nextAt <= target && iv.nextAt < nextAt) {
              nextAt = iv.nextAt;
              kind = 'i';
              chosenId = iv.id;
            }
          }
          if (!kind) break;
          now = nextAt;
          if (kind === 't') {
            const entry = timeouts.get(chosenId);
            timeouts.delete(chosenId);
            entry?.fn();
          } else {
            const entry = intervals.get(chosenId);
            if (entry) {
              entry.nextAt += entry.period;
              entry.fn();
            }
          }
          await flush();
        }
        now = target;
      };
      const setHidden = async (hidden: boolean) => {
        doc.hidden = hidden;
        for (const fn of docListeners.get('visibilitychange') ?? []) fn();
        await flush();
      };

      return {
        boot: async () => {
          new Script(dashboardJs).runInContext(context);
          await flush();
          sseInstances.at(-1)?.onopen?.();
          await flush();
        },
        tabs,
        doc,
        sseInstances,
        routes,
        requests,
        getElement,
        advance,
        flush,
        setHidden,
        resetMetrics: () => {
          routes.length = 0;
          requests.length = 0;
          inFlight = 0;
          peakInFlight = 0;
        },
        getPeakInFlight: () => peakInFlight,
        setDeferred: (arr: Array<() => void> | null) => {
          deferred = arr;
        },
        run: <T = unknown>(code: string): T => new Script(code).runInContext(context) as T,
      };
    };

    // 1. Visible + SSE connected: 60s reconcile on lights tab (only /health), immediate circadian refresh on tab switch
    const h = makeHarness(4);
    await h.boot();
    h.resetMetrics();
    await h.advance(60_000);
    expect(h.routes).toEqual(['/health']);

    // Switch to circadian tab -> immediately refreshes /dashboard/circadian and polls both on 60s reconcile
    h.resetMetrics();
    h.tabs[1].onclick?.();
    await h.flush();
    expect(h.routes).toContain('/dashboard/circadian');
    h.resetMetrics();
    await h.advance(60_000);
    expect(h.routes).toEqual(['/health', '/dashboard/circadian']);
    h.tabs[0].onclick?.();
    await h.flush();

    // 2. Hidden < 5s cancels grace timer and keeps SSE open
    h.resetMetrics();
    await h.setHidden(true);
    await h.advance(2_000);
    expect(h.sseInstances.filter((s) => !s.closed)).toHaveLength(1);
    await h.setHidden(false);
    expect(h.sseInstances).toHaveLength(1);
    expect(h.sseInstances[0].closed).toBe(false);

    // 3. Hidden > 5s closes SSE and makes 0 HTTP requests for an hour; resume reconnects and refreshes
    await h.setHidden(true);
    await h.advance(5_100);
    expect(h.sseInstances.filter((s) => !s.closed)).toHaveLength(0);
    h.resetMetrics();
    await h.advance(3_600_000);
    expect(h.routes).toEqual([]);
    await h.setHidden(false);
    expect(h.sseInstances.filter((s) => !s.closed)).toHaveLength(1);
    expect(h.routes).toContain('/health');
    expect(h.routes).toContain('/dashboard/status');
    expect(h.routes).toContain('/overrides');
    h.sseInstances.at(-1)?.onopen?.();
    await h.flush();

    // 4. SSE drops while visible -> immediate 10s fallback polling; reconnect restores 60s reconcile
    h.sseInstances.at(-1)?.onerror?.();
    await h.flush();
    h.resetMetrics();
    await h.advance(30_000);
    expect(h.routes.filter((r) => r === '/dashboard/status')).toHaveLength(3);
    h.sseInstances.at(-1)?.onopen?.();
    await h.flush();
    h.resetMetrics();
    await h.advance(60_000);
    expect(h.routes).toEqual(['/health']);

    // 5. Huge fleet (N=20) legacy daemon: #automatic-cct, #product-info, #resume stay bounded <= 6
    const runBounded = async (harness: ReturnType<typeof makeHarness>, btnId: string) => {
      harness.resetMetrics();
      const pending: Array<() => void> = [];
      harness.setDeferred(pending);
      const done = harness.getElement(btnId).onclick?.() as Promise<unknown>;
      await harness.flush();
      while (pending.length) {
        for (const fn of pending.splice(0, pending.length)) fn();
        await harness.flush();
      }
      await done;
      harness.setDeferred(null);
      return { peak: harness.getPeakInFlight(), routes: [...harness.routes], requests: [...harness.requests] };
    };

    const legacyFleet = makeHarness(20, {});
    await legacyFleet.boot();
    const autoCctLegacy = await runBounded(legacyFleet, 'automatic-cct');
    expect(autoCctLegacy.peak).toBeLessThanOrEqual(6);
    expect(autoCctLegacy.routes.filter((r) => r.endsWith('/auto-cct'))).toHaveLength(20);
    const infoLegacy = await runBounded(legacyFleet, 'product-info');
    expect(infoLegacy.peak).toBeLessThanOrEqual(6);
    expect(infoLegacy.routes.filter((r) => r.endsWith('/info'))).toHaveLength(20);
    const resumeLegacy = await runBounded(legacyFleet, 'resume');
    expect(resumeLegacy.peak).toBeLessThanOrEqual(6);
    expect(resumeLegacy.routes.filter((r) => r.endsWith('/auto-cct'))).toHaveLength(20);

    // 6. Batch-capable daemon (features.automaticCctBatch = true): #automatic-cct and #resume send 1 POST /auto-cct
    // matching PR 12's strict `{ targets: [{ key, kelvin, brightness, gm? }] }` schema for mixed GM + non-GM
    // and heterogeneous circadianMaxByLight fleets.
    const batchFleet = makeHarness(
      20,
      { automaticCctBatch: true },
      { circadianMaxByLight: { l1: 10, l2: 15, l4: 20 } }
    );
    await batchFleet.boot();
    const autoCctBatch = await runBounded(batchFleet, 'automatic-cct');
    expect(autoCctBatch.peak).toBe(1);
    expect(autoCctBatch.routes.filter((r) => r === '/auto-cct')).toHaveLength(1);
    expect(autoCctBatch.routes.filter((r) => r.startsWith('/lights/') && r.endsWith('/auto-cct'))).toHaveLength(0);
    const autoCctReq = autoCctBatch.requests.find((r) => r.route === '/auto-cct');
    expect(autoCctReq?.body).toEqual({
      targets: Array.from({ length: 20 }, (_, i) => ({
        key: `l${i + 1}`,
        kelvin: 4000,
        brightness: 50,
        ...(i % 2 === 0 ? { gm: 0 } : {}),
      })),
    });
    const autoTargets = (autoCctReq?.body as { targets: Array<Record<string, unknown>> }).targets;
    expect('gm' in autoTargets[0]).toBe(true);
    expect('gm' in autoTargets[1]).toBe(false);

    const resumeBatch = await runBounded(batchFleet, 'resume');
    expect(resumeBatch.peak).toBe(1);
    expect(resumeBatch.routes.filter((r) => r === '/auto-cct')).toHaveLength(1);
    expect(resumeBatch.routes.filter((r) => r.startsWith('/lights/') && r.endsWith('/auto-cct'))).toHaveLength(0);
    const resumeReq = resumeBatch.requests.find((r) => r.route === '/auto-cct');
    expect(resumeReq?.body).toEqual({
      targets: Array.from({ length: 20 }, (_, i) => {
        const key = `l${i + 1}`;
        const cap = key === 'l1' ? 10 : key === 'l2' ? 15 : key === 'l4' ? 20 : 25;
        return { key, kelvin: 5000, brightness: cap };
      }),
    });
    // Per-target results: l1 updated to 10% with simulated 5000K, l2 error logged, l3 skipped (unchanged at 40%).
    expect(batchFleet.getElement('fixture-cards').children[0].querySelector('[data-card-brightness]')?.value).toBe(
      '10'
    );
    expect(batchFleet.run<number | undefined>('simulatedKelvin.l1')).toBe(5000);
    expect(batchFleet.getElement('fixture-cards').children[2].querySelector('[data-card-brightness]')?.value).toBe(
      '40'
    );
    expect(batchFleet.getElement('log').textContent).toContain('ERROR: Apply circadian to Light 2');
    expect(batchFleet.getElement('log').textContent).toContain('Fixture timeout');
  });

  it('bounds #log entries and defers DOM writes while collapsed until activity opens', () => {
    let textWrites = 0;
    let logText = 'Ready.';
    const listeners = new Map<string, Array<() => void>>();
    const activity = {
      open: false,
      addEventListener: (event: string, fn: () => void) => {
        const list = listeners.get(event) ?? [];
        list.push(fn);
        listeners.set(event, list);
      },
      emit: (event: string) => {
        for (const fn of listeners.get(event) ?? []) fn();
      },
    };
    const elements = new Map<string, Record<string, unknown>>([['activity', activity]]);
    const getElement = (id: string) => {
      let node = elements.get(id);
      if (!node) {
        node = {
          value: '',
          innerHTML: '',
          style: {},
          children: [],
          options: [],
          dataset: {},
          setAttribute: vi.fn(),
          getAttribute: () => null,
        };
        if (id === 'log') {
          Object.defineProperty(node, 'textContent', {
            get: () => logText,
            set: (v: string) => {
              textWrites++;
              logText = v;
            },
          });
        } else {
          node.textContent = '';
        }
        elements.set(id, node);
      }
      return node;
    };
    const context = createContext({
      document: { getElementById: getElement, querySelectorAll: () => [], documentElement: { dataset: {} } },
      fetch: async () => ({ ok: true, json: async () => ({ ok: true, result: {} }) }),
      AbortSignal,
      setInterval: () => 1,
      setTimeout: () => 1,
      clearTimeout: () => undefined,
      console,
    });
    new Script(dashboardJs).runInContext(context);
    textWrites = 0;
    logText = 'Ready.';

    // Collapsed: logging updates #activity-latest but performs ZERO DOM writes to #log.
    context.__huge = { big: 'x'.repeat(50_000) };
    new Script('log("Huge response", __huge);').runInContext(context);
    expect(textWrites).toBe(0);
    expect(logText).toBe('Ready.');
    expect(String(getElement('activity-latest').textContent)).toContain('Huge response');

    // Opening <details id="activity"> and firing toggle flushes the truncated entry immediately.
    activity.open = true;
    activity.emit('toggle');
    expect(textWrites).toBe(1);
    expect(logText).toContain('… (truncated,');
    expect(logText.length).toBeLessThan(17_000);

    // Total ring buffer stays bounded at <= 200 entries and <= 256 KB.
    new Script('for (let i = 0; i < 250; i++) log("Item " + i, { payload: "y".repeat(2000) });').runInContext(context);
    expect(new Script('logCount').runInContext(context)).toBeLessThanOrEqual(200);
    expect(logText.length).toBeLessThanOrEqual(256 * 1024 + 512);
    expect(logText).toContain('Item 249');
    expect(logText).not.toContain('Item 0\n');

    // Clear resets buffer and DOM text.
    (getElement('clear-log').onclick as () => void)();
    expect(logText).toBe('');
    expect(new Script('logCount').runInContext(context)).toBe(0);
  });

  it('flushes #log immediately when #activity is absent in minimal/headless DOMs', () => {
    let textWrites = 0;
    let logText = '';
    const elements = new Map<string, Record<string, unknown>>();
    const getElement = (id: string) => {
      if (id === 'activity') return null;
      let node = elements.get(id);
      if (!node) {
        node = {
          value: '',
          innerHTML: '',
          style: {},
          children: [],
          options: [],
          dataset: {},
          setAttribute: vi.fn(),
          getAttribute: () => null,
        };
        if (id === 'log') {
          Object.defineProperty(node, 'textContent', {
            get: () => logText,
            set: (v: string) => {
              textWrites++;
              logText = v;
            },
          });
        } else {
          node.textContent = '';
        }
        elements.set(id, node);
      }
      return node;
    };
    const context = createContext({
      document: { getElementById: getElement, querySelectorAll: () => [], documentElement: { dataset: {} } },
      fetch: async () => ({ ok: true, json: async () => ({ ok: true, result: {} }) }),
      AbortSignal,
      setInterval: () => 1,
      setTimeout: () => 1,
      clearTimeout: () => undefined,
      console,
    });
    new Script(dashboardJs).runInContext(context);
    textWrites = 0;
    logText = '';

    new Script('log("Headless action", { ok: true });').runInContext(context);
    expect(textWrites).toBe(1);
    expect(logText).toContain('Headless action');
    expect(new Script('logDirty').runInContext(context)).toBe(false);
  });

  it('toggles selection chip aria-pressed in place and batches multi-light preset recall with legacy fallback', async () => {
    let innerHtmlSets = 0;
    const makeBtn = () => {
      const attrs = new Map<string, string>();
      return {
        type: '',
        disabled: false,
        textContent: '',
        dataset: {} as Record<string, string>,
        setAttribute: (k: string, v: string) => attrs.set(k, v),
        getAttribute: (k: string) => attrs.get(k) ?? null,
      };
    };
    const selectionChildren: ReturnType<typeof makeBtn>[] = [];
    const elements = new Map<string, Record<string, unknown>>();
    const getElement = (id: string) => {
      let el = elements.get(id);
      if (!el) {
        el = {
          value: id === 'collection' ? 'presets' : id === 'saved-key' ? 'warm' : '',
          textContent: '',
          style: {},
          children: id === 'selection' ? selectionChildren : [],
          options: [],
          dataset: {},
          setAttribute: vi.fn(),
          getAttribute: () => null,
          replaceChildren: (...nodes: ReturnType<typeof makeBtn>[]) => {
            selectionChildren.length = 0;
            selectionChildren.push(...nodes);
          },
          append: (...nodes: ReturnType<typeof makeBtn>[]) => selectionChildren.push(...nodes),
        };
        if (id === 'selection') {
          let html = '';
          Object.defineProperty(el, 'innerHTML', {
            get: () => html,
            set: (v: string) => {
              innerHtmlSets++;
              html = v;
            },
          });
        } else {
          el.innerHTML = '';
        }
        elements.set(id, el);
      }
      return el;
    };
    const recallRequests: Array<{ route: string; body: Record<string, unknown> }> = [];
    const fetch = vi.fn(async (route: string, init?: { method?: string; body?: string }) => {
      if (route.endsWith('/recall')) {
        recallRequests.push({ route, body: JSON.parse(init?.body ?? '{}') });
        return { ok: true, json: async () => ({ ok: true, result: {} }) };
      }
      if (route === '/dashboard/settings') {
        return {
          ok: true,
          json: async () => ({
            ok: true,
            result: {
              title: 'Studio',
              refreshSeconds: 10,
              defaultTransitionSeconds: 2,
              fixtureOrder: [],
              fixtureLabels: {},
            },
          }),
        };
      }
      if (route === '/health') {
        return {
          ok: true,
          json: async () => ({
            ok: true,
            connected: true,
            features: { presetBatchRecall: true },
            lights: [
              {
                key: 'a',
                name: 'A',
                model: '150c',
                capabilities: { cct_min: 2500, cct_max: 7500, cct_step: 100, hsi_support: true, effects: [] },
              },
              {
                key: 'b',
                name: 'B',
                model: '150c',
                capabilities: { cct_min: 2500, cct_max: 7500, cct_step: 100, hsi_support: true, effects: [] },
              },
              {
                key: 'c',
                name: 'C',
                model: '150c',
                capabilities: { cct_min: 2500, cct_max: 7500, cct_step: 100, hsi_support: true, effects: [] },
              },
            ],
            groups: [],
          }),
        };
      }
      return {
        ok: true,
        json: async () => ({
          ok: true,
          result: { updatedAt: '2026-01-01T00:00:00.000Z', connected: true, lighting: {}, fans: {} },
        }),
      };
    });
    const context = createContext({
      document: {
        getElementById: getElement,
        querySelectorAll: () => [],
        createElement: () => makeBtn(),
        documentElement: { dataset: {} },
      },
      fetch,
      AbortSignal,
      setInterval: () => 1,
      setTimeout: () => 1,
      clearTimeout: () => undefined,
      console,
    });
    new Script(dashboardJs).runInContext(context);
    await vi.waitFor(() => expect(selectionChildren).toHaveLength(4));

    // In-place toggle reuses the exact same <button> instances with zero innerHTML writes.
    const originalButtons = [...selectionChildren];
    innerHtmlSets = 0;
    new Script('setSelection(new Set(["a", "b"]))').runInContext(context);
    expect(innerHtmlSets).toBe(0);
    expect(selectionChildren[0]).toBe(originalButtons[0]);
    expect(selectionChildren[1]).toBe(originalButtons[1]);
    expect(selectionChildren[0].getAttribute('aria-pressed')).toBe('false');
    expect(selectionChildren[1].getAttribute('aria-pressed')).toBe('true');
    expect(selectionChildren[2].getAttribute('aria-pressed')).toBe('true');
    expect(selectionChildren[3].getAttribute('aria-pressed')).toBe('false');

    // Batched multi-light preset recall sends ONE POST with { targets: ['a', 'b'], seconds: 2 }.
    getElement('saved-seconds').value = '2';
    await (getElement('saved-recall').onclick as () => Promise<void>)();
    expect(recallRequests).toEqual([
      { route: '/library/presets/warm/recall', body: { targets: ['a', 'b'], seconds: 2 } },
    ]);

    // Legacy fallback when features.presetBatchRecall is absent: sequential { target } calls.
    recallRequests.length = 0;
    new Script('health.features.presetBatchRecall = false').runInContext(context);
    await (getElement('saved-recall').onclick as () => Promise<void>)();
    expect(recallRequests).toEqual([
      { route: '/library/presets/warm/recall', body: { target: 'a', seconds: 2 } },
      { route: '/library/presets/warm/recall', body: { target: 'b', seconds: 2 } },
    ]);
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

  it('resolves built-in modifier presets and validates per-fixture lux config', () => {
    expect(fullOutputLux(modifierLuxFor('ray-120c', 'octa-dome-30'), 5600)).toBe(2378);
    expect(fullOutputLux(modifierLuxFor('200x-s', 'hyper-reflector'), 5600)).toBe(45400);
    expect(fullOutputLux(modifierLuxFor('150c', 'bare'), 5600)).toBe(5300);
    const parsed = ConfigSchema.parse({
      maxLuxByLight: { desk: { '2700': 5000, '5600': 7000 } },
      modifierByLight: { ray: 'octa-dome-30' },
    });
    expect(parsed.maxLuxByLight?.desk).toEqual({ '2700': 5000, '5600': 7000 });
    expect(parsed.modifierByLight?.ray).toBe('octa-dome-30');
  });
});

describe('dashboard rendering optimizations', () => {
  type DomStats = {
    innerHTMLWrites: number;
    textContentWrites: number;
    querySelectorCalls: number;
    querySelectorAllCalls: number;
    setAttributeCalls: number;
    removeAttributeCalls: number;
    styleWrites: number;
  };

  type TestNode = {
    tag: string;
    id: string;
    value: string;
    checked: boolean;
    min: string;
    max: string;
    step: string;
    disabled: boolean;
    hidden: boolean;
    tabIndex: number;
    className: string;
    dataset: Record<string, string>;
    innerHTML: string;
    textContent: string;
    children: TestNode[];
    options: { value: string; textContent: string }[];
    attrs: Map<string, string>;
    style: { setProperty: (name: string, value: string) => void; background?: string; left?: string; top?: string };
    setAttribute: (name: string, value: string) => void;
    getAttribute: (name: string) => string | null;
    removeAttribute: (name: string) => void;
    hasAttribute: (name: string) => boolean;
    append: (...nodes: TestNode[]) => void;
    focus: () => void;
    click: () => void;
    addEventListener: (type: string, fn: () => void) => void;
    querySelector: (selector: string) => TestNode | null;
    querySelectorAll: (selector: string) => TestNode[];
    onclick?: () => void;
  };

  function createDashboardVm(initialTab = 'lights') {
    const stats: DomStats = {
      innerHTMLWrites: 0,
      textContentWrites: 0,
      querySelectorCalls: 0,
      querySelectorAllCalls: 0,
      setAttributeCalls: 0,
      removeAttributeCalls: 0,
      styleWrites: 0,
    };
    const resetStats = () => {
      stats.innerHTMLWrites = 0;
      stats.textContentWrites = 0;
      stats.querySelectorCalls = 0;
      stats.querySelectorAllCalls = 0;
      stats.setAttributeCalls = 0;
      stats.removeAttributeCalls = 0;
      stats.styleWrites = 0;
    };

    const matchSelector = (candidate: TestNode, selector: string): boolean =>
      selector.split(',').some((part) => {
        const trimmed = part.trim();
        if (trimmed.startsWith('[') && trimmed.endsWith(']')) {
          const inner = trimmed.slice(1, -1);
          const eq = inner.indexOf('=');
          if (eq === -1) return candidate.hasAttribute(inner);
          const k = inner.slice(0, eq);
          const v = inner.slice(eq + 1).replace(/^"|"$/g, '');
          return candidate.getAttribute(k) === v;
        }
        if (trimmed === 'p.on' || trimmed === 'p.off') {
          return candidate.tag === 'p' && candidate.className === trimmed.slice(2);
        }
        if (trimmed.startsWith('.')) return candidate.className.split(/\s+/).includes(trimmed.slice(1));
        return candidate.tag === trimmed;
      });

    const queryWalk = (root: TestNode, selector: string, firstOnly: boolean): TestNode[] => {
      const out: TestNode[] = [];
      const visit = (parent: TestNode): boolean => {
        for (const child of parent.children) {
          if (matchSelector(child, selector)) {
            out.push(child);
            if (firstOnly) return true;
          }
          if (visit(child) && firstOnly) return true;
        }
        return false;
      };
      visit(root);
      return out;
    };

    const makeNode = (tag: string, attrs: Record<string, string> = {}): TestNode => {
      const attrMap = new Map(Object.entries(attrs));
      const dataset: Record<string, string> = {};
      for (const [k, v] of Object.entries(attrs)) {
        if (k.startsWith('data-')) {
          const camel = k.slice(5).replace(/-([a-z])/g, (_, c: string) => c.toUpperCase());
          dataset[camel] = v;
        }
      }
      let html = '';
      let text = '';
      let bg = '';
      const node: TestNode = {
        tag,
        id: attrs.id ?? '',
        value: attrs.value ?? '',
        checked: false,
        min: attrs.min ?? '',
        max: attrs.max ?? '',
        step: attrs.step ?? '',
        disabled: false,
        hidden: false,
        tabIndex: 0,
        className: attrs.class ?? '',
        dataset,
        children: [],
        options: [],
        attrs: attrMap,
        style: {
          setProperty: () => {
            stats.styleWrites++;
          },
          get background() {
            return bg;
          },
          set background(v: string | undefined) {
            stats.styleWrites++;
            bg = v ?? '';
          },
        },
        get innerHTML() {
          return html;
        },
        set innerHTML(val: string) {
          stats.innerHTMLWrites++;
          html = String(val);
          if (tag === 'article' && html.includes('data-card-brightness')) {
            const controls = makeNode('div', { class: 'card-controls' });
            controls.append(
              makeNode('input', { 'data-card-brightness': '', min: '0', max: '100', step: '1', value: '0' }),
              makeNode('output', { 'data-card-brightness-output': '' }),
              makeNode('input', { 'data-card-lux-target': '', min: '0', max: '1', step: '1', value: '0' }),
              makeNode('output', { 'data-card-lux-output': '' }),
              makeNode('input', { 'data-card-kelvin': '', min: '2500', max: '7500', step: '100', value: '3200' }),
              makeNode('output', { 'data-card-kelvin-output': '' })
            );
            const circadianWrap = makeNode('label', { 'data-card-circadian-wrap': '' });
            circadianWrap.append(
              makeNode('input', { 'data-card-circadian-follow': '' }),
              makeNode('span', { 'data-card-circadian-label': '' })
            );
            const metrics = makeNode('p', { 'data-card-metrics': '' });
            metrics.append(makeNode('strong', { 'data-card-lux': '' }), makeNode('span', { 'data-card-fan': '' }));
            const away = makeNode('div', { 'data-card-away': '' });
            away.append(
              makeNode('button', { 'data-card-reconnect': '' }),
              makeNode('button', { 'data-card-force-reconnect': '' })
            );
            const footer = makeNode('div', { 'data-card-footer': '' });
            footer.append(makeNode('button', { 'data-card-disconnect': '' }));
            node.children = [
              makeNode('span', { 'data-card-swatch': '' }),
              makeNode('h3', { 'data-card-name': '' }),
              makeNode('p', { 'data-card-meta': '' }),
              makeNode('button', { 'data-card-power': '' }),
              makeNode('p', { 'data-card-summary': '' }),
              metrics,
              circadianWrap,
              controls,
              away,
              footer,
            ];
          }
        },
        get textContent() {
          return text;
        },
        set textContent(val: string) {
          stats.textContentWrites++;
          text = String(val);
          if (text === '' && node.id === 'fixture-cards') node.children.length = 0;
        },
        setAttribute(name, value) {
          stats.setAttributeCalls++;
          attrMap.set(name, String(value));
        },
        getAttribute(name) {
          return attrMap.get(name) ?? null;
        },
        removeAttribute(name) {
          stats.removeAttributeCalls++;
          attrMap.delete(name);
        },
        hasAttribute(name) {
          return attrMap.has(name);
        },
        append(...nodes) {
          node.children.push(...nodes);
        },
        focus: () => undefined,
        click() {
          node.onclick?.();
        },
        addEventListener: () => undefined,
        querySelector(selector) {
          stats.querySelectorCalls++;
          return queryWalk(node, selector, true)[0] ?? null;
        },
        querySelectorAll(selector) {
          stats.querySelectorAllCalls++;
          return queryWalk(node, selector, false);
        },
      };
      return node;
    };

    const elements = new Map<string, TestNode>();
    const getElement = (id: string) => {
      let node = elements.get(id);
      if (!node) {
        node = makeNode('div', { id });
        if (id === 'brightness') {
          node.min = '0';
          node.max = '100';
          node.value = '50';
        } else if (id === 'kelvin' || id === 'kelvin-range') {
          node.min = '2500';
          node.max = '7500';
          node.value = '3200';
        } else if (id === 'hue' || id === 'hue-range') {
          node.min = '0';
          node.max = '360';
          node.value = '0';
        } else if (id === 'saturation') {
          node.value = '100';
        } else if (id === 'effect') {
          node.options = [{ value: 'fire', textContent: 'fire' }];
          node.value = 'fire';
        } else if (id === 'effect-tint') {
          node.value = 'white';
        } else if (id === 'fan-mode') {
          node.options = [{ value: 'smart', textContent: 'smart' }];
          node.value = 'smart';
        }
        elements.set(id, node);
      }
      return node;
    };

    const tabNames = ['lights', 'circadian', 'create', 'system'];
    const tabs = Object.fromEntries(tabNames.map((t) => [t, makeNode('button', { 'data-tab': t })])) as Record<
      string,
      TestNode
    >;
    const panels = ['always', ...tabNames].map((p) => makeNode('section', { 'data-panel': p }));
    const docRoot = makeNode('html');
    docRoot.dataset.view = initialTab;
    const docBody = makeNode('body');
    docBody.append(...Object.values(tabs), ...panels);

    const storage = new Map([['amaran-tab', initialTab]]);
    const locationObj = { hash: `#${initialTab}` };
    const fetch = vi.fn(async (route: string) => {
      if (route === '/dashboard/auth') {
        return { ok: true, json: async () => ({ ok: true, result: { authRequired: false } }) };
      }
      if (route === '/dashboard/settings') {
        return {
          ok: true,
          json: async () => ({
            ok: true,
            result: {
              title: 'Studio',
              font: 'system',
              refreshSeconds: 10,
              defaultTransitionSeconds: 2,
              fixtureOrder: ['ray', 'desk'],
              fixtureLabels: {},
            },
          }),
        };
      }
      if (route === '/health') {
        return { ok: true, json: async () => ({ ok: true, connected: true, lights: [], groups: [] }) };
      }
      if (route === '/dashboard/status-cache' || route === '/dashboard/status') {
        return {
          ok: true,
          json: async () => ({
            ok: true,
            result: {
              version: 1,
              updatedAt: '2026-06-21T14:00:00.000Z',
              connected: true,
              lighting: {},
              fans: {},
              simulatedCct: {},
              estimatedLux: {},
            },
          }),
        };
      }
      return { ok: true, json: async () => ({ ok: true, result: null }) };
    });

    const context = createContext({
      document: {
        title: '',
        documentElement: docRoot,
        body: docBody,
        activeElement: null,
        getElementById: getElement,
        createElement: (tag: string) => makeNode(tag),
        querySelectorAll: (selector: string) => {
          stats.querySelectorAllCalls++;
          return queryWalk(docBody, selector, false);
        },
      },
      window: { addEventListener: () => undefined },
      location: locationObj,
      history: {
        replaceState(_s: unknown, _t: string, url: string) {
          locationObj.hash = url;
        },
      },
      localStorage: {
        getItem: (k: string) => storage.get(k) ?? null,
        setItem: (k: string, v: string) => storage.set(k, String(v)),
      },
      fetch,
      AbortSignal,
      URLSearchParams,
      Date,
      Intl,
      setTimeout,
      clearTimeout,
      setInterval: () => 1,
      clearInterval: () => undefined,
      console,
    });

    new Script(dashboardJs).runInContext(context);
    const run = <T = unknown>(code: string): T => new Script(code).runInContext(context) as T;
    return { context, run, stats, resetStats, getElement, tabs };
  }

  const sampleHealth = () => ({
    connected: true,
    connection: { state: 'connected' },
    lights: [
      {
        key: 'ray',
        name: 'Ray 120c',
        model: 'ray-120c',
        address: 0x0101,
        capabilities: {
          cct_min: 2300,
          cct_max: 10000,
          cct_step: 100,
          hsi_support: true,
          gm_support: true,
          gm_min: -100,
          gm_max: 100,
          effects: ['fire'],
        },
        luxCalibration: { 5600: 6520, 2300: 4770 },
      },
      {
        key: 'desk',
        name: '200x desk',
        model: '200x-s',
        address: 0x0102,
        capabilities: {
          cct_min: 2700,
          cct_max: 6500,
          cct_step: 100,
          hsi_support: false,
          gm_support: false,
          effects: ['fire'],
        },
        luxCalibration: { 5600: 6400, 2700: 5200 },
      },
    ],
    groups: [],
  });

  const sampleStatus = (cct = 4500, intensity = 500, updatedAt = '2026-06-21T14:00:00.000Z', connected = true) => ({
    version: 1,
    updatedAt,
    connected,
    lighting: {
      ray: { sleep: false, intensity, mode: 'cct', cct, gm: 0, observedAt: updatedAt },
      desk: { sleep: false, intensity, mode: 'cct', cct, observedAt: updatedAt },
    },
    fans: {
      ray: { modeName: 'smart', speed: 1200, temperature: 40, supported: { smart: true } },
      desk: { modeName: 'smart', speed: 1300, temperature: 42, supported: { smart: true } },
    },
    simulatedCct: { ray: null, desk: null },
    estimatedLux: { ray: Math.round((6000 * intensity) / 1000), desk: Math.round((5800 * intensity) / 1000) },
  });

  const sampleCircadian = (cct = 5600, intensity = 45) => ({
    generatedAt: '2026-06-21T14:00:00.000Z',
    service: {
      installed: true,
      loaded: true,
      active: true,
      healthy: true,
      intervalSeconds: 60,
      curve: 'cie-daylight',
      weatherConfigured: false,
      lastRunAt: '2026-06-21T13:59:00.000Z',
      lastTarget: { cct, intensity },
    },
    current: { curve: 'cie-daylight', cct, intensity, weatherActive: false },
    settings: {
      enabled: true,
      curve: 'cie-daylight',
      weather: false,
      intervalSeconds: 60,
      cctMin: 2000,
      cctMax: 6500,
      extendCctBelowNative: true,
      extendCctAboveNative: true,
      intensityMin: 5,
      intensityMax: 50,
      latitude: 37.78,
      longitude: -122.39,
      manualOverrideMinutes: 30,
      circadianMaxByLight: {},
    },
    schedule: {
      intensityLimit: 50,
      points: [
        { time: '2026-06-21T06:00:00.000Z', cct: 2700, intensity: 10, appliedIntensity: 10, sunlightLux: 5000 },
        { time: '2026-06-21T12:00:00.000Z', cct: 5600, intensity: 90, appliedIntensity: 50, sunlightLux: 90000 },
        { time: '2026-06-21T18:00:00.000Z', cct: 3200, intensity: 30, appliedIntensity: 30, sunlightLux: 15000 },
      ],
    },
  });

  it('defers hidden circadian and system tab renders while on lights tab and flushes immediately on tab switch', async () => {
    const vm = createDashboardVm('lights');
    await vi.waitFor(() => expect(vm.run('typeof settings')).toBe('object'));

    vm.context.__h = sampleHealth();
    vm.context.__s = sampleStatus();
    vm.context.__c = sampleCircadian(5600, 45);
    vm.run('health = __h; status = __s; circadian = __c; statusLive = true;');
    vm.run('rebuildTargets(); renderStatus(); renderConnection(); renderCircadian();');

    // Hidden tabs must not have been built while lights tab is active.
    expect(vm.getElement('circadian-graph').innerHTML).toBe('');
    expect(vm.getElement('circadian-targets-body').innerHTML).toBe('');
    expect(vm.getElement('fixtures-info-body').innerHTML).toBe('');

    // Switching to circadian tab flushes graph, summary, and per-light targets immediately.
    vm.tabs.circadian.onclick?.();
    expect(vm.getElement('circadian-graph').innerHTML).toContain('<polyline');
    expect(vm.getElement('circadian-targets-body').innerHTML).toContain('Ray 120c');
    expect(vm.getElement('circadian-target').textContent).toBe('5600 K · 45%');

    // System tab is still untouched until visited, then renders immediately on switch.
    expect(vm.getElement('fixtures-info-body').innerHTML).toBe('');
    vm.tabs.system.onclick?.();
    expect(vm.getElement('fixtures-info-body').innerHTML).toContain('ray-120c');
    expect(vm.getElement('fixtures-info-body').innerHTML).toContain('6,520 lx');

    // Returning to lights, going offline, and updating circadian marks circadian dirty;
    // switching back to circadian renders fresh offline-prefixed applied state.
    vm.tabs.lights.onclick?.();
    vm.context.__s = sampleStatus(3200, 200, '2026-06-21T14:01:00.000Z', false);
    vm.context.__c = sampleCircadian(4800, 35);
    vm.run('status = __s; circadian = __c; statusLive = false; renderStatus(); renderConnection(); renderCircadian();');
    expect(vm.getElement('circadian-target').textContent).toBe('5600 K · 45%'); // still deferred while hidden
    vm.tabs.circadian.onclick?.();
    expect(vm.getElement('circadian-target').textContent).toBe('4800 K · 35%');
    expect(vm.getElement('circadian-applied').textContent).toBe('Last known · Applied 3200 K · 20%');
  });

  it('skips redundant DOM writes on steady-state polls while applying changed state and reconnects immediately', async () => {
    const vm = createDashboardVm('lights');
    await vi.waitFor(() => expect(vm.run('typeof settings')).toBe('object'));

    vm.context.__h = sampleHealth();
    vm.context.__s = sampleStatus(4500, 500, '2026-06-21T14:00:00.000Z', true);
    vm.context.__c = sampleCircadian();
    vm.run('health = __h; status = __s; circadian = __c; statusLive = true;');
    vm.run('rebuildTargets(); renderStatus(); renderConnection(); renderCircadian();');

    // Steady-state poll with fresh deserialized objects and new timestamp performs zero card/table mutations.
    vm.context.__h = sampleHealth();
    vm.context.__s = sampleStatus(4500, 500, '2026-06-21T14:00:10.000Z', true);
    vm.context.__c = sampleCircadian();
    vm.run('health = __h; status = __s; circadian = __c; statusLive = true;');
    vm.resetStats();
    vm.run('rebuildTargets(); renderStatus(); renderConnection(); renderCircadian();');
    expect(vm.stats.innerHTMLWrites).toBe(0);
    expect(vm.stats.querySelectorCalls).toBe(0);
    expect(vm.stats.querySelectorAllCalls).toBe(0);
    expect(vm.stats.setAttributeCalls).toBe(0);
    expect(vm.stats.removeAttributeCalls).toBe(0);
    expect(vm.stats.styleWrites).toBe(0);
    expect(vm.stats.textContentWrites).toBe(1); // #updated timestamp only

    // Changed state updates cards immediately.
    vm.context.__s = sampleStatus(5600, 750, '2026-06-21T14:00:20.000Z', true);
    vm.run('status = __s; statusLive = true; renderStatus(); renderConnection();');
    const rayCard = vm.getElement('fixture-cards').children[0];
    expect(rayCard.querySelector('[data-card-summary]')?.textContent).toContain('75% · 5600K');
    expect(rayCard.querySelector('[data-card-brightness]')?.value).toBe('75');

    // Drop connection -> marks Last known and disables controls; reconnect restores live controls.
    vm.context.__s = sampleStatus(5600, 750, '2026-06-21T14:00:30.000Z', false);
    vm.run('status = __s; statusLive = false; renderStatus(); renderConnection();');
    expect(rayCard.querySelector('[data-card-summary]')?.textContent).toContain('Last known:');
    expect(rayCard.querySelector('[data-card-brightness]')?.disabled).toBe(true);

    vm.context.__s = sampleStatus(3200, 300, '2026-06-21T14:00:40.000Z', true);
    vm.run('status = __s; statusLive = true; renderStatus(); renderConnection();');
    expect(rayCard.querySelector('[data-card-summary]')?.textContent).toBe('ON · 30% · 3200K · G/M 0');
    expect(rayCard.querySelector('[data-card-brightness]')?.disabled).toBe(false);
  });

  it('recovers summary and all live controls after a transient poll failure when light state is unchanged', async () => {
    const vm = createDashboardVm('lights');
    await vi.waitFor(() => expect(vm.run('typeof settings')).toBe('object'));

    vm.context.__h = sampleHealth();
    vm.context.__s = sampleStatus(4500, 500, '2026-06-21T14:00:00.000Z', true);
    vm.context.__c = sampleCircadian();
    vm.run('health = __h; status = __s; circadian = __c; statusLive = true;');
    vm.run('rebuildTargets(); renderStatus(); renderConnection(); renderCircadian();');

    const cards = vm.getElement('fixture-cards').children;
    expect(cards).toHaveLength(2);
    const controlSelectors = [
      '[data-card-power]',
      '[data-card-circadian-follow]',
      '[data-card-brightness]',
      '[data-card-lux-target]',
      '[data-card-kelvin]',
    ];
    for (const card of cards) {
      expect(card.querySelector('[data-card-summary]')?.textContent).not.toContain('Last known:');
      for (const selector of controlSelectors) {
        expect(card.querySelector(selector)?.disabled).toBe(false);
      }
    }

    // Transient poll failure: refreshStatus catch sets statusLive = false and finally runs renderConnection()
    // WITHOUT calling renderStatus().
    vm.run('statusLive = false; renderConnection();');
    for (const card of cards) {
      expect(card.querySelector('[data-card-summary]')?.textContent).toMatch(/^Last known: /);
      for (const selector of controlSelectors) {
        expect(card.querySelector(selector)?.disabled).toBe(true);
      }
    }

    // Next poll succeeds with statusLive = true and IDENTICAL light state (only updatedAt changes).
    vm.context.__s = sampleStatus(4500, 500, '2026-06-21T14:00:10.000Z', true);
    vm.run('status = __s; statusLive = true; renderStatus(); renderConnection();');
    expect(cards[0].querySelector('[data-card-summary]')?.textContent).toBe('ON · 50% · 4500K · G/M 0');
    expect(cards[1].querySelector('[data-card-summary]')?.textContent).toBe('ON · 50% · 4500K · CCT');
    for (const card of cards) {
      expect(card.querySelector('[data-card-summary]')?.textContent).not.toContain('Last known:');
      for (const selector of controlSelectors) {
        expect(card.querySelector(selector)?.disabled).toBe(false);
      }
    }

    // Subsequent steady-state poll after recovery still skips redundant DOM mutations.
    vm.context.__s = sampleStatus(4500, 500, '2026-06-21T14:00:20.000Z', true);
    vm.run('status = __s; statusLive = true;');
    vm.resetStats();
    vm.run('renderStatus(); renderConnection();');
    expect(vm.stats.innerHTMLWrites).toBe(0);
    expect(vm.stats.setAttributeCalls).toBe(0);
    expect(vm.stats.styleWrites).toBe(0);
    expect(vm.stats.textContentWrites).toBe(1);
  });

  it('caps the in-DOM #log buffer at 200 entries and clears cleanly', async () => {
    const vm = createDashboardVm('lights');
    await vi.waitFor(() => expect(vm.run('typeof settings')).toBe('object'));

    vm.run('for (let i = 0; i < 350; i++) log("Event #" + i, { seq: i });');
    const entries = vm.getElement('log').textContent.split('\n\n').filter(Boolean);
    expect(entries).toHaveLength(200);
    expect(entries[0]).toContain('Event #349');
    expect(entries[entries.length - 1]).toContain('Event #150');
    expect(vm.getElement('log').textContent).not.toContain('Event #149');

    vm.getElement('clear-log').onclick?.();
    expect(vm.getElement('log').textContent).toBe('');
    vm.run('log("After clear");');
    const afterClear = vm.getElement('log').textContent.split('\n\n').filter(Boolean);
    expect(afterClear).toHaveLength(1);
    expect(afterClear[0]).toContain('After clear');
  });

  it('matches reference lux interpolation, number formatting, and circadian table rendering', async () => {
    const vm = createDashboardVm('circadian');
    await vi.waitFor(() => expect(vm.run('typeof settings')).toBe('object'));

    // Unsorted calibration points should cache and interpolate identically across repeated calls.
    vm.context.__cal = { 6500: 6370, 2300: 4770, 5600: 6520 };
    expect(vm.run<number>('interpolateLux(__cal, 2300)')).toBe(4770);
    expect(vm.run<number>('interpolateLux(__cal, 1000)')).toBe(4770);
    expect(vm.run<number>('interpolateLux(__cal, 5600)')).toBe(6520);
    expect(vm.run<number>('interpolateLux(__cal, 10000)')).toBe(6370);
    expect(Math.round(vm.run<number>('interpolateLux(__cal, 3950)'))).toBe(5645);
    expect(vm.run<string>('luxLabel(12345)')).toBe(`Est. ${(12345).toLocaleString()} lx`);
    expect(vm.run<string>('luxLabel(null)')).toBe('Est. lux —');

    // Indexed lightByKey and fixtureOrder stay accurate when health.lights is replaced.
    vm.context.__h = sampleHealth();
    vm.run('health = __h;');
    expect(vm.run<string>('lightByKey("ray")?.model')).toBe('ray-120c');
    expect(vm.run<string>('lightByKey("desk")?.model')).toBe('200x-s');
    expect(vm.run<string[]>('fixtureOrder()')).toEqual(['ray', 'desk']);

    // Circadian schedule table formats times and lux values identically to toLocaleString/toLocaleTimeString.
    const rowTime = '2026-06-21T12:00:00.000Z';
    const expectedClock = new Date(rowTime).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    const expectedLux = (45123).toLocaleString();
    vm.context.__table = {
      date: '2026-06-21',
      intervalMinutes: 30,
      activeCurve: 'cie-daylight',
      location: { label: 'Studio' },
      weather: { mode: 'clear' },
      sunTimes: [{ code: 'SN', label: 'Solar Noon', category: 'noon', time: rowTime }],
      curves: [{ id: 'cie-daylight', label: 'CIE Daylight', shortName: 'CIE' }],
      rows: [
        {
          time: rowTime,
          isSpecial: true,
          eventCode: 'SN',
          eventCategory: 'noon',
          eventLabel: 'Solar Noon',
          values: {
            'cie-daylight': { cct: 5600, intensity: 80, appliedIntensity: 50, lightOutput: 45123 },
          },
        },
      ],
    };
    vm.run('renderCircadianTable(__table);');
    const bodyHtml = vm.getElement('circadian-table-body').innerHTML;
    expect(bodyHtml).toContain(expectedClock);
    expect(bodyHtml).toContain(`${expectedLux} lx`);
    expect(bodyHtml).toContain('5600K');
    expect(bodyHtml).toContain('→50%');
    expect(vm.getElement('sun-times-grid').innerHTML).toContain(expectedClock);
  });

  it('skips full-fleet refreshStatus on read-only/metadata/settings/fan buttons, parallelizes boot & power settle, and guards live capture intervals', async () => {
    const createRichVm = (initialTab: 'lights' | 'circadian' = 'lights') => {
      const elements = new Map<string, Record<string, unknown>>();
      const getElement = (id: string) => {
        let el = elements.get(id);
        if (!el) {
          el = {
            id,
            value: '',
            checked: false,
            min: '0',
            max: '100',
            step: '1',
            disabled: false,
            hidden: false,
            textContent: '',
            innerHTML: '',
            className: '',
            dataset: {},
            children: [],
            options: [],
            style: { setProperty: () => undefined, background: '' },
            classList: { add: () => undefined, remove: () => undefined },
            setAttribute: () => undefined,
            getAttribute: () => null,
            removeAttribute: () => undefined,
            hasAttribute: () => false,
            append: (...ns: unknown[]) => {
              for (const n of ns) {
                if (n && typeof n === 'object') (n as Record<string, unknown>).parentNode = el;
                (el?.children as unknown[]).push(n);
              }
            },
            get firstElementChild() {
              return (el?.children as unknown[])[0] ?? null;
            },
            replaceChildren: (...ns: unknown[]) => {
              if (el) el.children = [...ns];
            },
            addEventListener: () => undefined,
            querySelector: () => null,
            querySelectorAll: () => [],
            getContext: () => ({
              drawImage: () => undefined,
              getImageData: () => ({ data: new Uint8ClampedArray(64 * 36 * 4).fill(128) }),
            }),
            play: async () => undefined,
          };
          if (id === 'brightness') el.value = '50';
          else if (id === 'kelvin' || id === 'kelvin-range') el.value = '4000';
          else if (id === 'cct-brightness') el.value = '50';
          else if (id === 'gm') el.value = '0';
          else if (id === 'hue' || id === 'hue-range') el.value = '120';
          else if (id === 'saturation') el.value = '100';
          else if (id === 'hsi-brightness') el.value = '50';
          else if (id === 'collection') el.value = 'scenes';
          else if (id === 'saved-key') el.value = 'warm';
          else if (id === 'group-id') el.value = 'group:1';
          else if (id === 'group-name') el.value = 'Key';
          else if (id === 'group-member') el.value = 'ray';
          else if (id === 'hold-minutes') el.value = '30';
          else if (id === 'fan-mode') {
            el.options = [
              { value: 'smart', textContent: 'smart' },
              { value: 'silent', textContent: 'silent' },
            ];
            el.value = 'silent';
          } else if (id === 'effect') {
            el.options = [{ value: 'fire', textContent: 'fire' }];
            el.value = 'fire';
          } else if (id === 'effect-tint') el.value = 'white';
          else if (id === 'setting-title') el.value = 'Studio';
          else if (id === 'setting-font') el.value = 'system';
          else if (id === 'setting-refresh') el.value = '10';
          else if (id === 'setting-transition') el.value = '2';
          else if (id === 'setting-order') el.value = 'ray,desk';
          else if (id === 'setting-labels') el.value = '{}';
          else if (id === 'database-path') el.value = '/tmp/db.sqlite';
          else if (id === 'media-seconds') el.value = '10';
          else if (id === 'media-max') el.value = '80';
          elements.set(id, el);
        }
        return el;
      };

      const powerBtn = {
        dataset: { power: 'off' },
        onclick: undefined as undefined | (() => Promise<void>),
      };
      const tabs = ['lights', 'circadian', 'create', 'system'].map((t) => ({
        id: '',
        dataset: { tab: t },
        tabIndex: 0,
        setAttribute: () => undefined,
        focus: () => undefined,
        onclick: undefined as undefined | (() => void),
        onkeydown: undefined as undefined | (() => void),
      }));
      const panels = ['always', 'lights', 'circadian', 'create', 'system'].map((p) => ({
        id: '',
        dataset: { panel: p },
        hidden: false,
        setAttribute: () => undefined,
      }));
      const docRoot = { dataset: { view: initialTab, font: 'system' } };
      const routes: Array<{ route: string; method: string }> = [];
      let inFlightBoot = 0;
      let peakParallelBoot = 0;
      const bootGates: Array<() => void> = [];
      const sampleGates: Array<() => void> = [];
      const intervals: Array<() => Promise<void> | void> = [];

      const lights = sampleHealth().lights;
      const statusPayload = sampleStatus();
      const circadianPayload = sampleCircadian();

      const fetch = vi.fn(async (route: string, init?: { method?: string; body?: string }) => {
        const base = route.split('?')[0];
        const method = init?.method ?? 'GET';
        routes.push({ route: base, method });

        if (base === '/dashboard/settings' || base === '/dashboard/status-cache' || base === '/health') {
          if (
            method === 'GET' &&
            bootGates.length < 3 &&
            routes.filter((r) => r.route === '/dashboard/auth').length === 1
          ) {
            inFlightBoot++;
            peakParallelBoot = Math.max(peakParallelBoot, inFlightBoot);
            await new Promise<void>((resolve) => {
              bootGates.push(resolve);
              if (bootGates.length === 3) {
                for (const release of bootGates) release();
              }
            });
            inFlightBoot--;
          }
        }
        if (base.endsWith('/sample')) {
          await new Promise<void>((resolve) => sampleGates.push(resolve));
          return { ok: true, json: async () => ({ ok: true, result: { accepted: true } }) };
        }
        if (base === '/dashboard/auth') {
          return { ok: true, json: async () => ({ ok: true, result: { authRequired: false } }) };
        }
        if (base === '/dashboard/settings') {
          const posted = method === 'POST' && init?.body ? (JSON.parse(init.body) as Record<string, unknown>) : {};
          return {
            ok: true,
            json: async () => ({
              ok: true,
              result: {
                title: 'Studio',
                font: 'system',
                refreshSeconds: 10,
                defaultTransitionSeconds: 2,
                fixtureOrder: ['ray', 'desk'],
                fixtureLabels: {},
                ...posted,
              },
            }),
          };
        }
        if (base === '/health') {
          return {
            ok: true,
            json: async () => ({
              ok: true,
              connected: true,
              connection: { state: 'connected' },
              features: { automaticCctBatch: true, presetBatchRecall: true },
              lights,
              groups: [],
            }),
          };
        }
        if (base === '/dashboard/status-cache' || base === '/dashboard/status') {
          return { ok: true, json: async () => ({ ok: true, verified: true, result: structuredClone(statusPayload) }) };
        }
        if (base === '/dashboard/circadian') {
          return { ok: true, json: async () => ({ ok: true, result: structuredClone(circadianPayload) }) };
        }
        if (base === '/fans') {
          const modeName = method === 'POST' ? 'silent' : 'low';
          const speed = method === 'POST' ? 600 : 900;
          return {
            ok: true,
            json: async () => ({
              ok: true,
              verified: true,
              result: {
                states: {
                  ray: { mode: 7, modeName, speed, temperature: 36, supported: { smart: true, silent: true } },
                  desk: { mode: 7, modeName, speed, temperature: 39, supported: { smart: true, silent: true } },
                },
              },
            }),
          };
        }
        if (base === '/overrides') {
          return { ok: true, json: async () => ({ ok: true, result: { ray: 0, desk: 0 } }) };
        }
        if (base === '/programs' && method === 'POST') {
          return { ok: true, json: async () => ({ ok: true, result: { id: 'job-1', state: 'running' } }) };
        }
        if (base === '/auto-cct') {
          return {
            ok: true,
            json: async () => ({
              ok: true,
              verified: true,
              result: {
                results: {
                  ray: { skipped: false, strategy: 'cct', state: statusPayload.lighting.ray },
                  desk: { skipped: false, strategy: 'cct', state: statusPayload.lighting.desk },
                },
              },
            }),
          };
        }
        return { ok: true, json: async () => ({ ok: true, verified: true, result: { ok: true } }) };
      });

      const storage = new Map<string, string>([['amaran-tab', initialTab]]);
      const locationObj = { hash: `#${initialTab}` };
      const makeStub = (tag: string, attrs: Record<string, string> = {}) => {
        const attrMap = new Map(Object.entries(attrs));
        let html = '';
        const node: Record<string, unknown> = {
          tag,
          type: '',
          value: attrs.value ?? '',
          checked: false,
          min: attrs.min ?? '0',
          max: attrs.max ?? '100',
          step: attrs.step ?? '1',
          disabled: false,
          hidden: false,
          textContent: '',
          className: attrs.class ?? '',
          dataset: {},
          children: [] as Record<string, unknown>[],
          style: { setProperty: () => undefined, background: '' },
          setAttribute: (k: string, v: string) => attrMap.set(k, String(v)),
          getAttribute: (k: string) => attrMap.get(k) ?? null,
          removeAttribute: (k: string) => attrMap.delete(k),
          hasAttribute: (k: string) => attrMap.has(k),
          append: (...ns: Record<string, unknown>[]) => {
            for (const n of ns) {
              n.parentNode = node;
              (node.children as Record<string, unknown>[]).push(n);
            }
          },
          get firstElementChild() {
            return (node.children as Record<string, unknown>[])[0] ?? null;
          },
          remove: () => {
            const parent = node.parentNode as { children?: unknown[] } | undefined;
            if (parent?.children) {
              const idx = parent.children.indexOf(node);
              if (idx !== -1) parent.children.splice(idx, 1);
            }
            node.parentNode = undefined;
          },
          addEventListener: () => undefined,
          querySelector(sel: string) {
            return (node.querySelectorAll as (s: string) => Record<string, unknown>[])(sel)[0] ?? null;
          },
          querySelectorAll(sel: string) {
            const out: Record<string, unknown>[] = [];
            const parts = sel.split(',').map((s) => s.trim());
            const visit = (parent: Record<string, unknown>) => {
              for (const child of (parent.children as Record<string, unknown>[]) ?? []) {
                for (const part of parts) {
                  if (part.startsWith('[') && part.endsWith(']')) {
                    if ((child.hasAttribute as (k: string) => boolean)(part.slice(1, -1))) {
                      out.push(child);
                      break;
                    }
                  } else if (part.startsWith('.')) {
                    if (
                      String(child.className ?? '')
                        .split(/\s+/)
                        .includes(part.slice(1))
                    ) {
                      out.push(child);
                      break;
                    }
                  } else if (child.tag === part) {
                    out.push(child);
                    break;
                  }
                }
                visit(child);
              }
            };
            visit(node);
            return out;
          },
        };
        Object.defineProperty(node, 'innerHTML', {
          get: () => html,
          set: (val: string) => {
            html = String(val);
            if (tag === 'article' && html.includes('data-card-brightness')) {
              const controls = makeStub('div', { class: 'card-controls' });
              (controls.append as (...ns: Record<string, unknown>[]) => void)(
                makeStub('input', { 'data-card-brightness': '', min: '0', max: '100', step: '1', value: '0' }),
                makeStub('output', { 'data-card-brightness-output': '' }),
                makeStub('input', { 'data-card-lux-target': '', min: '0', max: '1', step: '1', value: '0' }),
                makeStub('output', { 'data-card-lux-output': '' }),
                makeStub('input', { 'data-card-kelvin': '', min: '2500', max: '7500', step: '100', value: '3200' }),
                makeStub('output', { 'data-card-kelvin-output': '' })
              );
              const cw = makeStub('label', { 'data-card-circadian-wrap': '' });
              (cw.append as (...ns: Record<string, unknown>[]) => void)(
                makeStub('input', { 'data-card-circadian-follow': '' }),
                makeStub('span', { 'data-card-circadian-label': '' })
              );
              const metrics = makeStub('p', { 'data-card-metrics': '' });
              (metrics.append as (...ns: Record<string, unknown>[]) => void)(
                makeStub('strong', { 'data-card-lux': '' }),
                makeStub('span', { 'data-card-fan': '' })
              );
              const away = makeStub('div', { 'data-card-away': '' });
              (away.append as (...ns: Record<string, unknown>[]) => void)(
                makeStub('button', { 'data-card-reconnect': '' }),
                makeStub('button', { 'data-card-force-reconnect': '' })
              );
              const footer = makeStub('div', { 'data-card-footer': '' });
              (footer.append as (...ns: Record<string, unknown>[]) => void)(
                makeStub('button', { 'data-card-disconnect': '' })
              );
              node.children = [
                makeStub('span', { 'data-card-swatch': '' }),
                makeStub('h3', { 'data-card-name': '' }),
                makeStub('p', { 'data-card-meta': '' }),
                makeStub('button', { 'data-card-power': '' }),
                makeStub('p', { 'data-card-summary': '' }),
                metrics,
                cw,
                controls,
                away,
                footer,
              ];
            }
          },
        });
        return node;
      };
      const context = createContext({
        document: {
          title: '',
          documentElement: docRoot,
          body: {},
          activeElement: null,
          hidden: false,
          getElementById: getElement,
          createElement: (tag: string) => makeStub(tag),
          querySelectorAll: (sel: string) => {
            if (sel === '[data-power]') return [powerBtn];
            if (sel === '[data-tab]') return tabs;
            if (sel === '[data-panel]') return panels;
            return [];
          },
          addEventListener: () => undefined,
        },
        window: { addEventListener: () => undefined },
        location: locationObj,
        history: {
          replaceState: (_s: unknown, _t: string, u: string) => {
            locationObj.hash = u;
          },
        },
        localStorage: {
          getItem: (k: string) => storage.get(k) ?? null,
          setItem: (k: string, v: string) => storage.set(k, String(v)),
        },
        navigator: {
          mediaDevices: {
            getUserMedia: async () => ({ getTracks: () => [{ stop: () => undefined }] }),
          },
        },
        AudioContext: class {
          createMediaStreamSource() {
            return { connect: () => undefined };
          }
          createAnalyser() {
            return {
              fftSize: 64,
              getFloatTimeDomainData: (arr: Float32Array) => arr.fill(0.25),
            };
          }
          async close() {
            return undefined;
          }
        },
        Float32Array,
        fetch,
        AbortSignal,
        URLSearchParams,
        Date,
        Intl,
        setTimeout,
        clearTimeout,
        setInterval: (fn: () => Promise<void> | void) => {
          intervals.push(fn);
          return intervals.length;
        },
        clearInterval: () => undefined,
        console: { log: () => undefined, error: () => undefined, warn: () => undefined },
      });

      new Script(dashboardJs).runInContext(context);
      const run = <T = unknown>(code: string): T => new Script(code).runInContext(context) as T;
      return {
        getElement,
        powerBtn,
        routes,
        sampleGates,
        intervals,
        getPeakParallelBoot: () => peakParallelBoot,
        run,
      };
    };

    // 1. Parallel boot on 'lights' tab: settings + status-cache + health run concurrently,
    //    /overrides runs once (not twice), and /dashboard/circadian runs in background for always-visible card settings.
    const lightsVm = createRichVm('lights');
    await vi.waitFor(() => expect(lightsVm.run('typeof settings')).toBe('object'));
    await vi.waitFor(() => expect(lightsVm.routes.some((r) => r.route === '/overrides')).toBe(true));
    await vi.waitFor(() => expect(lightsVm.routes.some((r) => r.route === '/dashboard/circadian')).toBe(true));
    expect(lightsVm.getPeakParallelBoot()).toBe(3);
    expect(lightsVm.routes.filter((r) => r.route === '/overrides')).toHaveLength(1);
    expect(lightsVm.routes.filter((r) => r.route === '/dashboard/circadian')).toHaveLength(1);

    // 2. Selective act() refresh: all 26 read-only/metadata/settings/override/fan buttons do 0 /dashboard/status polls!
    const noRefreshButtons = [
      'saved-list',
      'saved-show',
      'saved-save',
      'saved-update',
      'saved-delete',
      'group-list',
      'group-create',
      'group-rename',
      'group-add',
      'group-remove',
      'group-delete',
      'group-native-enable',
      'group-native-sync',
      'group-native-disable',
      'jobs-list',
      'override-status',
      'hold',
      'product-info',
      'mesh-inspect',
      'mesh-discover',
      'desktop-preview',
      'desktop-apply',
      'mesh-import-keys',
      'save-settings',
      'fan-info',
      'set-fan',
    ];
    for (const id of noRefreshButtons) {
      lightsVm.routes.length = 0;
      await (lightsVm.getElement(id).onclick as () => Promise<void>)();
      expect(
        lightsVm.routes.filter((r) => r.route === '/dashboard/status'),
        `button #${id} must not poll /dashboard/status`
      ).toHaveLength(0);
    }

    // #fan-info and #set-fan updated status.fans directly without /dashboard/status!
    expect(lightsVm.run<string>('status.fans.ray.modeName')).toBe('silent');
    expect(lightsVm.run<number>('status.fans.ray.speed')).toBe(600);
    lightsVm.routes.length = 0;
    await (lightsVm.getElement('fan-info').onclick as () => Promise<void>)();
    expect(lightsVm.run<string>('status.fans.ray.modeName')).toBe('low');
    expect(lightsVm.run<number>('status.fans.ray.speed')).toBe(900);
    expect(lightsVm.routes.filter((r) => r.route === '/dashboard/status')).toHaveLength(0);

    // An older in-flight /dashboard/status poll started BEFORE #set-fan / applyFanStates must NOT clobber newer fan state!
    lightsVm.run(`
      const staleStartLightRev = { ...lightRevision };
      const staleStartFanRev = { ...fanRevision };
      applyFanStates({
        ray: { mode: 7, modeName: 'silent', speed: 650, temperature: 35, supported: { smart: true, silent: true } },
      });
      const stalePolled = {
        ...status,
        fans: {
          ...status.fans,
          ray: { mode: 1, modeName: 'smart', speed: 1500, temperature: 44, supported: { smart: true, silent: true } },
        },
      };
      status = mergePolledStatus(stalePolled, staleStartLightRev, staleStartFanRev);
    `);
    expect(lightsVm.run<string>('status.fans.ray.modeName')).toBe('silent');
    expect(lightsVm.run<number>('status.fans.ray.speed')).toBe(650);

    // #save-settings updates fixtureLabels on #fixture-cards immediately with zero /dashboard/status polls!
    lightsVm.routes.length = 0;
    lightsVm.getElement('setting-labels').value = JSON.stringify({ ray: 'Key Light' });
    await (lightsVm.getElement('save-settings').onclick as () => Promise<void>)();
    expect(lightsVm.routes.filter((r) => r.route === '/dashboard/status')).toHaveLength(0);
    const firstCard = (lightsVm.getElement('fixture-cards').children as Array<Record<string, unknown>>)[0];
    const cardName = (firstCard.querySelector as (sel: string) => Record<string, unknown> | null)('[data-card-name]');
    expect(cardName?.textContent).toBe('Key Light');

    // Lighting-mutating buttons STILL refresh /dashboard/status!
    for (const id of ['set-brightness', 'set-cct', 'saved-recall']) {
      lightsVm.routes.length = 0;
      await (lightsVm.getElement(id).onclick as () => Promise<void>)();
      expect(
        lightsVm.routes.filter((r) => r.route === '/dashboard/status'),
        `lighting button #${id} must refresh /dashboard/status`
      ).toHaveLength(1);
    }

    // 3. Stale circadian state (circadianFetchDirty = true) refreshes /dashboard/circadian before #resume!
    lightsVm.run('circadianFetchDirty = true;');
    lightsVm.routes.length = 0;
    await (lightsVm.getElement('resume').onclick as () => Promise<void>)();
    expect(lightsVm.routes.some((r) => r.route === '/dashboard/circadian')).toBe(true);
    expect(lightsVm.routes.some((r) => r.route === '/auto-cct')).toBe(true);

    // 4. [data-power] settles slider writes concurrently across targets and waits for all before posting power!
    lightsVm.run(`
      globalThis.__settleStarts = [];
      globalThis.__settleGates = {};
      settleSliderWrites = (key) => {
        globalThis.__settleStarts.push(key);
        return new Promise((resolve) => {
          globalThis.__settleGates[key] = resolve;
        });
      };
    `);
    lightsVm.routes.length = 0;
    const powerDone = lightsVm.powerBtn.onclick?.();
    await Promise.resolve();
    expect(lightsVm.run<string[]>('globalThis.__settleStarts')).toEqual(['ray', 'desk']);
    expect(lightsVm.routes.some((r) => r.route === '/batch')).toBe(false);
    lightsVm.run('globalThis.__settleGates.ray();');
    await Promise.resolve();
    expect(lightsVm.routes.some((r) => r.route === '/batch')).toBe(false);
    lightsVm.run('globalThis.__settleGates.desk();');
    await powerDone;
    expect(lightsVm.routes.some((r) => r.route === '/batch')).toBe(true);

    // 5. startCamera() and startMicrophone() drop overlapping interval ticks while a POST is in flight!
    lightsVm.intervals.length = 0;
    lightsVm.sampleGates.length = 0;
    await lightsVm.run<Promise<void>>('startCamera()');
    const camTick = lightsVm.intervals.at(-1);
    expect(camTick).toBeDefined();
    const firstCam = camTick?.();
    await Promise.resolve();
    // Fire two overlapping ticks while the first POST is still pending
    await camTick?.();
    await camTick?.();
    expect(lightsVm.sampleGates).toHaveLength(1);
    lightsVm.sampleGates.shift()?.();
    await firstCam;
    // Once finished, next tick sends again
    const secondCam = camTick?.();
    await Promise.resolve();
    expect(lightsVm.sampleGates).toHaveLength(1);
    lightsVm.sampleGates.shift()?.();
    await secondCam;

    lightsVm.intervals.length = 0;
    lightsVm.sampleGates.length = 0;
    await lightsVm.run<Promise<void>>('startMicrophone()');
    const micTick = lightsVm.intervals.at(-1);
    expect(micTick).toBeDefined();
    const firstMic = micTick?.();
    await Promise.resolve();
    await micTick?.();
    await micTick?.();
    expect(lightsVm.sampleGates).toHaveLength(1);
    lightsVm.sampleGates.shift()?.();
    await firstMic;
  });
});
