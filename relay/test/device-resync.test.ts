import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import WebSocket from "ws";

import {
  DeviceRegistry,
  hashDeviceCredential,
} from "../src/devices/registry.ts";
import {
  DeviceWebSocketGateway,
} from "../src/devices/ws-gateway.ts";
import {
  DeviceRouter,
  type DeviceConnectionHandle,
  type RelayPolicySyncMessage,
  type RelayToDeviceMessage,
} from "../src/routing/device-router.ts";
import { PolicyStore } from "../src/policy/policy-store.ts";

const DEVICE_ID = "Leno";
const ACCOUNT_ID = "account-a";
const SECRET = "device-secret-for-resync-recovery";

async function pairedRegistry(secret: string): Promise<DeviceRegistry> {
  const registry = await DeviceRegistry.open();
  const pending = await registry.startPairing({
    deviceId: DEVICE_ID,
    credentialHash: hashDeviceCredential(secret),
  });
  await registry.approvePairing({ accountId: ACCOUNT_ID, userCode: pending.userCode });
  return registry;
}

function invocation(requestId: string, capability = "process.list_sessions", args = {}) {
  return {
    protocol_version: "1.0",
    request_id: requestId,
    principal_id: null,
    device_id: DEVICE_ID,
    job_id: null,
    capability,
    arguments: args,
    actor: { id: "resync-test", kind: "ai_client" },
    session_id: null,
    response_mode: "compact",
    idempotency_key: null,
    preconditions: [],
    expectations: [],
  };
}

function identity() {
  return { accountId: ACCOUNT_ID, clientId: "resync-test", principalId: `human:${ACCOUNT_ID}` };
}

async function opened(socket: WebSocket): Promise<void> {
  if (socket.readyState === WebSocket.OPEN) return;
  await new Promise<void>((resolve, reject) => {
    socket.once("open", () => resolve());
    socket.once("error", reject);
  });
}

async function until(predicate: () => boolean | Promise<boolean>, timeoutMs = 5_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!(await predicate())) {
    if (Date.now() >= deadline) throw new Error("timed out waiting for condition");
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
}

async function gatedPolicyStore(root: string, registry: DeviceRegistry) {
  let release!: () => void;
  const blocked = new Promise<void>((resolve) => { release = resolve; });
  let holdWrites = false;
  let blockedWrites = 0;
  const policyStore = await PolicyStore.open({
    registry,
    stateFile: path.join(root, "relay-state"),
    persistOps: {
      writeFile: async (filePath, data, options) => {
        if (holdWrites) { blockedWrites += 1; await blocked; }
        const { writeFile } = await import("node:fs/promises");
        return writeFile(filePath, data, options);
      },
    },
  });
  return {
    policyStore,
    hold: () => { holdWrites = true; },
    blockedWrites: () => blockedWrites,
    release: () => { holdWrites = false; release(); },
  };
}

function sendHello(socket: WebSocket, appliedPolicyRevision: number | null) {
  socket.send(JSON.stringify({
    type: "device_hello",
    deviceId: DEVICE_ID,
    heartbeatVersion: 1,
    appliedPolicyRevision,
    status: { uptime_ms: 1 },
    capabilities: { providers: [] },
  }));
}

// A transient policy-persist failure during hello must heal on the
// live socket: the relay re-pushes current desired policy, the agent
// answers with a fresh ack, and operational routing flows — the
// connection never drops and no manual step is needed.
test("transient hello sync failure heals via persisted retry without reconnect", { timeout: 30_000 }, async () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "resync-"));
  try {
    const registry = await pairedRegistry(SECRET);
    let writeFailures = 0;
    const policyStore = await PolicyStore.open({
      registry,
      stateFile: path.join(root, "relay-state"),
      persistOps: {
        writeFile: async (filePath, data, options) => {
          if (writeFailures > 0) {
            writeFailures -= 1;
            const error = new Error("injected disk pressure") as Error & { code: string };
            error.code = "ENOSPC";
            throw error;
          }
          const { writeFile } = await import("node:fs/promises");
          return writeFile(filePath, data, options);
        },
      },
    });
    await policyStore.ensureDevicePolicy(registry.getDevice(DEVICE_ID)!);
    writeFailures = 1;
    const router = new DeviceRouter({ registry, policyStore, timeoutMs: 5_000 });
    const gateway = new DeviceWebSocketGateway({ registry, router });
    const server = createServer();
    gateway.attach(server, "/device");
    try {
      await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
      const address = server.address();
      assert.ok(address && typeof address === "object");
      const url = `ws://127.0.0.1:${address.port}/device`;
      const headers = {
        authorization: `Device ${SECRET}`,
        "x-tetherplane-device-id": DEVICE_ID,
      };

      const socket = new WebSocket(url, { headers });
      try {
        let syncsSeen = 0;
        socket.on("message", (raw) => {
          const message = JSON.parse(String(raw)) as { type: string; routeId?: string; policy?: { revision: number }; invocation?: { request_id: string } };
          if (message.type === "policy_sync") {
            syncsSeen += 1;
            socket.send(JSON.stringify({
              type: "policy_ack",
              deviceId: DEVICE_ID,
              revision: message.policy!.revision,
              currentRevision: message.policy!.revision,
              applied: true,
              appliedAtMs: Date.now(),
            }));
          } else if (message.type === "invoke") {
            socket.send(JSON.stringify({
              type: "result",
              routeId: message.routeId,
              result: {
                protocol_version: "1.0",
                request_id: message.invocation!.request_id,
                status: "success",
                data: { sessions: [] },
                delta: null,
                error: null,
                verification: "not_applicable",
                continuation: null,
                policy: null,
                timing: { duration_ms: 1 },
              },
            }));
          }
        });
        await opened(socket);
        await until(() => router.isOnline(DEVICE_ID));
        sendHello(socket, null);

        // The failed hello recording is retried before the first policy send:
        // the fresh ack completes sync on the same live connection.
        await until(() => syncsSeen >= 1);
        await until(async () => {
          const record = policyStore.getRecord(DEVICE_ID);
          return record !== null &&
            record.appliedRevision === record.desiredRevision &&
            record.lastAckError === null &&
            policyStore.formatDeviceOverview(registry.getDevice(DEVICE_ID)!, record).confirmedByDevice === true;
        });
        assert.equal(router.isOnline(DEVICE_ID), true);

        const result = await router.call(identity(), invocation("resync-1") as never);
        assert.equal(result.status, "success");
        assert.deepEqual(result.data, { sessions: [] });
      } finally {
        socket.close();
      }
    } finally {
      await gateway.close();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())));
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

// A successfully sent policy_sync that is never acknowledged must not
// leave an online generation pending forever. The relay retires it at
// the bounded ACK deadline; reconnect re-drives sync and a fresh ACK
// restores operational routing. Acknowledging also cancels the timer so
// the recovered generation is not retired later.
test("missing policy acknowledgement retires the generation and reconnect re-syncs", { timeout: 15_000 }, async () => {
  const registry = await pairedRegistry(SECRET);
  const policyStore = await PolicyStore.open({ registry });
  await policyStore.ensureDevicePolicy(registry.getDevice(DEVICE_ID)!);
  const router = new DeviceRouter({
    registry,
    policyStore,
    timeoutMs: 5_000,
    policyAckTimeoutMs: 50,
  });
  const sent: Array<RelayToDeviceMessage | RelayPolicySyncMessage> = [];
  let retired = 0;
  const connect = () => router.connectDevice({
    accountId: ACCOUNT_ID,
    deviceId: DEVICE_ID,
    retire: () => { retired += 1; },
    send: async (message) => {
      sent.push(message);
      if (message.type !== "invoke") return;
      handle.receive({
        type: "result",
        routeId: message.routeId,
        result: {
          protocol_version: "1.0",
          request_id: message.invocation.request_id,
          status: "success",
          data: { sessions: [] },
          delta: null,
          error: null,
          verification: "not_applicable",
          continuation: null,
          policy: null,
          timing: { duration_ms: 1 },
        },
      });
    },
  });
  let handle = connect();
  handle.receive({ type: "device_hello", deviceId: DEVICE_ID, appliedPolicyRevision: null });
  await router.drainControl();
  assert.equal(sent.filter((message) => message.type === "policy_sync").length, 1);

  const held = await router.call(identity(), invocation("missing-ack-held") as never);
  assert.equal(held.error?.code, "timeout");
  assert.match(held.error?.message ?? "", /sync pending/i);

  await until(() => !router.isOnline(DEVICE_ID), 2_000);
  assert.equal(retired, 1, "missing ACK must retire the unacknowledged generation");
  const pending = policyStore.getRecord(DEVICE_ID);
  assert.equal(pending?.appliedRevision, null);
  assert.equal(pending?.lastAckError, null, "timeout must not fabricate a rejection");

  handle = connect();
  handle.receive({ type: "device_hello", deviceId: DEVICE_ID, appliedPolicyRevision: null });
  await router.drainControl();
  const syncs = sent.filter((message): message is RelayPolicySyncMessage => message.type === "policy_sync");
  assert.equal(syncs.length, 2);
  const revision = syncs[1]!.policy.revision;
  handle.receive({
    type: "policy_ack",
    deviceId: DEVICE_ID,
    revision,
    currentRevision: revision,
    applied: true,
    appliedAtMs: Date.now(),
  });
  await router.drainControl();

  // Wait past the ACK deadline: the acknowledged generation must stay up.
  await new Promise((resolve) => setTimeout(resolve, 120));
  assert.equal(router.isOnline(DEVICE_ID), true);
  assert.equal(retired, 1);
  const result = await router.call(identity(), invocation("missing-ack-recovered") as never);
  assert.equal(result.status, "success");
  assert.deepEqual(result.data, { sessions: [] });
  handle.disconnect();
});

// Authority persistence can legitimately delay an ACK, but it must not
// defer the deadline forever. The generation is retired at the finite
// absolute deadline, and late persistence cannot authorize it.
test("authority-pending ACK deferral is bounded by the absolute deadline", { timeout: 15_000 }, async () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "ack-deadline-"));
  const registry = await pairedRegistry(SECRET);
  const gate = await gatedPolicyStore(root, registry);
  let changing: Promise<unknown> | null = null;
  try {
    const { policyStore } = gate;
    await policyStore.ensureDevicePolicy(registry.getDevice(DEVICE_ID)!);
    const router = new DeviceRouter({
      registry,
      policyStore,
      timeoutMs: 5_000,
      policyAckTimeoutMs: 40,
    });
    const sent: Array<RelayToDeviceMessage | RelayPolicySyncMessage> = [];
    let retired = 0;
    const handle = router.connectDevice({
      accountId: ACCOUNT_ID,
      deviceId: DEVICE_ID,
      retire: () => { retired += 1; },
      send: async (message) => { sent.push(message); },
    });
    handle.receive({ type: "device_hello", deviceId: DEVICE_ID, appliedPolicyRevision: null });
    await router.drainControl();
    const sync = sent.find((message): message is RelayPolicySyncMessage => message.type === "policy_sync");
    assert.ok(sync);
    const syncAt = Date.now();

    gate.hold();
    changing = policyStore.updateDevicePolicy({
      accountId: ACCOUNT_ID,
      actorPrincipalId: `human:${ACCOUNT_ID}`,
      deviceId: DEVICE_ID,
      mutation: { revokeFamilies: ["process"], reason: "hold authority save" },
    });
    await until(() => policyStore.isAuthorityChangePending(), 500);

    await until(() => !router.isOnline(DEVICE_ID), 2_000);
    const elapsed = Date.now() - syncAt;
    assert.equal(retired, 1, "authority-pending ACK deferral must be bounded");
    assert.ok(elapsed >= 40, `retired before the initial ACK timeout (${elapsed}ms)`);
    assert.ok(elapsed < 1_000, `retirement exceeded the finite deadline (${elapsed}ms)`);

    const failed = await router.call(identity(), invocation("deadline-exhausted") as never);
    assert.equal(failed.error?.code, "disconnected");
    assert.equal(failed.error?.message, "requested device is offline");

    // A late ACK from the retired generation must not revive it.
    handle.receive({
      type: "policy_ack",
      deviceId: DEVICE_ID,
      revision: sync.policy.revision,
      currentRevision: sync.policy.revision,
      applied: true,
      appliedAtMs: Date.now(),
    });
    await router.drainControl();
    assert.equal(policyStore.getRecord(DEVICE_ID)?.appliedRevision, null);

    gate.release();
    await changing;
    const after = policyStore.getRecord(DEVICE_ID);
    assert.equal(after?.desiredRevision, 2);
    assert.equal(after?.appliedRevision, null);
    assert.equal(after?.lastAckError, null);
    assert.equal(router.isOnline(DEVICE_ID), false);
  } finally {
    gate.release();
    if (changing) await changing.catch(() => undefined);
    rmSync(root, { recursive: true, force: true });
  }
});

// An ACK that arrives after the initial timeout but before the finite
// grace deadline preserves the generation once its durable record
// completes before the absolute deadline. Receipt alone does not cancel
// the deadline (see the stalled-write test below). It still cannot
// authorize the newer revision committed by the in-flight authority save.
test("timely ACK during the grace deadline preserves the generation", { timeout: 15_000 }, async () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "ack-grace-"));
  const registry = await pairedRegistry(SECRET);
  const gate = await gatedPolicyStore(root, registry);
  let changing: Promise<unknown> | null = null;
  try {
    const { policyStore } = gate;
    await policyStore.ensureDevicePolicy(registry.getDevice(DEVICE_ID)!);
    const router = new DeviceRouter({
      registry,
      policyStore,
      timeoutMs: 5_000,
      policyAckTimeoutMs: 300,
    });
    const sent: Array<RelayToDeviceMessage | RelayPolicySyncMessage> = [];
    let retired = 0;
    let handle!: DeviceConnectionHandle;
    handle = router.connectDevice({
      accountId: ACCOUNT_ID,
      deviceId: DEVICE_ID,
      retire: () => { retired += 1; },
      send: async (message) => {
        sent.push(message);
        if (message.type !== "invoke") return;
        handle.receive({
          type: "result",
          routeId: message.routeId,
          result: {
            protocol_version: "1.0",
            request_id: message.invocation.request_id,
            status: "success",
            data: { sessions: [] },
            delta: null,
            error: null,
            verification: "not_applicable",
            continuation: null,
            policy: null,
            timing: { duration_ms: 1 },
          },
        });
      },
    });
    handle.receive({ type: "device_hello", deviceId: DEVICE_ID, appliedPolicyRevision: null });
    await router.drainControl();
    const first = sent.find((message): message is RelayPolicySyncMessage => message.type === "policy_sync");
    assert.ok(first);

    gate.hold();
    changing = policyStore.updateDevicePolicy({
      accountId: ACCOUNT_ID,
      actorPrincipalId: `human:${ACCOUNT_ID}`,
      deviceId: DEVICE_ID,
      mutation: { revokeFamilies: ["process"], reason: "hold authority save" },
    });
    await until(() => policyStore.isAuthorityChangePending(), 500);

    // Past the initial timeout, still inside the grace deadline.
    await new Promise((resolve) => setTimeout(resolve, 350));
    assert.equal(router.isOnline(DEVICE_ID), true);
    const held = await router.call(identity(), invocation("grace-authority-held", "filesystem.list", { path: "/" }) as never);
    assert.equal(held.error?.code, "timeout");
    assert.match(held.error?.message ?? "", /authority is being saved/i);

    handle.receive({
      type: "policy_ack",
      deviceId: DEVICE_ID,
      revision: first.policy.revision,
      currentRevision: first.policy.revision,
      applied: true,
      appliedAtMs: Date.now(),
    });
    // Receipt alone does not cancel the deadline; release the held writes
    // so the durable ACK record lands before the absolute deadline. The
    // superseding revision's own push then governs the generation.
    gate.release();
    await changing;
    await router.drainControl();
    assert.equal(router.isOnline(DEVICE_ID), true);
    assert.equal(retired, 0);
    const syncs = sent.filter((message): message is RelayPolicySyncMessage => message.type === "policy_sync");
    const latest = syncs.at(-1);
    assert.ok(latest);
    assert.ok(latest.policy.revision > first.policy.revision);

    // The earlier ACK is not an ACK for the newly committed revision.
    const stillHeld = await router.call(identity(), invocation("grace-new-revision-held", "filesystem.list", { path: "/" }) as never);
    assert.equal(stillHeld.error?.code, "timeout");
    assert.match(stillHeld.error?.message ?? "", /sync pending/i);

    handle.receive({
      type: "policy_ack",
      deviceId: DEVICE_ID,
      revision: latest.policy.revision,
      currentRevision: latest.policy.revision,
      applied: true,
      appliedAtMs: Date.now(),
    });
    await router.drainControl();
    const result = await router.call(identity(), invocation("grace-recovered", "filesystem.list", { path: "/" }) as never);
    assert.equal(result.status, "success");
    assert.deepEqual(result.data, { sessions: [] });
    assert.equal(router.isOnline(DEVICE_ID), true);
    assert.equal(retired, 0);
  } finally {
    gate.release();
    if (changing) await changing.catch(() => undefined);
    rmSync(root, { recursive: true, force: true });
  }
});

// A deadline belonging to a replaced generation must never retire the
// replacement or accept the old generation's late ACK.
test("superseded ACK deadline cannot retire its replacement", { timeout: 15_000 }, async () => {
  const registry = await pairedRegistry(SECRET);
  const policyStore = await PolicyStore.open({ registry });
  await policyStore.ensureDevicePolicy(registry.getDevice(DEVICE_ID)!);
  const router = new DeviceRouter({
    registry,
    policyStore,
    timeoutMs: 5_000,
    policyAckTimeoutMs: 40,
  });
  const sent: Array<RelayToDeviceMessage | RelayPolicySyncMessage> = [];
  let retired = 0;
  let replacement!: DeviceConnectionHandle;
  const first = router.connectDevice({
    accountId: ACCOUNT_ID,
    deviceId: DEVICE_ID,
    retire: () => { retired += 1; },
    send: async (message) => { sent.push(message); },
  });
  first.receive({ type: "device_hello", deviceId: DEVICE_ID, appliedPolicyRevision: null });
  await router.drainControl();

  replacement = router.connectDevice({
    accountId: ACCOUNT_ID,
    deviceId: DEVICE_ID,
    retire: () => { retired += 1; },
    send: async (message) => {
      sent.push(message);
      if (message.type !== "invoke") return;
      replacement.receive({
        type: "result",
        routeId: message.routeId,
        result: {
          protocol_version: "1.0",
          request_id: message.invocation.request_id,
          status: "success",
          data: { sessions: [] },
          delta: null,
          error: null,
          verification: "not_applicable",
          continuation: null,
          policy: null,
          timing: { duration_ms: 1 },
        },
      });
    },
  });
  replacement.receive({ type: "device_hello", deviceId: DEVICE_ID, appliedPolicyRevision: null });
  await router.drainControl();
  const syncs = sent.filter((message): message is RelayPolicySyncMessage => message.type === "policy_sync");
  assert.equal(syncs.length, 2);
  const revision = syncs[1]!.policy.revision;

  first.receive({
    type: "policy_ack",
    deviceId: DEVICE_ID,
    revision,
    currentRevision: revision,
    applied: true,
    appliedAtMs: Date.now(),
  });
  const held = await router.call(identity(), invocation("stale-ack-held") as never);
  assert.equal(held.error?.code, "timeout");
  assert.match(held.error?.message ?? "", /sync pending/i);

  replacement.receive({
    type: "policy_ack",
    deviceId: DEVICE_ID,
    revision,
    currentRevision: revision,
    applied: true,
    appliedAtMs: Date.now(),
  });
  await router.drainControl();
  await new Promise((resolve) => setTimeout(resolve, 120));
  assert.equal(router.isOnline(DEVICE_ID), true);
  assert.equal(retired, 0);
  const result = await router.call(identity(), invocation("stale-ack-recovered") as never);
  assert.equal(result.status, "success");
  assert.deepEqual(result.data, { sessions: [] });
  replacement.disconnect();
});

// A persistently failing policy store must retire the generation
// (bounded re-pushes, then reconnect-driven re-sync) instead of
// stranding a live socket that can never acknowledge.
test("received ACK cannot outlive a stalled durable acknowledgement write", { timeout: 15_000 }, async () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "ack-durability-deadline-"));
  const registry = await pairedRegistry(SECRET);
  const gate = await gatedPolicyStore(root, registry);
  const { policyStore } = gate;
  const router = new DeviceRouter({
    registry, policyStore, timeoutMs: 5_000, policyAckTimeoutMs: 150,
  });
  let first: DeviceConnectionHandle | undefined;
  let replacement: DeviceConnectionHandle | undefined;
  let retired = 0;
  try {
    await policyStore.ensureDevicePolicy(registry.getDevice(DEVICE_ID)!);
    const sent: Array<RelayToDeviceMessage | RelayPolicySyncMessage> = [];
    first = router.connectDevice({
      accountId: ACCOUNT_ID, deviceId: DEVICE_ID,
      send: async (message) => { sent.push(message); },
      retire: () => { retired += 1; },
    });
    first.receive({ type: "device_hello", deviceId: DEVICE_ID, appliedPolicyRevision: null });
    await router.drainControl();
    const sync = sent.find((message): message is RelayPolicySyncMessage => message.type === "policy_sync");
    assert.ok(sync);
    const revision = sync.policy.revision;
    gate.hold();
    first.receive({
      type: "policy_ack", deviceId: DEVICE_ID, revision,
      currentRevision: revision, applied: true,
    });
    await until(() => gate.blockedWrites() > 0, 1_000);
    const pending = await router.call(identity(), invocation("ack-write-held") as never);
    assert.equal(pending.error?.code, "timeout");
    await until(() => !router.isOnline(DEVICE_ID), 2_000);
    assert.equal(retired, 1, "receipt alone must not cancel the durable-ACK deadline");

    const freshSent: Array<RelayToDeviceMessage | RelayPolicySyncMessage> = [];
    replacement = router.connectDevice({
      accountId: ACCOUNT_ID, deviceId: DEVICE_ID,
      send: async (message) => { freshSent.push(message); },
      retire: () => { retired += 1; },
    });
    replacement.receive({ type: "device_hello", deviceId: DEVICE_ID, appliedPolicyRevision: revision });
    gate.release();
    await router.drainControl();
    const fresh = freshSent.find((message): message is RelayPolicySyncMessage => message.type === "policy_sync");
    assert.ok(fresh, "a new generation must receive a fresh policy");
    const overview = () => policyStore.formatDeviceOverview(
      registry.getDevice(DEVICE_ID)!, policyStore.getRecord(DEVICE_ID)!,
    );
    assert.equal(overview().confirmedByDevice, false, "late old-generation persistence is not a fresh ACK");
    replacement.receive({
      type: "policy_ack", deviceId: DEVICE_ID, revision: fresh.policy.revision,
      currentRevision: fresh.policy.revision, applied: true,
    });
    await router.drainControl();
    assert.equal(overview().confirmedByDevice, true);
    assert.equal(router.isOnline(DEVICE_ID), true);
    assert.equal(retired, 1);
  } finally {
    gate.release();
    first?.disconnect();
    replacement?.disconnect();
    await router.drainControl();
    rmSync(root, { recursive: true, force: true });
  }
});

test("persistent sync failure retires the generation and reconnect re-syncs", { timeout: 30_000 }, async () => {
  const root = mkdtempSync(path.join(os.tmpdir(), "resync-"));
  try {
    const registry = await pairedRegistry(SECRET);
    let failing = false;
    const policyStore = await PolicyStore.open({
      registry,
      stateFile: path.join(root, "relay-state"),
      persistOps: {
        writeFile: async (filePath, data, options) => {
          if (failing) {
            const error = new Error("injected disk pressure") as Error & { code: string };
            error.code = "ENOSPC";
            throw error;
          }
          const { writeFile } = await import("node:fs/promises");
          return writeFile(filePath, data, options);
        },
      },
    });
    await policyStore.ensureDevicePolicy(registry.getDevice(DEVICE_ID)!);
    failing = true;
    const router = new DeviceRouter({ registry, policyStore, timeoutMs: 5_000 });
    const gateway = new DeviceWebSocketGateway({ registry, router });
    const server = createServer();
    gateway.attach(server, "/device");
    try {
      await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
      const address = server.address();
      assert.ok(address && typeof address === "object");
      const url = `ws://127.0.0.1:${address.port}/device`;
      const headers = {
        authorization: `Device ${SECRET}`,
        "x-tetherplane-device-id": DEVICE_ID,
      };

      const first = new WebSocket(url, { headers });
      try {
        first.on("message", (raw) => {
          const message = JSON.parse(String(raw)) as { type: string; policy?: { revision: number } };
          if (message.type === "policy_sync") {
            first.send(JSON.stringify({
              type: "policy_ack",
              deviceId: DEVICE_ID,
              revision: message.policy!.revision,
              currentRevision: message.policy!.revision,
              applied: true,
              appliedAtMs: Date.now(),
            }));
          }
        });
        await opened(first);
        await until(() => router.isOnline(DEVICE_ID));
        sendHello(first, null);

        // Bounded hello retries fail, then the generation is retired so
        // reconnect — not manual intervention — re-drives sync.
        await until(() => !router.isOnline(DEVICE_ID));
        await new Promise<void>((resolve) => {
          if (first.readyState === WebSocket.CLOSED) return resolve();
          first.once("close", () => resolve());
        });
      } finally {
        first.terminate();
      }

      // Store healed: reconnect re-runs the handshake and operational
      // routing flows with a current-generation acknowledgement.
      failing = false;
      const second = new WebSocket(url, { headers });
      try {
        const seen: string[] = [];
        second.on("message", (raw) => {
          const message = JSON.parse(String(raw)) as { type: string; routeId?: string; policy?: { revision: number }; invocation?: { request_id: string } };
          seen.push(message.type);
          if (message.type === "policy_sync") {
            second.send(JSON.stringify({
              type: "policy_ack",
              deviceId: DEVICE_ID,
              revision: message.policy!.revision,
              currentRevision: message.policy!.revision,
              applied: true,
              appliedAtMs: Date.now(),
            }));
          } else if (message.type === "invoke") {
            second.send(JSON.stringify({
              type: "result",
              routeId: message.routeId,
              result: {
                protocol_version: "1.0",
                request_id: message.invocation!.request_id,
                status: "success",
                data: { sessions: [] },
                delta: null,
                error: null,
                verification: "not_applicable",
                continuation: null,
                policy: null,
                timing: { duration_ms: 1 },
              },
            }));
          }
        });
        await opened(second);
        await until(() => router.isOnline(DEVICE_ID));
        sendHello(second, null);
        await until(() => seen.includes("policy_sync"));
        await until(async () => {
          const record = policyStore.getRecord(DEVICE_ID);
          return record !== null &&
            record.appliedRevision === record.desiredRevision &&
            record.lastAckError === null &&
            policyStore.formatDeviceOverview(registry.getDevice(DEVICE_ID)!, record).confirmedByDevice === true;
        });

        const result = await router.call(identity(), invocation("resync-2") as never);
        assert.equal(result.status, "success");
        assert.deepEqual(result.data, { sessions: [] });
      } finally {
        second.close();
      }
    } finally {
      await gateway.close();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())));
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

// Relay shutdown must signal restart (1012, reconnect with backoff),
// not revoke (4001, credential dead) — otherwise agents treat every
// relay restart as a credential revocation.
test("relay shutdown closes device sockets with restart code", { timeout: 15_000 }, async () => {
  const registry = await pairedRegistry(SECRET);
  const router = new DeviceRouter({ registry, timeoutMs: 2_000 });
  const gateway = new DeviceWebSocketGateway({ registry, router });
  const server = createServer();
  gateway.attach(server, "/device");
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert.ok(address && typeof address === "object");

  const socket = new WebSocket(`ws://127.0.0.1:${address.port}/device`, {
    headers: {
      authorization: `Device ${SECRET}`,
      "x-tetherplane-device-id": DEVICE_ID,
    },
  });
  try {
    await opened(socket);
    await until(() => router.isOnline(DEVICE_ID));
    const code = await new Promise<number>((resolve) => {
      socket.once("close", (code) => resolve(code));
      void gateway.close();
    });
    assert.equal(code, 1012);
  } finally {
    socket.terminate();
    await gateway.close().catch(() => undefined);
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())));
  }
});
