import { beforeEach, describe, expect, it, vi } from "vitest";
import type { UIMessage } from "ai";
import {
  cancelConversationMemory,
  commitConversationMemory,
  inspectMemorySources,
  loadConversationMemory,
  onConversationMemoryChanged,
  readMemoryEvidence,
  type MemoryCandidate,
  type MemoryPreparation,
} from "@/modules/ai/lib/conversationMemory";
import {
  adoptTranscriptSource,
  awaitSessionWrites,
  deleteSessionData,
  loadAll,
  loadMessages,
  saveMessages,
  saveSessionsList,
} from "@/modules/ai/lib/sessions";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
  entries: vi.fn(),
  get: vi.fn(),
  reconcile: vi.fn().mockResolvedValue({ removedCount: 0, issues: [] }),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: mocks.listen }));
vi.mock("@tauri-apps/plugin-store", () => ({
  LazyStore: class {
    entries = mocks.entries;
    get = mocks.get;
  },
}));
vi.mock("@/modules/ai/lib/attachmentStore", () => ({
  reconcileAttachmentContent: mocks.reconcile,
  storeAttachmentContent: vi.fn(),
}));
vi.mock("@/modules/ai/lib/peerTasks", () => ({
  readPeerTasks: vi.fn().mockResolvedValue([]),
  collectPeerTaskContentIds: vi.fn().mockReturnValue([]),
}));

const owner = { sessionId: "chat-a", workspaceId: "local:/project" };
const preparation: MemoryPreparation = {
  runtimeId: "test-process",
  owner,
  source: {
    transcriptRevision: 1,
    profileRevision: 1,
    transcriptHash: "a".repeat(64),
    profileHash: "b".repeat(64),
  },
  generation: 1,
  previous: null,
};
const candidate: MemoryCandidate = {
  preparation,
  policyVersion: "test",
  start: 0,
  end: 1,
  sources: [{ kind: "message", messageId: "u1" }],
  claims: [],
};
const message: UIMessage = {
  id: "u1",
  role: "user",
  parts: [{ type: "text", text: "Keep originals." }],
};

beforeEach(() => {
  vi.clearAllMocks();
  mocks.invoke.mockReset().mockImplementation((command: string) => {
    if (command === "conversation_session_entries") return mocks.entries();
    if (command === "conversation_session_get") return mocks.get();
    return Promise.resolve();
  });
  mocks.entries.mockResolvedValue([]);
  mocks.get.mockResolvedValue(null);
});

describe("conversation memory native integration boundary", () => {
  it("loads only the explicit conversation and workspace owner", async () => {
    const view = { preparation, revision: null };
    mocks.invoke.mockResolvedValue(view);
    expect(await loadConversationMemory(owner)).toBe(view);
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(
      "conversation_memory_load",
      { owner },
    );
  });

  it("carries the complete source revision and expected predecessor to publication", async () => {
    mocks.invoke.mockResolvedValue("revision-id");
    expect(await commitConversationMemory(candidate)).toBe("revision-id");
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(
      "conversation_memory_commit",
      { candidate },
    );
  });

  it("never publishes an already cancelled preparation", async () => {
    await expect(
      commitConversationMemory(candidate, AbortSignal.abort()),
    ).rejects.toThrow();
    expect(mocks.invoke).not.toHaveBeenCalled();
  });

  it("cancels the captured generation without cancelling a later preparation", async () => {
    let settle: (value: string) => void = () => undefined;
    mocks.invoke.mockImplementation((command: string) =>
      command === "conversation_memory_commit"
        ? new Promise<string>((resolve) => {
            settle = resolve;
          })
        : Promise.resolve(),
    );
    const controller = new AbortController();
    const pending = commitConversationMemory(candidate, controller.signal);
    controller.abort();
    expect(mocks.invoke).toHaveBeenLastCalledWith(
      "conversation_memory_cancel",
      { preparation },
    );
    // An atomic publication that already won the race reports its real outcome.
    settle("committed-before-cancel");
    expect(await pending).toBe("committed-before-cancel");
  });

  it("removes abort listeners when publication settles", async () => {
    const controller = new AbortController();
    await commitConversationMemory(candidate, controller.signal);
    controller.abort();
    expect(mocks.invoke).toHaveBeenCalledTimes(1);
  });

  it("exposes recoverable storage errors without substituting generated content", async () => {
    mocks.invoke.mockRejectedValue("memory_integrity_failed");
    await expect(loadConversationMemory(owner)).rejects.toBe(
      "memory_integrity_failed",
    );
    expect(mocks.invoke).toHaveBeenCalledTimes(1);
  });

  it("inspects evidence against the captured source revision", async () => {
    await inspectMemorySources(preparation, candidate.sources);
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(
      "conversation_memory_sources",
      { preparation, sources: candidate.sources },
    );
  });

  it("resolves immutable evidence by revision and identity, never by a path", async () => {
    await readMemoryEvidence(owner, "revision-id", "evidence-id");
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(
      "conversation_memory_evidence",
      { owner, revisionId: "revision-id", evidenceId: "evidence-id" },
    );
  });

  it("uses native change events for cross-window observers", async () => {
    const callback = vi.fn();
    const unlisten = vi.fn();
    mocks.listen.mockImplementation(
      async (_name: string, listener: (event: { payload: string }) => void) => {
        listener({ payload: "chat-a" });
        return unlisten;
      },
    );
    expect(await onConversationMemoryChanged(callback)).toBe(unlisten);
    expect(callback).toHaveBeenCalledExactlyOnceWith("chat-a");
  });

  it("supports explicit cancellation without a provider request", async () => {
    await cancelConversationMemory(preparation);
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(
      "conversation_memory_cancel",
      { preparation },
    );
  });
});

describe("existing session persistence integration", () => {
  it("keeps messages unchanged while sharing the native publication lock", async () => {
    const before = JSON.stringify(message);
    await saveMessages("chat-a", [message]);
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(
      "conversation_source_set",
      { key: "messages:chat-a", value: [message], expected: { revision: 0 } },
    );
    expect(JSON.stringify(message)).toBe(before);
  });

  it("routes profiles through the same existing session store ownership", async () => {
    const sessions = [
      { id: "chat-a", title: "Renamed", createdAt: 1, updatedAt: 2 },
    ];
    const previous = [{ ...sessions[0], title: "Original", updatedAt: 1 }];
    await saveSessionsList(sessions, previous);
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(
      "conversation_source_set",
      { key: "sessions", value: sessions, expected: previous },
    );
  });

  it("keeps rejected metadata acknowledgement observable after the write settles", async () => {
    const previous = [{ id: "chat-a", title: "Original", createdAt: 1, updatedAt: 1 }];
    const next = [{ ...previous[0], title: "Changed", updatedAt: 2 }];
    mocks.invoke.mockRejectedValueOnce("session_source_stale");
    await expect(saveSessionsList(next, previous)).rejects.toBe("session_source_stale");
    await expect(awaitSessionWrites("chat-a")).rejects.toThrow("session_source_stale");
    await saveSessionsList(next, previous);
    await expect(awaitSessionWrites("chat-a")).resolves.toBeUndefined();
  });

  it("captures each metadata predecessor at enqueue time", async () => {
    let release!: () => void;
    mocks.invoke.mockImplementationOnce(() => new Promise<void>((resolve) => {
      release = resolve;
    }));
    const base = [{ id: "chat-a", title: "Original", createdAt: 1, updatedAt: 1 }];
    const first = [{ ...base[0], title: "First" }];
    const second = [{ ...base[0], title: "Second" }];
    const one = saveSessionsList(first, base);
    const two = saveSessionsList(second, first);
    first[0].title = "Mutated";
    second[0].title = "Mutated again";
    await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledTimes(1));
    release();
    await Promise.all([one, two]);
    expect(mocks.invoke).toHaveBeenNthCalledWith(2, "conversation_source_set", {
      key: "sessions",
      expected: [{ ...base[0], title: "First" }],
      value: [{ ...base[0], title: "Second" }],
    });
  });

  it("queues atomic admission behind the preceding transcript and freezes its original", async () => {
    let release!: () => void;
    mocks.invoke.mockImplementationOnce(() => new Promise<void>((resolve) => { release = resolve; }));
    const prior = [{ id: "admission", title: "Original", createdAt: 1, updatedAt: 1 }];
    const next = [{ ...prior[0], updatedAt: 2 }];
    const original: UIMessage = { id: "new", role: "user", parts: [{ type: "text", text: "Accepted objective" }] };
    const preceding = saveMessages("admission", [message]);
    const committing = saveSessionsList(next, prior, { sessionId: "admission", message: original });
    original.parts = [{ type: "text", text: "Late mutation" }];
    await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledTimes(1));
    release();
    await Promise.all([preceding, committing]);
    expect(mocks.invoke).toHaveBeenNthCalledWith(2, "conversation_source_set", {
      key: "sessions", value: next, expected: prior,
      admission: { sessionId: "admission", expectedTranscriptRevision: 1, message: { ...original, parts: [{ type: "text", text: "Accepted objective" }] } },
    });
  });

  it("requests terminal review only after the captured final transcript is acknowledged", async () => {
    let release!: () => void;
    const receipt = { outcome: "unverified" };
    mocks.invoke.mockImplementationOnce(() => new Promise<void>(resolve => { release = resolve; }))
      .mockResolvedValueOnce(receipt);
    const id = "completion-review";
    const prior = [{ id, title: "Mission", createdAt: 1, updatedAt: 1 }];
    const next = [{ ...prior[0], updatedAt: 2 }];
    const onReview = vi.fn();
    const tail = saveMessages(id, [message]);
    const terminal = saveSessionsList(next, prior, undefined, {
      sessionId: id, ready: tail.then(() => true, () => false), onReview,
    });
    await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledTimes(1));
    expect(onReview).not.toHaveBeenCalled();
    release();
    await Promise.all([tail, terminal]);
    expect(mocks.invoke).toHaveBeenNthCalledWith(2, "conversation_source_set", {
      key: "sessions", value: next, expected: prior,
      completion: { sessionId: id, transcriptRevision: 1 },
    });
    expect(onReview).toHaveBeenCalledExactlyOnceWith(receipt);
  });

  it("settles transport without review when final transcript persistence fails", async () => {
    const id = "failed-completion-tail";
    const prior = [{ id, title: "Mission", createdAt: 1, updatedAt: 1 }];
    const next = [{ ...prior[0], updatedAt: 2 }];
    const onReview = vi.fn();
    mocks.invoke.mockRejectedValueOnce("disk unavailable");
    const tail = saveMessages(id, [message]);
    await saveSessionsList(next, prior, undefined, {
      sessionId: id, ready: tail.then(() => true, () => false), onReview,
    });
    expect(mocks.invoke).toHaveBeenLastCalledWith("conversation_source_set", {
      key: "sessions", value: next, expected: prior,
    });
    expect(onReview).toHaveBeenCalledExactlyOnceWith(null);
    await expect(awaitSessionWrites(id)).rejects.toThrow("disk unavailable");
  });

  it("keeps same-chat write order while unrelated chats persist independently", async () => {
    let release: () => void = () => undefined;
    mocks.invoke.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );
    const first = saveMessages("ordered", [message]);
    const second = saveMessages("ordered", [{ ...message, id: "later" }]);
    const independent = saveMessages("independent", [message]);
    await independent;
    expect(mocks.invoke).toHaveBeenCalledTimes(2);
    release();
    await first;
    await second;
    expect(mocks.invoke).toHaveBeenLastCalledWith("conversation_source_set", {
      key: "messages:ordered",
      value: [{ ...message, id: "later" }],
      expected: { revision: 1 },
    });
  });

  it("does not poison subsequent source writes after a failed save", async () => {
    mocks.invoke.mockRejectedValueOnce("disk unavailable");
    await expect(saveMessages("retry", [message])).rejects.toBe(
      "disk unavailable",
    );
    await saveMessages("retry", [message]);
    expect(mocks.invoke).toHaveBeenCalledTimes(2);
  });

  it("does not authorize a writer merely by observing a newer native revision", async () => {
    const id = "observed-source";
    mocks.get.mockResolvedValueOnce({ revision: 7, messages: [message] });
    const hydrated = await loadMessages(id, true);
    mocks.invoke.mockRejectedValueOnce("transcript_source_stale");
    await expect(saveMessages(id, [message])).rejects.toBe("transcript_source_stale");
    expect(mocks.invoke).toHaveBeenLastCalledWith("conversation_source_set", {
      key: `messages:${id}`, value: [message], expected: { revision: 0 },
    });
    await expect(awaitSessionWrites(id)).rejects.toThrow("Transcript was not acknowledged");
    adoptTranscriptSource(id, hydrated ?? undefined);
    const execution = { missionId: "mission-a", missionRevision: 2, executionGeneration: 3, startedAt: 4 };
    await saveMessages(id, [message], execution);
    expect(mocks.invoke).toHaveBeenLastCalledWith("conversation_source_set", {
      key: `messages:${id}`, value: [message], expected: { revision: 7, execution },
    });
    await expect(awaitSessionWrites(id)).resolves.toBeUndefined();
  });

  it("never dispatches a queued successor after its predecessor is rejected", async () => {
    let reject!: (error: Error) => void;
    mocks.invoke.mockImplementationOnce(() => new Promise<void>((_, fail) => { reject = fail; }));
    const first = saveMessages("failed-chain", [message]);
    const second = saveMessages("failed-chain", [{ ...message, id: "later" }]);
    const outcomes = Promise.allSettled([first, second]);
    await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledTimes(1));
    reject(new Error("disk full"));
    expect((await outcomes).map(({ status }) => status)).toEqual(["rejected", "rejected"]);
    expect(mocks.invoke).toHaveBeenCalledTimes(1);
    await expect(awaitSessionWrites("failed-chain")).rejects.toThrow("disk full");
    await saveMessages("failed-chain", [message]);
    expect(mocks.invoke).toHaveBeenLastCalledWith("conversation_source_set", {
      key: "messages:failed-chain", value: [message], expected: { revision: 0 },
    });
  });

  it("freezes the exact legacy base before renderer mutation", async () => {
    const original = structuredClone(message);
    mocks.get.mockResolvedValueOnce({ revision: 0, messages: [original] });
    const hydrated = await loadMessages("legacy-writer", true);
    if (!hydrated) throw new Error("Missing hydrated source");
    adoptTranscriptSource("legacy-writer", hydrated);
    hydrated[0].id = "changed";
    const pending = saveMessages("legacy-writer", hydrated);
    hydrated[0].id = "later mutation";
    await pending;
    expect(mocks.invoke).toHaveBeenLastCalledWith("conversation_source_set", {
      key: "messages:legacy-writer", value: [{ ...message, id: "changed" }],
      expected: { revision: 0, legacyMessages: [message] },
    });
  });

  it("invalidates durable memory before reconciling attachment deletion", async () => {
    await deleteSessionData("chat-a");
    expect(mocks.invoke).toHaveBeenNthCalledWith(
      1,
      "conversation_source_delete",
      { sessionId: "chat-a" },
    );
    expect(mocks.reconcile).toHaveBeenCalled();
    expect(mocks.invoke.mock.invocationCallOrder[0]).toBeLessThan(
      mocks.reconcile.mock.invocationCallOrder[0],
    );
  });

  it("does not migrate a file part inside a mission-bound original", async () => {
    const original: UIMessage = { id: "bound", role: "user", parts: [{ type: "file", mediaType: "text/plain", url: "data:text/plain;base64,SGVsbG8=" }] };
    mocks.get.mockResolvedValueOnce({ revision: 1, messages: [original] }).mockResolvedValueOnce([
      { id: "chat-a", mission: { instructionIds: ["bound"] } },
    ]);
    expect(await loadMessages("chat-a", true)).toEqual([original]);
    expect(mocks.invoke.mock.calls.map(([command]) => command)).toEqual([
      "conversation_session_get", "conversation_session_get",
    ]);
  });

  it("loads legacy sessions without creating memory or changing original messages", async () => {
    mocks.entries.mockResolvedValue([
      ["sessions", [{ id: "legacy", title: "Legacy" }]],
      ["messages:legacy", [message]],
    ]);
    mocks.get.mockResolvedValue([message]);
    expect((await loadAll()).sessions[0].id).toBe("legacy");
    expect(await loadMessages("legacy")).toEqual([message]);
    expect(mocks.invoke.mock.calls.map(([command]) => command)).toEqual([
      "conversation_session_entries",
      "conversation_session_get",
    ]);
  });
});
