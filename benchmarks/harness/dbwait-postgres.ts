/**
 * Real network-DB adapter for the DB-wait seed/reset contract
 * (ui-dbwait.ts), over PostgreSQL via Bun.SQL (dev/test tooling only —
 * production execution stays Rust + QuickJS per AGENTS.md; nothing here
 * ships in the runtime).
 *
 * SQLite (#1473) proved the contract against embedded storage; this
 * adapter proves the same guarantees across a network database, where
 * reset/digest/assert are round trips and drift can be introduced by
 * another connection:
 * - seed rows are deterministic from the recorded numeric seed;
 * - `reset()` restores the exact seeded state in one transaction and
 *   verifies the digest before returning;
 * - `assertSeeded()` fails closed on any drift (mutated, added, or
 *   deleted rows, or a database seeded from a different seed/count);
 * - opening existing state never silently reseeds: a persisted seed
 *   marker distinguishes first initialization from existing state, so
 *   even a store whose rows were all deleted externally fails closed
 *   on reopen instead of looking fresh. `drop()` is the explicit way
 *   to reinitialize from scratch.
 *
 * Single-writer bench tooling: concurrent first-initialization of the
 * same prefix from two processes is out of scope (no advisory lock).
 */

import { SQL } from "bun";
import { generateSeedRows, seedDigest } from "./ui-dbwait";

const PREFIX_RE = /^[a-z][a-z0-9_]{0,40}$/;

export class PostgresSeededStore {
  readonly expectedDigest: string;
  private readonly kv: string;
  private readonly meta: string;

  private constructor(
    private readonly sql: SQL,
    readonly seed: number,
    readonly count: number,
    prefix: string,
  ) {
    this.expectedDigest = seedDigest(generateSeedRows(seed, count));
    this.kv = `${prefix}_kv`;
    this.meta = `${prefix}_meta`;
  }

  static async open(
    url: string,
    seed: number,
    count: number,
    prefix = "dbwait_pg",
  ): Promise<PostgresSeededStore> {
    if (!PREFIX_RE.test(prefix)) throw new Error("db-wait: table prefix must match /^[a-z][a-z0-9_]{0,40}$/");
    // generateSeedRows validates seed/count before we touch storage.
    generateSeedRows(seed, count);
    const store = new PostgresSeededStore(new SQL(url), seed, count, prefix);
    try {
      const tables = (await store.sql`
        SELECT table_name FROM information_schema.tables
        WHERE table_schema = current_schema()
          AND table_name IN (${store.kv}, ${store.meta})`) as { table_name: string }[];
      const present = new Set(tables.map((r) => r.table_name));
      if (present.size === 0) {
        // First initialization only: no prior state exists to drift from.
        // Tables + marker + rows commit atomically (Postgres DDL is
        // transactional), so a failed init leaves no half state behind.
        // Seed is decimal TEXT: the shared contract accepts every safe
        // integer (LCG is unsigned 32-bit), which overflows INTEGER.
        const rows = generateSeedRows(seed, count);
        await store.sql.begin(async (tx) => {
          await tx.unsafe(`CREATE TABLE ${store.kv} (id TEXT PRIMARY KEY, payload TEXT NOT NULL)`);
          await tx.unsafe(
            `CREATE TABLE ${store.meta} (seed TEXT NOT NULL, count INTEGER NOT NULL, digest TEXT NOT NULL)`,
          );
          await tx.unsafe(`INSERT INTO ${store.meta} (seed, count, digest) VALUES ($1, $2, $3)`, [
            String(seed),
            count,
            store.expectedDigest,
          ]);
          for (const r of rows)
            await tx.unsafe(`INSERT INTO ${store.kv} (id, payload) VALUES ($1, $2)`, [r.id, r.payload]);
        });
        await store.assertSeeded();
      } else {
        // Existing state (including all rows deleted): fail closed.
        if (!present.has(store.meta) || !present.has(store.kv))
          throw new Error("db-wait: existing database is missing its seed marker; refusing to reseed");
        const meta = (await store.sql.unsafe(`SELECT seed, count, digest FROM ${store.meta}`)) as {
          seed: string;
          count: number;
          digest: string;
        }[];
        const row = meta[0];
        if (!row || meta.length !== 1 || row.seed !== String(seed) || row.count !== count || row.digest !== store.expectedDigest)
          throw new Error("db-wait: state drifted from seeded digest; reset required before measuring");
        await store.assertSeeded();
      }
      return store;
    } catch (err) {
      await store.sql.close().catch(() => {});
      throw err;
    }
  }

  /** Restore the exact seeded state atomically, then verify digest. */
  async reset(): Promise<void> {
    const rows = generateSeedRows(this.seed, this.count);
    await this.sql.begin(async (tx) => {
      await tx.unsafe(`DELETE FROM ${this.kv}`);
      for (const r of rows) await tx.unsafe(`INSERT INTO ${this.kv} (id, payload) VALUES ($1, $2)`, [r.id, r.payload]);
    });
    await this.assertSeeded();
  }

  async digest(): Promise<string> {
    const rows = (await this.sql.unsafe(`SELECT id, payload FROM ${this.kv} ORDER BY id`)) as {
      id: string;
      payload: string;
    }[];
    return seedDigest(rows.map((r) => ({ id: r.id, payload: r.payload })));
  }

  async assertSeeded(): Promise<void> {
    if ((await this.digest()) !== this.expectedDigest)
      throw new Error("db-wait: state drifted from seeded digest; reset required before measuring");
  }

  async get(id: string): Promise<string | undefined> {
    const rows = (await this.sql.unsafe(`SELECT payload FROM ${this.kv} WHERE id = $1`, [id])) as {
      payload: string;
    }[];
    return rows[0]?.payload;
  }

  async put(id: string, payload: string): Promise<void> {
    await this.sql.unsafe(
      `INSERT INTO ${this.kv} (id, payload) VALUES ($1, $2)
       ON CONFLICT (id) DO UPDATE SET payload = EXCLUDED.payload`,
      [id, payload],
    );
  }

  async delete(id: string): Promise<void> {
    await this.sql.unsafe(`DELETE FROM ${this.kv} WHERE id = $1`, [id]);
  }

  /** Explicit reinitialization: drop both tables, then close. */
  async drop(): Promise<void> {
    await this.sql.unsafe(`DROP TABLE IF EXISTS ${this.kv}`);
    await this.sql.unsafe(`DROP TABLE IF EXISTS ${this.meta}`);
    await this.close();
  }

  async close(): Promise<void> {
    await this.sql.close();
  }
}
