import assert from "node:assert/strict";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import * as cli from "../src/cli-config.ts";
import { DeviceRegistry, hashDeviceCredential } from "../src/devices/registry.ts";
import { PolicyStore } from "../src/policy/policy-store.ts";
import { DeviceRouter, type RelayToDeviceMessage, type RelayPolicySyncMessage } from "../src/routing/device-router.ts";
import { RelayServer, StaticClientAuthenticator } from "../src/index.ts";

const owner = { accountId: "account-a", clientId: "owner-client", principalId: "human:account-a" };
const origin = "https://example.invalid:9447";
const oauth = { issuer: "https://example.invalid/", resource: "https://example.invalid/mcp", scopes: ["tetherplane:access"] };
const managed = { schema: 1, mode: "managed_owner", portalPort: 8789, publicOrigin: origin };
const oidc = { schema: 1, clientId: "existing-owner-client" };

test("managed owner opt-in is separate from the legacy read-only pilot and requires existing OAuth registration metadata", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "tp-managed-config-"));
  const state = path.join(dir, "devices.json");
  const args = cli.parseRelayArgs(["--auth-config", path.join(dir, "auth.json"), "--state-file", state, "--host", "127.0.0.1", "--allow-insecure-localhost"]);
  const f = state + ".portal-managed.json";
  const pilot = state + ".portal-pilot.json";
  try {
    assert.equal(typeof cli.loadPortalDeploymentConfig, "function", "explicit managed deployment loader is missing");
    const old = await cli.loadPortalDeploymentConfig(args);
    assert.equal(old.portalReadOnly, true);
    assert.equal(old.portalPort, 0);
    assert.notEqual(old.portalManaged, true);
    await writeFile(f, JSON.stringify(managed));
    const next = await cli.loadPortalDeploymentConfig(args);
    assert.equal(next.portalManaged, true);
    assert.equal(next.portalReadOnly, false);
    assert.equal(next.portalPort, 8789);
    assert.equal(next.publicOrigin, origin);
    assert.equal(next.trustProxyHeaders, true);
    await assert.rejects(cli.loadPortalOidcLoginConfig(next, oauth), /requires.*OAuth/i);
    await writeFile(state + ".portal-oidc-login.json", JSON.stringify(oidc));
    const login = await cli.loadPortalOidcLoginConfig(next, oauth);
    assert.equal(login?.redirectUri, origin + "/portal/auth/callback");
    assert.equal(login?.clientId, oidc.clientId);
    await assert.rejects(cli.loadPortalOidcLoginConfig({ ...next, portalManaged: false }, oauth), /read-only private HTTPS/);
    await writeFile(pilot, JSON.stringify({ schema: 1, portalPort: 8789, publicOrigin: origin, readOnly: true }));
    await assert.rejects(cli.loadPortalDeploymentConfig(args), /conflict/i);
    await rm(pilot);
    for (const bad of [
      { ...managed, mode: "anything_else" },
      { ...managed, publicOrigin: "http://localhost:9447" },
      { ...managed, publicOrigin: "https://example.invalid" },
      { ...managed, portalPort: 8788 },
      { ...managed, extra: true },
      { ...managed, managedDeviceIds: ["fixture-a", "fixture-c", "fixture-z"] },
      { ...managed, readOnly: false },
    ]) {
      await writeFile(f, JSON.stringify(bad));
      await assert.rejects(cli.loadPortalDeploymentConfig(args));
    }
    await writeFile(f, JSON.stringify(managed));
    await assert.rejects(cli.loadPortalDeploymentConfig({ ...args, host: "0.0.0.0" }), /loopback/i);
    await assert.rejects(cli.loadPortalDeploymentConfig({ ...args, portalPort: 8789 }), /conflict/i);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});
test("managed server requires explicit private HTTPS OAuth setup, not a boolean override of the legacy pilot", async () => {
  const authenticator = new StaticClientAuthenticator([]);
  await assert.rejects(RelayServer.create({ authenticator, allowInsecureLocalhost: true, portalManaged: true, portalPort: 8789, publicOrigin: origin, trustProxyHeaders: true }), /managed.*OAuth/i);
  const login = { issuer: oauth.issuer, authorizationEndpoint: oauth.issuer + "auth", tokenEndpoint: oauth.issuer + "token", redirectUri: origin + "/portal/auth/callback", resource: oauth.resource, clientId: oidc.clientId, scopes: ["openid", "tetherplane:access"] };
  await assert.rejects(RelayServer.create({ authenticator, allowInsecureLocalhost: true, portalManaged: true, portalReadOnly: true, portalPort: 8789, publicOrigin: origin, trustProxyHeaders: true, portalOidcLogin: login }), /managed/i);
  await assert.rejects(RelayServer.create({ authenticator, allowInsecureLocalhost: true, portalManaged: true, portalPort: 0, publicOrigin: origin, trustProxyHeaders: true, portalOidcLogin: login }), /managed/i);
  await assert.rejects(RelayServer.create({ authenticator, allowInsecureLocalhost: true, portalManaged: true, portalPort: 8789, publicOrigin: origin, portalOidcLogin: login }), /managed/i);
  const relay = await RelayServer.create({ authenticator, allowInsecureLocalhost: true, portalManaged: true, portalPort: 8789, publicOrigin: origin, trustProxyHeaders: true, portalOidcLogin: login });
  await relay.close();
});

async function fixture(provision = true) {
  const registry = await DeviceRegistry.open();
  const started = await registry.startPairing({ deviceId: "fixture-device", credentialHash: hashDeviceCredential("synthetic-fixture-secret") });
  const binding = await registry.approvePairing({ accountId: owner.accountId, userCode: started.userCode });
  const policyStore = await PolicyStore.open({ registry });
  if (provision) await policyStore.ensureDevicePolicy(binding);
  const router = new DeviceRouter({ registry, policyStore, timeoutMs: 100 });
  let forwarded = 0;
  const syncs: number[] = [];
  const connection = router.connectDevice({
    accountId: owner.accountId, deviceId: binding.deviceId,
    send: async (raw) => {
      const msg = raw as RelayToDeviceMessage | RelayPolicySyncMessage;
      if (msg.type === "policy_sync") { syncs.push(msg.policy.revision); return; }
      forwarded++;
      connection.receive({ type: "result", routeId: msg.routeId,
        result: { protocol_version: "1.0", request_id: msg.invocation.request_id, status: "success",
          data: { fixture: true }, delta: null, error: null, verification: "not_applicable",
          continuation: null, policy: null, timing: { duration_ms: 0 } } });
    }
  });
  let id = 0;
  const call = (capability = "filesystem.list") => router.call(owner, {
    protocol_version: "1.0", request_id: "fixture-" + (++id), principal_id: null,
    device_id: binding.deviceId, job_id: null, capability, arguments: {},
    actor: { id: owner.clientId, kind: "ai_client" }, session_id: null,
    response_mode: "compact", idempotency_key: null, preconditions: [], expectations: [],
  });
  const hello = async (appliedPolicyRevision: number | null) => {
    connection.receive({type: "device_hello", deviceId: binding.deviceId, appliedPolicyRevision});
    await router.drainControl();
  };
  const ack = async (revision: number, currentRevision: number | null, applied = true, error: string | null = null) => {
    connection.receive({type: "policy_ack", deviceId: binding.deviceId, revision, currentRevision, applied, error});
    await router.drainControl();
  };
  return {registry, binding, policyStore, router, connection, call, hello, ack, syncs,
    forwarded: () => forwarded,
    async close() { connection.disconnect(); await router.drainControl(); }};
}

test("a cached matching revision in hello is not a fresh acknowledgement", async () => {
  const f = await fixture();
  try {
    await f.hello(1);
    assert.deepEqual(f.syncs, [1]);
    assert.equal((await f.call()).status, "error", "cached hello must not authorize operations");
    assert.equal(f.forwarded(), 0);
    assert.equal(f.policyStore.formatDeviceOverview(f.binding, f.policyStore.getRecord(f.binding.deviceId)!).confirmedByDevice, false);
    assert.equal((await f.call("device.status")).status, "success");
    await f.ack(1, 1);
    assert.equal((await f.call()).status, "success");
  } finally { await f.close(); }
});

test("an unsolicited ACK cannot establish sync support or authorize a connection", async () => {
  const f = await fixture();
  try {
    await f.ack(1, 1);
    assert.equal((await f.call()).status, "error");
    assert.equal(f.forwarded(), 0);
    assert.equal(f.syncs.length, 0);
    await f.hello(null);
    assert.equal((await f.call()).status, "error");
    await f.ack(1, 1);
    assert.equal((await f.call()).status, "success");
  } finally { await f.close(); }
});

test("positive ACK must confirm the exact sent revision without an error", async () => {
  const f = await fixture();
  try {
    await f.hello(null);
    await f.ack(1, 2);
    assert.equal((await f.call()).status, "error");
    await f.ack(1, 1, true, "synthetic persistence error");
    assert.equal((await f.call()).status, "error");
    await f.ack(1, 1);
    assert.equal((await f.call()).status, "success");
  } finally { await f.close(); }
});

test("an existing registry binding with no policy is visible without silent universal authorization", async () => {
  const f = await fixture(false);
  try {
    const overview = await f.policyStore.buildPortalOverview(owner.accountId);
    const devices = overview.devices as Array<Record<string, unknown>>;
    assert.equal(devices.length, 1);
    assert.equal(devices[0]!.deviceId, f.binding.deviceId);
    assert.equal(devices[0]!.syncStatus, "unmanaged");
    assert.equal(devices[0]!.policy, null);
    await f.hello(null);
    await f.ack(1, 1);
    assert.equal(f.policyStore.getRecord(f.binding.deviceId), null);
    assert.equal(f.syncs.length, 0);
    assert.equal((await f.call()).error?.code, "permission_denied");
    assert.equal((await f.call("device.status")).error?.code, "permission_denied");
    assert.equal(f.forwarded(), 0);
  } finally { await f.close(); }
});
