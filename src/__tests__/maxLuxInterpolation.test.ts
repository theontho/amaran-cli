import { afterEach, describe, expect, it, vi } from 'vitest';
import { calculateCCT } from '../daylightSimulation/cctUtil.js';
import { interpolateMaxLux, parseMaxLuxMap } from '../daylightSimulation/mathUtil.js';
import type { LightController } from '../deviceControl/types.js';
import { createTestProgram, spyUnexpectedFetch } from './cliTestUtils.js';

describe('Max Lux Map Feature', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  describe('Math Utils', () => {
    const map = {
      2700: 8000,
      5600: 10000,
      6500: 9000,
    };

    it('parses valid map string', () => {
      const result = parseMaxLuxMap('2700:8000, 5600:10000, 6500:9000');
      expect(result).toEqual(map);
    });

    it('returns null for invalid string', () => {
      expect(parseMaxLuxMap('invalid')).toBeNull();
      expect(parseMaxLuxMap('2700:abc')).toBeNull();
    });

    it('interpolates correctly within range', () => {
      expect(interpolateMaxLux(4150, map)).toBeCloseTo(9000);
    });

    it('clamps to lower bound', () => {
      expect(interpolateMaxLux(2000, map)).toBe(8000);
    });

    it('clamps to upper bound', () => {
      expect(interpolateMaxLux(7000, map)).toBe(9000);
    });

    it('handles exact match', () => {
      expect(interpolateMaxLux(5600, map)).toBe(10000);
    });
  });

  describe('Config Command Integration', () => {
    it('saves parsed map to config', async () => {
      const saveConfig = vi.fn();
      const { program } = createTestProgram(
        {},
        {
          createController: async () => {
            throw new Error('Unexpected createController call');
          },
          saveConfig,
        }
      );

      await program.parseAsync(['node', 'test', 'config', '--max-lux', '2700:8000,5600:10000']);

      expect(saveConfig).toHaveBeenCalledWith(
        expect.objectContaining({
          maxLux: { 2700: 8000, 5600: 10000 },
        }),
        expect.anything()
      );
    });
  });

  describe('AutoCCT Integration', () => {
    it('uses interpolated max lux for intensity calculation', async () => {
      const fetchSpy = spyUnexpectedFetch();
      const setCCT = vi.fn<LightController['setCCT']>((_id, _cct, _i, cb) => cb?.(true, 'ok'));
      const disconnect = vi.fn(async () => undefined);

      const { program } = createTestProgram(
        {
          getDevices: () => [{ node_id: 'AAA-111' }],
          getLightSleepStatus: (_id, cb) => cb?.(true, 'ok', { sleep: false }),
          setCCT,
          disconnect,
        },
        { findDevice: () => ({ node_id: 'AAA-111' }) }
      );

      const time = '2024-03-21T08:00:00Z';
      const maxLuxMap = { 2700: 80000, 5600: 200000, 6500: 220000 };
      const baseline = calculateCCT(0, 0, new Date(time));
      const expectedMaxLux = interpolateMaxLux(baseline.cct, maxLuxMap);
      const expectedIntensity = Math.round(((baseline.lightOutput ?? 0) / expectedMaxLux) * 1000);

      await program.parseAsync([
        'node',
        'test',
        'auto-cct',
        '--lat',
        '0',
        '--lon',
        '0',
        '--time',
        time,
        '--max-lux',
        '2700:80000,5600:200000,6500:220000',
      ]);

      expect(fetchSpy).not.toHaveBeenCalled();
      expect(setCCT).toHaveBeenCalledWith('AAA-111', baseline.cct, expectedIntensity, expect.any(Function));
      expect(expectedIntensity).toBe(409);
    });
  });
});
