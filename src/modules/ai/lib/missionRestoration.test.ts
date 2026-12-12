import type { UIMessage } from "ai";
import { invoke } from "@tauri-apps/api/core";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  adoptTranscriptSource,
  loadMessages,
  loadOwnedRestorationSource,
  saveMessages,
  transcriptExecution,
  type SessionMeta,
} from "./sessions";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const session: SessionMeta = {
  id: "restoration-owner",
  title: "Mission",
  createdAt: 1,
  updatedAt: 2,
  mission: { id: "11111111-1111-4111-8111-111111111111", revision: 1, generation: 1, runStarts: [10], instructionIds: ["one"] },
  run: { state: "running", startedAt: 10, missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 1 },
};
const messages: UIMessage[] = [{ id: "one", role: "user", parts: [{ type: "text", text: "Accepted original" }] }];
const source = () => ({
  sessionId: session.id, mission: session.mission, missionHistory: [],
  execution: transcriptExecution(session.run), revision: 8, messages: structuredClone(messages),
});

beforeEach(async () => {
  vi.mocked(invoke).mockReset();
  vi.mocked(invoke).mockResolvedValueOnce({ revision: 8, messages: structuredClone(messages) });
  const owned = await loadMessages(session.id, true);
  if (!owned) throw new Error("Missing test source");
  adoptTranscriptSource(session.id, owned);
});

describe("owned instruction restoration source", () => {
  it("does not adopt a newer observed revision as the write predecessor", async () => {
    vi.mocked(invoke).mockResolvedValueOnce({ ...source(), revision: 9 });
    await expect(loadOwnedRestorationSource(session)).rejects.toThrow(/restoration source changed/);
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    await saveMessages(session.id, messages, transcriptExecution(session.run));
    expect(invoke).toHaveBeenLastCalledWith("conversation_source_set", expect.objectContaining({
      expected: { revision: 8, execution: transcriptExecution(session.run) },
    }));
  });

  it("rejects foreign, replaced and contradictory native snapshots", async () => {
    for (const snapshot of [
      { ...source(), sessionId: "foreign" },
      { ...source(), execution: { ...source().execution, executionGeneration: 2 } },
      { ...source(), missionHistory: [session.mission] },
      { ...source(), messages: null },
    ]) {
      vi.mocked(invoke).mockResolvedValueOnce(snapshot);
      await expect(loadOwnedRestorationSource(session)).rejects.toThrow(/restoration source changed/);
    }
    vi.mocked(invoke).mockResolvedValueOnce(source());
    const restored = await loadOwnedRestorationSource(session);
    expect(restored.messages).toEqual(messages);
    expect(() => restored.assertCurrent()).not.toThrow();
  });

  it("rejects a concurrent acknowledged transcript write during the read", async () => {
    let release!: (value: ReturnType<typeof source>) => void;
    vi.mocked(invoke).mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    const pending = loadOwnedRestorationSource(session);
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    await saveMessages(session.id, messages, transcriptExecution(session.run));
    release(source());
    await expect(pending).rejects.toThrow(/restoration source changed/);
  });

  it("invalidates the captured predecessor even after the read has returned", async () => {
    vi.mocked(invoke).mockResolvedValueOnce(source());
    const restored = await loadOwnedRestorationSource(session);
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    await saveMessages(session.id, messages, transcriptExecution(session.run));
    expect(restored.assertCurrent).toThrow(/restoration source changed/);
  });
});
