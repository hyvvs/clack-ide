/** Canonical admission identity, independent of provider batches and turns.
 * The native session CAS validates every change to this lineage. */
export type MissionIdentity = {
  id: string;
  revision: number;
  generation: number;
  runStarts: number[];
};

export type MissionIntent =
  | { kind: "new" }
  | { kind: "follow-up"; id: string; revision: number };

export function admitMission(
  current: MissionIdentity | undefined,
  history: readonly MissionIdentity[],
  intent: MissionIntent,
  startedAt: number,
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
        runStarts: [...current.runStarts, startedAt] },
      missionHistory: [...history],
    };
  }
  if (history.length >= 128) throw new Error("Mission history is full; create a new chat.");
  return {
    mission: { id: crypto.randomUUID(), revision: 1, generation, runStarts: [startedAt] },
    missionHistory: current ? [...history, current] : [...history],
  };
}
