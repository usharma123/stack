# Security

## Reporting a vulnerability

Please report a suspected vulnerability privately to the maintainers through the repository's
host, not in a public issue, pull request or discussion. Include the Stack version
(`stack --version`), the platform, and the steps that show the problem. There is no dedicated
security contact, response time or disclosure timeline yet.

## Supported versions

Stack is early (0.x) and has no support or backport policy for older releases.

## What Stack protects, and what it does not

By default, Stack provides **checkout hygiene**: it keeps checkouts from reaching each other's
services and data by mistake, and is not a security boundary between users or processes on one
machine:

- **Default (`local_endpoints = "legacy"`):** Services listen on `127.0.0.1` without
  authentication (Postgres `trust`, Redis without a password, CockroachDB `--insecure`, SpiceDB
  with a development key). Any local process, of any user, can connect to them.
- **Opt-in local endpoint hardening (`[security] local_endpoints = "auth" | "uds"`):** For
  Postgres and Redis, `"auth"` enforces ephemeral per-session credentials on `127.0.0.1`
  (Postgres `scram-sha-256`, Redis `--aclfile` with `#<sha256>` hash). `"uds"` binds per-checkout
  `0700` Unix domain sockets with ephemeral per-session auth and no TCP listener. `0700`
  directory/socket permissions isolate other local OS users; same-UID processes still require
  the ephemeral credentials (or OS-level sandboxing). Unix socket paths are limited by OS
  `sun_path` (104 bytes on macOS, 108 bytes on Linux). Ephemeral credentials live only in
  `0700`/`0600` runtime files under `<supervisor_dir>/auth/`, rotate on start/restart, are
  deleted on `stack down`, and are kept out of `argv`, `stack.lock`, generated mise config,
  session/supervisor metadata, endpoints, logs, and captured `--json`/MCP output.
- **Opt-in clean environments (`--clean-env` / `[security] clean_env = true`):** Strips ambient
  caller environment variables (such as cloud credentials or `SSH_AUTH_SOCK`) down to a minimal
  allowlist before overlaying stack `[env]`, verified endpoints, and granted secrets.
- **Opt-in scoped MCP (`stack mcp --scope <dir>`):** Without `--scope`, MCP roots and `dir`
  choose the checkout a call acts on and are not a sandbox (machine-wide label purges still
  require `--allow-host-purge`). With `--scope <dir>`, every call is confined inside `<dir>`
  (blocking outside paths, symlink escapes, upward discovery above `<dir>`, machine-wide tools
  `stack_gc`/`stack_ps`/`stack_mv`, and cross-checkout fleet selectors `all`/`project`/`labels`
  with `scope_denied`).
- **What Stack still does not enforce:** Stack, its supervisors, services, tasks and `stack mcp`
  run as your user. Without OS-level process sandboxing (planned future work; `stack doctor`
  reports host Landlock/Seatbelt/pidfd/userns capabilities read-only), any process running as
  your UID can still read files accessible to your user or invoke `fnox` directly. Secret grants
  control what Stack injects; they are not access control.
- **Bundles are code you run:** Their tasks, setup commands, probes and services run with your
  privileges.

The full model, with what each guarantee covers on which platform, is in
[docs/user/guarantees.md](docs/user/guarantees.md#security-model).
