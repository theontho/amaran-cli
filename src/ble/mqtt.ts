import net from 'node:net';
import tls from 'node:tls';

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

export function encodeSubscribePacket(packetId: number, topic: string): Buffer {
  const idBuf = Buffer.alloc(2);
  idBuf.writeUInt16BE(packetId, 0);
  return framePacket(0x82, Buffer.concat([idBuf, encodeUtf8(topic), Buffer.from([0x00])]));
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

  const fetchJson = async (route: string, init?: RequestInit) => {
    const res = await fetch(`${bleUrl}${route}`, {
      ...init,
      headers: { ...headers, ...(init?.headers as Record<string, string> | undefined) },
      signal: AbortSignal.timeout(10_000),
    });
    const data = await res.json();
    if (!res.ok || data.ok === false) throw new Error(data.error || res.statusText);
    return data.result ?? data;
  };

  const health = (await fetchJson('/health')) as {
    lights?: Array<{
      key: string;
      name?: string;
      model?: string;
      capabilities?: { cct_min?: number; cct_max?: number; hsi_support?: boolean };
    }>;
  };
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
  let rxBuf: Buffer = Buffer.alloc(0);
  const lastPublished = new Map<string, string>();

  const publishDiscoveryAndSubscribe = () => {
    socket.write(encodePublishPacket(availabilityTopic, 'online', true));
    for (const light of lights) {
      const disc = buildDiscoveryConfig(light, prefix, discoveryPrefix);
      socket.write(encodePublishPacket(disc.topic, JSON.stringify(disc.payload), true));
      socket.write(encodeSubscribePacket(nextPacketId++, `${prefix}/${light.key}/set`));
    }
  };

  const syncStates = async () => {
    try {
      const status = (await fetchJson('/dashboard/status')) as { lighting?: Record<string, Record<string, unknown>> };
      for (const [key, state] of Object.entries(status.lighting ?? {})) {
        if (!byKey.has(key)) continue;
        const payload = JSON.stringify(buildStatePayload(state));
        if (lastPublished.get(key) !== payload) {
          socket.write(encodePublishPacket(`${prefix}/${key}/state`, payload, true));
          lastPublished.set(key, payload);
        }
      }
    } catch (error) {
      console.error(`MQTT state poll failed: ${(error as Error).message}`);
    }
  };

  socket.on('data', (chunk: Buffer) => {
    rxBuf = Buffer.concat([rxBuf, chunk]);
    const { packets, rest } = decodeMqttPackets(rxBuf);
    rxBuf = rest;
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
        void syncStates();
      } else if (pkt.type === 3) {
        // PUBLISH
        const { topic, payload } = parsePublishBody(pkt.flags, pkt.body);
        if (!topic.startsWith(`${prefix}/`) || !topic.endsWith('/set')) continue;
        const key = topic.slice(prefix.length + 1, -'/set'.length);
        const light = byKey.get(key);
        if (!light) continue;
        void (async () => {
          try {
            const cmd = planDaemonCommand(JSON.parse(payload), light);
            const verified = (await fetchJson(`/lights/${encodeURIComponent(key)}/${cmd.action}`, {
              method: 'POST',
              body: JSON.stringify(cmd.body),
            })) as Record<string, unknown>;
            const nextState = JSON.stringify(buildStatePayload(verified));
            socket.write(encodePublishPacket(`${prefix}/${key}/state`, nextState, true));
            lastPublished.set(key, nextState);
          } catch (error) {
            console.error(`MQTT command failed for ${key}: ${(error as Error).message}`);
          }
        })();
      }
    }
  });

  const pingTimer = setInterval(() => {
    if (!socket.destroyed) socket.write(Buffer.from([0xc0, 0x00]));
  }, 20_000);
  const pollTimer = setInterval(
    () => {
      void syncStates();
    },
    Math.max(2, opts.pollSeconds ?? 10) * 1000
  );

  await new Promise<void>((resolve) => {
    const stop = () => {
      clearInterval(pingTimer);
      clearInterval(pollTimer);
      if (!socket.destroyed) {
        socket.write(encodePublishPacket(availabilityTopic, 'offline', true));
        socket.write(Buffer.from([0xe0, 0x00]));
        socket.end();
      }
      resolve();
    };
    process.once('SIGINT', stop);
    process.once('SIGTERM', stop);
    socket.once('close', () => {
      clearInterval(pingTimer);
      clearInterval(pollTimer);
      process.removeListener('SIGINT', stop);
      process.removeListener('SIGTERM', stop);
      resolve();
    });
  });
}
