// Authoritative device inventory + fail-closed enforcement regression suite.
//
// Every device the relay can operate must be visible in the owner dashboard,
// and no operational routing may occur without a current-generation policy
// acknowledgement. Safe discovery operations (device.status,
// device.capabilities) are the only explicitly permitted pre-acknowledgement
// traffic. Covers the twelve mandated acceptance scenarios:
// S1 inventory completeness, S2 unacked operational hold, S3 connect without
// ack, S4 stale ack after reconnect, S5 newly paired visibility, S6
// offline/revoked visibility, S7 deny/verify/restore/verify, S8 cross-account
// isolation, S9 reconnect without escalation, S10 mobile parity, S11 six
// tools, S12 legacy compatibility without bypass. E1-E7 pin the enforcement
// mechanism itself (safe batch, lockdown supremacy, denied safe op,
// per-connection push gating, portal revocation, last-auth contact,
// read-only boot enforcement).
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import type { InvocationEnvelope, ResultEnvelope } from "@tetherplane/protocol";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { createCompactMcpServer } from "../../adapters/compact-mcp/src/compact-tools.ts";
import { DeviceRegistry, hashDeviceCredential } from "../src/devices/registry.ts";
import { DeviceRouter, type RelayToDeviceMessage } from "../src/routing/device-router.ts";
import { PolicyStore } from "../src/policy/policy-store.ts";
import { RelayServer, StaticClientAuthenticator } from "../src/index.ts";
import { renderControlPortalHtml } from "../src/portal/portal-ui.ts";

const accountId = "owner-account";
const otherAccountId = "other-account";
const principalId = `human:${accountId}`;
const ownerIdentity = { accountId, clientId: "owner-client", principalId };
const otherIdentity = {
  accountId: otherAccountId,
  clientId: "other-client",
  principalId: `human:${otherAccountId}`,
};
const secretFor = (deviceId: string) => `fixture-secret-for-${deviceId}-device`;

type OverviewDevice = Record<string, unknown>;

function okResult(requestId: string): ResultEnvelope {
  return {
    protocol_version: "1.0", request_id: requestId, status: "success",
    data: { fixture: true }, delta: null, error: null, verification: "verified",
    continuation: null, policy: null, timing: { duration_ms: 0 },
  };
}

async function setup() {
  const registry = await DeviceRegistry.open();
  const store = await PolicyStore.open({ registry });
  const router = new DeviceRouter({ registry, policyStore: store, timeoutMs: 50 });
  const forwarded: string[] = [];
  let requestSeq = 0;
  const handles = new Map<string, ReturnType<DeviceRouter["connectDevice"]>>();

  const connect = (deviceId: string, acct = accountId) => {
    const handle = router.connectDevice({
      accountId: acct, deviceId, send: async (message: RelayToDeviceMessage) => {
        if (message.type !== "invoke") return;
        forwarded.push(message.invocation.request_id);
        handle.receive({
          type: "result", routeId: message.routeId,
          result: okResult(message.invocation.request_id),
        });
      },
    });
    handles.set(deviceId, handle);
    return handle;
  };
  const pair = async (deviceId: string, acct = accountId) => {
    const started = await registry.startPairing({
      deviceId, credentialHash: hashDeviceCredential(secretFor(deviceId)),
    });
    const binding = await registry.approvePairing({ accountId: acct, userCode: started.userCode });
    await store.ensureDevicePolicy(binding);
    return binding;
  };
  const call = (
    deviceId: string,
    capability: string,
    args: Record<string, unknown> = {},
    identity = ownerIdentity,
  ): Promise<ResultEnvelope> => {
    const invocation: InvocationEnvelope = {
      protocol_version: "1.0", request_id: `req-${++requestSeq}`,
      device_id: deviceId, principal_id: null, job_id: null, capability,
      arguments: args, actor: { id: identity.clientId, kind: "ai_client" },
      session_id: null, response_mode: "compact", idempotency_key: null,
      preconditions: [], expectations: [],
    };
    return router.call(identity, invocation);
  };
  const hello = async (deviceId: string, applied: number | null) => {
    handles.get(deviceId)!.receive({ type: "device_hello", deviceId, appliedPolicyRevision: applied });
    await router.drainControl();
  };
  const ack = async (deviceId: string, revision: number) => {
    handles.get(deviceId)!.receive({
      type: "policy_ack", deviceId, revision, applied: true, currentRevision: revision,
    });
    await router.drainControl();
  };
  const overviewDevices = async (acct = accountId): Promise<OverviewDevice[]> => {
    const overview = await store.buildPortalOverview(acct);
    return (overview["devices"] ?? []) as OverviewDevice[];
  };
  return { registry, store, router, forwarded, connect, pair, call, hello, ack, overviewDevices };
}

test("S1: every bound device appears in the owner dashboard inventory", async () => {
  const fx = await setup();
  await fx.pair("fixture-c");
  await fx.pair("fixture-a");
  await fx.pair("fixture-z");
  await fx.pair("fixture-b");
  const devices = await fx.overviewDevices();
  assert.deepEqual(
    devices.map((d) => d["deviceId"]).sort(),
    ["fixture-a", "fixture-b", "fixture-c", "fixture-z"],
  );
});

test("S2: unacknowledged device attempting operational RPC is held", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  fx.connect("fixture-b");
  const record = fx.store.getRecord("fixture-b");
  assert.equal(record?.desiredRevision, 1);
  assert.equal(record?.appliedRevision, null);
  const result = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(result.status, "error");
  assert.equal(result.error?.code, "timeout");
  assert.match(result.error?.message ?? "", /sync pending/);
  assert.deepEqual(fx.forwarded, []);
});

test("S3: device connected without current acknowledgement holds operational but routes safe discovery", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  fx.connect("fixture-b");
  await fx.hello("fixture-b", null);
  const held = await fx.call("fixture-b", "process.list_sessions");
  assert.equal(held.status, "error");
  assert.equal(held.error?.code, "timeout");
  const status = await fx.call("fixture-b", "device.status");
  assert.equal(status.status, "success");
  assert.deepEqual(fx.forwarded.length, 1);
});

test("S4: stale acknowledgement after reconnection holds until current-generation ack", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  const first = fx.connect("fixture-b");
  await fx.hello("fixture-b", null);
  await fx.ack("fixture-b", 1);
  const before = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(before.status, "success");
  first.disconnect();
  fx.connect("fixture-b");
  await fx.hello("fixture-b", 0);
  const held = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(held.status, "error");
  assert.equal(held.error?.code, "timeout");
  await fx.ack("fixture-b", 1);
  const after = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(after.status, "success");
});

test("S5: newly paired device appears in the dashboard as pending acknowledgement", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  const devices = await fx.overviewDevices();
  assert.equal(devices.length, 1);
  assert.equal(devices[0]!["deviceId"], "fixture-b");
  assert.equal(devices[0]!["syncStatus"], "pending");
  assert.equal(devices[0]!["confirmedByDevice"], false);
  assert.equal(devices[0]!["desiredRevision"], 1);
  assert.equal(devices[0]!["appliedRevision"], null);
});

test("S6: offline and revoked devices remain visible with differentiated states", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  await fx.pair("fixture-a");
  fx.connect("fixture-b");
  let devices = await fx.overviewDevices();
  const offline = devices.find((d) => d["deviceId"] === "fixture-a");
  assert.equal(offline?.["online"], false);
  await fx.registry.revokeDevice({ accountId, deviceId: "fixture-a" });
  devices = await fx.overviewDevices();
  const revoked = devices.find((d) => d["deviceId"] === "fixture-a");
  assert.ok(revoked, "revoked device must remain listed");
  assert.ok(typeof revoked!["revokedAt"] === "string");
  assert.equal(revoked!["syncStatus"], "revoked");
  assert.equal(revoked!["online"], false);
  assert.equal(revoked!["policy"], null);
});

test("S7: denied permissions fail closed through routing and restored permissions route", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  fx.connect("fixture-b");
  await fx.hello("fixture-b", null);
  await fx.ack("fixture-b", 1);
  await fx.store.updateDevicePolicy({
    accountId, actorPrincipalId: principalId, deviceId: "fixture-b",
    mutation: { revokeFamilies: ["files"], reason: "S7 deny files" },
  });
  await fx.ack("fixture-b", 2);
  const denied = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(denied.status, "error");
  assert.equal(denied.error?.code, "permission_denied");
  await fx.store.updateDevicePolicy({
    accountId, actorPrincipalId: principalId, deviceId: "fixture-b",
    mutation: { grantFamilies: ["files"], reason: "S7 restore files" },
  });
  await fx.ack("fixture-b", 3);
  const restored = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(restored.status, "success");
});

test("S8: cross-account devices are invisible and unreachable", async () => {
  const fx = await setup();
  await fx.pair("fixture-b", otherAccountId);
  const devices = await fx.overviewDevices();
  assert.deepEqual(devices, []);
  const result = await fx.call("fixture-b", "device.status", {}, otherIdentity);
  assert.equal(result.status, "error");
  const foreign = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(foreign.status, "error");
  assert.equal(foreign.error?.code, "permission_denied");
  assert.deepEqual(fx.forwarded, []);
  assert.equal(result.error?.code, "disconnected");
});

test("S9: reconnection without fresh acknowledgement cannot escalate access", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  const first = fx.connect("fixture-b");
  await fx.hello("fixture-b", null);
  await fx.ack("fixture-b", 1);
  first.disconnect();
  fx.connect("fixture-b");
  const held = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(held.status, "error");
  assert.equal(held.error?.code, "timeout");
  const status = await fx.call("fixture-b", "device.status");
  assert.equal(status.status, "success");
});

test("S10: mobile and desktop dashboards share one inventory source", async () => {
  for (const loginMode of ["token", "oidc"] as const) {
    const html = renderControlPortalHtml(loginMode);
    assert.match(html, /<meta name="viewport"/);
    assert.ok(html.includes('id="devices-container"'), "missing devices grid target");
    assert.ok(html.includes("/portal/api/overview"), "grid must be fed by the overview API");
    assert.match(html, /@media \(max-width: 600px\)/);
    assert.match(html, /@media \(max-width: 860px\)/);
  }
});

test("P1: dashboard renders revoked state, revocation control, and last contact", () => {
  const html = renderControlPortalHtml("token");
  assert.match(html, /Credentials Revoked/);
  assert.match(html, /dev\.syncStatus === "revoked"/);
  assert.match(html, /is-revoked/);
  assert.match(html, /\.pill\.revoked/);
  assert.match(html, /Revoke Credentials/);
  assert.match(html, /action === "revoke-device"/);
  assert.ok(html.includes('/revoke", "POST"'), "revoke action must post to the portal revoke endpoint");
  assert.match(html, /Last contact/);
  assert.match(html, /lastAuthenticatedAtMs/);
});

test("S11: the compact MCP surface keeps exactly the six tool families", async () => {
  const server = createCompactMcpServer({
    agentClient: {
      call: async () => {
        throw new Error("tool-list test should not invoke the agent");
      },
    },
  });
  const client = new Client(
    { name: "authoritative-inventory-test", version: "0.1.0" },
    { capabilities: {} },
  );
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  await Promise.all([
    client.connect(clientTransport),
    server.connect(serverTransport),
  ]);
  try {
    const listed = await client.listTools();
    assert.deepEqual(
      listed.tools.map((tool) => tool.name).sort(),
      ["batch", "browser", "desktop", "device", "files", "process"],
    );
  } finally {
    await client.close();
    await server.close();
  }
});

test("S12: legacy hello-less agents keep discovery without operational bypass", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  fx.connect("fixture-b");
  const status = await fx.call("fixture-b", "device.status");
  assert.equal(status.status, "success");
  const capabilities = await fx.call("fixture-b", "device.capabilities");
  assert.equal(capabilities.status, "success");
  const held = await fx.call("fixture-b", "filesystem.list", { path: "/" });
  assert.equal(held.status, "error");
  assert.equal(held.error?.code, "timeout");
  assert.match(held.error?.message ?? "", /sync pending/);
  assert.equal(fx.forwarded.length, 2);
});

test("E1: unacknowledged batches route only when every child is safe discovery", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  fx.connect("fixture-b");
  await fx.hello("fixture-b", null);
  const safe = await fx.call("fixture-b", "batch.execute", {
    operations: [
      { capability: "device.status", arguments: {} },
      { capability: "device.capabilities", arguments: {} },
    ],
  });
  assert.equal(safe.status, "success");
  const mixed = await fx.call("fixture-b", "batch.execute", {
    operations: [
      { capability: "device.status", arguments: {} },
      { capability: "filesystem.list", arguments: { path: "/" } },
    ],
  });
  assert.equal(mixed.status, "error");
  assert.equal(mixed.error?.code, "timeout");
});

test("E2: emergency lockdown denies even safe discovery operations", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  fx.connect("fixture-b");
  await fx.hello("fixture-b", null);
  await fx.ack("fixture-b", 1);
  await fx.store.updateDevicePolicy({
    accountId, actorPrincipalId: principalId, deviceId: "fixture-b",
    mutation: { emergencyLockdown: true, reason: "E2 lockdown" },
  });
  await fx.ack("fixture-b", 2);
  const status = await fx.call("fixture-b", "device.status");
  assert.equal(status.status, "error");
  assert.equal(status.error?.code, "permission_denied");
});

test("E3: an explicitly denied family stays denied for safe operations", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  fx.connect("fixture-b");
  await fx.hello("fixture-b", null);
  await fx.ack("fixture-b", 1);
  await fx.store.updateDevicePolicy({
    accountId, actorPrincipalId: principalId, deviceId: "fixture-b",
    mutation: { revokeFamilies: ["device"], reason: "E3 deny device" },
  });
  await fx.ack("fixture-b", 2);
  const status = await fx.call("fixture-b", "device.status");
  assert.equal(status.status, "error");
  assert.equal(status.error?.code, "permission_denied");
});

test("E4: policy sync is never pushed to a connection that never announced sync support", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  fx.connect("fixture-b");
  const policy = fx.store.getRecord("fixture-b")!.policy;
  assert.equal(await fx.router.pushPolicy("fixture-b", policy), false);
  await fx.hello("fixture-b", null);
  assert.equal(await fx.router.pushPolicy("fixture-b", policy), true);
});

test("E6: dashboard shows the last successful authenticated contact per device", async () => {
  const fx = await setup();
  await fx.pair("fixture-b");
  let devices = await fx.overviewDevices();
  assert.equal(devices[0]!["lastAuthenticatedAtMs"], null);
  const before = Date.now();
  assert.equal(await fx.registry.authenticateDevice("fixture-b", secretFor("fixture-b")), accountId);
  devices = await fx.overviewDevices();
  const lastAuth = devices[0]!["lastAuthenticatedAtMs"];
  assert.ok(typeof lastAuth === "number" && lastAuth >= before);
});

function httpAuthenticator() {
  return new StaticClientAuthenticator([
    { token: "owner-token", accountId, clientId: "owner-client", principalId, role: "owner" },
    {
      token: "other-token", accountId: otherAccountId, clientId: "other-client",
      principalId: `human:${otherAccountId}`, role: "owner",
    },
  ]);
}

async function jsonRequest(
  base: string,
  target: string,
  init: { method?: string; token?: string; body?: unknown } = {},
): Promise<{ status: number; body: Record<string, unknown> }> {
  const headers: Record<string, string> = {};
  if (init.token) headers["authorization"] = `Bearer ${init.token}`;
  if (init.body !== undefined) headers["content-type"] = "application/json";
  const request: RequestInit = { method: init.method ?? "GET", headers };
  if (init.body !== undefined) request.body = JSON.stringify(init.body);
  const res = await fetch(`${base}${target}`, request);
  return { status: res.status, body: (await res.json()) as Record<string, unknown> };
}

async function pairHttp(base: string, deviceId: string, secret: string, token: string): Promise<void> {
  const started = await jsonRequest(base, "/pair/start", {
    method: "POST",
    body: { deviceId, credentialHash: hashDeviceCredential(secret) },
  });
  assert.equal(started.status, 200);
  const approved = await jsonRequest(base, "/pair/approve", {
    method: "POST",
    token,
    body: { userCode: started.body["userCode"] },
  });
  assert.equal(approved.status, 200);
}

test("E5: owner dashboard can revoke device credentials through the portal API", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "tether-inventory-revoke-"));
  const relay = await RelayServer.create({
    authenticator: httpAuthenticator(),
    stateFile: path.join(dir, "devices.json"),
    allowInsecureLocalhost: true,
  });
  try {
    const address = await relay.listen({ host: "127.0.0.1", port: 0 });
    await pairHttp(address.httpUrl, "fixture-a", secretFor("fixture-a"), "owner-token");
    await pairHttp(address.httpUrl, "Foreign", secretFor("Foreign"), "other-token");
    const base = address.httpUrl;
    const foreign = await jsonRequest(base, "/portal/api/devices/Foreign/revoke", {
      method: "POST",
      token: "owner-token",
    });
    assert.equal(foreign.status, 403);
    const revoked = await jsonRequest(base, "/portal/api/devices/fixture-a/revoke", {
      method: "POST",
      token: "owner-token",
    });
    assert.equal(revoked.status, 200);
    assert.ok(typeof revoked.body["revokedAt"] === "string");
    const overview = await jsonRequest(base, "/portal/api/overview", { token: "owner-token" });
    assert.equal(overview.status, 200);
    const devices = overview.body["devices"] as OverviewDevice[];
    const entry = devices.find((d) => d["deviceId"] === "fixture-a");
    assert.ok(entry, "revoked device must remain listed");
    assert.equal(entry!["syncStatus"], "revoked");
  } finally {
    await relay.close();
    await rm(dir, { recursive: true, force: true });
  }
});

test("E7: read-only portal boot keeps route enforcement and sync acknowledgement", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "tether-inventory-readonly-"));
  const relay = await RelayServer.create({
    authenticator: httpAuthenticator(),
    stateFile: path.join(dir, "devices.json"),
    allowInsecureLocalhost: true,
    portalReadOnly: true,
  });
  try {
    const started = await relay.registry.startPairing({
      deviceId: "fixture-b", credentialHash: hashDeviceCredential(secretFor("fixture-b")),
    });
    const binding = await relay.registry.approvePairing({ accountId, userCode: started.userCode });
    await relay.policyStore.ensureDevicePolicy(binding);
    const forwarded: string[] = [];
    const handle = relay.router.connectDevice({
      accountId, deviceId: "fixture-b", send: async (message) => {
        if (message.type !== "invoke") return;
        forwarded.push(message.invocation.request_id);
        handle.receive({
          type: "result", routeId: message.routeId,
          result: okResult(message.invocation.request_id),
        });
      },
    });
    const invoke = (capability: string): InvocationEnvelope => ({
      protocol_version: "1.0", request_id: `readonly-${capability}`,
      device_id: "fixture-b", principal_id: null, job_id: null, capability,
      arguments: {}, actor: { id: "owner-client", kind: "ai_client" },
      session_id: null, response_mode: "compact", idempotency_key: null,
      preconditions: [], expectations: [],
    });
    const held = await relay.router.call(ownerIdentity, invoke("filesystem.list"));
    assert.equal(held.status, "error");
    assert.equal(held.error?.code, "timeout");
    const status = await relay.router.call(ownerIdentity, invoke("device.status"));
    assert.equal(status.status, "success");
    assert.deepEqual(forwarded.length, 1);
  } finally {
    await relay.close();
    await rm(dir, { recursive: true, force: true });
  }
});
