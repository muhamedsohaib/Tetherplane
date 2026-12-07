import { randomUUID } from "node:crypto";

import type { InvocationEnvelope } from "@tetherplane/protocol";

import { canonicalCapability } from "./schema-catalog.ts";

export type CompactToolName =
  | "device"
  | "files"
  | "process"
  | "browser"
  | "desktop"
  | "batch";

export type CompactToolInput = {
  op: string;
  args?: Record<string, unknown>;
  response_mode?: "compact" | "normal" | "debug";
  device?: string;
  idempotency_key?: string;
  job_id?: string;
};

export type TranslationContext = {
  sessionId?: string;
};

export function translateCompactCall(
  tool: CompactToolName,
  input: CompactToolInput,
  context: TranslationContext = {},
): InvocationEnvelope {
  return {
    protocol_version: "1.0",
    request_id: randomUUID(),
    device_id: input.device ?? null,
    principal_id: null,
    job_id: input.job_id ?? null,
    capability: canonicalCapability(tool, input.op),
    arguments: input.args ?? {},
    actor: {
      id: "compact-mcp",
      kind: "ai_client",
    },
    session_id: context.sessionId ?? null,
    response_mode: input.response_mode ?? "compact",
    idempotency_key: input.idempotency_key ?? null,
    preconditions: [],
    expectations: [],
  };
}

// Preserve the operation-only helper for existing internal consumers.
// Capability resolution and authorization still use the shared canonical catalog.
export function canonicalOperation(namespace: string, operation: string): string {
  if (namespace === "browser" && operation === "list_tabs") return "pages";
  return operation;
}

export function translateAgentResult(
  result: import("@tetherplane/protocol").ResultEnvelope,
): import("@modelcontextprotocol/sdk/types.js").CallToolResult {
  if (result.status === "success") {
    const structuredContent = result.data ?? {};
    return {
      content: [
        {
          type: "text",
          text: JSON.stringify(structuredContent),
        },
      ],
      structuredContent,
    };
  }

  // Retain routing and policy decisions; clarify only this exact unknown-device error.
  const error = result.error?.code === "capability_unavailable" &&
    result.error.message === "requested device is unknown" && !result.error.recovery_hint
    ? { ...result.error, recovery_hint: "Device identifiers are case-sensitive. Use the exact registered identifier from the authorized owner portal or owner, then check device status. Do not change permissions or guess another identifier." }
    : result.error;
  const structuredContent: Record<string, unknown> = { error };
  if (result.policy !== null) {
    structuredContent.policy = result.policy;
  }

  return {
    content: [
      {
        type: "text",
        text: JSON.stringify(structuredContent),
      },
    ],
    structuredContent,
    isError: true,
  };
}
