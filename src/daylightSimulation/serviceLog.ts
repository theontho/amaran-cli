import { fstatSync, renameSync, statSync } from 'node:fs';
import { homedir } from 'node:os';
import path from 'node:path';
import { getConfigDir } from '../config.js';

/** Rotate a service log once it passes this size, keeping one previous generation (`<log>.1`). */
export const SERVICE_LOG_MAX_BYTES = 5 * 1024 * 1024;

/** Log files the launchd and systemd circadian services are known to append to. */
export function serviceLogCandidates(home = homedir(), configDir = getConfigDir()): string[] {
  const names = ['circadian.log', 'circadian-error.log'];
  return [
    path.join(home, 'Library', 'Logs', 'amaran-circadian-service.log'),
    path.join(home, 'Library', 'Logs', 'amaran-circadian-service-error.log'),
    ...names.map((name) => path.join(configDir, name)),
    ...names.map((name) => path.join(home, '.config', 'amaran-cli', name)),
  ];
}

interface RotateDeps {
  fds?: number[];
  maxBytes?: number;
  candidates?: string[];
}

/**
 * Services append stdout/stderr to plain files (launchd StandardOutPath, systemd `append:`), which nothing rotates.
 * Each run of the per-minute service reopens those files, so renaming an oversized file here makes the next run start a
 * fresh one. This run keeps writing to the renamed `.1` file through its already-open descriptor.
 */
export function rotateServiceLogs({
  fds = [1, 2],
  maxBytes = SERVICE_LOG_MAX_BYTES,
  candidates = serviceLogCandidates(),
}: RotateDeps = {}): string[] {
  const rotated: string[] = [];
  for (const fd of fds) {
    try {
      const file = logPathForDescriptor(fd, candidates);
      if (!file || rotated.includes(file)) continue;
      const stats = statSync(file);
      if (!stats.isFile() || stats.size <= maxBytes) continue;
      renameSync(file, `${file}.1`);
      rotated.push(file);
    } catch {
      // Log housekeeping must never stop the lighting run (e.g. a read-only sandboxed home).
    }
  }
  return rotated;
}

function logPathForDescriptor(fd: number, candidates: string[]): string | undefined {
  const target = fstatSync(fd);
  if (!target.isFile()) return undefined;
  // Only ever rotate the known service logs, never an arbitrary file a caller redirected output to.
  return candidates.find((candidate) => {
    try {
      const stats = statSync(candidate);
      return stats.dev === target.dev && stats.ino === target.ino;
    } catch {
      return false;
    }
  });
}
