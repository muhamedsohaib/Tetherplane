// Row-3 partition oracle: real relay + real stateful agent behind a
// scriptable blackhole proxy. Proves a partition then heal loses no
// mutation and duplicates none: in-flight calls fail fast with
// timeout/disconnected, and keyed retries (explicit or auto) settle
// exactly once. Ground truth is file bytes, never the API's claim.
// Usage: node row3-partition.mjs [--seeds N] [--seed-offset K]
//   [--tetherd-bin PATH] [--append FILE]
import { randomUUID } from "node:crypto";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";

import {
  DEFAULT_TETHERD_BIN,
  labIdentity,
  labInvocation,
  pairedRelay,
  spawnAgent,
  startProxy,
  until,
} from "./harness.mjs";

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

function keyedAppend(deviceId, target, content, key) {
  const invocation = labInvocation(deviceId, randomUUID(), "filesystem.append", {
    path: target,
    content,
  });
  invocation.idempotency_key = key;
  return invocation;
}

async function runSeed(seed, options) {
  const deviceId = "lab-device";
  const accountId = "account-a";
  const secret = `lab-partition-credential-${seed}-x`;
  const record = { oracle: "row3-partition", seed, pass: false, phases: {} };
  const root = mkdtempSync(path.join(os.tmpdir(), `faultlab-row3-${seed}-`));
  const sandbox = path.join(root, "sandbox");
  const stateDir = path.join(root, "state");
  const target = path.join(sandbox, "partition.txt");
  mkdirSync(sandbox, { recursive: true });
  let relay = null;
  let proxy = null;
  let agent = null;
  try {
    relay = await pairedRelay({
      secret,
      deviceId,
      accountId,
      heartbeat: { intervalMs: 25, staleMs: 100 },
      routeTimeoutMs: 5_000,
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
    const bytes = () => {
      try {
        return readFileSync(target, "utf8");
      } catch {
        return "";
      }
    };
    const identity = labIdentity(accountId);

    // 1. Healthy baseline: a keyed mutation succeeds.
    const k1 = `row3-base-${seed}`;
    const base = await relay.router.call(identity, keyedAppend(deviceId, target, "line1\n", k1));
    if (base.status !== "success") throw new Error(`baseline append failed: ${JSON.stringify(base)}`);
    if (bytes() !== "line1\n") throw new Error(`baseline bytes wrong: ${JSON.stringify(bytes())}`);
    record.phases.baseline = true;

    // 2. Partition: an in-flight keyed mutation fails fast (never hangs),
    // and the fault demonstrably engages (bytes dropped both ways).
    proxy.setBlackhole(true);
    const dropsBefore = proxy.stats.agentToRelayDropped + proxy.stats.relayToAgentDropped;
    const k2 = `row3-part-${seed}`;
    const during = await relay.router.call(identity, keyedAppend(deviceId, target, "line2\n", k2));
    if (during.status !== "error") {
      throw new Error(`partitioned call must fail, saw: ${JSON.stringify(during)}`);
    }
    if (!["timeout", "disconnected"].includes(during.error?.code)) {
      throw new Error(`partitioned call must be timeout/disconnected, saw: ${JSON.stringify(during)}`);
    }
    const dropsAfter = proxy.stats.agentToRelayDropped + proxy.stats.relayToAgentDropped;
    if (dropsAfter <= dropsBefore) {
      throw new Error("blackhole never engaged: no bytes dropped during partition");
    }
    record.phases.partitionFailsFast = during.error.code;

    // 3. Heal: the same keyed mutation settles exactly once, whether it
    // executed before the partition or not. Bytes prove it either way.
    proxy.setBlackhole(false);
    await until(() => relay.router.isOnline(deviceId), {
      timeoutMs: 15_000,
      what: "agent online after heal",
    });
    const healed = await relay.router.call(identity, keyedAppend(deviceId, target, "line2\n", k2));
    if (healed.status !== "success") throw new Error(`healed retry failed: ${JSON.stringify(healed)}`);
    if (bytes() !== "line1\nline2\n") {
      throw new Error(`partition duplicated or lost the mutation: ${JSON.stringify(bytes())}`);
    }
    record.phases.healExactlyOnce = true;

    // 4. Unkeyed same-request retry across a second partition: the auto
    // key replays instead of duplicating.
    proxy.setBlackhole(true);
    const autoRequestId = randomUUID();
    const autoInvocation = labInvocation(deviceId, autoRequestId, "filesystem.append", {
      path: target,
      content: "line3\n",
    });
    const autoDuring = await relay.router.call(identity, autoInvocation);
    if (autoDuring.status !== "error") {
      throw new Error(`partitioned unkeyed call must fail, saw: ${JSON.stringify(autoDuring)}`);
    }
    proxy.setBlackhole(false);
    await until(() => relay.router.isOnline(deviceId), {
      timeoutMs: 15_000,
      what: "agent online after second heal",
    });
    const autoRetryInvocation = labInvocation(deviceId, autoRequestId, "filesystem.append", {
      path: target,
      content: "line3\n",
    });
    const autoHealed = await relay.router.call(identity, autoRetryInvocation);
    if (autoHealed.status !== "success") {
      throw new Error(`healed unkeyed retry failed: ${JSON.stringify(autoHealed)}`);
    }
    if (bytes() !== "line1\nline2\nline3\n") {
      throw new Error(`unkeyed retry duplicated or lost: ${JSON.stringify(bytes())}`);
    }
    record.phases.unkeyedRetryOnce = true;

    record.pass = true;
  } catch (error) {
    record.pass = false;
    record.fail = String(error?.message ?? error);
  } finally {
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
  console.log(`row3-partition: ${passed}/${records.length} seeds passed`);
  process.exit(passed === records.length ? 0 : 1);
}

await main();
