import { invoke } from "@tauri-apps/api/core";
import type { TranscriptExecution } from "./sessions";

type DecisionSource = {
  id: string;
  instructionId: string;
  sourceDigest: string;
  execution: TranscriptExecution;
};

export type DecisionConfirmation = {
  kind: "native-decision-confirmation-v1";
  sessionId: string;
  decisionId: string;
  instructionId: string;
  sourceDigest: string;
  confirmationExecution: TranscriptExecution;
  confirmedAt: number;
};

export type MissionDecisionReview = DecisionSource & {
  content: string;
  authority: "admitted-user-role";
  acceptance: "not-attested" | "native-user-confirmed";
  confirmation?: DecisionConfirmation;
  state: "active" | "conflicted" | "superseded";
  associationStatus: "resolved" | "unresolved";
  requirementIds: string[];
  taskIds: string[];
  supersedes: string[];
  contradicts: string[];
};

const digest = (value: unknown) => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const id = (value: unknown) => typeof value === "string" && !!value.trim() && value.length <= 128;
const instructionId = (value: unknown) => typeof value === "string" && value.length > 0 && value.length <= 256;
const integer = (value: unknown): value is number => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const refs = (value: unknown) => Array.isArray(value) && value.length <= 8 && value.every(id) && new Set(value).size === value.length;

/** This is receipt/lineage validation, not authentication of a person or
 * permission to act. The native dialog and native persistence own consent. */
export function executionWithin(value: unknown, current: TranscriptExecution): value is TranscriptExecution {
  if (!value || typeof value !== "object" || Object.keys(value).length !== 4) return false;
  const execution = value as TranscriptExecution;
  return execution.missionId === current.missionId &&
    integer(execution.missionRevision) && execution.missionRevision > 0 && execution.missionRevision <= current.missionRevision &&
    integer(execution.executionGeneration) && execution.executionGeneration >= execution.missionRevision &&
    execution.executionGeneration <= current.executionGeneration &&
    integer(execution.startedAt) && execution.startedAt <= current.startedAt &&
    (execution.missionRevision === current.missionRevision
      ? execution.startedAt === current.startedAt
      : execution.startedAt < current.startedAt && execution.executionGeneration < current.executionGeneration);
}

export function decisionConfirmation(value: unknown, sessionId: string, source: DecisionSource,
  current: TranscriptExecution): DecisionConfirmation | null {
  if (!value || typeof value !== "object" || Object.keys(value).length !== 7) return null;
  const receipt = value as DecisionConfirmation;
  if (receipt.kind !== "native-decision-confirmation-v1" || receipt.sessionId !== sessionId ||
      receipt.decisionId !== source.id || receipt.instructionId !== source.instructionId ||
      !digest(receipt.sourceDigest) || receipt.sourceDigest !== source.sourceDigest ||
      !executionWithin(receipt.confirmationExecution, current) ||
      !executionWithin(source.execution, receipt.confirmationExecution) ||
      !integer(receipt.confirmedAt) || receipt.confirmedAt < receipt.confirmationExecution.startedAt) return null;
  return receipt;
}

export function decisionReviews(value: unknown, sessionId: string, current: TranscriptExecution): MissionDecisionReview[] | null {
  if (!Array.isArray(value) || value.length > 32) return null;
  const ids = new Set<string>();
  const instructions = new Set<string>();
  for (const raw of value) {
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
    const record = raw as MissionDecisionReview;
    if (!id(record.id) || ids.has(record.id) || !instructionId(record.instructionId) || instructions.has(record.instructionId) ||
        typeof record.content !== "string" || !record.content.trim() || record.content.length > 512 ||
        !digest(record.sourceDigest) || !executionWithin(record.execution, current) ||
        record.authority !== "admitted-user-role" || !["active", "conflicted", "superseded"].includes(record.state) ||
        !["resolved", "unresolved"].includes(record.associationStatus) ||
        ![record.requirementIds, record.taskIds, record.supersedes, record.contradicts].every(refs) ||
        (record.acceptance === "native-user-confirmed"
          ? !decisionConfirmation(record.confirmation, sessionId, record, current)
          : record.acceptance !== "not-attested" || record.confirmation !== undefined)) return null;
    ids.add(record.id);
    instructions.add(record.instructionId);
  }
  return value;
}

/** Select the exact statement; native code displays and revalidates it. */
export async function confirmMissionDecision(sessionId: string, decision: MissionDecisionReview): Promise<void> {
  await invoke("conversation_mission_confirm_decision", {
    sessionId, missionId: decision.execution.missionId, decisionId: decision.id, sourceDigest: decision.sourceDigest,
  });
}
