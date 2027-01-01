// Performance + resource measurements (§9): real tetherd (debug build)
// over stdio and through a real relay on loopback. Raw numbers only;
// no pass/fail certification. Linux numbers never certify Windows.
// Usage: node perf-measure.mjs [--append FILE]
import { randomUUID } from "node:crypto";
import { spawn } from "node:child_process";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { readFile } from "node:fs/promises";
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

function parseArgs(argv) {
  const args = { tetherdBin: DEFAULT_TETHERD_BIN, append: null };
  for (let i = 0; i < argv.length; i++) {
    const flag = argv[i];
    const value = argv[i + 1];
    if (flag === "--tetherd-bin") args.tetherdBin = value;
    else if (flag === "--append") args.append = value;
    else continue;
    i += 1;
  }
  return args;
}

function quantiles(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const pick = (q) => sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))];
  return {
    n: sorted.length,
    p50: pick(0.5),
    p95: pick(0.95),
    p99: pick(0.99),
    max: sorted[sorted.length - 1],
    min: sorted[0],
  };
}

function spawnStdio(bin, extraArgs = []) {
  const child = spawn(bin, ["--stdio-rpc", ...extraArgs], { stdio: ["pipe", "pipe", "pipe"] });
  const pending = new Map();
  let buffer = "";
  let readyAt = null;
  child.stderr.on("data", (chunk) => {
    if (chunk.toString("utf8").includes("TETHERPLANE_STDIO_READY_V1") && readyAt === null) {
      readyAt = performance.now();
    }
  });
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
    readyMs: (t0) => (readyAt === null ? null : readyAt - t0),
    call(capability, callArgs = {}) {
      const requestId = randomUUID();
      const envelope = {
        protocol_version: "1.0",
        request_id: requestId,
        device_id: "lab-device",
        principal_id: null,
        job_id: null,
        capability,
        arguments: callArgs,
        actor: { id: "perf-lab", kind: "ai_client" },
        session_id: null,
        response_mode: "compact",
        idempotency_key: null,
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

async function cpuSeconds(pid) {
  try {
    const stat = await readFile(`/proc/${pid}/stat`, "utf8");
    const fields = stat.trim().split(/\s+/);
    const utime = Number(fields[13]);
    const stime = Number(fields[14]);
    const hz = 100;
    return (utime + stime) / hz;
  } catch {
    return null;
  }
}

async function main() {
  const options = parseArgs(process.argv.slice(2));
  const out = {
    at: new Date().toISOString(),
    platform: process.platform,
    build: "debug",
    binary: options.tetherdBin,
  };

  // 1. Full-stack startup latency: spawn -> READY -> first status.
  {
    const readyMs = [];
    const firstCallMs = [];
    for (let i = 0; i < 20; i++) {
      const t0 = performance.now();
      const agent = spawnStdio(options.tetherdBin);
      await until(
        async () => {
          try {
            const status = await agent.call("device.status");
            return status.status === "success";
          } catch {
            return false;
          }
        },
        { timeoutMs: 15_000, what: "agent ready" },
      );
      const ready = agent.readyMs(t0);
      if (ready !== null) readyMs.push(Math.round(ready * 100) / 100);
      const t1 = performance.now();
      const status = await agent.call("device.status");
      if (status.status !== "success") throw new Error("startup status call failed");
      firstCallMs.push(Math.round((performance.now() - t1) * 100) / 100);
      await agent.close();
    }
    out.startupReadyMs = quantiles(readyMs);
    out.startupFirstCallMs = quantiles(firstCallMs);
    console.log(`startup ready: p50=${out.startupReadyMs.p50}ms p99=${out.startupReadyMs.p99}ms max=${out.startupReadyMs.max}ms (n=${readyMs.length})`);
  }

  // 2. Direct-agent op RTT (stdio): status + filesystem round-trips.
  {
    const root = mkdtempSync(path.join(os.tmpdir(), "perflab-rtt-"));
    const sandbox = path.join(root, "sandbox");
    const stateDir = path.join(root, "state");
    mkdirSync(sandbox, { recursive: true });
    const agent = spawnStdio(options.tetherdBin, ["--state-dir", stateDir, "--allow", sandbox]);
    try {
      await until(
        async () => {
          try {
            const status = await agent.call("device.status");
            return status.status === "success";
          } catch {
            return false;
          }
        },
        { timeoutMs: 15_000, what: "agent ready" },
      );
      const target = path.join(sandbox, "rtt.txt");
      const statusMs = [];
      const appendMs = [];
      for (let i = 0; i < 50; i++) {
        let t0 = performance.now();
        const status = await agent.call("device.status");
        if (status.status !== "success") throw new Error("rtt status failed");
        statusMs.push(Math.round((performance.now() - t0) * 100) / 100);
        t0 = performance.now();
        const appended = await agent.call("filesystem.append", { path: target, content: `rtt-${i}\n` });
        if (appended.status !== "success") throw new Error("rtt append failed");
        appendMs.push(Math.round((performance.now() - t0) * 100) / 100);
      }
      out.directStatusRttMs = quantiles(statusMs);
      out.directAppendRttMs = quantiles(appendMs);
      console.log(`direct status RTT: p50=${out.directStatusRttMs.p50}ms p99=${out.directStatusRttMs.p99}ms max=${out.directStatusRttMs.max}ms`);
      console.log(`direct append RTT: p50=${out.directAppendRttMs.p50}ms p99=${out.directAppendRttMs.p99}ms max=${out.directAppendRttMs.max}ms`);
    } finally {
      await agent.close().catch(() => undefined);
      rmSync(root, { recursive: true, force: true });
    }
  }

  // 3. Full-stack startup: agent spawn -> relay online -> first
  // routed call succeeds. This is the §9 <250 ms startup target.
  {
    const stackStartupMs = [];
    for (let i = 0; i < 10; i++) {
      const deviceId = "lab-device";
      const accountId = "account-a";
      const secret = `lab-perf-boot-${i}-x0123456789`;
      const bootRoot = mkdtempSync(path.join(os.tmpdir(), `perflab-boot-${i}-`));
      const bootState = path.join(bootRoot, "state");
      const bootSandbox = path.join(bootRoot, "sandbox");
      mkdirSync(bootSandbox, { recursive: true });
      const relay = await pairedRelay({
        secret,
        deviceId,
        accountId,
        heartbeat: { intervalMs: 100, staleMs: 400 },
        routeTimeoutMs: 30_000,
      });
      const proxy = await startProxy(relay.port);
      const t0 = performance.now();
      const agent = spawnAgent({
        bin: options.tetherdBin,
        proxyPort: proxy.port,
        deviceId,
        credential: secret,
        extraArgs: ["--state-dir", bootState, "--allow", bootSandbox],
      });
      try {
        await until(() => relay.router.isOnline(deviceId), {
          timeoutMs: 15_000,
          what: "agent online",
        });
        const first = await relay.router.call(
          labIdentity(accountId),
          labInvocation(deviceId, randomUUID()),
        );
        if (first.status !== "success") throw new Error("first routed call failed");
        stackStartupMs.push(Math.round((performance.now() - t0) * 100) / 100);
      } finally {
        await agent.kill().catch(() => undefined);
        await proxy.close().catch(() => undefined);
        await relay.close().catch(() => undefined);
        rmSync(bootRoot, { recursive: true, force: true });
      }
    }
    out.stackStartupMs = quantiles(stackStartupMs);
    console.log(
      `stack startup: p50=${out.stackStartupMs.p50}ms p99=${out.stackStartupMs.p99}ms max=${out.stackStartupMs.max}ms (n=${stackStartupMs.length})`,
    );
  }

  // 4. Full-stack RTT through relay + RSS/CPU under load.
  {
    const deviceId = "lab-device";
    const accountId = "account-a";
    const secret = "synthetic-isolated-lab-secret-not-real";
    const root = mkdtempSync(path.join(os.tmpdir(), "perflab-stack-"));
    const sandbox = path.join(root, "sandbox");
    const stateDir = path.join(root, "state");
    mkdirSync(sandbox, { recursive: true });
    const relay = await pairedRelay({
      secret,
      deviceId,
      accountId,
      heartbeat: { intervalMs: 100, staleMs: 400 },
      routeTimeoutMs: 30_000,
    });
    const proxy = await startProxy(relay.port);
    const agent = spawnAgent({
      bin: options.tetherdBin,
      proxyPort: proxy.port,
      deviceId,
      credential: secret,
      extraArgs: ["--state-dir", stateDir, "--allow", sandbox],
    });
    try {
      await until(() => relay.router.isOnline(deviceId), {
        timeoutMs: 15_000,
        what: "agent online",
      });
      await sleep(1_000);
      const identity = labIdentity(accountId);
      const rssAgentIdle = await agentRssKb(agent.pid);
      const rssRelayIdle = relayRssKb();
      const cpuBefore = await cpuSeconds(agent.pid);
      const target = path.join(sandbox, "stack.txt");
      const stackMs = [];
      const t0 = performance.now();
      for (let i = 0; i < 50; i++) {
        const invocation = labInvocation(deviceId, randomUUID(), "filesystem.append", {
          path: target,
          content: `stack-${i}\n`,
        });
        invocation.idempotency_key = `perf-stack-${i}`;
        const start = performance.now();
        const result = await relay.router.call(identity, invocation);
        stackMs.push(Math.round((performance.now() - start) * 100) / 100);
        if (result.status !== "success") throw new Error(`stack op ${i} failed: ${JSON.stringify(result)}`);
      }
      const wallS = (performance.now() - t0) / 1000;
      const cpuAfter = await cpuSeconds(agent.pid);
      const rssAgentActive = await agentRssKb(agent.pid);
      const rssRelayActive = relayRssKb();
      out.stackAppendRttMs = quantiles(stackMs);
      out.rssKb = {
        agentIdle: rssAgentIdle,
        agentActive: rssAgentActive,
        relayIdle: rssRelayIdle,
        relayActive: rssRelayActive,
      };
      out.agentCpu = {
        wallSeconds: Math.round(wallS * 100) / 100,
        cpuSeconds:
          cpuBefore === null || cpuAfter === null
            ? null
            : Math.round((cpuAfter - cpuBefore) * 100) / 100,
      };
      console.log(
        `stack append RTT: p50=${out.stackAppendRttMs.p50}ms p95=${out.stackAppendRttMs.p95}ms p99=${out.stackAppendRttMs.p99}ms max=${out.stackAppendRttMs.max}ms`,
      );
      console.log(
        `RSS KiB: agent idle=${rssAgentIdle} active=${rssAgentActive}; relay(proc) idle=${rssRelayIdle} active=${rssRelayActive}`,
      );
      console.log(`agent CPU: ${out.agentCpu.cpuSeconds}s over ${out.agentCpu.wallSeconds}s wall`);
    } finally {
      await agent.kill().catch(() => undefined);
      await proxy.close().catch(() => undefined);
      await relay.close().catch(() => undefined);
      rmSync(root, { recursive: true, force: true });
    }
  }

  if (options.append) appendFileSync(options.append, `${JSON.stringify({ oracle: "perf", ...out })}\n`);
  console.log(JSON.stringify(out));
}

await main();
