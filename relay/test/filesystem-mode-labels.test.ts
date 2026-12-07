import assert from "node:assert/strict";
import test from "node:test";
import { runInNewContext } from "node:vm";
import { renderControlPortalHtml } from "../src/portal/portal-ui.ts";

type Node = { text: string; children: Node[]; appendChild(child: Node): void };
function renderModeText(dev: Record<string, unknown>): string {
  const html = renderControlPortalHtml("token", true);
  const start = html.indexOf("function buildFilesystemSection(dev)");
  const end = html.indexOf("function renderOverview(data)", start);
  assert.ok(start >= 0 && end > start, "filesystem renderer missing");
  function createEl(_tag: string, props: Record<string, unknown> = {}, children: Node[] = []): Node {
    return {
      text: typeof props.text === "string" ? props.text : "",
      children: [...children],
      appendChild(child) { this.children.push(child); },
    };
  }
  const tree = runInNewContext(html.slice(start, end) + "\nbuildFilesystemSection(dev);", {
    dev, createEl, portalReadOnly: true, openFilesystemDevices: new Set(),
    FS_ACCESS_LABELS: {}, FS_STATUS_LABELS: {},
  }, {timeout: 500}) as Node;
  const flatten = (node: Node): string => [node.text, ...node.children.map(flatten)].join("\n");
  return flatten(tree);
}

function device(mode: string, overrides: Record<string, unknown> = {}, fsOverrides: Record<string, unknown> = {}) {
  return {
    deviceId: "synthetic-test", online: true, confirmedByDevice: true,
    syncStatus: "applied", desiredRevision: 7, appliedRevision: 7,
    filesystemAccess: {
      supported: true, requested: [], filesystemMode: mode,
      unrestrictedWithinCeiling: mode === "unrestricted",
      evidenceState: "current", evidenceRevision: 7, reportedFilesystemMode: mode,
      ...fsOverrides,
    }, ...overrides,
  };
}

for (const mode of ["restricted", "unrestricted"]) {
  test("filesystem mode " + mode + " is explicitly requested until confirmed", () => {
    const pending = [
      device(mode, {online: false}),
      device(mode, {confirmedByDevice: false}),
      device(mode, {syncStatus: "pending"}),
      device(mode, {appliedRevision: 6}),
      device(mode, {}, {supported: false}),
      device(mode, {}, {evidenceState: "stale", evidenceRevision: 6}),
      device(mode, {}, {evidenceState: "mode_mismatch"}),
      device(mode, {}, {reportedFilesystemMode: mode === "restricted" ? "unrestricted" : "restricted"}),
    ];
    for (const d of pending) {
      const text = renderModeText(d);
      assert.match(text, mode === "restricted" ? /Requested: block all folders/ : /Requested: full access within/);
      assert.match(text, /Not confirmed on device/);
      assert.doesNotMatch(text, /All folders are currently blocked|Device confirms the requested filesystem mode/);
    }
  });

  test("filesystem mode " + mode + " distinguishes current affirmative evidence", () => {
    const text = renderModeText(device(mode));
    assert.match(text, mode === "restricted" ? /Requested: block all folders/ : /Requested: full access within/);
    assert.match(text, /Device confirms the requested filesystem mode/);
    assert.doesNotMatch(text, /Not confirmed on device/);
  });
}

test("unknown filesystem policy does not imply deny-all", () => {
  const text = renderModeText({deviceId:"synthetic-unknown", online:false, confirmedByDevice:false, desiredRevision:null, appliedRevision:null, filesystemAccess:{supported:false, requested:[], unrestrictedWithinCeiling:false}});
  assert.match(text, /Filesystem access mode not reported/);
  assert.doesNotMatch(text, /All folders are currently blocked|Requested: block all folders|Device confirms the requested filesystem mode/);
});

test("ineffective folder grant does not falsely attribute the denial to the launch boundary", () => {
  const root = "D:\\SyntheticData";
  for (const launchCeiling of [[root], ["C:\\OtherSyntheticData"]]) {
    const text = renderModeText(device("restricted", {}, {
      launchCeiling,
      requested: [{path: root, access: "read_write", status: "outside_local_ceiling"}],
      requiresLocalExpansion: [root],
    }));
    assert.match(text, /Saved but not effective on synthetic-test/);
    assert.match(text, /local principal/);
    assert.match(text, /denied ancestor or path resolution/);
    assert.match(text, /do not widen the launch boundary/);
    assert.doesNotMatch(text, /is outside the device's launch boundary/);
    assert.doesNotMatch(text, /with the folder added to its --allow list/);
  }
  const text = renderModeText(device("restricted", {}, {launchCeiling: [root],
    requested: [{path: root, access: "read_write", status: "effective"}], requiresLocalExpansion: []}));
  assert.doesNotMatch(text, /Saved but not effective on/);
});
