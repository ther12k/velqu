import { afterEach, describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { SqliteSeededStore } from "./dbwait-sqlite";
import { SeededStore } from "./ui-dbwait";

const dirs: string[] = [];
function tempDb(): string {
  const dir = mkdtempSync(join(tmpdir(), "velqu-dbwait-"));
  dirs.push(dir);
  return join(dir, "dbwait.sqlite");
}
afterEach(() => {
  for (const d of dirs.splice(0)) rmSync(d, { recursive: true, force: true });
});

describe("db-wait sqlite adapter", () => {
  test("fresh file seeds to the same digest as the in-memory reference", () => {
    const store = new SqliteSeededStore(tempDb(), 20261215, 10);
    const reference = new SeededStore(20261215, 10);
    expect(store.digest()).toBe(reference.digest());
    expect(store.get("row_1")).toBe(reference.get("row_1"));
    expect(store.get("row_missing")).toBeUndefined();
    store.assertSeeded();
    store.close();
  });

  test("state persists across reopen; reopening does not reseed", () => {
    const path = tempDb();
    const first = new SqliteSeededStore(path, 42, 5);
    const digest = first.digest();
    first.close();
    const second = new SqliteSeededStore(path, 42, 5);
    expect(second.digest()).toBe(digest);
    second.close();
  });

  test("mutation, insertion, and deletion all fail closed; reset restores", () => {
    const store = new SqliteSeededStore(tempDb(), 7, 5);
    const seeded = store.digest();

    store.put("row_1", "mutated");
    expect(() => store.assertSeeded()).toThrow(/drifted/);
    store.reset();
    expect(store.digest()).toBe(seeded);

    store.put("row_extra", "extra");
    expect(() => store.assertSeeded()).toThrow(/drifted/);
    store.reset();
    expect(store.digest()).toBe(seeded);

    store.delete("row_2");
    expect(() => store.assertSeeded()).toThrow(/drifted/);
    store.reset();
    expect(store.digest()).toBe(seeded);
    store.assertSeeded();
    store.close();
  });

  test("drift persists across reopen and constructor fails closed", () => {
    const path = tempDb();
    const first = new SqliteSeededStore(path, 99, 5);
    first.put("row_1", "mutated-outside-measurement");
    first.close();
    // A new process must not silently measure against drifted state.
    expect(() => new SqliteSeededStore(path, 99, 5)).toThrow(/drifted/);
  });

  test("database seeded from a different seed/count fails closed on open", () => {
    const path = tempDb();
    new SqliteSeededStore(path, 1, 5).close();
    expect(() => new SqliteSeededStore(path, 2, 5)).toThrow(/drifted/);
    expect(() => new SqliteSeededStore(path, 1, 6)).toThrow(/drifted/);
  });


  test("all rows deleted externally: reopen fails closed, never silently reseeds", () => {
    const path = tempDb();
    const first = new SqliteSeededStore(path, 5, 5);
    for (let i = 1; i <= 5; i++) first.delete(`row_${i}`);
    first.close();
    expect(() => new SqliteSeededStore(path, 5, 5)).toThrow(/drifted/);
    expect(() => new SqliteSeededStore(path, 6, 5)).toThrow(/drifted/);
  });

  test("invalid seed/count rejected before touching storage", () => {
    expect(() => new SqliteSeededStore(tempDb(), 1.5, 5)).toThrow(/seed must be an integer/);
    expect(() => new SqliteSeededStore(tempDb(), 1, 0)).toThrow(/count must be a positive integer/);
  });
});
