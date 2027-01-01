import { startBrowserRpcServer, BrowserBridgeService, HotSwappableBrowserBackend } from "./dist/rpc-server.js";
import { startExtensionBridgeServer } from "./dist/extension-session.js";
import { ExtensionBrowserBackend } from "./dist/extension-backend.js";
import { startExtensionPairingBroker } from "./dist/pairing.js";
import { readFileSync } from "node:fs";

function port(name, fallback) {
  const p = Number(process.env[name] ?? fallback);
  if (!Number.isInteger(p) || p < 1 || p > 65535) throw new Error("invalid browser port");
  return p;
}
function requiredFile(name) {
  const path = process.env[name];
  if (!path) throw new Error("required browser configuration missing");
  const value = readFileSync(path, "utf8").trim();
  if (!value) throw new Error("required browser configuration empty");
  return value;
}
const rpcPort = port("TETHERPLANE_BROWSER_RPC_PORT", 17657);
const pairingPort = port("TETHERPLANE_EXTENSION_PAIRING_PORT", 17656);
const wsPort = port("TETHERPLANE_EXTENSION_WS_PORT", 17658);
if (new Set([rpcPort,pairingPort,wsPort]).size !== 3) throw new Error("browser ports must be distinct");
const token = requiredFile("TETHERPLANE_BROWSER_TOKEN_FILE");
const launchToken = requiredFile("TETHERPLANE_BROWSER_LAUNCH_TOKEN_FILE");
const expectedId = requiredFile("TETHERPLANE_BROWSER_EXTENSION_ID_FILE");
if (!/^[a-p]{32}$/.test(expectedId)) throw new Error("invalid pinned extension identity");
const hot = new HotSwappableBrowserBackend(null);
let rpc, bridge, broker, client, stopping = false;
let stopResolve;
const stopped = new Promise(resolve => { stopResolve = resolve; });
function stop() { stopping = true; stopResolve(null); }
process.once("SIGINT", stop);
process.once("SIGTERM", stop);
try {
  bridge = await startExtensionBridgeServer({ launchToken, port: wsPort, expectedExtensionId: expectedId });
  rpc = await startBrowserRpcServer({ service: new BrowserBridgeService({backend:hot}), token, host:"127.0.0.1", port:rpcPort });
  console.log("BROWSER_RPC_READY", rpc.address);
  console.log("EXTENSION_BRIDGE_READY", bridge.url);
  while (!stopping) {
    broker = await startExtensionPairingBroker({ launchToken, bridgeUrl: bridge.url, port: pairingPort, expectedExtensionId: expectedId });
    console.log("AUTH_PAIRING_READY", broker.url + "/pair");
    client = await Promise.race([bridge.waitForAuthenticatedClient(), stopped]);
    if (!client || stopping) break;
    await broker.close();
    broker = undefined;
    if (client.extension_id !== expectedId) { client.close(); throw new Error("extension pin mismatch"); }
    hot.attach(new ExtensionBrowserBackend({ transport:client, pollIntervalMs:20 }));
    console.log("EXTENSION_AUTHENTICATED", client.extension_id);
    await Promise.race([client.closed, stopped]);
    hot.detach();
    if (!stopping) console.log("EXTENSION_DISCONNECTED");
    client = undefined;
  }
} finally {
  hot.detach();
  client?.close();
  await broker?.close().catch(() => {});
  await rpc?.close().catch(() => {});
  await bridge?.close().catch(() => {});
}
