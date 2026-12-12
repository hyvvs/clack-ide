import {
  chats,
  seedMessages,
  useChatStore,
} from "@/modules/ai/store/chatStore";
import { contextDigest } from "@/modules/ai/lib/targetContext";
import type { MemoryOwner } from "@/modules/ai/lib/conversationMemory";
import { saveMessages, saveSessionsList, transcriptExecution, type SessionMeta } from "@/modules/ai/lib/sessions";
import type { UIMessage } from "ai";
import { vi } from "vitest";

// Test-only acknowledged native source projection. Do not read the renderer's
// optimistic session state to satisfy the production context validator.
let acknowledgedSessions: SessionMeta[] = [];
const acknowledgedTranscripts = new Map<string, UIMessage[]>();
export function installMissionContextFixture() {
  acknowledgedSessions = [];
  acknowledgedTranscripts.clear();
  vi.mocked(saveSessionsList).mockImplementation(async (sessions, _expected, admission) => {
    acknowledgedSessions = structuredClone(sessions);
    if (admission) {
      const previous = acknowledgedTranscripts.get(admission.sessionId) ?? [];
      acknowledgedTranscripts.set(admission.sessionId, [...previous, structuredClone(admission.message)]);
    }
  });
  vi.mocked(saveMessages).mockImplementation(async (id, messages) => {
    acknowledgedTranscripts.set(id, structuredClone(messages));
  });
}

export async function targetContextFixture(
  command: string,
  args: unknown,
): Promise<unknown> {
  const input = args as {
    owner: MemoryOwner;
    request: { expectedSession: SessionMeta; modelId: string; key: string };
  };
  if (command === "conversation_session_get" &&
      (args as { key?: string }).key?.startsWith("transcript:"))
    return { revision: 0, messages: null };
  if (command === "conversation_session_get" &&
      (args as { key?: string }).key?.startsWith("mission-restoration:")) {
    const id = (args as { key: string }).key.slice("mission-restoration:".length);
    const session = acknowledgedSessions.find(item => item.id === id);
    return { sessionId: id, mission: session?.mission, missionHistory: session?.missionHistory,
      execution: transcriptExecution(session?.run), revision: 0, messages: structuredClone(acknowledgedTranscripts.get(id)) };
  }
  if (command === "conversation_session_get" &&
      (args as { key?: string }).key?.startsWith("mission-context:")) {
    const id = (args as { key: string }).key.slice("mission-context:".length);
    const session = acknowledgedSessions.find(item => item.id === id);
    if (!session?.mission || session.run?.state !== "running") throw new Error("Missing acknowledged mission");
    const originals = acknowledgedTranscripts.get(id) ?? [];
    return {
      sessionId: id, mission: session.mission, execution: transcriptExecution(session.run), transcriptRevision: 1,
      instructions: Array.from({ length: session.mission.revision }, (_, index) => {
        const messageId = session.mission?.instructionIds?.[index];
        const original = messageId ? originals.find(message => message.id === messageId) : null;
        if (messageId && !original) throw new Error("Missing acknowledged instruction");
        return { revision: index + 1, original };
      }),
      requirements: { revision: 0, todos: [] }, peerRevision: 0, tasks: [], unattributedTaskIds: [],
      toolEffects: [], unattributedToolEffects: [],
    };
  }
  if (command === "target_context_begin") {
    const session = useChatStore
      .getState()
      .sessions.find((item) => item.id === input.owner.sessionId);
    const messages =
      chats.get(input.owner.sessionId)?.messages ??
      seedMessages.get(input.owner.sessionId) ??
      [];
    return {
      token: `switch:${"a".repeat(64)}`,
      session: structuredClone(session),
      view: {
        preparation: {
          runtimeId: "fixture",
          owner: input.owner,
          source: {
            transcriptHash: await contextDigest(messages),
            profileHash: "b".repeat(64),
            transcriptRevision: 1,
            profileRevision: 1,
          },
          generation: 0,
          previous: null,
        },
        revision: null,
        revisionId: null,
        uncoveredMessages: messages.length,
        sourceChanged: false,
      },
    };
  }
  if (command === "conversation_memory_load") {
    const session = useChatStore
      .getState()
      .sessions.find((item) => item.id === input.owner.sessionId);
    const messages =
      chats.get(input.owner.sessionId)?.messages ??
      seedMessages.get(input.owner.sessionId) ??
      [];
    return {
      preparation: {
        runtimeId: "fixture-memory",
        owner: input.owner,
        source: {
          transcriptHash: await contextDigest(messages),
          profileHash: await contextDigest(session?.profile ?? null),
          transcriptRevision: 1,
          profileRevision: 1,
        },
        generation: 0,
        previous: null,
      },
      revisionId: null,
      revision: null,
      uncoveredMessages: messages.length,
      sourceChanged: false,
    };
  }
  if (command === "target_context_commit") {
    const { expectedSession: session, modelId, key } = input.request;
    return {
      ...session,
      modelRevision: (session.modelRevision ?? 0) + 1,
      profile: { ...session.profile, modelId },
      targetContext: { key },
    };
  }
  if (command === "target_context_load") return null;
  if (command === "scoped_evidence_retrieve")
    return {
      chunks: [],
      issues: [],
      omitted: 0,
      stamp: "a".repeat(64),
      reads: 0,
      bytes: 0,
    };
  return undefined;
}
