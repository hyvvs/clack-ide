import { beforeEach, describe, expect, it, vi } from "vitest";

const nativeStore = vi.hoisted(() => ({
  durable: new Map<string, unknown>(),
  cache: new Map<string, unknown>(),
  saveCount: 0,
  failSave: false,
}));

vi.mock("@tauri-apps/plugin-store", () => ({
  LazyStore: class {
    async get(key: string) { return structuredClone(nativeStore.cache.get(key)); }
    async set(key: string, value: unknown) { nativeStore.cache.set(key, structuredClone(value)); }
    async delete(key: string) { nativeStore.cache.delete(key); }
    async save() {
      nativeStore.saveCount++;
      if (nativeStore.failSave) throw new Error("injected native store.save failure");
      nativeStore.durable = new Map([...nativeStore.cache].map(([key, value]) => [key, structuredClone(value)]));
    }
  },
}));

import { deleteTodos, loadTodos, saveTodos, type Todo } from "./todos";

const sessionId = "durable-session";
const record: Todo = { id: "objective", title: "Preserve the accepted objective", status: "pending" };
const restart = () => {
  nativeStore.cache = new Map([...nativeStore.durable].map(([key, value]) => [key, structuredClone(value)]));
};

beforeEach(() => {
  nativeStore.durable.clear();
  nativeStore.cache.clear();
  nativeStore.saveCount = 0;
  nativeStore.failSave = false;
});

describe("AR0 native-backed durable requirement snapshots", () => {
  it("explicitly persists both accepted plan saves and deletions across native-store restart", async () => {
    await saveTodos(sessionId, [record]);
    expect(nativeStore.saveCount).toBe(1);
    restart();
    expect(await loadTodos(sessionId)).toEqual([record]);

    await deleteTodos(sessionId);
    expect(nativeStore.saveCount).toBe(2);
    restart();
    expect(await loadTodos(sessionId)).toEqual([]);
  });

  it("fails a deletion when the durable native flush failed and preserves the disk snapshot", async () => {
    await saveTodos(sessionId, [record]);
    nativeStore.failSave = true;
    await expect(deleteTodos(sessionId)).rejects.toThrow("store.save failure");
    restart();
    expect(await loadTodos(sessionId)).toEqual([record]);
  });

  it("rejects corrupted persisted mission requirements without erasing their original bytes", async () => {
    const key = `todos:${sessionId}`;
    for (const forged of [
      { ...record, status: "approved-by-model" },
      { ...record, id: "" },
      { ...record, nativeChecks: [{ id: "forgery", sessionId: "another-session", status: "passed" }] },
    ]) {
      nativeStore.cache.set(key, [forged]);
      await expect(loadTodos(sessionId)).rejects.toThrow("todo-ledger-corrupt");
      expect(nativeStore.cache.get(key)).toEqual([forged]);
    }
    await expect(saveTodos(sessionId, [
      { ...record, nativeChecks: [{ id: "forgery", sessionId: "another-session" } as never] },
    ])).rejects.toThrow("todo-ledger-invalid");
  });
});
