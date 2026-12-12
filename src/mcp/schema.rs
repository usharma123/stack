//! The schemas sent by tools/list and used to validate tools/call.
use super::Profile;
use crate::error::{Result, StackError};
use crate::session;
use serde_json::{json, Value};
use std::sync::LazyLock;

fn startup_timeout_schema() -> Value {
    json!({ "type": "integer", "minimum": 1, "description": "Seconds allowed (600)" })
}

/// `timeout`: the same bound as `timeout_secs`, as a duration string like the CLI's `--timeout`.
fn duration_schema(what: &str) -> Value {
    json!({ "type": "string", "description": format!("{what}, e.g. \"5m\"") })
}

/// `dir` of a tool that acts on one checkout.
const DIR_DESCRIPTION: &str = "Absolute path";

/// `dir` of `stack_init`, which is never searched upward.
const INIT_DIR: &str = "Absolute dir to write it in";

fn schema(props: Value, required: &[&str]) -> Value {
    let mut p = props;
    p["dir"] = json!({ "type": "string", "description": DIR_DESCRIPTION });
    let mut schema = json!({ "type": "object", "properties": p, "additionalProperties": false });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

/// The schema of a tool whose `dir` means something other than the checkout to search from.
fn dir_schema(props: Value, required: &[&str], dir: &str) -> Value {
    let mut schema = schema(props, required);
    schema["properties"]["dir"]["description"] = json!(dir);
    schema
}

/// `labels` of a tool that takes them: label keys to string values.
fn labels_schema(what: &str) -> Value {
    json!({ "type": "object", "additionalProperties": { "type": "string" }, "description": what })
}

/// The fleet selection of `stack_status`, `stack_logs` and `stack_down`.
fn fleet_props(mut props: Value, verb: &str, all: bool) -> Value {
    props["project"] = json!({ "type": "boolean", "description": format!("{verb} ALL worktrees of dir's repo (not just dir)") });
    props["labels"] = labels_schema("Match labels");
    if all {
        props["all"] = json!({ "type": "boolean", "description": format!("{verb} all checkouts") });
    }
    props
}

/// `dir` of a machine-wide tool that only reports it.
const REPORTED_DIR: &str = "Only echoed as `project`";

/// The one `pattern` the tool schemas use: a fnox secret name.
pub(super) const SECRET_NAME_PATTERN: &str = "^[A-Z_][A-Z0-9_]*$";

fn secret_name(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase() || c == '_') && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Arguments of one tool that cannot be given together, as on the command line.
const CONFLICTS: &[(&str, &str, &str)] = &[
    ("stack_compile", "update", "locked"),
    ("stack_exec", "require", "require_all"),
    ("stack_restart", "services", "changed"),
    ("stack_up", "timeout", "timeout_secs"),
    ("stack_up", "owner_pid", "owner_ancestor"),
    ("stack_restart", "timeout", "timeout_secs"),
    ("stack_exec", "timeout", "timeout_secs"),
    ("stack_run", "timeout", "timeout_secs"),
    ("stack_gc", "dry_run", "stop_orphans"),
    ("stack_up", "no_init", "reinit"),
    ("stack_status", "all", "project"),
    ("stack_down", "forget_unrecorded", "project"),
    ("stack_down", "forget_unrecorded", "labels"),
];

/// Arguments of one tool that mean something only with another, as on the command line.
const REQUIRES: &[(&str, &str, &str)] = &[("stack_exec", "ttl", "up"), ("stack_run", "ttl", "up")];

/// Check a call's arguments against the tool's advertised `inputSchema` before anything else
/// happens: no project is opened, no provider asked, nothing written. Unknown names, wrong
/// types and out-of-range numbers are `usage` errors. Null counts as omitted.
pub(super) fn validate(name: &str, args: &Value) -> Result<()> {
    let Some(tool) = definition(name) else {
        return Err(StackError::new("unknown_tool", format!("no tool named '{name}'")));
    };
    let schema = &tool["inputSchema"];
    let usage = |message: String| StackError::new("usage", format!("{name}: {message}"));
    let args = match args {
        Value::Null => &serde_json::Map::new(),
        Value::Object(map) => map,
        other => return Err(usage(format!("arguments must be an object, not {other}"))),
    };
    let properties = schema["properties"].as_object().expect("tool schemas list their properties");
    for (key, value) in args {
        let Some(property) = properties.get(key) else {
            let known: Vec<&str> = properties.keys().map(String::as_str).collect();
            let hint = match closest(key, &known) {
                _ if name == "stack_run" && key.starts_with("secret") => {
                    "stack_run grants exactly the secrets the task declares: declare them under [tasks.<name>] secrets = [...] in stack.toml, or use stack_exec with secrets".to_string()
                }
                _ if name == "stack_run" && (key.starts_with("require") || key == "services") => {
                    "stack_run requires exactly the services the task declares: list them under [tasks.<name>] services = [...] in stack.toml, or use stack_exec with require".to_string()
                }
                Some(near) => format!("did you mean `{near}`? {name} accepts: {}", known.join(", ")),
                None => format!("{name} accepts: {}", known.join(", ")),
            };
            return Err(usage(format!("unknown argument `{key}`")).hint(hint));
        };
        // A malformed secret name is the same `invalid_secret` the CLI's `--secret` reports.
        if key == "secrets" {
            if let Some(names) = value.as_array().and_then(|items| items.iter().map(|v| v.as_str().map(String::from)).collect::<Option<Vec<_>>>()) {
                crate::secrets::malformed(&names)?;
            }
        }
        if !value.is_null() {
            check_value(value, property).map_err(|why| {
                let e = usage(format!("`{key}` {why}"));
                match (key.as_str(), value) {
                    ("command", Value::String(s)) => e.hint(format!(
                        "command is an argv list run without a shell, such as [\"echo\", \"hi\"]; for shell syntax use [\"sh\", \"-c\", {}]",
                        Value::String(s.clone())
                    )),
                    _ => e,
                }
            })?;
        }
    }
    for key in schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if args.get(key).is_none_or(Value::is_null) {
            return Err(usage(format!("`{key}` is required")));
        }
    }
    let given = |key: &str| match args.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    };
    for (_, a, b) in CONFLICTS.iter().filter(|(tool, _, _)| *tool == name) {
        if given(a) && given(b) {
            return Err(usage(format!("`{a}` and `{b}` cannot be given together")));
        }
    }
    for (_, a, b) in REQUIRES.iter().filter(|(tool, _, _)| *tool == name) {
        if given(a) && !given(b) {
            return Err(usage(format!("`{a}` needs `{b}: true`")));
        }
    }
    Ok(())
}

/// Why `value` does not fit `property` (one schema of a tool's `properties`), if it does not.
fn check_value(value: &Value, property: &Value) -> std::result::Result<(), String> {
    let kind = property["type"].as_str().unwrap_or_default();
    let shown = |v: &Value| match v {
        Value::String(_) => "a string".to_string(),
        Value::Array(_) => "an array".to_string(),
        Value::Object(_) => "an object".to_string(),
        other => other.to_string(),
    };
    match kind {
        "string" => {
            let s = value.as_str().ok_or_else(|| format!("must be a string, not {}", shown(value)))?;
            if property["pattern"].as_str() == Some(SECRET_NAME_PATTERN) && !secret_name(s) {
                return Err(format!("{s:?} is not a secret name (uppercase letters, digits and _, not starting with a digit)"));
            }
            Ok(())
        }
        "boolean" => value.as_bool().map(drop).ok_or_else(|| format!("must be true or false, not {}", shown(value))),
        "integer" => {
            // Beyond i64 (only u64 is) counts as past any maximum.
            let Some(n) = value.as_i64().or_else(|| value.as_u64().map(|_| i64::MAX)) else {
                return Err(format!("must be a whole number, not {}", shown(value)));
            };
            let (min, max) = (property["minimum"].as_i64(), property["maximum"].as_i64());
            if min.is_some_and(|m| n < m) || max.is_some_and(|m| n > m) {
                let range = match (min, max) {
                    (Some(a), Some(b)) => format!("from {a} to {b}"),
                    (Some(a), None) => format!("at least {a}"),
                    (None, Some(b)) => format!("at most {b}"),
                    (None, None) => unreachable!("only a bound can be out of range"),
                };
                return Err(format!("must be {range}, not {value}"));
            }
            Ok(())
        }
        "array" => {
            let items = value.as_array().ok_or_else(|| format!("must be an array, not {}", shown(value)))?;
            if property["minItems"].as_u64().is_some_and(|m| (items.len() as u64) < m) {
                return Err("must not be empty".into());
            }
            for item in items {
                check_value(item, &property["items"]).map_err(|why| format!("item {item}: {why}"))?;
            }
            Ok(())
        }
        "object" => {
            let map = value.as_object().ok_or_else(|| format!("must be an object, not {}", shown(value)))?;
            for (key, item) in map {
                check_value(item, &property["additionalProperties"]).map_err(|why| format!("key {key:?}: {why}"))?;
            }
            Ok(())
        }
        other => unreachable!("tool schemas use no {other:?} properties"),
    }
}

/// The accepted name `given` most likely meant: one it starts or ends, or one within two edits.
pub(super) fn closest<'a>(given: &str, known: &[&'a str]) -> Option<&'a str> {
    let given = given.to_ascii_lowercase();
    let distance = |a: &str, b: &str| {
        let b: Vec<char> = b.chars().collect();
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut prev = row[0];
            row[0] = i + 1;
            for (j, cb) in b.iter().enumerate() {
                let next = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(row[j + 1] + 1);
                prev = row[j + 1];
                row[j + 1] = next;
            }
        }
        row[b.len()]
    };
    known
        .iter()
        .map(|k| (if k.starts_with(given.as_str()) || given.starts_with(k) { 0 } else { distance(&given, k) }, *k))
        .filter(|(d, _)| *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k)
}

/// What every tool's `structuredContent` is: the `--json` envelope. `data` is the operation's
/// result (see each command's documentation); `error` is set instead when `ok` is false. The
/// shape only: what each field means is in [`super::INSTRUCTIONS`] and `stack://guide`, said once
/// rather than in every tool's definition.
pub(super) fn output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "ok": { "type": "boolean" },
            "passed": { "type": "boolean" },
            "command": { "type": "string" },
            "stack_version": { "type": "string" },
            "schema": { "type": "integer" },
            "duration_ms": { "type": "integer" },
            "data": {},
            "error": {
                "type": "object",
                "properties": {
                    "code": { "type": "string" },
                    "message": { "type": "string" },
                    "hint": { "type": "string" },
                    "retryable": { "type": "boolean" },
                    "next": { "type": "array" },
                    "details": { "type": "array" },
                },
                "required": ["code", "message"],
            },
        },
        "required": ["ok", "passed", "command", "stack_version", "schema", "duration_ms"],
    })
}

// Validation and tools/list use the same immutable schemas. Only clients listing
// the full profile need an output schema attached to each tool.
static TOOLS: LazyLock<Vec<Value>> = LazyLock::new(tool_definitions);

pub(super) fn definition(name: &str) -> Option<&'static Value> {
    TOOLS.iter().find(|t| t["name"] == name)
}

pub(super) fn tools_for(profile: Profile) -> Value {
    let mut tools: Vec<_> = TOOLS.iter().filter(|t| profile.offers(t["name"].as_str().unwrap())).cloned().collect();
    if profile == Profile::Full {
        let schema = output_schema();
        for tool in &mut tools {
            tool["outputSchema"] = schema.clone();
        }
    }
    Value::Array(tools)
}

/// A tool's `title` and behaviour hints, as MCP clients show and use them. `destructive` only
/// means something for a tool that is not read-only.
fn annotations(title: &str, read_only: bool, destructive: Option<bool>, idempotent: bool, open_world: bool) -> Value {
    let mut a = json!({ "title": title, "readOnlyHint": read_only, "idempotentHint": idempotent, "openWorldHint": open_world });
    if let Some(destructive) = destructive {
        a["destructiveHint"] = json!(destructive);
    }
    a
}

/// One tool: its name, description, annotations and input schema. Its title is in its
/// annotations only, where clients look when a tool has no top-level `title`.
fn tool(name: &str, annotations: Value, description: &str, input: Value) -> Value {
    json!({ "name": name, "description": description, "annotations": annotations, "inputSchema": input })
}

/// The deadline and session-cleanup contract `stack_exec` and `stack_run` share.
const EXEC_SESSION: &str = "Own session; timeout excludes time queued behind other calls. Cut short, the session is swept; timed_out after start has error.details[0].cleanup, exec_failed if recorded; a returned result data.cleanup if unconfirmed (a cancelled call gets no reply).";

/// `up` and `ttl` of `stack_exec` and `stack_run`.
fn prepare_schemas(props: &mut Value) {
    props["up"] = json!({ "type": "boolean", "description": "Run stack_up first if needed" });
    props["ttl"] = json!({ "type": "string", "description": "With up: its lease, e.g. \"30m\"" });
}

fn tool_definitions() -> Vec<Value> {
    let mut exec = json!({
        "command": { "type": "array", "items": { "type": "string" }, "minItems": 1, "description": "argv (no shell); use [\"sh\",\"-c\",...] for shell" },
        "require": { "type": "array", "items": { "type": "string" }, "description": "Required services" },
        "require_all": { "type": "boolean", "description": "Require all services" },
        "secrets": { "type": "array", "items": { "type": "string", "pattern": SECRET_NAME_PATTERN }, "description": "fnox secrets (redacted, not ACL)" },
        "timeout_secs": { "type": "integer", "minimum": 1, "description": "Timeout seconds (600)" },
        "timeout": duration_schema("Duration"),
        "install": { "type": "boolean", "description": "Install missing pins" }
    });
    prepare_schemas(&mut exec);
    let mut run = json!({
        "task": { "type": "string" },
        "args": { "type": "array", "items": { "type": "string" }, "description": "Extra args" },
        "timeout_secs": { "type": "integer", "minimum": 1, "description": "Timeout seconds (600)" },
        "timeout": duration_schema("Duration")
    });
    prepare_schemas(&mut run);
    vec![
        tool("stack_inspect", annotations("Inspect stack", true, None, true, false),
            "Show tools, env, services, tasks, ports and `skills`. Use it to inspect a checkout.",
            schema(json!({ "all_skills": { "type": "boolean", "description": "Accepted and ignored since 0.2.0; removed in 0.3.0" } }), &[])),
        tool("stack_skill", annotations("Read tool skill", true, None, true, false),
            "Return SKILL.md of a tool in `skills`. Use it to learn a tool; read, never run.",
            schema(json!({ "tool": { "type": "string", "description": "Tool name" }, "name": { "type": "string", "description": "Skill name" } }), &["tool"])),
        tool("stack_init", annotations("Init stack.toml", false, Some(false), false, false),
            "Write stack.toml in `dir` (never overwrites). Use it on manifest_missing, then stack_compile.",
            dir_schema(json!({
                "tools": { "type": "array", "items": { "type": "string" }, "description": "NAME[=VER]" },
                "services": { "type": "array", "items": { "type": "string" }, "description": "Presets, e.g. postgres@17" },
                "detect": { "type": "boolean", "description": "Detect from project files" }
            }), &[], INIT_DIR)),
        tool("stack_compile", annotations("Compile stack.lock", false, Some(false), true, true),
            "Resolve versions and write stack.lock. Writing, locked too, also removes Stack 0.1.x's provider files. Use it after editing stack.toml or on lock_outdated.",
            schema(json!({
                "update": { "type": "boolean", "description": "Update pins" },
                "locked": { "type": "boolean", "description": "Fail instead of changing stack.lock" },
                "reassign_ports": { "type": "boolean", "description": "New ports" }
            }), &[])),
        tool("stack_up", annotations("Start services", false, Some(false), true, true),
            "Start and verify services. Use it before work needing them; unchanged services are kept, not restarted (call stack_restart after edits).",
            schema(json!({
                "ttl": { "type": "string", "description": "Idle lease TTL" },
                "owner_pid": { "type": "integer", "minimum": 1, "maximum": session::MAX_OWNER_PID, "description": "Lease owner PID" },
                "owner_ancestor": { "type": "string", "description": "Lease ancestor name" },
                "reassign_ports": { "type": "boolean", "description": "Move conflicting ports" },
                "timeout_secs": startup_timeout_schema(),
                "timeout": duration_schema("Duration"),
                "no_init": { "type": "boolean" },
                "reinit": { "type": "array", "items": { "type": "string" }, "description": "Re-run init tasks" },
                "from_snapshot": { "type": "string", "description": "Seed from snapshot" },
                "labels": labels_schema("Session labels")
            }), &[])),
        tool("stack_snapshot_save", annotations("Save snapshot", false, Some(false), false, false),
            "Save postgres/redis data for worktrees to restore. Use it after seeding.",
            schema(json!({
                "name": { "type": "string", "description": "Snapshot name" },
                "services": { "type": "array", "items": { "type": "string" } },
                "force": { "type": "boolean" }
            }), &["name"])),
        tool("stack_snapshot_restore", annotations("Restore snapshot", false, Some(true), true, false),
            "Replace checkout service data with a snapshot. Use it to reset DB state.",
            schema(json!({ "name": { "type": "string" } }), &["name"])),
        tool("stack_snapshot_list", annotations("List snapshots", true, None, true, false),
            "List project snapshots. Use it to find one to restore.",
            schema(json!({}), &[])),
        tool("stack_snapshot_rm", annotations("Remove snapshot", false, Some(true), true, false),
            "Delete a project snapshot. Use it to free disk.",
            schema(json!({ "name": { "type": "string" } }), &["name"])),
        tool("stack_install", annotations("Install tools", false, Some(false), true, true),
            "Install locked tools without starting services. Use it on tools_not_installed.",
            schema(json!({}), &[])),
        tool("stack_restart", annotations("Restart services", false, Some(false), false, false),
            "Restart and verify services. Use it after code edits: `watch` only reports, it never reloads.",
            schema(json!({
                "services": { "type": "array", "items": { "type": "string" } },
                "changed": { "type": "boolean", "description": "Watched-changed only" },
                "timeout_secs": startup_timeout_schema(),
                "timeout": duration_schema("Duration")
            }), &[])),
        tool("stack_logs", annotations("Service logs", true, None, true, false),
            "Return recent service output. Use it when a check fails.",
            schema(fleet_props(json!({
                "service": { "type": "string" },
                "tail": { "type": "integer", "minimum": 1, "maximum": 10000, "description": "Lines (100)" },
                "since_start": { "type": "boolean", "description": "Current run only" },
                "since": { "type": "string", "description": "Span, e.g. 10m" },
                "grep": { "type": "string", "description": "Substring" },
                "ignore_case": { "type": "boolean" },
                "cursor": { "type": "string", "description": "A result's cursor: only newer output (\"\" to begin)" }
            }), "Read", false), &[])),
        tool("stack_env", annotations("Command env", true, None, true, false),
            "Return stack_exec env. Use it for unwrapped tools; prefer stack_exec.",
            schema(json!({}), &[])),
        tool("stack_status", annotations("Check services", true, None, true, false),
            "Verify services and renew lease. Start here; edited `watch` files: nothing reloads them, so call stack_restart.",
            schema(fleet_props(json!({}), "Check", true), &[])),
        tool("stack_exec", annotations("Run command", false, None, false, true),
            &format!("Run argv (no shell) with stack env; unverified endpoints withheld. Use it outside tasks; check exit_code. {EXEC_SESSION}"),
            schema(exec, &["command"])),
        tool("stack_run", annotations("Run task", false, None, false, true),
            &format!("Run a stack.toml task with its secrets once its services verify; unverified endpoints withheld. Use it for tests; check exit_code. {EXEC_SESSION}"),
            schema(run, &["task"])),
        tool("stack_renew", annotations("Renew lease", false, Some(false), true, false),
            "Renew session lease. Use it during idle work.",
            schema(json!({ "ttl": { "type": "string", "description": "New TTL" } }), &[])),
        tool("stack_down", annotations("Stop services", false, Some(true), true, false),
            "Stop services; stop_unconfirmed while a started command runs. Use it when finished; keeps data unless purge.",
            schema(fleet_props(json!({
                "stop_supervisor": { "type": "boolean", "description": "Accepted and ignored since 0.2.0; removed in 0.3.0" },
                "purge": { "type": "boolean", "description": "Delete service data (with labels: server must allow)" },
                "forget_unrecorded": { "type": "boolean", "description": "Forget dead unrecorded cmds" }
            }), "Stop", false), &[])),
        tool("stack_gc", annotations("Reclaim sessions", false, Some(true), true, false),
            "Reclaim expired sessions and deleted checkouts machine-wide. Use it for cleanup only.",
            dir_schema(json!({
                "reclaim_data": { "type": "boolean", "description": "Delete their data" },
                "stop_orphans": { "type": "boolean", "description": "Accepted and ignored since 0.2.0; removed in 0.3.0" },
                "dry_run": { "type": "boolean" }
            }), &[], REPORTED_DIR)),
        tool("stack_ps", annotations("List checkouts", true, None, true, false),
            "List checkouts machine-wide. Use it to see what runs where.",
            dir_schema(json!({
                "no_size": { "type": "boolean" },
                "project": { "type": "boolean", "description": "Only dir's project" },
                "state": { "type": "string", "description": "Filter by state" },
                "labels": labels_schema("Match labels"),
                "worktrees": { "type": "boolean", "description": "Include unstarted worktrees" }
            }), &[], "Base dir for project/worktrees")),
        tool("stack_mv", annotations("Move checkout", false, Some(false), false, false),
            "Move checkout records, ports and data to a new path. Use it after moving one.",
            dir_schema(json!({
                "from": { "type": "string" },
                "to": { "type": "string" }
            }), &["from", "to"], "Base for relative from/to")),
        tool("stack_doctor", annotations("Check setup", true, None, true, false),
            "Check project settings, tools and storage. Use it to diagnose setup failures.",
            schema(json!({}), &[])),
        tool("stack_errors", annotations("List error codes", true, None, true, false),
            "List error codes and fixes. Use it to inspect a code.",
            dir_schema(json!({}), &[], REPORTED_DIR)),
    ]
}
