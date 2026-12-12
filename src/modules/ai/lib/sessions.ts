import type { UIMessage } from "@ai-sdk/react";
import { boundInstructionIds, type MissionIdentity } from "./missionIdentity";
import { canonicalJson } from "./canonicalJson";
import { invoke } from "@tauri-apps/api/core";
import type { NormalizedAiError } from "@/modules/ai/lib/errors";
import type { RunBudgetState } from "@/modules/ai/lib/runBudget";
import type { RunStopProvenance } from "@/modules/ai/lib/runStopProvenance";
import type { ProviderId } from "@/modules/ai/config";
import { workspacePermissionKey } from "@/modules/ai/lib/permissions";
import { normalizeWorkspacePath } from "@/modules/workspace";
import type { WorkspaceEnv } from "@/modules/workspace/env";
import {
  collectAttachmentContentIds,
  migrateLegacyDataUrlAttachments,
} from "@/modules/ai/lib/attachmentMessages";
import {
  reconcileAttachmentContent,
  type AttachmentReconcileResult,
} from "@/modules/ai/lib/attachmentStore";

export const SESSION_PROFILE_SCHEMA_VERSION = 1;

export type ConversationProfile = {
  agentId: string | null;
  modelId: string | null;
  workspaceId: string | null;
  workspaceRoot: string | null;
};

export type SessionMeta = {
  mission?: MissionIdentity;
  missionHistory?: MissionIdentity[];
  fallback?: import("@/modules/ai/lib/inferenceFallback").FallbackPolicy;
  effortPreferences?: import("@/modules/ai/lib/reasoningEffort").EffortPreferences;
  modelRevision?: number;
  targetContext?: unknown;
  id: string;
  title: string;
  createdAt: number;
  updatedAt: number;
  profileVersion?: number;
  profile?: ConversationProfile;
  run?: SessionRun;
};

export type SessionRunState =
  | "running"
  | "completed"
  | "failed"
  | "cancelled"
  | "interrupted";

export type RunMutationMode =
  | "read-only"
  | "shared-write"
  | "isolated-worktree";

export type SessionRun = {
  missionId?: string;
  missionRevision?: number;
  executionGeneration?: number;
  customTools?: {
    revision: number | null;
    versions: import("@/modules/ai/lib/customTools").CapturedToolVersion[];
    unavailable: boolean;
  };
  reasoning?: import("@/modules/ai/lib/reasoningEffort").EffortCapture;
  state: SessionRunState;
  agentId?: string;
  modelId?: string;
  workspaceId?: string;
  workspaceRoot?: string;
  checkoutId?: string;
  checkoutRoot?: string;
  mutationMode?: RunMutationMode;
  workspaceEnvironment?: WorkspaceEnv;
  providerId?: ProviderId;
  transportModelId?: string;
  endpointBaseURL?: string;
  customEndpointId?: string;
  selfHosted?: import("@/modules/ai/lib/savedProviderModels").ModelTransportIdentity["selfHosted"];
  peerTaskId?: string;
  commandName?: string;
  startedAt: number;
  budget?: RunBudgetState;
  endedAt?: number;
  stop?: RunStopProvenance;
  error?: NormalizedAiError;
  recoveryAttempts?: number;
  /** Non-secret authority captured at the original provider batch boundary. */
  agentPermissionAuthority?: string;
  /** One bounded new provider segment within this same logical Agent run. */
  agentRequestRecovery?: import("./agentRequestRecovery").AgentRequestFailureRecovery;
};

const KEY_SESSIONS = "sessions";
const KEY_ACTIVE = "activeId";
const messagesKey = (id: string) => `messages:${id}`;

const sourceWrites = new Map<string, Promise<void>>();
let metadataWriteFailure: Error | undefined;

export type TranscriptExecution = {
  missionId: string;
  missionRevision: number;
  executionGeneration: number;
  startedAt: number;
};
export function transcriptExecution(run: SessionRun | undefined): TranscriptExecution | undefined {
  if (!run?.missionId) return undefined;
  if (run.missionRevision === undefined || run.executionGeneration === undefined)
    throw new Error("Transcript execution identity is incomplete.");
  return { missionId: run.missionId, missionRevision: run.missionRevision,
    executionGeneration: run.executionGeneration, startedAt: run.startedAt };
}
type TranscriptBase = { revision: number; legacyMessages?: UIMessage[] };
type TranscriptWriter = {
  base: TranscriptBase;
  tail?: { base: TranscriptBase; ready: Promise<void> };
  failure?: Error;
};
const transcriptWriters = new Map<string, TranscriptWriter>();
// An observation may carry its native source, but only the Chat consuming
// that exact hydrated array adopts it as its write base.
const transcriptSources = new WeakMap<UIMessage[], TranscriptBase>();
export function adoptTranscriptSource(id: string, messages: UIMessage[] | undefined): void {
  if (transcriptWriters.get(id)?.tail)
    throw new Error("Previous transcript publication is still pending.");
  transcriptWriters.set(id, { base: (messages && transcriptSources.get(messages)) ?? { revision: 0 } });
}

/** Observe an independently reread native source only at our already owned
 * revision. Never promote a newer observation to the writer's predecessor. */
export async function loadOwnedRestorationSource(session: SessionMeta): Promise<{
  messages: UIMessage[];
  assertCurrent: () => void;
}> {
  const writer = transcriptWriters.get(session.id);
  if (!writer || writer.tail || writer.failure || session.run?.state !== "running" || !session.mission)
    throw new Error("No acknowledged owned transcript for instruction restoration.");
  const base = writer.base;
  const assertCurrent = () => {
    if (transcriptWriters.get(session.id) !== writer || writer.base !== base || writer.tail || writer.failure)
      throw new Error("Instruction restoration source changed or belongs to another execution.");
  };
  const snapshot = await invoke<{
    sessionId: string; mission: SessionMeta["mission"]; missionHistory: SessionMeta["missionHistory"];
    execution: TranscriptExecution; revision: number; messages: UIMessage[];
  }>("conversation_session_get", { key: `mission-restoration:${session.id}` });
  assertCurrent();
  if (snapshot?.sessionId !== session.id || snapshot.revision !== base.revision ||
      canonicalJson(snapshot.mission) !== canonicalJson(session.mission) ||
      canonicalJson(snapshot.missionHistory ?? []) !== canonicalJson(session.missionHistory ?? []) ||
      canonicalJson(snapshot.execution) !== canonicalJson(transcriptExecution(session.run)) ||
      !Array.isArray(snapshot.messages))
    throw new Error("Instruction restoration source changed or belongs to another execution.");
  return { messages: snapshot.messages, assertCurrent };
}

function commitTranscript(
  id: string,
  write: (expected: TranscriptBase, preceding: Promise<void> | undefined) => Promise<void>,
): Promise<void> {
  let writer = transcriptWriters.get(id);
  if (!writer) {
    writer = { base: { revision: 0 } };
    transcriptWriters.set(id, writer);
  }
  const expected = writer.tail?.base ?? writer.base;
  if (!Number.isSafeInteger(expected.revision + 1))
    return Promise.reject(new Error("Transcript revision exhausted."));
  const base = { revision: expected.revision + 1 };
  const current = writer;
  const ready = write(expected, writer.tail?.ready).then(() => {
    current.base = base;
    current.failure = undefined;
  }).catch((error) => {
    current.failure = new Error(`Transcript was not acknowledged: ${String(error)}`);
    throw error;
  }).finally(() => {
    if (current.tail?.ready === ready) current.tail = undefined;
  });
  writer.tail = { base, ready };
  return ready;
}

export async function awaitSessionWrites(id: string): Promise<void> {
  // Drain writes appended while a previous IPC is settling. A settled rejected
  // metadata write must not become an apparently successful admission fence.
  for (;;) {
    const metadata = sourceWrites.get(KEY_SESSIONS);
    const messages = sourceWrites.get(messagesKey(id));
    const transcript = transcriptWriters.get(id)?.tail?.ready;
    await metadata;
    await messages;
    await transcript;
    if ((!sourceWrites.has(KEY_SESSIONS) || sourceWrites.get(KEY_SESSIONS) === metadata) &&
        (!sourceWrites.has(messagesKey(id)) || sourceWrites.get(messagesKey(id)) === messages) &&
        (!transcriptWriters.get(id)?.tail || transcriptWriters.get(id)?.tail?.ready === transcript)) break;
  }
  if (metadataWriteFailure) throw metadataWriteFailure;
  const failure = transcriptWriters.get(id)?.failure;
  if (failure) throw failure;
}

function writeSource(key: string, write: () => Promise<void>): Promise<void> {
  const previous = sourceWrites.get(key) ?? Promise.resolve();
  const next = previous.catch(() => undefined).then(write);
  sourceWrites.set(key, next);
  void next
    .finally(() => {
      if (sourceWrites.get(key) === next) sourceWrites.delete(key);
    })
    .catch(() => undefined);
  return next;
}

export type LoadedSessions = {
  sessions: SessionMeta[];
  activeId: string | null;
  attachmentContentIds: string[];
};

export function createConversationProfile(input: {
  agentId: string | null;
  modelId: string | null;
  workspaceRoot: string | null;
  workspaceEnvironment?: string;
}): ConversationProfile {
  const root = input.workspaceRoot?.trim()
    ? normalizeWorkspacePath(input.workspaceRoot)
    : null;
  return {
    agentId: nonEmpty(input.agentId),
    modelId: nonEmpty(input.modelId),
    workspaceId: root
      ? workspacePermissionKey(root, input.workspaceEnvironment)
      : null,
    workspaceRoot: root,
  };
}

export function workspaceEnvironmentFromId(
  workspaceId: string | null | undefined,
): WorkspaceEnv | null {
  if (!workspaceId) return null;
  if (workspaceId.startsWith("local:")) return { kind: "local" };
  const wsl = /^wsl:([^:]+):/.exec(workspaceId);
  return wsl?.[1] ? { kind: "wsl", distro: wsl[1] } : null;
}

export function migrateSessionProfiles(
  sessions: readonly SessionMeta[],
  defaults: { agentId: string; modelId: string },
): { sessions: SessionMeta[]; changed: boolean } {
  let changed = false;
  const migrated = sessions.map((session) => {
    const raw = session as SessionMeta & {
      profile?: Partial<ConversationProfile>;
      profileVersion?: number;
    };
    const hasCurrentProfile =
      raw.profileVersion === SESSION_PROFILE_SCHEMA_VERSION && !!raw.profile;
    const profile =
      hasCurrentProfile && raw.profile
        ? normalizeConversationProfile(raw.profile)
        : createConversationProfile({
            agentId: defaults.agentId,
            modelId: defaults.modelId,
            workspaceRoot: null,
          });
    const next = {
      ...session,
      profileVersion: SESSION_PROFILE_SCHEMA_VERSION,
      profile,
    };
    if (
      !hasCurrentProfile ||
      JSON.stringify(next) !== JSON.stringify(session)
    ) {
      changed = true;
    }
    return next;
  });
  return { sessions: migrated, changed };
}

export function validateConversationProfileForRun(
  profile: ConversationProfile,
  currentWorkspaceRoot: string | null,
  workspaceEnvironment?: string,
): { ok: true } | { ok: false; reason: string } {
  if (!profile.agentId) {
    return { ok: false, reason: "This chat has no agent selected." };
  }
  if (!profile.modelId) {
    return { ok: false, reason: "This chat has no model selected." };
  }
  if (!profile.workspaceId || !profile.workspaceRoot) {
    if (!currentWorkspaceRoot) return { ok: true };
    return {
      ok: false,
      reason: "Bind this chat to the current workspace before starting a run.",
    };
  }
  if (!currentWorkspaceRoot) {
    return {
      ok: false,
      reason: "Open the workspace owned by this chat before starting a run.",
    };
  }
  const current = createConversationProfile({
    agentId: profile.agentId,
    modelId: profile.modelId,
    workspaceRoot: currentWorkspaceRoot,
    workspaceEnvironment,
  });
  if (current.workspaceId !== profile.workspaceId) {
    return {
      ok: false,
      reason: `This chat belongs to ${profile.workspaceRoot}. Switch back or create a new chat in the current workspace.`,
    };
  }
  return { ok: true };
}

function normalizeConversationProfile(
  value: Partial<ConversationProfile>,
): ConversationProfile {
  const root = nonEmpty(value.workspaceRoot);
  const workspaceId = nonEmpty(value.workspaceId);
  return {
    agentId: nonEmpty(value.agentId),
    modelId: nonEmpty(value.modelId),
    workspaceId: root && workspaceId ? workspaceId : null,
    workspaceRoot: root && workspaceId ? normalizeWorkspacePath(root) : null,
  };
}

function nonEmpty(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value.trim() : null;
}

export async function loadAll(): Promise<LoadedSessions> {
  // One IPC roundtrip via entries() rather than two parallel get()s. Per-
  // session messages are loaded lazily via `loadMessages` only when a
  // session is opened, so cold boot stays at a single store call.
  const entries = await invoke<[string, unknown][]>(
    "conversation_session_entries",
  );
  let sessions: SessionMeta[] | undefined;
  let activeId: string | null | undefined;
  const attachmentContentIds = new Set<string>();
  for (const [k, v] of entries) {
    if (k === KEY_SESSIONS) sessions = v as SessionMeta[];
    else if (k === KEY_ACTIVE) activeId = v as string | null;
    else if (k.startsWith("messages:")) {
      for (const id of collectAttachmentContentIds(v)) {
        attachmentContentIds.add(id);
      }
    }
  }
  return {
    sessions: sessions ?? [],
    activeId: activeId ?? null,
    attachmentContentIds: [...attachmentContentIds],
  };
}

export function recoverInterruptedSessions(
  sessions: readonly SessionMeta[],
  now = Date.now(),
): { sessions: SessionMeta[]; interruptedIds: string[] } {
  const interruptedIds: string[] = [];
  const recovered = sessions.map((session) => {
    if (session.run?.state !== "running") return session;
    interruptedIds.push(session.id);
    return {
      ...session,
      run: { ...session.run, state: "interrupted" as const, endedAt: now },
    };
  });
  return { sessions: recovered, interruptedIds };
}

/** Unmodified native session-source JSON for a LIVE same-run checkpoint, before
 * the restart-only interrupted-answer projection. This is the native session
 * store's write-through cached value, not an independent disk attestation.
 * The owned Chat's checkpoint hash must not cover a transformed restart view. */
export async function loadExactStoredMessages(id: string): Promise<UIMessage[] | null> {
  return invoke<UIMessage[] | null>(
    "conversation_session_get",
    { key: messagesKey(id) },
  );
}

export async function loadMessages(id: string, forChat = false): Promise<UIMessage[] | null> {
  if (forChat) await transcriptWriters.get(id)?.tail?.ready.catch(() => undefined);
  const source = forChat
    ? await invoke<{ revision: number; messages: UIMessage[] | null }>("conversation_session_get", { key: `transcript:${id}` })
    : undefined;
  if (forChat && (!source || !Number.isSafeInteger(source.revision) || source.revision < 0 ||
      (source.messages !== null && !Array.isArray(source.messages)) ||
      (source.revision !== 0 && source.messages === null)))
    throw new Error("Invalid native transcript snapshot.");
  const messages = source ? source.messages : await loadExactStoredMessages(id);
  if (!messages) return null;
  // Migration is a legacy representation rewrite, not authority to change
  // a mission-bound original. Only read metadata when legacy files exist.
  const hasLegacyFiles = forChat && messages.some((message) => message.parts.some((part) =>
    part.type === "file" && part.url.startsWith("data:")));
  const meta = hasLegacyFiles
    ? (await invoke<SessionMeta[] | null>("conversation_session_get", { key: KEY_SESSIONS }))
        ?.find((session) => session.id === id)
    : undefined;
  const migrated = hasLegacyFiles ? await migrateLegacyDataUrlAttachments(messages, undefined,
    new Set(boundInstructionIds(meta?.mission, meta?.missionHistory))) : { messages };
  const { recoverAnswerMessages } = await import("@/modules/ai/lib/answerContinuation");
  const restored = recoverAnswerMessages(migrated.messages);
  if (source) transcriptSources.set(restored, { revision: source.revision,
    ...(source.revision === 0 ? { legacyMessages: structuredClone(messages) } : {}) });
  return restored;
}

export function saveSessionsList(sessions: SessionMeta[], expected: SessionMeta[],
  admission?: { sessionId: string; message: UIMessage },
  completion?: { sessionId: string; ready: Promise<boolean>; onReview: (value: unknown) => void }): Promise<void> {
  // Capture the caller's actual pre-mutation source, not a later observation
  // of native state. Both values are frozen at enqueue, not dispatch time.
  const value = structuredClone(sessions);
  const base = structuredClone(expected);
  const source = admission && structuredClone(admission);
  const completionWriter = completion && transcriptWriters.get(completion.sessionId);
  const completionBase = completionWriter?.tail?.base ?? completionWriter?.base;
  const write = (expectedTranscript?: TranscriptBase, precedingMessages?: Promise<void>) => writeSource(KEY_SESSIONS, async () => {
    let result: unknown = null;
    try {
      await precedingMessages;
      const requestReview = completion && !source && await completion.ready.catch(() => false) &&
        completionWriter && completionBase && transcriptWriters.get(completion.sessionId) === completionWriter &&
        completionWriter.base === completionBase && !completionWriter.tail && !completionWriter.failure;
      const review = await invoke<unknown>("conversation_source_set", { key: KEY_SESSIONS, value, expected: base,
        ...(source && expectedTranscript ? { admission: { ...source,
          expectedTranscriptRevision: expectedTranscript.revision,
          ...(expectedTranscript.legacyMessages ? { expectedLegacyMessages: expectedTranscript.legacyMessages } : {}),
        } } : {}),
        ...(requestReview ? { completion: { sessionId: completion.sessionId, transcriptRevision: completionBase.revision } } : {}) });
      metadataWriteFailure = undefined;
      result = requestReview ? review : null;
    } catch (error) {
      metadataWriteFailure = new Error(`Session metadata was not acknowledged: ${String(error)}`);
      throw error;
    }
    // A renderer consumer cannot undo an already acknowledged native write.
    completion?.onReview(result);
  });
  return source ? commitTranscript(source.sessionId, write) : write();
}

export async function saveActiveId(id: string | null): Promise<void> {
  await writeSource(KEY_ACTIVE, () =>
    invoke("conversation_session_active", { id }),
  );
}

export async function saveMessages(
  id: string,
  messages: UIMessage[],
  execution?: TranscriptExecution,
): Promise<void> {
  const value = structuredClone(messages);
  const owner = execution && structuredClone(execution);
  const metadata = sourceWrites.get(KEY_SESSIONS);
  await commitTranscript(id, (expected, preceding) => writeSource(messagesKey(id), async () => {
    await preceding;
    await metadata;
    await invoke("conversation_source_set", {
      key: messagesKey(id),
      value,
      expected: { ...expected, ...(owner ? { execution: owner } : {}) },
    });
  }));
}

export async function deleteSessionData(id: string): Promise<void> {
  await writeSource(messagesKey(id), () =>
    invoke("conversation_source_delete", { sessionId: id }),
  );
  transcriptWriters.delete(id);
  await reconcilePersistedAttachmentContent();
}

export async function reconcilePersistedAttachmentContent(
  additionalRetainIds?: readonly string[],
): Promise<AttachmentReconcileResult> {
  const entries = await invoke<[string, unknown][]>(
    "conversation_session_entries",
  );
  const retained = new Set<string>();
  for (const [key, value] of entries) {
    if (!key.startsWith("messages:")) continue;
    for (const id of collectAttachmentContentIds(value)) retained.add(id);
  }
  if (additionalRetainIds) {
    for (const id of additionalRetainIds) retained.add(id);
  } else {
    const { collectPeerTaskContentIds, readPeerTasks } = await import(
      "./peerTasks"
    );
    for (const id of collectPeerTaskContentIds(await readPeerTasks())) {
      retained.add(id);
    }
  }
  return reconcileAttachmentContent([...retained]);
}

export function newSessionId(): string {
  return `s-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}

export function deriveTitle(messages: UIMessage[]): string {
  for (const m of messages) {
    if (m.role !== "user") continue;
    for (const p of m.parts) {
      if (p.type !== "text") continue;
      const text = (p as { text: string }).text
        .replace(/<terminal-context[\s\S]*?<\/terminal-context>\s*/g, "")
        .replace(/<selection[\s\S]*?<\/selection>\s*/g, "")
        .replace(/<file[\s\S]*?<\/file>\s*/g, "")
        .trim();
      if (!text) continue;
      const first = text.split("\n")[0].trim();
      return first.length > 40 ? `${first.slice(0, 40)}…` : first;
    }
  }
  return "New chat";
}
