import { randomUUID } from "node:crypto";
import { performance } from "node:perf_hooks";

import type {
  InvocationEnvelope,
  ResultEnvelope,
} from "@tetherplane/protocol";

import type { ClientIdentity } from "../auth/static-auth.ts";
import type { DeviceRegistry } from "../devices/registry.ts";
import type {
  PolicyStore,
  SynchronizedDevicePolicy,
} from "../policy/policy-store.ts";

export type RelayToDeviceMessage = {
  type: "invoke";
  routeId: string;
  invocation: InvocationEnvelope;
};

export type RelayPolicySyncMessage = {
  type: "policy_sync";
  policy: SynchronizedDevicePolicy;
};

export type DeviceToRelayMessage =
  | {
      type: "result";
      routeId: string;
      result: ResultEnvelope;
    }
  | {
      type: "device_hello";
      deviceId: string;
      appliedPolicyRevision: number | null;
      heartbeatVersion?: number;
      status?: Record<string, unknown> | null;
      capabilities?: Record<string, unknown> | null;
    }
  | {
      type: "policy_ack";
      deviceId: string;
      revision: number;
      currentRevision?: number | null;
      applied: boolean;
      appliedAtMs?: number;
      status?: Record<string, unknown> | null;
      capabilities?: Record<string, unknown> | null;
      error?: string | null;
    }
  | {
      type: "device_telemetry";
      deviceId: string;
      status?: Record<string, unknown> | null;
      capabilities?: Record<string, unknown> | null;
    };

export type DeviceConnectionHandle = {
  receive(message: DeviceToRelayMessage): void;
  disconnect(): void;
};

type ActiveConnection = {
  accountId: string;
  deviceId: string;
  generation: string;
  send(message: RelayToDeviceMessage): Promise<void>;
  controlQueue: Promise<void>;
  controlDepth: number;
  retire: () => void;
  syncAware: boolean;
  syncEpoch: number;
  syncSendSequence: number;
  sentPolicyRevision: number | null;
  policyAckTimer: NodeJS.Timeout | null;
  lastPolicyAckSequence: number;
  pendingPolicyReports: number;
  syncRecordFailures: number;
  evidence: { status: Record<string, unknown> | null; capabilities: Record<string, unknown> | null; appliedRevision: number | null };
};

// Bound recovery within one authenticated generation; never authorize from a failed write.
const MAX_SYNC_RECORD_FAILURES = 3;
// Pending authority work may delay an ACK, but never beyond this extra grace.
const MAX_POLICY_ACK_GRACE_MS = 5_000;

type PendingRoute = {
  deviceId: string;
  generation: string;
  requestId: string;
  resolve(result: ResultEnvelope): void;
  timer: NodeJS.Timeout;
};

export class DeviceRouter {
  readonly #registry: DeviceRegistry;
  readonly #policyStore: PolicyStore | null;
  readonly #enforcePolicy: boolean;
  readonly #timeoutMs: number;
  readonly #policyAckTimeoutMs: number;
  readonly #maxPendingRoutesPerDevice: number;
  readonly #maxPendingRoutes: number;
  readonly #maxControlReportsPerDevice: number;
  readonly #maxControlReports: number;
  readonly #connections = new Map<string, ActiveConnection>();
  readonly #pending = new Map<string, PendingRoute>();
  readonly #inFlightControl = new Set<Promise<void>>();

  constructor(options: {
    registry: DeviceRegistry;
    policyStore?: PolicyStore;
    enforcePolicy?: boolean;
    timeoutMs?: number;
    policyAckTimeoutMs?: number;
    maxPendingRoutesPerDevice?: number;
    maxPendingRoutes?: number;
    maxControlReportsPerDevice?: number;
    maxControlReports?: number;
  }) {
    this.#registry = options.registry;
    this.#policyStore = options.policyStore ?? null;
    this.#enforcePolicy = options.enforcePolicy ?? true;
    this.#timeoutMs = options.timeoutMs ?? 30_000;
    this.#policyAckTimeoutMs = options.policyAckTimeoutMs ?? this.#timeoutMs;
    if (!Number.isSafeInteger(this.#policyAckTimeoutMs) ||
        this.#policyAckTimeoutMs < 1 || this.#policyAckTimeoutMs > 2_147_483_647) {
      throw new RangeError("policy ACK timeout must be a positive timer-safe integer");
    }
    this.#maxPendingRoutesPerDevice = positiveBound(options.maxPendingRoutesPerDevice ?? 32);
    this.#maxPendingRoutes = positiveBound(options.maxPendingRoutes ?? 256);
    this.#maxControlReportsPerDevice = positiveBound(options.maxControlReportsPerDevice ?? 32);
    this.#maxControlReports = positiveBound(options.maxControlReports ?? 256);

    if (this.#policyStore) {
      this.#policyStore.setSyncHooks({
        pushPolicy: (deviceId, policy) =>
          this.pushPolicy(deviceId, policy),
        isOnline: (deviceId) => this.isOnline(deviceId),
        connectionEvidence: (deviceId) => {
          const connection = this.#connections.get(deviceId);
          if (!connection) return null;
          return connection.pendingPolicyReports > 0
            ? { ...connection.evidence, appliedRevision: null }
            : connection.evidence;
        },
      });
    }
  }

  connectDevice(input: {
    accountId: string;
    deviceId: string;
    send(message: RelayToDeviceMessage): Promise<void>;
    retire?: () => void;
  }): DeviceConnectionHandle {
    const binding = this.#registry.getDevice(input.deviceId);
    if (
      !binding ||
      binding.accountId !== input.accountId ||
      binding.revokedAt !== null
    ) {
      throw new Error("device connection is not authorized");
    }

    const previous = this.#connections.get(input.deviceId);
    if (previous) this.#disconnect(previous);
    const connection: ActiveConnection = {
      accountId: input.accountId,
      deviceId: input.deviceId,
      generation: randomUUID(),
      send: input.send,
      controlQueue: Promise.resolve(),
      controlDepth: 0,
      retire: input.retire ?? (() => {}),
      syncAware: false,
      syncEpoch: 0,
      syncSendSequence: 0,
      sentPolicyRevision: null,
      policyAckTimer: null,
      lastPolicyAckSequence: 0,
      pendingPolicyReports: 0,
      syncRecordFailures: 0,
      evidence: { status: null, capabilities: null, appliedRevision: null },
    };
    this.#connections.set(input.deviceId, connection);
    this.#policyStore?.notifyChange(input.accountId);

    return {
      receive: (message) => {
        if (!this.#isCurrent(connection)) return;
        this.#receive(connection, message);
      },
      disconnect: () => {
        if (!this.#isCurrent(connection)) return;
        this.#disconnect(connection);
      },
    };
  }

  disconnectDevice(deviceId: string): void {
    const connection = this.#connections.get(deviceId);
    if (connection) this.#disconnect(connection);
  }

  isOnline(deviceId: string): boolean {
    return this.#connections.has(deviceId);
  }

  async pushPolicy(
    deviceId: string,
    policy: SynchronizedDevicePolicy,
  ): Promise<boolean> {
    if (!this.#enforcePolicy) return false;
    const connection = this.#connections.get(deviceId);
    if (!connection) return false;
    // A connection that never announced sync support must never receive
    // policy_sync: pre-sync agents disconnect on unknown inbound frames.
    if (!connection.syncAware) return false;
    const desired = this.#policyStore?.getRecord(deviceId);
    if (!desired || desired.desiredRevision !== policy.revision ||
        policy.device_id !== deviceId || policy.owner_account_id !== connection.accountId) return false;
    const epoch = connection.syncEpoch;
    // A newer send supersedes the previous ACK deadline.
    this.#clearPolicyAckTimer(connection);
    const sequence = ++connection.syncSendSequence;
    connection.sentPolicyRevision = policy.revision;
    connection.evidence.appliedRevision = null;
    this.#policyStore?.notifyChange(connection.accountId);
    let delivered = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
      const syncMsg: RelayPolicySyncMessage = { type: "policy_sync", policy };
      // A silent transport cannot hold the serialized authority writer forever.
      const deadline = new Promise<boolean>((resolve) => {
        timer = setTimeout(() => resolve(false), Math.min(this.#timeoutMs, 5_000));
      });
      const sent = await Promise.race([
        connection.send(syncMsg as unknown as RelayToDeviceMessage).then(() => true, () => false),
        deadline,
      ]);
      delivered = sent && this.#isCurrent(connection) &&
        connection.syncEpoch === epoch && connection.syncSendSequence === sequence;
      if (delivered && connection.lastPolicyAckSequence < sequence) {
        this.#schedulePolicyAckTimeout(connection, epoch, sequence, policy.revision);
      }
      return delivered;
    } catch {
      return false;
    } finally {
      if (timer !== undefined) clearTimeout(timer);
      if (!delivered && this.#isCurrent(connection) &&
          connection.syncEpoch === epoch && connection.syncSendSequence === sequence) {
        this.#clearPolicyAckTimer(connection);
        connection.sentPolicyRevision = null;
        connection.evidence.appliedRevision = null;
        this.#policyStore?.notifyChange(connection.accountId);
      }
    }
  }

  async call(
    identity: ClientIdentity,
    invocation: InvocationEnvelope,
  ): Promise<ResultEnvelope> {
    const resolved = this.#resolveConnection(
      identity.accountId,
      invocation.device_id,
    );
    if ("error" in resolved) {
      return errorResult(
        invocation.request_id,
        resolved.error.code,
        resolved.error.message,
      );
    }
    const connection = resolved.connection;

    if (this.#policyStore && this.#enforcePolicy) {
      if (this.#policyStore.isAuthorityChangePending()) {
        return errorResult(invocation.request_id, "timeout",
          "device policy sync pending while authority is being saved");
      }
      const capabilities = batchCapabilities(invocation.capability, invocation.arguments);
      if (capabilities === null) {
        return errorResult(invocation.request_id, "invalid_arguments",
          "batch capability inventory is malformed or exceeds verification bounds");
      }
      // Authorize every child before forwarding the batch. The local
      // broker still evaluates each operation at execution time.
      for (const capability of capabilities) {
        const evaluation = this.#policyStore.evaluateAndRecordInvocation({
          identity,
          deviceId: connection.deviceId,
          capability,
        });
        if (!evaluation.allowed) {
          return errorResult(
            invocation.request_id,
            "permission_denied",
            evaluation.message ?? "capability is not permitted",
            evaluation.recoveryHint ?? null,
            evaluation.denialKind ? { denial_kind: evaluation.denialKind } : {},
          );
        }
      }
      const record = this.#policyStore.getRecord(connection.deviceId);
      if (!record) {
        return errorResult(invocation.request_id, "permission_denied", "device policy is missing");
      }
      // No acknowledgement bypass: operational routing always requires a
      // current-generation device acknowledgement. Only explicitly defined
      // safe discovery operations may flow while sync is unverified.
      if ((connection.pendingPolicyReports > 0 ||
          record.lastAckError !== null ||
          record.appliedRevision !== record.desiredRevision ||
          connection.evidence.appliedRevision !== record.desiredRevision) &&
          !isUnackedSafeInvocation(capabilities)) {
        return errorResult(invocation.request_id, "timeout",
          "device policy sync pending; wait for current-generation acknowledgement",
          "Inspect owner dashboard synchronization before resubmitting.");
      }
    }

    // Refuse excess work before cloning, sending, or allocating timers.
    // Bounds are independent of the agent's own ordered execution queue.
    let devicePending = 0;
    for (const pending of this.#pending.values()) {
      if (pending.deviceId === connection.deviceId &&
          pending.generation === connection.generation) devicePending++;
    }
    if (this.#pending.size >= this.#maxPendingRoutes ||
        devicePending >= this.#maxPendingRoutesPerDevice) {
      return errorResult(invocation.request_id, "resource_conflict",
        "relay pending route capacity exceeded", null, {dispatched: false});
    }

    const routedInvocation: InvocationEnvelope = {
      ...structuredClone(invocation),
      device_id: connection.deviceId,
      principal_id: identity.principalId,
      actor: {
        id: identity.clientId,
        kind: "ai_client",
      },
    };
    const routeId = randomUUID();
    const message: RelayToDeviceMessage = {
      type: "invoke",
      routeId,
      invocation: routedInvocation,
    };

    return new Promise<ResultEnvelope>((resolve) => {
      const timer = setTimeout(() => {
        const pending = this.#pending.get(routeId);
        if (!pending) return;
        this.#pending.delete(routeId);
        resolve(
          errorResult(
            pending.requestId,
            "timeout",
            "relay route timed out waiting for the device",
          ),
        );
      }, this.#timeoutMs);

      this.#pending.set(routeId, {
        deviceId: connection.deviceId,
        generation: connection.generation,
        requestId: invocation.request_id,
        resolve,
        timer,
      });

      void connection.send(message).catch(() => {
        const pending = this.#pending.get(routeId);
        if (!pending) return;
        clearTimeout(pending.timer);
        this.#pending.delete(routeId);
        resolve(
          errorResult(
            invocation.request_id,
            "disconnected",
            "device connection closed before request delivery",
          ),
        );
      });
    });
  }

  async drainControl(): Promise<void> {
    while (this.#inFlightControl.size > 0) {
      await Promise.all([...this.#inFlightControl]);
    }
  }

  #enqueueControl(
    connection: ActiveConnection,
    task: () => Promise<void>,
  ): void {
    if (!this.#isCurrent(connection)) return;
    if (connection.controlDepth >= this.#maxControlReportsPerDevice ||
        this.#inFlightControl.size >= this.#maxControlReports) {
      // Do not silently drop a policy ACK or keep routing on stale
      // authority. Retire only this generation and resynchronize.
      this.#disconnect(connection);
      connection.retire();
      return;
    }
    connection.controlDepth++;
    let tracked: Promise<void>;
    tracked = connection.controlQueue
      .then(async () => {
        if (!this.#isCurrent(connection)) return;
        await task();
      })
      .catch(() => {
        // Control plane errors must not wedge subsequent messages or raise unhandled rejections
      })
      .finally(() => {
        connection.controlDepth--;
        this.#inFlightControl.delete(tracked);
      });
    connection.controlQueue = tracked;
    this.#inFlightControl.add(tracked);
  }

  #clearPolicyAckTimer(connection: ActiveConnection): void {
    if (connection.policyAckTimer === null) return;
    clearTimeout(connection.policyAckTimer);
    connection.policyAckTimer = null;
  }

  #schedulePolicyAckTimeout(
    connection: ActiveConnection,
    epoch: number,
    sequence: number,
    revision: number,
    deadlineAtMs = performance.now() + this.#policyAckTimeoutMs +
      Math.min(this.#policyAckTimeoutMs, MAX_POLICY_ACK_GRACE_MS),
  ): void {
    this.#clearPolicyAckTimer(connection);
    const delayMs = Math.max(
      1,
      Math.min(this.#policyAckTimeoutMs, deadlineAtMs - performance.now()),
    );
    const timer = setTimeout(() => {
      if (connection.policyAckTimer !== timer) return;
      connection.policyAckTimer = null;
      if (!this.#isCurrent(connection) ||
          connection.syncEpoch !== epoch ||
          connection.syncSendSequence !== sequence ||
          connection.sentPolicyRevision !== revision ||
          connection.lastPolicyAckSequence >= sequence) {
        return;
      }
      if (this.#policyStore?.isAuthorityChangePending() ||
          connection.pendingPolicyReports > 0) {
        // An in-flight authority save or control report may delay the ACK,
        // but only until the finite deadline captured for this send.
        if (deadlineAtMs > performance.now()) {
          this.#schedulePolicyAckTimeout(
            connection,
            epoch,
            sequence,
            revision,
            deadlineAtMs,
          );
          return;
        }
      }
      // A delivered revision with no ACK cannot authorize operations.
      // Retire only this generation so reconnect re-drives hello and sync.
      this.#retireSyncGeneration(connection);
    }, delayMs);
    connection.policyAckTimer = timer;
  }

  #retireSyncGeneration(connection: ActiveConnection): void {
    if (!this.#isCurrent(connection)) return;
    connection.evidence.appliedRevision = null;
    this.#disconnect(connection);
    connection.retire();
  }

  async #deliverCurrentPolicy(connection: ActiveConnection, epoch: number): Promise<void> {
    if (!this.#isCurrent(connection) || connection.syncEpoch !== epoch || !connection.syncAware) return;
    const current = this.#policyStore?.getRecord(connection.deviceId)?.policy;
    if (!current) return;
    const expectedSequence = connection.syncSendSequence + 1;
    const delivered = await this.pushPolicy(connection.deviceId, structuredClone(current));
    if (!delivered && this.#isCurrent(connection) &&
        connection.syncEpoch === epoch && connection.syncSendSequence <= expectedSequence &&
        this.#policyStore?.getRecord(connection.deviceId)?.desiredRevision === current.revision) {
      // A failed send cannot yield a usable ACK. Reconnect to re-drive hello.
      this.#retireSyncGeneration(connection);
    }
  }

  #receive(
    connection: ActiveConnection,
    message: DeviceToRelayMessage,
  ): void {
    if (message.type === "device_hello") {
      const policyStore = this.#policyStore;
      if (!policyStore || message.deviceId !== connection.deviceId) return;
      const reported = message.appliedPolicyRevision ?? null;
      if (reported !== null && (!Number.isSafeInteger(reported) || reported < 0)) return;
      // A new hello epoch supersedes any pending ACK deadline.
      this.#clearPolicyAckTimer(connection);
      const epoch = ++connection.syncEpoch;
      connection.syncAware = false;
      connection.syncRecordFailures = 0;
      connection.sentPolicyRevision = null;
      connection.pendingPolicyReports += 1;
      connection.evidence.appliedRevision = null;
      policyStore.notifyChange(connection.accountId);
      this.#enqueueControl(connection, async () => {
        try {
          // A valid hello proves protocol support, not authorization. Retry its
          // recording before sending any policy, so a failed hello cannot
          // strand syncAware=false or bypass the revision-ahead guard.
          let policy: SynchronizedDevicePolicy | null = null;
          for (;;) {
            if (!this.#isCurrent(connection) || connection.syncEpoch !== epoch) return;
            try {
              policy = await policyStore.handleDeviceHello({
                deviceId: connection.deviceId,
                accountId: connection.accountId,
                appliedPolicyRevision: reported,
                status: message.status ?? null,
                capabilities: message.capabilities ?? null,
              });
              connection.syncRecordFailures = 0;
              break;
            } catch (error) {
              if (!this.#isCurrent(connection) || connection.syncEpoch !== epoch) return;
              connection.evidence.appliedRevision = null;
              if (++connection.syncRecordFailures >= MAX_SYNC_RECORD_FAILURES) {
                this.#retireSyncGeneration(connection);
                return;
              }
              // Yield between attempts, but never allow operational routing.
              await new Promise<void>((resolve) => setTimeout(resolve, 25));
            }
          }
          if (this.#isCurrent(connection) && connection.syncEpoch === epoch) {
            // Hello advertises sync support and reported history, never an
            // acknowledgement of policy sent on this connection.
            connection.syncAware = true;
            connection.evidence = {
              status: message.status ?? null,
              capabilities: message.capabilities ?? null,
              appliedRevision: null,
            };
            if (policy) await this.#deliverCurrentPolicy(connection, epoch);
          }
        } catch (error) {
          connection.evidence.appliedRevision = null;
          throw error;
        } finally {
          connection.pendingPolicyReports -= 1;
          if (this.#isCurrent(connection)) policyStore.notifyChange(connection.accountId);
        }
      });
      return;
    }

    if (message.type === "policy_ack") {
      const policyStore = this.#policyStore;
      if (!policyStore || message.deviceId !== connection.deviceId ||
          !connection.syncAware || !Number.isSafeInteger(message.revision) ||
          message.revision < 1 || connection.sentPolicyRevision !== message.revision) return;
      // Receipt alone is not durable confirmation. Keep the per-send
      // deadline armed while the acknowledgement waits for the state writer.
      // Only a successfully persisted response for this generation and
      // send may satisfy it (including a durably recorded rejection).
      const epoch = connection.syncEpoch;
      const sequence = connection.syncSendSequence;
      const revision = message.revision;
      const valid = message.applied === true &&
        message.currentRevision === revision && !message.error;
      connection.pendingPolicyReports += 1;
      connection.evidence.appliedRevision = null;
      policyStore.notifyChange(connection.accountId);
      this.#enqueueControl(connection, async () => {
        try {
          if (connection.syncEpoch !== epoch || connection.syncSendSequence !== sequence ||
              connection.sentPolicyRevision !== revision) return;
          await policyStore.handlePolicyAck({
            deviceId: connection.deviceId,
            accountId: connection.accountId,
            revision,
            ...(typeof message.currentRevision === "number" &&
                Number.isSafeInteger(message.currentRevision) && message.currentRevision >= 0
              ? { currentRevision: message.currentRevision } : {}),
            applied: valid,
            ...(typeof message.appliedAtMs === "number"
              ? { appliedAtMs: message.appliedAtMs } : {}),
            status: message.status ?? null,
            capabilities: message.capabilities ?? null,
            error: valid ? null : (message.error || "Device did not acknowledge the exact sent policy revision"),
          });
          if (this.#isCurrent(connection) && connection.syncEpoch === epoch &&
              connection.syncSendSequence === sequence && connection.sentPolicyRevision === revision) {
            if (message.status) connection.evidence.status = message.status;
            if (message.capabilities) connection.evidence.capabilities = message.capabilities;
            const record = policyStore.getRecord(connection.deviceId);
            connection.evidence.appliedRevision = valid && record &&
              record.desiredRevision === revision && record.appliedRevision === revision &&
              record.lastAckError === null ? revision : null;
            if (record && record.desiredRevision === revision) {
              // The durable writer has finished, and this is still the
              // exact active send. A late result on a retired generation
              // cannot cancel a replacement connection's deadline.
              connection.lastPolicyAckSequence = sequence;
              this.#clearPolicyAckTimer(connection);
            }
            connection.syncRecordFailures = 0;
          }
        } catch (error) {
          if (this.#isCurrent(connection) && connection.syncEpoch === epoch &&
              connection.syncSendSequence === sequence &&
              connection.sentPolicyRevision === revision) {
            connection.evidence.appliedRevision = null;
            if (++connection.syncRecordFailures >= MAX_SYNC_RECORD_FAILURES) {
              this.#retireSyncGeneration(connection);
            } else {
              // Only another positive ACK, successfully recorded after a fresh
              // send, may restore operational routing on this generation.
              await this.#deliverCurrentPolicy(connection, epoch);
            }
          }
          throw error;
        } finally {
          connection.pendingPolicyReports -= 1;
          if (this.#isCurrent(connection)) policyStore.notifyChange(connection.accountId);
        }
      });
      return;
    }

    if (message.type === "device_telemetry") {
      const policyStore = this.#policyStore;
      if (!policyStore || message.deviceId !== connection.deviceId) {
        return;
      }
      this.#enqueueControl(connection, () => {
        if (message.status) connection.evidence.status = message.status;
        if (message.capabilities) connection.evidence.capabilities = message.capabilities;
        return policyStore.handleDeviceTelemetry({
          deviceId: connection.deviceId,
          accountId: connection.accountId,
          status: message.status ?? null,
          capabilities: message.capabilities ?? null,
        });
      });
      return;
    }

    if (message.type !== "result") return;
    const pending = this.#pending.get(message.routeId);
    if (
      !pending ||
      pending.deviceId !== connection.deviceId ||
      pending.generation !== connection.generation
    ) {
      return;
    }

    clearTimeout(pending.timer);
    this.#pending.delete(message.routeId);
    if (message.result.request_id !== pending.requestId) {
      pending.resolve(
        errorResult(
          pending.requestId,
          "provider_failure",
          "device result request_id did not match routed request",
        ),
      );
      return;
    }
    pending.resolve(message.result);
  }

  #disconnect(connection: ActiveConnection): void {
    this.#clearPolicyAckTimer(connection);
    const wasCurrent = this.#isCurrent(connection);
    if (wasCurrent) {
      this.#connections.delete(connection.deviceId);
    }
    for (const [routeId, pending] of this.#pending) {
      if (
        pending.deviceId !== connection.deviceId ||
        pending.generation !== connection.generation
      ) {
        continue;
      }
      clearTimeout(pending.timer);
      this.#pending.delete(routeId);
      pending.resolve(
        errorResult(
          pending.requestId,
          "disconnected",
          "device disconnected while request was in flight",
        ),
      );
    }
    if (wasCurrent) {
      this.#policyStore?.notifyChange(connection.accountId);
    }
  }

  #isCurrent(connection: ActiveConnection): boolean {
    return (
      this.#connections.get(connection.deviceId)?.generation ===
      connection.generation
    );
  }

  #resolveConnection(
    accountId: string,
    requestedDeviceId: string | null,
  ):
    | { connection: ActiveConnection }
    | {
        error: {
          code:
            | "invalid_arguments"
            | "capability_unavailable"
            | "permission_denied"
            | "disconnected";
          message: string;
        };
      } {
    if (requestedDeviceId) {
      const binding = this.#registry.getDevice(requestedDeviceId);
      if (!binding) {
        return {
          error: {
            code: "capability_unavailable",
            message: "requested device is unknown",
          },
        };
      }
      if (
        binding.accountId !== accountId ||
        binding.revokedAt !== null
      ) {
        return {
          error: {
            code: "permission_denied",
            message: "requested device is not authorized for this account",
          },
        };
      }
      const connection = this.#connections.get(requestedDeviceId);
      return connection
        ? { connection }
        : {
            error: {
              code: "disconnected",
              message: "requested device is offline",
            },
          };
    }

    const online = this.#registry
      .listDevices(accountId)
      .filter(
        (device) =>
          device.revokedAt === null &&
          this.#connections.has(device.deviceId),
      );
    if (online.length === 0) {
      return {
        error: {
          code: "disconnected",
          message: "no paired device is online",
        },
      };
    }
    if (online.length > 1) {
      return {
        error: {
          code: "invalid_arguments",
          message: "device_id is required when multiple devices are online",
        },
      };
    }
    const deviceId = online[0]!.deviceId;
    return { connection: this.#connections.get(deviceId)! };
  }
}

// Explicitly defined safe discovery operations. These read-only,
// side-effect-free calls are the only traffic permitted while a device has
// no current-generation policy acknowledgement (pre-hello legacy agents,
// pending sync, rejected sync). They never bypass per-capability policy
// evaluation: lockdown and explicit denies still refuse them above.
const UNACKED_SAFE_CAPABILITIES: ReadonlySet<string> = new Set([
  "device.status",
  "device.capabilities",
]);

function isUnackedSafeInvocation(capabilities: string[]): boolean {
  const operations = capabilities.filter(
    (capability) => capability !== "batch.execute",
  );
  return operations.length > 0 &&
    operations.every((capability) => UNACKED_SAFE_CAPABILITIES.has(capability));
}

// Bounded inspection of canonical batch children. No schema alias or
// caller-supplied principal is accepted here.
function batchCapabilities(capability: string, args: unknown): string[] | null {
  const capabilities: string[] = [];
  const visit = (name: string, value: unknown, depth: number): boolean => {
    if (depth > 8 || capabilities.length >= 129 || !name) return false;
    capabilities.push(name);
    if (name !== "batch.execute") return true;
    if (!value || typeof value !== "object" || Array.isArray(value)) return false;
    const operations = (value as Record<string, unknown>).operations;
    if (!Array.isArray(operations) || operations.length > 128) return false;
    for (const operation of operations) {
      if (!operation || typeof operation !== "object" || Array.isArray(operation)) return false;
      const child = operation as Record<string, unknown>;
      if (typeof child.capability !== "string" ||
          !visit(child.capability, child.arguments, depth + 1)) return false;
    }
    return true;
  };
  return visit(capability, args, 0) ? capabilities : null;
}

function positiveBound(value: number): number {
  if (!Number.isSafeInteger(value) || value < 1) {
    throw new RangeError("relay capacity must be a positive safe integer");
  }
  return value;
}

function errorResult(
  requestId: string,
  code:
    | "invalid_arguments"
    | "capability_unavailable"
    | "permission_denied"
    | "timeout"
    | "disconnected"
    | "provider_failure"
    | "resource_conflict",
  message: string,
  recoveryHint: string | null = null,
  details: Record<string, unknown> = {},
): ResultEnvelope {
  return {
    protocol_version: "1.0",
    request_id: requestId,
    status: "error",
    data: null,
    delta: null,
    error: {
      code,
      message,
      recovery_hint: recoveryHint,
      details,
    },
    verification: "failed",
    continuation: null,
    policy: null,
    timing: { duration_ms: 0 },
  };
}
