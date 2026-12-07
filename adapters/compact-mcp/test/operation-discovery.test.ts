import assert from "node:assert/strict";
import test from "node:test";
import * as catalog from "../src/schema-catalog.ts";
import { canonicalOperation, translateAgentResult, translateCompactCall } from "../src/translate.ts";

test("discovery includes compact search and job operations", () => {
  assert.ok(catalog.listSchemaOperations("files").includes("search"));
  assert.ok(catalog.listSchemaOperations("files").includes("search_read"));
  assert.ok(catalog.listSchemaOperations("device").includes("job_create"));
  assert.ok(catalog.listSchemaOperations("device").includes("audit_read"));
  assert.ok(catalog.listSchemaOperations("device").includes("schema"));
});

test("reserved destructive capability reaches existing approval policy but is not advertised as executable", async () => {
  const { compactOperationError } = await import("../src/operation-discovery.ts");
  assert.equal(catalog.lookupOperationSchema("files", "delete"), null, "reserved policy entries must not become executable-provider schemas");
  assert.ok(!catalog.listSchemaOperations("files").includes("delete"));
  assert.equal(compactOperationError("files", "delete"), null);
  assert.equal(translateCompactCall("files", { op: "delete" }).capability, "filesystem.delete");
  assert.ok(compactOperationError("files", "erase"));
});

test("provider capability probes direct callers to the device catalog", async () => {
  const { compactOperationError } = await import("../src/operation-discovery.ts");
  for (const tool of ["browser", "desktop"] as const) {
    const error = compactOperationError(tool, "capabilities");
    assert.equal(error?.code, "invalid_arguments");
    assert.ok(error?.details.suggested_operations.some(s => s.tool === "device" && s.op === "capabilities"));
  }
});

test("legacy translation helper retains its operation-only contract", () => {
  assert.equal(canonicalOperation("browser", "list_tabs"), "pages");
  assert.equal(canonicalOperation("process", "run"), "run");
  assert.equal(canonicalOperation("files", "search"), "search");
  assert.equal(canonicalOperation("process", "start"), "start");
});

test("existing browser alias resolves to the same canonical schema", () => {
  assert.ok(catalog.lookupOperationSchema("browser", "pages"));
  assert.deepEqual(catalog.lookupOperationSchema("browser", "list_tabs"),
    catalog.lookupOperationSchema("browser", "pages"));
});

test("every advertised compact operation has a schema and matching translation", () => {
  for (const tool of ["device", "files", "process", "browser", "desktop", "batch"] as const) {
    for (const operation of catalog.listSchemaOperations(tool)) {
      const schema = catalog.lookupOperationSchema(tool, operation);
      assert.ok(schema, `${tool}.${operation} has no schema`);
      if (tool === "device" && operation === "schema") continue;
      const capability = translateCompactCall(tool, { op: operation }).capability;
      const [namespace, canonicalOp] = capability.split(".");
      assert.deepEqual(schema, catalog.lookupOperationSchema(namespace!, canonicalOp!));
    }
  }
});

test("typos generate argument guidance, not permission denials", async () => {
  const { compactOperationError } = await import("../src/operation-discovery.ts");
  for (const [tool, op, expected] of [
    ["device", "list", ["status", "capabilities", "schema"]],
    ["device", "list_devices", ["status", "capabilities", "schema"]],
    ["process", "list", ["list_sessions", "list_system"]],
    ["process", "start", ["run"]],
    ["batch", "run", ["execute"]],
    ["desktop", "status", ["status", "capabilities", "snapshot"]],
    ["process", "process.run", ["run"]],
    ["process", "process.list", ["list_sessions", "list_system"]],
  ] as const) {
    const error = compactOperationError(tool, op);
    assert.ok(error);
    assert.equal(error.code, "invalid_arguments");
    assert.equal(error.details.reason, "unsupported_operation");
    assert.equal(error.details.catalog_only, true);
    assert.match(error.message, /No operation was dispatched/);
    assert.deepEqual(error.details.suggested_operations.map((s) => s.op), [...expected]);
    for (const suggestion of error.details.suggested_operations) {
      assert.ok(catalog.lookupOperationSchema(suggestion.tool, suggestion.op));
    }
  }
});

test("all advertised op names remain valid and descriptions match the catalog", async () => {
  const { compactOperationError, compactToolDescription } = await import("../src/operation-discovery.ts");
  for (const tool of ["device", "files", "process", "browser", "desktop", "batch"] as const) {
    const description = compactToolDescription(tool);
    assert.match(description, /Known operation names do not imply access/);
    assert.match(description, /case-sensitive/);
    assert.match(description, /exact registered device identifier/);
    for (const op of catalog.listSchemaOperations(tool)) {
      assert.equal(compactOperationError(tool, op), null);
      assert.ok(description.includes(op));
    }
  }
  assert.equal(translateCompactCall("browser", { op: "list_tabs" }).capability, "browser.pages");
});

test("unknown and oversized operation names remain bounded and do not imply access", async () => {
  const { compactOperationError } = await import("../src/operation-discovery.ts");
  for (const op of ["", "constructor", "__proto__", "search_arbitrary", "x".repeat(10000)]) {
    const error = compactOperationError("process", op);
    assert.equal(error?.code, "invalid_arguments");
    assert.deepEqual(error?.details.suggested_operations, []);
    assert.ok((error?.details.operation.length ?? Infinity) <= 128);
    assert.equal(error?.details.operation_truncated, op.length > 128);
  }
});

test("unknown relay device errors provide safe exact-case guidance without exposing a roster", () => {
  const result = {
    status: "error", data: null,
    error: { code: "capability_unavailable", message: "requested device is unknown", details: {}, recovery_hint: null },
    policy: null,
  } as Parameters<typeof translateAgentResult>[0];
  const translated = translateAgentResult(result);
  const error = (translated.structuredContent as { error: typeof result.error }).error!;
  assert.equal(error.code, "capability_unavailable");
  assert.match(error.recovery_hint ?? "", /case-sensitive/);
  assert.deepEqual(error.details, {});
  assert.equal(result.error!.recovery_hint, null);
});

test("real provider permission and availability errors retain their original code and metadata", () => {
  for (const code of ["permission_denied", "capability_unavailable"] as const) {
    const result = {
      status: "error", data: null,
      error: { code, message: "synthetic denial", details: { sentinel: true }, recovery_hint: null },
      policy: { decision: "deny", reason: "synthetic" },
    } as Parameters<typeof translateAgentResult>[0];
    const translated = translateAgentResult(result);
    assert.equal(translated.isError, true);
    assert.deepEqual(translated.structuredContent, { error: result.error, policy: result.policy });
  }
});
