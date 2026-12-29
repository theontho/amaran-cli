import net from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';
import tls from 'node:tls';

export interface SseEvent {
  event: string;
  data: string;
}

const SSE_MAX_LINE_BYTES = 1_048_576;
const SSE_MAX_DATA_LINES = 1024;
const MQTT_MAX_CONCURRENT_COMMANDS = 6;
const MQTT_MAX_PENDING_PER_LIGHT = 8;
const MQTT_BATCH_WINDOW_MS = 18;
const MQTT_MAX_BATCH_TARGETS = 64;
const MQTT_SUBSCRIBE_BATCH_SIZE = 64;
const MQTT_MAX_FRAME_BYTES = 16 * 1024 * 1024;
const SELF_CHANGED_GRACE_MS = 250;

class DaemonHttpError extends Error {
  constructor(
    message: string,
    readonly status: number
  ) {
    super(message);
  }
}

class AsyncSemaphore {
  private available: number;
  private waiters: Array<() => void> = [];

  constructor(permits: number) {
    this.available = permits;
  }

  async acquire(): Promise<() => void> {
    if (this.available > 0) {
      this.available--;
    } else {
      await new Promise<void>((resolve) => this.waiters.push(resolve));
    }
    let released = false;
    return () => {
      if (released) return;
      released = true;
      const next = this.waiters.shift();
      if (next) next();
      else this.available++;
    };
  }
}

function canonicalActionKey(cmd: PlannedDaemonCall): string {
  const keys = Object.keys(cmd.body).sort();
  const canonical: Record<string, unknown> = {};
  for (const k of keys) canonical[k] = cmd.body[k];
  return `${cmd.action}:${JSON.stringify(canonical)}`;
}

export class SseParser {
  private buffer = '';
  private eventName = 'message';
  private dataLines: string[] = [];

  feed(chunk: string): SseEvent[] {
    if (this.buffer.length + chunk.length > SSE_MAX_LINE_BYTES && !chunk.includes('\n')) {
      this.buffer = '';
      this.eventName = 'message';
      this.dataLines = [];
      return [];
    }
    this.buffer += chunk;
    const events: SseEvent[] = [];
    for (;;) {
      const nl = this.buffer.indexOf('\n');
      if (nl === -1) {
        if (this.buffer.length > SSE_MAX_LINE_BYTES) {
          this.buffer = '';
          this.eventName = 'message';
          this.dataLines = [];
        }
        break;
      }
      let line = this.buffer.slice(0, nl);
      this.buffer = this.buffer.slice(nl + 1);
      if (line.length > SSE_MAX_LINE_BYTES) {
        this.eventName = 'message';
        this.dataLines = [];
        continue;
      }
      if (line.endsWith('\r')) line = line.slice(0, -1);
      if (line === '') {
        if (this.dataLines.length > 0) {
          events.push({ event: this.eventName, data: this.dataLines.join('\n') });
        }
        this.eventName = 'message';
        this.dataLines = [];
        continue;
      }
      if (line.startsWith(':')) continue;
      const colon = line.indexOf(':');
      const field = colon === -1 ? line : line.slice(0, colon);
      let value = colon === -1 ? '' : line.slice(colon + 1);
      if (value.startsWith(' ')) value = value.slice(1);
      if (field === 'event') this.eventName = value || 'message';
      else if (field === 'data' && this.dataLines.length < SSE_MAX_DATA_LINES) this.dataLines.push(value);
    }
    return events;
  }
}

export interface BrokerEndpoint {
  host: string;
  port: number;
  useTls: boolean;
}

export interface BridgeLight {
  key: string;
  name: string;
  model: string;
  cctMin: number;
  cctMax: number;
  hsiSupport: boolean;
}

export interface MqttBridgeOptions {
  broker: string;
  username?: string;
  password?: string;
  clientId?: string;
  topicPrefix?: string;
  discoveryPrefix?: string;
  pollSeconds?: number;
  bleUrl?: string;
  bleApiKey?: string;
  signal?: AbortSignal;
  sseReconnectBaseMs?: number;
  sseReconnectMaxMs?: number;
  batchWindowMs?: number;
}

export interface PlannedDaemonCall {
  action: 'on' | 'off' | 'brightness' | 'cct' | 'hsi';
  body: Record<string, unknown>;
}

export function parseBrokerEndpoint(raw: string): BrokerEndpoint {
  const trimmed = raw.trim();
  if (!trimmed) throw new Error('MQTT broker address is required (--broker or AMARAN_MQTT_BROKER)');
  let useTls = false;
  let rest = trimmed;
  if (trimmed.startsWith('mqtts://')) {
    useTls = true;
    rest = trimmed.slice('mqtts://'.length);
  } else if (trimmed.startsWith('mqtt://')) {
    rest = trimmed.slice('mqtt://'.length);
  } else if (trimmed.startsWith('ssl://')) {
    useTls = true;
    rest = trimmed.slice('ssl://'.length);
  } else if (trimmed.startsWith('tcp://')) {
    rest = trimmed.slice('tcp://'.length);
  }
  rest = rest.split('/')[0] ?? rest;
  const defaultPort = useTls ? 8883 : 1883;
  const colon = rest.lastIndexOf(':');
  let host = rest;
  let port = defaultPort;
  if (colon !== -1) {
    host = rest.slice(0, colon).replace(/^\[|\]$/g, '');
    port = Number(rest.slice(colon + 1));
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      throw new Error(`Invalid MQTT port: ${rest.slice(colon + 1)}`);
    }
  }
  if (!host) throw new Error(`Invalid MQTT broker host: ${raw}`);
  return { host, port, useTls };
}

export function buildDiscoveryConfig(
  light: BridgeLight,
  topicPrefix = 'amaran',
  discoveryPrefix = 'homeassistant'
): { topic: string; payload: Record<string, unknown> } {
  const prefix = topicPrefix.replace(/^\/+|\/+$/g, '');
  const disc = discoveryPrefix.replace(/^\/+|\/+$/g, '');
  const uniqueId = `amaran_${light.key}`;
  return {
    topic: `${disc}/light/${uniqueId}/config`,
    payload: {
      unique_id: uniqueId,
      name: light.name,
      state_topic: `${prefix}/${light.key}/state`,
      command_topic: `${prefix}/${light.key}/set`,
      availability_topic: `${prefix}/status`,
      payload_available: 'online',
      payload_not_available: 'offline',
      schema: 'json',
      brightness: true,
      brightness_scale: 100,
      supported_color_modes: light.hsiSupport ? ['color_temp', 'hs'] : ['color_temp'],
      color_temp_kelvin: true,
      min_kelvin: light.cctMin,
      max_kelvin: light.cctMax,
      device: {
        identifiers: [uniqueId],
        manufacturer: 'Aputure Amaran',
        model: light.model,
        name: light.name,
      },
    },
  };
}

export function buildStatePayload(state: Record<string, unknown>): Record<string, unknown> {
  const sleep = Boolean(state.sleep);
  const intensity = typeof state.intensity === 'number' ? state.intensity : 0;
  const brightness = Math.max(0, Math.min(100, Math.round(intensity / 10)));
  const mode = typeof state.mode === 'string' ? state.mode : 'cct';
  const out: Record<string, unknown> = {
    state: sleep ? 'OFF' : 'ON',
    brightness,
  };
  if (mode === 'hsi') {
    out.color_mode = 'hs';
    out.color = {
      h: typeof state.hue === 'number' ? state.hue : 0,
      s: typeof state.sat === 'number' ? state.sat : 100,
    };
  } else {
    out.color_mode = 'color_temp';
    if (typeof state.cct === 'number') out.color_temp_kelvin = state.cct;
  }
  return out;
}

export function planDaemonCommand(payload: unknown, light: BridgeLight): PlannedDaemonCall {
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    throw new Error('Expected JSON object command payload');
  }
  const obj = payload as Record<string, unknown>;
  const stateStr = typeof obj.state === 'string' ? obj.state.toUpperCase() : undefined;
  if (stateStr === 'OFF') return { action: 'off', body: {} };

  const brightness =
    typeof obj.brightness === 'number' && Number.isFinite(obj.brightness)
      ? Math.max(0, Math.min(100, Math.round(obj.brightness)))
      : undefined;

  if (obj.color && typeof obj.color === 'object') {
    const color = obj.color as Record<string, unknown>;
    if (typeof color.h === 'number' && typeof color.s === 'number') {
      if (!light.hsiSupport) throw new Error(`${light.key} does not support HSI color`);
      const body: Record<string, unknown> = {
        hue: Math.round(((color.h % 360) + 360) % 360),
        saturation: Math.max(0, Math.min(100, Math.round(color.s))),
      };
      if (brightness !== undefined) body.brightness = brightness;
      return { action: 'hsi', body };
    }
  }

  let kelvin: number | undefined;
  if (typeof obj.color_temp_kelvin === 'number' && Number.isFinite(obj.color_temp_kelvin)) {
    kelvin = obj.color_temp_kelvin;
  } else if (typeof obj.color_temp === 'number' && Number.isFinite(obj.color_temp) && obj.color_temp > 0) {
    kelvin = Math.round(1_000_000 / obj.color_temp);
  }
  if (kelvin !== undefined) {
    const body: Record<string, unknown> = {
      kelvin: Math.max(light.cctMin, Math.min(light.cctMax, Math.round(kelvin))),
    };
    if (brightness !== undefined) body.brightness = brightness;
    return { action: 'cct', body };
  }

  if (brightness !== undefined) return { action: 'brightness', body: { value: brightness } };
  if (stateStr === 'ON') return { action: 'on', body: {} };

  throw new Error('MQTT command had no actionable state, brightness, color_temp, or color fields');
}

// ----- Minimal zero-dependency MQTT 3.1.1 packet codec -----

function encodeRemainingLength(length: number): Buffer {
  const bytes: number[] = [];
  let value = length;
  do {
    let digit = value % 128;
    value = Math.floor(value / 128);
    if (value > 0) digit |= 0x80;
    bytes.push(digit);
  } while (value > 0);
  return Buffer.from(bytes);
}

function encodeUtf8(value: string): Buffer {
  const data = Buffer.from(value, 'utf8');
  const len = Buffer.alloc(2);
  len.writeUInt16BE(data.length, 0);
  return Buffer.concat([len, data]);
}

function framePacket(headerByte: number, payload: Buffer): Buffer {
  return Buffer.concat([Buffer.from([headerByte]), encodeRemainingLength(payload.length), payload]);
}

export function encodeConnectPacket(opts: {
  clientId: string;
  username?: string;
  password?: string;
  willTopic?: string;
  willMessage?: string;
  keepAliveSeconds?: number;
}): Buffer {
  let flags = 0x02; // Clean session
  const parts: Buffer[] = [encodeUtf8(opts.clientId)];
  if (opts.willTopic) {
    flags |= 0x04 | 0x20; // Will flag + Will retain (QoS 0)
    parts.push(encodeUtf8(opts.willTopic), encodeUtf8(opts.willMessage ?? 'offline'));
  }
  if (opts.username) {
    flags |= 0x80;
    parts.push(encodeUtf8(opts.username));
    if (opts.password !== undefined) {
      flags |= 0x40;
      parts.push(encodeUtf8(opts.password));
    }
  }
  const keepAlive = Buffer.alloc(2);
  keepAlive.writeUInt16BE(opts.keepAliveSeconds ?? 30, 0);
  const variableHeader = Buffer.concat([encodeUtf8('MQTT'), Buffer.from([0x04, flags]), keepAlive]);
  return framePacket(0x10, Buffer.concat([variableHeader, ...parts]));
}

export function encodePublishPacket(topic: string, payload: string, retain = false): Buffer {
  const header = 0x30 | (retain ? 0x01 : 0x00);
  return framePacket(header, Buffer.concat([encodeUtf8(topic), Buffer.from(payload, 'utf8')]));
}

export function encodeSubscribePacket(packetId: number, topicOrTopics: string | readonly string[]): Buffer {
  const topics = typeof topicOrTopics === 'string' ? [topicOrTopics] : topicOrTopics;
  if (topics.length === 0) throw new Error('MQTT SUBSCRIBE requires at least one topic');
  const idBuf = Buffer.alloc(2);
  idBuf.writeUInt16BE(packetId & 0xffff, 0);
  const parts: Buffer[] = [idBuf];
  for (const topic of topics) {
    parts.push(encodeUtf8(topic), Buffer.from([0x00]));
  }
  return framePacket(0x82, Buffer.concat(parts));
}

export interface DecodedMqttPacket {
  type: number;
  flags: number;
  body: Buffer;
}

export function decodeMqttPackets(buffer: Buffer): { packets: DecodedMqttPacket[]; rest: Buffer } {
  const packets: DecodedMqttPacket[] = [];
  let offset = 0;
  while (offset + 2 <= buffer.length) {
    const header = buffer[offset];
    let multiplier = 1;
    let remaining = 0;
    let pos = offset + 1;
    let complete = false;
    while (pos < buffer.length && pos < offset + 5) {
      const byte = buffer[pos++];
      remaining += (byte & 0x7f) * multiplier;
      if ((byte & 0x80) === 0) {
        complete = true;
        break;
      }
      multiplier *= 128;
    }
    if (!complete && pos >= offset + 5) {
      throw new Error('Malformed MQTT remaining length');
    }
    if (complete && pos - offset + remaining > MQTT_MAX_FRAME_BYTES) {
      throw new Error(`MQTT incoming frame exceeds maximum buffer size (${MQTT_MAX_FRAME_BYTES} bytes)`);
    }
    if (!complete || pos + remaining > buffer.length) break;
    packets.push({
      type: header >> 4,
      flags: header & 0x0f,
      body: buffer.subarray(pos, pos + remaining),
    });
    offset = pos + remaining;
  }
  return { packets, rest: buffer.subarray(offset) };
}

function detachSmallTail(rest: Buffer): Buffer {
  return rest.buffer.byteLength > 16_384 && rest.buffer.byteLength > rest.length * 4 ? Buffer.from(rest) : rest;
}

/**
 * O(M) incremental MQTT 3.1.1 TCP packet framer.
 * Zero-copy fast path when no prior bytes are buffered; otherwise accumulates
 * Buffer chunks and peeks the MQTT varint remaining-length across chunk
 * boundaries so Buffer.concat runs once per complete packet instead of per chunk.
 */
export class MqttPacketFramer {
  private chunks: Buffer[] = [];
  private totalBytes = 0;

  get bufferedBytes(): number {
    return this.totalBytes;
  }

  private clear(): void {
    this.chunks = [];
    this.totalBytes = 0;
  }

  private setTail(rest: Buffer): void {
    if (rest.length === 0) {
      this.clear();
      return;
    }
    const tail = detachSmallTail(rest);
    this.chunks = [tail];
    this.totalBytes = tail.length;
    this.validateIncompleteTail();
  }

  push(chunk: Buffer): DecodedMqttPacket[] {
    if (chunk.length === 0) return [];
    if (this.totalBytes === 0) {
      const { packets, rest } = decodeMqttPackets(chunk);
      this.setTail(rest);
      return packets;
    }
    this.chunks.push(chunk);
    this.totalBytes += chunk.length;
    if (!this.hasCompletePacket()) return [];
    const combined = this.chunks.length === 1 ? this.chunks[0] : Buffer.concat(this.chunks, this.totalBytes);
    let decoded: { packets: DecodedMqttPacket[]; rest: Buffer };
    try {
      decoded = decodeMqttPackets(combined);
    } catch (error) {
      this.clear();
      throw error;
    }
    this.setTail(decoded.rest);
    return decoded.packets;
  }

  private byteAt(index: number): number {
    let rem = index;
    for (let i = 0; i < this.chunks.length; i++) {
      const chunk = this.chunks[i];
      if (rem < chunk.length) return chunk[rem];
      rem -= chunk.length;
    }
    return -1;
  }

  private validateIncompleteTail(): void {
    if (this.totalBytes > MQTT_MAX_FRAME_BYTES) {
      this.clear();
      throw new Error(`MQTT incoming frame exceeds maximum buffer size (${MQTT_MAX_FRAME_BYTES} bytes)`);
    }
    if (this.totalBytes < 2) return;
    let multiplier = 1;
    let remaining = 0;
    let pos = 1;
    let complete = false;
    while (pos < this.totalBytes && pos < 5) {
      const byte = this.byteAt(pos++);
      remaining += (byte & 0x7f) * multiplier;
      if ((byte & 0x80) === 0) {
        complete = true;
        break;
      }
      multiplier *= 128;
    }
    if (!complete && pos >= 5) {
      this.clear();
      throw new Error('Malformed MQTT remaining length');
    }
    if (complete && pos + remaining > MQTT_MAX_FRAME_BYTES) {
      this.clear();
      throw new Error(`MQTT incoming frame exceeds maximum buffer size (${MQTT_MAX_FRAME_BYTES} bytes)`);
    }
  }

  private hasCompletePacket(): boolean {
    if (this.totalBytes < 2) return false;
    let multiplier = 1;
    let remaining = 0;
    let pos = 1;
    let complete = false;
    while (pos < this.totalBytes && pos < 5) {
      const byte = this.byteAt(pos++);
      remaining += (byte & 0x7f) * multiplier;
      if ((byte & 0x80) === 0) {
        complete = true;
        break;
      }
      multiplier *= 128;
    }
    if (!complete && pos >= 5) {
      this.clear();
      throw new Error('Malformed MQTT remaining length');
    }
    if (complete && pos + remaining > MQTT_MAX_FRAME_BYTES) {
      this.clear();
      throw new Error(`MQTT incoming frame exceeds maximum buffer size (${MQTT_MAX_FRAME_BYTES} bytes)`);
    }
    if (complete && pos + remaining <= this.totalBytes) {
      return true;
    }
    if (this.totalBytes > MQTT_MAX_FRAME_BYTES) {
      this.clear();
      throw new Error(`MQTT incoming frame exceeds maximum buffer size (${MQTT_MAX_FRAME_BYTES} bytes)`);
    }
    return false;
  }
}

export function parsePublishBody(flags: number, body: Buffer): { topic: string; payload: string } {
  const topicLen = body.readUInt16BE(0);
  const topic = body.subarray(2, 2 + topicLen).toString('utf8');
  const qos = (flags >> 1) & 0x03;
  const payloadStart = 2 + topicLen + (qos > 0 ? 2 : 0);
  return { topic, payload: body.subarray(payloadStart).toString('utf8') };
}

export async function runMqttBridge(opts: MqttBridgeOptions): Promise<void> {
  const endpoint = parseBrokerEndpoint(opts.broker);
  const bleUrl = (opts.bleUrl || 'http://127.0.0.1:2708').replace(/\/+$/, '');
  const prefix = (opts.topicPrefix || 'amaran').replace(/^\/+|\/+$/g, '');
  const discoveryPrefix = (opts.discoveryPrefix || 'homeassistant').replace(/^\/+|\/+$/g, '');
  const clientId = opts.clientId || 'amaran-cli';
  const headers: Record<string, string> = { 'content-type': 'application/json' };
  if (opts.bleApiKey) headers.authorization = `Bearer ${opts.bleApiKey}`;

  const fetchJson = async (route: string, init?: RequestInit, timeoutMs = 10_000) => {
    const res = await fetch(`${bleUrl}${route}`, {
      ...init,
      headers: { ...headers, ...(init?.headers as Record<string, string> | undefined) },
      signal: AbortSignal.timeout(timeoutMs),
    });
    const data = await res.json();
    if (!res.ok || data.ok === false) throw new DaemonHttpError(data.error || res.statusText, res.status);
    return data.result ?? data;
  };

  const health = (await fetchJson('/health')) as {
    features?: { events?: boolean; batch?: boolean };
    lights?: Array<{
      key: string;
      name?: string;
      model?: string;
      capabilities?: { cct_min?: number; cct_max?: number; hsi_support?: boolean };
    }>;
  };
  const supportsEvents = health.features?.events !== false;
  const supportsBatch = health.features?.batch === true;
  const batchWindowMs = Math.max(0, opts.batchWindowMs ?? MQTT_BATCH_WINDOW_MS);
  const lights: BridgeLight[] = (health.lights ?? []).map((light) => ({
    key: light.key,
    name: light.name ?? light.key,
    model: light.model ?? 'amaran',
    cctMin: light.capabilities?.cct_min ?? 2700,
    cctMax: light.capabilities?.cct_max ?? 6500,
    hsiSupport: Boolean(light.capabilities?.hsi_support),
  }));
  if (!lights.length) throw new Error(`No fixtures reported by BLE daemon at ${bleUrl}`);
  const byKey = new Map(lights.map((light) => [light.key, light]));
  const availabilityTopic = `${prefix}/status`;

  const socket: net.Socket = endpoint.useTls
    ? tls.connect({ host: endpoint.host, port: endpoint.port })
    : net.createConnection({ host: endpoint.host, port: endpoint.port });

  await new Promise<void>((resolve, reject) => {
    socket.once('error', reject);
    socket.once(endpoint.useTls ? 'secureConnect' : 'connect', () => {
      socket.removeListener('error', reject);
      resolve();
    });
  });
  socket.setNoDelay(true);
  let stopped = false;
  socket.on('error', (error: Error) => {
    if (!stopped) console.error(`MQTT broker socket error: ${error.message}`);
  });

  const withCork = (fn: () => void) => {
    if (stopped || socket.destroyed) return;
    socket.cork();
    try {
      fn();
    } finally {
      if (!socket.destroyed) socket.uncork();
    }
  };

  socket.write(
    encodeConnectPacket({
      clientId,
      username: opts.username,
      password: opts.password,
      willTopic: availabilityTopic,
      willMessage: 'offline',
      keepAliveSeconds: 30,
    })
  );

  let nextPacketId = 1;
  const rxFramer = new MqttPacketFramer();
  const lastPublished = new Map<string, string>();
  let hasSyncedOnce = false;
  let sseStarted = false;
  const sseAbort = new AbortController();

  const publishDiscoveryAndSubscribe = () => {
    withCork(() => {
      socket.write(encodePublishPacket(availabilityTopic, 'online', true));
      for (const light of lights) {
        const disc = buildDiscoveryConfig(light, prefix, discoveryPrefix);
        socket.write(encodePublishPacket(disc.topic, JSON.stringify(disc.payload), true));
      }
      for (let i = 0; i < lights.length; i += MQTT_SUBSCRIBE_BATCH_SIZE) {
        const topics = lights.slice(i, i + MQTT_SUBSCRIBE_BATCH_SIZE).map((light) => `${prefix}/${light.key}/set`);
        socket.write(encodeSubscribePacket(nextPacketId++, topics));
      }
    });
  };

  const lastCommandCompletedAt = new Map<string, number>();
  const pendingPerLight = new Map<string, number>();
  const perLightQueue = new Map<string, Promise<void>>();
  const cmdSemaphore = new AsyncSemaphore(MQTT_MAX_CONCURRENT_COMMANDS);

  let inFlightLocalCommands = 0;
  let expectedSelfChanged = 0;
  let lastLocalCommandDoneAt = 0;

  const pruneExpiredSelfChanged = (now: number) => {
    if (inFlightLocalCommands === 0 && now - lastLocalCommandDoneAt > SELF_CHANGED_GRACE_MS) {
      expectedSelfChanged = 0;
    }
  };
  const beginLocalCommand = () => {
    pruneExpiredSelfChanged(Date.now());
    inFlightLocalCommands++;
    expectedSelfChanged++;
  };
  const endLocalCommand = (failed = false) => {
    inFlightLocalCommands = Math.max(0, inFlightLocalCommands - 1);
    if (failed) {
      if (expectedSelfChanged > 0) expectedSelfChanged--;
    } else {
      lastLocalCommandDoneAt = Date.now();
    }
  };
  const consumeSelfChanged = (): boolean => {
    const now = Date.now();
    pruneExpiredSelfChanged(now);
    if (
      expectedSelfChanged > 0 &&
      (inFlightLocalCommands > 0 || now - lastLocalCommandDoneAt <= SELF_CHANGED_GRACE_MS)
    ) {
      expectedSelfChanged--;
      return true;
    }
    return false;
  };

  const publishVerifiedState = (key: string, verified: Record<string, unknown>, doneAt: number) => {
    lastCommandCompletedAt.set(key, doneAt);
    const nextState = JSON.stringify(buildStatePayload(verified));
    if (!stopped && !socket.destroyed) {
      socket.write(encodePublishPacket(`${prefix}/${key}/state`, nextState, true));
      lastPublished.set(key, nextState);
    }
  };

  const publishLighting = (
    lighting: Record<string, Record<string, unknown>> | undefined,
    observedAfter = Date.now()
  ) => {
    if (!lighting || stopped || socket.destroyed) return;
    hasSyncedOnce = true;
    withCork(() => {
      for (const [key, state] of Object.entries(lighting)) {
        if (!byKey.has(key)) continue;
        const cmdAt = lastCommandCompletedAt.get(key);
        if (cmdAt !== undefined && observedAfter < cmdAt) continue;
        const payload = JSON.stringify(buildStatePayload(state));
        if (lastPublished.get(key) !== payload) {
          socket.write(encodePublishPacket(`${prefix}/${key}/state`, payload, true));
          lastPublished.set(key, payload);
        }
      }
    });
  };

  let syncInFlight: Promise<boolean> | undefined;
  let syncPending = false;
  const syncStates = (): Promise<boolean> => {
    if (stopped || socket.destroyed) return Promise.resolve(false);
    if (syncInFlight) {
      syncPending = true;
      return syncInFlight;
    }
    const run = (async (): Promise<boolean> => {
      let synced = false;
      do {
        syncPending = false;
        const startedAt = Date.now();
        try {
          const status = (await fetchJson('/dashboard/status')) as {
            lighting?: Record<string, Record<string, unknown>>;
          };
          publishLighting(status.lighting, startedAt);
          synced = true;
        } catch (error) {
          if (!stopped) console.error(`MQTT state poll failed: ${(error as Error).message}`);
        }
      } while (syncPending && !stopped && !socket.destroyed);
      return synced;
    })().finally(() => {
      syncInFlight = undefined;
    });
    syncInFlight = run;
    return run;
  };

  const pollIntervalMs = Math.max(2, opts.pollSeconds ?? 10) * 1000;
  let fallbackPollTimer: ReturnType<typeof setInterval> | undefined;
  const startFallbackPoll = () => {
    if (stopped || fallbackPollTimer) return;
    fallbackPollTimer = setInterval(() => {
      void syncStates();
    }, pollIntervalMs);
  };
  const stopFallbackPoll = () => {
    if (!fallbackPollTimer) return;
    clearInterval(fallbackPollTimer);
    fallbackPollTimer = undefined;
  };

  const baseBackoffMs = Math.max(10, opts.sseReconnectBaseMs ?? 500);
  const maxBackoffMs = Math.max(baseBackoffMs, opts.sseReconnectMaxMs ?? 5000);
  const sseHeaders: Record<string, string> = {
    accept: 'text/event-stream',
    'cache-control': 'no-cache',
  };
  if (opts.bleApiKey) sseHeaders.authorization = `Bearer ${opts.bleApiKey}`;

  const handleSseEvent = (ev: SseEvent, onStatusReceived: () => void) => {
    if (ev.event === 'status' || ev.event === 'message') {
      try {
        const parsed = JSON.parse(ev.data) as {
          lighting?: Record<string, Record<string, unknown>>;
          result?: { lighting?: Record<string, Record<string, unknown>> };
        };
        const lighting = parsed.lighting ?? parsed.result?.lighting;
        if (lighting && typeof lighting === 'object') {
          onStatusReceived();
          publishLighting(lighting);
        }
      } catch {
        // Ignore malformed SSE status payload.
      }
      return;
    }
    if (ev.event === 'changed') {
      try {
        const parsed = JSON.parse(ev.data) as { topic?: string };
        if ((!parsed.topic || parsed.topic === 'status') && !consumeSelfChanged()) void syncStates();
      } catch {
        if (!consumeSelfChanged()) void syncStates();
      }
    }
  };

  const runSseLoop = async () => {
    if (!supportsEvents) {
      startFallbackPoll();
      void syncStates();
      return;
    }
    let backoffMs = baseBackoffMs;
    while (!stopped && !sseAbort.signal.aborted && !socket.destroyed) {
      const attemptAbort = new AbortController();
      const onStop = () => attemptAbort.abort(new Error('MQTT bridge stopped'));
      sseAbort.signal.addEventListener('abort', onStop, { once: true });
      const connectTimer = setTimeout(() => {
        attemptAbort.abort(new Error('SSE connect timed out'));
      }, 10_000);
      let reconcileTimer: ReturnType<typeof setTimeout> | undefined;
      let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
      try {
        const res = await fetch(`${bleUrl}/events`, {
          headers: sseHeaders,
          signal: attemptAbort.signal,
        });
        clearTimeout(connectTimer);
        if (res.status === 404 || res.status === 405) {
          void res.body?.cancel().catch(() => undefined);
          startFallbackPoll();
          if (!hasSyncedOnce) void syncStates();
          return;
        }
        const contentType = (res.headers.get('content-type') ?? '').toLowerCase();
        if (!res.ok || !res.body || !contentType.includes('text/event-stream')) {
          void res.body?.cancel().catch(() => undefined);
          throw new Error(`Unexpected SSE response (${res.status} ${contentType || 'no content-type'})`);
        }
        let receivedInitialStatus = false;
        const markStreamHealthy = () => {
          stopFallbackPoll();
          backoffMs = baseBackoffMs;
        };
        const clearReconcile = () => {
          receivedInitialStatus = true;
          markStreamHealthy();
          if (reconcileTimer) {
            clearTimeout(reconcileTimer);
            reconcileTimer = undefined;
          }
        };
        // If daemon has no cached status yet (sends only `: connected`), reconcile once immediately.
        reconcileTimer = setTimeout(() => {
          reconcileTimer = undefined;
          if (!receivedInitialStatus && !stopped && !socket.destroyed) {
            void syncStates().then((ok) => {
              if (ok) markStreamHealthy();
            });
          }
        }, 150);

        const parser = new SseParser();
        const decoder = new TextDecoder();
        reader = res.body.getReader();
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          if (value && value.length > 0) {
            const text = decoder.decode(value, { stream: true });
            for (const ev of parser.feed(text)) handleSseEvent(ev, clearReconcile);
          }
        }
        const tail = decoder.decode();
        if (tail) {
          for (const ev of parser.feed(tail)) handleSseEvent(ev, clearReconcile);
        }
      } catch (error) {
        clearTimeout(connectTimer);
        if (!stopped && !sseAbort.signal.aborted) {
          console.error(`MQTT SSE stream disconnected: ${(error as Error).message}`);
        }
      } finally {
        clearTimeout(connectTimer);
        if (reconcileTimer) clearTimeout(reconcileTimer);
        sseAbort.signal.removeEventListener('abort', onStop);
        if (reader) void reader.cancel().catch(() => undefined);
      }

      if (stopped || sseAbort.signal.aborted || socket.destroyed) break;
      startFallbackPoll();
      if (!hasSyncedOnce) void syncStates();
      try {
        await delay(backoffMs, undefined, { signal: sseAbort.signal });
      } catch {
        break;
      }
      backoffMs = Math.min(maxBackoffMs, backoffMs * 2);
    }
  };

  const decrementPending = (key: string) => {
    const remaining = (pendingPerLight.get(key) ?? 1) - 1;
    if (remaining <= 0) pendingPerLight.delete(key);
    else pendingPerLight.set(key, remaining);
  };

  const executeSingleCommand = async (key: string, cmd: PlannedDaemonCall) => {
    if (stopped || socket.destroyed) return;
    beginLocalCommand();
    try {
      const verified = (await fetchJson(
        `/lights/${encodeURIComponent(key)}/${cmd.action}`,
        {
          method: 'POST',
          body: JSON.stringify(cmd.body),
        },
        30_000
      )) as Record<string, unknown>;
      endLocalCommand(false);
      publishVerifiedState(key, verified, Date.now());
    } catch (error) {
      endLocalCommand(true);
      console.error(`MQTT command failed for ${key}: ${(error as Error).message}`);
    }
  };

  const dispatchSingle = (key: string, cmd: PlannedDaemonCall) => {
    const prev = perLightQueue.get(key) ?? Promise.resolve();
    const next = prev.then(async () => {
      if (stopped || socket.destroyed) {
        decrementPending(key);
        return;
      }
      const release = await cmdSemaphore.acquire();
      try {
        await executeSingleCommand(key, cmd);
      } finally {
        release();
        decrementPending(key);
      }
    });
    perLightQueue.set(key, next);
    void next.finally(() => {
      if (perLightQueue.get(key) === next) perLightQueue.delete(key);
    });
  };

  interface PendingCommand {
    key: string;
    cmd: PlannedDaemonCall;
  }

  const dispatchBatch = (items: PendingCommand[]) => {
    const keys = items.map((item) => item.key);
    const prevs = keys.map((k) => perLightQueue.get(k) ?? Promise.resolve());
    const next = Promise.all(prevs).then(async () => {
      if (stopped || socket.destroyed) {
        for (const k of keys) decrementPending(k);
        return;
      }
      const release = await cmdSemaphore.acquire();
      try {
        if (stopped || socket.destroyed) return;
        beginLocalCommand();
        try {
          const result = (await fetchJson(
            '/batch',
            {
              method: 'POST',
              body: JSON.stringify({
                targets: keys,
                action: items[0].cmd.action,
                args: items[0].cmd.body,
                broadcast: false,
              }),
            },
            60_000
          )) as { states?: Record<string, Record<string, unknown>> };
          endLocalCommand(false);
          const doneAt = Date.now();
          if (result?.states && typeof result.states === 'object') {
            withCork(() => {
              for (const [k, state] of Object.entries(result.states ?? {})) {
                if (byKey.has(k) && state && typeof state === 'object') {
                  publishVerifiedState(k, state, doneAt);
                }
              }
            });
          }
        } catch (error) {
          const msg = (error as Error).message;
          const partialOrInterrupted =
            msg.includes('Partial batch failure') || msg.includes('Batch delivery interrupted');
          if (partialOrInterrupted) {
            endLocalCommand(true);
            console.error(`MQTT batch command failed for ${keys.join(',')}: ${msg}`);
            void syncStates();
          } else if (
            error instanceof DaemonHttpError &&
            (error.status === 400 || error.status === 404 || error.status === 405) &&
            !msg.includes('BLE command queue is full')
          ) {
            // Pre-delivery rejection (e.g. one fixture disconnected or unsupported): fall back per-light.
            endLocalCommand(true);
            for (const item of items) {
              if (stopped || socket.destroyed) break;
              await executeSingleCommand(item.key, item.cmd);
            }
          } else {
            endLocalCommand(true);
            console.error(`MQTT batch command failed for ${keys.join(',')}: ${msg}`);
          }
        }
      } finally {
        release();
        for (const k of keys) decrementPending(k);
      }
    });
    for (const k of keys) {
      perLightQueue.set(k, next);
      void next.finally(() => {
        if (perLightQueue.get(k) === next) perLightQueue.delete(k);
      });
    }
  };

  let pendingBatch: PendingCommand[] = [];
  const pendingBatchKeys = new Set<string>();
  let batchFlushTimer: ReturnType<typeof setTimeout> | undefined;

  const flushPendingBatch = () => {
    if (batchFlushTimer) {
      clearTimeout(batchFlushTimer);
      batchFlushTimer = undefined;
    }
    if (pendingBatch.length === 0) return;
    const wave = pendingBatch;
    pendingBatch = [];
    pendingBatchKeys.clear();

    const groups = new Map<string, PendingCommand[]>();
    for (const item of wave) {
      const groupKey = canonicalActionKey(item.cmd);
      let list = groups.get(groupKey);
      if (!list) {
        list = [];
        groups.set(groupKey, list);
      }
      list.push(item);
    }
    for (const group of groups.values()) {
      for (let i = 0; i < group.length; i += MQTT_MAX_BATCH_TARGETS) {
        const chunk = group.slice(i, i + MQTT_MAX_BATCH_TARGETS);
        if (chunk.length === 1) dispatchSingle(chunk[0].key, chunk[0].cmd);
        else dispatchBatch(chunk);
      }
    }
  };

  socket.on('data', (chunk: Buffer) => {
    let packets: DecodedMqttPacket[];
    try {
      packets = rxFramer.push(chunk);
    } catch (error) {
      console.error(`MQTT protocol framing error: ${(error as Error).message}`);
      socket.destroy();
      return;
    }
    for (const pkt of packets) {
      if (pkt.type === 2) {
        // CONNACK
        if (pkt.body[1] !== 0) {
          console.error(`MQTT broker rejected connection (code ${pkt.body[1]})`);
          socket.destroy();
          return;
        }
        publishDiscoveryAndSubscribe();
        console.log(
          `MQTT bridge connected to ${endpoint.host}:${endpoint.port} for ${lights.length} fixture(s) (prefix: ${prefix}, discovery: ${discoveryPrefix})`
        );
        if (!sseStarted) {
          sseStarted = true;
          void runSseLoop();
        }
      } else if (pkt.type === 3) {
        // PUBLISH
        const { topic, payload } = parsePublishBody(pkt.flags, pkt.body);
        if (!topic.startsWith(`${prefix}/`) || !topic.endsWith('/set')) continue;
        const key = topic.slice(prefix.length + 1, -'/set'.length);
        const light = byKey.get(key);
        if (!light) continue;
        let cmd: PlannedDaemonCall;
        try {
          cmd = planDaemonCommand(JSON.parse(payload), light);
        } catch (error) {
          console.error(`MQTT command failed for ${key}: ${(error as Error).message}`);
          continue;
        }
        const queued = pendingPerLight.get(key) ?? 0;
        if (queued >= MQTT_MAX_PENDING_PER_LIGHT) {
          console.error(`MQTT command queue full for ${key}; dropping command`);
          continue;
        }
        pendingPerLight.set(key, queued + 1);
        if (!supportsBatch || batchWindowMs === 0) {
          dispatchSingle(key, cmd);
        } else {
          if (pendingBatchKeys.has(key)) flushPendingBatch();
          pendingBatch.push({ key, cmd });
          pendingBatchKeys.add(key);
          if (pendingBatch.length >= MQTT_MAX_BATCH_TARGETS) {
            flushPendingBatch();
          } else if (!batchFlushTimer) {
            batchFlushTimer = setTimeout(flushPendingBatch, batchWindowMs);
          }
        }
      }
    }
  });

  const pingTimer = setInterval(() => {
    if (!socket.destroyed) socket.write(Buffer.from([0xc0, 0x00]));
  }, 20_000);

  await new Promise<void>((resolve) => {
    let resolved = false;
    const cleanup = () => {
      stopped = true;
      if (batchFlushTimer) {
        clearTimeout(batchFlushTimer);
        batchFlushTimer = undefined;
      }
      sseAbort.abort();
      clearInterval(pingTimer);
      stopFallbackPoll();
      process.removeListener('SIGINT', stop);
      process.removeListener('SIGTERM', stop);
      opts.signal?.removeEventListener('abort', stop);
    };
    const stop = () => {
      if (resolved) return;
      resolved = true;
      cleanup();
      if (!socket.destroyed) {
        socket.write(encodePublishPacket(availabilityTopic, 'offline', true));
        socket.write(Buffer.from([0xe0, 0x00]));
        socket.end();
      }
      resolve();
    };
    const onClose = () => {
      if (resolved) return;
      resolved = true;
      cleanup();
      resolve();
    };
    process.once('SIGINT', stop);
    process.once('SIGTERM', stop);
    if (opts.signal) {
      if (opts.signal.aborted) {
        stop();
        return;
      }
      opts.signal.addEventListener('abort', stop, { once: true });
    }
    socket.once('close', onClose);
  });
}
