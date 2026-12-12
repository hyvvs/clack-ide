import {
  type NativeTodoCheck,
  deleteTodos as persistDelete,
  loadTodos as persistLoad,
  saveTodos as persistSave,
  reconcileTodos,
  type Todo,
  type TodoTerminalState,
  terminalizeTodos,
} from "@/modules/ai/lib/todos";
import { create } from "zustand";

type TodosState = {
  bySession: Record<string, Todo[]>;
  hydrated: Set<string>;
  hydrate: (sessionId: string) => Promise<void>;
  setTodos: (sessionId: string, todos: Todo[]) => void;
  reconcilePlan: (sessionId: string, todos: Todo[], ownerCurrent?: () => boolean) => Promise<string | null>;
  recordNativeCheck: (
    sessionId: string,
    todoId: string,
    receipt: NativeTodoCheck,
    ownerCurrent: () => boolean,
  ) => Promise<boolean>;
  prepareRun: (sessionId: string) => void;
  finalizeRun: (sessionId: string, state: TodoTerminalState) => void;
  clearSession: (sessionId: string) => Promise<void>;
};

const persistQueues = new Map<string, Promise<void>>();
// Every mission shares one underlying LazyStore file. Per-session queues alone
// can interleave store.set/delete/save across sessions and publish a stale
// whole-file snapshot. One writer chain serializes that existing native store.
let durableWriter: Promise<void> = Promise.resolve();
const persistenceFailures = new Map<string, unknown>();

export async function flushTodoPersistence(): Promise<void> {
  await Promise.all([...persistQueues.values()]);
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
  persistQueues.set(sessionId, settled);
  durableWriter = settled;
  void settled.finally(() => {
    if (persistQueues.get(sessionId) === settled) persistQueues.delete(sessionId);
  });
  return committed;
}

function queuePersistence(sessionId: string, operation: () => Promise<void>): Promise<void> {
  // Legacy synchronous view changes cannot await this promise; their failures
  // stay observable to flushTodoPersistence, not lost from mission preflight.
  return enqueuePersistence(sessionId, operation).catch(() => undefined);
}

export const useTodosStore = create<TodosState>((set, get) => ({
  bySession: {},
  hydrated: new Set(),

  async hydrate(sessionId) {
    if (get().hydrated.has(sessionId)) return;
    await durableWriter;
    const todos = await persistLoad(sessionId);
    set((state) => {
      if (state.hydrated.has(sessionId)) return state;
      const nextHydrated = new Set(state.hydrated);
      nextHydrated.add(sessionId);
      return {
        bySession: { ...state.bySession, [sessionId]: todos },
        hydrated: nextHydrated,
      };
    });
  },

  setTodos(sessionId, todos) {
    set((state) => {
      const nextHydrated = new Set(state.hydrated);
      nextHydrated.add(sessionId);
      return {
        bySession: { ...state.bySession, [sessionId]: todos },
        hydrated: nextHydrated,
      };
    });
    void queuePersistence(sessionId, () => persistSave(sessionId, todos));
  },
  async reconcilePlan(sessionId, todos, ownerCurrent = () => true) {
    if (!ownerCurrent()) return "todo-run-owner-stale";
    try {
      if (!get().hydrated.has(sessionId)) await get().hydrate(sessionId);
      // The tool may acknowledge a mission requirement only after the actual
      // existing native Todo store has completed its save. Serialize the entire
      // read/reconcile/save/publish transaction with all other Todo mutations.
      return await enqueuePersistence(sessionId, async () => {
        if (!ownerCurrent()) return "todo-run-owner-stale";
        const previous = get().bySession[sessionId];
        let next: Todo[];
        try {
          next = reconcileTodos(previous ?? [], todos);
        } catch (error) {
          return String(error);
        }
        await persistSave(sessionId, next);
        if (!ownerCurrent() || get().bySession[sessionId] !== previous)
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
  async recordNativeCheck(sessionId, todoId, receipt, ownerCurrent) {
    try {
      const error = await enqueuePersistence(sessionId, async () => {
        const current = get().bySession[sessionId];
        if (
          !ownerCurrent() ||
          !current ||
          receipt.sessionId !== sessionId ||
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
        await persistSave(sessionId, next);
        if (!ownerCurrent() || get().bySession[sessionId] !== current)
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

  prepareRun(sessionId) {
    set((state) => {
      const nextHydrated = new Set(state.hydrated);
      nextHydrated.add(sessionId);
      return {
        bySession: { ...state.bySession, [sessionId]: [] },
        hydrated: nextHydrated,
      };
    });
    void queuePersistence(sessionId, () => persistDelete(sessionId));
  },

  finalizeRun(sessionId, terminalState) {
    const current = get().bySession[sessionId] ?? [];
    const finalized = terminalizeTodos(current, terminalState);
    set((state) => {
      const nextHydrated = new Set(state.hydrated);
      nextHydrated.add(sessionId);
      return {
        bySession: { ...state.bySession, [sessionId]: finalized },
        hydrated: nextHydrated,
      };
    });
    void queuePersistence(sessionId, async () => {
      await persistSave(sessionId, finalized);
    });
  },

  async clearSession(sessionId) {
    set((state) => {
      const next = { ...state.bySession };
      delete next[sessionId];
      const nextHydrated = new Set(state.hydrated);
      nextHydrated.delete(sessionId);
      return { bySession: next, hydrated: nextHydrated };
    });
    await queuePersistence(sessionId, () => persistDelete(sessionId));
  },
}));

export function getTodos(sessionId: string | null): Todo[] {
  if (!sessionId) return [];
  return useTodosStore.getState().bySession[sessionId] ?? [];
}
