//! Test `stack __preset postgres` with the newest release of each of PostgreSQL 17 and 18
//! under `STACK_TEST_RELEASES` (see `support/releases.rs`). If neither is present the real
//! server test skips unless `STACK_REQUIRE_PGTEMPLATE` is set. A new data directory is
//! cloned from a template. If the template directory is unusable, `initdb` initialises the
//! cluster instead. Both paths must log the reason.
//!
//! The server and initdb must both report the selected release. With `STACK_REQUIRE_PGTEMPLATE`
//! set, each selected release must also have a matching `psql` before any cluster starts.
//! Otherwise the test reports a missing or mismatched client and skips only the SQL checks.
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
//! Each `stack __preset` runs as Stack's supervisor starts it: told to run the preset's programs
//! from the release's own `bin` and nowhere else (`bin=<dir>`); a fresh data directory records its
//! version in `.stack-daemon-version`.
//!
//! Each clone must be its own cluster: a system identifier unlike the template's and the other
//! clone's, which the running server reports, and data written in one never seen in another.
//!
//! The warm-process tests use synthetic programs written in Perl with its core POSIX module.

use std::fs::{self, File};
use std::io::{self, Read};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "support/child.rs"]
mod child;
#[path = "support/postmaster.rs"]
mod postmaster;
use postmaster::psql;
#[path = "support/releases.rs"]
mod releases;

/// Pin the supported majors independently. Deriving them from the code being
/// tested would let a mislabeled layout silently remove its own coverage.
fn pg_bins(root: &Path) -> Vec<(String, PathBuf)> {
    let mut by_major = std::collections::BTreeMap::new();
    for (parts, version, dir) in releases::releases(root, "postgres", &["initdb", "postgres"]) {
        let [major @ (17 | 18), minor] = parts.as_slice() else { continue };
        if version == format!("{major}.{minor}") {
            by_major.insert(*major, (version, dir.join("bin")));
        }
    }
    by_major.into_values().collect()
}

/// Accept the program's PostgreSQL banner and an optional packaging suffix,
/// for example "postgres (PostgreSQL) 17.12 (Debian 17.12-1.pgdg13+1)".
fn reports(text: &str, program: &str, version: &str) -> bool {
    let text = text.trim_end();
    let expected = format!("{program} (PostgreSQL) {version}");
    text == expected || text.strip_prefix(&expected).is_some_and(|suffix| {
        suffix.starts_with(" (") && suffix.ends_with(')') && !suffix.contains(['\n', '\r'])
    })
}

fn check_version(bin: &Path, program: &str, version: &str) -> Result<(), String> {
    let path = bin.join(program);
    let meta = fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err(format!("{} is not an executable file", path.display()));
    }
    let mut command = Command::new(&path);
    command.arg("--version").env_clear().env("LC_ALL", "C");
    let out = child::output(&mut command, None, Duration::from_secs(10)).map_err(|e| format!("{} --version: {e}", path.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !reports(&text, program, version) {
        return Err(format!("{} --version reported {:?} ({}), expected {program} (PostgreSQL) {version}", path.display(), text.trim(), out.status));
    }
    Ok(())
}

#[derive(Debug)]
struct Release {
    version: String,
    bin: PathBuf,
    psql_error: Option<String>,
}

/// Check the whole selection before starting the first cluster. A mispackaged
/// server or initdb cannot exercise the release named by its directory.
fn checked_releases(root: Option<&Path>, required: bool) -> Result<Vec<Release>, String> {
    let bins = root.map(pg_bins).unwrap_or_default();
    if required && bins.is_empty() {
        return Err(format!("STACK_REQUIRE_PGTEMPLATE is set, but no PostgreSQL 17 or 18 release was found under STACK_TEST_RELEASES ({root:?})"));
    }
    let mut checked = Vec::new();
    for (version, bin) in bins {
        check_version(&bin, "postgres", &version)?;
        check_version(&bin, "initdb", &version)?;
        let psql_error = check_version(&bin, "psql", &version).err();
        if required {
            if let Some(why) = &psql_error {
                return Err(format!("STACK_REQUIRE_PGTEMPLATE is set, but Postgres {version} lacks a matching psql: {why}"));
            }
        }
        checked.push(Release { version, bin, psql_error });
    }
    Ok(checked)
}

#[test]
fn only_the_newest_supported_releases_with_matching_programs_are_selected() {
    let dir = tempfile::tempdir().unwrap();
    let root = Some(dir.path());
    let program = |version: &str, name: &str, banner: &str| {
        let bin = dir.path().join("postgres").join(version).join("bin");
        fs::create_dir_all(&bin).unwrap();
        let path = bin.join(name);
        // Fail if a preflight probe does anything except ask for the version.
        fs::write(&path, format!("#!/bin/sh\necho \"$*\" >> \"$0.calls\"\n[ \"$*\" = --version ] || exit 1\necho '{banner}'\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    for version in ["14.1", "19.0", "17.12.1", "018.1"] {
        for name in ["postgres", "initdb"] {
            program(version, name, "unverified");
        }
    }
    assert!(checked_releases(root, false).unwrap().is_empty());
    assert!(checked_releases(root, true).unwrap_err().contains("17 or 18"));
    for version in ["17.2", "17.12", "18.7"] {
        for name in ["postgres", "initdb", "psql"] {
            program(version, name, &format!("{name} (PostgreSQL) {version} (test build)"));
        }
    }
    let found = checked_releases(root, true).unwrap();
    assert_eq!(found.iter().map(|r| r.version.as_str()).collect::<Vec<_>>(), ["17.12", "18.7"]);
    for release in &found {
        assert!(release.psql_error.is_none());
        for name in ["postgres", "initdb", "psql"] {
            assert_eq!(fs::read_to_string(release.bin.join(format!("{name}.calls"))).unwrap(), "--version\n");
        }
    }
    for version in ["14.1", "19.0", "17.12.1", "018.1", "17.2"] {
        assert!(!dir.path().join("postgres").join(version).join("bin/postgres.calls").exists(), "probed {version}");
    }
    program("18.7", "psql", "unrelated version 18.7");
    assert!(checked_releases(root, false).unwrap()[1].psql_error.is_some());
    assert!(checked_releases(root, true).unwrap_err().contains("matching psql"));
    fs::remove_file(found[1].bin.join("psql")).unwrap();
    assert!(checked_releases(root, false).unwrap()[1].psql_error.is_some());
    assert!(checked_releases(root, true).unwrap_err().contains("matching psql"));
    program("17.12", "initdb", "initdb (PostgreSQL) 17.2");
    assert!(checked_releases(root, false).unwrap_err().contains("initdb"));
    program("17.12", "postgres", "postgres (PostgreSQL) 17.12beta1");
    assert!(checked_releases(root, false).unwrap_err().contains("postgres --version"));
}

#[test]
fn readiness_requires_the_live_postmasters_pid_port_and_ready_status() {
    let prefix = "42\n/data\n1700000000\n5432\n\n127.0.0.1\n123 456\n";
    for state in ["", "starting", "standby ", "stopping", "ready soon"] {
        assert!(!postmaster::ready(&format!("{prefix}{state}\n"), 42, 5432));
    }
    let ready = format!("{prefix}ready   \n");
    assert!(!postmaster::ready(&ready, 41, 5432));
    assert!(!postmaster::ready(&ready, 42, 5433));
    assert!(postmaster::ready(&ready, 42, 5432));
}

/// What Stack's supervisor appends to a preset's arguments for a release whose programs are in
/// `bin` (`stack::supervisor::preset_argv`).
fn runtime_args(bin: &Path) -> Vec<String> {
    vec![format!("{}{}", stack::supervisor::BIN_ARG, bin.display())]
}

/// The file a fresh data directory records its version in.
fn marker_file() -> &'static str {
    ".stack-daemon-version"
}

fn stack_bin() -> PathBuf {
    std::env::var_os("STACK_TEST_BINARY").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_stack")))
}

/// Run the preset until Postgres accepts queries, call `ready` with its port, stop it with `SIGINT` (it is
/// the postmaster after its `exec`), and return what it logged.
fn run_preset(bin: &Path, version: &str, data: &Path, templates: &Path, log: &Path, ready: impl FnOnce(u16)) -> String {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut command = Command::new(stack_bin());
    command
        .args(["__preset", "postgres", data.to_str().unwrap(), &port.to_string(), version, &format!("templates={}", templates.display())])
        .args(runtime_args(bin))
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("LC_ALL", "C.UTF-8")
        .env("HOME", std::env::var_os("HOME").unwrap_or_default());
    let server = postmaster::Server::launch(&mut command, data, port, log);
    ready(port);
    server.stop();
    fs::read_to_string(log).unwrap()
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
    let root = releases::root_here();
    let bins = checked_releases(root.as_deref(), required).unwrap_or_else(|why| panic!("{why}"));
    if bins.is_empty() {
        eprintln!("skipping: no PostgreSQL 17 or 18 release under STACK_TEST_RELEASES ({root:?})");
    }
    for Release { version, bin, psql_error } in bins {
        let has_psql = psql_error.is_none();
        let tmp = tempfile::tempdir_in(&base).unwrap();
        let templates = tmp.path().join("templates");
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
        if let Some(why) = psql_error {
            eprintln!("{version}: {why}. The running servers' identifiers and data were not queried");
        } else {
            assert_eq!(first_id, Some(id_a.to_string()), "{version}: the server on a reports another identifier");
            assert_eq!(second_id, Some(id_b.to_string()), "{version}: the server on b reports another identifier");
            assert_eq!(seen_in_b.as_deref(), Some("0"), "{version}: what a wrote is in b, cloned from the template after it");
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
            assert_eq!(std::fs::read_to_string(tmp.path().join(d).join("postgres").join(marker_file())).unwrap(), format!("postgres:{}", version.split('.').next().unwrap()));
        }
    }
}

/// The budget in tests that stop a warm from outside must outlast the entire test,
/// including the wait for initdb. Otherwise its own timeout could pass the test.
const WARM_BUDGET: Duration = Duration::from_secs(300);
const START_LIMIT: Duration = Duration::from_secs(90);
const STOP_LIMIT: Duration = Duration::from_secs(10);

/// Private, unlinked pipe with both ends opened close-on-exec. Even a concurrent
/// spawn in another test cannot inherit an end across exec. Open the reader
/// nonblocking first so opening the two ends never waits for another process.
fn pipe(path: &Path) -> (File, File) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: name is NUL-terminated and inside the test's private directory.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "mkfifo: {}", io::Error::last_os_error());
    let read = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path).unwrap();
    let write = File::options().write(true).custom_flags(libc::O_NONBLOCK).open(path).unwrap();
    fs::remove_file(path).unwrap();
    (read, write)
}

/// Every warm and its descendants inherit the event writer and gate reader.
/// Events tell us when the programs are running. EOF proves the last holder
/// exited, regardless of its session or working directory. The gate stays shut
/// through that assertion. On failure, dropping our writer releases even a
/// fixture that left the session before the test could stop it.
struct Gate {
    events: File,
    _release: File,
}

impl Gate {
    fn attach(dir: &Path, command: &mut Command) -> Self {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let (events, report) = pipe(&dir.join("events"));
        let (wait, release) = pipe(&dir.join("gate"));
        command.env("EVENT_FD", report.as_raw_fd().to_string()).env("GATE_FD", wait.as_raw_fd().to_string());
        // SAFETY: fcntl is async-signal-safe. The command owns both ends until
        // dropped after spawn. Only this child makes the two descriptors inheritable.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(wait.as_raw_fd(), libc::F_SETFL, 0) < 0
                    || libc::fcntl(wait.as_raw_fd(), libc::F_SETFD, 0) < 0
                    || libc::fcntl(report.as_raw_fd(), libc::F_SETFD, 0) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Self { events, _release: release }
    }

    /// One event, or EOF. While the spawn hook is running the command still
    /// holds its own writer, so check for an early exit independently.
    fn next(events: &File, until: Instant, leader: Option<u32>) -> io::Result<Option<u8>> {
        child::poll(until, || {
            let mut byte = [0];
            match (&*events).read(&mut byte) {
                Ok(0) => Some(Ok(None)),
                Ok(_) => Some(Ok(Some(byte[0]))),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => match leader.map(child::exited) {
                    Some(Ok(true)) => Some(Err(io::Error::other("warm leader exited before initdb started"))),
                    Some(Err(e)) => Some(Err(e)),
                    _ => None,
                },
                Err(e) => Some(Err(e)),
            }
        })
        .unwrap_or_else(|| Err(io::Error::new(io::ErrorKind::TimedOut, "a fixture still holds the event pipe")))
    }

    fn wait_for_initdb(events: &File, leader: u32) -> io::Result<()> {
        let until = Instant::now() + START_LIMIT;
        for expected in b"pi" {
            let event = Self::next(events, until, Some(leader))?;
            if event != Some(*expected) {
                return Err(io::Error::other(format!("expected {}, got {event:?}", *expected as char)));
            }
        }
        Ok(())
    }

    /// Wait for EOF before the test releases any fixture or kills a group.
    fn ended(&self) -> Vec<u8> {
        let until = Instant::now() + STOP_LIMIT;
        let mut seen = Vec::new();
        while let Some(event) = Self::next(&self.events, until, None).expect("a warm descendant survived") {
            seen.push(event);
            assert!(seen.len() <= 2, "unexpected warm events: {seen:?}");
        }
        seen
    }
}

/// Use raw descriptors in the stand-ins. A shell reading a script can replace
/// an inherited descriptor with the script, even fd 63 with a low open-file limit.
const STAND_IN: &str = r#"#!/usr/bin/perl
use POSIX ();
my $probe = $0 =~ /postgres$/;
my $stall = exists $ENV{STALL_PROBE};
if ($probe) {
    my $version = $stall ? $ENV{STALL_PROBE} : "postgres (PostgreSQL) 17.2";
    syswrite STDOUT, "$version\n" or die "version: $!";
} else {
    syswrite STDERR, "initdb: waiting\n" or die "initdb: $!";
}
getpgrp(0) == $$ or die "fixture does not lead its own group";
POSIX::write($ENV{EVENT_FD}, $probe ? "p" : "i", 1) == 1 or die "report: $!";
exit 0 if $probe && !$stall;
my $byte;
defined POSIX::read($ENV{GATE_FD}, $byte, 1) or die "gate: $!";
exit 79;
"#;

struct Warm {
    dir: tempfile::TempDir,
    bin: PathBuf,
    data: PathBuf,
    templates: PathBuf,
}

impl Warm {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let install = root.join("install");
        let bin = install.join("bin");
        for relative in ["bin", "lib", "share/extension", "share/timezonesets"] {
            fs::create_dir_all(install.join(relative)).unwrap();
        }
        for name in ["initdb", "postgres"] {
            fs::write(bin.join(name), STAND_IN).unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(install.join("lib/plpgsql.so"), "module").unwrap();
        fs::write(install.join("share/postgres.bki"), "bki").unwrap();
        fs::write(install.join("share/extension/plpgsql.control"), "control").unwrap();
        Self { dir, bin, data: root.join("data"), templates: root.join("templates") }
    }

    /// The command install runs, without its final warm argument.
    fn command(&self) -> Command {
        let mut command = Command::new(stack_bin());
        command
            .args(["__preset", "postgres"])
            .arg(&self.data)
            .args(["5432", "-"])
            .arg(format!("templates={}", self.templates.display()))
            .args(runtime_args(&self.bin))
            .current_dir(self.dir.path())
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .stdin(Stdio::null());
        command
    }

    /// Run without install's external sweep. Observe EOF before cleaning up the
    /// group, so even a survivor in the leader's group still fails the test.
    fn run(&self, budget: Duration, parent: u32, stall: Option<&str>) -> (std::process::Output, Vec<u8>) {
        let mut command = self.command();
        command.arg(format!("warm={},{parent}", budget.as_millis()));
        if let Some(says) = stall {
            command.env("STALL_PROBE", says);
        }
        let gate = Gate::attach(self.dir.path(), &mut command);
        let (out, err) = (self.dir.path().join("out"), self.dir.path().join("err"));
        let helper = child::Group::spawn(command.stdout(File::create(&out).unwrap()).stderr(File::create(&err).unwrap())).unwrap();
        drop(command);
        let until = Instant::now() + Duration::from_secs(120);
        child::poll(until, || helper.exited().unwrap().then_some(()))
            .unwrap_or_else(|| panic!("warm did not exit: {}", fs::read_to_string(&err).unwrap_or_default()));
        let events = gate.ended();
        let status = helper.wait_until(until).unwrap();
        let output = std::process::Output { status, stdout: fs::read(out).unwrap(), stderr: fs::read(err).unwrap() };
        (output, events)
    }

    /// The install's actual capture. The spawn hook runs synchronously with
    /// the direct child owned and unreaped, before capture starts waiting.
    /// Never panic inside the hook: let capture finish its sweep first.
    fn interrupt(&self, how: Interrupt) -> stack::process::Captured {
        const CAPTURE_LIMIT: Duration = Duration::from_secs(60);
        let mut command = self.command();
        command.arg(format!("warm={},{}", WARM_BUDGET.as_millis(), std::process::id()));
        let gate = Gate::attach(self.dir.path(), &mut command);
        let events = gate.events.try_clone().unwrap();
        let cancel = stack::process::Cancel::new();
        let _scope = stack::process::cancellation_scope(Some(cancel.clone()));
        let (send, receive) = std::sync::mpsc::channel();
        let started = Instant::now();
        let _hook = stack::process::on_next_spawn(Box::new(move |leader| {
            let result = Gate::wait_for_initdb(&events, leader).and_then(|()| {
                // The macOS session helper deliberately closes all inherited
                // descriptors. Remember its identity while the leader pins the session.
                let mut helpers = Vec::new();
                if cfg!(target_os = "macos") {
                    let until = Instant::now() + STOP_LIMIT;
                    let scan = stack::procinfo::in_session_before(leader, Some(until)).map_err(io::Error::other)?;
                    helpers.extend(scan.members.into_iter().filter(|p| p.pid != leader && p.parent != leader));
                }
                if child::exited(leader)? {
                    return Err(io::Error::other("the warm exited before the interruption"));
                }
                let interrupted = Instant::now();
                match how {
                    Interrupt::Cancel => cancel.cancel(),
                    Interrupt::Kill => {
                        // SAFETY: capture cannot reap its direct child until this hook returns.
                        if unsafe { libc::kill(leader as libc::pid_t, libc::SIGKILL) } < 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                }
                Ok((helpers, interrupted))
            });
            if result.is_err() {
                cancel.cancel();
            }
            let _ = send.send(result);
        }));
        let ran = stack::process::capture_swept(&mut command, CAPTURE_LIMIT, 4096).unwrap();
        let returned = Instant::now();
        drop(command);
        let (helpers, interrupted) = receive.try_recv().unwrap().unwrap_or_else(|e| panic!("initdb: {e}: {}", ran.stderr));
        // Both cancellation and capture's own timeout set timed_out. The latter
        // starts only after the spawn hook has returned.
        assert!(returned.duration_since(interrupted) < CAPTURE_LIMIT, "capture's own timeout could have stopped the warm");
        assert_eq!(helpers.len(), usize::from(cfg!(target_os = "macos")), "{helpers:?}");
        assert!(gate.ended().is_empty(), "unexpected program after initdb");
        for helper in helpers {
            use stack::procinfo::{liveness, process, Liveness};
            child::poll(Instant::now() + STOP_LIMIT, || {
                let gone = matches!(liveness(helper.pid), Liveness::Gone) || process(helper.pid).is_some_and(|p| !helper.same(&p));
                gone.then_some(())
            })
            .unwrap_or_else(|| panic!("capture's session helper survived: {helper:?}"));
        }
        assert!(started.elapsed() < WARM_BUDGET, "the helper's own budget could have stopped it");
        assert!(ran.reap_error.is_none(), "{:?}", ran.reap_error);
        ran
    }

    /// No published template, all locks free, no data directory. A builder
    /// killed in flight may have left a private build directory behind.
    fn assert_nothing_published(&self) {
        assert!(!self.data.try_exists().unwrap(), "the data directory is not touched");
        let entries = match fs::read_dir(&self.templates) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => panic!("{}: {e}", self.templates.display()),
        };
        for entry in entries {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".lock") {
                assert!(stack::state::FileLock::try_acquire(&entry.path()).unwrap().is_some(), "{name} is still held");
            } else {
                assert!(name.starts_with(".build-"), "published: {name}");
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Interrupt {
    Cancel,
    Kill,
}

/// An unrelated process in the same cwd must never hold up the EOF check.
/// The gated fixture in another session and cwd must hold it up until it exits.
#[test]
fn the_gate_tracks_only_the_fixture_across_a_session_and_directory_change() {
    let warm = Warm::new();
    let mut command = Command::new("/bin/sh");
    // Only the descendant keeps the pipe ends. Have it leave the original
    // session and cwd, then use the fd bash reserves for its script at this
    // limit. Do it after exec, away from the test runner's own descriptors.
    let launch = r#"
        ulimit -n 64 && exec /usr/bin/perl -MPOSIX -e '
            my $pid = fork() // die "fork: $!";
            if ($pid) {
                POSIX::close($ENV{EVENT_FD});
                POSIX::close($ENV{GATE_FD});
                waitpid($pid, 0) == $pid or die "waitpid: $!";
                exit($? >> 8);
            }
            POSIX::setsid() == $$ or die "setsid: $!";
            chdir "/" or die "chdir: $!";
            my $name = $ENV{GATE_FD} == 63 ? "GATE_FD" : "EVENT_FD";
            POSIX::dup2($ENV{$name}, 63) == 63 or die "dup2: $!";
            POSIX::close($ENV{$name}) if $ENV{$name} != 63;
            $ENV{$name} = 63;
            exec { $ARGV[0] } @ARGV or die "exec: $!";
        ' "$@"
    "#;
    command.args(["-c", launch, "sh"]).arg(warm.bin.join("initdb")).current_dir(warm.dir.path()).stderr(Stdio::null());
    let gate = Gate::attach(warm.dir.path(), &mut command);
    let mut unrelated = child::Group::spawn(Command::new("cat").current_dir(warm.dir.path()).stdin(Stdio::piped())).unwrap();
    let fixture = child::Group::spawn(&mut command).unwrap();
    drop(command);
    // Require a real event from inside the script, not just a successful spawn.
    let event = Gate::next(&gate.events, Instant::now() + START_LIMIT, Some(fixture.id())).unwrap();
    assert_eq!(event, Some(b'i'));
    assert_eq!(Gate::next(&gate.events, Instant::now(), None).unwrap_err().kind(), io::ErrorKind::TimedOut);
    drop(gate._release);
    assert_eq!(fixture.wait_until(Instant::now() + STOP_LIMIT).unwrap().code(), Some(79));
    assert_eq!(Gate::next(&gate.events, Instant::now() + STOP_LIMIT, None).unwrap(), None);
    assert!(!unrelated.exited().unwrap());
    unrelated.close_stdin();
    assert!(unrelated.wait_until(Instant::now() + STOP_LIMIT).unwrap().success());
}

/// A version probe can leave a child holding its pipes, even after a successful
/// exit. Exercise both normal retirement and timeout with that child known live.
#[test]
fn a_probe_group_is_cleaned_up_before_its_leader_is_reaped() {
    let dir = tempfile::tempdir().unwrap();
    for early_exit in [true, false] {
        let mut command = Command::new("/usr/bin/perl");
        command.args([
            "-MPOSIX",
            "-e",
            r#"
            my $pid = fork() // die "fork: $!";
            if ($pid) {
                exit 0 if $ARGV[0];
            } else {
                POSIX::write($ENV{EVENT_FD}, "c", 1) == 1 or die "report: $!";
            }
            my $byte;
            defined POSIX::read($ENV{GATE_FD}, $byte, 1) or die "gate: $!";
        "#,
            if early_exit { "1" } else { "0" },
        ]);
        let gate = Gate::attach(dir.path(), &mut command);
        let probe = child::Group::spawn(&mut command).unwrap();
        let pid = probe.id();
        drop(command);
        assert_eq!(Gate::next(&gate.events, Instant::now() + START_LIMIT, None).unwrap(), Some(b'c'));
        if early_exit {
            assert!(probe.wait_until(Instant::now() + STOP_LIMIT).unwrap().success());
        } else {
            assert_eq!(probe.wait_until(Instant::now()).unwrap_err().kind(), io::ErrorKind::TimedOut);
        }
        assert!(gate.ended().is_empty());
        assert_eq!(child::exited(pid).unwrap_err().raw_os_error(), Some(libc::ECHILD));
    }
}

/// An MCP cancel through the same capture install uses must kill the helper
/// and the initdb already running in its own group.
#[test]
fn a_cancelled_warm_kills_its_initdb_and_publishes_nothing() {
    let warm = Warm::new();
    let ran = warm.interrupt(Interrupt::Cancel);
    assert!(ran.timed_out, "cancelled: {:?} {:?}", ran.exit_code, ran.stderr);
    warm.assert_nothing_published();
}

/// A warm with nothing stopping it from outside stops at its own deadline.
/// If initdb got as far as announcing itself, install must see its diagnostic.
#[test]
fn a_warm_stops_itself_when_its_budget_runs_out() {
    let warm = Warm::new();
    // Include a whole-second tick so the fresh install's settle window
    // does not consume the budget intended for initdb.
    std::thread::sleep(stack::pgtemplate::SETTLE + Duration::from_millis(1100));
    let (out, events) = warm.run(Duration::from_secs(5), std::process::id(), None);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("stack: stopped before the template was published"), "{stderr}");
    assert!(out.stdout.is_empty(), "no outcome is reported: {:?}", String::from_utf8_lossy(&out.stdout));
    assert!(b"pi".starts_with(&events), "unexpected programs: {events:?}");
    if events == b"pi" {
        assert!(stderr.contains("initdb: waiting"), "what initdb said until it was stopped is passed on: {stderr}");
    } else {
        eprintln!("the budget ran out before initdb announced itself: {stderr}");
    }
    warm.assert_nothing_published();
}

/// A probe outliving the budget is killed whether or not it already wrote a
/// valid version. Even a valid version cannot let the warm proceed to initdb.
#[test]
fn a_warm_whose_version_probe_outlasts_its_budget_stops_before_any_build() {
    for says in ["", "postgres (PostgreSQL) 17.2"] {
        let warm = Warm::new();
        let (out, events) = warm.run(Duration::from_secs(3), std::process::id(), Some(says));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{says:?}: {stderr}");
        assert!(stderr.contains("stack: stopped before the template was published"), "{says:?}: {stderr}");
        assert!(out.stdout.is_empty(), "{says:?}: no outcome is reported: {:?}", String::from_utf8_lossy(&out.stdout));
        assert!(b"p".starts_with(&events), "{says:?}: initdb must not run: {events:?}");
        if events.is_empty() {
            eprintln!("{says:?}: the budget ran out before the probe announced itself: {stderr}");
        }
        assert!(!warm.templates.exists(), "{says:?}: the template root is not made");
        warm.assert_nothing_published();
    }
}

/// Simulate install dying. Only its process is killed. Observe the helper and
/// initdb exiting before any group cleanup, well before the warm's own deadline.
#[test]
fn a_warm_whose_parent_dies_stops_and_publishes_nothing() {
    use std::os::unix::process::ExitStatusExt;
    let warm = Warm::new();
    let command = warm.command();
    let mut parent = Command::new("/bin/sh");
    parent
        .arg("-c")
        .arg(format!(r#""$@" "warm={},$$" & wait"#, WARM_BUDGET.as_millis()))
        .arg("sh")
        .arg(command.get_program())
        .args(command.get_args())
        .current_dir(warm.dir.path())
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", warm.bin.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    let gate = Gate::attach(warm.dir.path(), &mut parent);
    let started = Instant::now();
    let leader = child::Group::spawn(&mut parent).unwrap();
    drop(parent);
    Gate::wait_for_initdb(&gate.events, leader.id()).unwrap();
    leader.signal(libc::SIGKILL).unwrap();
    assert!(gate.ended().is_empty(), "unexpected program after initdb");
    assert_eq!(leader.wait_until(Instant::now() + STOP_LIMIT).unwrap().signal(), Some(libc::SIGKILL));
    assert!(started.elapsed() < WARM_BUDGET, "the helper's own budget could have stopped it");
    warm.assert_nothing_published();
}

/// A warm adopted before it started builds nothing and never asks for the version.
#[test]
fn a_warm_started_after_its_install_died_builds_nothing() {
    let warm = Warm::new();
    let (out, events) = warm.run(WARM_BUDGET, 99_999_999, None);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("the install that started this warm (pid 99999999) has ended; nothing was built"), "{stderr}");
    assert!(events.is_empty(), "no version probe, no initdb: {events:?}");
    assert!(!warm.templates.exists() && !warm.data.exists());
}

/// Killing only the helper must still cause install's capture to sweep initdb,
/// even though initdb is in a different group.
#[test]
fn a_warm_killed_directly_leaves_no_initdb_running() {
    let warm = Warm::new();
    let ran = warm.interrupt(Interrupt::Kill);
    assert_eq!(ran.signal, Some(libc::SIGKILL), "{:?}", ran.stderr);
    warm.assert_nothing_published();
}
