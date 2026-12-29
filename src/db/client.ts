import { dirname } from 'node:path';
import { mkdirSync } from 'node:fs';
import { drizzle } from 'drizzle-orm/postgres-js';
import type { PostgresJsDatabase } from 'drizzle-orm/postgres-js';
import postgres, { type Sql } from 'postgres';
import * as schema from './schema';
import { getDatabaseUrl, getDbDriver, getSqliteFilePath } from './config';

let sharedSqlClient: Sql | null = null;
const sharedSqliteDbs = new Map<string, import('bun:sqlite').Database>();

export function getSqlClient(databaseUrl = getDatabaseUrl()): Sql {
  const defaultDatabaseUrl = getDatabaseUrl();
  if (databaseUrl !== defaultDatabaseUrl) {
    return postgres(databaseUrl, { prepare: false });
  }

  if (!sharedSqlClient) {
    sharedSqlClient = postgres(databaseUrl, { prepare: false });
  }

  return sharedSqlClient;
}

// One bun:sqlite connection per filePath (including ':memory:'). SQLite is embedded,
// so concurrent access is serialized by the driver (WAL mode + busy_timeout).
export function getSqliteDatabase(filePath: string): import('bun:sqlite').Database {
  let db = sharedSqliteDbs.get(filePath);
  if (!db) {
    const { Database } = require('bun:sqlite') as typeof import('bun:sqlite');
    if (filePath !== ':memory:') {
      // Ensure the parent directory exists (e.g. a mounted /data volume).
      mkdirSync(dirname(filePath), { recursive: true });
    }
    db = new Database(filePath, { create: true });
    db.exec('PRAGMA journal_mode = WAL;');
    db.exec('PRAGMA busy_timeout = 5000;');
    db.exec('PRAGMA foreign_keys = ON;');
    sharedSqliteDbs.set(filePath, db);
  }
  return db;
}

export async function closeDbConnections(): Promise<void> {
  if (sharedSqlClient) {
    const client = sharedSqlClient;
    sharedSqlClient = null;
    await client.end({ timeout: 5 }).catch(() => {});
  }
  for (const [filePath, db] of sharedSqliteDbs) {
    try {
      db.close();
    } catch {}
    sharedSqliteDbs.delete(filePath);
  }
}

// The stores are typed against the PostgreSQL client surface. The subset of the
// query builder they use (select / insert / update / delete / onConflictDoUpdate
// / returning) is shared across dialects, so we cast the SQLite client to the
// same type. Dialect-specific raw SQL is branched explicitly at the call sites.
export type DbClient = PostgresJsDatabase<typeof schema>;

function createSqliteClient(databaseUrl = getDatabaseUrl()): DbClient {
  const { drizzle: drizzleSqlite } = require('drizzle-orm/bun-sqlite') as typeof import('drizzle-orm/bun-sqlite');
  const sqliteDb = getSqliteDatabase(getSqliteFilePath(databaseUrl));
  return drizzleSqlite(sqliteDb, { schema }) as unknown as DbClient;
}

export function createDbClient(databaseUrl = getDatabaseUrl()): DbClient {
  if (getDbDriver() === 'sqlite') {
    return createSqliteClient(databaseUrl);
  }
  return drizzle(getSqlClient(databaseUrl), { schema });
}
