import { createHmac, timingSafeEqual } from 'node:crypto';
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http';
import { z } from 'zod';
import { DEFAULT_MAX_LUX_BY_MODEL, type MaxLuxCalibration, modifierLuxFor } from '../config.js';
import type { CircadianDashboardStatus, CircadianScheduleTable } from '../daylightSimulation/dashboardStatus.js';
import { DeadlineError, deadline } from './async.js';
import { BleUnavailableError, type ConnectionStatus } from './availability.js';
import {
  capabilities,
  MAX_OVERRIDE_MINUTES,
  NO_EXPIRY,
  type VerifiedController,
  validateAction,
} from './controller.js';
import {
  DashboardStore,
  estimateLux,
  readDashboardAsset,
  readDashboardBinaryAsset,
  simulatedCctForState,
} from './dashboard.js';
import { planDesktopImport } from './desktopLibrary.js';
import { type LibraryCollection, LocalLibrary } from './library.js';
import { Programs } from './programs.js';
import type { MeshConfig } from './storage.js';
import { parseFanMode, validateFanRpm } from './telink.js';

export function bodyOf(request: IncomingMessage, maximum = 4096): Promise<Record<string, unknown>> {
  return new Promise((resolve, reject) => {
    let size = 0;
    let first: Buffer | undefined;
    let chunks: Buffer[] | undefined;
    let settled = false;

    const cleanup = () => {
      request.removeListener('data', onData);
      request.removeListener('end', onEnd);
      request.removeListener('error', onError);
      request.removeListener('aborted', onAborted);
      request.removeListener('close', onClose);
    };

    const fail = (error: unknown) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(error);
    };

    const onData = (chunk: Buffer | string) => {
      if (settled) return;
      const buffer = typeof chunk === 'string' ? Buffer.from(chunk, 'utf8') : chunk;
      size += buffer.length;
      if (size > maximum) {
        fail(new Error(`Request body exceeds ${maximum} bytes`));
        return;
      }
      if (first === undefined) {
        first = buffer;
      } else {
        if (!chunks) chunks = [first];
        chunks.push(buffer);
      }
    };

    const onEnd = () => {
      if (settled) return;
      settled = true;
      cleanup();
      try {
        const raw =
          size === 0 ? '' : chunks ? Buffer.concat(chunks, size).toString('utf8') : (first?.toString('utf8') ?? '');
        const value: unknown = raw ? JSON.parse(raw) : {};
        if (!value || typeof value !== 'object' || Array.isArray(value)) {
          reject(new Error('Expected a JSON object'));
          return;
        }
        resolve(value as Record<string, unknown>);
      } catch (error) {
        reject(error);
      }
    };

    const onError = (error: Error) => fail(error);
    const onAborted = () => fail(new Error('Request aborted'));
    const onClose = () => {
      if (!request.complete) fail(new Error('Request aborted'));
    };

    if (request.destroyed && !request.complete) {
      fail(new Error('Request aborted'));
      return;
    }

    request.on('data', onData);
    request.once('end', onEnd);
    request.once('error', onError);
    request.once('aborted', onAborted);
    request.once('close', onClose);
  });
}

const TargetsSchema = z.union([z.literal('all'), z.array(z.string()).min(1)]);
const DashboardAuthBodySchema = z.object({ apiKey: z.string() }).strict();
const DesktopImportBodySchema = z
  .object({
    database: z.string(),
    prefix: z.string().optional(),
    apply: z.boolean().default(false),
    replace: z.boolean().default(false),
    allowPartial: z.boolean().default(false),
  })
  .strict();
const MeshKeysBodySchema = z.object({ database: z.string() }).strict();
const OverridesBodySchema = z
  .object({
    targets: TargetsSchema,
    minutes: z.union([z.number().min(0).max(MAX_OVERRIDE_MINUTES), z.literal('never'), z.null()]).optional(),
  })
  .strict();
const TransitionBodySchema = z
  .object({
    targets: TargetsSchema,
    action: z.enum(['cct', 'hsi', 'brightness']),
    args: z.record(z.unknown()),
    seconds: z.number().min(0.5).max(20),
  })
  .strict();
const EmptyObjectBodySchema = z.object({}).strict();
const ReconnectBodySchema = z.object({ force: z.boolean().optional() }).strict();
const FansBodySchema = z
  .object({
    targets: TargetsSchema,
    mode: z.union([z.string(), z.number()]).optional(),
    rpm: z.number().int().min(0).max(65535).optional(),
  })
  .strict();
const BatchBodySchema = z
  .object({
    targets: TargetsSchema,
    action: z.string(),
    args: z.record(z.unknown()),
    broadcast: z.boolean().optional(),
  })
  .strict();
const FadeBodySchema = z
  .object({
    targets: TargetsSchema,
    brightness: z.number().min(0).max(100),
    seconds: z.number().min(0.5).max(20),
  })
  .strict();
const LibraryRecallBodySchema = z
  .object({ target: z.string().optional(), seconds: z.number().min(0.5).max(20).optional() })
  .strict();
const LibrarySaveBodySchema = z
  .object({
    name: z.string().optional(),
    keys: TargetsSchema.optional(),
  })
  .strict();
const GroupNativeBodySchema = z
  .object({
    action: z.enum(['enable', 'sync', 'disable']),
    address: z.number().int().min(0xc000).max(0xfeff).optional(),
  })
  .strict();
const GroupMembersBodySchema = z.object({ member: z.string(), remove: z.boolean().optional() }).strict();
const GroupNameBodySchema = z.object({ name: z.string() }).strict();
const LightFanBodySchema = z
  .object({
    mode: z.union([z.string(), z.number()]).optional(),
    rpm: z.number().int().min(0).max(65535).optional(),
  })
  .strict();

const SSE_CONNECTED_FRAME = Buffer.from(': connected\n\n', 'utf8');
const SSE_KEEPALIVE_FRAME = Buffer.from(': keepalive\n\n', 'utf8');

function sameConnectionStatus(a: ConnectionStatus | undefined, b: ConnectionStatus | undefined): boolean {
  if (a === undefined && b === undefined) return true;
  if (a === undefined || b === undefined) return false;
  return (
    a.state === b.state &&
    a.nextRetryAt === b.nextRetryAt &&
    a.lastError === b.lastError &&
    a.resetRequired === b.resetRequired
  );
}

const SESSION_COOKIE = 'amaran_session';
const SSE_KEEPALIVE_MS = 25_000;
const CSP_HEADER =
  "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; media-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

function safeEqual(a: string, b: string): boolean {
  const bufA = Buffer.from(a, 'utf8');
  const bufB = Buffer.from(b, 'utf8');
  if (bufA.length !== bufB.length) return false;
  return timingSafeEqual(bufA, bufB);
}

function sessionTokenFor(apiKey: string): string {
  return createHmac('sha256', apiKey).update('amaran-dashboard-session-v1').digest('hex');
}

function readCookie(cookieHeader: string | undefined, name: string): string | undefined {
  if (!cookieHeader) return undefined;
  for (const part of cookieHeader.split(';')) {
    const idx = part.indexOf('=');
    if (idx === -1) continue;
    if (part.slice(0, idx).trim() === name) return part.slice(idx + 1).trim();
  }
  return undefined;
}

export function createBleServer(
  controller: VerifiedController,
  library = new LocalLibrary(),
  options: {
    persistMesh?: (config: MeshConfig) => void;
    dashboard?: DashboardStore;
    luxCalibration?: MaxLuxCalibration;
    luxByModel?: Partial<Record<MeshConfig['lights'][number]['model'], MaxLuxCalibration>>;
    luxByLight?: Record<string, MaxLuxCalibration>;
    modifierByLight?: Record<string, string>;
    circadianStatus?: () => Promise<CircadianDashboardStatus>;
    circadianTable?: (params: URLSearchParams) => Promise<CircadianScheduleTable>;
    updateCircadianSettings?: (value: Record<string, unknown>) => Promise<CircadianDashboardStatus>;
    circadianTick?: () => Promise<CircadianDashboardStatus>;
    monitor?: boolean;
    dashboardReadbackTimeoutMs?: number;
    dashboardDir?: string;
    apiKey?: string;
  } = {}
) {
  const dashboard =
    options.dashboard ??
    new DashboardStore(
      undefined,
      controller.config.lights.map((light) => light.key)
    );
  const fanTargets = (targets: 'all' | string[], includeDisconnected = false): string[] => {
    if (targets === 'all') {
      const keys = includeDisconnected
        ? controller.config.lights.map((light) => light.key)
        : controller.connectedLightKeys();
      if (!includeDisconnected && !keys.length && controller.config.lights.length)
        throw new Error('All fixtures are marked disconnected (away); reconnect a fixture first');
      return keys;
    }
    return [
      ...new Set(
        targets.flatMap((key) => {
          if (!key.startsWith('group:')) return [key];
          const group = library.group(key);
          if (includeDisconnected) return group.members;
          const connected = group.members.filter((member) => !controller.isDisconnected(member));
          if (group.members.length && !connected.length)
            throw new Error(
              `All fixtures in group ${group.name} are marked disconnected (away); reconnect a fixture first`
            );
          return connected;
        })
      ),
    ];
  };
  const programs = new Programs(controller, fanTargets);
  let streamsClosed = false;
  const readyListeners = new Set<() => void>();
  const notifyReadyListeners = () => {
    for (const listener of [...readyListeners]) listener();
  };
  const waitForReady = async (waitMs: number, signal?: AbortSignal): Promise<void> => {
    if (waitMs <= 0 || controller.link.ready || streamsClosed || signal?.aborted) return;
    await new Promise<void>((resolve) => {
      let settled = false;
      let fallback: ReturnType<typeof setInterval> | undefined;
      let unsubscribeLink: (() => void) | undefined;
      const finish = () => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        if (fallback) clearInterval(fallback);
        readyListeners.delete(check);
        unsubscribeLink?.();
        signal?.removeEventListener('abort', finish);
        resolve();
      };
      const check = () => {
        if (controller.link.ready || streamsClosed || signal?.aborted) finish();
      };
      const timer = setTimeout(finish, waitMs);
      readyListeners.add(check);
      unsubscribeLink = controller.link.subscribeReady?.(check);
      if (!unsubscribeLink) {
        // Fallback for mock MeshLink implementations without subscribeReady notifications.
        fallback = setInterval(check, 25);
      }
      signal?.addEventListener('abort', finish, { once: true });
      check();
    });
  };
  const sseClients = new Map<ServerResponse, NodeJS.Timeout>();
  const broadcastFrame = (frame: string | Buffer) => {
    if (!sseClients.size) return;
    for (const [client, keepalive] of [...sseClients]) {
      if (client.destroyed || client.writableEnded) {
        clearInterval(keepalive);
        sseClients.delete(client);
        continue;
      }
      client.write(frame);
    }
  };
  const broadcastEvent = (event: string, data: unknown) => {
    if (!sseClients.size) return;
    broadcastFrame(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
  };
  const closeStreams = () => {
    streamsClosed = true;
    notifyReadyListeners();
    for (const [client, keepalive] of [...sseClients]) {
      clearInterval(keepalive);
      if (!client.destroyed && !client.writableEnded) client.end();
    }
    sseClients.clear();
  };
  const configuredApiKey = options.apiKey?.trim() ? options.apiKey : undefined;
  const hasValidCredentials = (request: IncomingMessage): boolean => {
    if (!configuredApiKey) return true;
    const auth = request.headers.authorization;
    if (auth?.startsWith('Bearer ') && safeEqual(auth.slice(7), configuredApiKey)) return true;
    const cookie = readCookie(request.headers.cookie, SESSION_COOKIE);
    if (cookie && safeEqual(cookie, sessionTokenFor(configuredApiKey))) return true;
    return false;
  };
  const isAuthorized = (request: IncomingMessage, route: string): boolean => {
    if (!configuredApiKey) return true;
    if (route === '/dashboard/auth') return true;
    if (
      request.method === 'GET' &&
      [
        '/',
        '/dashboard',
        '/dashboard.css',
        '/dashboard.js',
        '/favicon.svg',
        '/fonts/atkinson-hyperlegible-next-latin-400.woff2',
        '/fonts/atkinson-hyperlegible-next-latin-700.woff2',
      ].includes(route)
    ) {
      return true;
    }
    return hasValidCredentials(request);
  };
  const calibrationFor = (key: string, model: MeshConfig['lights'][number]['model']) => {
    const byLight = options.luxByLight?.[key];
    if (byLight !== undefined) return byLight;
    const modifier = options.modifierByLight?.[key];
    if (modifier) {
      const modCurve = modifierLuxFor(model, modifier);
      if (modCurve !== undefined) return modCurve;
    }
    return options.luxByModel?.[model] ?? DEFAULT_MAX_LUX_BY_MODEL[model] ?? options.luxCalibration;
  };
  let statusRefresh: Promise<ReturnType<DashboardStore['saveStatus']>> | undefined;
  let lastLiveStatusAt = 0;
  const DASHBOARD_FRESH_STATUS_MS = 15_000;
  const invalidateLiveStatus = () => {
    lastLiveStatusAt = 0;
  };
  const refreshStatus = () => {
    if (statusRefresh) return statusRefresh;
    const signal = AbortSignal.timeout(15_000);
    const keys = controller.connectedLightKeys();
    const refresh = (async () => {
      const { lighting, fans } = keys.length
        ? await controller.dashboardSnapshot(keys, signal)
        : { lighting: {}, fans: {} };
      const simulatedCct = Object.fromEntries(
        controller.config.lights.map((light) => {
          const caps = capabilities(light);
          const state = lighting[light.key];
          return [
            light.key,
            state ? (simulatedCctForState(state, caps.cct_min, caps.cct_max, light.model) ?? null) : null,
          ];
        })
      );
      const saved = dashboard.saveStatus({
        version: 1,
        updatedAt: new Date().toISOString(),
        connected: controller.link.ready,
        lighting,
        fans,
        simulatedCct,
        estimatedLux: Object.fromEntries(
          controller.config.lights.map((light) => {
            const state = lighting[light.key];
            return [
              light.key,
              state
                ? estimateLux(calibrationFor(light.key, light.model), state, simulatedCct[light.key] ?? undefined)
                : null,
            ];
          })
        ),
      });
      lastLiveStatusAt = Date.now();
      const sseFrame = dashboard.getStatusSseFrame();
      if (sseFrame) broadcastFrame(sseFrame);
      else broadcastEvent('status', saved);
      notifyReadyListeners();
      return saved;
    })();
    statusRefresh = refresh;
    void refresh.then(
      () => {
        statusRefresh = undefined;
        notifyReadyListeners();
      },
      () => {
        statusRefresh = undefined;
        notifyReadyListeners();
      }
    );
    return refresh;
  };
  const manual = async (keys: string[], action: string, args: Record<string, unknown>) => {
    if (!keys.length || new Set(keys).size !== keys.length)
      throw new Error('Manual control requires unique, nonempty targets');
    for (const key of keys) {
      const light = controller.config.lights.find((item) => item.key === key);
      if (!light) throw new Error(`Unknown fixture ${key}`);
      validateAction(light, action, args);
    }
    await programs.cancelTargets(keys);
  };
  const stopForFan = async (keys: string[], mode: unknown, rpm: unknown) => {
    if (mode === undefined) return;
    const selected = parseFanMode(mode);
    validateFanRpm(selected, rpm);
    if (selected !== 'off' && !(selected === 'manual' && rpm === 0)) return;
    const states = await controller.fans(keys);
    for (const [key, state] of Object.entries(states)) {
      if (!state.supported[selected]) throw new Error(`${key} does not advertise ${selected} fan mode`);
      if (state.highTemperature) throw new Error(`${key}: Thermal protection is active`);
    }
    await programs.cancelTargets(keys);
  };
  let healthCache:
    | {
        connected: boolean;
        connection: ConnectionStatus | undefined;
        meshConfig: boolean;
        lightsRef: MeshConfig['lights'];
        lightsLen: number;
        controllerGen: number;
        libraryGen: number;
        buffer: Buffer;
      }
    | undefined;
  const getHealthJson = (): Buffer => {
    const connected = controller.link.ready;
    const connection = controller.link.connectionStatus;
    const meshConfig = !!controller.link.configuration;
    const lightsRef = controller.config.lights;
    const lightsLen = lightsRef.length;
    const controllerGen = controller.healthGeneration;
    const libraryGen = library.healthGeneration;
    if (
      healthCache &&
      healthCache.connected === connected &&
      healthCache.meshConfig === meshConfig &&
      healthCache.lightsRef === lightsRef &&
      healthCache.lightsLen === lightsLen &&
      healthCache.controllerGen === controllerGen &&
      healthCache.libraryGen === libraryGen &&
      sameConnectionStatus(healthCache.connection, connection)
    ) {
      return healthCache.buffer;
    }
    const payload = {
      ok: true,
      daemon: true,
      protocolVersion: 2,
      connected,
      connection,
      features: {
        state: true,
        verifiedCommands: true,
        toggle: true,
        gm: true,
        fan: true,
        fanTargets: true,
        fanManualRpm: true,
        automaticCct: true,
        productInfo: true,
        transitions: true,
        effectTrigger: true,
        meshConfig,
        desktopImport: true,
        programs: true,
        effects: true,
        color: true,
        relative: true,
        batch: true,
        library: true,
        fade: true,
        dashboard: true,
        dashboardStatus: true,
        events: true,
        circadianDashboard: !!options.circadianStatus,
        circadianTable: !!options.circadianTable,
        circadianSettings: !!options.updateCircadianSettings,
        circadianTick: !!options.circadianTick,
        deviceDisconnect: true,
        effectAnimationSpeed: true,
        savedTargetSelection: true,
      },
      lights: lightsRef.map((light) => ({
        key: light.key,
        name: light.name,
        mac: light.mac,
        address: light.address,
        model: light.model,
        disconnected: controller.isDisconnected(light.key),
        capabilities: capabilities(light),
        luxCalibration: calibrationFor(light.key, light.model),
      })),
      groups: library.groups(),
    };
    const buffer = Buffer.from(JSON.stringify(payload), 'utf8');
    healthCache = {
      connected,
      connection: connection ? { ...connection } : undefined,
      meshConfig,
      lightsRef,
      lightsLen,
      controllerGen,
      libraryGen,
      buffer,
    };
    return buffer;
  };
  const server = createServer(async (request, response) => {
    const send = (
      status: number,
      contentType: string,
      value: string | Buffer,
      cache = 'no-store',
      extraHeaders?: Record<string, string>
    ) => {
      if (!response.destroyed) {
        const headers: Record<string, string | number> = {
          'content-type': contentType,
          'cache-control': cache,
          'content-security-policy': CSP_HEADER,
          'referrer-policy': 'no-referrer',
          'x-content-type-options': 'nosniff',
          'x-frame-options': 'DENY',
          ...extraHeaders,
        };
        if (Buffer.isBuffer(value)) headers['content-length'] = value.length;
        if (streamsClosed) headers.connection = 'close';
        response.writeHead(status, headers);
        response.end(value);
      }
    };
    const reply = (status: number, value: unknown, extraHeaders?: Record<string, string>) =>
      send(status, 'application/json', JSON.stringify(value), 'no-store', extraHeaders);
    const replyBuffer = (status: number, value: Buffer, extraHeaders?: Record<string, string>) =>
      send(status, 'application/json', value, 'no-store', extraHeaders);
    const cancellation = new AbortController();
    response.on('close', () => {
      if (!response.writableEnded) cancellation.abort(new Error('HTTP client disconnected'));
    });
    try {
      const origin = request.headers.origin;
      const fetchSite = request.headers['sec-fetch-site'];
      const forwardedProto = request.headers['x-forwarded-proto'];
      const firstProto = (Array.isArray(forwardedProto) ? forwardedProto[0] : forwardedProto)?.split(',')[0]?.trim();
      const scheme = firstProto?.toLowerCase() === 'https' ? 'https' : 'http';
      const expectedOrigin = request.headers.host ? `${scheme}://${request.headers.host}` : undefined;
      if (
        (origin && (!expectedOrigin || origin !== expectedOrigin)) ||
        (fetchSite && fetchSite !== 'same-origin' && fetchSite !== 'none')
      ) {
        reply(403, { ok: false, error: 'Browser-origin requests are not permitted' });
        return;
      }
      const parsedUrl = new URL(request.url ?? '/', 'http://localhost');
      const route = parsedUrl.pathname;
      if (!isAuthorized(request, route)) {
        reply(
          401,
          { ok: false, error: 'Missing or invalid BLE API key', authRequired: true },
          { 'www-authenticate': 'Bearer' }
        );
        return;
      }
      if (route === '/dashboard/auth') {
        if (request.method === 'GET') {
          reply(200, {
            ok: true,
            result: { authRequired: !!configuredApiKey, authenticated: hasValidCredentials(request) },
          });
          return;
        }
        if (request.method === 'POST') {
          if (!configuredApiKey) {
            reply(200, { ok: true, result: { authRequired: false, authenticated: true } });
            return;
          }
          const body = DashboardAuthBodySchema.parse(await bodyOf(request));
          if (!safeEqual(body.apiKey, configuredApiKey)) {
            reply(
              401,
              { ok: false, error: 'Missing or invalid BLE API key', authRequired: true },
              { 'www-authenticate': 'Bearer' }
            );
            return;
          }
          const secure = scheme === 'https' ? '; Secure' : '';
          reply(
            200,
            { ok: true, result: { authRequired: true, authenticated: true } },
            {
              'set-cookie': `${SESSION_COOKIE}=${sessionTokenFor(configuredApiKey)}; HttpOnly; SameSite=Strict; Path=/${secure}`,
            }
          );
          return;
        }
        if (request.method === 'DELETE') {
          reply(
            200,
            { ok: true, result: { authenticated: false } },
            { 'set-cookie': `${SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0` }
          );
          return;
        }
      }
      if (request.method === 'GET' && route === '/events') {
        const closing = streamsClosed;
        if (!closing) {
          request.setTimeout(0);
          response.setTimeout(0);
        }
        response.writeHead(200, {
          'content-type': 'text/event-stream; charset=utf-8',
          'cache-control': 'no-cache',
          connection: closing ? 'close' : 'keep-alive',
          'x-accel-buffering': 'no',
          'content-security-policy': CSP_HEADER,
          'referrer-policy': 'no-referrer',
          'x-content-type-options': 'nosniff',
          'x-frame-options': 'DENY',
        });
        if (closing) {
          response.end();
          return;
        }
        response.write(dashboard.getStatusSseFrame() ?? SSE_CONNECTED_FRAME);
        const keepalive = setInterval(() => {
          if (!response.destroyed && !response.writableEnded) response.write(SSE_KEEPALIVE_FRAME);
        }, SSE_KEEPALIVE_MS);
        keepalive.unref();
        sseClients.set(response, keepalive);
        response.on('close', () => {
          clearInterval(keepalive);
          sseClients.delete(response);
        });
        return;
      }
      if (
        request.method === 'GET' &&
        (route === '/dashboard' || (route === '/' && request.headers.accept?.includes('text/html')))
      ) {
        send(200, 'text/html; charset=utf-8', readDashboardAsset('dashboard.html', options.dashboardDir));
        return;
      }
      if (request.method === 'GET' && route === '/dashboard.css') {
        send(200, 'text/css; charset=utf-8', readDashboardAsset('dashboard.css', options.dashboardDir));
        return;
      }
      if (request.method === 'GET' && route === '/dashboard.js') {
        send(200, 'text/javascript; charset=utf-8', readDashboardAsset('dashboard.js', options.dashboardDir));
        return;
      }
      if (request.method === 'GET' && route === '/favicon.svg') {
        send(
          200,
          'image/svg+xml; charset=utf-8',
          readDashboardAsset('favicon.svg', options.dashboardDir),
          'public, max-age=86400'
        );
        return;
      }
      if (
        request.method === 'GET' &&
        (route === '/fonts/atkinson-hyperlegible-next-latin-400.woff2' ||
          route === '/fonts/atkinson-hyperlegible-next-latin-700.woff2')
      ) {
        send(
          200,
          'font/woff2',
          readDashboardBinaryAsset(
            route.slice(1) as
              | 'fonts/atkinson-hyperlegible-next-latin-400.woff2'
              | 'fonts/atkinson-hyperlegible-next-latin-700.woff2',
            options.dashboardDir
          ),
          'public, max-age=31536000, immutable'
        );
        return;
      }
      if (route === '/dashboard/settings') {
        if (request.method === 'GET') {
          replyBuffer(200, dashboard.getSettingsJson());
          return;
        }
        if (request.method === 'POST') {
          reply(200, {
            ok: true,
            result: dashboard.updateSettings(
              await bodyOf(request),
              controller.config.lights.map((light) => light.key)
            ),
          });
          return;
        }
      }
      if (route === '/dashboard/status-cache' && request.method === 'GET') {
        const cached = dashboard.getStatusJson();
        if (!cached) throw new Error('No dashboard status has been observed yet');
        replyBuffer(200, cached);
        return;
      }
      if (route === '/dashboard/circadian/table' && request.method === 'GET') {
        if (!options.circadianTable) throw new Error('Circadian schedule table is unavailable');
        reply(200, { ok: true, result: await options.circadianTable(parsedUrl.searchParams) });
        return;
      }
      if (route === '/dashboard/circadian' && request.method === 'GET') {
        if (!options.circadianStatus) throw new Error('Circadian dashboard status is unavailable');
        reply(200, { ok: true, result: await options.circadianStatus() });
        return;
      }
      if (route === '/dashboard/circadian/settings' && request.method === 'POST') {
        if (!options.updateCircadianSettings) throw new Error('Circadian settings are unavailable');
        const updated = await options.updateCircadianSettings(await bodyOf(request));
        broadcastEvent('changed', { topic: 'circadian' });
        reply(200, { ok: true, result: updated });
        return;
      }
      if (route === '/dashboard/circadian/tick' && request.method === 'POST') {
        if (!options.circadianTick) throw new Error('Circadian tick is unavailable');
        const updated = await options.circadianTick();
        broadcastEvent('changed', { topic: 'circadian' });
        reply(200, { ok: true, result: updated });
        return;
      }
      if (route === '/dashboard/status' && request.method === 'GET') {
        try {
          const result = await deadline(
            refreshStatus(),
            options.dashboardReadbackTimeoutMs ?? 2000,
            'Dashboard readback'
          );
          reply(200, { ok: true, verified: true, result });
        } catch (error) {
          const cached = error instanceof DeadlineError ? dashboard.getStatus() : undefined;
          if (cached && Date.now() - lastLiveStatusAt <= DASHBOARD_FRESH_STATUS_MS) {
            reply(200, { ok: true, verified: true, result: cached });
            return;
          }
          throw error;
        }
        return;
      }
      if (request.method === 'GET' && (route === '/' || route === '/lights' || route === '/health')) {
        if (route === '/health') {
          const waitParam = parsedUrl.searchParams.get('wait');
          if (waitParam !== null) {
            const parsedWait = /^\d+$/.test(waitParam) ? Number(waitParam) : Number.NaN;
            if (!Number.isFinite(parsedWait) || parsedWait < 0)
              throw new Error('wait must be a non-negative integer in milliseconds');
            const waitMs = Math.min(parsedWait, 60_000);
            if (waitMs > 0 && !controller.link.ready) {
              request.setTimeout(0);
              response.setTimeout(0);
              await waitForReady(waitMs, cancellation.signal);
            }
          }
        }
        replyBuffer(200, getHealthJson());
        return;
      }
      if (route === '/effects' && request.method === 'GET') {
        reply(200, {
          ok: true,
          result: [...new Set(controller.config.lights.flatMap((light) => capabilities(light).effects))],
        });
        return;
      }
      if (route === '/programs') {
        if (request.method === 'GET') {
          reply(200, { ok: true, result: programs.list() });
          return;
        }
        if (request.method === 'POST') {
          reply(202, { ok: true, result: await programs.start(await bodyOf(request, 65536)) });
          invalidateLiveStatus();
          return;
        }
      }
      const sample = /^\/programs\/([^/]+)\/sample$/.exec(route);
      if (sample && request.method === 'POST') {
        programs.sample(decodeURIComponent(sample[1]), await bodyOf(request));
        reply(200, { ok: true, result: { accepted: true } });
        return;
      }
      const program = /^\/programs\/([^/]+)$/.exec(route);
      if (program) {
        if (request.method === 'GET') {
          reply(200, { ok: true, result: programs.get(decodeURIComponent(program[1])) });
          return;
        }
        if (request.method === 'DELETE') {
          reply(200, { ok: true, result: await programs.stop(decodeURIComponent(program[1])) });
          invalidateLiveStatus();
          return;
        }
      }
      if (route === '/desktop/import' && request.method === 'POST') {
        const body = DesktopImportBodySchema.parse(await bodyOf(request));
        const report = planDesktopImport(body.database, controller.config, body.prefix);
        if (body.apply && report.errors.length && !body.allowPartial)
          throw new Error(`Import has unresolved entries: ${report.errors.join('; ')}`);
        let changes: unknown;
        try {
          changes = library.importLibrary(report.plan, body.apply, body.replace);
        } catch (error) {
          if (body.apply) throw error;
          report.errors.push((error as Error).message);
        }
        reply(200, { ok: true, result: { ...report, valid: report.errors.length === 0, changes } });
        return;
      }
      if (route === '/mesh/inspect' && request.method === 'GET') {
        reply(200, { ok: true, verified: true, result: await controller.nativeGroup(library, undefined, 'inspect') });
        return;
      }
      if (route === '/mesh/discover' && request.method === 'GET') {
        reply(200, { ok: true, result: await controller.discoverUnprovisioned() });
        return;
      }
      if (route === '/mesh/keys' && request.method === 'POST') {
        if (!options.persistMesh) throw new Error('Private mesh persistence is unavailable');
        const body = MeshKeysBodySchema.parse(await bodyOf(request));
        const imported = await controller.importDeviceKeys(body.database, options.persistMesh);
        reply(200, { ok: true, result: { imported } });
        return;
      }
      if (route === '/overrides' && request.method === 'POST') {
        const body = OverridesBodySchema.parse(await bodyOf(request));
        const keys = fanTargets(body.targets, true);
        if (body.minutes !== undefined) await programs.cancelTargets(keys);
        const raw =
          body.minutes === undefined
            ? controller.overrideStatus(keys)
            : await controller.override(keys, body.minutes === 'never' ? null : body.minutes, cancellation.signal);
        const result = Object.fromEntries(
          Object.entries(raw).map(([key, ms]) => [key, ms >= NO_EXPIRY ? 'never' : ms])
        );
        if (body.minutes !== undefined) broadcastEvent('changed', { topic: 'overrides' });
        reply(200, { ok: true, result });
        return;
      }
      if (route === '/transition' && request.method === 'POST') {
        const body = TransitionBodySchema.parse(await bodyOf(request));
        await manual(fanTargets(body.targets), body.action, body.args);
        const transitionResult = await controller.transition(
          fanTargets(body.targets),
          body.action,
          body.args,
          body.seconds,
          cancellation.signal
        );
        invalidateLiveStatus();
        reply(200, { ok: true, verified: true, result: transitionResult });
        return;
      }
      const disconnect = /^\/lights\/([^/]+)\/disconnect$/.exec(route);
      if (disconnect && request.method === 'POST') {
        EmptyObjectBodySchema.parse(await bodyOf(request));
        const key = decodeURIComponent(disconnect[1]);
        await programs.cancelTargets([key]);
        const result = controller.disconnectLight(key);
        invalidateLiveStatus();
        broadcastEvent('changed', { topic: 'metadata' });
        broadcastEvent('changed', { topic: 'status' });
        reply(200, { ok: true, result });
        return;
      }
      const reconnect = /^\/lights\/([^/]+)\/reconnect$/.exec(route);
      if (reconnect && request.method === 'POST') {
        const body = ReconnectBodySchema.parse(await bodyOf(request));
        const key = decodeURIComponent(reconnect[1]);
        const result = await controller.reconnectLight(key, body.force ?? false, cancellation.signal);
        invalidateLiveStatus();
        broadcastEvent('changed', { topic: 'metadata' });
        broadcastEvent('changed', { topic: 'status' });
        reply(200, { ok: true, verified: result.verified, result });
        return;
      }
      const automatic = /^\/lights\/([^/]+)\/auto-cct$/.exec(route);
      if (automatic && request.method === 'POST') {
        const result = await controller.automaticCct(
          decodeURIComponent(automatic[1]),
          await bodyOf(request),
          cancellation.signal
        );
        if (!result.skipped) invalidateLiveStatus();
        reply(200, { ok: true, verified: !result.skipped, result });
        return;
      }
      const information = /^\/lights\/([^/]+)\/info$/.exec(route);
      if (information && request.method === 'GET') {
        const key = decodeURIComponent(information[1]);
        if (key.startsWith('group:')) {
          const keys = fanTargets([key]);
          if (!keys.length) throw new Error('Group has no fixtures');
          const result: Record<string, unknown> = {};
          for (const member of keys) result[member] = await controller.productInfo(member);
          reply(200, { ok: true, verified: true, result });
          return;
        }
        reply(200, {
          ok: true,
          verified: true,
          result: await controller.productInfo(decodeURIComponent(information[1])),
        });
        return;
      }
      if (route === '/fans' && (request.method === 'GET' || request.method === 'POST')) {
        const body =
          request.method === 'GET' ? { targets: 'all' as const } : FansBodySchema.parse(await bodyOf(request));
        await stopForFan(
          fanTargets(body.targets),
          'mode' in body ? body.mode : undefined,
          'rpm' in body ? body.rpm : undefined
        );
        const states = await controller.fans(
          fanTargets(body.targets),
          'mode' in body ? body.mode : undefined,
          cancellation.signal,
          'rpm' in body ? body.rpm : undefined
        );
        if (request.method === 'POST') invalidateLiveStatus();
        reply(200, { ok: true, verified: true, result: { states } });
        return;
      }
      if (route === '/batch' && request.method === 'POST') {
        const body = BatchBodySchema.parse(await bodyOf(request));
        const keys = fanTargets(body.targets);
        await manual(keys, body.action, body.args);
        const result = await controller.batch(keys, body.action, body.args, body.broadcast, cancellation.signal);
        invalidateLiveStatus();
        reply(200, { ok: true, verified: true, result });
        return;
      }
      if (route === '/fade' && request.method === 'POST') {
        const body = FadeBodySchema.parse(await bodyOf(request));
        const keys = fanTargets(body.targets);
        await manual(keys, 'brightness', { value: body.brightness });
        const fadeResult = await controller.fade(keys, body.brightness, body.seconds, cancellation.signal);
        invalidateLiveStatus();
        reply(200, { ok: true, verified: true, result: fadeResult });
        return;
      }
      const libraryRoute = /^\/library\/(scenes|presets|quickshots)(?:\/([^/]+)(?:\/(recall))?)?$/.exec(route);
      if (libraryRoute) {
        const collection = libraryRoute[1] as LibraryCollection;
        const key = libraryRoute[2] ? decodeURIComponent(libraryRoute[2]) : undefined;
        if (request.method === 'GET') {
          if (key) reply(200, { ok: true, result: library.find(collection, key) });
          else replyBuffer(200, library.listJson(collection));
          return;
        }
        if (key && request.method === 'DELETE') {
          library.delete(collection, key);
          reply(200, { ok: true, result: { deleted: key } });
          return;
        }
        if (request.method === 'POST') {
          if (key && libraryRoute[3] === 'recall') {
            const body = LibraryRecallBodySchema.parse(await bodyOf(request));
            const saved = library.find(collection, key);
            if (body.target && (collection !== 'presets' || Object.keys(saved.states).length !== 1))
              throw new Error('Only a single-fixture preset can be retargeted');
            const states = (() => {
              if (body.target) return { [body.target]: Object.values(saved.states)[0] };
              const entries = Object.entries(saved.states);
              if (entries.length > 1) {
                const connected = Object.fromEntries(entries.filter(([k]) => !controller.isDisconnected(k)));
                if (!Object.keys(connected).length)
                  throw new Error(
                    `All fixtures in ${saved.name} are marked disconnected (away); reconnect a fixture first`
                  );
                return connected;
              }
              return saved.states;
            })();
            await programs.cancelTargets(Object.keys(states));
            const result =
              body.seconds === undefined
                ? await controller.restore(states, cancellation.signal)
                : await controller.transitionScene(states, body.seconds, cancellation.signal);
            invalidateLiveStatus();
            reply(200, { ok: true, verified: true, result });
            return;
          }
          const body = LibrarySaveBodySchema.parse(await bodyOf(request));
          const existing = key ? library.find(collection, key) : undefined;
          const states = await controller.snapshot(
            body.keys !== undefined ? fanTargets(body.keys) : existing ? Object.keys(existing.states) : undefined
          );
          cancellation.signal.throwIfAborted();
          const result = library.save(collection, body.name ?? existing?.name, states, key);
          reply(200, { ok: true, result });
          return;
        }
      }
      const groupRoute = /^\/groups(?:\/([^/]+)(?:\/(members|rename|native))?)?$/.exec(route);
      if (groupRoute) {
        const key = groupRoute[1] ? decodeURIComponent(groupRoute[1]) : undefined;
        if (request.method === 'GET') {
          if (key) reply(200, { ok: true, result: library.group(key) });
          else replyBuffer(200, library.groupsJson());
          return;
        }
        if (key && request.method === 'DELETE') {
          if (library.group(key).native) await controller.nativeGroup(library, key, 'disable');
          library.deleteGroup(key);
          reply(200, { ok: true, result: { deleted: key } });
          return;
        }
        if (request.method === 'POST') {
          if (key && groupRoute[2] === 'native') {
            const body = GroupNativeBodySchema.parse(await bodyOf(request));
            reply(200, {
              ok: true,
              verified: true,
              result: await controller.nativeGroup(library, key, body.action, body.address),
            });
            return;
          }
          if (key && groupRoute[2] === 'members') {
            const body = GroupMembersBodySchema.parse(await bodyOf(request));
            if (!controller.config.lights.some((light) => light.key === body.member))
              throw new Error(`Unknown fixture: ${body.member}`);
            if (library.group(key).native)
              await controller.nativeGroup(library, key, body.remove ? 'remove' : 'add', body.member);
            else library.updateGroup(key, body.member, body.remove ?? false);
            reply(200, { ok: true, result: library.group(key) });
          } else {
            const body = GroupNameBodySchema.parse(await bodyOf(request));
            if (
              body.name.trim().toLowerCase() === 'all' ||
              controller.config.lights.some((light) =>
                [light.key, light.name].some((value) => value.toLowerCase() === body.name.trim().toLowerCase())
              )
            ) {
              throw new Error('Group names must be distinct from all and physical fixture names/keys');
            }
            reply(200, {
              ok: true,
              result:
                key && groupRoute[2] === 'rename'
                  ? library.renameGroup(key, body.name)
                  : library.createGroup(body.name),
            });
          }
          return;
        }
      }
      const match = /^\/lights\/([^/]+)\/([a-z-]+)$/.exec(route);
      if (!match || (request.method !== 'POST' && !(request.method === 'GET' && ['state', 'fan'].includes(match[2])))) {
        reply(404, { ok: false, error: 'Unknown BLE API route' });
        return;
      }
      const body = request.method === 'GET' ? {} : await bodyOf(request);
      const key = decodeURIComponent(match[1]);
      if (!['state', 'fan'].includes(match[2])) await manual(fanTargets([key]), match[2], body);
      let result: unknown;
      if (match[2] === 'fan') {
        const args = LightFanBodySchema.parse(body);
        await stopForFan(fanTargets([key]), args.mode, args.rpm);
        result = key.startsWith('group:')
          ? { states: await controller.fans(fanTargets([key]), args.mode, cancellation.signal, args.rpm) }
          : await controller.fan(key, args.mode, cancellation.signal, args.rpm);
      } else if (key.startsWith('group:')) {
        const group = library.group(key);
        const members = fanTargets([key]);
        if (match[2] === 'state') result = await controller.snapshot(members, false);
        else
          result = await controller.batch(
            members,
            match[2],
            body,
            false,
            cancellation.signal,
            group.native?.status === 'ready' ? group.native.address : undefined
          );
      } else result = await controller.execute(key, match[2], body, cancellation.signal);
      if (request.method === 'POST') {
        invalidateLiveStatus();
        broadcastEvent('changed', { topic: 'status' });
      }
      reply(200, { ok: true, verified: true, result });
    } catch (error) {
      console.error(`BLE API request failed: ${(error as Error).message}`);
      const unavailable = error instanceof BleUnavailableError || error instanceof DeadlineError;
      if (error instanceof BleUnavailableError)
        response.setHeader('retry-after', Math.max(1, Math.ceil(error.retryAfterMs / 1000)));
      reply(unavailable ? 503 : 400, { ok: false, error: (error as Error).message });
    }
  });
  server.requestTimeout = 10_000;
  server.headersTimeout = 10_000;
  server.keepAliveTimeout = 65_000;
  let monitoring = false;
  let monitorTimer: NodeJS.Timeout | undefined;
  const monitor = async () => {
    try {
      await refreshStatus();
    } catch (error) {
      console.error(`BLE background readback unavailable: ${(error as Error).message}`);
    } finally {
      if (monitoring)
        monitorTimer = setTimeout(
          monitor,
          Math.max(10_000, (controller.link.connectionStatus?.nextRetryAt ?? 0) - Date.now())
        );
    }
  };
  const stopMonitoring = () => {
    monitoring = false;
    clearTimeout(monitorTimer);
    closeStreams();
  };
  server.on('listening', () => {
    if (options.monitor) {
      monitoring = true;
      void monitor();
    }
  });
  server.on('close', () => {
    stopMonitoring();
    void programs.close().catch((error) => console.error(`Program shutdown failed: ${(error as Error).message}`));
  });
  return Object.assign(server, { stopPrograms: () => programs.close(), stopMonitoring, closeStreams });
}
