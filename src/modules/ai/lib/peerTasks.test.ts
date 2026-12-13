import { describe, expect, it } from "vitest";
import {
  PEER_TASK_MAX_STORED,
  PEER_TASK_SCHEMA_VERSION,
  collectPeerTaskContentIds,
  compactPeerTasks,
  normalizePeerTask,
  peerTaskFingerprint,
  type PeerTask,
  type PeerTaskArtifact,
} from "./peerTasks";

describe("peer task retention", () => {
  it("preserves completed mission-bound tasks and their legacy ancestors under capacity pressure", () => {
    const root = task("root", 0);
    const child = task("child", 1, {
      rootTaskId: root.id, parentTaskId: root.id,
      sourceExecution: { missionId: "11111111-1111-4111-8111-111111111111",
        missionRevision: 1, executionGeneration: 2, startedAt: 10 },
    });
    const unrelated = Array.from({ length: PEER_TASK_MAX_STORED }, (_, index) => task(`unrelated-${index}`, index + 10));
    const compacted = compactPeerTasks([root, child, ...unrelated]);
    expect(compacted).toHaveLength(PEER_TASK_MAX_STORED);
    expect(compacted).toContain(root);
    expect(compacted).toContain(child);
    expect(normalizePeerTask(child)?.sourceExecution).toEqual(child.sourceExecution);
    expect(normalizePeerTask(root)?.sourceExecution).toBeUndefined();
    expect(normalizePeerTask({ ...child, sourceExecution: { ...child.sourceExecution, executionGeneration: 0 } })).toBeNull();
    expect(normalizePeerTask({ ...child, sourceExecution: null })).toBeNull();
    expect(normalizePeerTask(child)?.sourceParentTaskId).toBeUndefined();
    expect(normalizePeerTask({ ...child, sourceParentTaskId: null })?.sourceParentTaskId).toBeNull();
    expect(normalizePeerTask({ ...child, sourceParentTaskId: root.id })?.sourceParentTaskId).toBe(root.id);
    expect(normalizePeerTask({ ...child, sourceParentTaskId: child.id })).toBeNull();
    expect(normalizePeerTask({ ...root, sourceParentTaskId: child.id })).toBeNull();
    const linked = { ...child, requirementIds: ["requirement-1"] };
    expect(normalizePeerTask(JSON.parse(JSON.stringify(linked)))?.requirementIds).toEqual(["requirement-1"]);
    for (const requirementIds of [[], ["duplicate", "duplicate"], [" "], null, ["x".repeat(129)]])
      expect(normalizePeerTask({ ...child, requirementIds })).toBeNull();
    expect(normalizePeerTask({ ...root, requirementIds: ["requirement-1"] })).toBeNull();
    expect(peerTaskFingerprint(linked)).not.toBe(peerTaskFingerprint(child));
    expect(peerTaskFingerprint({ ...linked, requirementIds: ["one", "two"] })).toBe(peerTaskFingerprint({ ...linked, requirementIds: ["two", "one"] }));
  });

  it("retains target-bound results and rejects malformed provenance", () => {
    const root = task("root", 0);
    const child = task("child", 1, {
      rootTaskId: root.id, parentTaskId: root.id, status: "completed",
      targetExecution: { missionId: "11111111-1111-4111-8111-111111111111", missionRevision: 1, executionGeneration: 1, startedAt: 10 },
      result: { summary: "Done", responseMessageId: "answer", targetSessionId: "target", targetAgentId: "agent-b", targetModelId: "model-b", completedAt: 12, artifacts: [] },
    });
    const unrelated = Array.from({ length: PEER_TASK_MAX_STORED }, (_, index) => task(`unrelated-${index}`, index + 10));
    expect(compactPeerTasks([root, child, ...unrelated])).toEqual(expect.arrayContaining([root, child]));
    expect(normalizePeerTask(child)?.targetExecution).toEqual(child.targetExecution);
    expect(normalizePeerTask(child)?.result?.responseMessageId).toBe("answer");
    expect(normalizePeerTask({ ...child, result: { ...child.result, responseMessageId: undefined } })).toBeNull();
    expect(normalizePeerTask({ ...child, result: { ...child.result, targetAgentId: "" } })).toBeNull();
    expect(normalizePeerTask({ ...child, status: "queued" })).toBeNull();
  });

  it("refuses overflow rather than evicting protected worktree lineages", () => {
    const protectedTasks = Array.from({ length: PEER_TASK_MAX_STORED }, (_, index) => task(`worktree-${index}`, index, {
      worktree: { checkoutRoot: `C:/cache/worktree-${index}`, baseSha: "c".repeat(40) },
    }));
    expect(() => compactPeerTasks([...protectedTasks, task("new", 300, { status: "queued" })])).toThrow("peer_ledger_protected_capacity");
  });

  it("retains interrupted task evidence when ordinary history exceeds capacity", () => {
    const interrupted = task("interrupted", 0, { status: "failed", recovery: { interruption: { cause: "app-restart", detectedAt: 1 } } });
    const ordinary = Array.from({ length: PEER_TASK_MAX_STORED }, (_, index) => task(`ordinary-${index}`, index + 10));
    expect(compactPeerTasks([interrupted, ...ordinary])).toContain(interrupted);
  });
  it("keeps the ledger bounded to the newest durable tasks", () => {
    const tasks = Array.from(
      { length: PEER_TASK_MAX_STORED + 20 },
      (_, index) => task(`task-${index}`, index),
    );

    const compacted = compactPeerTasks(tasks);

    expect(compacted).toHaveLength(PEER_TASK_MAX_STORED);
    expect(compacted[0]?.id).toBe(`task-${PEER_TASK_MAX_STORED + 19}`);
    expect(compacted.some((item) => item.id === "task-0")).toBe(false);
  });

  it("retains an active task and its collaboration lineage", () => {
    const unrelated = Array.from(
      { length: PEER_TASK_MAX_STORED + 10 },
      (_, index) => task(`old-${index}`, index),
    );
    const root = task("root", -2, {
      rootTaskId: "root",
      status: "completed",
    });
    const active = task("active", -1, {
      rootTaskId: "root",
      parentTaskId: "root",
      status: "queued",
    });

    const compacted = compactPeerTasks([...unrelated, root, active]);

    expect(compacted).toHaveLength(PEER_TASK_MAX_STORED);
    expect(compacted.some((item) => item.id === "root")).toBe(true);
    expect(compacted.some((item) => item.id === "active")).toBe(true);
  });

  it("retains recoverable worktree and unapplied patch lineages", () => {
    const unrelated = Array.from(
      { length: PEER_TASK_MAX_STORED + 10 },
      (_, index) => task(`new-${index}`, index + 100),
    );
    const worktree = task("worktree", 1, {
      rootTaskId: "worktree",
      status: "failed",
      worktree: {
        checkoutRoot: "C:/cache/agent-worktrees/worktree",
        baseSha: "c".repeat(40),
      },
    });
    const patch = task("patch", 2, {
      rootTaskId: "patch",
      status: "completed",
      changeSet: {
        baseSha: "d".repeat(40),
        patch: "diff --git a/a b/a\n",
        changedPaths: ["a"],
      },
    });

    const compacted = compactPeerTasks([...unrelated, worktree, patch]);

    expect(compacted.some((item) => item.id === worktree.id)).toBe(true);
    expect(compacted.some((item) => item.id === patch.id)).toBe(true);
  });

  it("includes sorted artifact hashes in loop fingerprints", () => {
    const base = {
      sourceSessionId: "source",
      targetSessionId: "target",
      kind: "review" as const,
      prompt: "Review it",
    };
    expect(
      peerTaskFingerprint({ ...base, artifactRefs: [artifact("a")] }),
    ).not.toBe(peerTaskFingerprint({ ...base, artifactRefs: [artifact("b")] }));
    expect(
      peerTaskFingerprint({
        ...base,
        artifactRefs: [artifact("a"), artifact("b")],
      }),
    ).toBe(
      peerTaskFingerprint({
        ...base,
        artifactRefs: [artifact("b"), artifact("a")],
      }),
    );
  });

  it("retains input, returned, PDF, and archive content references", () => {
    const input = artifact("a", {
      documentRepresentation: {
        pageCount: 1,
        extractedTextBytes: 2,
        truncated: false,
        pages: [{ pageNumber: 1, textBytes: 2, truncated: false }],
        textContentRef: contentRef("c", 2),
      },
      pdfProvenance: {
        originalAttachmentId: "pdf",
        originalContentId: "e".repeat(64),
        originalContentHash: "e".repeat(64),
        pageNumbers: [1],
        extractedTextRef: contentRef("f", 2),
        truncated: false,
      },
    });
    const returned = artifact("b", {
      archiveRepresentation: {
        format: "7z",
        entryCount: 1,
        fileCount: 1,
        folderCount: 0,
        totalCompressedBytes: 1,
        totalExpandedBytes: 1,
        nestedArchiveDepthLimit: 0,
        manifestContentRef: contentRef("d", 2),
      },
      archiveProvenance: {
        archiveAttachmentId: "archive",
        archiveContentId: "g".repeat(64),
        archiveContentHash: "g".repeat(64),
        archiveFormat: "7z",
        archiveDisplayName: "project.7z",
        entryIndex: 0,
        entryPath: "b.txt",
        entryContentHash: "b".repeat(64),
      },
    });
    const stored = task("task", 1, {
      artifactRefs: [input],
      result: {
        summary: "Done",
        targetSessionId: "target",
        targetAgentId: "agent-b",
        targetModelId: "model-b",
        completedAt: 2,
        artifacts: [returned],
      },
    });

    expect(collectPeerTaskContentIds([stored]).sort()).toEqual(
      ["a", "b", "c", "d", "e", "f", "g"]
        .map((letter) => letter.repeat(64))
        .sort(),
    );
  });

  it("round-trips artifact provenance and fails old queued path refs closed", () => {
    const original = task("task", 1, { artifactRefs: [artifact("a")] });
    expect(normalizePeerTask(JSON.parse(JSON.stringify(original)))).toEqual(
      original,
    );

    const legacy = normalizePeerTask({
      ...original,
      schemaVersion: 1,
      artifactRefs: [{ kind: "file", path: "src/old.ts" }],
      status: "queued",
    });
    expect(legacy).toMatchObject({
      schemaVersion: PEER_TASK_SCHEMA_VERSION,
      status: "failed",
      artifactRefs: [],
      legacyArtifactRefs: [{ kind: "file", path: "src/old.ts" }],
      error: { code: "peer_artifact_upgrade_required" },
    });

    const versionTwo = JSON.parse(JSON.stringify(original)) as Record<
      string,
      unknown
    >;
    versionTwo.schemaVersion = 2;
    delete versionTwo.dependsOn;
    expect(normalizePeerTask(versionTwo)).toMatchObject({
      schemaVersion: PEER_TASK_SCHEMA_VERSION,
      dependsOn: [],
    });

    const versionThree = JSON.parse(JSON.stringify(original)) as Record<
      string,
      unknown
    >;
    versionThree.schemaVersion = 3;
    expect(normalizePeerTask(versionThree)).toMatchObject({
      schemaVersion: PEER_TASK_SCHEMA_VERSION,
      cancellation: undefined,
    });

    const versionFour = JSON.parse(JSON.stringify(original)) as Record<
      string,
      unknown
    >;
    versionFour.schemaVersion = 4;
    expect(normalizePeerTask(versionFour)).toMatchObject({
      schemaVersion: PEER_TASK_SCHEMA_VERSION,
      recovery: undefined,
    });
  });

  it("round-trips bounded cancellation provenance", () => {
    const cancelled = task("task", 4, {
      status: "cancelled",
      cancellation: {
        actor: "programmatic",
        cause: "parent",
        requestedTaskId: "parent",
        cancelledByTaskId: "parent",
        reason: "No longer needed.",
        cancelledAt: 4,
        cancelledDescendantCount: 1,
      },
    });

    expect(normalizePeerTask(JSON.parse(JSON.stringify(cancelled)))).toEqual(
      cancelled,
    );
  });

  it("round-trips bounded restart recovery provenance", () => {
    const recovered = task("task", 5, {
      status: "failed",
      recovery: {
        interruption: { cause: "app-restart", detectedAt: 5 },
        contentIssues: [
          {
            artifactId: "artifact-a",
            contentId: "a".repeat(64),
            role: "returned",
            representation: "content",
            code: "attachment_content_missing",
            message: "Stored attachment content is unavailable.",
          },
        ],
        worktree: {
          state: "missing",
          message: "The preserved worktree is no longer available.",
        },
      },
    });

    expect(normalizePeerTask(JSON.parse(JSON.stringify(recovered)))).toEqual(
      recovered,
    );
  });
});

function task(
  id: string,
  updatedAt: number,
  overrides: Partial<PeerTask> = {},
): PeerTask {
  return {
    schemaVersion: PEER_TASK_SCHEMA_VERSION,
    id,
    sourceSessionId: "source",
    targetSessionId: "target",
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
    rootTaskId: id,
    hopCount: 0,
    dependsOn: [],
    status: "completed",
    createdAt: updatedAt,
    updatedAt,
    ...overrides,
  };
}

function contentRef(letter: string, byteSize = 5) {
  const id = letter.repeat(64);
  return { id, contentHash: id, byteSize };
}

function artifact(
  letter: string,
  overrides: Partial<PeerTaskArtifact> = {},
): PeerTaskArtifact {
  return {
    id: `artifact-${letter}`,
    attachmentId: `attachment-${letter}`,
    contentRef: contentRef(letter),
    displayName: `${letter}.txt`,
    mediaType: "text/plain",
    contentKind: "text",
    byteSize: 5,
    sourceSessionId: "source",
    sourceTaskId: null,
    sourceAgentId: "agent-a",
    sourceModelId: "model-a",
    workspaceId: "local:c:/workspace",
    workspaceRoot: "C:/workspace",
    createdAt: 1,
    originType: "attachment",
    accessPolicy: "model-input",
    ...overrides,
  };
}
