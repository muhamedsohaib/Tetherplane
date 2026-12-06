import { generateKeyPairSync, sign } from "node:crypto";
import assert from "node:assert/strict";
import { spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { createConnection, createServer, type Socket } from "node:net";
import {
  mkdtemp,
  mkdir,
  readFile,
  rm,
  writeFile,
} from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import test from "node:test";

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import {
  StreamableHTTPClientTransport,
} from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import {
  RelayServer,
  StaticClientAuthenticator,
  OidcClientAuthenticator,
  hashDeviceCredential,
} from "@tetherplane/relay";

for (const authMode of ["static", "oidc"] as const) test(`${authMode} black-box remote plane preserves local authority across pairing routing reconnect idempotency and revocation`, async () => {
  const here = path.dirname(fileURLToPath(import.meta.url));
  const repoRoot = path.resolve(here, "..", "..");
  const temp = await mkdtemp(
    path.join(os.tmpdir(), "tetherplane-remote-e2e-"),
  );
  const allowedRoot = path.join(temp, "allowed");
  const outsideRoot = path.join(temp, "outside");
  const stateDir = path.join(temp, "agent-state");
  const relayState = path.join(temp, "relay-devices.json");
  const credentialFile = path.join(temp, "device-credential.txt");
  const principalFile = path.join(temp, "principal.json");
  const executable =
    process.platform === "win32" ? "tetherd.exe" : "tetherd";
  const tetherdPath = path.join(
    repoRoot,
    "target",
    "debug",
    executable,
  );
  const deviceSecret =
    "remote-e2e-device-secret-32-characters-minimum";

  await mkdir(allowedRoot, { recursive: true });
  await mkdir(outsideRoot, { recursive: true });
  await mkdir(stateDir, { recursive: true });
  const outsideFile = path.join(outsideRoot, "outside.txt");
  await writeFile(outsideFile, "outside-secret", "utf8");
  await writeFile(credentialFile, deviceSecret, "utf8");
  await writeFile(
    principalFile,
    JSON.stringify(
      {
        // The local profile is a ceiling for this exact authenticated owner.
        // Relay ingress must reject a different bound principal, not rewrite it.
        principal_id: "human:account-a",
        authentication: "local_process_binding",
        allowed_devices: ["Leno"],
        allowed_capabilities: [
          "device.status",
          "device.capabilities",
          "filesystem.read",
          "filesystem.write",
          "filesystem.append",
          "filesystem.info",
          "audit.read",
        ],
        allowed_roots: [allowedRoot],
      },
      null,
      2,
    ),
    "utf8",
  );

  const keys = generateKeyPairSync("rsa", { modulusLength: 2048 });
  const issuer = "https://identity.example/";
  const audience = "https://relay.example/mcp";
  const accessToken = (subject: string, clientId: string, scope = "tetherplane:access") => {
    const header = Buffer.from(JSON.stringify({ alg: "RS256" })).toString("base64url");
    const claims = Buffer.from(JSON.stringify({ iss: issuer, aud: audience, sub: subject, azp: clientId, exp: Math.floor(Date.now()/1000)+300, scope })).toString("base64url");
    const input = `${header}.${claims}`;
    return `${input}.${sign("RSA-SHA256", Buffer.from(input), keys.privateKey).toString("base64url")}`;
  };
  const tokenA = authMode === "oidc" ? accessToken("owner-a", "client-a") : "remote-client-token-a";
  const tokenB = authMode === "oidc" ? accessToken("owner-b", "client-b") : "remote-client-token-b";
  const relay = await RelayServer.create({
    stateFile: relayState,
    ...(authMode === "oidc" ? { oauth: { resource: audience, issuer, scopes: ["tetherplane:access"] } } : {}),
    authenticator: authMode === "oidc" ? new OidcClientAuthenticator({
      issuer, audience, jwksUri: "https://identity.example/jwks", scopes: ["tetherplane:access"],
      bindings: [
        { subject: "owner-a", clientId: "client-a", accountId: "account-a", principalId: "human:account-a" },
        { subject: "owner-b", clientId: "client-b", accountId: "account-b", principalId: "human:account-b" },
      ],
    }, async () => keys.publicKey) : new StaticClientAuthenticator([
      {
        token: tokenA,
        accountId: "account-a",
        clientId: "client-a",
        principalId: "human:account-a",
      },
      {
        token: tokenB,
        accountId: "account-b",
        clientId: "client-b",
        principalId: "human:account-b",
      },
    ]),
    allowInsecureLocalhost: true,
    routeTimeoutMs: 3_000,
  });
  const address = await relay.listen({
    host: "127.0.0.1",
    port: 0,
  });

  let transport: Awaited<ReturnType<typeof loopbackTransportFixture>> | null = null;
  let child: ChildProcess | null = null;
  let clientA: Client | null = null;
  let clientB: Client | null = null;

  try {
    const started = await jsonRequest(
      address.httpUrl,
      "/pair/start",
      {
        method: "POST",
        body: {
          deviceId: "Leno",
          credentialHash: hashDeviceCredential(deviceSecret),
        },
      },
    );
    assert.equal(started.status, 200);
    assert.equal(
      await relay.registry.authenticateDevice(
        "Leno",
        deviceSecret,
      ),
      null,
    );

    const approved = await jsonRequest(
      address.httpUrl,
      "/pair/approve",
      {
        method: "POST",
        token: tokenA,
        body: { userCode: started.body.userCode },
      },
    );
    assert.equal(approved.status, 200);
    assert.equal(approved.body.accountId, "account-a");

    transport = await loopbackTransportFixture(address.deviceWsUrl);
    const stderr: string[] = [];
    child = spawn(
      tetherdPath,
      [
        "--relay-url",
        transport.url,
        "--relay-allow-insecure-localhost",
        "--device-id",
        "Leno",
        "--device-credential-file",
        credentialFile,
        "--allow",
        allowedRoot,
        "--principal-profile",
        principalFile,
        "--state-dir",
        stateDir,
      ],
      {
        cwd: repoRoot,
        stdio: ["ignore", "ignore", "pipe"],
        windowsHide: true,
      },
    );
    child.stderr?.setEncoding("utf8");
    child.stderr?.on("data", (chunk) => stderr.push(String(chunk)));

    await until(
      () => currentPolicyConfirmed(relay, "Leno"),
      6_000,
      () => childStateError(child, stderr),
    );

    clientA = await connectRemoteClient(
      address.mcpUrl,
      tokenA,
      "remote-account-a",
      authMode === "oidc",
      authMode === "oidc" ? accessToken("owner-a", "client-a", "") : undefined,
    );
    clientB = await connectRemoteClient(
      address.mcpUrl,
      tokenB,
      "remote-account-b",
    );

    const remoteFile = path.join(allowedRoot, "remote.txt");
    const writeResult = await clientA.callTool({
      name: "files",
      arguments: {
        op: "write",
        device: "Leno",
        args: {
          path: remoteFile,
          content: "base\n",
        },
      },
    });
    assert.equal(writeResult.isError, undefined, JSON.stringify((writeResult.structuredContent as Record<string, unknown> | undefined)?.error ?? null));

    const readResult = await clientA.callTool({
      name: "files",
      arguments: {
        op: "read",
        device: "Leno",
        args: { path: remoteFile },
      },
    });
    assert.equal(readResult.isError, undefined);
    assert.equal(
      String(structured(readResult).content),
      "base\n",
    );

    const deniedOutside = await clientA.callTool({
      name: "files",
      arguments: {
        op: "read",
        device: "Leno",
        args: { path: outsideFile },
      },
    });
    assert.equal(deniedOutside.isError, true);
    assert.equal(
      errorCode(deniedOutside),
      "permission_denied",
    );

    const crossAccount = await clientB.callTool({
      name: "device",
      arguments: {
        op: "status",
        device: "Leno",
      },
    });
    assert.equal(crossAccount.isError, true);
    assert.equal(errorCode(crossAccount), "permission_denied");

    const wrongDevice = await clientA.callTool({
      name: "device",
      arguments: {
        op: "status",
        device: "Surface",
      },
    });
    assert.equal(wrongDevice.isError, true);
    assert.equal(
      errorCode(wrongDevice),
      "capability_unavailable",
    );

    const appendArguments = {
      name: "files",
      arguments: {
        op: "append",
        device: "Leno",
        idempotency_key: "remote-e2e-append-once",
        args: {
          path: remoteFile,
          content: "once\n",
        },
      },
    } as const;
    const firstAppend = await clientA.callTool(appendArguments);
    assert.equal(firstAppend.isError, undefined);
    assert.equal(
      await readFile(remoteFile, "utf8"),
      "base\nonce\n",
    );

    const auditPath = path.join(
      stateDir,
      "audit",
      "events.jsonl",
    );
    await until(async () => {
      try {
        return (await readFile(auditPath, "utf8")).includes(
          '"capability":"filesystem.write"',
        );
      } catch {
        return false;
      }
    });
    const events = (await readFile(auditPath, "utf8"))
      .trim()
      .split(/\r?\n/)
      .filter(Boolean)
      .map(
        (line) =>
          JSON.parse(line) as {
            principal_id: string | null;
            actor: { id: string };
            capability: string;
          },
      );
    const writeAudit = events.find(
      (event) => event.capability === "filesystem.write",
    );
    assert.ok(writeAudit);
    assert.equal(
      writeAudit.principal_id,
      "human:account-a",
    );
    assert.equal(writeAudit.actor.id, "client-a");

    // Drop only this fixture's TCP transport, without sending the
    // authentication-fatal 4001 close reserved for credential revocation.
    // Hold the transport down until the old generation is disconnected.
    transport.drop();
    await until(() => !relay.router.isOnline("Leno"));
    assert.ok(await relay.registry.authenticateDevice("Leno", deviceSecret));
    transport.resume();
    await until(
      () => currentPolicyConfirmed(relay, "Leno"),
      7_000,
      () => childStateError(child, stderr),
    );
    assert.equal(child.exitCode, null);

    // Replay the same idempotency key only after a fresh generation ACK.
    const replayedAppend = await clientA.callTool(appendArguments);
    assert.equal(replayedAppend.isError, undefined);
    assert.equal(
      await readFile(remoteFile, "utf8"),
      "base\nonce\n",
      "same idempotency key after reconnect must not duplicate append",
    );

    const revoked = await jsonRequest(
      address.httpUrl,
      "/devices/Leno/revoke",
      {
        method: "POST",
        token: tokenA,
        body: {},
      },
    );
    assert.equal(revoked.status, 200);
    await until(() => !relay.router.isOnline("Leno"));
    assert.equal(
      await relay.registry.authenticateDevice(
        "Leno",
        deviceSecret,
      ),
      null,
    );

    await waitForExit(child, 7_000);
    assert.equal(
      child.exitCode,
      4,
      "actual credential revocation must terminate with the auth-fatal exit code",
    );
  } finally {
    await clientB?.close().catch(() => undefined);
    await clientA?.close().catch(() => undefined);
    if (child && child.exitCode === null) {
      child.kill();
      await once(child, "exit").catch(() => undefined);
    }
    await transport?.close();
    await relay.close();
    await rm(temp, { recursive: true, force: true });
  }
});

function currentPolicyConfirmed(relay: RelayServer, deviceId: string): boolean {
  const binding = relay.registry.getDevice(deviceId);
  const record = relay.policyStore.getRecord(deviceId);
  return Boolean(
    binding && record && relay.router.isOnline(deviceId) &&
    relay.policyStore.formatDeviceOverview(binding, record).confirmedByDevice,
  );
}

// Test-only, loopback-bound fault injection. Never touch the production
// gateway's revocation API merely to simulate a transient network failure.
async function loopbackTransportFixture(upstreamUrl: string) {
  const url = new URL(upstreamUrl);
  assert.equal(url.protocol, "ws:");
  assert.equal(url.hostname, "127.0.0.1");
  const port = Number(url.port);
  assert.ok(Number.isInteger(port) && port > 0);
  const sockets = new Set<Socket>();
  let accepting = true;
  const destroyAll = () => {
    for (const socket of sockets) socket.destroy();
  };
  const server = createServer((downstream) => {
    if (!accepting) {
      downstream.destroy();
      return;
    }
    const upstream = createConnection({ host: "127.0.0.1", port });
    sockets.add(downstream);
    sockets.add(upstream);
    const closePair = () => {
      sockets.delete(downstream);
      sockets.delete(upstream);
      downstream.destroy();
      upstream.destroy();
    };
    downstream.on("error", closePair);
    upstream.on("error", closePair);
    downstream.once("close", closePair);
    upstream.once("close", closePair);
    downstream.pipe(upstream);
    upstream.pipe(downstream);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const listening = server.address();
  assert.ok(listening && typeof listening !== "string");
  url.port = String(listening.port);
  return {
    url: url.toString(),
    drop() {
      accepting = false;
      destroyAll();
    },
    resume() {
      accepting = true;
    },
    async close() {
      accepting = false;
      destroyAll();
      await new Promise<void>((resolve, reject) =>
        server.close((error) => error ? reject(error) : resolve()),
      );
    },
  };
}

async function connectRemoteClient(
  mcpUrl: string,
  token: string,
  name: string,
  discoverBeforeLinking = false,
  staleToken?: string,
): Promise<Client> {
  let linked = !discoverBeforeLinking;
  const transport = new StreamableHTTPClientTransport(
    new URL(mcpUrl),
    {
      fetch: (url, init) => {
        const headers = new Headers(init?.headers);
        if (linked) headers.set("authorization", `Bearer ${token}`);
        else if (staleToken) headers.set("authorization", `Bearer ${staleToken}`);
        return fetch(url, { ...init, headers });
      },
    },
  );
  const client = new Client(
    { name, version: "0.1.0" },
    { capabilities: {} },
  );
  await client.connect(transport as never);
  if (discoverBeforeLinking) {
    try {
      const session = transport.sessionId;
      assert.ok(session);
      const listed = await client.listTools();
      assert.deepEqual(listed.tools.map(tool => tool.name).sort(), ["batch", "browser", "desktop", "device", "files", "process"]);
      for (const tool of listed.tools) assert.deepEqual(tool._meta?.securitySchemes, [{ type: "oauth2", scopes: ["tetherplane:access"] }]);
      const denied = await client.callTool({ name: "device", arguments: { op: "status", device: "Leno" } });
      assert.equal(denied.isError, true);
      assert.ok(denied._meta?.["mcp/www_authenticate"]);
      linked = true;
      const authorized = await client.callTool({ name: "device", arguments: { op: "status", device: "Leno" } });
      assert.equal(authorized.isError, undefined, JSON.stringify((authorized.structuredContent as Record<string, unknown> | undefined)?.error ?? null));
      assert.equal(transport.sessionId, session);
    } catch (error) {
      await client.close();
      throw error;
    }
  }
  return client;
}

function structured(
  result: Awaited<ReturnType<Client["callTool"]>>,
): Record<string, any> {
  assert.ok(result.structuredContent);
  return result.structuredContent as Record<string, any>;
}

function errorCode(
  result: Awaited<ReturnType<Client["callTool"]>>,
): string {
  const body = structured(result);
  return String(
    (
      body.error as {
        code?: unknown;
      }
    )?.code ?? "",
  );
}

async function jsonRequest(
  base: string,
  pathname: string,
  options: {
    method: "POST";
    token?: string;
    body: Record<string, unknown>;
  },
): Promise<{
  status: number;
  body: Record<string, any>;
}> {
  const response = await fetch(base + pathname, {
    method: options.method,
    headers: {
      accept: "application/json",
      "content-type": "application/json",
      ...(options.token
        ? { authorization: `Bearer ${options.token}` }
        : {}),
    },
    body: JSON.stringify(options.body),
  });
  const text = await response.text();
  return {
    status: response.status,
    body: text
      ? (JSON.parse(text) as Record<string, any>)
      : {},
  };
}

async function until(
  predicate: () => boolean | Promise<boolean>,
  timeoutMs = 3_000,
  onWait?: () => void,
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (!(await predicate())) {
    onWait?.();
    if (Date.now() >= deadline) {
      throw new Error("timed out waiting for remote-plane state");
    }
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
}

function childStateError(
  child: ChildProcess | null,
  stderr: string[],
): void {
  if (!child || child.exitCode === null) return;
  throw new Error(
    `tetherd exited early with ${child.exitCode}: ${stderr.join("")}`,
  );
}

async function waitForExit(
  child: ChildProcess,
  timeoutMs: number,
): Promise<void> {
  if (child.exitCode !== null) return;
  await Promise.race([
    once(child, "exit").then(() => undefined),
    new Promise<never>((_resolve, reject) => {
      setTimeout(
        () => reject(new Error("timed out waiting for tetherd exit")),
        timeoutMs,
      );
    }),
  ]);
}
