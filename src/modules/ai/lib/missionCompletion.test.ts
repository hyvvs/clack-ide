import { describe, expect, it } from "vitest";
import { completionReviewForRun, type MissionCompletionReview } from "./missionCompletion";
import type { SessionRun } from "./sessions";

const run: SessionRun = {
  state: "completed", missionId: "mission-a", missionRevision: 1,
  executionGeneration: 1, startedAt: 10, endedAt: 20,
};
const receipt: MissionCompletionReview = {
  sessionId: "chat-a",
  execution: { missionId: "mission-a", missionRevision: 1, executionGeneration: 1, startedAt: 10 },
  endedAt: 20, transcriptRevision: 2, requirementRevision: 0, peerRevision: 0,
  sourceDigest: "a".repeat(64), outcome: "verified",
  obligations: [{ kind: "instruction", id: 1, state: "verified-complete", reason: "exact-response-contract-matched" }],
  verification: {
    kind: "exact-response-v1", instructionId: "one", instructionDigest: "b".repeat(64),
    responseId: "answer", responseDigest: "c".repeat(64),
  },
};

describe("native completion receipt", () => {
  it("accepts a source-bound artifact digest only for the captured workspace", () => {
    const workspaceRun = { ...run, workspaceId: "local:/project" };
    const verification = {
      kind: "artifact-digest-v1", instructionId: "one", instructionDigest: "b".repeat(64),
      workspaceId: workspaceRun.workspaceId, path: "result.txt",
      expectedSha256: "d".repeat(64), observedSha256: "d".repeat(64),
      canonicalPathDigest: "e".repeat(64),
    };
    const report = { ...receipt, verification };
    expect(completionReviewForRun(report, "chat-a", workspaceRun)).toEqual(report);
    expect(completionReviewForRun(report, "chat-a", { ...workspaceRun, workspaceId: "local:/other" })).toBeNull();
    expect(completionReviewForRun({ ...report, verification: { ...verification, observedSha256: "f".repeat(64) } }, "chat-a", workspaceRun)).toBeNull();
  });
  it("accepts only the exact terminal execution", () => {
    expect(completionReviewForRun(receipt, "chat-a", run)).toEqual(receipt);
    expect(completionReviewForRun(receipt, "chat-b", run)).toBeNull();
    for (const change of [
      { missionId: "mission-b" }, { missionRevision: 2 }, { executionGeneration: 2 },
      { startedAt: 11 }, { endedAt: 21 }, { state: "running" as const },
    ]) expect(completionReviewForRun(receipt, "chat-a", { ...run, ...change })).toBeNull();
  });

  it("never promotes absent or contradictory verification into success", () => {
    expect(completionReviewForRun({ ...receipt, verification: null }, "chat-a", run)).toBeNull();
    expect(completionReviewForRun({ ...receipt, obligations: [] }, "chat-a", run)).toBeNull();
    const unresolved = { ...receipt, obligations: [
      ...receipt.obligations,
      { kind: "native-effect", id: "effect", state: "uncertain-external-outcome", reason: "unknown" },
    ] };
    expect(completionReviewForRun(unresolved, "chat-a", run)).toBeNull();
    expect(completionReviewForRun({ ...unresolved, outcome: "uncertain-external-outcome", verification: null }, "chat-a", run)?.outcome)
      .toBe("uncertain-external-outcome");
  });
});
