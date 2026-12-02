// Row-11 pressure oracle: real relay + real stateful agent. Proves
// bounded behavior under pressure: RSS stays within a leak-tripwire
// envelope across sustained work, a saturated agent queue rejects
// per-route (never drops or hangs) and recovers, and an unwritable
// state dir yields a truthful error without crashing. Ground truth is
// /proc RSS, rejection codes, and file bytes.
// Usage: node row11-pressure.mjs [--seeds N] [--seed-offset K]
//   [--tetherd-bin PATH] [--append FILE]
import { randomUUID } from "node:crypto";
import { appendFileSync, chmodSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync } from "node:fs";
import os from "node:os";
import path from "node:path";

import {
  DEFAULT_TETHERD_BIN,
  agentRssKb,
  labIdentity,
  labInvocation,
  pairedRelay,
  relayRssKb,
  sleep,
  spawnAgent,
  startProxy,
  until,
} from "./harness.mjs";

// Leak tripwires, not certifications: generous absolute caps plus a
// no-runaway-growth bound across the seed's own sustained work.
const AGENT_RSS_CAP_KB = 256 * 1024;
const RELAY_RSS_CAP_KB = 512 * 1024;
const RSS_GROWTH_CAP_KB = 64 * 1024;

function parseArgs(argv) {
  const args = { seeds: 2, seedOffset: 0, tetherdBin: DEFAULT_TETHERD_BIN, append: null };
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

async function runSeed(seed, options) {
  const deviceId = "lab-device";
  const accountId = "account-a";
  const secret = `lab-pressure-credential-${seed}-x`;
  const record = { oracle: "row11-pressure", seed, pass: false, phases: {} };
  const root = mkdtempSync(path.join(os.tmpdir(), `faultlab-row11-${seed}-`));
  const sandbox = path.join(root, "sandbox");
  const stateDir = path.join(root, "state");
  const target = path.join(sandbox, "pressure.txt");
  mkdirSync(sandbox, { recursive: true });
  let relay = null;
  let proxy = null;
  let agent = null;
  try {
    relay = await pairedRelay({
      secret,
      deviceId,
      accountId,
      heartbeat: { intervalMs: 50, staleMs: 200 },
      routeTimeoutMs: 30_000,
    });
    proxy = await startProxy(relay.port);
    agent = spawnAgent({
      bin: options.tetherdBin,
      proxyPort: proxy.port,
      deviceId,
      credential: secret,
      extraArgs: ["--state-dir", stateDir, "--allow", sandbox],
    });
    await until(() => relay.router.isOnline(deviceId), {
      timeoutMs: 15_000,
      what: "agent online",
    });
    const identity = labIdentity(accountId);
    const bytes = () => {
      try {
        return readFileSync(target, "utf8");
      } catch {
        return "";
      }
    };

    // 1. Settle, then baseline RSS.
    await sleep(1_000);
    const rssAgentBefore = await agentRssKb(agent.pid);
    const rssRelayBefore = relayRssKb();
    if (rssAgentBefore === null) throw new Error("agent RSS unreadable");
    record.rssAgentBeforeKb = rssAgentBefore;
    record.rssRelayBeforeKb = rssRelayBefore;

    // 2. Sustained work: 20 sequential keyed appends through the stack.
    for (let i = 0; i < 20; i++) {
      const invocation = labInvocation(deviceId, randomUUID(), "filesystem.append", {
        path: target,
        content: `steady-${i}\n`,
      });
      invocation.idempotency_key = `row11-steady-${seed}-${i}`;
      const result = await relay.router.call(identity, invocation);
      if (result.status !== "success") {
        throw new Error(`steady op ${i} failed: ${JSON.stringify(result)}`);
      }
    }
    const lines = bytes().split("\n").filter(Boolean);
    if (lines.length !== 20) throw new Error(`steady work lost bytes: ${lines.length}/20 lines`);
    const rssAgentAfter = await agentRssKb(agent.pid);
    const rssRelayAfter = relayRssKb();
    record.rssAgentAfterKb = rssAgentAfter;
    record.rssRelayAfterKb = rssRelayAfter;
    if (rssAgentAfter > AGENT_RSS_CAP_KB) {
      throw new Error(`agent RSS ${rssAgentAfter} KiB exceeds ${AGENT_RSS_CAP_KB} KiB cap`);
    }
    if (rssRelayAfter > RELAY_RSS_CAP_KB) {
      throw new Error(`relay RSS ${rssRelayAfter} KiB exceeds ${RELAY_RSS_CAP_KB} KiB cap`);
    }
    if (rssAgentAfter - rssAgentBefore > RSS_GROWTH_CAP_KB) {
      throw new Error(
        `agent RSS grew ${rssAgentAfter - rssAgentBefore} KiB across 20 ops (cap ${RSS_GROWTH_CAP_KB})`,
      );
    }
    record.phases.rssBounded = true;

    // 3. Queue saturation: hold the single worker on a slow op, then
    // overfill the bounded queue. Excess must reject per-route with
    // resource_conflict; everything settles; the stack recovers.
    const slowInvocation = labInvocation(deviceId, randomUUID(), "process.run", {
      program: "sleep",
      args: ["6"],
      wait_ms: 7_000,
    });
    const slowPromise = relay.router.call(identity, slowInvocation);
    await sleep(500);
    const flood = [];
    for (let i = 0; i < 20; i++) {
      const invocation = labInvocation(deviceId, randomUUID(), "device.status", {});
      flood.push(
        relay.router.call(identity, invocation).then(
          (result) => ({ ok: true, result }),
          (error) => ({ ok: false, error: String(error) }),
        ),
      );
    }
    const flooded = await Promise.all(flood);
    const slow = await slowPromise;
    if (slow.status !== "success") throw new Error(`holder op failed: ${JSON.stringify(slow)}`);
    const conflicts = flooded.filter(
      (f) => f.ok && f.result.status === "error" && f.result.error?.code === "resource_conflict",
    ).length;
    const successes = flooded.filter((f) => f.ok && f.result.status === "success").length;
    const unsettled = flooded.filter((f) => !f.ok).length;
    record.floodConflicts = conflicts;
    record.floodSuccesses = successes;
    record.floodUnsettled = unsettled;
    if (conflicts < 1) throw new Error(`saturated queue rejected nothing: ${successes} ok, ${unsettled} unsettled`);
    if (unsettled > 0) throw new Error(`${unsettled} flooded calls never settled`);
    if (successes + conflicts !== flooded.length) {
      throw new Error(`flood outcomes ambiguous: ${JSON.stringify(flooded.slice(0, 3))}`);
    }
    const recovery = await relay.router.call(identity, labInvocation(deviceId, randomUUID()));
    if (recovery.status !== "success") {
      throw new Error(`stack did not recover after saturation: ${JSON.stringify(recovery)}`);
    }
    record.phases.queueSaturationBounded = true;

    // 4. Unwritable state dir: a keyed mutation fails truthfully before
    // dispatch (no bytes written) and the agent stays alive. The whole
    // tree locks: the store writes into pre-existing subdirectories, so
    // locking only the top dir would not engage the fault.
    const lockTree = (dir, mode) => {
      for (const entry of readdirSync(dir)) {
        const full = path.join(dir, entry);
        if (statSync(full).isDirectory()) lockTree(full, mode);
      }
      chmodSync(dir, mode);
    };
    lockTree(stateDir, 0o555);
    try {
      const deniedWrite = labInvocation(deviceId, randomUUID(), "filesystem.append", {
        path: target,
        content: "line-blocked\n",
      });
      deniedWrite.idempotency_key = `row11-blocked-${seed}`;
      const blocked = await relay.router.call(identity, deniedWrite);
      if (blocked.status !== "error") {
        throw new Error(`unwritable store must fail, saw: ${JSON.stringify(blocked)}`);
      }
      if (!["provider_failure", "action_unverified"].includes(blocked.error?.code)) {
        throw new Error(`unwritable store must fail truthfully, saw: ${JSON.stringify(blocked)}`);
      }
      if (bytes().includes("line-blocked")) {
        throw new Error("mutation executed despite store failure");
      }
      const alive = await relay.router.call(identity, labInvocation(deviceId, randomUUID()));
      if (alive.status !== "success") throw new Error("agent died on store pressure");
      record.phases.storePressureError = blocked.error.code;
    } finally {
      lockTree(stateDir, 0o755);
    }
    const afterPressure = labInvocation(deviceId, randomUUID(), "filesystem.append", {
      path: target,
      content: "line-after\n",
    });
    afterPressure.idempotency_key = `row11-after-${seed}`;
    const recovered = await relay.router.call(identity, afterPressure);
    if (recovered.status !== "success" || !bytes().includes("line-after")) {
      throw new Error(`store did not recover: ${JSON.stringify(recovered)}`);
    }
    record.phases.storePressureRecovery = true;

    record.pass = true;
  } catch (error) {
    record.pass = false;
    record.fail = String(error?.message ?? error);
  } finally {
    try {
      chmodSync(stateDir, 0o755);
    } catch {
      // Best effort: the temp root is removed regardless.
    }
    if (agent) await agent.kill().catch(() => undefined);
    if (proxy) await proxy.close().catch(() => undefined);
    if (relay) await relay.close().catch(() => undefined);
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
  console.log(`row11-pressure: ${passed}/${records.length} seeds passed`);
  process.exit(passed === records.length ? 0 : 1);
}

await main();
