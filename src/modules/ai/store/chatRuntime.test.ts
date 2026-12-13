import { readFileSync } from "node:fs";
import { join } from "node:path";
import type { Chat, UIMessage } from "@ai-sdk/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("@/modules/settings/store", async (importOriginal) => {
  const original =
    await importOriginal<typeof import("@/modules/settings/store")>();
  return {
    ...original,
    setLastUsedAiSelection: vi.fn(),
    setRecentModelIds: vi.fn(),
  };
});

vi.mock("../lib/sessions", async (importOriginal) => {
  const original = await importOriginal<typeof import("../lib/sessions")>();
  return {
    ...original,
    saveActiveId: vi.fn(),
    saveSessionsList: vi.fn(),
    saveMessages: vi.fn().mockResolvedValue(undefined),
  };
});
vi.mock("../lib/todos", async (importOriginal) => {
  const original = await importOriginal<typeof import("../lib/todos")>();
  return {
    ...original,
    loadTodos: vi.fn().mockResolvedValue([]),
    saveTodos: vi.fn().mockResolvedValue(undefined),
    deleteTodos: vi.fn().mockResolvedValue(undefined),
  };
});
import {
  cancelActiveRun,
  cancelRun,
  chats,
  getAgentMeta,
  interruptAllRunsForShutdown,
  touchChat,
  useChatStore,
  persistCompactionSource,
  flushPersist,
  chargeCompactionCall,
  awaitRunAdmission,
} from "./chatStore";
import { saveMessages, saveSessionsList } from "../lib/sessions";
import { createRunBudget } from "../lib/runBudget";
import {
  continueActiveRun,
  sendMessageToSession,
  shouldAutomaticallySendSession,
  sendPeerCommunicationToSession,
  sessionToolContext,
} from "./chatRuntime";
import { peerReplySessions, peerWaitingSessions } from "@/modules/ai/lib/peerCommunicationRuntime";
import {
  normalizeAiError,
  normalizeAiStreamPartError,
  shouldPresentAiError,
} from "../lib/errors";
import { useTodosStore } from "./todoStore";
import { usePreferencesStore } from "@/modules/settings/preferences";
import { AGENT_HARD_STEP_LIMIT, AGENT_SOFT_STEP_LIMIT } from "../lib/runBudget";
import {
  beginInference, abortInferencesForHostShutdown,
} from "../lib/inferenceLifecycle";
import { inferenceScopeForSession } from "./chatStore";
import { installPreparationObserver } from "@/modules/ai/lib/preparationLifecycle";
import { shouldShowHeaderStop } from "../components/AiMiniWindow";
import { shouldShowTodoStrip } from "../components/TodoStrip";
import { useWorkspaceEnvStore } from "@/modules/workspace/env";

const SESSION_ID = "compact-session";
const ORIGINAL_API_KEYS = useChatStore.getState().apiKeys;
const ORIGINAL_SELECTED_MODEL = useChatStore.getState().selectedModelId;

afterEach(() => {
  peerReplySessions.clear();
  peerWaitingSessions.clear();
  chats.clear();
  usePreferencesStore.setState({ agentPermissionProfiles: {} });
  useWorkspaceEnvStore.setState({ env: { kind: "local" } });
  useChatStore.setState({
    activeSessionId: null,
    mini: { open: false, minimized: false },
    panelOpen: false,
    apiKeys: ORIGINAL_API_KEYS,
    selectedModelId: ORIGINAL_SELECTED_MODEL,
    sessions: [],
    runtimeBySession: {},
    approvalRespondersBySession: {},
    pendingApprovalsBySession: {},
  });
});

describe("durable compaction runtime boundary", () => {
  it("cancellation persists the final SDK activity tail even after the background bridge unmounts", async () => {
    const original: UIMessage[] = [{ id: "request", role: "user", parts: [{ type: "text", text: "Read configuration" }] }];
    const tail: UIMessage = { id: "cancelled-before-output", role: "assistant", parts: [], metadata: { clackActivity: { version: 1, receipts: [{ kind: "cancelled", label: "Response cancelled" }] } } };
    const chat = { messages: original, stop: vi.fn(async () => { chat.messages = [...original, tail]; }) } as unknown as Chat<UIMessage>;
    chats.set(SESSION_ID, chat);
    useChatStore.setState({ sessions: [{ id: SESSION_ID, title: "Background", createdAt: 1, updatedAt: 1, run: { state: "running", startedAt: 1 } }] });
    vi.mocked(saveMessages).mockClear();
    await cancelRun(SESSION_ID);
    expect(saveMessages).toHaveBeenCalledExactlyOnceWith(SESSION_ID, [...original, tail]);
    expect(useChatStore.getState().sessions[0].run?.state).toBe("cancelled");
  });
  it("late React history snapshots cannot overwrite the captured current transcript", async () => {
    const old: UIMessage[] = [{ id: "old", role: "user", parts: [] }];
    const latest: UIMessage[] = [...old, { id: "new", role: "user", parts: [] }];
    chats.set(SESSION_ID, { messages: latest } as Chat<UIMessage>);
    await persistCompactionSource(SESSION_ID, latest);
    vi.mocked(saveMessages).mockClear();
    useChatStore.getState().persistMessages(SESSION_ID, old);
    flushPersist(SESSION_ID);
    expect(saveMessages).not.toHaveBeenCalled();
    expect(chats.get(SESSION_ID)?.messages).toBe(latest);
  });
  it("a delayed flush rejects a snapshot superseded before its React effect catches up", () => {
    const old: UIMessage[] = [{ id: "old", role: "user", parts: [] }];
    const chat = { messages: old } as Chat<UIMessage>;
    chats.set(SESSION_ID, chat);
    vi.mocked(saveMessages).mockClear();
    useChatStore.getState().persistMessages(SESSION_ID, old);
    chat.messages = [...old, { id: "new", role: "user", parts: [] }];
    flushPersist(SESSION_ID);
    expect(saveMessages).not.toHaveBeenCalled();
    useChatStore.getState().persistMessages(SESSION_ID, chat.messages);
    flushPersist(SESSION_ID);
    expect(saveMessages).toHaveBeenCalledExactlyOnceWith(SESSION_ID, chat.messages);
  });
  it("does not enqueue incomplete or reordered accepted history through the debounce", () => {
    const first: UIMessage = { id: "first", role: "user", parts: [] };
    const second: UIMessage = { id: "second", role: "user", parts: [] };
    const chat = { messages: [second] } as Chat<UIMessage>;
    chats.set(SESSION_ID, chat);
    useChatStore.setState({ sessions: [{
      id: SESSION_ID, title: "Mission", createdAt: 1, updatedAt: 2,
      missionHistory: [{ id: "previous", revision: 1, generation: 1, runStarts: [1], instructionIds: ["first"] }],
      mission: { id: "current", revision: 1, generation: 2, runStarts: [2], instructionIds: ["second"] },
    }] });
    vi.mocked(saveMessages).mockClear();
    for (const messages of [[second], [second, first], [first, first, second]]) {
      chat.messages = messages;
      useChatStore.getState().persistMessages(SESSION_ID, messages);
      flushPersist(SESSION_ID);
    }
    expect(saveMessages).not.toHaveBeenCalled();
    chat.messages = [first, second];
    useChatStore.getState().persistMessages(SESSION_ID, chat.messages);
    flushPersist(SESSION_ID);
    expect(saveMessages).toHaveBeenCalledExactlyOnceWith(SESSION_ID, chat.messages);
  });
  it("flushes the latest source and removes a stale debounce without modifying messages", async () => {
    const latest: UIMessage[] = [
      {
        id: "user",
        role: "user",
        parts: [{ type: "text", text: "Exact current request" }],
      },
    ];
    chats.set(SESSION_ID, { messages: latest } as Chat<UIMessage>);
    useChatStore.getState().persistMessages(SESSION_ID, []);
    vi.mocked(saveMessages).mockClear();
    await persistCompactionSource(SESSION_ID, latest);
    expect(saveMessages).toHaveBeenCalledExactlyOnceWith(SESSION_ID, latest);
    expect(chats.get(SESSION_ID)?.messages).toBe(latest);
  });
  it("refuses a stale frontend source instead of overwriting the current chat", async () => {
    chats.set(SESSION_ID, {
      messages: [{ id: "new", role: "user", parts: [] }],
    } as unknown as Chat<UIMessage>);
    vi.mocked(saveMessages).mockClear();
    await expect(persistCompactionSource(SESSION_ID, [])).rejects.toThrow(
      "Conversation changed",
    );
    expect(saveMessages).not.toHaveBeenCalled();
  });
  it("charges hidden extraction calls to only their captured logical run", async () => {
    const budget = createRunBudget("ask");
    useChatStore.setState({
      sessions: [
        {
          id: SESSION_ID,
          title: "A",
          createdAt: 1,
          updatedAt: 1,
          run: { state: "running", startedAt: 1, budget },
        },
        {
          id: "other",
          title: "B",
          createdAt: 1,
          updatedAt: 1,
          run: { state: "running", startedAt: 2, budget },
        },
      ],
    });
    await chargeCompactionCall(SESSION_ID, 1);
    expect(useChatStore.getState().sessions[0].run?.budget?.totalSteps).toBe(1);
    expect(useChatStore.getState().sessions[1].run?.budget?.totalSteps).toBe(0);
    await expect(chargeCompactionCall(SESSION_ID, 2)).rejects.toThrow(
      "no remaining",
    );
  });
  it("blocks preparation after the logical budget is exhausted", async () => {
    const budget = createRunBudget("ask");
    useChatStore.setState({
      sessions: [
        {
          id: SESSION_ID,
          title: "A",
          createdAt: 1,
          updatedAt: 1,
          run: {
            state: "running",
            startedAt: 1,
            budget: { ...budget, totalSteps: budget.hardStepLimit },
          },
        },
      ],
    });
    await expect(chargeCompactionCall(SESSION_ID, 1)).rejects.toThrow(
      "no remaining",
    );
  });
});

describe("cancelActiveRun", () => {
  it("denies pending approvals, stops once, and terminalizes the run", async () => {
    const stop = vi.fn().mockResolvedValue(undefined);
    const respond = vi.fn();
    chats.set(SESSION_ID, {
      stop,
      messages: [
        {
          id: "assistant",
          role: "assistant",
          parts: [
            {
              type: "tool-write_file",
              state: "approval-requested",
              approval: { id: "approval-1" },
            },
          ],
        },
      ],
    } as unknown as Chat<UIMessage>);
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      approvalRespondersBySession: { [SESSION_ID]: respond },
      sessions: [
        {
          id: SESSION_ID,
          title: "Run",
          createdAt: 1,
          updatedAt: 1,
          run: { state: "running", startedAt: 1 },
        },
      ],
    });

    await cancelActiveRun();

    expect(respond).toHaveBeenCalledWith("approval-1", false);
    expect(stop).toHaveBeenCalledOnce();
    expect(useChatStore.getState().sessions[0].run?.state).toBe("cancelled");
    expect(useChatStore.getState().sessions[0].run?.stop).toMatchObject({
      source: "explicit-user", reason: "user-stop",
    });
    expect(getAgentMeta(SESSION_ID).status).toBe("idle");

    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    expect(useChatStore.getState().sessions[0].run?.state).toBe("running");
    expect(getAgentMeta(SESSION_ID).status).toBe("thinking");
  });

  it("prevents a pending Full Access continuation when Stop wins the race", async () => {
    const stop = vi.fn().mockResolvedValue(undefined);
    setPermissionMode("full-access");
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [sessionMeta()],
    });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());
    chats.set(SESSION_ID, { stop, messages: [] } as unknown as Chat<UIMessage>);

    expect(useChatStore.getState().sessions[0].run?.budget?.phase).toBe(
      "auto-continue-pending",
    );
    await cancelActiveRun();

    expect(stop).toHaveBeenCalledOnce();
    expect(useChatStore.getState().consumeAutoContinuation(SESSION_ID)).toBe(
      false,
    );
    expect(useChatStore.getState().sessions[0].run?.state).toBe("cancelled");
  });
});

describe("durable Agent cancellation initiator", () => {
  const seed = (startedAt = 100) => {
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [{
        id: SESSION_ID, title: "Agent", createdAt: 1, updatedAt: 1,
        run: { state: "running", startedAt },
      }],
    });
    const scope = inferenceScopeForSession(SESSION_ID);
    if (!scope) throw new Error("Expected running Agent inference scope");
    return scope;
  };
  it("records actual terminal Agent state settlement with the captured run identity, never an error body", () => {
    const scope = seed(321);
    const records: unknown[] = [];
    const unsubscribe = installPreparationObserver(event => records.push(event));
    try {
      useChatStore.getState().finishRun(SESSION_ID, "failed", { secret: "DO_NOT_RECORD" } as never);
      expect(records).toEqual([{
        at: expect.any(Number), sessionId: SESSION_ID,
        runId: scope.runId, phase: "agent-run-failed",
      }]);
      expect(JSON.stringify(records)).not.toContain("DO_NOT_RECORD");
      useChatStore.getState().finishRun(SESSION_ID, "completed");
      expect(records).toHaveLength(1); // no duplicate terminal transitions
    } finally { unsubscribe(); }
  });
  it("does not invent cancellation on normal completion or a stopped retry that recovers", () => {
    const scope = seed();
    scope.onStop?.({ source: "provider-timeout", reason: "provider-retry-deadline", policy: "provider-recovery-120s" });
    useChatStore.getState().finishRun(SESSION_ID, "completed");
    expect(useChatStore.getState().sessions[0].run).toMatchObject({ state: "completed" });
    expect(useChatStore.getState().sessions[0].run?.stop).toBeUndefined();
  });
  it("records first source and rejects later simultaneous attempts or unsanitized details", () => {
    const scope = seed();
    scope.onStop?.({ source: "provider-timeout", reason: "overall-deadline", policy: "native-self-hosted" });
    scope.onStop?.({ source: "parent-signal", reason: "parent-abort" });
    useChatStore.getState().recordRunStop(SESSION_ID, {
      source: "explicit-user", reason: "user-stop", secret: "PRIVATE_VALUE",
    } as never);
    useChatStore.getState().finishRun(SESSION_ID, "cancelled");
    const stop = useChatStore.getState().sessions[0].run?.stop;
    expect(stop).toMatchObject({ source: "provider-timeout", reason: "overall-deadline", policy: "native-self-hosted" });
    expect(JSON.stringify(stop)).not.toContain("PRIVATE_VALUE");
  });
  it("classifies an uninstrumented terminal cancellation honestly as unknown", () => {
    seed();
    useChatStore.getState().finishRun(SESSION_ID, "cancelled");
    expect(useChatStore.getState().sessions[0].run?.stop).toMatchObject({
      source: "unknown", reason: "unspecified",
    });
  });
  it("does not attach an old parent signal to a replacement run", () => {
    const old = seed(100);
    seed(200);
    old.onStop?.({ source: "parent-signal", reason: "parent-abort" });
    expect(useChatStore.getState().sessions[0].run?.stop).toBeUndefined();
    inferenceScopeForSession(SESSION_ID)?.onStop?.({
      source: "parent-signal", reason: "parent-abort",
    });
    expect(useChatStore.getState().sessions[0].run?.stop?.source).toBe("parent-signal");
  });
  it("does not attach an old parent signal to a recovered generation of the same logical run", () => {
    seed(100);
    const missionId = "11111111-1111-4111-8111-111111111111";
    useChatStore.setState(s => ({ sessions: s.sessions.map(session => ({ ...session,
      run: { ...session.run!, missionId, missionRevision: 1, executionGeneration: 1 },
    })) }));
    const old = inferenceScopeForSession(SESSION_ID);
    useChatStore.setState(s => ({ sessions: s.sessions.map(session => ({ ...session,
      run: { ...session.run!, executionGeneration: 2, recoveryAttempts: 1 },
    })) }));
    expect(old?.isCurrent()).toBe(false);
    old?.onStop?.({ source: "parent-signal", reason: "parent-abort" });
    expect(useChatStore.getState().sessions[0].run?.stop).toBeUndefined();
    const current = inferenceScopeForSession(SESSION_ID);
    expect(current?.isCurrent()).toBe(true);
    current?.onStop?.({ source: "explicit-user", reason: "user-stop" });
    expect(useChatStore.getState().sessions[0].run?.stop?.source).toBe("explicit-user");
  });
  it("marks beforeunload-origin abort distinctly, through the production registry", () => {
    const scope = seed();
    const abort = vi.fn();
    const attempt = beginInference(scope, abort);
    abortInferencesForHostShutdown();
    expect(abort).toHaveBeenCalledOnce();
    expect(useChatStore.getState().sessions[0].run?.stop).toMatchObject({
      source: "host-shutdown", reason: "host-shutdown",
    });
    attempt.settle();
    useChatStore.getState().finishRun(SESSION_ID, "interrupted");
    expect(useChatStore.getState().sessions[0].run?.state).toBe("interrupted");
  });
  it("preserves user Stop when a late host abort and parent signal compete", async () => {
    const scope = seed();
    const abort = vi.fn();
    const attempt = beginInference(scope, abort);
    chats.set(SESSION_ID, { stop: vi.fn().mockResolvedValue(undefined), messages: [] } as unknown as Chat<UIMessage>);
    const stopping = cancelActiveRun();
    abortInferencesForHostShutdown();
    scope.onStop?.({ source: "parent-signal", reason: "parent-abort" });
    attempt.settle();
    await stopping;
    expect(useChatStore.getState().sessions[0].run?.stop?.source).toBe("explicit-user");
  });
  it("keeps policy deadlines distinct from budget completion without changing limits", () => {
    const scope = seed();
    scope.onStop?.({
      source: "provider-timeout", reason: "provider-retry-deadline",
      policy: "provider-recovery-120s",
    });
    useChatStore.getState().finishRun(SESSION_ID, "failed");
    expect(useChatStore.getState().sessions[0].run?.stop).toMatchObject({
      source: "provider-timeout", policy: "provider-recovery-120s",
    });
  });
  it("persists bounded Agent first-output deadline provenance without private data", () => {
    const scope = seed();
    scope.onStop?.({
      source: "provider-timeout", reason: "first-output-timeout",
      policy: "provider-recovery-120s", operationClass: "automatic-agent-coding",
      deadlineMs: 120_000, elapsedMs: 120_001, meaningfulOutputObserved: false,
      abortOrigin: "provider-retry-guard",
      prompt: "DO_NOT_STORE_THIS_PROMPT",
    } as never);
    useChatStore.getState().finishRun(SESSION_ID, "failed");
    const stop = useChatStore.getState().sessions[0].run?.stop;
    expect(stop).toMatchObject({
      source: "provider-timeout", reason: "first-output-timeout",
      policy: "provider-recovery-120s", operationClass: "automatic-agent-coding",
      deadlineMs: 120_000, elapsedMs: 120_001, meaningfulOutputObserved: false,
      abortOrigin: "provider-retry-guard",
    });
    expect(JSON.stringify(stop)).not.toContain("DO_NOT_STORE_THIS_PROMPT");
  });
});

describe("per-session runtime isolation", () => {
  it("keeps status, errors, and token accounting separate", () => {
    const secondId = "session-b";
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [sessionMeta(), sessionMetaFor(secondId, "gpt-5.4-mini")],
    });

    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useChatStore.getState().beginRun(secondId, "builtin:reviewer");
    useChatStore.getState().patchAgentMeta(SESSION_ID, {
      status: "streaming",
      tokens: {
        inputTokens: 120,
        outputTokens: 30,
        cachedInputTokens: 20,
      },
    });
    const failure = normalizeAiError(new Error("Session B failed"));
    useChatStore.getState().patchAgentMeta(secondId, {
      status: "error",
      error: failure,
    });

    expect(getAgentMeta(SESSION_ID)).toMatchObject({
      status: "streaming",
      error: null,
      tokens: { inputTokens: 120, outputTokens: 30 },
    });
    expect(getAgentMeta(secondId)).toMatchObject({
      status: "error",
      error: failure,
      tokens: { inputTokens: 0, outputTokens: 0 },
    });
  });

  it("routes approvals and cancellation only to the owning session", async () => {
    const secondId = "session-b";
    const stopA = vi.fn().mockResolvedValue(undefined);
    const stopB = vi.fn().mockResolvedValue(undefined);
    const respondA = vi.fn();
    const respondB = vi.fn();
    chats.set(SESSION_ID, { stop: stopA, messages: [] } as unknown as Chat<UIMessage>);
    chats.set(secondId, { stop: stopB, messages: [] } as unknown as Chat<UIMessage>);
    useChatStore.setState({
      activeSessionId: secondId,
      sessions: [
        { ...sessionMeta(), run: { state: "running", startedAt: 1 } },
        {
          ...sessionMetaFor(secondId, "gpt-5.4-mini"),
          run: { state: "running", startedAt: 2 },
        },
      ],
      approvalRespondersBySession: {
        [SESSION_ID]: respondA,
        [secondId]: respondB,
      },
      pendingApprovalsBySession: {
        [SESSION_ID]: [pendingApproval("approval-a", SESSION_ID)],
        [secondId]: [pendingApproval("approval-b", secondId)],
      },
    });

    useChatStore.getState().respondToApproval("approval-b", true);
    await cancelRun(SESSION_ID);

    expect(respondB).toHaveBeenCalledWith("approval-b", true);
    expect(respondA).toHaveBeenCalledWith("approval-a", false);
    expect(stopA).toHaveBeenCalledOnce();
    expect(stopB).not.toHaveBeenCalled();
    expect(
      useChatStore.getState().sessions.find((item) => item.id === SESSION_ID)
        ?.run?.state,
    ).toBe("cancelled");
    expect(
      useChatStore.getState().sessions.find((item) => item.id === secondId)?.run
        ?.state,
    ).toBe("running");
  });

  it("keeps running and active chats resident under LRU pressure", () => {
    const activeId = "active-session";
    const runningId = "background-run";
    const ids = [activeId, runningId, ...Array.from({ length: 10 }, (_, i) => `idle-${i}`)];
    useChatStore.setState({
      activeSessionId: activeId,
      sessions: ids.map((id) => ({
        ...sessionMetaFor(id, "gpt-5.4-mini"),
        ...(id === runningId
          ? { run: { state: "running" as const, startedAt: 1 } }
          : {}),
      })),
    });

    for (const id of ids) {
      touchChat(id, { stop: vi.fn() } as unknown as Chat<UIMessage>);
    }

    expect(chats.has(activeId)).toBe(true);
    expect(chats.has(runningId)).toBe(true);
    expect(chats.size).toBeLessThanOrEqual(8);
  });

  it("switches foreground chats without interrupting either run", () => {
    const secondId = "session-b";
    chats.set(secondId, {} as Chat<UIMessage>);
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [
        { ...sessionMeta(), run: { state: "running", startedAt: 1 } },
        {
          ...sessionMetaFor(secondId, "claude-sonnet-4-6"),
          run: { state: "running", startedAt: 2 },
        },
      ],
    });

    useChatStore.getState().switchSession(secondId);

    expect(useChatStore.getState().activeSessionId).toBe(secondId);
    expect(useChatStore.getState().sessions.map((item) => item.run?.state)).toEqual([
      "running",
      "running",
    ]);
  });

  it("interrupts every running chat during application shutdown", async () => {
    const secondId = "session-b";
    const stopA = vi.fn().mockResolvedValue(undefined);
    const stopB = vi.fn().mockResolvedValue(undefined);
    const respondB = vi.fn();
    chats.set(SESSION_ID, { stop: stopA } as unknown as Chat<UIMessage>);
    chats.set(secondId, { stop: stopB } as unknown as Chat<UIMessage>);
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [
        { ...sessionMeta(), run: { state: "running", startedAt: 1 } },
        {
          ...sessionMetaFor(secondId, "gpt-5.4-mini"),
          run: { state: "running", startedAt: 2 },
        },
      ],
      approvalRespondersBySession: { [secondId]: respondB },
      pendingApprovalsBySession: {
        [secondId]: [pendingApproval("approval-b", secondId)],
      },
    });

    await interruptAllRunsForShutdown();

    expect(stopA).toHaveBeenCalledOnce();
    expect(stopB).toHaveBeenCalledOnce();
    expect(respondB).toHaveBeenCalledWith("approval-b", false);
    expect(useChatStore.getState().sessions.map((item) => item.run?.state)).toEqual([
      "interrupted",
      "interrupted",
    ]);
  });
});

describe("autonomous run budget integration", () => {
  it.each([
    [AGENT_SOFT_STEP_LIMIT, "stop"],
    [3, "stop"],
    [AGENT_SOFT_STEP_LIMIT, "length"],
  ])("does not turn a completed %s-step %s answer into an Ask continuation", (steps, finishReason) => {
    setPermissionMode("ask");
    useChatStore.setState({ sessions: [sessionMeta()] });
    expect(useChatStore.getState().beginRun(SESSION_ID).ok).toBe(true);
    useChatStore.getState().recordRunBatch(SESSION_ID, {
      steps: Number(steps), hitSoftLimit: true, finishReason: String(finishReason),
    });
    const messages: UIMessage[] = [{ id: "final", role: "assistant", parts: [{ type: "text", text: "Complete final answer." }] }];
    expect(shouldAutomaticallySendSession(SESSION_ID, messages)).toBe(false);
    expect(useChatStore.getState().sessions[0].run?.budget?.phase).toBe("complete");
    expect(useChatStore.getState().resumeRun(SESSION_ID, false)).toBe(false);
  });

  it.each(["interrupted", "failed", "cancelled"] as const)("does not convert %s recovery into step continuation", state => {
    setPermissionMode("ask");
    useChatStore.setState({ sessions: [sessionMeta()] });
    useChatStore.getState().beginRun(SESSION_ID);
    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());
    useChatStore.getState().finishRun(SESSION_ID, state);
    expect(shouldAutomaticallySendSession(SESSION_ID, [])).toBe(false);
    expect(useChatStore.getState().consumeAutoContinuation(SESSION_ID)).toBe(false);
  });
  it("keeps Ask behind a soft limit without finalizing the logical run", () => {
    setPermissionMode("ask");
    useChatStore.setState({ sessions: [sessionMeta()] });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useTodosStore
      .getState()
      .setTodos(SESSION_ID, [
        { id: "active", title: "Keep working", status: "in_progress" },
      ]);

    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());

    const run = useChatStore.getState().sessions[0].run;
    expect(run?.state).toBe("running");
    expect(run?.budget?.phase).toBe("soft-limit");
    expect(useTodosStore.getState().bySession[SESSION_ID]).toHaveLength(1);
  });

  it("continues Full Access in the same logical run and preserves todos", () => {
    setPermissionMode("full-access");
    useChatStore.setState({
      sessions: [sessionMeta("gpt-5.4-mini")],
      selectedModelId: "gpt-5.4-mini",
    });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useTodosStore
      .getState()
      .setTodos(SESSION_ID, [
        { id: "active", title: "Keep working", status: "in_progress" },
      ]);
    const startedAt = useChatStore.getState().sessions[0].run?.startedAt;
    useChatStore.setState({ selectedModelId: "claude-sonnet-4-6" });

    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());
    const messages: UIMessage[] = [
      {
        id: "assistant",
        role: "assistant",
        parts: [{ type: "text", text: "Still working" }],
      },
    ];
    const consumed = shouldAutomaticallySendSession(SESSION_ID, messages);

    const run = useChatStore.getState().sessions[0].run;
    expect(consumed).toBe(true);
    expect(run?.startedAt).toBe(startedAt);
    expect(run?.agentId).toBe("builtin:coder");
    expect(run?.modelId).toBe("gpt-5.4-mini");
    expect(run?.budget?.continuationCount).toBe(1);
    expect(useTodosStore.getState().bySession[SESSION_ID]).toHaveLength(1);
    expect(messages).toHaveLength(1);
  });

  it("honors a Full Access downgrade before a pending continuation starts", () => {
    setPermissionMode("full-access");
    useChatStore.setState({ sessions: [sessionMeta()] });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());
    setPermissionMode("ask");

    const shouldContinue = shouldAutomaticallySendSession(SESSION_ID, []);

    expect(shouldContinue).toBe(false);
    expect(useChatStore.getState().sessions[0].run?.budget?.phase).toBe(
      "soft-limit",
    );
  });

  it("does not add a synthetic message when the user continues Ask mode", async () => {
    const sendMessage = vi.fn().mockResolvedValue(undefined);
    const messages: UIMessage[] = [
      {
        id: "assistant",
        role: "assistant",
        parts: [{ type: "text", text: "Working" }],
      },
    ];
    setPermissionMode("ask");
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [sessionMeta()],
    });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());
    const startedAt = useChatStore.getState().sessions[0].run?.startedAt;
    chats.set(SESSION_ID, {
      sendMessage,
      messages,
    } as unknown as Chat<UIMessage>);

    await continueActiveRun(false);

    expect(sendMessage).toHaveBeenCalledWith();
    expect(messages).toHaveLength(1);
    expect(useChatStore.getState().sessions[0].run?.startedAt).toBe(startedAt);
  });

  it("stops Full Access at the hard ceiling", () => {
    setPermissionMode("full-access");
    useChatStore.setState({ sessions: [sessionMeta()] });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useChatStore.setState((state) => ({
      sessions: state.sessions.map((session) =>
        session.id === SESSION_ID && session.run?.budget
          ? {
              ...session,
              run: {
                ...session.run,
                budget: {
                  ...session.run.budget,
                  totalSteps: AGENT_HARD_STEP_LIMIT - AGENT_SOFT_STEP_LIMIT,
                  continuationCount: 8,
                },
              },
            }
          : session,
      ),
    }));

    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());

    expect(useChatStore.getState().sessions[0].run?.budget).toMatchObject({
      phase: "hard-limit",
      stopReason: "total-steps",
      totalSteps: AGENT_HARD_STEP_LIMIT,
    });
    expect(useChatStore.getState().consumeAutoContinuation(SESSION_ID)).toBe(
      false,
    );
  });

  it("does not turn a provider 429 into another autonomous continuation", () => {
    setPermissionMode("full-access");
    useChatStore.setState({ sessions: [sessionMeta()] });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());
    useChatStore.getState().patchAgentMeta(SESSION_ID, {
      status: "error",
      error: normalizeAiError({ statusCode: 429, message: "Rate limited" }),
    });

    useChatStore.getState().finishRun(SESSION_ID, "failed");

    expect(useChatStore.getState().consumeAutoContinuation(SESSION_ID)).toBe(
      false,
    );
    expect(useChatStore.getState().sessions[0].run?.state).toBe("failed");
  });
});

describe("run error state", () => {
  it("keeps recoverable tool validation inside the same Full Access run", () => {
    setPermissionMode("full-access");
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [sessionMeta()],
    });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    const startedAt = useChatStore.getState().sessions[0].run?.startedAt;
    const toolFailure = normalizeAiStreamPartError({
      name: "AI_InvalidToolInputError",
      toolName: "edit",
      message: "Invalid input for tool edit: Type validation failed",
    });

    expect(toolFailure.error.disposition).toBe("recoverable");
    expect(useChatStore.getState().sessions[0].run?.state).toBe("running");
    expect(getAgentMeta(SESSION_ID).error).toBeNull();

    useChatStore.getState().recordRunBatch(SESSION_ID, cappedBatch());
    expect(shouldAutomaticallySendSession(SESSION_ID, [])).toBe(true);
    expect(useChatStore.getState().sessions[0].run?.startedAt).toBe(startedAt);
  });

  it("keeps a retrying 429 running and clears the transient state on recovery", () => {
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [sessionMeta()],
    });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    const error = normalizeAiError(
      { statusCode: 429, message: "Rate limited" },
      { provider: "OpenRouter", disposition: "retrying" },
    );

    useChatStore.getState().setProviderRetry(SESSION_ID, {
      error,
      retryNumber: 1,
      maxRetries: 2,
    });

    expect(useChatStore.getState().sessions[0].run?.state).toBe("running");
    expect(getAgentMeta(SESSION_ID).status).toBe("retrying");
    expect(shouldPresentAiError(error, "running")).toBe(false);
    expect(shouldShowHeaderStop("running")).toBe(true);

    useChatStore.getState().clearProviderRetry(SESSION_ID);

    expect(getAgentMeta(SESSION_ID).providerRetry).toBeNull();
    expect(getAgentMeta(SESSION_ID).status).toBe("thinking");
    expect(useChatStore.getState().sessions[0].run?.state).toBe("running");
  });

  it.each([429, 503])(
    "records exhausted HTTP %i run failures while preserving active obligations",
    (statusCode) => {
      useChatStore.setState({
        activeSessionId: SESSION_ID,
        sessions: [sessionMeta()],
      });
      useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
      useTodosStore
        .getState()
        .setTodos(SESSION_ID, [
          { id: "active", title: "Keep working", status: "in_progress" },
        ]);
      const retrying = normalizeAiError(
        { statusCode, message: "Provider unavailable" },
        { provider: "OpenRouter", disposition: "retrying" },
      );
      useChatStore.getState().setProviderRetry(SESSION_ID, {
        error: retrying,
        retryNumber: 2,
        maxRetries: 2,
      });
      const terminal = normalizeAiError(
        { statusCode, message: "Provider unavailable" },
        { provider: "OpenRouter", disposition: "terminal" },
      );

      useChatStore.getState().finishRun(SESSION_ID, "failed", terminal);

      const state = useChatStore.getState();
      expect(state.sessions[0].run?.state).toBe("failed");
      expect(state.sessions[0].run?.error).toEqual(terminal);
      expect(getAgentMeta(SESSION_ID).status).toBe("error");
      expect(getAgentMeta(SESSION_ID).providerRetry).toBeNull();
      expect(shouldPresentAiError(getAgentMeta(SESSION_ID).error, "failed")).toBe(
        true,
      );
      expect(shouldShowHeaderStop("failed")).toBe(false);
      expect(shouldShowTodoStrip("failed", 1)).toBe(false);
      expect(useTodosStore.getState().bySession[SESSION_ID]).toEqual([
        { id: "active", title: "Keep working", status: "in_progress" },
      ]);
    },
  );

  it("lets Stop cancel a run while a provider retry is pending", async () => {
    const stop = vi.fn().mockResolvedValue(undefined);
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [sessionMeta()],
    });
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    useChatStore.getState().setProviderRetry(SESSION_ID, {
      error: normalizeAiError(
        { statusCode: 429, message: "Rate limited" },
        { provider: "OpenRouter", disposition: "retrying" },
      ),
      retryNumber: 1,
      maxRetries: 2,
    });
    chats.set(SESSION_ID, { stop, messages: [] } as unknown as Chat<UIMessage>);

    await cancelActiveRun();

    expect(stop).toHaveBeenCalledOnce();
    expect(useChatStore.getState().sessions[0].run?.state).toBe("cancelled");
    expect(getAgentMeta(SESSION_ID).providerRetry).toBeNull();
    expect(getAgentMeta(SESSION_ID).error).toBeNull();
  });

  it("persists a normalized failure on the session run", () => {
    const normalized = normalizeAiError(
      { statusCode: 503, message: "Service unavailable" },
      { provider: "OpenRouter" },
    );
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [
        {
          id: SESSION_ID,
          title: "Failed run",
          createdAt: 1,
          updatedAt: 1,
          run: { state: "running", startedAt: 1 },
        },
      ],
      runtimeBySession: {
        [SESSION_ID]: {
          ...getAgentMeta(SESSION_ID),
          status: "error",
          error: normalized,
        },
      },
    });

    useChatStore.getState().finishRun(SESSION_ID, "failed");

    expect(useChatStore.getState().sessions[0].run?.error).toEqual(normalized);
  });

  it("restores a persisted failure when switching sessions", () => {
    const normalized = normalizeAiError(new Error("Connection refused"), {
      provider: "Local endpoint",
      endpoint: "http://localhost:1234/v1",
    });
    chats.set(SESSION_ID, {} as Chat<UIMessage>);
    useChatStore.setState({
      activeSessionId: "other-session",
      sessions: [
        {
          id: SESSION_ID,
          title: "Failed run",
          createdAt: 1,
          updatedAt: 2,
          run: {
            state: "failed",
            startedAt: 1,
            endedAt: 2,
            error: normalized,
          },
        },
      ],
    });

    useChatStore.getState().switchSession(SESSION_ID);

    expect(getAgentMeta(SESSION_ID).error).toEqual(normalized);
    expect(getAgentMeta(SESSION_ID).status).toBe("error");
  });
});

describe("active todo lifecycle", () => {
  it.each([
    "completed",
    "cancelled",
    "interrupted",
    "failed",
  ] as const)("retains terminal plan evidence but hides the active strip when a run becomes %s", (terminalState) => {
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [
        {
          ...sessionMeta(),
          run: {
            state: "running",
            agentId: "builtin:coder",
            startedAt: 1,
          },
        },
      ],
    });
    useTodosStore.getState().setTodos(SESSION_ID, [
      { id: "done", title: "Done", status: "completed" },
      { id: "active", title: "Active", status: "in_progress" },
    ]);

    useChatStore.getState().finishRun(SESSION_ID, terminalState);

    expect(useTodosStore.getState().bySession[SESSION_ID]).toEqual([
      { id: "done", title: "Done", status: "completed" },
      { id: "active", title: "Active", status: "in_progress" },
    ]);
    expect(shouldShowTodoStrip(terminalState, 2)).toBe(false);
    expect(useChatStore.getState().sessions[0].run?.state).toBe(terminalState);
  });

  it("starts a fresh todo list only after acknowledging the new run", async () => {
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [
        {
          id: SESSION_ID,
          title: "Run",
          createdAt: 1,
          updatedAt: 1,
          run: {
            state: "completed",
            agentId: "builtin:coder",
            startedAt: 1,
            endedAt: 2,
          },
        },
      ],
    });
    useTodosStore
      .getState()
      .setTodos(SESSION_ID, [{ id: "old", title: "Old", status: "completed" }]);

    let acknowledge!: () => void;
    vi.mocked(saveSessionsList).mockReturnValueOnce(new Promise<void>((resolve) => {
      acknowledge = resolve;
    }));
    useChatStore.getState().beginRun(SESSION_ID, "builtin:coder");
    const startedAt = useChatStore.getState().sessions[0].run!.startedAt;
    expect(useTodosStore.getState().bySession[SESSION_ID]).toEqual([
      { id: "old", title: "Old", status: "completed" },
    ]);
    acknowledge();
    await awaitRunAdmission(SESSION_ID, startedAt);
    expect(useTodosStore.getState().bySession[SESSION_ID]).toEqual([]);
    useTodosStore
      .getState()
      .setTodos(SESSION_ID, [
        { id: "new", title: "New", status: "in_progress" },
      ]);
    expect(useTodosStore.getState().bySession[SESSION_ID]).toEqual([
      { id: "new", title: "New", status: "in_progress" },
    ]);
  });

  it("retains accepted todos if a stale renderer cannot commit its new run", async () => {
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [{ id: SESSION_ID, title: "Run", createdAt: 1, updatedAt: 1 }],
    });
    const accepted = [{ id: "obligation", title: "Unresolved", status: "in_progress" as const }];
    useTodosStore.getState().setTodos(SESSION_ID, accepted);
    vi.mocked(saveSessionsList).mockRejectedValueOnce(new Error("stale_session_source"));
    expect(useChatStore.getState().beginRun(SESSION_ID, "builtin:coder").ok).toBe(true);
    await expect(awaitRunAdmission(SESSION_ID, useChatStore.getState().sessions[0].run!.startedAt))
      .rejects.toThrow("stale_session_source");
    expect(useTodosStore.getState().bySession[SESSION_ID]).toEqual(accepted);
  });

  it("admits a follow-up only for the exact mission revision and retains prior mission lineage", async () => {
    const state = useChatStore.getState();
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      sessions: [{ id: SESSION_ID, title: "Run", createdAt: 1, updatedAt: 1 }],
    });
    const current = () => useChatStore.getState().sessions[0];
    expect(state.beginRun(SESSION_ID).ok).toBe(true);
    const first = current().mission;
    if (!first || !current().run) throw new Error("Missing first mission");
    await awaitRunAdmission(SESSION_ID, current().run?.startedAt ?? 0);
    state.finishRun(SESSION_ID, "interrupted");
    expect(state.beginRun(SESSION_ID, undefined, { missionIntent: {
      kind: "follow-up", id: first.id, revision: first.revision,
    }}).ok).toBe(true);
    await awaitRunAdmission(SESSION_ID, current().run?.startedAt ?? 0);
    const follow = current().mission;
    expect(follow).toMatchObject({ id: first.id, revision: 2, generation: 2 });
    state.finishRun(SESSION_ID, "completed");
    expect(state.beginRun(SESSION_ID, undefined, { missionIntent: {
      kind: "follow-up", id: first.id, revision: first.revision,
    }}).ok).toBe(false);
    expect(state.beginRun(SESSION_ID).ok).toBe(true);
    await awaitRunAdmission(SESSION_ID, current().run?.startedAt ?? 0);
    expect(current().mission).toMatchObject({ revision: 1, generation: 3 });
    expect(current().mission?.id).not.toBe(first.id);
    expect(current().missionHistory).toEqual([follow]);
  });
});

describe("peer communication continuation", () => {
  function prepare() {
    const session = sessionMeta();
    const budget = {
      ...createRunBudget("full-access"),
      totalSteps: 17,
      continuationCount: 2,
    };
    useChatStore.setState({
      sessions: [
        {
          ...session,
          run: {
            state: "running",
            startedAt: 12,
            agentId: session.profile.agentId,
            modelId: session.profile.modelId,
            peerTaskId: "peer",
            budget,
          },
        },
      ],
    });
    return budget;
  }
  it("resumes the original child generation without resetting used steps", async () => {
    const budget = prepare();
    const send = vi.fn().mockResolvedValue(undefined);
    chats.set(SESSION_ID, {
      status: "ready",
      sendMessage: send,
    } as unknown as Chat<UIMessage>);
    peerWaitingSessions.add(SESSION_ID);
    await sendPeerCommunicationToSession(SESSION_ID, "Bounded answer");
    expect(useChatStore.getState().sessions[0].run).toMatchObject({
      startedAt: 12,
      peerTaskId: "peer",
      budget: { totalSteps: budget.totalSteps, continuationCount: 3 },
    });
    expect(peerWaitingSessions.has(SESSION_ID)).toBe(false);
    expect(send).toHaveBeenCalledOnce();
  });
  it("makes source clarification tool-free and prevents automatic extra turns", async () => {
    prepare();
    const send = vi.fn(async () => {
      expect(
        sessionToolContext(SESSION_ID).toolContext.isPeerReplyOnly?.(),
      ).toBe(true);
      expect(shouldAutomaticallySendSession(SESSION_ID, [])).toBe(false);
    });
    chats.set(SESSION_ID, {
      status: "ready",
      sendMessage: send,
    } as unknown as Chat<UIMessage>);
    await sendPeerCommunicationToSession(SESSION_ID, "Question", true);
    expect(peerReplySessions.has(SESSION_ID)).toBe(false);
  });
  it.each([
    "cancelled",
    "failed",
    "interrupted",
  ] as const)("cannot revive a %s child", async (state) => {
    prepare();
    useChatStore.setState((current) => ({
      sessions: current.sessions.map((session) => ({
        ...session,
        run: session.run ? { ...session.run, state } : undefined,
      })),
    }));
    await expect(
      sendPeerCommunicationToSession(SESSION_ID, "Answer"),
    ).rejects.toThrow("no authorized");
  });
  it("rejects exhausted budgets, busy chats and changed recipient identity", async () => {
    prepare();
    chats.set(SESSION_ID, {
      status: "streaming",
    } as unknown as Chat<UIMessage>);
    await expect(
      sendPeerCommunicationToSession(SESSION_ID, "Answer"),
    ).rejects.toThrow("busy");
    await expect(
      sendPeerCommunicationToSession(SESSION_ID, "Answer", false, {
        agentId: "other",
        modelId: "other",
        workspaceId: "other",
        startedAt: 12,
      }),
    ).rejects.toThrow("recipient changed");
    const budget = createRunBudget("full-access");
    useChatStore.setState((current) => ({
      sessions: current.sessions.map((session) => ({
        ...session,
        run: session.run
          ? {
              ...session.run,
              budget: { ...budget, totalSteps: budget.hardStepLimit },
            }
          : undefined,
      })),
    }));
    await expect(
      sendPeerCommunicationToSession(SESSION_ID, "Answer"),
    ).rejects.toThrow("no authorized");
  });
});

describe("sendMessageToSession", () => {
  it.each(["completed", "failed", "cancelled", "interrupted"] as const)("does not reuse a %s run's removed checkout for future preparation", state => {
    const base = sessionMeta();
    useChatStore.setState({ sessions: [{ ...base, profile: { ...base.profile, agentId: "next-agent", workspaceRoot: "C:/work/clack", workspaceId: "local:c:/work/clack" },
      run: { state, startedAt: 1, agentId: "old-agent", workspaceId: "local:c:/work/clack", workspaceRoot: "C:/work/clack", checkoutRoot: "C:/removed/copy", checkoutId: "local:c:/removed/copy", mutationMode: "read-only" },
    }] });
    const context = sessionToolContext(SESSION_ID).toolContext;
    expect(context.getWorkspaceRoot()).toBe("C:/work/clack");
    expect(context.getWorkspaceId?.()).toBe("local:c:/work/clack");
    expect(context.getAgentId()).toBe("next-agent");
    expect(context.getMutationMode?.()).toBe("shared-write");
  });
  it("captures a peer run's workspace environment and isolated checkout", () => {
    useWorkspaceEnvStore.setState({ env: { kind: "wsl", distro: "Arch" } });
    const base = sessionMeta();
    const session = {
      ...base,
      profile: {
        ...base.profile,
        workspaceId: "local:c:/work/clack",
        workspaceRoot: "C:/work/clack",
      },
    };
    useChatStore.setState({ sessions: [session] });

    const started = useChatStore.getState().beginRun(SESSION_ID, undefined, {
      peerTaskId: "peer-a",
      mutationMode: "isolated-worktree",
      checkoutId: "local:c:/cache/worktree-a",
      checkoutRoot: "C:/cache/worktree-a",
      workspaceEnvironment: { kind: "local" },
    });

    expect(started).toEqual({ ok: true });
    expect(useChatStore.getState().sessions[0].run).toMatchObject({
      workspaceId: "local:c:/work/clack",
      workspaceRoot: "C:/work/clack",
      checkoutId: "local:c:/cache/worktree-a",
      checkoutRoot: "C:/cache/worktree-a",
      workspaceEnvironment: { kind: "local" },
      mutationMode: "isolated-worktree",
    });
  });

  it("sends to the existing conversation without opening the transcript", async () => {
    const sendMessage = vi.fn().mockResolvedValue(undefined);
    const chat = { sendMessage, messages: [] as UIMessage[] };
    chats.set(SESSION_ID, chat as unknown as Chat<UIMessage>);
    useChatStore.setState({
      activeSessionId: SESSION_ID,
      mini: { open: false, minimized: false },
      panelOpen: true,
      sessions: [sessionMeta()],
      apiKeys: {
        ...useChatStore.getState().apiKeys,
        openai: "test-key",
      },
    });

    const message = {
      role: "user" as const,
      parts: [{ type: "text" as const, text: "quick compact prompt" }],
    };
    await sendMessageToSession(SESSION_ID, message);

    expect(sendMessage).toHaveBeenCalledOnce();
    expect(sendMessage).toHaveBeenCalledWith();
    const sent = chat.messages[0];
    expect(sent).toMatchObject(message);
    expect(sent.id).toEqual(expect.any(String));
    expect(saveSessionsList).toHaveBeenCalledWith(
      expect.arrayContaining([expect.objectContaining({ mission: expect.objectContaining({ instructionIds: [sent.id] }) })]),
      expect.any(Array),
      { sessionId: SESSION_ID, message: sent },
    );
    expect(useChatStore.getState().activeSessionId).toBe(SESSION_ID);
    expect(useChatStore.getState().mini.open).toBe(false);
  });

  it("does not dispatch or publish an instruction before its durable acknowledgement, even when Stop wins", async () => {
    let release!: () => void;
    vi.mocked(saveSessionsList).mockReturnValueOnce(new Promise<void>((resolve) => { release = resolve; }));
    const chat = { messages: [] as UIMessage[], sendMessage: vi.fn().mockResolvedValue(undefined), stop: vi.fn().mockResolvedValue(undefined) };
    chats.set(SESSION_ID, chat as unknown as Chat<UIMessage>);
    useChatStore.setState({
      sessions: [sessionMeta()],
      apiKeys: { ...ORIGINAL_API_KEYS, openai: "test-key" },
    });
    vi.mocked(saveMessages).mockClear();
    const sending = sendMessageToSession(SESSION_ID, { text: "Retain the accepted objective" });
    const rejected = expect(sending).rejects.toThrow();
    expect(chat.messages).toEqual([]);
    expect(chat.sendMessage).not.toHaveBeenCalled();
    const stopping = cancelRun(SESSION_ID);
    release();
    await Promise.all([stopping, rejected]);
    expect(chat.sendMessage).not.toHaveBeenCalled();
    expect(chat.messages).toHaveLength(1);
    expect(chat.messages[0].parts).toEqual([{ type: "text", text: "Retain the accepted objective" }]);
    expect(useChatStore.getState().sessions[0].mission?.instructionIds).toEqual([chat.messages[0].id]);
    expect(useChatStore.getState().sessions[0].run?.state).toBe("cancelled");
    const run = useChatStore.getState().sessions[0].run!;
    expect(saveMessages).toHaveBeenCalledWith(SESSION_ID, chat.messages, {
      missionId: run.missionId, missionRevision: run.missionRevision,
      executionGeneration: run.executionGeneration, startedAt: run.startedAt,
    });
  });

  it("does not publish an optimistic original or dispatch after a rejected admission", async () => {
    vi.mocked(saveSessionsList).mockRejectedValueOnce(new Error("disk full"));
    const chat = { messages: [] as UIMessage[], sendMessage: vi.fn().mockResolvedValue(undefined) };
    chats.set(SESSION_ID, chat as unknown as Chat<UIMessage>);
    useChatStore.setState({
      sessions: [sessionMeta()],
      apiKeys: { ...ORIGINAL_API_KEYS, openai: "test-key" },
    });
    await expect(sendMessageToSession(SESSION_ID, { text: "Not acknowledged" })).rejects.toThrow("disk full");
    expect(chat.messages).toEqual([]);
    expect(chat.sendMessage).not.toHaveBeenCalled();
  });

  it("waits for durable peer admission and fences cancellation before actual SDK submission", async () => {
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    const onPeerAdmission = vi.fn(async () => gate);
    const chat = { messages: [] as UIMessage[], sendMessage: vi.fn().mockResolvedValue(undefined), stop: vi.fn().mockResolvedValue(undefined) };
    chats.set(SESSION_ID, chat as unknown as Chat<UIMessage>);
    useChatStore.setState({
      sessions: [{ ...sessionMeta(), profile: { ...sessionMeta().profile, workspaceId: "local:c:/work/clack", workspaceRoot: "C:/work/clack" } }],
      apiKeys: { ...ORIGINAL_API_KEYS, openai: "test-key" },
    });
    const sending = sendMessageToSession(SESSION_ID, {
      id: "peer-handoff:task", role: "user", parts: [{ type: "text", text: "Delegated task" }],
    }, { peerTaskId: "task", onPeerAdmission });
    const rejected = expect(sending).rejects.toThrow("Peer execution changed");
    try {
      await vi.waitFor(() => expect(onPeerAdmission).toHaveBeenCalledOnce());
      expect(onPeerAdmission).toHaveBeenCalledWith(expect.objectContaining({
        peerTaskId: "task", missionId: expect.any(String), executionGeneration: 1,
      }));
      expect(chat.messages[0]?.id).toBe("peer-handoff:task");
      expect(chat.sendMessage).not.toHaveBeenCalled();
      await cancelRun(SESSION_ID);
    } finally { release(); }
    await rejected;
    expect(chat.sendMessage).not.toHaveBeenCalled();
    expect(useChatStore.getState().sessions[0].run?.state).toBe("cancelled");
  });

  it("does not submit a peer run if its execution binding is not durably acknowledged", async () => {
    const chat = { messages: [] as UIMessage[], sendMessage: vi.fn().mockResolvedValue(undefined) };
    chats.set(SESSION_ID, chat as unknown as Chat<UIMessage>);
    useChatStore.setState({
      sessions: [{ ...sessionMeta(), profile: { ...sessionMeta().profile, workspaceId: "local:c:/work/clack", workspaceRoot: "C:/work/clack" } }],
      apiKeys: { ...ORIGINAL_API_KEYS, openai: "test-key" },
    });
    await expect(sendMessageToSession(SESSION_ID, {
      id: "peer-handoff:task", role: "user", parts: [{ type: "text", text: "Delegated task" }],
    }, { peerTaskId: "task", onPeerAdmission: async () => { throw new Error("peer ledger write failed"); } })).rejects.toThrow("peer ledger write failed");
    expect(chat.sendMessage).not.toHaveBeenCalled();
    expect(useChatStore.getState().sessions[0].run?.state).toBe("failed");
  });

  it("keeps compact submission free of transcript visibility actions", () => {
    const composer = readFileSync(
      join(process.cwd(), "src", "modules", "ai", "lib", "composer.tsx"),
      "utf8",
    );

    expect(composer).toContain("sendMessageToSession(sessionId");
    expect(composer).not.toContain("store.openMini()");
    expect(composer).not.toContain("revealTranscript");
  });
});

function setPermissionMode(mode: "ask" | "trusted-workspace" | "full-access") {
  usePreferencesStore.setState({
    agentPermissionProfiles: {
      "builtin:coder": { mode, categories: {} },
    },
  });
}

function sessionMeta(modelId = "gpt-5.4-mini") {
  return sessionMetaFor(SESSION_ID, modelId);
}

function sessionMetaFor(id: string, modelId: string) {
  return {
    id,
    title: "Run",
    createdAt: 1,
    updatedAt: 1,
    profileVersion: 1,
    profile: {
      agentId: "builtin:coder",
      modelId,
      workspaceId: null,
      workspaceRoot: null,
    },
  };
}

function pendingApproval(id: string, sessionId: string) {
  return {
    id,
    sessionId,
    toolName: "write_file",
    input: { path: "README.md" },
  };
}

function cappedBatch() {
  return {
    steps: AGENT_SOFT_STEP_LIMIT,
    hitSoftLimit: true,
    finishReason: "tool-calls",
  };
}
