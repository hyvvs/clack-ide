import {
  type NativeTodoCheck,
  deleteTodos as persistDelete,
  loadTodos as persistLoad,
  saveTodos as persistSave,
  reconcileTodos,
  type Todo,
  type TodoWriteOwner,
} from "@/modules/ai/lib/todos";
import { create } from "zustand";

type TodosState = {
  bySession: Record<string, Todo[]>;
  missionBySession: Record<string, string | undefined>;
  hydrated: Set<string>;
  hydrate: (sessionId: string) => Promise<void>;
  restoreMissionScopes: (scopes: Record<string, string | undefined>) => void;
  setTodos: (sessionId: string, todos: Todo[]) => void;
  reconcilePlan: (sessionId: string, todos: Todo[], ownerCurrent?: () => boolean, missionId?: string, owner?: TodoWriteOwner) => Promise<string | null>;
  recordNativeCheck: (
    sessionId: string,
    todoId: string,
    receipt: NativeTodoCheck,
    ownerCurrent: () => boolean,
    agentId?: string,
  ) => Promise<boolean>;
  prepareMission: (sessionId: string, missionId: string, ownerCurrent: () => boolean) => Promise<void>;
  clearSession: (sessionId: string, missionIds?: string[]) => Promise<void>;
};

// Serialize local reconciliation and its acknowledgement. The native file
// owner independently enforces durable CAS across renderers.
let durableWriter: Promise<void> = Promise.resolve();
const persistenceFailures = new Map<string, unknown>();

export async function flushTodoPersistence(): Promise<void> {
  // Operations can be queued while a pending save is settling. Drain to a
  // stable writer boundary instead of trusting an earlier queue snapshot.
  let observed: Promise<void>;
  do {
    observed = durableWriter;
    await observed;
  } while (observed !== durableWriter);
  if (persistenceFailures.size)
    throw new Error("todo-persistence-failed: an accepted mission state was not durably written");
}

function enqueuePersistence<T>(
  sessionId: string,
  operation: () => Promise<T>,
): Promise<T> {
  const committed = durableWriter.then(operation);
  // The work queue remains live after an error, but the error is retained for
  // the existing Agent recovery preflight and never becomes a false success.
  // An actually completed later write of the full current state clears it.
  const settled = committed.then(
    (result) => {
      // Validation/owner-stale responses do not write a replacement snapshot.
      // They may NOT clear an earlier failure just by completing a promise.
      if (result === null || result === undefined)
        persistenceFailures.delete(sessionId);
    },
    (error) => { persistenceFailures.set(sessionId, error); },
  );
  durableWriter = settled;
  return committed;
}

function queuePersistence(sessionId: string, operation: () => Promise<void>): Promise<void> {
  // Legacy synchronous view changes cannot await this promise; their failures
  // stay observable to flushTodoPersistence, not lost from mission preflight.
  return enqueuePersistence(sessionId, operation).catch(() => undefined);
}

export const useTodosStore = create<TodosState>((set, get) => ({
  bySession: {},
  missionBySession: {},
  hydrated: new Set(),

  restoreMissionScopes(scopes) {
    set((state) => {
      const bySession = { ...state.bySession };
      const hydrated = new Set(state.hydrated);
      for (const id of Object.keys(scopes)) {
        if (state.missionBySession[id] === scopes[id]) continue;
        delete bySession[id];
        hydrated.delete(id);
      }
      return { bySession, hydrated, missionBySession: scopes };
    });
  },

  async hydrate(sessionId) {
    const missionId = get().missionBySession[sessionId];
    if (get().hydrated.has(sessionId)) return;
    await durableWriter;
    const todos = missionId ? await persistLoad(sessionId, missionId) : await persistLoad(sessionId);
    set((state) => {
      if (state.missionBySession[sessionId] !== missionId || state.hydrated.has(sessionId)) return state;
      const nextHydrated = new Set(state.hydrated);
      nextHydrated.add(sessionId);
      return {
        bySession: { ...state.bySession, [sessionId]: todos },
        hydrated: nextHydrated,
      };
    });
  },

  setTodos(sessionId, todos) {
    const missionId = get().missionBySession[sessionId];
    const previous = get().bySession[sessionId];
    set((state) => {
      const nextHydrated = new Set(state.hydrated);
      nextHydrated.add(sessionId);
      return {
        bySession: { ...state.bySession, [sessionId]: todos },
        hydrated: nextHydrated,
      };
    });
    // Historical synchronous fixture/view API has no native execution grant.
    // It cannot authorize a production Todo replacement.
    void queuePersistence(sessionId, () => persistSave(sessionId, todos, missionId, previous));
  },
  async reconcilePlan(sessionId, todos, ownerCurrent = () => true, expectedMission, owner) {
    if (!ownerCurrent()) return "todo-run-owner-stale";
    const missionId = get().missionBySession[sessionId];
    if (missionId !== expectedMission) return "todo-mission-owner-stale";
    const currentScope = () => ownerCurrent() && get().missionBySession[sessionId] === missionId;
    try {
      if (!get().hydrated.has(sessionId)) await get().hydrate(sessionId);
      // The tool may acknowledge a mission requirement only after the actual
      // existing native Todo store has completed its save. Serialize the entire
      // read/reconcile/save/publish transaction with all other Todo mutations.
      return await enqueuePersistence(sessionId, async () => {
        if (!currentScope()) return "todo-run-owner-stale";
        const previous = get().bySession[sessionId];
        let next: Todo[];
        try {
          next = reconcileTodos(previous ?? [], todos);
        } catch (error) {
          return String(error);
        }
        await persistSave(sessionId, next, missionId, previous, owner);
        if (!currentScope() || get().bySession[sessionId] !== previous)
          return "todo-run-owner-stale";
        set((state) => {
          if (state.bySession[sessionId] !== previous) return state;
          const nextHydrated = new Set(state.hydrated);
          nextHydrated.add(sessionId);
          return {
            bySession: { ...state.bySession, [sessionId]: next },
            hydrated: nextHydrated,
          };
        });
        return null;
      });
    } catch {
      return "todo-durable-commit-failed: requirement was not acknowledged";
    }
  },
  async recordNativeCheck(sessionId, todoId, receipt, ownerCurrent, agentId) {
    const missionId = get().missionBySession[sessionId];
    const currentScope = () => ownerCurrent() && get().missionBySession[sessionId] === missionId;
    try {
      const error = await enqueuePersistence(sessionId, async () => {
        const current = get().bySession[sessionId];
        if (
          !currentScope() ||
          !current ||
          receipt.sessionId !== sessionId ||
          receipt.missionId !== missionId ||
          !current.some((t) => t.id === todoId && !t.superseded)
        )
          return "todo-check-owner-or-requirement-stale";
        const next = current.map((t) =>
          t.id === todoId
            ? { ...t, nativeChecks: [...(t.nativeChecks ?? []).slice(-3), receipt] }
            : t,
        );
        if (JSON.stringify(next).length > 8192)
          return "todo-check-retention-bound";
        // A receipt ID is evidence of a committed observation, not an intent
        // to save one. Keep it invisible until the shared writer has saved it.
        await persistSave(sessionId, next, missionId, current, agentId ? {
          runStartedAt: receipt.runStartedAt,
          executionGeneration: receipt.executionGeneration,
          agentId,
          workspaceId: receipt.workspaceId,
        } : undefined);
        if (!currentScope() || get().bySession[sessionId] !== current)
          return "todo-check-owner-or-requirement-stale";
        set((state) => ({
          bySession: { ...state.bySession, [sessionId]: next },
        }));
        return null;
      });
      return error === null;
    } catch {
      // The writer retains persistence failures for recovery preflight.
      // Do not turn a receipt failure into a claim about command execution.
      return false;
    }
  },

  async prepareMission(sessionId, missionId, ownerCurrent) {
    // New objectives select a different existing-store key. Never erase the
    // prior accepted ledger; follow-ups reload precisely their own scope.
    await durableWriter;
    if (!ownerCurrent()) throw new Error("Mission owner changed before preparation.");
    const todos = await persistLoad(sessionId, missionId);
    if (!ownerCurrent()) throw new Error("Mission owner changed during preparation.");
    set((state) => ({
      bySession: { ...state.bySession, [sessionId]: todos },
      missionBySession: { ...state.missionBySession, [sessionId]: missionId },
      hydrated: new Set(state.hydrated).add(sessionId),
    }));
  },

  async clearSession(sessionId, missionIds = []) {
    set((state) => {
      const next = { ...state.bySession };
      delete next[sessionId];
      const scopes = { ...state.missionBySession };
      delete scopes[sessionId];
      const nextHydrated = new Set(state.hydrated);
      nextHydrated.delete(sessionId);
      return { bySession: next, missionBySession: scopes, hydrated: nextHydrated };
    });
    await queuePersistence(sessionId, async () => {
      for (const missionId of new Set(missionIds)) await persistDelete(sessionId, missionId);
      await persistDelete(sessionId);
    });
  },
}));

export function getTodos(sessionId: string | null): Todo[] {
  if (!sessionId) return [];
  return useTodosStore.getState().bySession[sessionId] ?? [];
}
