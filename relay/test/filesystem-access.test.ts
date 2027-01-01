import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import test from "node:test";

import {
  DeviceRegistry,
  PolicyStore,
  hashDeviceCredential,
  validateFilesystemRulePath,
} from "../src/index.ts";

async function pairedStore() {
  const dir = await mkdtemp(path.join(os.tmpdir(), "tether-fs-access-"));
  const stateFile = path.join(dir, "devices.json");
  const registry = await DeviceRegistry.open({ stateFile });
  const pending = await registry.startPairing({
    deviceId: "Leno",
    credentialHash: hashDeviceCredential("device-secret-fs-access-32chars"),
  });
  const binding = await registry.approvePairing({
    accountId: "account-a",
    userCode: pending.userCode,
  });
  const store = await PolicyStore.open({ registry, stateFile });
  await store.ensureDevicePolicy(binding);
  return { dir, stateFile, registry, binding, store };
}

test("filesystem rules mutation persists grants, read-only and denies", async () => {
  const { dir, store } = await pairedStore();
  try {
    const record = await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: {
        upsertFilesystem: [
          { path: "C:\\Users\\Owner\\Documents", access: "read_write" },
          { path: "C:\\Users\\Owner\\Archive", access: "read_only" },
          { path: "C:\\Users\\Owner\\Documents\\Secrets", access: "denied" },
        ],
        reason: "fs grants",
      },
    });
    const owner = record.policy.owner_policy as Record<string, any>;
    assert.deepEqual(owner.filesystem_rules, [
      { path: "C:\\Users\\Owner\\Archive", access: "read_only" },
      { path: "C:\\Users\\Owner\\Documents", access: "read_write" },
      { path: "C:\\Users\\Owner\\Documents\\Secrets", access: "denied" },
    ]);
    assert.deepEqual(owner.allowed_roots, ["C:\\Users\\Owner\\Documents"]);
    assert.deepEqual(owner.denied_roots, [
      "C:\\Users\\Owner\\Documents\\Secrets",
    ]);

    // Upsert replaces per path (Windows case-insensitive) and removal works.
    const updated = await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: {
        upsertFilesystem: [
          { path: "c:\\users\\owner\\archive", access: "read_write" },
        ],
        removeFilesystem: ["C:\\Users\\Owner\\Documents\\Secrets"],
        reason: "fs adjust",
      },
    });
    assert.deepEqual(updated.policy.owner_policy.filesystem_rules, [
      { path: "c:\\users\\owner\\archive", access: "read_write" },
      { path: "C:\\Users\\Owner\\Documents", access: "read_write" },
    ]);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("filesystem path validation rejects traversal, relative, ADS and device paths", () => {
  for (const bad of [
    "relative\\path",
    "C:\\data\\..\\secret",
    "C:\\data\\file.txt:stream",
    "\\\\.\\C:\\data",
    "\\\\?\\C:\\data",
    "C:\\data\\*",
    "",
  ]) {
    assert.throws(() => validateFilesystemRulePath(bad), /filesystem|path/i, bad);
  }
  assert.equal(validateFilesystemRulePath("C:\\Data\\Docs"), "C:\\Data\\Docs");
  assert.equal(validateFilesystemRulePath("/home/owner/docs"), "/home/owner/docs");
  assert.equal(
    validateFilesystemRulePath("\\\\SERVER\\share\\docs"),
    "\\\\SERVER\\share\\docs",
  );
});

test("mutation rejects hostile filesystem paths instead of storing them", async () => {
  const { dir, store } = await pairedStore();
  try {
    await assert.rejects(
      store.updateDevicePolicy({
        accountId: "account-a",
        actorPrincipalId: "human:account-a",
        deviceId: "Leno",
        mutation: {
          upsertFilesystem: [{ path: "C:\\data\\..\\secret", access: "read_write" }],
        },
      }),
      /filesystem|path/i,
    );
    const record = store.getRecord("Leno");
    assert.deepEqual(record?.policy.owner_policy.filesystem_rules ?? [], []);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("overview distinguishes requested, pending, effective and outside-ceiling", async () => {
  const { dir, store, binding } = await pairedStore();
  try {
    await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: {
        upsertFilesystem: [
          { path: "C:\\Data", access: "read_write" },
          { path: "D:\\Beyond", access: "read_write" },
          { path: "C:\\Data\\Secrets", access: "denied" },
        ],
        reason: "fs overview",
      },
    });

    // Offline/unsupported: requested only, never presented as effective.
    let overview = await store.buildPortalOverview("account-a");
    let device = (overview.devices as Array<Record<string, any>>)[0]!;
    assert.equal(device.filesystemAccess.requested.length, 3);
    assert.equal(device.filesystemAccess.supported, false);
    assert.equal(device.filesystemAccess.effective.length, 0);
    assert.ok(
      device.filesystemAccess.requested.every(
        (r: Record<string, any>) => r.status !== "effective",
      ),
    );

    // Online, acknowledged, with a launch ceiling covering only C:\.
    const record = store.getRecord("Leno")!;
    store.setSyncHooks({
      pushPolicy: async () => true,
      isOnline: () => true,
      connectionEvidence: () => ({
        status: { os: "windows" },
        appliedRevision: record.desiredRevision,
        capabilities: {
          providers: [],
          tool_families: {},
          filesystem: {
            supports_filesystem_rules: true,
            policy_revision: record.desiredRevision,
            filesystem_mode: "restricted",
            launch_roots: ["C:\\"],
            available_drives: ["C:\\", "D:\\"],
            effective_roots: ["C:\\Data"],
            read_only_roots: [],
            denied_roots: ["C:\\Data\\Secrets"],
            requires_local_expansion: ["D:\\Beyond"],
            process_filesystem_isolation: false,
          },
        },
      }),
    });
    await store.handlePolicyAck({
      deviceId: "Leno",
      accountId: "account-a",
      revision: record.desiredRevision,
      applied: true,
      capabilities: {
        providers: [],
        tool_families: {},
        filesystem: {
          supports_filesystem_rules: true,
          policy_revision: record.desiredRevision,
        },
      },
    });
    overview = await store.buildPortalOverview("account-a");
    device = (overview.devices as Array<Record<string, any>>)[0]!;
    const fs = device.filesystemAccess;
    assert.equal(fs.supported, true);
    assert.equal(fs.processFilesystemIsolation, false);
    const byPath = new Map(fs.requested.map((r: any) => [r.path, r.status]));
    assert.equal(byPath.get("C:\\Data"), "effective");
    assert.equal(byPath.get("D:\\Beyond"), "outside_local_ceiling");
    assert.equal(byPath.get("C:\\Data\\Secrets"), "effective");
    assert.deepEqual(fs.requiresLocalExpansion, ["D:\\Beyond"]);
    assert.deepEqual(fs.availableDrives, ["C:\\", "D:\\"]);
    assert.equal(binding.deviceId, "Leno");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("snapshot rollback restores prior filesystem rules", async () => {
  const { dir, store } = await pairedStore();
  try {
    const first = await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: {
        upsertFilesystem: [{ path: "C:\\Data", access: "read_write" }],
        reason: "grant data",
      },
    });
    await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: {
        upsertFilesystem: [{ path: "C:\\Data", access: "denied" }],
        reason: "deny data",
      },
    });
    const rolled = await store.rollbackDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      targetRevision: first.desiredRevision,
    });
    assert.deepEqual(rolled.policy.owner_policy.filesystem_rules, [
      { path: "C:\\Data", access: "read_write" },
    ]);
    assert.ok(rolled.desiredRevision > first.desiredRevision);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("pre-feature persisted policies load with empty filesystem rules", async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), "tether-fs-legacy-"));
  const stateFile = path.join(dir, "devices.json");
  try {
    const registry = await DeviceRegistry.open({ stateFile });
    const pending = await registry.startPairing({
      deviceId: "Leno",
      credentialHash: hashDeviceCredential("device-secret-fs-legacy-32chars"),
    });
    const binding = await registry.approvePairing({
      accountId: "account-a",
      userCode: pending.userCode,
    });
    const store = await PolicyStore.open({ registry, stateFile });
    await store.ensureDevicePolicy(binding);
    // Rewrite the persisted policy in the pre-feature shape.
    const policyFile = `${stateFile}.policy.json`;
    const persisted = JSON.parse(await readFile(policyFile, "utf8"));
    for (const rec of persisted.records) {
      delete rec.policy.owner_policy.denied_roots;
      delete rec.policy.owner_policy.filesystem_rules;
    }
    await writeFile(policyFile, JSON.stringify(persisted));
    const reopened = await PolicyStore.open({ registry, stateFile });
    const record = reopened.getRecord("Leno");
    assert.deepEqual(record?.policy.owner_policy.filesystem_rules, []);
    assert.deepEqual(record?.policy.owner_policy.denied_roots, []);
    const overview = await reopened.buildPortalOverview("account-a");
    const device = (overview.devices as Array<Record<string, any>>)[0]!;
    assert.deepEqual(device.filesystemAccess.requested, []);
    assert.equal(device.filesystemAccess.unrestrictedWithinCeiling, true);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("review FAM-01: revoking the final grant keeps restricted deny-all mode", async () => {
  const { dir, store, binding } = await pairedStore();
  try {
    await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: {
        filesystemRules: [{ path: "C:\\Sandbox\\Allowed", access: "read_only" }],
      },
    });
    const revoked = await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: { removeFilesystem: ["C:\\Sandbox\\Allowed"] },
    });
    assert.deepEqual(revoked.policy.owner_policy.filesystem_rules, []);
    assert.equal(revoked.policy.owner_policy.filesystem_mode, "restricted");
    const overview = store.formatDeviceOverview(binding, revoked) as any;
    assert.equal(overview.filesystemAccess.unrestrictedWithinCeiling, false);

    // Only the explicit unrestricted action reopens the boundary.
    const reopened = await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: { filesystemRules: [], filesystemMode: "unrestricted" },
    });
    assert.equal(reopened.policy.owner_policy.filesystem_mode, "unrestricted");
    const reopenedOverview = store.formatDeviceOverview(binding, reopened) as any;
    assert.equal(reopenedOverview.filesystemAccess.unrestrictedWithinCeiling, true);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("review FAM-02: legacy allowedRoots replaces prior read/write grants", async () => {
  const { dir, store } = await pairedStore();
  try {
    const base = {
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
    };
    await store.updateDevicePolicy({
      ...base,
      mutation: { allowedRoots: ["C:\\Sandbox\\Prior"] },
    });
    const updated = await store.updateDevicePolicy({
      ...base,
      mutation: { allowedRoots: ["C:\\Sandbox\\Selected"] },
    });
    assert.deepEqual(updated.policy.owner_policy.allowed_roots, [
      "C:\\Sandbox\\Selected",
    ]);
    // A denied rule for another path survives an allowedRoots replacement.
    await store.updateDevicePolicy({
      ...base,
      mutation: {
        upsertFilesystem: [{ path: "C:\\Sandbox\\Secrets", access: "denied" }],
      },
    });
    const replaced = await store.updateDevicePolicy({
      ...base,
      mutation: { allowedRoots: ["C:\\Sandbox\\Other"] },
    });
    assert.deepEqual(replaced.policy.owner_policy.allowed_roots, [
      "C:\\Sandbox\\Other",
    ]);
    assert.deepEqual(replaced.policy.owner_policy.denied_roots, [
      "C:\\Sandbox\\Secrets",
    ]);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("review FAM-03: stale or mode-mismatched evidence is never effective", async () => {
  const { dir, store } = await pairedStore();
  try {
    const current = await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: {
        filesystemRules: [{ path: "C:\\Sandbox\\Selected", access: "read_only" }],
      },
    });
    const { buildFilesystemAccessOverview } = await import(
      "../src/policy/policy-store.ts"
    );
    const stale = buildFilesystemAccessOverview({
      ownerPolicy: current.policy.owner_policy,
      capabilities: {
        filesystem: {
          supports_filesystem_rules: true,
          policy_revision: current.desiredRevision - 1,
          effective_roots: ["C:\\Sandbox\\Selected"],
          read_only_roots: [],
        },
      },
      online: true,
      confirmedByDevice: true,
      syncStatus: "applied",
      desiredRevision: current.desiredRevision,
      appliedRevision: current.desiredRevision,
    }) as any;
    assert.notEqual(stale.requested[0].status, "effective");

    // Current revision but the device reports the root as read/write
    // while the owner requested read-only: still not effective.
    const mismatched = buildFilesystemAccessOverview({
      ownerPolicy: current.policy.owner_policy,
      capabilities: {
        filesystem: {
          supports_filesystem_rules: true,
          policy_revision: current.desiredRevision,
          effective_roots: ["C:\\Sandbox\\Selected"],
          read_only_roots: [],
        },
      },
      online: true,
      confirmedByDevice: true,
      syncStatus: "applied",
      desiredRevision: current.desiredRevision,
      appliedRevision: current.desiredRevision,
    }) as any;
    assert.notEqual(mismatched.requested[0].status, "effective");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("mixed-version agents cannot confirm or use filesystem-restricted policies", async () => {
  const { dir, store } = await pairedStore();
  try {
    const record = await store.updateDevicePolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      deviceId: "Leno",
      mutation: {
        upsertFilesystem: [{ path: "C:\\Data", access: "read_write" }],
      },
    });
    // Legacy agent ACKs without filesystem capability evidence.
    await store.handlePolicyAck({
      deviceId: "Leno",
      accountId: "account-a",
      revision: record.desiredRevision,
      applied: true,
      capabilities: { providers: [], tool_families: {} },
    });
    const after = store.getRecord("Leno")!;
    assert.ok(after.lastAckError?.includes("filesystem"), after.lastAckError ?? "");
    const denied = store.evaluateAndRecordInvocation({
      identity: {
        accountId: "account-a",
        principalId: "human:account-a",
        clientId: "portal-owner-a",
      } as any,
      deviceId: "Leno",
      capability: "filesystem.read",
    });
    assert.equal(denied.allowed, false);
    assert.equal(denied.denialKind, "filesystem_rules_unsupported");
    // Non-filesystem capabilities are unaffected by the gate.
    const allowed = store.evaluateAndRecordInvocation({
      identity: {
        accountId: "account-a",
        principalId: "human:account-a",
        clientId: "portal-owner-a",
      } as any,
      deviceId: "Leno",
      capability: "device.status",
    });
    assert.equal(allowed.allowed, true);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("operator filesystem rules persist per identity", async () => {
  const { dir, store } = await pairedStore();
  try {
    const updated = await store.upsertOperatorPolicy({
      accountId: "account-a",
      actorPrincipalId: "human:account-a",
      operatorPrincipalId: "operator:alice",
      displayName: "Alice",
      mutation: {
        profileId: "custom",
        upsertFilesystem: [{ path: "C:\\Shared", access: "read_only" }],
      },
    });
    const op = updated[0]!.policy.operator_policies["operator:alice"]!;
    assert.deepEqual(op.filesystem_rules, [
      { path: "C:\\Shared", access: "read_only" },
    ]);
    assert.equal(op.filesystem_mode, "restricted");
    assert.deepEqual(updated[0]!.policy.owner_policy.filesystem_rules, []);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("review v2 FAM-04: evidence must be affirmative, consistent and mode-matching", async () => {
  const { buildFilesystemAccessOverview, createUniversalOwnerPermissionSet } =
    await import("../src/policy/policy-store.ts");
  const root = "C:\\SyntheticReview\\Allowed";
  const evaluate = (access: "read_only" | "read_write", reported: Record<string, unknown>) => {
    const owner = createUniversalOwnerPermissionSet("human:synthetic-review");
    owner.filesystem_mode = "restricted";
    owner.filesystem_rules = [{ path: root, access }];
    return buildFilesystemAccessOverview({
      ownerPolicy: owner,
      capabilities: {
        filesystem: {
          supports_filesystem_rules: true,
          policy_revision: 7,
          filesystem_mode: "restricted",
          effective_roots: [root],
          denied_roots: [],
          requires_local_expansion: [],
          ...reported,
        },
      },
      online: true,
      confirmedByDevice: true,
      syncStatus: "applied",
      desiredRevision: 7,
      appliedRevision: 7,
    }) as any;
  };
  assert.equal(
    evaluate("read_only", { read_only_roots: [root] }).requested[0].status,
    "effective",
  );
  assert.notEqual(evaluate("read_only", {}).requested[0].status, "effective");
  assert.notEqual(
    evaluate("read_write", { read_only_roots: [], denied_roots: [root] })
      .requested[0].status,
    "effective",
  );
  const mismatched = evaluate("read_write", {
    read_only_roots: [],
    filesystem_mode: "unrestricted",
  });
  assert.notEqual(mismatched.requested[0].status, "effective");
  assert.equal(mismatched.evidenceState, "mode_mismatch");
});
