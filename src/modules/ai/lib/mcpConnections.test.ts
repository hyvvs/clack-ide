import { beforeEach, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import {
  mcpClient,
  reconcileMcpRegistryView,
  type McpConfig,
  type McpView,
} from "@/modules/ai/lib/mcpConnections";
vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
beforeEach(() => vi.resetAllMocks());
const config: McpConfig = {
  name: "Example",
  transport: "remote-http",
  endpoint: "https://example.com/mcp",
  scope: "conversation",
  agents: ["builtin:coder"],
  conversations: ["chat"],
  useCredential: true,
};

it("connection actions always carry the owning conversation and CAS revision to native consent", async () => {
  const client = mcpClient("chat");
  await client.load();
  expect(invoke).toHaveBeenLastCalledWith("mcp_connections_load", {
    sessionId: "chat",
  });
  await client.change(4, { action: "create", config });
  expect(invoke).toHaveBeenLastCalledWith("mcp_connection_change", {
    sessionId: "chat",
    expectedRevision: 4,
    change: { action: "create", config },
  });
  for (const action of ["authorize", "enable", "disable", "revoke"] as const) {
    await client.change(5, { action, id: "mcp-test" });
    expect(invoke).toHaveBeenLastCalledWith("mcp_connection_change", {
      sessionId: "chat",
      expectedRevision: 5,
      change: { action, id: "mcp-test" },
    });
  }
});
it("only explicit connect starts native protocol work and disconnect is scoped", async () => {
  const client = mcpClient("chat");
  expect(invoke).not.toHaveBeenCalled();
  await client.connect("mcp-test", 8);
  expect(invoke).toHaveBeenLastCalledWith("mcp_connection_connect", {
    sessionId: "chat",
    id: "mcp-test",
    expectedRevision: 8,
  });
  await client.disconnect("mcp-test");
  expect(invoke).toHaveBeenLastCalledWith("mcp_connection_disconnect", {
    sessionId: "chat",
    id: "mcp-test",
  });
});
it("credentials use a separate native consent boundary, never ordinary connection configuration", async () => {
  const client = mcpClient("chat");
  await client.credential("mcp-test", 9, "ephemeral-secret");
  expect(invoke).toHaveBeenLastCalledWith("mcp_connection_credential", {
    sessionId: "chat",
    id: "mcp-test",
    expectedRevision: 9,
    password: "ephemeral-secret",
  });
  await client.credential("mcp-test", 9, null);
  expect(invoke).toHaveBeenLastCalledWith("mcp_connection_credential", {
    sessionId: "chat",
    id: "mcp-test",
    expectedRevision: 9,
    password: null,
  });
  expect(JSON.stringify(config)).not.toContain("ephemeral-secret");
});
it("native consent denial and stale configuration errors propagate without retry", async () => {
  vi.mocked(invoke).mockRejectedValueOnce("mcp-native-consent-required");
  await expect(mcpClient("chat").connect("mcp-test", 1)).rejects.toBe(
    "mcp-native-consent-required",
  );
  expect(invoke).toHaveBeenCalledTimes(1);
});

const workspace = "local:C:/work";
const snapshot = (): McpView => ({
  revision: 8,
  connections: [{
    id: "mcp-test",
    workspaceId: workspace,
    current: {
      revision: 3,
      config,
      credentialRef: "keyring:mcp:reference",
      authorized: true,
      enabled: true,
      updatedAt: 123,
    },
    discovery: {
      revision: 3,
      hash: "a".repeat(64),
      server: { name: "Discovered", version: "1" },
      tools: [["echo", "b".repeat(64)]],
    },
    status: "ready",
    credentialAvailable: true,
    assigned: true,
  }],
});

it("accepts scoped native registry views, same-revision status changes, and later CAS revisions", () => {
  const first = snapshot();
  expect(reconcileMcpRegistryView(undefined, first, workspace)).toEqual({
    kind: "accepted", view: first,
  });
  const status = structuredClone(first);
  status.connections[0].status = "disconnected";
  expect(reconcileMcpRegistryView(first, status, workspace)).toEqual({
    kind: "accepted", view: status,
  });
  status.revision++;
  expect(reconcileMcpRegistryView(first, status, workspace)).toEqual({
    kind: "accepted", view: status,
  });
  expect(reconcileMcpRegistryView(status, first, workspace)).toEqual({
    kind: "stale", view: status,
  });
});

it("fails closed on absent workspace ownership or observations from another workspace", () => {
  const original = snapshot();
  expect(reconcileMcpRegistryView(undefined, original, null).kind).toBe("invalid");
  expect(reconcileMcpRegistryView(undefined, original, "local:C:/elsewhere").kind).toBe("invalid");
  const mixed = structuredClone(original);
  mixed.connections.push({ ...mixed.connections[0], id: "another", workspaceId: "local:C:/elsewhere" });
  expect(reconcileMcpRegistryView(original, mixed, workspace)).toEqual({
    kind: "invalid", view: undefined,
  });
});

it("rejects malformed, duplicate or corrupted native observations without retaining stale controls", () => {
  const original = snapshot();
  const duplicate = structuredClone(original);
  duplicate.connections.push(structuredClone(duplicate.connections[0]));
  const invalidTool = structuredClone(original);
  if (!invalidTool.connections[0].discovery) throw new Error("Missing fixture discovery");
  invalidTool.connections[0].discovery.tools = [["echo", "b".repeat(64), "unexpected"]] as never;
  const missingConfig = structuredClone(original);
  delete (missingConfig.connections[0].current as unknown as Record<string, unknown>).config;
  const missingCredential = structuredClone(original);
  delete (missingCredential.connections[0].current as unknown as Record<string, unknown>).credentialRef;
  const tooManyConnections = structuredClone(original);
  tooManyConnections.connections = Array.from({ length: 17 }, (_, i) => ({
    ...structuredClone(original.connections[0]), id: `mcp-${i}`,
  }));
  const tooManyTools = structuredClone(original);
  if (!tooManyTools.connections[0].discovery) throw new Error("Missing fixture discovery");
  tooManyTools.connections[0].discovery.tools = Array.from({ length: 33 }, (_, i) => [
    `tool-${i}`, "b".repeat(64),
  ]);
  const malformed = [null, {}, { revision: NaN, connections: [] },
    { revision: 8, connections: null }, duplicate, invalidTool, missingConfig,
    missingCredential, tooManyConnections, tooManyTools];
  for (const bad of malformed) {
    expect(reconcileMcpRegistryView(original, bad, workspace)).toEqual({
      kind: "invalid", view: undefined,
    });
  }
});
