import { describe, expect, test } from "bun:test";
import { SQL } from "bun";
import { PostgresSeededStore } from "./dbwait-postgres";
import { SeededStore } from "./ui-dbwait";

/**
 * Live-network tests: run only when VELQU_DBWAIT_PG_URL points at a
 * disposable Postgres (CI live-postgres lane sets it from the
 * benchmarks/real-world compose service). Without it the suite skips —
 * it never fakes a network database.
 */
const url = process.env.VELQU_DBWAIT_PG_URL;
const live = url ? describe : describe.skip;

let seq = 0;
function prefix(): string {
  seq += 1;
  return `dbwait_pg_t${seq}`;
}

live("db-wait postgres adapter (live network)", () => {
  test("fresh store seeds to the same digest as the in-memory reference", async () => {
    const store = await PostgresSeededStore.open(url!, 20261215, 10, prefix());
    const reference = new SeededStore(20261215, 10);
    expect(await store.digest()).toBe(reference.digest());
    expect(await store.get("row_1")).toBe(reference.get("row_1"));
    expect(await store.get("row_missing")).toBeUndefined();
    await store.assertSeeded();
    await store.drop();
  });

  test("state persists across reopen; reopening does not reseed", async () => {
    const p = prefix();
    const first = await PostgresSeededStore.open(url!, 42, 5, p);
    const digest = await first.digest();
    await first.close();
    const second = await PostgresSeededStore.open(url!, 42, 5, p);
    expect(await second.digest()).toBe(digest);
    await second.drop();
  });

  test("mutation, insertion, and deletion fail closed; reset restores", async () => {
    const store = await PostgresSeededStore.open(url!, 7, 5, prefix());
    const seeded = await store.digest();

    await store.put("row_1", "mutated");
    await expect(store.assertSeeded()).rejects.toThrow(/drifted/);
    await store.reset();
    expect(await store.digest()).toBe(seeded);

    await store.put("row_extra", "extra");
    await expect(store.assertSeeded()).rejects.toThrow(/drifted/);
    await store.reset();
    expect(await store.digest()).toBe(seeded);

    await store.delete("row_2");
    await expect(store.assertSeeded()).rejects.toThrow(/drifted/);
    await store.reset();
    expect(await store.digest()).toBe(seeded);
    await store.drop();
  });

  test("external delete-all then reopen fails closed, never silently reseeds", async () => {
    const p = prefix();
    const store = await PostgresSeededStore.open(url!, 99, 4, p);
    await store.close();

    const external = new SQL(url!);
    await external.unsafe(`DELETE FROM ${p}_kv`);
    await external.close();

    await expect(PostgresSeededStore.open(url!, 99, 4, p)).rejects.toThrow(/drifted/);
    // Wrong seed against the same existing state also fails closed.
    await expect(PostgresSeededStore.open(url!, 100, 4, p)).rejects.toThrow(/drifted/);

    const cleanup = new SQL(url!);
    await cleanup.unsafe(`DROP TABLE IF EXISTS ${p}_kv`);
    await cleanup.unsafe(`DROP TABLE IF EXISTS ${p}_meta`);
    await cleanup.close();
  });

  test("unsigned-32 seed beyond INTEGER range seeds, reopens, matches reference", async () => {
    const p = prefix();
    const store = await PostgresSeededStore.open(url!, 2147483648, 3, p);
    expect(await store.digest()).toBe(new SeededStore(2147483648, 3).digest());
    await store.close();
    const reopened = await PostgresSeededStore.open(url!, 2147483648, 3, p);
    await reopened.assertSeeded();
    await reopened.drop();
  });

  test("invalid prefix and seed are rejected before touching storage", async () => {
    await expect(PostgresSeededStore.open(url!, 1, 1, "bad;DROP")).rejects.toThrow(/prefix/);
    await expect(PostgresSeededStore.open(url!, 1.5, 1, prefix())).rejects.toThrow(/seed/);
  });
});
