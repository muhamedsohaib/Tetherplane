import { listSchemaOperations, lookupOperationSchema } from "./schema-catalog.ts";
import type { CompactToolName } from "./translate.ts";

type OperationSuggestion = { tool: CompactToolName; op: string };

export function compactToolDescription(tool: CompactToolName): string {
  return `Tetherplane ${tool} operations. Exact op values: ${listSchemaOperations(tool).join(", ")}. ` +
    `Use bare op names, not qualified capability names. ` +
    `Use the exact registered device identifier; identifiers are case-sensitive. ` +
    `Confirm the identifier in the authorized owner portal or with the owner; never guess access. ` +
    `For arguments: device(op="schema", args={namespace:"${tool}",operation:"<op>"}). ` +
    `For actual device readiness and permissions: device(op="capabilities",device="<device>"). ` +
    `Known operation names do not imply access.`;
}

export function compactOperationError(tool: CompactToolName, operation: string) {
  if (lookupOperationSchema(tool, operation)) return null;
  // A legacy request for this reserved destructive capability must still
  // receive the local broker's approval/denial. There is no delete provider
  // or advertised schema. Do not generalize this exception to unknown ops.
  if (tool === "files" && operation === "delete") return null;

  const suggested_operations: OperationSuggestion[] = [];
  const suggest = (target: CompactToolName, op: string) => {
    if (lookupOperationSchema(target, op) &&
        !suggested_operations.some((entry) => entry.tool === target && entry.op === op)) {
      suggested_operations.push({ tool: target, op });
    }
  };

  // Explicit suggestions only: never silently turn a typo into an action.
  const bareOperation = operation.startsWith(`${tool}.`)
    ? operation.slice(tool.length + 1)
    : operation;
  if (tool === "device" && ["list", "list_devices", "discover", "devices"].includes(bareOperation)) {
    suggest("device", "status");
    suggest("device", "capabilities");
    suggest("device", "schema");
  } else if (tool === "process" && bareOperation === "list") {
    suggest("process", "list_sessions");
    suggest("process", "list_system");
  } else if (tool === "process" && bareOperation === "start") {
    suggest("process", "run");
  } else if (tool === "batch" && bareOperation === "run") {
    suggest("batch", "execute");
  } else if ((tool === "browser" || tool === "desktop") && bareOperation === "capabilities") {
    suggest("device", "capabilities");
  } else if (tool === "desktop" && bareOperation === "status") {
    suggest("device", "status");
    suggest("device", "capabilities");
    suggest("desktop", "snapshot");
  }
  if (operation.startsWith(`${tool}.`)) {
    suggest(tool, operation.slice(tool.length + 1));
  }

  const shown = operation.slice(0, 128);
  return {
    code: "invalid_arguments",
    message: `Unknown ${tool} op ${JSON.stringify(shown)}. No operation was dispatched; this is not a permission denial.`,
    recovery_hint: tool === "device" && ["list", "list_devices", "discover", "devices"].includes(bareOperation)
      ? "The operation catalog is not a device roster. Obtain the exact case-sensitive registered device identifier from the authorized owner portal or owner, then use device status or capabilities. Do not change permissions for an unsupported operation."
      : "Choose a known op and query device schema for its arguments. Check device capabilities for actual permissions and readiness. Do not grant access to an unknown operation.",
    details: {
      reason: "unsupported_operation",
      tool,
      operation: shown,
      operation_truncated: operation.length > shown.length,
      known_operations: listSchemaOperations(tool),
      suggested_operations,
      catalog_only: true,
    },
  };
}
