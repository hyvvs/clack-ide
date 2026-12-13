import { beforeEach, describe, expect, it, vi } from "vitest";

const persistence = vi.hoisted(() => ({
  disk: new Map<string, unknown>(),
  pending: null as Promise<void> | null,
  fail: false,
  writes: 0,
}));

vi.mock("./todos", async (original) => ({
  ...(await original<typeof import("./todos")>()),
  loadTodos: vi.fn(async (id: string, mission?: string) => structuredClone(persistence.disk.get(mission ? `${id}:${mission}` : id) ?? [])),
  saveTodos: vi.fn(async (id: string, value: unknown, mission?: string) => {
    persistence.writes++;
    await persistence.pending;
    if (persistence.fail) throw new Error("injected disk publication failure");
    persistence.disk.set(mission ? `${id}:${mission}` : id, structuredClone(value));
  }),
  deleteTodos: vi.fn(async (id: string, mission?: string) => {
    persistence.disk.delete(mission ? `${id}:${mission}` : id);
  }),
}));

import { buildTodoTools } from "@/modules/ai/tools/todo";
import type { ToolContext } from "@/modules/ai/tools/context";
import { flushTodoPersistence, useTodosStore } from "@/modules/ai/store/todoStore";
import { reconcileTodos, validStoredTodos, type Todo } from "./todos";

const sessionId = "durable-mission";
const plan = (id: string): Todo => ({ id, title: `Implement ${id}`, status: "pending" });
const ctx = (owner: { run: number; session: string; workspace: string; agent: string }) => ({
  getSessionId: () => owner.session,
  getRunId: () => owner.run,
  getWorkspaceId: () => owner.workspace,
  getAgentId: () => owner.agent,
}) as ToolContext;
const request = (context: ToolContext, todos: Todo[]) =>
  (buildTodoTools(context).todo_write.execute as (input: unknown, options: unknown) => Promise<unknown>)(
    { todos }, { toolCallId: "durable-check", messages: [] },
  );

beforeEach(async () => {
  persistence.pending = null;
  persistence.fail = false;
  await flushTodoPersistence();
  persistence.disk.clear();
  persistence.writes = 0;
  useTodosStore.setState({ bySession: {}, missionBySession: {}, hydrated: new Set() });
});

describe("AR0/AR1 accepted Todo mission durability", () => {
  it("preserves prior obligations across a new objective and restores the exact mission after restart", async () => {
    const store = useTodosStore.getState();
    persistence.disk.set(sessionId, [plan("legacy")]);
    await store.prepareMission(sessionId, "mission-a", () => true);
    expect(await store.reconcilePlan(sessionId, [plan("first")], () => true, "mission-a")).toBeNull();
    await store.prepareMission(sessionId, "mission-a", () => true);
    expect(useTodosStore.getState().bySession[sessionId]).toEqual([plan("first")]);
    expect(await store.reconcilePlan(sessionId, [plan("follow-up")], () => true, "mission-a")).toBeNull();
    const accepted = [plan("follow-up"), plan("first")];
    await store.prepareMission(sessionId, "mission-b", () => true);
    expect(useTodosStore.getState().bySession[sessionId]).toEqual([]);
    expect(await store.reconcilePlan(sessionId, [plan("foreign")], () => true, "mission-a"))
      .toBe("todo-mission-owner-stale");
    expect(await store.reconcilePlan(sessionId, [plan("second")], () => true, "mission-b")).toBeNull();
    expect(persistence.disk.get(`${sessionId}:mission-a`)).toEqual(accepted);
    expect(persistence.disk.get(sessionId)).toEqual([plan("legacy")]);
    useTodosStore.setState({ bySession: {}, missionBySession: {}, hydrated: new Set() });
    store.restoreMissionScopes({ [sessionId]: "mission-b" });
    await store.hydrate(sessionId);
    expect(useTodosStore.getState().bySession[sessionId]).toEqual([plan("second")]);
    expect(persistence.disk.get(`${sessionId}:mission-a`)).toEqual(accepted);
  });

  it("acknowledges a plan only after the existing persistent store has committed it", async () => {
    const owner = { run: 44, session: sessionId, workspace: "local:/a", agent: "builtin:coder" };
    let publish = () => {};
    persistence.pending = new Promise<void>((resolve) => { publish = resolve; });
    let settled = false;
    const saving = request(ctx(owner), [plan("task-a")]).then((value) => { settled = true; return value; });
    await vi.waitFor(() => expect(persistence.writes).toBe(1));
    expect(settled).toBe(false);
    expect(persistence.disk.has(sessionId)).toBe(false);
    expect(useTodosStore.getState().bySession[sessionId] ?? []).toEqual([]);
    publish();
    expect(await saving).toMatchObject({ ok: true, count: 1 });
    expect(persistence.disk.get(sessionId)).toEqual([plan("task-a")]);
    useTodosStore.setState({ bySession: {}, hydrated: new Set() });
    await useTodosStore.getState().hydrate(sessionId);
    expect(useTodosStore.getState().bySession[sessionId]).toEqual([plan("task-a")]);
  });

  it("rejects a failed durable write without claiming completion or replacing the accepted plan", async () => {
    const owner = { run: 44, session: sessionId, workspace: "local:/a", agent: "builtin:coder" };
    persistence.disk.set(sessionId, [plan("accepted")]);
    persistence.fail = true;
    const result = await request(ctx(owner), [plan("new")]);
    expect(result).toHaveProperty("error");
    expect(useTodosStore.getState().bySession[sessionId]).toEqual([plan("accepted")]);
    expect(persistence.disk.get(sessionId)).toEqual([plan("accepted")]);
    await expect(flushTodoPersistence()).rejects.toThrow();
    expect(await request(ctx(owner), [{ ...plan("accepted"), title: "Changed without new identity" }])).toHaveProperty("error");
    // A validation rejection was not a disk write and cannot launder the
    // preceding failed publication into a successful recovery preflight.
    await expect(flushTodoPersistence()).rejects.toThrow();
    persistence.fail = false;
    expect(await request(ctx(owner), [plan("new")])).toMatchObject({ ok: true });
    await expect(flushTodoPersistence()).resolves.toBeUndefined();
    expect(persistence.disk.get(sessionId)).toEqual([plan("new"), plan("accepted")]);
  });

  it("preserves immutable correction/supersession lineage through future plan updates", () => {
    const previous = [plan("original")];
    const replacement = { ...plan("corrected"), supersedesIds: ["original"] };
    const accepted = reconcileTodos(previous, [replacement]);
    expect(accepted).toContainEqual({ ...plan("original"), superseded: true });
    expect(reconcileTodos(accepted, [plan("corrected")])).toContainEqual(replacement);
    expect(() => reconcileTodos(accepted, [{ ...replacement, supersedesIds: ["other"] }])).toThrow();
    expect(() => reconcileTodos(accepted, [{ ...plan("corrected"), supersedesIds: [] }])).toThrow();
  });

  it("does not reinterpret corrupt or foreign-session native receipt evidence as valid mission state", () => {
    const original = plan("original");
    const receipt = { id: "receipt", purpose: "Validate", command: "npm test",
      sessionId, workspaceId: "local:/a", runStartedAt: 44, userTurnCount: 2,
      startedAt: 1, finishedAt: 2, exitCode: 0, status: "passed" as const,
      beforeRevision: "hash-a", afterRevision: "hash-a", qualification: "native-source" };
    const valid = [{ ...original, nativeChecks: [receipt] }];
    expect(validStoredTodos(valid, sessionId)).toBe(true);
    const scoped = [{ ...original, nativeChecks: [{ ...receipt, missionId: "mission-a", executionGeneration: 1 }] }];
    expect(validStoredTodos(scoped, sessionId, "mission-a")).toBe(true);
    expect(validStoredTodos(scoped, sessionId, "mission-b")).toBe(false);
    expect(validStoredTodos(valid, sessionId, "mission-a")).toBe(false);
    for (const candidate of [
      { ...original, status: "verified-and-complete" },
      { ...original, supersedesIds: ["other", "other"] },
      { ...original, nativeChecks: [{ ...receipt, sessionId: "foreign" }] },
      { ...original, nativeChecks: [{ ...receipt, status: "not-an-actual-native-verdict" }] },
      { ...original, nativeChecks: [{ ...receipt, finishedAt: 0 }] },
    ]) expect(validStoredTodos([candidate], sessionId)).toBe(false);
    expect(validStoredTodos([original, original], sessionId)).toBe(false);
    expect(validStoredTodos({ result: "completed" }, sessionId)).toBe(false);
  });

  it("serializes overlapping plan changes and never drops omitted accepted requirements", async () => {
    const owner = { run: 44, session: sessionId, workspace: "local:/a", agent: "builtin:coder" };
    let publish = () => {};
    persistence.pending = new Promise<void>((resolve) => { publish = resolve; });
    const a = request(ctx(owner), [plan("first")]);
    await vi.waitFor(() => expect(persistence.writes).toBe(1));
    const b = request(ctx(owner), [plan("second")]);
    expect(persistence.writes).toBe(1);
    publish();
    expect(await a).toMatchObject({ ok: true });
    expect(await b).toMatchObject({ ok: true });
    expect(persistence.writes).toBe(2);
    expect(persistence.disk.get(sessionId)).toEqual([plan("second"), plan("first")]);
  });

  it("serializes writes across distinct sessions sharing the same native store file", async () => {
    const firstOwner = { run: 44, session: sessionId, workspace: "local:/a", agent: "builtin:coder" };
    const secondOwner = { ...firstOwner, session: "another-mission" };
    let publish = () => {};
    persistence.pending = new Promise<void>((resolve) => { publish = resolve; });
    const first = request(ctx(firstOwner), [plan("first")]);
    await vi.waitFor(() => expect(persistence.writes).toBe(1));
    const second = request(ctx(secondOwner), [plan("second")]);
    await Promise.resolve();
    expect(persistence.writes).toBe(1);
    publish();
    expect(await first).toMatchObject({ ok: true });
    expect(await second).toMatchObject({ ok: true });
    expect(persistence.disk.get(sessionId)).toEqual([plan("first")]);
    expect(persistence.disk.get("another-mission")).toEqual([plan("second")]);
  });

  it("rejects a stale session, agent, workspace or logical run after a pending durable write", async () => {
    for (const field of ["session", "agent", "workspace", "run"] as const) {
      await flushTodoPersistence();
      persistence.disk.clear();
      persistence.writes = 0;
      useTodosStore.setState({ bySession: {}, hydrated: new Set() });
      const owner = { run: 44, session: sessionId, workspace: "local:/a", agent: "builtin:coder" };
      let publish = () => {};
      persistence.pending = new Promise<void>((resolve) => { publish = resolve; });
      const saving = request(ctx(owner), [plan("candidate")]);
      await vi.waitFor(() => expect(persistence.writes).toBe(1));
      if (field === "run") owner.run = 45;
      else owner[field] = field === "session" ? "another-session" : field === "agent" ? "builtin:reviewer" : "local:/elsewhere";
      publish();
      expect(await saving, field).toHaveProperty("error");
      expect(useTodosStore.getState().bySession[sessionId] ?? [], field).toEqual([]);
    }
  });
});
