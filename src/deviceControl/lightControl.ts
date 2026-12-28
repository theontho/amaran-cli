/*
MIT License
Copyright (c) 2024 S. Zachariah Sprackett <zac@sprackett.com>
Copyright (c) 2025 Mahyar McDonald <github@hmmfn.com>

Control Aputure Amaran Lights via websocket to the amaran Desktop application.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:
The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.
THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

Downloaded from: https://gist.github.com/zsprackett/29334b9be1e2bd90c1737bd0ba0eaf5c 
*/

import chalk from 'chalk';
import WebSocket from 'ws';
import { LightControllerCommands } from './lightControlCommands.js';
import type { Command, CommandArgs, CommandCallback, CommandType, Device, NodeConfig } from './types.js';

export const LIGHT_NODE_PATTERN = /^[A-Z0-9]+-[A-Z0-9]+$/i;

/**
 * Normalizes Amaran API node capability payloads (maps product_cct_min/max to cct_min/max).
 */
export function normalizeNodeConfig(raw: Record<string, unknown>): NodeConfig {
  const config: NodeConfig = { ...raw };
  if (typeof config.product_cct_min === 'number' && config.cct_min === undefined) {
    config.cct_min = config.product_cct_min;
  }
  if (typeof config.product_cct_max === 'number' && config.cct_max === undefined) {
    config.cct_max = config.product_cct_max;
  }
  return config;
}

interface PendingCommand {
  nodeId: string | undefined;
  type: CommandType;
  args?: CommandArgs;
  callback?: CommandCallback;
}

/**
 * Control Aputure Amaran Lights via websocket to the amaran Desktop application.
 *
 * @class LightController
 */
class LightController extends LightControllerCommands {
  private ws: WebSocket;
  private clientId: string = 'unknown_client';
  private deviceList: Device[] = [];
  private sceneList: unknown[] = [];
  private nodeConfigs: Map<string, NodeConfig> = new Map();
  private commandCallbacks: Map<string, Array<{ seq: number; callback: CommandCallback }>> = new Map();
  private nextCallbackSeq = 0;
  private pendingWaiters: Set<() => void> = new Set();
  private pendingQueue: PendingCommand[] = [];
  private onInitializedCallback?: () => void;
  private initialized: boolean = false;
  private debug: boolean = false;

  constructor(wsUrl: string, clientId?: string, onInitialized?: () => void, debug = false) {
    super();
    this.ws = new WebSocket(wsUrl);
    if (clientId) {
      this.clientId = clientId;
    }
    this.debug = debug;

    if (onInitialized) {
      this.onInitializedCallback = onInitialized;
    }

    this.ws.on('open', () => {
      this.log('Connected to WebSocket server');
      const hasQueuedDeviceList = this.pendingQueue.some(
        (cmd) => cmd.type === 'get_device_list' || cmd.type === 'get_fixture_list'
      );
      this.flushPending();
      if (!hasQueuedDeviceList) {
        this.getDeviceList();
      }
    });

    this.ws.on('message', (data) => this.handleMessage(data));

    this.ws.on('error', (error) => {
      if (this.debug) {
        console.error('WebSocket error:', error);
      } else {
        const addressMatch = error.message.match(/(\S+:\d+)/);
        const addressPort = addressMatch ? addressMatch[1] : this.ws.url;
        console.error(chalk.red(`WebSocket connection failed to ${addressPort}`));
      }
    });

    this.ws.on('close', () => {
      this.log('Disconnected from WebSocket server');
      this.failPendingCommands('WebSocket connection closed');
    });
  }

  // --- Initialization & Message Handling ---

  private handleMessage(data: WebSocket.Data) {
    try {
      const parsedData = JSON.parse(data.toString());
      this.log('Received message from server:', parsedData);

      const action = parsedData.action || parsedData.request?.type;
      const nodeId = parsedData.node_id || parsedData.request?.node_id || parsedData.data?.node_id;

      let callback: CommandCallback | undefined;
      let usedKey: string | undefined;

      if (action && nodeId) {
        const key = `${action}_${nodeId}`;
        if (this.commandCallbacks.has(key)) {
          callback = this.commandCallbacks.get(key)?.[0]?.callback;
          usedKey = key;
        }
      }

      if (!callback && action && this.commandCallbacks.has(action)) {
        callback = this.commandCallbacks.get(action)?.[0]?.callback;
        usedKey = action;
      }

      if (parsedData.code !== 0) {
        console.error('Error from server:', parsedData.message);
        if (!callback && action && !nodeId) {
          const prefix = `${action}_`;
          let earliestSeq = Number.POSITIVE_INFINITY;
          for (const [candidateKey, entries] of this.commandCallbacks) {
            if (!candidateKey.startsWith(prefix) || entries.length === 0) continue;
            if (entries[0].seq < earliestSeq) {
              earliestSeq = entries[0].seq;
              usedKey = candidateKey;
              callback = entries[0].callback;
            }
          }
        }
        if (callback && usedKey) {
          this.popCommandCallback(usedKey)?.(false, parsedData.message);
        }
        return;
      }

      if (callback && usedKey) {
        this.popCommandCallback(usedKey)?.(true, parsedData.message, parsedData.data);
      }

      if (action) {
        this.processResponseType(action, parsedData.data, nodeId);
      }
    } catch (error) {
      console.error('Error parsing message:', error);
    } finally {
      this.notifyIfNoPending();
    }
  }

  private isRecord(value: unknown): value is Record<string, unknown> {
    return typeof value === 'object' && value !== null && !Array.isArray(value);
  }

  private processResponseType(type: string, data: unknown, nodeId?: string) {
    switch (type) {
      case 'get_device_list':
      case 'get_fixture_list':
        this.handleDeviceList(data);
        break;
      case 'get_scene_list':
        this.handleSceneList(data);
        break;
      case 'get_node_config':
        this.handleNodeConfig({ node_id: nodeId, data });
        break;
      default:
        this.log('Response type processed:', type);
    }
  }

  private handleDeviceList(data: unknown) {
    this.deviceList = this.isRecord(data) && Array.isArray(data.data) ? (data.data as Device[]) : [];
    this.nodeConfigs.clear();
    this.log('Device List:', JSON.stringify(this.deviceList, null, 2));
    if (!this.initialized) {
      this.initialized = true;
      if (this.onInitializedCallback) {
        this.onInitializedCallback();
      }
    }
  }

  private handleSceneList(data: unknown) {
    this.sceneList = this.isRecord(data) && Array.isArray(data.data) ? data.data : [];
    this.log('Scene List:', JSON.stringify(this.sceneList, null, 2));
  }

  private handleNodeConfig(payload: { node_id?: string; data: unknown }) {
    const rawData = this.isRecord(payload.data) ? payload.data : undefined;
    const nodeId = payload.node_id || (typeof rawData?.node_id === 'string' ? rawData.node_id : undefined);
    if (nodeId) {
      let configValue: unknown = payload.data;
      if (this.isRecord(configValue) && 'data' in configValue && ('node_id' in configValue || 'id' in configValue)) {
        configValue = configValue.data;
      }

      if (this.isRecord(configValue)) {
        const config = normalizeNodeConfig(configValue);
        this.nodeConfigs.set(nodeId, config);
        this.log('Node Config:', JSON.stringify(config, null, 2));
      } else {
        this.nodeConfigs.set(nodeId, {});
        this.log('Node Config:', JSON.stringify(configValue, null, 2));
      }
    }
  }

  // --- Utility & Infrastructure ---

  public async disconnect() {
    if (this.ws.readyState === WebSocket.OPEN) {
      await this.waitForPendingCommands(5000);
      this.ws.close();
      this.log('WebSocket connection closed');
    } else if (this.ws.readyState === WebSocket.CONNECTING) {
      this.failPendingCommands('WebSocket connection closed before opening');
      this.ws.terminate();
      this.log('WebSocket connection terminated while connecting');
    } else {
      this.log('WebSocket is already closing or closed');
    }
  }

  private failPendingCommands(reason: string) {
    if (this.pendingQueue.length > 0) {
      const queued = [...this.pendingQueue];
      this.pendingQueue.length = 0;
      for (const item of queued) {
        item.callback?.(false, reason);
      }
    }
    if (this.commandCallbacks.size > 0) {
      const pending = Array.from(this.commandCallbacks.values()).flat();
      this.commandCallbacks.clear();
      for (const entry of pending) {
        entry.callback(false, reason);
      }
    }
  }

  private waitForPendingCommands(timeout: number): Promise<void> {
    if (this.commandCallbacks.size === 0 || timeout <= 0) {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      let settled = false;
      const finish = () => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        this.pendingWaiters.delete(finish);
        this.ws.removeListener('close', finish);
        resolve();
      };
      const timer = setTimeout(finish, timeout);
      this.pendingWaiters.add(finish);
      this.ws.once('close', finish);
    });
  }

  private notifyIfNoPending() {
    if (this.commandCallbacks.size > 0 || this.pendingWaiters.size === 0) return;
    for (const finish of [...this.pendingWaiters]) finish();
  }

  protected sendCommand(nodeId: string | undefined, type: CommandType, args?: CommandArgs, callback?: CommandCallback) {
    if (this.ws.readyState === WebSocket.OPEN) {
      const command: Command = {
        version: 1,
        client_id: this.clientId,
        type,
        action: type,
        node_id: nodeId,
        args,
      };

      if (callback) {
        const callbackKey = nodeId ? `${type}_${nodeId}` : type;
        const callbacks = this.commandCallbacks.get(callbackKey) ?? [];
        callbacks.push({ seq: this.nextCallbackSeq++, callback });
        this.commandCallbacks.set(callbackKey, callbacks);
      }

      this.ws.send(JSON.stringify(command));
      this.log(`Sent command: ${type}`);
    } else if (this.ws.readyState === WebSocket.CONNECTING) {
      this.pendingQueue.push({ nodeId, type, args, callback });
      this.log(`Queued command (socket not open yet): ${type}`);
    } else {
      callback?.(false, 'WebSocket connection is closed');
      this.log(`Cannot send command (socket closed): ${type}`);
    }
  }

  private flushPending() {
    if (this.pendingQueue.length === 0) return;
    const pending = [...this.pendingQueue];
    this.pendingQueue.length = 0;
    for (const p of pending) {
      this.sendCommand(p.nodeId, p.type, p.args, p.callback);
    }
  }

  public cancelCommandCallback(callback: CommandCallback): boolean {
    let removed = false;
    for (const [key, callbacks] of this.commandCallbacks) {
      const index = callbacks.findIndex((entry) => entry.callback === callback);
      if (index !== -1) {
        callbacks.splice(index, 1);
        if (callbacks.length === 0) {
          this.commandCallbacks.delete(key);
        }
        removed = true;
      }
    }
    for (let i = this.pendingQueue.length - 1; i >= 0; i--) {
      if (this.pendingQueue[i].callback === callback) {
        this.pendingQueue.splice(i, 1);
        removed = true;
      }
    }
    if (removed) {
      this.notifyIfNoPending();
    }
    return removed;
  }

  private popCommandCallback(key: string): CommandCallback | undefined {
    const callbacks = this.commandCallbacks.get(key);
    if (!callbacks || callbacks.length === 0) return undefined;

    const entry = callbacks.shift();
    if (callbacks.length === 0) {
      this.commandCallbacks.delete(key);
    }
    return entry?.callback;
  }

  protected isLightNodeId(nodeId: string): boolean {
    return LIGHT_NODE_PATTERN.test(nodeId);
  }

  protected sleep(ms: number): Promise<void> {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  protected log(...args: unknown[]) {
    if (this.debug) {
      console.log(...args);
    }
  }

  protected getLightControlDevices(): Device[] {
    return this.deviceList;
  }

  // Getters & Public Utilities
  public getWebSocket(): WebSocket {
    return this.ws;
  }

  public getDevices(): Device[] {
    return this.deviceList;
  }
}

export default LightController;
