#![cfg(unix)]
//! A task's `[env]` values: `stack run` runs the task body itself, with the environment planning
//! read from the project's own configuration, so the value any command gets is the one the task
//! gets. With real mise a value is evaluated against the configuration that declares it
//! (`{{config_source}}`); on the native runtime `[env]` is literal text (only `{{project_root}}`
//! and `{{bundle_dir}}` are expanded) and mise's templates are refused. An explicit value keeps
//! its precedence over the one a tool sets (`JAVA_HOME`, `GOROOT`). Task bodies are no longer
//! templates: one written for mise's is refused.
//!
//! On the default path the tests that need a real provider are opt-in: `STACK_TEST_MISE=/path/to/mise
//! cargo test --test task_env_provenance`. Without it they report themselves skipped and pass.
//! The native runtime needs no provider, so its tests always run.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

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

/// [`MANIFEST`] as the native runtime takes it: literal values, with `{{project_root}}`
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

/// Where a scenario's `stack` runs: on the default path with a real `mise` (or none), on the
/// native runtime in a [`Sandbox`]. Either way `work` holds `app/` and what it uses.
struct Driver {
    work: PathBuf,
    /// The default path's `mise`, which may not exist.
    mise: Option<PathBuf>,
    sandbox: Option<Sandbox>,
    _dir: Option<TempDir>,
}

impl Driver {
    /// For a scenario that needs a real provider on the default path: `None` (after saying so)
    /// when `STACK_TEST_MISE` is not set there.
    fn with_mise(runtime: Runtime) -> Option<Driver> {
        if runtime.is_native() {
            return Some(Driver::new(runtime, None));
        }
        let Some(mise) = std::env::var_os("STACK_TEST_MISE") else {
            eprintln!("skipped: set STACK_TEST_MISE to a real mise binary");
            return None;
        };
        Some(Driver::new(runtime, Some(Path::new(&mise).canonicalize().unwrap())))
    }

    /// `mise` is the default path's provider; with none, a path where no `mise` is.
    fn new(runtime: Runtime, mise: Option<PathBuf>) -> Driver {
        if runtime.is_native() {
            let sandbox = Sandbox::new();
            return Driver { work: sandbox.work().to_path_buf(), mise: None, sandbox: Some(sandbox), _dir: None };
        }
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().canonicalize().unwrap();
        let mise = mise.unwrap_or_else(|| work.join("no-mise/mise"));
        Driver { work, mise: Some(mise), sandbox: None, _dir: Some(dir) }
    }

    fn native(&self) -> bool {
        self.sandbox.is_some()
    }

    fn at(&self, name: &str) -> String {
        self.work.join(name).display().to_string()
    }

    /// `stack --json <args>` in `app`: its exit code and result.
    fn stack(&self, args: &[&str]) -> (i32, Value) {
        let work = &self.work;
        let out = if let Some(sandbox) = &self.sandbox {
            sandbox.command_at(&work.join("app"), &[&["--json"][..], args].concat()).current_dir(work).output().unwrap()
        } else {
            let dir = |name: &str| work.join(name).to_string_lossy().into_owned();
            let mise = self.mise.as_deref().unwrap();
            // A `mise` wrapper (see `observe`) comes first when the test installs one.
            let path = format!("{}:{}:/usr/bin:/bin:/usr/sbin:/sbin", dir("observer"), mise.parent().map_or(String::new(), |p| p.display().to_string()));
            Command::new(env!("CARGO_BIN_EXE_stack"))
                .args(["-C", &dir("app"), "--json"])
                .args(args)
                .env_clear()
                .envs([
                    ("HOME", dir("home")),
                    ("PATH", path),
                    ("STACK_STATE_DIR", dir("state")),
                    ("STACK_CACHE_DIR", dir("cache")),
                    ("MISE_DATA_DIR", dir("mise/data")),
                    ("MISE_CACHE_DIR", dir("mise/cache")),
                    ("MISE_STATE_DIR", dir("mise/state")),
                    ("XDG_CONFIG_HOME", dir("home/.config")),
                    ("XDG_STATE_HOME", dir("home/.local/state")),
                    ("NO_COLOR", "1".into()),
                ])
                .current_dir(work)
                .output()
                .unwrap()
        };
        let json = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
        (out.status.code().unwrap_or(-1), json)
    }

    /// On the default path, install the observer (see `observe`).
    fn observe(&self) {
        if let Some(mise) = self.mise.as_deref().filter(|_| !self.native()) {
            observe(&self.work, mise);
        }
    }

    /// No task went through a provider: on the default path the observer saw no `mise run`;
    /// natively no provider ran at all and nothing of the default path's was written.
    fn assert_no_task_through_mise(&self) {
        match &self.sandbox {
            Some(sandbox) => sandbox.assert_untouched(),
            None => assert_no_task_through_mise(&self.work),
        }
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
    let Some(driver) = Driver::with_mise(runtime) else { return };
    let work = driver.work.clone();
    // The provider's own directories are the default path's alone.
    for sub in ["app", "bundle/bin", "home", "state", "cache", "mise/data", "mise/cache", "mise/state"].into_iter().filter(|s| !(driver.native() && s.starts_with("mise/"))) {
        fs::create_dir_all(work.join(sub)).unwrap();
    }
    fs::write(work.join("bundle/bundle.toml"), "[bundle]\nname = 'probe'\n[paths]\nbin = ['bin']\n").unwrap();
    let hello = work.join("bundle/bin/hello");
    fs::write(&hello, "#!/bin/sh\necho hello-from-bundle-path\n").unwrap();
    fs::set_permissions(&hello, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(work.join("app/message.txt"), "harmless-project-message\n").unwrap();
    fs::write(work.join("app/stack.toml"), MANIFEST).unwrap();
    if driver.native() {
        // mise's templates are not evaluated natively: the manifest written for them is refused.
        let (code, refused) = driver.stack(&["compile"]);
        assert_ne!(code, 0, "{refused}");
        assert_eq!(refused["error"]["code"], "manifest_invalid", "{refused}");
        assert!(refused["error"]["message"].as_str().unwrap().contains("[env] values are literal text"), "{refused}");
        fs::write(work.join("app/stack.toml"), NATIVE_MANIFEST).unwrap();
    }

    let (code, compiled) = driver.stack(&["compile"]);
    assert_eq!(code, 0, "{compiled}");
    // What planning reads from the project's own configuration, as any command receives it.
    let (code, planned) = driver.stack(&["exec", "--", "sh", "-c", SHOW]);
    assert_eq!((code, &planned["data"]["exit_code"]), (0, &Value::from(0)), "{planned}");
    let planned = lines(&planned);
    let expected = if driver.native() {
        let asset = format!("{}/app/message.txt", work.display());
        [format!("source={asset}"), format!("root={asset}"), "chained=$SOURCE_ASSET".to_string(), "braces={ not_a_template }".to_string()]
    } else {
        let generated = work.join("app/.config/mise/conf.d/stack.toml");
        let asset = format!("{}/../../../message.txt", generated.parent().unwrap().display());
        [
            format!("source={asset}"),
            format!("root={}/app/message.txt", work.display()),
            format!("chained={asset}"),
            "braces={{ not_a_template }}".to_string(),
        ]
    };
    assert_eq!(planned, expected);

    driver.observe();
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
    driver.assert_no_task_through_mise();
}

/// What the observer (see `observe`) saw: no `mise run`, whatever else planning asked.
fn assert_no_task_through_mise(work: &Path) {
    let calls = fs::read_to_string(work.join("seen/calls.log")).unwrap_or_default();
    assert!(!calls.lines().any(|l| l == "run" || l.starts_with("run ")), "{calls}");
}

/// A body written for mise's templates is refused when the project compiles, with what to
/// write instead; a bundle's `{{bundle_dir}}`, which Stack expands, is not. No provider is
/// asked: the body is checked when the stack is composed.
fn template_syntax_in_a_task_body_is_a_compile_error_with_a_migration_message(runtime: Runtime) {
    let driver = Driver::new(runtime, None);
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
    // Stack's own `{{bundle_dir}}` in a bundle task passes the check (and on the default path
    // the compile reaches the provider, which this test does not provide; natively it compiles).
    fs::write(work.join("bundle/bundle.toml"), "[bundle]\nname = 'probe'\n[tasks.probe]\nrun = 'ls {{bundle_dir}}'\n").unwrap();
    fs::write(work.join("app/stack.toml"), "[[use]]\nbundle = 'path:../bundle'\n").unwrap();
    let (_, compiled) = driver.stack(&["compile"]);
    assert_ne!(compiled["error"]["code"], "manifest_invalid", "{compiled}");
    if driver.native() {
        assert_eq!(compiled["ok"], true, "{compiled}");
        driver.assert_no_task_through_mise();
    }
}

/// Install a `mise` that records the arguments of every call in `<work>/seen/calls.log`, then
/// runs the real one offline (the tools are local directories).
fn observe(work: &Path, mise: &Path) {
    fs::create_dir_all(work.join("observer")).unwrap();
    fs::create_dir_all(work.join("seen")).unwrap();
    let wrapper = work.join("observer/mise");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >>\"{seen}/calls.log\"\nMISE_OFFLINE=1 exec \"{mise}\" \"$@\"\n",
        seen = work.join("seen").display(),
        mise = mise.display(),
    );
    fs::write(&wrapper, script).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
}

const TOOL_SHOW: &str = r#"printf 'java=%s\ngo=%s\ndollar=%s\n' "$JAVA_HOME" "$GOROOT" "$DOLLAR"; cat "$JAVA_HOME/marker.txt" "$GOROOT/marker.txt""#;

fn explicit_env_values_keep_their_precedence_over_a_tools_environment_in_a_task(runtime: Runtime) {
    let Some(driver) = Driver::with_mise(runtime) else { return };
    let work = driver.work.clone();
    // The provider's own directories are the default path's alone.
    for sub in ["app", "home", "state", "cache", "mise/data", "mise/cache", "mise/state"].into_iter().filter(|s| !(driver.native() && s.starts_with("mise/"))) {
        fs::create_dir_all(work.join(sub)).unwrap();
    }
    // Two local tool directories mise's Java and Go backends export as JAVA_HOME and GOROOT
    // (natively a `path:` tool exports only Go's GOROOT), and the explicit directories `[env]`
    // names instead; each holds a marker naming itself.
    for name in ["java-install", "go-install", "explicit-java", "explicit-go"] {
        fs::create_dir_all(work.join(name).join("bin")).unwrap();
        fs::write(work.join(name).join("marker.txt"), format!("{name}\n")).unwrap();
    }
    let at = |name: &str| driver.at(name);
    // `$$` and `{% raw %}` are mise's escapes; a native value is literal, so it is written out
    // as it is meant (with no `{{`, which native `[env]` refuses).
    let (dollar, shown) = if driver.native() {
        ("'cost $HOME { env.HOME }'", "dollar=cost $HOME { env.HOME }")
    } else {
        ("'cost $$HOME {% raw %}{{ env.HOME }}{% endraw %}'", "dollar=cost $HOME {{ env.HOME }}")
    };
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
    if driver.native() {
        // Without the explicit values, the Go tool's own GOROOT is what a command gets: the
        // explicit one below has something to win over.
        let unset: String = manifest.lines().filter(|l| !l.starts_with("JAVA_HOME") && !l.starts_with("GOROOT")).map(|l| format!("{l}\n")).collect();
        fs::write(work.join("app/stack.toml"), unset).unwrap();
        let (code, compiled) = driver.stack(&["compile"]);
        assert_eq!(code, 0, "{compiled}");
        let (_, env) = driver.stack(&["env"]);
        assert_eq!(env["data"]["env"]["GOROOT"], at("go-install"), "{env}");
    }
    fs::write(work.join("app/stack.toml"), manifest).unwrap();
    driver.observe();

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
    driver.assert_no_task_through_mise();
    if driver.native() {
        return;
    }
    // The generated configuration holds the explicit values and no tasks.
    let generated = fs::read_to_string(work.join("app/.config/mise/conf.d/stack.toml")).unwrap();
    for literal in [format!("JAVA_HOME = \"{}\"", at("explicit-java")), format!("GOROOT = \"{}\"", at("explicit-go"))] {
        assert!(generated.contains(&literal), "{literal}: {generated}");
    }
    assert!(!generated.contains("[tasks"), "{generated}");
}
