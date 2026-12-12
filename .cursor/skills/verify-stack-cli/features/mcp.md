# MCP

Drive Stack tools over a stdio MCP connection.

## Sub-features

Discover tools, start and stop services, run pytest through `stack_exec`, and enforce request timeouts. Admission: calls on one checkout take turns in arrival order while other checkouts run alongside, a batch is answered once, a call cancelled while waiting never runs, every call accepted before input ends is answered, and a signal drops waiting calls while the running one is answered.

## How to get to it (user POV)

`stack mcp` with JSON-RPC initialize, tools/list, and tools/call requests.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 4-mcp`, and for admission `drive.sh 15-mcp-eof` (or `pass2`).

Responses show verified service identity and confirmed shutdown. Match the timeout and successful ping by ID. Either reply may arrive first. In 15, each command appends to an order file, so which calls ran, and in what order, is read from it; the model behind it is `verify-stack-ports-mcp`.

## Gotchas

Scenario 15 negotiates `2025-03-26` for batches. Cancelled waiters and pending calls dropped on a signal get no reply. EOF drains accepted calls. Each server is bounded by `STACK_E2E_MCP_SECONDS` (60 by default).
