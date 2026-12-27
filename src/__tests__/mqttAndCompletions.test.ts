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
