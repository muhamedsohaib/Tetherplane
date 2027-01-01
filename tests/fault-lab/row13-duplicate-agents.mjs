// Row-13 duplicate-agent oracle: two real tetherd processes share one
// device id behind a counting proxy. Before close-code-aware reconnect,
// both retried a supersede (4000) on a fixed 2 s delay and flapped the
// connection in lockstep forever. After the fix, a superseded agent
// yields with a long growing backoff, so one agent holds the connection
// stably while the loser retries rarely. Ground truth is TCP connection
// count to the relay, never the agents' own claims.
// Usage: node row13-duplicate-agents.mjs [--seeds N] [--seed-offset K]
//   [--tetherd-bin PATH] [--append FILE]
import { randomUUID } from "node:crypto";
import { appendFileSync } from "node:fs";

import {
  DEFAULT_TETHERD_BIN,
  labIdentity,
  labInvocation,
  pairedRelay,
  sleep,
  spawnAgent,
  startProxy,
  until,
} from "./harness.mjs";

const WINDOW_MS = 20_000;
const SAMPLE_MS = 1_000;
// Fixed binary oracle: initial 2 connections plus rare loser retries
// (first yield 7.5-15 s, then growing). Lockstep 2 s flapping from two
// agents produces ~20 connections in the same window.
const MAX_CONNECTIONS = 6;
const MIN_SUCCESSES = 15;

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
  const secret = `lab-duplicate-credential-${seed}-x`;
  const record = { oracle: "row13-duplicate-agents", seed, pass: false, phases: {} };
  let relay = null;
  let proxy = null;
  let agentA = null;
  let agentB = null;
  try {
    relay = await pairedRelay({
      secret,
      deviceId,
      accountId,
      heartbeat: { intervalMs: 25, staleMs: 100 },
      routeTimeoutMs: 5_000,
    });
    proxy = await startProxy(relay.port);
    const spawnArgs = {
      bin: options.tetherdBin,
      proxyPort: proxy.port,
      deviceId,
      credential: secret,
    };
    agentA = spawnAgent(spawnArgs);
    // Stagger the duplicate so the first agent is established; the
    // duplicate's arrival must supersede exactly once, not flap.
    await until(() => relay.router.isOnline(deviceId), {
      timeoutMs: 15_000,
      what: "first agent online",
    });
    await sleep(500);
    agentB = spawnAgent(spawnArgs);
    await sleep(500);

    const identity = labIdentity(accountId);
    let successes = 0;
    let samples = 0;
    const deadline = Date.now() + WINDOW_MS;
    while (Date.now() < deadline) {
      samples += 1;
      try {
        const result = await relay.router.call(
          identity,
          labInvocation(deviceId, randomUUID(), "device.status", {}),
        );
        if (result.status === "success") successes += 1;
      } catch {
        // Counted as a miss below via the success threshold.
      }
      await sleep(SAMPLE_MS);
    }

    record.phases.connections = proxy.stats.connections;
    record.phases.samples = samples;
    record.phases.successes = successes;
    if (proxy.stats.connections > MAX_CONNECTIONS) {
      throw new Error(
        `duplicate agents flapped: ${proxy.stats.connections} relay connections in 20 s (max ${MAX_CONNECTIONS})`,
      );
    }
    if (successes < MIN_SUCCESSES) {
      throw new Error(`device not served during duplication: ${successes}/${samples} successes`);
    }
    // No agent may have exited: yielding is backoff, not death (owned
    // sessions stay valid in the losing process).
    if (agentA.exit.t !== null || agentB.exit.t !== null) {
      throw new Error("an agent process exited instead of yielding with backoff");
    }
    record.phases.bothAlive = true;
    record.pass = true;
  } catch (error) {
    record.pass = false;
    record.fail = String(error?.message ?? error);
  } finally {
    if (agentA) await agentA.kill().catch(() => undefined);
    if (agentB) await agentB.kill().catch(() => undefined);
    if (proxy) await proxy.close().catch(() => undefined);
    if (relay) await relay.close().catch(() => undefined);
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
    console.log(`seed=${seed} ${record.pass ? "PASS" : "FAIL"} ${record.pass ? `connections=${record.phases.connections} successes=${record.phases.successes}/${record.phases.samples}` : `fail=${record.fail ?? "unknown"}`}`);
  }
  const passed = records.filter((r) => r.pass).length;
  console.log(`row13-duplicate-agents: ${passed}/${records.length} seeds passed`);
  process.exit(passed === records.length ? 0 : 1);
}

await main();
