import { invoke } from "@tauri-apps/api/core";
import type { SessionRun, TranscriptExecution } from "./sessions";

export type CompletionOutcome = "verified" | "unverified" | "unfinished" | "failed" | "blocked" | "uncertain-external-outcome";
export type CompletionObligationState = "not-attempted" | "in-progress" | "attempted-unverified" |
  "verified-complete" | "failed" | "blocked" | "uncertain-external-outcome";
export type MissionCompletionReview = {
  sessionId: string;
  execution: TranscriptExecution;
  endedAt: number;
  transcriptRevision: number;
  requirementRevision: number;
  peerRevision: number;
  sourceDigest: string;
  outcome: CompletionOutcome;
  obligations: { kind: string; id: string | number; state: CompletionObligationState; reason: string }[];
  verification:
    | { kind: "exact-response-v1"; instructionId: string; instructionDigest: string; responseId: string; responseDigest: string }
    | { kind: "artifact-digest-v1"; instructionId: string; instructionDigest: string; workspaceId: string | null; path: string; expectedSha256: string; observedSha256?: string; canonicalPathDigest?: string }
    | null;
};

const outcomes = new Set(["verified", "unverified", "unfinished", "failed", "blocked", "uncertain-external-outcome"]);
const states = new Set(["not-attempted", "in-progress", "attempted-unverified", "verified-complete", "failed", "blocked", "uncertain-external-outcome"]);
const revision = (value: unknown) => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const digest = (value: unknown) => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);

/** A native review describes one exact acknowledged source snapshot, never
 * permission to act or a permanent assertion about future workspace state. */
export function completionReviewForRun(value: unknown, sessionId: string, run: SessionRun): MissionCompletionReview | null {
  if (!value || typeof value !== "object" || run.state !== "completed" || !run.missionId) return null;
  const report = value as MissionCompletionReview;
  if (report.sessionId !== sessionId || report.endedAt !== run.endedAt ||
      report.execution?.missionId !== run.missionId ||
      report.execution?.missionRevision !== run.missionRevision ||
      report.execution?.executionGeneration !== run.executionGeneration ||
      report.execution?.startedAt !== run.startedAt ||
      !revision(report.endedAt) || !revision(report.transcriptRevision) ||
      !revision(report.requirementRevision) || !revision(report.peerRevision) ||
      !digest(report.sourceDigest) || !outcomes.has(report.outcome) ||
      !Array.isArray(report.obligations) || !report.obligations.length ||
      report.obligations.some(row => !row || typeof row.kind !== "string" ||
        (typeof row.id !== "string" && typeof row.id !== "number") ||
        !states.has(row.state) || typeof row.reason !== "string")) return null;
  if (report.outcome === "verified") {
    const proof = report.verification;
    if (!proof || typeof proof.instructionId !== "string" ||
        !digest(proof.instructionDigest) ||
        report.obligations.some(row => row.state !== "verified-complete")) return null;
    if (proof.kind === "exact-response-v1") {
      if (typeof proof.responseId !== "string" || !digest(proof.responseDigest)) return null;
    } else if (proof.kind === "artifact-digest-v1") {
      if (typeof proof.workspaceId !== "string" || !proof.workspaceId.startsWith("local:") ||
          proof.workspaceId !== run.workspaceId ||
          (run.checkoutId != null && run.checkoutId !== proof.workspaceId) ||
          (run.checkoutRoot != null && run.checkoutRoot !== run.workspaceRoot) ||
          run.peerTaskId != null ||
          typeof proof.path !== "string" || !proof.path || proof.path.length > 1024 ||
          !digest(proof.expectedSha256) || proof.expectedSha256 !== proof.observedSha256 ||
          !digest(proof.canonicalPathDigest)) return null;
    } else return null;
  }
  return report;
}

export async function loadMissionCompletion(sessionId: string, run: SessionRun): Promise<MissionCompletionReview | null> {
  const review = await invoke<unknown>("conversation_session_get", { key: `mission-completion:${sessionId}` });
  return completionReviewForRun(review, sessionId, run);
}
