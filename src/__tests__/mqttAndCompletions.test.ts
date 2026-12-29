import http from 'node:http';
import net from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';
import { Command } from 'commander';
import { describe, expect, it } from 'vitest';
import {
  type BridgeLight,
  buildDiscoveryConfig,
  buildStatePayload,
  decodeMqttPackets,
  encodeConnectPacket,
  encodePublishPacket,
  encodeSubscribePacket,
  MqttPacketFramer,
  parseBrokerEndpoint,
  parsePublishBody,
  planDaemonCommand,
  runMqttBridge,
  SseParser,
} from '../ble/mqtt.js';
import { generateCompletionScript, registerCompletions } from '../commands/completions.js';

const ray: BridgeLight = {
  key: 'ray',
  name: 'Ray 120c',
  model: 'ray-120c',
  cctMin: 2300,
  cctMax: 10000,
  hsiSupport: true,
};

const desk: BridgeLight = {
  key: 'desk',
  name: '200x desk',
  model: '200x-s',
  cctMin: 2700,
  cctMax: 6500,
  hsiSupport: false,
};

describe('MQTT bridge helpers and packet codec', () => {
  it('parses broker endpoints with scheme defaults', () => {
    expect(parseBrokerEndpoint('192.168.1.5')).toEqual({ host: '192.168.1.5', port: 1883, useTls: false });
    expect(parseBrokerEndpoint('mqtts://broker.local:8884')).toEqual({
      host: 'broker.local',
      port: 8884,
      useTls: true,
    });
    expect(() => parseBrokerEndpoint('')).toThrow('broker address is required');
  });

  it('builds Home Assistant discovery configs and state payloads', () => {
    const disc = buildDiscoveryConfig(ray, 'amaran', 'homeassistant');
    expect(disc.topic).toBe('homeassistant/light/amaran_ray/config');
    expect(disc.payload).toMatchObject({
      unique_id: 'amaran_ray',
      supported_color_modes: ['color_temp', 'hs'],
      min_kelvin: 2300,
      max_kelvin: 10000,
    });

    const biDisc = buildDiscoveryConfig(desk);
    expect(biDisc.payload.supported_color_modes).toEqual(['color_temp']);

    expect(buildStatePayload({ sleep: false, intensity: 550, mode: 'cct', cct: 4300 })).toEqual({
      state: 'ON',
      brightness: 55,
      color_mode: 'color_temp',
      color_temp_kelvin: 4300,
    });
    expect(buildStatePayload({ sleep: false, intensity: 200, mode: 'hsi', hue: 120, sat: 80 })).toEqual({
      state: 'ON',
      brightness: 20,
      color_mode: 'hs',
      color: { h: 120, s: 80 },
    });
  });

  it('plans daemon actions from Home Assistant JSON payloads', () => {
    expect(planDaemonCommand({ state: 'OFF' }, desk)).toEqual({ action: 'off', body: {} });
    expect(planDaemonCommand({ state: 'ON', color_temp_kelvin: 5600, brightness: 40 }, desk)).toEqual({
      action: 'cct',
      body: { kelvin: 5600, brightness: 40 },
    });
    expect(planDaemonCommand({ color_temp: 250 }, desk)).toEqual({
      action: 'cct',
      body: { kelvin: 4000 },
    });
    expect(planDaemonCommand({ color: { h: 240, s: 100 }, brightness: 25 }, ray)).toEqual({
      action: 'hsi',
      body: { hue: 240, saturation: 100, brightness: 25 },
    });
    expect(() => planDaemonCommand({ color: { h: 240, s: 100 } }, desk)).toThrow('does not support HSI');
  });

  it('encodes and decodes MQTT 3.1.1 packets cleanly', () => {
    const conn = encodeConnectPacket({ clientId: 'amaran-test', willTopic: 'amaran/status', willMessage: 'offline' });
    const pub = encodePublishPacket('amaran/desk/set', '{"state":"ON"}', true);
    const sub = encodeSubscribePacket(1, 'amaran/desk/set');
    const { packets, rest } = decodeMqttPackets(Buffer.concat([conn, pub, sub]));
    expect(rest.length).toBe(0);
    expect(packets.map((p) => p.type)).toEqual([1, 3, 8]);
    expect(parsePublishBody(packets[1].flags, packets[1].body)).toEqual({
      topic: 'amaran/desk/set',
      payload: '{"state":"ON"}',
    });
  });

  it('parses incremental SSE chunks with comments, CRLF, and multi-line data', () => {
    const parser = new SseParser();
    expect(parser.feed(': connected\r\n\r\nevent: sta')).toEqual([]);
    expect(parser.feed('tus\r\ndata: {"a":1}\r\n\r\n')).toEqual([{ event: 'status', data: '{"a":1}' }]);
    expect(parser.feed('event: changed\ndata: line1\ndata: line2\n\n')).toEqual([
      { event: 'changed', data: 'line1\nline2' },
    ]);
  });
});

async function startTestMqttBroker() {
  const published: Array<{ topic: string; payload: string }> = [];
  const listeners = new Set<(msg: { topic: string; payload: string }) => void>();
  const sockets = new Set<net.Socket>();
  const server = net.createServer((socket) => {
    sockets.add(socket);
    let rx: Buffer = Buffer.alloc(0);
    socket.on('data', (chunk: Buffer) => {
      rx = Buffer.concat([rx, chunk]);
      const { packets, rest } = decodeMqttPackets(rx);
      rx = rest;
      for (const pkt of packets) {
        if (pkt.type === 1) {
          socket.write(Buffer.from([0x20, 0x02, 0x00, 0x00]));
        } else if (pkt.type === 3) {
          const msg = parsePublishBody(pkt.flags, pkt.body);
          published.push(msg);
          for (const fn of [...listeners]) fn(msg);
        } else if (pkt.type === 8) {
          const pid = pkt.body.readUInt16BE(0);
          socket.write(Buffer.from([0x90, 0x03, (pid >> 8) & 0xff, pid & 0xff, 0x00]));
        } else if (pkt.type === 12) {
          socket.write(Buffer.from([0xd0, 0x00]));
        } else if (pkt.type === 14) {
          socket.end();
        }
      }
    });
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', () => sockets.delete(socket));
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const address = server.address() as net.AddressInfo;
  return {
    port: address.port,
    published,
    waitForPublish(predicate: (m: { topic: string; payload: string }) => boolean, timeoutMs = 5000) {
      const existing = published.find(predicate);
      if (existing) return Promise.resolve(existing);
      return new Promise<{ topic: string; payload: string }>((resolve, reject) => {
        const timer = setTimeout(() => {
          listeners.delete(onMsg);
          reject(new Error('Timed out waiting for MQTT publish'));
        }, timeoutMs);
        const onMsg = (msg: { topic: string; payload: string }) => {
          if (predicate(msg)) {
            clearTimeout(timer);
            listeners.delete(onMsg);
            resolve(msg);
          }
        };
        listeners.add(onMsg);
      });
    },
    async close() {
      for (const s of sockets) s.destroy();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

async function startTestBleDaemon(options: { port?: number; initialIntensity?: number; supportEvents?: boolean } = {}) {
  const supportEvents = options.supportEvents ?? true;
  const lighting: Record<string, Record<string, unknown>> = {
    desk: { sleep: false, intensity: options.initialIntensity ?? 500, mode: 'cct', cct: 4500 },
  };
  const sseClients = new Set<http.ServerResponse>();
  const sockets = new Set<net.Socket>();
  const counts = { health: 0, status: 0, events: 0 };

  const statusPayload = () => ({
    version: 1,
    updatedAt: new Date().toISOString(),
    connected: true,
    lighting: structuredClone(lighting),
    fans: {},
  });

  const server = http.createServer((req, res) => {
    const url = new URL(req.url ?? '/', 'http://127.0.0.1');
    if (req.method === 'GET' && url.pathname === '/health') {
      counts.health++;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: true,
          features: { verifiedCommands: true, events: supportEvents },
          lights: [
            {
              key: 'desk',
              name: '200x desk',
              model: '200x-s',
              capabilities: { cct_min: 2700, cct_max: 6500, hsi_support: false },
            },
          ],
        })
      );
      return;
    }
    if (req.method === 'GET' && url.pathname === '/events') {
      counts.events++;
      if (!supportEvents) {
        res.writeHead(404, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: false, error: 'not found' }));
        return;
      }
      res.writeHead(200, {
        'content-type': 'text/event-stream; charset=utf-8',
        'cache-control': 'no-cache',
        connection: 'keep-alive',
      });
      res.write(`event: status\ndata: ${JSON.stringify(statusPayload())}\n\n`);
      sseClients.add(res);
      req.on('close', () => sseClients.delete(res));
      return;
    }
    if (req.method === 'GET' && url.pathname === '/dashboard/status') {
      counts.status++;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true, verified: true, result: statusPayload() }));
      return;
    }
    res.writeHead(404, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: false, error: 'not found' }));
  });
  server.on('connection', (sock) => {
    sockets.add(sock);
    sock.on('error', () => sockets.delete(sock));
    sock.on('close', () => sockets.delete(sock));
  });
  await new Promise<void>((resolve) => server.listen(options.port ?? 0, '127.0.0.1', resolve));
  const address = server.address() as net.AddressInfo;

  return {
    port: address.port,
    counts,
    lighting,
    pushStatus(patch: Record<string, unknown>) {
      Object.assign(lighting.desk, patch);
      const frame = `event: status\ndata: ${JSON.stringify(statusPayload())}\n\n`;
      for (const client of [...sseClients]) {
        if (!client.destroyed) client.write(frame);
      }
    },
    pushChanged(patch: Record<string, unknown>) {
      Object.assign(lighting.desk, patch);
      const frame = `event: changed\ndata: ${JSON.stringify({ topic: 'status' })}\n\n`;
      for (const client of [...sseClients]) {
        if (!client.destroyed) client.write(frame);
      }
    },
    async close() {
      for (const client of [...sseClients]) client.destroy();
      for (const sock of [...sockets]) sock.destroy();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

describe('MQTT bridge SSE streaming and resilience', () => {
  it('publishes SSE status pushes immediately with zero idle /dashboard/status polls and reacts to changed events', async () => {
    const broker = await startTestMqttBroker();
    const daemon = await startTestBleDaemon({ initialIntensity: 500 });
    const ac = new AbortController();
    const bridgeDone = runMqttBridge({
      broker: `127.0.0.1:${broker.port}`,
      bleUrl: `http://127.0.0.1:${daemon.port}`,
      pollSeconds: 2,
      signal: ac.signal,
    });
    try {
      await broker.waitForPublish((m) => m.topic === 'amaran/desk/state' && JSON.parse(m.payload).brightness === 50);
      expect(daemon.counts.events).toBe(1);
      expect(daemon.counts.status).toBe(0);

      // Push an SSE status update -> should arrive immediately with 0 /dashboard/status polls.
      const t0 = Date.now();
      daemon.pushStatus({ intensity: 720 });
      await broker.waitForPublish((m) => m.topic === 'amaran/desk/state' && JSON.parse(m.payload).brightness === 72);
      expect(Date.now() - t0).toBeLessThan(500);
      expect(daemon.counts.status).toBe(0);

      // Push a `changed` event -> triggers single /dashboard/status reconcile.
      daemon.pushChanged({ intensity: 830 });
      await broker.waitForPublish((m) => m.topic === 'amaran/desk/state' && JSON.parse(m.payload).brightness === 83);
      expect(daemon.counts.status).toBe(1);
    } finally {
      ac.abort();
      await bridgeDone;
      await daemon.close();
      await broker.close();
    }
  });

  it('reconnects SSE after a daemon restart and falls back to polling when /events is unavailable', async () => {
    const broker = await startTestMqttBroker();
    let daemon = await startTestBleDaemon({ initialIntensity: 400 });
    const daemonPort = daemon.port;
    const ac = new AbortController();
    const bridgeDone = runMqttBridge({
      broker: `127.0.0.1:${broker.port}`,
      bleUrl: `http://127.0.0.1:${daemonPort}`,
      pollSeconds: 2,
      sseReconnectBaseMs: 50,
      sseReconnectMaxMs: 200,
      signal: ac.signal,
    });
    try {
      await broker.waitForPublish((m) => m.topic === 'amaran/desk/state' && JSON.parse(m.payload).brightness === 40);

      // Drop daemon mid-stream, wait briefly, then restart on same port with updated state.
      await daemon.close();
      await delay(100);
      daemon = await startTestBleDaemon({ port: daemonPort, initialIntensity: 880 });

      await broker.waitForPublish((m) => m.topic === 'amaran/desk/state' && JSON.parse(m.payload).brightness === 88);
      expect(daemon.counts.events).toBeGreaterThanOrEqual(1);

      // Verify post-reconnect SSE push works immediately.
      daemon.pushStatus({ intensity: 940 });
      await broker.waitForPublish((m) => m.topic === 'amaran/desk/state' && JSON.parse(m.payload).brightness === 94);
    } finally {
      ac.abort();
      await bridgeDone;
      await daemon.close();
      await broker.close();
    }

    // Legacy daemon without /events -> falls back cleanly to /dashboard/status polling.
    const broker2 = await startTestMqttBroker();
    const legacyDaemon = await startTestBleDaemon({ initialIntensity: 330, supportEvents: false });
    const ac2 = new AbortController();
    const bridge2 = runMqttBridge({
      broker: `127.0.0.1:${broker2.port}`,
      bleUrl: `http://127.0.0.1:${legacyDaemon.port}`,
      pollSeconds: 2,
      signal: ac2.signal,
    });
    try {
      await broker2.waitForPublish((m) => m.topic === 'amaran/desk/state' && JSON.parse(m.payload).brightness === 33);
      expect(legacyDaemon.counts.status).toBeGreaterThanOrEqual(1);
    } finally {
      ac2.abort();
      await bridge2;
      await legacyDaemon.close();
      await broker2.close();
    }
  });

  it('coalesces Home Assistant bursts to POST /batch, bounds heterogeneous concurrency, preserves per-light order, suppresses self-changed storms, and handles partial failures', async () => {
    const startFleetBroker = async () => {
      const published: Array<{ topic: string; payload: string }> = [];
      const listeners = new Set<(msg: { topic: string; payload: string }) => void>();
      const sockets = new Set<net.Socket>();
      let subCount = 0;
      const server = net.createServer((socket) => {
        sockets.add(socket);
        let rx: Buffer = Buffer.alloc(0);
        socket.on('data', (chunk: Buffer) => {
          rx = Buffer.concat([rx, chunk]);
          const { packets, rest } = decodeMqttPackets(rx);
          rx = rest;
          for (const pkt of packets) {
            if (pkt.type === 1) {
              socket.write(Buffer.from([0x20, 0x02, 0x00, 0x00]));
            } else if (pkt.type === 3) {
              const msg = parsePublishBody(pkt.flags, pkt.body);
              published.push(msg);
              for (const fn of [...listeners]) fn(msg);
            } else if (pkt.type === 8) {
              const pid = pkt.body.readUInt16BE(0);
              subCount++;
              socket.write(Buffer.from([0x90, 0x03, (pid >> 8) & 0xff, pid & 0xff, 0x00]));
            } else if (pkt.type === 12) {
              socket.write(Buffer.from([0xd0, 0x00]));
            } else if (pkt.type === 14) {
              socket.end();
            }
          }
        });
        socket.on('close', () => sockets.delete(socket));
        socket.on('error', () => sockets.delete(socket));
      });
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
      const { port } = server.address() as net.AddressInfo;
      return {
        port,
        published,
        getSubCount: () => subCount,
        inject(topic: string, payload: string) {
          const frame = encodePublishPacket(topic, payload, false);
          for (const s of [...sockets]) if (!s.destroyed) s.write(frame);
        },
        injectMany(messages: Array<{ topic: string; payload: string }>) {
          const frame = Buffer.concat(messages.map((m) => encodePublishPacket(m.topic, m.payload, false)));
          for (const s of [...sockets]) if (!s.destroyed) s.write(frame);
        },
        waitForCount(predicate: (m: { topic: string; payload: string }) => boolean, count: number, timeoutMs = 5000) {
          let matched = published.filter(predicate).length;
          if (matched >= count) return Promise.resolve();
          return new Promise<void>((resolve, reject) => {
            const timer = setTimeout(() => {
              listeners.delete(onMsg);
              reject(new Error(`Timed out waiting for ${count} publishes (got ${matched})`));
            }, timeoutMs);
            const onMsg = (msg: { topic: string; payload: string }) => {
              if (predicate(msg)) {
                matched++;
                if (matched >= count) {
                  clearTimeout(timer);
                  listeners.delete(onMsg);
                  resolve();
                }
              }
            };
            listeners.add(onMsg);
          });
        },
        async close() {
          for (const s of sockets) s.destroy();
          await new Promise<void>((resolve) => server.close(() => resolve()));
        },
      };
    };

    const numLights = 24;
    const lights = Array.from({ length: numLights }, (_, i) => ({
      key: `light-${i}`,
      name: `Light ${i}`,
      model: '200x-s',
      capabilities: { cct_min: 2700, cct_max: 6500, hsi_support: false },
    }));
    const lighting: Record<string, Record<string, unknown>> = Object.fromEntries(
      lights.map((l) => [l.key, { sleep: false, intensity: 500, mode: 'cct', cct: 4500 }])
    );
    const sseClients = new Set<http.ServerResponse>();
    const sockets = new Set<net.Socket>();
    const stats = {
      single: 0,
      batch: 0,
      status: 0,
      inFlight: 0,
      peakInFlight: 0,
      queueFull: 0,
      batchFailureMode: '' as '' | 'partial' | 'disconnected' | 'unavailable',
      actionLog: [] as Array<{ key: string; action: string; via: string }>,
    };

    let queued = 0;
    let tail = Promise.resolve();
    const serialize = <T>(fn: () => Promise<T>): Promise<T> => {
      if (queued >= 16) {
        stats.queueFull++;
        return Promise.reject(new Error('BLE command queue is full'));
      }
      queued++;
      const run = tail.then(fn, fn);
      tail = run.then(
        () => undefined,
        () => undefined
      );
      return run.finally(() => {
        queued--;
      });
    };

    const emitChanged = () => {
      const frame = `event: changed\ndata: ${JSON.stringify({ topic: 'status' })}\n\n`;
      for (const c of [...sseClients]) if (!c.destroyed) c.write(frame);
    };

    const applyAction = (key: string, action: string, body: Record<string, unknown>) => {
      const st = lighting[key];
      if (action === 'off') st.sleep = true;
      else if (action === 'on') st.sleep = false;
      else if (action === 'brightness') {
        st.sleep = false;
        st.intensity = Math.round(Number(body.value) * 10);
      } else if (action === 'cct') {
        st.sleep = false;
        st.cct = Math.round(Number(body.kelvin));
        if (body.brightness !== undefined) st.intensity = Math.round(Number(body.brightness) * 10);
      }
      return structuredClone(st);
    };

    const readJsonBody = (req: http.IncomingMessage) =>
      new Promise<Record<string, unknown>>((resolve) => {
        const chunks: Buffer[] = [];
        req.on('data', (c: Buffer) => chunks.push(c));
        req.on('end', () => resolve(JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')));
      });

    const daemon = http.createServer(async (req, res) => {
      const url = new URL(req.url ?? '/', 'http://127.0.0.1');
      if (req.method === 'GET' && url.pathname === '/health') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            connected: true,
            features: { verifiedCommands: true, events: true, batch: true },
            lights,
          })
        );
        return;
      }
      if (req.method === 'GET' && url.pathname === '/events') {
        res.writeHead(200, {
          'content-type': 'text/event-stream; charset=utf-8',
          'cache-control': 'no-cache',
          connection: 'keep-alive',
        });
        res.write(
          `event: status\ndata: ${JSON.stringify({ version: 1, updatedAt: new Date().toISOString(), connected: true, lighting, fans: {} })}\n\n`
        );
        sseClients.add(res);
        req.on('close', () => sseClients.delete(res));
        return;
      }
      if (req.method === 'GET' && url.pathname === '/dashboard/status') {
        stats.status++;
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            verified: true,
            result: { version: 1, updatedAt: new Date().toISOString(), connected: true, lighting, fans: {} },
          })
        );
        return;
      }
      if (req.method === 'POST' && url.pathname === '/batch') {
        stats.batch++;
        stats.inFlight++;
        stats.peakInFlight = Math.max(stats.peakInFlight, stats.inFlight);
        const body = await readJsonBody(req);
        try {
          if (stats.batchFailureMode === 'partial') {
            lighting['light-0'].sleep = false;
            lighting['light-0'].intensity = 910;
            emitChanged();
            res.writeHead(400, { 'content-type': 'application/json' });
            res.end(
              JSON.stringify({
                ok: false,
                error: 'Partial batch failure (other lights may have changed): light-1 timeout',
              })
            );
            return;
          }
          if (stats.batchFailureMode === 'disconnected') {
            res.writeHead(400, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ ok: false, error: 'Fixture light-1 is marked disconnected (away)' }));
            return;
          }
          if (stats.batchFailureMode === 'unavailable') {
            res.writeHead(503, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ ok: false, error: 'Bluetooth is offline' }));
            return;
          }
          const states = await serialize(async () => {
            await delay(10);
            const out: Record<string, unknown> = {};
            for (const key of body.targets as string[]) {
              out[key] = applyAction(key, String(body.action), (body.args as Record<string, unknown>) ?? {});
              stats.actionLog.push({ key, action: String(body.action), via: 'batch' });
            }
            return out;
          });
          emitChanged();
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: true, verified: true, result: { delivery: 'batched-unicast', states } }));
        } catch (err) {
          res.writeHead(400, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: false, error: (err as Error).message }));
        } finally {
          stats.inFlight--;
        }
        return;
      }
      const m = /^\/lights\/([^/]+)\/([^/]+)$/.exec(url.pathname);
      if (req.method === 'POST' && m) {
        stats.single++;
        stats.inFlight++;
        stats.peakInFlight = Math.max(stats.peakInFlight, stats.inFlight);
        const key = decodeURIComponent(m[1]);
        const action = m[2];
        const body = await readJsonBody(req);
        try {
          if (stats.batchFailureMode === 'disconnected' && key === 'light-1') {
            res.writeHead(400, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ ok: false, error: 'Fixture light-1 is marked disconnected (away)' }));
            return;
          }
          const updated = await serialize(async () => {
            await delay(8);
            const st = applyAction(key, action, body);
            stats.actionLog.push({ key, action, via: 'single' });
            return st;
          });
          emitChanged();
          res.writeHead(200, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: true, verified: true, result: updated }));
        } catch (err) {
          res.writeHead(400, { 'content-type': 'application/json' });
          res.end(JSON.stringify({ ok: false, error: (err as Error).message }));
        } finally {
          stats.inFlight--;
        }
        return;
      }
      res.writeHead(404, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error: 'not found' }));
    });
    daemon.on('connection', (s) => {
      sockets.add(s);
      s.on('close', () => sockets.delete(s));
    });
    await new Promise<void>((resolve) => daemon.listen(0, '127.0.0.1', resolve));
    const daemonPort = (daemon.address() as net.AddressInfo).port;
    const broker = await startFleetBroker();
    const ac = new AbortController();
    const bridgeDone = runMqttBridge({
      broker: `127.0.0.1:${broker.port}`,
      bleUrl: `http://127.0.0.1:${daemonPort}`,
      pollSeconds: 60,
      signal: ac.signal,
    });

    try {
      await broker.waitForCount((m) => m.topic.endsWith('/state'), numLights, 5000);
      await delay(50);
      broker.published.length = 0;

      // 1. 20-light room-off burst coalesces into 1 POST /batch with 0 /dashboard/status polls!
      broker.injectMany(
        Array.from({ length: 20 }, (_, i) => ({
          topic: `amaran/light-${i}/set`,
          payload: JSON.stringify({ state: 'OFF' }),
        }))
      );
      await broker.waitForCount((m) => m.topic.endsWith('/state') && JSON.parse(m.payload).state === 'OFF', 20, 5000);
      await delay(60);
      expect(stats.batch).toBe(1);
      expect(stats.single).toBe(0);
      expect(stats.status).toBe(0);
      expect(stats.queueFull).toBe(0);

      // 2. Heterogeneous 24-light burst stays bounded at <= 6 concurrent HTTP commands, 0 crashes, 0 status storms!
      broker.published.length = 0;
      stats.peakInFlight = 0;
      broker.injectMany(
        Array.from({ length: 24 }, (_, i) => ({
          topic: `amaran/light-${i}/set`,
          payload: JSON.stringify({ state: 'ON', color_temp_kelvin: 2700 + i * 150, brightness: 20 + i * 3 }),
        }))
      );
      await broker.waitForCount((m) => m.topic.endsWith('/state') && JSON.parse(m.payload).state === 'ON', 24, 5000);
      await delay(60);
      expect(stats.peakInFlight).toBeLessThanOrEqual(6);
      expect(stats.queueFull).toBe(0);
      expect(stats.status).toBe(0);

      // 3. Duplicate commands to same light within batch window preserve exact FIFO order!
      broker.published.length = 0;
      stats.actionLog.length = 0;
      broker.injectMany([
        {
          topic: 'amaran/light-0/set',
          payload: JSON.stringify({ state: 'ON', color_temp_kelvin: 3200, brightness: 70 }),
        },
        { topic: 'amaran/light-0/set', payload: JSON.stringify({ state: 'OFF' }) },
      ]);
      await broker.waitForCount(
        (m) => m.topic === 'amaran/light-0/state' && JSON.parse(m.payload).state === 'OFF',
        1,
        5000
      );
      expect(stats.actionLog.filter((e) => e.key === 'light-0').map((e) => e.action)).toEqual(['cct', 'off']);
      expect(stats.status).toBe(0);

      // 4. External `changed` event while idle still triggers immediate /dashboard/status sync!
      await delay(300);
      broker.published.length = 0;
      lighting['light-2'].intensity = 840;
      emitChanged();
      await broker.waitForCount(
        (m) => m.topic === 'amaran/light-2/state' && JSON.parse(m.payload).brightness === 84,
        1,
        5000
      );
      expect(stats.status).toBe(1);

      // 5. Partial batch failure reconciles state via /dashboard/status!
      broker.published.length = 0;
      stats.batchFailureMode = 'partial';
      broker.injectMany([
        { topic: 'amaran/light-0/set', payload: JSON.stringify({ brightness: 91 }) },
        { topic: 'amaran/light-1/set', payload: JSON.stringify({ brightness: 91 }) },
      ]);
      await broker.waitForCount(
        (m) => m.topic === 'amaran/light-0/state' && JSON.parse(m.payload).brightness === 91,
        1,
        5000
      );
      expect(stats.status).toBe(2);

      // 6. Pre-delivery batch failure (one light disconnected) falls back per-light so healthy light-0 succeeds!
      broker.published.length = 0;
      stats.batchFailureMode = 'disconnected';
      broker.injectMany([
        { topic: 'amaran/light-0/set', payload: JSON.stringify({ brightness: 42 }) },
        { topic: 'amaran/light-1/set', payload: JSON.stringify({ brightness: 42 }) },
      ]);
      await broker.waitForCount(
        (m) => m.topic === 'amaran/light-0/state' && JSON.parse(m.payload).brightness === 42,
        1,
        5000
      );
      expect(lighting['light-0'].intensity).toBe(420);
      // Let the sequential fallback for disconnected light-1 finish before starting step 7.
      await delay(40);
      stats.batchFailureMode = '';

      // 7. Dropped daemon / unavailable HTTP 503 mid-burst does not crash the bridge or fan out per-light retries!
      const singleBeforeDrop = stats.single;
      const batchBeforeDrop = stats.batch;
      stats.batchFailureMode = 'unavailable';
      broker.injectMany([
        { topic: 'amaran/light-0/set', payload: JSON.stringify({ state: 'OFF' }) },
        { topic: 'amaran/light-1/set', payload: JSON.stringify({ state: 'OFF' }) },
      ]);
      await delay(60);
      expect(stats.batch).toBe(batchBeforeDrop + 1);
      expect(stats.single).toBe(singleBeforeDrop);
      stats.batchFailureMode = '';

      // Subsequent burst after daemon recovers still succeeds via POST /batch!
      broker.published.length = 0;
      const batchBeforeRecover = stats.batch;
      broker.injectMany([
        { topic: 'amaran/light-0/set', payload: JSON.stringify({ brightness: 55 }) },
        { topic: 'amaran/light-1/set', payload: JSON.stringify({ brightness: 55 }) },
      ]);
      await broker.waitForCount((m) => m.topic.endsWith('/state') && JSON.parse(m.payload).brightness === 55, 2, 5000);
      expect(stats.batch).toBe(batchBeforeRecover + 1);
    } finally {
      ac.abort();
      await bridgeDone;
      for (const c of [...sseClients]) c.destroy();
      for (const s of [...sockets]) s.destroy();
      await new Promise<void>((resolve) => daemon.close(() => resolve()));
      await broker.close();
    }
  });

  it('does not swallow immediate external changed events after failed local MQTT commands', async () => {
    const startInjectBroker = async () => {
      const published: Array<{ topic: string; payload: string }> = [];
      const listeners = new Set<(msg: { topic: string; payload: string }) => void>();
      const sockets = new Set<net.Socket>();
      const server = net.createServer((socket) => {
        sockets.add(socket);
        let rx: Buffer = Buffer.alloc(0);
        socket.on('data', (chunk: Buffer) => {
          rx = Buffer.concat([rx, chunk]);
          const { packets, rest } = decodeMqttPackets(rx);
          rx = rest;
          for (const pkt of packets) {
            if (pkt.type === 1) {
              socket.write(Buffer.from([0x20, 0x02, 0x00, 0x00]));
            } else if (pkt.type === 3) {
              const msg = parsePublishBody(pkt.flags, pkt.body);
              published.push(msg);
              for (const fn of [...listeners]) fn(msg);
            } else if (pkt.type === 8) {
              const pid = pkt.body.readUInt16BE(0);
              socket.write(Buffer.from([0x90, 0x03, (pid >> 8) & 0xff, pid & 0xff, 0x00]));
            } else if (pkt.type === 12) {
              socket.write(Buffer.from([0xd0, 0x00]));
            } else if (pkt.type === 14) {
              socket.end();
            }
          }
        });
        socket.on('close', () => sockets.delete(socket));
        socket.on('error', () => sockets.delete(socket));
      });
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
      const { port } = server.address() as net.AddressInfo;
      return {
        port,
        published,
        inject(topic: string, payload: string) {
          const frame = encodePublishPacket(topic, payload, false);
          for (const s of [...sockets]) if (!s.destroyed) s.write(frame);
        },
        injectMany(messages: Array<{ topic: string; payload: string }>) {
          const frame = Buffer.concat(messages.map((m) => encodePublishPacket(m.topic, m.payload, false)));
          for (const s of [...sockets]) if (!s.destroyed) s.write(frame);
        },
        waitForPublish(predicate: (m: { topic: string; payload: string }) => boolean, timeoutMs = 3000) {
          const existing = published.find(predicate);
          if (existing) return Promise.resolve(existing);
          return new Promise<{ topic: string; payload: string }>((resolve, reject) => {
            const timer = setTimeout(() => {
              listeners.delete(onMsg);
              reject(new Error('Timed out waiting for MQTT publish'));
            }, timeoutMs);
            const onMsg = (msg: { topic: string; payload: string }) => {
              if (predicate(msg)) {
                clearTimeout(timer);
                listeners.delete(onMsg);
                resolve(msg);
              }
            };
            listeners.add(onMsg);
          });
        },
        async close() {
          for (const s of sockets) s.destroy();
          await new Promise<void>((resolve) => server.close(() => resolve()));
        },
      };
    };

    const lights = Array.from({ length: 4 }, (_, i) => ({
      key: `light-${i}`,
      name: `Light ${i}`,
      model: '200x-s',
      capabilities: { cct_min: 2700, cct_max: 6500, hsi_support: false },
    }));
    const lighting: Record<string, Record<string, unknown>> = Object.fromEntries(
      lights.map((l) => [l.key, { sleep: false, intensity: 500, mode: 'cct', cct: 4500 }])
    );
    const sseClients = new Set<http.ServerResponse>();
    const sockets = new Set<net.Socket>();
    const stats = {
      status: 0,
      single: 0,
      batch: 0,
      inFlight: 0,
      mode: 'single_error' as 'single_error' | 'unavailable' | 'pre_delivery_fail',
    };
    const emitChanged = () => {
      const frame = `event: changed\ndata: ${JSON.stringify({ topic: 'status' })}\n\n`;
      for (const c of [...sseClients]) if (!c.destroyed) c.write(frame);
    };
    const waitUntil = async (cond: () => boolean, timeoutMs = 3000) => {
      const deadline = Date.now() + timeoutMs;
      while (!cond()) {
        if (Date.now() > deadline) throw new Error('Timed out waiting for daemon condition');
        await delay(5);
      }
    };

    const daemon = http.createServer((req, res) => {
      const url = new URL(req.url ?? '/', 'http://127.0.0.1');
      if (req.method === 'GET' && url.pathname === '/health') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            connected: true,
            features: { verifiedCommands: true, events: true, batch: true },
            lights,
          })
        );
        return;
      }
      if (req.method === 'GET' && url.pathname === '/events') {
        res.writeHead(200, {
          'content-type': 'text/event-stream; charset=utf-8',
          'cache-control': 'no-cache',
          connection: 'keep-alive',
        });
        res.write(
          `event: status\ndata: ${JSON.stringify({ version: 1, updatedAt: new Date().toISOString(), connected: true, lighting, fans: {} })}\n\n`
        );
        sseClients.add(res);
        req.on('close', () => sseClients.delete(res));
        return;
      }
      if (req.method === 'GET' && url.pathname === '/dashboard/status') {
        stats.status++;
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            ok: true,
            verified: true,
            result: { version: 1, updatedAt: new Date().toISOString(), connected: true, lighting, fans: {} },
          })
        );
        return;
      }
      if (req.method === 'POST' && url.pathname === '/batch') {
        stats.batch++;
        stats.inFlight++;
        req.resume();
        req.on('end', () => {
          if (stats.mode === 'pre_delivery_fail') {
            res.writeHead(400, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ ok: false, error: 'Fixture light-1 is marked disconnected (away)' }));
          } else {
            res.writeHead(503, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ ok: false, error: 'Bluetooth is offline' }));
          }
          stats.inFlight--;
        });
        return;
      }
      if (req.method === 'POST' && url.pathname.startsWith('/lights/')) {
        stats.single++;
        stats.inFlight++;
        req.resume();
        req.on('end', () => {
          if (stats.mode === 'pre_delivery_fail') {
            res.writeHead(400, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ ok: false, error: 'Fixture is marked disconnected (away)' }));
          } else {
            res.writeHead(503, { 'content-type': 'application/json' });
            res.end(JSON.stringify({ ok: false, error: 'Bluetooth is offline' }));
          }
          stats.inFlight--;
        });
        return;
      }
      res.writeHead(404, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error: 'not found' }));
    });
    daemon.on('connection', (s) => {
      sockets.add(s);
      s.on('close', () => sockets.delete(s));
    });
    await new Promise<void>((resolve) => daemon.listen(0, '127.0.0.1', resolve));
    const daemonPort = (daemon.address() as net.AddressInfo).port;
    const broker = await startInjectBroker();
    const ac = new AbortController();
    const bridgeDone = runMqttBridge({
      broker: `127.0.0.1:${broker.port}`,
      bleUrl: `http://127.0.0.1:${daemonPort}`,
      pollSeconds: 60,
      signal: ac.signal,
    });

    try {
      await broker.waitForPublish((m) => m.topic === 'amaran/light-3/state');
      expect(stats.status).toBe(0);

      // 1. Single-command 503 failure -> external `changed` arriving within 50ms MUST trigger /dashboard/status sync.
      stats.mode = 'single_error';
      broker.published.length = 0;
      broker.inject('amaran/light-0/set', JSON.stringify({ brightness: 33 }));
      await waitUntil(() => stats.single >= 1 && stats.inFlight === 0);
      await delay(15);
      lighting['light-2'].intensity = 770;
      emitChanged();
      await broker.waitForPublish((m) => m.topic === 'amaran/light-2/state' && JSON.parse(m.payload).brightness === 77);
      expect(stats.status).toBe(1);

      // 2. Batch 503 Unavailable failure -> external `changed` arriving within 50ms MUST trigger /dashboard/status sync.
      stats.mode = 'unavailable';
      const batchBefore = stats.batch;
      broker.published.length = 0;
      broker.injectMany([
        { topic: 'amaran/light-0/set', payload: JSON.stringify({ state: 'OFF' }) },
        { topic: 'amaran/light-1/set', payload: JSON.stringify({ state: 'OFF' }) },
      ]);
      await waitUntil(() => stats.batch > batchBefore && stats.inFlight === 0);
      await delay(15);
      lighting['light-2'].intensity = 660;
      emitChanged();
      await broker.waitForPublish((m) => m.topic === 'amaran/light-2/state' && JSON.parse(m.payload).brightness === 66);
      expect(stats.status).toBe(2);

      // 3. Batch 400 PreDelivery failure + failing fallbacks -> external `changed` within 50ms MUST trigger sync.
      stats.mode = 'pre_delivery_fail';
      const singlesBefore = stats.single;
      broker.published.length = 0;
      broker.injectMany([
        { topic: 'amaran/light-0/set', payload: JSON.stringify({ brightness: 44 }) },
        { topic: 'amaran/light-1/set', payload: JSON.stringify({ brightness: 44 }) },
      ]);
      await waitUntil(() => stats.single >= singlesBefore + 2 && stats.inFlight === 0);
      await delay(15);
      lighting['light-2'].intensity = 580;
      emitChanged();
      await broker.waitForPublish((m) => m.topic === 'amaran/light-2/state' && JSON.parse(m.payload).brightness === 58);
      expect(stats.status).toBe(3);
    } finally {
      ac.abort();
      await bridgeDone;
      for (const c of [...sseClients]) c.destroy();
      for (const s of [...sockets]) s.destroy();
      await new Promise<void>((resolve) => daemon.close(() => resolve()));
      await broker.close();
    }
  });
  it('encodes multi-topic SUBSCRIBE packets, chunks at 64 topics, and frames fragmented/1-byte-varint TCP streams', async () => {
    // 1. Multi-topic SUBSCRIBE packet codec
    expect(() => encodeSubscribePacket(1, [])).toThrow('at least one topic');
    const multiSub = encodeSubscribePacket(42, ['amaran/a/set', 'amaran/b/set', 'amaran/c/set']);
    const decoded = decodeMqttPackets(multiSub);
    expect(decoded.rest.length).toBe(0);
    expect(decoded.packets).toHaveLength(1);
    expect(decoded.packets[0].type).toBe(8);
    expect(decoded.packets[0].body.readUInt16BE(0)).toBe(42);
    const parsedTopics: string[] = [];
    let offset = 2;
    while (offset < decoded.packets[0].body.length) {
      const len = decoded.packets[0].body.readUInt16BE(offset);
      parsedTopics.push(decoded.packets[0].body.subarray(offset + 2, offset + 2 + len).toString('utf8'));
      expect(decoded.packets[0].body[offset + 2 + len]).toBe(0x00);
      offset += 2 + len + 1;
    }
    expect(parsedTopics).toEqual(['amaran/a/set', 'amaran/b/set', 'amaran/c/set']);

    // 2. MqttPacketFramer: 3-byte varint remaining length (> 16,384B) split byte-by-byte across 1-byte TCP chunks!
    const framer = new MqttPacketFramer();
    const payloadStr = 'A'.repeat(20_000);
    const bigPub = encodePublishPacket('amaran/big/set', payloadStr, false);
    const followUp = encodePublishPacket('amaran/desk/set', '{"state":"ON"}', false);
    // Feed the first 8 bytes (header + 3-byte varint + partial topic) 1 byte at a time!
    for (let i = 0; i < 8; i++) {
      expect(framer.push(bigPub.subarray(i, i + 1))).toEqual([]);
    }
    // Feed the rest in 512-byte chunks, ending with the back-to-back followUp packet
    const tail = Buffer.concat([bigPub.subarray(8), followUp]);
    const collected = [];
    for (let i = 0; i < tail.length; i += 512) {
      collected.push(...framer.push(tail.subarray(i, Math.min(i + 512, tail.length))));
    }
    expect(framer.bufferedBytes).toBe(0);
    expect(collected).toHaveLength(2);
    expect(parsePublishBody(collected[0].flags, collected[0].body)).toEqual({
      topic: 'amaran/big/set',
      payload: payloadStr,
    });
    expect(parsePublishBody(collected[1].flags, collected[1].body)).toEqual({
      topic: 'amaran/desk/set',
      payload: '{"state":"ON"}',
    });

    // 3. Live runMqttBridge with N=70 lights sends exactly 2 SUBSCRIBE packets (64 + 6 = 70 topics)
    const lights = Array.from({ length: 70 }, (_, i) => ({
      key: `l${i}`,
      name: `Light ${i}`,
      model: '200x-s',
      capabilities: { cct_min: 2700, cct_max: 6500, hsi_support: false },
    }));
    const daemon = http.createServer((req, res) => {
      const url = new URL(req.url ?? '/', 'http://127.0.0.1');
      if (url.pathname === '/health') {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: true, connected: true, features: { events: true }, lights }));
        return;
      }
      if (url.pathname === '/events') {
        res.writeHead(200, { 'content-type': 'text/event-stream; charset=utf-8' });
        res.write(': connected\n\n');
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true, verified: true, result: { lighting: {} } }));
    });
    await new Promise<void>((resolve) => daemon.listen(0, '127.0.0.1', resolve));
    const daemonPort = (daemon.address() as net.AddressInfo).port;

    const subPacketSizes: number[] = [];
    const sockets = new Set<net.Socket>();
    const broker = net.createServer((socket) => {
      sockets.add(socket);
      const brokerFramer = new MqttPacketFramer();
      socket.on('data', (chunk: Buffer) => {
        for (const pkt of brokerFramer.push(chunk)) {
          if (pkt.type === 1) {
            socket.write(Buffer.from([0x20, 0x02, 0x00, 0x00]));
          } else if (pkt.type === 8) {
            const pid = pkt.body.readUInt16BE(0);
            let p = 2;
            let count = 0;
            while (p + 2 <= pkt.body.length) {
              const tlen = pkt.body.readUInt16BE(p);
              p += 2 + tlen + 1;
              count++;
            }
            subPacketSizes.push(count);
            socket.write(
              Buffer.concat([Buffer.from([0x90, 2 + count, (pid >> 8) & 0xff, pid & 0xff]), Buffer.alloc(count, 0)])
            );
          }
        }
      });
    });
    await new Promise<void>((resolve) => broker.listen(0, '127.0.0.1', resolve));
    const brokerPort = (broker.address() as net.AddressInfo).port;
    const ac = new AbortController();
    const bridge = runMqttBridge({
      broker: `127.0.0.1:${brokerPort}`,
      bleUrl: `http://127.0.0.1:${daemonPort}`,
      signal: ac.signal,
    });
    try {
      const deadline = Date.now() + 5000;
      while (subPacketSizes.reduce((a, b) => a + b, 0) < 70 && Date.now() < deadline) await delay(10);
      expect(subPacketSizes).toEqual([64, 6]);
    } finally {
      ac.abort();
      await bridge;
      for (const s of sockets) s.destroy();
      await new Promise<void>((resolve) => broker.close(() => resolve()));
      daemon.closeAllConnections();
      await new Promise<void>((resolve) => daemon.close(() => resolve()));
    }
  });

  it('rejects malformed 5-byte MQTT varints and oversized frames cleanly without crashing runMqttBridge', async () => {
    const malformed = Buffer.from([0x30, 0x80, 0x80, 0x80, 0x80, 0x00]);
    expect(() => decodeMqttPackets(malformed)).toThrow('Malformed MQTT remaining length');

    // Single-chunk rejection in MqttPacketFramer
    const singleFramer = new MqttPacketFramer();
    expect(() => singleFramer.push(malformed)).toThrow('Malformed MQTT remaining length');
    expect(singleFramer.bufferedBytes).toBe(0);

    // Byte-by-byte 1B chunk rejection in MqttPacketFramer clears buffered state
    const byteFramer = new MqttPacketFramer();
    for (let i = 0; i < 4; i++) {
      expect(byteFramer.push(malformed.subarray(i, i + 1))).toEqual([]);
    }
    expect(() => byteFramer.push(malformed.subarray(4, 5))).toThrow('Malformed MQTT remaining length');
    expect(byteFramer.bufferedBytes).toBe(0);

    // Single-chunk oversized incomplete header (> 16 MiB) is rejected immediately without waiting for another chunk!
    const oversizeHeader = Buffer.from([0x30, 0x80, 0x80, 0x80, 0x10]); // 33,554,432 bytes
    const immediateOversizeFramer = new MqttPacketFramer();
    expect(() => immediateOversizeFramer.push(oversizeHeader)).toThrow('exceeds maximum buffer size');
    expect(immediateOversizeFramer.bufferedBytes).toBe(0);

    // Oversized incomplete header split across chunks is also rejected immediately on completion of varint
    const oversizeFramer = new MqttPacketFramer();
    oversizeFramer.push(oversizeHeader.subarray(0, 2));
    expect(() => oversizeFramer.push(oversizeHeader.subarray(2))).toThrow('exceeds maximum buffer size');
    expect(oversizeFramer.bufferedBytes).toBe(0);

    // Coalesced valid 16 MiB frame minus 1 byte followed by [lastByte, PINGRESP] decodes BOTH packets cleanly!
    const maxFrameBytes = 16 * 1024 * 1024;
    const topic = 'a';
    // Header (1B) + 4B varint + 2B topicLen + 1B topic = 8 bytes overhead; body = maxFrameBytes - 5 bytes
    const payloadLen = maxFrameBytes - 1 - 4 - 2 - topic.length;
    const nearLimitFrame = Buffer.alloc(maxFrameBytes);
    nearLimitFrame[0] = 0x30;
    let rem = maxFrameBytes - 5;
    for (let i = 1; i <= 4; i++) {
      let digit = rem % 128;
      rem = Math.floor(rem / 128);
      if (rem > 0) digit |= 0x80;
      nearLimitFrame[i] = digit;
    }
    nearLimitFrame.writeUInt16BE(topic.length, 5);
    nearLimitFrame.write(topic, 7, 'utf8');
    nearLimitFrame.fill(0x61, 8);
    const pingResp = Buffer.from([0xd0, 0x00]);
    const coalescedFramer = new MqttPacketFramer();
    expect(coalescedFramer.push(nearLimitFrame.subarray(0, maxFrameBytes - 1))).toEqual([]);
    const both = coalescedFramer.push(Buffer.concat([nearLimitFrame.subarray(maxFrameBytes - 1), pingResp]));
    expect(coalescedFramer.bufferedBytes).toBe(0);
    expect(both).toHaveLength(2);
    expect(both[0].type).toBe(3);
    expect(both[0].body.length).toBe(maxFrameBytes - 5);
    expect(both[0].body.subarray(2 + topic.length).length).toBe(payloadLen);
    expect(both[1].type).toBe(13); // PINGRESP

    // Live runMqttBridge closes cleanly without throwing when broker sends malformed 5-byte varint
    const daemon = await startTestBleDaemon({ initialIntensity: 500 });
    const sockets = new Set<net.Socket>();
    const evilBroker = net.createServer((socket) => {
      sockets.add(socket);
      socket.once('data', () => {
        socket.write(Buffer.from([0x20, 0x02, 0x00, 0x00]));
        setTimeout(() => {
          if (!socket.destroyed) socket.write(malformed);
        }, 20);
      });
    });
    await new Promise<void>((resolve) => evilBroker.listen(0, '127.0.0.1', resolve));
    const evilPort = (evilBroker.address() as net.AddressInfo).port;
    const ac = new AbortController();
    try {
      await runMqttBridge({
        broker: `127.0.0.1:${evilPort}`,
        bleUrl: `http://127.0.0.1:${daemon.port}`,
        signal: ac.signal,
      });
    } finally {
      ac.abort();
      for (const s of sockets) s.destroy();
      await new Promise<void>((resolve) => evilBroker.close(() => resolve()));
      await daemon.close();
    }
  });
});

describe('shell completions', () => {
  it('generates bash, zsh, and fish completion scripts from Commander metadata', () => {
    const program = new Command('amaran-cli');
    program.command('list').description('List lights').option('--json', 'JSON output');
    registerCompletions(program);

    const bash = generateCompletionScript(program, 'bash');
    expect(bash).toContain('complete -F _amaran_cli_completions amaran-cli');
    expect(bash).toContain('list');

    const zsh = generateCompletionScript(program, 'zsh');
    expect(zsh).toContain('#compdef amaran-cli');
    expect(zsh).toContain("'list:List lights'");

    const fish = generateCompletionScript(program, 'fish');
    expect(fish).toContain("complete -c amaran-cli -n '__fish_use_subcommand' -a 'list'");

    expect(() => generateCompletionScript(program, 'tcsh')).toThrow('Unsupported shell');
  });
});
