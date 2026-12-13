import { invoke } from "@tauri-apps/api/core";

export type McpConfig = {
  name: string;
  transport: "remote-http" | "local-native";
  endpoint: string;
  scope: "conversation" | "agent" | "workspace";
  agents: string[];
  conversations: string[];
  useCredential: boolean;
};
export type McpConnection = {
  id: string;
  workspaceId: string;
  current: {
    revision: number;
    config: McpConfig;
    credentialRef: string | null;
    authorized: boolean;
    enabled: boolean;
    updatedAt: number;
  };
  discovery: null | {
    revision: number;
    hash: string;
    server: { name: string; version: string };
    tools: [string, string][];
  };
  status: string;
  credentialAvailable: boolean;
  assigned: boolean;
};
export type McpView = { revision: number; connections: McpConnection[] };

/**
 * Renderer-only guard for asynchronous native registry observations. This does
 * not authorize an MCP connection or replace the native workspace/CAS checks.
 * It prevents a late or corrupt observation from presenting another workspace's
 * controls, or rolling the displayed revision backward after a newer event.
 */
export function reconcileMcpRegistryView(
  previous: McpView | undefined,
  incoming: unknown,
  workspaceId: string | null | undefined,
): { kind: "accepted" | "stale"; view: McpView } | { kind: "invalid"; view: undefined } {
  if (!workspaceId || !incoming || typeof incoming !== "object") {
    return { kind: "invalid", view: undefined };
  }
  const registry = incoming as Record<string, unknown>;
  const revision = registry.revision;
  if (typeof revision !== "number" || !Number.isSafeInteger(revision) || revision < 0 ||
    !Array.isArray(registry.connections) || registry.connections.length > 16) {
    return { kind: "invalid", view: undefined };
  }
  const names = new Set<string>();
  for (const raw of registry.connections) {
    if (!raw || typeof raw !== "object") return { kind: "invalid", view: undefined };
    const connection = raw as McpConnection;
    const config = connection.current?.config;
    const discovery = connection.discovery;
    if (typeof connection.id !== "string" || !connection.id || names.has(connection.id) ||
      connection.workspaceId !== workspaceId ||
      !connection.current || !Number.isSafeInteger(connection.current.revision) ||
      connection.current.revision < 0 ||
      typeof connection.current.authorized !== "boolean" ||
      typeof connection.current.enabled !== "boolean" ||
      (connection.current.credentialRef !== null && typeof connection.current.credentialRef !== "string") ||
      !config || typeof config.name !== "string" || typeof config.endpoint !== "string" ||
      !["remote-http", "local-native"].includes(config.transport) ||
      !["conversation", "agent", "workspace"].includes(config.scope) ||
      !Array.isArray(config.agents) || !config.agents.every(a => typeof a === "string") ||
      !Array.isArray(config.conversations) || !config.conversations.every(c => typeof c === "string") ||
      typeof config.useCredential !== "boolean" ||
      typeof connection.status !== "string" ||
      typeof connection.credentialAvailable !== "boolean" ||
      typeof connection.assigned !== "boolean" ||
      (discovery !== null && (
        !discovery || !Number.isSafeInteger(discovery.revision) || discovery.revision < 0 ||
        typeof discovery.hash !== "string" ||
        typeof discovery.server?.name !== "string" ||
        !Array.isArray(discovery.tools) || discovery.tools.length > 32 ||
        !discovery.tools.every(t => Array.isArray(t) && t.length === 2 &&
          typeof t[0] === "string" && typeof t[1] === "string")
      ))) {
      return { kind: "invalid", view: undefined };
    }
    names.add(connection.id);
  }
  if (previous && revision < previous.revision) {
    return { kind: "stale", view: previous };
  }
  return { kind: "accepted", view: incoming as McpView };
}
export type McpChange =
  | { action: "create"; config: McpConfig }
  | { action: "edit"; id: string; config: McpConfig }
  | { action: "authorize" | "enable" | "disable" | "revoke"; id: string };
export type McpProvenance = {
  connectionId: string;
  revision: number;
  discovery: string;
  tool: string;
  toolHash: string;
  endpoint: string;
  credentialRef: string | null;
};

export function mcpClient(sessionId: string) {
  return {
    load: () => invoke<McpView>("mcp_connections_load", { sessionId }),
    change: (expectedRevision: number, change: McpChange) =>
      invoke<McpView>("mcp_connection_change", {
        sessionId,
        expectedRevision,
        change,
      }),
    connect: (id: string, expectedRevision: number) =>
      invoke<McpView>("mcp_connection_connect", {
        sessionId,
        id,
        expectedRevision,
      }),
    disconnect: (id: string) =>
      invoke<void>("mcp_connection_disconnect", { sessionId, id }),
    credential: (
      id: string,
      expectedRevision: number,
      password: string | null,
    ) =>
      invoke<void>("mcp_connection_credential", {
        sessionId,
        id,
        expectedRevision,
        password,
      }),
  };
}
