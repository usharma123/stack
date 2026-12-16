use super::*;
use super::schema::{closest, output_schema, SECRET_NAME_PATTERN};

/// Run one `tools/call` with every tool offered. `roots` are the client's MCP roots: `None`
/// when it offers none.
fn call(params: &Value, roots: Option<&[PathBuf]>) -> Value {
    call_in(Profile::Full, Policy::default(), params, roots)
}

fn call_in(profile: Profile, policy: Policy, params: &Value, roots: Option<&[PathBuf]>) -> Value {
    call_at(profile, &policy, params, resolve_call(profile, &policy, params, roots))
}

fn project(name: &str, args: &Value, roots: Option<&[PathBuf]>) -> Result<Option<PathBuf>> {
    Ok(locate(name, args, roots, None)?.map(|d| d.root))
}

#[test]
fn startup_timeouts_are_whole_seconds_of_at_least_one() {
    assert_eq!(startup_timeout(&json!({})).unwrap(), session::DEFAULT_STARTUP_TIMEOUT);
    assert_eq!(startup_timeout(&json!({ "timeout_secs": null })).unwrap(), session::DEFAULT_STARTUP_TIMEOUT);
    assert_eq!(startup_timeout(&json!({ "timeout_secs": 1 })).unwrap(), Duration::from_secs(1));
    assert_eq!(startup_timeout(&json!({ "timeout_secs": 86400 })).unwrap(), Duration::from_secs(86400));
    for bad in [json!(0), json!(-1), json!(1.5), json!("30"), json!(true), json!([5])] {
        let e = startup_timeout(&json!({ "timeout_secs": bad })).unwrap_err();
        assert_eq!(e.code, "usage", "{bad}");
    }
}

/// Whether `value` fits `schema`, for the keywords the output schema uses.
fn fits(value: &Value, schema: &Value) -> bool {
    let typed = match schema["type"].as_str() {
        Some("object") => value.is_object(),
        Some("boolean") => value.is_boolean(),
        Some("string") => value.is_string(),
        Some("array") => value.is_array(),
        Some("integer") => value.is_u64() || value.is_i64(),
        Some(_) => false,
        None => true,
    };
    let required = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).all(|k| value.get(k).is_some());
    let properties = schema["properties"].as_object().into_iter().flatten().all(|(k, s)| value.get(k).is_none_or(|v| fits(v, s)));
    typed && required && properties
}

#[test]
fn every_tool_advertises_the_envelope_its_results_follow() {
    for tool in tools_for(Profile::Full, &Policy::default()).as_array().unwrap() {
        assert_eq!(tool["outputSchema"], output_schema(), "{}", tool["name"]);
    }
    // An error result and a success result both fit it.
    let failed = call(&json!({ "name": "stack_nope", "arguments": {} }), None);
    assert_eq!(failed["isError"], true);
    assert!(fits(&failed["structuredContent"], &output_schema()), "{failed}");
    let usage = call(&json!({ "name": "stack_exec", "arguments": { "command": "echo hi" } }), None);
    assert!(fits(&usage["structuredContent"], &output_schema()) && usage["structuredContent"]["error"]["hint"].is_string(), "{usage}");
    // Read-only: inspect writes nothing and asks no provider for an `[env]`-only project.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stack.toml"), "[env]\nA = 'b'\n").unwrap();
    let fine = call(&json!({ "name": "stack_inspect", "arguments": { "dir": dir.path() } }), None);
    assert_eq!(fine["structuredContent"]["ok"], true, "{fine}");
    assert!(fits(&fine["structuredContent"], &output_schema()), "{fine}");
    assert!(!dir.path().join(".stack").exists() && !dir.path().join("stack.lock").exists());
    assert!(!fits(&json!({ "data": 1 }), &output_schema()) && !fits(&json!({ "ok": false, "error": { "code": 1 } }), &output_schema()));
}

#[test]
fn every_tool_schema_is_closed_and_uses_only_what_validation_checks() {
    fn walk(property: &Value) {
        match property["type"].as_str() {
            Some("string") => assert!(property["pattern"].is_null() || property["pattern"] == SECRET_NAME_PATTERN, "{property}"),
            Some("boolean" | "integer") => {}
            Some("array") => walk(&property["items"]),
            Some("object") => assert_eq!(property["additionalProperties"], json!({ "type": "string" }), "{property}"),
            other => panic!("unchecked property type {other:?}: {property}"),
        }
    }
    for tool in tools_for(Profile::Full, &Policy::default()).as_array().unwrap() {
        let schema = &tool["inputSchema"];
        assert_eq!(schema["additionalProperties"], false, "{tool}");
        schema["properties"].as_object().unwrap().values().for_each(walk);
    }
}

#[test]
fn arguments_are_checked_before_a_project_is_opened() {
    for args in [json!(["command"]), json!("echo hi"), json!(5)] {
        let e = validate("stack_exec", &args).unwrap_err();
        assert_eq!(e.code, "usage", "{args}");
        assert!(e.message.contains("arguments must be an object"), "{}", e.message);
    }
    validate("stack_status", &Value::Null).unwrap();
    let e = validate("stack_status", &json!({ "dir": 5 })).unwrap_err();
    assert!(e.message.contains("`dir` must be a string"), "{}", e.message);
    // An unknown tool is named as such, whatever its arguments, before any directory is read.
    let called = call(&json!({ "name": "stack_nope", "arguments": { "dir": "/does/not/exist" } }), None);
    assert_eq!(called["structuredContent"]["error"]["code"], "unknown_tool");
    let called = call(&json!({ "name": "stack_status", "arguments": { "dir": "/does/not/exist", "extra": 1 } }), None);
    assert_eq!(called["structuredContent"]["error"]["code"], "usage");
}

#[test]
fn misspelled_arguments_suggest_the_accepted_name() {
    let known = ["command", "require", "require_all", "secrets", "timeout_secs", "dir"];
    assert_eq!(closest("secret", &known), Some("secrets"));
    assert_eq!(closest("timeout", &known), Some("timeout_secs"));
    assert_eq!(closest("Command", &known), Some("command"));
    assert_eq!(closest("requir_all", &known), Some("require_all"));
    assert_eq!(closest("environment", &known), None);
}

/// Keep discovery inside this checkout even when TMPDIR is in a Stack project.
pub(super) fn checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    dir
}

#[test]
fn the_project_is_an_absolute_dir_or_the_only_root_never_the_cwd() {
    let dir = checkout();
    let root = dir.path().canonicalize().unwrap();
    assert_eq!(project("stack_status", &json!({ "dir": dir.path() }), None).unwrap(), Some(root.clone()));
    let only = [dir.path().to_path_buf()];
    assert_eq!(project("stack_status", &json!({}), Some(&only)).unwrap(), Some(root.clone()));
    // An explicit dir wins over roots.
    assert_eq!(project("stack_status", &json!({ "dir": dir.path() }), Some(&[PathBuf::from("/a"), PathBuf::from("/b")])).unwrap(), Some(root.clone()));
    for roots in [None, Some(&[][..]), Some(&[PathBuf::from("/a"), PathBuf::from("/b")][..])] {
        let e = project("stack_down", &json!({}), roots).unwrap_err();
        assert_eq!(e.code, "usage", "{roots:?}");
        assert!(e.hint.unwrap().contains("absolute path"));
    }
    let e = project("stack_down", &json!({ "dir": "." }), None).unwrap_err();
    assert!(e.message.contains("absolute"), "{}", e.message);
    assert_eq!(project("stack_down", &json!({ "dir": "/does/not/exist" }), None).unwrap_err().code, "dir_not_found");
    // Machine-wide tools need none, and take the only root when there is one.
    assert_eq!(project("stack_gc", &json!({}), None).unwrap(), None);
    assert_eq!(project("stack_ps", &json!({}), Some(&only)).unwrap(), Some(root.clone()));
    let called = call(&json!({ "name": "stack_status", "arguments": { "dir": "/does/not/exist" } }), None);
    assert!(called["structuredContent"].get("project").is_none(), "an unresolved dir is not reported as the project");
    // Whatever the server's working directory, a call without `dir` names none.
    let called = call(&json!({ "name": "stack_down", "arguments": {} }), None);
    assert_eq!(called["structuredContent"]["error"]["code"], "usage", "{called}");
    // A machine-wide mv given relative paths and no `dir` has nothing to resolve them against.
    let called = call(&json!({ "name": "stack_mv", "arguments": { "from": "a", "to": "b" } }), None);
    assert!(called["structuredContent"]["error"]["message"].as_str().unwrap().contains("must be an absolute path"), "{called}");
    // Every result names the checkout it acted on.
    std::fs::write(dir.path().join("stack.toml"), "[env]\nA = 'b'\n").unwrap();
    let called = call(&json!({ "name": "stack_inspect", "arguments": { "dir": dir.path() } }), None);
    assert_eq!(called["structuredContent"]["project"], json!(root), "{called}");
    // `dir` is optional in the schema (roots may supply it) but never defaults to the cwd.
    for tool in tools_for(Profile::Full, &Policy::default()).as_array().unwrap() {
        let dir = tool["inputSchema"]["properties"]["dir"]["description"].as_str().unwrap();
        assert!(!dir.contains("cwd") && !dir.contains("default"), "{}: {dir}", tool["name"]);
    }
}

#[test]
fn timeouts_take_seconds_or_a_duration_but_not_both() {
    let default = Duration::from_secs(600);
    assert_eq!(timeout_arg(&json!({ "timeout": "90s" }), default).unwrap(), Duration::from_secs(90));
    assert_eq!(timeout_arg(&json!({ "timeout": "5m" }), default).unwrap(), Duration::from_secs(300));
    assert_eq!(timeout_arg(&json!({ "timeout": "45" }), default).unwrap(), Duration::from_secs(45));
    assert_eq!(timeout_arg(&json!({ "timeout_secs": 7 }), default).unwrap(), Duration::from_secs(7));
    assert_eq!(timeout_arg(&json!({ "timeout": null, "timeout_secs": null }), default).unwrap(), default);
    assert_eq!(timeout_arg(&json!({}), default).unwrap(), default);
    for bad in [json!({ "timeout": "0s" }), json!({ "timeout": "soon" }), json!({ "timeout": "5x" }), json!({ "timeout": 5 })] {
        assert_eq!(timeout_arg(&bad, default).unwrap_err().code, "usage", "{bad}");
    }
    for tool in ["stack_up", "stack_restart", "stack_exec", "stack_run"] {
        let mut args = json!({ "timeout": "5m", "timeout_secs": 300 });
        if tool == "stack_exec" {
            args["command"] = json!(["true"]);
        }
        if tool == "stack_run" {
            args["task"] = json!("test");
        }
        let e = validate(tool, &args).unwrap_err();
        assert!(e.message.contains("cannot be given together"), "{tool}: {}", e.message);
        args.as_object_mut().unwrap().remove("timeout_secs");
        assert!(validate(tool, &args).is_ok(), "{tool}");
    }
}

#[test]
fn stack_run_points_a_requirement_argument_at_the_tasks_services() {
    for key in ["require", "require_all", "services"] {
        let e = validate("stack_run", &json!({ "task": "t", key: ["db"] })).unwrap_err();
        assert_eq!(e.code, "usage", "{key}");
        assert!(e.hint.as_deref().unwrap().contains("[tasks.<name>] services = [...]"), "{key}: {e:?}");
    }
}

#[test]
fn every_tool_says_what_it_does_and_how_it_behaves() {
    // Each tool names a concrete use case, trigger or effect.
    let mut guidance = std::collections::BTreeMap::from([
        ("stack_compile", "lock_outdated"),
        ("stack_doctor", "Diagnose"),
        ("stack_down", "stop_unconfirmed"),
        ("stack_env", "unwrapped"),
        ("stack_errors", "fixes"),
        ("stack_exec", "outside tasks"),
        ("stack_gc", "expired"),
        ("stack_init", "manifest_missing"),
        ("stack_inspect", "Preview"),
        ("stack_install", "tools_not_installed"),
        ("stack_logs", "failed check"),
        ("stack_mv", "after moving"),
        ("stack_ps", "machine-wide"),
        ("stack_renew", "idle"),
        ("stack_restart", "after edits"),
        ("stack_run", "declared task"),
        ("stack_skill", "SKILL.md"),
        ("stack_snapshot_list", "restore"),
        ("stack_snapshot_restore", "Replace"),
        ("stack_snapshot_rm", "Delete"),
        ("stack_snapshot_save", "seeded"),
        ("stack_status", "stack_restart"),
        ("stack_up", "verify"),
    ]);
    for tool in tools_for(Profile::Full, &Policy::default()).as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let description = tool["description"].as_str().unwrap();
        assert!(description.len() < 400, "{name}: description is {} bytes", description.len());
        let cue = guidance.remove(name).unwrap_or_else(|| panic!("unexpected tool {name}"));
        assert!(description.contains(cue), "{name}: missing {cue:?} in {description}");
        assert!(tool["annotations"]["title"].is_string() && tool.get("title").is_none(), "{name}: the title is in the annotations, once");
        for hint in ["readOnlyHint", "idempotentHint", "openWorldHint"] {
            assert!(tool["annotations"][hint].is_boolean(), "{name}: {hint}");
        }
        if tool["annotations"]["readOnlyHint"] == true {
            assert!(tool["annotations"].get("destructiveHint").is_none(), "{name}: a read-only tool destroys nothing");
        }
        // Only an argument whose name says it all goes without a description.
        const SELF_EXPLANATORY: &[&str] = &["force", "dry_run", "from", "to", "task", "service", "services", "ignore_case", "no_size", "no_init", "name"];
        for (key, property) in tool["inputSchema"]["properties"].as_object().unwrap() {
            let described = property["description"].as_str().is_some_and(|d| !d.is_empty());
            assert!(described || SELF_EXPLANATORY.contains(&key.as_str()), "{name}.{key} has no description");
            assert!(property["description"].as_str().map_or(0, str::len) <= 80, "{name}.{key}: one short line");
        }
    }
    assert!(guidance.is_empty(), "missing tools: {guidance:?}");
    let annotation = |name: &str, hint: &str| tools_for(Profile::Full, &Policy::default()).as_array().unwrap().iter().find(|t| t["name"] == name).unwrap()["annotations"][hint].clone();
    for name in ["stack_inspect", "stack_status", "stack_logs", "stack_skill", "stack_doctor", "stack_ps", "stack_env"] {
        assert_eq!(annotation(name, "readOnlyHint"), true, "{name}");
    }
    for name in ["stack_up", "stack_run", "stack_down", "stack_gc"] {
        assert_eq!(annotation(name, "destructiveHint"), true, "{name}");
    }
    for name in ["stack_up", "stack_down", "stack_compile", "stack_install"] {
        assert_eq!(annotation(name, "idempotentHint"), true, "{name}");
    }
}

#[test]
fn labels_are_an_object_of_strings_checked_before_anything_runs() {
    assert!(validate("stack_up", &json!({ "labels": { "agent": "claude" } })).is_ok());
    let e = validate("stack_up", &json!({ "labels": { "agent": 1 } })).unwrap_err();
    assert!(e.message.contains("`labels` key \"agent\": must be a string"), "{}", e.message);
    assert!(validate("stack_up", &json!({ "labels": ["agent=claude"] })).unwrap_err().message.contains("must be an object"));
    // A key the CLI's --label would refuse is refused the same way, before any project is opened.
    let called = call(&json!({ "name": "stack_up", "arguments": { "dir": "/", "labels": { "bad key": "v" } } }), None);
    assert_eq!(called["structuredContent"]["error"]["code"], "usage", "{called}");
    assert!(called["structuredContent"]["error"]["hint"].as_str().unwrap().contains("KEY=VALUE"), "{called}");
    for (tool, args) in [("stack_ps", json!({ "labels": { "a": "b" } })), ("stack_status", json!({ "labels": { "a": "b" } })), ("stack_logs", json!({ "labels": {} })), ("stack_down", json!({ "labels": { "a": "b" } }))] {
        assert!(validate(tool, &args).is_ok(), "{tool}");
    }
}

#[test]
fn a_machine_wide_purge_needs_the_servers_consent_and_a_scoped_one_does_not() {
    let by_label = json!({ "labels": { "agent": "claude" }, "purge": true });
    let allowed = Policy { host_purge: true, ..Policy::default() };
    for profile in [Profile::Full, Profile::Core] {
        // Refused before anything is located or stopped: no dir, no roots, nothing runs.
        let called = call_in(profile, Policy::default(), &json!({ "name": "stack_down", "arguments": by_label }), None);
        let error = &called["structuredContent"]["error"];
        assert_eq!(error["code"], "host_purge_disabled", "{profile:?}: {called}");
        assert!(error["hint"].as_str().unwrap().contains("--allow-host-purge"), "{called}");
        assert_eq!(error["retryable"], false, "{called}");
    }
    let refused = |args: Value| permitted(&Policy::default(), "stack_down", &args).is_err();
    assert!(refused(by_label.clone()));
    assert!(refused(json!({ "dir": "/w", "labels": { "a": "b" }, "purge": true })), "dir does not scope a label selection");
    // Scoped to one checkout or dir's project, or not purging: as before.
    assert!(!refused(json!({ "dir": "/w", "purge": true })));
    assert!(!refused(json!({ "dir": "/w", "project": true, "purge": true })));
    assert!(!refused(json!({ "dir": "/w", "project": true, "labels": { "a": "b" }, "purge": true })));
    assert!(!refused(json!({ "labels": { "a": "b" } })));
    assert!(!refused(json!({ "labels": {}, "purge": true })), "an empty selection selects nothing machine-wide");
    assert!(permitted(&allowed, "stack_down", &by_label).is_ok());
    assert!(permitted(&Policy::default(), "stack_gc", &json!({ "reclaim_data": true })).is_ok(), "gc reclaims only deleted checkouts");
}

#[test]
fn fleet_calls_by_label_or_all_need_no_checkout_and_by_project_need_one() {
    let needs = |name: &str, args: Value| needs_roots(Profile::Full, &Policy::default(), &json!({ "name": name, "arguments": args }));
    assert!(needs("stack_status", json!({})));
    assert!(!needs("stack_status", json!({ "all": true })));
    assert!(!needs("stack_status", json!({ "labels": { "agent": "claude" } })));
    assert!(needs("stack_status", json!({ "labels": {} })), "an empty selection selects nothing");
    assert!(needs("stack_down", json!({ "project": true, "labels": { "a": "b" } })), "project is dir's project");
    assert!(!needs("stack_logs", json!({ "labels": { "a": "b" } })));
    assert!(needs("stack_logs", json!({ "project": true })));
    assert!(!needs("stack_ps", json!({})));
    assert!(needs("stack_ps", json!({ "project": true })), "project-scoped ps uses dir or sole root");
    assert!(needs("stack_ps", json!({ "worktrees": true })), "worktree-scoped ps uses dir or sole root");
    assert!(!needs_roots(Profile::Core, &Policy::default(), &json!({ "name": "stack_inspect", "arguments": {} })), "excluded core tools never wait for roots");
    assert_eq!(project("stack_down", &json!({ "labels": { "a": "b" } }), None).unwrap(), None);
    assert_eq!(project("stack_down", &json!({ "project": true }), None).unwrap_err().code, "usage");
    assert!(validate("stack_status", &json!({ "all": true, "project": true })).unwrap_err().message.contains("cannot be given together"));
    assert!(validate("stack_down", &json!({ "forget_unrecorded": true, "labels": { "a": "b" } })).is_err());
    // Without a selection a fleet tool acts on one checkout, as before.
    let ctx = ctx(None);
    assert!(!fleet_filter(&json!({}), &ctx).unwrap().active());
    assert_eq!(fleet_filter(&json!({ "project": true }), &ctx).unwrap_err().code, "usage");
    let called = call(&json!({ "name": "stack_ps", "arguments": { "project": true } }), None);
    assert_eq!(called["structuredContent"]["error"]["code"], "usage", "{called}");
    let called = call(&json!({ "name": "stack_ps", "arguments": { "state": "happy" } }), None);
    assert_eq!(called["structuredContent"]["error"]["code"], "usage", "{called}");
}

#[test]
fn up_and_restart_advertise_their_timeout() {
    let tools = tools_for(Profile::Full, &Policy::default());
    for name in ["stack_up", "stack_restart"] {
        let tool = tools.as_array().unwrap().iter().find(|t| t["name"] == name).unwrap();
        assert_eq!(tool["inputSchema"]["properties"]["timeout_secs"]["minimum"], 1, "{tool}");
    }
}

/// The names of the tools `profile` lists.
fn names(profile: Profile) -> Vec<String> {
    tools_for(profile, &Policy::default()).as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
}

#[test]
fn exec_and_run_describe_their_deadline_and_session_cleanup() {
    let tools = tools_for(Profile::Full, &Policy::default());
    for name in ["stack_exec", "stack_run"] {
        let tool = tools.as_array().unwrap().iter().find(|t| t["name"] == name).unwrap();
        let description = tool["description"].as_str().unwrap();
        for said in [
            "Own session", "timeout starts at planning, after queueing and checkout discovery",
            "session is swept", "After launch, timed_out has error.details[0].cleanup", "as does exec_failed if recorded",
            "Results have data.cleanup if unconfirmed", "cancelled call gets no reply",
        ] {
            assert!(description.contains(said), "{name} omits {said:?}: {description}");
        }
    }
}

#[test]
fn tools_list_stays_small_and_keeps_the_output_schema() {
    let size = |profile| json!({ "tools": tools_for(profile, &Policy::default()) }).to_string().len();
    let (full, core) = (size(Profile::Full), size(Profile::Core));
    assert!(full < 26_800, "full tools/list is {full} bytes");
    assert!(core < 10_000, "core tools/list is {core} bytes");
    // The envelope keeps its whole shape, without the prose said once in the instructions.
    let schema = output_schema();
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&schema["properties"]), ["ok", "passed", "command", "stack_version", "schema", "duration_ms", "project", "data", "error"]);
    assert_eq!(keys(&schema["properties"]["error"]["properties"]), ["code", "message", "hint", "retryable", "next", "details"]);
    assert_eq!(schema["required"], json!(["ok", "passed", "command", "stack_version", "schema", "duration_ms"]));
    assert!(!schema.to_string().contains("description"), "{schema}");
    for word in ["`passed`", "`retryable`", "`next`", "`details`"] {
        assert!(INSTRUCTIONS.contains(word), "the instructions explain {word}");
    }
}

#[test]
fn the_core_profile_offers_the_daily_loop_and_names_the_rest_unknown() {
    assert_eq!(names(Profile::Core), ["stack_up", "stack_restart", "stack_logs", "stack_status", "stack_exec", "stack_run", "stack_down", "stack_ps"]);
    // The same definitions as the full profile, without the output schema.
    let full = tools_for(Profile::Full, &Policy::default());
    for tool in tools_for(Profile::Core, &Policy::default()).as_array().unwrap() {
        let mut same = full.as_array().unwrap().iter().find(|t| t["name"] == tool["name"]).unwrap().clone();
        same.as_object_mut().unwrap().remove("outputSchema");
        assert_eq!(*tool, same);
    }
    let refused = call_in(Profile::Core, Policy::default(), &json!({ "name": "stack_inspect", "arguments": { "dir": "/does/not/exist" } }), None);
    let error = &refused["structuredContent"]["error"];
    assert_eq!((refused["isError"].clone(), error["code"].clone()), (json!(true), json!("unknown_tool")), "{refused}");
    assert!(error["hint"].as_str().unwrap().contains("--profile full"), "{error}");
    assert!(refused["structuredContent"].get("project").is_none(), "nothing was resolved: {refused}");
    // A name no profile has is unknown as on a full server; core tools are checked as ever.
    let unknown = call_in(Profile::Core, Policy::default(), &json!({ "name": "stack_nope", "arguments": {} }), None);
    assert_eq!(unknown["structuredContent"]["error"]["code"], "unknown_tool");
    assert!(!unknown["structuredContent"]["error"]["hint"].as_str().unwrap_or_default().contains("--profile"), "{unknown}");
    let relative = call_in(Profile::Core, Policy::default(), &json!({ "name": "stack_status", "arguments": { "dir": "relative" } }), None);
    assert_eq!(relative["structuredContent"]["error"]["code"], "usage", "{relative}");
    assert!(Profile::Core.instructions(&Policy::default()).contains("--profile core") && !Profile::Full.instructions(&Policy::default()).contains("--profile core"));
}

#[test]
fn dir_finds_the_nearest_manifest_up_to_the_worktree_root_except_for_init() {
    let tmp = tempfile::tempdir().unwrap();
    let top = tmp.path().canonicalize().unwrap();
    let repo = top.join("repo");
    let deep = repo.join("src/deep");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir(repo.join(".git")).unwrap();
    // Above the worktree root does not count: the call keeps its own `dir`.
    std::fs::write(top.join("stack.toml"), "[env]\nA = 'b'\n").unwrap();
    assert_eq!(project("stack_status", &json!({ "dir": deep }), None).unwrap(), Some(deep.clone()));
    let missing = call(&json!({ "name": "stack_inspect", "arguments": { "dir": deep } }), None);
    let error = &missing["structuredContent"]["error"];
    assert_eq!(error["code"], "manifest_missing", "{missing}");
    assert!(error["message"].as_str().unwrap().contains(&format!("up to {}", repo.display())), "{error}");
    assert!(error["hint"].as_str().unwrap().contains("stack_init"), "{error}");
    assert_eq!(missing["structuredContent"]["project"], json!(deep));

    std::fs::write(repo.join("stack.toml"), "[env]\nA = 'b'\n").unwrap();
    assert_eq!(project("stack_status", &json!({ "dir": deep }), None).unwrap(), Some(repo.clone()));
    assert_eq!(project("stack_status", &json!({ "dir": repo }), None).unwrap(), Some(repo.clone()));
    // A single root inside the checkout finds it too.
    assert_eq!(project("stack_down", &json!({}), Some(std::slice::from_ref(&deep))).unwrap(), Some(repo.clone()));
    let found = call(&json!({ "name": "stack_inspect", "arguments": { "dir": deep } }), None);
    assert_eq!(found["structuredContent"]["ok"], true, "{found}");
    assert_eq!(found["structuredContent"]["project"], json!(repo), "the envelope names the checkout found");
    // The nearest wins.
    std::fs::write(repo.join("src/stack.toml"), "").unwrap();
    assert_eq!(project("stack_status", &json!({ "dir": deep }), None).unwrap(), Some(repo.join("src")));
    // Project-scoped `stack_ps` walks upward just like `stack_status`.
    assert_eq!(project("stack_ps", &json!({ "dir": deep, "project": true }), None).unwrap(), Some(repo.join("src")));

    // stack_init writes in exactly `dir`; machine-wide tools search nothing either.
    assert_eq!(project("stack_init", &json!({ "dir": deep }), None).unwrap(), Some(deep.clone()));
    assert_eq!(project("stack_mv", &json!({ "dir": deep, "from": "a", "to": "b" }), None).unwrap(), Some(deep.clone()));
    let init = call(&json!({ "name": "stack_init", "arguments": { "dir": deep } }), None);
    assert_eq!(init["structuredContent"]["ok"], true, "{init}");
    assert_eq!(init["structuredContent"]["project"], json!(deep));
    assert!(deep.join("stack.toml").is_file());

    // Still absolute, still existing, and never a regular file.
    assert_eq!(project("stack_status", &json!({ "dir": "repo/src" }), None).unwrap_err().code, "usage");
    assert_eq!(project("stack_status", &json!({ "dir": repo.join("nope") }), None).unwrap_err().code, "dir_not_found");
    assert_eq!(project("stack_status", &json!({ "dir": repo.join("stack.toml") }), None).unwrap_err().code, "usage");
}

#[test]
fn watching_is_described_as_reporting_never_as_reloading() {
    assert!(INSTRUCTIONS.contains("only makes stack_status, stack_exec and stack_run report changed files"), "{INSTRUCTIONS}");
    let tools = tools_for(Profile::Full, &Policy::default());
    let description = |name: &str| {
        tools.as_array().unwrap().iter().find(|t| t["name"] == name).unwrap()["description"].as_str().unwrap().to_string()
    };
    assert!(description("stack_up").contains("kept, not restarted"));
    assert!(description("stack_status").contains("nothing reloads them, so call stack_restart"));
    assert!(description("stack_restart").contains("it never reloads"));
}

/// Each argument says what it does now: `locked` keeps stack.lock as it is while the other
/// writes of a compile still happen, and the arguments kept for compatibility do nothing.
#[test]
fn arguments_describe_what_they_do_now() {
    let tools = tools_for(Profile::Full, &Policy::default());
    let property = |tool: &str, key: &str| {
        tools.as_array().unwrap().iter().find(|t| t["name"] == tool).unwrap()["inputSchema"]["properties"][key]["description"].as_str().unwrap().to_string()
    };
    assert_eq!(property("stack_compile", "locked"), "Fail instead of changing stack.lock");
    assert!(tools.as_array().unwrap().iter().find(|t| t["name"] == "stack_compile").unwrap()["description"]
        .as_str()
        .unwrap()
        .contains("Even locked mode removes Stack 0.1.x provider files."));
    for (tool, key) in [("stack_inspect", "all_skills"), ("stack_down", "stop_supervisor"), ("stack_gc", "stop_orphans")] {
        assert_eq!(property(tool, key), "Accepted and ignored since 0.2.0; removed in 0.3.0", "{tool}.{key}");
    }
}

#[cfg(unix)]
fn make_fifo(path: &std::path::Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `cpath` is a NUL-terminated path; `mkfifo` creates a FIFO at that path.
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo({}) failed: {}", path.display(), std::io::Error::last_os_error());
}

#[cfg(unix)]
#[test]
fn a_cancelled_mcp_exec_with_up_warns_once_on_stderr_when_setup_cleanup_is_unconfirmed() {
    use std::fs::OpenOptions;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    std::fs::create_dir_all(&app_dir).unwrap();

    let ready_fifo = dir.path().join("ready.fifo");
    let release_fifo = dir.path().join("release.fifo");
    make_fifo(&ready_fifo);
    make_fifo(&release_fifo);
    let ready_rw = OpenOptions::new().read(true).write(true).open(&ready_fifo).unwrap();
    let ready_unblock = ready_rw.try_clone().unwrap();
    let release_rw = OpenOptions::new().read(true).write(true).open(&release_fifo).unwrap();

    let worker_pl = dir.path().join("worker.pl");
    #[cfg(target_os = "macos")]
    let (started_rw, started_unblock, mut target_rw) = {
        let started_fifo = dir.path().join("started.fifo");
        let target_fifo = dir.path().join("target.fifo");
        make_fifo(&started_fifo);
        make_fifo(&target_fifo);
        let started_rw = OpenOptions::new().read(true).write(true).open(&started_fifo).unwrap();
        let started_unblock = started_rw.try_clone().unwrap();
        let target_rw = OpenOptions::new().read(true).write(true).open(&target_fifo).unwrap();
        let worker = format!(
            concat!(
                "use POSIX qw(setpgid getpgrp);\n",
                "$SIG{{TERM}} = 'IGNORE';\n",
                "$SIG{{ALRM}} = sub {{ exit 0 }};\n",
                "alarm(30);\n",
                "open my $st, '>', '{started}' or die $!;\n",
                "print $st \"$$ $ARGV[0]\\n\";\n",
                "close $st;\n",
                "open my $tg, '<', '{target}' or die $!;\n",
                "my $pgid = <$tg>; close $tg;\n",
                "chomp $pgid;\n",
                "defined setpgid(0, $pgid) or die \"setpgid($pgid): $!\";\n",
                "open my $rd, '>', '{ready}' or die $!;\n",
                "print $rd \"$$ \" . getpgrp() . \" $ARGV[0]\\n\";\n",
                "close $rd;\n",
                "open my $rel, '<', '{release}' or die $!;\n",
                "scalar <$rel>;\n",
            ),
            started = started_fifo.display(),
            target = target_fifo.display(),
            ready = ready_fifo.display(),
            release = release_fifo.display(),
        );
        std::fs::write(&worker_pl, worker).unwrap();
        (started_rw, started_unblock, target_rw)
    };

    #[cfg(not(target_os = "macos"))]
    {
        let worker = format!(
            concat!(
                "use POSIX qw(setpgid getpgrp);\n",
                "$SIG{{TERM}} = 'IGNORE';\n",
                "$SIG{{ALRM}} = sub {{ exit 0 }};\n",
                "alarm(30);\n",
                "defined setpgid(0, 0) or die \"setpgid(0, 0): $!\";\n",
                "open my $rd, '>', '{ready}' or die $!;\n",
                "print $rd \"$$ \" . getpgrp() . \" $ARGV[0]\\n\";\n",
                "close $rd;\n",
                "open my $rel, '<', '{release}' or die $!;\n",
                "scalar <$rel>;\n",
            ),
            ready = ready_fifo.display(),
            release = release_fifo.display(),
        );
        std::fs::write(&worker_pl, worker).unwrap();
    }
    let setup_script = format!("perl '{}' \"$$\" </dev/null >/dev/null 2>&1 &\nexec sleep 30", worker_pl.display());

    let cmd_ran = dir.path().join("cmd-ran");
    let setup_toml = serde_json::to_string(&setup_script).unwrap();
    std::fs::write(
        app_dir.join("stack.toml"),
        format!("[services.web]\nrun = \"true\"\nsetup = {setup_toml}\n"),
    )
    .unwrap();

    /// Ends the fixture however the test ends, a failed wait or assertion included: it
    /// releases the FIFO readers and the setup worker, and kills and reaps the MCP server
    /// child if it still runs.
    struct FixtureCleanup {
        server: Option<std::process::Child>,
        unblock: Vec<std::fs::File>,
        release: std::fs::File,
        worker_pid: Option<u32>,
    }
    impl FixtureCleanup {
        fn server(&mut self) -> &mut std::process::Child {
            self.server.as_mut().expect("server child is owned until cleanup")
        }

        /// Kills and reaps the server child if it has not exited.
        fn stop_server(&mut self) {
            if let Some(mut server) = self.server.take() {
                if matches!(server.try_wait(), Ok(None)) {
                    let _ = server.kill();
                }
                let _ = server.wait();
            }
        }
    }
    impl Drop for FixtureCleanup {
        fn drop(&mut self) {
            for unblock in &mut self.unblock {
                let _ = writeln!(unblock);
                let _ = unblock.flush();
            }
            let _ = writeln!(self.release, "go");
            let _ = self.release.flush();
            self.stop_server();
            if let Some(pid) = self.worker_pid {
                // Release FIFO should end the worker; wait briefly and only clean up if still running.
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while crate::procinfo::liveness(pid) != crate::procinfo::Liveness::Gone
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    let server = Command::new(std::env::current_exe().unwrap())
        .args([
            "mcp::tests::cancelled_mcp_exec_with_up_server_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .env("STACK_TEST_CANCELLED_SETUP_SERVER", "1")
        .env("STACK_STATE_DIR", dir.path().join("state"))
        .env("STACK_CACHE_DIR", dir.path().join("cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    #[cfg(target_os = "macos")]
    let unblock = vec![ready_unblock, started_unblock];
    #[cfg(not(target_os = "macos"))]
    let unblock = vec![ready_unblock];
    let mut fixture = FixtureCleanup { server: Some(server), unblock, release: release_rw, worker_pid: None };

    let mut stdin = fixture.server().stdin.take().unwrap();
    let stdout = fixture.server().stdout.take().unwrap();
    let stderr = fixture.server().stderr.take().unwrap();

    // Each stream's whole text arrives on its own channel once the stream closes, so a
    // failure report never blocks on a pipe a stray descendant still holds.
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let (stdout_done_tx, stdout_done) = mpsc::channel();
    std::thread::spawn(move || {
        let mut lines = Vec::new();
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let _ = stdout_tx.send(line.clone());
            lines.push(line);
        }
        let _ = stdout_done_tx.send(lines);
    });
    let (stderr_done_tx, stderr_done) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let mut reader = stderr;
        let _ = reader.read_to_string(&mut text);
        let _ = stderr_done_tx.send(text);
    });
    let output = |within: Duration| {
        let out = stdout_done.recv_timeout(within).map(|lines| lines.join("\n"));
        let err = stderr_done.recv_timeout(within);
        (
            out.unwrap_or_else(|_| "<stdout still open>".into()),
            err.unwrap_or_else(|_| "<stderr still open>".into()),
        )
    };

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}})
    )
    .unwrap();
    stdin.flush().unwrap();

    let parse_jsonrpc = |line: &str| -> Option<Value> {
        let start = line.find('{')?;
        let msg: Value = serde_json::from_str(&line[start..]).ok()?;
        (msg.get("jsonrpc") == Some(&json!("2.0"))).then_some(msg)
    };

    let init_deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let rem = init_deadline.saturating_duration_since(std::time::Instant::now());
        let line = stdout_rx.recv_timeout(rem).expect("MCP server never answered initialize");
        if let Some(msg) = parse_jsonrpc(&line) {
            if msg["id"] == 1 {
                break;
            }
        }
    }
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","method":"notifications/initialized"})).unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "stack_compile",
                "arguments": { "dir": app_dir }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let compile_deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let rem = compile_deadline.saturating_duration_since(std::time::Instant::now());
        let line = stdout_rx.recv_timeout(rem).expect("MCP server never answered stack_compile");
        if let Some(msg) = parse_jsonrpc(&line) {
            if msg["id"] == 2 {
                assert_eq!(msg["result"]["structuredContent"]["ok"], true, "stack_compile failed: {msg}");
                break;
            }
        }
    }
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "stack_exec",
                "arguments": {
                    "dir": app_dir,
                    "up": true,
                    "timeout_secs": 30,
                    "command": ["sh", "-c", format!("touch {}", cmd_ran.display())]
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    #[cfg(target_os = "macos")]
    let started_rx = {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(started_rw).read_line(&mut line);
            let _ = tx.send(line);
        });
        rx
    };

    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(ready_rw).read_line(&mut line);
        let _ = ready_tx.send(line);
    });

    #[cfg(target_os = "macos")]
    {
        let started_line = match started_rx.recv_timeout(Duration::from_secs(15)) {
            Ok(line) => line,
            Err(_) => {
                fixture.stop_server();
                let (out, err) = output(Duration::from_secs(5));
                panic!("setup worker never signalled startup\nstdout:\n{out}\nstderr:\n{err}");
            }
        };
        let nums: Vec<u32> = started_line.split_whitespace().map(|s| s.parse().unwrap()).collect();
        assert_eq!(nums.len(), 2, "unexpected started line: {started_line:?}");
        let (worker_pid, leader_sid) = (nums[0], nums[1]);
        fixture.worker_pid = Some(worker_pid);

        let helper_deadline = std::time::Instant::now() + Duration::from_secs(10);
        let helper_pgid = loop {
            if let Ok(scan) = crate::procinfo::in_session(leader_sid) {
                if let Some(helper) = scan
                    .members
                    .into_iter()
                    .find(|p| p.pid != leader_sid && p.pid != worker_pid && p.group == p.pid)
                {
                    break helper.group;
                }
            }
            assert!(
                std::time::Instant::now() < helper_deadline,
                "macOS in-session helper never appeared in session {leader_sid}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        writeln!(target_rw, "{helper_pgid}").unwrap();
        target_rw.flush().unwrap();
    }

    let ready_line = match ready_rx.recv_timeout(Duration::from_secs(15)) {
        Ok(line) => line,
        Err(_) => {
            fixture.stop_server();
            let (out, err) = output(Duration::from_secs(5));
            panic!("setup worker never became ready in secondary/helper group\nstdout:\n{out}\nstderr:\n{err}");
        }
    };
    let nums: Vec<u32> = ready_line.split_whitespace().map(|s| s.parse().unwrap()).collect();
    assert_eq!(nums.len(), 3, "unexpected ready line: {ready_line:?}");
    let (worker_pid, worker_pgid, leader_sid) = (nums[0], nums[1], nums[2]);
    fixture.worker_pid = Some(worker_pid);
    assert_ne!(worker_pgid, leader_sid, "worker must be outside leader's primary group");
    assert_eq!(
        crate::procinfo::session(worker_pid),
        Some(leader_sid),
        "worker {worker_pid} must be in setup session {leader_sid}"
    );
    assert_eq!(
        crate::procinfo::liveness(worker_pid),
        crate::procinfo::Liveness::Running,
        "worker {worker_pid} must be running before cancellation"
    );

    // Cancel the in-flight `stack_exec` (`up: true`) while its setup worker is live, then
    // close stdin so the MCP server finishes the cancelled call and exits.
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}})
    )
    .unwrap();
    stdin.flush().unwrap();
    drop(stdin);

    let wait_deadline = std::time::Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = fixture.server().try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < wait_deadline,
            "MCP server did not exit after cancelled setup"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout_lines = stdout_done.recv_timeout(Duration::from_secs(20)).expect("server stdout never closed");
    let stderr_text = stderr_done.recv_timeout(Duration::from_secs(20)).expect("server stderr never closed");

    assert!(
        status.success(),
        "MCP server child failed: {status:?}\nstdout:\n{}\nstderr:\n{}",
        stdout_lines.join("\n"),
        stderr_text
    );
    assert!(
        !cmd_ran.exists(),
        "cancelled stack_exec command must not have run after setup was cancelled"
    );

    let replies_for_cancelled: Vec<Value> = stdout_lines
        .iter()
        .filter_map(|l| parse_jsonrpc(l))
        .filter(|m| m.get("id") == Some(&json!(3)))
        .collect();
    assert!(
        replies_for_cancelled.is_empty(),
        "cancelled stack_exec must not receive a JSON-RPC reply: {replies_for_cancelled:?}"
    );

    let warning_lines: Vec<&str> = stderr_text
        .lines()
        .filter(|l| l.contains("stack: cancelled stack_exec:"))
        .collect();
    assert_eq!(
        warning_lines.len(),
        1,
        "expected exactly one unconfirmed-cleanup warning on stderr for cancelled stack_exec(up: true), got:\n{stderr_text:?}"
    );
    assert!(
        warning_lines[0].contains(&worker_pid.to_string()),
        "warning must identify surviving setup worker {worker_pid}: {:?}",
        warning_lines[0]
    );
}

#[test]
fn cancelled_unconfirmed_warning_finds_non_first_and_nested_setup_cleanup() {
    // Non-first detail (as on `cancelled` setup errors where details[0] owns signal/setup/not_started).
    let non_first = json!({
        "structuredContent": {
            "ok": false,
            "error": {
                "code": "cancelled",
                "details": [
                    { "signal": 15, "setup": "web", "not_started": ["web"] },
                    {
                        "exit_code": null,
                        "signal_ended_setup": 15,
                        "cleanup": { "status": "unverifiable", "reason": "pidfd_open denied (EPERM)", "pids": [4242] },
                        "reap_error": "wait failed"
                    }
                ]
            }
        }
    });
    let msg = cancelled_unconfirmed_warning("stack_up", &non_first).expect("expected warning");
    assert!(msg.contains("cancelled stack_up") && msg.contains("4242") && msg.contains("wait failed"), "{msg}");

    // Doubly nested `cause` (as produced by `plan_within` -> `startup_timed_out` -> `run_setups`).
    let nested_cause = json!({
        "structuredContent": {
            "ok": false,
            "error": {
                "code": "timed_out",
                "details": [{
                    "cause": {
                        "code": "timed_out",
                        "details": [
                            {
                                "cause": {
                                    "code": "timed_out",
                                    "details": [{
                                        "cleanup": { "status": "still_running", "reason": "cleanup budget elapsed", "pids": [5151] }
                                    }]
                                }
                            },
                            { "steps": [], "changed": true }
                        ]
                    }
                }]
            }
        }
    });
    let msg = cancelled_unconfirmed_warning("stack_exec", &nested_cause).expect("expected warning");
    assert!(msg.contains("cancelled stack_exec") && msg.contains("5151") && msg.contains("last observed running"), "{msg}");

    // Nested `start_error` and `restart_error` wrappers are searched too.
    for wrapper in ["start_error", "restart_error"] {
        let wrapped = json!({
            "structuredContent": {
                "ok": false,
                "error": {
                    "code": "state_failed",
                    "details": [{
                        wrapper: {
                            "code": "setup_failed",
                            "details": [{
                                "cleanup": { "status": "unverifiable", "reason": "helper unavailable", "pids": [6161] }
                            }]
                        }
                    }]
                }
            }
        });
        let msg = cancelled_unconfirmed_warning("stack_restart", &wrapped).expect("expected warning");
        assert!(msg.contains("6161"), "{wrapper}: {msg}");
    }

    // Confirmed cleanup (direct or nested) produces no warning.
    let confirmed = json!({
        "structuredContent": {
            "ok": false,
            "error": {
                "code": "timed_out",
                "details": [{
                    "cause": {
                        "code": "timed_out",
                        "details": [{ "cleanup": { "status": "confirmed" } }]
                    }
                }]
            }
        }
    });
    assert_eq!(cancelled_unconfirmed_warning("stack_exec", &confirmed), None);
}

#[cfg(unix)]
#[test]
#[ignore = "run by a_cancelled_mcp_exec_with_up_warns_once_on_stderr_when_setup_cleanup_is_unconfirmed"]
fn cancelled_mcp_exec_with_up_server_child() {
    if std::env::var_os("STACK_TEST_CANCELLED_SETUP_SERVER").is_none() {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        #[repr(C)]
        struct SockFilter {
            code: u16,
            jt: u8,
            jf: u8,
            k: u32,
        }
        #[repr(C)]
        struct SockFprog {
            len: u16,
            filter: *const SockFilter,
        }
        const BPF_LD_W_ABS: u16 = 0x20;
        const BPF_JMP_JEQ_K: u16 = 0x15;
        const BPF_RET_K: u16 = 0x06;
        const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
        const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
        let filter = [
            SockFilter { code: BPF_LD_W_ABS, jt: 0, jf: 0, k: 0 },
            SockFilter { code: BPF_JMP_JEQ_K, jt: 0, jf: 1, k: libc::SYS_pidfd_open as u32 },
            SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0xffff) },
            SockFilter { code: BPF_RET_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
        ];
        let prog = SockFprog { len: filter.len() as u16, filter: filter.as_ptr() };
        // SAFETY: installs a read-only seccomp-BPF filter in this isolated child process only.
        let rc_nnp = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        assert_eq!(rc_nnp, 0, "PR_SET_NO_NEW_PRIVS failed: {}", std::io::Error::last_os_error());
        let rc_seccomp = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog, 0, 0) };
        assert_eq!(rc_seccomp, 0, "PR_SET_SECCOMP failed: {}", std::io::Error::last_os_error());
    }
    crate::process::ensure_waitable_children().unwrap();
    serve(Profile::Full, Policy::default()).unwrap();
}
