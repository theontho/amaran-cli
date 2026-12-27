import * as fs from 'node:fs';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { handleAutostart, isAmaranAppRunning, startAmaranApp } from '../deviceControl/autostart.js';

type ExecCallback = (error: Error | null, stdout: string, stderr: string) => void;

const { mockExec } = vi.hoisted(() => ({
  mockExec: vi.fn<(command: string, callback: ExecCallback) => void>(),
}));

vi.mock('node:child_process', () => ({
  exec: mockExec,
}));

vi.mock('node:fs', () => ({
  existsSync: vi.fn(),
  readFileSync: vi.fn(),
  writeFileSync: vi.fn(),
  appendFileSync: vi.fn(),
}));

vi.mock('chalk', () => ({
  default: {
    yellow: vi.fn((text: string) => text),
    green: vi.fn((text: string) => text),
    gray: vi.fn((text: string) => text),
    red: vi.fn((text: string) => text),
    blue: vi.fn((text: string) => text),
  },
}));

function stubExec(handler: (command: string, callIndex: number) => [Error | null, string] | undefined) {
  let callIndex = 0;
  mockExec.mockImplementation((command, callback) => {
    callIndex += 1;
    const result = handler(command, callIndex);
    if (result) {
      callback(result[0], result[1], '');
    }
  });
}

describe('autostart', () => {
  const mockFs = vi.mocked(fs);

  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    vi.spyOn(console, 'log').mockImplementation(() => undefined);
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  describe('isAmaranAppRunning', () => {
    it('should return true when amaran process is found', async () => {
      stubExec(() => [
        null,
        'amaran Desktop 12345 0.0  0.1  123456  1234 ??  10:30AM 0:00.01 /Applications/amaran Desktop.app/Contents/MacOS/amaran Desktop',
      ]);

      const result = await isAmaranAppRunning(true);

      expect(result).toBe(true);
      expect(mockExec).toHaveBeenCalledWith('ps aux | grep -i "amaran desktop" | grep -v grep', expect.any(Function));
    });

    it('should return false when no amaran process is found', async () => {
      stubExec(() => [null, '']);

      expect(await isAmaranAppRunning(true)).toBe(false);
    });

    it('should return false when exec fails', async () => {
      stubExec(() => [new Error('Command failed'), '']);

      expect(await isAmaranAppRunning(true)).toBe(false);
    });
  });

  describe('startAmaranApp', () => {
    it('should start app successfully when autostart is enabled', async () => {
      stubExec((command) => (command.includes('open -a "amaran Desktop"') ? [null, ''] : undefined));

      mockFs.existsSync.mockReturnValue(true);
      mockFs.readFileSync.mockReturnValue(JSON.stringify({ autoStartApp: true }));

      const promise = startAmaranApp(true);
      await vi.runAllTimersAsync();
      const result = await promise;

      expect(result).toBe(true);
      expect(mockExec).toHaveBeenCalledWith('open -a "amaran Desktop" 2>/dev/null', expect.any(Function));
    });

    it('should not start app when autostart is disabled', async () => {
      mockFs.existsSync.mockReturnValue(true);
      mockFs.readFileSync.mockReturnValue(JSON.stringify({ autoStartApp: false }));

      const result = await startAmaranApp(true);

      expect(result).toBe(false);
      expect(mockExec).not.toHaveBeenCalled();
    });

    it('should try multiple start methods', async () => {
      stubExec((_command, callCount) => (callCount < 3 ? [new Error('Command not found'), ''] : [null, '']));

      mockFs.existsSync.mockReturnValue(true);
      mockFs.readFileSync.mockReturnValue(JSON.stringify({}));

      const promise = startAmaranApp(true);
      await vi.runAllTimersAsync();
      const result = await promise;

      expect(result).toBe(true);
      expect(mockExec).toHaveBeenCalledTimes(3);
    });

    it('should ignore invalid config and use default autostart behavior', async () => {
      stubExec((command) => (command.includes('open -a "amaran Desktop"') ? [null, ''] : undefined));

      mockFs.existsSync.mockReturnValue(true);
      mockFs.readFileSync.mockReturnValue('{invalid-json');

      const promise = startAmaranApp(true);
      await vi.runAllTimersAsync();
      const result = await promise;

      expect(result).toBe(true);
      expect(mockExec).toHaveBeenCalledWith('open -a "amaran Desktop" 2>/dev/null', expect.any(Function));
    });
  });

  describe('handleAutostart', () => {
    it('should return false when autostart is disabled', async () => {
      mockFs.existsSync.mockReturnValue(true);
      mockFs.readFileSync.mockReturnValue(JSON.stringify({ autoStartApp: false }));

      expect(await handleAutostart(true)).toBe(false);
    });

    it('should return true when app is already running', async () => {
      stubExec((command) =>
        command.includes('ps aux')
          ? [
              null,
              'amaran Desktop 12345 0.0  0.1  123456  1234 ??  10:30AM 0:00.01 /Applications/amaran Desktop.app/Contents/MacOS/amaran Desktop',
            ]
          : undefined
      );

      mockFs.existsSync.mockReturnValue(true);
      mockFs.readFileSync.mockReturnValue(JSON.stringify({}));

      expect(await handleAutostart(true)).toBe(true);
    });

    it('should attempt to start app when not running', async () => {
      stubExec((command) => {
        if (command.includes('ps aux') || command.includes('open -a "amaran Desktop"')) {
          return [null, ''];
        }
        return undefined;
      });

      mockFs.existsSync.mockReturnValue(true);
      mockFs.readFileSync.mockReturnValue(JSON.stringify({}));

      const promise = handleAutostart(true);
      await vi.runAllTimersAsync();
      const result = await promise;

      expect(result).toBe(true);
    });
  });
});
