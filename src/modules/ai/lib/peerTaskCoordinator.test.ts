import type { Chat, UIMessage } from "@ai-sdk/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@/modules/ai/lib/peerHandoffRuntime", () => ({ preparePeerTaskHandoff: vi.fn().mockResolvedValue(null) }));
vi.mock("@/modules/ai/lib/customToolExecution", () => ({ executionHistory: vi.fn().mockResolvedValue([]) }));

vi.mock("../store/chatRuntime", () => ({
  sendMessageToSession: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("./attachmentStore", async (importOriginal) => {
  const original = await importOriginal<typeof import("./attachmentStore")>();
  return {
    ...original,
    loadAttachmentContent: vi.fn(),
    storeAttachmentContent: vi.fn(async (bytes: Uint8Array) => ({
      id: "b".repeat(64),
      contentHash: "b".repeat(64),
      byteSize: bytes.byteLength,
    })),
  };
});

vi.mock("./peerTasks", async (importOriginal) => {
  const original = await importOriginal<typeof import("./peerTasks")>();
  return {
    ...original,
    loadPeerTasks: vi.fn().mockResolvedValue([]),
    savePeerTasks: vi.fn().mockResolvedValue(undefined),
  };
});

vi.mock("./sessions", async (importOriginal) => {
  const original = await importOriginal<typeof import("./sessions")>();
  return {
    ...original,
    saveSessionsList: vi.fn().mockResolvedValue(undefined),
    saveMessages: vi.fn().mockResolvedValue(undefined),
  };
});

vi.mock("./todos", async (importOriginal) => {
  const original = await importOriginal<typeof import("./todos")>();
  return {
    ...original,
    saveTodos: vi.fn().mockResolvedValue(undefined),
    deleteTodos: vi.fn().mockResolvedValue(undefined),
  };
});

import {
  applyPeerTaskChangeSet,
  cancelPeerTask,
  dispatchPeerTask,
  requestPeerTask,
} from "./peerTaskCoordinator";
import {
  PEER_TASK_MAX_ACTIVE,
  PEER_TASK_MAX_HOPS,
  PEER_TASK_MAX_PER_ROOT,
  PEER_TASK_MAX_STORED,
  PEER_TASK_SCHEMA_VERSION,
  recoverInterruptedPeerTasks,
  savePeerTasks,
  type PeerTask,
  type PeerTaskArtifact,
} from "./peerTasks";
import { chats, useChatStore } from "../store/chatStore";
import { sendMessageToSession } from "../store/chatRuntime";
import { usePeerTaskStore } from "../store/peerTaskStore";
import { native } from "./native";
import { clearWorkspaceWriteLeasesForTests } from "./workspaceWriteLease";
import type { AttachmentMessageReference } from "./attachmentMessages";
import { beginInference, sessionInference } from "@/modules/ai/lib/inferenceLifecycle";
import { selectDispatchablePeerTaskIds, recoverPeerTaskLedger } from "@/modules/ai/lib/peerTaskDependencies";
import { retryTaskWithoutEffects } from "@/modules/ai/lib/taskResultActions";
import { normalizePeerTask } from "@/modules/ai/lib/peerTasks";
import { executionHistory } from "@/modules/ai/lib/customToolExecution";
import { loadAttachmentContent } from "@/modules/ai/lib/attachmentStore";
import { createRunBudget } from "@/modules/ai/lib/runBudget";
import { admitPeerExecutionFixture, completePeerExecutionFixture } from "@/test/peerExecutionFixture";

const SOURCE = "chat-source";
const TARGET = "chat-target";

beforeEach(() => {
  vi.mocked(savePeerTasks).mockReset().mockResolvedValue(undefined);
  vi.mocked(executionHistory).mockResolvedValue([]);
  vi.spyOn(native, "gitStatus").mockResolvedValue({ repoRoot: "C:/workspace", branch: "main", upstream: null, ahead: 0, behind: 0, isDetached: false, truncated: false, changedFiles: [] });
  vi.mocked(sendMessageToSession).mockClear();
  vi.mocked(sendMessageToSession).mockImplementation(async (id, message, options) => {
    await admitPeerExecutionFixture(id, message, options);
    completePeerExecutionFixture(id, "Independent review result");
  });
  chats.clear();
  chats.set(TARGET, {
    messages: [
      {
        id: "answer",
        role: "assistant",
        parts: [{ type: "text", text: "Independent review result" }],
      },
    ],
  } as unknown as Chat<UIMessage>);
  usePeerTaskStore.setState({
    hydrated: true,
    recoveryReady: true,
    recoveryError: null,
    tasks: [],
    retryingTaskIds: [],
    managingTaskIds: [],
  });
  useChatStore.setState({
    activeSessionId: SOURCE,
    sessionsHydrated: true,
    live: { ...useChatStore.getState().live, getWorkspaceRoot: () => "C:/workspace" },
    sessions: [
      session(SOURCE, "agent-a", "model-a"),
      session(TARGET, "agent-b", "model-b"),
    ],
  });
});

afterEach(() => {
  vi.restoreAllMocks();
  clearWorkspaceWriteLeasesForTests();
  chats.clear();
  usePeerTaskStore.setState({
    hydrated: false,
    recoveryReady: false,
    recoveryError: null,
    tasks: [],
  });
  useChatStore.setState({
    activeSessionId: null,
    sessionsHydrated: false,
    sessions: [],
  });
});

describe("peer task coordination", () => {
  it("does not accept an unrelated replacement run's assistant answer as the delegated result", async () => {
    const pending = task({ id: "replaced-worker" });
    usePeerTaskStore.setState({ tasks: [pending] });
    vi.mocked(sendMessageToSession).mockImplementationOnce(async (id, message, options) => {
      await admitPeerExecutionFixture(id, message, options);
      useChatStore.setState(state => ({ sessions: state.sessions.map(session => session.id === TARGET ? {
        ...session, run: { state: "completed", startedAt: 20, peerTaskId: "unrelated-task",
          missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 2 },
      } : session) }));
      const chat = chats.get(TARGET)!;
      chat.messages = [{ id: "unrelated-answer", role: "assistant", parts: [{ type: "text", text: "Unrelated success" }] }];
    });
    await dispatchPeerTask(pending.id);
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === pending.id)).toMatchObject({ status: "failed" });
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === pending.id)?.result).toBeUndefined();
  });
  it("rejects a recovered target generation even when its task and logical run are unchanged", async () => {
    const pending = task({ id: "recovered-worker" });
    usePeerTaskStore.setState({ tasks: [pending] });
    vi.mocked(sendMessageToSession).mockImplementationOnce(async (id, message, options) => {
      const admitted = await admitPeerExecutionFixture(id, message, options);
      completePeerExecutionFixture(id, "Result from another generation");
      useChatStore.setState(state => ({ sessions: state.sessions.map(session => session.id === TARGET && session.run ? {
        ...session, run: { ...session.run, executionGeneration: admitted.executionGeneration! + 1, recoveryAttempts: 1 },
      } : session) }));
    });
    await dispatchPeerTask(pending.id);
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === pending.id)).toMatchObject({ status: "failed", targetExecution: { executionGeneration: 1 } });
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === pending.id)?.result).toBeUndefined();
  });
  it("binds a queued delegation to the actual requesting mission execution", async () => {
    const execution = { missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 2, startedAt: 10 };
    useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === SOURCE
      ? { ...item, run: { state: "running", ...execution } }
      : { ...item, run: { state: "running", startedAt: 11 } }) }));
    const result = await requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET,
      kind: "delegate", prompt: "Preserve the accepted source identity.", requirementIds: ["verify"] });
    expect(result.ok).toBe(true);
    if (!result.ok) throw new Error(result.message);
    expect(result.task.sourceExecution).toEqual(execution);
    expect(result.task.sourceParentTaskId).toBeNull();
    expect(result.task).toMatchObject({ requirementIds: ["verify"] });
    expect(vi.mocked(savePeerTasks)).toHaveBeenLastCalledWith(expect.arrayContaining([
      expect.objectContaining({ id: result.task.id, sourceExecution: execution, requirementIds: ["verify"] }),
    ]));
  });

  it("rejects a delegation if recovery replaces its source generation during preparation", async () => {
    const execution = { missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 1, startedAt: 10 };
    useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === SOURCE
      ? { ...item, run: { state: "running", ...execution } }
      : { ...item, run: { state: "running", startedAt: 11 } }) }));
    const requested = requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET,
      kind: "delegate", prompt: "Do not borrow a newer execution." });
    useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === SOURCE
      ? { ...item, run: { state: "running", ...execution, executionGeneration: 2 } } : item) }));
    expect(await requested).toMatchObject({ ok: false, code: "peer_request_stale" });
    expect(savePeerTasks).not.toHaveBeenCalled();
  });
  it("refuses requirement links without an active source execution or with duplicate IDs", async () => {
    const request = { sourceSessionId: SOURCE, targetSessionId: TARGET, kind: "delegate" as const, prompt: "Link explicitly", requirementIds: ["verify"] };
    expect(await requestPeerTask(request)).toMatchObject({ ok: false, code: "peer_requirement_links_invalid" });
    const execution = { missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 1, startedAt: 10 };
    useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === SOURCE ? { ...item, run: { state: "running", ...execution } } : item) }));
    expect(await requestPeerTask({ ...request, requirementIds: ["verify", "verify"] })).toMatchObject({ ok: false, code: "peer_requirement_links_invalid" });
    expect(savePeerTasks).not.toHaveBeenCalled();
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });
  it("rejects nested delegation from a replacement generation of its parent task", async () => {
    const execution = { missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 1, startedAt: 10 };
    const parent = task({ id: "parent", rootTaskId: "parent", targetSessionId: SOURCE, targetAgentId: "agent-a", targetModelId: "model-a", status: "running", targetExecution: execution });
    usePeerTaskStore.setState({ tasks: [parent] });
    useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === SOURCE
      ? { ...item, run: { state: "running", ...execution, executionGeneration: 2, peerTaskId: parent.id } }
      : item) }));
    expect(await requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET, kind: "delegate", prompt: "Do not borrow a replaced parent.", awaitCompletion: false })).toMatchObject({ ok: false, code: "peer_request_stale" });
    expect(savePeerTasks).not.toHaveBeenCalled();
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });
  it("retains the requesting execution separately from an explicit review predecessor", async () => {
    const execution = { missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 1, startedAt: 10 };
    const parent = task({ id: "parent", rootTaskId: "parent", targetSessionId: SOURCE, targetAgentId: "agent-a", targetModelId: "model-a", status: "running", targetExecution: execution });
    const review = task({ id: "review", rootTaskId: "review", status: "completed" });
    usePeerTaskStore.setState({ tasks: [parent, review] });
    useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === SOURCE
      ? { ...item, run: { state: "running", ...execution, peerTaskId: parent.id } }
      : { ...item, run: { state: "running", startedAt: 11 } }) }));
    const result = await requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET, kind: "review", prompt: "Check the prior review.", followUpTo: review.id, awaitCompletion: false });
    expect(result).toMatchObject({ ok: true, task: { sourceExecution: execution, sourceParentTaskId: parent.id, parentTaskId: review.id, rootTaskId: review.id } });
    expect(savePeerTasks).toHaveBeenLastCalledWith(expect.arrayContaining([expect.objectContaining({ sourceParentTaskId: parent.id, parentTaskId: review.id })]));
  });
  it.each(["soft-limit", "hard-limit"] as const)("does not publish a Completed result when a worker stops at %s with unfinished work", async phase => {
    const pending = task({ id: "unfinished-worker" });
    usePeerTaskStore.setState({ tasks: [pending] });
    vi.mocked(sendMessageToSession).mockImplementationOnce(async (id, message, options) => {
      const admitted = await admitPeerExecutionFixture(id, message, options);
      useChatStore.setState(state => ({ sessions: state.sessions.map(session => session.id === TARGET ? {
        ...session, run: { ...admitted, budget: { ...createRunBudget("full-access"), phase, stopReason: "unfinished-work", lastFinishReason: "stop" } },
      } : session) }));
    });
    await dispatchPeerTask(pending.id);
    const result = usePeerTaskStore.getState().tasks.find(t => t.id === pending.id);
    expect(result?.status).toBe("failed");
    expect(result?.result).toBeUndefined();
    expect(result?.error?.message).toContain("unfinished required work");
  });
  it.each(["completed", "failed", "cancelled", "interrupted"] as const)("idle %s source uses its current Agent/model and does not inherit an old task chain", async state => {
    const old = task({ id: "old-source", sourceSessionId: TARGET, targetSessionId: SOURCE, status: "completed", hopCount: PEER_TASK_MAX_HOPS });
    usePeerTaskStore.setState({ tasks: [old] });
    useChatStore.setState(current => ({ sessions: current.sessions.map(item => item.id === SOURCE ? { ...item, run: { state, startedAt: 1, peerTaskId: old.id, agentId: "previous-agent", modelId: "previous-model" } } : item) }));
    const response = await requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET, prompt: "Start independent work using the current selections", kind: "question", awaitCompletion: false });
    expect(response.ok).toBe(true);
    if (response.ok) expect(response.task).toMatchObject({ sourceAgentId: "agent-a", sourceModelId: "model-a", parentTaskId: null, hopCount: 0, rootTaskId: response.task.id });
  });
  it("dependency-ready tasks retain global limits while waiting for native admission", async () => {
    const completed = task({ id: "prerequisite", status: "completed" });
    const ready = task({ id: "ready", dependsOn: [completed.id] });
    usePeerTaskStore.setState({ tasks: [completed, ready] });
    let finish!: () => void;
    const waiting = new Promise<void>((resolve) => { finish = resolve; });
    vi.mocked(sendMessageToSession).mockImplementationOnce(async (id, message, options) => {
      await admitPeerExecutionFixture(id, message, options);
      const attempt = beginInference({ sessionId: TARGET, runId: "peer-run", label: "AI Server", isCurrent: () => true }, () => {});
      attempt.update("queued");
      await waiting;
      attempt.update("completed");
      attempt.settle();
      completePeerExecutionFixture(id, "Independent review result");
    });
    const dispatch = dispatchPeerTask(ready.id);
    await vi.waitFor(() => expect(sessionInference(TARGET)?.phase).toBe("queued"));
    expect(usePeerTaskStore.getState().tasks.find((t) => t.id === ready.id)?.status).toBe("running");
    const otherRunning = Array.from({ length: 7 }, (_, i) => task({ id: `run-${i}`, targetSessionId: `target-${i}`, status: "running" }));
    const candidate = task({ id: "candidate", targetSessionId: "fresh" });
    expect(selectDispatchablePeerTaskIds([...usePeerTaskStore.getState().tasks, ...otherRunning, candidate], new Map())).toEqual([]);
    finish();
    await dispatch;
    expect(usePeerTaskStore.getState().tasks.find((t) => t.id === ready.id)?.status).toBe("completed");
    expect(selectDispatchablePeerTaskIds([...usePeerTaskStore.getState().tasks, ...otherRunning, candidate], new Map())).toEqual(["candidate"]);
  });
  it("cancelling a capacity-waiting PeerTask drains its attempt and never dispatches it again", async () => {
    const running = task({ id: "native-queued", status: "running" });
    usePeerTaskStore.setState({ tasks: [running] });
    chats.set(TARGET, { stop: vi.fn().mockResolvedValue(undefined), messages: [] } as unknown as Chat<UIMessage>);
    useChatStore.setState((state) => ({ sessions: state.sessions.map((s) => s.id === TARGET ? { ...s, run: { state: "running", startedAt: 1, peerTaskId: running.id } } : s) }));
    const abort = vi.fn();
    const attempt = beginInference({ sessionId: TARGET, runId: "peer-run", isCurrent: () => true }, abort);
    attempt.update("queued");
    const cancelling = cancelPeerTask(running.id);
    await vi.waitFor(() => expect(abort).toHaveBeenCalledOnce());
    expect(sessionInference(TARGET)?.phase).toBe("stopping");
    attempt.update("cancelled");
    attempt.settle();
    expect((await cancelling).ok).toBe(true);
    await dispatchPeerTask(running.id);
    expect(sendMessageToSession).not.toHaveBeenCalled();
    expect(sessionInference(TARGET)).toBeNull();
  });
  it("restart preserves durable eligible work, interrupts admitted logical runs and does not persist native slots", () => {
    const recovered = recoverPeerTaskLedger([
      task({ id: "running", status: "running" }),
      task({ id: "completed", status: "completed" }),
      task({ id: "eligible", status: "waiting", dependsOn: ["completed"], targetSessionId: "fresh" }),
    ], 99);
    expect(recovered.find((t) => t.id === "running")?.status).toBe("failed");
    expect(selectDispatchablePeerTaskIds(recovered, new Map())).toEqual(["eligible"]);
    expect(JSON.stringify(recovered)).not.toContain("admittedAt");
    expect(JSON.stringify(recovered)).not.toContain("capacity");
  });
  it("rejects new peer work until startup recovery is ready", async () => {
    usePeerTaskStore.setState({ recoveryReady: false });

    await expect(
      requestPeerTask({
        sourceSessionId: SOURCE,
        targetSessionId: TARGET,
        kind: "review",
        prompt: "Review after recovery.",
      }),
    ).resolves.toMatchObject({ ok: false, code: "peer_recovery_pending" });
    expect(usePeerTaskStore.getState().tasks).toEqual([]);
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });

  it("does not claim queued work before session and artifact recovery finish", async () => {
    const queued = task({ id: "queued-before-recovery", status: "queued" });
    usePeerTaskStore.setState({ recoveryReady: false, tasks: [queued] });

    await dispatchPeerTask(queued.id);

    expect(usePeerTaskStore.getState().tasks[0]?.status).toBe("queued");
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });

  it("runs a task under the target identity and records visible provenance", async () => {
    const result = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Review the parser changes.",
      attachmentReferences: [attachmentReference("src/parser.ts")],
    });

    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.task).toMatchObject({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      sourceAgentId: "agent-a",
      targetAgentId: "agent-b",
      targetModelId: "model-b",
      status: "completed",
      result: { summary: "Independent review result" },
    });
    expect(sendMessageToSession).toHaveBeenCalledWith(
      TARGET,
      expect.any(Object),
      expect.objectContaining({ peerTaskId: result.task.id }),
    );
    expect(useChatStore.getState().activeSessionId).toBe(SOURCE);
  });

  it("queues work for a busy target without mutating its active run", async () => {
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === TARGET
          ? { ...item, run: { state: "running", startedAt: 10 } }
          : item,
      ),
    }));

    const result = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "question",
      prompt: "Which invariant matters here?",
    });

    expect(result.ok && result.task.status).toBe("queued");
    expect(
      useChatStore.getState().sessions.find((item) => item.id === TARGET)?.run
        ?.startedAt,
    ).toBe(10);
  });

  it("acknowledges queued work only after its durable save", async () => {
    useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === TARGET ? { ...item, run: { state: "running", startedAt: 10 } } : item) }));
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    vi.mocked(savePeerTasks).mockImplementationOnce(() => gate);
    const pending = requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET, kind: "question", prompt: "Wait for durable acceptance." });
    try {
      await vi.waitFor(() => expect(savePeerTasks).toHaveBeenCalled());
      expect(await Promise.race([pending.then(() => true), new Promise(resolve => setTimeout(() => resolve(false), 0))])).toBe(false);
      expect(sendMessageToSession).not.toHaveBeenCalled();
    } finally { release(); await pending; }
    expect(await pending).toMatchObject({ ok: true, task: { status: "queued" } });
  });

  it("does not acknowledge queued work when the durable save fails", async () => {
    useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === TARGET ? { ...item, run: { state: "running", startedAt: 10 } } : item) }));
    vi.mocked(savePeerTasks).mockRejectedValueOnce(new Error("disk unavailable"));
    expect(await requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET, kind: "question", prompt: "Persist this task." })).toMatchObject({ ok: false, code: "peer_task_persistence_failed" });
    expect(usePeerTaskStore.getState().recoveryReady).toBe(false);
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });

  it("does not acknowledge a completed result after its durable save fails", async () => {
    vi.mocked(savePeerTasks).mockImplementation(async tasks => {
      if (tasks.some(item => item.status === "completed")) throw new Error("terminal save unavailable");
    });
    expect(await requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET, kind: "question", prompt: "Return independently verified work." })).toMatchObject({ ok: false, code: "peer_task_persistence_failed" });
    expect(sendMessageToSession).toHaveBeenCalledTimes(1);
    expect(usePeerTaskStore.getState().recoveryReady).toBe(false);
    expect(usePeerTaskStore.getState().tasks[0]).toMatchObject({ status: "running" });
    expect(usePeerTaskStore.getState().tasks[0]?.result).toBeUndefined();
  });

  it("does not expose completion or release its dependent tasks before the durable result acknowledgement", async () => {
    const root = task({ id: "parent", rootTaskId: "parent", status: "running" });
    const dependent = task({ id: "dependent", rootTaskId: root.id, parentTaskId: root.id, status: "waiting", dependsOn: [root.id] });
    usePeerTaskStore.setState({ tasks: [root, dependent] });
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    vi.mocked(savePeerTasks).mockImplementationOnce(() => gate);
    const completed = usePeerTaskStore.getState().complete(root.id, { summary: "Verified source", targetSessionId: root.targetSessionId, targetAgentId: root.targetAgentId, targetModelId: root.targetModelId, completedAt: 10, artifacts: [] });
    try {
      expect(usePeerTaskStore.getState().tasks.find(t => t.id === root.id)).toMatchObject({ status: "running" });
      expect(usePeerTaskStore.getState().tasks.find(t => t.id === root.id)?.result).toBeUndefined();
      expect(usePeerTaskStore.getState().tasks.find(t => t.id === dependent.id)?.status).toBe("waiting");
      expect(savePeerTasks).toHaveBeenLastCalledWith(expect.arrayContaining([expect.objectContaining({ id: root.id, status: "completed" }), expect.objectContaining({ id: dependent.id, status: "queued" })]));
    } finally { release(); await completed; }
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === root.id)).toMatchObject({ status: "completed", result: { summary: "Verified source" } });
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === dependent.id)?.status).toBe("queued");
  });
  it("preserves a staged completion in concurrent cancellation snapshots without exposing it early", async () => {
    const root = task({ id: "parent", rootTaskId: "parent", status: "running" });
    const dependent = task({ id: "dependent", rootTaskId: root.id, parentTaskId: root.id, status: "waiting", dependsOn: [root.id] });
    usePeerTaskStore.setState({ tasks: [root, dependent] });
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    vi.mocked(savePeerTasks).mockImplementation(() => gate);
    const completed = usePeerTaskStore.getState().complete(root.id, { summary: "Verified source", targetSessionId: root.targetSessionId, targetAgentId: root.targetAgentId, targetModelId: root.targetModelId, completedAt: 10, artifacts: [] });
    const cancelled = cancelPeerTask(root.id, { cascade: true });
    try {
      expect(usePeerTaskStore.getState().tasks.find(t => t.id === root.id)).toMatchObject({ status: "running" });
      expect(usePeerTaskStore.getState().tasks.find(t => t.id === dependent.id)?.status).toBe("cancelled");
      expect(savePeerTasks).toHaveBeenLastCalledWith(expect.arrayContaining([expect.objectContaining({ id: root.id, status: "completed", result: { summary: "Verified source", targetSessionId: root.targetSessionId, targetAgentId: root.targetAgentId, targetModelId: root.targetModelId, completedAt: 10, artifacts: [] } }), expect.objectContaining({ id: dependent.id, status: "cancelled" })]));
    } finally { release(); await Promise.all([completed, cancelled]); }
    expect(await cancelled).toMatchObject({ ok: true, cancelledTaskIds: [dependent.id], cancelledDescendantCount: 1 });
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === root.id)?.status).toBe("completed");
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === dependent.id)?.status).toBe("cancelled");
  });
  it("keeps independent pending completions invisible until their individual acknowledgements", async () => {
    const first = task({ id: "first", rootTaskId: "first", status: "running" });
    const second = task({ id: "second", rootTaskId: "second", status: "running" });
    usePeerTaskStore.setState({ tasks: [first, second] });
    let releaseFirst!: () => void;
    let releaseSecond!: () => void;
    vi.mocked(savePeerTasks).mockImplementationOnce(() => new Promise<void>(resolve => { releaseFirst = resolve; }))
      .mockImplementationOnce(() => new Promise<void>(resolve => { releaseSecond = resolve; }));
    const result = (t: PeerTask) => ({ summary: t.id, targetSessionId: t.targetSessionId, targetAgentId: t.targetAgentId, targetModelId: t.targetModelId, completedAt: 10, artifacts: [] });
    const a = usePeerTaskStore.getState().complete(first.id, result(first));
    const b = usePeerTaskStore.getState().complete(second.id, result(second));
    try {
      expect(usePeerTaskStore.getState().tasks.map(t => t.status)).toEqual(["running", "running"]);
      expect(savePeerTasks).toHaveBeenLastCalledWith(expect.arrayContaining([expect.objectContaining({ id: first.id, status: "completed" }), expect.objectContaining({ id: second.id, status: "completed" })]));
      releaseFirst(); await a;
      expect(usePeerTaskStore.getState().tasks.map(t => t.status)).toEqual(["completed", "running"]);
    } finally { releaseFirst(); releaseSecond(); await Promise.all([a, b]); }
    expect(usePeerTaskStore.getState().tasks.map(t => t.status)).toEqual(["completed", "completed"]);
  });
  it("keeps dependent work waiting when completion acknowledgement fails", async () => {
    const root = task({ id: "parent", rootTaskId: "parent", status: "running" });
    const dependent = task({ id: "dependent", rootTaskId: root.id, parentTaskId: root.id, status: "waiting", dependsOn: [root.id] });
    usePeerTaskStore.setState({ tasks: [root, dependent] });
    vi.mocked(savePeerTasks).mockRejectedValueOnce(new Error("completion commit uncertain"));
    await expect(usePeerTaskStore.getState().complete(root.id, { summary: "Unacknowledged result", targetSessionId: root.targetSessionId, targetAgentId: root.targetAgentId, targetModelId: root.targetModelId, completedAt: 10, artifacts: [] })).rejects.toThrow("completion commit uncertain");
    expect(usePeerTaskStore.getState().tasks).toEqual([root, dependent]);
    expect(usePeerTaskStore.getState().recoveryReady).toBe(false);
    await dispatchPeerTask(dependent.id);
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });

  it("rejects admission without evicting protected work when the ledger is full", async () => {
    const protectedTasks = Array.from({ length: PEER_TASK_MAX_STORED }, (_, index) => task({ id: `protected-${index}`, rootTaskId: `protected-${index}`, status: "completed", worktree: { checkoutRoot: `C:/cache/worktree-${index}`, baseSha: "c".repeat(40) } }));
    usePeerTaskStore.setState({ tasks: protectedTasks });
    expect(await requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET, kind: "question", prompt: "Do not evict durable work." })).toMatchObject({ ok: false, code: "peer_ledger_protected_capacity" });
    expect(usePeerTaskStore.getState().tasks).toEqual(protectedTasks);
    expect(savePeerTasks).not.toHaveBeenCalled();
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });

  it("waits for prerequisites, then dispatches through the existing target path", async () => {
    const root = task({
      id: "root",
      rootTaskId: "root",
      targetSessionId: SOURCE,
      status: "running",
    });
    const prerequisite = task({
      id: "investigation",
      rootTaskId: root.id,
      parentTaskId: root.id,
      targetSessionId: "investigator-chat",
      status: "running",
    });
    usePeerTaskStore.setState({ tasks: [prerequisite, root] });
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === SOURCE
          ? {
              ...item,
              run: { state: "running", startedAt: 1, peerTaskId: root.id },
            }
          : item,
      ),
    }));

    const requested = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Integrate the completed investigation.",
      dependsOn: [prerequisite.id],
      attachmentReferences: [attachmentReference("spec.md")],
    });

    expect(requested.ok).toBe(true);
    if (!requested.ok) return;
    expect(requested.task).toMatchObject({
      status: "waiting",
      rootTaskId: root.id,
      dependsOn: [prerequisite.id],
    });
    expect(requested.task.artifactRefs).toHaveLength(1);
    expect(sendMessageToSession).not.toHaveBeenCalled();

    await usePeerTaskStore.getState().complete(prerequisite.id, {
      summary: "Investigation complete.",
      targetSessionId: prerequisite.targetSessionId,
      targetAgentId: prerequisite.targetAgentId,
      targetModelId: prerequisite.targetModelId,
      completedAt: 10,
      artifacts: [],
    });
    expect(
      usePeerTaskStore
        .getState()
        .tasks.find((item) => item.id === requested.task.id),
    ).toMatchObject({
      status: "queued",
      dependenciesSatisfiedAt: expect.any(Number),
    });

    await dispatchPeerTask(requested.task.id);

    expect(sendMessageToSession).toHaveBeenCalledWith(
      TARGET,
      expect.objectContaining({ role: "user" }),
      expect.objectContaining({ peerTaskId: requested.task.id }),
    );
    expect(
      JSON.stringify(vi.mocked(sendMessageToSession).mock.calls),
    ).toContain(prerequisite.id);
  });

  it("delivers only relevant prerequisite aggregates without auto-attaching returned files", async () => {
    const root = task({
      id: "root",
      rootTaskId: "root",
      targetSessionId: SOURCE,
      status: "running",
    });
    const returnedArtifact = peerArtifact("review.md", "returned-review");
    const prerequisite = task({
      id: "prerequisite",
      rootTaskId: root.id,
      parentTaskId: root.id,
      targetSessionId: "reviewer-chat",
      status: "completed",
      result: {
        summary: "RELEVANT REVIEW RESULT",
        targetSessionId: "reviewer-chat",
        targetAgentId: "reviewer",
        targetModelId: "review-model",
        completedAt: 10,
        artifacts: [returnedArtifact],
      },
    });
    const unrelated = task({
      id: "unrelated",
      rootTaskId: root.id,
      parentTaskId: root.id,
      targetSessionId: "unrelated-chat",
      status: "completed",
      result: {
        summary: "UNRELATED PRIVATE RESULT",
        targetSessionId: "unrelated-chat",
        targetAgentId: "other",
        targetModelId: "other-model",
        completedAt: 11,
        artifacts: [],
      },
    });
    usePeerTaskStore.setState({ tasks: [unrelated, prerequisite, root] });
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === SOURCE
          ? {
              ...item,
              run: { state: "running", startedAt: 1, peerTaskId: root.id },
            }
          : item,
      ),
    }));

    const requested = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Integrate the relevant review.",
      dependsOn: [prerequisite.id],
    });

    expect(requested.ok).toBe(true);
    const sentMessage = vi.mocked(sendMessageToSession).mock.calls[0]?.[1];
    expect(sentMessage?.parts).toHaveLength(1);
    const sentText = JSON.stringify(sentMessage);
    expect(sentText).toContain("RELEVANT REVIEW RESULT");
    expect(sentText).toContain("review.md");
    expect(sentText).toContain(returnedArtifact.contentRef.id);
    expect(sentText).not.toContain("UNRELATED PRIVATE RESULT");
  });

  it("keeps explicitly selected artifacts on the established model-input path", async () => {
    const root = task({
      id: "root",
      rootTaskId: "root",
      targetSessionId: SOURCE,
      status: "running",
    });
    const prerequisite = task({
      id: "prerequisite",
      rootTaskId: root.id,
      parentTaskId: root.id,
      status: "completed",
      result: {
        summary: "Dependency result",
        targetSessionId: "reviewer-chat",
        targetAgentId: "reviewer",
        targetModelId: "review-model",
        completedAt: 10,
        artifacts: [peerArtifact("not-selected.png", "returned-image")],
      },
    });
    usePeerTaskStore.setState({ tasks: [prerequisite, root] });
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === SOURCE
          ? {
              ...item,
              run: { state: "running", startedAt: 1, peerTaskId: root.id },
            }
          : item,
      ),
    }));

    const requested = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Integrate with the selected specification.",
      dependsOn: [prerequisite.id],
      attachmentReferences: [attachmentReference("selected-spec.md")],
    });

    expect(requested.ok).toBe(true);
    const sentMessage = vi.mocked(sendMessageToSession).mock.calls[0]?.[1];
    expect(sentMessage?.parts).toHaveLength(2);
    expect(JSON.stringify(sentMessage?.parts?.[0])).toContain(
      "not-selected.png",
    );
    expect(JSON.stringify(sentMessage?.parts?.[1])).toContain(
      "selected-spec.md",
    );
    expect(JSON.stringify(sentMessage?.parts?.[1])).not.toContain(
      "not-selected.png",
    );
  });

  it("shares only the explicit prompt and artifact references", async () => {
    chats.set(SOURCE, {
      messages: [
        {
          id: "private-source-message",
          role: "user",
          parts: [{ type: "text", text: "UNRELATED SECRET TRANSCRIPT" }],
        },
      ],
    } as unknown as Chat<UIMessage>);

    const result = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "delegate",
      prompt: "Inspect the explicit file only.",
      attachmentReferences: [attachmentReference("src/explicit.ts")],
    });

    expect(result.ok).toBe(true);
    expect(JSON.stringify(usePeerTaskStore.getState().tasks)).not.toContain(
      "UNRELATED SECRET TRANSCRIPT",
    );
    expect(
      JSON.stringify(vi.mocked(sendMessageToSession).mock.calls),
    ).toContain("src/explicit.ts");
    expect(
      JSON.stringify(vi.mocked(sendMessageToSession).mock.calls),
    ).not.toContain("UNRELATED SECRET TRANSCRIPT");
  });

  it("delivers the original immutable reference after a queued source changes", async () => {
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === TARGET
          ? { ...item, run: { state: "running", startedAt: 10 } }
          : item,
      ),
    }));
    const reference = attachmentReference("src/queued.ts");
    const result = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Review the queued snapshot.",
      attachmentReferences: [reference],
    });
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    reference.contentId = "c".repeat(64);
    reference.contentHash = reference.contentId;
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === TARGET ? { ...item, run: undefined } : item,
      ),
    }));

    await dispatchPeerTask(result.task.id);

    const sent = JSON.stringify(vi.mocked(sendMessageToSession).mock.calls);
    expect(sent).toContain("a".repeat(64));
    expect(sent).not.toContain("c".repeat(64));
  });

  it.each([
    [
      "Stored attachment content is unavailable",
      "peer_artifact_content_missing",
    ],
      [
        "OpenAI Compatible returned 503 Service Unavailable. Controlled server unavailable",
        "peer_run_failed",
      ],
      [
        "Endpoint not found",
        "peer_run_failed",
      ],
    [
      "Stored attachment content failed integrity validation",
      "peer_artifact_integrity_failed",
    ],
    [
      "The selected model does not support image input",
      "peer_artifact_capability_blocked",
    ],
  ])("fails artifact delivery closed for %s", async (message, code) => {
    vi.mocked(sendMessageToSession).mockRejectedValueOnce(new Error(message));
    const result = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: `Failure case ${code}`,
      attachmentReferences: [attachmentReference("src/failure.ts")],
    });

    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.task).toMatchObject({
      status: "failed",
      error: { code },
    });
  });

  it("uses artifact hashes when detecting repeated peer work", async () => {
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === TARGET
          ? { ...item, run: { state: "running", startedAt: 10 } }
          : item,
      ),
    }));
    const first = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Compare this exact input.",
      attachmentReferences: [attachmentReference("one.ts", "a")],
    });
    const different = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Compare this exact input.",
      attachmentReferences: [attachmentReference("two.ts", "c")],
    });
    const repeated = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Compare this exact input.",
      attachmentReferences: [attachmentReference("one.ts", "a")],
    });

    expect(first.ok).toBe(true);
    expect(different.ok).toBe(true);
    expect(repeated).toMatchObject({ ok: false, code: "peer_task_repeated" });
  });

  it("rejects cross-workspace requests and repeated collaboration loops", async () => {
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === TARGET
          ? {
              ...item,
              profile: {
                agentId: item.profile?.agentId ?? "agent-b",
                modelId: item.profile?.modelId ?? "model-b",
                workspaceId: "local:c:/different",
                workspaceRoot: "C:/different",
              },
            }
          : item,
      ),
    }));
    const mismatch = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Review once.",
    });
    expect(mismatch).toMatchObject({
      ok: false,
      code: "peer_workspace_mismatch",
    });

    useChatStore.setState({
      sessions: [
        session(SOURCE, "agent-a", "model-a"),
        session(TARGET, "agent-b", "model-b"),
      ],
    });
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === TARGET
          ? { ...item, run: { state: "running", startedAt: 10 } }
          : item,
      ),
    }));
    await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Review once.",
    });
    const repeated = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "review",
      prompt: "Review once.",
    });
    expect(repeated).toMatchObject({ ok: false, code: "peer_task_repeated" });
  });

  it("enforces hop limits and cancels only a task-owned run", async () => {
    const root = task({
      id: "root",
      rootTaskId: "root",
      hopCount: PEER_TASK_MAX_HOPS,
    });
    usePeerTaskStore.setState({ tasks: [root] });
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === SOURCE
          ? {
              ...item,
              run: { state: "running", startedAt: 1, peerTaskId: root.id },
            }
          : item,
      ),
    }));
    const limited = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "question",
      prompt: "Delegate again.",
    });
    expect(limited).toMatchObject({ ok: false, code: "peer_hop_limit" });

    const stop = vi.fn().mockResolvedValue(undefined);
    const unrelatedStop = vi.fn().mockResolvedValue(undefined);
    chats.set(TARGET, { stop, messages: [] } as unknown as Chat<UIMessage>);
    chats.set("unrelated", {
      stop: unrelatedStop,
      messages: [],
    } as unknown as Chat<UIMessage>);
    const running = task({
      id: "running",
      status: "running",
      targetSessionId: TARGET,
    });
    usePeerTaskStore.setState({ tasks: [running] });
    useChatStore.setState((state) => ({
      sessions: [
        ...state.sessions.map((item) =>
          item.id === TARGET
            ? {
                ...item,
                run: {
                  state: "running" as const,
                  startedAt: 2,
                  peerTaskId: running.id,
                },
              }
            : item,
        ),
        {
          ...session("unrelated", "agent-c", "model-c"),
          run: { state: "running" as const, startedAt: 3 },
        },
      ],
    }));

    await cancelPeerTask(running.id);

    expect(stop).toHaveBeenCalledOnce();
    expect(unrelatedStop).not.toHaveBeenCalled();
    expect(
      useChatStore.getState().sessions.find((item) => item.id === "unrelated")
        ?.run?.state,
    ).toBe("running");
    expect(usePeerTaskStore.getState().tasks[0].status).toBe("cancelled");
  });

  it("cancels running descendants through their existing session stop paths", async () => {
    const childSessionId = "chat-child";
    const parentStop = vi.fn().mockResolvedValue(undefined);
    const childStop = vi.fn().mockResolvedValue(undefined);
    chats.set(TARGET, {
      stop: parentStop,
      messages: [],
    } as unknown as Chat<UIMessage>);
    chats.set(childSessionId, {
      stop: childStop,
      messages: [],
    } as unknown as Chat<UIMessage>);
    const root = task({
      id: "root",
      rootTaskId: "root",
      status: "running",
      targetSessionId: TARGET,
    });
    const child = task({
      id: "child",
      rootTaskId: root.id,
      parentTaskId: root.id,
      hopCount: 1,
      status: "running",
      targetSessionId: childSessionId,
    });
    usePeerTaskStore.setState({ tasks: [root, child] });
    useChatStore.setState((state) => ({
      sessions: [
        ...state.sessions.map((item) =>
          item.id === TARGET
            ? {
                ...item,
                run: {
                  state: "running" as const,
                  startedAt: 2,
                  peerTaskId: root.id,
                },
              }
            : item,
        ),
        {
          ...session(childSessionId, "agent-c", "model-c"),
          run: {
            state: "running" as const,
            startedAt: 3,
            peerTaskId: child.id,
          },
        },
      ],
    }));

    const result = await cancelPeerTask(root.id, {
      actor: "user",
      cascade: true,
    });

    expect(result).toMatchObject({
      ok: true,
      cancelledDescendantCount: 1,
      cancelledTaskIds: [root.id, child.id],
    });
    expect(parentStop).toHaveBeenCalledOnce();
    expect(childStop).toHaveBeenCalledOnce();
    expect(usePeerTaskStore.getState().tasks).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ id: root.id, status: "cancelled" }),
        expect.objectContaining({
          id: child.id,
          status: "cancelled",
          cancellation: {
            actor: "user",
            cause: "orchestration",
            requestedTaskId: root.id,
            cancelledByTaskId: root.id,
            reason: "Cancelled by user.",
            cancelledAt: expect.any(Number),
            cancelledDescendantCount: undefined,
          },
        }),
      ]),
    );
  });

  it("can cancel only a parent while its running child continues", async () => {
    const childSessionId = "chat-child";
    const parentStop = vi.fn().mockResolvedValue(undefined);
    const childStop = vi.fn().mockResolvedValue(undefined);
    chats.set(TARGET, {
      stop: parentStop,
      messages: [],
    } as unknown as Chat<UIMessage>);
    chats.set(childSessionId, {
      stop: childStop,
      messages: [],
    } as unknown as Chat<UIMessage>);
    const root = task({
      id: "root",
      rootTaskId: "root",
      status: "running",
    });
    const child = task({
      id: "child",
      rootTaskId: root.id,
      parentTaskId: root.id,
      hopCount: 1,
      status: "running",
      targetSessionId: childSessionId,
    });
    usePeerTaskStore.setState({ tasks: [root, child] });
    useChatStore.setState((state) => ({
      sessions: [
        ...state.sessions.map((item) =>
          item.id === TARGET
            ? {
                ...item,
                run: {
                  state: "running" as const,
                  startedAt: 2,
                  peerTaskId: root.id,
                },
              }
            : item,
        ),
        {
          ...session(childSessionId, "agent-c", "model-c"),
          run: {
            state: "running" as const,
            startedAt: 3,
            peerTaskId: child.id,
          },
        },
      ],
    }));

    await cancelPeerTask(root.id, { actor: "user", cascade: false });

    expect(parentStop).toHaveBeenCalledOnce();
    expect(childStop).not.toHaveBeenCalled();
    expect(
      usePeerTaskStore.getState().tasks.find((item) => item.id === child.id)
        ?.status,
    ).toBe("running");
  });

  it("does not acknowledge cancellation before its durable save", async () => {
    usePeerTaskStore.setState({ tasks: [task()] });
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    vi.mocked(savePeerTasks).mockImplementationOnce(() => gate);
    const pending = cancelPeerTask("task");
    try {
      expect(usePeerTaskStore.getState().tasks[0].status).toBe("cancelled");
      expect(await Promise.race([pending.then(() => true), new Promise(resolve => setTimeout(() => resolve(false), 0))])).toBe(false);
    } finally { release(); await pending; }
    expect(await pending).toMatchObject({ ok: true, cancelledTaskIds: ["task"] });
  });

  it("does not acknowledge failed cancellation persistence even on repeated cancellation", async () => {
    usePeerTaskStore.setState({ tasks: [task()] });
    vi.mocked(savePeerTasks).mockRejectedValueOnce(new Error("disk unavailable"));
    await expect(cancelPeerTask("task")).resolves.toMatchObject({ ok: false, code: "peer_cancellation_persistence_failed" });
    await expect(cancelPeerTask("task")).resolves.toMatchObject({ ok: false, code: "peer_cancellation_persistence_failed" });
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });

  it.each(["claim", "status"] as const)("cancellation during held %s never creates an isolated worktree", async stage => {
    usePeerTaskStore.setState({ tasks: [task({ executionMode: "isolated-worktree" })] });
    vi.spyOn(native, "gitResolveRepo").mockResolvedValue({ repoRoot: "C:/workspace", branch: "main", upstream: null, isDetached: false });
    const create = vi.spyOn(native, "gitAgentWorktreeCreate").mockResolvedValue({ checkoutRoot: "C:/tmp/peer", baseSha: "a".repeat(40) });
    let release!: () => void;
    let start!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const started = new Promise<void>(resolve => { start = resolve; });
    if (stage === "claim") vi.mocked(savePeerTasks).mockImplementationOnce(async () => { start(); await gate; });
    else vi.mocked(native.gitStatus).mockImplementationOnce(async () => {
      start(); await gate;
      return { repoRoot: "C:/workspace", branch: "main", upstream: null, ahead: 0, behind: 0, isDetached: false, truncated: false, changedFiles: [] };
    });
    const dispatch = dispatchPeerTask("task");
    await started;
    const cancellation = cancelPeerTask("task");
    release();
    await cancellation;
    await dispatch;
    expect(create).not.toHaveBeenCalled();
    expect(sendMessageToSession).not.toHaveBeenCalled();
    expect(usePeerTaskStore.getState().tasks[0]).toMatchObject({ status: "cancelled" });
  });

  it("preserves a cancelled isolated worktree for explicit recovery", async () => {
    const stop = vi.fn().mockResolvedValue(undefined);
    chats.set(TARGET, { stop, messages: [] } as unknown as Chat<UIMessage>);
    const remove = vi
      .spyOn(native, "gitAgentWorktreeRemove")
      .mockResolvedValue(undefined);
    const isolated = task({
      id: "isolated",
      rootTaskId: "isolated",
      status: "running",
      executionMode: "isolated-worktree",
      worktree: { checkoutRoot: "C:/tmp/clack-peer", baseSha: "abc" },
    });
    usePeerTaskStore.setState({ tasks: [isolated] });
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === TARGET
          ? {
              ...item,
              run: {
                state: "running" as const,
                startedAt: 2,
                peerTaskId: isolated.id,
              },
            }
          : item,
      ),
    }));

    await cancelPeerTask(isolated.id);

    expect(remove).not.toHaveBeenCalled();
    expect(usePeerTaskStore.getState().tasks[0]).toMatchObject({
      status: "cancelled",
      worktree: { checkoutRoot: "C:/tmp/clack-peer", baseSha: "abc" },
    });
  });

  it("keeps each collaboration root within its task ceiling", async () => {
    const rootTasks = Array.from(
      { length: PEER_TASK_MAX_PER_ROOT },
      (_, index) =>
        task({
          id: index === 0 ? "root" : `child-${index}`,
          rootTaskId: "root",
          parentTaskId: index === 0 ? null : "root",
          status: "completed",
        }),
    );
    usePeerTaskStore.setState({ tasks: rootTasks });
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((item) =>
        item.id === SOURCE
          ? {
              ...item,
              run: { state: "running", startedAt: 1, peerTaskId: "root" },
            }
          : item,
      ),
    }));

    await expect(
      requestPeerTask({
        sourceSessionId: SOURCE,
        targetSessionId: TARGET,
        kind: "question",
        prompt: "Add one more task.",
      }),
    ).resolves.toMatchObject({ ok: false, code: "peer_task_limit" });
  });

  it("bounds waiting, queued, and running work before another billed task", async () => {
    usePeerTaskStore.setState({
      tasks: Array.from({ length: PEER_TASK_MAX_ACTIVE }, (_, index) =>
        task({
          id: `active-${index}`,
          rootTaskId: `active-${index}`,
          status:
            index % 3 === 0
              ? "waiting"
              : index % 3 === 1
                ? "queued"
                : "running",
        }),
      ),
    });

    await expect(
      requestPeerTask({
        sourceSessionId: SOURCE,
        targetSessionId: TARGET,
        kind: "question",
        prompt: "Start one more task.",
      }),
    ).resolves.toMatchObject({
      ok: false,
      code: "peer_active_task_limit",
    });
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });

  it("captures isolated Git changes as a reviewable patch", async () => {
    vi.spyOn(native, "gitResolveRepo").mockResolvedValue({
      repoRoot: "C:/workspace",
      branch: "main",
      upstream: null,
      isDetached: false,
    });
    vi.spyOn(native, "gitAgentWorktreeCreate").mockResolvedValue({
      checkoutRoot: "C:/cache/agent-worktrees/task",
      baseSha: "0123456789abcdef0123456789abcdef01234567",
    });
    vi.spyOn(native, "gitAgentWorktreeCapture").mockResolvedValue({
      patch: "diff --git a/src/a.ts b/src/a.ts\n",
      changedPaths: ["src/a.ts"],
    });
    const apply = vi.spyOn(native, "gitAgentPatchApply").mockResolvedValue();

    const result = await requestPeerTask({
      sourceSessionId: SOURCE,
      targetSessionId: TARGET,
      kind: "delegate",
      executionMode: "isolated-worktree",
      prompt: "Implement the bounded change.",
    });

    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.task).toMatchObject({
      status: "completed",
      executionMode: "isolated-worktree",
      changeSet: {
        changedPaths: ["src/a.ts"],
        baseSha: "0123456789abcdef0123456789abcdef01234567",
      },
      result: {
        artifacts: [
          expect.objectContaining({
            displayName: "Peer changes.patch",
            originType: "diff",
          }),
        ],
      },
    });
    expect(sendMessageToSession).toHaveBeenCalledWith(
      TARGET,
      expect.any(Object),
      expect.objectContaining({
        mutationMode: "isolated-worktree",
        checkoutRoot: "C:/cache/agent-worktrees/task",
      }),
    );

    await expect(applyPeerTaskChangeSet(result.task.id)).resolves.toEqual({
      ok: true,
    });
    expect(apply).toHaveBeenCalledWith(
      "C:/workspace",
      "0123456789abcdef0123456789abcdef01234567",
      "diff --git a/src/a.ts b/src/a.ts\n",
    );
    expect(usePeerTaskStore.getState().tasks[0].changeSet?.appliedAt).toEqual(
      expect.any(Number),
    );
  });

  it("keeps a conflicting patch unapplied with a visible error", async () => {
    const isolated = task({
      status: "completed",
      executionMode: "isolated-worktree",
      changeSet: {
        baseSha: "0123456789abcdef0123456789abcdef01234567",
        patch: "diff --git a/src/a.ts b/src/a.ts\n",
        changedPaths: ["src/a.ts"],
      },
    });
    usePeerTaskStore.setState({ tasks: [isolated] });
    vi.spyOn(native, "gitAgentPatchApply").mockRejectedValue(
      new Error("agent patch base is stale"),
    );

    await expect(applyPeerTaskChangeSet(isolated.id)).resolves.toMatchObject({
      ok: false,
      message: expect.stringContaining("stale"),
    });
    const changeSet = usePeerTaskStore.getState().tasks[0].changeSet;
    expect(changeSet?.appliedAt).toBeUndefined();
    expect(changeSet?.applyError).toContain("stale");
  });
});

describe("peer task persistence recovery", () => {
  it.each([false, true])("retries read/list/search rate limits through the actual coordinator (archived %s)", async archived => {
    const original = task({ status: "failed", archivedAt: archived ? 30 : undefined, error: { code: "peer_run_failed", message: "Rate limit 429" } });
    usePeerTaskStore.setState({ tasks: [original] });
    useChatStore.setState(s => ({ sessions: s.sessions.map(session => session.id !== TARGET ? session : { ...session, run: { state: "failed", startedAt: 10, peerTaskId: original.id, agentId: original.targetAgentId, modelId: original.targetModelId, error: { kind: "rate_limit", message: "429" } as NonNullable<NonNullable<typeof session.run>["error"]> } }) }));
    chats.set(TARGET, { messages: [{ id: "request", role: "user", parts: [{ type: "text", text: original.prompt }] }, { id: "reads", role: "assistant", parts: ["read_file", "list_directory", "grep", "glob"].map(name => ({ type: `tool-${name}`, toolCallId: name, state: "output-available", input: {}, output: {} })) }] } as unknown as Chat<UIMessage>);
    const attempt = await retryTaskWithoutEffects(original.id, SOURCE);
    expect(attempt.retryOfTaskId).toBe(original.id);
    expect(attempt.archivedAt).toBeUndefined();
    await vi.waitFor(() => expect(sendMessageToSession).toHaveBeenCalledTimes(1));
    expect(usePeerTaskStore.getState().tasks.find(t => t.id === original.id)).toEqual(original);
  });
  it("read then write then rate limit never creates another attempt or write", async () => {
    const original = task({ status: "failed", error: { code: "peer_run_failed", message: "429" } });
    usePeerTaskStore.setState({ tasks: [original] });
    useChatStore.setState(s => ({ sessions: s.sessions.map(session => session.id !== TARGET ? session : { ...session, run: { state: "failed", startedAt: 10, peerTaskId: original.id, agentId: original.targetAgentId, modelId: original.targetModelId, error: { kind: "rate_limit" } as NonNullable<NonNullable<typeof session.run>["error"]> } }) }));
    chats.set(TARGET, { messages: [{ id: "request", role: "user", parts: [{ type: "text", text: original.prompt }] }, { id: "effects", role: "assistant", parts: ["read_file", "write_file"].map(name => ({ type: `tool-${name}`, toolCallId: name, state: "output-available", input: {}, output: {} })) }] } as unknown as Chat<UIMessage>);
    const write = vi.spyOn(native, "writeFile");
    await expect(retryTaskWithoutEffects(original.id, SOURCE)).rejects.toThrow();
    expect(usePeerTaskStore.getState().tasks).toEqual([original]);
    expect(sendMessageToSession).not.toHaveBeenCalled();
    expect(write).not.toHaveBeenCalled();
  });
  it("in-flight Apply blocks archiving and duplicate Apply through the actual coordinator", async () => {
    const original = task({ status: "completed", executionMode: "isolated-worktree", changeSet: { baseSha: "base", patch: "patch", changedPaths: ["a"] } });
    usePeerTaskStore.setState({ tasks: [original] });
    let finish!: () => void;
    const apply = vi.spyOn(native, "gitAgentPatchApply").mockImplementation(() => new Promise<void>(resolve => { finish = resolve; }));
    const pending = applyPeerTaskChangeSet(original.id);
    await vi.waitFor(() => expect(apply).toHaveBeenCalledTimes(1));
    await expect(usePeerTaskStore.getState().setArchived([original.id], true)).rejects.toThrow("must remain visible");
    await expect(applyPeerTaskChangeSet(original.id)).resolves.toMatchObject({ ok: false, message: "Task action already in progress." });
    finish();
    await expect(pending).resolves.toEqual({ ok: true });
    expect(usePeerTaskStore.getState().managingTaskIds).toEqual([]);
    expect(apply).toHaveBeenCalledTimes(1);
    await expect(usePeerTaskStore.getState().setArchived([original.id], true)).resolves.toBeUndefined();
  });
  it.each(["missing", "corrupt"])("fails closed on %s immutable retry evidence", async (kind) => {
    const failed = task({ status: "failed", preRunFailure: true, artifactRefs: [peerArtifact("source.md", "input")] });
    usePeerTaskStore.setState({ tasks: [failed] });
    if (kind === "missing") vi.mocked(loadAttachmentContent).mockRejectedValueOnce(new Error("Missing immutable content"));
    else vi.mocked(loadAttachmentContent).mockResolvedValueOnce(new Uint8Array(10));
    await expect(retryTaskWithoutEffects(failed.id, SOURCE)).rejects.toThrow();
    expect(usePeerTaskStore.getState().tasks).toEqual([failed]);
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });
  it("denies direct retry requests that change the captured intent", async () => {
    const failed = task({ status: "failed", preRunFailure: true });
    usePeerTaskStore.setState({ tasks: [failed] });
    await expect(requestPeerTask({ sourceSessionId: SOURCE, targetSessionId: TARGET, kind: failed.kind, prompt: "Different task", retryOfTaskId: failed.id })).resolves.toMatchObject({ ok: false, code: "peer_retry_denied" });
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });
  it.each(["same", "other", "idle"] as const)("preserves retry history without borrowing requirement IDs in a %s mission", async scope => {
    const execution = { missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 1, startedAt: 10 };
    const original = task({ status: "failed", preRunFailure: true, sourceExecution: execution, sourceParentTaskId: null, requirementIds: ["verify"] });
    usePeerTaskStore.setState({ tasks: [original] });
    if (scope !== "idle")
      useChatStore.setState(state => ({ sessions: state.sessions.map(item => item.id === SOURCE ? {
        ...item, run: { state: "running", ...execution, missionId: scope === "same" ? execution.missionId : "22222222-2222-4222-8222-222222222222" },
      } : item) }));
    const retry = await retryTaskWithoutEffects(original.id, SOURCE);
    expect(retry.retryOfTaskId).toBe(original.id);
    expect(retry.requirementIds).toEqual(scope === "same" ? ["verify"] : undefined);
    expect(usePeerTaskStore.getState().tasks.find(item => item.id === original.id)?.requirementIds).toEqual(["verify"]);
    await vi.waitFor(() => expect(sendMessageToSession).toHaveBeenCalledTimes(1));
  });
  it("creates exactly one linked retry through the real coordinator, preserving intent, artifacts, dependencies and restart history", async () => {
    const bytes = new TextEncoder().encode("immutable");
    const hash = Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", bytes)), b => b.toString(16).padStart(2, "0")).join("");
    const input = { ...peerArtifact("source.md", "input"), byteSize: bytes.length, contentRef: { id: hash, contentHash: hash, byteSize: bytes.length } };
    const prerequisite = task({ id: "prerequisite", rootTaskId: "chain", status: "completed" });
    const original = task({ id: "failed", rootTaskId: "chain", hopCount: 1, parentTaskId: prerequisite.id, dependsOn: [prerequisite.id], status: "failed", preRunFailure: true, artifactRefs: [input], error: { code: "peer_run_failed", message: "Preparation unavailable" } });
    usePeerTaskStore.setState({ tasks: [original, prerequisite] });
    vi.mocked(loadAttachmentContent).mockResolvedValue(bytes);
    const requests = await Promise.allSettled([retryTaskWithoutEffects(original.id, SOURCE), retryTaskWithoutEffects(original.id, SOURCE)]);
    const successful = requests.find(r => r.status === "fulfilled");
    expect(successful?.status).toBe("fulfilled");
    if (successful?.status !== "fulfilled") return;
    const retry = successful.value;
    expect(usePeerTaskStore.getState().tasks.filter(t => t.retryOfTaskId === original.id)).toHaveLength(1);
    expect(retry).toMatchObject({ retryOfTaskId: original.id, parentTaskId: original.id, rootTaskId: original.rootTaskId, hopCount: original.hopCount, dependsOn: original.dependsOn, artifactRefs: original.artifactRefs, prompt: original.prompt, targetAgentId: original.targetAgentId, targetModelId: original.targetModelId, executionMode: original.executionMode });
    expect(original.status).toBe("failed");
    await vi.waitFor(() => expect(usePeerTaskStore.getState().tasks.find(t => t.id === retry.id)?.status).toBe("completed"));
    const restored = JSON.parse(JSON.stringify(usePeerTaskStore.getState().tasks)).map(normalizePeerTask);
    expect(restored.find((t: PeerTask) => t.id === retry.id)).toMatchObject({ retryOfTaskId: original.id, status: "completed" });
    expect(restored.find((t: PeerTask) => t.id === original.id)).toMatchObject({ status: "failed", error: original.error });
    await expect(retryTaskWithoutEffects(original.id, SOURCE)).rejects.toThrow("already assigned");
  });
  it("records a dirty pre-start failure without creating a worktree or running the agent", async () => {
    const failed = task({ executionMode: "isolated-worktree" });
    usePeerTaskStore.setState({ tasks: [failed] });
    vi.spyOn(native, "gitResolveRepo").mockResolvedValue({ repoRoot: "C:/workspace", branch: "main", upstream: null, isDetached: false });
    vi.mocked(native.gitStatus).mockResolvedValue({ truncated: false, changedFiles: [{}] } as Awaited<ReturnType<typeof native.gitStatus>>);
    const create = vi.spyOn(native, "gitAgentWorktreeCreate");
    await dispatchPeerTask(failed.id);
    expect(usePeerTaskStore.getState().tasks[0]).toMatchObject({ status: "failed", preRunFailure: true });
    expect(create).not.toHaveBeenCalled();
    expect(sendMessageToSession).not.toHaveBeenCalled();
  });
  it("never marks an ambiguous native worktree creation failure as pre-effect", async () => {
    usePeerTaskStore.setState({ tasks: [task({ executionMode: "isolated-worktree" })] });
    vi.spyOn(native, "gitResolveRepo").mockResolvedValue({ repoRoot: "C:/workspace", branch: "main", upstream: null, isDetached: false });
    vi.spyOn(native, "gitAgentWorktreeCreate").mockRejectedValue(new Error("lost native response after creation"));
    await dispatchPeerTask("task");
    expect(usePeerTaskStore.getState().tasks[0]).toMatchObject({ status: "failed" });
    expect(usePeerTaskStore.getState().tasks[0].preRunFailure).toBeUndefined();
    await expect(retryTaskWithoutEffects("task", SOURCE)).rejects.toThrow("reviewing");
  });
  it("marks an in-flight task failed instead of replaying billed work", () => {
    const recovered = recoverInterruptedPeerTasks(
      [task({ status: "running" }), task({ id: "queued", status: "queued" })],
      99,
    );
    expect(recovered[0]).toMatchObject({
      status: "failed",
      endedAt: 99,
      error: { code: "peer_task_interrupted" },
    });
    expect(recovered[1].status).toBe("queued");
  });
});

function session(id: string, agentId: string, modelId: string) {
  return {
    id,
    title: id,
    createdAt: 1,
    updatedAt: 1,
    profileVersion: 1,
    profile: {
      agentId,
      modelId,
      workspaceId: "local:c:/workspace",
      workspaceRoot: "C:/workspace",
    },
  };
}

function task(overrides: Partial<PeerTask> = {}): PeerTask {
  return {
    schemaVersion: PEER_TASK_SCHEMA_VERSION,
    id: "task",
    sourceSessionId: SOURCE,
    targetSessionId: TARGET,
    sourceAgentId: "agent-a",
    sourceModelId: "model-a",
    targetAgentId: "agent-b",
    targetModelId: "model-b",
    workspaceId: "local:c:/workspace",
    workspaceRoot: "C:/workspace",
    workspaceEnvironment: { kind: "local" },
    kind: "review",
    executionMode: "read-only",
    prompt: "Review",
    artifactRefs: [],
    parentTaskId: null,
    rootTaskId: "task",
    hopCount: 0,
    dependsOn: [],
    status: "queued",
    createdAt: 1,
    updatedAt: 1,
    ...overrides,
  };
}

function peerArtifact(displayName: string, suffix: string): PeerTaskArtifact {
  const hash = suffix.length.toString().slice(-1).repeat(64);
  return {
    id: `artifact-${suffix}`,
    attachmentId: `attachment-${suffix}`,
    contentRef: { id: hash, contentHash: hash, byteSize: 10 },
    displayName,
    mediaType: displayName.endsWith(".png") ? "image/png" : "text/markdown",
    contentKind: displayName.endsWith(".png") ? "image" : "text",
    byteSize: 10,
    sourceSessionId: "reviewer-chat",
    sourceTaskId: "prerequisite",
    sourceAgentId: "reviewer",
    sourceModelId: "review-model",
    workspaceId: "local:c:/workspace",
    workspaceRoot: "C:/workspace",
    createdAt: 10,
    originType: "generated-file",
    accessPolicy: "model-input",
  };
}

function attachmentReference(
  displayName: string,
  hashLetter = "a",
): AttachmentMessageReference {
  const hash = hashLetter.repeat(64);
  return {
    attachmentId: `attachment-${displayName}`,
    contentId: hash,
    contentHash: hash,
    displayName,
    mediaType: "text/typescript",
    byteSize: 10,
    contentKind: "text",
  };
}
