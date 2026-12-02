#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn fake_mise(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let mise = dir.join("mise");
    fs::write(&mise, "#!/bin/sh\necho '2026.9.18 fake'\n").unwrap();
    fs::set_permissions(&mise, fs::Permissions::from_mode(0o755)).unwrap();
}

fn stack(data: &Path, path: &str, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_stack"))
        .args(args)
        .env("STACK_DATA_DIR", data)
        .env("PATH", path)
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

#[test]
fn a_mise_installed_by_setup_is_found_without_being_on_path() {
    let data = tempfile::tempdir().unwrap();
    fake_mise(&data.path().join("bin"));
    let out = stack(data.path(), "/usr/bin:/bin", &["setup", "--json"]);
    assert_eq!(out["data"]["installed"], false, "{out}");
    assert_eq!(out["data"]["mise"], data.path().join("bin/mise").to_str().unwrap(), "{out}");
}

#[test]
fn a_mise_the_user_installed_takes_precedence() {
    let data = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    fake_mise(&data.path().join("bin"));
    fake_mise(user.path());
    let out = stack(data.path(), &format!("{}:/usr/bin:/bin", user.path().display()), &["setup", "--json"]);
    assert_eq!(out["data"]["mise"], user.path().join("mise").to_str().unwrap(), "{out}");
    assert_eq!(out["data"]["first_on_path"], false, "{out}");
}

#[test]
fn a_missing_mise_points_to_setup() {
    let data = tempfile::tempdir().unwrap();
    let out = stack(data.path(), "/usr/bin:/bin", &["doctor", "--json"]);
    let checks = out["error"]["details"].as_array().unwrap();
    let mise = checks.iter().find(|c| c["name"] == "mise").unwrap();
    assert_eq!(mise["ok"], false, "{out}");
    assert!(mise["hint"].as_str().unwrap().contains("stack setup"), "{out}");
}

#[test]
fn a_mise_setup_installed_wins_over_a_broken_one_on_path() {
    let data = tempfile::tempdir().unwrap();
    let system = tempfile::tempdir().unwrap();
    fake_mise(&data.path().join("bin"));
    // What `stack setup` leaves beside a mise it installed (with --force, or in place of a mise
    // that did not run).
    fs::write(data.path().join("bin/mise.first"), "").unwrap();
    let broken = system.path().join("mise");
    fs::write(&broken, "#!/bin/sh\necho 'broken' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&broken, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", system.path().display());
    let out = stack(data.path(), &path, &["setup", "--json"]);
    assert_eq!(out["data"]["mise"], data.path().join("bin/mise").to_str().unwrap(), "{out}");
    assert_eq!((out["data"]["installed"].clone(), out["data"]["first_on_path"].clone()), (Value::Bool(false), Value::Bool(true)), "{out}");
    // Doctor, and every command Stack runs, find the same one.
    let out = stack(data.path(), &path, &["doctor", "--json"]);
    let checks = out["data"].as_array().or(out["error"]["details"].as_array()).unwrap();
    let mise = checks.iter().find(|c| c["name"] == "mise").unwrap();
    assert_eq!(mise["ok"], true, "{out}");
    assert!(mise["detail"].as_str().unwrap().contains("fake"), "{out}");
    assert!(checks.iter().all(|c| c["name"] != "mise_daemons"), "services do not run through mise daemons: {out}");
}

/// A state directory whose name is not UTF-8 (a valid name on Linux, `EILSEQ` on APFS): doctor
/// reports its checks, in text and in JSON, and never panics on a path it cannot print.
#[test]
fn doctor_reports_a_state_path_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let data = tempfile::tempdir().unwrap();
    fake_mise(&data.path().join("bin"));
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
