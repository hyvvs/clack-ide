import type { UIMessage } from "ai";
import { canonicalJson } from "./canonicalJson";
import type { SessionMeta, TranscriptExecution } from "./sessions";
import type { Todo } from "./todos";

type RecordValue = Record<string, unknown>;
export type CompiledCriterionRequirement = {
  id: string;
  instructionId: string;
  execution: TranscriptExecution;
  sourceDigest: string;
  supersedesIds: string[];
  state: "active" | "superseded";
  criteria: { id: string; kind: string; requiredTaskIds: string[]; taskAssociationStatus: string }[];
};
const object = (value: unknown): value is RecordValue => !!value && typeof value === "object" && !Array.isArray(value);
const bounded = (value: unknown, max: number): value is string =>
  typeof value === "string" && !!value.trim() && value.length <= max;
const allowed = (value: RecordValue, keys: string[]) => Object.keys(value).every(key => keys.includes(key));
const invalid = () => new Error("Native acceptance criteria contradict or omit their admitted originals.");

export function initialAdmissionExecution(mission: NonNullable<SessionMeta["mission"]>, revision: number): TranscriptExecution {
  const startedAt = mission.runStarts[revision - 1];
  const recoveries = mission.recoveryStarts ?? [];
  return { missionId: mission.id, missionRevision: revision, startedAt,
    executionGeneration: mission.generation - mission.runStarts.length - recoveries.length +
      revision + recoveries.filter(start => start < startedAt).length };
}

function refs(value: unknown): string[] {
  if (value === undefined) return [];
  if (!Array.isArray(value) || value.length > 8 || !value.every(id => bounded(id, 128)) ||
      new Set(value).size !== value.length) throw invalid();
  return value;
}

function validPath(value: unknown): value is string {
  return typeof value === "string" && value.length > 0 && new TextEncoder().encode(value).length <= 1024 &&
    !value.includes(":") && !Array.from(value).some(char => char.charCodeAt(0) < 32 || (char.charCodeAt(0) >= 127 && char.charCodeAt(0) <= 159)) &&
    !value.replace(/\\/g, "/").split("/").some(part => ["", ".", ".."].includes(part));
}

function condition(value: unknown): RecordValue {
  if (!object(value)) throw invalid();
  switch (value.kind) {
    case "artifact-exists":
      if (allowed(value, ["kind", "path"]) && validPath(value.path)) return value;
      break;
    case "artifact-sha256":
      if (allowed(value, ["kind", "path", "sha256"]) && validPath(value.path) &&
          typeof value.sha256 === "string" && /^[a-f0-9]{64}$/.test(value.sha256)) return value;
      break;
    case "artifact-text-equals":
      if (allowed(value, ["kind", "path", "text"]) && validPath(value.path) &&
          typeof value.text === "string" && value.text.length > 0 && value.text.length <= 4096) return value;
      break;
    case "native-check":
      if (allowed(value, ["kind", "command", "expectedExitCode"]) && bounded(value.command, 240) &&
          typeof value.expectedExitCode === "number" && Number.isInteger(value.expectedExitCode) &&
          value.expectedExitCode >= -2147483648 && value.expectedExitCode <= 2147483647) return value;
      break;
    case "human-review":
      if (allowed(value, ["kind", "description"]) && bounded(value.description, 512)) return value;
      break;
  }
  throw invalid();
}

/** Rebuild the declaration index independently. Native retains actual
 * criterion content; model context references the already protected source. */
export function compileDeclaredCriteria(
  instructions: { revision: number; original: UIMessage | null }[],
  todos: Todo[], nativeCriteria: unknown, tasks: unknown[], session: SessionMeta,
  mission: NonNullable<SessionMeta["mission"]>, checkedExecution: (value: unknown) => TranscriptExecution,
): CompiledCriterionRequirement[] {
  const records = new Map<string, RecordValue>();
  const retired = new Set<string>();
  const criterionIds = new Set<string>();
  let chars = 0;
  for (const { revision, original } of instructions) {
    if (original?.parts.length !== 1 || original.parts[0].type !== "text") continue;
    const source = original.parts[0].text;
    if (!source.trimStart().startsWith("{")) continue;
    let body: unknown;
    try { body = JSON.parse(source); } catch { continue; }
    if (!object(body) || body.clackAcceptance !== 2) continue;
    chars += source.length;
    if (chars > 8192 || !allowed(body, ["clackAcceptance", "workspaceId", "requirements"]) ||
        (body.workspaceId != null && !bounded(body.workspaceId, 1024)) || !Array.isArray(body.requirements) ||
        !body.requirements.length || records.size + body.requirements.length > 16) throw invalid();
    const execution = initialAdmissionExecution(mission, revision);
    if (revision === mission.revision && body.workspaceId != null &&
        (session.run?.workspaceId !== body.workspaceId ||
         (session.run.checkoutId != null && session.run.checkoutId !== body.workspaceId))) throw invalid();
    const prior = new Set(records.keys());
    for (const requirement of body.requirements) {
      if (!object(requirement) || !allowed(requirement, ["id", "title", "description", "supersedesIds", "criteria"]) ||
          !bounded(requirement.id, 128) || records.has(requirement.id) || !bounded(requirement.title, 160) ||
          (requirement.description != null && (typeof requirement.description !== "string" || requirement.description.length > 512)) ||
          !Array.isArray(requirement.criteria) || !requirement.criteria.length || requirement.criteria.length > 8) throw invalid();
      const supersedesIds = refs(requirement.supersedesIds);
      if (supersedesIds.some(id => !prior.has(id) || retired.has(id))) throw invalid();
      for (const id of supersedesIds) retired.add(id);
      const criteria = requirement.criteria.map((criterion: unknown) => {
        if (!object(criterion) || !allowed(criterion, ["id", "condition", "requiredTaskIds"]) ||
            !bounded(criterion.id, 128) || criterionIds.has(criterion.id) || criterionIds.size >= 16) throw invalid();
        criterionIds.add(criterion.id);
        const requiredTaskIds = refs(criterion.requiredTaskIds);
        const resolved = requiredTaskIds.every(id => tasks.some(task => {
          if (!object(task) || task.id !== id || task.sourceSessionId !== session.id ||
              !object(task.sourceExecution) || task.sourceExecution.missionId !== mission.id ||
              !Array.isArray(task.requirementIds) || !task.requirementIds.includes(requirement.id)) return false;
          const previous = checkedExecution(task.sourceExecution);
          return previous.executionGeneration < execution.executionGeneration && !!mission.instructionIds?.[previous.missionRevision - 1];
        }));
        return { id: criterion.id, condition: condition(criterion.condition), requiredTaskIds,
          taskAssociationStatus: resolved ? "resolved" : "unresolved" };
      });
      records.set(requirement.id, { id: requirement.id, title: requirement.title,
        description: requirement.description ?? null, supersedesIds, criteria, instructionId: original.id,
        execution, workspaceId: body.workspaceId ?? null, authority: "admitted-user-role", acceptance: "not-attested" });
    }
  }
  for (const todo of todos) {
    if (Object.keys(todo).includes("criteria")) throw invalid();
    const record = records.get(todo.id);
    if (record) {
      if (record.title !== todo.title || record.description !== (todo.description ?? null) ||
          canonicalJson(record.supersedesIds) !== canonicalJson(todo.supersedesIds ?? []) ||
          (todo.superseded && !retired.has(todo.id))) throw invalid();
    } else if (todo.supersedesIds?.some(id => records.has(id))) throw invalid();
  }
  const actual = nativeCriteria === undefined ? [] : nativeCriteria;
  if (!Array.isArray(actual) || actual.length !== records.size) throw invalid();
  return [...records.values()].map((record, index) => {
    const entry = actual[index];
    if (!object(entry)) throw invalid();
    const todo = todos.find(todo => todo.id === record.id);
    const state = retired.has(String(record.id)) ? "superseded" : "active";
    const materialization = !todo ? "todo-unrecorded" :
      state === "superseded" && !todo.superseded ? "todo-supersession-pending" : "todo-recorded";
    const { sourceDigest, ...rest } = entry;
    if (typeof sourceDigest !== "string" || !/^[a-f0-9]{64}$/.test(sourceDigest) ||
        canonicalJson(rest) !== canonicalJson({ ...record, state, materialization })) throw invalid();
    const { title: _title, description: _description, criteria, ...reference } = rest;
    if (!Array.isArray(criteria)) throw invalid();
    return { ...reference, id: String(record.id), instructionId: String(record.instructionId),
      execution: checkedExecution(record.execution), supersedesIds: record.supersedesIds as string[], state,
      sourceDigest, criteria: criteria.map(({ condition, ...criterion }) => ({ ...criterion, kind: condition.kind })) };
  });
}
