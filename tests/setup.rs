#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

#[path = "support/retired.rs"]
mod retired;

/// A failing sentinel for each retired program, logging any run, in `dir`.
fn sentinels(dir: &Path) -> std::path::PathBuf {
    fs::create_dir_all(dir).unwrap();
    let log = dir.join("ran.log");
    for name in retired::PROGRAMS {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\necho {name} >> '{}'\nexit 87\n", log.display())).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    log
}

fn stack(data: &Path, home: &Path, path: &str, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_stack"))
        .args(args)
        .env_clear()
        .env("STACK_DATA_DIR", data)
        .env("STACK_STATE_DIR", data.join("state"))
        .env("HOME", home)
        .env("PATH", path)
        .output()
        .unwrap()
}

fn json(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

/// Bare `stack setup`, with or without the `--force` 0.1.x scripts pass (accepted until 0.3.0),
/// downloads nothing, writes nothing and runs no provider: it says there is nothing to set up.
#[test]
fn setup_is_an_informational_no_op_with_or_without_force() {
    let data = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let bin = data.path().join("sentinels");
    let log = sentinels(&bin);
    let path = format!("{}:/usr/bin:/bin", bin.display());
    for args in [&["setup", "--json"][..], &["setup", "--force", "--json"][..]] {
        let out = stack(data.path(), home.path(), &path, args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        let v = json(&out);
        assert_eq!((v["data"]["runtime"].clone(), v["data"]["installed"].clone()), (Value::from("native"), Value::Bool(false)), "{v}");
        assert!(v["data"]["detail"].as_str().unwrap().contains("nothing to set up"), "{v}");
        let text = stack(data.path(), home.path(), &path, &args[..args.len() - 1]);
        assert!(text.status.success() && String::from_utf8_lossy(&text.stdout).contains("nothing to set up"));
    }
    assert!(!log.exists(), "no provider ran: {:?}", fs::read_to_string(&log));
    // Nothing of 0.1.x's setup is written: no `bin` directory of the provider's programs.
    let written: Vec<_> = fs::read_dir(data.path()).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n != "sentinels").collect();
    assert!(written.iter().all(|n| n != "bin"), "{written:?}");
}

/// The GC agent's unit carries no variable of the retired provider or supervisor, whatever the
/// shell that wrote it had set.
#[test]
fn the_gc_agent_unit_passes_no_provider_variables() {
    let data = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_stack"));
    command
        .args(["setup", "--gc-agent", "--print"])
        .env_clear()
        .env("STACK_DATA_DIR", data.path())
        .env("STACK_STATE_DIR", data.path().join("state"))
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin");
    for var in retired::VARIABLES {
        command.env(var, format!("/retired/{var}"));
    }
    let out = command.output().unwrap();
    let unit = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        // A platform with no user service manager Stack knows.
        assert!(String::from_utf8_lossy(&out.stderr).contains("unsupported_platform") || unit.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
        return;
    }
    assert!(unit.contains("STACK_STATE_DIR"), "{unit}");
    for gone in retired::VARIABLE_PREFIXES.into_iter().chain(["/retired/"]) {
        assert!(!unit.contains(gone), "{gone}: {unit}");
    }
}

/// A state directory whose name is not UTF-8 (a valid name on Linux, `EILSEQ` on APFS): doctor
/// reports its checks, in text and in JSON, and never panics on a path it cannot print.
#[test]
fn doctor_reports_a_state_path_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let data = tempfile::tempdir().unwrap();
    let state = data.path().join(std::ffi::OsStr::from_bytes(b"st\xffate"));
    for json in [true, false] {
        let out = Command::new(env!("CARGO_BIN_EXE_stack"))
            .args(if json { &["doctor", "--json"][..] } else { &["doctor"][..] })
            .current_dir(data.path())
            .env("STACK_DATA_DIR", data.path())
            .env("STACK_STATE_DIR", &state)
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(matches!(out.status.code(), Some(0 | 70)), "json={json}: {:?}\n{stdout}\n{stderr}", out.status);
        assert!(!stderr.contains("panicked"), "{stderr}");
        if !json {
            continue;
        }
        let out: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
        let checks = out["data"].as_array().or(out["error"]["details"].as_array()).unwrap();
        let storage = checks.iter().find(|c| c["name"] == "storage").unwrap();
        assert_eq!(storage["ok"], true, "{out}");
        assert!(storage["storage"]["probed"].as_str().unwrap().contains("st\u{fffd}ate"), "{out}");
    }
}

#[test]
fn doctor_creates_no_named_scratch_entries_in_state_or_the_snapshot_store() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let state = root.join("state");
    let snapshots = state.join("snapshots");
    fs::create_dir_all(&snapshots).unwrap();
    // A create followed by an unlink leaves an empty listing but changes the directory's mtime.
    let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    for path in [&state, &snapshots] {
        fs::File::open(path).unwrap().set_modified(then).unwrap();
    }
    let out = Command::new(env!("CARGO_BIN_EXE_stack"))
        .args(["doctor", "--json"])
        .current_dir(&root)
        .env_clear()
        .env("HOME", &root)
        .env("STACK_STATE_DIR", &state)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    let report = json(&out);
    assert!(out.status.success(), "{report}");
    let storage = report["data"].as_array().unwrap().iter().find(|c| c["name"] == "storage").unwrap();
    assert_eq!(storage["storage"]["probed"], snapshots.display().to_string());
    assert_eq!(storage["ok"], true);
    #[cfg(target_os = "macos")]
    assert_eq!(storage["storage"]["clone"], "clonefile", "{storage}");
    for path in [&state, &snapshots] {
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), then, "{}", path.display());
    }
}
