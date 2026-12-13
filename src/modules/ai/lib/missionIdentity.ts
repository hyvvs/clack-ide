/** Canonical admission identity, independent of provider batches and turns.
 * The native session CAS validates every change to this lineage. */
export type MissionIdentity = {
  id: string;
  revision: number;
  generation: number;
  runStarts: number[];
  /** Exact original user-message IDs, aligned to admission revisions.
   * Null denotes an older admission whose source was never recorded. */
  instructionIds?: (string | null)[];
  /** One explicit recovery per logical run. Omitted on pre-upgrade records. */
  recoveryStarts?: number[];
};

export function boundInstructionIds(current: MissionIdentity | undefined, history: readonly MissionIdentity[] = []): string[] {
  return [...history, ...(current ? [current] : [])].flatMap((record) =>
    (record.instructionIds ?? []).filter((id): id is string => id !== null));
}

type ExecutionIdentity = {
  startedAt: number;
  missionId?: string;
  missionRevision?: number;
  executionGeneration?: number;
  recoveryAttempts?: number;
};

export function sameExecution(a: ExecutionIdentity | undefined, b: ExecutionIdentity | undefined): boolean {
  return !!a && !!b && a.startedAt === b.startedAt && a.missionId === b.missionId &&
    a.missionRevision === b.missionRevision && a.executionGeneration === b.executionGeneration &&
    (a.recoveryAttempts ?? 0) === (b.recoveryAttempts ?? 0);
}

/** A retry retains the accepted requirements and logical run ID, but must
 * retire the preceding execution generation before any new effects. */
export function recoverMission(current: MissionIdentity | undefined, run: ExecutionIdentity): MissionIdentity | undefined {
  if (!current) {
    if (run.missionId !== undefined || run.missionRevision !== undefined || run.executionGeneration !== undefined)
      throw new Error("Mission recovery identity is incomplete.");
    return undefined; // Legacy source remains readable/recoverable.
  }
  if (run.missionId !== current.id || run.missionRevision !== current.revision ||
      run.executionGeneration !== current.generation || run.startedAt !== current.runStarts[current.runStarts.length - 1] ||
      (run.recoveryAttempts ?? 0) !== 0 || current.recoveryStarts?.includes(run.startedAt) ||
      !Number.isSafeInteger(current.generation + 1))
    throw new Error("Mission recovery generation is stale or exhausted.");
  return { ...current, generation: current.generation + 1,
    recoveryStarts: [...(current.recoveryStarts ?? []), run.startedAt] };
}

export type MissionIntent =
  | { kind: "new" }
  | { kind: "follow-up"; id: string; revision: number };

export function admitMission(
  current: MissionIdentity | undefined,
  history: readonly MissionIdentity[],
  intent: MissionIntent,
  startedAt: number,
  instructionId?: string,
): { mission: MissionIdentity; missionHistory: MissionIdentity[] } {
  const generation = (current?.generation ?? 0) + 1;
  if (!Number.isSafeInteger(generation)) throw new Error("Mission generation exhausted.");
  if (intent.kind === "follow-up") {
    if (!current || current.id !== intent.id || current.revision !== intent.revision)
      throw new Error("Mission changed. Choose the follow-up again.");
    if (current.runStarts.length >= 128)
      throw new Error("Mission admission history is full; preserve the current mission before continuing.");
    return {
      mission: { ...current, revision: current.revision + 1, generation,
        runStarts: [...current.runStarts, startedAt],
        ...(instructionId ? { instructionIds: [
          ...(current.instructionIds ?? current.runStarts.map(() => null)), instructionId,
        ] } : {}) },
      missionHistory: [...history],
    };
  }
  if (history.length >= 128) throw new Error("Mission history is full; create a new chat.");
  return {
    mission: { id: crypto.randomUUID(), revision: 1, generation, runStarts: [startedAt],
      ...(instructionId ? { instructionIds: [instructionId] } : {}) },
    missionHistory: current ? [...history, current] : [...history],
  };
}
