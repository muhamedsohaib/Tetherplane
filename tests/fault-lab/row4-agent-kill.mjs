// Row-4 kill oracle: real tetherd over stdio with a durable state dir.
// Proves an agent SIGKILL mid-operation leaves no usable stale state:
// in-memory process handles are invalid after restart, durable jobs
// survive, and leases/jobs resume only for authorized principals.
// Ground truth is error codes plus durable reads, never the API claim.
// Usage: node row4-agent-kill.mjs [--seeds N] [--seed-offset K]
//   [--tetherd-bin PATH] [--append FILE]
import { randomUUID } from "node:crypto";
import { spawn } from "node:child_process";
import { appendFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";

import { DEFAULT_TETHERD_BIN, until } from "./harness.mjs";

function parseArgs(argv) {
  const args = { seeds: 3, seedOffset: 0, tetherdBin: DEFAULT_TETHERD_BIN, append: null };
  for (let i = 0; i < argv.length; i++) {
    const flag = argv[i];
    const value = argv[i + 1];
    if (flag === "--seeds") args.seeds = Number(value);
    else if (flag === "--seed-offset") args.seedOffset = Number(value);
    else if (flag === "--tetherd-bin") args.tetherdBin = value;
    else if (flag === "--append") args.append = value;
    else continue;
    i += 1;
  }
  return args;
}

function spawnStatefulAgent(bin, { stateDir, sandbox, profile }) {
  const args = ["--stdio-rpc", "--state-dir", stateDir, "--allow", sandbox];
  if (profile) args.push("--principal-profile", profile);
  const child = spawn(bin, args, { stdio: ["pipe", "pipe", "pipe"] });
  const pending = new Map();
  let buffer = "";
  child.stdout.on("data", (chunk) => {
    buffer += chunk.toString("utf8");
    let index;
    while ((index = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, index).trim();
      buffer = buffer.slice(index + 1);
      if (!line) continue;
      const response = JSON.parse(line);
      const waiter = pending.get(response.request_id);
      if (waiter) {
        pending.delete(response.request_id);
        waiter(response);
      }
    }
  });
  child.on("error", () => undefined);
  return {
    child,
    call(capability, callArgs = {}, extra = {}) {
      const requestId = extra.request_id ?? randomUUID();
      const envelope = {
        protocol_version: "1.0",
        request_id: requestId,
        device_id: "lab-device",
        principal_id: null,
        job_id: null,
        capability,
        arguments: callArgs,
        actor: { id: "fault-lab", kind: "ai_client" },
        session_id: null,
        response_mode: "compact",
        idempotency_key: extra.idempotency_key ?? null,
        preconditions: [],
        expectations: [],
      };
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          pending.delete(requestId);
          reject(new Error(`stdio call ${capability} timed out`));
        }, 15_000);
        pending.set(requestId, (response) => {
          clearTimeout(timer);
          resolve(response);
        });
        child.stdin.write(`${JSON.stringify(envelope)}\n`);
      });
    },
    kill9() {
      child.kill("SIGKILL");
      return new Promise((resolve) => {
        if (child.exitCode !== null || child.signalCode !== null) return resolve();
        const timer = setTimeout(resolve, 5_000);
        child.once("exit", () => {
          clearTimeout(timer);
          resolve();
        });
      });
    },
    async close() {
      child.kill("SIGTERM");
      await new Promise((resolve) => {
        const timer = setTimeout(() => {
          child.kill("SIGKILL");
          resolve();
        }, 5_000);
        child.once("exit", () => {
          clearTimeout(timer);
          resolve();
        });
      });
    },
  };
}

async function waitReady(agent) {
  await until(
    async () => {
      try {
        const status = await agent.call("device.status");
        return status.status === "success";
      } catch {
        return false;
      }
    },
    { timeoutMs: 15_000, what: "agent stdio ready" },
  );
}

async function runSeed(seed, options) {
  const record = { oracle: "row4-agent-kill", seed, pass: false, phases: {} };
  const root = mkdtempSync(path.join(os.tmpdir(), `faultlab-row4-${seed}-`));
  const sandbox = path.join(root, "sandbox");
  const stateDir = path.join(root, "state");
  mkdirSync(sandbox, { recursive: true });
  const caps = [
    "device.status",
    "job.create",
    "job.get",
    "job.acquire_lease",
    "job.release_lease",
    "process.run",
    "process.read",
  ];
  const ownerProfile = path.join(root, "owner.json");
  const attackerProfile = path.join(root, "attacker.json");
  writeFileSync(
    ownerProfile,
    JSON.stringify({
      principal_id: "model:row4-owner",
      authentication: "local_process_binding",
      allowed_devices: ["lab-device"],
      allowed_capabilities: caps,
      allowed_roots: [sandbox],
    }),
  );
  writeFileSync(
    attackerProfile,
    JSON.stringify({
      principal_id: "model:row4-attacker",
      authentication: "local_process_binding",
      allowed_devices: ["lab-device"],
      allowed_capabilities: caps,
      allowed_roots: [sandbox],
    }),
  );
  let agent = null;
  try {
    // 1. Owner starts work: a durable job with a held lease, plus a live
    // process handle for a still-running child.
    agent = spawnStatefulAgent(options.tetherdBin, {
      stateDir,
      sandbox,
      profile: ownerProfile,
    });
    await waitReady(agent);
    const created = await agent.call("job.create", {
      objective: "row4 kill proof",
      permitted_principals: [],
    });
    if (created.status !== "success" || !created.data?.job_id) {
      throw new Error(`job.create failed: ${JSON.stringify(created)}`);
    }
    const jobId = created.data.job_id;
    const acquired = await agent.call("job.acquire_lease", { job_id: jobId, ttl_ms: 120_000 });
    if (acquired.status !== "success" || !acquired.data?.active_lease?.lease_id) {
      throw new Error(`acquire_lease failed: ${JSON.stringify(acquired)}`);
    }
    const leaseId = acquired.data.active_lease.lease_id;
    const started = await agent.call("process.run", { program: "sleep", args: ["120"], wait_ms: 500 });
    if (started.status !== "success" || !started.data?.handle) {
      throw new Error(`process.run failed: ${JSON.stringify(started)}`);
    }
    const handle = started.data.handle;
    record.phases.workStarted = true;

    // 2. SIGKILL mid-operation: no graceful shutdown, no cleanup.
    await agent.kill9();
    agent = null;
    record.phases.killed = true;

    // 3. Restart as the owner: the process handle is dead (in-memory
    // registry), while the durable job and the held lease resume.
    agent = spawnStatefulAgent(options.tetherdBin, {
      stateDir,
      sandbox,
      profile: ownerProfile,
    });
    await waitReady(agent);
    const staleRead = await agent.call("process.read", { handle, timeout_ms: 1_000 });
    if (staleRead.status !== "error") {
      throw new Error(`stale handle must fail after restart, saw: ${JSON.stringify(staleRead)}`);
    }
    record.phases.staleHandleInvalid = staleRead.error?.code ?? "error";
    const job = await agent.call("job.get", { job_id: jobId });
    if (job.status !== "success") throw new Error(`durable job lost: ${JSON.stringify(job)}`);
    const released = await agent.call("job.release_lease", { job_id: jobId, lease_id: leaseId });
    if (released.status !== "success") {
      throw new Error(`holder cannot release after restart: ${JSON.stringify(released)}`);
    }
    const reacquired = await agent.call("job.acquire_lease", { job_id: jobId, ttl_ms: 120_000 });
    if (reacquired.status !== "success") {
      throw new Error(`holder cannot re-acquire after restart: ${JSON.stringify(reacquired)}`);
    }
    record.phases.ownerResumes = true;
    await agent.close();
    agent = null;

    // 4. Restart as a different principal: the victim job and lease are
    // unreachable, and the stale handle still fails.
    agent = spawnStatefulAgent(options.tetherdBin, {
      stateDir,
      sandbox,
      profile: attackerProfile,
    });
    await waitReady(agent);
    const victimJob = await agent.call("job.get", { job_id: jobId });
    if (victimJob.status !== "error" || victimJob.error?.code !== "permission_denied") {
      throw new Error(`cross-principal job read must deny: ${JSON.stringify(victimJob)}`);
    }
    const victimLease = await agent.call("job.acquire_lease", { job_id: jobId, ttl_ms: 60_000 });
    if (victimLease.status !== "error" || victimLease.error?.code !== "permission_denied") {
      throw new Error(`cross-principal lease must deny: ${JSON.stringify(victimLease)}`);
    }
    const attackerHandle = await agent.call("process.read", { handle, timeout_ms: 1_000 });
    if (attackerHandle.status !== "error") {
      throw new Error(`stale handle must fail for any principal: ${JSON.stringify(attackerHandle)}`);
    }
    record.phases.crossPrincipalDenied = true;

    record.pass = true;
  } catch (error) {
    record.pass = false;
    record.fail = String(error?.message ?? error);
  } finally {
    if (agent) await agent.close().catch(() => undefined);
    rmSync(root, { recursive: true, force: true });
  }
  return record;
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  const records = [];
  for (let i = 0; i < options.seeds; i++) {
    const seed = options.seedOffset + i;
    const record = await runSeed(seed, options);
    records.push(record);
    if (options.append) appendFileSync(options.append, `${JSON.stringify(record)}\n`);
    console.log(`seed=${seed} ${record.pass ? "PASS" : "FAIL"} ${record.pass ? "" : `fail=${record.fail ?? "unknown"}`}`);
  }
  const passed = records.filter((r) => r.pass).length;
  console.log(`row4-agent-kill: ${passed}/${records.length} seeds passed`);
  process.exit(passed === records.length ? 0 : 1);
}

await main();
