import { create } from "zustand";
import {
  collectPeerTaskContentIds,
  compactPeerTasks,
  loadPeerTasks,
  savePeerTasks,
  type PeerTask,
  type PeerTaskChangeSet,
  type PeerTaskError,
  type PeerTaskResult,
} from "../lib/peerTasks";
import {
  applyPeerTaskCancellationTargets,
  type PeerTaskCancellationTarget,
} from "../lib/peerTaskCancellation";
import {
  reconcilePeerTaskDependencies,
} from "../lib/peerTaskDependencies";
import { reconcilePersistedAttachmentContent } from "../lib/sessions";
import type { SessionMeta } from "../lib/sessions";
import { native } from "../lib/native";
import { recoverPeerTasks } from "../lib/restartRecovery";
import { reconcilePeerCommunication } from "@/modules/ai/lib/peerCommunication";
import { taskArchiveEligible } from "@/modules/ai/lib/taskArchive";

type PeerTaskStore = {
  hydrated: boolean;
  recoveryReady: boolean;
  recoveryError: string | null;
  tasks: PeerTask[];
  retryingTaskIds: string[];
  managingTaskIds: string[];
  setArchived: (ids: readonly string[], archived: boolean) => Promise<void>;
  updateCommunication: (
    update: (tasks: PeerTask[]) => PeerTask[],
  ) => Promise<void>;
  hydrate: (context: {
    sessions: readonly SessionMeta[];
    isAgentConfigured: (agentId: string) => boolean;
    isModelConfigured: (modelId: string) => boolean;
  }) => Promise<void>;
  add: (task: PeerTask) => void;
  claim: (id: string) => PeerTask | null;
  setWorktree: (
    id: string,
    worktree: { checkoutRoot: string; baseSha: string },
  ) => void;
  clearWorktree: (id: string) => void;
  setChangeSet: (id: string, changeSet: PeerTaskChangeSet) => void;
  markChangeSetApplied: (id: string) => void;
  setChangeSetApplyError: (id: string, message: string) => void;
  complete: (id: string, result: PeerTaskResult) => Promise<void>;
  fail: (id: string, error: PeerTaskError, preRunFailure?: true) => void;
  cancel: (
    targets: readonly PeerTaskCancellationTarget[],
  ) => PeerTaskCancellationTarget[];
};

let pendingPersistence: Promise<void> = Promise.resolve();
// Completed results are not observable until their own native CAS is
// acknowledged. Concurrent unrelated writes still need that same staged
// result in their successor snapshots, rather than a stale running record.
const pendingCompletions = new Map<string, { before: PeerTask; completed: PeerTask }>();

export function isPeerTaskCompletionPending(id: string): boolean {
  return pendingCompletions.has(id);
}

function guardPendingCompletions(tasks: readonly PeerTask[]): void {
  for (const [id, pending] of pendingCompletions) {
    if (tasks.find(task => task.id === id) !== pending.before)
      throw new Error("peer_completion_pending");
  }
}

function guardPendingCompletion(id: string): void {
  if (isPeerTaskCompletionPending(id)) throw new Error("peer_completion_pending");
}

export async function flushPeerTasks(): Promise<void> {
  let observed: Promise<void>;
  do {
    observed = pendingPersistence;
    await observed;
  } while (observed !== pendingPersistence);
  if (!usePeerTaskStore.getState().recoveryReady)
    throw new Error("Peer task persistence requires recovery.");
}

function persist(tasks: PeerTask[]): Promise<void> {
  guardPendingCompletions(tasks);
  const snapshot = pendingCompletions.size === 0 ? tasks : reconciled(
    tasks.map(task => pendingCompletions.get(task.id)?.completed ?? task),
    true,
  );
  pendingPersistence = savePeerTasks(snapshot);
  void pendingPersistence.catch((error) =>
    usePeerTaskStore.setState({
      recoveryReady: false,
      recoveryError: String(error),
    }),
  );
  return pendingPersistence;
}

function bounded(tasks: PeerTask[]): PeerTask[] {
  return compactPeerTasks(tasks);
}

function reconciled(tasks: PeerTask[], includePending = false): PeerTask[] {
  return bounded(
    reconcilePeerCommunication(reconcilePeerTaskDependencies(tasks)).map(task =>
      includePending ? task : pendingCompletions.get(task.id)?.before ?? task),
  );
}

export const usePeerTaskStore = create<PeerTaskStore>((set, get) => ({
  hydrated: false,
  recoveryReady: false,
  recoveryError: null,
  tasks: [],
  retryingTaskIds: [],
  managingTaskIds: [],
  setArchived: async (ids, archived) => {
    const state = get();
    if (!state.recoveryReady) throw new Error("Task recovery must finish before changing visibility.");
    ids.forEach(guardPendingCompletion);
    const selected = state.tasks.filter(t => ids.includes(t.id));
    if (selected.length !== new Set(ids).size || (archived && selected.some(t =>
      !taskArchiveEligible(t, state.tasks, [...state.managingTaskIds, ...state.retryingTaskIds]),
    ))) throw new Error("Active tasks, clarification, dependencies and in-progress actions must remain visible.");
    const now = Date.now();
    const tasks = state.tasks.map(t => ids.includes(t.id) ? { ...t, archivedAt: archived ? t.archivedAt ?? now : undefined } : t);
    persist(tasks);
    set({ tasks });
    try {
      await flushPeerTasks();
    } catch (error) {
      set(current => ({ tasks: current.tasks.map(t => {
        const prepared = tasks.find(p => p.id === t.id);
        const previous = selected.find(p => p.id === t.id);
        return previous && t.archivedAt === prepared?.archivedAt ? { ...t, archivedAt: previous.archivedAt } : t;
      }) }));
      throw error;
    }
  },
  updateCommunication: async (update) => {
    if (!get().recoveryReady)
      throw new Error("Peer task recovery is not ready.");
    const updated = update(get().tasks);
    guardPendingCompletions(updated);
    const tasks = reconciled(updated);
    persist(tasks);
    set({ tasks });
    await flushPeerTasks();
  },
  hydrate: async (context) => {
    if (get().hydrated) return;
    let recoveredWithoutStorage: PeerTask[] | null = null;
    try {
      const loaded = await loadPeerTasks();
      const now = Date.now();
      const baseContext = {
        sessions: context.sessions,
        contentIssues: [],
        worktrees: [],
        isAgentConfigured: context.isAgentConfigured,
        isModelConfigured: context.isModelConfigured,
        now,
      } as const;
      recoveredWithoutStorage = bounded(recoverPeerTasks(loaded, baseContext));
      const content = await reconcilePersistedAttachmentContent(
        collectPeerTaskContentIds(recoveredWithoutStorage),
      );
      const worktrees = await Promise.all(
        recoveredWithoutStorage.flatMap((task) => {
          if (!task.worktree) return [];
          return [
            native
              .gitAgentWorktreeInspect(
                task.id,
                task.worktree.checkoutRoot,
                task.worktree.baseSha,
              )
              .then((inspection) => ({ taskId: task.id, ...inspection }))
              .catch(() => ({
                taskId: task.id,
                state: "invalid" as const,
                message: "Clack could not validate the preserved worktree.",
              })),
          ];
        }),
      );
      const cleanup = await native
        .gitAgentWorktreeCleanup(
          recoveredWithoutStorage.map((task) => task.id),
        )
        .catch((error) => {
          console.warn(
            "[clack] Could not reconcile orphaned agent worktrees:",
            error,
          );
          return null;
        });
      if (cleanup && cleanup.preservedCount > 0) {
        console.warn(
          `[clack] Preserved ${cleanup.preservedCount} orphaned agent worktree(s) because they may contain recoverable changes.`,
        );
      }
      const recovered = bounded(
        recoverPeerTasks(recoveredWithoutStorage, {
          ...baseContext,
          contentIssues: content.issues,
          worktrees,
        }),
      );
      // Hydration is read-only when recovery has nothing to reconcile. The
      // native ledger increments its revision for each commit; an unconditional
      // save here advanced revision even for an empty task list on every launch.
      // Keep the existing native CAS for genuine interrupted-task recovery.
      if (JSON.stringify(recovered) !== JSON.stringify(loaded))
        await savePeerTasks(recovered);
      set({
        tasks: recovered,
        hydrated: true,
        recoveryReady: true,
        recoveryError: null,
      });
    } catch {
      if (recoveredWithoutStorage) {
        await savePeerTasks(recoveredWithoutStorage).catch(() => undefined);
      }
      set({
        tasks: recoveredWithoutStorage ?? [],
        hydrated: true,
        recoveryReady: false,
        recoveryError:
          "Queued agent work is paused because Clack could not validate saved recovery state.",
      });
    }
  },
  add: (task) => {
    const tasks = reconciled([task, ...get().tasks]);
    persist(tasks);
    set({ tasks });
  },
  claim: (id) => {
    const task = get().tasks.find((item) => item.id === id);
    if (task?.status !== "queued") return null;
    const now = Date.now();
    const claimed = {
      ...task,
      status: "running" as const,
      startedAt: now,
      updatedAt: now,
    };
    const tasks = get().tasks.map((item) => (item.id === id ? claimed : item));
    persist(tasks);
    set({ tasks });
    return claimed;
  },
  setWorktree: (id, worktree) => {
    guardPendingCompletion(id);
    const tasks = get().tasks.map((task) =>
      task.id === id ? { ...task, worktree, updatedAt: Date.now() } : task,
    );
    persist(tasks);
    set({ tasks });
  },
  clearWorktree: (id) => {
    guardPendingCompletion(id);
    const tasks = get().tasks.map((task) =>
      task.id === id
        ? { ...task, worktree: undefined, updatedAt: Date.now() }
        : task,
    );
    persist(tasks);
    set({ tasks });
  },
  setChangeSet: (id, changeSet) => {
    guardPendingCompletion(id);
    const tasks = get().tasks.map((task) =>
      task.id === id
        ? { ...task, changeSet, worktree: undefined, updatedAt: Date.now() }
        : task,
    );
    persist(tasks);
    set({ tasks });
  },
  markChangeSetApplied: (id) => {
    guardPendingCompletion(id);
    const tasks = get().tasks.map((task) =>
      task.id === id && task.changeSet
        ? {
            ...task,
            changeSet: {
              ...task.changeSet,
              appliedAt: Date.now(),
              applyError: undefined,
            },
            updatedAt: Date.now(),
          }
        : task,
    );
    persist(tasks);
    set({ tasks });
  },
  setChangeSetApplyError: (id, message) => {
    guardPendingCompletion(id);
    const tasks = get().tasks.map((task) =>
      task.id === id && task.changeSet
        ? {
            ...task,
            changeSet: { ...task.changeSet, applyError: message },
            updatedAt: Date.now(),
          }
        : task,
    );
    persist(tasks);
    set({ tasks });
  },
  complete: async (id, result) => {
    if (!get().recoveryReady) throw new Error("Peer task recovery is not ready.");
    guardPendingCompletion(id);
    const before = get().tasks.find(item => item.id === id);
    if (before?.status !== "running") throw new Error("peer_completion_stale");
    const now = Date.now();
    const completed: PeerTask = { ...before, status: "completed", result: structuredClone(result),
      error: undefined, endedAt: now, updatedAt: now };
    pendingCompletions.set(id, { before, completed });
    try {
      await persist(get().tasks);
      if (get().tasks.find(task => task.id === id) !== before)
        throw new Error("peer_completion_stale_after_acknowledgement");
      pendingCompletions.delete(id);
      // Merge the acknowledged result, not a stale whole-ledger candidate.
      set(state => ({ tasks: reconciled(state.tasks.map(task => task.id === id ? completed : task)) }));
    } catch (error) {
      set({ recoveryReady: false, recoveryError: String(error) });
      throw error;
    } finally {
      pendingCompletions.delete(id);
    }
  },
  fail: (id, error, preRunFailure) => {
    if (isPeerTaskCompletionPending(id)) return;
    const now = Date.now();
    const tasks = reconciled(
      get().tasks.map((item) =>
        item.id === id &&
        (item.status === "waiting" ||
          item.status === "queued" ||
          item.status === "running")
          ? {
              ...item,
              status: "failed" as const,
              preRunFailure,
              error,
              endedAt: now,
              updatedAt: now,
            }
          : item,
      ),
    );
    persist(tasks);
    set({ tasks });
  },
  cancel: (targetsToCancel) => {
    // Completion is already ordered for native commit. Do not
    // overwrite it or stop a settled execution; unrelated targets can still
    // be cancelled immediately, with acknowledgement ordered after it.
    const remaining = targetsToCancel.filter(target => !isPeerTaskCompletionPending(target.taskId));
    const eligible = remaining.map(target => target.cancellation.cancelledDescendantCount === undefined ? target : {
      ...target, cancellation: { ...target.cancellation, cancelledDescendantCount: remaining.filter(item => item.taskId !== target.taskId).length },
    });
    if (eligible.length === 0) return [];
    const cancelled = applyPeerTaskCancellationTargets(
      get().tasks,
      eligible,
    );
    const tasks = reconciled(cancelled.tasks);
    persist(tasks);
    set({ tasks });
    return cancelled.transitions;
  },
}));
