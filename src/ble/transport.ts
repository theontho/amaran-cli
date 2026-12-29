import { EventEmitter } from 'node:events';
import { setTimeout as delay } from 'node:timers/promises';
import type { Characteristic, Peripheral } from '@abandonware/noble';
import { DeadlineError, deadline } from './async.js';
import { BleUnavailableError, type ConnectionStatus } from './availability.js';
import { MeshCrypto, type NetworkMessage } from './crypto.js';
import { packet } from './packets.js';
import { clearScanCache, discoverUnprovisioned, type UnprovisionedDevice } from './provisioning.js';

export { deadline } from './async.js';

import { decodeProductInfo, type ProductInfo } from './settings.js';
import type { MeshConfig, MeshLight, SequenceStore } from './storage.js';
import { decodeFan, decodeState, type FanState, type FixtureState, readFanPacket, readStatePacket } from './telink.js';

const SCAN_MS = 5000;
const WAKE_COOLDOWN_MS = 2000;
const SCAN_SETTLE_MS = 300;
const BEACON_COLD_MS = 8000;
const BEACON_CACHED_IV_MS = 1000;
const FILTER_FIRST_MS = 2000;
const FILTER_RETRY_MS = 4000;
const FILTER_RETRY_DELAY_MS = 300;
const SEGMENT_TIMEOUT_MS = 10_000;
const MAX_PENDING_SEGMENTS = 128;

export function initializeUserChannel(bindings: unknown): void {
  if (!bindings || typeof bindings !== 'object' || !('_hci' in bindings))
    throw new Error('Exclusive Bluetooth mode requires noble HCI bindings');
  const hci: unknown = bindings._hci;
  if (!hci || typeof hci !== 'object' || !('readLeBufferSize' in hci) || typeof hci.readLeBufferSize !== 'function')
    throw new Error('Exclusive Bluetooth mode cannot initialize ACL buffers');
  // noble's user-channel reset omits the buffer query required before ATT traffic.
  hci.readLeBufferSize();
}

export class ProxyAssembler {
  private partial?: { type: number; chunks: Buffer[]; length: number; started: number };
  push(data: Buffer): { type: number; data: Buffer } | undefined {
    if (data.length < 2) throw new Error('Empty proxy packet');
    const type = data[0] & 63;
    const sar = data[0] >> 6;
    if (sar === 0) {
      this.partial = undefined;
      return { type, data: data.subarray(1) };
    }
    if (sar === 1) this.partial = { type, chunks: [], length: 0, started: Date.now() };
    const partial = this.partial;
    if (!partial || partial.type !== type || Date.now() - partial.started > 10_000) {
      this.partial = undefined;
      throw new Error('Unexpected proxy continuation');
    }
    partial.chunks.push(data.subarray(1));
    partial.length += data.length - 1;
    if (partial.length > 384) {
      this.partial = undefined;
      throw new Error('Oversized proxy packet');
    }
    if (sar !== 3) return undefined;
    this.partial = undefined;
    return { type, data: Buffer.concat(partial.chunks) };
  }
}

export function proxyFragments(type: number, data: Buffer, size = 19): Buffer[] {
  if (data.length <= size) return [Buffer.concat([Buffer.from([type]), data])];
  const fragments = [];
  for (let offset = 0; offset < data.length; offset += size) {
    const sar = offset === 0 ? 1 : offset + size >= data.length ? 3 : 2;
    fragments.push(Buffer.concat([Buffer.from([(sar << 6) | type]), data.subarray(offset, offset + size)]));
  }
  return fragments;
}

interface AccessMessage {
  source: number;
  sequence: number;
  data: Buffer;
  deviceKey?: boolean;
}
interface Segments {
  chunks: Map<number, Buffer>;
  count: number;
  sequence: number;
  mic: boolean;
  started: number;
}

export class MeshTransport {
  readonly crypto: MeshCrypto;
  private peripheral?: Peripheral;
  private input?: Characteristic;
  private output?: Characteristic;
  private iv?: number;
  /** The IV index from the most recent authenticated beacon on any connection. */
  private lastIv?: number;
  private assembler = new ProxyAssembler();
  private readonly events = new EventEmitter();
  private readonly segments = new Map<string, Segments>();
  private readonly received = new Map<number, { iv: number; sequence: number }>();
  private writes: Promise<void> = Promise.resolve();
  private initialized = false;
  private closing = false;
  private connecting?: Promise<void>;
  private pendingConnect?: Promise<void>;
  private connectionAbort?: AbortController;
  private failures = 0;
  private nativeFailures = 0;
  private candidateOffset = 0;
  private nextRetryAt = 0;
  private lastScanAt?: number;
  private lastError?: string;
  private resetRequired = false;
  private cachedLightsRef?: MeshLight[];
  private lightsByAddress = new Map<number, MeshLight>();

  constructor(
    readonly config: MeshConfig,
    private readonly sequences: SequenceStore,
    private readonly debug = false
  ) {
    this.crypto = new MeshCrypto(config.netKey, config.appKey);
    this.events.setMaxListeners(0);
  }

  private lightByAddress(address: number): MeshLight | undefined {
    if (this.cachedLightsRef !== this.config.lights) {
      this.cachedLightsRef = this.config.lights;
      this.lightsByAddress = new Map(this.config.lights.map((light) => [light.address, light]));
    }
    return this.lightsByAddress.get(address);
  }

  get ready(): boolean {
    return this.initialized && this.peripheral?.state === 'connected';
  }

  subscribeReady(listener: (ready: boolean) => void): () => void {
    this.events.on('ready', listener);
    return () => {
      this.events.removeListener('ready', listener);
    };
  }

  get connectionStatus(): ConnectionStatus {
    return {
      state: this.resetRequired ? 'recovering' : this.ready ? 'connected' : this.connecting ? 'connecting' : 'offline',
      nextRetryAt: this.nextRetryAt,
      lastError: this.lastError,
      resetRequired: this.resetRequired,
    };
  }

  wake(): void {
    if (this.ready || this.connecting || this.resetRequired) return;
    const now = performance.now();
    if (this.lastScanAt === undefined || now - this.lastScanAt >= WAKE_COOLDOWN_MS) {
      this.nextRetryAt = 0;
    }
  }

  private wait<T>(event: string, accept: (value: T) => boolean, milliseconds: number): Promise<T> {
    return new Promise((resolve, reject) => {
      const cleanup = () => {
        clearTimeout(timer);
        this.events.removeListener(event, handler);
        this.events.removeListener('lost', lost);
      };
      const handler = (value: T) => {
        try {
          if (!accept(value)) return;
          cleanup();
          resolve(value);
        } catch (error) {
          cleanup();
          reject(error instanceof Error ? error : new Error(String(error)));
        }
      };
      const lost = () => {
        cleanup();
        reject(new Error('BLE connection lost'));
      };
      const timer = setTimeout(() => {
        cleanup();
        reject(new Error(`BLE ${event} response timed out`));
      }, milliseconds);
      this.events.on(event, handler);
      this.events.on('lost', lost);
    });
  }

  connect(): Promise<void> {
    if (this.ready) return Promise.resolve();
    if (this.connecting) return this.connecting;
    if (this.resetRequired || Date.now() < this.nextRetryAt)
      return Promise.reject(
        new BleUnavailableError(this.lastError ?? 'Bluetooth is offline', Math.max(0, this.nextRetryAt - Date.now()))
      );
    const abort = new AbortController();
    this.connectionAbort = abort;
    const attempt = this.connectOnce(abort.signal).then(
      () => {
        this.lastScanAt = performance.now();
        this.failures = 0;
        this.nativeFailures = 0;
        this.nextRetryAt = 0;
        this.lastError = undefined;
      },
      (error: unknown) => {
        this.lastScanAt = performance.now();
        if (
          error instanceof DeadlineError &&
          ['BLE connect', 'BLE service discovery', 'Bluetooth scan start', 'Bluetooth scan stop'].includes(error.label)
        ) {
          if (++this.nativeFailures >= 3) this.resetRequired = true;
        }
        this.lastError = error instanceof Error ? error.message : String(error);
        const wait = Math.min(30_000, 5000 * 2 ** Math.min(this.failures++, 3));
        this.nextRetryAt = Date.now() + wait;
        console.error(`BLE offline; retrying in ${wait / 1000}s: ${this.lastError}`);
        throw new BleUnavailableError(this.lastError, wait, { cause: error });
      }
    );
    this.connecting = attempt;
    void attempt.then(
      () => {
        this.connecting = undefined;
      },
      () => {
        this.connecting = undefined;
      }
    );
    return attempt;
  }

  private async connectOnce(signal: AbortSignal): Promise<void> {
    const { default: noble } = await import('@abandonware/noble');
    signal.throwIfAborted();
    this.closing = false;
    const candidates = new Map<string, Peripheral>();
    const lightAddresses = this.config.lights.map((light) => light.address);
    const targetCount = lightAddresses.length;
    let settleTimer: ReturnType<typeof setTimeout> | undefined;
    let maxTimer: ReturnType<typeof setTimeout> | undefined;
    let resolveScan: (() => void) | undefined;
    let rejectScan: ((error: unknown) => void) | undefined;
    let scanFinished = false;
    const finishScan = () => {
      if (scanFinished) return;
      scanFinished = true;
      if (settleTimer) clearTimeout(settleTimer);
      if (maxTimer) clearTimeout(maxTimer);
      resolveScan?.();
    };
    const abortScan = () => {
      if (scanFinished) return;
      scanFinished = true;
      if (settleTimer) clearTimeout(settleTimer);
      if (maxTimer) clearTimeout(maxTimer);
      const reason: unknown = signal.reason;
      rejectScan?.(reason instanceof Error ? reason : new Error(String(reason ?? 'Aborted')));
    };
    const scanDone = new Promise<void>((resolve, reject) => {
      resolveScan = resolve;
      rejectScan = reject;
    });
    const discover = (peripheral: Peripheral) => {
      if (
        peripheral.advertisement.serviceData?.some(
          (service) => service.uuid === '1828' && this.crypto.matchesAdvertisement(service.data, lightAddresses)
        )
      ) {
        candidates.set(peripheral.id, peripheral);
        if (targetCount > 0 && candidates.size >= targetCount) {
          finishScan();
        } else if (!settleTimer && !scanFinished) {
          settleTimer = setTimeout(finishScan, SCAN_SETTLE_MS);
        }
      }
    };
    let stateListener: ((state: string) => void) | undefined;
    try {
      if (noble._state !== 'poweredOn') {
        if (['poweredOff', 'unauthorized', 'unsupported'].includes(noble._state))
          throw new BleUnavailableError(`Bluetooth is ${noble._state}`);
        await deadline(
          new Promise<void>((resolve, reject) => {
            stateListener = (state) => {
              if (state === 'poweredOn') resolve();
              else if (state === 'unauthorized' || state === 'unsupported' || state === 'poweredOff')
                reject(new Error(`Bluetooth is ${state}`));
            };
            noble.on('stateChange', stateListener);
          }),
          10_000,
          'Bluetooth adapter initialization (check macOS Privacy & Security > Bluetooth permission for Node)'
        );
      }
      if (process.platform === 'linux' && process.env.HCI_CHANNEL_USER) initializeUserChannel(noble._bindings);
      noble.on('discover', discover);
      await deadline(noble.startScanningAsync(['1828'], true), 5000, 'Bluetooth scan start');
      try {
        if (signal.aborted) abortScan();
        else if (!scanFinished) {
          maxTimer = setTimeout(finishScan, SCAN_MS);
          signal.addEventListener('abort', abortScan, { once: true });
        }
        await scanDone;
      } finally {
        signal.removeEventListener('abort', abortScan);
        if (settleTimer) clearTimeout(settleTimer);
        if (maxTimer) clearTimeout(maxTimer);
        await deadline(noble.stopScanningAsync(), 3000, 'Bluetooth scan stop');
      }
    } finally {
      if (stateListener) noble.removeListener('stateChange', stateListener);
      noble.removeListener('discover', discover);
      clearScanCache(noble);
    }
    if (!candidates.size) throw new Error('No powered mesh proxy found; lights may be disconnected from mains power.');
    signal.throwIfAborted();
    const sorted = [...candidates.values()].sort((a, b) => b.rssi - a.rssi);
    const peripheral = sorted[this.candidateOffset++ % sorted.length];
    try {
      console.error(`Connecting to mesh proxy ${peripheral.id} (${peripheral.rssi} dBm)`);
      this.peripheral = peripheral;
      peripheral.once('disconnect', () => {
        if (this.peripheral !== peripheral) return;
        this.initialized = false;
        this.input = undefined;
        this.output?.removeListener('data', this.notify);
        this.output = undefined;
        this.events.emit('lost');
        this.events.emit('ready', false);
      });
      this.pendingConnect = peripheral.connectAsync();
      await deadline(this.pendingConnect, 10_000, 'BLE connect');
      this.pendingConnect = undefined;
      signal.throwIfAborted();
      const { characteristics } = await deadline(
        peripheral.discoverSomeServicesAndCharacteristicsAsync(['1828'], ['2add', '2ade']),
        8000,
        'BLE service discovery'
      );
      signal.throwIfAborted();
      this.input = characteristics.find((entry) => entry.uuid === '2add');
      this.output = characteristics.find((entry) => entry.uuid === '2ade');
      if (!this.input || !this.output) throw new Error('Mesh proxy characteristics are missing');
      this.iv = undefined;
      this.assembler = new ProxyAssembler();
      this.output.on('data', this.notify);
      const beaconTimeoutMs = this.lastIv === undefined ? BEACON_COLD_MS : BEACON_CACHED_IV_MS;
      const beacon = this.wait<number>('beacon', () => true, beaconTimeoutMs).catch((error: Error) => {
        // Some proxies (the Ray 120c) skip the beacon on a quick reconnect. An IV index authenticated earlier in
        // this run is still valid unless the mesh has since updated it, which then shows up as access timeouts.
        if (!error.message.endsWith('response timed out') || this.lastIv === undefined) throw error;
        this.iv = this.lastIv;
        console.error(`No beacon from proxy; continuing with IV ${this.lastIv} from an earlier beacon`);
        return this.lastIv;
      });
      await Promise.all([beacon, deadline(this.output.subscribeAsync(), 5000, 'BLE subscribe')]);
      signal.throwIfAborted();
      await this.configureFilter(Buffer.from([0, 0]), 0, signal);
      const addresses = Buffer.alloc(5);
      addresses[0] = 1;
      addresses.writeUInt16BE(this.config.source, 1);
      // Amaran firmware sends menu replies to the original provisioner, not the request source.
      addresses.writeUInt16BE(1, 3);
      await this.configureFilter(addresses, 2, signal);
      signal.throwIfAborted();
      this.initialized = true;
      this.events.emit('ready', this.ready);
      console.error(`Authenticated mesh proxy ready (IV ${this.iv}, source ${this.config.source})`);
      return;
    } catch (error) {
      await this.disconnect();
      throw error;
    }
  }

  private async configureFilter(data: Buffer, count: number, signal?: AbortSignal): Promise<void> {
    const sendOnce = async (timeoutMs: number) => {
      const response = this.wait<Buffer>(
        'filter',
        (value) => value.length === 4 && value[0] === 3 && value[1] === 0 && value.readUInt16BE(2) === count,
        timeoutMs
      );
      await Promise.all([response, this.sendNetwork(0, data, true, true)]);
    };
    try {
      await sendOnce(FILTER_FIRST_MS);
    } catch (error) {
      if (
        signal?.aborted ||
        !(error instanceof Error) ||
        !error.message.endsWith('response timed out') ||
        this.closing
      ) {
        throw error;
      }
      await delay(FILTER_RETRY_DELAY_MS, undefined, { signal });
      await sendOnce(FILTER_RETRY_MS);
    }
  }

  private async sendNetwork(
    destination: number,
    transport: Buffer,
    control: boolean,
    proxy = false,
    sequence = this.sequences.take()
  ): Promise<void> {
    if (this.iv === undefined) throw new Error('No authenticated network beacon');
    const data = this.crypto.network(
      {
        destination,
        transport,
        control,
        sequence,
        source: this.config.source,
        iv: this.iv,
      },
      proxy
    );
    const input = this.input;
    const write = this.writes.then(async () => {
      if (!input || input !== this.input || this.closing) throw new Error('BLE proxy is disconnected');
      const withoutResponse = input.properties.includes('writeWithoutResponse') || !input.properties.includes('write');
      for (const fragment of proxyFragments(proxy ? 2 : 0, data)) {
        if (input !== this.input || this.closing) throw new Error('BLE proxy is disconnected');
        await deadline(input.writeAsync(fragment, withoutResponse), 3000, 'BLE write');
      }
    });
    this.writes = write.catch((error) => {
      console.error(`BLE write failed: ${(error as Error).message}`);
    });
    return write;
  }

  async send(destination: number, payload: Buffer): Promise<void> {
    if (!this.ready || this.iv === undefined) throw new Error('BLE proxy is not ready');
    const sequence = this.sequences.take();
    const access = Buffer.concat([Buffer.from([0x26]), payload]);
    await this.sendNetwork(
      destination,
      this.crypto.access(access, sequence, this.config.source, destination, this.iv),
      false,
      false,
      sequence
    );
  }

  async readState(address: number): Promise<FixtureState> {
    return this.readPacket(address, readStatePacket(), decodeState);
  }

  async readFan(address: number): Promise<FanState> {
    return this.readPacket(address, readFanPacket(), decodeFan);
  }
  async readProductInfo(address: number): Promise<ProductInfo> {
    return this.readPacket(address, packet(0), decodeProductInfo);
  }
  async discoverUnprovisioned(): Promise<UnprovisionedDevice[]> {
    return discoverUnprovisioned();
  }

  async readPacket<T>(address: number, query: Buffer, decode: (payload: Buffer) => T | undefined): Promise<T> {
    let state: T | undefined;
    const response = this.wait<AccessMessage>(
      'access',
      (message) => {
        if (message.deviceKey) return false;
        if (message.source !== address) return false;
        // The command response is authenticated by the application key before reaching this point.
        if (message.data[0] !== 0x26 && message.data[0] !== 0x27) return false;
        state = decode(message.data.subarray(1));
        return state !== undefined;
      },
      3500
    );
    await Promise.all([response, this.send(address, query)]);
    if (state === undefined) throw new Error('No decodable fixture state');
    return state;
  }

  async configuration(address: number, request: Buffer, accept: (data: Buffer) => boolean): Promise<Buffer> {
    if (!this.ready) await this.connect();
    if (!this.ready || this.iv === undefined) throw new Error('BLE proxy is not ready');
    const key = this.lightByAddress(address)?.deviceKey;
    if (!key) throw new Error('Device Key is unavailable; import matching Desktop keys first');
    const sequence = this.sequences.take();
    const payload = this.crypto.deviceAccess(key, request, sequence, this.config.source, address, this.iv);
    const response = this.wait<AccessMessage>(
      'access',
      (message) => {
        if (message.deviceKey !== true || message.source !== address) return false;
        if (this.debug && message.data[0] === 0x80 && [0x1f, 0x2a, 0x2c].includes(message.data[1]))
          console.error(`Configuration status ${address}: ${message.data.toString('hex')}`);
        return accept(message.data);
      },
      5000
    );
    const [result] = await Promise.all([response, this.sendNetwork(address, payload, false, false, sequence)]);
    return result.data;
  }

  private readonly notify = (fragment: Buffer): void => {
    try {
      const pdu = this.assembler.push(fragment);
      if (!pdu) return;
      if (pdu.type === 1) {
        this.iv = this.crypto.readBeacon(pdu.data);
        this.lastIv = this.iv;
        this.events.emit('beacon', this.iv);
        return;
      }
      if ((pdu.type !== 0 && pdu.type !== 2) || this.iv === undefined) return;
      const message = this.crypto.readNetwork(pdu.data, this.iv, pdu.type === 2);
      if (pdu.type === 2) {
        this.events.emit('filter', message.transport);
        return;
      }
      if (this.debug)
        console.error(
          `Mesh network RX source=${message.source} destination=${message.destination} control=${message.control} transport=${message.transport.toString('hex')}`
        );
      if (message.control || ![this.config.source, 1].includes(message.destination)) return;
      const sourceLight = this.lightByAddress(message.source);
      if (!sourceLight) return;
      const lower = message.transport;
      const deviceKey = !(lower[0] & 0x40);
      const key = deviceKey ? sourceLight.deviceKey : undefined;
      if (deviceKey ? (lower[0] & 63) !== 0 || !key : (lower[0] & 127) !== (0x40 | this.crypto.aid)) return;
      const decode = (data: Buffer, sequence = message.sequence, mic = false) =>
        key
          ? this.crypto.readDeviceAccess(key, data, message, sequence, mic)
          : this.crypto.readAccess(data, message, sequence, mic);
      if (!(lower[0] & 128)) {
        this.emitAccess(message, decode(lower.subarray(1)), message.sequence, deviceKey);
        return;
      }
      if (lower.length < 5) throw new Error('Truncated segmented transport');
      const zero = ((lower[1] & 127) << 6) | (lower[2] >> 2);
      const index = ((lower[2] & 3) << 3) | (lower[3] >> 5);
      const count = (lower[3] & 31) + 1;
      if (count === 0 || index >= count) throw new Error('Inconsistent segmented transport');
      const now = performance.now();
      for (const [id, entry] of this.segments) {
        if (now - entry.started <= SEGMENT_TIMEOUT_MS) break;
        this.segments.delete(id);
      }
      const segmentKey = `${message.source}:${message.iv}:${zero}:${deviceKey ? 'device' : 'app'}`;
      let segments = this.segments.get(segmentKey);
      if (segments) {
        if (count !== segments.count) throw new Error('Inconsistent segmented transport');
      } else {
        while (this.segments.size >= MAX_PENDING_SEGMENTS) {
          const oldestKey = this.segments.keys().next().value;
          if (oldestKey === undefined) break;
          this.segments.delete(oldestKey);
        }
        let sequence = (message.sequence & ~8191) | zero;
        if (sequence > message.sequence) sequence -= 8192;
        segments = { chunks: new Map(), count, sequence, mic: Boolean(lower[1] & 128), started: now };
        this.segments.set(segmentKey, segments);
      }
      segments.chunks.set(index, lower.subarray(4));
      if (segments.chunks.size !== count) return;
      const encrypted = Buffer.concat(
        Array.from({ length: count }, (_, i) => segments.chunks.get(i) ?? Buffer.alloc(0))
      );
      const decoded = decode(encrypted, segments.sequence, segments.mic);
      const ack = Buffer.alloc(7);
      ack.writeUInt16BE(zero << 2, 1);
      ack.writeUInt32BE(count === 32 ? 0xffffffff : 2 ** count - 1, 3);
      void this.sendNetwork(message.source, ack, true).catch((error) =>
        console.error(`Segment acknowledgement failed: ${(error as Error).message}`)
      );
      this.segments.delete(segmentKey);
      this.emitAccess(message, decoded, segments.sequence, deviceKey);
    } catch (error) {
      console.error(`Rejected BLE notification: ${(error as Error).message}`);
    }
  };

  private emitAccess(message: NetworkMessage, data: Buffer, sequence: number, deviceKey = false): void {
    const last = this.received.get(message.source);
    if (last && (message.iv < last.iv || (message.iv === last.iv && sequence <= last.sequence))) return;
    this.received.set(message.source, { iv: message.iv, sequence });
    if (this.debug && !deviceKey)
      console.error(`Mesh RX source=${message.source} sequence=${sequence} access=${data.toString('hex')}`);
    this.events.emit('access', { source: message.source, sequence, data, deviceKey } satisfies AccessMessage);
  }

  async disconnect(): Promise<void> {
    this.connectionAbort?.abort(new BleUnavailableError('BLE connection cancelled'));
    this.closing = true;
    this.initialized = false;
    this.events.emit('lost');
    this.events.emit('ready', false);
    this.output?.removeListener('data', this.notify);
    const peripheral = this.peripheral;
    const disconnected = () => peripheral?.state === 'disconnected';
    this.input = undefined;
    this.output = undefined;
    if (peripheral && !disconnected()) {
      try {
        if (peripheral.state === 'connecting') {
          peripheral.cancelConnect();
          if (this.pendingConnect)
            await deadline(
              this.pendingConnect.then(
                () => undefined,
                (error: unknown) =>
                  console.error(`BLE connection cancelled: ${error instanceof Error ? error.message : String(error)}`)
              ),
              3000,
              'BLE connect cancellation'
            );
          await delay(200);
        }
        if (!disconnected()) await deadline(peripheral.disconnectAsync(), 3000, 'BLE disconnect');
      } catch (error) {
        console.error((error as Error).message);
        this.lastError = (error as Error).message;
        this.resetRequired = true;
      }
    }
    this.pendingConnect = undefined;
    this.peripheral = undefined;
    this.segments.clear();
  }
}
