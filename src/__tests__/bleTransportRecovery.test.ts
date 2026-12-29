import { EventEmitter } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import noble from '@abandonware/noble';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { atomicJson, type MeshConfig, SequenceStore } from '../ble/storage.js';
import { initializeUserChannel, MeshTransport, proxyFragments } from '../ble/transport.js';

vi.mock('@abandonware/noble', async () => {
  const { EventEmitter } = await import('node:events');
  return {
    default: Object.assign(new EventEmitter(), {
      _state: 'poweredOn',
      startScanningAsync: vi.fn(async () => undefined),
      stopScanningAsync: vi.fn(async () => undefined),
    }),
  };
});

vi.mock('node:timers/promises', () => ({
  setTimeout: (milliseconds: number, value?: unknown, options?: { signal?: AbortSignal }) =>
    new Promise((resolve, reject) => {
      const abort = () => {
        clearTimeout(timer);
        const reason: unknown = options?.signal?.reason;
        reject(reason instanceof Error ? reason : new Error(String(reason)));
      };
      const timer = setTimeout(() => {
        options?.signal?.removeEventListener('abort', abort);
        resolve(value);
      }, milliseconds);
      if (options?.signal?.aborted) abort();
      else options?.signal?.addEventListener('abort', abort, { once: true });
    }),
}));

// Public Bluetooth Mesh specification keys, not deployed credentials.
const config: MeshConfig = {
  netKey: '7dd7364cd842ad18c17c2b820c84c3d6',
  appKey: '63964771734fbd76e3b40519d1d94a48',
  source: 32766,
  lights: [{ key: 'desk', name: 'desk', address: 6, mac: '', model: '200x-s' }],
};

describe('mesh transport outage recovery', () => {
  let directory: string;
  let sequences: SequenceStore;
  let link: MeshTransport;

  beforeEach(() => {
    vi.useFakeTimers();
    directory = mkdtempSync(path.join(tmpdir(), 'amaran-transport-'));
    atomicJson(path.join(directory, 'sequence.json'), {
      networkId: '3ecaff672f673370',
      source: config.source,
      next: 128,
    });
    sequences = new SequenceStore(directory, '3ecaff672f673370', config.source);
    link = new MeshTransport(config, sequences);
    vi.mocked(noble.startScanningAsync).mockImplementation(async () => undefined);
    vi.spyOn(console, 'error').mockImplementation(() => undefined);
  });

  afterEach(() => {
    sequences.close();
    rmSync(directory, { recursive: true, force: true });
    noble.removeAllListeners();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('initializes missing user-channel ACL buffers on the actual HCI instance and rejects incompatible bindings', () => {
    const hci = {
      initialized: false,
      readLeBufferSize: vi.fn(function (this: { initialized: boolean }) {
        this.initialized = true;
      }),
    };
    initializeUserChannel({ _hci: hci });
    expect(hci.initialized).toBe(true);
    expect(hci.readLeBufferSize).toHaveBeenCalledOnce();
    expect(() => initializeUserChannel({})).toThrow('HCI bindings');
    expect(() => initializeUserChannel({ _hci: {} })).toThrow('ACL buffers');
  });

  function proxy() {
    const output = Object.assign(new EventEmitter(), {
      uuid: '2ade',
      subscribeAsync: vi.fn(async () => {
        output.emit('data', Buffer.from([1, 0]));
      }),
    });
    vi.spyOn(link.crypto, 'readBeacon').mockReturnValue(0);
    let filters = 0;
    const input = {
      uuid: '2add',
      properties: ['write'],
      writeAsync: vi.fn(async (fragment: Buffer, _withoutResponse?: boolean) => {
        if (fragment[0] >> 6 === 1 || fragment[0] >> 6 === 2) return;
        const packet = link.crypto.network(
          {
            source: 1,
            destination: 0,
            sequence: filters + 1,
            iv: 0,
            control: true,
            transport: Buffer.from([3, 0, 0, filters++ === 0 ? 0 : 2]),
          },
          true
        );
        for (const part of proxyFragments(2, packet)) output.emit('data', part);
      }),
    };
    const peripheral = Object.assign(new EventEmitter(), {
      id: 'proxy',
      rssi: -50,
      state: 'disconnected',
      advertisement: {
        serviceData: [{ uuid: '1828', data: Buffer.concat([Buffer.from([0]), link.crypto.networkId]) }],
      },
      connectAsync: vi.fn(async () => {
        peripheral.state = 'connected';
      }),
      disconnectAsync: vi.fn(async () => {
        peripheral.state = 'disconnected';
        peripheral.emit('disconnect');
      }),
      cancelConnect: vi.fn(),
      discoverSomeServicesAndCharacteristicsAsync: vi.fn(async () => ({ characteristics: [input, output] })),
    });
    vi.mocked(noble.startScanningAsync).mockImplementation(async () => {
      EventEmitter.prototype.emit.call(noble, 'discover', peripheral);
    });
    return { peripheral, input, output };
  }

  it('coalesces scans and stays offline without restart storms through prolonged and repeated power cuts', async () => {
    for (let cycle = 0; cycle < 3; cycle++) {
      vi.mocked(noble.startScanningAsync).mockImplementation(async () => undefined);
      const attempt = link.connect();
      expect(link.connect()).toBe(attempt);
      const rejected = expect(attempt).rejects.toThrow('No powered mesh proxy');
      await vi.advanceTimersByTimeAsync(5000);
      await rejected;
      expect(link.connectionStatus).toMatchObject({ state: 'offline', resetRequired: false });
      const scans = vi.mocked(noble.startScanningAsync).mock.calls.length;
      await expect(link.connect()).rejects.toThrow('No powered mesh proxy');
      expect(noble.startScanningAsync).toHaveBeenCalledTimes(scans);
      await vi.advanceTimersByTimeAsync(30 * 60_000);
      const { output } = proxy();
      const restored = link.connect();
      await vi.advanceTimersByTimeAsync(5500);
      await restored;
      expect(link.ready).toBe(true);
      expect(link.connectionStatus).toMatchObject({ state: 'connected', nextRetryAt: 0, resetRequired: false });
      await link.disconnect();
      expect(output.listenerCount('data')).toBe(0);
    }
  });

  it('cancels timed-out connection attempts before trying another proxy', async () => {
    const { peripheral } = proxy();
    let rejectConnect: (error: Error) => void = () => {
      throw new Error('Connection not started');
    };
    peripheral.connectAsync.mockImplementation(() => {
      peripheral.state = 'connecting';
      return new Promise<void>((_resolve, reject) => {
        rejectConnect = reject;
      });
    });
    peripheral.cancelConnect.mockImplementation(() => {
      rejectConnect(new Error('connection cancelled'));
      peripheral.state = 'disconnected';
    });
    const rejected = expect(link.connect()).rejects.toThrow('BLE connect timed out');
    await vi.advanceTimersByTimeAsync(15_200);
    await rejected;
    expect(peripheral.cancelConnect).toHaveBeenCalledOnce();
    expect(peripheral.disconnectAsync).not.toHaveBeenCalled();
    expect(link.connectionStatus.resetRequired).toBe(false);
  });

  it('requests supervised recovery when a native disconnect never completes', async () => {
    const { peripheral } = proxy();
    const connected = link.connect();
    await vi.advanceTimersByTimeAsync(5500);
    await connected;
    peripheral.disconnectAsync.mockImplementation(() => new Promise<void>(() => undefined));
    const disconnected = link.disconnect();
    await vi.advanceTimersByTimeAsync(3000);
    await disconnected;
    expect(link.connectionStatus).toMatchObject({ state: 'recovering', resetRequired: true });
    await expect(link.connect()).rejects.toThrow('BLE disconnect timed out');
  });

  it('escalates repeated advertised-proxy native timeouts, but not missing advertisements, to supervised recovery', async () => {
    const { peripheral } = proxy();
    let rejectConnect: (error: Error) => void = () => {
      throw new Error('Connection not started');
    };
    peripheral.connectAsync.mockImplementation(() => {
      peripheral.state = 'connecting';
      return new Promise<void>((_resolve, reject) => {
        rejectConnect = reject;
      });
    });
    peripheral.cancelConnect.mockImplementation(() => {
      rejectConnect(new Error('connection cancelled'));
      peripheral.state = 'disconnected';
    });
    for (let attempt = 0; attempt < 3; attempt++) {
      await vi.advanceTimersByTimeAsync(Math.max(0, link.connectionStatus.nextRetryAt - Date.now()));
      const rejected = expect(link.connect()).rejects.toThrow('BLE connect timed out');
      await vi.advanceTimersByTimeAsync(15_200);
      await rejected;
    }
    expect(link.connectionStatus).toMatchObject({ resetRequired: true, state: 'recovering' });
    const scans = vi.mocked(noble.startScanningAsync).mock.calls.length;
    await vi.advanceTimersByTimeAsync(60_000);
    await expect(link.connect()).rejects.toThrow('BLE connect timed out');
    expect(noble.startScanningAsync).toHaveBeenCalledTimes(scans);
  });

  it('does not let late callbacks or queued fragments from the old proxy affect a new connection', async () => {
    const old = proxy();
    const connected = link.connect();
    await vi.advanceTimersByTimeAsync(5500);
    await connected;
    old.peripheral.disconnectAsync.mockImplementation(async () => {
      old.peripheral.state = 'disconnected';
    });
    let finishWrite: () => void = () => {
      throw new Error('Write not started');
    };
    old.input.writeAsync.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finishWrite = resolve;
        })
    );
    const first = expect(link.send(6, Buffer.alloc(10))).rejects.toThrow();
    const queued = expect(link.send(6, Buffer.alloc(10))).rejects.toThrow('BLE proxy is disconnected');
    await vi.advanceTimersByTimeAsync(0);
    await link.disconnect();
    const fresh = proxy();
    fresh.peripheral.id = 'new-proxy';
    const restored = link.connect();
    await vi.advanceTimersByTimeAsync(5500);
    await restored;
    await first;
    await queued;
    finishWrite();
    old.peripheral.emit('disconnect');
    expect(link.ready).toBe(true);
    expect(fresh.input.writeAsync.mock.calls.every(([fragment]) => (fragment[0] & 63) === 2)).toBe(true);
  });

  it('settles proxy scans early, reconnects fast with cached IV, retries filter once on timeout, and prefers writeWithoutResponse', async () => {
    // 1. Prefer writeWithoutResponse when both writeWithoutResponse and write are advertised.
    const first = proxy();
    first.input.properties = ['writeWithoutResponse', 'write'];
    const t0 = Date.now();
    const connect1 = link.connect();
    // Single configured light advertises immediately -> finishes well under 5000ms (0ms scan + 0ms filter delay!)
    await vi.advanceTimersByTimeAsync(100);
    await connect1;
    expect(Date.now() - t0).toBeLessThan(200);
    expect(link.ready).toBe(true);
    expect(first.input.writeAsync.mock.calls.every(([, withoutResponse]) => withoutResponse === true)).toBe(true);
    await link.disconnect();

    // 2. Ray 120c reconnect (no beacon) uses 1000ms cached-IV timeout instead of 8000ms,
    //    and retries configureFilter once if the very first filter PDU times out.
    const second = proxy();
    second.output.subscribeAsync.mockImplementation(async () => undefined); // skip beacon!
    let droppedFirstFilter = false;
    const origWrite = second.input.writeAsync.getMockImplementation();
    second.input.writeAsync.mockImplementation(async (fragment: Buffer, withoutResponse?: boolean) => {
      if (!droppedFirstFilter && fragment[0] >> 6 !== 1 && fragment[0] >> 6 !== 2) {
        droppedFirstFilter = true;
        return; // simulate proxy dropping first filter PDU
      }
      if (origWrite) await origWrite(fragment, withoutResponse);
    });
    const t1 = Date.now();
    const connect2 = link.connect();
    // 1000ms cached-IV beacon timeout + 2000ms first filter timeout + 300ms retry delay = 3300ms (< 8000ms!).
    await vi.advanceTimersByTimeAsync(3500);
    await connect2;
    expect(Date.now() - t1).toBeLessThan(4000);
    expect(link.ready).toBe(true);
    expect(droppedFirstFilter).toBe(true);
    await link.disconnect();
  });

  it('wakes offline backoff after the 2s cooldown, throttles rapid wakes, and never bypasses resetRequired', async () => {
    // 1. Hit MAX 30s backoff via missing advertisements.
    vi.mocked(noble.startScanningAsync).mockImplementation(async () => undefined);
    for (let i = 0; i < 4; i++) {
      await vi.advanceTimersByTimeAsync(Math.max(0, link.connectionStatus.nextRetryAt - Date.now()));
      const attempt = expect(link.connect()).rejects.toThrow('No powered mesh proxy');
      await vi.advanceTimersByTimeAsync(5000);
      await attempt;
    }
    expect(link.connectionStatus.nextRetryAt - Date.now()).toBeGreaterThanOrEqual(29_000);

    // 2. Rapid wake within 2000ms cooldown does NOT clear backoff or spam scans.
    const scansBefore = vi.mocked(noble.startScanningAsync).mock.calls.length;
    await vi.advanceTimersByTimeAsync(500);
    link.wake();
    expect(link.connectionStatus.nextRetryAt).toBeGreaterThan(Date.now());
    await expect(link.connect()).rejects.toThrow('No powered mesh proxy');
    expect(vi.mocked(noble.startScanningAsync).mock.calls.length).toBe(scansBefore);

    // 3. After >= 2000ms cooldown, wake() clears nextRetryAt and connects immediately when proxy returns.
    await vi.advanceTimersByTimeAsync(1600);
    const { peripheral } = proxy();
    void peripheral;
    link.wake();
    expect(link.connectionStatus.nextRetryAt).toBe(0);
    const recovered = link.connect();
    await vi.advanceTimersByTimeAsync(500);
    await recovered;
    expect(link.ready).toBe(true);
    await link.disconnect();

    // 4. wake() never clears backoff when resetRequired is set.
    const hung = proxy();
    hung.peripheral.disconnectAsync.mockImplementation(() => new Promise<void>(() => undefined));
    const connected2 = link.connect();
    await vi.advanceTimersByTimeAsync(500);
    await connected2;
    const disc = link.disconnect();
    await vi.advanceTimersByTimeAsync(3000);
    await disc;
    expect(link.connectionStatus.resetRequired).toBe(true);
    await vi.advanceTimersByTimeAsync(10_000);
    link.wake();
    await expect(link.connect()).rejects.toThrow('BLE disconnect timed out');
  });
});
