import { LazyStore } from "@tauri-apps/plugin-store";

export type TodoStatus =
  | "pending"
  | "in_progress"
  | "blocked"
  | "completed"
  | "cancelled"
  | "interrupted"
  | "failed";

/** Native shell receipts live with their owning accepted Todo, not a second goal store. */
export type NativeTodoCheck = {
  id: string;
  purpose: string;
  command: string;
  sessionId: string;
  missionId?: string;
  executionGeneration?: number;
  workspaceId: string;
  runStartedAt: number;
  userTurnCount: number;
  startedAt: number;
  finishedAt: number;
  exitCode: number | null;
  status:
    | "passed"
    | "failed"
    | "timed-out"
    | "blocked"
    | "not-started"
    | "permission-denied"
    | "cancelled";
  beforeRevision: string | null;
  afterRevision: string | null;
  qualification: string;
  reason?: string;
};

export type Todo = {
  id: string;
  title: string;
  description?: string;
  status: TodoStatus;
  /** Explicit plan identity, NOT inferred from matching text. */
  supersedesIds?: string[];
  /** Recorded only by the native shell tool after its execution returns. */
  nativeChecks?: NativeTodoCheck[];
  /** Historical status, not an allowed `todo_write` input. */
  superseded?: boolean;
};

/** Preserve unrelated obligations; only explicit replacement identities can retire one. */
export function reconcileTodos(
  previous: readonly Todo[],
  incoming: readonly Todo[],
): Todo[] {
  const replaced = new Set(incoming.flatMap((t) => t.supersedesIds ?? []));
  for (const id of replaced) {
    if (!previous.some((t) => t.id === id) || incoming.some((t) => t.id === id))
      throw new Error(
        "supersession must reference an existing, omitted Todo identity",
      );
  }
  const oldById = new Map(previous.map((t) => [t.id, t]));
  const next: Todo[] = incoming.map((t) => {
    const old = oldById.get(t.id);
    if (old?.superseded)
      throw new Error("historical superseded Todo cannot be reactivated");
    if (old && (old.title !== t.title || old.description !== t.description))
      throw new Error(
        "a changed obligation needs a new id and explicit supersedesIds; stable ids cannot silently change requirements",
      );
    if (old && t.supersedesIds !== undefined &&
      JSON.stringify(t.supersedesIds) !== JSON.stringify(old.supersedesIds ?? []))
      throw new Error("a stable Todo cannot rewrite or remove its recorded supersession lineage");
    return {
      ...t,
      ...(old?.supersedesIds?.length ? { supersedesIds: old.supersedesIds } : {}),
      ...(old?.title === t.title &&
      old.description === t.description &&
      old.nativeChecks
        ? { nativeChecks: old.nativeChecks }
        : {}),
    };
  });
  for (const old of previous) {
    if (incoming.some((t) => t.id === old.id)) continue;
    next.push(replaced.has(old.id) ? { ...old, superseded: true } : { ...old });
  }
  const validation = validateTodos(next);
  if (validation) throw new Error(validation);
  return next;
}

export type TodoTerminalState =
  | "completed"
  | "cancelled"
  | "interrupted"
  | "failed";

const STORE_PATH = "terax-ai-todos.json";
const todosKey = (sessionId: string, missionId?: string) =>
  missionId ? `mission-todos:${sessionId}:${missionId}` : `todos:${sessionId}`;

// All accepted mission publications already await explicit save(). A delayed
// plugin autosave could instead commit a tentative or rejected cache mutation.
const store = new LazyStore(STORE_PATH, { defaults: {}, autoSave: false });
let storeOperations: Promise<void> = Promise.resolve();
let cacheUncertain = false;

function withTodoStore<T>(operation: () => Promise<T>): Promise<T> {
  // The higher-level writer serializes mission reconciliation; this boundary
  // also protects direct native-store reads from observing tentative cache data.
  const result = storeOperations.then(() => {
    if (cacheUncertain)
      throw new Error("todo-store-cache-uncertain: native cache restoration failed");
    return operation();
  });
  storeOperations = result.then(() => undefined, () => undefined);
  return result;
}

async function commitTodoValue(key: string, value: Todo[] | undefined): Promise<void> {
  const previous = await store.get<unknown>(key);
  try {
    if (value === undefined) await store.delete(key);
    else await store.set(key, value);
    await store.save();
  } catch (error) {
    // The native plugin's cache is shared across every session. A rejected
    // mutation must not leak into a later successful whole-file save.
    try {
      if (previous === undefined) await store.delete(key);
      else await store.set(key, previous);
    } catch {
      // No subsequent read or write may trust a cache we could not restore.
      cacheUncertain = true;
      throw new Error("todo-store-cache-uncertain: native cache restoration failed");
    }
    throw error;
  }
}

export async function loadTodos(sessionId: string, missionId?: string): Promise<Todo[]> {
  return withTodoStore(async () => {
    const value = await store.get<unknown>(todosKey(sessionId, missionId));
    if (value === null || value === undefined) return [];
    if (!validStoredTodos(value, sessionId, missionId))
      throw new Error("todo-ledger-corrupt: persisted mission obligations require review");
    return value;
  });
}

export async function saveTodos(
  sessionId: string,
  todos: Todo[],
  missionId?: string,
): Promise<void> {
  if (!validStoredTodos(todos, sessionId, missionId))
    throw new Error("todo-ledger-invalid: refusing a corrupt mission snapshot");
  await withTodoStore(() => commitTodoValue(todosKey(sessionId, missionId), todos));
}

export async function deleteTodos(sessionId: string, missionId?: string): Promise<void> {
  // Deletion is a durable mission-state transition too. Without save(), an
  // app restart can restore a plan that the UI already told the user was gone.
  await withTodoStore(() => commitTodoValue(todosKey(sessionId, missionId), undefined));
}

export function newTodoId(): string {
  return `t-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
}

/**
 * Validate a candidate todo list:
 *  - At most one item with status `in_progress` (anti-drift invariant).
 *  - Titles must be non-empty.
 * Returns null on valid, otherwise an error string.
 */
export function validateTodos(todos: Todo[]): string | null {
  if (todos.length > 16 || JSON.stringify(todos).length > 8192)
    return "keep the plan within 16 items and 8192 serialized characters";
  const ids = new Set<string>();
  let inProgress = 0;
  for (const t of todos) {
    if (!t.id || t.id.length > 128 || ids.has(t.id))
      return "todo identities must be bounded and unique";
    ids.add(t.id);
    if (
      !t.title.trim() ||
      t.title.length > 160 ||
      (t.description?.length ?? 0) > 512
    )
      return "todo titles and descriptions must be non-empty and bounded";
    if (t.status === "in_progress" && !t.superseded) inProgress++;
    if ((t.supersedesIds?.length ?? 0) > 8 || (t.nativeChecks?.length ?? 0) > 4)
      return "Todo provenance exceeds bounded retention";
  }
  if (inProgress > 1)
    return `only one todo may be in_progress at a time (got ${inProgress})`;
  return null;
}

/** Durable source is untrusted until its shape and owning session's native
 * verification receipts are checked. Corrupt records cannot be interpreted as
 * an empty requirement ledger or silently replaced by the next model plan. */
export function validStoredTodos(value: unknown, sessionId: string, missionId?: string): value is Todo[] {
  const statuses: readonly string[] = [
    "pending", "in_progress", "blocked", "completed", "cancelled", "interrupted", "failed",
  ];
  const checkStatuses: readonly string[] = [
    "passed", "failed", "timed-out", "blocked", "not-started", "permission-denied", "cancelled",
  ];
  if (typeof sessionId !== "string" || !sessionId || !Array.isArray(value) || value.length > 16)
    return false;
  try {
    if (value.some((todo: unknown) => {
      if (!todo || typeof todo !== "object" || Array.isArray(todo)) return true;
      const item = todo as Record<string, unknown>;
      return typeof item.id !== "string" || typeof item.title !== "string" ||
        !statuses.includes(item.status as string) ||
        (item.description !== undefined && typeof item.description !== "string") ||
        (item.superseded !== undefined && typeof item.superseded !== "boolean") ||
        (item.supersedesIds !== undefined &&
          (!Array.isArray(item.supersedesIds) || item.supersedesIds.length > 8 ||
          new Set(item.supersedesIds).size !== item.supersedesIds.length ||
          item.supersedesIds.some((id: unknown) =>
            typeof id !== "string" || !id || id.length > 128 || id === item.id))) ||
        (item.nativeChecks !== undefined &&
          (!Array.isArray(item.nativeChecks) || item.nativeChecks.length > 4 ||
          item.nativeChecks.some((check: unknown) => {
            if (!check || typeof check !== "object" || Array.isArray(check)) return true;
            const receipt = check as Record<string, unknown>;
            return receipt.sessionId !== sessionId ||
              receipt.missionId !== missionId ||
              (missionId !== undefined && (typeof receipt.executionGeneration !== "number" ||
                !Number.isSafeInteger(receipt.executionGeneration) || receipt.executionGeneration < 1)) ||
              !checkStatuses.includes(receipt.status as string) ||
              ["id", "purpose", "command", "workspaceId", "qualification"].some(key =>
                typeof receipt[key] !== "string" || !(receipt[key] as string)) ||
              ["runStartedAt", "userTurnCount", "startedAt", "finishedAt"].some(key =>
                typeof receipt[key] !== "number" || !Number.isSafeInteger(receipt[key]) ||
                (receipt[key] as number) < 0) ||
              (receipt.finishedAt as number) < (receipt.startedAt as number) ||
              (receipt.exitCode !== null &&
                (typeof receipt.exitCode !== "number" || !Number.isSafeInteger(receipt.exitCode))) ||
              ["beforeRevision", "afterRevision"].some(key =>
                receipt[key] !== null && typeof receipt[key] !== "string") ||
              (receipt.reason !== undefined && typeof receipt.reason !== "string");
          })));
    })) return false;
    return validateTodos(value as Todo[]) === null;
  } catch {
    return false;
  }
}

export function terminalizeTodos(
  todos: readonly Todo[],
  _status: TodoTerminalState,
): Todo[] {
  // A run failure, cancellation or restart is not an obligation failure. Keep the
  // last accepted plan intact; the run's own durable state carries the stop cause.
  return todos.map((todo) => ({ ...todo }));
}
