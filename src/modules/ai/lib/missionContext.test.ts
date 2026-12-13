import type { UIMessage } from "ai";
import { describe, expect, it } from "vitest";
import { compileMissionContext, restoreMissingInstructions } from "./missionContext";
import { transcriptExecution, type SessionMeta } from "./sessions";

const id = "11111111-1111-4111-8111-111111111111";
const session: SessionMeta = {
  id: "chat", title: "Mission", createdAt: 1, updatedAt: 2,
  mission: { id, revision: 2, generation: 3, runStarts: [10, 20], instructionIds: ["one", "two"], recoveryStarts: [10] },
  run: { state: "running", startedAt: 20, missionId: id, missionRevision: 2, executionGeneration: 3 },
};
const originals: UIMessage[] = [
  { id: "one", role: "user", parts: [{ type: "text", text: "Original first instruction" }] },
  { id: "two", role: "user", parts: [{ type: "text", text: "Original second instruction" }] },
];
const snapshot = () => ({
  sessionId: session.id, mission: structuredClone(session.mission), execution: transcriptExecution(session.run),
  transcriptRevision: 8, instructions: originals.map((original, index) => ({ revision: index + 1, original: structuredClone(original) as UIMessage | null })),
  requirements: { revision: 2, todos: [{ id: "retained", title: "Verify output", description: "Check the deliverable", status: "pending" }] },
  peerRevision: 7, tasks: [{ id: "child", status: "completed", resultSource: "source-session-unavailable" }], unattributedTaskIds: ["legacy"],
  toolEffects: [], unattributedToolEffects: [],
});

describe("deterministic mission context", () => {
  it("reconciles typed criteria with protected originals and rejects weakening or fabricated approval", () => {
    const body = { clackAcceptance: 2, requirements: [{ id: "deliver", title: "Deliver", criteria: [
      { id: "file", condition: { kind: "artifact-exists", path: "report.txt" } },
      { id: "review", condition: { kind: "human-review", description: "Review accuracy" } },
    ] }] };
    const declaration: UIMessage = { id: "one", role: "user", parts: [{ type: "text", text: JSON.stringify(body) }] };
    const source = snapshot();
    source.instructions[0].original = declaration;
    const record = { ...body.requirements[0], description: null, supersedesIds: [],
      criteria: body.requirements[0].criteria.map(criterion => ({ ...criterion, requiredTaskIds: [], taskAssociationStatus: "resolved" })),
      instructionId: "one", execution: { missionId: id, missionRevision: 1, executionGeneration: 1, startedAt: 10 },
      workspaceId: null, sourceDigest: "a".repeat(64), authority: "admitted-user-role", acceptance: "not-attested",
      state: "active", materialization: "todo-unrecorded" };
    const linked = { ...source, requirements: { ...source.requirements, criteria: [record] } };
    const messages = [declaration, originals[1]];
    const packet = compileMissionContext(linked, session, messages);
    expect(packet).toContain('"kind":"human-review"');
    expect(packet).toContain('"materialization":"todo-unrecorded"');
    expect(packet).not.toContain("Review accuracy");
    for (const invalid of [
      { ...record, acceptance: "user-approved" },
      { ...record, state: "superseded" },
      { ...record, criteria: record.criteria.slice(0, 1) },
      { ...record, materialization: "todo-recorded" },
    ]) expect(() => compileMissionContext({ ...linked, requirements: { ...linked.requirements, criteria: [invalid] } }, session, messages)).toThrow(/criteri/i);
    expect(() => compileMissionContext({ ...linked, requirements: { ...linked.requirements, todos: [
      { id: "deliver", title: "Weakened", description: "", status: "completed" },
    ] } }, session, messages)).toThrow(/criteri/i);
  });
  it("does not allow a native packet to omit explicitly admitted criteria", () => {
    const source = snapshot();
    const declaration: UIMessage = { id: "one", role: "user", parts: [{ type: "text", text: JSON.stringify({
      clackAcceptance: 2, requirements: [{ id: "deliver", title: "Deliver", criteria: [{ id: "file",
        condition: { kind: "artifact-exists", path: "report.txt" } }] }],
    }) }] };
    source.instructions[0].original = declaration;
    expect(() => compileMissionContext(source, session, [declaration, originals[1]])).toThrow(/criteri/i);
  });
  it("reconstructs the complete prior criterion contract and validates its native confirmation sources", () => {
    const first = { clackAcceptance: 2, requirements: [{ id: "deliver", title: "Deliver", criteria: [
      { id: "exists", condition: { kind: "artifact-exists", path: "report.txt" } },
      { id: "exact", condition: { kind: "artifact-text-equals", path: "report.txt", text: "report" } },
    ] }] };
    const second = { clackDecision: 1, id: "choice", content: "Use both criteria", requirementIds: ["deliver"],
      verificationCriterionIds: ["exists", "exact"] };
    const messages = [first, second].map((body, index): UIMessage => ({
      id: originals[index].id, role: "user", parts: [{ type: "text", text: JSON.stringify(body) }],
    }));
    const initial = { missionId: id, missionRevision: 1, executionGeneration: 1, startedAt: 10 };
    const later = { missionId: id, missionRevision: 2, executionGeneration: 3, startedAt: 20 };
    const requirement = { ...first.requirements[0], description: null, supersedesIds: [],
      criteria: first.requirements[0].criteria.map(criterion => ({ ...criterion, requiredTaskIds: [], taskAssociationStatus: "resolved" })),
      instructionId: "one", execution: initial, workspaceId: null, sourceDigest: "a".repeat(64),
      authority: "admitted-user-role", acceptance: "not-attested", state: "active", materialization: "todo-unrecorded" };
    const confirmation = { kind: "native-decision-contract-confirmation-v2", sessionId: session.id,
      decisionId: "choice", instructionId: "two", sourceDigest: "b".repeat(64), confirmationExecution: later,
      confirmedAt: 21, contractSources: [{ instructionId: "one", sourceDigest: requirement.sourceDigest }] };
    const decision = { id: second.id, content: second.content, requirementIds: second.requirementIds,
      verificationCriterionIds: second.verificationCriterionIds, instructionId: "two", execution: later,
      sourceDigest: confirmation.sourceDigest, authority: "admitted-user-role", acceptance: "native-user-confirmed",
      confirmation, state: "active", associationStatus: "resolved", taskIds: [], supersedes: [], contradicts: [] };
    const source = snapshot();
    const linked = { ...source, instructions: messages.map((original, index) => ({ original, revision: index + 1 })),
      requirements: { ...source.requirements, criteria: [requirement] }, decisions: [decision] };
    const packet = compileMissionContext(linked, session, messages);
    expect(packet).toContain('"verificationCriterionIds":["exists","exact"]');
    expect(packet).toContain('"acceptance":"native-user-confirmed"');
    expect(packet).not.toContain(second.content);
    for (const change of [
      { contractSources: [] }, { contractSources: [{ instructionId: "one", sourceDigest: "c".repeat(64) }] },
      { kind: "native-decision-confirmation-v1", contractSources: undefined },
    ]) expect(() => compileMissionContext({ ...linked, decisions: [{ ...decision, confirmation: { ...confirmation, ...change } }] },
      session, messages)).toThrow(/decision/i);
    for (const verificationCriterionIds of [["exists"], ["exists", "unknown"], ["exists", "exact", "extra"]]) {
      const altered = [messages[0], { ...messages[1], parts: [{ type: "text" as const,
        text: JSON.stringify({ ...second, verificationCriterionIds }) }] }];
      expect(() => compileMissionContext({ ...linked,
        instructions: altered.map((original, index) => ({ original, revision: index + 1 })),
        decisions: [{ ...decision, verificationCriterionIds }] }, session, altered)).toThrow(/decision/i);
    }
    expect(() => compileMissionContext({ ...linked, requirements: { ...linked.requirements,
      criteria: [{ ...requirement, sourceDigest: "d".repeat(64) }] } }, session, messages)).toThrow(/decision/i);
  });
  it("rejects a native snapshot that omits an explicitly declared decision", () => {
    const source = snapshot();
    const decision: UIMessage = { id: "one", role: "user", parts: [{ type: "text", text: JSON.stringify({ clackDecision: 1, id: "storage", content: "Use existing ledger" }) }] };
    source.instructions[0].original = decision;
    expect(() => compileMissionContext(source, session, [decision, originals[1]])).toThrow(/decision/i);
  });
  it("preserves explicit conflict history and rejects forged consent or retroactive decision links", () => {
    const first = { clackDecision: 1, id: "storage", content: "Use existing ledger" };
    const second = { clackDecision: 1, id: "alternative", content: "Use alternative", contradicts: ["storage"],
      requirementIds: ["retained"], taskIds: ["child"] };
    const messages = [first, second].map((body, index): UIMessage => ({
      id: originals[index].id, role: "user", parts: [{ type: "text", text: JSON.stringify(body) }],
    }));
    const initial = { missionId: id, missionRevision: 1, executionGeneration: 1, startedAt: 10 };
    const later = { missionId: id, missionRevision: 2, executionGeneration: 3, startedAt: 20 };
    const common = { authority: "admitted-user-role", acceptance: "not-attested", sourceDigest: "a".repeat(64),
      state: "conflicted", associationStatus: "resolved", supersedes: [] };
    const records = [
      { ...common, id: first.id, content: first.content, instructionId: "one", execution: initial,
        requirementIds: [], taskIds: [], contradicts: [] },
      { ...common, id: second.id, content: second.content, instructionId: "two", execution: later,
        requirementIds: second.requirementIds, taskIds: second.taskIds, contradicts: second.contradicts },
    ];
    const source = snapshot();
    const linked = { ...source, instructions: messages.map((original, index) => ({ original, revision: index + 1 })),
      requirements: { ...source.requirements, admissions: { retained: { execution: initial, instructionId: "one" } } },
      tasks: [{ ...source.tasks[0], sourceSessionId: session.id, sourceExecution: initial }], decisions: records };
    const packet = compileMissionContext(linked, session, messages);
    expect(packet).toContain('"id":"storage"');
    expect(packet).toContain('"state":"conflicted"');
    expect(packet).not.toContain(first.content);
    expect(packet).toContain('"acceptance":"not-attested"');
    expect(compileMissionContext(JSON.parse(JSON.stringify(linked)), session, messages)).toBe(packet);
    const confirmation = { kind: "native-decision-confirmation-v1", sessionId: session.id,
      decisionId: first.id, instructionId: "one", sourceDigest: records[0].sourceDigest,
      confirmationExecution: { ...initial, executionGeneration: 2 }, confirmedAt: 12 };
    const confirmed = { ...records[0], acceptance: "native-user-confirmed", confirmation };
    const accepted = compileMissionContext({ ...linked, decisions: [confirmed, records[1]] }, session, messages);
    expect(accepted).toContain('"acceptance":"native-user-confirmed"');
    expect(accepted).toContain('"confirmation":{"confirmedAt":12,"executionGeneration":2,"missionRevision":1}');
    expect(accepted).toContain("not identity, permissions or fulfillment");
    for (const forged of [
      { ...confirmation, sessionId: "foreign" },
      { ...confirmation, decisionId: second.id },
      { ...confirmation, instructionId: "two" },
      { ...confirmation, sourceDigest: "b".repeat(64) },
      { ...confirmation, confirmationExecution: { ...initial, executionGeneration: 3 } },
      { ...confirmation, confirmedAt: 9 },
      { ...confirmation, permission: true },
    ]) expect(() => compileMissionContext({ ...linked, decisions: [{ ...confirmed, confirmation: forged }, records[1]] }, session, messages)).toThrow();
    expect(() => compileMissionContext({ ...linked, decisions: [{ ...confirmed, confirmation: undefined }, records[1]] }, session, messages)).toThrow(/decision/i);
    for (const invalid of [
      { ...records[1], acceptance: "user-approved" },
      { ...records[1], content: "Modified content" },
      { ...records[1], state: "active" },
      { ...records[1], execution: { ...later, missionId: "foreign" } },
      { ...records[1], sourceDigest: "invalid" },
    ]) expect(() => compileMissionContext({ ...linked, decisions: [records[0], invalid] }, session, messages)).toThrow(/decision/i);
    const late = { ...linked, tasks: [{ ...linked.tasks[0], sourceExecution: later }] };
    expect(() => compileMissionContext(late, session, messages)).toThrow(/decision/i);
    const unresolved = { ...late, decisions: [records[0], { ...records[1], associationStatus: "unresolved" }] };
    expect(compileMissionContext(unresolved, session, messages)).toContain('"associationStatus":"unresolved"');
  });
  it("restores only missing protected originals into an exact durable prefix, with a retained SDK tail", () => {
    const middle: UIMessage = { id: "middle", role: "assistant", parts: [{ type: "text", text: "Earlier result" }] };
    const tail: UIMessage = { id: "tail", role: "assistant", parts: [] };
    const durable = [originals[0], middle, originals[1]];
    const captured = [middle, originals[1], tail];
    expect(restoreMissingInstructions(captured, durable, ["one", "two"])).toEqual([...durable, tail]);
    expect(captured).toEqual([middle, originals[1], tail]);
    for (const contradictory of [
      [originals[1], middle, tail],
      [originals[1], tail],
      [middle, { ...originals[1], parts: [] }, tail],
      [middle, originals[1], originals[1], tail],
      [middle],
    ]) expect(() => restoreMissingInstructions(contradictory, durable, ["one", "two"])).toThrow(/safely restore/);
    expect(() => restoreMissingInstructions(captured, [middle, originals[1]], ["one", "two"])).toThrow(/safely restore/);
  });
  it("retains scoped obligations and exact original references without elevating user text", () => {
    const source = snapshot();
    const packet = compileMissionContext(source, session, originals);
    expect(compileMissionContext(JSON.parse(JSON.stringify(source)), session, originals)).toBe(packet);
    expect(packet).toContain('"messageId":"one"');
    expect(packet).toContain('"messageId":"two"');
    expect(packet).toContain("Check the deliverable");
    expect(packet).toContain("source-session-unavailable");
    expect(packet).toContain("not independent semantic verification");
    expect(packet).not.toContain("Original first instruction");
    expect(packet).not.toContain("Original second instruction");
    source.transcriptRevision++;
    source.peerRevision++;
    expect(compileMissionContext(source, session, originals)).toBe(packet);
    source.requirements.todos[0].status = "completed";
    source.requirements.revision++;
    expect(compileMissionContext(source, session, originals)).not.toBe(packet);
  });
  it("rejects missing, reordered, duplicate or edited original instructions", () => {
    for (const messages of [[originals[1]], [...originals].reverse(), [...originals, originals[0]],
      [{ ...originals[0], role: "assistant" as const }, originals[1]],
      [{ ...originals[0], parts: [{ type: "text" as const, text: "Changed instruction" }] }, originals[1]]]) {
      expect(() => compileMissionContext(snapshot(), session, messages)).toThrow(/durable original/);
    }
  });
  it("rejects stale execution and malformed requirements rather than falling back to empty state", () => {
    const stale = snapshot();
    if (!stale.execution) throw new Error("Missing fixture execution");
    stale.execution = { ...stale.execution, executionGeneration: 2 };
    expect(() => compileMissionContext(stale, session, originals)).toThrow(/replaced execution/);
    const malformed = snapshot();
    malformed.requirements.todos[0].status = "invented";
    expect(() => compileMissionContext(malformed, session, originals)).toThrow(/invalid/);
  });
  it("retains effect receipts and distinguishes unbound uncertainty from mission evidence", () => {
    const source = { ...snapshot(), toolEffects: [{ id: "http-receipt", state: "interrupted", effect: "unknown" }], unattributedToolEffects: [{ id: "legacy-receipt", effect: "possible", attribution: "historical-unknown" }] };
    const packet = compileMissionContext(source, session, originals);
    expect(packet).toContain('"id":"http-receipt"');
    expect(packet).toContain('"id":"legacy-receipt"');
    expect(packet).toContain('"attribution":"historical-unknown"');
    source.toolEffects[0].state = "running";
    expect(compileMissionContext(source, session, originals)).not.toBe(packet);
  });
  it("represents unknown legacy source without fabricating a message identity", () => {
    const legacy = structuredClone(session);
    if (!legacy.mission?.instructionIds) throw new Error("Missing fixture instruction identity");
    legacy.mission.instructionIds[0] = null;
    const source = snapshot();
    source.mission = legacy.mission;
    source.instructions[0].original = null;
    expect(compileMissionContext(source, legacy, [originals[1]])).toContain('"messageId":null,"revision":1,"source":"historical-unknown"');
  });
  it("retains requirement admission identities and rejects foreign or contradictory links", () => {
    const admission = { execution: { missionId: id, missionRevision: 1, executionGeneration: 1, startedAt: 10 }, instructionId: "one" };
    const source = snapshot();
    const linked = { ...source, requirements: { ...source.requirements, admissions: { retained: admission } } };
    expect(compileMissionContext(linked, session, originals)).toContain('"admission":');
    expect(compileMissionContext(linked, session, originals)).toContain('"instructionId":"one"');
    expect(compileMissionContext(source, session, originals)).toContain('"admission":null');
    for (const invalid of [
      { ...admission, instructionId: "two" },
      { ...admission, execution: { ...admission.execution, missionId: "foreign" } },
      { ...admission, execution: { ...admission.execution, executionGeneration: 3 } },
    ]) expect(() => compileMissionContext({ ...linked, requirements: { ...linked.requirements, admissions: { retained: invalid } } }, session, originals)).toThrow(/admission/);
    expect(() => compileMissionContext({ ...linked, requirements: { ...linked.requirements, admissions: {} } }, session, originals)).toThrow(/admission/);
  });
  it("only hydrates revalidated shared response text while current permission permits it", () => {
    const source = { ...snapshot(), tasks: [{ id: "child", status: "completed", resultSource: "revalidated-original", resultTextStatus: "available", resultText: "Previously shared evidence", resultWitness: { responseDigest: "a".repeat(64) } }] };
    const allowed = compileMissionContext(source, session, originals, true);
    expect(allowed).toContain("Previously shared evidence");
    const denied = compileMissionContext(source, session, originals);
    expect(denied).not.toContain("Previously shared evidence");
    expect(denied).toContain("permission-denied");
    expect(denied).toContain("a".repeat(64));
    expect(denied).not.toBe(allowed);
    source.tasks[0].resultSource = "historical-unattested";
    expect(() => compileMissionContext(source, session, originals, true)).toThrow(/invalid/);
  });
  it("rejects task links outside the requesting mission's durable requirements", () => {
    const source = snapshot();
    const task = { ...source.tasks[0], sourceSessionId: session.id, sourceExecution: source.execution, requirementIds: ["foreign"] };
    expect(() => compileMissionContext({ ...source, tasks: [task] }, session, originals)).toThrow(/requirement/);
    expect(() => compileMissionContext({ ...source, tasks: [{ ...task, requirementIds: ["retained", "retained"] }] }, session, originals)).toThrow(/requirement/);
    const admission = { execution: { missionId: id, missionRevision: 1, executionGeneration: 1, startedAt: 10 }, instructionId: "one" };
    const linked = { ...source, requirements: { ...source.requirements, admissions: { retained: admission } },
      tasks: [{ ...task, requirementIds: ["retained"] }] };
    const packet = compileMissionContext(linked, session, originals);
    expect(packet).toContain('"requirementIds":["retained"]');
    expect(compileMissionContext(JSON.parse(JSON.stringify(linked)), session, originals)).toBe(packet);
    expect(() => compileMissionContext({ ...linked, tasks: [{ ...linked.tasks[0], sourceSessionId: "worker" }] }, session, originals)).toThrow(/requirement/);
    expect(() => compileMissionContext({ ...linked, tasks: [{ ...linked.tasks[0], sourceExecution: { ...admission.execution, executionGeneration: 3 } }] }, session, originals)).toThrow(/requirement/);
    expect(() => compileMissionContext({ ...linked, requirements: { ...linked.requirements, admissions: { retained: { execution: source.execution, instructionId: "two" } } },
      tasks: [{ ...linked.tasks[0], sourceExecution: admission.execution }] }, session, originals)).toThrow(/requirement/);
  });
});
