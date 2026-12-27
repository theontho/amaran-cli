import { packet } from '../src/ble/packets.js';
import { decodeProductInfo } from '../src/ble/settings.js';
import { withMeshTransport, writeArtifactJson } from './ble-script-utils.js';

const results: unknown[] = [];
try {
  await withMeshTransport(async ({ config, transport: link }) => {
    for (const light of config.lights) {
      const info = await link.readPacket(light.address, packet(0), decodeProductInfo);
      console.log(light.key, info);
      let dimming: unknown;
      try {
        dimming = await link.readPacket(light.address, packet(8), (data) => {
          if (data.length !== 10 || (data[9] & 127) !== 8) return undefined;
          if ((data.subarray(1).reduce((sum, byte) => sum + byte, 0) & 255) !== data[0])
            throw new Error('Invalid curve checksum');
          return { mode: data[8], raw: data.toString('hex') };
        });
      } catch (error) {
        dimming = { unavailable: (error as Error).message };
      }
      console.log(light.key, 'dimming query', dimming);
      results.push({ key: light.key, info, dimming });
    }
  });
} finally {
  writeArtifactJson(`artifacts/feature-probe-${Date.now()}.json`, results);
}
process.exit(0);
