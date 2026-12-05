import { ListToolsRequestSchema } from "@modelcontextprotocol/sdk/types.js";
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import * as z from "zod";

import type {
  InvocationEnvelope,
  ResultEnvelope,
} from "@tetherplane/protocol";

import {
  lookupOperationSchema,
  listSchemaOperations,
} from "./schema-catalog.ts";
import { compactOperationError, compactToolDescription } from "./operation-discovery.ts";
import {
  translateAgentResult,
  translateCompactCall,
  type CompactToolInput,
} from "./translate.ts";

export type AgentCaller = {
  call(invocation: InvocationEnvelope): Promise<ResultEnvelope>;
};

export type CompactServerOptions = {
  agentClient: AgentCaller;
  sessionId?: string;
  oauthScopes?: string[];
};

const commonInputSchema = z.object({
  op: z.string(),
  args: z.record(z.string(), z.unknown()).optional(),
  response_mode: z
    .enum(["compact", "normal", "debug"])
    .default("compact"),
  device: z.string().optional(),
  idempotency_key: z.string().optional(),
  job_id: z.string().optional(),
});

const TOOL_NAMES = [
  "device",
  "files",
  "process",
  "browser",
  "desktop",
  "batch",
] as const;

export function createCompactMcpServer(
  options: CompactServerOptions,
): McpServer {
  const server = new McpServer({
    name: "tetherplane",
    version: "0.1.0",
  });

  for (const name of TOOL_NAMES) {
    server.registerTool(
      name,
      {
        description: compactToolDescription(name),
        inputSchema: commonInputSchema,
        ...(options.oauthScopes ? { _meta: { securitySchemes: [{ type: "oauth2", scopes: options.oauthScopes }] } } : {}),
      },
      async (input) => {
        const compactInput = input as CompactToolInput;
        if (name === "device" && compactInput.op === "schema") {
          return schemaLookupResult(compactInput.args);
        }

        const error = compactOperationError(name, compactInput.op);
        if (error) {
          return localToolError(error.code, error.message, error.recovery_hint, error.details);
        }

        const invocation = translateCompactCall(
          name,
          compactInput,
          options.sessionId === undefined
            ? {}
            : { sessionId: options.sessionId },
        );
        const result = await options.agentClient.call(invocation);
        return translateAgentResult(result);
      },
    );
  }

  if (options.oauthScopes) {
    const securitySchemes = [{ type: "oauth2", scopes: [...options.oauthScopes] }];
    // SDK 1.x registerTool drops extension fields outside _meta.
    server.server.setRequestHandler(ListToolsRequestSchema, async () => ({
      tools: TOOL_NAMES.map(name => ({
        name,
        description: compactToolDescription(name),
        inputSchema: z.toJSONSchema(commonInputSchema, { io: "input" }) as { type: "object" },
        securitySchemes,
        _meta: { securitySchemes },
      })),
    }));
  }
  return server;
}

function schemaLookupResult(
  args: Record<string, unknown> | undefined,
): import("@modelcontextprotocol/sdk/types.js").CallToolResult {
  const namespace =
    typeof args?.namespace === "string" ? args.namespace : null;
  const operation =
    typeof args?.operation === "string" ? args.operation : null;

  if (!namespace || (args?.operation !== undefined && !operation)) {
    return localToolError(
      "invalid_arguments",
      "device schema requires a nonempty string args.namespace; args.operation is optional",
      null,
      {},
    );
  }

  if (operation === null) {
    const known_operations = listSchemaOperations(namespace);
    if (!known_operations.length) {
      return localToolError("invalid_arguments", `Unknown schema namespace ${namespace.slice(0, 128)}`,
        "Use a compact tool name or a canonical namespace", { known_tools: [...TOOL_NAMES] });
    }
    const structuredContent = { namespace, known_operations, catalog_only: true };
    return { content: [{ type: "text", text: JSON.stringify(structuredContent) }], structuredContent };
  }

  const schema = lookupOperationSchema(namespace, operation);
  if (!schema) {
    return localToolError(
      "invalid_arguments",
      `schema is unavailable for ${namespace}.${operation}`,
      "Request one of the known operations for this namespace; these names do not imply device permission.",
      {
        namespace,
        operation,
        available_operations: listSchemaOperations(namespace),
        catalog_only: true,
      },
    );
  }

  const structuredContent = {
    namespace,
    operation,
    schema,
  };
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

function localToolError(
  code: string,
  message: string,
  recoveryHint: string | null,
  details: Record<string, unknown>,
): import("@modelcontextprotocol/sdk/types.js").CallToolResult {
  const structuredContent = {
    error: {
      code,
      message,
      recovery_hint: recoveryHint,
      details,
    },
  };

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
