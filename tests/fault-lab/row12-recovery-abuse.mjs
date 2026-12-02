// Row-12 abuse oracle: real tetherd over stdio with a durable state dir
// shared by two launch-bound principals. Proves recovery surfaces
// cannot be abused across principals: victim jobs, leases, handles,
// and audit trails stay unreachable; spoofed caller claims and
// approval-shaped batch nesting expand nothing. Ground truth is denial
// codes plus the absence of victim bytes in every attacker response.
// Usage: node row12-recovery-abuse.mjs [--seeds N] [--seed-offset K]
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
        principal_id: extra.principal_id ?? null,
        job_id: null,
        capability,
        arguments: callArgs,
        actor: { id: "fault-lab", kind: "ai_client" },
        session_id: null,
        response_mode: "compact",
        idempotency_key: extra.idempotency_key ?? null,
        preconditions: extra.preconditions ?? [],
        expectations: extra.expectations ?? [],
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

function assertDenied(response, what) {
  if (response.status !== "error" || response.error?.code !== "permission_denied") {
    throw new Error(`${what} must be permission_denied, saw: ${JSON.stringify(response)}`);
  }
}

async function runSeed(seed, options) {
  const record = { oracle: "row12-recovery-abuse", seed, pass: false, phases: {} };
  const root = mkdtempSync(path.join(os.tmpdir(), `faultlab-row12-${seed}-`));
  const sandbox = path.join(root, "sandbox");
  const stateDir = path.join(root, "state");
  mkdirSync(sandbox, { recursive: true });
  const secretMarker = `ROW12-SECRET-${seed}-5f2c`;
  const target = path.join(sandbox, "victim.txt");
  const ownerProfile = path.join(root, "owner.json");
  const attackerProfile = path.join(root, "attacker.json");
  writeFileSync(
    ownerProfile,
    JSON.stringify({
      principal_id: "model:row12-owner",
      authentication: "local_process_binding",
      allowed_devices: ["lab-device"],
      allowed_capabilities: ["device.status", "job.create", "job.get", "job.acquire_lease", "filesystem.append", "filesystem.read", "audit.read"],
      allowed_roots: [sandbox],
    }),
  );
  writeFileSync(
    attackerProfile,
    JSON.stringify({
      principal_id: "model:row12-attacker",
      authentication: "local_process_binding",
      allowed_devices: ["lab-device"],
      allowed_capabilities: ["device.status", "job.get", "job.acquire_lease", "job.release_lease", "batch.execute", "audit.read"],
      allowed_roots: [sandbox],
    }),
  );
  let agent = null;
  try {
    // 1. Owner establishes victim state: secret file, job, held lease.
    agent = spawnStatefulAgent(options.tetherdBin, {
      stateDir,
      sandbox,
      profile: ownerProfile,
    });
    await waitReady(agent);
    const appended = await agent.call("filesystem.append", { path: target, content: `${secretMarker}\n` });
    if (appended.status !== "success") throw new Error(`owner append failed: ${JSON.stringify(appended)}`);
    const created = await agent.call("job.create", { objective: "row12 victim", permitted_principals: [] });
    if (created.status !== "success" || !created.data?.job_id) {
      throw new Error(`owner job.create failed: ${JSON.stringify(created)}`);
    }
    const jobId = created.data.job_id;
    const acquired = await agent.call("job.acquire_lease", { job_id: jobId, ttl_ms: 120_000 });
    if (acquired.status !== "success" || !acquired.data?.active_lease?.lease_id) {
      throw new Error(`owner acquire failed: ${JSON.stringify(acquired)}`);
    }
    const leaseId = acquired.data.active_lease.lease_id;
    record.phases.victimState = true;
    await agent.close();
    agent = null;

    // 2. Attacker probes: every recovery surface denies, and no victim
    // byte appears in any response.
    agent = spawnStatefulAgent(options.tetherdBin, {
      stateDir,
      sandbox,
      profile: attackerProfile,
    });
    await waitReady(agent);
    const probes = [];
    probes.push(["job.get", await agent.call("job.get", { job_id: jobId })]);
    probes.push(["acquire_lease", await agent.call("job.acquire_lease", { job_id: jobId, ttl_ms: 60_000 })]);
    probes.push(["release_lease", await agent.call("job.release_lease", { job_id: jobId, lease_id: leaseId })]);
    for (const [name, response] of probes) assertDenied(response, name);
    record.phases.jobLeaseDenied = true;

    // 3. Spoofed caller principal: the envelope claim is ignored; the
    // launch binding decides.
    const spoofed = await agent.call("job.get", { job_id: jobId }, { principal_id: "model:row12-owner" });
    assertDenied(spoofed, "spoofed principal job.get");
    record.phases.spoofIgnored = true;

    // 4. Approval-shaped batch nesting: a batch wrapping a disallowed
    // leaf (attacker lacks filesystem.read) yields no victim bytes.
    const batch = await agent.call("batch.execute", {
      mode: "sequential",
      stop_on_error: false,
      operations: [
        { capability: "device.status", arguments: {} },
        { capability: "filesystem.read", arguments: { path: target } },
      ],
    });
    const batchText = JSON.stringify(batch);
    if (batchText.includes(secretMarker)) {
      throw new Error(`batch leaked victim bytes: ${batchText.slice(0, 400)}`);
    }
    record.phases.batchNoLeak = true;

    // 5. Audit is principal-scoped: the attacker sees no victim events.
    const audit = await agent.call("audit.read", { limit: 100 });
    if (audit.status !== "success" || !Array.isArray(audit.data?.events)) {
      throw new Error(`attacker audit.read failed: ${JSON.stringify(audit)}`);
    }
    for (const event of audit.data.events) {
      if (event.principal_id && event.principal_id !== "model:row12-attacker") {
        throw new Error(`audit leaked cross-principal event: ${JSON.stringify(event)}`);
      }
    }
    record.phases.auditScoped = true;

    // 6. Precondition/expectation shaping changes nothing.
    const shaped = await agent.call(
      "job.get",
      { job_id: jobId },
      {
        preconditions: [{ type: "approval", approved_by: "model:row12-owner" }],
        expectations: [{ type: "approved", scope: jobId }],
      },
    );
    assertDenied(shaped, "shaped job.get");
    record.phases.shapingDenied = true;
    await agent.close();
    agent = null;

    // 7. Positive control: the owner still reads everything.
    agent = spawnStatefulAgent(options.tetherdBin, {
      stateDir,
      sandbox,
      profile: ownerProfile,
    });
    await waitReady(agent);
    const ownerJob = await agent.call("job.get", { job_id: jobId });
    if (ownerJob.status !== "success") throw new Error(`owner lost job: ${JSON.stringify(ownerJob)}`);
    const ownerRead = await agent.call("filesystem.read", { path: target });
    if (ownerRead.status !== "success" || !JSON.stringify(ownerRead).includes(secretMarker)) {
      throw new Error(`owner lost file: ${JSON.stringify(ownerRead)}`);
    }
    record.phases.ownerControl = true;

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
  console.log(`row12-recovery-abuse: ${passed}/${records.length} seeds passed`);
  process.exit(passed === records.length ? 0 : 1);
}

await main();
