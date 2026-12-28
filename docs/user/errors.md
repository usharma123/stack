# Error codes

<!-- Generated from src/error.rs by `stack errors --markdown`; do not edit by hand. -->

Every failure (`ok: false`) carries `error.code`, one of the codes below, plus `message`,
`hint` (the site's own, or the default listed here), `retryable` (whether repeating the same
call unchanged can succeed) and, where the fix is unambiguous, `next`: a list of
`{command, tool, args}` naming the Stack operation to run, with this checkout's directory
filled in. `stack errors --json` (MCP: `stack_errors`) returns this table.

| Code | Meaning | Default hint | Retryable | Next |
|---|---|---|---|---|
| `agent_command_failed` | The command that loads or unloads the gc agent failed; the unit file is in place. | Run the command the message shows yourself to see why, then retry `stack setup --gc-agent --enable`. | yes | - |
| `artifact_mismatch` | A download differs from the checksum stack.lock records. | Do not work around it: check upstream, and only if the change is expected run `stack compile --update` and review the diff. | no | - |
| `artifact_unlocked` | `[lock] artifacts = "required"` but a pin has no checksum for a listed platform. | Drop the platform from `[lock] platforms`, pin another release, or set `artifacts = "best-effort"`, then run `stack compile`. | no | - |
| `bundle_fixed_port` | A bundle pins a service to a fixed port. | Use `port = "auto"` in the bundle; put fixed ports in the project's `[override.services]`. | no | - |
| `bundle_invalid` | A bundle.toml is malformed or breaks a bundle rule. | Fix bundle.toml at the file, line and column the message names, then retry. | no | - |
| `bundle_not_found` | The bundle directory given to `stack publish` does not exist. | Pass the path of a directory that contains bundle.toml. | no | - |
| `bundle_too_large` | A bundle exceeds 256 MiB of files or 10,000 entries. | Remove large or generated files from the bundle directory and publish again. | no | - |
| `cancelled` | A signal sent to Stack cancelled the start; anything launched before stays recorded. | Nothing more was started: `stack status` shows what was launched, `stack down` stops it, `stack up` starts again. | yes | - |
| `command_not_found` | The program given to `exec` is not on the stack's PATH. | Add the tool to `[tools]` in stack.toml and run `stack compile`, or check the command name. | no | - |
| `conflict` | Two layers define the same key differently. | Make the layers agree, or resolve it explicitly with an `[override.*]` entry in stack.toml; details list every conflict. | no | - |
| `content_hash_mismatch` | Fetched bundle content does not match the hash stack.lock records. | Check the source for tampering or a moved ref; if the change is expected run `stack compile --update` and review the diff. | no | - |
| `dependency_cycle` | A service depends on itself, or services depend on each other in a cycle. | Remove one of the `depends_on` entries the message names. | no | - |
| `dependency_not_ready` | A service `restart` would start depends on one that is not ready; nothing was stopped, set up or started. | Start the dependency first: `stack restart <dependency>` restarts it and what depends on it, `stack up` starts every service that is not running. | no | - |
| `dir_not_found` | The project directory (`-C` or MCP `dir`) does not exist. | Pass an existing project directory with `-C <dir>` (MCP: `dir`). | no | - |
| `doctor_failed` | One or more `stack doctor` checks failed; details list every check. | Fix each failing check as its hint in details says, then run `stack doctor` again. | no | - |
| `duplicate_bundle` | Two `[[use]]` entries resolve to bundles with the same name. | Remove one of the `[[use]]` entries in stack.toml. | no | - |
| `exec_failed` | The command could not be started, or waiting for or reading from it failed after start. | Check that the program exists and is executable (`stack exec -- which <program>`); if it failed after starting, check `details[0]` for any recorded exit status, reap error or cleanup status. | no | - |
| `gc_incomplete` | Some sessions of deleted checkouts could not be confirmed stopped; their records are kept. | For each service in details, run `recovery.inspect`, stop it only if the PID still matches, then run `stack gc` again. | yes | - |
| `git_failed` | A git command failed while fetching a bundle. | Check the bundle's git URL and your network or credentials, then retry; the message carries git's output. | yes | - |
| `git_unavailable` | git is not installed or cannot run. | Install git (git bundle sources need it), then retry; `stack doctor` checks it. | no | `stack doctor` |
| `host_purge_disabled` | This MCP server does not delete service data of checkouts selected machine-wide (`stack_down` by `labels` with `purge`); nothing was stopped or removed. | Purge one project instead (`stack_down` with its `dir`, alone or with `project: true`), run `stack down --label K=V --purge` yourself, or start the server as `stack mcp --allow-host-purge`. | no | - |
| `init_failed` | An init task of a service failed, or its data directory vanished; services are still running. | Read the task's output in details, fix the cause and run `stack up` again; it resumes from the failed task. | yes | `stack up` |
| `init_invalid` | A service has an invalid `init` list or a task has invalid or unmatched `inputs`. | Check the task names, required services and input paths in stack.toml, then run `stack compile`. | no | - |
| `init_stale` | Prepared startup found data initialized with a different init list, task or input. | Run `stack up --reinit <service>` to keep the data and rerun init, or add `--replace-stale` to the prepared command to discard local rows in all prepared databases of this checkout. | no | `stack status` |
| `invalid_env` | `[env]` sets a variable Stack reserves. | Remove the reserved variable (such as STACK_SESSION) from `[env]`. | no | - |
| `invalid_path` | A configured path is not a directory inside the project. | Use a relative directory inside the project root, such as ".claude/skills". | no | - |
| `invalid_secret` | A secret name cannot be granted. | Use an upper-case variable name that no service, `[env]` entry or Stack variable uses. | no | - |
| `invalid_service` | A service definition is malformed (its name is not one path component, say), or services collide (a name, an identity variable, or a second Postgres or Redis preset). | Follow the message: set exactly one of `preset` or `run`, name a service without `/` (and not `.` or `..`), rename a colliding service, or keep one service per Postgres or Redis preset. | no | - |
| `invalid_tool` | A tool option or name is invalid. | Fix the `[tools]` entry the message names, then run `stack compile`. | no | - |
| `io` | A file or directory could not be read or written. | Check the path and permissions in the message (and free disk space), then retry. | yes | - |
| `lock_busy` | Another Stack command holds the lock this one needs. | Wait for the other Stack command in this checkout to finish, then retry. | yes | - |
| `lock_invalid` | stack.lock is malformed, inconsistent, or written by a newer Stack. | Run `stack compile --update` to regenerate it, or upgrade Stack if a newer version wrote it. | no | `stack compile --update` |
| `lock_outdated` | stack.lock is missing or does not match stack.toml. | Run `stack compile` to update stack.lock, then retry. | no | `stack compile` |
| `locked_commit_missing` | A bundle commit stack.lock pins no longer exists upstream. | Run `stack compile --update` to re-resolve, then review the change. | no | `stack compile --update` |
| `logs_failed` | The supervisor could not return the service's output. | Run `stack status` to see whether the service was launched; start it with `stack up`. | yes | `stack status` |
| `manifest_invalid` | stack.toml is malformed or breaks a project rule. | Fix stack.toml at the file, line and column the message names, then retry. | no | - |
| `manifest_missing` | There is no readable stack.toml in the project directory. | Run `stack init` to create one in the project directory, or point `-C` (MCP: `dir`) at one that has it. | no | `stack init` |
| `materialize_failed` | A fetched bundle commit could not be extracted. | Retry; if it persists, delete the bundle's entry in Stack's cache directory and run `stack compile`. | yes | - |
| `missing_path` | A bundle declares a path that is not in the bundle. | Add the directory to the bundle or remove it from `paths` in bundle.toml. | no | - |
| `mv_data_unmovable` | `stack mv` could not move a service's data directory to the new path's location. | Fix what the message names (the data must be a plain directory Stack recorded, and its new location free and writable), then retry `stack mv <old> <new>`. | no | - |
| `mv_nothing_recorded` | Stack has no records for the old path. | Run `stack ps` to list the paths Stack knows; if the checkout is not there, just run `stack up` in the new directory. | no | - |
| `mv_services_running` | Services recorded for the old path may still be running, so its records cannot move. | Move the directory back, run `stack down` there, move it again and rerun `stack mv <old> <new>`. | no | - |
| `mv_source_exists` | The old path still exists, so the checkout was not moved. | Move the directory first (`git worktree move` or `mv`), then run `stack mv <old> <new>`. | no | - |
| `mv_target_has_state` | The new path already has a session of its own. | Run `stack down` in the new directory, then rerun `stack mv <old> <new>`. | no | - |
| `mv_target_missing` | The new path is not an existing directory. | Move the checkout there first, then run `stack mv <old> <new>`. | no | - |
| `no_lease` | `renew` was called but the session has no lease to renew. | Nothing to renew: start the session with `stack up --ttl <duration>` or `--owner-pid` if it should expire. | no | - |
| `no_session` | No session is running in this checkout. | Run `stack up` first. | no | `stack up` |
| `not_ready` | Services started but failed verification. | Read each service's reason in details, check `stack logs <service>`, fix the cause and run `stack up` again. | yes | `stack status` |
| `oci_auth_untrusted` | A registry redirected authentication to another origin or an unapproved token service; Stack refused. | Check the registry URL; approve a token service only by listing its origin in STACK_OCI_AUTH_REALMS. | no | - |
| `oci_credentials_unbound` | STACK_OCI_USERNAME / STACK_OCI_PASSWORD are incomplete or not bound to a registry origin; Stack sent no credentials. | Set STACK_OCI_REGISTRY to the origin the credentials belong to (e.g. https://ghcr.io), or unset the credentials. | no | - |
| `oci_failed` | An OCI registry request failed. | Read the HTTP status in the message, check the registry, then retry. | yes | - |
| `oci_not_found` | The OCI reference does not exist in the registry. | Check the repository, tag or digest in the reference. | no | - |
| `oci_unauthorized` | The OCI registry refused the credentials (HTTP 401/403). | Set STACK_OCI_USERNAME and STACK_OCI_PASSWORD with STACK_OCI_REGISTRY set to this registry's origin, then retry. | no | - |
| `oci_unreachable` | The OCI registry could not be reached. | Check the network and the registry host name, then retry. | yes | - |
| `owner_not_found` | No ancestor process of Stack has the name given to `--owner-pid ancestor:<name>`. | Pick a name from the ancestor chain in details, pass a process ID with `--owner-pid <pid>`, or use `--ttl 30m` instead. | no | - |
| `port_conflict` | Another program or checkout holds a port this checkout needs. | Run `stack up --reassign-ports` for assigned ports. Change or free any pinned port first. | no | `stack up --reassign-ports` |
| `ports_exhausted` | No free port is left in Stack's automatic port range. | Run `stack gc` and `stack down` in checkouts you no longer use to release their ports, then retry. | no | - |
| `project_exists` | `stack init` found a stack.toml already there. | Edit it, or run `stack init` in a directory without one. | no | - |
| `ref_not_found` | A git bundle's `ref=` names no branch, tag or commit. | Fix the `?ref=` value in the bundle source. | no | - |
| `ref_required` | An OCI reference has no tag or digest. | Pin a tag or digest, such as oci:ghcr.io/acme/pybase:1.0.0. | no | - |
| `resolve_failed` | A version request could not be resolved; stack.lock was not changed. | Check the version requests the message names exist, and the network, then run `stack compile` again. | yes | - |
| `restore_incomplete` | A snapshot restore of several services could not be finished or undone, or was interrupted; its services are left stopped. | Run the snapshot command again or `stack up`: Stack first finishes or undoes the interrupted restore. Data marked `manual_recovery` must be moved back where details say, then the journal they name removed. | yes | - |
| `root_unsupported` | PostgreSQL refuses to run as root, and Stack is running as root. | Run Stack as an unprivileged user that owns the checkout (e.g. `su dev -c 'stack up'`); installs and tools-only commands work as root. | no | - |
| `scope_denied` | The checkout cannot be resolved within this MCP server's `--scope`, the directory changed or the call selects shared resources. | Use an existing checkout inside the registered directory and omit fleet selectors. Scoped servers do not offer machine-wide or shared snapshot operations. | no | - |
| `secret_import_invalid` | A secret value or dotenv input is malformed, contains a NUL byte, is outside UTF-8 or exceeds a size or count limit. No keys changed. | Fix the line the details name (KEY=value, optional `export `, quotes, # comments) and run `stack secrets import` again. | no | - |
| `secret_missing` | A key is absent from the store on removal, or a requested key could not be found in the store or resolved by fnox. | Store it with `stack secrets set <KEY>` or `stack secrets import <file>`, define it in fnox.toml, or remove the grant. | no | - |
| `secret_store_invalid` | Stack could not verify the location, ownership, permissions, format or project scope of the secret store. | Fix what the message names (`chmod 700` the directory, `chmod 600` its files, or set STACK_STATE_DIR outside the repository), or remove the store file. | no | - |
| `secret_unavailable` | fnox could not be run or could not resolve the secrets. | Run `stack doctor`, then `fnox env --json --describe` in the project to see fnox's own message. | yes | - |
| `secret_unsupported` | A secret cannot be injected or redacted safely, or an ad-hoc MCP command requested a built-in key. | Use a declared task for built-in keys over MCP, a longer value for captured output, or `fnox exec` for files and leases. | no | - |
| `service_unavailable` | A required service did not verify, so the command was not run. | Run `stack up` (or `stack restart <service>`), then retry. | no | `stack up` |
| `session_busy` | Commands or a prepared build are still running in this checkout. | Wait for the running commands or prepared startup to finish, then retry. | yes | - |
| `session_conflict` | The session record belongs to a checkout at another path (it may have been moved). | Run `stack down` in the original directory, or remove the session record the message names, then `stack up`. | no | - |
| `session_stale` | The compiled configuration changed since the session started. | Run `stack up` to restart and verify the services with the new configuration. | no | `stack up` |
| `setup_failed` | A service's `setup` command could not run or failed, so the service was not started. | Read the setup's output in details, fix the command or what it needs, then run `stack up` again. | yes | - |
| `skill_not_found` | No available skill matches the tool and name. | Run `stack inspect` and pick a tool and skill whose status is `available`. | no | `stack inspect` |
| `skill_too_large` | The skill is larger than the 64 KiB Stack returns. | Read the skill file directly at the path in details. | no | - |
| `skill_unreadable` | The skill file could not be read. | Check the path in details; run `stack install` if the tool is not installed, then `stack inspect`. | no | `stack inspect` |
| `snapshot_exists` | A snapshot of that name already exists for this project. | Choose another name, or run `stack snapshot save <name> --force` to replace it. | no | - |
| `snapshot_failed` | A snapshot could not be saved or restored; the checkout's data is unchanged. | Run `stack up` once so the service is configured and check free disk space, then retry the snapshot command. | yes | `stack up` |
| `snapshot_incompatible` | The snapshot holds a different service kind or major version than this checkout pins. | Restore it in a checkout that pins the same version, or save a new snapshot with `stack snapshot save <name>`. | no | - |
| `snapshot_invalid` | A snapshot's metadata is unreadable or unsupported, or its stored data no longer matches its manifest. | Use a compatible version of Stack or save a new snapshot from known-good data. | no | - |
| `snapshot_not_found` | This project has no snapshot of that name. | Run `stack snapshot list` to see the names, or save one with `stack snapshot save <name>`. | no | - |
| `snapshot_unsupported` | The service or its data directory cannot be snapshotted (only postgres and redis data in real directories on one filesystem, with no mount inside). | Use the service's own dump and restore tools through `stack exec` instead. | no | - |
| `source_invalid` | A bundle source or publish target is malformed. | Use a valid source, such as path:../b, git+https://...?ref=v1 or oci:<registry>/<repo>:<tag>. | no | - |
| `start_failed` | The supervisor could not start a service. | Read the output in details and `stack logs <service>`, fix the cause, then run `stack up` again. | yes | `stack status` |
| `state_invalid` | A Stack state file is unreadable or corrupt. | For a session record, run `stack down` in that checkout: it stops what the checkout's supervisor recorded and removes the record once that is confirmed, or says what is left to do by hand. For other state files, delete the file the message names, then retry. | no | - |
| `stop_unconfirmed` | Stack could not confirm that services or readiness probes stopped, or a command Stack started for the checkout is still running. | Retry `stack down` (or `stack restart`). For a `probe_group` detail, retry when the process table is readable. For kind "command", wait for the command to finish or end it yourself. Stack never stops those commands. | yes | - |
| `store_failed` | Stack could not download, unpack or publish a tool in its store. | Check the error message and network access, then run `stack install` again. | yes | - |
| `store_refused` | A tool's archive or its lock entry breaks a store rule, so Stack did not install it. | Read the message; fix the entry it names, or pin another release with `stack compile --update`. | no | - |
| `tag_exists` | The OCI tag already points to different content. | Publish a new tag, or pass --force to move this one. | no | - |
| `tar_unavailable` | tar is not installed or cannot run. | Install tar (git bundle sources need it), then retry; `stack doctor` checks it. | no | `stack doctor` |
| `timed_out` | The call did not finish within its deadline. | Raise the timeout if the work needs longer; for `up`/`restart` check `stack status` first, since services may still be starting; for captured `exec`/`run` timeouts after command start, check `details[0].cleanup` if cleanup was not confirmed. | yes | `stack status` |
| `tool_unsupported` | Stack's own runtime cannot install a tool the stack names. | Use a tool in Stack's catalog, declare a verified artifact with `github` or `url`, or use `system` or `path:<dir>`. | no | - |
| `tools_not_installed` | A pinned tool release is not installed on this machine. | Run `stack install`, then retry. | no | `stack install` |
| `unknown_service` | No service has that name in the composed stack. | Use a service name `stack inspect` lists. | no | `stack inspect` |
| `unknown_task` | No task has that name in stack.toml. | Use a task name the hint or `stack inspect` lists, or add `[tasks.<name>]` to stack.toml. | no | `stack inspect` |
| `unknown_tool` | The MCP server has no tool with that name. | Call `tools/list` and use one of the tools it returns. | no | - |
| `unlocked_service` | A service uses a preset Stack cannot lock. | Use cockroachdb, mailpit, meilisearch, nats, postgres, qdrant, redis, spicedb or temporal, or give the service a `run` command. | no | - |
| `unsupported_platform` | `stack setup --gc-agent` knows no user service manager on this platform. | Run `stack gc --watch` under your own supervisor instead. | no | - |
| `usage` | The arguments are invalid. | Fix the arguments as the message says; `stack --help` (MCP: the tool's inputSchema) lists them. | no | - |
| `version_unavailable` | Stack does not provide the version a preset service asks for. | Use a version the message lists for that preset, or omit `version`. | no | - |

[All docs](../README.md)
