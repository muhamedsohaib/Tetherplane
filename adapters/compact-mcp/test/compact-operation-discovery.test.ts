import assert from "node:assert/strict";
import test from "node:test";

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { createCompactMcpServer } from "../src/compact-tools.ts";
import { listSchemaOperations } from "../src/schema-catalog.ts";

for (const oauth of [false, true]) {
  test(`operation discovery and safe rejection (${oauth ? "OAuth metadata" : "local"})`, async () => {
    const calls: import("@tetherplane/protocol").InvocationEnvelope[] = [];
    const denial = {
      code: "permission_denied" as const,
      message: "synthetic local policy denial",
      recovery_hint: null,
      details: { sentinel: true },
    };
    const policy = { decision: "deny" as const, reason: "synthetic" };
    const server = createCompactMcpServer({
      ...(oauth ? { oauthScopes: ["synthetic-scope"] } : {}),
      agentClient: {
        call: async (invocation) => {
          calls.push(invocation);
          return {
            protocol_version: "1.0",
            request_id: invocation.request_id,
            status: "error",
            data: null,
            delta: null,
            error: denial,
            verification: "failed",
            continuation: null,
            policy,
            timing: { duration_ms: 0 },
          };
        },
      },
    });
    const client = new Client({ name: "operation-discovery-test", version: "0.1.0" }, { capabilities: {} });
    const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
    await Promise.all([server.connect(serverTransport), client.connect(clientTransport)]);
    try {
      const listed = await client.listTools();
      assert.deepEqual(listed.tools.map((tool) => tool.name).sort(),
        ["batch", "browser", "desktop", "device", "files", "process"]);
      const processTool = listed.tools.find((tool) => tool.name === "process");
      assert.match(processTool?.description ?? "", /list_sessions/);
      assert.match(processTool?.description ?? "", /Known operation names do not imply access/);
      const discovery = await client.callTool({ name: "device", arguments: { op: "schema", args: { namespace: "process" } } });
      assert.equal(discovery.isError, undefined);
      assert.deepEqual(discovery.structuredContent, {
        namespace: "process", known_operations: listSchemaOperations("process"), catalog_only: true,
      });
      for (const [name, op] of [["device", "list"], ["device", "list_devices"], ["process", "list"], ["process", "start"], ["batch", "run"], ["desktop", "status"], ["process", "process.list"]]) {
        const rejected = await client.callTool({ name, arguments: { op, device: "synthetic" } });
        assert.equal(rejected.isError, true);
        const structured = rejected.structuredContent as { error: { code: string; details: { reason: string } } };
        assert.equal(structured.error.code, "invalid_arguments");
        assert.equal(structured.error.details.reason, "unsupported_operation");
      }
      assert.equal(calls.length, 0, "invalid calls and discovery must never reach the agent");
      const denied = await client.callTool({ name: "process", arguments: { op: "run", device: "synthetic", args: { program: "synthetic" }, idempotency_key: "fixture" } });
      assert.equal(denied.isError, true);
      assert.deepEqual(denied.structuredContent, { error: denial, policy });
      assert.equal(calls.length, 1);
      assert.equal(calls[0]?.capability, "process.run");
      assert.equal(calls[0]?.device_id, "synthetic");
      assert.equal(calls[0]?.idempotency_key, "fixture");
      assert.deepEqual(calls[0]?.arguments, { program: "synthetic" });
      const alias = await client.callTool({ name: "browser", arguments: { op: "list_tabs", device: "synthetic" } });
      assert.equal(alias.isError, true);
      assert.deepEqual(alias.structuredContent, { error: denial, policy });
      assert.equal(calls[1]?.capability, "browser.pages");
    } finally {
      await Promise.all([client.close(), server.close()]);
    }
  });
}
