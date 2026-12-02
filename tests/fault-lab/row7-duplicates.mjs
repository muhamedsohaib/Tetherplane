// Row-7 duplicates oracle: real tetherd over stdio with a durable state
// dir. Proves exactly-once handling for keyed mutations and safe
// behavior for ambiguous requests. Ground truth is file bytes, never
// the API's own claim.
// Usage: node row7-duplicates.mjs [--seeds N] [--seed-offset K]
//   [--tetherd-bin PATH] [--append FILE]
import { randomUUID } from "node:crypto";
import { spawn } from "node:child_process";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";

import { DEFAULT_TETHERD_BIN, until } from "./harness.mjs";

function parseArgs(argv) {
  const args = { seeds: 5, seedOffset: 0, tetherdBin: DEFAULT_TETHERD_BIN, append: null };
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

async function runSeed(seed, options) {
  const record = { oracle: "row7-duplicates", seed, pass: false, phases: {} };
  const root = mkdtempSync(path.join(os.tmpdir(), `faultlab-row7-${seed}-`));
  const sandbox = path.join(root, "sandbox");
  const stateDir = path.join(root, "state");
  const target = path.join(sandbox, "dup.txt");
  let agent = null;
  try {
    mkdirSync(sandbox, { recursive: true });
    agent = spawnStatefulAgent(options.tetherdBin, { stateDir, sandbox });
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
    const bytes = () => {
      try {
        return readFileSync(target, "utf8");
      } catch {
        return "";
      }
    };

    // 1. Same explicit key + same payload, sequential: executes once.
    const key = `row7-seq-${seed}`;
    const payload = { path: target, content: "line-seq\n" };
    const first = await agent.call("filesystem.append", payload, { idempotency_key: key });
    if (first.status !== "success") throw new Error(`first append failed: ${JSON.stringify(first)}`);
    const retry = await agent.call("filesystem.append", payload, { idempotency_key: key });
    if (retry.status !== "success") throw new Error(`keyed retry failed: ${JSON.stringify(retry)}`);
    if (bytes() !== "line-seq\n") throw new Error(`sequential dup executed twice: ${JSON.stringify(bytes())}`);
    record.phases.sequentialOnce = true;

    // 2. Same key + same payload, concurrent: exactly one execution.
    const ckey = `row7-conc-${seed}`;
    const cpayload = { path: target, content: "line-conc\n" };
    const [c1, c2] = await Promise.all([
      agent.call("filesystem.append", cpayload, { idempotency_key: ckey }),
      agent.call("filesystem.append", cpayload, { idempotency_key: ckey }),
    ]);
    if (c1.status !== "success" || c2.status !== "success") {
      throw new Error(`concurrent dup failed: ${JSON.stringify([c1, c2])}`);
    }
    if (bytes() !== "line-seq\nline-conc\n") {
      throw new Error(`concurrent dup executed more than once: ${JSON.stringify(bytes())}`);
    }
    record.phases.concurrentOnce = true;

    // 3. Same key + different payload: conflict, bytes unchanged.
    const conflict = await agent.call(
      "filesystem.append",
      { path: target, content: "line-evil\n" },
      { idempotency_key: key },
    );
    if (conflict.status !== "error" || conflict.error?.code !== "resource_conflict") {
      throw new Error(`mutated payload must conflict: ${JSON.stringify(conflict)}`);
    }
    if (bytes() !== "line-seq\nline-conc\n") {
      throw new Error(`conflict mutated bytes: ${JSON.stringify(bytes())}`);
    }
    record.phases.conflictOnMutatedPayload = true;

    // 4. Duplicate request_id across different mutations: request_id is
    // correlation-only, never a dedupe key. Both execute.
    const sharedRequestId = randomUUID();
    const d1 = await agent.call(
      "filesystem.append",
      { path: target, content: "line-d1\n" },
      { request_id: sharedRequestId, idempotency_key: `row7-d1-${seed}` },
    );
    const d2 = await agent.call(
      "filesystem.append",
      { path: target, content: "line-d2\n" },
      { request_id: sharedRequestId, idempotency_key: `row7-d2-${seed}` },
    );
    if (d1.status !== "success" || d2.status !== "success") {
      throw new Error(`distinct keyed mutations must both run: ${JSON.stringify([d1, d2])}`);
    }
    if (bytes() !== "line-seq\nline-conc\nline-d1\nline-d2\n") {
      throw new Error(`request_id cross-correlation dropped a mutation: ${JSON.stringify(bytes())}`);
    }
    record.phases.requestIdNotDedupeKey = true;

    // 5. Unkeyed retry of the same request: auto key replays, executes once.
    const autoRequestId = randomUUID();
    const a1 = await agent.call(
      "filesystem.append",
      { path: target, content: "line-auto\n" },
      { request_id: autoRequestId },
    );
    const a2 = await agent.call(
      "filesystem.append",
      { path: target, content: "line-auto\n" },
      { request_id: autoRequestId },
    );
    if (a1.status !== "success" || a2.status !== "success") {
      throw new Error(`unkeyed retry failed: ${JSON.stringify([a1, a2])}`);
    }
    if (bytes() !== "line-seq\nline-conc\nline-d1\nline-d2\nline-auto\n") {
      throw new Error(`unkeyed retry duplicated: ${JSON.stringify(bytes())}`);
    }
    record.phases.unkeyedRetryOnce = true;

    // 6. Restart: the completed records survive; a retry still replays.
    await agent.close();
    agent = spawnStatefulAgent(options.tetherdBin, { stateDir, sandbox });
    await until(
      async () => {
        try {
          const status = await agent.call("device.status");
          return status.status === "success";
        } catch {
          return false;
        }
      },
      { timeoutMs: 15_000, what: "agent stdio ready after restart" },
    );
    const postRestart = await agent.call("filesystem.append", payload, { idempotency_key: key });
    if (postRestart.status !== "success") {
      throw new Error(`post-restart replay failed: ${JSON.stringify(postRestart)}`);
    }
    if (bytes() !== "line-seq\nline-conc\nline-d1\nline-d2\nline-auto\n") {
      throw new Error(`post-restart retry re-executed: ${JSON.stringify(bytes())}`);
    }
    record.phases.restartReplay = true;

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
  console.log(`row7-duplicates: ${passed}/${records.length} seeds passed`);
  process.exit(passed === records.length ? 0 : 1);
}

await main();
