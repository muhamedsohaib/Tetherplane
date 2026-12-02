import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { readFileSync, existsSync } from "node:fs";
import { join } from "node:path";
import { createHash } from "node:crypto";
const extRoot = join(import.meta.dirname, "..", "extension", "browser");
const hostRoot = join(import.meta.dirname, "..", "packaging", "browser-host");
describe("installed-package completeness", () => {
  it("manifest declares pair.html and icons", () => {
    const m = JSON.parse(readFileSync(join(extRoot, "manifest.json"), "utf8"));
    assert.equal(m.action.default_popup, "pair.html");
    assert.ok(m.icons["16"] && m.icons["48"] && m.icons["128"]);
    assert.ok(m.action.default_icon["16"]);
  });
  it("all required popup assets exist", () => {
    for (const f of ["pair.html", "dist/background.js", "dist/pair.js", "icons/icon16.png", "icons/icon48.png", "icons/icon128.png", "manifest.json"]) {
      assert.ok(existsSync(join(extRoot, f)), `missing ${f}`);
    }
  });
  it("pair.html contains all required selectors", () => {
    const html = readFileSync(join(extRoot, "pair.html"), "utf8");
    const ids = ["pair-title","pair-local","status","pair-form","bridge-url","launch-token","share-title","share-ttl","share-navigate","share-upload","share-current","detach-current","share-status"];
    for (const id of ids) assert.ok(html.includes(`id="${id}"`), `missing #${id}`);
  });
  it("pair.js expects 17656 pairing endpoint", () => {
    const src = readFileSync(join(extRoot, "src", "local-pairing.ts"), "utf8");
    assert.ok(src.includes("17656/pair"), "pairing endpoint must be 17656");
  });
  it("host.mjs uses 17657 RPC, 17658 extension WS, 17656 pairing broker", () => {
    const host = readFileSync(join(hostRoot, "host.mjs"), "utf8");
    assert.ok(host.includes("17657"), "RPC 17657");
    assert.ok(host.includes("17658"), "extension WS 17658");
    assert.ok(host.includes("17656"), "pairing 17656");
    assert.ok(host.includes("startExtensionPairingBroker"), "must start pairing broker");
    assert.ok(host.includes("startExtensionBridgeServer"), "must start extension bridge");
    assert.ok(host.includes("startBrowserRpcServer"), "must start RPC");
  });
  it("verified archives contain the complete extension and pinned host runtime", () => {
    const packageDir = process.env.TETHERPLANE_BROWSER_PACKAGE_DIR;
    assert.ok(packageDir, "run scripts/package-browser.ps1 and set TETHERPLANE_BROWSER_PACKAGE_DIR");
    const manifest = JSON.parse(readFileSync(join(packageDir, "browser-package-manifest.json"), "utf8"));
    assert.equal(manifest.wsVersion, "8.21.3");
    assert.equal(manifest.archives.length, 2);
    const expectedExt = ["manifest.json", "pair.html", "dist/background.js", "dist/pair.js", "icons/icon16.png", "icons/icon48.png", "icons/icon128.png"];
    for (const item of manifest.archives) {
      assert.ok(item.name === "extension-host.zip" || item.name === "browser-host.zip");
      const bytes = readFileSync(join(packageDir, item.name));
      assert.equal(createHash("sha256").update(bytes).digest("hex").toUpperCase(), item.sha256);
      const names = item.entries.map((entry: {path:string}) => entry.path);
      assert.equal(new Set(names).size, names.length);
      if (item.name === "extension-host.zip") {
        assert.deepEqual([...names].sort(), [...expectedExt].sort());
        for (const entry of item.entries) {
          const original = readFileSync(join(extRoot, entry.path));
          assert.equal(createHash("sha256").update(original).digest("hex").toUpperCase(), entry.sha256);
        }
      } else {
        for (const required of ["host.mjs", "package.json", "dist/rpc-server.js", "dist/extension-session.js", "dist/extension-backend.js", "dist/pairing.js", "node_modules/ws/package.json", "node_modules/ws/LICENSE", "node_modules/ws/wrapper.mjs", "node_modules/ws/lib/websocket.js"]) {
          assert.ok(names.includes(required), "missing host archive entry " + required);
        }
      }
    }
  });
});
