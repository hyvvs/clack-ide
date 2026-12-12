import type { WorkspaceEnv } from "@/modules/workspace/env";

export type ToolContext = {
  getRunId?: () => number | undefined;
  getMissionId?: () => string | undefined;
  getExecutionGeneration?: () => number | undefined;
  getUserTurnCount?: () => number | undefined;
  getCapturedToolVersions?: () =>
    | import("@/modules/ai/lib/customTools").CapturedToolVersion[]
    | undefined;
  onCustomToolActivity?: (
    executionId: string,
    state: string,
    effect: string,
  ) => void;
  validatePeerReview?: () => Promise<void>;
  shouldYieldPeerRun?: () => boolean;
  isPeerReplyOnly?: () => boolean;
  peerRemainingSteps?: () => number | undefined;
  requestConversationEvidence?: (
    query: string,
    anchor?: string,
    expand?: boolean,
  ) => { status: string; message: string };
  /** Active terminal tab cwd, used to resolve relative paths. Null = home. */
  getCwd: () => string | null;
  /** Workspace root (explorer root). Used by tools that operate over the project. */
  getWorkspaceRoot: () => string | null;
  /** Canonical environment-aware workspace identity for mutation leases. */
  getWorkspaceId?: () => string | null;
  /** Captured mutation lane for this logical run. */
  getMutationMode?: () =>
    | "read-only"
    | "shared-write"
    | "isolated-worktree";
  /** Captured Local/WSL environment for native calls in this run. */
  getWorkspaceEnv?: () => WorkspaceEnv;
  /** Surface shared-checkout mutation queue ownership in the owning chat. */
  onWorkspaceWriteWait?: (owner: {
    sessionId: string;
    agentId: string;
  }) => void;
  /** Clear or replace the queued state after this run receives the lease. */
  onWorkspaceWriteAcquired?: (waited: boolean) => void;
  /** Last N lines of the active terminal buffer (or null if not a terminal tab). */
  getTerminalContext: () => string | null;
  isActiveTerminalPrivate: () => boolean;
  /**
   * Type a string into the active terminal at the prompt — without executing.
   * Returns false if there is no active terminal tab to inject into.
   */
  injectIntoActivePty: (text: string) => boolean;
  /** Open a new preview tab (in-app iframe) at the given URL. */
  openPreview: (url: string) => boolean;
  /** Spawn a Claude Code agent in a new terminal tab, bound to this session. */
  spawnAgent: (prompt: string) => { tabId: number; leafId: number } | null;
  /** Read the terminal scrollback tail of a managed agent's leaf. */
  readAgentOutput: (leafId: number) => string | null;
  readCache: Map<string, { size: number; hash: number }>;
  /** Active chat session id — used by tools that persist per-session state (todos). */
  getSessionId: () => string | null;
  /** Stable logical persona id used by the centralized permission resolver. */
  getAgentId: () => string;
};

export function resolvePath(rawPath: string, cwd: string | null): string {
  if (rawPath.startsWith("/") || /^[a-zA-Z]:[\\/]/.test(rawPath))
    return rawPath;
  if (!cwd)
    throw new Error(
      `cannot resolve relative path "${rawPath}": no active terminal cwd. Pass an absolute path.`,
    );
  const sep = cwd.includes("\\") && !cwd.includes("/") ? "\\" : "/";
  return cwd.endsWith(sep) ? `${cwd}${rawPath}` : `${cwd}${sep}${rawPath}`;
}
