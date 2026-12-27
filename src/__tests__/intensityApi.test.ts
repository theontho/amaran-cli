import type { Device } from '../deviceControl/types.js';
import { createTestProgram } from './cliTestUtils.js';

interface CaptureData {
  intensityForAll?: number;
  cctForAll?: { cct: number; intensity?: number };
  hsiForAll?: { h: number; s: number; i: number };
  colorForAll?: { color: string; intensity?: number };
}

describe('CLI intensity API usage (0-100 -> 0-1000)', () => {
  function buildProgram(capture: CaptureData) {
    const { program } = createTestProgram(
      {
        setIntensityForAllLights: async (intensity, cb) => {
          capture.intensityForAll = intensity;
          cb?.(true, 'ok');
        },
        setCCTAndIntensityForAllLights: async (cct, intensity, cb) => {
          capture.cctForAll = { cct, intensity };
          cb?.(true, 'ok');
        },
        setHSIForAllLights: async (h, s, i, _c, _g, cb) => {
          capture.hsiForAll = { h, s, i };
          cb?.(true, 'ok');
        },
        setColorForAllLights: async (color, intensity, cb) => {
          capture.colorForAll = { color, intensity };
          cb?.(true, 'ok');
        },
        disconnect: async () => undefined,
      },
      {
        findDevice: (): Device | null => ({
          node_id: 'DEV-1',
          device_name: 'Mock Light',
        }),
        saveConfig: () => undefined,
      }
    );
    return program;
  }

  test('intensity command maps percent to 0-1000 for all devices', async () => {
    const capture: CaptureData = {};
    const program = buildProgram(capture);
    await program.parseAsync(['node', 'test', 'intensity', '25', 'all']);
    expect(capture.intensityForAll).toBe(250);
  });

  test('intensity command boundaries 0% => 0 and 100% => 1000', async () => {
    const capture: CaptureData = {};
    const program = buildProgram(capture);
    await program.parseAsync(['node', 'test', 'intensity', '0', 'all']);
    expect(capture.intensityForAll).toBe(0);
    const capture2: CaptureData = {};
    const program2 = buildProgram(capture2);
    await program2.parseAsync(['node', 'test', 'intensity', '100', 'all']);
    expect(capture2.intensityForAll).toBe(1000);
  });

  test('cct --intensity maps percent to API range', async () => {
    const capture: CaptureData = {};
    const program = buildProgram(capture);
    await program.parseAsync(['node', 'test', 'cct', '3000', '--intensity', '30', 'all']);
    expect(capture.cctForAll).toEqual({ cct: 3000, intensity: 300 });
  });

  test('hsi intensity argument maps percent to API range', async () => {
    const capture: CaptureData = {};
    const program = buildProgram(capture);
    await program.parseAsync(['node', 'test', 'hsi', '120', '50', '40', 'all']);
    expect(capture.hsiForAll).toEqual({ h: 120, s: 50, i: 400 });
  });

  test('color --intensity maps percent to API range', async () => {
    const capture: CaptureData = {};
    const program = buildProgram(capture);
    await program.parseAsync(['node', 'test', 'color', 'red', '--intensity', '12', 'all']);
    expect(capture.colorForAll).toEqual({ color: 'red', intensity: 120 });
  });
});
