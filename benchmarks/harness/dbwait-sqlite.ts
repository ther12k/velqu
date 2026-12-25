/**
 * Real-DB adapter for the DB-wait seed/reset contract (ui-dbwait.ts).
 *
 * The reference `SeededStore` is in-memory only, so it cannot prove the
 * contract against actual storage: persistence across reopen, drift
 * introduced outside the process, or transactional reset. This adapter
 * backs the same contract with a real SQLite database file via
 * `bun:sqlite` (dev/test tooling only — production execution stays
 * Rust + QuickJS per AGENTS.md; nothing here ships in the runtime).
 *
 * Guarantees, identical to the reference store:
 * - seed rows are deterministic from the recorded numeric seed;
 * - `reset()` restores the exact seeded state in one transaction and
 *   verifies the digest before returning;
 * - `assertSeeded()` fails closed on any drift (mutated, added, or
 *   deleted rows, or a database seeded from a different seed/count);
 * - opening an existing non-empty database never silently reseeds:
 *   the constructor asserts the seeded digest and throws on drift, so
 *   a benchmark repetition can never start against drifted state by
 *   accident. Call `reset()` explicitly to restore.
 */

import { Database } from "bun:sqlite";
import { generateSeedRows, seedDigest, type DbSeedRow } from "./ui-dbwait";

export class SqliteSeededStore {
  private readonly db: Database;
  readonly expectedDigest: string;

  constructor(
    readonly path: string,
    readonly seed: number,
    readonly count: number,
  ) {
    // generateSeedRows validates seed/count before we touch storage.
    this.expectedDigest = seedDigest(generateSeedRows(seed, count));
    this.db = new Database(path);
    try {
      this.db.run(
        "CREATE TABLE IF NOT EXISTS dbwait_kv (id TEXT PRIMARY KEY, payload TEXT NOT NULL)",
      );
      const row = this.db.query("SELECT COUNT(*) AS n FROM dbwait_kv").get() as { n: number };
      if (row.n === 0) {
        this.reset();
      } else {
        // Existing state: fail closed on drift instead of reseeding.
        this.assertSeeded();
      }
    } catch (err) {
      this.db.close();
      throw err;
    }
  }

  /** Restore the exact seeded state atomically, then verify digest. */
  reset(): void {
    const rows = generateSeedRows(this.seed, this.count);
    const insert = this.db.prepare("INSERT INTO dbwait_kv (id, payload) VALUES (?, ?)");
    this.db.transaction(() => {
      this.db.run("DELETE FROM dbwait_kv");
      for (const r of rows) insert.run(r.id, r.payload);
    })();
    this.assertSeeded();
  }

  digest(): string {
    const rows = this.db
      .query("SELECT id, payload FROM dbwait_kv ORDER BY id")
      .all() as DbSeedRow[];
    return seedDigest(rows);
  }

  assertSeeded(): void {
    if (this.digest() !== this.expectedDigest)
      throw new Error("db-wait: state drifted from seeded digest; reset required before measuring");
  }

  get(id: string): string | undefined {
    const row = this.db.query("SELECT payload FROM dbwait_kv WHERE id = ?").get(id) as
      | { payload: string }
      | null;
    return row?.payload;
  }

  put(id: string, payload: string): void {
    this.db.run(
      "INSERT INTO dbwait_kv (id, payload) VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET payload = excluded.payload",
      [id, payload],
    );
  }

  delete(id: string): void {
    this.db.run("DELETE FROM dbwait_kv WHERE id = ?", [id]);
  }

  close(): void {
    this.db.close();
  }
}
