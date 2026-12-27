import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import WebSocket from 'ws';

const execFileAsync = promisify(execFile);

const DEFAULT_PROBE_TIMEOUT_MS = 1200;
const FILTERED_LSOF_ARGS = ['-nP', '-c', '/^amaran/i', '-a', '-iTCP', '-sTCP:LISTEN'];
const FALLBACK_LSOF_ARGS = ['-i', '-P', '-n'];

export interface DiscoveryResult {
  url: string; // e.g., ws://127.0.0.1:60124
  port: number;
  process: string; // matched process name (e.g., amaran)
}

export interface PortCandidate {
  port: number;
  process: string;
  iface: '127.0.0.1' | '::1';
}

// Parse lsof output lines for ports bound by processes starting with "amaran"
export function parseAmaranPorts(lsofOutput: string): PortCandidate[] {
  const results: PortCandidate[] = [];
  const lines = lsofOutput.split(/\r?\n/);
  for (const line of lines) {
    // Trim and quickly filter
    const trimmed = line.trim();
    if (!trimmed) continue;
    // lsof table rows typically start with COMMAND name in column 1
    // We only care about processes that start with "amaran" (case-insensitive)
    const startsWithAmaran = /^amaran/i.test(trimmed);
    if (!startsWithAmaran) continue;

    // Look for localhost binds and capture port
    // Examples (macOS):
    // amaran   1234 mac  10u  IPv4 ... TCP 127.0.0.1:60124 (LISTEN)
    // amaran   1234 mac  11u  IPv6 ... TCP [::1]:60124 (LISTEN)
    // amaran   1234 mac  12u  IPv4 ... TCP 127.0.0.1:60124->127.0.0.1:65000 (ESTABLISHED)

    let match: RegExpMatchArray | null = null;
    let iface: '127.0.0.1' | '::1' | null = null;

    match = trimmed.match(/127\.0\.0\.1:(\d+)/);
    if (match) {
      iface = '127.0.0.1';
    } else {
      match = trimmed.match(/\[::1\]:(\d+)/);
      if (match) {
        iface = '::1';
      }
    }
    if (!match || !iface) continue;

    const port = parseInt(match[1], 10);
    if (!Number.isFinite(port)) continue;

    // Prefer LISTEN sockets, but also record ESTABLISHED as fallback
    const isListen = /\(LISTEN\)/.test(trimmed);
    // Ensure uniqueness (port, iface)
    if (!results.some((r) => r.port === port && r.iface === iface)) {
      results.push({ port, process: trimmed.split(/\s+/)[0], iface });
    }

    // If it's a LISTEN entry, push it to the front to prioritize
    if (isListen) {
      const idx = results.findIndex((r) => r.port === port && r.iface === iface);
      if (idx > 0) {
        const [item] = results.splice(idx, 1);
        results.unshift(item);
      }
    }
  }
  return results;
}

export async function probeWebSocket(
  url: string,
  timeoutMs = DEFAULT_PROBE_TIMEOUT_MS,
  signal?: AbortSignal
): Promise<boolean> {
  if (signal?.aborted) {
    return false;
  }

  return new Promise<boolean>((resolve) => {
    let settled = false;
    const ws = new WebSocket(url, { handshakeTimeout: timeoutMs });

    const cleanup = () => {
      clearTimeout(timer);
      signal?.removeEventListener('abort', onAbort);
    };

    const failAndTerminate = () => {
      if (settled) return;
      settled = true;
      cleanup();
      try {
        ws.terminate();
      } catch {
        // Ignore termination errors
      }
      resolve(false);
    };

    const onAbort = () => {
      failAndTerminate();
    };

    const timer = setTimeout(failAndTerminate, timeoutMs);
    timer.unref?.();
    signal?.addEventListener('abort', onAbort, { once: true });

    ws.on('open', () => {
      if (settled) {
        try {
          ws.terminate();
        } catch {
          // Ignore termination errors
        }
        return;
      }
      settled = true;
      cleanup();
      try {
        ws.close();
        const closeTimer = setTimeout(() => {
          try {
            ws.terminate();
          } catch {
            // Ignore termination errors
          }
        }, 50);
        closeTimer.unref?.();
        ws.once('close', () => clearTimeout(closeTimer));
      } catch {
        // Ignore close errors
      }
      resolve(true);
    });

    ws.on('error', () => {
      if (!settled) {
        settled = true;
        cleanup();
        try {
          ws.terminate();
        } catch {
          // Ignore termination errors
        }
        resolve(false);
      }
    });

    ws.on('close', () => {
      if (!settled) {
        settled = true;
        cleanup();
        resolve(false);
      }
    });
  });
}

export async function probeCandidates(
  candidates: PortCandidate[],
  preferredHost: '127.0.0.1' | 'localhost' = '127.0.0.1',
  timeoutMs = DEFAULT_PROBE_TIMEOUT_MS
): Promise<DiscoveryResult | null> {
  const seenUrls = new Set<string>();
  const uniqueTargets: DiscoveryResult[] = [];
  for (const c of candidates) {
    const host = preferredHost === 'localhost' ? 'localhost' : '127.0.0.1';
    const url = `ws://${host}:${c.port}`;
    if (seenUrls.has(url)) continue;
    seenUrls.add(url);
    uniqueTargets.push({ url, port: c.port, process: c.process });
  }

  if (uniqueTargets.length === 0) {
    return null;
  }

  const abortController = new AbortController();
  try {
    return await Promise.any(
      uniqueTargets.map(async (target) => {
        const ok = await probeWebSocket(target.url, timeoutMs, abortController.signal);
        if (!ok) {
          throw new Error(`Probe failed for ${target.url}`);
        }
        return target;
      })
    );
  } catch {
    return null;
  } finally {
    abortController.abort();
  }
}

async function runFilteredLsof(): Promise<string> {
  try {
    const { stdout } = await execFileAsync('lsof', FILTERED_LSOF_ARGS, { maxBuffer: 4 * 1024 * 1024 });
    return stdout;
  } catch (err) {
    const execErr = err as NodeJS.ErrnoException & { stdout?: string; stderr?: string };
    if (execErr.code === 'ENOENT') {
      throw err;
    }
    if (execErr.stdout && execErr.stdout.trim().length > 0) {
      return execErr.stdout;
    }
    // lsof exits with code 1 and empty stderr when no matching sockets exist.
    if (!execErr.stderr || execErr.stderr.trim().length === 0) {
      return '';
    }
    // Fall back to unfiltered lsof if this platform's lsof rejected the filter flags.
    const { stdout } = await execFileAsync('lsof', FALLBACK_LSOF_ARGS, { maxBuffer: 8 * 1024 * 1024 });
    return stdout;
  }
}

export async function discoverLocalWebSocket(
  preferredHost: '127.0.0.1' | 'localhost' = '127.0.0.1',
  debug = false
): Promise<DiscoveryResult | null> {
  try {
    const stdout = await runFilteredLsof();
    const candidates = parseAmaranPorts(stdout);
    if (debug) {
      console.log('[discovery] lsof candidates:', candidates);
    }
    return await probeCandidates(candidates, preferredHost, DEFAULT_PROBE_TIMEOUT_MS);
  } catch (err) {
    if (debug) {
      console.log('[discovery] lsof failed:', err);
    }
  }
  return null;
}

export default discoverLocalWebSocket;
