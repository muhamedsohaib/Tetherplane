import assert from "node:assert/strict";
import test from "node:test";
import http from "node:http";

import { startExtensionPairingBroker } from "../src/pairing.ts";

const extensionId = "abcdefghijklmnopabcdefghijklmnop";
const extensionOrigin = `chrome-extension://${extensionId}`;

test("pairing broker rejects ordinary web origins without disclosing token", async () => {
  const broker = await startExtensionPairingBroker({
    launchToken: "test-launch-token",
    bridgeUrl: "ws://127.0.0.1:8123",
    port: 0,
  });

  try {
    const response = await fetch(broker.url + "/pair", {
      method: "POST",
      headers: {
        origin: "https://attacker.example",
        "content-type": "application/json",
      },
      body: JSON.stringify({
        extension_id: extensionId,
      }),
    });

    assert.equal(response.status, 403);
    assert.doesNotMatch(await response.text(), /test-launch-token/);
  } finally {
    await broker.close();
  }
});

test("pairing broker returns launch config once to matching extension origin", async () => {
  const paired: string[] = [];
  const broker = await startExtensionPairingBroker({
    launchToken: "test-launch-token",
    bridgeUrl: "ws://127.0.0.1:8123",
    port: 0,
    onPaired: (id) => {
      paired.push(id);
    },
  });

  try {
    const first = await fetch(broker.url + "/pair", {
      method: "POST",
      headers: {
        origin: extensionOrigin,
        "content-type": "application/json",
      },
      body: JSON.stringify({
        extension_id: extensionId,
      }),
    });

    assert.equal(first.status, 200);
    assert.deepEqual(await first.json(), {
      bridge_url: "ws://127.0.0.1:8123",
      launch_token: "test-launch-token",
    });
    assert.deepEqual(paired, [extensionId]);

    const second = await fetch(broker.url + "/pair", {
      method: "POST",
      headers: {
        origin: extensionOrigin,
        "content-type": "application/json",
      },
      body: JSON.stringify({
        extension_id: extensionId,
      }),
    });

    assert.equal(second.status, 410);
    assert.doesNotMatch(await second.text(), /test-launch-token/);
  } finally {
    await broker.close();
  }
});

test("pairing broker rejects mismatched extension id", async () => {
  const broker = await startExtensionPairingBroker({
    launchToken: "test-launch-token",
    bridgeUrl: "ws://127.0.0.1:8123",
    port: 0,
  });

  try {
    const response = await fetch(broker.url + "/pair", {
      method: "POST",
      headers: {
        origin: extensionOrigin,
        "content-type": "application/json",
      },
      body: JSON.stringify({
        extension_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      }),
    });

    assert.equal(response.status, 403);
  } finally {
    await broker.close();
  }
});

test("pairing broker atomically consumes a single response across overlapping requests", { timeout: 10_000 }, async () => {
  const paired: string[] = [];
  const token = "fixture-pairing-token";
  const broker = await startExtensionPairingBroker({
    launchToken: token,
    bridgeUrl: "ws://127.0.0.1:8123",
    port: 0,
    expectedExtensionId: extensionId,
    onPaired: (id) => { paired.push(id); },
  });
  const body = JSON.stringify({ extension_id: extensionId });
  function partialRequest() {
    let request: http.ClientRequest;
    const response = new Promise<{ status: number; body: string }>((resolve, reject) => {
      request = http.request(broker.url + "/pair", {
        method: "POST",
        headers: {
          origin: extensionOrigin,
          "content-type": "application/json",
          "content-length": Buffer.byteLength(body),
        },
      }, (res) => {
        let text = "";
        res.setEncoding("utf8");
        res.on("data", (chunk: string) => { text += chunk; });
        res.on("end", () => resolve({ status: res.statusCode ?? 0, body: text }));
      });
      request.once("error", reject);
      request.setTimeout(3_000, () => request.destroy(new Error("fixture timeout")));
      request.write(body.slice(0, 5));
    });
    return { finish: () => request.end(body.slice(5)), response };
  }
  try {
    const first = partialRequest();
    const second = partialRequest();
    await new Promise((resolve) => setTimeout(resolve, 150));
    first.finish();
    second.finish();
    const responses = await Promise.all([first.response, second.response]);
    assert.deepEqual(responses.map((r) => r.status).sort(), [200, 410]);
    const rejected = responses.find((r) => r.status === 410);
    assert.ok(rejected);
    assert.doesNotMatch(rejected.body, /fixture-pairing-token/);
    assert.deepEqual(paired, [extensionId]);
  } finally {
    await broker.close();
  }
});

test("closing the pairing broker cannot hang on an incomplete local request", { timeout: 10_000 }, async () => {
  const broker = await startExtensionPairingBroker({
    launchToken: "fixture-pairing-token",
    bridgeUrl: "ws://127.0.0.1:8123",
    port: 0,
    expectedExtensionId: extensionId,
  });
  const request = http.request(broker.url + "/pair", {
    method: "POST",
    headers: {
      origin: extensionOrigin,
      "content-type": "application/json",
      "content-length": 100,
    },
  });
  request.on("error", () => undefined);
  request.write("{");
  try {
    await new Promise((resolve) => setTimeout(resolve, 100));
    const closed = await Promise.race([
      broker.close().then(() => true),
      new Promise<false>((resolve) => setTimeout(() => resolve(false), 2_000)),
    ]);
    assert.equal(closed, true, "broker shutdown must not wait for partial request");
  } finally {
    request.destroy();
    await broker.close();
  }
});
