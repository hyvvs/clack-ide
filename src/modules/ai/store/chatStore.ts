import type { Chat, UIMessage } from "@ai-sdk/react";
import { captureEffort } from "@/modules/ai/lib/reasoningEffort";
import { emitPreparationPhase } from "@/modules/ai/lib/preparationLifecycle";
import { create } from "zustand";
import {
  cancelSessionInference,
  sessionInference,
} from "@/modules/ai/lib/inferenceLifecycle";
import { usePreferencesStore } from "@/modules/settings/preferences";
import { setLastUsedAiSelection } from "@/modules/settings/store";
import {
  currentWorkspaceEnv,
  currentWorkspaceScopeKey,
  type WorkspaceEnv,
} from "@/modules/workspace";
import {
  DEFAULT_MODEL_ID,
  endpointIdFromCompatModel,
  isCompatModelId,
  providerNeedsKey,
  type ProviderId,
} from "../config";
import { flushTodoPersistence, useTodosStore } from "./todoStore";
import { admitMission, boundInstructionIds, sameExecution, type MissionIntent } from "../lib/missionIdentity";
import { restoreMissingInstructions } from "../lib/missionContext";
import { completionReviewForRun, type MissionCompletionReview } from "../lib/missionCompletion";
import { usePlanStore } from "./planStore";
import type { AgentUsage } from "../lib/agent";
import {
  EMPTY_PROVIDER_KEYS,
  type ProviderKeys,
  type CustomEndpointKeys,
} from "../lib/keyring";
import {
  createConversationProfile,
  deleteSessionData,
  deriveTitle,
  loadAll,
  loadMessages,
  loadOwnedRestorationSource,
  migrateSessionProfiles,
  newSessionId,
  saveActiveId,
  saveMessages,
  saveSessionsList,
  transcriptExecution,
  type TranscriptExecution,
  validateConversationProfileForRun,
  type SessionMeta,
  type SessionRunState,
} from "../lib/sessions";
import { useAgentsStore } from "./agentsStore";
import { pushRecentModel } from "../lib/modelPrefs";
import { providerForSelectedModel } from "../lib/providerRestore";
import {
  selfHostedTransportIdentity,
  selfHostedCredential,
} from "@/modules/ai/lib/selfHostedModels";
import {
  isManagedLocalSelectionId,
  resolveManagedLocalSelection,
} from "@/modules/ai/lib/managedLocalModels";
import {
  resolveModelTransportIdentity,
  type ModelTransportIdentity,
} from "../lib/savedProviderModels";
import {
  agentPermissionAuthoritySnapshot,
  clearChatPermissions,
  normalizeAgentPermissionProfile,
} from "../lib/permissions";
import type { NormalizedAiError } from "../lib/errors";
import {
  safeRunStopCause, unknownRunStop, type RunStopCause,
} from "../lib/runStopProvenance";
import {
  consumeAutoContinuation as consumeBudgetAutoContinuation,
  createRunBudget,
  createRunLoopTracker,
  autoContinueForPermissionMode,
  normalizeRunBudget,
  observeRunStep,
  recordRunBatch as recordBudgetBatch,
  resumeRunBudget,
  startRunBatch as startBudgetBatch,
  type RunBatchResult,
  type RunLoopTracker,
  type RunStepObservation,
} from "../lib/runBudget";
import { releaseWorkspaceWriteLeasesForSession } from "../lib/workspaceWriteLease";

export type Live = {
  getCwd: () => string | null;
  getTerminalContext: () => string | null;
  isActiveTerminalPrivate: () => boolean;
  injectIntoActivePty: (text: string) => boolean;
  getWorkspaceRoot: () => string | null;
  getActiveFile: () => string | null;
  openPreview: (url: string) => boolean;
  openWorkspaceFile?: (path: string) => void;
  openWorkspaceSourceControl?: () => void;
  spawnManagedAgent: (
    prompt: string,
    sessionId: string,
  ) => { tabId: number; leafId: number } | null;
  readLeafBuffer: (leafId: number) => string | null;
};

export type AgentRunStatus =
  | "idle"
  | "thinking"
  | "streaming"
  | "retrying"
  | "awaiting-approval"
  | "error";

export type ProviderRetryState = {
  error: NormalizedAiError;
  retryNumber: number;
  maxRetries: number;
};

export type AgentMeta = {
  completionReview?: MissionCompletionReview | null;
  retrievalNotice?: import("@/modules/ai/lib/conversationRetrieval").RetrievalNotice;
  status: AgentRunStatus;
  step: string | null;
  approvalsPending: number;
  error: NormalizedAiError | null;
  providerRetry: ProviderRetryState | null;
  tokens: AgentUsage;
  lastInputTokens: number;
  lastCachedTokens: number;
  hitStepCap: boolean;
  compactionNotice: {
    droppedCount: number;
    at: number;
    optimized?: import("@/modules/ai/lib/conversationCompaction").CompactionNotice;
  } | null;
};

const ZERO_USAGE: AgentUsage = {
  inputTokens: 0,
  outputTokens: 0,
  cachedInputTokens: 0,
};

const IDLE_META: AgentMeta = {
  status: "idle",
  step: null,
  approvalsPending: 0,
  error: null,
  providerRetry: null,
  tokens: ZERO_USAGE,
  lastInputTokens: 0,
  lastCachedTokens: 0,
  hitStepCap: false,
  compactionNotice: null,
};

export type MiniState = {
  open: boolean;
  minimized: boolean;
};

export type PendingToolApproval = {
  id: string;
  sessionId: string;
  toolName: string;
  input: Record<string, unknown>;
};

export type PendingSelection = {
  id: string;
  text: string;
  source: "terminal" | "editor";
};

export type ApprovalResponder = (approvalId: string, approved: boolean) => void;

type StoreState = {
  live: Live;
  setLive: (live: Live) => void;

  approvalRespondersBySession: Record<string, ApprovalResponder>;
  setApprovalResponder: (
    sessionId: string,
    fn: ApprovalResponder | null,
  ) => void;
  respondToApproval: (
    approvalId: string,
    approved: boolean,
    sessionId?: string,
  ) => void;

  apiKeys: ProviderKeys;
  setApiKeys: (keys: ProviderKeys) => void;
  setApiKey: (provider: ProviderId, key: string | null) => void;

  customEndpointKeys: CustomEndpointKeys;
  setCustomEndpointKeys: (keys: CustomEndpointKeys) => void;

  selectedModelId: string;
  setSelectedModelId: (id: string, persistSelection?: boolean) => void;
  setSessionModelId: (
    sessionId: string,
    modelId: string,
    persistSelection?: boolean,
  ) => boolean;

  mini: MiniState;
  openMini: () => void;
  minimizeMini: () => void;
  closeMini: () => void;
  toggleMini: () => void;
  showApprovalAttention: () => void;

  panelOpen: boolean;
  openPanel: () => void;
  closePanel: () => void;
  togglePanel: () => void;
  openExperience: () => void;

  focusSignal: number;
  pendingPrefill: string | null;
  focusInput: (prefill?: string | null) => void;
  consumePrefill: () => string | null;

  pendingSelections: PendingSelection[];
  attachSelection: (text: string, source: "terminal" | "editor") => void;
  consumeSelections: () => PendingSelection[];

  runtimeBySession: Record<string, AgentMeta>;
  patchAgentMeta: (sessionId: string, patch: Partial<AgentMeta>) => void;
  resetAgentMeta: (sessionId: string) => void;
  setProviderRetry: (id: string, retry: ProviderRetryState) => void;
  clearProviderRetry: (id: string) => void;

  pendingApprovalsBySession: Record<string, PendingToolApproval[]>;
  setPendingApprovals: (
    sessionId: string,
    approvals: PendingToolApproval[],
  ) => void;

  beginRun: (
    id: string,
    commandName?: string,
    options?: {
      peerTaskId?: string;
      checkoutId?: string;
      checkoutRoot?: string;
      mutationMode?: "read-only" | "shared-write" | "isolated-worktree";
      workspaceEnvironment?: WorkspaceEnv;
      missionIntent?: MissionIntent;
      instruction?: UIMessage;
    },
  ) => { ok: true } | { ok: false; reason: string };
  startRunBatch: (id: string) => { isLogicalContinuation: boolean };
  recordRunStepCompletion: (id: string) => void;
  recordRunStep: (id: string, observation: RunStepObservation) => void;
  recordPeerTaskStart: (id: string) => void;
  recordRunBatch: (id: string, result: RunBatchResult) => void;
  consumeAutoContinuation: (id: string) => boolean;
  resumeRun: (id: string, allowHardLimit: boolean) => boolean;
  finishRun: (
    id: string,
    state: Exclude<SessionRunState, "running">,
    error?: NormalizedAiError,
  ) => void;
  recordRunStop: (
    id: string, cause: RunStopCause, expectedStartedAt?: number,
  ) => void;

  // Sessions
  sessionsHydrated: boolean;
  observedRunStarts: Record<string, number>;
  sessions: SessionMeta[];
  activeSessionId: string | null;
  hydrateSessions: () => Promise<void>;
  newSession: () => string;
  switchSession: (id: string) => void;
  setSessionAgentId: (id: string, agentId: string) => boolean;
  bindSessionToCurrentWorkspace: (id: string) => boolean;
  deleteSession: (id: string) => void;
  renameSession: (id: string, title: string) => void;
  /** Persist messages of a session and bump its updatedAt + auto-title. */
  persistMessages: (id: string, messages: UIMessage[]) => void;
};

const NOOP_LIVE: Live = {
  getCwd: () => null,
  getTerminalContext: () => null,
  isActiveTerminalPrivate: () => false,
  injectIntoActivePty: () => false,
  getWorkspaceRoot: () => null,
  getActiveFile: () => null,
  openPreview: () => false,
  spawnManagedAgent: () => null,
  readLeafBuffer: () => null,
};

const CHATS_LRU_CAP = 8;
export const chats = new Map<string, Chat<UIMessage>>();
export const capturedProviderModelEvidence = new Map<
  string,
  NonNullable<ModelTransportIdentity["providerEvidence"]>
>();

export const capturedAgentPersonas = new Map<string, {
  agentId: string;
  startedAt: number;
  name: string;
  instructions: string;
}>();
// Ephemeral request configuration only. Credentials must never enter SessionRun.
export const capturedSelfHostedRuns = new Map<
  string,
  {
    keys: ProviderKeys;
    endpointKeys: CustomEndpointKeys;
    profiles: import("@/modules/ai/lib/selfHostedProfiles").SelfHostedState;
  }
>();

export function inferenceScopeForSession(sessionId: string) {
  const run = useChatStore
    .getState()
    .sessions.find((s) => s.id === sessionId)?.run;
  if (!run) return undefined;
  const endpoint = usePreferencesStore
    .getState()
    .selfHostedInference.endpoints.find(
      (e) => e.id === run.selfHosted?.endpointId,
    );
  return {
    sessionId,
    runId: `${sessionId}:${run.startedAt}`,
    label: endpoint
      ? `${run.transportModelId} / ${endpoint.alias}`
      : run.transportModelId,
    isCurrent: () => {
      const latest = useChatStore
        .getState()
        .sessions.find((s) => s.id === sessionId)?.run;
      return (
        latest?.state === "running" &&
        sameExecution(latest, run)
      );
    },
    onStop: (cause: RunStopCause) => {
      const latest = useChatStore.getState().sessions.find((s) => s.id === sessionId)?.run;
      if (!sameExecution(latest, run)) return;
      useChatStore.getState().recordRunStop(sessionId, cause, run.startedAt);
    },
  };
}

export const pendingEffortWrites = new Set<string>();

export function isModelSelectionLocked(
  sessionId: string | null,
  state: Pick<StoreState, "sessions"> = useChatStore.getState(),
): boolean {
  if (!sessionId) return false;
  const session = state.sessions.find((item) => item.id === sessionId);
  const status = chats.get(sessionId)?.status;
  return (
    !session ||
    pendingEffortWrites.has(sessionId) ||
    pendingInstructionCommits.has(sessionId) ||
    session.run?.state === "running" ||
    sessionInference(sessionId) !== null ||
    status === "submitted" ||
    status === "streaming"
  );
}

export function touchChat(id: string, c: Chat<UIMessage>) {
  if (chats.has(id)) chats.delete(id);
  chats.set(id, c);
  while (chats.size > CHATS_LRU_CAP) {
    const activeSessionId = useChatStore.getState().activeSessionId;
    const oldest = Array.from(chats.keys()).find((candidate) => {
      if (candidate === id || candidate === activeSessionId) return false;
      const run = useChatStore
        .getState()
        .sessions.find((session) => session.id === candidate)?.run;
      const status = chats.get(candidate)?.status;
      return (
        run?.state !== "running" &&
        status !== "submitted" &&
        status !== "streaming"
      );
    });
    if (!oldest) break;
    flushPersistEntry(oldest);
    void chats.get(oldest)?.stop();
    chats.delete(oldest);
  }
}
// Initial messages for a session, populated at hydration time and consumed
// when the matching Chat is constructed.
export const seedMessages = new Map<string, UIMessage[]>();
const runLoopTrackers = new Map<string, RunLoopTracker>();
const runAdmissions = new Map<string, { startedAt: number; ready: Promise<void> }>();
// An acknowledged original must reach the Chat even if Stop wins while
// metadata or Todo preparation is pending. This fence survives finishRun.
const pendingInstructionCommits = new Map<string, Promise<void>>();

/** A native live run loaded by a renderer is observational, not owned. */
export function isObservedRun(id: string): boolean {
  const state = useChatStore.getState();
  const run = state.sessions.find((session) => session.id === id)?.run;
  return run?.state === "running" && state.observedRunStarts[id] === run.startedAt;
}

export async function awaitRunAdmission(id: string, startedAt: number): Promise<void> {
  if (isObservedRun(id)) throw new Error("This run belongs to another renderer.");
  const admission = runAdmissions.get(id);
  if (admission?.startedAt === startedAt) await admission.ready;
}
const chargedBatchSteps = new Map<string, { startedAt: number; steps: number }>();

function permissionModeForAgent(agentId: string) {
  const profile =
    usePreferencesStore.getState().agentPermissionProfiles[agentId];
  return normalizeAgentPermissionProfile(profile).mode;
}

// Trailing debounce for per-token message persistence. Streaming fires
// `persistMessages` on every token; without this we'd JSON-serialize the
// full message array and round-trip to the store plugin per token, which
// stalls the UI. Flush on idle (status transition) via `flushPersist`.
const PERSIST_DEBOUNCE_MS = 300;
const pendingPersist = new Map<
  string,
  { latest: UIMessage[]; execution?: TranscriptExecution; timer: ReturnType<typeof setTimeout> }
>();

function sourceExecution(id: string): TranscriptExecution | undefined {
  return transcriptExecution(useChatStore.getState().sessions.find((session) => session.id === id)?.run);
}

function saveOwnedMessages(id: string, messages: UIMessage[], execution: TranscriptExecution | undefined): Promise<void> {
  return execution ? saveMessages(id, messages, execution) : saveMessages(id, messages);
}

function flushPersistEntry(id: string) {
  const entry = pendingPersist.get(id);
  if (!entry) return;
  clearTimeout(entry.timer);
  pendingPersist.delete(id);
  if (isObservedRun(id)) return;
  const current = chats.get(id)?.messages;
  if (current && current !== entry.latest) return;
  if (!hasCurrentInstruction(id, entry.latest)) return;
  void saveOwnedMessages(id, entry.latest, entry.execution).catch(console.error);
}

function hasCurrentInstruction(id: string, messages: UIMessage[]): boolean {
  const session = useChatStore.getState().sessions.find((item) => item.id === id);
  const ids = boundInstructionIds(session?.mission, session?.missionHistory);
  if (!ids.length) return true;
  const protectedIds = new Set(ids);
  // Avoid poisoning the owned write fence with a renderer projection missing
  // any historical admission. Native CAS still verifies exact original bytes.
  let index = 0;
  for (const message of messages) {
    if (protectedIds.has(message.id) && (message.id !== ids[index++] || message.role !== "user")) return false;
  }
  return index === ids.length;
}

export function flushPersist(id?: string): void {
  if (id) {
    flushPersistEntry(id);
    return;
  }
  for (const key of Array.from(pendingPersist.keys())) flushPersistEntry(key);
}

export async function persistCompactionSource(
  id: string,
  messages: UIMessage[],
): Promise<void> {
  if (isObservedRun(id)) throw new Error("This run belongs to another renderer.");
  const current = chats.get(id)?.messages;
  if (current && JSON.stringify(current) !== JSON.stringify(messages))
    throw new Error(
      "Conversation changed before context preparation; retry the request.",
    );
  const entry = pendingPersist.get(id);
  if (entry) {
    clearTimeout(entry.timer);
    pendingPersist.delete(id);
  }
  // Synchronize at preparation and stop boundaries; the React bridge may be gone.
  await saveOwnedMessages(id, messages, sourceExecution(id));
}

/** Restore only against the existing Chat's owned revision. Publish by the
 * normal CAS before changing the SDK transcript, and fence both awaits. */
export async function prepareOriginalCompactionSource(session: SessionMeta, originals: UIMessage[]): Promise<UIMessage[]> {
  const id = session.id;
  const ids = boundInstructionIds(session.mission, session.missionHistory);
  const present = new Set(originals.map(message => message.id));
  if (ids.every(instruction => present.has(instruction))) {
    if (!hasCurrentInstruction(id, originals)) throw new Error("Accepted instruction history is contradictory.");
    await persistCompactionSource(id, originals);
    return originals;
  }
  const chat = chats.get(id);
  const run = session.run;
  if (!chat || run?.state !== "running") throw new Error("No owned active conversation for instruction restoration.");
  const check = () => {
    const current = useChatStore.getState().sessions.find(item => item.id === id);
    if (chats.get(id) !== chat || isObservedRun(id) || current?.run?.state !== "running" ||
        !sameExecution(current.run, run) || JSON.stringify(chat.messages) !== JSON.stringify(originals))
      throw new Error("Conversation changed during instruction restoration.");
  };
  check();
  await awaitRunAdmission(id, run.startedAt);
  check();
  const durable = await loadOwnedRestorationSource(session);
  check();
  const restored = restoreMissingInstructions(originals, durable.messages, ids);
  durable.assertCurrent();
  const entry = pendingPersist.get(id);
  if (entry) {
    clearTimeout(entry.timer);
    pendingPersist.delete(id);
  }
  await saveOwnedMessages(id, restored, transcriptExecution(run));
  check();
  chat.messages = structuredClone(restored);
  return restored;
}

export async function chargeCompactionCall(
  id: string,
  startedAt: number,
): Promise<void> {
  const state = useChatStore.getState();
  const run = state.sessions.find((session) => session.id === id)?.run;
  const budget = run?.budget;
  if (
    isObservedRun(id) ||
    run?.state !== "running" ||
    run.startedAt !== startedAt ||
    !budget ||
    budget.totalSteps >= budget.hardStepLimit
  )
    throw new Error(
      "The logical run has no remaining context-preparation budget.",
    );
  const next = state.sessions.map((session) =>
    session.id === id
      ? {
          ...session,
          run: {
            ...run,
            budget: { ...budget, totalSteps: budget.totalSteps + 1 },
          },
        }
      : session,
  );
  useChatStore.setState({ sessions: next });
  await saveSessionsList(next, state.sessions);
}

export const useChatStore = create<StoreState>((set, get) => ({
  live: NOOP_LIVE,
  setLive: (live) => set({ live }),

  approvalRespondersBySession: {},
  setApprovalResponder: (sessionId, fn) =>
    set((state) => {
      const next = { ...state.approvalRespondersBySession };
      if (fn) next[sessionId] = fn;
      else delete next[sessionId];
      return { approvalRespondersBySession: next };
    }),
  respondToApproval: (approvalId, approved, explicitSessionId) => {
    const state = get();
    const sessionId =
      explicitSessionId ??
      Object.entries(state.pendingApprovalsBySession).find(([, approvals]) =>
        approvals.some((approval) => approval.id === approvalId),
      )?.[0];
    const fn = sessionId
      ? state.approvalRespondersBySession[sessionId]
      : undefined;
    if (fn) fn(approvalId, approved);
  },

  apiKeys: { ...EMPTY_PROVIDER_KEYS },
  setApiKeys: (keys) => set({ apiKeys: keys }),
  setApiKey: (provider, key) => {
    set({ apiKeys: { ...get().apiKeys, [provider]: key } });
  },

  customEndpointKeys: {},
  setCustomEndpointKeys: (keys) => set({ customEndpointKeys: keys }),

  selectedModelId: DEFAULT_MODEL_ID,
  setSelectedModelId: (id, persistSelection = true) => {
    const state = get();
    if (isModelSelectionLocked(state.activeSessionId, state)) return;
    const active = state.sessions.find(
      (session) => session.id === state.activeSessionId,
    );
    if (
      !persistSelection &&
      state.sessionsHydrated &&
      active?.profile?.modelId
    ) {
      set({ selectedModelId: active.profile.modelId });
      return;
    }
    const next = active
      ? state.sessions.map((session) =>
          session.id === active.id
            ? {
                ...session,
                profile: {
                  ...(session.profile ??
                    createConversationProfile({
                      agentId: useAgentsStore.getState().activeId,
                      modelId: id,
                      workspaceRoot: null,
                    })),
                  modelId: id,
                },
                updatedAt: Date.now(),
              }
            : session,
        )
      : state.sessions;
    set({ selectedModelId: id, sessions: next });
    if (active) void saveSessionsList(next, state.sessions);
    if (persistSelection) recordSelectedModelUse(id);
  },
  setSessionModelId: (sessionId, modelId, persistSelection = true) => {
    const state = get();
    const session = state.sessions.find((item) => item.id === sessionId);
    if (!session || isModelSelectionLocked(sessionId, state)) return false;
    const next = state.sessions.map((item) =>
      item.id === sessionId
        ? {
            ...item,
            profile: {
              ...(item.profile ??
                createConversationProfile({
                  agentId: useAgentsStore.getState().activeId,
                  modelId,
                  workspaceRoot: null,
                })),
              modelId,
            },
            updatedAt: Date.now(),
          }
        : item,
    );
    set({
      sessions: next,
      ...(state.activeSessionId === sessionId
        ? { selectedModelId: modelId }
        : {}),
    });
    void saveSessionsList(next, state.sessions);
    if (persistSelection) recordSelectedModelUse(modelId);
    return true;
  },

  mini: { open: false, minimized: false },
  openMini: () => set({ mini: { open: true, minimized: false } }),
  minimizeMini: () => set({ mini: { open: false, minimized: true } }),
  closeMini: () => set({ mini: { open: false, minimized: false } }),
  toggleMini: () =>
    set((state) => ({
      mini: state.mini.open
        ? { open: false, minimized: false }
        : { open: true, minimized: false },
    })),
  showApprovalAttention: () =>
    set((state) =>
      state.mini.minimized ? state : { mini: { open: true, minimized: false } },
    ),

  panelOpen: false,
  openPanel: () => set({ panelOpen: true }),
  closePanel: () => set({ panelOpen: false }),
  togglePanel: () => set((s) => ({ panelOpen: !s.panelOpen })),
  openExperience: () =>
    set((s) => ({
      mini: { open: true, minimized: false },
      panelOpen: true,
      focusSignal: s.focusSignal + 1,
    })),

  focusSignal: 0,
  pendingPrefill: null,
  focusInput: (prefill = null) =>
    set((s) => ({
      panelOpen: true,
      focusSignal: s.focusSignal + 1,
      pendingPrefill: prefill ?? null,
    })),
  consumePrefill: () => {
    const v = get().pendingPrefill;
    if (v != null) set({ pendingPrefill: null });
    return v;
  },

  pendingSelections: [],
  attachSelection: (text, source) => {
    const trimmed = text.trim();
    if (!trimmed) return;
    const id = `sel-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    set((s) => ({
      panelOpen: true,
      focusSignal: s.focusSignal + 1,
      pendingSelections: [
        ...s.pendingSelections,
        { id, text: trimmed, source },
      ],
    }));
  },
  consumeSelections: () => {
    const v = get().pendingSelections;
    if (v.length > 0) set({ pendingSelections: [] });
    return v;
  },

  runtimeBySession: {},
  patchAgentMeta: (sessionId, patch) =>
    set((state) => ({
      runtimeBySession: {
        ...state.runtimeBySession,
        [sessionId]: {
          ...(state.runtimeBySession[sessionId] ?? IDLE_META),
          ...patch,
        },
      },
    })),
  resetAgentMeta: (sessionId) =>
    set((state) => ({
      runtimeBySession: {
        ...state.runtimeBySession,
        [sessionId]: IDLE_META,
      },
    })),
  setProviderRetry: (id, retry) => {
    const state = get();
    const run = state.sessions.find((session) => session.id === id)?.run;
    if (run?.state !== "running") return;
    set((store) => ({
      runtimeBySession: {
        ...store.runtimeBySession,
        [id]: {
          ...(store.runtimeBySession[id] ?? IDLE_META),
          status: "retrying",
          step: null,
          error: null,
          providerRetry: retry,
        },
      },
    }));
  },
  clearProviderRetry: (id) => {
    const state = get();
    const run = state.sessions.find((session) => session.id === id)?.run;
    const runtime = state.runtimeBySession[id];
    if (!runtime?.providerRetry) return;
    set((store) => ({
      runtimeBySession: {
        ...store.runtimeBySession,
        [id]: {
          ...runtime,
          status: run?.state === "running" ? "thinking" : runtime.status,
          providerRetry: null,
        },
      },
    }));
  },

  pendingApprovalsBySession: {},
  setPendingApprovals: (sessionId, approvals) =>
    set((state) => ({
      pendingApprovalsBySession: {
        ...state.pendingApprovalsBySession,
        [sessionId]: approvals,
      },
    })),

  beginRun: (id, commandName, options) => {
    const session = get().sessions.find((item) => item.id === id);
    if (!session) return { ok: false, reason: "Chat session not found." };
    if (isModelSelectionLocked(id, get())) {
      return { ok: false, reason: "This chat is already running." };
    }
    const now = Math.max(Date.now(), (session.run?.startedAt ?? 0) + 1);
    let admission: ReturnType<typeof admitMission>;
    try {
      admission = admitMission(session.mission, session.missionHistory ?? [],
        options?.missionIntent ?? { kind: "new" }, now, options?.instruction?.id);
    } catch (error) {
      return { ok: false, reason: String(error) };
    }
    const profile =
      session.profile ??
      createConversationProfile({
        agentId: useAgentsStore.getState().activeId,
        modelId: get().selectedModelId,
        workspaceRoot: null,
      });
    const validation = options?.peerTaskId
      ? profile.workspaceId && profile.workspaceRoot
        ? { ok: true as const }
        : {
            ok: false as const,
            reason: "The peer chat is not bound to a workspace.",
          }
      : validateConversationProfileForRun(
          profile,
          get().live.getWorkspaceRoot(),
          currentWorkspaceScopeKey(),
        );
    if (!validation.ok) return validation;

    const { agentId, modelId, workspaceId, workspaceRoot } = profile;
    if (!agentId || !modelId) {
      return { ok: false, reason: "The chat identity is incomplete." };
    }
    const agent = useAgentsStore.getState().all().find((agent) => agent.id === agentId);
    if (!agent) {
      return {
        ok: false,
        reason: "This chat's agent no longer exists. Select another agent.",
      };
    }
    const preferences = usePreferencesStore.getState();
    let transportIdentity: ModelTransportIdentity;
    try {
      transportIdentity = resolveModelTransportIdentity(modelId, {
        selfHostedInference: preferences.selfHostedInference,
        customEndpoints: preferences.customEndpoints,
        savedProviderModels: preferences.savedProviderModels,
        lmstudioModelId: preferences.lmstudioModelId,
        mlxModelId: preferences.mlxModelId,
        ollamaModelId: preferences.ollamaModelId,
        openaiCompatibleBaseURL: preferences.openaiCompatibleBaseURL,
        openaiCompatibleModelId: preferences.openaiCompatibleModelId,
        openrouterModelId: preferences.openrouterModelId,
      });
      if (transportIdentity.selfHosted)
        selfHostedCredential(
          transportIdentity,
          get().apiKeys,
          get().customEndpointKeys,
        );
    } catch (error) {
      return { ok: false, reason: String(error) };
    }
    // Managed llama.cpp also needs an immutable native-fabric snapshot for
    // this run. It has no user endpoint or cloud key, but dropping the
    // full deployment identity here would make the stream guard fail closed
    // before it can reach the native process/epoch verification.
    if (transportIdentity.selfHosted || transportIdentity.managedLocal)
      capturedSelfHostedRuns.set(id, {
        keys: { ...get().apiKeys },
        endpointKeys: { ...get().customEndpointKeys },
        profiles: preferences.selfHostedInference,
      });
    else capturedSelfHostedRuns.delete(id);
    if (transportIdentity.providerEvidence)
      capturedProviderModelEvidence.set(id, structuredClone(transportIdentity.providerEvidence));
    else capturedProviderModelEvidence.delete(id);
    capturedAgentPersonas.set(id, { agentId, startedAt: now, name: agent.name, instructions: agent.instructions });
    const previous = get().sessions;
    const next = previous.map((session) =>
      session.id === id
        ? {
            ...session,
            ...admission,
            profileVersion: 1,
            profile,
            run: {
              state: "running" as const,
              missionId: admission.mission.id,
              missionRevision: admission.mission.revision,
              executionGeneration: admission.mission.generation,
              agentId,
              modelId,
              providerId: transportIdentity.providerId,
              transportModelId: transportIdentity.transportModelId,
              reasoning: captureEffort(
                modelId,
                transportIdentity,
                session.effortPreferences,
                preferences.selfHostedInference,
              ),
              ...(transportIdentity.selfHosted
                ? { selfHosted: transportIdentity.selfHosted }
                : {}),
              ...(transportIdentity.endpointBaseURL
                ? { endpointBaseURL: transportIdentity.endpointBaseURL }
                : {}),
              ...(transportIdentity.customEndpointId
                ? { customEndpointId: transportIdentity.customEndpointId }
                : {}),
              ...(workspaceId ? { workspaceId } : {}),
              ...(workspaceRoot ? { workspaceRoot } : {}),
              ...(options?.checkoutId
                ? { checkoutId: options.checkoutId }
                : {}),
              ...(options?.checkoutRoot
                ? { checkoutRoot: options.checkoutRoot }
                : {}),
              ...(options?.mutationMode
                ? { mutationMode: options.mutationMode }
                : {}),
              workspaceEnvironment:
                options?.workspaceEnvironment ?? currentWorkspaceEnv(),
              ...(commandName ? { commandName } : {}),
              ...(options?.peerTaskId
                ? { peerTaskId: options.peerTaskId }
                : {}),
              startedAt: now,
              agentPermissionAuthority: agentPermissionAuthoritySnapshot(id, agentId),
              budget: createRunBudget(permissionModeForAgent(agentId)),
            },
            updatedAt: now,
          }
        : session,
    );
    // Drain the preceding SDK tail before admitting the next instruction.
    // saveSessionsList captures that queued transcript acknowledgement.
    if (options?.instruction) flushPersistEntry(id);
    const runtime = get().runtimeBySession[id] ?? IDLE_META;
    set((state) => ({
      sessions: next,
      runtimeBySession: {
        ...state.runtimeBySession,
        [id]: {
          ...runtime,
          status: "thinking",
          step: null,
          approvalsPending: 0,
          error: null,
          providerRetry: null,
          retrievalNotice: undefined,
        },
      },
    }));
    runLoopTrackers.set(id, createRunLoopTracker());
    const instruction = options?.instruction;
    const committed = Promise.resolve(instruction
      ? saveSessionsList(next, previous, { sessionId: id, message: instruction })
      : saveSessionsList(next, previous)).then(() => {
      if (!instruction) return;
      const current = get().sessions.find((item) => item.id === id)?.run;
      const chat = chats.get(id);
      if (current?.startedAt === now && current.missionId === admission.mission.id &&
          current.executionGeneration === admission.mission.generation && chat &&
          !chat.messages.some((message) => message.id === instruction.id)) {
        chat.messages = [...chat.messages, instruction];
      }
    });
    if (instruction) {
      pendingInstructionCommits.set(id, committed);
      void committed.finally(() => {
        if (pendingInstructionCommits.get(id) === committed) pendingInstructionCommits.delete(id);
      }).catch(() => undefined);
    }
    const ready = committed.then(async () => {
      const ownerCurrent = () => {
        const run = get().sessions.find((item) => item.id === id)?.run;
        return run?.state === "running" && run.startedAt === now &&
          run.missionId === admission.mission.id &&
          run.executionGeneration === admission.mission.generation;
      };
      if (!ownerCurrent()) throw new Error("Run owner changed before preparation.");
      await flushTodoPersistence();
      await useTodosStore.getState().prepareMission(id, admission.mission.id, ownerCurrent);
      if (!ownerCurrent()) throw new Error("Run owner changed during preparation.");
    });
    runAdmissions.set(id, { startedAt: now, ready });
    void ready.catch(() => undefined);
    return { ok: true };
  },

  startRunBatch: (id) => {
    const session = get().sessions.find((item) => item.id === id);
    const run = session?.run;
    if (isObservedRun(id) || run?.state !== "running") {
      return { isLogicalContinuation: false };
    }
    const mode = permissionModeForAgent(run.agentId ?? "builtin:coder");
    const started = startBudgetBatch(normalizeRunBudget(run.budget, mode));
    chargedBatchSteps.set(id, { startedAt: run.startedAt, steps: 0 });
    const previous = get().sessions;
    const next = previous.map((item) =>
      item.id === id && item.run
        ? { ...item, run: { ...item.run, budget: started.budget,
            ...(run.agentRequestRecovery?.attempts
              ? {}
              : { agentPermissionAuthority: agentPermissionAuthoritySnapshot(id, run.agentId ?? "builtin:coder") }),
          } }
        : item,
    );
    set((state) => ({
      sessions: next,
      runtimeBySession: started.isLogicalContinuation
        ? {
            ...state.runtimeBySession,
            [id]: {
              ...(state.runtimeBySession[id] ?? IDLE_META),
              status: "thinking",
              step: "Continuing autonomously...",
              hitStepCap: false,
            },
          }
        : state.runtimeBySession,
    }));
    void saveSessionsList(next, previous);
    return { isLogicalContinuation: started.isLogicalContinuation };
  },

  recordRunStep: (id, observation) => {
    if (isObservedRun(id)) return;
    const run = get().sessions.find((item) => item.id === id)?.run;
    if (run?.state !== "running") return;
    const current = runLoopTrackers.get(id) ?? createRunLoopTracker();
    runLoopTrackers.set(id, observeRunStep(current, observation));
  },

  recordRunStepCompletion: (id) => {
    if (isObservedRun(id)) return;
    const run = get().sessions.find((item) => item.id === id)?.run;
    const batch = chargedBatchSteps.get(id);
    if (run?.state !== "running" || !run.budget || !batch || batch.startedAt !== run.startedAt) return;
    const budget = run.budget;
    batch.steps++;
    const previous = get().sessions;
    const next = previous.map(item => item.id === id && item.run?.startedAt === run.startedAt
      ? { ...item, run: { ...item.run, budget: { ...budget, totalSteps: budget.totalSteps + 1 } } }
      : item);
    set({ sessions: next });
    // A completed step is charged even when the *next* provider request fails
    // and SDK onFinish never runs. The existing serialized session store owns it.
    void saveSessionsList(next, previous);
  },

  recordPeerTaskStart: (id) => {
    if (isObservedRun(id)) return;
    const previous = get().sessions;
    const next = previous.map((session) =>
      session.id === id &&
      session.run?.state === "running" &&
      session.run.budget
        ? {
            ...session,
            run: {
              ...session.run,
              budget: {
                ...session.run.budget,
                peerTaskCount: session.run.budget.peerTaskCount + 1,
              },
            },
          }
        : session,
    );
    set({ sessions: next });
    void saveSessionsList(next, previous);
  },

  recordRunBatch: (id, result) => {
    if (isObservedRun(id)) return;
    const session = get().sessions.find((item) => item.id === id);
    const run = session?.run;
    if (run?.state !== "running") return;
    const mode = permissionModeForAgent(run.agentId ?? "builtin:coder");
    const tracker = runLoopTrackers.get(id) ?? createRunLoopTracker();
    const charged = chargedBatchSteps.get(id);
    const alreadyCharged = charged?.startedAt === run.startedAt ? charged.steps : 0;
    chargedBatchSteps.delete(id);
    const chargedBudget = normalizeRunBudget(run.budget, mode);
    const budget = result.finishReason === "error"
      ? { ...chargedBudget,
          // An errored provider request cannot complete the logical mission.
          // Completed steps have already been charged by onStepFinish.
          totalSteps: chargedBudget.totalSteps + Math.max(0, result.steps - alreadyCharged),
          lastFinishReason: "error", phase: "running" as const,
        }
      : recordBudgetBatch(
      normalizeRunBudget(run.budget, mode),
      { ...result, steps: Math.max(0, result.steps - alreadyCharged), repeatedFailureDetected: tracker.detected },
      mode,
    );
    const previous = get().sessions;
    const next = previous.map((item) =>
      item.id === id && item.run
        ? { ...item, run: { ...item.run, budget }, updatedAt: Date.now() }
        : item,
    );
    set((state) => ({
      sessions: next,
      runtimeBySession: {
        ...state.runtimeBySession,
        [id]: {
          ...(state.runtimeBySession[id] ?? IDLE_META),
          hitStepCap: budget.phase === "soft-limit",
          step:
            budget.phase === "auto-continue-pending"
              ? "Continuing autonomously..."
              : null,
        },
      },
    }));
    void saveSessionsList(next, previous);
  },

  consumeAutoContinuation: (id) => {
    if (isObservedRun(id)) return false;
    const session = get().sessions.find((item) => item.id === id);
    const run = session?.run;
    if (run?.state !== "running" || run.budget?.phase !== "auto-continue-pending") return false;
    const mode = permissionModeForAgent(run.agentId ?? "builtin:coder");
    if (!autoContinueForPermissionMode(mode)) {
      const budget = {
        ...run.budget,
        autoContinue: false,
        phase: "soft-limit" as const,
      };
      const previous = get().sessions;
      const next = previous.map((item) =>
        item.id === id && item.run
          ? { ...item, run: { ...item.run, budget } }
          : item,
      );
      set({ sessions: next });
      void saveSessionsList(next, previous);
      return false;
    }
    const budget = consumeBudgetAutoContinuation(run.budget);
    if (!budget) return false;
    const previous = get().sessions;
    const next = previous.map((item) =>
      item.id === id && item.run
        ? { ...item, run: { ...item.run, budget }, updatedAt: Date.now() }
        : item,
    );
    set((state) => ({
      sessions: next,
      runtimeBySession: {
        ...state.runtimeBySession,
        [id]: {
          ...(state.runtimeBySession[id] ?? IDLE_META),
          status: "thinking",
          step: "Continuing autonomously...",
          hitStepCap: false,
        },
      },
    }));
    void saveSessionsList(next, previous);
    return true;
  },

  resumeRun: (id, allowHardLimit) => {
    if (isObservedRun(id)) return false;
    const session = get().sessions.find((item) => item.id === id);
    const run = session?.run;
    if (run?.state !== "running" || !run.budget) return false;
    const budget = resumeRunBudget(run.budget, allowHardLimit);
    if (!budget) return false;
    if (allowHardLimit) {
      runLoopTrackers.set(id, createRunLoopTracker());
    }
    const previous = get().sessions;
    const next = previous.map((item) =>
      item.id === id && item.run
        ? { ...item, run: { ...item.run, budget }, updatedAt: Date.now() }
        : item,
    );
    set((state) => ({
      sessions: next,
      runtimeBySession: {
        ...state.runtimeBySession,
        [id]: {
          ...(state.runtimeBySession[id] ?? IDLE_META),
          status: "thinking",
          step: "Continuing...",
          hitStepCap: false,
        },
      },
    }));
    void saveSessionsList(next, previous);
    return true;
  },

  finishRun: (id, state, error) => {
    if (isObservedRun(id)) return;
    const current = get().sessions.find((session) => session.id === id);
    const currentRun = current?.run;
    if (currentRun?.state !== "running") return;
    // Capture the final SDK source while this renderer still owns the
    // execution. The native terminal CAS may review only that acknowledged
    // transcript revision. A failed tail write must never produce a proof.
    const chat = chats.get(id);
    const reviewReady = state === "completed" && currentRun.missionId && chat &&
      hasCurrentInstruction(id, chat.messages)
      ? Promise.all([persistCompactionSource(id, chat.messages), flushTodoPersistence()])
          .then(() => true, () => false)
      : undefined;
    capturedSelfHostedRuns.delete(id);
    capturedProviderModelEvidence.delete(id);
    capturedAgentPersonas.delete(id);
    const now = Date.now();
    const { stop: priorStop, ...runWithoutStop } = currentRun;
    const runError =
      state === "failed" || state === "interrupted"
        ? (error ?? get().runtimeBySession[id]?.error ?? currentRun.error)
        : undefined;
    const previous = get().sessions;
    const next = previous.map((session) =>
      session.id === id
        ? {
            ...session,
            run: {
              ...runWithoutStop,
              state,
              endedAt: now,
              ...(state === "completed" ? {} : {
                stop: priorStop ?? (state === "cancelled" ? unknownRunStop(now) : undefined),
              }),
              ...(runError ? { error: runError } : {}),
            },
            updatedAt: now,
          }
        : session,
    );
    set((store) => ({
      sessions: next,
      pendingApprovalsBySession: {
        ...store.pendingApprovalsBySession,
        [id]: [],
      },
      runtimeBySession: {
        ...store.runtimeBySession,
        [id]: {
          ...(store.runtimeBySession[id] ?? IDLE_META),
          status: state === "failed" ? ("error" as const) : ("idle" as const),
          step: null,
          approvalsPending: 0,
          error:
            state === "failed" || state === "interrupted"
              ? (runError ?? null)
              : null,
          providerRetry: null,
          completionReview: null,
        },
      },
    }));
    emitPreparationPhase({ sessionId: id, runId: `${id}:${currentRun.startedAt}` },
      state === "failed" ? "agent-run-failed"
      : state === "completed" ? "agent-run-completed"
      : state === "cancelled" ? "agent-run-cancelled"
      : "agent-run-interrupted");
    const ended = next.find(session => session.id === id)?.run;
    if (reviewReady && ended) {
      void saveSessionsList(next, previous, undefined, {
        sessionId: id,
        ready: reviewReady,
        onReview: (value) => {
          // A receipt for an earlier execution cannot change the state of
          // a follow-up, cancellation, recovery, or deleted session.
          const latest = get().sessions.find(session => session.id === id)?.run;
          if (latest !== ended) return;
          get().patchAgentMeta(id, { completionReview: completionReviewForRun(value, id, latest) });
        },
      }).catch(console.error);
    } else {
      void saveSessionsList(next, previous);
    }
    // Run termination changes the run, not the accepted Todo ledger. A
    // renderer that has not hydrated Todos must never save an empty plan.
    runLoopTrackers.delete(id);
    runAdmissions.delete(id);
    chargedBatchSteps.delete(id);
    releaseWorkspaceWriteLeasesForSession(id);
  },
  recordRunStop: (id, cause, expectedStartedAt) => {
    if (isObservedRun(id)) return;
    const safe = safeRunStopCause(cause);
    if (!safe) return;
    const run = get().sessions.find(s => s.id === id)?.run;
    if (run?.state !== "running" || run.stop ||
        (expectedStartedAt !== undefined && run.startedAt !== expectedStartedAt)) return;
    const at = Date.now();
    const previous = get().sessions;
    const next = previous.map(s => s.id === id
      ? { ...s, run: { ...run, stop: { ...safe, at } }, updatedAt: at }
      : s);
    set({ sessions: next });
    void saveSessionsList(next, previous);
  },

  sessionsHydrated: false,
  observedRunStarts: {},
  sessions: [],
  activeSessionId: null,

  hydrateSessions: async () => {
    if (get().sessionsHydrated) return;
    const { synchronizeModelSwitches } = await import(
      "@/modules/ai/store/modelSwitchSync"
    );
    await synchronizeModelSwitches();
    const loaded = await loadAll();
    const profiled = migrateSessionProfiles(loaded.sessions, {
      agentId: useAgentsStore.getState().activeId,
      modelId: get().selectedModelId,
    });
    // Only the native process owner can distinguish an interrupted previous
    // process from a live run in another renderer.
    const sessions = profiled.sessions;
    useTodosStore.getState().restoreMissionScopes(Object.fromEntries(
      sessions.map((session) => [session.id, session.mission?.id]),
    ));
    await Promise.all(
      sessions.filter((session) => session.run?.state === "interrupted")
        .map((session) => useTodosStore.getState().hydrate(session.id)),
    );
    if (profiled.changed) {
      await saveSessionsList(sessions, loaded.sessions);
    }

    // Reuse the most recent untitled "New chat" session if one exists from
    // the previous run — no point stacking empty placeholder sessions every
    // launch. Otherwise prepend a fresh one.
    const ownedActive = sessions.find((session) =>
      session.id === loaded.activeId &&
      (session.run?.state === "running" || session.run?.state === "interrupted"));
    const reusable = sessions[0]?.title === "New chat" ? sessions[0] : null;
    let nextSessions: SessionMeta[];
    let freshId: string;
    if (ownedActive) {
      nextSessions = sessions;
      freshId = ownedActive.id;
      const messages = await loadMessages(freshId, true);
      if (messages) seedMessages.set(freshId, messages);
    } else if (reusable) {
      nextSessions = sessions;
      freshId = reusable.id;
      const messages = await loadMessages(freshId, true);
      if (messages) seedMessages.set(freshId, messages);
    } else {
      freshId = newSessionId();
      const fresh: SessionMeta = {
        id: freshId,
        title: "New chat",
        createdAt: Date.now(),
        updatedAt: Date.now(),
        profileVersion: 1,
        profile: createConversationProfile({
          agentId: useAgentsStore.getState().activeId,
          modelId: get().selectedModelId,
          workspaceRoot: get().live.getWorkspaceRoot(),
        }),
      };
      nextSessions = [fresh, ...sessions];
      void saveSessionsList(nextSessions, sessions);
    }
    void saveActiveId(freshId);

    set({
      sessions: nextSessions,
      observedRunStarts: Object.fromEntries(sessions.flatMap((session) =>
        session.run?.state === "running" ? [[session.id, session.run.startedAt]] : [])),
      activeSessionId: freshId,
      sessionsHydrated: true,
      approvalRespondersBySession: {},
      pendingApprovalsBySession: {},
      selectedModelId:
        nextSessions.find((session) => session.id === freshId)?.profile
          ?.modelId ?? get().selectedModelId,
      runtimeBySession: Object.fromEntries(
        nextSessions.map((session) => [
          session.id,
          (session.run?.state === "failed" ||
            session.run?.state === "interrupted") &&
          session.run.error
            ? { ...IDLE_META, status: "error", error: session.run.error }
            : IDLE_META,
        ]),
      ),
    });
  },

  newSession: () => {
    const id = newSessionId();
    const meta: SessionMeta = {
      id,
      title: "New chat",
      createdAt: Date.now(),
      updatedAt: Date.now(),
      profileVersion: 1,
      profile: createConversationProfile({
        agentId: useAgentsStore.getState().activeId,
        modelId: get().selectedModelId,
        workspaceRoot: get().live.getWorkspaceRoot(),
      }),
    };
    const previous = get().sessions;
    const next = [meta, ...previous];
    set({
      sessions: next,
      activeSessionId: id,
      selectedModelId: meta.profile?.modelId ?? get().selectedModelId,
      runtimeBySession: { ...get().runtimeBySession, [id]: IDLE_META },
    });
    void saveSessionsList(next, previous);
    void saveActiveId(id);
    return id;
  },

  switchSession: (id) => {
    if (get().activeSessionId === id) return;
    if (!get().sessions.some((s) => s.id === id)) return;

    // Lazily seed the chat with persisted messages the first time we open
    // this session. Subsequent switches reuse the cached Chat instance.
    const flip = () => {
      const session = get().sessions.find((item) => item.id === id);
      const restoredError =
        session?.run?.state === "failed" ||
        session?.run?.state === "interrupted"
          ? (session.run.error ?? null)
          : null;
      set({
        activeSessionId: id,
        selectedModelId: session?.profile?.modelId ?? get().selectedModelId,
        runtimeBySession: {
          ...get().runtimeBySession,
          [id]:
            get().runtimeBySession[id] ??
            (restoredError
              ? { ...IDLE_META, status: "error", error: restoredError }
              : IDLE_META),
        },
      });
      void saveActiveId(id);
    };
    if (chats.has(id) || seedMessages.has(id)) {
      flip();
      return;
    }
    void loadMessages(id, true).then((m) => {
      if (m && !chats.has(id)) seedMessages.set(id, m);
      flip();
    });
  },

  setSessionAgentId: (id, agentId) => {
    const session = get().sessions.find((item) => item.id === id);
    if (!session || session.run?.state === "running") return false;
    const previous = get().sessions;
    const next = previous.map((item) =>
      item.id === id
        ? {
            ...item,
            profile: {
              ...(item.profile ??
                createConversationProfile({
                  agentId,
                  modelId: get().selectedModelId,
                  workspaceRoot: null,
                })),
              agentId,
            },
            updatedAt: Date.now(),
          }
        : item,
    );
    set({ sessions: next });
    void saveSessionsList(next, previous);
    return true;
  },

  bindSessionToCurrentWorkspace: (id) => {
    const session = get().sessions.find((item) => item.id === id);
    const workspaceRoot = get().live.getWorkspaceRoot();
    if (!session || session.run?.state === "running" || !workspaceRoot) {
      return false;
    }
    const profile = createConversationProfile({
      agentId: session.profile?.agentId ?? useAgentsStore.getState().activeId,
      modelId: session.profile?.modelId ?? get().selectedModelId,
      workspaceRoot,
    });
    const previous = get().sessions;
    const next = previous.map((item) =>
      item.id === id ? { ...item, profile, updatedAt: Date.now() } : item,
    );
    set({ sessions: next });
    void saveSessionsList(next, previous);
    return true;
  },

  deleteSession: (id) => {
    if (isObservedRun(id)) return;
    void cancelSessionInference(id, { source: "chat-disposal", reason: "session-deleted" });
    const previous = get().sessions;
    const remaining = previous.filter((s) => s.id !== id);
    chats.get(id)?.stop();
    chats.delete(id);
    seedMessages.delete(id);
    runLoopTrackers.delete(id);
    runAdmissions.delete(id);
    capturedSelfHostedRuns.delete(id);
    capturedProviderModelEvidence.delete(id);
    capturedAgentPersonas.delete(id);
    releaseWorkspaceWriteLeasesForSession(id);
    const pend = pendingPersist.get(id);
    if (pend) {
      clearTimeout(pend.timer);
      pendingPersist.delete(id);
    }
    const cleanup = async () => {
      await deleteSessionData(id);
      clearChatPermissions(id);
      const deleted = previous.find((session) => session.id === id);
      const missionIds = [...(deleted?.missionHistory ?? []), ...(deleted?.mission ? [deleted.mission] : [])]
        .map((mission) => mission.id);
      await useTodosStore.getState().clearSession(id, missionIds);
    };

    set((state) => {
      const pendingApprovalsBySession = {
        ...state.pendingApprovalsBySession,
      };
      const runtimeBySession = { ...state.runtimeBySession };
      const approvalRespondersBySession = {
        ...state.approvalRespondersBySession,
      };
      delete pendingApprovalsBySession[id];
      delete runtimeBySession[id];
      delete approvalRespondersBySession[id];
      return {
        pendingApprovalsBySession,
        runtimeBySession,
        approvalRespondersBySession,
      };
    });

    if (remaining.length === 0) {
      const fresh: SessionMeta = {
        id: newSessionId(),
        title: "New chat",
        createdAt: Date.now(),
        updatedAt: Date.now(),
        profileVersion: 1,
        profile: createConversationProfile({
          agentId: useAgentsStore.getState().activeId,
          modelId: get().selectedModelId,
          workspaceRoot: get().live.getWorkspaceRoot(),
        }),
      };
      set((state) => ({
        sessions: [fresh],
        activeSessionId: fresh.id,
        runtimeBySession: {
          ...state.runtimeBySession,
          [fresh.id]: IDLE_META,
        },
      }));
      void Promise.resolve(saveSessionsList([fresh], previous)).then(cleanup).catch(console.error);
      void saveActiveId(fresh.id);
      return;
    }

    const wasActive = get().activeSessionId === id;
    const nextActive = wasActive ? remaining[0].id : get().activeSessionId;
    const nextModel = wasActive
      ? (remaining.find((session) => session.id === nextActive)?.profile
          ?.modelId ?? get().selectedModelId)
      : get().selectedModelId;
    set({
      sessions: remaining,
      activeSessionId: nextActive,
      selectedModelId: nextModel,
    });
    void Promise.resolve(saveSessionsList(remaining, previous)).then(cleanup).catch(console.error);
    if (wasActive) void saveActiveId(nextActive);
  },

  renameSession: (id, title) => {
    const previous = get().sessions;
    const next = previous.map((s) =>
      s.id === id ? { ...s, title, updatedAt: Date.now() } : s,
    );
    set({ sessions: next });
    void saveSessionsList(next, previous);
  },

  persistMessages: (id, messages) => {
    if (isObservedRun(id)) return;
    if (!hasCurrentInstruction(id, messages)) return;
    const current = chats.get(id)?.messages;
    if (current && current !== messages) return;
    // Debounce the message-blob write so streaming doesn't pound the store.
    const existing = pendingPersist.get(id);
    if (existing) clearTimeout(existing.timer);
    const timer = setTimeout(() => {
      const entry = pendingPersist.get(id);
      if (!entry) return;
      pendingPersist.delete(id);
      if (isObservedRun(id)) return;
      const current = chats.get(id)?.messages;
      if (current && current !== entry.latest) return;
      if (!hasCurrentInstruction(id, entry.latest)) return;
      void saveOwnedMessages(id, entry.latest, entry.execution).catch(console.error);
    }, PERSIST_DEBOUNCE_MS);
    pendingPersist.set(id, { latest: messages, execution: sourceExecution(id), timer });

    // Update zustand session list only when the derived title actually
    // changes — otherwise we'd rewrite the sessions array (and trigger
    // re-renders + a store write) on every token.
    const sessions = get().sessions;
    const meta = sessions.find((s) => s.id === id);
    if (!meta) return;
    const isUntitled = !meta.title || meta.title === "New chat";
    if (!isUntitled) return;
    const nextTitle = deriveTitle(messages);
    if (nextTitle === meta.title) return;
    const next = sessions.map((s) =>
      s.id === id ? { ...s, title: nextTitle, updatedAt: Date.now() } : s,
    );
    set({ sessions: next });
    void saveSessionsList(next, sessions);
  },
}));

export function getAgentMeta(sessionId?: string | null): AgentMeta {
  const state = useChatStore.getState();
  const id = sessionId ?? state.activeSessionId;
  return id ? (state.runtimeBySession[id] ?? IDLE_META) : IDLE_META;
}

export function useActiveAgentMeta(): AgentMeta {
  return useChatStore((state) => {
    const id = state.activeSessionId;
    return id ? (state.runtimeBySession[id] ?? IDLE_META) : IDLE_META;
  });
}

export function getActiveProviderKey(): string | null {
  const { selectedModelId, apiKeys, customEndpointKeys } =
    useChatStore.getState();
  const preferences = usePreferencesStore.getState();
  try {
    const hosted = selfHostedTransportIdentity(
      selectedModelId,
      preferences.selfHostedInference,
    );
    if (hosted)
      return selfHostedCredential(hosted, apiKeys, customEndpointKeys) ?? null;
  } catch {
    return null;
  }
  if (isCompatModelId(selectedModelId)) {
    const eid = endpointIdFromCompatModel(selectedModelId);
    return customEndpointKeys[eid] ?? null;
  }
  const provider = providerForSelectedModel(
    selectedModelId,
    preferences.customEndpoints,
    preferences.savedProviderModels,
    preferences.selfHostedInference,
  );
  return provider ? (apiKeys[provider] ?? null) : null;
}

export function hasKeyForModel(modelId: string): boolean {
  // A Clack-owned deployment uses an ephemeral native runtime key, not a
  // user-configured cloud/OpenAI-compatible credential. Only an exactly
  // registered managed identity passes this credential-presence check;
  // the native route still independently enforces Ready, epoch, GGUF digest,
  // and deployment identity before admitting any inference request.
  if (isManagedLocalSelectionId(modelId)) {
    try {
      const selection = resolveManagedLocalSelection(
        usePreferencesStore.getState().selfHostedInference,
        modelId,
      );
      return selection.status === "available" || selection.status === "unavailable";
    } catch {
      return false;
    }
  }
  const { apiKeys } = useChatStore.getState();
  try {
    const hosted = selfHostedTransportIdentity(
      modelId,
      usePreferencesStore.getState().selfHostedInference,
    );
    if (hosted) {
      selfHostedCredential(
        hosted,
        apiKeys,
        useChatStore.getState().customEndpointKeys,
      );
      return true;
    }
  } catch {
    return false;
  }
  if (isCompatModelId(modelId)) {
    return true;
  }
  const preferences = usePreferencesStore.getState();
  const provider = providerForSelectedModel(
    modelId,
    preferences.customEndpoints,
    preferences.savedProviderModels,
  );
  if (!provider) return false;
  return providerNeedsKey(provider) ? !!apiKeys[provider] : true;
}

export function getChat(sessionId?: string): Chat<UIMessage> | undefined {
  if (sessionId) return chats.get(sessionId);
  const id = useChatStore.getState().activeSessionId;
  return id ? chats.get(id) : undefined;
}

export function stop(): void {
  void cancelActiveRun();
}

export function recordSelectedModelUse(modelId: string): void {
  const preferences = usePreferencesStore.getState();
  const provider = providerForSelectedModel(
    modelId,
    preferences.customEndpoints,
    preferences.savedProviderModels,
    preferences.selfHostedInference,
  );
  if (!provider) return;
  void pushRecentModel(modelId);
  void setLastUsedAiSelection(provider, modelId);
}

export function pendingApprovalIds(messages: readonly UIMessage[]): string[] {
  const ids: string[] = [];
  for (const message of messages) {
    if (message.role !== "assistant") continue;
    for (const part of message.parts) {
      const candidate = part as {
        state?: string;
        approval?: { id?: string };
      };
      if (candidate.state === "approval-requested" && candidate.approval?.id) {
        ids.push(candidate.approval.id);
      }
    }
  }
  return ids;
}

export async function cancelActiveRun(): Promise<void> {
  const id = useChatStore.getState().activeSessionId;
  if (!id) return;
  await cancelRun(id, { source: "explicit-user", reason: "user-stop" });
}

export async function cancelRun(
  id: string,
  cause: RunStopCause = { source: "unknown", reason: "cancel-requested" },
): Promise<void> {
  if (isObservedRun(id)) return;
  const state = useChatStore.getState();
  const instructionCommit = pendingInstructionCommits.get(id);
  state.recordRunStop(id, cause);
  const chat = chats.get(id);
  const pending = state.pendingApprovalsBySession[id] ?? [];
  const approvalIds =
    pending.length > 0
      ? pending.map((approval) => approval.id)
      : pendingApprovalIds(chat?.messages ?? []);
  const draining = cancelSessionInference(id, cause);
  state.finishRun(id, "cancelled");
  const stoppedRun = useChatStore
    .getState()
    .sessions.find((s) => s.id === id)?.run;
  for (const approvalId of approvalIds) {
    state.respondToApproval(approvalId, false, id);
  }
  await chat?.stop();
  await draining;
  // Do not publish a pre-admission transcript after the native transaction,
  // or publish any optimistic original if the commit was not acknowledged.
  if (instructionCommit) {
    try { await instructionCommit; } catch { return; }
  }
  const latest = useChatStore.getState();
  if (latest.sessions.find((s) => s.id === id)?.run !== stoppedRun) return;
  if (latest.activeSessionId === id) usePlanStore.getState().disable();
  latest.patchAgentMeta(id, {
    status: "idle",
    step: null,
    approvalsPending: 0,
    error: null,
  });
  if (chat?.messages && chats.get(id) === chat)
    await persistCompactionSource(id, chat.messages);
}

export async function interruptAllRunsForShutdown(): Promise<void> {
  const state = useChatStore.getState();
  const runningIds = state.sessions
    .filter((session) => session.run?.state === "running" && !isObservedRun(session.id))
    .map((session) => session.id);
  for (const id of runningIds) {
    state.recordRunStop(id, { source: "host-shutdown", reason: "host-shutdown" });
    const pending = state.pendingApprovalsBySession[id] ?? [];
    for (const approval of pending) {
      state.respondToApproval(approval.id, false, id);
    }
    state.finishRun(id, "interrupted");
    state.patchAgentMeta(id, {
      status: "idle",
      step: null,
      approvalsPending: 0,
      error: null,
      providerRetry: null,
    });
  }
  await Promise.allSettled(
    runningIds.map(async (id) => {
      const draining = cancelSessionInference(id, { source: "host-shutdown", reason: "host-shutdown" });
      await chats.get(id)?.stop();
      await draining;
      await pendingInstructionCommits.get(id);
      const chat = chats.get(id);
      if (chat?.messages) await persistCompactionSource(id, chat.messages);
      else flushPersist(id);
    }),
  );
}
