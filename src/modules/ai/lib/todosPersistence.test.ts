import { beforeEach, describe, expect, it, vi } from "vitest";

const nativeStore = vi.hoisted(() => ({
  durable: new Map<string, unknown>(),
  cache: new Map<string, unknown>(),
  saveCount: 0,
  failSave: false,
  failRestore: false,
  failMutation: false,
  pendingSave: null as Promise<void> | null,
  options: {} as { autoSave?: boolean | number },
}));

vi.mock("@tauri-apps/plugin-store", () => ({
  LazyStore: class {
    constructor(_path: string, options: { autoSave?: boolean | number }) {
      nativeStore.options = options;
    }
    async get(key: string) { return structuredClone(nativeStore.cache.get(key)); }
    async set(key: string, value: unknown) {
      if (nativeStore.failMutation) throw new Error("injected native cache mutation failure");
      nativeStore.cache.set(key, structuredClone(value));
    }
    async delete(key: string) {
      if (nativeStore.failMutation) throw new Error("injected native cache mutation failure");
      nativeStore.cache.delete(key);
    }
    async save() {
      nativeStore.saveCount++;
      await nativeStore.pendingSave;
      if (nativeStore.failSave) {
        nativeStore.failMutation = nativeStore.failRestore;
        throw new Error("injected native store.save failure");
      }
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
  nativeStore.failRestore = false;
  nativeStore.failMutation = false;
  nativeStore.pendingSave = null;
});

describe("AR0 native-backed durable requirement snapshots", () => {
  it("explicitly persists both accepted plan saves and deletions across native-store restart", async () => {
    expect(nativeStore.options.autoSave).toBe(false);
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

  it.each(["save", "delete"] as const)(
    "does not leak a failed %s into a later unrelated session save",
    async (operation) => {
      await saveTodos(sessionId, [record]);
      nativeStore.failSave = true;
      const candidate = [{ ...record, status: "completed" as const }];
      await expect(operation === "save"
        ? saveTodos(sessionId, candidate)
        : deleteTodos(sessionId)).rejects.toThrow("store.save failure");
      nativeStore.failSave = false;
      // No restart here: native plugin cache is still live.
      expect(await loadTodos(sessionId)).toEqual([record]);
      await saveTodos("other-session", [record]);
      restart();
      expect(await loadTodos(sessionId)).toEqual([record]);
      expect(await loadTodos("other-session")).toEqual([record]);
    },
  );

  it("does not commit a rejected first creation through a different session", async () => {
    nativeStore.failSave = true;
    await expect(saveTodos(sessionId, [record])).rejects.toThrow("store.save failure");
    nativeStore.failSave = false;
    await saveTodos("other-session", [record]);
    restart();
    expect(await loadTodos(sessionId)).toEqual([]);
    expect(await loadTodos("other-session")).toEqual([record]);
  });

  it("does not expose a tentative native cache mutation to a concurrent load", async () => {
    await saveTodos(sessionId, [record]);
    let release = () => {};
    nativeStore.pendingSave = new Promise<void>((resolve) => { release = resolve; });
    const candidate = [{ ...record, status: "completed" as const }];
    const saving = saveTodos(sessionId, candidate);
    let read = false;
    let loading: Promise<Todo[]> | undefined;
    try {
      await vi.waitFor(() => expect(nativeStore.saveCount).toBe(2));
      loading = loadTodos(sessionId).then((value) => { read = true; return value; });
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(read).toBe(false);
    } finally {
      release();
      await saving;
      await loading;
    }
    expect(await loading).toEqual(candidate);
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

  it("fails closed across sessions if native cache restoration itself fails", async () => {
    // Isolate the permanently poisoned store instance from other fixtures.
    vi.resetModules();
    const isolated = await import("./todos");
    await isolated.saveTodos(sessionId, [record]);
    nativeStore.failSave = true;
    nativeStore.failRestore = true;
    await expect(isolated.deleteTodos(sessionId)).rejects.toThrow("todo-store-cache-uncertain");
    nativeStore.failSave = false;
    nativeStore.failMutation = false;
    await expect(isolated.loadTodos(sessionId)).rejects.toThrow("todo-store-cache-uncertain");
    await expect(isolated.saveTodos("other-session", [record])).rejects.toThrow("todo-store-cache-uncertain");
    expect(nativeStore.saveCount).toBe(2);
    expect(nativeStore.durable.get(`todos:${sessionId}`)).toEqual([record]);
  });
});
