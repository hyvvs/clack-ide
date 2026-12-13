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
  it("keeps a native pinned build exit observation separate from uncertain external effects", () => {
    const workspaceRun = { ...run, workspaceId: "local:/project" };
    const criterion = {
      criterionId: "check", requirementId: "build", instructionId: "one", instructionDigest: "b".repeat(64),
      admission: receipt.execution, execution: receipt.execution, authority: "native-build-exit-observation",
      kind: "native-check", command: "tf_build_run:build_typecheck", expectedExitCode: 0, observedExitCode: 0,
      sourceRevision: "c".repeat(64), sourceQualification: "bounded-local-source-tree-excluding-git-metadata",
      effectId: "tf-build-receipt", effectReceiptDigest: "d".repeat(64), processReceiptDigest: "e".repeat(64),
      state: "verified-complete",
    };
    const verification = { kind: "artifact-criteria-v2", workspaceId: workspaceRun.workspaceId, criteria: [criterion], superseded: [] };
    const obligations = [...receipt.obligations,
      { kind: "criterion", id: "check", state: "verified-complete", reason: "native-build-exit-matched" },
      { kind: "native-effect", id: criterion.effectId, state: "uncertain-external-outcome", reason: "native-outcome-not-semantic-proof" }];
    const report = { ...receipt, verification, obligations, outcome: "uncertain-external-outcome" };
    const check = (value: unknown) => completionReviewForRun(value, "chat-a", workspaceRun);
    expect(check(report)).toEqual(report);
    for (const change of [
      { authority: undefined }, { command: "echo arbitrary" }, { observedExitCode: 1 },
      { sourceRevision: "invalid" }, { effectId: "unrelated" }, { processReceiptDigest: "invalid" },
      { execution: { ...receipt.execution, missionId: "foreign" } },
    ]) expect(check({ ...report, verification: { ...verification, criteria: [{ ...criterion, ...change }] } })).toBeNull();
    expect(check({ ...report, obligations: obligations.slice(0, -1) })).toBeNull();
    expect(check({ ...report, outcome: "verified", obligations: obligations.map(row => ({ ...row, state: "verified-complete" })) })).toBeNull();
  });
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

  it("requires complete, consistent native artifact criterion and original coverage", () => {
    const workspaceRun = { ...run, missionRevision: 2, executionGeneration: 3, startedAt: 15, workspaceId: "local:/project" };
    const execution = { ...receipt.execution, missionRevision: 2, executionGeneration: 3, startedAt: 15 };
    const row = (kind: string, id: string | number) => ({ kind, id, state: "verified-complete", reason: "matched" });
    const first = {
      criterionId: "exists", requirementId: "report", instructionId: "one", instructionDigest: "b".repeat(64),
      admission: receipt.execution, authority: "native-workspace-observation", kind: "artifact-exists",
      path: "report.txt", expectedSha256: null, observedSha256: "c".repeat(64), canonicalPathDigest: "d".repeat(64),
      state: "verified-complete",
    };
    const second = {
      ...first, criterionId: "digest", requirementId: "result", instructionId: "two", instructionDigest: "e".repeat(64),
      admission: execution, kind: "artifact-sha256", path: "result.txt", expectedSha256: "f".repeat(64),
      observedSha256: "f".repeat(64), canonicalPathDigest: "a".repeat(64),
    };
    const verification = { kind: "artifact-criteria-v2", workspaceId: workspaceRun.workspaceId, criteria: [first, second], superseded: [] };
    const obligations = [row("instruction", 1), row("instruction", 2), row("requirement", "report"), row("requirement", "result"), row("criterion", "exists"), row("criterion", "digest")];
    const report = { ...receipt, execution, verification, obligations };
    const check = (value: unknown) => completionReviewForRun(value, "chat-a", workspaceRun);
    expect(check(report)).toEqual(report);
    for (const changed of [
      { criteria: [] }, { criteria: [first] }, { criteria: [first, first] },
      { workspaceId: "local:/other" },
      { criteria: [first, { ...second, requirementId: "fake" }] },
      { criteria: [first, { ...second, authority: "model" }] },
      { criteria: [first, { ...second, kind: "native-check" }] },
      { criteria: [first, { ...second, kind: "human-review" }] },
      { criteria: [first, { ...second, state: "attempted-unverified" }] },
      { criteria: [first, { ...second, observedSha256: "b".repeat(64) }] },
      { criteria: [first, { ...second, canonicalPathDigest: "invalid" }] },
      { criteria: [first, { ...second, path: "../outside" }] },
      { criteria: [first, { ...second, admission: { ...execution, missionId: "foreign" } }] },
      { criteria: [first, { ...second, admission: { ...execution, executionGeneration: 4 } }] },
      { criteria: [first, { ...second, path: first.path }] },
    ]) expect(check({ ...report, verification: { ...verification, ...changed } })).toBeNull();
    for (const changed of [obligations.slice(1), obligations.slice(0, -1), [...obligations, row("criterion", "extra")],
      [...obligations, obligations[0]], [...obligations, row("task", "foreign")]]) {
      expect(check({ ...report, obligations: changed })).toBeNull();
    }
    expect(completionReviewForRun(report, "chat-a", { ...workspaceRun, checkoutId: "local:/foreign" })).toBeNull();
    const retired = { requirementId: first.requirementId, instructionId: first.instructionId,
      instructionDigest: first.instructionDigest, admission: first.admission, supersededBy: ["result"] };
    const replacementReport = { ...report, obligations: obligations.filter(r => r.id !== "report" && r.id !== "exists"),
      verification: { ...verification, criteria: [second], superseded: [retired] } };
    expect(check(replacementReport)).toEqual(replacementReport);
    expect(check({ ...replacementReport, verification: { ...replacementReport.verification, superseded: [] } })).toBeNull();
    expect(check({ ...replacementReport, verification: { ...replacementReport.verification, superseded: [{ ...retired, supersededBy: ["report"] }] } })).toBeNull();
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

  it("verifies confirmed explicit decision contracts only with complete prior criterion and retirement sources", () => {
    const workspaceRun = { ...run, missionRevision: 2, executionGeneration: 3, startedAt: 15, workspaceId: "local:/project" };
    const execution = { ...receipt.execution, missionRevision: 2, executionGeneration: 3, startedAt: 15 };
    const row = (kind: string, id: string | number) => ({ kind, id, state: "verified-complete", reason: "matched" });
    const first = { criterionId: "exists", requirementId: "report", instructionId: "one",
      instructionDigest: "b".repeat(64), admission: receipt.execution, authority: "native-workspace-observation",
      kind: "artifact-exists", path: "report.txt", expectedSha256: null, observedSha256: "c".repeat(64),
      canonicalPathDigest: "d".repeat(64), state: "verified-complete" };
    const exact = { ...first, criterionId: "exact", kind: "artifact-text-equals", expectedSha256: first.observedSha256 };
    const unrelated = { ...first, criterionId: "other", requirementId: "result", path: "result.txt",
      canonicalPathDigest: "e".repeat(64) };
    const verification = { kind: "artifact-criteria-v2", workspaceId: workspaceRun.workspaceId,
      criteria: [first, exact, unrelated], superseded: [] };
    const confirmation = { kind: "native-decision-contract-confirmation-v2", sessionId: receipt.sessionId,
      decisionId: "choice", instructionId: "two", sourceDigest: "f".repeat(64),
      confirmationExecution: execution, confirmedAt: 21,
      contractSources: [{ instructionId: "one", sourceDigest: first.instructionDigest }] };
    const decision = { id: "choice", content: "Accept both report criteria", instructionId: "two",
      sourceDigest: confirmation.sourceDigest, execution, authority: "admitted-user-role",
      acceptance: "native-user-confirmed", state: "active", associationStatus: "resolved",
      requirementIds: ["report"], taskIds: [], supersedes: [], contradicts: [],
      verificationCriterionIds: ["exists", "exact"], confirmation };
    const obligations = [row("instruction", 1), row("instruction", 2), row("requirement", "report"),
      row("requirement", "result"), row("criterion", "exists"), row("criterion", "exact"),
      row("criterion", "other"), row("decision", "choice")];
    const report = { ...receipt, execution, verification, obligations, decisions: [decision] };
    const check = (value: unknown) => completionReviewForRun(value, "chat-a", workspaceRun);
    expect(check(report)).toEqual(report);
    for (const change of [
      { verificationCriterionIds: undefined }, { verificationCriterionIds: [] },
      { verificationCriterionIds: ["exists"] }, { verificationCriterionIds: ["exists", "exact", "other"] },
      { verificationCriterionIds: ["exists", "other"] }, { verificationCriterionIds: ["exists", "exists"] },
      { requirementIds: [] }, { requirementIds: ["result"] }, { taskIds: ["child"] },
      { state: "conflicted" }, { state: "superseded" }, { associationStatus: "unresolved" },
      { acceptance: "not-attested", confirmation: undefined }, { confirmation: undefined },
      { supersedes: ["unknown"] }, { contradicts: ["unknown"] },
      { instructionId: "one", confirmation: { ...confirmation, instructionId: "one" } },
      { execution: receipt.execution, confirmation: { ...confirmation, confirmationExecution: receipt.execution } },
    ]) expect(check({ ...report, decisions: [{ ...decision, ...change }] })).toBeNull();
    for (const change of [
      { kind: "native-decision-confirmation-v1", contractSources: undefined },
      { contractSources: [] }, { contractSources: undefined },
      { contractSources: [{ instructionId: "one", sourceDigest: "a".repeat(64) }] },
      { contractSources: [{ instructionId: "foreign", sourceDigest: first.instructionDigest }] },
      { contractSources: [...confirmation.contractSources, ...confirmation.contractSources] },
      { sessionId: "foreign" },
    ]) expect(check({ ...report, decisions: [{ ...decision, confirmation: { ...confirmation, ...change } }] })).toBeNull();
    for (const changed of [obligations.filter(item => item.kind !== "decision"),
      [...obligations, row("decision", "extra")], obligations.filter(item => item.id !== 2)]) {
      expect(check({ ...report, obligations: changed })).toBeNull();
    }
    expect(check({ ...report, verification: { ...verification, criteria: [first, unrelated] },
      obligations: obligations.filter(item => item.id !== "exact") })).toBeNull();
    expect(check({ ...report, verification: { ...verification, criteria: verification.criteria.map(item =>
      ({ ...item, instructionDigest: "9".repeat(64) })) } })).toBeNull();

    const latest = { ...execution, missionRevision: 4, executionGeneration: 5, startedAt: 19 };
    const third = { ...execution, missionRevision: 3, executionGeneration: 4, startedAt: 17 };
    const retired = { ...decision, state: "superseded", acceptance: "not-attested", confirmation: undefined,
      verificationCriterionIds: undefined, requirementIds: [] };
    const intermediate = { ...retired, id: "intermediate", instructionId: "three", execution: third,
      sourceDigest: "1".repeat(64), supersedes: ["choice"] };
    const replacement = { ...decision, id: "replacement", instructionId: "four", execution: latest,
      sourceDigest: "2".repeat(64), supersedes: ["intermediate"],
      confirmation: { ...confirmation, decisionId: "replacement", instructionId: "four",
        sourceDigest: "2".repeat(64), confirmationExecution: latest,
        contractSources: [...confirmation.contractSources, { instructionId: retired.instructionId, sourceDigest: retired.sourceDigest },
          { instructionId: intermediate.instructionId, sourceDigest: intermediate.sourceDigest }] } };
    const chain = { ...report, execution: latest, decisions: [retired, intermediate, replacement],
      obligations: [...obligations.filter(item => item.kind !== "decision"), row("instruction", 3),
        row("instruction", 4), row("decision", "replacement")] };
    const chainRun = { ...workspaceRun, missionRevision: 4, executionGeneration: 5, startedAt: 19 };
    const checkChain = (value: unknown) => completionReviewForRun(value, "chat-a", chainRun);
    expect(checkChain(chain)).toEqual(chain);
    expect(checkChain({ ...chain, decisions: [retired, intermediate, { ...replacement,
      confirmation: { ...replacement.confirmation, contractSources: replacement.confirmation.contractSources.slice(0, 2) } }] })).toBeNull();
    expect(checkChain({ ...chain, decisions: [{ ...retired, sourceDigest: "3".repeat(64) }, intermediate, replacement] })).toBeNull();
    expect(checkChain({ ...chain, decisions: [retired, { ...intermediate, supersedes: [] }, replacement] })).toBeNull();
    expect(checkChain({ ...chain, decisions: [retired, intermediate, { ...replacement, contradicts: ["intermediate"] }] })).toBeNull();
  });

  it("retains native decision consent without treating it as fulfillment", () => {
    const confirmation = {
      kind: "native-decision-confirmation-v1", sessionId: receipt.sessionId,
      decisionId: "choice", instructionId: "one", sourceDigest: "b".repeat(64),
      confirmationExecution: receipt.execution, confirmedAt: 21,
    };
    const decision = {
      id: "choice", instructionId: "one", content: "Use the ledger",
      sourceDigest: confirmation.sourceDigest, execution: receipt.execution,
      authority: "admitted-user-role", acceptance: "native-user-confirmed",
      state: "active", associationStatus: "resolved", requirementIds: [], taskIds: [],
      supersedes: [], contradicts: [], confirmation,
    };
    const report = { ...receipt, outcome: "unverified", verification: null,
      decisions: [decision], obligations: [...receipt.obligations,
        { kind: "decision", id: "choice", state: "attempted-unverified", reason: "confirmed-decision-not-independent-proof" }] };
    const check = (value: unknown) => completionReviewForRun(value, "chat-a", run);
    expect(check(report)).toEqual(report);
    expect(check({ ...receipt, decisions: [decision] })).toBeNull();
    for (const change of [
      { sessionId: "foreign" }, { decisionId: "other" }, { instructionId: "other" },
      { sourceDigest: "d".repeat(64) }, { confirmedAt: 9 },
      { confirmationExecution: { ...receipt.execution, executionGeneration: 2 } },
      { approval: true },
    ]) expect(check({ ...report, decisions: [{ ...decision, confirmation: { ...confirmation, ...change } }] })).toBeNull();
    expect(check({ ...report, decisions: [{ ...decision, confirmation: undefined }] })).toBeNull();
    expect(check({ ...report, decisions: [decision, decision] })).toBeNull();
  });
});
