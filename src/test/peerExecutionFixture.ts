import type { UIMessage } from "@ai-sdk/react";
import { admitMission } from "@/modules/ai/lib/missionIdentity";
import { createRunBudget } from "@/modules/ai/lib/runBudget";
import type { SessionRun } from "@/modules/ai/lib/sessions";
import type { sendMessageToSession, SessionChatMessage } from "@/modules/ai/store/chatRuntime";
import { chats, useChatStore } from "@/modules/ai/store/chatStore";

/** Transport mocks must witness the admission before producing any effects. */
export async function admitPeerExecutionFixture(
  id: string,
  message: SessionChatMessage,
  options: Parameters<typeof sendMessageToSession>[2],
  startedAt?: number,
): Promise<SessionRun> {
  const session = useChatStore.getState().sessions.find(item => item.id === id);
  const chat = chats.get(id);
  const instruction = message as UIMessage;
  if (!session?.profile || !chat || !options?.peerTaskId || !options.onPeerAdmission ||
      instruction.id !== `peer-handoff:${options.peerTaskId}` || instruction.role !== "user")
    throw new Error("Missing peer admission fixture.");
  const start = startedAt ?? Math.max(Date.now(), (session.run?.startedAt ?? 0) + 1);
  const lineage = admitMission(session.mission, session.missionHistory ?? [], { kind: "new" }, start, instruction.id);
  const run: SessionRun = {
    state: "running",
    startedAt: start,
    missionId: lineage.mission.id,
    missionRevision: lineage.mission.revision,
    executionGeneration: lineage.mission.generation,
    peerTaskId: options.peerTaskId,
    agentId: session.profile.agentId ?? undefined,
    modelId: session.profile.modelId ?? undefined,
    workspaceId: session.profile.workspaceId ?? undefined,
    workspaceRoot: session.profile.workspaceRoot ?? undefined,
    budget: createRunBudget("full-access"),
  };
  chat.messages = [...chat.messages, instruction];
  useChatStore.setState(state => ({
    sessions: state.sessions.map(item => item.id === id ? { ...item, ...lineage, run } : item),
  }));
  await options.onPeerAdmission(run);
  return run;
}

export function completePeerExecutionFixture(id: string, text?: string): void {
  const chat = chats.get(id);
  if (!chat) throw new Error("Missing peer chat fixture.");
  if (text !== undefined) chat.messages = [...chat.messages, {
    id: crypto.randomUUID(), role: "assistant", parts: [{ type: "text", text }],
  }];
  useChatStore.setState(state => ({ sessions: state.sessions.map(item =>
    item.id === id && item.run ? { ...item, run: { ...item.run, state: "completed",
      budget: { ...createRunBudget("full-access"), phase: "complete" } } } : item) }));
}
