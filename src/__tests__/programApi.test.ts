import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';
import { expect, it, vi } from 'vitest';
import { VerifiedController } from '../ble/controller.js';
import { createBleServer } from '../ble/server.js';
import { waitForProgram } from '../commands/deviceControl/program.js';
import BleHttpController from '../deviceControl/bleHttpControl.js';

function makeTestServer() {
  const config = {
    netKey: '0'.repeat(32),
    appKey: '1'.repeat(32),
    source: 32766,
    lights: [{ key: 'back', name: 'Back', mac: '', address: 10, model: '150c' as const }],
  };
  const link = {
    ready: true,
    connect: async () => undefined,
    disconnect: async () => undefined,
    send: async () => undefined,
    readState: async () => ({
      mode: 'cct' as const,
      cct: 3200,
      gm: 0,
      intensity: 0,
      sleep: false,
      observedAt: new Date().toISOString(),
    }),
    readFan: async () => ({
      mode: 1,
      speed: 0,
      temperature: 30,
      highTemperature: false,
      supported: {
        smart: true,
        medium: true,
        manual: false,
        off: false,
        silent: false,
        low: false,
        high: false,
        max: false,
      },
    }),
  };
  return createBleServer(new VerifiedController(config, link));
}

it('routes numeric live samples independently from job status and validates them', async () => {
  const server = makeTestServer();
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  if (!address || typeof address === 'string') throw new Error('No test address');
  const base = `http://127.0.0.1:${address.port}`;
  try {
    const response = await fetch(`${base}/programs`, {
      method: 'POST',
      body: JSON.stringify({
        kind: 'picker',
        targets: ['back'],
        duration: 2,
        restore: false,
        source: { kind: 'samples', media: 'image' },
      }),
    });
    const { result: job } = await response.json();
    const accepted = await fetch(`${base}/programs/${job.id}/sample`, { method: 'POST', body: '{"rgb":[0,0,0]}' });
    expect(accepted.status).toBe(200);
    expect(await accepted.json()).toMatchObject({ ok: true, result: { accepted: true } });
    const invalid = await fetch(`${base}/programs/${job.id}/sample`, { method: 'POST', body: '{"rms":0.5}' });
    expect(invalid.status).toBe(400);
    await vi.waitFor(
      async () => {
        const res = await fetch(`${base}/programs/${job.id}`);
        expect((await res.json()).result.frames).toBe(1);
      },
      { timeout: 2000, interval: 25 }
    );
    await fetch(`${base}/programs/${job.id}`, { method: 'DELETE' });
  } finally {
    await server.stopPrograms();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});

it('supports event-driven GET /programs/:id?wait=<ms>, validates bounds, and wakes on completion, disconnect, or shutdown', async () => {
  const server = makeTestServer();
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as AddressInfo;
  const base = `http://127.0.0.1:${port}`;
  try {
    const startRes = await fetch(`${base}/programs`, {
      method: 'POST',
      body: JSON.stringify({
        kind: 'timeline',
        targets: ['back'],
        duration: 5,
        restore: false,
        steps: [{ at: 4.5, action: 'brightness', args: { value: 20 } }],
      }),
    });
    const { result: job } = (await startRes.json()) as { result: { id: string; state: string } };

    // Invalid wait parameter returns 400
    const badWait = await fetch(`${base}/programs/${job.id}?wait=-1`);
    expect(badWait.status).toBe(400);
    const badText = await fetch(`${base}/programs/${job.id}?wait=nope`);
    expect(badText.status).toBe(400);

    // Client disconnect mid-wait cleans up cleanly without hanging
    const disconnectAc = new AbortController();
    const disconnectReq = fetch(`${base}/programs/${job.id}?wait=30000`, { signal: disconnectAc.signal });
    await delay(40);
    disconnectAc.abort();
    await expect(disconnectReq).rejects.toThrow();

    // Waiting wakes immediately when job finishes/stops
    const waitPromise = fetch(`${base}/programs/${job.id}?wait=30000`).then((r) => r.json());
    await delay(50);
    const stoppedAt = Date.now();
    await fetch(`${base}/programs/${job.id}`, { method: 'DELETE' });
    const waited = (await waitPromise) as { ok: boolean; result: { state: string } };
    expect(Date.now() - stoppedAt).toBeLessThan(200);
    expect(waited.ok).toBe(true);
    expect(waited.result.state).toBe('cancelled');

    // Already terminal job returns immediately even with large wait
    const t0 = Date.now();
    const alreadyDone = (await (await fetch(`${base}/programs/${job.id}?wait=30000`)).json()) as {
      result: { state: string };
    };
    expect(Date.now() - t0).toBeLessThan(150);
    expect(alreadyDone.result.state).toBe('cancelled');

    // Server shutdown (closeStreams) wakes in-flight ?wait= immediately
    const start2 = await fetch(`${base}/programs`, {
      method: 'POST',
      body: JSON.stringify({
        kind: 'timeline',
        targets: ['back'],
        duration: 10,
        restore: false,
        steps: [{ at: 9.5, action: 'brightness', args: { value: 10 } }],
      }),
    });
    const { result: job2 } = (await start2.json()) as { result: { id: string } };
    const shutdownWait = fetch(`${base}/programs/${job2.id}?wait=30000`).then((r) => r.json());
    await delay(50);
    const closeAt = Date.now();
    server.closeStreams();
    const shutdownResult = (await shutdownWait) as { ok: boolean; result: { id: string } };
    expect(Date.now() - closeAt).toBeLessThan(200);
    expect(shutdownResult.ok).toBe(true);
    expect(shutdownResult.result.id).toBe(job2.id);
  } finally {
    await server.stopPrograms();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});

it('waitForProgram aborts immediately on Ctrl-C and falls back cleanly on legacy daemons ignoring or rejecting ?wait=', async () => {
  // 1. Real server + BleHttpController: Ctrl-C aborts in-flight ?wait= and stops job in < 100ms
  const server = makeTestServer();
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as AddressInfo;
  const base = `http://127.0.0.1:${port}`;
  const ble = await BleHttpController.connect(base);
  try {
    const started = await new Promise<{ id: string; state: 'preparing' | 'running' }>((resolve, reject) => {
      ble.startProgram(
        {
          kind: 'timeline',
          targets: ['back'],
          duration: 10,
          restore: false,
          steps: [{ at: 9.5, action: 'brightness', args: { value: 25 } }],
        },
        (ok, msg, data) =>
          ok ? resolve((data as { data: { id: string; state: 'preparing' | 'running' } }).data) : reject(new Error(msg))
      );
    });
    const ac = new AbortController();
    let abortedAt = 0;
    setTimeout(() => {
      abortedAt = Date.now();
      ac.abort();
    }, 80);
    const finalStatus = await waitForProgram(ble, started, { signal: ac.signal, waitMs: 30_000 });
    expect(Date.now() - abortedAt).toBeLessThan(150);
    expect(finalStatus.state).toBe('cancelled');

    // Non-finite waitMs in BleHttpController.waitProgram safely clamps to ?wait=0 (not ?wait=NaN)
    const nanStatus = await new Promise<{ id: string; state: string }>((resolve, reject) => {
      ble.waitProgram(started.id, Number.NaN, undefined, (ok, msg, data) =>
        ok ? resolve((data as { data: { id: string; state: string } }).data) : reject(new Error(msg))
      );
    });
    expect(nanStatus.state).toBe('cancelled');
  } finally {
    await ble.disconnect();
    await server.stopPrograms();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }

  // 2. Legacy TS daemon ignoring ?wait= even over >= 100ms WAN/Tailscale RTT -> still hits fallback sleep (no busy-spin!)
  let legacyCalls = 0;
  const legacyTs = http.createServer((req, res) => {
    const url = new URL(req.url ?? '/', 'http://127.0.0.1');
    if (url.pathname === '/') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: true,
          features: { programs: true },
          lights: [{ key: 'back', name: 'Back' }],
          groups: [],
        })
      );
      return;
    }
    if (url.pathname === '/programs/job-legacy') {
      legacyCalls++;
      const callNum = legacyCalls;
      // Simulate 120ms WAN RTT returning non-terminal immediately on call 1 & 2, terminal on call 3
      setTimeout(() => {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({ ok: true, result: { id: 'job-legacy', state: callNum >= 3 ? 'completed' : 'running' } })
        );
      }, 120);
      return;
    }
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, result: {} }));
  });
  await new Promise<void>((resolve) => legacyTs.listen(0, '127.0.0.1', resolve));
  const legacyTsPort = (legacyTs.address() as AddressInfo).port;
  const bleLegacyTs = await BleHttpController.connect(`http://127.0.0.1:${legacyTsPort}`);
  try {
    const t0 = Date.now();
    const done = await waitForProgram(
      bleLegacyTs,
      { id: 'job-legacy', state: 'running' },
      { waitMs: 30_000, legacyPollMs: 120 }
    );
    expect(done.state).toBe('completed');
    expect(legacyCalls).toBe(3);
    // 3x 120ms WAN RTT + 2x 120ms fallback sleeps (>= 520ms) prove zero busy-spin even over >100ms RTT!
    expect(Date.now() - t0).toBeGreaterThanOrEqual(520);
  } finally {
    await bleLegacyTs.disconnect();
    legacyTs.closeAllConnections();
    await new Promise<void>((resolve) => legacyTs.close(() => resolve()));
  }

  // 3. Legacy Rust daemon rejecting ?wait= in path -> switches off ?wait= cleanly
  let waitRejections = 0;
  let plainPolls = 0;
  const legacyRust = http.createServer((req, res) => {
    const raw = req.url ?? '/';
    if (raw === '/') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: true,
          features: { programs: true },
          lights: [{ key: 'back', name: 'Back' }],
          groups: [],
        })
      );
      return;
    }
    if (raw.includes('?wait=')) {
      waitRejections++;
      res.writeHead(400, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error: `Unknown program ${raw.slice('/programs/'.length)}` }));
      return;
    }
    if (raw === '/programs/job-rust') {
      plainPolls++;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({ ok: true, result: { id: 'job-rust', state: plainPolls >= 2 ? 'completed' : 'running' } })
      );
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise<void>((resolve) => legacyRust.listen(0, '127.0.0.1', resolve));
  const legacyRustPort = (legacyRust.address() as AddressInfo).port;
  const bleLegacyRust = await BleHttpController.connect(`http://127.0.0.1:${legacyRustPort}`);
  try {
    const done = await waitForProgram(
      bleLegacyRust,
      { id: 'job-rust', state: 'running' },
      { waitMs: 30_000, legacyPollMs: 50 }
    );
    expect(done.state).toBe('completed');
    expect(waitRejections).toBe(1);
    expect(plainPolls).toBe(2);
  } finally {
    await bleLegacyRust.disconnect();
    legacyRust.closeAllConnections();
    await new Promise<void>((resolve) => legacyRust.close(() => resolve()));
  }

  // 4. HTTP 404 with plain "not found" triggers fallback to plain GET /programs/:id
  let notFoundWaitCalls = 0;
  let notFoundPlainCalls = 0;
  const legacy404 = http.createServer((req, res) => {
    const raw = req.url ?? '/';
    if (raw === '/') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: true,
          features: { programs: true },
          lights: [{ key: 'back', name: 'Back' }],
          groups: [],
        })
      );
      return;
    }
    if (raw.includes('?wait=')) {
      notFoundWaitCalls++;
      res.writeHead(404, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error: 'not found' }));
      return;
    }
    if (raw === '/programs/job-404') {
      notFoundPlainCalls++;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true, result: { id: 'job-404', state: 'completed' } }));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise<void>((resolve) => legacy404.listen(0, '127.0.0.1', resolve));
  const legacy404Port = (legacy404.address() as AddressInfo).port;
  const bleLegacy404 = await BleHttpController.connect(`http://127.0.0.1:${legacy404Port}`);
  try {
    const done = await waitForProgram(
      bleLegacy404,
      { id: 'job-404', state: 'running' },
      { waitMs: 30_000, legacyPollMs: 20 }
    );
    expect(done.state).toBe('completed');
    expect(notFoundWaitCalls).toBe(1);
    expect(notFoundPlainCalls).toBe(1);
  } finally {
    await bleLegacy404.disconnect();
    legacy404.closeAllConnections();
    await new Promise<void>((resolve) => legacy404.close(() => resolve()));
  }

  // 5. HTTP 400 "Unknown program <id>" (without ?wait=) propagates immediately WITHOUT falling back!
  let unknownPlainCalls = 0;
  const unknownServer = http.createServer((req, res) => {
    const raw = req.url ?? '/';
    if (raw === '/') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: true,
          features: { programs: true },
          lights: [{ key: 'back', name: 'Back' }],
          groups: [],
        })
      );
      return;
    }
    if (raw.includes('?wait=')) {
      res.writeHead(400, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error: 'Unknown program job-missing' }));
      return;
    }
    unknownPlainCalls++;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, result: { id: 'job-missing', state: 'completed' } }));
  });
  await new Promise<void>((resolve) => unknownServer.listen(0, '127.0.0.1', resolve));
  const unknownPort = (unknownServer.address() as AddressInfo).port;
  const bleUnknown = await BleHttpController.connect(`http://127.0.0.1:${unknownPort}`);
  try {
    await expect(
      waitForProgram(bleUnknown, { id: 'job-missing', state: 'running' }, { waitMs: 30_000, legacyPollMs: 20 })
    ).rejects.toThrow('Unknown program job-missing');
    expect(unknownPlainCalls).toBe(0);
  } finally {
    await bleUnknown.disconnect();
    unknownServer.closeAllConnections();
    await new Promise<void>((resolve) => unknownServer.close(() => resolve()));
  }

  // 6. Transport/connection error whose URL contains ?wait= propagates immediately WITHOUT falling back!
  let dropPlainCalls = 0;
  const dropServer = http.createServer((req, res) => {
    const raw = req.url ?? '/';
    if (raw === '/') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          ok: true,
          connected: true,
          features: { programs: true },
          lights: [{ key: 'back', name: 'Back' }],
          groups: [],
        })
      );
      return;
    }
    if (raw.includes('?wait=')) {
      req.socket.destroy();
      return;
    }
    dropPlainCalls++;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, result: { id: 'job-drop', state: 'completed' } }));
  });
  await new Promise<void>((resolve) => dropServer.listen(0, '127.0.0.1', resolve));
  const dropPort = (dropServer.address() as AddressInfo).port;
  const bleDrop = await BleHttpController.connect(`http://127.0.0.1:${dropPort}`);
  try {
    await expect(
      waitForProgram(bleDrop, { id: 'job-drop', state: 'running' }, { waitMs: 30_000, legacyPollMs: 20 })
    ).rejects.toThrow('Unable to reach BLE backend');
    expect(dropPlainCalls).toBe(0);
  } finally {
    await bleDrop.disconnect();
    dropServer.closeAllConnections();
    await new Promise<void>((resolve) => dropServer.close(() => resolve()));
  }
});
