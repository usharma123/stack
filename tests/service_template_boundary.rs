#![cfg(unix)]
//! Template syntax in a service version is never evaluated.
//!
//! The provider Stack 0.1 ran rendered `[tools]` versions as templates (`exec()` included)
//! whenever it loaded a config, so a preset service's version with template syntax would have run
//! its command as soon as Stack 0.1 resolved, locked or discovered the release. These tests drive the stack
//! binary in a native sandbox, where the failing sentinels show no provider ran: a templated
//! version is refused before anything is written, and a templated pin in an edited lock is
//! refused by every command. The payload would touch `SENTINEL-RAN` if anything evaluated it.

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[path = "support/native.rs"]
mod native;

use native::{Payload, Runtime, Sandbox, Tool};

/// Every place a service can be declared, as `(stack.toml, bundle.toml)`; `@V@` is the version.
const DECLARATIONS: [(&str, &str, Option<&str>); 3] = [
    ("project", "[services.db]\npreset = \"postgres\"\nversion = \"@V@\"\n", None),
    (
        "bundle:pg",
        "[[use]]\nbundle = \"path:../pg\"\n",
        Some("[bundle]\nname = \"pg\"\n\n[services.db]\npreset = \"postgres\"\nversion = \"@V@\"\n"),
    ),
    (
        "[override.services]",
        "[[use]]\nbundle = \"path:../pg\"\n\n[override.services.db]\npreset = \"postgres\"\nversion = \"@V@\"\n",
        Some("[bundle]\nname = \"pg\"\n\n[services.db]\npreset = \"postgres\"\nversion = \"17\"\n"),
    ),
];

/// The `postgres` release a native lock pins for `version = "17"`, at its stack-binaries asset.
fn postgres_17() -> Tool {
    let url = format!("https://github.com/usharma123/stack-binaries/releases/download/postgres-17.12/postgresql-17.12-{}.tar.gz", native::platform());
    Tool::service("db", "postgres", "17.12", Payload::tar_gz("postgres", "#!/bin/sh\nexit 9\n")).requested("17").published(&url, 1)
}

/// `jq = "1.7"`, pinned at 1.7.1.
fn jq_1_7() -> Tool {
    Tool::catalog("jq", "1.7.1", Payload::tar_gz("jq", "#!/bin/sh\n")).requested("1.7")
}

/// `bin/`, `app/`, `home/` and `pg/` (a bundle) in a [`Sandbox`] whose lock pins the release
/// each tool and service resolves to, so compile reaches no network.
struct Fixture {
    sandbox: Sandbox,
    root: PathBuf,
}

impl Fixture {
    fn new(_: Runtime, project: &str, bundle: Option<&str>, pins: Vec<Tool>) -> Self {
        let sandbox = Sandbox::serving(pins);
        let root = sandbox.work().to_path_buf();
        let f = Self { sandbox, root };
        for sub in ["bin", "app", "home", "pg"] {
            fs::create_dir_all(f.path(sub)).unwrap();
        }
        f.sandbox.write_lock(&f.path("app"));
        f.write_project(project);
        if let Some(bundle) = bundle {
            fs::write(f.path("pg/bundle.toml"), bundle).unwrap();
        }
        f
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// `app/stack.toml`, with `[lock] platforms` naming this machine when the defaults do not.
    fn write_project(&self, project: &str) {
        fs::write(self.path("app/stack.toml"), format!("{}{project}", native::lock_table())).unwrap();
    }

    /// What the failing provider sentinels logged.
    fn provider_calls(&self) -> String {
        self.sandbox.sentinel_log()
    }

    /// A payload that would leave `SENTINEL-RAN` behind if anything evaluated it.
    fn payload(&self, open: &str) -> String {
        let sentinel = self.path("SENTINEL-RAN");
        match open {
            "{{" => format!("{{{{ exec(command='touch {}') }}}}", sentinel.display()),
            "{%" => format!("{{% set _ = exec(command='touch {}') %}}17", sentinel.display()),
            _ => format!("17{{# {} #}}", sentinel.display()),
        }
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.sandbox.command_at(&self.path("app"), &[&["--json"][..], args].concat()).output().unwrap();
        let v: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
        assert_eq!(out.status.success(), v["ok"] == true, "{args:?}: {v}");
        v
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).unwrap_or_default()
    }

    /// No evaluation could have happened: no provider ran, nothing of its configuration was
    /// written, and the payload never ran.
    fn assert_never_evaluated(&self, context: &str) {
        self.sandbox.assert_untouched();
        assert!(!self.path("SENTINEL-RAN").exists(), "{context}: the payload ran");
        let scratch = files(&self.path("cache")).into_iter().filter(|(p, _)| p.ends_with("stack.toml"));
        for (path, text) in scratch {
            assert!(!["{{", "{%", "{#"].iter().any(|t| text.contains(t)), "{context}: {} carries {text}", path.display());
        }
    }

    /// The project's files, by path and contents.
    fn outputs(&self) -> BTreeMap<PathBuf, String> {
        files(&self.path("app"))
    }
}

/// Every file under `dir`, by path and contents.
fn files(dir: &Path) -> BTreeMap<PathBuf, String> {
    let mut out = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else { return out };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.insert(path.clone(), String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned());
        }
    }
    out
}

const DELIMITERS: [&str; 3] = ["{{", "{%", "{#"];

both_runtimes! {
    templated_service_versions_are_refused_before_anything_runs_or_is_written,
    templated_pins_in_an_edited_lock_are_never_evaluated,
}

fn templated_service_versions_are_refused_before_anything_runs_or_is_written(runtime: Runtime) {
    for (origin, project, bundle) in DECLARATIONS {
        for open in DELIMITERS {
            // Locked commands need a stack.lock, so the project first compiles at a literal
            // version and then changes to the templated one.
            let f = Fixture::new(runtime, &project.replace("@V@", "17"), bundle.map(|b| b.replace("@V@", "17")).as_deref(), vec![postgres_17()]);
            assert_eq!(f.json(&["compile"])["ok"], true);
            let payload = f.payload(open);
            assert!(stack::tool::templated(&payload), "{payload}");
            f.write_project(&project.replace("@V@", &payload));
            if let Some(bundle) = bundle {
                fs::write(f.path("pg/bundle.toml"), bundle.replace("@V@", &payload)).unwrap();
            }
            fs::remove_dir_all(f.path("cache")).ok();
            let before = f.outputs();
            for command in [&["compile"][..], &["compile", "--update"], &["inspect"], &["install"], &["up"], &["exec", "--", "true"], &["status"]] {
                let context = format!("{origin} {open} {command:?}");
                let v = f.json(command);
                let message = v["error"]["message"].as_str().unwrap();
                if origin.starts_with("bundle:") && command[0] != "compile" {
                    // Locked commands refuse a bundle that changed since stack.lock before
                    // they read it.
                    assert_eq!(v["error"]["code"], "lock_outdated", "{context}: {v}");
                } else {
                    assert_eq!(v["error"]["code"], "invalid_service", "{context}: {v}");
                    assert!(message.starts_with(&format!("service 'db' in {origin}: `version` must not contain template syntax")), "{context}: {message}");
                }
                assert_eq!(f.provider_calls(), "", "{context}: a retired program ran");
                assert_eq!(f.outputs(), before, "{context}: project files changed");
                assert!(files(&f.path("cache")).is_empty(), "{context}: {:?}", files(&f.path("cache")));
                f.assert_never_evaluated(&context);
            }
        }
    }
}

/// A stack.lock edited by hand is the other way a templated version could arrive: the
/// manifest is literal and the pin is not. No command evaluates it.
fn templated_pins_in_an_edited_lock_are_never_evaluated(runtime: Runtime) {
    let project = "[tools]\njq = \"1.7\"\n\n[services.db]\npreset = \"postgres\"\nversion = \"17\"\n";
    // The lock pins Stack's 17.12 build.
    for (pinned, quoted) in [("17.12", "\"17.12\""), ("1.7.1", "\"1.7.1\"")] {
        for open in DELIMITERS {
            let f = Fixture::new(runtime, project, None, vec![jq_1_7(), postgres_17()]);
            let v = f.json(&["compile"]);
            assert_eq!(v["ok"], true, "{v}");
            f.assert_never_evaluated("literal compile");
            let lock = f.read("app/stack.lock");
            assert!(lock.contains(quoted), "{lock}");
            let payload = f.payload(open);
            fs::write(f.path("app/stack.lock"), lock.replacen(quoted, &format!("{:?}", payload), 1)).unwrap();
            for command in [&["compile"][..], &["inspect"], &["install"], &["up"], &["exec", "--", "true"], &["status"]] {
                let context = format!("{pinned} {open} {command:?}");
                let before = f.outputs();
                let v = f.json(command);
                if v["ok"] != true {
                    assert_eq!(v["error"]["code"], "lock_invalid", "{context}: {v}");
                    assert_eq!(f.outputs(), before, "{context}: a refused command changed project files");
                }
                f.assert_never_evaluated(&context);
            }
        }
    }
}

