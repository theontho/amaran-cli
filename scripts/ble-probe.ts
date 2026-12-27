import { setTimeout as delay } from 'node:timers/promises';
import { importMesh } from '../src/ble/setup.js';
import { cctPacket, powerPacket } from '../src/ble/telink.js';
import { withMeshTransport } from './ble-script-utils.js';
import { captureWebcam } from './webcam.js';

if (process.argv[2] === 'import') {
  importMesh(process.argv[3]);
} else {
  await withMeshTransport(
    async ({ config, transport }) => {
      if (process.argv[2] === 'test-desk') {
        const light = config.lights.find((entry) => entry.key === 'desk');
        if (!light) throw new Error('Desk fixture not configured');
        try {
          await transport.send(light.address, cctPacket(3200, 10));
          await delay(300);
          await transport.send(light.address, powerPacket(true));
          await delay(300);
          console.log('ON state', await transport.readState(light.address));
          console.log(captureWebcam(`ble-desk-on-${Date.now()}`));
        } finally {
          await transport.send(light.address, powerPacket(false));
          await delay(300);
          console.log('OFF state', await transport.readState(light.address));
        }
        console.log(captureWebcam(`ble-desk-off-${Date.now()}`));
      } else {
        for (const light of config.lights) {
          console.log(light.name, await transport.readState(light.address));
          console.log('Fan', await transport.readFan(light.address));
        }
      }
    },
    { debug: true }
  );
  process.exit(0);
}
