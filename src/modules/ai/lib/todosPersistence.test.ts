import { beforeEach, describe, expect, it, vi } from "vitest";

const nativeStore = vi.hoisted(() => ({
  durable: new Map<string, { revision: number; todos: unknown }>(),
  writes: 0,
  failWrite: false,
  failAfterReplace: false,
  unavailable: false,
  pendingWrite: null as Promise<void> | null,
  tail: Promise.resolve() as Promise<unknown>,
}));

// Simulate the native IPC boundary, not the old mutable plugin cache.
// Real atomic-write, failure recovery and competing-owner tests live in Rust.
vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn((command: string, args: {
    key: string; value?: unknown; expected?: { revision: number };
  }) => {
    const operation = nativeStore.tail.then(async () => {
      if (nativeStore.unavailable) throw new Error("native reconciliation unavailable");
      if (command === "conversation_session_get") {
        return structuredClone(nativeStore.durable.get(args.key) ?? { revision: 0, todos: [] });
      }
      if (command !== "conversation_source_set") throw new Error("unexpected IPC");
      nativeStore.writes++;
      await nativeStore.pendingWrite;
      if (nativeStore.failWrite) throw new Error("native persistence failure");
      if (args.value === null) {
        nativeStore.durable.delete(args.key);
      } else {
        const revision = nativeStore.durable.get(args.key)?.revision ?? 0;
        if (args.expected?.revision !== revision) throw new Error("todo_ledger_stale");
        nativeStore.durable.set(args.key, {
          revision: revision + 1, todos: structuredClone(args.value),
        });
      }
      if (nativeStore.failAfterReplace) throw new Error("native post-replace failure");
    });
    nativeStore.tail = operation.catch(() => undefined);
    return operation;
  }),
}));

import { invoke } from "@tauri-apps/api/core";
import { deleteTodos, loadTodos, saveTodos, type Todo } from "./todos";

const sessionId = "durable-session";
const record: Todo = { id: "objective", title: "Preserve the accepted objective", status: "pending" };
const owner = { runStartedAt: 44, agentId: "agent", workspaceId: "local:/project" };
const write = async (id: string, todos: Todo[]) =>
  saveTodos(id, todos, undefined, await loadTodos(id), owner);

beforeEach(async () => {
  await nativeStore.tail;
  nativeStore.durable.clear();
  nativeStore.writes = 0;
  nativeStore.failWrite = false;
  nativeStore.failAfterReplace = false;
  nativeStore.unavailable = false;
  nativeStore.pendingWrite = null;
  vi.clearAllMocks();
});

describe("AR0 native-backed durable requirement snapshots", () => {
  it("rejects a stale requirement replacement even after an unrelated observational load", async () => {
    await write(sessionId, [record]);
    const stale = await loadTodos(sessionId);
    const winner: Todo[] = [...stale, { id: "second", title: "Retain concurrent requirement", status: "pending" }];
    await write(sessionId, winner);
    expect(await loadTodos(sessionId)).toEqual(winner);
    await expect(saveTodos(sessionId, [{ ...stale[0], status: "completed" }], undefined, stale, owner))
      .rejects.toThrow("todo_ledger_stale");
    expect(await loadTodos(sessionId)).toEqual(winner);
    expect(invoke).toHaveBeenCalledWith("conversation_source_set", {
      key: `todos:${sessionId}`,
      value: [{ ...record, status: "completed" }],
      expected: { revision: 1, ...owner },
    });
  });

  it("requires the actual unmodified predecessor and owner, never a lookalike or another scope", async () => {
    const previous = await loadTodos(sessionId);
    await expect(saveTodos(sessionId, [record], undefined, [...previous], owner)).rejects.toThrow("predecessor");
    await expect(saveTodos("other-session", [record], undefined, previous, owner)).rejects.toThrow("predecessor");
    await expect(saveTodos(sessionId, [record], undefined, previous)).rejects.toThrow("owner");
    previous.push(record);
    await expect(saveTodos(sessionId, [record], undefined, previous, owner)).rejects.toThrow("predecessor");
    expect(nativeStore.writes).toBe(0);
  });

  it("uses the acknowledged revision for the next publication and explicitly persists deletion", async () => {
    const before = await loadTodos(sessionId);
    const accepted = [record];
    await saveTodos(sessionId, accepted, undefined, before, owner);
    const candidate: Todo[] = [{ ...record, status: "completed" }];
    await saveTodos(sessionId, candidate, undefined, accepted, owner);
    expect(nativeStore.writes).toBe(2);
    expect(await loadTodos(sessionId)).toEqual(candidate);
    await deleteTodos(sessionId);
    expect(nativeStore.writes).toBe(3);
    expect(await loadTodos(sessionId)).toEqual([]);
  });

  it("binds a mission-scoped write to the captured execution generation", async () => {
    const mission = "11111111-1111-4111-8111-111111111111";
    const previous = await loadTodos(sessionId, mission);
    await expect(saveTodos(sessionId, [record], mission, previous, owner)).rejects.toThrow("owner");
    await saveTodos(sessionId, [record], mission, previous, { ...owner, executionGeneration: 3 });
    expect(invoke).toHaveBeenLastCalledWith("conversation_source_set", {
      key: `mission-todos:${sessionId}:${mission}`,
      value: [record],
      expected: { revision: 0, ...owner, executionGeneration: 3 },
    });
  });

  it("fails a deletion when the durable native flush failed and preserves the disk snapshot", async () => {
    await write(sessionId, [record]);
    nativeStore.failWrite = true;
    await expect(deleteTodos(sessionId)).rejects.toThrow("native persistence failure");
    expect(await loadTodos(sessionId)).toEqual([record]);
  });

  it.each(["save", "delete"] as const)(
    "does not leak a failed %s into a later unrelated session save",
    async (operation) => {
      await write(sessionId, [record]);
      nativeStore.failWrite = true;
      const candidate: Todo[] = [{ ...record, status: "completed" }];
      await expect(operation === "save" ? write(sessionId, candidate) : deleteTodos(sessionId))
        .rejects.toThrow("native persistence failure");
      nativeStore.failWrite = false;
      expect(await loadTodos(sessionId)).toEqual([record]);
      await write("other-session", [record]);
      expect(await loadTodos(sessionId)).toEqual([record]);
      expect(await loadTodos("other-session")).toEqual([record]);
    },
  );

  it("does not commit a rejected first creation through a different session", async () => {
    nativeStore.failWrite = true;
    await expect(write(sessionId, [record])).rejects.toThrow("native persistence failure");
    nativeStore.failWrite = false;
    await write("other-session", [record]);
    expect(await loadTodos(sessionId)).toEqual([]);
    expect(await loadTodos("other-session")).toEqual([record]);
  });

  it("does not acknowledge or expose a tentative publication to a concurrent load", async () => {
    await write(sessionId, [record]);
    let release = () => {};
    nativeStore.pendingWrite = new Promise<void>((resolve) => { release = resolve; });
    const candidate: Todo[] = [{ ...record, status: "completed" }];
    let acknowledged = false;
    const saving = write(sessionId, candidate).then(() => { acknowledged = true; });
    let observed = false;
    let loading: Promise<Todo[]> | undefined;
    try {
      await vi.waitFor(() => expect(nativeStore.writes).toBe(2));
      loading = loadTodos(sessionId).then((value) => { observed = true; return value; });
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(acknowledged).toBe(false);
      expect(observed).toBe(false);
      expect(nativeStore.durable.get(`todos:${sessionId}`)?.todos).toEqual([record]);
    } finally {
      release();
      await saving;
      await loading;
    }
    expect(await loading).toEqual(candidate);
  });

  it("rejects corrupted persisted mission requirements without erasing original bytes", async () => {
    const key = `todos:${sessionId}`;
    for (const forged of [
      { ...record, status: "approved-by-model" },
      { ...record, id: "" },
      { ...record, nativeChecks: [{ id: "forgery", sessionId: "another-session", status: "passed" }] },
    ]) {
      nativeStore.durable.set(key, { revision: 1, todos: [forged] });
      await expect(loadTodos(sessionId)).rejects.toThrow("todo-ledger-corrupt");
      expect(nativeStore.durable.get(key)?.todos).toEqual([forged]);
    }
    await expect(saveTodos(sessionId, [
      { ...record, nativeChecks: [{ id: "forgery", sessionId: "another-session" } as never] },
    ])).rejects.toThrow("todo-ledger-invalid");
  });

  it("never advances caller authority on an unacknowledged replacement or failed reconciliation", async () => {
    const base = await loadTodos(sessionId);
    const candidate = [record];
    nativeStore.failAfterReplace = true;
    await expect(saveTodos(sessionId, candidate, undefined, base, owner)).rejects.toThrow("post-replace");
    nativeStore.failAfterReplace = false;
    nativeStore.unavailable = true;
    await expect(loadTodos(sessionId)).rejects.toThrow("reconciliation unavailable");
    await expect(loadTodos("other-session")).rejects.toThrow("reconciliation unavailable");
    nativeStore.unavailable = false;
    await expect(saveTodos(sessionId, candidate, undefined, candidate, owner)).rejects.toThrow("predecessor");
    await expect(saveTodos(sessionId, candidate, undefined, base, owner)).rejects.toThrow("todo_ledger_stale");
    const recovered = await loadTodos(sessionId);
    expect(recovered).toEqual(candidate);
    await saveTodos(sessionId, candidate, undefined, recovered, owner);
  });
});
