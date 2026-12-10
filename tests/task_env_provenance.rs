#![cfg(unix)]
//! A task's `[env]` values: `stack run` runs the task body itself, with the environment planning
//! read from the project's own configuration, so the value any command gets is the one the task
//! gets. `[env]` is literal text (only `{{project_root}}` and `{{bundle_dir}}` are expanded) and
//! Stack 0.1's provider's templates are refused. An explicit value keeps its precedence over the one a tool sets
//! (`GOROOT`). Task bodies are no longer templates: one written for that provider's is refused.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

#[path = "support/native.rs"]
mod native;

use native::{Runtime, Sandbox};

const MANIFEST: &str = r#"[[use]]
bundle = 'path:../bundle'
[env]
SOURCE_ASSET = '{{ config_source | dirname }}/../../../message.txt'
ROOT_ASSET = '{{ config_root }}/message.txt'
CHAINED = '{{ env.SOURCE_ASSET }}'
BRACES = '{% raw %}{{ not_a_template }}{% endraw %}'
[tasks.probe]
run = '''
printf 'source=%s\nroot=%s\nchained=%s\nbraces=%s\n' "$SOURCE_ASSET" "$ROOT_ASSET" "$CHAINED" "$BRACES"
cat "$SOURCE_ASSET" "$CHAINED"
hello
'''
"#;

/// [`MANIFEST`] as Stack takes it: literal values, with `{{project_root}}`
/// expanded. `CHAINED` names another variable and stays that text, so the task reads the asset
/// through `ROOT_ASSET` instead.
const NATIVE_MANIFEST: &str = r#"[[use]]
bundle = 'path:../bundle'
[env]
SOURCE_ASSET = '{{project_root}}/message.txt'
ROOT_ASSET = '{{project_root}}/message.txt'
CHAINED = '$SOURCE_ASSET'
BRACES = '{ not_a_template }'
[tasks.probe]
run = '''
printf 'source=%s\nroot=%s\nchained=%s\nbraces=%s\n' "$SOURCE_ASSET" "$ROOT_ASSET" "$CHAINED" "$BRACES"
cat "$SOURCE_ASSET" "$ROOT_ASSET"
hello
'''
"#;

const SHOW: &str = r#"printf 'source=%s\nroot=%s\nchained=%s\nbraces=%s\n' "$SOURCE_ASSET" "$ROOT_ASSET" "$CHAINED" "$BRACES""#;

/// Where a scenario's `stack` runs: a [`Sandbox`], whose `work` holds `app/` and what it uses.
struct Driver {
    work: PathBuf,
    sandbox: Sandbox,
}

impl Driver {
    fn new(_: Runtime) -> Driver {
        let sandbox = Sandbox::new();
        Driver { work: sandbox.work().to_path_buf(), sandbox }
    }

    fn at(&self, name: &str) -> String {
        self.work.join(name).display().to_string()
    }

    /// `stack --json <args>` in `app`: its exit code and result.
    fn stack(&self, args: &[&str]) -> (i32, Value) {
        let work = &self.work;
        let out = self.sandbox.command_at(&work.join("app"), &[&["--json"][..], args].concat()).current_dir(work).output().unwrap();
        let json = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
        (out.status.code().unwrap_or(-1), json)
    }

    /// No task went through a provider: no provider ran at all and nothing of Stack 0.1's
    /// provider files was written.
    fn assert_no_task_through_a_provider(&self) {
        self.sandbox.assert_untouched();
    }
}

fn lines(output: &Value) -> Vec<String> {
    output["data"]["stdout"].as_str().unwrap().lines().map(String::from).collect()
}

both_runtimes! {
    a_task_sees_the_env_values_planning_read_from_the_project_configuration,
    template_syntax_in_a_task_body_is_a_compile_error_with_a_migration_message,
    explicit_env_values_keep_their_precedence_over_a_tools_environment_in_a_task,
}

fn a_task_sees_the_env_values_planning_read_from_the_project_configuration(runtime: Runtime) {
    let driver = Driver::new(runtime);
    let work = driver.work.clone();
    for sub in ["app", "bundle/bin", "home", "state", "cache"] {
        fs::create_dir_all(work.join(sub)).unwrap();
    }
    fs::write(work.join("bundle/bundle.toml"), "[bundle]\nname = 'probe'\n[paths]\nbin = ['bin']\n").unwrap();
    let hello = work.join("bundle/bin/hello");
    fs::write(&hello, "#!/bin/sh\necho hello-from-bundle-path\n").unwrap();
    fs::set_permissions(&hello, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(work.join("app/message.txt"), "harmless-project-message\n").unwrap();
    fs::write(work.join("app/stack.toml"), MANIFEST).unwrap();
    // The provider's templates are not evaluated: the manifest written for them is refused.
    let (code, refused) = driver.stack(&["compile"]);
    assert_ne!(code, 0, "{refused}");
    assert_eq!(refused["error"]["code"], "manifest_invalid", "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("[env] values are literal text"), "{refused}");
    fs::write(work.join("app/stack.toml"), NATIVE_MANIFEST).unwrap();

    let (code, compiled) = driver.stack(&["compile"]);
    assert_eq!(code, 0, "{compiled}");
    // What planning reads from the project's own configuration, as any command receives it.
    let (code, planned) = driver.stack(&["exec", "--", "sh", "-c", SHOW]);
    assert_eq!((code, &planned["data"]["exit_code"]), (0, &Value::from(0)), "{planned}");
    let planned = lines(&planned);
    let asset = format!("{}/app/message.txt", work.display());
    let expected = [format!("source={asset}"), format!("root={asset}"), "chained=$SOURCE_ASSET".to_string(), "braces={ not_a_template }".to_string()];
    assert_eq!(planned, expected);

    let (code, ran) = driver.stack(&["run", "probe"]);
    assert_eq!((code, &ran["data"]["exit_code"]), (0, &Value::from(0)), "{ran}");
    let ran = lines(&ran);
    // The same values in the task's shell; the asset is read twice from the project, and the
    // bundle's `paths.bin` still puts `hello` on PATH.
    assert_eq!(ran[..4], planned[..], "{ran:?}");
    assert_eq!(
        ran[4..],
        ["harmless-project-message".to_string(), "harmless-project-message".to_string(), "hello-from-bundle-path".to_string()],
        "{ran:?}"
    );
    driver.assert_no_task_through_a_provider();
}

/// A body written for Stack 0.1's provider's templates is refused when the project compiles, with what to
/// write instead; a bundle's `{{bundle_dir}}`, which Stack expands, is not. No provider is
/// asked: the body is checked when the stack is composed.
fn template_syntax_in_a_task_body_is_a_compile_error_with_a_migration_message(runtime: Runtime) {
    let driver = Driver::new(runtime);
    let work = driver.work.clone();
    for sub in ["app", "bundle", "home", "state", "cache"] {
        fs::create_dir_all(work.join(sub)).unwrap();
    }
    for (origin, bundle, project) in [
        ("project", "", "[tasks.probe]\nrun = \"echo '{{ env.SOURCE_ASSET }}'\"\n"),
        ("project", "", "[tasks.probe]\nrun = \"{% if true %}echo hi{% endif %}\"\n"),
        ("project", "", "[tasks.probe]\nrun = \"echo {# a comment #}\"\n"),
        ("project", "", "[tasks.probe]\nrun = \"ls {{bundle_dir}}\"\n"),
        ("override", "", "[tasks.probe]\nrun = 'x'\n[override.tasks.probe]\nrun = \"echo {{ config_root }}\"\n"),
        ("bundle:probe", "[tasks.probe]\nrun = \"echo {{ env.HOME }}\"\n", ""),
    ] {
        fs::write(work.join("bundle/bundle.toml"), format!("[bundle]\nname = 'probe'\n{bundle}")).unwrap();
        fs::write(work.join("app/stack.toml"), format!("[[use]]\nbundle = 'path:../bundle'\n{project}")).unwrap();
        let (code, refused) = driver.stack(&["compile"]);
        assert_ne!(code, 0, "{refused}");
        assert_eq!(refused["error"]["code"], "manifest_invalid", "{refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(&format!("tasks.probe ({origin}) contains template syntax")), "{message}");
        assert!(message.contains("task bodies are no longer templates"), "{message}");
        assert!(refused["error"]["hint"].as_str().unwrap().contains("shell `$VAR` expansion"), "{refused}");
    }
    // Stack's own `{{bundle_dir}}` in a bundle task passes the check, and the project compiles.
    fs::write(work.join("bundle/bundle.toml"), "[bundle]\nname = 'probe'\n[tasks.probe]\nrun = 'ls {{bundle_dir}}'\n").unwrap();
    fs::write(work.join("app/stack.toml"), "[[use]]\nbundle = 'path:../bundle'\n").unwrap();
    let (_, compiled) = driver.stack(&["compile"]);
    assert_eq!(compiled["ok"], true, "{compiled}");
    driver.assert_no_task_through_a_provider();
}

const TOOL_SHOW: &str = r#"printf 'java=%s\ngo=%s\ndollar=%s\n' "$JAVA_HOME" "$GOROOT" "$DOLLAR"; cat "$JAVA_HOME/marker.txt" "$GOROOT/marker.txt""#;

fn explicit_env_values_keep_their_precedence_over_a_tools_environment_in_a_task(runtime: Runtime) {
    let driver = Driver::new(runtime);
    let work = driver.work.clone();
    for sub in ["app", "home", "state", "cache"] {
        fs::create_dir_all(work.join(sub)).unwrap();
    }
    // Two local tool directories (a `path:` tool exports only Go's GOROOT), and the explicit
    // directories `[env]` names instead; each holds a marker naming itself.
    for name in ["java-install", "go-install", "explicit-java", "explicit-go"] {
        fs::create_dir_all(work.join(name).join("bin")).unwrap();
        fs::write(work.join(name).join("marker.txt"), format!("{name}\n")).unwrap();
    }
    let at = |name: &str| driver.at(name);
    // A value is literal, so it is written out as it is meant (with no `{{`, which `[env]`
    // refuses).
    let (dollar, shown) = ("'cost $HOME { env.HOME }'", "dollar=cost $HOME { env.HOME }");
    let manifest = format!(
        r#"[tools]
java = "path:{java}"
go = "path:{go}"
[env]
JAVA_HOME = "{explicit_java}"
GOROOT = "{explicit_go}"
DOLLAR = {dollar}
[tasks.probe]
run = """
{show}
"""
"#,
        java = at("java-install"),
        go = at("go-install"),
        explicit_java = at("explicit-java"),
        explicit_go = at("explicit-go"),
        show = TOOL_SHOW,
    );
    // Without the explicit values, the Go tool's own GOROOT is what a command gets: the explicit
    // one below has something to win over.
    let unset: String = manifest.lines().filter(|l| !l.starts_with("JAVA_HOME") && !l.starts_with("GOROOT")).map(|l| format!("{l}\n")).collect();
    fs::write(work.join("app/stack.toml"), unset).unwrap();
    let (code, compiled) = driver.stack(&["compile"]);
    assert_eq!(code, 0, "{compiled}");
    let (_, env) = driver.stack(&["env"]);
    assert_eq!(env["data"]["env"]["GOROOT"], at("go-install"), "{env}");
    fs::write(work.join("app/stack.toml"), manifest).unwrap();

    let (code, compiled) = driver.stack(&["compile"]);
    assert_eq!(code, 0, "{compiled}");
    let planned_lines = [
        format!("java={}", at("explicit-java")),
        format!("go={}", at("explicit-go")),
        shown.to_string(),
        "explicit-java".to_string(),
        "explicit-go".to_string(),
    ];
    let (code, planned) = driver.stack(&["exec", "--", "sh", "-c", TOOL_SHOW]);
    assert_eq!((code, &planned["data"]["exit_code"]), (0, &Value::from(0)), "{planned}");
    assert_eq!(lines(&planned), planned_lines);

    // The task gets the same values: the explicit ones, not the tool's, and `DOLLAR` as
    // evaluated once.
    let (code, ran) = driver.stack(&["run", "probe"]);
    assert_eq!((code, &ran["data"]["exit_code"]), (0, &Value::from(0)), "{ran}");
    assert_eq!(lines(&ran), planned_lines, "{ran}");
    driver.assert_no_task_through_a_provider();
}
