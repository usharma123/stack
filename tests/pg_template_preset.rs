//! `stack __preset postgres` with a template directory, against real Postgres (each installed
//! major in mise's installs; skipped when there is none, unless `STACK_REQUIRE_PGTEMPLATE` is
//! set): a new data directory is cloned from a template, and one whose template directory cannot
//! be used is initialised by `initdb`, the reason in the service's log either way.
//!
//! mise's installs are found where mise keeps them: a nonempty `MISE_DATA_DIR`, else a nonempty
//! `XDG_DATA_HOME`'s `mise`, else `~/.local/share/mise`. With `STACK_REQUIRE_PGTEMPLATE` set,
//! every selected Postgres must have its own `psql` beside it (an executable reporting that
//! release) before any cluster starts; without it, a release lacking one is still tested, its
//! servers' identifiers and data not queried, and says so.
//!
//! Which way a clone was made is checked, not only that one was:
//! - `STACK_PGTEMPLATE_CLONE` names the path the clone must take: `clonefile` (macOS APFS),
//!   `reflink` (Linux `FICLONE`, Btrfs or XFS) or `copy` (any other Linux filesystem). With
//!   `reflink`, a filesystem that refuses `FICLONE` fails the test as unsupported before anything
//!   runs, never as a pass of another path; on Linux each clone's untouched files must share
//!   their extents with the template (`reflink`) or not (`copy`), as `FIEMAP` reports them.
//! - `STACK_PGTEMPLATE_DIR` puts the templates and data directories on the filesystem under test.
//! - `STACK_TEST_BINARY` runs a packaged binary in place of this build's.
//!
//! Each clone must be its own cluster: a system identifier unlike the template's and the other
//! clone's, which the running server reports, and data written in one never seen in another.

use std::ffi::OsString;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// mise's data directory, as mise finds it from the variables `var` gives: a nonempty
/// `MISE_DATA_DIR`, else a nonempty `XDG_DATA_HOME`'s `mise`, else `~/.local/share/mise`.
fn mise_data_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    set("MISE_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| set("XDG_DATA_HOME").map(|d| PathBuf::from(d).join("mise")))
        .or_else(|| set("HOME").map(|h| PathBuf::from(h).join(".local/share/mise")))
}

#[test]
fn mise_data_dir_is_found_as_mise_finds_it() {
    let from = |vars: &[(&str, &str)]| {
        let vars: Vec<(String, OsString)> = vars.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
        mise_data_dir(|name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    };
    assert_eq!(from(&[("MISE_DATA_DIR", "/m"), ("XDG_DATA_HOME", "/x"), ("HOME", "/h")]), Some(PathBuf::from("/m")));
    assert_eq!(from(&[("MISE_DATA_DIR", ""), ("XDG_DATA_HOME", "/x"), ("HOME", "/h")]), Some(PathBuf::from("/x/mise")));
    assert_eq!(from(&[("MISE_DATA_DIR", ""), ("XDG_DATA_HOME", ""), ("HOME", "/h")]), Some(PathBuf::from("/h/.local/share/mise")));
    assert_eq!(from(&[("HOME", "")]), None);
}

/// The newest release's `bin` of each installed major under mise's data directory `data`.
fn pg_bins(data: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(data.join("installs/postgres")) else { return Vec::new() };
    let mut by_major: std::collections::BTreeMap<u32, (Vec<u32>, String, PathBuf)> = Default::default();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let parts: Option<Vec<u32>> = name.split('.').map(|p| p.parse().ok()).collect();
        let Some(parts) = parts.filter(|p| p.len() >= 2) else { continue };
        let bin = entry.path().join("bin");
        if !(bin.join("initdb").is_file() && bin.join("postgres").is_file()) {
            continue;
        }
        let slot = by_major.entry(parts[0]).or_insert_with(|| (Vec::new(), String::new(), PathBuf::new()));
        if parts > slot.0 {
            *slot = (parts, name, bin);
        }
    }
    by_major.into_values().map(|(_, version, bin)| (version, bin)).collect()
}

/// Why `bin` holds no `psql` of `version` (an executable file whose `--version` reports that
/// release), or `None` when it does.
fn psql_mismatch(bin: &Path, version: &str) -> Option<String> {
    let psql = bin.join("psql");
    match std::fs::metadata(&psql) {
        Err(e) => return Some(format!("{}: {e}", psql.display())),
        Ok(meta) if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 => return Some(format!("{} is not an executable file", psql.display())),
        Ok(_) => {}
    }
    let out = match Command::new(&psql).arg("--version").env_clear().env("LC_ALL", "C.UTF-8").stdin(Stdio::null()).output() {
        Ok(out) => out,
        Err(e) => return Some(format!("{} --version: {e}", psql.display())),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    // `psql (PostgreSQL) 17.2`
    let reported = text.split_whitespace().nth(2);
    (!(out.status.success() && reported == Some(version)))
        .then(|| format!("{} --version reported {:?} ({}), not {version}", psql.display(), text.trim(), out.status))
}

/// The major release `bin`'s `postgres --version` reports, asked with a watchdog of 10 s (a
/// probe still running then is killed and reaped). A probe that fails, outlasts it or reports
/// no version fails the test, naming the install: only one that reports a release is skipped
/// for it.
fn probed_major(bin: &Path) -> u32 {
    let postgres = bin.join("postgres");
    let out = tempfile::tempfile().unwrap();
    let mut child = Command::new(&postgres)
        .env_clear()
        .env("LC_ALL", "C.UTF-8")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(out.try_clone().unwrap())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("{} --version: {e}", postgres.display()));
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{} --version did not end within 10 s", postgres.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let reported = {
        use std::io::{Read, Seek};
        let mut out = out;
        let mut text = String::new();
        out.rewind().unwrap();
        out.read_to_string(&mut text).unwrap();
        text
    };
    let major = stack::supervisor::parse_major(&reported).and_then(|m| m.parse().ok());
    match major {
        Some(major) if status.success() => major,
        _ => panic!("{} --version ({status}) reported no release: {reported:?}", postgres.display()),
    }
}

fn stack_bin() -> PathBuf {
    std::env::var_os("STACK_TEST_BINARY").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_stack")))
}

/// Run the preset until Postgres accepts queries, call `ready` with its port, stop it with `SIGINT` (it is
/// the postmaster after its `exec`), and return what it logged.
fn run_preset(bin: &Path, version: &str, data: &Path, templates: &Path, log: &Path, ready: impl FnOnce(u16)) -> String {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut child = Command::new(stack_bin())
        .args(["__preset", "postgres", data.to_str().unwrap(), &port.to_string(), version, &format!("templates={}", templates.display())])
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("LC_ALL", "C.UTF-8")
        .env("HOME", std::env::var_os("HOME").unwrap_or_default())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(log).unwrap())
        .spawn()
        .unwrap();
    // A watchdog: the preset may build the template first (an `initdb`), which a loaded machine
    // can take long over; what it logged meanwhile is shown if it is not ready by then.
    let until = Instant::now() + Duration::from_secs(90);
    // The postmaster binds its socket before startup finishes. A TCP handshake can succeed
    // while a SQL connection still receives "the database system is starting up".
    loop {
        let bytes = std::fs::read(log).unwrap_or_default();
        let output = String::from_utf8_lossy(&bytes);
        // Ended (and so reaped): nothing to signal.
        if let Some(status) = child.try_wait().unwrap() {
            panic!("the preset {version} exited ({status}) before it was ready on {port}: {output}");
        }
        if output.contains("database system is ready to accept connections") {
            break;
        }
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the preset {version} was not ready on {port} within 90s, stopped: {output}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Stopped whatever `ready` asserts.
    struct Stop(std::process::Child);
    impl Drop for Stop {
        fn drop(&mut self) {
            // SAFETY: signals only the child this test started, not yet reaped.
            unsafe { libc::kill(self.0.id() as i32, libc::SIGINT) };
            let _ = self.0.wait();
        }
    }
    let stop = Stop(child);
    ready(port);
    drop(stop);
    std::fs::read_to_string(log).unwrap()
}

/// `psql` against the server on `port` with `sql`; its trimmed output.
fn psql(bin: &Path, port: u16, sql: &str) -> String {
    let out = Command::new(bin.join("psql"))
        .args(["-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", "-h", "127.0.0.1", "-p", &port.to_string(), "-U", "postgres", "-d", "postgres", "-c", sql])
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "psql {sql}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// How the log says the data directory was cloned (`clonefile`, `reflink` or `copy`) and the
/// system identifier it was given; `None` when it was not cloned.
fn cloned(log: &str) -> Option<(String, u64)> {
    let line = log.lines().find(|l| l.contains("initialised from the template in "))?;
    let inner = &line[line.find(" (")? + 2..];
    let how = inner.split(", ").find(|p| ["clonefile", "reflink", "copy"].contains(p))?.to_string();
    let id = line.rsplit("system identifier ").next()?.trim().parse().ok()?;
    Some((how, id))
}

/// The system identifier in the first 8 bytes of `data`'s `pg_control` (little-endian, the only
/// layout Stack edits).
fn control_system_identifier(data: &Path) -> u64 {
    let bytes = std::fs::read(data.join("global/pg_control")).unwrap();
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

/// The one published template's cluster under `templates`.
fn template_data(templates: &Path) -> PathBuf {
    let published: Vec<PathBuf> = std::fs::read_dir(templates)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("template.json").is_file() && p.join("data").is_dir())
        .collect();
    assert_eq!(published.len(), 1, "expected one published template: {published:?}");
    published[0].join("data")
}

#[cfg(target_os = "linux")]
/// The largest regular file under `dir`: a catalog file of `template1`, which neither the server
/// nor Stack's identity edit writes.
fn largest_file(dir: &Path) -> PathBuf {
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let meta = entry.metadata().unwrap();
        if meta.is_file() && best.as_ref().is_none_or(|(size, _)| meta.len() > *size) {
            best = Some((meta.len(), entry.path()));
        }
    }
    best.expect("a file").1
}

/// Whether `FICLONE` works between two files in `dir`: `Err` says why not.
#[cfg(target_os = "linux")]
fn ficlone_supported(dir: &Path) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    let source = dir.join(".ficlone-probe-source");
    let dest = dir.join(".ficlone-probe-dest");
    std::fs::write(&source, vec![7u8; 64 * 1024]).map_err(|e| e.to_string())?;
    let result = (|| {
        let src = std::fs::File::open(&source).map_err(|e| e.to_string())?;
        let dst = std::fs::File::create(&dest).map_err(|e| e.to_string())?;
        // SAFETY: two valid open descriptors; FICLONE shares the source's extents or fails.
        if unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&dest);
    result
}

#[cfg(not(target_os = "linux"))]
fn ficlone_supported(_: &Path) -> Result<(), String> {
    Err("FICLONE is Linux's".into())
}

/// Whether any extent of `path` is shared with another file, as `FIEMAP` reports it; an error
/// where the filesystem has no extent map to report (tmpfs).
#[cfg(target_os = "linux")]
fn shares_extents(path: &Path) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Extent {
        _logical: u64,
        _physical: u64,
        _length: u64,
        _reserved64: [u64; 2],
        flags: u32,
        _reserved: [u32; 3],
    }
    #[repr(C)]
    struct Fiemap {
        _start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        count: u32,
        _reserved: u32,
        extents: [Extent; 64],
    }
    /// `_IOWR('f', 11, struct fiemap)`, the 32-byte header.
    const FS_IOC_FIEMAP: u32 = 0xC020_660B;
    const FIEMAP_FLAG_SYNC: u32 = 0x1;
    const FIEMAP_EXTENT_SHARED: u32 = 0x2000;
    let file = std::fs::File::open(path).unwrap();
    // SAFETY: all-zero is a valid value of these plain integer structs.
    let mut map: Fiemap = unsafe { std::mem::zeroed() };
    map.length = u64::MAX;
    map.flags = FIEMAP_FLAG_SYNC;
    map.count = 64;
    // SAFETY: a valid descriptor and a fiemap header followed by room for `count` extents.
    if unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP as _, &mut map) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(map.extents[..(map.mapped as usize).min(64)].iter().any(|e| e.flags & FIEMAP_EXTENT_SHARED != 0))
}

#[test]
fn the_preset_clones_a_template_and_falls_back_to_initdb_when_it_cannot() {
    let expected = std::env::var("STACK_PGTEMPLATE_CLONE").ok().filter(|v| !v.is_empty());
    if let Some(expected) = &expected {
        assert!(["clonefile", "reflink", "copy"].contains(&expected.as_str()), "STACK_PGTEMPLATE_CLONE={expected} names no clone path");
    }
    let base = std::env::var_os("STACK_PGTEMPLATE_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    if expected.as_deref() == Some("reflink") {
        if let Err(why) = ficlone_supported(&base) {
            panic!("UNSUPPORTED FILESYSTEM, not a pass: {} refuses FICLONE ({why}), so the reflink path cannot run there", base.display());
        }
    }
    let required = std::env::var_os("STACK_REQUIRE_PGTEMPLATE").is_some();
    let data = mise_data_dir(|name| std::env::var_os(name));
    let bins = data.as_deref().map(pg_bins).unwrap_or_default();
    if bins.is_empty() {
        assert!(!required, "STACK_REQUIRE_PGTEMPLATE is set, but mise's installs (under {data:?}) hold no Postgres");
        eprintln!("skipping: no Postgres in mise's installs (under {data:?})");
        return;
    }
    // Only releases whose `pg_control` layout Stack verified (the major `postgres --version`
    // reports): it builds templates for no other, and this test asserts that it does.
    let majors: Vec<u32> = stack::pgtemplate::LAYOUTS.iter().map(|l| l.major).collect();
    let (bins, unverified): (Vec<_>, Vec<_>) = bins.into_iter().partition(|(_, bin)| majors.contains(&probed_major(bin)));
    for (version, bin) in &unverified {
        eprintln!("not testing {version} ({}): a release whose pg_control layout Stack has not verified (verified majors: {majors:?})", bin.display());
    }
    if bins.is_empty() {
        assert!(!required, "STACK_REQUIRE_PGTEMPLATE is set, but mise's installs (under {data:?}) hold no Postgres whose layout Stack verified: {unverified:?}");
        eprintln!("SKIPPING, NOT A PASS: mise's installs (under {data:?}) hold only Postgres releases whose layout Stack has not verified: {unverified:?}");
        return;
    }
    // Every selected release's psql, checked before any cluster starts.
    let bins: Vec<(String, PathBuf, Option<String>)> = bins.into_iter().map(|(version, bin)| { let why = psql_mismatch(&bin, &version); (version, bin, why) }).collect();
    let missing: Vec<String> = bins.iter().filter_map(|(version, _, why)| why.as_ref().map(|why| format!("{version}: {why}"))).collect();
    assert!(
        !required || missing.is_empty(),
        "STACK_REQUIRE_PGTEMPLATE is set, but not every selected Postgres has its psql, so the servers' identifiers and data cannot be queried:\n{}",
        missing.join("\n")
    );
    for line in &missing {
        eprintln!("{line}; the servers of this release will not be queried");
    }
    for (version, bin, why) in bins {
        let tmp = tempfile::tempdir_in(&base).unwrap();
        let templates = tmp.path().join("templates");
        let has_psql = why.is_none();
        let mut first_id = None;
        let log = run_preset(&bin, &version, &tmp.path().join("a/postgres"), &templates, &tmp.path().join("a.log"), |port| {
            if has_psql {
                first_id = Some(psql(&bin, port, "select system_identifier from pg_control_system()"));
                psql(&bin, port, "create table written_in_a (v int); insert into written_in_a values (1)");
            }
        });
        assert!(log.contains("initialised from the template") && log.contains("built now"), "{version}: {log}");
        let (how_a, id_a) = cloned(&log).unwrap_or_else(|| panic!("{version}: no clone in {log}"));
        let mut second_id = None;
        let mut seen_in_b = None;
        let log = run_preset(&bin, &version, &tmp.path().join("b/postgres"), &templates, &tmp.path().join("b.log"), |port| {
            if has_psql {
                second_id = Some(psql(&bin, port, "select system_identifier from pg_control_system()"));
                seen_in_b = Some(psql(&bin, port, "select count(*) from pg_class where relname = 'written_in_a'"));
            }
        });
        assert!(log.contains("initialised from the template") && !log.contains("built now"), "{version}: {log}");
        let (how_b, id_b) = cloned(&log).unwrap_or_else(|| panic!("{version}: no clone in {log}"));

        // The path taken, the same for both clones, and the one required.
        assert_eq!(how_a, how_b, "{version}: two clones of one template took different paths");
        eprintln!("{version}: template clone path {how_a} under {}", base.display());
        if let Some(expected) = &expected {
            assert_eq!(&how_a, expected, "{version}: the clone took the {how_a} path, not {expected}");
        }
        if cfg!(target_os = "macos") {
            assert_eq!(how_a, "clonefile", "{version}: macOS clones only with clonefile");
        }

        // Each clone its own cluster, as the running server says.
        let template = template_data(&templates);
        let template_id = control_system_identifier(&template);
        assert!(id_a != template_id && id_b != template_id && id_a != id_b, "{version}: identifiers template {template_id}, a {id_a}, b {id_b}");
        assert_eq!(control_system_identifier(&tmp.path().join("a/postgres")), id_a, "{version}");
        assert_eq!(control_system_identifier(&tmp.path().join("b/postgres")), id_b, "{version}");
        if has_psql {
            assert_eq!(first_id, Some(id_a.to_string()), "{version}: the server on a reports another identifier");
            assert_eq!(second_id, Some(id_b.to_string()), "{version}: the server on b reports another identifier");
            assert_eq!(seen_in_b.as_deref(), Some("0"), "{version}: what a wrote is in b, cloned from the template after it");
        } else {
            eprintln!("{version}: no psql beside postgres; the running servers' identifiers and data were not queried");
        }

        // On Linux, what the filesystem did: shared extents for a reflink, none for a copy.
        #[cfg(target_os = "linux")]
        {
            let untouched = largest_file(&template.join("base/1"));
            let relative = untouched.strip_prefix(&template).unwrap();
            for clone in ["a/postgres", "b/postgres"] {
                let file = tmp.path().join(clone).join(relative);
                assert_eq!(std::fs::read(&file).unwrap(), std::fs::read(&untouched).unwrap(), "{version}: {} differs from the template", file.display());
                match (how_a.as_str(), shares_extents(&file)) {
                    ("reflink", Ok(shared)) => assert!(shared, "{version}: {} shares no extent, yet the clone says reflink", file.display()),
                    ("reflink", Err(e)) => panic!("{version}: the extents of reflinked {} cannot be read: {e}", file.display()),
                    (_, Ok(shared)) => assert!(!shared, "{version}: {} shares an extent, yet the clone says {how_a}", file.display()),
                    // No extent map (tmpfs): nothing can be shared there.
                    (_, Err(e)) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {}
                    (_, Err(e)) => panic!("{version}: the extents of {} cannot be read: {e}", file.display()),
                }
            }
        }

        // A template directory that cannot be used (a file in its place): initdb, and why.
        let blocked = tmp.path().join("blocked");
        std::fs::write(&blocked, "").unwrap();
        let log = run_preset(&bin, &version, &tmp.path().join("c/postgres"), &blocked, &tmp.path().join("c.log"), |_| {});
        assert!(log.contains("running initdb for this data directory: cannot create"), "{version}: {log}");
        assert!(cloned(&log).is_none(), "{version}: {log}");
        for d in ["a", "b", "c"] {
            assert_eq!(std::fs::read_to_string(tmp.path().join(d).join("postgres/.mise-daemon-version")).unwrap(), format!("postgres:{}", version.split('.').next().unwrap()));
        }
    }
}

/// Write `$$` (or what `value` names) to `file` as one rename, so a reader sees all of it or
/// nothing: a line of shell for the fixtures below.
fn record_pid(file: &Path, value: &str) -> String {
    format!("echo {value} > '{tmp}' && /bin/mv '{tmp}' '{file}'", tmp = file.with_extension("tmp").display(), file = file.display())
}

/// A fake Postgres 17 install under `at` whose `initdb` records its pid in the returned file and
/// never ends by itself (and whose `postgres` leaves `at/probed` when asked its version); its `bin`.
/// What never ends waits on `owned`'s lifeline, so it ends once `owned` is dropped (or this test
/// process is gone), whoever was meant to stop it. Also makes `at/cwd`, the working directory
/// the helper is started in ([`warm_command`]).
fn hanging_install(owned: &Owned, at: &Path) -> (PathBuf, PathBuf) {
    std::fs::create_dir(at.join("cwd")).unwrap();
    let install = at.canonicalize().unwrap().join("install");
    let bin = install.join("bin");
    for dir in ["bin", "lib", "share/extension", "share/timezonesets"] {
        std::fs::create_dir_all(install.join(dir)).unwrap();
    }
    let pid_file = at.join("initdb.pid");
    let scripts = [
        ("initdb", format!("#!/bin/bash\necho 'initdb: waiting' >&2\n{}\n{}\n", record_pid(&pid_file, "$$"), owned.wait_for_lifeline())),
        ("postgres", format!("#!/bin/sh\n: > '{}'\necho 'postgres (PostgreSQL) 17.2'\n", at.join("probed").display())),
    ];
    for (name, script) in scripts {
        std::fs::write(bin.join(name), script).unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(install.join("lib/plpgsql.so"), "module").unwrap();
    std::fs::write(install.join("share/postgres.bki"), "bki").unwrap();
    std::fs::write(install.join("share/extension/plpgsql.control"), "control").unwrap();
    (bin, pid_file)
}

/// `stack __preset postgres <data> 5432 - templates=<templates>`, with only `bin` on PATH: the
/// warm command `stack install` runs, but for its `warm=<ms>,<parent pid>` ([`warm_arg`]). In
/// the working directory `cwd` beside `data`, and handed `owned`'s trace and lifeline, which
/// whatever it starts inherits: how [`Owned::assert_all_ended`] knows this test's processes.
fn warm_command(owned: &Owned, bin: &Path, data: &Path, templates: &Path) -> Command {
    let mut command = Command::new(stack_bin());
    command
        .args(["__preset", "postgres", data.to_str().unwrap(), "5432", "-", &format!("templates={}", templates.display())])
        .current_dir(data.with_file_name("cwd"))
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    owned.hand_down(&mut command);
    command
}

/// The warm argument for a budget of `ms` and the parent `pid` the helper must have.
fn warm_arg(ms: u64, pid: u32) -> String {
    format!("warm={ms},{pid}")
}

/// Poll `done` until it gives a value; `None` once it still gives none after `within` has
/// passed. The time is only a watchdog: `done` is asked once more after it is seen to be up, so
/// a test that was itself not running meanwhile does not take its own delay for a failure.
fn poll<T>(within: Duration, mut done: impl FnMut() -> Option<T>) -> Option<T> {
    let until = Instant::now() + within;
    loop {
        let late = Instant::now() >= until;
        if let Some(value) = done() {
            return Some(value);
        }
        if late {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `scan` until it found nothing twice in a row (one look can miss a process that forks and
/// exits meanwhile); `Err` with what the last look found once `within` has passed. The time is
/// only a watchdog: a look that found nothing is always confirmed by another, also past it, so
/// what is reported is never an empty finding.
fn quiet_twice<T>(within: Duration, mut scan: impl FnMut() -> Vec<T>) -> Result<(), Vec<T>> {
    let until = Instant::now() + within;
    let mut quiet = false;
    loop {
        let late = Instant::now() >= until;
        let left = scan();
        if left.is_empty() {
            if quiet {
                return Ok(());
            }
            quiet = true;
        } else if late {
            return Err(left);
        } else {
            quiet = false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn quiet_twice_confirms_an_empty_look_and_reports_only_what_it_saw() {
    let scripted = |looks: &[&[i32]], within: Duration| {
        let mut looks = looks.iter().map(|l| l.to_vec());
        let mut asked = 0;
        let result = quiet_twice(within, || {
            asked += 1;
            looks.next().expect("asked once more than scripted")
        });
        (result, asked)
    };
    // Past the deadline from the start: a first empty look is confirmed, never reported.
    assert_eq!(scripted(&[&[], &[]], Duration::ZERO), (Ok(()), 2));
    assert_eq!(scripted(&[&[], &[7]], Duration::ZERO), (Err(vec![7]), 2));
    assert_eq!(scripted(&[&[3], &[]], Duration::ZERO), (Err(vec![3]), 1));
    // Within it: a process seen between two empty looks starts the count again.
    assert_eq!(scripted(&[&[1], &[], &[1], &[], &[]], Duration::from_secs(60)), (Ok(()), 5));
}

/// The pid `pid_file` records once it exists (a watchdog of 45 s for one that never does, well
/// inside the 60 s budget the tests give the warm, so a starved `initdb` that lawfully starts
/// late is still waited for).
fn wait_for_pid(pid_file: &Path) -> i32 {
    poll(Duration::from_secs(45), || std::fs::read_to_string(pid_file).ok().and_then(|t| t.trim().parse().ok()))
        .unwrap_or_else(|| panic!("{} never ran", pid_file.display()))
}

/// `pid` is gone (a watchdog of 5 s for one that stays).
fn assert_ends(pid: i32, what: &str) {
    // SAFETY: signal 0 only checks that the process exists.
    let gone = poll(Duration::from_secs(5), || (unsafe { libc::kill(pid, 0) } != 0).then_some(()));
    assert!(gone.is_some(), "{what} {pid} is still running");
}

/// The pid of every process now, read from the system itself: no command is run for it, so
/// nothing can stall it or needs anything of this process's own files.
#[cfg(target_os = "macos")]
fn pids() -> std::io::Result<Vec<i32>> {
    // SAFETY: with no buffer, only the number of pids is returned.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Room for those started meanwhile.
    let mut pids = vec![0 as libc::pid_t; count as usize + 256];
    let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: a buffer of `bytes` bytes, of which the pids written are returned.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if count <= 0 {
        return Err(std::io::Error::last_os_error());
    }
    pids.truncate(count as usize);
    Ok(pids)
}

#[cfg(not(target_os = "macos"))]
fn pids() -> std::io::Result<Vec<i32>> {
    Ok(std::fs::read_dir("/proc")?.flatten().filter_map(|entry| entry.file_name().to_str()?.parse().ok()).collect())
}

/// Whether `pid` is in `session`.
fn in_session(pid: i32, session: i32) -> bool {
    // SAFETY: getsid only reads the session of a process, if there is one.
    unsafe { libc::getsid(pid) == session }
}

/// Whether the child `pid` has ended, and then its exit code (`None`: a signal ended it),
/// without reaping it: it stays a zombie, so its pid, and the session it leads, name nothing
/// else until it is reaped.
fn ended(pid: i32) -> Option<Option<i32>> {
    // SAFETY: all-zero is a valid siginfo_t, which waitid fills for a child that has ended.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: a valid siginfo_t to fill; the child is left as it is (WNOWAIT, WNOHANG).
    let waited = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    assert_eq!(waited, 0, "waitid {pid}: {}", std::io::Error::last_os_error());
    // SAFETY: waitid filled the fields of a child's end, or left them zero when it has not ended.
    let (child, status) = unsafe { (info.si_pid(), info.si_status()) };
    (child == pid).then(|| (info.si_code == libc::CLD_EXITED).then_some(status))
}

/// When `pid` started, as the kernel records it: with the pid, what names one process for
/// good, so a pid taken again later is not taken for it. `None` when there is no such process
/// (or it cannot be read).
#[cfg(target_os = "macos")]
fn started(pid: i32) -> Option<(u64, u64)> {
    // SAFETY: all-zero is a valid value of this plain struct of integers and byte arrays.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: a buffer of the size given, which proc_pidinfo fills or leaves.
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, std::ptr::from_mut(&mut info).cast(), size) };
    (got == size).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(not(target_os = "macos"))]
fn started(pid: i32) -> Option<(u64, u64)> {
    // `starttime`, the 22nd field of /proc/<pid>/stat: the 20th after the command's `)`.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..].split_whitespace().nth(19)?.parse().ok().map(|t| (t, 0))
}

/// The processes Stack's capture adds to the session of the command `leader` it runs, other
/// than `except`, each with when it started ([`started`]): on macOS its in-session helper,
/// which leads a group of its own and closes every descriptor it inherited, so no trace finds
/// it; elsewhere none. Read while `leader`, this process's unreaped child, holds the session's
/// id, so what is found is in that session.
fn capture_helpers(leader: i32, except: &[i32]) -> Vec<(i32, (u64, u64))> {
    // SAFETY: getpgid only reads the group of a process, if there is one.
    let leads_a_group = |pid: i32| unsafe { libc::getpgid(pid) } == pid;
    pids()
        .unwrap()
        .into_iter()
        .filter(|&pid| pid != leader && !except.contains(&pid) && in_session(pid, leader) && leads_a_group(pid))
        .filter_map(|pid| started(pid).map(|at| (pid, at)))
        .collect()
}

/// Every process `found` names (pid and start) is gone (a watchdog of 5 s, as Stack's helper is
/// let go up to half a second after its command).
fn assert_gone(found: &[(i32, (u64, u64))], what: &str) {
    let left = || found.iter().filter(|(pid, at)| started(*pid) == Some(*at)).map(|(pid, _)| *pid).collect::<Vec<_>>();
    assert!(poll(Duration::from_secs(5), || left().is_empty().then_some(())).is_some(), "{what} is still running: {:?}", left());
}

/// What [`capture_helpers`] must find: Stack's in-session helper on macOS, nothing elsewhere.
const CAPTURE_HELPERS: usize = if cfg!(target_os = "macos") { 1 } else { 0 };

/// The processes other than this one with a descriptor open on the file `id` (device, inode)
/// names, where they can be read (not another user's): who holds a trace, for a failure's message.
#[cfg(target_os = "macos")]
fn holders(id: (u64, u64)) -> Vec<i32> {
    // <sys/proc_info.h>: `struct proc_fileinfo`, `struct vnode_fdinfo`, `PROC_PIDFDVNODEINFO`.
    #[repr(C)]
    struct FileInfo {
        _openflags: u32,
        _status: u32,
        _offset: i64,
        _type: i32,
        _guardflags: u32,
    }
    #[repr(C)]
    struct VnodeFdInfo {
        _pfi: FileInfo,
        pvi: libc::vnode_info,
    }
    const PROC_PIDFDVNODEINFO: libc::c_int = 1;
    let fds_of = |pid: i32| -> Vec<libc::proc_fdinfo> {
        // SAFETY: all-zero is a valid value of this plain struct of integers.
        let mut fds = vec![unsafe { std::mem::zeroed::<libc::proc_fdinfo>() }; 4096];
        let size = (fds.len() * std::mem::size_of::<libc::proc_fdinfo>()) as libc::c_int;
        // SAFETY: a buffer of `size` bytes, of which the entries written are returned.
        let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size) };
        fds.truncate(got.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>());
        fds
    };
    let names = |pid: i32, fd: i32| {
        // SAFETY: all-zero is a valid value of this plain struct of integers.
        let mut info: VnodeFdInfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<VnodeFdInfo>() as libc::c_int;
        // SAFETY: a buffer of the size given, which proc_pidfdinfo fills or leaves.
        let got = unsafe { libc::proc_pidfdinfo(pid, fd, PROC_PIDFDVNODEINFO, std::ptr::from_mut(&mut info).cast(), size) };
        got == size && (u64::from(info.pvi.vi_stat.vst_dev), info.pvi.vi_stat.vst_ino) == id
    };
    let me = std::process::id() as i32;
    pids()
        .unwrap_or_default()
        .into_iter()
        .filter(|&pid| pid != me && fds_of(pid).iter().any(|fd| fd.proc_fdtype as libc::c_int == libc::PROX_FDTYPE_VNODE && names(pid, fd.proc_fd)))
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn holders(id: (u64, u64)) -> Vec<i32> {
    use std::os::unix::fs::MetadataExt;
    let me = std::process::id() as i32;
    let names = |pid: i32| {
        let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten();
        fds.filter_map(|fd| std::fs::metadata(fd.path()).ok()).any(|m| (m.dev(), m.ino()) == id)
    };
    pids().unwrap_or_default().into_iter().filter(|&pid| pid != me && names(pid)).collect()
}

/// The device and inode of `file`, as [`holders`] compares them.
fn file_id(file: &std::fs::File) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().unwrap();
    // macOS reports the device of a descriptor's vnode as 32 bits.
    let dev = if cfg!(target_os = "macos") { u64::from(meta.dev() as u32) } else { meta.dev() };
    (dev, meta.ino())
}

/// Open the FIFO `path` makes (read end first, so the write end opens at once) and unlink it,
/// so no process can open it by name: its read and write ends, both close-on-exec, which
/// `File` sets as it opens them, never in a step of its own. A process this test starts at the
/// same time from another thread so never inherits either past its `exec`.
fn fifo(path: &Path) -> (std::fs::File, std::fs::File) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: a NUL-terminated path; mkfifo only makes the node.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo {}: {}", path.display(), std::io::Error::last_os_error());
    let read = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).unwrap();
    let write = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path).unwrap();
    std::fs::remove_file(path).unwrap();
    (read, write)
}

/// `file` moved to the lowest free descriptor from 10 up, close-on-exec as `F_DUPFD_CLOEXEC`
/// makes it in the same step, never over a descriptor in use: where an end handed to a fixture
/// must be. A fixture's bash keeps its script on 255, over whatever was there (bash 3.2,
/// macOS's), so an end handed down on 255 would be lost. (Not below 10, where `/bin/sh` could
/// name it: no such number can be had for certain in a test process whose other threads open
/// files meanwhile, and taking one in the child could overwrite std's or Stack's own descriptors
/// for the spawn.)
fn off_bash_slot(file: std::fs::File) -> std::fs::File {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: F_DUPFD_CLOEXEC duplicates a descriptor this owns onto a free one.
    let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    assert!(fd >= 10, "F_DUPFD_CLOEXEC: {}", std::io::Error::last_os_error());
    // SAFETY: `fd` was just returned by the kernel and is owned by nothing else.
    let moved = unsafe { std::fs::File::from_raw_fd(fd) };
    assert!(fd < 255, "no descriptor free below bash's 255 (every one from 10 is open)");
    moved
}

/// Have `command` inherit `fds`: they stay close-on-exec in this process and are made
/// inheritable in the child alone, after its fork.
fn inherit(command: &mut Command, fds: Vec<std::os::fd::RawFd>) {
    use std::os::unix::process::CommandExt;
    // SAFETY: fcntl is async-signal-safe, as pre_exec requires, and changes only the child's
    // own descriptor flags.
    unsafe {
        command.pre_exec(move || {
            for &fd in &fds {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

/// A FIFO's read end (blocking) for fixtures to wait on and its only write end, kept by this
/// process: a lifeline, whose end the fixtures see once the write end is closed.
fn lifeline(path: &Path) -> (std::fs::File, std::fs::File) {
    use std::os::fd::AsRawFd;
    let (reader, writer) = fifo(path);
    // A fixture's read must wait for the end, not fail at once.
    let fd = reader.as_raw_fd();
    // SAFETY: fcntl reads and sets the status flags of a descriptor this owns.
    assert!(unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) & !libc::O_NONBLOCK) } != -1);
    (off_bash_slot(reader), writer)
}

/// What a warm test starts, and how it sees that nothing it started is left. Made after the
/// test's directory (so dropped before it) and before anything is started.
///
/// Provenance is a trace: a FIFO of which this test keeps the read end and hands the write end
/// to every process it starts, which whatever they start inherits, through `setsid`, `chdir`
/// and any change of group; neither Stack nor these fixtures closes descriptors it was given.
/// The read end reports end-of-file exactly when no process holds a write end, so once this
/// has dropped its own, an end-of-file says nothing it started is left, and anything else that
/// something is, wherever it moved. No other process can hold one: both ends are opened
/// close-on-exec and the FIFO's name is gone before anything starts.
///
/// It signals only what the kernel binds to what it checked: the session leaders it started, by
/// their handles, and their groups while the leader is not reaped (it is reaped only when this
/// is dropped, so the number names that group or none). On Linux also the other members of
/// those sessions, each through a pidfd opened before its session is read again, so the signal
/// reaches the process found in the session or none. Nothing is signalled by a recorded pid, a
/// command line or where it runs; what never ends by itself waits on a lifeline (a FIFO of which
/// this holds the only write end, see [`Owned::wait_for_lifeline`]) and so ends when this is
/// dropped, or this process ends, however it moved. Dropping it is cleanup for a failed test
/// only: a test passes only after [`Owned::assert_all_ended`] saw nothing left, and a fixture
/// that left the session fails the test there, named.
struct Owned {
    leaders: std::cell::RefCell<Vec<std::process::Child>>,
    /// The trace's read end, nonblocking.
    trace: std::fs::File,
    /// Its device and inode, to name who holds it.
    trace_id: (u64, u64),
    /// The write end handed down, until [`Owned::assert_all_ended`] drops this process's own.
    trace_writer: std::cell::RefCell<Option<std::fs::File>>,
    /// The lifeline's read end (blocking), handed down.
    lifeline_reader: std::fs::File,
    /// Its only write end: closed when this is dropped, which every fixture waiting on the
    /// lifeline sees as its end.
    lifeline: Option<std::fs::File>,
}

impl Owned {
    fn new(dir: &Path) -> Self {
        let (trace, trace_writer) = fifo(&dir.join(".trace"));
        let (lifeline_reader, lifeline) = lifeline(&dir.join(".lifeline"));
        Self::with_ends(trace, trace_writer, lifeline_reader, lifeline)
    }

    /// An owner of the trace and lifeline ends given, the two it hands down moved where a
    /// fixture's bash leaves them alone ([`off_bash_slot`]).
    fn with_ends(trace: std::fs::File, trace_writer: std::fs::File, lifeline_reader: std::fs::File, lifeline: std::fs::File) -> Self {
        let trace_id = file_id(&trace);
        let (trace_writer, lifeline_reader) = (off_bash_slot(trace_writer), off_bash_slot(lifeline_reader));
        Self { leaders: Default::default(), trace, trace_id, trace_writer: Some(trace_writer).into(), lifeline_reader, lifeline: Some(lifeline) }
    }

    /// Have `command` inherit the trace's write end and the lifeline's read end ([`inherit`]).
    fn hand_down(&self, command: &mut Command) {
        use std::os::fd::AsRawFd;
        let writer = self.trace_writer.borrow();
        inherit(command, vec![writer.as_ref().expect("nothing is started after assert_all_ended").as_raw_fd(), self.lifeline_reader.as_raw_fd()]);
    }

    /// A line of bash that waits until this is dropped (or this test process is gone) and then
    /// ends its script, unsuccessfully: what a fixture that never ends by itself runs.
    fn wait_for_lifeline(&self) -> String {
        use std::os::fd::AsRawFd;
        format!("read -r _ <&{}\nexit 1", self.lifeline_reader.as_raw_fd())
    }

    /// Start `command` as the leader of a session of its own, which is this owner's: its pid,
    /// which is the session's id.
    fn spawn_in_own_session(&self, command: &mut Command) -> i32 {
        use std::os::unix::process::CommandExt;
        self.hand_down(command);
        // SAFETY: setsid is async-signal-safe, as pre_exec requires.
        unsafe {
            command.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        let child = command.spawn().unwrap();
        let pid = child.id() as i32;
        self.leaders.borrow_mut().push(child);
        pid
    }

    /// Kill the leader `pid` this started (only it, as a parent that dies).
    fn kill(&self, pid: i32) {
        let mut leaders = self.leaders.borrow_mut();
        leaders.iter_mut().find(|c| c.id() as i32 == pid).expect("a leader this started").kill().unwrap();
    }

    /// Whether `pid` is in a session this made, and not its leader (ended and kept unreaped).
    fn member(leaders: &[std::process::Child], pid: i32) -> bool {
        leaders.iter().all(|c| c.id() as i32 != pid) && leaders.iter().any(|c| in_session(pid, c.id() as i32))
    }

    /// Whether a process other than this one holds the trace's write end: the read end is not
    /// at its end. (Nothing writes to it; what is read is let go.)
    fn traced(&self) -> bool {
        use std::io::Read;
        let mut buf = [0u8; 64];
        loop {
            match (&self.trace).read(&mut buf) {
                Ok(0) => return false,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(_) | Err(_) => return true,
            }
        }
    }

    /// What is left of what this started, as one look finds it: the members of its sessions,
    /// and whoever still holds the trace (which this process no longer does).
    fn left(&self) -> Vec<String> {
        let leaders = self.leaders.borrow();
        let mut left: Vec<String> = pids().unwrap().into_iter().filter(|pid| Self::member(&leaders, *pid)).map(|pid| format!("{pid} (in a session this test made)")).collect();
        if self.traced() {
            left.push(format!("what holds this test's trace: {:?}", holders(self.trace_id)));
        }
        left
    }

    /// Nothing this test started is left (a watchdog of 5 s for what stays): no process in a
    /// session it made, and none holding its trace, which every process it started and all they
    /// started inherit, whichever session, group or directory they moved to and whether or not
    /// they recorded a pid. Seen twice gone ([`quiet_twice`]). What every warm test ends on: it
    /// is this, not the cleanup when this is dropped, that says the helper left nothing behind.
    fn assert_all_ended(&self) {
        drop(self.trace_writer.borrow_mut().take());
        if let Err(left) = quiet_twice(Duration::from_secs(5), || self.left()) {
            panic!("the helper is gone, but what it started is still running: {left:?}");
        }
    }
}

/// Kill `pid` if it is in a session one of `leaders` leads, through a pidfd opened before that
/// is checked: whichever process holds the pid when its session is read is the one the
/// descriptor names (a pid is not reused while its process lives), so the signal reaches a
/// process found in the session or none. Without pidfd support nothing is sent.
#[cfg(target_os = "linux")]
fn kill_member(leaders: &[std::process::Child], pid: i32) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: a raw pidfd_open on a pid; a descriptor returned is owned from here on.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as libc::c_int;
    if fd < 0 {
        return;
    }
    // SAFETY: `fd` was just returned by the kernel and is owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if Owned::member(leaders, pid) {
        // SAFETY: pidfd_send_signal through a descriptor this owns.
        unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), libc::SIGKILL, std::ptr::null::<libc::siginfo_t>(), 0) };
    }
}

impl Drop for Owned {
    /// Ends what is left of what this started and reaps the leaders. Never panics, runs no
    /// command and writes nothing; about 6 s at most for what stays (3 s to sweep, 3 s to reap).
    fn drop(&mut self) {
        // Every fixture that does not end by itself waits on the lifeline: ended here,
        // wherever it moved to.
        drop(self.lifeline.take());
        let leaders = self.leaders.get_mut();
        for leader in leaders.iter_mut() {
            let _ = leader.kill();
        }
        for leader in leaders.iter() {
            // SAFETY: the group the leader leads: it is this process's child, killed but not
            // reaped, so the number names that group or none.
            unsafe { libc::killpg(leader.id() as libc::pid_t, libc::SIGKILL) };
        }
        #[cfg(target_os = "linux")]
        {
            let until = Instant::now() + Duration::from_secs(3);
            while let Ok(all) = pids() {
                let members: Vec<i32> = all.into_iter().filter(|pid| Self::member(leaders, *pid)).collect();
                for &pid in &members {
                    kill_member(leaders, pid);
                }
                if members.is_empty() || Instant::now() >= until {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // Reaped within a bound: a leader stuck in the kernel is left unreaped, not waited for.
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            leaders.retain_mut(|leader| matches!(leader.try_wait(), Ok(None)));
            if leaders.is_empty() || Instant::now() >= until {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A process started with only what this test passes it holds no trace: one that runs in the
/// warm helper's working directory, but was not started by [`Owned`], does not fail the check.
#[test]
fn a_process_this_test_did_not_start_is_not_taken_for_its_own() {
    let tmp = tempfile::tempdir().unwrap();
    let owned = Owned::new(tmp.path());
    std::fs::create_dir(tmp.path().join("cwd")).unwrap();
    /// The unrelated process, stopped and reaped however the test ends.
    struct Unrelated(std::process::Child);
    impl Drop for Unrelated {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _unrelated = Unrelated(Command::new("/bin/sh").args(["-c", "exec sleep 60"]).current_dir(tmp.path().join("cwd")).stdin(Stdio::null()).spawn().unwrap());
    owned.assert_all_ended();
}

/// A process this test started that left for a session of its own and another directory is
/// still seen, as whoever holds the trace, and the lifeline ends it once the owner is dropped.
#[test]
fn a_fixture_that_moves_to_another_session_and_directory_is_still_seen_and_ended() {
    use std::os::unix::process::CommandExt;
    let tmp = tempfile::tempdir().unwrap();
    let owned = Owned::new(tmp.path());
    let mut escaped = Command::new("/bin/bash");
    escaped.arg("-c").arg(owned.wait_for_lifeline()).current_dir("/").stdin(Stdio::null());
    owned.hand_down(&mut escaped);
    // SAFETY: setsid is async-signal-safe, as pre_exec requires.
    unsafe {
        escaped.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut escaped = escaped.spawn().unwrap();
    let pid = escaped.id() as i32;
    drop(owned.trace_writer.borrow_mut().take());
    let left = quiet_twice(Duration::from_secs(1), || owned.left());
    let left = left.expect_err("a process holding the trace is seen");
    assert!(left.iter().any(|l| l.contains(&format!("{pid}"))), "{pid} is named: {left:?}");
    drop(owned);
    let ended = poll(Duration::from_secs(5), || escaped.try_wait().unwrap());
    assert_eq!(ended.map(|s| s.code()), Some(Some(1)), "the lifeline ended it");
}

/// On Linux, dropping the owner kills a member of its session that moved to a group of its own
/// and waits on no lifeline (through a pidfd, see [`kill_member`]).
#[cfg(target_os = "linux")]
#[test]
fn dropping_the_owner_kills_a_member_of_its_session_in_another_group() {
    use std::os::fd::AsRawFd;
    let tmp = tempfile::tempdir().unwrap();
    let owned = Owned::new(tmp.path());
    // The member waits on a lifeline of this test's own, not the owner's, held open until the
    // member is seen gone: only the owner's sweep can end it before then, and should that fail,
    // the end of this test (closing it) still does.
    let (reader, _writer) = lifeline(&tmp.path().join(".member-lifeline"));
    let pid_file = tmp.path().join("member.pid");
    // Job control puts the background job in a group of its own, in the leader's session.
    let script = format!("set -m\nbash -c 'read -r _ <&{}; exit 1' &\n{}\nwait", reader.as_raw_fd(), record_pid(&pid_file, "$!"));
    let mut leader = Command::new("/bin/bash");
    leader.arg("-c").arg(script).stdin(Stdio::null());
    inherit(&mut leader, vec![reader.as_raw_fd()]);
    let leader = owned.spawn_in_own_session(&mut leader);
    let member = wait_for_pid(&pid_file);
    // SAFETY: getpgid only reads the group of a process, if there is one.
    assert_ne!(unsafe { libc::getpgid(member) }, leader, "the member is in a group of its own");
    assert!(in_session(member, leader));
    drop(owned);
    assert_ends(member, "the member");
}

/// An end to hand down that this process happens to hold on 255, where a fixture's bash keeps
/// its script, is moved off it: the fixture waits on the lifeline until the owner is dropped,
/// and is seen meanwhile as holding the trace.
#[test]
fn a_fixture_s_bash_does_not_overwrite_what_is_handed_down_on_255() {
    use std::os::fd::{AsRawFd, FromRawFd};
    let tmp = tempfile::tempdir().unwrap();
    let on_255 = |file: std::fs::File| {
        // SAFETY: F_DUPFD duplicates a descriptor this owns onto the lowest free from 255.
        let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 255) };
        assert_eq!(fd, 255, "255 is free in this test process");
        // SAFETY: `fd` was just returned by the kernel and is owned by nothing else.
        unsafe { std::fs::File::from_raw_fd(fd) }
    };
    // Each end in turn, as only one descriptor can be 255.
    for case in ["the trace's write end", "the lifeline's read end"] {
        let dir = tmp.path().join(case.replace(['\'', ' '], "-"));
        std::fs::create_dir(&dir).unwrap();
        let (trace, trace_writer) = fifo(&dir.join(".trace"));
        let (reader, lifeline_writer) = lifeline(&dir.join(".lifeline"));
        let owned = if case.starts_with("the trace") {
            Owned::with_ends(trace, on_255(trace_writer), reader, lifeline_writer)
        } else {
            Owned::with_ends(trace, trace_writer, on_255(reader), lifeline_writer)
        };
        let fixture = dir.join("fixture");
        std::fs::write(&fixture, format!("#!/bin/bash\n{}\n", owned.wait_for_lifeline())).unwrap();
        std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = Command::new(&fixture);
        command.stdin(Stdio::null());
        owned.hand_down(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id() as i32;
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(child.try_wait().unwrap(), None, "{case} on 255: the fixture still waits on its lifeline");
        drop(owned.trace_writer.borrow_mut().take());
        let left = quiet_twice(Duration::from_millis(500), || owned.left()).expect_err("the fixture holds the trace");
        assert!(left.iter().any(|l| l.contains(&format!("{pid}"))), "{case} on 255: {pid} is named: {left:?}");
        drop(owned);
        let ended = poll(Duration::from_secs(5), || child.try_wait().unwrap());
        assert_eq!(ended.map(|s| s.code()), Some(Some(1)), "{case} on 255: the lifeline ended it");
    }
}

/// What the warm helper did, run to its end.
struct Ran {
    /// Its exit code; `None` when a signal ended it.
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Run the warm helper to its end as the leader of a session of `owned`'s, as install runs it
/// in one of its own. Nothing here ends by itself but the helper, so that it returned is that
/// it stopped; a helper that has not returned after 2 minutes hung, and fails the test with
/// what it wrote (`owned` then kills it with its session).
fn run_in_own_session(owned: &Owned, command: &mut Command) -> Ran {
    use std::io::{Read, Seek};
    // Files, not pipes: read after the helper ended, whoever else still holds them.
    let (mut stdout, mut stderr) = (tempfile::tempfile().unwrap(), tempfile::tempfile().unwrap());
    let helper = owned.spawn_in_own_session(command.stdin(Stdio::null()).stdout(stdout.try_clone().unwrap()).stderr(stderr.try_clone().unwrap()));
    let code = poll(Duration::from_secs(120), || ended(helper));
    let read = |file: &mut std::fs::File| {
        let mut bytes = Vec::new();
        file.rewind().unwrap();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    };
    let (stdout, stderr) = (read(&mut stdout), read(&mut stderr));
    let Some(code) = code else {
        panic!("the helper did not return: stdout {:?}, stderr {:?}", String::from_utf8_lossy(&stdout), String::from_utf8_lossy(&stderr));
    };
    Ran { code, stdout, stderr }
}

/// No template under `templates` (a build left behind is not one; nor is a root never made),
/// every key's lock free, and no data directory.
fn assert_nothing_published(templates: &Path, data: &Path) {
    let mut published = Vec::new();
    let entries = match std::fs::read_dir(templates) {
        Ok(entries) => Some(entries),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("{}: {e}", templates.display()),
    };
    for entry in entries.into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".lock") {
            assert!(stack::state::FileLock::try_acquire(&entry.path()).unwrap().is_some(), "{name} is still held");
        } else if !name.starts_with(".build-") {
            published.push(name);
        }
    }
    assert!(published.is_empty(), "nothing published: {published:?}");
    assert!(!data.exists(), "the data directory is not touched");
}

/// The warm helper (what `stack install` runs, see `session::warm_templates`) cancelled while
/// its `initdb` runs, through the capture install runs it with, as an MCP cancel ends it: the
/// helper and its `initdb` (in a group of its own) are killed and no template is published.
/// Needs no real Postgres: a fake install whose `initdb` never ends by itself.
#[test]
fn a_cancelled_warm_kills_its_initdb_and_publishes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let owned = Owned::new(tmp.path());
    let (bin, pid_file) = hanging_install(&owned, tmp.path());
    let (templates, data) = (tmp.path().join("templates"), tmp.path().join("data"));
    let cancel = stack::process::Cancel::new();
    let (spawned, helper) = std::sync::mpsc::channel();
    let canceller = {
        let (cancel, pid_file) = (cancel.clone(), pid_file.clone());
        // The install is fresh: the warm waits out its settle window, then runs initdb. What
        // the capture added to the warm's session is noted while the warm still runs.
        std::thread::spawn(move || {
            let helper = helper.recv().unwrap();
            let initdb = wait_for_pid(&pid_file);
            let found = capture_helpers(helper, &[initdb]);
            std::thread::sleep(Duration::from_millis(100));
            cancel.cancel();
            found
        })
    };
    let ran = {
        let _cancel = stack::process::cancellation_scope(Some(cancel));
        let _spawned = stack::process::on_next_spawn(Box::new(move |pid| spawned.send(pid as i32).unwrap()));
        stack::process::capture_swept(warm_command(&owned, &bin, &data, &templates).arg(warm_arg(60_000, std::process::id())), Duration::from_secs(65), 4096).unwrap()
    };
    let found = canceller.join().unwrap();
    assert_eq!(found.len(), CAPTURE_HELPERS, "the capture's own processes in the warm's session: {found:?}");
    // Cut short, and not by its own budget (which ends it with exit 1): by the cancel.
    assert!(ran.timed_out, "cancelled: {:?} {:?}", ran.exit_code, ran.stderr);
    assert_ends(wait_for_pid(&pid_file), "initdb");
    owned.assert_all_ended();
    assert_gone(&found, "Stack's in-session helper of the capture");
    assert_nothing_published(&templates, &data);
}

/// The helper keeps its own budget: with nothing to stop it from outside, it stops when the
/// budget runs out, says so, publishes nothing and leaves no process behind. Where the budget
/// runs out is the scheduler's: usually inside `initdb`, which never ends (the fake install is
/// left to settle first, so the settle wait is not what uses it up), but lawfully also before
/// `initdb` starts or records its pid. Every such end is accepted; one that reached `initdb`
/// must also pass on what it wrote until then (for install's warning) and have reaped it.
/// That a running `initdb` is killed is tested without a race by
/// [`a_cancelled_warm_kills_its_initdb_and_publishes_nothing`], which waits for it first.
#[test]
fn a_warm_stops_itself_when_its_budget_runs_out() {
    let tmp = tempfile::tempdir().unwrap();
    let owned = Owned::new(tmp.path());
    let (bin, pid_file) = hanging_install(&owned, tmp.path());
    let (templates, data) = (tmp.path().join("templates"), tmp.path().join("data"));
    // Past the 2-second settle window of the install just made (whole seconds on some
    // filesystems), so the warm does not wait it out from its budget.
    std::thread::sleep(Duration::from_millis(3_100));
    let out = run_in_own_session(&owned, warm_command(&owned, &bin, &data, &templates).arg(warm_arg(5_000, std::process::id())));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.code, Some(1), "{stderr}");
    assert!(stderr.contains("stack: stopped before the template was published"), "{stderr}");
    assert!(out.stdout.is_empty(), "no outcome is reported: {:?}", String::from_utf8_lossy(&out.stdout));
    match std::fs::read_to_string(&pid_file).ok().and_then(|t| t.trim().parse::<i32>().ok()) {
        Some(initdb) => {
            assert!(stderr.contains("initdb: waiting"), "what initdb said until it was stopped is passed on: {stderr}");
            assert_ends(initdb, "initdb");
        }
        None => eprintln!("the budget ran out before initdb recorded its pid: {stderr}"),
    }
    owned.assert_all_ended();
    assert_nothing_published(&templates, &data);
}

/// A fake `postgres` in `bin` whose version probe records its pid in the returned file, writes
/// `says`, and never ends by itself (it waits on `owned`'s lifeline).
fn stalling_probe(owned: &Owned, bin: &Path, at: &Path, says: &str) -> PathBuf {
    let pid_file = at.join("probe.pid");
    let _ = std::fs::remove_file(&pid_file);
    std::fs::write(bin.join("postgres"), format!("#!/bin/bash\n{}\necho '{says}'\n{}\n", record_pid(&pid_file, "$$"), owned.wait_for_lifeline())).unwrap();
    pid_file
}

/// A version probe that outlasts the budget is killed by it, and the warm stops there: it says
/// so and goes no further (no template root, no `initdb`), whether the probe said nothing or
/// had already written the version it was asked for. A budget that ran out before the probe
/// recorded its pid ends the same way.
#[test]
fn a_warm_whose_version_probe_outlasts_its_budget_stops_before_any_build() {
    for says in ["", "postgres (PostgreSQL) 17.2"] {
        let tmp = tempfile::tempdir().unwrap();
        let owned = Owned::new(tmp.path());
        let (bin, initdb_pid) = hanging_install(&owned, tmp.path());
        let probe_pid = stalling_probe(&owned, &bin, tmp.path(), says);
        let (templates, data) = (tmp.path().join("templates"), tmp.path().join("data"));
        let out = run_in_own_session(&owned, warm_command(&owned, &bin, &data, &templates).arg(warm_arg(3_000, std::process::id())));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.code, Some(1), "{says:?}: {stderr}");
        assert!(stderr.contains("stack: stopped before the template was published"), "{says:?}: {stderr}");
        assert!(out.stdout.is_empty(), "{says:?}: no outcome is reported: {:?}", String::from_utf8_lossy(&out.stdout));
        match std::fs::read_to_string(&probe_pid).ok().and_then(|t| t.trim().parse::<i32>().ok()) {
            Some(probe) => assert_ends(probe, "the version probe"),
            None => eprintln!("{says:?}: the budget ran out before the probe recorded its pid: {stderr}"),
        }
        owned.assert_all_ended();
        assert!(!initdb_pid.exists(), "{says:?}: initdb is not run");
        assert!(!templates.exists(), "{says:?}: the template root is not made");
        assert_nothing_published(&templates, &data);
    }
}

/// A warm whose parent dies (`stack install` killed) stops as a cancelled one does: it kills
/// its `initdb`, exits, releases the template's lock and publishes nothing, however much of its
/// budget is left.
#[test]
fn a_warm_whose_parent_dies_stops_and_publishes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let owned = Owned::new(tmp.path());
    let (bin, pid_file) = hanging_install(&owned, tmp.path());
    let (templates, data) = (tmp.path().join("templates"), tmp.path().join("data"));
    let helper_pid = tmp.path().join("helper.pid");
    let warm = warm_command(&owned, &bin, &data, &templates);
    let argv: Vec<String> = std::iter::once(warm.get_program()).chain(warm.get_args()).map(|a| a.to_string_lossy().into_owned()).collect();
    // A parent that starts the helper, naming itself as its parent, and waits for it, as
    // install does (in a session of its own, so that what the helper starts is owned).
    let mut parent = Command::new("/bin/sh");
    parent
        .arg("-c")
        .arg(format!("\"$@\" \"warm=60000,$$\" & {}; wait", record_pid(&helper_pid, "$!")))
        .arg("sh")
        .args(&argv)
        .current_dir(tmp.path().join("cwd"))
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let parent = owned.spawn_in_own_session(&mut parent);
    let initdb = wait_for_pid(&pid_file);
    let helper = wait_for_pid(&helper_pid);
    owned.kill(parent);
    assert!(poll(Duration::from_secs(5), || ended(parent)).is_some(), "the parent {parent} was killed");
    assert_ends(helper, "the helper");
    assert_ends(initdb, "initdb");
    owned.assert_all_ended();
    assert_nothing_published(&templates, &data);
}

/// A warm whose install died before it started (another process adopted it, so its parent is
/// not the one it was told) builds nothing: it exits before even asking for the version.
#[test]
fn a_warm_started_after_its_install_died_builds_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let owned = Owned::new(tmp.path());
    let (bin, pid_file) = hanging_install(&owned, tmp.path());
    let (templates, data) = (tmp.path().join("templates"), tmp.path().join("data"));
    // Never this test's pid: as if the install that named itself had died and this process
    // adopted the helper.
    let out = run_in_own_session(&owned, warm_command(&owned, &bin, &data, &templates).arg(warm_arg(60_000, 99_999_999)));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.code, Some(1), "{stderr}");
    assert!(stderr.contains("the install that started this warm (pid 99999999) has ended; nothing was built"), "{stderr}");
    assert!(!tmp.path().join("probed").exists() && !pid_file.exists(), "no version probe, no initdb");
    owned.assert_all_ended();
    assert!(!templates.exists() && !data.exists());
}

/// The warm killed directly (not its install), while its `initdb` runs in a group of its own:
/// the capture install runs it with sweeps its session, so `initdb` does not outlive it, the
/// lock is free and nothing is published.
///
/// The kill comes from inside the helper's session, so nothing is signalled by a number that
/// could name another process: once `initdb` runs, it starts [`helper_killer`], which joins the
/// group of the session's leader (the helper, `initdb`'s parent) and kills that group, its own.
#[test]
fn a_warm_killed_directly_leaves_no_initdb_running() {
    let tmp = tempfile::tempdir().unwrap();
    let owned = Owned::new(tmp.path());
    let (bin, pid_file) = hanging_install(&owned, tmp.path());
    let killer_log = tmp.path().join("killer.log");
    let killer = format!(
        "HELPER_KILLER_LEADER=$PPID '{}' --exact helper_killer --ignored --nocapture --test-threads 1 -q >/dev/null 2>>'{}'",
        std::env::current_exe().unwrap().display(),
        killer_log.display()
    );
    // The killer runs once the test says so (at most a minute on): after it noted what the
    // capture added to the warm's session.
    let go = tmp.path().join("go");
    let wait_for_go = format!("i=0; while [ ! -e '{}' ] && [ $i -lt 1200 ]; do /bin/sleep 0.05; i=$((i+1)); done", go.display());
    let script = format!("#!/bin/bash\necho 'initdb: waiting' >&2\n{}\n{wait_for_go}\n{killer}\n{}\n", record_pid(&pid_file, "$$"), owned.wait_for_lifeline());
    std::fs::write(bin.join("initdb"), script).unwrap();
    let (templates, data) = (tmp.path().join("templates"), tmp.path().join("data"));
    let mut command = warm_command(&owned, &bin, &data, &templates);
    command.arg(warm_arg(60_000, std::process::id()));
    let (spawned, helper) = std::sync::mpsc::channel();
    let runner = std::thread::spawn(move || {
        let _spawned = stack::process::on_next_spawn(Box::new(move |pid| spawned.send(pid as i32).unwrap()));
        stack::process::capture_swept(&mut command, Duration::from_secs(65), 4096).unwrap()
    });
    let helper = helper.recv().unwrap();
    let initdb = wait_for_pid(&pid_file);
    let found = capture_helpers(helper, &[initdb]);
    std::fs::write(&go, "").unwrap();
    let ran = runner.join().unwrap();
    assert_eq!(found.len(), CAPTURE_HELPERS, "the capture's own processes in the warm's session: {found:?}");
    let killer = std::fs::read_to_string(&killer_log).unwrap_or_default();
    assert_eq!(ran.signal, Some(libc::SIGKILL), "the helper was not killed: {:?}; the killer said {killer:?}", ran.stderr);
    assert_ends(initdb, "initdb");
    owned.assert_all_ended();
    assert_gone(&found, "Stack's in-session helper of the capture");
    assert_nothing_published(&templates, &data);
}

/// Not a test: what the `initdb` of [`a_warm_killed_directly_leaves_no_initdb_running`] runs, in
/// the session the helper leads (its id the helper's pid, `HELPER_KILLER_LEADER`). It joins the
/// group the helper leads, checks it is in that group of that session (XNU's `setpgid` can
/// join a group of another session whose number was reused), and kills the group it is in:
/// the kernel resolves that from this process itself, so the signal reaches the helper's group
/// or nothing. What kept it from that is written to its stderr.
#[test]
#[ignore = "a helper process of a_warm_killed_directly_leaves_no_initdb_running"]
fn helper_killer() {
    let Some(leader) = std::env::var_os("HELPER_KILLER_LEADER") else { return };
    let leader: libc::pid_t = leader.to_str().and_then(|l| l.parse().ok()).unwrap_or(0);
    // SAFETY: getsid, setpgid, getpgrp and kill(0) read or change only this process's own
    // session and group, and signal only the group it is in.
    let why = unsafe {
        let session = libc::getsid(0);
        if leader <= 1 || session != leader {
            format!("not in the session {leader} leads, but in {session}")
        } else if libc::setpgid(0, leader) != 0 {
            format!("cannot join the group {leader} leads: {}", std::io::Error::last_os_error())
        } else if libc::getpgrp() != leader || libc::getsid(0) != leader {
            format!("joined group {} of session {}, not the helper's", libc::getpgrp(), libc::getsid(0))
        } else {
            libc::kill(0, libc::SIGKILL);
            format!("kill(0) returned: {}", std::io::Error::last_os_error())
        }
    };
    eprintln!("helper_killer: {why}");
    std::process::exit(1);
}
