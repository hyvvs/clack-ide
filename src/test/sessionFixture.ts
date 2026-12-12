import { loadAll, saveSessionsList, type SessionMeta } from "@/modules/ai/lib/sessions";

/** Isolated acceptance hosts deliberately install synthetic source fixtures.
 * Production runtime mutations must instead carry their actual predecessor. */
export async function saveSessionFixture(sessions: SessionMeta[]): Promise<void> {
  const { sessions: expected } = await loadAll();
  await saveSessionsList(sessions, expected);
}
