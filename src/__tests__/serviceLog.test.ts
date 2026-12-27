import { closeSync, existsSync, mkdtempSync, openSync, readFileSync, rmSync, writeSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { rotateServiceLogs, serviceLogCandidates } from '../daylightSimulation/serviceLog.js';

describe('rotateServiceLogs', () => {
  let dir: string;
  const open: number[] = [];
  const appendLog = (name: string, bytes: number) => {
    const file = path.join(dir, name);
    const fd = openSync(file, 'a');
    open.push(fd);
    writeSync(fd, 'x'.repeat(bytes));
    return { file, fd };
  };

  beforeEach(() => {
    dir = mkdtempSync(path.join(tmpdir(), 'amaran-service-log-'));
  });
  afterEach(() => {
    for (const fd of open.splice(0)) closeSync(fd);
    rmSync(dir, { recursive: true, force: true });
  });

  it('renames an oversized service log and keeps the open descriptor writing to the previous generation', () => {
    const { file, fd } = appendLog('circadian.log', 20);
    expect(rotateServiceLogs({ fds: [fd], maxBytes: 10, candidates: [file] })).toEqual([file]);
    writeSync(fd, 'tail');
    expect(existsSync(file)).toBe(false);
    expect(readFileSync(`${file}.1`, 'utf8')).toBe(`${'x'.repeat(20)}tail`);
  });

  it('replaces an older previous generation', () => {
    appendLog('circadian.log.1', 5);
    const { file, fd } = appendLog('circadian.log', 20);
    rotateServiceLogs({ fds: [fd], maxBytes: 10, candidates: [file] });
    expect(readFileSync(`${file}.1`, 'utf8')).toBe('x'.repeat(20));
  });

  it('leaves small logs and files that are not known service logs alone', () => {
    const small = appendLog('circadian.log', 5);
    const other = appendLog('redirected.log', 20);
    expect(rotateServiceLogs({ fds: [small.fd, other.fd], maxBytes: 10, candidates: [small.file] })).toEqual([]);
    expect(existsSync(small.file)).toBe(true);
    expect(existsSync(other.file)).toBe(true);
  });

  it('rotates a log shared by stdout and stderr only once', () => {
    const { file, fd } = appendLog('circadian.log', 20);
    expect(rotateServiceLogs({ fds: [fd, fd], maxBytes: 10, candidates: [file] })).toEqual([file]);
  });

  it('never throws for descriptors that are not files', () => {
    const dirFd = openSync(dir, 'r');
    open.push(dirFd);
    expect(rotateServiceLogs({ fds: [dirFd, 999_999], maxBytes: 10, candidates: [] })).toEqual([]);
  });

  it('lists the launchd and systemd service log paths', () => {
    expect(serviceLogCandidates('/home/u', '/cfg')).toEqual([
      '/home/u/Library/Logs/amaran-circadian-service.log',
      '/home/u/Library/Logs/amaran-circadian-service-error.log',
      '/cfg/circadian.log',
      '/cfg/circadian-error.log',
      '/home/u/.config/amaran-cli/circadian.log',
      '/home/u/.config/amaran-cli/circadian-error.log',
    ]);
  });
});
