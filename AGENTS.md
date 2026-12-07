# Tetherplane agent instructions

Read `.agents/rules/tetherplane.md` before making repository changes. The local agent is the final authorization authority.

## Calling the live MCP interface

- Exactly six tools: `device`, `files`, `process`, `browser`, `desktop`, `batch`.
- Use the tool name separately from its bare `op`; do not use qualified names such as `process.run` as the op value.
- Device identifiers are case-sensitive. Obtain the exact registered identifier from the authorized owner portal or owner; do not guess identifiers or enumerate unrelated accounts.
- Start with `device`, `op: "status"` and then `op: "capabilities"` for that device. These are observations, not permission grants.
- Discover arguments with `device`, `op: "schema"`, `args: {"namespace":"process","operation":"run"}`. The operation catalog is not a roster of paired devices. The updated adapter also supports omitting `operation` to list known operations for the namespace.
- Run commands using `process`, `op: "run"`, `args: {"program":"cmd.exe","args":["/d","/c","echo CONNECTION_OK"],"wait_ms":3000,"pty":false}`. Use `read` for subsequent output, `list_sessions` for sessions, and `list_system` for system processes.
- `process.start`, `process.list`, and `device.list` are unsupported. Do not grant imaginary capabilities. Older adapters may misleadingly return permission_denied for them. Verify the supported schema and exact target first.
- Preserve genuine authorization failures, including operation_not_granted for valid operations. Never work around a local policy denial through another tool, shell, or connector. Never claim a successful operation until its result is verified.

## Release gates

A GitHub commit is not a deployment. Do not claim fleet acceptance, Windows package readiness, or live activation without independent evidence. Use feature branches and follow existing repository protections. Keep private device IDs, credentials, and owner-local recovery details out of the public repository.
