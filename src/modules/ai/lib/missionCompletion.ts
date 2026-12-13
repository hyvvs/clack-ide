import { invoke } from "@tauri-apps/api/core";
import type { SessionRun, TranscriptExecution } from "./sessions";
import { contractSourcesMatch, decisionReviews, executionWithin, type MissionDecisionReview } from "./missionDecisions";

export type CompletionOutcome = "verified" | "unverified" | "unfinished" | "failed" | "blocked" | "uncertain-external-outcome";
export type CompletionObligationState = "not-attempted" | "in-progress" | "attempted-unverified" |
  "verified-complete" | "failed" | "blocked" | "uncertain-external-outcome";
type RequirementSource = {
  requirementId: string;
  instructionId: string;
  instructionDigest: string;
  admission: TranscriptExecution;
};
type ArtifactCriterionProof = RequirementSource & {
  criterionId: string;
  authority?: "native-workspace-observation" | "native-build-exit-observation";
  kind: "artifact-exists" | "artifact-sha256" | "artifact-text-equals" | "native-check" | "human-review";
  state: CompletionObligationState;
  path?: string;
  expectedSha256?: string | null;
  observedSha256?: string;
  canonicalPathDigest?: string;
  command?: string;
  expectedExitCode?: number;
  observedExitCode?: number;
  sourceRevision?: string;
  sourceQualification?: "bounded-local-source-tree-excluding-git-metadata";
  execution?: TranscriptExecution;
  effectId?: string;
  effectReceiptDigest?: string;
  processReceiptDigest?: string;
};
type FilesystemEffectProof = {
  authority: "native-filesystem-observation-v1";
  effectId: string;
  effectReceiptDigest: string;
  sessionId: string;
  workspaceId: string;
  execution: TranscriptExecution;
  argumentsDigest: string;
  intent: {
    operation: string;
    rootDigest: string;
    cwdDigest: string;
    pathDigests: string[];
    requestDigest: string;
    policyDigest: string;
    expectedBefore: string | null;
    expectedAfter: string | null;
  };
  receipt: {
    digest: string;
    startedAt: number;
    endedAt: number;
    terminal: "completed";
    effect: "Observed";
    attempted: true;
    beforeSha256: string | null;
    intendedSha256: string | null;
    afterSha256: string | null;
    beforeExists: boolean;
    afterExists: boolean;
    sourceAfterExists: boolean | null;
    destinationBeforeExists: boolean | null;
    bytesAffected: number | null;
  };
};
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
  decisions?: MissionDecisionReview[];
  reconciledEffects?: FilesystemEffectProof[];
  verification:
    | { kind: "exact-response-v1"; instructionId: string; instructionDigest: string; responseId: string; responseDigest: string }
    | { kind: "artifact-digest-v1"; instructionId: string; instructionDigest: string; workspaceId: string | null; path: string; expectedSha256: string; observedSha256?: string; canonicalPathDigest?: string }
    | { kind: "artifact-criteria-v2"; workspaceId: string | null; criteria: ArtifactCriterionProof[]; superseded: (RequirementSource & { supersededBy: string[] })[] }
    | null;
};

const outcomes = new Set(["verified", "unverified", "unfinished", "failed", "blocked", "uncertain-external-outcome"]);
const states = new Set(["not-attempted", "in-progress", "attempted-unverified", "verified-complete", "failed", "blocked", "uncertain-external-outcome"]);
const revision = (value: unknown) => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const digest = (value: unknown) => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const identity = (value: unknown) => typeof value === "string" && value.trim().length > 0 && value.length <= 128;
const pathValid = (value: unknown): value is string => typeof value === "string" && value.length > 0 &&
  value.length <= 1024 && !value.includes(":") &&
  !Array.from(value).some(char => char.charCodeAt(0) < 32 || (char.charCodeAt(0) >= 127 && char.charCodeAt(0) <= 159)) &&
  !value.split("\\").join("/").split("/").some(part => part === "" || part === "." || part === "..");
const directWorkspace = (workspaceId: unknown, run: SessionRun) =>
  typeof workspaceId === "string" && workspaceId.startsWith("local:") &&
  workspaceId === run.workspaceId &&
  (run.checkoutId == null || run.checkoutId === workspaceId) &&
  (run.checkoutRoot == null || run.checkoutRoot === run.workspaceRoot) &&
  run.peerTaskId == null;

const nativeBuildCommands = new Set(["build_typecheck", "build_frontend", "build_cargo_check", "build_cargo_test", "build_cargo_build"]
  .map(command => `tf_build_run:${command}`));
const exitCode = (value: unknown): value is number =>
  typeof value === "number" && Number.isInteger(value) && value >= -2147483648 && value <= 2147483647;

/** Reconciliation records an exact historical mutation, not current bytes or
 * semantic fulfillment. Every verified effect row requires its own witness. */
function validReconciledEffects(report: MissionCompletionReview, run: SessionRun): boolean {
  const proofs = report.reconciledEffects ?? [];
  if (!Array.isArray(proofs) || proofs.length > 128) return false;
  const ids = new Set<string>();
  const hashOrNull = (value: unknown) => value === null || digest(value);
  for (const proof of proofs) {
    if (!proof || proof.authority !== "native-filesystem-observation-v1" ||
        typeof proof.effectId !== "string" || !/^tf-file-[a-f0-9]{64}$/.test(proof.effectId) ||
        ids.has(proof.effectId) || proof.sessionId !== report.sessionId ||
        !directWorkspace(proof.workspaceId, run) || !executionWithin(proof.execution, report.execution) ||
        !digest(proof.effectReceiptDigest) || !digest(proof.argumentsDigest)) return false;
    const intent = proof.intent;
    const receipt = proof.receipt;
    if (!intent || !receipt ||
        ![intent.rootDigest, intent.cwdDigest, intent.requestDigest, intent.policyDigest, receipt.digest].every(digest) ||
        !Array.isArray(intent.pathDigests) || intent.pathDigests.length !== (intent.operation === "file_move" ? 2 : 1) ||
        !intent.pathDigests.every(digest) || new Set(intent.pathDigests).size !== intent.pathDigests.length ||
        ![intent.expectedBefore, intent.expectedAfter, receipt.beforeSha256, receipt.intendedSha256, receipt.afterSha256].every(hashOrNull) ||
        receipt.terminal !== "completed" || receipt.effect !== "Observed" || receipt.attempted !== true ||
        !revision(receipt.startedAt) || !revision(receipt.endedAt) || receipt.startedAt < proof.execution.startedAt ||
        receipt.endedAt < receipt.startedAt || receipt.endedAt > report.endedAt ||
        receipt.beforeSha256 !== intent.expectedBefore) return false;
    const op = intent.operation;
    const creating = op === "file_create" || op === "directory_create";
    if (receipt.beforeExists !== !creating || (creating ? intent.expectedBefore !== null : !digest(intent.expectedBefore))) return false;
    const fileBytes = (max: number) => typeof receipt.bytesAffected === "number" &&
      revision(receipt.bytesAffected) && receipt.bytesAffected <= max;
    if (op === "file_create" || op === "file_replace" || op === "file_patch") {
      if (receipt.afterExists !== true || !fileBytes(512 * 1024) ||
          receipt.sourceAfterExists !== null || receipt.destinationBeforeExists !== null ||
          !digest(receipt.intendedSha256) || receipt.afterSha256 !== receipt.intendedSha256 ||
          (op === "file_patch" ? intent.expectedAfter !== null : intent.expectedAfter !== receipt.afterSha256)) return false;
    } else if (op === "file_move") {
      if (receipt.afterExists !== true || receipt.sourceAfterExists !== false || receipt.destinationBeforeExists !== false ||
          receipt.afterSha256 !== intent.expectedBefore || intent.expectedAfter !== intent.expectedBefore ||
          receipt.intendedSha256 !== null || !fileBytes(1024 * 1024)) return false;
    } else if (op === "file_delete") {
      if (receipt.afterExists !== false || receipt.sourceAfterExists !== false || receipt.destinationBeforeExists !== null ||
          receipt.afterSha256 !== null || receipt.intendedSha256 !== null || intent.expectedAfter !== null ||
          !fileBytes(1024 * 1024)) return false;
    } else if (op === "directory_create") {
      if (receipt.afterExists !== true || receipt.sourceAfterExists !== null || receipt.destinationBeforeExists !== null ||
          receipt.afterSha256 !== null || receipt.intendedSha256 !== null || intent.expectedAfter !== null ||
          receipt.bytesAffected !== null) return false;
    } else return false;
    const rows = report.obligations.filter(row => row.kind === "native-effect" && row.id === proof.effectId);
    if (rows.length !== 1 || rows[0].state !== "verified-complete" ||
        rows[0].reason !== "native-filesystem-effect-independently-observed") return false;
    ids.add(proof.effectId);
  }
  return report.obligations.every(row =>
    !["native-effect", "unattributed-effect"].includes(row.kind) || row.state !== "verified-complete" ||
    (row.kind === "native-effect" && typeof row.id === "string" && ids.has(row.id)));
}

/** An exit observation may be verified while its external effect remains uncertain. */
function validBuildObservations(report: MissionCompletionReview, run: SessionRun): boolean {
  const proof = report.verification;
  if (proof?.kind !== "artifact-criteria-v2") return true;
  if (!Array.isArray(proof.criteria)) return false;
  for (const item of proof.criteria) {
    if (!item || typeof item !== "object") return false;
    if (item.authority !== "native-build-exit-observation") {
      if (item.kind === "native-check" && item.state === "verified-complete") return false;
      continue;
    }
    if (report.outcome !== "uncertain-external-outcome" || !directWorkspace(proof.workspaceId, run) ||
        item.kind !== "native-check" || !identity(item.criterionId) || !identity(item.requirementId) ||
        typeof item.instructionId !== "string" || !item.instructionId.length || !digest(item.instructionDigest) ||
        !executionWithin(item.admission, report.execution) || !executionWithin(item.execution, report.execution) ||
        item.execution.executionGeneration < item.admission.executionGeneration ||
        item.execution.missionRevision < item.admission.missionRevision ||
        item.execution.startedAt < item.admission.startedAt ||
        typeof item.command !== "string" || !nativeBuildCommands.has(item.command) ||
        !exitCode(item.expectedExitCode) || !exitCode(item.observedExitCode) ||
        item.state !== (item.expectedExitCode === item.observedExitCode ? "verified-complete" : "failed") ||
        item.sourceQualification !== "bounded-local-source-tree-excluding-git-metadata" ||
        !digest(item.sourceRevision) || !digest(item.effectReceiptDigest) || !digest(item.processReceiptDigest) ||
        !identity(item.effectId) ||
        !report.obligations.some(row => row.kind === "criterion" && row.id === item.criterionId && row.state === item.state) ||
        !report.obligations.some(row => row.kind === "native-effect" && row.id === item.effectId && row.state === "uncertain-external-outcome")) return false;
  }
  return true;
}

/** Validate native receipt coverage, not the physical filesystem or its authority. */
function verifiedCriteria(proof: Extract<NonNullable<MissionCompletionReview["verification"]>, { kind: "artifact-criteria-v2" }>,
  report: MissionCompletionReview, run: SessionRun): boolean {
  if (!directWorkspace(proof.workspaceId, run) || !Array.isArray(proof.criteria) ||
      proof.criteria.length < 1 || proof.criteria.length > 16 ||
      !Array.isArray(proof.superseded) || proof.superseded.length > 15) return false;
  const rows = new Set<string>();
  for (const row of report.obligations) {
    const key = JSON.stringify([row.kind, row.id]);
    if (rows.has(key) || !["instruction", "requirement", "criterion", "decision", "native-effect"].includes(row.kind)) return false;
    rows.add(key);
  }
  const criteria = new Set<string>();
  const requirements = new Map<string, string>();
  const requirementRevisions = new Map<string, number>();
  const requirementSources = new Map<string, { instructionId: string; sourceDigest: string; execution: TranscriptExecution }>();
  const originals = new Map<number, string>();
  const admissions = new Map<number, TranscriptExecution>();
  const instructionIds = new Map<string, number>();
  const paths = new Map<string, string>();
  const registerOriginal = (item: Omit<RequirementSource, "requirementId">): boolean => {
    if (!item || typeof item.instructionId !== "string" || !item.instructionId.length ||
        item.instructionId.length > 256 || !digest(item.instructionDigest)) return false;
    const admission = item.admission;
    if (!executionWithin(admission, report.execution)) return false;
    if (!rows.has(JSON.stringify(["instruction", admission.missionRevision]))) return false;
    const original = JSON.stringify([item.instructionId, item.instructionDigest, admission.executionGeneration, admission.startedAt]);
    if ((originals.has(admission.missionRevision) && originals.get(admission.missionRevision) !== original) ||
        (instructionIds.has(item.instructionId) && instructionIds.get(item.instructionId) !== admission.missionRevision)) return false;
    originals.set(admission.missionRevision, original);
    admissions.set(admission.missionRevision, admission);
    instructionIds.set(item.instructionId, admission.missionRevision);
    return true;
  };
  const registerSource = (item: RequirementSource): boolean => {
    if (!item || !identity(item.requirementId) || !registerOriginal(item)) return false;
    const original = originals.get(item.admission.missionRevision);
    if (original === undefined || (requirements.has(item.requirementId) &&
        requirements.get(item.requirementId) !== original)) return false;
    requirements.set(item.requirementId, original);
    requirementRevisions.set(item.requirementId, item.admission.missionRevision);
    requirementSources.set(item.requirementId, { instructionId: item.instructionId,
      sourceDigest: item.instructionDigest, execution: item.admission });
    return true;
  };
  for (const item of proof.criteria) {
    if (!registerSource(item) || !identity(item.criterionId) || criteria.has(item.criterionId) ||
        item.authority !== "native-workspace-observation" || item.state !== "verified-complete" ||
        !pathValid(item.path) || !digest(item.observedSha256) || !digest(item.canonicalPathDigest) ||
        !["artifact-exists", "artifact-sha256", "artifact-text-equals"].includes(item.kind) ||
        (item.kind === "artifact-exists" ? item.expectedSha256 !== null :
          !digest(item.expectedSha256) || item.expectedSha256 !== item.observedSha256) ||
        !rows.has(JSON.stringify(["requirement", item.requirementId])) ||
        !rows.has(JSON.stringify(["criterion", item.criterionId])) ||
        (paths.has(item.path) && paths.get(item.path) !== JSON.stringify([item.observedSha256, item.canonicalPathDigest]))) return false;
    paths.set(item.path, JSON.stringify([item.observedSha256, item.canonicalPathDigest]));
    criteria.add(item.criterionId);
  }
  const activeRequirements = new Set(requirements.keys());
  for (const item of proof.superseded) {
    if (!item || requirements.has(item.requirementId) || !registerSource(item) ||
        !Array.isArray(item.supersededBy) || item.supersededBy.length !== 1 ||
        !identity(item.supersededBy[0])) return false;
  }
  if (requirements.size > 16 || paths.size > 8) return false;
  for (const item of proof.superseded) {
    const replacement = requirementRevisions.get(item.supersededBy[0]);
    // Strictly increasing revisions plus complete target coverage rule out cycles
    // and ensure every retired requirement leads to an active replacement.
    if (replacement === undefined || replacement <= item.admission.missionRevision) return false;
  }
  // Every decision has its own protected original, and retirement edges
  // must be backward, unique and terminate at a verified active contract.
  const decisions = new Map<string, MissionDecisionReview>();
  const retired = new Map<string, string>();
  let priorDecisionRevision = 0;
  for (const decision of report.decisions ?? []) {
    if (decision.execution.missionRevision <= priorDecisionRevision ||
        originals.has(decision.execution.missionRevision) ||
        !registerOriginal({ instructionId: decision.instructionId, instructionDigest: decision.sourceDigest,
          admission: decision.execution }) ||
        [...decision.supersedes, ...decision.contradicts].some(id => !decisions.has(id) || retired.has(id)) ||
        decision.supersedes.some(id => decision.contradicts.includes(id))) return false;
    priorDecisionRevision = decision.execution.missionRevision;
    decisions.set(decision.id, decision);
    for (const id of decision.supersedes) retired.set(id, decision.id);
  }
  const activeDecisions = new Set<string>();
  for (const decision of decisions.values()) {
    if (decision.confirmation && decision.verificationCriterionIds?.length &&
        !contractSourcesMatch(decision.confirmation, decision, requirementSources, decisions)) return false;
    if (retired.has(decision.id)) {
      if (decision.state !== "superseded") return false;
      continue;
    }
    if (decision.state !== "active" || decision.associationStatus !== "resolved" ||
        decision.acceptance !== "native-user-confirmed" || !decision.confirmation ||
        !decision.verificationCriterionIds?.length || !decision.requirementIds.length || decision.taskIds.length ||
        decision.contradicts.some(id => !retired.has(id)) ||
        !rows.has(JSON.stringify(["decision", decision.id]))) return false;
    const expected = new Set<string>();
    for (const id of decision.requirementIds) {
      const sourceRevision = requirementRevisions.get(id);
      if (!activeRequirements.has(id) || sourceRevision === undefined ||
          sourceRevision >= decision.execution.missionRevision ||
          (admissions.get(sourceRevision)?.executionGeneration ?? Infinity) >= decision.execution.executionGeneration) return false;
      for (const criterion of proof.criteria) {
        if (criterion.requirementId === id) expected.add(criterion.criterionId);
      }
    }
    if (expected.size !== decision.verificationCriterionIds.length ||
        decision.verificationCriterionIds.some(id => !expected.has(id))) return false;
    activeDecisions.add(decision.id);
  }
  const instructions = report.obligations.filter(row => row.kind === "instruction");
  let previous: TranscriptExecution | undefined;
  for (const admission of [...admissions.values()].sort((a, b) => a.missionRevision - b.missionRevision)) {
    if (previous && (admission.startedAt <= previous.startedAt || admission.executionGeneration <= previous.executionGeneration)) return false;
    previous = admission;
  }
  return instructions.length === report.execution.missionRevision &&
    instructions.every(row => typeof row.id === "number" && revision(row.id) && row.id >= 1 && row.id <= instructions.length && originals.has(row.id)) &&
    report.obligations.every(row =>
      (row.kind !== "criterion" || typeof row.id === "string" && criteria.has(row.id)) &&
      (row.kind !== "requirement" || typeof row.id === "string" && activeRequirements.has(row.id)) &&
      (row.kind !== "decision" || typeof row.id === "string" && activeDecisions.has(row.id)));
}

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
  if (report.decisions !== undefined && !decisionReviews(report.decisions, sessionId, report.execution)) return null;
  if (!validBuildObservations(report, run)) return null;
  if (!validReconciledEffects(report, run)) return null;
  if (report.outcome === "verified") {
    const proof = report.verification;
    if (!proof || report.obligations.some(row => row.state !== "verified-complete")) return null;
    if (proof.kind === "artifact-criteria-v2") {
      return verifiedCriteria(proof, report, run) ? report : null;
    }
    if (report.decisions?.length || report.reconciledEffects?.length ||
        report.obligations.some(row => row.kind === "decision" || row.kind === "native-effect" || row.kind === "unattributed-effect")) return null;
    if (typeof proof.instructionId !== "string" || !digest(proof.instructionDigest)) return null;
    if (proof.kind === "exact-response-v1") {
      if (typeof proof.responseId !== "string" || !digest(proof.responseDigest)) return null;
    } else if (proof.kind === "artifact-digest-v1") {
      if (!directWorkspace(proof.workspaceId, run) ||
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
