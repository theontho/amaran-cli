import path from 'node:path';
import { loadConfig, saveConfig } from '../config.js';
import { daemonCircadianSettings } from '../daylightSimulation/daemonCircadianSettings.js';
import { updateCircadianDashboardSettings } from '../daylightSimulation/dashboardSettings.js';
import { getCircadianDashboardStatus, getCircadianScheduleTable } from '../daylightSimulation/dashboardStatus.js';
import { CircadianScheduler } from './circadianScheduler.js';
import { VerifiedController } from './controller.js';
import { MeshCrypto } from './crypto.js';
import { DashboardStore } from './dashboard.js';
import { LocalLibrary } from './library.js';
import { createBleServer } from './server.js';
import { atomicJson, loadMeshConfig, meshDirectory, SequenceStore } from './storage.js';
import { MeshTransport } from './transport.js';

export async function serveBle(port = 2708, debug = false, dashboardDir?: string): Promise<void> {
  const config = loadMeshConfig();
  const appConfig = loadConfig();
  const crypto = new MeshCrypto(config.netKey, config.appKey);
  const sequence = new SequenceStore(meshDirectory(), crypto.networkId.toString('hex'), config.source);
  const link = new MeshTransport(config, sequence, debug);
  const library = new LocalLibrary(meshDirectory());
  const dashboard = new DashboardStore(
    meshDirectory(),
    config.lights.map((light) => light.key)
  );
  const controller = new VerifiedController(config, link, library);
  if (appConfig?.circadianManualOverrideMinutes !== undefined) {
    controller.setManualOverrideMinutes(appConfig.circadianManualOverrideMinutes);
  }
  const circadian = new CircadianScheduler({ controller, lights: config.lights, loadConfig });
  const circadianStatusDeps = { loadConfig, daemonCircadian: () => circadian.state() };
  let circadianCache: { expiresAt: number; value: Awaited<ReturnType<typeof getCircadianDashboardStatus>> } | undefined;
  let circadianCacheGeneration = 0;
  const invalidateCircadianCache = () => {
    circadianCacheGeneration++;
    circadianCache = undefined;
    return circadianCacheGeneration;
  };
  const refreshCircadianCache = async (generation: number) => {
    const value = await getCircadianDashboardStatus(circadianStatusDeps);
    if (circadianCacheGeneration === generation) {
      circadianCache = { expiresAt: Date.now() + 30_000, value };
    }
    return value;
  };
  const server = createBleServer(controller, library, {
    monitor: true,
    dashboardDir,
    apiKey: process.env.AMARAN_BLE_API_KEY || appConfig?.bleApiKey,
    persistMesh: (value) => atomicJson(path.join(meshDirectory(), 'mesh.json'), value),
    dashboard,
    luxCalibration: appConfig?.maxLux,
    luxByModel: appConfig?.maxLuxByModel,
    luxByLight: appConfig?.maxLuxByLight,
    modifierByLight: appConfig?.modifierByLight,
    circadianStatus: async () => {
      if (circadianCache && circadianCache.expiresAt > Date.now()) return circadianCache.value;
      return refreshCircadianCache(circadianCacheGeneration);
    },
    circadianTable: async (params) => getCircadianScheduleTable(params, { loadConfig }),
    updateCircadianSettings: async (value) => {
      await updateCircadianDashboardSettings(value, {
        loadConfig,
        saveConfig,
        fixtureKeys: config.lights.map((light) => light.key),
      });
      const latestConfig = loadConfig();
      controller.setManualOverrideMinutes(
        latestConfig?.circadianManualOverrideMinutes === undefined ? 30 : latestConfig.circadianManualOverrideMinutes
      );
      circadian.refresh();
      return refreshCircadianCache(invalidateCircadianCache());
    },
    circadianTick: async () => {
      if (!daemonCircadianSettings(loadConfig())?.enabled) {
        throw new Error('In-daemon circadian scheduler is not enabled; switch circadian runner to daemon first');
      }
      invalidateCircadianCache();
      await circadian.runOnce();
      return refreshCircadianCache(invalidateCircadianCache());
    },
  });
  const recovery = setInterval(() => {
    if (!link.connectionStatus.resetRequired) return;
    console.error(
      `BLE native transport is stuck; exiting for supervised adapter recovery: ${link.connectionStatus.lastError}`
    );
    // Reserved mesh sequence blocks are already durable; never replay queued work after a native reset.
    process.exit(1);
  }, 1000);
  recovery.unref();
  let stopping = false;
  const stop = async () => {
    if (stopping) return;
    stopping = true;
    clearInterval(recovery);
    server.stopMonitoring();
    await circadian.stop();
    await server.stopPrograms();
    server.closeStreams();
    server.close();
    server.closeIdleConnections();
    await controller.stop();
    sequence.close();
    process.exit(0);
  };
  process.once('SIGINT', stop);
  process.once('SIGTERM', stop);
  try {
    await new Promise<void>((resolve, reject) => {
      server.once('error', reject);
      server.listen(port, '127.0.0.1', () => {
        server.removeListener('error', reject);
        resolve();
      });
    });
    console.log(`BLE API listening at http://127.0.0.1:${port}`);
    circadian.start();
  } catch (error) {
    clearInterval(recovery);
    server.stopMonitoring();
    process.removeListener('SIGINT', stop);
    process.removeListener('SIGTERM', stop);
    await server.stopPrograms();
    await controller.stop();
    sequence.close();
    throw error;
  }
}
