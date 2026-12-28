import { execFileSync } from 'node:child_process';
import { realpathSync } from 'node:fs';
import { createRequire } from 'node:module';
import { z } from 'zod';
import type { MeshConfig } from './storage.js';

export type DesktopQueryReader = (query: string) => unknown[];

interface SqliteStatement {
  all(): Record<string, unknown>[];
  setReadBigInts?(enabled: boolean): void;
}

interface SqliteDatabase {
  exec(sql: string): void;
  prepare(sql: string): SqliteStatement;
  close(): void;
}

interface SqliteModule {
  DatabaseSync: new (path: string, options?: { readOnly?: boolean }) => SqliteDatabase;
}

let cachedSqliteModule: SqliteModule | null | undefined;

function normalizeSqliteCell(value: unknown): unknown {
  if (typeof value === 'bigint') return Number(value);
  if (value instanceof Uint8Array) return Buffer.from(value).toString('utf8');
  return value;
}

function normalizeSqliteRows(rows: Record<string, unknown>[]): Record<string, unknown>[] {
  for (let i = 0; i < rows.length; i++) {
    const row = rows[i];
    for (const [key, value] of Object.entries(row)) {
      if (typeof value === 'bigint' || value instanceof Uint8Array) {
        row[key] = normalizeSqliteCell(value);
      }
    }
  }
  return rows;
}

function loadNodeSqlite(): SqliteModule | null {
  if (cachedSqliteModule !== undefined) return cachedSqliteModule;
  const [major, minor] = process.versions.node.split('.').map(Number);
  // DatabaseSync `readOnly` option was added in Node 22.12.0.
  if (major < 22 || (major === 22 && minor < 12)) {
    cachedSqliteModule = null;
    return null;
  }
  try {
    const require = createRequire(import.meta.url);
    const mod = require('node:sqlite') as Partial<SqliteModule>;
    cachedSqliteModule = typeof mod.DatabaseSync === 'function' ? (mod as SqliteModule) : null;
  } catch {
    cachedSqliteModule = null;
  }
  return cachedSqliteModule;
}

export function desktopRowsCli(database: string, query: string): unknown[] {
  const output = execFileSync(
    'sqlite3',
    ['-readonly', '-json', realpathSync(database), `PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; ${query}`],
    {
      encoding: 'utf8',
      maxBuffer: Number.POSITIVE_INFINITY,
      timeout: 10_000,
    }
  );
  return z.array(z.unknown()).parse(JSON.parse(output.trim() || '[]'));
}

export function withDesktopDatabase<T>(database: string, fn: (read: DesktopQueryReader) => T): T {
  const resolved = realpathSync(database);
  const sqlite = loadNodeSqlite();
  if (!sqlite) {
    return fn((query) => desktopRowsCli(resolved, query));
  }
  const db = new sqlite.DatabaseSync(resolved, { readOnly: true });
  try {
    db.exec(
      'PRAGMA busy_timeout=10000; PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-64000; PRAGMA temp_store=MEMORY;'
    );
    try {
      db.exec('PRAGMA mmap_size=268435456;');
    } catch {
      // mmap_size is a best-effort read-only optimization.
    }
    return fn((query) => {
      const stmt = db.prepare(query);
      stmt.setReadBigInts?.(true);
      return normalizeSqliteRows(stmt.all());
    });
  } finally {
    db.close();
  }
}

export function desktopRows(database: string, query: string): unknown[] {
  return withDesktopDatabase(database, (read) => read(query));
}

const mac = (value: string): string => value.replace(/[^0-9a-f]/gi, '').toLowerCase();

export function desktopDeviceKeys(database: string, config: MeshConfig): MeshConfig {
  return withDesktopDatabase(database, (read) => {
    const meshes = z
      .array(z.object({ net_key: z.string(), app_key: z.string() }))
      .parse(read('SELECT net_key, app_key FROM mesh'));
    if (
      !meshes.some(
        (mesh) =>
          mesh.net_key.toLowerCase() === config.netKey.toLowerCase() &&
          mesh.app_key.toLowerCase() === config.appKey.toLowerCase()
      )
    )
      throw new Error('Desktop database does not match the configured mesh keys');
    const rows = z
      .array(
        z.object({
          mac_address: z.string(),
          node_address: z.number(),
          device_key: z.string().regex(/^[0-9a-f]{32}$/i),
        })
      )
      .parse(read('SELECT mac_address, node_address, device_key FROM fixtures'));
    const byFixture = new Map<string, string>();
    for (const item of rows) {
      const key = `${mac(item.mac_address)}:${item.node_address}`;
      if (!byFixture.has(key)) byFixture.set(key, item.device_key);
    }
    return {
      ...config,
      lights: config.lights.map((light) => {
        const deviceKey = byFixture.get(`${mac(light.mac)}:${light.address}`);
        if (!deviceKey) throw new Error(`No matching Device Key for ${light.name}`);
        return { ...light, deviceKey };
      }),
    };
  });
}
