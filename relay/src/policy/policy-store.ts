import { randomUUID } from "node:crypto";
import { readFile } from "node:fs/promises";

import {
  hasNonOwnerPrincipalPrefix,
  isAuthorizedOwnerIdentity,
  type ClientIdentity,
} from "../auth/static-auth.ts";
import type { DeviceBinding, DeviceRegistry } from "../devices/registry.ts";
import {
  SerializedJsonFileWriter,
  type PersistFileOps,
} from "../persistence/atomic-json.ts";

export type ToolFamily =
  | "device"
  | "files"
  | "process"
  | "browser"
  | "desktop"
  | "batch";

export const ALL_TOOL_FAMILIES: readonly ToolFamily[] = [
  "batch",
  "browser",
  "desktop",
  "device",
  "files",
  "process",
];

export const CANONICAL_OPERATIONS_BY_FAMILY: Record<ToolFamily, string[]> = {
  device: [
    "device.status",
    "device.capabilities",
    "job.create",
    "job.get",
    "job.list",
    "job.checkpoint",
    "job.acquire_lease",
    "job.release_lease",
    "audit.read",
  ],
  files: [
    "filesystem.read",
    "filesystem.read_many",
    "filesystem.list",
    "filesystem.info",
    "filesystem.write",
    "filesystem.append",
    "filesystem.mkdir",
    "filesystem.move",
    "filesystem.patch",
    "search.start",
    "search.read",
    "search.stop",
    "search.list",
  ],
  process: [
    "process.run",
    "process.read",
    "process.input",
    "process.list_sessions",
    "process.list_system",
    "process.terminate",
  ],
  browser: [
    "browser.status",
    "browser.pages",
    "browser.create_tab",
    "browser.snapshot",
    "browser.navigate",
    "browser.close",
    "browser.act",
    "browser.wait",
    "browser.upload",
    "browser.downloads",
    "browser.diagnostics",
    "browser.checkpoint",
  ],
  desktop: [
    "desktop.snapshot",
    "desktop.act",
    "desktop.private_clipboard_get",
    "desktop.private_clipboard_set",
    "desktop.foreground_lease_acquire",
    "desktop.foreground_lease_get",
    "desktop.foreground_lease_release",
    "desktop.physical_pointer_move",
  ],
  batch: ["batch.execute"],
};

export const ALL_CANONICAL_OPERATIONS: readonly string[] = Object.values(
  CANONICAL_OPERATIONS_BY_FAMILY,
).flat();

const CANONICAL_OPERATION_SET = new Set<string>(ALL_CANONICAL_OPERATIONS);

export function isCanonicalCapability(capability: string): boolean {
  return CANONICAL_OPERATION_SET.has(capability);
}

export function assertCanonicalCapabilities(
  capabilities: readonly string[],
  fieldName = "capabilities",
): void {
  for (const capability of capabilities) {
    if (!CANONICAL_OPERATION_SET.has(capability)) {
      throw new Error(
        `unknown or unsupported canonical capability '${capability}' in ${fieldName}`,
      );
    }
  }
}

export type PrincipalRole = "owner" | "operator";

export type PermissionProfileId =
  | "universal"
  | "standard"
  | "read_only"
  | "files_and_process"
  | "lockdown"
  | "custom";

export type FilesystemAccess = "read_only" | "read_write" | "denied";

export type FilesystemMode = "unrestricted" | "restricted";

export type FilesystemRootRule = {
  path: string;
  access: FilesystemAccess;
};

export type PrincipalPermissionSet = {
  principal_id: string;
  role: PrincipalRole;
  profile_id: string;
  universal_permissions: boolean;
  allowed_families: ToolFamily[];
  denied_families: ToolFamily[];
  allowed_capabilities: string[];
  denied_capabilities: string[];
  allowed_roots: string[];
  /** Explicitly excluded roots; any denied ancestor overrides grants. */
  denied_roots: string[];
  /** Directory-level rules. Empty means unrestricted within the device's
   * launch-time ceiling; `allowed_roots`/`denied_roots` are mirrors. */
  filesystem_rules: FilesystemRootRule[];
  /** Explicit mode: restricted with zero grants denies all folders. */
  filesystem_mode: FilesystemMode;
  allow_destructive: boolean;
};

export type SynchronizedDevicePolicy = {
  device_id: string;
  owner_account_id: string;
  owner_principal_id: string;
  revision: number;
  updated_at_ms: number;
  updated_by: string;
  reason: string;
  emergency_lockdown: boolean;
  owner_policy: PrincipalPermissionSet;
  operator_policies: Record<string, PrincipalPermissionSet>;
};

export type DeviceSyncStatus = "applied" | "pending" | "failed" | "revoked" | "unmanaged";

export type DevicePolicyRecord = {
  policy: SynchronizedDevicePolicy;
  desiredRevision: number;
  appliedRevision: number | null;
  lastAckAtMs: number | null;
  lastAckError: string | null;
  status: Record<string, unknown> | null;
  capabilities: Record<string, unknown> | null;
};

export type PolicyAuditEvent = {
  id: string;
  timestampMs: number;
  timestampIso: string;
  accountId: string;
  actorPrincipalId: string;
  deviceId: string | null;
  action: string;
  reason: string;
  revision: number | null;
  deliveryStatus:
    | "pending_device_ack"
    | "confirmed_by_device"
    | "device_offline"
    | "delivery_failed"
    | "not_applicable";
  details: Record<string, unknown>;
};

export type PolicySnapshot = {
  snapshotId: string;
  deviceId: string;
  accountId: string;
  revision: number;
  createdAtMs: number;
  createdBy: string;
  reason: string;
  policy: SynchronizedDevicePolicy;
};

export type IdentityUsageRecord = {
  accountId: string;
  principalId: string;
  clientId: string;
  role: PrincipalRole | "unregistered";
  deviceId: string;
  capabilitiesUsed: string[];
  familiesUsed: ToolFamily[];
  authorizedCount: number;
  deniedCount: number;
  lastCapability: string;
  lastStatus: "allowed" | "denied";
  lastUsedAtMs: number;
};

export type OperatorIdentityMetadata = {
  accountId: string;
  principalId: string;
  displayName: string;
  updatedAtMs: number;
};

export type PolicyMutationInput = {
  profileId?: PermissionProfileId;
  universalPermissions?: boolean;
  allowedFamilies?: ToolFamily[];
  deniedFamilies?: ToolFamily[];
  grantFamilies?: ToolFamily[];
  revokeFamilies?: ToolFamily[];
  allowedCapabilities?: string[];
  deniedCapabilities?: string[];
  grantCapabilities?: string[];
  revokeCapabilities?: string[];
  allowedRoots?: string[];
  filesystemMode?: FilesystemMode;
  /** Replace the complete directory rule set. */
  filesystemRules?: FilesystemRootRule[];
  /** Add or replace individual directory rules (keyed by path). */
  upsertFilesystem?: FilesystemRootRule[];
  /** Remove directory rules by path. */
  removeFilesystem?: string[];
  allowDestructive?: boolean;
  emergencyLockdown?: boolean;
  reason?: string;
};

type PersistedPolicyState = {
  version: 1;
  records: DevicePolicyRecord[];
  snapshots: PolicySnapshot[];
  auditHistory: PolicyAuditEvent[];
  identityUsage: IdentityUsageRecord[];
  operators: OperatorIdentityMetadata[];
};

export function toolFamilyForCapability(capability: string): ToolFamily | null {
  const namespace = capability.split(".")[0] ?? capability;
  switch (namespace) {
    case "device":
    case "job":
    case "audit":
      return "device";
    case "filesystem":
    case "search":
    case "files":
      return "files";
    case "process":
      return "process";
    case "browser":
      return "browser";
    case "desktop":
      return "desktop";
    case "batch":
      return "batch";
    default:
      return null;
  }
}

export function createUniversalOwnerPermissionSet(
  principalId: string,
): PrincipalPermissionSet {
  return {
    principal_id: principalId,
    role: "owner",
    profile_id: "universal",
    universal_permissions: true,
    allowed_families: [...ALL_TOOL_FAMILIES],
    denied_families: [],
    allowed_capabilities: [],
    denied_capabilities: [],
    allowed_roots: [],
    denied_roots: [],
    filesystem_rules: [],
    filesystem_mode: "unrestricted",
    allow_destructive: true,
  };
}

export function createProfilePermissionSet(
  principalId: string,
  role: PrincipalRole,
  profileId: PermissionProfileId,
): PrincipalPermissionSet {
  switch (profileId) {
    case "universal":
      return {
        principal_id: principalId,
        role,
        profile_id: "universal",
        universal_permissions: true,
        allowed_families: [...ALL_TOOL_FAMILIES],
        denied_families: [],
        allowed_capabilities: [],
        denied_capabilities: [],
        allowed_roots: [],
        denied_roots: [],
        filesystem_rules: [],
        filesystem_mode: "unrestricted",
        allow_destructive: true,
      };
    case "standard":
      return {
        principal_id: principalId,
        role,
        profile_id: "standard",
        universal_permissions: false,
        allowed_families: ["batch", "browser", "device", "files", "process"],
        denied_families: ["desktop"],
        allowed_capabilities: [],
        denied_capabilities: ["process.terminate"],
        allowed_roots: [],
        denied_roots: [],
        filesystem_rules: [],
        filesystem_mode: "unrestricted",
        allow_destructive: false,
      };
    case "files_and_process":
      return {
        principal_id: principalId,
        role,
        profile_id: "files_and_process",
        universal_permissions: false,
        allowed_families: ["device", "files", "process"],
        denied_families: ["batch", "browser", "desktop"],
        allowed_capabilities: [],
        denied_capabilities: [],
        allowed_roots: [],
        denied_roots: [],
        filesystem_rules: [],
        filesystem_mode: "unrestricted",
        allow_destructive: false,
      };
    case "read_only":
      return {
        principal_id: principalId,
        role,
        profile_id: "read_only",
        universal_permissions: false,
        allowed_families: [],
        denied_families: ["batch", "process"],
        allowed_capabilities: [
          "device.status",
          "device.capabilities",
          "job.get",
          "job.list",
          "audit.read",
          "filesystem.read",
          "filesystem.read_many",
          "filesystem.list",
          "filesystem.info",
          "search.start",
          "search.read",
          "search.stop",
          "search.list",
          "browser.status",
          "browser.pages",
          "browser.snapshot",
          "browser.wait",
          "browser.downloads",
          "browser.diagnostics",
          "browser.checkpoint",
          "desktop.snapshot",
          "desktop.private_clipboard_get",
          "desktop.foreground_lease_get",
        ],
        denied_capabilities: [
          "job.create",
          "job.checkpoint",
          "job.acquire_lease",
          "job.release_lease",
          "filesystem.write",
          "filesystem.append",
          "filesystem.mkdir",
          "filesystem.move",
          "filesystem.patch",
          "browser.create_tab",
          "browser.navigate",
          "browser.close",
          "browser.act",
          "browser.upload",
          "desktop.act",
          "desktop.private_clipboard_set",
          "desktop.foreground_lease_acquire",
          "desktop.foreground_lease_release",
          "desktop.physical_pointer_move",
        ],
        allowed_roots: [],
        denied_roots: [],
        filesystem_rules: [],
        filesystem_mode: "unrestricted",
        allow_destructive: false,
      };
    case "lockdown":
      return {
        principal_id: principalId,
        role,
        profile_id: "lockdown",
        universal_permissions: false,
        allowed_families: [],
        denied_families: [...ALL_TOOL_FAMILIES],
        allowed_capabilities: [],
        denied_capabilities: [],
        allowed_roots: [],
        denied_roots: [],
        filesystem_rules: [],
        filesystem_mode: "unrestricted",
        allow_destructive: false,
      };
    case "custom":
      return {
        principal_id: principalId,
        role,
        profile_id: "custom",
        universal_permissions: false,
        allowed_families: ["device"],
        denied_families: [],
        allowed_capabilities: [],
        denied_capabilities: [],
        allowed_roots: [],
        denied_roots: [],
        filesystem_rules: [],
        filesystem_mode: "unrestricted",
        allow_destructive: false,
      };
  }
}

const FILESYSTEM_ACCESSES: ReadonlySet<string> = new Set([
  "read_only",
  "read_write",
  "denied",
]);

/**
 * Validates one owner-supplied filesystem rule path at the relay boundary.
 * The agent canonicalizes again on the device, so this is early feedback,
 * never the enforcement decision. Fails closed on traversal, alternate
 * data streams, wildcards and Windows device namespaces.
 */
export function validateFilesystemRulePath(raw: string): string {
  if (typeof raw !== "string") {
    throw new Error("filesystem rule path must be a string");
  }
  const value = raw.trim();
  if (!value || value.length > 1024 || value.includes("\0")) {
    throw new Error("filesystem rule path must be 1..1024 characters");
  }
  const upper = value.toUpperCase();
  if (
    upper.startsWith("\\\\.\\") ||
    upper.startsWith("\\\\?\\") ||
    upper.startsWith("\\\\DEVICE\\") ||
    upper.startsWith("\\DEVICE\\") ||
    upper.startsWith("GLOBALROOT")
  ) {
    throw new Error(
      `filesystem rule path '${raw}' uses a Windows device namespace and cannot be granted`,
    );
  }
  if (value.includes("*") || value.includes("?")) {
    throw new Error(`filesystem rule path '${raw}' must not contain wildcards`);
  }
  const segments = value.split(/[\\/]+/).filter((s) => s.length > 0);
  if (segments.some((s) => s === ".." || s === ".")) {
    throw new Error(
      `filesystem rule path '${raw}' must not contain traversal segments`,
    );
  }
  // Alternate data streams: a colon is only legal as a drive separator.
  const colonAt = value.indexOf(":");
  if (
    colonAt !== -1 &&
    !(colonAt === 1 && /^[A-Za-z]:/.test(value) && value.lastIndexOf(":") === 1)
  ) {
    throw new Error(
      `filesystem rule path '${raw}' must not contain alternate data streams`,
    );
  }
  const isWindowsDrive = /^[A-Za-z]:[\\/]/.test(value);
  const isUnc = /^\\\\[^\\/]+[\\/][^\\/]+/.test(value);
  const isPosix = value.startsWith("/");
  if (!isWindowsDrive && !isUnc && !isPosix) {
    throw new Error(
      `filesystem rule path '${raw}' must be an absolute drive, UNC or POSIX path`,
    );
  }
  // Strip trailing separators except at a root (C:\ or /).
  const rootLength = isWindowsDrive ? 3 : isPosix ? 1 : value.length;
  let end = value.length;
  while (end > rootLength && (value[end - 1] === "\\" || value[end - 1] === "/")) {
    end -= 1;
  }
  return value.slice(0, end);
}

export function validateFilesystemRule(rule: unknown): FilesystemRootRule {
  if (!rule || typeof rule !== "object" || Array.isArray(rule)) {
    throw new Error("filesystem rules must be objects with path and access");
  }
  const candidate = rule as Record<string, unknown>;
  if (!FILESYSTEM_ACCESSES.has(String(candidate.access))) {
    throw new Error(
      `filesystem rule access '${String(candidate.access)}' must be read_only, read_write or denied`,
    );
  }
  return {
    path: validateFilesystemRulePath(String(candidate.path ?? "")),
    access: candidate.access as FilesystemAccess,
  };
}

/** De-duplication key; Windows-style paths compare case-insensitively. */
export function filesystemPathKey(raw: string): string {
  const normalized = raw.replace(/\\/g, "/");
  return /^[A-Za-z]:/.test(normalized) || normalized.startsWith("//")
    ? normalized.toLowerCase()
    : normalized;
}

/** Merged directory rules: explicit rules win per path, legacy root lists
 * become read/write grants and denied rules. Sorted by path key so relay,
 * agent and snapshots agree byte-for-byte on ordering. */
export function mergedFilesystemRules(
  set: PrincipalPermissionSet,
): FilesystemRootRule[] {
  const byKey = new Map<string, FilesystemRootRule>();
  for (const root of set.allowed_roots ?? []) {
    byKey.set(filesystemPathKey(root), { path: root, access: "read_write" });
  }
  for (const root of set.denied_roots ?? []) {
    byKey.set(filesystemPathKey(root), { path: root, access: "denied" });
  }
  for (const rule of set.filesystem_rules ?? []) {
    byKey.set(filesystemPathKey(rule.path), rule);
  }
  return [...byKey.values()].sort((a, b) =>
    filesystemPathKey(a.path) < filesystemPathKey(b.path) ? -1 : 1,
  );
}

function normalizePermissionSet(
  set: PrincipalPermissionSet,
): PrincipalPermissionSet {
  set.allowed_roots ??= [];
  set.denied_roots ??= [];
  set.filesystem_rules ??= [];
  // Pre-mode policies: any stored grant already meant restricted.
  set.filesystem_mode ??=
    mergedFilesystemRules(set).length > 0 ? "restricted" : "unrestricted";
  return set;
}

/** True when a set's directory rules restrict any filesystem access. */
export function permissionSetFilesystemRestricted(
  set: PrincipalPermissionSet,
): boolean {
  return (
    set.filesystem_mode === "restricted" ||
    mergedFilesystemRules(set).length > 0
  );
}

export function evaluatePermissionSet(
  set: PrincipalPermissionSet,
  capability: string,
): {
  allowed: boolean;
  denialKind?: "explicit_deny" | "family_revoked" | "operation_not_granted";
} {
  if (set.denied_capabilities.includes(capability)) {
    return { allowed: false, denialKind: "explicit_deny" };
  }
  const family = toolFamilyForCapability(capability);
  if (family && set.denied_families.includes(family)) {
    return { allowed: false, denialKind: "explicit_deny" };
  }
  if (set.allowed_capabilities.includes(capability)) {
    return { allowed: true };
  }
  if (family && set.allowed_families.includes(family)) {
    return { allowed: true };
  }
  if (set.universal_permissions) {
    return { allowed: true };
  }
  if (set.role === "owner" && family && !set.allowed_families.includes(family)) {
    return { allowed: false, denialKind: "family_revoked" };
  }
  return { allowed: false, denialKind: "operation_not_granted" };
}

export const DEFAULT_MAX_AUDIT_HISTORY = 500;

export class PolicyStore {
  readonly #stateFile: string | null;
  readonly #registry: DeviceRegistry;
  readonly #maxAuditHistory: number;
  readonly #records = new Map<string, DevicePolicyRecord>();
  readonly #snapshots: PolicySnapshot[] = [];
  readonly #auditHistory: PolicyAuditEvent[] = [];
  readonly #identityUsage = new Map<string, IdentityUsageRecord>();
  readonly #operators = new Map<string, OperatorIdentityMetadata>();
  readonly #changeListeners = new Map<string, Set<() => void>>();
  #pushPolicyCallback:
    | ((deviceId: string, policy: SynchronizedDevicePolicy) => Promise<boolean>)
    | null = null;
  #isOnlineCallback: ((deviceId: string) => boolean) | null = null;
  // Display evidence is scoped to a live router connection, never restored from disk.
  #connectionEvidenceCallback: ((deviceId: string) => {
    status: Record<string, unknown> | null;
    capabilities: Record<string, unknown> | null;
    appliedRevision: number | null;
  } | null) | null = null;
  readonly #writer: SerializedJsonFileWriter | null;
  // One writer for the existing multi-principal authority store.
  // Control messages queue behind mutations, so a reconnect cannot
  // synchronize a revision before its storage operation completes.
  #stateTail: Promise<void> = Promise.resolve();
  #authorityPending = 0;
  #authorityBefore: PersistedPolicyState | null = null;

  isAuthorityChangePending(): boolean {
    return this.#authorityPending > 0;
  }

  #captureState(): PersistedPolicyState {
    return structuredClone({
      version: 1,
      records: [...this.#records.values()],
      snapshots: this.#snapshots,
      auditHistory: this.#auditHistory,
      identityUsage: [...this.#identityUsage.values()],
      operators: [...this.#operators.values()],
    });
  }

  #restoreState(before: PersistedPolicyState): void {
    const originalRecords = new Map(this.#records);
    this.#records.clear();
    for (const saved of before.records) {
      const record = originalRecords.get(saved.policy.device_id);
      if (record) Object.assign(record, saved);
      this.#records.set(saved.policy.device_id, record ?? saved);
    }
    this.#snapshots.splice(0, this.#snapshots.length, ...before.snapshots);
    this.#auditHistory.splice(0, this.#auditHistory.length, ...before.auditHistory);
    this.#identityUsage.clear();
    for (const usage of before.identityUsage) {
      this.#identityUsage.set(`${usage.accountId}::${usage.principalId}::${usage.deviceId}`, usage);
    }
    this.#operators.clear();
    for (const operator of before.operators) {
      this.#operators.set(`${operator.accountId}::${operator.principalId}`, operator);
    }
  }

  #stateWrite<T>(task: () => Promise<T>, authority = false): Promise<T> {
    if (authority) this.#authorityPending += 1;
    const run = this.#stateTail.then(async () => {
      const before = authority ? this.#captureState() : null;
      if (before) this.#authorityBefore = before;
      try {
        return await task();
      } catch (error) {
        // Only roll back a transaction that has not crossed its commit
        // point. A delivery failure cannot undo a committed revision.
        if (before && this.#authorityBefore === before) this.#restoreState(before);
        throw error;
      } finally {
        if (before) this.#authorityBefore = null;
      }
    });
    const finished = run.finally(() => {
      if (authority) this.#authorityPending -= 1;
    });
    this.#stateTail = finished.then(() => {}, () => {});
    return finished;
  }

  private constructor(options: {
    registry: DeviceRegistry;
    stateFile?: string;
    maxAuditHistory?: number;
    persistOps?: PersistFileOps;
  }) {
    this.#registry = options.registry;
    this.#stateFile = options.stateFile
      ? `${options.stateFile}.policy.json`
      : null;
    const maxAudit = options.maxAuditHistory ?? DEFAULT_MAX_AUDIT_HISTORY;
    if (!Number.isSafeInteger(maxAudit) || maxAudit < 1) {
      throw new Error("maxAuditHistory must be a positive integer");
    }
    this.#maxAuditHistory = maxAudit;
    this.#writer = this.#stateFile
      ? new SerializedJsonFileWriter(this.#stateFile, options.persistOps)
      : null;
  }

  static async open(options: {
    registry: DeviceRegistry;
    stateFile?: string;
    maxAuditHistory?: number;
    persistOps?: PersistFileOps;
  }): Promise<PolicyStore> {
    const store = new PolicyStore(options);
    await store.#load();
    return store;
  }

  subscribe(accountId: string, listener: () => void): () => void {
    let listeners = this.#changeListeners.get(accountId);
    if (!listeners) {
      listeners = new Set();
      this.#changeListeners.set(accountId, listeners);
    }
    listeners.add(listener);
    return () => {
      const current = this.#changeListeners.get(accountId);
      if (!current) return;
      current.delete(listener);
      if (current.size === 0) {
        this.#changeListeners.delete(accountId);
      }
    };
  }

  notifyChange(accountId: string): void {
    const listeners = this.#changeListeners.get(accountId);
    if (!listeners) return;
    for (const listener of [...listeners]) {
      try {
        listener();
      } catch {
        // Listener failures must never disrupt policy persistence or delivery
      }
    }
  }

  setSyncHooks(hooks: {
    pushPolicy: (
      deviceId: string,
      policy: SynchronizedDevicePolicy,
    ) => Promise<boolean>;
    isOnline: (deviceId: string) => boolean;
    connectionEvidence: (deviceId: string) => { status: Record<string, unknown> | null; capabilities: Record<string, unknown> | null; appliedRevision: number | null } | null;
  }): void {
    this.#pushPolicyCallback = hooks.pushPolicy;
    this.#isOnlineCallback = hooks.isOnline;
    this.#connectionEvidenceCallback = hooks.connectionEvidence;
  }

  async ensureDevicePolicy(
    binding: DeviceBinding,
    owner?: string | ClientIdentity,
  ): Promise<DevicePolicyRecord> {
    const existing = this.#records.get(binding.deviceId);
    if (!this.isAuthorityChangePending() && existing &&
        existing.policy.owner_account_id === binding.accountId) return existing;
    return this.#stateWrite(async () => {
      const current = this.#records.get(binding.deviceId);
      if (current && current.policy.owner_account_id === binding.accountId) return current;
      const record = this.#ensureDevicePolicy(binding, owner);
      await this.#persist();
      this.notifyChange(binding.accountId);
      return record;
    }, true);
  }

  #ensureDevicePolicy(
    binding: DeviceBinding,
    owner?: string | ClientIdentity,
  ): DevicePolicyRecord {
    const existing = this.#records.get(binding.deviceId);
    if (existing && existing.policy.owner_account_id === binding.accountId) {
      return existing;
    }

    let resolvedOwnerPrincipal: string;
    const canonicalOwner = `human:${binding.accountId}`;
    if (owner === undefined) {
      resolvedOwnerPrincipal = canonicalOwner;
    } else if (typeof owner === "string") {
      const candidate = owner.trim();
      if (
        !candidate ||
        hasNonOwnerPrincipalPrefix(candidate) ||
        candidate !== canonicalOwner
      ) {
        throw new Error(
          `cannot assign non-owner principal '${owner}' as device owner`,
        );
      }
      resolvedOwnerPrincipal = candidate;
    } else {
      if (
        owner.accountId !== binding.accountId ||
        !isAuthorizedOwnerIdentity(owner)
      ) {
        throw new Error(
          `identity '${owner.principalId}' is not authorized to own devices for account '${binding.accountId}'`,
        );
      }
      resolvedOwnerPrincipal = owner.principalId.trim();
    }
    const now = Date.now();
    const policy: SynchronizedDevicePolicy = {
      device_id: binding.deviceId,
      owner_account_id: binding.accountId,
      owner_principal_id: resolvedOwnerPrincipal,
      revision: 1,
      updated_at_ms: now,
      updated_by: resolvedOwnerPrincipal,
      reason: "Universal default permissions assigned to owner-paired device",
      emergency_lockdown: false,
      owner_policy: createUniversalOwnerPermissionSet(resolvedOwnerPrincipal),
      operator_policies: {},
    };

    const record: DevicePolicyRecord = {
      policy,
      desiredRevision: 1,
      appliedRevision: null,
      lastAckAtMs: null,
      lastAckError: null,
      status: null,
      capabilities: null,
    };

    this.#records.set(binding.deviceId, record);
    this.#saveSnapshot(record, resolvedOwnerPrincipal, policy.reason);
    this.#appendAudit({
      accountId: binding.accountId,
      actorPrincipalId: resolvedOwnerPrincipal,
      deviceId: binding.deviceId,
      action: "device_paired_universal",
      reason: policy.reason,
      revision: 1,
      deliveryStatus: this.#isDeviceOnline(binding.deviceId)
        ? "pending_device_ack"
        : "device_offline",
      details: {
        profileId: "universal",
        allowedFamilies: policy.owner_policy.allowed_families,
      },
    });
    return record;
  }

  getRecord(deviceId: string): DevicePolicyRecord | null {
    const binding = this.#registry.getDevice(deviceId);
    if (!binding || binding.revokedAt !== null) return null;
    const record = this.#authorityBefore
      ? this.#authorityBefore.records.find((entry) => entry.policy.device_id === deviceId)
      : this.#records.get(deviceId);
    if (!record || record.policy.owner_account_id !== binding.accountId) return null;
    return this.#authorityBefore ? structuredClone(record) : record;
  }

  async handleDeviceHello(input: {
    deviceId: string;
    accountId: string;
    appliedPolicyRevision: number | null;
    status?: Record<string, unknown> | null;
    capabilities?: Record<string, unknown> | null;
  }): Promise<SynchronizedDevicePolicy | null> {
    return this.#stateWrite(() => this.#handleDeviceHello(input), false);
  }

  async #handleDeviceHello(input: Parameters<PolicyStore["handleDeviceHello"]>[0]): Promise<SynchronizedDevicePolicy | null> {
    const binding = this.#registry.getDevice(input.deviceId);
    if (!binding || binding.accountId !== input.accountId || binding.revokedAt !== null) return null;
    const record = this.#records.get(binding.deviceId);
    if (!record || record.policy.owner_account_id !== binding.accountId) return null;
    if (input.status) {
      record.status = input.status;
    }
    if (input.capabilities) {
      record.capabilities = input.capabilities;
    }

    const reportedRevision =
      typeof input.appliedPolicyRevision === "number" &&
      Number.isFinite(input.appliedPolicyRevision) &&
      input.appliedPolicyRevision >= 1
        ? input.appliedPolicyRevision
        : null;

    if (reportedRevision !== null && reportedRevision > record.desiredRevision) {
      record.appliedRevision = reportedRevision;
      record.lastAckAtMs = null;
      record.lastAckError = `Device reported applied revision ${reportedRevision} ahead of relay desired revision ${record.desiredRevision}`;
      this.#appendAudit({
        accountId: input.accountId,
        actorPrincipalId: `device:${input.deviceId}`,
        deviceId: input.deviceId,
        action: "policy_revision_ahead",
        reason: record.lastAckError,
        revision: reportedRevision,
        deliveryStatus: "not_applicable",
        details: {
          desiredRevision: record.desiredRevision,
          reportedRevision,
        },
      });
      await this.#persist();
      this.notifyChange(input.accountId);
      return null;
    }

    const hadHistoricalAck = record.appliedRevision === reportedRevision &&
      record.lastAckAtMs !== null && record.lastAckError === null;
    record.appliedRevision = reportedRevision;
    if (!hadHistoricalAck) record.lastAckAtMs = null;
    record.lastAckError = null;

    await this.#persist();
    this.notifyChange(input.accountId);
    return structuredClone(record.policy);
  }

  async handlePolicyAck(input: {
    deviceId: string;
    accountId: string;
    revision: number;
    currentRevision?: number | null;
    applied: boolean;
    appliedAtMs?: number;
    status?: Record<string, unknown> | null;
    capabilities?: Record<string, unknown> | null;
    error?: string | null;
  }): Promise<void> {
    return this.#stateWrite(() => this.#handlePolicyAck(input), false);
  }

  async #handlePolicyAck(input: Parameters<PolicyStore["handlePolicyAck"]>[0]): Promise<void> {
    const record = this.getRecord(input.deviceId);
    if (!record || record.policy.owner_account_id !== input.accountId) {
      return;
    }
    // Mixed-version fail-closed: an agent that cannot enforce directory
    // rules must not confirm a policy that contains them. The ACK is
    // recorded as failed so routing and the dashboard never present the
    // revision as enforced.
    if (input.applied && input.revision === record.desiredRevision) {
      const restricted =
        permissionSetFilesystemRestricted(record.policy.owner_policy) ||
        Object.values(record.policy.operator_policies).some(
          permissionSetFilesystemRestricted,
        );
      const fsCap = (input.capabilities as Record<string, unknown> | null)
        ?.filesystem as Record<string, unknown> | undefined;
      if (restricted && fsCap?.supports_filesystem_rules !== true) {
        record.lastAckError =
          "device agent does not report filesystem-rule support; " +
          `filesystem policy revision ${input.revision} is not confirmed`;
        if (input.status) record.status = input.status;
        if (input.capabilities) record.capabilities = input.capabilities;
        this.#markAuditDelivery(input.deviceId, input.revision, "delivery_failed");
        await this.#persist();
        this.notifyChange(input.accountId);
        return;
      }
    }
    if (input.status) {
      record.status = input.status;
    }
    if (input.capabilities) {
      record.capabilities = input.capabilities;
    }
    if (input.applied) {
      if (input.revision > record.desiredRevision) {
        if (
          record.appliedRevision === null ||
          input.revision > record.appliedRevision
        ) {
          record.appliedRevision = input.revision;
        }
        record.lastAckError = `Device acknowledged unexpected future revision ${input.revision} ahead of desired revision ${record.desiredRevision}`;
      } else {
        if (
          record.appliedRevision === null ||
          input.revision >= record.appliedRevision
        ) {
          record.appliedRevision = input.revision;
        }
        if (input.revision === record.desiredRevision) {
          record.lastAckAtMs = input.appliedAtMs ?? Date.now();
          record.lastAckError = null;
        }
        this.#markAuditDelivery(
          input.deviceId,
          input.revision,
          "confirmed_by_device",
        );
      }
    } else {
      if (
        typeof input.currentRevision === "number" &&
        Number.isFinite(input.currentRevision)
      ) {
        record.appliedRevision =
          input.currentRevision >= 1 ? input.currentRevision : null;
      }
      if (
        input.revision >= record.desiredRevision ||
        (record.appliedRevision !== record.desiredRevision &&
          !record.lastAckError)
      ) {
        record.lastAckError = input.error ?? "Device rejected policy update";
      }
      this.#markAuditDelivery(
        input.deviceId,
        input.revision,
        "delivery_failed",
      );
    }
    await this.#persist();
    this.notifyChange(input.accountId);
  }

  async handleDeviceTelemetry(input: {
    deviceId: string;
    accountId: string;
    status?: Record<string, unknown> | null;
    capabilities?: Record<string, unknown> | null;
  }): Promise<void> {
    return this.#stateWrite(() => this.#handleDeviceTelemetry(input), false);
  }

  async #handleDeviceTelemetry(input: Parameters<PolicyStore["handleDeviceTelemetry"]>[0]): Promise<void> {
    const record = this.getRecord(input.deviceId);
    if (!record || record.policy.owner_account_id !== input.accountId) {
      return;
    }
    let changed = false;
    if (input.status) {
      record.status = input.status;
      changed = true;
    }
    if (input.capabilities) {
      record.capabilities = input.capabilities;
      changed = true;
    }
    if (!changed) return;
    await this.#persist();
    this.notifyChange(input.accountId);
  }

  async updateDevicePolicy(input: {
    accountId: string;
    actorPrincipalId: string;
    deviceId: string;
    mutation: PolicyMutationInput;
    actionName?: string;
  }): Promise<DevicePolicyRecord> {
    return this.#stateWrite(() => this.#updateDevicePolicy(input), true);
  }

  async #updateDevicePolicy(input: Parameters<PolicyStore["updateDevicePolicy"]>[0]): Promise<DevicePolicyRecord> {
    const binding = this.#registry.getDevice(input.deviceId);
    if (
      !binding ||
      binding.accountId !== input.accountId ||
      binding.revokedAt !== null
    ) {
      throw new Error("device is not authorized for this account");
    }
    const record = this.#records.get(binding.deviceId);
    if (!record || record.policy.owner_account_id !== binding.accountId) throw new Error("device policy is unassigned; explicit identity reconciliation is required");
    const nextRevision =
      Math.max(record.desiredRevision, record.appliedRevision ?? 0) + 1;
    const now = Date.now();
    const nextOwnerPolicy = applyMutationToPermissionSet(
      record.policy.owner_policy,
      input.mutation,
    );
    const reason =
      input.mutation.reason?.trim() ||
      `Updated permissions for ${input.deviceId} (revision ${nextRevision})`;

    const nextPolicy: SynchronizedDevicePolicy = {
      ...structuredClone(record.policy),
      revision: nextRevision,
      updated_at_ms: now,
      updated_by: input.actorPrincipalId,
      reason,
      emergency_lockdown:
        input.mutation.emergencyLockdown ?? record.policy.emergency_lockdown,
      owner_policy: nextOwnerPolicy,
    };

    record.policy = nextPolicy;
    record.desiredRevision = nextRevision;
    record.lastAckError = null;

    this.#saveSnapshot(record, input.actorPrincipalId, reason);
    const isOnline = this.#isDeviceOnline(input.deviceId);
    this.#appendAudit({
      accountId: input.accountId,
      actorPrincipalId: input.actorPrincipalId,
      deviceId: input.deviceId,
      action: input.actionName ?? "policy_updated",
      reason,
      revision: nextRevision,
      deliveryStatus: isOnline ? "pending_device_ack" : "device_offline",
      details: {
        profileId: nextOwnerPolicy.profile_id,
        universalPermissions: nextOwnerPolicy.universal_permissions,
        allowedFamilies: nextOwnerPolicy.allowed_families,
        deniedFamilies: nextOwnerPolicy.denied_families,
        allowedCapabilities: nextOwnerPolicy.allowed_capabilities,
        deniedCapabilities: nextOwnerPolicy.denied_capabilities,
        allowedRoots: nextOwnerPolicy.allowed_roots,
        deniedRoots: nextOwnerPolicy.denied_roots,
        filesystemRules: nextOwnerPolicy.filesystem_rules,
        emergencyLockdown: nextPolicy.emergency_lockdown,
      },
    });

    await this.#persist();
    this.notifyChange(input.accountId);
    await this.#pushToDeviceIfOnline(input.deviceId, nextPolicy);
    return structuredClone(record);
  }

  async applyGlobalPolicy(input: {
    accountId: string;
    actorPrincipalId: string;
    deviceIds?: string[];
    mutation: PolicyMutationInput;
    actionName?: string;
  }): Promise<DevicePolicyRecord[]> {
    const paired = this.#registry
      .listDevices(input.accountId)
      .filter((d) => d.revokedAt === null);
    const targetIds =
      input.deviceIds && input.deviceIds.length > 0
        ? new Set(input.deviceIds)
        : new Set(paired.filter((d) => this.#records.get(d.deviceId)?.policy.owner_account_id === d.accountId).map((d) => d.deviceId));
    for (const id of targetIds) {
      if (!paired.some((d) => d.deviceId === id && this.#records.get(id)?.policy.owner_account_id === d.accountId)) {
        throw new Error("device policy is unassigned or device is not authorized for this account");
      }
    }

    const updated: DevicePolicyRecord[] = [];
    for (const binding of paired) {
      if (!targetIds.has(binding.deviceId)) continue;
      const record = await this.updateDevicePolicy({
        accountId: input.accountId,
        actorPrincipalId: input.actorPrincipalId,
        deviceId: binding.deviceId,
        mutation: input.mutation,
        actionName: input.actionName ?? "global_policy_applied",
      });
      updated.push(record);
    }
    return updated;
  }

  async upsertOperatorPolicy(input: {
    accountId: string;
    actorPrincipalId: string;
    operatorPrincipalId: string;
    displayName?: string;
    deviceIds?: string[];
    mutation: PolicyMutationInput;
  }): Promise<DevicePolicyRecord[]> {
    return this.#stateWrite(() => this.#upsertOperatorPolicy(input), true);
  }

  async #upsertOperatorPolicy(input: Parameters<PolicyStore["upsertOperatorPolicy"]>[0]): Promise<DevicePolicyRecord[]> {
    const operatorId = input.operatorPrincipalId.trim();
    if (!operatorId) {
      throw new Error("principalId is required for operator policy");
    }
    const canonicalOwner = `human:${input.accountId}`;
    const paired = this.#registry
      .listDevices(input.accountId)
      .filter((d) => d.revokedAt === null);

    if (
      operatorId === canonicalOwner ||
      operatorId === input.actorPrincipalId ||
      paired.some((binding) => {
        const rec = this.#records.get(binding.deviceId);
        return (
          rec !== undefined &&
          (rec.policy.owner_principal_id === operatorId ||
            rec.policy.owner_policy.principal_id === operatorId)
        );
      })
    ) {
      throw new Error(
        `operator principalId '${operatorId}' cannot collide with an owner identity`,
      );
    }

    this.#operators.set(`${input.accountId}::${operatorId}`, {
      accountId: input.accountId,
      principalId: operatorId,
      displayName: input.displayName?.trim() || operatorId,
      updatedAtMs: Date.now(),
    });

    const targetIds =
      input.deviceIds && input.deviceIds.length > 0
        ? new Set(input.deviceIds)
        : new Set(paired.filter((d) => this.#records.get(d.deviceId)?.policy.owner_account_id === d.accountId).map((d) => d.deviceId));
    for (const id of targetIds) {
      if (!paired.some((d) => d.deviceId === id && this.#records.get(id)?.policy.owner_account_id === d.accountId)) {
        throw new Error("device policy is unassigned or device is not authorized for this account");
      }
    }

    const updated: DevicePolicyRecord[] = [];
    for (const binding of paired) {
      if (!targetIds.has(binding.deviceId)) continue;
      const record = this.#records.get(binding.deviceId);
      if (!record || record.policy.owner_account_id !== binding.accountId) throw new Error("device policy is unassigned; explicit identity reconciliation is required");
      const currentOp =
        record.policy.operator_policies[operatorId] ??
        createProfilePermissionSet(
          operatorId,
          "operator",
          input.mutation.profileId ?? "custom",
        );
      const nextOp = applyMutationToPermissionSet(currentOp, {
        ...input.mutation,
        universalPermissions: input.mutation.universalPermissions ?? false,
      });
      nextOp.role = "operator";
      nextOp.principal_id = operatorId;

      const nextRevision =
        Math.max(record.desiredRevision, record.appliedRevision ?? 0) + 1;
      const reason =
        input.mutation.reason?.trim() ||
        `Configured operator ${operatorId} on ${binding.deviceId}`;
      const nextPolicy: SynchronizedDevicePolicy = {
        ...structuredClone(record.policy),
        revision: nextRevision,
        updated_at_ms: Date.now(),
        updated_by: input.actorPrincipalId,
        reason,
        operator_policies: {
          ...structuredClone(record.policy.operator_policies),
          [operatorId]: nextOp,
        },
      };

      record.policy = nextPolicy;
      record.desiredRevision = nextRevision;
      record.lastAckError = null;
      this.#saveSnapshot(record, input.actorPrincipalId, reason);
      this.#appendAudit({
        accountId: input.accountId,
        actorPrincipalId: input.actorPrincipalId,
        deviceId: binding.deviceId,
        action: "operator_updated",
        reason,
        revision: nextRevision,
        deliveryStatus: this.#isDeviceOnline(binding.deviceId)
          ? "pending_device_ack"
          : "device_offline",
        details: {
          operatorPrincipalId: operatorId,
          allowedFamilies: nextOp.allowed_families,
          deniedFamilies: nextOp.denied_families,
          allowedCapabilities: nextOp.allowed_capabilities,
          deniedCapabilities: nextOp.denied_capabilities,
        },
      });
      updated.push(record);
    }

    await this.#persist();
    this.notifyChange(input.accountId);
    for (const record of updated) {
      await this.#pushToDeviceIfOnline(record.policy.device_id, record.policy);
    }
    return updated.map((record) => structuredClone(record));
  }

  async removeOperatorPolicy(input: {
    accountId: string;
    actorPrincipalId: string;
    operatorPrincipalId: string;
    reason?: string;
  }): Promise<DevicePolicyRecord[]> {
    return this.#stateWrite(() => this.#removeOperatorPolicy(input), true);
  }

  async #removeOperatorPolicy(input: Parameters<PolicyStore["removeOperatorPolicy"]>[0]): Promise<DevicePolicyRecord[]> {
    const operatorId = input.operatorPrincipalId.trim();
    this.#operators.delete(`${input.accountId}::${operatorId}`);
    const paired = this.#registry
      .listDevices(input.accountId)
      .filter((d) => d.revokedAt === null);

    let modifiedAnyDevice = false;
    const updated: DevicePolicyRecord[] = [];
    for (const binding of paired) {
      const record = this.#records.get(binding.deviceId);
      if (!record || record.policy.owner_account_id !== binding.accountId || !(operatorId in record.policy.operator_policies)) continue;
      modifiedAnyDevice = true;
      const nextOperators = structuredClone(record.policy.operator_policies);
      delete nextOperators[operatorId];
      const nextRevision =
        Math.max(record.desiredRevision, record.appliedRevision ?? 0) + 1;
      const reason =
        input.reason?.trim() ||
        `Removed operator ${operatorId} from ${binding.deviceId}`;
      const nextPolicy: SynchronizedDevicePolicy = {
        ...structuredClone(record.policy),
        revision: nextRevision,
        updated_at_ms: Date.now(),
        updated_by: input.actorPrincipalId,
        reason,
        operator_policies: nextOperators,
      };
      record.policy = nextPolicy;
      record.desiredRevision = nextRevision;
      record.lastAckError = null;
      this.#saveSnapshot(record, input.actorPrincipalId, reason);
      this.#appendAudit({
        accountId: input.accountId,
        actorPrincipalId: input.actorPrincipalId,
        deviceId: binding.deviceId,
        action: "operator_removed",
        reason,
        revision: nextRevision,
        deliveryStatus: this.#isDeviceOnline(binding.deviceId)
          ? "pending_device_ack"
          : "device_offline",
        details: { operatorPrincipalId: operatorId },
      });
      updated.push(record);
    }
    if (!modifiedAnyDevice) {
      this.#appendAudit({
        accountId: input.accountId,
        actorPrincipalId: input.actorPrincipalId,
        deviceId: null,
        action: "operator_removed",
        reason: input.reason?.trim() || `Removed operator ${operatorId}`,
        revision: null,
        deliveryStatus: "not_applicable",
        details: { operatorPrincipalId: operatorId },
      });
    }
    await this.#persist();
    this.notifyChange(input.accountId);
    for (const record of updated) {
      await this.#pushToDeviceIfOnline(record.policy.device_id, record.policy);
    }
    return updated.map((record) => structuredClone(record));
  }

  async rollbackDevicePolicy(input: {
    accountId: string;
    actorPrincipalId: string;
    deviceId: string;
    targetRevision: number;
    reason?: string;
  }): Promise<DevicePolicyRecord> {
    return this.#stateWrite(() => this.#rollbackDevicePolicy(input), true);
  }

  async #rollbackDevicePolicy(input: Parameters<PolicyStore["rollbackDevicePolicy"]>[0]): Promise<DevicePolicyRecord> {
    const binding = this.#registry.getDevice(input.deviceId);
    if (
      !binding ||
      binding.accountId !== input.accountId ||
      binding.revokedAt !== null
    ) {
      throw new Error("device is not authorized for this account");
    }
    const snapshot = this.#snapshots.find(
      (s) =>
        s.accountId === input.accountId &&
        s.deviceId === input.deviceId &&
        s.revision === input.targetRevision,
    );
    if (!snapshot) {
      throw new Error(
        `no recoverable snapshot found for device ${input.deviceId} at revision ${input.targetRevision}`,
      );
    }

    const record = this.#records.get(binding.deviceId);
    if (!record || record.policy.owner_account_id !== binding.accountId) throw new Error("device policy is unassigned; explicit identity reconciliation is required");
    const nextRevision =
      Math.max(record.desiredRevision, record.appliedRevision ?? 0) + 1;
    const reason =
      input.reason?.trim() ||
      `Rolled back ${input.deviceId} to snapshot revision ${input.targetRevision}`;

    const restoredPolicy: SynchronizedDevicePolicy = {
      ...structuredClone(snapshot.policy),
      revision: nextRevision,
      updated_at_ms: Date.now(),
      updated_by: input.actorPrincipalId,
      reason,
    };

    record.policy = restoredPolicy;
    record.desiredRevision = nextRevision;
    record.lastAckError = null;

    this.#saveSnapshot(record, input.actorPrincipalId, reason);
    this.#appendAudit({
      accountId: input.accountId,
      actorPrincipalId: input.actorPrincipalId,
      deviceId: input.deviceId,
      action: "policy_rollback",
      reason,
      revision: nextRevision,
      deliveryStatus: this.#isDeviceOnline(input.deviceId)
        ? "pending_device_ack"
        : "device_offline",
      details: {
        restoredFromRevision: input.targetRevision,
        newRevision: nextRevision,
      },
    });
    await this.#persist();
    this.notifyChange(input.accountId);
    await this.#pushToDeviceIfOnline(input.deviceId, restoredPolicy);
    return structuredClone(record);
  }

  evaluateAndRecordInvocation(input: {
    identity: ClientIdentity;
    deviceId: string;
    capability: string;
  }): {
    allowed: boolean;
    denialKind?: string;
    message?: string;
    recoveryHint?: string;
  } {
    if (this.isAuthorityChangePending()) {
      return { allowed: false, denialKind: "policy_sync_pending",
        message: "device policy sync pending while authority is being saved" };
    }
    const record = this.getRecord(input.deviceId);
    if (!record) {
      return { allowed: false, denialKind: "device_not_authorized",
        message: "device policy is missing" };
    }

    const policy = record.policy;
    const principalId = input.identity.principalId;
    const canonicalOwner = `human:${policy.owner_account_id}`;
    const hasOperatorEntry = Object.prototype.hasOwnProperty.call(
      policy.operator_policies,
      principalId,
    );
    const operatorEntry = hasOperatorEntry
      ? policy.operator_policies[principalId]
      : undefined;

    let permissionSet: PrincipalPermissionSet | null = null;
    if (operatorEntry) {
      if (
        operatorEntry.role === "operator" &&
        operatorEntry.principal_id === principalId &&
        principalId !== policy.owner_principal_id &&
        principalId !== canonicalOwner
      ) {
        permissionSet = operatorEntry;
      }
    } else if (
      input.identity.accountId === policy.owner_account_id &&
      isAuthorizedOwnerIdentity(input.identity, policy.owner_principal_id) &&
      policy.owner_policy.role === "owner" &&
      !hasNonOwnerPrincipalPrefix(policy.owner_principal_id) &&
      (principalId === policy.owner_principal_id ||
        principalId === policy.owner_policy.principal_id ||
        principalId === canonicalOwner)
    ) {
      permissionSet = policy.owner_policy;
    }

    const role: PrincipalRole | "unregistered" = permissionSet
      ? permissionSet.role
      : "unregistered";

    if (policy.emergency_lockdown) {
      this.#recordUsage(
        input.identity,
        role,
        input.deviceId,
        input.capability,
        "denied",
      );
      this.#appendAudit({
        accountId: input.identity.accountId,
        actorPrincipalId: principalId,
        deviceId: input.deviceId,
        action: "authorization_denied",
        reason: `Capability '${input.capability}' blocked by Emergency Access Revocation`,
        revision: record.appliedRevision ?? record.desiredRevision,
        deliveryStatus: "not_applicable",
        details: {
          capability: input.capability,
          denial_kind: "emergency_lockdown",
        },
      });
      this.notifyChange(input.identity.accountId);
      return {
        allowed: false,
        denialKind: "emergency_lockdown",
        message: `Emergency access lockdown is active on device '${input.deviceId}'`,
        recoveryHint:
          "Lift the emergency access lockdown in the Tetherplane Control Portal.",
      };
    }

    if (!permissionSet) {
      this.#recordUsage(
        input.identity,
        "unregistered",
        input.deviceId,
        input.capability,
        "denied",
      );
      this.#appendAudit({
        accountId: input.identity.accountId,
        actorPrincipalId: principalId,
        deviceId: input.deviceId,
        action: "authorization_denied",
        reason: `Unpaired or unauthorized identity '${principalId}' denied '${input.capability}'`,
        revision: record.appliedRevision ?? record.desiredRevision,
        deliveryStatus: "not_applicable",
        details: {
          capability: input.capability,
          denial_kind: "unpaired_or_unauthorized_identity",
        },
      });
      this.notifyChange(input.identity.accountId);
      return {
        allowed: false,
        denialKind: "unpaired_or_unauthorized_identity",
        message: `Identity '${principalId}' is not authorized on device '${input.deviceId}'`,
        recoveryHint:
          "Authorize this operator identity in the Tetherplane Control Portal.",
      };
    }

    const evaluation = evaluatePermissionSet(permissionSet, input.capability);
    if (!evaluation.allowed) {
      this.#recordUsage(
        input.identity,
        permissionSet.role,
        input.deviceId,
        input.capability,
        "denied",
      );
      const family = toolFamilyForCapability(input.capability);
      this.#appendAudit({
        accountId: input.identity.accountId,
        actorPrincipalId: principalId,
        deviceId: input.deviceId,
        action: "authorization_denied",
        reason: `Principal '${principalId}' denied '${input.capability}' (${evaluation.denialKind})`,
        revision: record.appliedRevision ?? record.desiredRevision,
        deliveryStatus: "not_applicable",
        details: {
          capability: input.capability,
          tool_family: family,
          denial_kind: evaluation.denialKind,
        },
      });
      this.notifyChange(input.identity.accountId);
      return {
        allowed: false,
        denialKind: evaluation.denialKind ?? "operation_not_granted",
        message: `Capability '${input.capability}' is not granted for '${principalId}' (${evaluation.denialKind})`,
        recoveryHint: family
          ? `Grant the '${family}' tool family or '${input.capability}' in the Tetherplane Control Portal.`
          : `Grant '${input.capability}' in the Tetherplane Control Portal.`,
      };
    }

    // Filesystem-family operations additionally require a device that
    // reports filesystem-rule support whenever the resolved principal is
    // directory-restricted; an incapable agent must fail closed here,
    // not merely in the dashboard.
    const isFilesystemCapability =
      input.capability.startsWith("filesystem.") ||
      input.capability.startsWith("search.") ||
      input.capability === "browser.upload";
    if (
      isFilesystemCapability &&
      permissionSetFilesystemRestricted(permissionSet)
    ) {
      const fsCap = (record.capabilities as Record<string, unknown> | null)
        ?.filesystem as Record<string, unknown> | undefined;
      if (fsCap?.supports_filesystem_rules !== true) {
        this.#recordUsage(
          input.identity,
          permissionSet.role,
          input.deviceId,
          input.capability,
          "denied",
        );
        this.#appendAudit({
          accountId: input.identity.accountId,
          actorPrincipalId: principalId,
          deviceId: input.deviceId,
          action: "authorization_denied",
          reason: `Capability '${input.capability}' requires a filesystem-capable agent on '${input.deviceId}'`,
          revision: record.appliedRevision ?? record.desiredRevision,
          deliveryStatus: "not_applicable",
          details: {
            capability: input.capability,
            denial_kind: "filesystem_rules_unsupported",
          },
        });
        this.notifyChange(input.identity.accountId);
        return {
          allowed: false,
          denialKind: "filesystem_rules_unsupported",
          message: `Device '${input.deviceId}' does not report filesystem-rule support`,
          recoveryHint:
            "Update the device agent before relying on directory rules, or remove the directory restrictions in the Tetherplane Control Portal.",
        };
      }
    }

    this.#recordUsage(
      input.identity,
      permissionSet.role,
      input.deviceId,
      input.capability,
      "allowed",
    );
    this.notifyChange(input.identity.accountId);
    return { allowed: true };
  }

  async buildPortalOverview(
    accountId: string,
    ownerPrincipalId?: string,
  ): Promise<Record<string, unknown>> {
    // The registry is the authoritative inventory: every bound device is
    // listed, including offline, unacknowledged and revoked ones, so no
    // operationally reachable device can hide from the owner dashboard.
    const bindings = this.#registry.listDevices(accountId);

    const devices = [];
    for (const binding of bindings) {
      if (binding.revokedAt !== null) {
        devices.push(this.formatDeviceOverview(binding, null));
        continue;
      }
      const record = this.getRecord(binding.deviceId);
      devices.push(this.formatDeviceOverview(binding, record?.policy.owner_account_id === binding.accountId ? record : null));
    }

    const operators = [...this.#operators.values()].filter(
      (op) => op.accountId === accountId,
    );
    const identityUsage = [...this.#identityUsage.values()]
      .filter((u) => u.accountId === accountId)
      .sort((a, b) => b.lastUsedAtMs - a.lastUsedAtMs);
    const auditHistory = this.#auditHistory
      .filter((a) => a.accountId === accountId)
      .slice(-100)
      .reverse();
    const snapshots = this.#snapshots
      .filter((s) => s.accountId === accountId)
      .reverse();

    return {
      accountId,
      ownerPrincipalId: ownerPrincipalId ?? `human:${accountId}`,
      toolFamilies: ALL_TOOL_FAMILIES,
      canonicalOperationsByFamily: CANONICAL_OPERATIONS_BY_FAMILY,
      profiles: [
        {
          id: "universal",
          name: "Universal Access (Default)",
          description:
            "Full access across all six MCP tool families (device, files, process, browser, desktop, batch), auto-approving destructive file replacements and AI-owned process termination while blocking human-origin process termination and protecting unshared human tabs/windows.",
        },
        {
          id: "standard",
          name: "Standard Automation",
          description:
            "Device, files, process, browser, and batch enabled; desktop and destructive process termination restricted.",
        },
        {
          id: "files_and_process",
          name: "Files & Process Only",
          description:
            "Filesystem, search, process, and device operations only; browser, desktop, and batch disabled.",
        },
        {
          id: "read_only",
          name: "Read & Inspect Only",
          description:
            "Non-mutating inspection across device, filesystem read/search, browser snapshot, and desktop snapshot.",
        },
        {
          id: "lockdown",
          name: "Zero Access (Revoked)",
          description: "All six MCP tool families revoked on the target device.",
        },
      ],
      devices,
      operators,
      identityUsage,
      auditHistory,
      snapshots,
    };
  }

  formatDeviceOverview(
    binding: DeviceBinding,
    record: DevicePolicyRecord | null,
  ): Record<string, unknown> {
    // Revoked credentials stay visible so a disappeared device is never
    // mistaken for a healthy one. No policy record is created or shown.
    if (binding.revokedAt !== null || record === null) {
      const revoked = binding.revokedAt !== null;
      const online = !revoked && this.#isDeviceOnline(binding.deviceId);
      return {
        deviceId: binding.deviceId,
        accountId: binding.accountId,
        pairedAt: binding.pairedAt,
        revokedAt: binding.revokedAt,
        online,
        agentHealth: revoked ? "revoked" : "unmanaged",
        syncStatus: revoked ? "revoked" : "unmanaged",
        confirmedByDevice: false,
        desiredRevision: null,
        appliedRevision: null,
        lastAckAtMs: null,
        lastAckError: null,
        lastAuthenticatedAtMs: this.#registry.lastAuthenticatedAt(binding.deviceId),
        emergencyLockdown: false,
        status: null,
        capabilities: null,
        unavailableCapabilities: [],
        familySummaries: [],
        filesystemAccess: {
          supported: false,
          requested: [],
          effective: [],
          launchCeiling: [],
          availableDrives: [],
          requiresLocalExpansion: [],
          unrestrictedWithinCeiling: false,
          processFilesystemIsolation: false,
          syncState: "revoked",
          desiredRevision: null,
          appliedRevision: null,
        },
        policy: null,
      };
    }
    const online = this.#isDeviceOnline(binding.deviceId);
    const evidence = online ? this.#connectionEvidenceCallback?.(binding.deviceId) ?? null : null;
    const currentCapabilities = evidence?.capabilities ?? null;
    const confirmedByDevice =
      !this.isAuthorityChangePending() &&
      record.appliedRevision !== null &&
      record.appliedRevision === record.desiredRevision &&
      record.lastAckAtMs !== null &&
      record.lastAckError === null &&
      (!online || evidence?.appliedRevision === record.desiredRevision);
    const syncStatus: DeviceSyncStatus = record.lastAckError
      ? "failed"
      : confirmedByDevice
        ? "applied"
        : "pending";

    const isRecord = (value: unknown): value is Record<string, unknown> =>
      Boolean(value && typeof value === "object" && !Array.isArray(value));
    // Architecture B S3 reports readiness per namespace instead of a
    // boolean per tool family. Treat it as evidence, never as a grant.
    // The freshness window is the Architecture B 30-second contract;
    // allow at most five seconds of forward clock skew.
    const readinessNow = Date.now();
    const hasReadiness = (entry: Record<string, unknown>): boolean =>
      Object.prototype.hasOwnProperty.call(entry, "state");
    const readinessProblem = (entry: Record<string, unknown>): string | null => {
      const state = entry.state;
      const observedAt = entry.observed_at;
      if (typeof state !== "string" ||
          !["ready", "degraded", "disconnected", "unauthorized", "recovering"].includes(state)) {
        return "Invalid readiness state; waiting for valid device evidence";
      }
      if (observedAt === undefined) {
        return "Missing readiness timestamp; waiting for device evidence";
      }
      if (typeof observedAt !== "number" || !Number.isSafeInteger(observedAt)) {
        return "Invalid readiness timestamp; waiting for valid device evidence";
      }
      if (observedAt > readinessNow + 5_000) {
        return "Readiness timestamp is ahead of the relay clock by more than 5 seconds; check time synchronization";
      }
      if (observedAt < readinessNow - 30_000) {
        return "Readiness observation expired (older than 30 seconds); waiting for fresh device evidence";
      }
      return null;
    };
    const readinessState = (entry: Record<string, unknown>): string | null => {
      if (!hasReadiness(entry)) return null;
      return readinessProblem(entry) === null ? String(entry.state) : "unknown";
    };
    const providerAvailability = (entry: Record<string, unknown>): boolean | null => {
      // Explicit negative legacy evidence still wins. A new observation
      // cannot be promoted by legacy positive flags if it is not ready.
      if (entry.available === false || entry.provider_available === false ||
          (typeof entry.status === "string" && entry.status !== "ready")) return false;
      const state = readinessState(entry);
      if (state !== null) return state === "unknown" ? null : state === "ready";
      if (entry.available === true || entry.provider_available === true || entry.status === "ready") return true;
      return null;
    };
    const rawProviders: Record<string, unknown>[] = Array.isArray(currentCapabilities?.providers)
      ? currentCapabilities.providers.filter(isRecord).map((entry): Record<string, unknown> => {
          if (!hasReadiness(entry)) return entry;
          const namespace = typeof entry.namespace === "string" ? entry.namespace : "";
          const family = ALL_TOOL_FAMILIES.find((candidate) =>
            CANONICAL_OPERATIONS_BY_FAMILY[candidate].some((op) => op.startsWith(namespace + ".")));
          return { ...entry, tool_family: family };
        })
      : [];

    const unavailableCapabilities = rawProviders
      .filter((p) => providerAvailability(p) === false ||
        (hasReadiness(p) && providerAvailability(p) === null))
      .map((p) => {
        const state = readinessState(p);
        return {
          name: String(p.namespace ?? p.name ?? p.tool_family ?? "unknown"),
          toolFamily: String(p.tool_family ?? p.namespace ?? "device"),
          status: state !== null && state !== "ready"
            ? state
            : typeof p.status === "string" && p.status !== "ready"
              ? p.status
              : "unavailable",
          reason: state === "unknown"
            ? readinessProblem(p) ?? "Readiness evidence unverified"
            : typeof p.reason === "string"
              ? p.reason
              : typeof p.unavailable_reason === "string"
                ? p.unavailable_reason
                : "Provider reported unavailable",
        };
      });

    const rawToolFamilies = currentCapabilities?.tool_families;
    const familySummaries = ALL_TOOL_FAMILIES.map((family) => {
      const canonicalOps = CANONICAL_OPERATIONS_BY_FAMILY[family] ?? [];
      let reportedFamily: Record<string, unknown> | undefined;
      if (Array.isArray(rawToolFamilies)) {
        reportedFamily = rawToolFamilies.filter(isRecord).find((f) => f.family === family);
      } else if (rawToolFamilies && typeof rawToolFamilies === "object") {
        const candidate = (rawToolFamilies as Record<string, unknown>)[family];
        if (isRecord(candidate)) {
          reportedFamily = candidate;
        }
      }

      const matchingProviders = rawProviders.filter(
        (p) => p.tool_family === family,
      );
      const familyAvailability = reportedFamily ? providerAvailability(reportedFamily) : null;
      const readyProviders = matchingProviders.filter((p) => providerAvailability(p) === true);
      const allProvidersUnavailable = matchingProviders.length > 0 &&
        matchingProviders.every((p) => providerAvailability(p) === false);
      const explicitlyUnavailable = familyAvailability === false || allProvidersUnavailable;
      const availabilityReported = !explicitlyUnavailable && (familyAvailability === true || readyProviders.length > 0);
      const namespaceOf = (provider: Record<string, unknown>): string =>
        typeof provider.namespace === "string" ? provider.namespace : typeof provider.name === "string" ? provider.name : "";
      const canonical = new Set(canonicalOps);
      const operationList = (value: unknown, namespace = ""): string[] | null => {
        if (!Array.isArray(value) || value.some((op) => typeof op !== "string")) return null;
        const names = (value as string[]).map((op) => namespace && !op.startsWith(namespace + ".") ? namespace + "." + op : op);
        return [...new Set(names.filter((op) => canonical.has(op)))];
      };
      const familyOperations = operationList(reportedFamily?.available_operations);
      const providerOperations = readyProviders.map((p) => {
        const namespace = namespaceOf(p);
        const legacy = operationList(p.available_operations, namespace);
        if (!hasReadiness(p)) return legacy;
        // S3's operation inventory is already locally filtered. An
        // absent/malformed inventory must not inherit a broader list.
        const observed = operationList(p.operations, namespace) ?? [];
        return legacy === null ? observed : observed.filter((op) => legacy.includes(op));
      });
      const hasOperationEvidence = familyOperations !== null || providerOperations.some((ops) => ops !== null);
      const unknownReadiness = matchingProviders.some((p) =>
        hasReadiness(p) && providerAvailability(p) === null);
      const unavailableNamespaces = matchingProviders
        .filter((p) => providerAvailability(p) === false ||
          (hasReadiness(p) && providerAvailability(p) !== true))
        .map(namespaceOf).filter(Boolean);
      const availableOperations = availabilityReported && hasOperationEvidence
        ? [...new Set(familyOperations ?? providerOperations.flatMap((ops) => ops ?? []))]
            .filter((op) => !unavailableNamespaces.some((ns) => op.startsWith(ns + ".")))
            // A provider's explicit operation list must also support its own namespace.
            .filter((op) => readyProviders.every((p, i) => {
              const ns = namespaceOf(p);
              const ops = providerOperations[i];
              return !ns || !op.startsWith(ns + ".") || ops == null || ops.includes(op);
            }))
        : [];
      const providerState = !online ? "offline"
        : explicitlyUnavailable ? "unavailable"
        : !availabilityReported || !hasOperationEvidence ? "unknown"
        : availableOperations.length === 0 ? (unknownReadiness ? "unknown" : "unavailable") : "available";
      const providerAvailable = providerState === "available";
      const unavailableReason = providerState === "unknown"
        ? "Current connection has not reported usable capability evidence"
        : providerState === "unavailable"
          ? (typeof reportedFamily?.unavailable_reason === "string"
            ? reportedFamily.unavailable_reason
            : unavailableCapabilities.find((u) => u.toolFamily === family)?.reason ?? "No canonical operations reported available")
          : null;

      const policyGrantedOperations = canonicalOps.filter(
        (op) =>
          !record.policy.emergency_lockdown &&
          evaluatePermissionSet(record.policy.owner_policy, op).allowed,
      );

      const grantedOperations = availableOperations.filter(
        (op) =>
          !record.policy.emergency_lockdown &&
          evaluatePermissionSet(record.policy.owner_policy, op).allowed,
      );

      const deniedOperations = canonicalOps.filter(
        (op) =>
          record.policy.emergency_lockdown ||
          !evaluatePermissionSet(record.policy.owner_policy, op).allowed,
      );

      // Agent-reported restrictions can only reduce the relay's configured access.
      // Missing optional grant lists do not override a current policy ACK and an
      // explicitly reported availability list (older protocol-compatible agents).
      const familyReportedGrants = operationList(reportedFamily?.granted_operations);
      const familyReportedDenies = operationList(reportedFamily?.denied_operations) ?? [];
      const activeOperations = online && confirmedByDevice && providerAvailable
        ? grantedOperations.filter((op) => {
            if (familyReportedGrants !== null && !familyReportedGrants.includes(op)) return false;
            if (familyReportedDenies.includes(op)) return false;
            return readyProviders.every((p) => {
              const ns = namespaceOf(p);
              if (!ns || !op.startsWith(ns + ".")) return true;
              const grants = operationList(p.granted_operations, ns);
              const denies = operationList(p.denied_operations, ns) ?? [];
              return (grants === null || grants.includes(op)) && !denies.includes(op);
            });
          })
        : [];
      const fullyLive = canonicalOps.length > 0 && canonicalOps.every((op) => activeOperations.includes(op));

      const familyGranted =
        !record.policy.emergency_lockdown &&
        !record.policy.owner_policy.denied_families.includes(family) &&
        (record.policy.owner_policy.universal_permissions ||
          record.policy.owner_policy.allowed_families.includes(family));

      return {
        family,
        granted: familyGranted,
        providerAvailable,
        providerState,
        unavailableReason,
        availableOperations,
        policyGrantedOperations,
        grantedOperations,
        deniedOperations,
        activeOperations,
        canonicalOperationCount: canonicalOps.length,
        fullyLive,
      };
    });

    return {
      deviceId: binding.deviceId,
      accountId: binding.accountId,
      pairedAt: binding.pairedAt,
      revokedAt: binding.revokedAt,
      online,
      lastAuthenticatedAtMs: this.#registry.lastAuthenticatedAt(binding.deviceId),
      agentHealth: !online ? "offline"
        : unavailableCapabilities.some((p) => p.status !== "unknown") || familySummaries.some((f) => f.providerState === "unavailable")
          ? "degraded"
          : unavailableCapabilities.some((p) => p.status === "unknown") || familySummaries.some((f) => f.providerState === "unknown")
            ? "unknown"
            : "healthy",
      syncStatus,
      confirmedByDevice,
      desiredRevision: record.desiredRevision,
      appliedRevision: record.appliedRevision,
      lastAckAtMs: record.lastAckAtMs,
      lastAckError: record.lastAckError,
      emergencyLockdown: record.policy.emergency_lockdown,
      status: evidence?.status ?? null,
      capabilities: currentCapabilities,
      unavailableCapabilities,
      familySummaries,
      filesystemAccess: buildFilesystemAccessOverview({
        ownerPolicy: record.policy.owner_policy,
        capabilities: currentCapabilities,
        online,
        confirmedByDevice,
        syncStatus,
        desiredRevision: record.desiredRevision,
        appliedRevision: record.appliedRevision,
      }),
      policy: record.policy,
    };
  }

  listAuditEvents(accountId: string): PolicyAuditEvent[] {
    return this.#auditHistory
      .filter((a) => a.accountId === accountId)
      .slice(-100)
      .reverse();
  }

  async flush(): Promise<void> {
    await this.#stateTail;
    await this.#writer?.flush();
  }

  #isDeviceOnline(deviceId: string): boolean {
    return this.#isOnlineCallback ? this.#isOnlineCallback(deviceId) : false;
  }

  async #pushToDeviceIfOnline(
    deviceId: string,
    policy: SynchronizedDevicePolicy,
  ): Promise<void> {
    if (!this.#pushPolicyCallback) return;
    // The desired revision is already committed. Transport failures are
    // pending delivery, not a reason to undo persisted owner authority.
    try {
      await this.#pushPolicyCallback(deviceId, policy);
    } catch {
      // Reconnect synchronizes the stored desired revision.
    }
  }

  #saveSnapshot(
    record: DevicePolicyRecord,
    createdBy: string,
    reason: string,
  ): void {
    const existingIndex = this.#snapshots.findIndex(
      (s) =>
        s.deviceId === record.policy.device_id &&
        s.revision === record.desiredRevision,
    );
    const snapshot: PolicySnapshot = {
      snapshotId: randomUUID(),
      deviceId: record.policy.device_id,
      accountId: record.policy.owner_account_id,
      revision: record.desiredRevision,
      createdAtMs: Date.now(),
      createdBy,
      reason,
      policy: structuredClone(record.policy),
    };
    if (existingIndex >= 0) {
      this.#snapshots[existingIndex] = snapshot;
    } else {
      this.#snapshots.push(snapshot);
    }
    const retained = retainSnapshotsForPersistence(this.#snapshots);
    if (retained.length !== this.#snapshots.length) {
      this.#snapshots.splice(0, this.#snapshots.length, ...retained);
    }
  }

  #appendAudit(input: {
    accountId: string;
    actorPrincipalId: string;
    deviceId: string | null;
    action: string;
    reason: string;
    revision: number | null;
    deliveryStatus: PolicyAuditEvent["deliveryStatus"];
    details: Record<string, unknown>;
  }): void {
    const now = Date.now();
    this.#auditHistory.push({
      id: randomUUID(),
      timestampMs: now,
      timestampIso: new Date(now).toISOString(),
      accountId: input.accountId,
      actorPrincipalId: input.actorPrincipalId,
      deviceId: input.deviceId,
      action: input.action,
      reason: input.reason,
      revision: input.revision,
      deliveryStatus: input.deliveryStatus,
      details: input.details,
    });
    if (this.#auditHistory.length > this.#maxAuditHistory) {
      this.#auditHistory.splice(
        0,
        this.#auditHistory.length - this.#maxAuditHistory,
      );
    }
  }

  #markAuditDelivery(
    deviceId: string,
    revision: number,
    status: PolicyAuditEvent["deliveryStatus"],
  ): void {
    for (const event of this.#auditHistory) {
      if (event.deviceId !== deviceId || event.revision === null) continue;
      if (event.revision === revision) {
        event.deliveryStatus = status;
      } else if (
        status === "confirmed_by_device" &&
        event.revision < revision &&
        (event.deliveryStatus === "pending_device_ack" ||
          event.deliveryStatus === "device_offline")
      ) {
        event.deliveryStatus = "confirmed_by_device";
      }
    }
  }

  #recordUsage(
    identity: ClientIdentity,
    role: PrincipalRole | "unregistered",
    deviceId: string,
    capability: string,
    status: "allowed" | "denied",
  ): void {
    const key = `${identity.accountId}::${identity.principalId}::${deviceId}`;
    const family = toolFamilyForCapability(capability);
    const existing = this.#identityUsage.get(key);
    const now = Date.now();
    if (!existing) {
      this.#identityUsage.set(key, {
        accountId: identity.accountId,
        principalId: identity.principalId,
        clientId: identity.clientId,
        role,
        deviceId,
        capabilitiesUsed: [capability],
        familiesUsed: family ? [family] : [],
        authorizedCount: status === "allowed" ? 1 : 0,
        deniedCount: status === "denied" ? 1 : 0,
        lastCapability: capability,
        lastStatus: status,
        lastUsedAtMs: now,
      });
      return;
    }
    if (!existing.capabilitiesUsed.includes(capability)) {
      existing.capabilitiesUsed.push(capability);
    }
    if (family && !existing.familiesUsed.includes(family)) {
      existing.familiesUsed.push(family);
    }
    if (status === "allowed") {
      existing.authorizedCount += 1;
    } else {
      existing.deniedCount += 1;
    }
    existing.role = role;
    existing.lastCapability = capability;
    existing.lastStatus = status;
    existing.lastUsedAtMs = now;
  }

  async #load(): Promise<void> {
    if (!this.#stateFile) return;
    let content: string;
    try {
      content = await readFile(this.#stateFile, "utf8");
    } catch (error) {
      if (
        typeof error === "object" &&
        error !== null &&
        "code" in error &&
        (error as { code?: unknown }).code === "ENOENT"
      ) {
        return;
      }
      throw error;
    }
    const parsed = JSON.parse(content) as Partial<PersistedPolicyState>;
    if (parsed.version !== 1) return;
    for (const record of parsed.records ?? []) {
      // Pre-feature state files carry no directory-rule fields; default
      // them so enforcement and the dashboard never read undefined.
      normalizePermissionSet(record.policy.owner_policy);
      for (const op of Object.values(record.policy.operator_policies ?? {})) {
        normalizePermissionSet(op);
      }
      this.#records.set(record.policy.device_id, record);
    }
    for (const snap of parsed.snapshots ?? []) {
      normalizePermissionSet(snap.policy.owner_policy);
      for (const op of Object.values(snap.policy.operator_policies ?? {})) {
        normalizePermissionSet(op);
      }
      this.#snapshots.push(snap);
    }
    for (const event of (parsed.auditHistory ?? []).slice(-this.#maxAuditHistory)) {
      this.#auditHistory.push(event);
    }
    for (const usage of parsed.identityUsage ?? []) {
      this.#identityUsage.set(
        `${usage.accountId}::${usage.principalId}::${usage.deviceId}`,
        usage,
      );
    }
    for (const op of parsed.operators ?? []) {
      this.#operators.set(`${op.accountId}::${op.principalId}`, op);
    }
  }

  async #persist(): Promise<void> {
    if (this.#writer) {
      const state: PersistedPolicyState = {
        version: 1,
        records: [...this.#records.values()],
        snapshots: retainSnapshotsForPersistence(this.#snapshots),
        auditHistory: this.#auditHistory.slice(-this.#maxAuditHistory),
        identityUsage: [...this.#identityUsage.values()],
        operators: [...this.#operators.values()],
      };
      // Capture this exact revision, not a later mutable closure.
      const content = JSON.stringify(state, null, 2) + "\n";
      await this.#writer.write(() => content);
    }
    // Only a completed save (or an explicitly in-memory lab store)
    // publishes the new authority. ENOENT is a real failure.
    this.#authorityBefore = null;
  }
}

const MAX_RECENT_SNAPSHOTS_PER_DEVICE = 120;

function retainSnapshotsForPersistence(
  snapshots: readonly PolicySnapshot[],
): PolicySnapshot[] {
  const byDevice = new Map<string, PolicySnapshot[]>();
  const baselineByDevice = new Map<string, PolicySnapshot>();
  for (const snap of snapshots) {
    if (snap.revision === 1 && !baselineByDevice.has(snap.deviceId)) {
      baselineByDevice.set(snap.deviceId, snap);
    }
    let list = byDevice.get(snap.deviceId);
    if (!list) {
      list = [];
      byDevice.set(snap.deviceId, list);
    }
    list.push(snap);
  }
  const keep = new Set<PolicySnapshot>(baselineByDevice.values());
  for (const list of byDevice.values()) {
    for (const recent of list.slice(-MAX_RECENT_SNAPSHOTS_PER_DEVICE)) {
      keep.add(recent);
    }
  }
  return snapshots.filter((snap) => keep.has(snap));
}

export type FilesystemRuleStatus =
  | "effective"
  | "pending_ack"
  | "requested_offline"
  | "outside_local_ceiling"
  | "denied_effective"
  | "unsupported_agent";

/**
 * Dashboard filesystem state. `requested` is the owner's desired rules in
 * the relay (desired revision); a rule becomes `effective` only when the
 * device has acknowledged that revision AND reported the root inside its
 * effective set. Grants beyond the device-reported launch ceiling are
 * `outside_local_ceiling`: stored and visible, but not effective until the
 * owner widens the ceiling locally on the device.
 */
export function buildFilesystemAccessOverview(input: {
  ownerPolicy: PrincipalPermissionSet;
  capabilities: Record<string, unknown> | null;
  online: boolean;
  confirmedByDevice: boolean;
  syncStatus: DeviceSyncStatus;
  desiredRevision: number;
  appliedRevision: number | null;
}): Record<string, unknown> {
  const requested = mergedFilesystemRules(input.ownerPolicy);
  const deviceFs = (input.capabilities?.filesystem ?? null) as
    | Record<string, unknown>
    | null;
  const stringList = (value: unknown): string[] =>
    Array.isArray(value)
      ? value.filter((v): v is string => typeof v === "string")
      : [];
  const supported = deviceFs?.supports_filesystem_rules === true;
  const launchCeiling = stringList(deviceFs?.launch_roots);
  const availableDrives = stringList(deviceFs?.available_drives);
  const deviceEffective = stringList(deviceFs?.effective_roots);
  const deviceReadOnly = stringList(deviceFs?.read_only_roots);
  const deviceDenied = stringList(deviceFs?.denied_roots);
  const requiresLocalExpansion = stringList(
    deviceFs?.requires_local_expansion,
  );
  const keySet = (list: string[]) =>
    new Set(list.map((p) => filesystemPathKey(p)));
  const effectiveKeys = keySet(deviceEffective);
  const readOnlyKeys = keySet(deviceReadOnly);
  const deniedKeys = keySet(deviceDenied);
  const expansionKeys = keySet(requiresLocalExpansion);
  // Enforcement may only be claimed from current evidence: the device
  // observation must belong to the desired (acknowledged) revision and
  // agree on access mode. Stale or mode-mismatched evidence is pending,
  // never effective. Live-connection evidence is the generation binding.
  const evidenceRevision =
    typeof deviceFs?.policy_revision === "number"
      ? deviceFs.policy_revision
      : null;
  const evidenceCurrent =
    supported && evidenceRevision === input.desiredRevision;
  const mode: FilesystemMode =
    input.ownerPolicy.filesystem_mode ??
    (requested.some((r) => r.access !== "denied")
      ? "restricted"
      : "unrestricted");
  // The device must affirmatively report the same filesystem mode.
  // Unknown or mismatched mode is unverified, never effective.
  const reportedMode =
    deviceFs?.filesystem_mode === "restricted" ||
    deviceFs?.filesystem_mode === "unrestricted"
      ? (deviceFs.filesystem_mode as FilesystemMode)
      : null;
  const modeMatches = reportedMode === mode;
  const evidenceState = !supported
    ? "unsupported"
    : evidenceRevision !== input.desiredRevision
      ? "stale"
      : !modeMatches
        ? "mode_mismatch"
        : "current";

  const withStatus = requested.map((rule) => {
    const key = filesystemPathKey(rule.path);
    // Contradictory evidence (same path both granted and blocked) can
    // never establish a grant; it is unverified by definition.
    const contradictory =
      rule.access !== "denied" && deniedKeys.has(key);
    let status: FilesystemRuleStatus;
    if (evidenceCurrent && expansionKeys.has(key)) {
      status = "outside_local_ceiling";
    } else if (!supported) {
      status = "unsupported_agent";
    } else if (!input.online) {
      status = "requested_offline";
    } else if (
      !input.confirmedByDevice ||
      !evidenceCurrent ||
      !modeMatches ||
      contradictory
    ) {
      status = "pending_ack";
    } else if (rule.access === "denied") {
      // An acknowledged exclusion is effective enforcement too; a path
      // simultaneously reported granted contradicts it.
      status =
        deniedKeys.has(key) && !effectiveKeys.has(key) && !readOnlyKeys.has(key)
          ? "effective"
          : "pending_ack";
    } else if (rule.access === "read_only") {
      // Read-only protection requires affirmative read-only evidence;
      // appearing in effective_roots alone proves nothing about mode.
      status = readOnlyKeys.has(key) ? "effective" : "pending_ack";
    } else {
      status =
        effectiveKeys.has(key) && !readOnlyKeys.has(key)
          ? "effective"
          : "pending_ack";
    }
    return { path: rule.path, access: rule.access, status };
  });

  const claimEffective =
    evidenceCurrent && modeMatches && input.confirmedByDevice;
  return {
    supported,
    filesystemMode: mode,
    reportedFilesystemMode: reportedMode,
    evidenceState,
    evidenceRevision,
    requested: withStatus,
    effective: claimEffective ? deviceEffective : [],
    effectiveDenied: claimEffective ? deviceDenied : [],
    launchCeiling,
    availableDrives,
    requiresLocalExpansion: evidenceCurrent ? requiresLocalExpansion : [],
    unrestrictedWithinCeiling: mode === "unrestricted",
    // Filesystem rules scope RPCs only; same-user processes are not
    // contained. Surfaced verbatim so the dashboard cannot overclaim.
    processFilesystemIsolation: false,
    syncState: input.syncStatus,
    desiredRevision: input.desiredRevision,
    appliedRevision: input.appliedRevision,
  };
}

function applyMutationToPermissionSet(
  current: PrincipalPermissionSet,
  mutation: PolicyMutationInput,
): PrincipalPermissionSet {
  let base: PrincipalPermissionSet = mutation.profileId
    ? createProfilePermissionSet(
        current.principal_id,
        current.role,
        mutation.profileId,
      )
    : structuredClone(current);

  if (typeof mutation.universalPermissions === "boolean") {
    base.universal_permissions = mutation.universalPermissions;
  }

  const allowedFamilies = new Set<ToolFamily>(
    mutation.allowedFamilies ?? base.allowed_families,
  );
  const deniedFamilies = new Set<ToolFamily>(
    mutation.deniedFamilies ?? base.denied_families,
  );

  for (const fam of mutation.grantFamilies ?? []) {
    allowedFamilies.add(fam);
    deniedFamilies.delete(fam);
  }
  for (const fam of mutation.revokeFamilies ?? []) {
    allowedFamilies.delete(fam);
    deniedFamilies.add(fam);
  }

  if (mutation.allowedCapabilities) {
    assertCanonicalCapabilities(mutation.allowedCapabilities, "allowedCapabilities");
  }
  if (mutation.deniedCapabilities) {
    assertCanonicalCapabilities(mutation.deniedCapabilities, "deniedCapabilities");
  }
  if (mutation.grantCapabilities) {
    assertCanonicalCapabilities(mutation.grantCapabilities, "grantCapabilities");
  }
  if (mutation.revokeCapabilities) {
    assertCanonicalCapabilities(mutation.revokeCapabilities, "revokeCapabilities");
  }

  const allowedCapabilities = new Set<string>(
    mutation.allowedCapabilities ?? base.allowed_capabilities,
  );
  const deniedCapabilities = new Set<string>(
    mutation.deniedCapabilities ?? base.denied_capabilities,
  );

  for (const cap of mutation.grantCapabilities ?? []) {
    allowedCapabilities.add(cap);
    deniedCapabilities.delete(cap);
  }
  for (const cap of mutation.revokeCapabilities ?? []) {
    allowedCapabilities.delete(cap);
    deniedCapabilities.add(cap);
  }

  base.allowed_families = [...allowedFamilies].sort();
  base.denied_families = [...deniedFamilies].sort();
  base.allowed_capabilities = [...allowedCapabilities].sort();
  base.denied_capabilities = [...deniedCapabilities].sort();

  // Filesystem Access Manager: directory rules are the authoritative
  // shape; allowed_roots/denied_roots stay as mirrors for older agents.
  // Mode is explicit: setting rules restricts; removing rules never
  // widens; only filesystemMode:"unrestricted" reopens the boundary.
  let rules = mergedFilesystemRules(base);
  let fsMode: FilesystemMode =
    mutation.filesystemMode ?? base.filesystem_mode ?? "unrestricted";
  if (mutation.allowedRoots) {
    // Legacy contract (pre-feature baseline): allowedRoots REPLACES the
    // read/write grant set. Read-only and denied rules for other paths
    // are retained; a listed path replaces any rule for that same path.
    const listed = mutation.allowedRoots.map(validateFilesystemRulePath);
    const listedKeys = new Set(listed.map(filesystemPathKey));
    rules = rules.filter(
      (r) =>
        r.access !== "read_write" && !listedKeys.has(filesystemPathKey(r.path)),
    );
    for (const validated of listed) {
      rules.push({ path: validated, access: "read_write" });
    }
    if (!mutation.filesystemMode) fsMode = "restricted";
  }
  if (mutation.filesystemRules) {
    const validated = mutation.filesystemRules.map(validateFilesystemRule);
    const byKey = new Map<string, FilesystemRootRule>();
    for (const rule of validated) byKey.set(filesystemPathKey(rule.path), rule);
    rules = [...byKey.values()];
    if (!mutation.filesystemMode) fsMode = "restricted";
  }
  if (mutation.upsertFilesystem) {
    const byKey = new Map(rules.map((r) => [filesystemPathKey(r.path), r]));
    for (const raw of mutation.upsertFilesystem) {
      const rule = validateFilesystemRule(raw);
      byKey.set(filesystemPathKey(rule.path), rule);
    }
    rules = [...byKey.values()];
    if (!mutation.filesystemMode && mutation.upsertFilesystem.length > 0) {
      fsMode = "restricted";
    }
  }
  if (mutation.removeFilesystem) {
    const removeKeys = new Set(
      mutation.removeFilesystem.map((p) => filesystemPathKey(p.trim())),
    );
    rules = rules.filter((r) => !removeKeys.has(filesystemPathKey(r.path)));
    // fsMode deliberately unchanged: revoking the last grant leaves a
    // restricted empty allowlist (deny all), never unrestricted access.
  }
  // A tool-family profile switch must not silently wipe directory grants;
  // only an explicit filesystem mutation changes rules.
  if (
    mutation.profileId &&
    mutation.filesystemRules === undefined &&
    mutation.upsertFilesystem === undefined &&
    mutation.removeFilesystem === undefined &&
    mutation.allowedRoots === undefined &&
    mutation.filesystemMode === undefined
  ) {
    rules = mergedFilesystemRules(current);
    fsMode = current.filesystem_mode ?? fsMode;
  }
  rules.sort((a, b) =>
    filesystemPathKey(a.path) < filesystemPathKey(b.path) ? -1 : 1,
  );
  base.filesystem_rules = rules;
  base.filesystem_mode = fsMode;
  base.allowed_roots = rules
    .filter((r) => r.access === "read_write")
    .map((r) => r.path);
  base.denied_roots = rules
    .filter((r) => r.access === "denied")
    .map((r) => r.path);
  if (typeof mutation.allowDestructive === "boolean") {
    base.allow_destructive = mutation.allowDestructive;
  }
  if (!mutation.profileId) {
    const isFullUniversal =
      base.universal_permissions &&
      base.denied_families.length === 0 &&
      base.denied_capabilities.length === 0 &&
      base.allowed_families.length === ALL_TOOL_FAMILIES.length;
    base.profile_id = isFullUniversal ? "universal" : "custom";
  }

  return base;
}
