import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { inspectRunObligations } from "../lib/runObligations";
import { completionReviewForRun, type MissionCompletionReview } from "../lib/missionCompletion";
import type { MissionDecisionReview } from "../lib/missionDecisions";
import {
  RunObligationEvidence,
  RunObligationStatus,
} from "./RunObligationStatus";

describe("R3a visible run evidence", () => {
  it("does not present an empty plan as settled evidence before restart hydration", () => {
    const html = renderToStaticMarkup(
      <RunObligationStatus
        sessionId="unhydrated-ended-chat"
        workspaceId="local:/a"
        run={{ state: "completed", startedAt: 10, workspaceId: "local:/a" }}
        messages={[]}
        continuation="new-instruction"
      />,
    );
    expect(html).toContain("Loading persisted Agent obligations");
    expect(html).not.toContain("Plan: 0 tracked");
  });
  it("renders unfinished work after a normal model stop without promoting an untested source write", () => {
    const report = inspectRunObligations({
      sessionId: "chat",
      workspaceId: "local:/a",
      todos: [
        { id: "api", title: "Implement backend API", status: "pending" },
        { id: "ui", title: "Implement frontend", status: "in_progress" },
        { id: "test", title: "Run tests", status: "completed" },
      ],
      run: {
        state: "completed",
        startedAt: 10,
        budget: {
          softStepLimit: 24,
          hardStepLimit: 240,
          autoContinue: false,
          maxAutoContinuations: 9,
          totalSteps: 8,
          continuationCount: 0,
          peerTaskCount: 0,
          phase: "complete",
          stopReason: null,
          lastFinishReason: "stop",
          continuationPromptPending: false,
        },
      },
      messages: [
        {
          id: "u",
          role: "user",
          parts: [{ type: "text", text: "Build application" }],
        },
      ],
    });
    const html = renderToStaticMarkup(
      <RunObligationEvidence report={report} continuation="new-instruction" />,
    );
    expect(html).toContain("Task status: unfinished");
    expect(html).toContain("Implement backend API");
    expect(html).toContain("Implement frontend");
    expect(html).toContain("marked done without current independent proof");
    expect(html).toContain(
      "No independently identifiable test or build execution",
    );
    expect(html).toContain("No automatic continuation is available");
    expect(html).not.toContain("independently verified</div>");
  });
  it("does not display optimistic fulfillment for a canonical run without native review", () => {
    const report = inspectRunObligations({
      sessionId: "chat", workspaceId: null, todos: [],
      run: { state: "completed", startedAt: 1 },
      messages: [],
    });
    const html = renderToStaticMarkup(
      <RunObligationEvidence report={report} continuation="new-instruction" nativeReviewRequired />,
    );
    expect(html).toContain("unverified — native review unavailable");
    const blocked = renderToStaticMarkup(
      <RunObligationEvidence report={report} continuation="new-instruction" nativeReviewRequired nativeReview={{
        sessionId: "chat", execution: { missionId: "m", missionRevision: 1, executionGeneration: 1, startedAt: 1 },
        endedAt: 2, transcriptRevision: 3, requirementRevision: 4, peerRevision: 5, sourceDigest: "a".repeat(64),
        outcome: "uncertain-external-outcome", verification: null,
        obligations: [{ kind: "native-effect", id: "unknown", state: "uncertain-external-outcome", reason: "unknown" }],
      }} />,
    );
    expect(blocked).toContain("uncertain external outcome");
    expect(blocked).toContain("transcript 3");
    expect(blocked).not.toContain("independently verified</div>");
  });
  it("labels native artifact criterion verification as a bounded snapshot", () => {
    const report = inspectRunObligations({
      sessionId: "chat", workspaceId: "local:/project", todos: [],
      run: { state: "completed", startedAt: 1 }, messages: [],
    });
    const execution = { missionId: "m", missionRevision: 1, executionGeneration: 1, startedAt: 1 };
    const html = renderToStaticMarkup(
      <RunObligationEvidence report={report} continuation="new-instruction" nativeReviewRequired nativeReview={{
        sessionId: "chat", execution, endedAt: 2, transcriptRevision: 3, requirementRevision: 4, peerRevision: 5,
        sourceDigest: "a".repeat(64), outcome: "verified",
        obligations: [{ kind: "criterion", id: "report", state: "verified-complete", reason: "authorized-artifact-condition-matched" }],
        verification: { kind: "artifact-criteria-v2", workspaceId: "local:/project", superseded: [], criteria: [{
          criterionId: "report", requirementId: "deliver", instructionId: "one", instructionDigest: "b".repeat(64),
          admission: execution, authority: "native-workspace-observation", kind: "artifact-exists", state: "verified-complete",
          path: "report.txt", expectedSha256: null, observedSha256: "c".repeat(64), canonicalPathDigest: "d".repeat(64),
        }] },
      }} />,
    );
    expect(html).toContain("verified at native snapshot (explicit artifact criteria)");
    expect(html).toContain("not ongoing permission or verification of later changes");
    expect(html).not.toContain("exact response only");
  });
  it("counts independent historical file effects without promoting current artifact correctness or unknown effects", () => {
    const execution = { missionId: "m", missionRevision: 1, executionGeneration: 1, startedAt: 1 };
    const run = { state: "completed" as const, ...execution, endedAt: 4, workspaceId: "local:/project" };
    const report = inspectRunObligations({ sessionId: "chat", workspaceId: run.workspaceId, todos: [], run, messages: [] });
    const proof: NonNullable<MissionCompletionReview["reconciledEffects"]>[number] = {
      authority: "native-filesystem-observation-v1",
      effectId: `tf-file-${"1".repeat(64)}`,
      effectReceiptDigest: "2".repeat(64), sessionId: "chat", workspaceId: run.workspaceId,
      execution, argumentsDigest: "3".repeat(64),
      intent: {
        operation: "file_create", rootDigest: "4".repeat(64), cwdDigest: "5".repeat(64),
        pathDigests: ["6".repeat(64)], requestDigest: "7".repeat(64), policyDigest: "8".repeat(64),
        expectedBefore: null, expectedAfter: "9".repeat(64),
      },
      receipt: {
        digest: "0".repeat(64), startedAt: 2, endedAt: 3, terminal: "completed", effect: "Observed",
        attempted: true, beforeSha256: null, intendedSha256: "9".repeat(64), afterSha256: "9".repeat(64),
        beforeExists: false, afterExists: true, sourceAfterExists: null, destinationBeforeExists: null, bytesAffected: 8,
      },
    };
    const review: MissionCompletionReview = {
      sessionId: "chat", execution, endedAt: run.endedAt, transcriptRevision: 3, requirementRevision: 4, peerRevision: 5,
      sourceDigest: "a".repeat(64), outcome: "uncertain-external-outcome", verification: null,
      reconciledEffects: [proof], obligations: [
        { kind: "native-effect", id: proof.effectId, state: "verified-complete", reason: "native-filesystem-effect-independently-observed" },
        { kind: "native-effect", id: "unknown", state: "uncertain-external-outcome", reason: "native-outcome-not-semantic-proof" },
        { kind: "criterion", id: "report", state: "attempted-unverified", reason: "artifact-not-observed" },
      ],
    };
    const render = (value: unknown) => renderToStaticMarkup(
      <RunObligationEvidence report={report} continuation="new-instruction" nativeReviewRequired
        nativeReview={completionReviewForRun(value, "chat", run)} />,
    );
    const html = render(review);
    expect(html).toContain("Independently observed historical local file effects: 1.");
    expect(html).toContain("These establish past mutations only, not current artifact correctness or requirement fulfillment.");
    expect(html).toContain("uncertain external outcome");
    expect(html).toContain("native-effect unknown");
    expect(html).toContain("criterion report");
    expect(html).not.toContain("verified at native snapshot");
    expect(render({ ...review, reconciledEffects: [] })).not.toContain("Independently observed historical local file effects:");
    const noReconciledEffects = { ...review, reconciledEffects: [], obligations: review.obligations.slice(1) };
    expect(render(noReconciledEffects)).toContain("Independently observed historical local file effects: 0.");
    expect(render({ ...noReconciledEffects, reconciledEffects: undefined })).not.toContain("Independently observed historical local file effects:");
    expect(render({ ...noReconciledEffects, reconciledEffects: null })).not.toContain("Independently observed historical local file effects:");
  });
  it("offers native confirmation only for an active unattested statement, not fulfillment", () => {
    const report = inspectRunObligations({ sessionId: "chat", workspaceId: null, todos: [],
      run: { state: "completed", startedAt: 1 }, messages: [] });
    const execution = { missionId: "m", missionRevision: 1, executionGeneration: 1, startedAt: 1 };
    const decision: MissionDecisionReview = { id: "choice", instructionId: "one", sourceDigest: "a".repeat(64),
      execution, content: "Use existing ledger", authority: "admitted-user-role", acceptance: "not-attested",
      state: "active", associationStatus: "resolved", requirementIds: [], taskIds: [], supersedes: [], contradicts: [] };
    const review = (decisions: MissionDecisionReview[]) => renderToStaticMarkup(
      <RunObligationEvidence report={report} continuation="new-instruction" nativeReviewRequired onConfirmDecision={() => {}}
        nativeReview={{ sessionId: "chat", execution, endedAt: 2, transcriptRevision: 3, requirementRevision: 4, peerRevision: 5,
          sourceDigest: "b".repeat(64), outcome: "unverified", verification: null,
          obligations: [{ kind: "decision", id: "choice", state: "attempted-unverified", reason: "independent-semantic-review-required" }], decisions }} />,
    );
    expect(review([decision])).toContain("Review and confirm decision");
    expect(review([{ ...decision, state: "conflicted" }])).not.toContain("Review and confirm decision");
    const confirmed: MissionDecisionReview = { ...decision, acceptance: "native-user-confirmed",
      confirmation: { kind: "native-decision-confirmation-v1", sessionId: "chat", decisionId: decision.id,
        instructionId: decision.instructionId, sourceDigest: decision.sourceDigest, confirmationExecution: execution, confirmedAt: 3 } };
    const html = review([confirmed]);
    expect(html).toContain("confirmed in native dialog");
    expect(html).toContain("not identity, tool permission or verified fulfillment");
    expect(html).not.toContain("Review and confirm decision");
    expect(html).not.toContain("verified at native snapshot");
  });
  it("distinguishes confirmed fulfillment conditions from the current native observation", () => {
    const report = inspectRunObligations({ sessionId: "chat", workspaceId: "local:/project", todos: [],
      run: { state: "completed", startedAt: 2 }, messages: [] });
    const execution = { missionId: "m", missionRevision: 2, executionGeneration: 2, startedAt: 2 };
    const prior = { ...execution, missionRevision: 1, executionGeneration: 1, startedAt: 1 };
    const decision: MissionDecisionReview = { id: "choice", instructionId: "two", sourceDigest: "a".repeat(64),
      execution, content: "Use report condition", authority: "admitted-user-role", acceptance: "native-user-confirmed",
      state: "active", associationStatus: "resolved", requirementIds: ["deliver"], taskIds: [], supersedes: [], contradicts: [],
      verificationCriterionIds: ["report"],
      confirmation: { kind: "native-decision-contract-confirmation-v2", sessionId: "chat", decisionId: "choice",
        instructionId: "two", sourceDigest: "a".repeat(64), confirmationExecution: execution, confirmedAt: 4,
        contractSources: [{ instructionId: "one", sourceDigest: "b".repeat(64) }] } };
    const render = (verified: boolean) => renderToStaticMarkup(
      <RunObligationEvidence report={report} continuation="new-instruction" nativeReviewRequired nativeReview={{
        sessionId: "chat", execution, endedAt: 3, transcriptRevision: 3, requirementRevision: 4, peerRevision: 5,
        sourceDigest: "c".repeat(64), outcome: verified ? "verified" : "blocked", decisions: [decision],
        obligations: [{ kind: "decision", id: "choice", state: verified ? "verified-complete" : "blocked", reason: "criterion-review" }],
        verification: { kind: "artifact-criteria-v2", workspaceId: "local:/project", superseded: [], criteria: [{
          criterionId: "report", requirementId: "deliver", instructionId: "one", instructionDigest: "b".repeat(64),
          admission: prior, authority: "native-workspace-observation", kind: "artifact-exists",
          state: verified ? "verified-complete" : "blocked", path: "report.txt", expectedSha256: null,
        }] },
      }} />,
    );
    expect(render(false)).toContain("Confirmation alone does not establish a match.");
    expect(render(false)).not.toContain("verified at native snapshot");
    expect(render(true)).toContain("verified at native snapshot (explicit artifact and confirmed decision criteria)");
    expect(render(true)).toContain("Explicit fulfillment criteria: report");
    expect(render(true)).toContain("Matched by native observation at this snapshot.");
  });
});
