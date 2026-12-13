use super::*;
use crate::runtime::testutil::{ok, plain_http, serve, RedirectFixture};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::time::Instant;

thread_local! {
    /// How many paths [`manifest`] has queued on this thread.
    pub(super) static QUEUED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Where an install is, for a test's hook ([`Store::at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Point {
    /// The first look, without the lock, found nothing.
    ColdMiss,
    /// The entry's lock is held; the second look comes next.
    Locked,
    /// Everything below the stage's top directory is sealed, with its manifest and receipt; the
    /// rename comes next.
    Sealed,
    /// The entry is at its name, its top directory not sealed yet; the lock is held.
    Renamed,
    /// The entry is in place and sealed; the lock is still held.
    Published,
    /// A removal holds the entry's lock and has made its top directory writable; the rename to
    /// trash comes next.
    Removing,
    /// A lease holds its file shared and has touched it; the lookup comes next.
    Leased,
    /// A collection found an entry idle without locks; taking its lease and lock comes next.
    Scanned,
    /// A collection made an entry's lease file, which was not there; dating it the epoch,
    /// checking it and locking it come next.
    LeaseMade,
    /// A collection opened an entry's lease file; locking it comes next.
    Opened,
    /// A look found the entry sealed, without its lock; reading its receipt comes next.
    Looked,
    /// A verify passed the look; comparing the tree with the manifest comes next.
    Verifying,
    /// A removal renamed the entry to trash; deleting the trash comes next.
    Trashed,
}

pub(super) type Hook = Arc<dyn Fn(Point) + Send + Sync>;

/// A change to a request, named for the assertion that fails.
type Change = (&'static str, Box<dyn Fn(&mut Request)>);
/// A change to a lease target, named for the assertion that fails.
type TargetChange = (&'static str, Box<dyn Fn(&mut LeaseTarget)>);
/// A change to an installed entry, given its directory and receipt.
type EntryChange = Box<dyn Fn(&Path, &Receipt)>;

/// A tool archive: `pkg-1.0/{bin/tool, bin/alias -> tool, lib/data.txt, README}`.
fn tool_archive(tag: &str) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let mut add = |path: &str, mode: u32, body: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        builder.append_data(&mut header, path, body).unwrap();
    };
    add("pkg-1.0/bin/tool", 0o755, format!("#!/bin/sh\necho {tag}\n").as_bytes());
    add("pkg-1.0/lib/data.txt", 0o644, b"data");
    add("pkg-1.0/README", 0o644, b"readme");
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    builder.append_link(&mut header, "pkg-1.0/bin/alias", "tool").unwrap();
    builder.into_inner().unwrap().finish().unwrap()
}

fn artifact(url: String, body: &[u8]) -> Artifact {
    Artifact {
        url,
        sha256: crate::hash::sha256_hex(body),
        size: body.len() as u64,
        format: Format::TarGz,
        role: Role::Main,
        strip: 1,
        include: Vec::new(),
        name: None,
    }
}

/// A request as a stack.lock row would make it. (Not `request`: the error registry's source scan
/// reads a call of that name as one given an error code.)
fn lock_row(artifacts: Vec<Artifact>) -> Request {
    Request { tool: "demo".into(), version: "1.0.0".into(), platform: "macos-arm64".into(), bin: vec!["bin".into()], skills_dir: None, artifacts }
}

fn store(root: &Path) -> Store {
    Store::open(root.to_path_buf()).with_download_config(plain_http())
}

fn hooked(root: &Path, hook: Hook) -> Store {
    let mut store = store(root);
    store.hook = Some(hook);
    store
}

/// Everything under `dir`, relative, sorted (nothing if it is missing).
fn listing(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(rel) = pending.pop() {
        let Ok(entries) = fs::read_dir(dir.join(&rel)) else { continue };
        for entry in entries {
            let entry = entry.unwrap();
            let rel = rel.join(entry.file_name());
            out.push(rel.display().to_string());
            if entry.file_type().unwrap().is_dir() {
                pending.push(rel);
            }
        }
    }
    out.sort();
    out
}

/// [`listing`] without entries' lock files, which outlive installs that fail and entries that are
/// removed (see the module documentation).
fn listing_unlocked(dir: &Path) -> Vec<String> {
    listing(dir).into_iter().filter(|rel| !Path::new(rel).file_name().unwrap().to_string_lossy().starts_with(ENTRY_LOCK)).collect()
}

/// What is in `<tool>/<version>/` besides entries and their locks: stages, trash and theirs.
fn scratch(root: &Path) -> Vec<String> {
    let parent = root.join("demo/1.0.0");
    let mut out: Vec<String> = fs::read_dir(parent)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.') && !n.starts_with(ENTRY_LOCK))
        .collect();
    out.sort();
    out
}

/// `locks/staging.lock` of the store at `root`, opened as an install opens it, for
/// [`Scratch::new`].
fn ordering(root: &Path) -> fs::File {
    locked_file(&root.join(LOCKS).join(STAGING_LOCK), LockMode::Shared).unwrap()
}

/// Makes a FIFO at `path`.
fn mkfifo(path: &Path) {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0);
}

/// Removes a store root, read-only entries included.
fn cleanup(root: tempfile::TempDir) {
    remove_forcibly(root.path()).unwrap();
    drop(root);
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Waits for `path` to exist, for a handshake between processes.
fn wait_for(path: &Path, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_install_downloads_unpacks_seals_and_publishes_one_entry() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("one");
    let fixture = serve(ok(&body));
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    let store = store(root.path());
    assert_eq!(store.lookup(&req).unwrap(), None, "nothing is installed yet");

    let entry = store.install(&req, Check::Lookup).unwrap();
    let key = key(&req);
    assert!(sealed_entry(&entry.dir, "demo").is_some());
    assert!(sealed_entry(&entry.dir, "postgres").is_none());
    assert_eq!(entry.dir, root.path().join(format!("demo/1.0.0/macos-arm64-{}", &key[..16])));
    assert_eq!(entry.bin, vec![entry.dir.join("bin")]);
    assert_eq!(fs::read(entry.dir.join("bin/alias")).unwrap(), b"#!/bin/sh\necho one\n");
    let m = |rel: &str| mode(&entry.dir.join(rel));
    assert_eq!(
        (m(""), m("bin"), m("bin/tool"), m("lib/data.txt"), m(RECEIPT), m(MANIFEST)),
        (0o555, 0o555, 0o555, 0o444, 0o444, 0o444),
        "read-only, receipt and manifest included, whatever the umask"
    );
    assert_eq!(fs::read_link(entry.dir.join("bin/alias")).unwrap(), Path::new("tool"));
    let receipt: Receipt = serde_json::from_slice(&fs::read(entry.dir.join(RECEIPT)).unwrap()).unwrap();
    assert_eq!(receipt, entry.receipt);
    assert_eq!((receipt.key.as_str(), &receipt.identity), (key.as_str(), &Identity::of(&req)));
    // The manifest names every path but the receipt and itself, and the receipt names it.
    let manifest_text = fs::read(entry.dir.join(MANIFEST)).unwrap();
    assert_eq!(receipt.manifest, ManifestRef { sha256: crate::hash::sha256_hex(&manifest_text), size: manifest_text.len() as u64, entries: 6 });
    let text = String::from_utf8(manifest_text).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            "README f 444 6 ".to_string() + &crate::hash::sha256_hex(b"readme"),
            "bin d 555".into(),
            format!("bin/alias l {LINK_MODE:o} tool"),
            "bin/tool f 555 19 ".to_string() + &crate::hash::sha256_hex(b"#!/bin/sh\necho one\n"),
            "lib d 555".into(),
            "lib/data.txt f 444 4 ".to_string() + &crate::hash::sha256_hex(b"data"),
        ]
    );

    // Found again, checked, without another download.
    assert_eq!(store.lookup(&req).unwrap().as_ref(), Some(&entry));
    assert_eq!(store.verify(&req).unwrap().as_ref(), Some(&entry));
    assert_eq!(store.install(&req, Check::Lookup).unwrap(), entry);
    assert_eq!(store.install(&req, Check::Verify).unwrap(), entry);
    assert_eq!(fixture.served(), 1);
    // Only the entry, its lock and the store's own directories are left.
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    assert!(listing(&root.path().join(TMP)).is_empty(), "downloads leave nothing");
    // The entry's lock is beside it, named after it; `locks/` holds only the ordering lock.
    assert!(entry.dir.with_file_name(format!("{ENTRY_LOCK}macos-arm64-{}", &key[..16])).is_file());
    assert_eq!(listing(&root.path().join(LOCKS)), [STAGING_LOCK]);
    cleanup(root);
}

#[test]
fn a_reader_never_sees_a_partial_entry() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("partial");
    let fixture = serve(ok(&body));
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    let dir = store(root.path()).entry_dir(&req).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (root_path, req_in_hook, seen_in_hook) = (root.path().to_path_buf(), req.clone(), seen.clone());
    let hook: Hook = Arc::new(move |point| {
        let reader = store(&root_path);
        match point {
            Point::Sealed => {
                // The whole entry, sealed below its top directory, receipt and manifest included,
                // is in its stage beside the entry's name; nothing is at that name.
                assert!(fs::symlink_metadata(&dir).is_err());
                assert_eq!(reader.lookup(&req_in_hook).unwrap(), None);
                let stages: Vec<PathBuf> = fs::read_dir(dir.parent().unwrap()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_dir()).collect();
                assert_eq!(stages.len(), 1, "{stages:?}");
                let stage = &stages[0];
                assert!(scratch_name(stage.file_name().unwrap().as_bytes()), "{stage:?}");
                assert_eq!((mode(&stage.join(RECEIPT)), mode(&stage.join(MANIFEST))), (0o444, 0o444));
                for rel in listing(stage) {
                    let m = fs::symlink_metadata(stage.join(&rel)).unwrap();
                    assert!(m.file_type().is_symlink() || m.permissions().mode() & 0o222 == 0, "{rel} is writable before the rename");
                }
            }
            Point::Renamed => {
                // At the entry's name, its top directory not sealed yet: under the install's
                // lock, not there for readers.
                assert_ne!(mode(&dir), 0o555);
                assert_eq!(reader.lookup(&req_in_hook).unwrap(), None);
                assert_eq!(reader.verify(&req_in_hook).unwrap(), None);
            }
            Point::Published => {
                // At the entry's name, before the lock is released: whole and verified.
                assert_eq!(mode(&dir), 0o555);
                assert!(reader.verify(&req_in_hook).unwrap().is_some());
            }
            _ => return,
        }
        seen_in_hook.lock().unwrap().push(point);
    });
    hooked(root.path(), hook).install(&req, Check::Lookup).unwrap();
    assert_eq!(*seen.lock().unwrap(), [Point::Sealed, Point::Renamed, Point::Published]);
    cleanup(root);
}

#[test]
fn over_limit_wrong_size_and_wrong_digest_downloads_leave_nothing() {
    let body = tool_archive("bad");
    let mut longer = body.clone();
    longer.extend_from_slice(b"trailing");
    let unannounced = |bytes: &[u8]| {
        let mut response = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        response.extend_from_slice(bytes);
        response
    };
    let mut wrong_digest = body.clone();
    let last = wrong_digest.len() - 1;
    wrong_digest[last] ^= 0xff;
    for (label, response) in [
        // More bytes than stack.lock records: refused once past the recorded size.
        ("over the limit", unannounced(&longer)),
        ("announced over the limit", ok(&longer)),
        ("short", unannounced(&body[..body.len() - 1])),
        ("wrong digest", ok(&wrong_digest)),
    ] {
        let root = tempfile::tempdir().unwrap();
        let fixture = serve(response);
        let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
        let err = store(root.path()).install(&req, Check::Lookup).unwrap_err();
        assert_eq!(err.code, "artifact_mismatch", "{label}: {err:?}");
        assert!(err.message.contains("differs from stack.lock"), "{label}: {}", err.message);
        assert_eq!(listing_unlocked(&root.path().join("demo")), ["1.0.0"], "{label}: no entry, no stage");
        assert!(listing(&root.path().join(TMP)).is_empty(), "{label}");
        assert_eq!(store(root.path()).lookup(&req).unwrap(), None, "{label}");
        cleanup(root);
    }
}

#[test]
fn a_refused_archive_or_a_missing_bin_publishes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    builder.append_link(&mut header, "pkg/bin/sh", "/bin/sh").unwrap();
    let hostile = builder.into_inner().unwrap().finish().unwrap();
    let fixture = serve(ok(&hostile));
    let err = store(root.path()).install(&lock_row(vec![artifact(format!("http://{}/a.tar.gz", fixture.addr), &hostile)]), Check::Lookup).unwrap_err();
    assert_eq!(err.code, "store_refused", "{err:?}");
    assert!(err.message.contains("absolute target"), "{}", err.message);

    let body = tool_archive("nobin");
    let fixture = serve(ok(&body));
    let mut req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    req.bin = vec!["sbin".into()];
    let err = store(root.path()).install(&req, Check::Lookup).unwrap_err();
    assert!(err.message.contains("bin \"sbin\" is not in what its artifacts unpack"), "{}", err.message);
    req.bin = vec!["../bin".into()];
    assert!(store(root.path()).install(&req, Check::Lookup).unwrap_err().message.contains("not a relative path"));
    // The store's unpack limits apply.
    req.bin = vec!["bin".into()];
    let err = store(root.path()).with_limits(Limits { entries: 2, bytes: 1 << 20 }).install(&req, Check::Lookup).unwrap_err();
    assert!(err.message.contains("more than 2 entries"), "{}", err.message);
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    assert!(listing_unlocked(&root.path().join("demo/1.0.0")).is_empty());
    cleanup(root);
}

#[test]
fn eight_concurrent_installs_extract_once_and_share_the_entry() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("eight");
    let fixture = serve(ok(&body));
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    let dir = store(root.path()).entry_dir(&req).unwrap();
    // Every install passes its first look before any takes the lock, so all eight miss and seven
    // must find the entry on their second look, under the lock. At the publication boundary the
    // building install waits for the watcher to look: before the rename and after it.
    let missed = Arc::new(Barrier::new(8));
    let (to_watcher, observations) = mpsc::channel::<(Point, mpsc::Sender<()>)>();
    let to_watcher = Mutex::new(to_watcher);
    let locked = Arc::new(AtomicUsize::new(0));
    let hook: Hook = {
        let (missed, locked) = (missed.clone(), locked.clone());
        Arc::new(move |point| match point {
            Point::ColdMiss => {
                missed.wait();
            }
            Point::Locked => {
                locked.fetch_add(1, Ordering::SeqCst);
            }
            Point::Sealed | Point::Renamed | Point::Published => {
                let (ack, acked) = mpsc::channel();
                to_watcher.lock().unwrap().send((point, ack)).unwrap();
                acked.recv().unwrap();
            }
            Point::Removing | Point::Leased | Point::Scanned | Point::LeaseMade | Point::Opened | Point::Looked | Point::Verifying | Point::Trashed => {}
        })
    };
    let watcher = {
        let (root, req, dir) = (root.path().to_path_buf(), req.clone(), dir.clone());
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (point, ack) in observations {
                let found = store(&root).verify(&req).unwrap();
                match point {
                    Point::Sealed => assert!(found.is_none() && fs::symlink_metadata(&dir).is_err(), "an entry before its rename"),
                    Point::Renamed => assert!(found.is_none() && dir.is_dir(), "an entry not sealed yet, its lock held, is not there"),
                    _ => assert!(found.is_some_and(|e| e.dir.join("bin/tool").is_file()), "no whole entry after its rename"),
                }
                seen.push(point);
                ack.send(()).unwrap();
            }
            seen
        })
    };
    let installs: Vec<_> = (0..8)
        .map(|_| {
            let (root, req, hook) = (root.path().to_path_buf(), req.clone(), hook.clone());
            std::thread::spawn(move || hooked(&root, hook).install(&req, Check::Lookup).unwrap())
        })
        .collect();
    drop(hook);
    let entries: Vec<Entry> = installs.into_iter().map(|t| t.join().unwrap()).collect();
    let seen = watcher.join().unwrap();
    assert_eq!(seen, [Point::Sealed, Point::Renamed, Point::Published], "the watcher looked before the rename, before the seal and after both");
    assert_eq!(locked.load(Ordering::SeqCst), 8, "every install took the lock after missing");
    assert_eq!(fixture.served(), 1, "downloaded and unpacked once");
    assert!(entries.iter().all(|e| *e == entries[0] && e.dir == dir), "{entries:?}");
    assert!(scratch(root.path()).is_empty());
    cleanup(root);
}

/// Runs [`child_install`] in a new process of this test binary.
fn child(root: &Path, url: &str, body: &[u8], sync: Option<&Path>) -> std::process::Child {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "runtime::store::tests::child_install", "--nocapture", "--test-threads=1"])
        .env("STACK_STORE_TEST_ROOT", root)
        .env("STACK_STORE_TEST_URL", url)
        .env("STACK_STORE_TEST_SHA256", crate::hash::sha256_hex(body))
        .env("STACK_STORE_TEST_SIZE", body.len().to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(sync) = sync {
        command.env("STACK_STORE_TEST_SYNC", sync);
    }
    command.spawn().unwrap()
}

/// The install a two-process test runs in its child; does nothing in a normal run. With a sync
/// directory, it says when it holds the lock (`child-locked`), waits for `go`, and says when its
/// entry is published (`child-published`), still holding the lock.
#[test]
#[ignore = "run by the two-process store tests as their child process"]
fn child_install() {
    let Some(root) = std::env::var_os("STACK_STORE_TEST_ROOT") else { return };
    let var = |name: &str| std::env::var(name).unwrap();
    let mut a = artifact(var("STACK_STORE_TEST_URL"), b"");
    a.sha256 = var("STACK_STORE_TEST_SHA256");
    a.size = var("STACK_STORE_TEST_SIZE").parse().unwrap();
    let store = match std::env::var_os("STACK_STORE_TEST_SYNC").map(PathBuf::from) {
        Some(sync) => hooked(
            Path::new(&root),
            Arc::new(move |point| match point {
                Point::Locked => {
                    fs::write(sync.join("child-locked"), "").unwrap();
                    wait_for(&sync.join("go"), "go");
                }
                Point::Published => fs::write(sync.join("child-published"), "").unwrap(),
                _ => {}
            }),
        ),
        None => store(Path::new(&root)),
    };
    let entry = store.install(&lock_row(vec![a]), Check::Lookup).unwrap();
    println!("ENTRY={}", entry.dir.display());
}

#[test]
fn installs_in_two_processes_extract_once_and_share_the_entry() {
    let root = tempfile::tempdir().unwrap();
    let sync = tempfile::tempdir().unwrap();
    let body = tool_archive("two");
    let fixture = serve(ok(&body));
    let url = format!("http://{}/demo.tar.gz", fixture.addr);
    // The child takes the lock and waits; this process then misses without the lock, lets the
    // child go and waits on the lock. When it gets it, the child has published, so its second
    // look finds the entry.
    let other = child(root.path(), &url, &body, Some(sync.path()));
    wait_for(&sync.path().join("child-locked"), "the child to take the lock");
    let missed = Arc::new(AtomicBool::new(false));
    let published_when_locked = Arc::new(Mutex::new(None));
    let hook: Hook = {
        let (sync, missed, published_when_locked) = (sync.path().to_path_buf(), missed.clone(), published_when_locked.clone());
        Arc::new(move |point| match point {
            Point::ColdMiss => {
                missed.store(true, Ordering::SeqCst);
                fs::write(sync.join("go"), "").unwrap();
            }
            Point::Locked => *published_when_locked.lock().unwrap() = Some(sync.join("child-published").exists()),
            Point::Sealed | Point::Renamed | Point::Published => panic!("this process built the entry too"),
            Point::Removing | Point::Leased | Point::Scanned | Point::LeaseMade | Point::Opened | Point::Looked | Point::Verifying | Point::Trashed => {}
        })
    };
    let here = hooked(root.path(), hook).install(&lock_row(vec![artifact(url, &body)]), Check::Lookup).unwrap();
    let out = other.wait_with_output().unwrap();
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The harness prints its own text on the same line.
    let theirs = stdout.split("ENTRY=").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_else(|| panic!("{stdout}"));
    assert_eq!(Path::new(theirs), here.dir);
    assert!(missed.load(Ordering::SeqCst), "this process looked before the child published");
    assert_eq!(*published_when_locked.lock().unwrap(), Some(true), "the lock was granted only after the child published");
    assert_eq!(fixture.served(), 1, "downloaded and unpacked once across both processes");
    assert!(scratch(root.path()).is_empty());
    cleanup(root);
}

#[test]
fn the_staging_left_by_a_killed_install_is_swept_by_the_next() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("killed");
    // Sends half the archive, then stalls until dropped: the child is killed mid-download.
    let half = body[..body.len() / 2].to_vec();
    let len = body.len();
    let stalled = RedirectFixture::spawn(move |_, mut stream, stop| {
        use std::io::Write;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
        if stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&half).is_ok() {
            let _ = stream.flush();
            let _ = stop.recv_timeout(Duration::from_secs(60));
        }
    });
    let mut killed = child(root.path(), &format!("http://{}/demo.tar.gz", stalled.addr), &body, None);
    let deadline = Instant::now() + Duration::from_secs(60);
    while stalled.served() == 0 {
        assert!(Instant::now() < deadline, "the child never asked for the archive");
        std::thread::sleep(Duration::from_millis(10));
    }
    killed.kill().unwrap();
    killed.wait().unwrap();
    drop(stalled);
    let left = scratch(root.path());
    assert_eq!(left.len(), 2, "the killed install's stage and its lock: {left:?}");
    assert!(left.iter().all(|n| scratch_name(n.strip_suffix(".lock").unwrap_or(n).as_bytes())), "{left:?}");

    // A live install's stage, held by this test, is left alone.
    let parent = root.path().join("demo/1.0.0");
    let live = Scratch::new(ordering(root.path()), &parent, STAGE, true).unwrap();
    let fixture = serve(ok(&body));
    let entry = store(root.path()).install(&lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]), Check::Lookup).unwrap();
    assert!(entry.dir.join("bin/tool").is_file());
    let live_name = live.dir.file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(scratch(root.path()), [live_name.clone(), format!("{live_name}.lock")], "only the live stage is left");
    drop(live);
    assert!(scratch(root.path()).is_empty());
    cleanup(root);
}

#[test]
fn staging_without_a_live_holder_is_swept() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("demo/1.0.0");
    fs::create_dir_all(root.path().join(LOCKS)).unwrap();
    fs::create_dir_all(parent.join(".stage-1-deadAAAA/sub")).unwrap();
    fs::write(parent.join(".stage-1-deadAAAA/sub/file"), "x").unwrap();
    // As an install killed after sealing leaves it: read-only.
    seal(&parent.join(".stage-1-deadAAAA")).unwrap();
    chmod(&parent.join(".stage-1-deadAAAA"), 0o555);
    fs::write(parent.join(".stage-1-deadAAAA.lock"), "").unwrap();
    // A directory whose lock file is gone, and a lock file whose directory is.
    fs::create_dir_all(parent.join(".stage-2-orphanBB")).unwrap();
    fs::write(parent.join(".trash-3-goneCCCC.lock"), "").unwrap();
    // Not in the generated form, or with a lock that cannot be opened: left alone.
    for kept in [".stage-x", ".stage-4-short", ".stage-5-toolong12", ".hidden-6-abcdefgh", "macos-arm64-0123456789abcdef"] {
        fs::create_dir_all(parent.join(kept)).unwrap();
    }
    fs::create_dir_all(parent.join(".stage-7-lockdirD")).unwrap();
    fs::create_dir_all(parent.join(".stage-7-lockdirD.lock")).unwrap();
    fs::create_dir_all(parent.join(".stage-8-lockfifo")).unwrap();
    mkfifo(&parent.join(".stage-8-lockfifo.lock"));
    let live = Scratch::new(ordering(root.path()), &parent, STAGE, true).unwrap();
    assert_eq!(store(root.path()).sweep_staging().unwrap(), 3);
    let live_name = live.dir.file_name().unwrap().to_string_lossy().to_string();
    let mut expected = vec![
        ".hidden-6-abcdefgh".to_string(),
        ".stage-4-short".into(),
        ".stage-5-toolong12".into(),
        ".stage-7-lockdirD".into(),
        ".stage-7-lockdirD.lock".into(),
        ".stage-8-lockfifo".into(),
        ".stage-8-lockfifo.lock".into(),
        ".stage-x".into(),
        live_name.clone(),
        format!("{live_name}.lock"),
    ];
    expected.sort();
    assert_eq!(scratch(root.path()), expected);
    assert!(parent.join("macos-arm64-0123456789abcdef").is_dir());
    drop(live);
    cleanup(root);
}

/// A fresh install of a tool archive and a raw executable at the entry's top level, to tamper
/// with.
fn installed() -> (tempfile::TempDir, Request, Entry) {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("tamper");
    let raw = b"\x7fELF raw".to_vec();
    let fixture = serve(ok(&body));
    let raw_fixture = serve(ok(&raw));
    let mut raw_artifact = artifact(format!("http://{}/demo-raw", raw_fixture.addr), &raw);
    raw_artifact.format = Format::Bin;
    raw_artifact.strip = 0;
    raw_artifact.role = Role::Component;
    raw_artifact.name = Some("demo-raw".into());
    let mut req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body), raw_artifact]);
    req.bin = vec!["bin".into(), ".".into()];
    let entry = store(root.path()).install(&req, Check::Lookup).unwrap();
    assert!(entry.dir.join("demo-raw").is_file(), "the raw executable is written under its own name");
    (root, req, entry)
}

/// Runs `change` on `path` with write access to it, then seals it again as it was.
fn unsealed(path: &Path, change: impl FnOnce()) {
    let before = mode(path);
    chmod(path, before | 0o200);
    change();
    chmod(path, before);
}

#[test]
fn a_same_size_edit_passes_lookup_and_fails_verify() {
    // Lookup's promise stops at "verified when published, still sealed": an owner who makes a
    // file writable, edits it and seals it again is found only by verify.
    let (root, req, entry) = installed();
    let file = entry.dir.join("lib/data.txt");
    unsealed(&file, || fs::write(&file, b"DATA").unwrap());
    let store = store(root.path());
    assert_eq!(store.lookup(&req).unwrap().as_ref(), Some(&entry));
    assert_eq!(store.install(&req, Check::Lookup).unwrap(), entry);
    for err in [store.verify(&req).unwrap_err(), store.install(&req, Check::Verify).unwrap_err()] {
        assert_eq!((err.code, err.details[0]["reason"].as_str()), ("artifact_mismatch", Some("store_corrupted")), "{err:?}");
        assert!(err.message.contains("lib/data.txt was changed; nothing from it was used"), "{}", err.message);
    }
    cleanup(root);
}

#[test]
fn an_entry_changed_after_install_is_refused_and_nothing_is_returned() {
    // Each change is made, then the entry sealed again so lookup passes; verify must name it.
    type Tamper = fn(&Path);
    let cases: Vec<(&str, Tamper, &str)> = vec![
        ("a file added at the top", |dir| unsealed(dir, || fs::write(dir.join("extra"), b"x").unwrap()), "extra was added"),
        ("a file deleted from the top", |dir| unsealed(dir, || fs::remove_file(dir.join("demo-raw")).unwrap()), "demo-raw is missing"),
        ("a file deleted below", |dir| unsealed(&dir.join("lib"), || fs::remove_file(dir.join("lib/data.txt")).unwrap()), "lib/data.txt is missing"),
        ("a file chmod-ed", |dir| chmod(&dir.join("bin/tool"), 0o755), "bin/tool was changed"),
        ("a file made longer", |dir| unsealed(&dir.join("README"), || fs::write(dir.join("README"), b"readme!").unwrap()), "README was changed"),
        (
            "a link replaced",
            |dir| {
                unsealed(&dir.join("bin"), || {
                    fs::remove_file(dir.join("bin/alias")).unwrap();
                    std::os::unix::fs::symlink("/bin/sh", dir.join("bin/alias")).unwrap();
                })
            },
            "bin/alias was changed",
        ),
        (
            "a FIFO added below",
            |dir| {
                unsealed(&dir.join("lib"), || mkfifo(&dir.join("lib/pipe")))
            },
            "lib/pipe was added",
        ),
        (
            "the manifest rewritten",
            |dir| unsealed(dir, || unsealed(&dir.join(MANIFEST), || fs::write(dir.join(MANIFEST), b"bin d 555\n").unwrap())),
            "its manifest is",
        ),
        ("the manifest removed", |dir| unsealed(dir, || fs::remove_file(dir.join(MANIFEST)).unwrap()), "its manifest cannot be read"),
        ("the manifest made writable", |dir| chmod(&dir.join(MANIFEST), 0o644), "its manifest is not read-only (mode 644)"),
        (
            "the receipt's path count changed",
            |dir| {
                let mut receipt: Receipt = serde_json::from_slice(&fs::read(dir.join(RECEIPT)).unwrap()).unwrap();
                receipt.manifest.entries += 1;
                replace_receipt(dir, &serde_json::to_vec(&receipt).unwrap(), 0o444);
            },
            "its receipt counts 8 paths, its manifest and tree have 7",
        ),
        // macOS lets a link's owner change the link's own mode; sealing fixes it, verify checks it.
        #[cfg(target_os = "macos")]
        (
            "a link's own mode changed",
            |dir| {
                let path = std::ffi::CString::new(dir.join("bin/alias").as_os_str().as_bytes()).unwrap();
                // SAFETY: a valid NUL-terminated path; the link itself is changed.
                assert_eq!(unsafe { libc::fchmodat(libc::AT_FDCWD, path.as_ptr(), 0o700, libc::AT_SYMLINK_NOFOLLOW) }, 0);
            },
            "bin/alias was changed",
        ),
    ];
    for (label, tamper, words) in cases {
        let (root, req, entry) = installed();
        tamper(&entry.dir);
        assert!(store(root.path()).lookup(&req).unwrap().is_some(), "{label}: lookup does not walk the tree");
        let (tx, rx) = mpsc::channel();
        let (root_path, req_copy) = (root.path().to_path_buf(), req.clone());
        // On a thread, so a verify that blocked (on the FIFO) fails the test instead of hanging it.
        std::thread::spawn(move || {
            let s = store(&root_path);
            let _ = tx.send([s.verify(&req_copy).map(|_| ()), s.install(&req_copy, Check::Verify).map(|_| ())]);
        });
        for result in rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{label}: verify hung")) {
            let err = result.unwrap_err();
            assert_eq!(err.code, "artifact_mismatch", "{label}: {err:?}");
            assert_eq!(err.details[0]["reason"], "store_corrupted", "{label}: {err:?}");
            assert!(err.message.contains(words) && err.message.contains("nothing from it was used"), "{label}: {}", err.message);
        }
        cleanup(root);
    }
}

/// Puts `bytes` in place of the entry's receipt, sealed (`0o444`) unless `mode` says otherwise.
fn replace_receipt(dir: &Path, bytes: &[u8], mode: u32) {
    unsealed(dir, || {
        fs::remove_file(dir.join(RECEIPT)).unwrap();
        fs::write(dir.join(RECEIPT), bytes).unwrap();
        chmod(&dir.join(RECEIPT), mode);
    });
}

#[test]
fn lookup_refuses_an_unsealed_entry_a_special_receipt_or_another_identity() {
    let cases: Vec<(&str, EntryChange, &str)> = vec![
        ("the top directory writable", Box::new(|dir, _| chmod(dir, 0o755)), "not sealed read-only (mode 755)"),
        ("the entry a link", Box::new(|dir, _| {
            let moved = dir.with_file_name("moved");
            // Writable first: macOS before 26 renames no directory its owner cannot write.
            chmod(dir, 0o755);
            fs::rename(dir, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, dir).unwrap();
        }), "it is not a directory"),
        ("the receipt writable", Box::new(|dir, _| chmod(&dir.join(RECEIPT), 0o644)), "its receipt is not read-only"),
        ("the receipt a link", Box::new(|dir, _| unsealed(dir, || {
            let copy = dir.parent().unwrap().join("receipt-copy");
            fs::rename(dir.join(RECEIPT), &copy).unwrap();
            std::os::unix::fs::symlink(&copy, dir.join(RECEIPT)).unwrap();
        })), "its receipt is a symbolic link"),
        ("the receipt a FIFO", Box::new(|dir, _| unsealed(dir, || {
            fs::remove_file(dir.join(RECEIPT)).unwrap();
            let path = std::ffi::CString::new(dir.join(RECEIPT).as_os_str().as_bytes()).unwrap();
            // SAFETY: a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o444) }, 0);
        })), "its receipt is not a regular file"),
        ("the receipt over the limit", Box::new(|dir, receipt| {
            let mut text = serde_json::to_vec(receipt).unwrap();
            text.resize(MAX_RECEIPT as usize + 1, b' ');
            replace_receipt(dir, &text, 0o444);
        }), "more than the 1048576 it may be"),
        ("another key", Box::new(|dir, receipt| {
            let mut other = receipt.clone();
            other.key = "0".repeat(64);
            replace_receipt(dir, &serde_json::to_vec(&other).unwrap(), 0o444);
        }), "for another lock entry"),
        ("the same key, another identity", Box::new(|dir, receipt| {
            let mut other = receipt.clone();
            other.identity.bin.reverse();
            replace_receipt(dir, &serde_json::to_vec(&other).unwrap(), 0o444);
        }), "for another lock entry"),
        ("a field it does not know", Box::new(|dir, receipt| {
            let mut value = serde_json::to_value(receipt).unwrap();
            value["trusted"] = json!(true);
            replace_receipt(dir, &serde_json::to_vec(&value).unwrap(), 0o444);
        }), "its receipt is not valid"),
    ];
    for (label, change, words) in cases {
        let (root, req, entry) = installed();
        change(&entry.dir, &entry.receipt);
        let (tx, rx) = mpsc::channel();
        let (root_path, req_copy) = (root.path().to_path_buf(), req.clone());
        // On a thread, so a lookup that blocked (on the FIFO) fails the test instead of hanging it.
        std::thread::spawn(move || {
            assert!(sealed_entry(&entry.dir, &req_copy.tool).is_none(), "{label}: accepted a broken seal");
            let _ = tx.send(store(&root_path).lookup(&req_copy).map(|_| ()));
        });
        let err = rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{label}: lookup hung")).unwrap_err();
        assert_eq!((err.code, err.details[0]["reason"].as_str()), ("artifact_mismatch", Some("store_corrupted")), "{label}: {err:?}");
        assert!(err.message.contains(words), "{label}: {}", err.message);
        cleanup(root);
    }
}

#[test]
fn a_receipt_that_would_be_over_the_limit_is_not_written() {
    // The writer holds receipts to the limit the reader enforces: an identity too large to fit
    // fails the install instead of publishing an entry no lookup would accept.
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("big");
    let fixture = serve(ok(&body));
    let mut a = artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body);
    a.include = std::iter::once("bin".to_string()).chain((0..2000).map(|i| format!("{i}/{}", "x".repeat(600)))).collect();
    let err = store(root.path()).install(&lock_row(vec![a]), Check::Lookup).unwrap_err();
    assert_eq!(err.code, "store_refused", "{err:?}");
    assert!(err.message.contains("its receipt would be") && err.message.contains("more than the 1048576"), "{}", err.message);
    assert!(listing_unlocked(&root.path().join("demo/1.0.0")).is_empty());
    cleanup(root);
}

#[test]
fn every_output_shaping_field_is_in_the_key() {
    let mut raw = Artifact {
        url: "https://example.invalid/b".into(),
        sha256: "b".repeat(64),
        size: 20,
        format: Format::Bin,
        role: Role::Component,
        strip: 0,
        include: Vec::new(),
        name: Some("b".into()),
    };
    let base = lock_row(vec![
        Artifact { url: "https://example.invalid/a.tar.gz".into(), sha256: "a".repeat(64), size: 10, format: Format::TarGz, role: Role::Main, strip: 1, include: Vec::new(), name: None },
        raw.clone(),
    ]);
    let store = Store::open(PathBuf::from("/store"));
    let key = key(&base);
    let changed: Vec<Change> = vec![
        ("tool", Box::new(|r| r.tool = "other".into())),
        ("version", Box::new(|r| r.version = "2.0.0".into())),
        ("sha256", Box::new(|r| r.artifacts[0].sha256 = "c".repeat(64))),
        ("url", Box::new(|r| r.artifacts[0].url.push('x'))),
        ("size", Box::new(|r| r.artifacts[0].size += 1)),
        ("format", Box::new(|r| {
            r.artifacts[1].format = Format::TarGz;
            r.artifacts[1].name = None;
        })),
        ("role", Box::new(|r| r.artifacts[0].role = Role::Component)),
        ("strip", Box::new(|r| r.artifacts[0].strip = 2)),
        ("include", Box::new(|r| r.artifacts[0].include = vec!["bin".into()])),
        ("output name", Box::new(|r| r.artifacts[1].name = Some("c".into()))),
        ("platform", Box::new(|r| r.platform = "linux-x64".into())),
        ("bin", Box::new(|r| r.bin = vec!["sbin".into()])),
        ("bin order", Box::new(|r| r.bin = vec!["bin".into(), ".".into()])),
        ("another artifact", Box::new(|r| r.artifacts.truncate(1))),
    ];
    for (label, change) in changed {
        let mut req = base.clone();
        change(&mut req);
        assert_ne!(super::key(&req), key, "{label}");
        store.entry_dir(&req).unwrap_or_else(|e| panic!("{label}: {e:?}"));
    }
    // The same artifacts listed in another order are the same entry.
    let mut reordered = base.clone();
    reordered.artifacts.reverse();
    assert_eq!(store.entry_dir(&reordered).unwrap(), store.entry_dir(&base).unwrap());
    raw.name = None;
    assert!(store.entry_dir(&lock_row(vec![raw])).is_err(), "a raw executable needs its name");
}

#[test]
fn a_different_artifact_digest_installs_a_different_entry() {
    // One URL, two bodies of the same size: only the recorded digest tells the rows apart.
    let root = tempfile::tempdir().unwrap();
    let (one, two) = (b"#!/bin/sh\necho AAAA\n".to_vec(), b"#!/bin/sh\necho BBBB\n".to_vec());
    let bodies = [one.clone(), two.clone()];
    let fixture = RedirectFixture::spawn(move |n, mut stream, _| {
        use std::io::Write;
        let _ = stream.write_all(&ok(&bodies[n.min(1)]));
    });
    let url = format!("http://{}/tool", fixture.addr);
    let row = |body: &[u8]| {
        let mut a = artifact(url.clone(), body);
        a.format = Format::Bin;
        a.strip = 0;
        a.name = Some("tool".into());
        let mut req = lock_row(vec![a]);
        req.bin = vec![".".into()];
        req
    };
    let (first_row, second_row) = (row(&one), row(&two));
    assert_eq!((first_row.artifacts[0].url.as_str(), first_row.artifacts[0].size), (second_row.artifacts[0].url.as_str(), second_row.artifacts[0].size));
    let first = store(root.path()).install(&first_row, Check::Lookup).unwrap();
    let second = store(root.path()).install(&second_row, Check::Lookup).unwrap();
    assert_eq!(fixture.served(), 2, "the second row was not served the first entry");
    assert_ne!(first.dir, second.dir);
    assert_eq!(fs::read(first.dir.join("tool")).unwrap(), one);
    assert_eq!(fs::read(second.dir.join("tool")).unwrap(), two);
    cleanup(root);
}

#[test]
fn entries_are_listed_and_removed_for_gc() {
    let (root, req, entry) = installed();
    let store = store(root.path());
    let listed = store.entries().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].tool.as_str(), listed[0].version.as_str(), &listed[0].dir), ("demo", "1.0.0", &entry.dir));
    assert_eq!(listed[0].receipt.as_ref(), Some(&entry.receipt));
    store.remove(&listed[0]).unwrap();
    assert!(!entry.dir.exists());
    assert_eq!(store.lookup(&req).unwrap(), None);
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    assert!(store.entries().unwrap().is_empty());
    // Removing what is already gone is fine.
    store.remove(&listed[0]).unwrap();
    cleanup(root);
}

#[test]
fn removing_an_entry_never_follows_a_link_at_its_path() {
    // Something put a link where the entry was: removal takes the link away and leaves what it
    // points to, modes included, as it was.
    let (root, _req, entry) = installed();
    let store = store(root.path());
    let listed = store.entries().unwrap().remove(0);
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("keep"), b"keep").unwrap();
    chmod(outside.path(), 0o555);
    unsealed(entry.dir.parent().unwrap(), || {
        remove_forcibly(&entry.dir).unwrap();
        std::os::unix::fs::symlink(outside.path(), &entry.dir).unwrap();
    });
    store.remove(&listed).unwrap();
    assert!(fs::symlink_metadata(&entry.dir).is_err(), "the link is gone");
    assert_eq!(mode(outside.path()), 0o555, "nothing outside was chmod-ed");
    assert_eq!(fs::read(outside.path().join("keep")).unwrap(), b"keep");
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    chmod(outside.path(), 0o755);
    cleanup(root);
}

#[test]
fn requests_with_unsafe_names_are_refused() {
    let store = Store::open(PathBuf::from("/store"));
    let mut raw = artifact("https://example.invalid/a".into(), b"x");
    raw.format = Format::Bin;
    raw.strip = 0;
    raw.name = Some("a".into());
    let base = lock_row(vec![raw]);
    store.entry_dir(&base).unwrap();
    let cases: Vec<Change> = vec![
        ("tool with a slash", Box::new(|r| r.tool = "a/b".into())),
        ("dot-dot version", Box::new(|r| r.version = "..".into())),
        ("hidden platform", Box::new(|r| r.platform = ".x".into())),
        ("hidden tool, as a stage", Box::new(|r| r.tool = ".stage-1-abcdefgh".into())),
        ("reserved tool", Box::new(|r| r.tool = "staging".into())),
        ("reserved tool in another case", Box::new(|r| r.tool = "LOCKS".into())),
        ("the downloads directory", Box::new(|r| r.tool = "Tmp".into())),
        ("no artifacts", Box::new(|r| r.artifacts.clear())),
        ("uppercase digest", Box::new(|r| r.artifacts[0].sha256 = "A".repeat(64))),
        ("raw executable with strip", Box::new(|r| r.artifacts[0].strip = 1)),
        ("raw executable without a name", Box::new(|r| r.artifacts[0].name = None)),
        ("raw executable named into a directory", Box::new(|r| r.artifacts[0].name = Some("bin/a".into()))),
        ("archive with an output name", Box::new(|r| r.artifacts[0].format = Format::TarGz)),
        ("absolute include", Box::new(|r| {
            r.artifacts[0].format = Format::TarGz;
            r.artifacts[0].name = None;
            r.artifacts[0].include = vec!["/bin".into()];
        })),
        ("absolute bin", Box::new(|r| r.bin = vec!["/bin".into()])),
    ];
    for (label, change) in cases {
        let mut req = base.clone();
        change(&mut req);
        let err = store.entry_dir(&req).unwrap_err();
        assert_eq!(err.code, "store_refused", "{label}: {err:?}");
    }
}

/// Moves `path` into `outside` and puts a link to it where it was.
fn replace_with_link(path: &Path, outside: &Path) -> PathBuf {
    let moved = outside.join(path.file_name().unwrap());
    fs::rename(path, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, path).unwrap();
    moved
}

/// Every path under `dir` with its mode, to show nothing changed there.
fn snapshot(dir: &Path) -> Vec<(String, u32)> {
    listing(dir).into_iter().map(|rel| (rel.clone(), mode(&dir.join(&rel)))).collect()
}

#[test]
fn store_corruption_reports_a_path_that_is_not_utf8() {
    let path = Path::new(OsStr::from_bytes(b"/data-\xff/store"));
    for error in [not_a_store_directory(path), not_a_store_file(path), corrupted_at("demo", "1.0.0", path, "missing receipt")] {
        assert_eq!(error.code, "artifact_mismatch");
        assert_eq!(error.details[0]["path"], "/data-\u{fffd}/store");
    }
}

#[test]
fn a_link_in_place_of_a_store_directory_is_refused_and_never_followed() {
    // The root is given as the store's directory, with a trailing `/` or `/.` that would make
    // the system resolve a link there before Stack looked at it.
    for which in ["root/", "root/.", "tool", "version", "locks", "tmp"] {
        let (root, req, _entry) = installed();
        let given = match which.strip_prefix("root") {
            Some(suffix) => PathBuf::from(format!("{}{suffix}", root.path().display())),
            None => root.path().to_path_buf(),
        };
        let s = store(&given);
        let listed = s.entries().unwrap().remove(0);
        let outside = tempfile::tempdir().unwrap();
        let replaced = match which {
            "root/" | "root/." => root.path().to_path_buf(),
            "tool" => root.path().join("demo"),
            "version" => root.path().join("demo/1.0.0"),
            "locks" => root.path().join(LOCKS),
            _ => root.path().join(TMP),
        };
        replace_with_link(&replaced, outside.path());
        // An orphan stage beyond the link: a sweep that followed it would remove it.
        if matches!(which, "tool" | "version") {
            let beyond = if which == "tool" { outside.path().join("demo/1.0.0") } else { outside.path().join("1.0.0") };
            fs::create_dir(beyond.join(".stage-1-orphanAA")).unwrap();
        }
        let before = snapshot(outside.path());
        let mut other = req.clone();
        other.platform = "linux-x64".into();
        let mut results = vec![("install", s.install(&other, Check::Lookup).map(|_| ()))];
        // A removal uses no downloads directory.
        if which != "tmp" {
            results.push(("remove", s.remove(&listed)));
        }
        if which.starts_with("root") {
            results.push(("lookup", s.lookup(&req).map(|_| ())));
            results.push(("verify", s.verify(&req).map(|_| ())));
            results.push(("entries", s.entries().map(|_| ())));
            results.push(("sweep", s.sweep_staging().map(|_| ())));
        } else if matches!(which, "tool" | "version") {
            results.push(("lookup", s.lookup(&req).map(|_| ())));
            results.push(("verify", s.verify(&req).map(|_| ())));
            // Listing and sweeping read only real directories: the link is skipped, not followed.
            assert!(s.entries().unwrap().is_empty(), "{which}: entries followed the link");
            assert_eq!(s.sweep_staging().unwrap(), 0, "{which}: the sweep followed the link");
        } else if which == "locks" {
            results.push(("sweep", s.sweep_staging().map(|_| ())));
        }
        for (op, result) in results {
            match result {
                Err(err) => {
                    assert_eq!(err.details[0]["reason"], "store_corrupted", "{which}/{op}: {err:?}");
                    assert!(err.message.contains("is not a directory"), "{which}/{op}: {}", err.message);
                }
                Ok(()) => panic!("{which}/{op} went through the link"),
            }
        }
        assert_eq!(snapshot(outside.path()), before, "{which}: nothing outside the store was touched");
        let moved: Vec<String> = listing(outside.path());
        fs::remove_file(&replaced).unwrap();
        fs::rename(outside.path().join(replaced.file_name().unwrap()), &replaced).unwrap();
        assert!(!moved.is_empty() || matches!(which, "tmp"), "{which}");
        cleanup(root);
    }
}

#[test]
fn the_manifest_limit_holds_for_writer_and_reader_alike() {
    // The size of this tree's manifest, from a first install.
    let (root, req, entry) = installed();
    let size = entry.receipt.manifest.size;
    let limited = |limit: u64| {
        let mut s = store(root.path());
        s.manifest_limit = limit;
        s
    };
    // Reader: the receipt names a manifest within the limit, or not.
    assert!(limited(size).verify(&req).unwrap().is_some());
    let err = limited(size - 1).verify(&req).unwrap_err();
    assert!(err.message.contains(&format!("its receipt names a manifest of {size} bytes, more than the {}", size - 1)), "{}", err.message);
    // Reader, the tree's side: a path added (and sealed again) makes the tree's manifest pass
    // the limit before anything is compared.
    unsealed(&entry.dir, || fs::write(entry.dir.join("extra"), b"x").unwrap());
    let err = limited(size).verify(&req).unwrap_err();
    assert!(err.message.contains(&format!("its tree's manifest would be more than the {size} bytes")), "{}", err.message);
    cleanup(root);

    // Writer: a limit one byte short of the manifest fails the install; the exact size passes.
    let (root2, _, _) = installed();
    let body = tool_archive("tamper");
    let raw = b"\x7fELF raw".to_vec();
    let (f1, f2) = (serve(ok(&body)), serve(ok(&raw)));
    let mut raw_artifact = artifact(format!("http://{}/demo-raw", f2.addr), &raw);
    raw_artifact.format = Format::Bin;
    raw_artifact.strip = 0;
    raw_artifact.role = Role::Component;
    raw_artifact.name = Some("demo-raw".into());
    let mut fresh = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", f1.addr), &body), raw_artifact]);
    fresh.bin = vec!["bin".into(), ".".into()];
    let target = tempfile::tempdir().unwrap();
    let mut s = store(target.path());
    s.manifest_limit = size - 1;
    let err = s.install(&fresh, Check::Lookup).unwrap_err();
    assert!(err.message.contains(&format!("its manifest would be more than the {} bytes", size - 1)), "{}", err.message);
    assert!(listing_unlocked(&target.path().join("demo/1.0.0")).is_empty(), "nothing published");
    s.manifest_limit = size;
    assert_eq!(s.install(&fresh, Check::Lookup).unwrap().receipt.manifest.size, size);
    cleanup(target);
    cleanup(root2);
}

#[test]
fn hard_links_are_listed_under_every_name() {
    let root = tempfile::tempdir().unwrap();
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_size(4);
    header.set_mode(0o755);
    header.set_cksum();
    builder.append_data(&mut header, "pkg/bin/tool", &b"tool"[..]).unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Link);
    header.set_size(0);
    header.set_mode(0o755);
    builder.append_link(&mut header, "pkg/bin/again", "pkg/bin/tool").unwrap();
    let body = builder.into_inner().unwrap().finish().unwrap();
    let fixture = serve(ok(&body));
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    let s = store(root.path());
    let entry = s.install(&req, Check::Lookup).unwrap();
    let text = String::from_utf8(fs::read(entry.dir.join(MANIFEST)).unwrap()).unwrap();
    let sha = crate::hash::sha256_hex(b"tool");
    assert_eq!(text, format!("bin d 555\nbin/again f 555 4 {sha}\nbin/tool f 555 4 {sha}\n"));
    assert!(s.verify(&req).unwrap().is_some());
    cleanup(root);
}

#[test]
fn the_longest_accepted_platform_installs_lists_and_removes() {
    let root = tempfile::tempdir().unwrap();
    let body = b"\x7fELF raw".to_vec();
    let fixture = serve(ok(&body));
    let mut a = artifact(format!("http://{}/tool", fixture.addr), &body);
    a.format = Format::Bin;
    a.strip = 0;
    a.name = Some("tool".into());
    let mut req = lock_row(vec![a]);
    req.bin = vec![".".into()];
    req.platform = format!("linux-x64-{}", "q".repeat(128 - "linux-x64-".len()));
    assert_eq!(req.platform.len(), 128);
    let s = store(root.path());
    let entry = s.install(&req, Check::Lookup).unwrap();
    let name = entry.dir.file_name().unwrap().to_str().unwrap().to_string();
    assert_eq!(name.len(), 128 + 17);
    // Its lock, beside it, is within `NAME_MAX` too.
    let lock = entry.dir.with_file_name(entry_lock(&name));
    assert_eq!(lock.file_name().unwrap().len(), 151);
    assert!(lock.is_file());
    let listed = s.entries().unwrap();
    assert_eq!(listed.len(), 1, "an entry `entries` cannot see is one GC cannot remove");
    assert_eq!(listed[0].dir, entry.dir);
    s.remove(&listed[0]).unwrap();
    assert!(!entry.dir.exists());
    assert!(s.entries().unwrap().is_empty());
    // The lock file is kept, and is no entry, stage or obstacle to the next install.
    assert!(lock.is_file());
    assert_eq!(s.sweep_staging().unwrap(), 0);
    assert_eq!(s.install(&req, Check::Verify).unwrap().dir, entry.dir);
    assert_eq!(s.entries().unwrap().len(), 1);
    // One character more is refused before anything is made.
    req.platform.push('q');
    assert!(s.entry_dir(&req).is_err());
    cleanup(root);
}

#[test]
fn a_bin_given_with_a_trailing_slash_must_be_a_directory() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("slash");
    let fixture = serve(ok(&body));
    let mut req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    for bad in ["bin/tool/", "bin/tool/."] {
        req.bin = vec![bad.into()];
        let err = store(root.path()).install(&req, Check::Lookup).unwrap_err();
        assert!(err.message.contains("is not in what its artifacts unpack"), "{bad}: {}", err.message);
    }
    req.bin = vec!["bin/".into()];
    assert!(store(root.path()).install(&req, Check::Lookup).unwrap().dir.join("bin/tool").is_file());
    cleanup(root);
}

#[test]
fn a_lock_path_that_is_not_a_regular_file_is_refused_and_never_followed() {
    for lock in ["entry", "staging"] {
        for what in ["a dangling link", "a link to a file outside", "a directory", "a FIFO"] {
            let label = format!("{what} at the {lock} lock");
            let root = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("keep"), b"keep").unwrap();
            let body = tool_archive("lock");
            let fixture = serve(ok(&body));
            let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
            let dir = store(root.path()).entry_dir(&req).unwrap();
            fs::create_dir_all(root.path().join(LOCKS)).unwrap();
            fs::create_dir_all(dir.parent().unwrap()).unwrap();
            let name = dir.file_name().unwrap().to_str().unwrap().to_string();
            let path = match lock {
                "entry" => dir.with_file_name(entry_lock(&name)),
                _ => root.path().join(LOCKS).join(STAGING_LOCK),
            };
            match what {
                "a dangling link" => std::os::unix::fs::symlink(outside.path().join("made"), &path).unwrap(),
                "a link to a file outside" => std::os::unix::fs::symlink(outside.path().join("keep"), &path).unwrap(),
                "a directory" => fs::create_dir(&path).unwrap(),
                _ => mkfifo(&path),
            }
            let before = snapshot(outside.path());
            let listed = Listed { tool: "demo".into(), version: "1.0.0".into(), name, dir: dir.clone(), receipt: None };
            let (tx, rx) = mpsc::channel();
            let root_path = root.path().to_path_buf();
            // On a thread, so an open that blocked (on the FIFO) fails the test instead of hanging it.
            std::thread::spawn(move || {
                let s = store(&root_path);
                let mut results = vec![("install", s.install(&req, Check::Lookup).map(|_| ())), ("remove", s.remove(&listed))];
                if lock == "staging" {
                    results.push(("sweep", s.sweep_staging().map(|_| ())));
                }
                let _ = tx.send(results);
            });
            for (op, result) in rx.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{label}: hung")) {
                let err = result.expect_err(&format!("{label}: {op} went through"));
                assert_eq!(err.details[0]["reason"], "store_corrupted", "{label}/{op}: {err:?}");
                assert!(err.message.contains("is not a regular file"), "{label}/{op}: {}", err.message);
            }
            assert_eq!(snapshot(outside.path()), before, "{label}: nothing outside the store was made or changed");
            assert!(!outside.path().join("made").exists(), "{label}");
            assert_eq!(fixture.served(), 0, "{label}: nothing was downloaded");
            assert!(fs::symlink_metadata(&dir).is_err(), "{label}: nothing was published");
            cleanup(root);
        }
    }
}

#[test]
fn an_install_and_a_removal_spelled_in_different_cases_share_the_entry_lock() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("probe"), b"").unwrap();
    if !root.path().join("PROBE").exists() {
        eprintln!("skipped: the test filesystem is case-sensitive, so `demo` and `Demo` are different directories");
        return;
    }
    fs::remove_file(root.path().join("probe")).unwrap();
    // Someone made `Demo/`; an install asked for `demo` lands in it, and listing names it `Demo`.
    fs::create_dir(root.path().join("Demo")).unwrap();
    let body = tool_archive("case");
    let fixture = serve(ok(&body));
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    let s = store(root.path());
    let entry = s.install(&req, Check::Lookup).unwrap();
    let listed = s.entries().unwrap().remove(0);
    assert_eq!((listed.tool.as_str(), listed.name.as_str()), ("Demo", entry.dir.file_name().unwrap().to_str().unwrap()));

    // The install's spelling (its plan's parent) and the removal's (the listing's) open one file.
    let lock_at = |parent: &Path| {
        let meta = open_lock(&parent.join(entry_lock(&listed.name))).unwrap().metadata().unwrap();
        (meta.dev(), meta.ino())
    };
    assert_eq!(lock_at(entry.dir.parent().unwrap()), lock_at(&root.path().join(&listed.tool).join(&listed.version)), "the removal takes another lock");
    s.remove(&listed).unwrap();
    assert_eq!(s.lookup(&req).unwrap(), None);
    assert!(s.entries().unwrap().is_empty());

    // The kept lock file is in the way of nothing.
    assert_eq!(s.install(&req, Check::Verify).unwrap().dir, entry.dir);
    assert_eq!(fixture.served(), 2);
    cleanup(root);
}

#[test]
fn a_directory_too_wide_for_the_manifest_limit_is_refused_while_it_is_listed() {
    let tree = tempfile::tempdir().unwrap();
    let (flat, nested) = (tree.path().join("flat"), tree.path().join("nested"));
    fs::create_dir_all(&flat).unwrap();
    fs::create_dir_all(nested.join("wide")).unwrap();
    for i in 0..2000 {
        fs::write(flat.join(format!("f{i:04}")), b"").unwrap();
        fs::write(nested.join(format!("wide/f{i:04}")), b"").unwrap();
    }
    // At the top and below: each path is charged before it is queued, so the walk stops after
    // about as many as the limit holds (a thousand bytes, at least ten a path), not 2000.
    for dir in [flat, nested] {
        QUEUED.with(|n| n.set(0));
        assert!(matches!(manifest(&dir, 1000), Err(ManifestError::TooLarge)), "{}", dir.display());
        let queued = QUEUED.with(std::cell::Cell::get);
        assert!(queued <= 100, "{}: {queued} paths queued", dir.display());
    }
    // Within the limit, the charge adds up to the manifest's size exactly.
    let small = tempfile::tempdir().unwrap();
    fs::create_dir(small.path().join("sub")).unwrap();
    fs::write(small.path().join("sub/file"), b"x").unwrap();
    std::os::unix::fs::symlink("file", small.path().join("sub/link")).unwrap();
    let size = manifest(small.path(), u64::MAX).unwrap().bytes;
    assert_eq!(manifest(small.path(), size).unwrap().bytes, size);
    assert!(matches!(manifest(small.path(), size - 1), Err(ManifestError::TooLarge)));
}

#[test]
fn a_lock_file_with_another_name_is_refused() {
    // An entry lock and `staging.lock` sharing a file would make an install that holds one
    // wait on itself for the other.
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (dir.path().join(STAGING_LOCK), dir.path().join(entry_lock("macos-arm64-0123456789abcdef")));
    open_lock(&one).unwrap();
    fs::hard_link(&one, &two).unwrap();
    for path in [&one, &two] {
        let err = open_lock(path).unwrap_err();
        assert_eq!(err.details[0]["reason"], "store_corrupted", "{}: {err:?}", path.display());
        assert!(err.message.contains("is not a regular file with one name"), "{}", err.message);
    }
    fs::remove_file(&two).unwrap();
    open_lock(&one).unwrap();
}

#[test]
fn an_install_killed_between_its_rename_and_its_seal_leaves_an_entry_that_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("killed");
    let fixture = serve(ok(&body));
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    // Unwinding drops the install's lock as a kill would, between the rename and the seal.
    let (root_path, req_copy) = (root.path().to_path_buf(), req.clone());
    let killed = std::thread::spawn(move || {
        let hook: Hook = Arc::new(|point| assert_ne!(point, Point::Renamed, "killed between the rename and the seal"));
        let _ = hooked(&root_path, hook).install(&req_copy, Check::Lookup);
    });
    assert!(killed.join().is_err());
    let s = store(root.path());
    let dir = s.entry_dir(&req).unwrap();
    assert!(dir.join(RECEIPT).is_file() && mode(&dir) != 0o555, "the unsealed entry is at its name");
    // With no install holding its lock, every reader and the next install refuse it.
    let results = [("lookup", s.lookup(&req).map(|_| ())), ("verify", s.verify(&req).map(|_| ())), ("install", s.install(&req, Check::Lookup).map(|_| ()))];
    for (op, result) in results {
        let err = result.unwrap_err();
        assert_eq!(err.details[0]["reason"], "store_corrupted", "{op}: {err:?}");
        assert!(err.message.contains("it is not sealed read-only"), "{op}: {}", err.message);
    }
    // Removing it, as the error's hint says, lets the next install publish a sealed one.
    s.remove(&s.entries().unwrap().remove(0)).unwrap();
    assert_eq!(s.install(&req, Check::Verify).unwrap().dir, dir);
    assert_eq!(mode(&dir), 0o555);
    assert_eq!(fixture.served(), 2);
    cleanup(root);
}

#[test]
fn removing_a_sealed_entry_unseals_only_its_top_directory_under_the_lock() {
    // The case macOS 15 refused when the sealed entry was renamed as it was.
    let (root, req, entry) = installed();
    assert_eq!(mode(&entry.dir), 0o555);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (root_path, req_copy, dir, seen_in_hook) = (root.path().to_path_buf(), req.clone(), entry.dir.clone(), seen.clone());
    let hook: Hook = Arc::new(move |point| {
        if point == Point::Removing {
            // Writable for its owner, nothing below it changed, and not there for readers while
            // the removal holds the lock.
            seen_in_hook.lock().unwrap().push((mode(&dir), mode(&dir.join("bin")), mode(&dir.join(RECEIPT))));
            assert_eq!(store(&root_path).lookup(&req_copy).unwrap(), None);
        }
    });
    let s = hooked(root.path(), hook);
    s.remove(&s.entries().unwrap().remove(0)).unwrap();
    assert_eq!(*seen.lock().unwrap(), [(0o755, 0o555, 0o444)]);
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    assert_eq!(s.lookup(&req).unwrap(), None);
    cleanup(root);
}

#[test]
fn a_removal_whose_rename_fails_leaves_the_entry_sealed_and_usable() {
    let (root, req, entry) = installed();
    let parent = entry.dir.parent().unwrap().to_path_buf();
    // A non-empty directory at the trash name the removal chose: the rename onto it fails.
    let hook: Hook = Arc::new(move |point| {
        if point == Point::Removing {
            let lock = fs::read_dir(&parent).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).find(|n| n.starts_with(TRASH) && n.ends_with(".lock")).unwrap();
            let trash = parent.join(lock.strip_suffix(".lock").unwrap());
            fs::create_dir(&trash).unwrap();
            fs::write(trash.join("in-the-way"), b"").unwrap();
        }
    });
    let s = hooked(root.path(), hook);
    let err = s.remove(&s.entries().unwrap().remove(0)).unwrap_err();
    assert_eq!(err.code, "io", "{err:?}");
    assert_eq!(mode(&entry.dir), 0o555, "sealed again");
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    cleanup(root);
}

/// How the removal [`child_remove`] runs dies: exiting at the hook, without unwinding.
const KILLED: i32 = 17;

/// The removal a test runs in its child process; does nothing in a normal run. It exits at
/// [`Point::Removing`], as a kill would leave it: no destructor runs, the kernel drops its lock.
#[test]
#[ignore = "run by a_removal_killed_before_its_rename_leaves_an_entry_another_removal_takes as its child process"]
fn child_remove() {
    let Some(root) = std::env::var_os("STACK_STORE_TEST_REMOVE_ROOT") else { return };
    let hook: Hook = Arc::new(|point| {
        if point == Point::Removing {
            std::process::exit(KILLED);
        }
    });
    let s = hooked(Path::new(&root), hook);
    let _ = s.remove(&s.entries().unwrap().remove(0));
}

#[test]
fn a_removal_killed_before_its_rename_leaves_an_entry_another_removal_takes() {
    let (root, req, entry) = installed();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "runtime::store::tests::child_remove", "--nocapture", "--test-threads=1"])
        .env("STACK_STORE_TEST_REMOVE_ROOT", root.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(KILLED), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    // Killed with the top directory unsealed and its trash lock made, before the rename.
    assert_eq!(mode(&entry.dir), 0o755);
    let left = scratch(root.path());
    assert!(left.len() == 1 && left[0].starts_with(TRASH) && left[0].ends_with(".lock"), "{left:?}");
    let s = store(root.path());
    let err = s.lookup(&req).unwrap_err();
    assert!(err.message.contains("it is not sealed read-only") && err.hint.as_deref().is_some_and(|h| h.contains("remove the entry")), "{err:?}");
    s.remove(&s.entries().unwrap().remove(0)).unwrap();
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    // The dead removal's lock file stays until a sweep, which finds no one holding it.
    assert_eq!(scratch(root.path()), left);
    assert_eq!(s.sweep_staging().unwrap(), 1);
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    cleanup(root);
}

#[test]
fn an_entry_its_owner_cannot_read_is_listed_and_removed() {
    let (root, _req, entry) = installed();
    chmod(&entry.dir, 0o300);
    let s = store(root.path());
    let listed = s.entries().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].dir, entry.dir);
    s.remove(&listed[0]).unwrap();
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    assert!(s.entries().unwrap().is_empty());
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    cleanup(root);
}

#[test]
fn store_keys_are_pinned() {
    // Keys computed independently (SHA-256 of the compact JSON of the format and identity), and
    // the same as when roles were strings: typing `Role` moved no key. A change here moves every
    // entry: bump FORMAT with it.
    let main = Artifact {
        url: "https://example.invalid/demo.tar.gz".into(),
        sha256: "a".repeat(64),
        size: 10,
        format: Format::TarGz,
        role: Role::Main,
        strip: 1,
        include: Vec::new(),
        name: None,
    };
    let jq = Artifact {
        url: "https://example.invalid/jq".into(),
        sha256: "b".repeat(64),
        size: 3,
        format: Format::Bin,
        role: Role::Component,
        strip: 0,
        include: Vec::new(),
        name: Some("jq".into()),
    };
    assert_eq!(key(&lock_row(vec![main.clone()])), "2e0600b183d6e65a0cbe1b7d98b0fe66fe428f7cc773d13b9139234395f820b4");
    assert_eq!(key(&lock_row(vec![jq.clone(), main.clone()])), "d07eeede9ac7e030b68849b576278c67353e84ac13c9dfd5158021efeff309bd");
    assert_eq!(key(&lock_row(vec![main, jq])), "d07eeede9ac7e030b68849b576278c67353e84ac13c9dfd5158021efeff309bd");
}

#[test]
fn roles_and_formats_are_written_by_name_and_unknown_ones_refused() {
    let a = artifact("https://example.invalid/a.tar.gz".into(), b"a");
    let value = serde_json::to_value(&a).unwrap();
    assert_eq!((value["role"].as_str(), value["format"].as_str()), (Some("main"), Some("tar.gz")));
    for (role, text) in [(Role::Component, "component"), (Role::Main, "main"), (Role::Skills, "skills")] {
        assert_eq!(serde_json::to_value(role).unwrap(), text);
        assert_eq!(role.as_str(), text);
    }
    for field in ["role", "format"] {
        let mut odd = value.clone();
        odd[field] = "helper".into();
        let err = serde_json::from_value::<Artifact>(odd).unwrap_err();
        assert!(err.to_string().contains("unknown variant"), "{field}: {err}");
    }
}

#[test]
fn an_http_status_fails_the_install_as_store_failed_with_the_status() {
    let root = tempfile::tempdir().unwrap();
    let fixture = serve(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
    let url = format!("http://{}/demo.tar.gz", fixture.addr);
    let err = store(root.path()).install(&lock_row(vec![artifact(url.clone(), b"never sent")]), Check::Lookup).unwrap_err();
    assert_eq!(err.code, "store_failed", "{err:?}");
    assert!(err.message.contains("http status: 404"), "{}", err.message);
    assert_eq!(err.details, [json!({ "url": url, "status": 404, "tool": "demo", "version": "1.0.0" })]);
    assert!(listing_unlocked(&root.path().join("demo/1.0.0")).is_empty());
    cleanup(root);
}

#[test]
fn every_bin_must_lead_to_a_directory() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("bins");
    let fixture = serve(ok(&body));
    let mut req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    // A file, and a link to one: neither goes on PATH.
    for (bad, parent) in [("bin/tool", "bin"), ("bin/alias", "bin")] {
        req.bin = vec![bad.into()];
        let err = store(root.path()).install(&req, Check::Lookup).unwrap_err();
        assert_eq!(err.code, "store_refused", "{bad}: {err:?}");
        assert!(err.message.contains(&format!("bin {bad:?} is a file")), "{bad}: {}", err.message);
        assert_eq!(err.hint.as_deref(), Some(format!("name the directory that holds it in bin, such as {parent:?}").as_str()));
        assert!(scratch(root.path()).is_empty() && listing_unlocked(&root.path().join("demo/1.0.0")).is_empty(), "{bad}");
    }
    // A raw executable at the top is named by its directory, the entry itself.
    let raw = b"\x7fELF raw".to_vec();
    let raw_fixture = serve(ok(&raw));
    let mut jq = artifact(format!("http://{}/jq", raw_fixture.addr), &raw);
    (jq.format, jq.strip, jq.name) = (Format::Bin, 0, Some("jq".into()));
    let mut raw_req = lock_row(vec![jq]);
    raw_req.bin = vec!["jq".into()];
    let err = store(root.path()).install(&raw_req, Check::Lookup).unwrap_err();
    assert_eq!(err.hint.as_deref(), Some("name the directory that holds it in bin, such as \".\""));
    raw_req.bin = vec![".".into()];
    assert!(store(root.path()).install(&raw_req, Check::Lookup).unwrap().dir.join("jq").is_file());
    cleanup(root);
}

/// One entry of [`archive_of`]: a path, a file's body, a hard link's target.
type ArchiveEntry<'a> = (&'a str, Option<&'a [u8]>, Option<&'a str>);

/// A tar.gz of `(path, body)` files and `(path, target)` hard links (body `None`).
fn archive_of(entries: &[ArchiveEntry]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    for (path, body, link) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        match (body, link) {
            (Some(body), _) => {
                header.set_size(body.len() as u64);
                header.set_cksum();
                builder.append_data(&mut header, path, *body).unwrap();
            }
            (None, Some(target)) => {
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                builder.append_link(&mut header, path, target).unwrap();
            }
            (None, None) => unreachable!(),
        }
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[test]
fn macos_rust_exposes_the_bundled_llvm_to_objcopy_before_sealing() {
    let root = tempfile::tempdir().unwrap();
    let local = "lib/rustlib/aarch64-apple-darwin/lib/libLLVM.dylib";
    for bundled in [false, true] {
        let mut files: Vec<ArchiveEntry<'_>> = vec![
            ("bin/rustc", Some(b"rustc"), None),
            ("lib/libLLVM.dylib", Some(b"llvm"), None),
            ("lib/rustlib/aarch64-apple-darwin/lib/libstd.rlib", Some(b"std"), None),
        ];
        if bundled {
            files.push((local, Some(b"existing"), None));
        }
        let body = archive_of(&files);
        let server = serve(ok(&body));
        let part = Artifact { role: Role::Component, strip: 0, ..artifact(format!("http://{}/rustc.tar.gz", server.addr), &body) };
        let req = Request { tool: "rust".into(), ..lock_row(vec![part]) };
        let store = store(root.path());
        let entry = store.install(&req, Check::Verify).unwrap();
        let library = entry.dir.join(local);
        if bundled {
            assert_eq!(fs::read(library).unwrap(), b"existing");
        } else {
            assert!(library.is_symlink());
            assert_eq!(library.canonicalize().unwrap(), entry.dir.join("lib/libLLVM.dylib").canonicalize().unwrap());
        }
        assert_eq!(store.install(&req, Check::Verify).unwrap(), entry);
    }
    cleanup(root);
}

#[test]
fn artifacts_of_one_entry_share_directories_only_whatever_their_order() {
    let root = tempfile::tempdir().unwrap();
    let rustc = archive_of(&[("bin/rustc", Some(b"rustc"), None), ("lib/librustc.so", Some(b"so"), None)]);
    let cargo = archive_of(&[("bin/cargo", Some(b"cargo"), None), ("lib/libcargo.so", Some(b"so"), None)]);
    let (f1, f2) = (serve(ok(&rustc)), serve(ok(&cargo)));
    let component = |url: String, body: &[u8]| Artifact { role: Role::Component, strip: 0, ..artifact(url, body) };
    let a = component(format!("http://{}/rustc.tar.gz", f1.addr), &rustc);
    let b = component(format!("http://{}/cargo.tar.gz", f2.addr), &cargo);
    // Merged into one tree: `bin` and `lib` are shared. Listed in either order, one entry.
    let entry = store(root.path()).install(&lock_row(vec![a.clone(), b.clone()]), Check::Verify).unwrap();
    assert!(entry.dir.join("bin/rustc").is_file() && entry.dir.join("bin/cargo").is_file());
    assert_eq!(store(root.path()).lookup(&lock_row(vec![b.clone(), a.clone()])).unwrap(), Some(entry));
    cleanup(root);

    // The same file from two artifacts: refused, nothing published, in either order.
    let clash = archive_of(&[("bin/rustc", Some(b"other"), None)]);
    let f3 = serve(ok(&clash));
    let c = component(format!("http://{}/clash.tar.gz", f3.addr), &clash);
    for artifacts in [vec![a.clone(), c.clone()], vec![c.clone(), a.clone()]] {
        let root = tempfile::tempdir().unwrap();
        let err = store(root.path()).install(&lock_row(artifacts), Check::Lookup).unwrap_err();
        assert_eq!(err.code, "store_refused", "{err:?}");
        assert!(err.message.contains("replaces an entry already extracted"), "{}", err.message);
        assert!(scratch(root.path()).is_empty() && listing_unlocked(&root.path().join("demo/1.0.0")).is_empty());
        cleanup(root);
    }

    // A hard link into another artifact's files: refused, in either order.
    let linker = archive_of(&[("bin/rustc-again", None, Some("bin/rustc"))]);
    let f4 = serve(ok(&linker));
    let d = component(format!("http://{}/linker.tar.gz", f4.addr), &linker);
    for artifacts in [vec![a.clone(), d.clone()], vec![d.clone(), a.clone()]] {
        let root = tempfile::tempdir().unwrap();
        let err = store(root.path()).install(&lock_row(artifacts), Check::Lookup).unwrap_err();
        assert_eq!(err.code, "store_refused", "{err:?}");
        assert!(err.message.contains("from the same archive"), "{}", err.message);
        cleanup(root);
    }
}

#[test]
fn deterministic_store_refusals_are_not_retryable() {
    let root = tempfile::tempdir().unwrap();
    // A refused archive (a link out of the tree) and a bin that is a file.
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    builder.append_link(&mut header, "pkg/bin/sh", "/bin/sh").unwrap();
    let hostile = builder.into_inner().unwrap().finish().unwrap();
    let body = tool_archive("retry");
    let (f1, f2) = (serve(ok(&hostile)), serve(ok(&body)));
    let refused_archive = lock_row(vec![artifact(format!("http://{}/a.tar.gz", f1.addr), &hostile)]);
    let mut file_bin = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", f2.addr), &body)]);
    file_bin.bin = vec!["bin/tool".into()];
    for (label, req) in [("refused archive", refused_archive), ("bin is a file", file_bin)] {
        let err = store(root.path()).install(&req, Check::Lookup).unwrap_err();
        let value = serde_json::to_value(&err).unwrap();
        assert_eq!((value["code"].as_str(), value["retryable"].as_bool()), (Some("store_refused"), Some(false)), "{label}: {value}");
    }
    // A transport failure stays retryable.
    let gone = serve(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
    let err = store(root.path()).install(&lock_row(vec![artifact(format!("http://{}/a.tar.gz", gone.addr), b"x")]), Check::Lookup).unwrap_err();
    let value = serde_json::to_value(&err).unwrap();
    assert_eq!((value["code"].as_str(), value["retryable"].as_bool()), (Some("store_failed"), Some(true)), "{value}");
    cleanup(root);
}

const DAY: u64 = 24 * 3600;

/// The store at `root` with its clock `days` ahead, for leases and collections.
fn aged(root: &Path, days: u64) -> Store {
    let mut s = store(root);
    s.skew = Duration::from_secs(days * DAY);
    s
}

/// The lease file of `entry`.
fn lease_file(entry: &Entry) -> PathBuf {
    entry.dir.with_file_name(entry_lease(&entry.dir.file_name().unwrap().to_string_lossy()))
}

/// A concurrent test can fork while we hold a lock. Its child keeps the open file
/// description until exec, even with FD_CLOEXEC. Require the last copy to be gone
/// before testing the collector's next decision. Never retry the collection itself.
fn wait_for_release(path: &Path) {
    let file = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !try_exclusive(&file, path).unwrap() {
        assert!(Instant::now() < deadline, "still locked after release: {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
    // A concurrent fork can also inherit this probe's temporary exclusive lock.
    FileExt::unlock(&file).unwrap();
}

#[test]
fn cancellation_interrupts_store_waits_without_a_deadline() {
    fn check(path: &Path, wait: impl FnOnce() -> Result<()> + Send) {
        let held = locked_file(path, LockMode::Exclusive).unwrap();
        let cancel = crate::process::Cancel::new();
        let call = cancel.clone();
        let (send, recv) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _scope = crate::process::cancellation_scope(Some(call));
                send.send(wait()).unwrap();
            });
            assert!(matches!(recv.recv_timeout(Duration::from_millis(100)), Err(mpsc::RecvTimeoutError::Timeout)));
            cancel.cancel();
            let result = recv.recv_timeout(Duration::from_secs(5));
            drop(held);
            let error = result.expect("the caller stayed blocked after cancellation").unwrap_err();
            assert_eq!(error.code, "lock_busy");
            assert!(error.message.contains(&path.display().to_string()), "{error}");
        });
    }

    let (root, mut req, entry) = installed();
    let store = store(root.path());
    check(&lease_file(&entry), || store.lease(&req, Check::Lookup).map(drop));
    req.version = "2.0.0".into();
    check(&root.path().join(LOCKS).join(STAGING_LOCK), || store.install(&req, Check::Lookup).map(drop));
    cleanup(root);
}

fn mtime(path: &Path) -> SystemTime {
    fs::symlink_metadata(path).unwrap().modified().unwrap()
}

fn set_mtime(path: &Path, at: SystemTime) {
    fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(at).unwrap();
}

/// A collection by `s` with nothing referenced, no checkout unavailable, and nothing else.
fn collect(s: &Store, referenced: &std::collections::BTreeSet<EntryName>, dry_run: bool) -> Collection {
    s.collect(&Collect { referenced, unavailable: Vec::new(), dry_run }).unwrap()
}

/// Why each entry a collection kept was kept.
fn kept(c: &Collection) -> Vec<Keep> {
    c.kept.iter().map(|(_, keep)| keep.clone()).collect()
}

#[test]
fn a_lease_holds_the_entry_and_touches_its_file_at_most_hourly() {
    let (root, req, entry) = installed();
    let s = store(root.path());
    let (leased, lease) = s.lease(&req, Check::Verify).unwrap().unwrap();
    assert_eq!(leased, entry);
    let file = lease_file(&entry);
    let meta = fs::symlink_metadata(&file).unwrap();
    assert!(meta.is_file() && meta.nlink() == 1, "a regular file beside the entry, never in it");
    assert_eq!(mode(&file) & 0o600, 0o600, "its owner reads and writes it, whatever the umask");
    assert!(!listing(&entry.dir).iter().any(|p| p.contains(ENTRY_LEASE)));
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry), "the sealed entry is untouched");
    drop(lease);

    // Touched within the hour: left alone, so a command run again writes no metadata.
    let recent = SystemTime::now() - Duration::from_secs(30 * 60);
    set_mtime(&file, recent);
    drop(s.lease(&req, Check::Lookup).unwrap().unwrap());
    assert_eq!(mtime(&file), recent);
    // Longer ago: touched now.
    set_mtime(&file, SystemTime::now() - Duration::from_secs(2 * 3600));
    let before = SystemTime::now() - Duration::from_secs(60);
    drop(s.lease(&req, Check::Lookup).unwrap().unwrap());
    assert!(mtime(&file) >= before, "touched");
    // And by a clock days ahead: touched to that clock.
    drop(aged(root.path(), 20).lease(&req, Check::Lookup).unwrap().unwrap());
    assert!(mtime(&file) >= before + Duration::from_secs(19 * DAY));

    // No entry: nothing is held and nothing made, in a version directory that exists or not.
    let mut other = req.clone();
    other.artifacts[0].sha256 = "0".repeat(64);
    let other_lease = entry.dir.with_file_name(entry_lease(store(root.path()).name(&other).unwrap().name.as_str()));
    assert!(s.lease(&other, Check::Lookup).unwrap().is_none());
    assert!(fs::symlink_metadata(&other_lease).is_err());
    other.version = "2.0.0".into();
    assert!(s.lease(&other, Check::Lookup).unwrap().is_none());
    assert!(fs::symlink_metadata(root.path().join("demo/2.0.0")).is_err());
    cleanup(root);
}

#[test]
fn collect_removes_only_an_unreferenced_entry_unused_for_fourteen_days() {
    let (root, req, entry) = installed();
    let nothing = std::collections::BTreeSet::new();
    let name = store(root.path()).name(&req).unwrap();
    assert_eq!(name, EntryName { tool: "demo".into(), version: "1.0.0".into(), name: entry.dir.file_name().unwrap().to_string_lossy().into_owned() });

    // Just installed, and thirteen days on: its directory changed too recently.
    assert_eq!(kept(&collect(&store(root.path()), &nothing, false)), [Keep::Recent]);
    assert_eq!(kept(&collect(&aged(root.path(), 13), &nothing, false)), [Keep::Recent]);
    // Referenced by a checkout's lock, in any case (a case-insensitive filesystem lists `demo`
    // for a lock's `DEMO`): kept however old.
    let referenced = std::collections::BTreeSet::from([name.clone()]);
    assert_eq!(kept(&collect(&aged(root.path(), 400), &referenced, false)), [Keep::Referenced]);
    let shouted = EntryName { tool: "DEMO".into(), version: name.version.clone(), name: name.name.to_ascii_uppercase() };
    assert_eq!(kept(&collect(&aged(root.path(), 400), &std::collections::BTreeSet::from([shouted]), false)), [Keep::Referenced]);
    // Leased fifteen days on: its lease file is that recent, so it stays fourteen days more.
    drop(aged(root.path(), 15).lease(&req, Check::Lookup).unwrap().unwrap());
    assert_eq!(kept(&collect(&aged(root.path(), 28), &nothing, false)), [Keep::Recent]);
    assert!(entry.dir.is_dir());

    let c = collect(&aged(root.path(), 30), &nothing, false);
    assert_eq!((c.removed.len(), c.kept.len(), c.held_back.as_deref()), (1, 0, None));
    assert_eq!(c.removed[0].dir, entry.dir);
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    assert_eq!(store(root.path()).lookup(&req).unwrap(), None);
    assert!(scratch(root.path()).iter().all(|n| n.starts_with(ENTRY_LEASE)), "only its lease file is left: {:?}", scratch(root.path()));
    assert!(lease_file(&entry).is_file() && entry.dir.with_file_name(entry_lock(&name.name)).is_file(), "lock files are never deleted");
    cleanup(root);
}

#[test]
fn an_entry_in_use_is_kept_and_its_lookup_is_under_the_lease() {
    let (root, req, entry) = installed();
    let nothing = std::collections::BTreeSet::new();
    // A collection running between the lease's touch and its lookup, by a clock far enough
    // ahead that the touch looks old: it cannot take the lease, and the lookup finds the entry.
    let (root_path, seen) = (root.path().to_path_buf(), Arc::new(Mutex::new(Vec::new())));
    let seen_in_hook = seen.clone();
    let hook: Hook = Arc::new(move |point| {
        if point == Point::Leased {
            seen_in_hook.lock().unwrap().extend(kept(&collect(&aged(&root_path, 60), &std::collections::BTreeSet::new(), false)));
        }
    });
    let mut s = hooked(root.path(), hook);
    s.skew = Duration::from_secs(15 * DAY);
    let (leased, lease) = s.lease(&req, Check::Lookup).unwrap().unwrap();
    assert_eq!((leased, seen.lock().unwrap().clone()), (entry.clone(), vec![Keep::Leased]));
    // Held, its touch long past: still kept, for as long as it is held.
    set_mtime(&lease_file(&entry), SystemTime::now() - Duration::from_secs(DAY));
    assert_eq!(kept(&collect(&aged(root.path(), 15), &nothing, false)), [Keep::Leased]);
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    drop(lease);

    // An install or a removal holding its lock: kept.
    wait_for_release(&lease_file(&entry));
    let path = entry.dir.with_file_name(entry_lock(&entry.dir.file_name().unwrap().to_string_lossy()));
    let lock = open_lock(&path).unwrap();
    lock.lock_exclusive().unwrap();
    assert_eq!(kept(&collect(&aged(root.path(), 15), &nothing, false)), [Keep::Locked]);
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    drop(lock);
    wait_for_release(&path);

    assert_eq!(collect(&aged(root.path(), 15), &nothing, false).removed.len(), 1);
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    cleanup(root);
}

#[test]
fn a_lease_taken_and_dropped_after_the_first_look_keeps_the_entry() {
    // The collection's first look finds the entry idle; before it takes the locks, a command
    // leases it, touches the lease file and exits. The look under the locks sees the touch.
    let (root, req, entry) = installed();
    let (root_path, req_copy, leases) = (root.path().to_path_buf(), req.clone(), Arc::new(AtomicUsize::new(0)));
    let leases_in_hook = leases.clone();
    let hook: Hook = Arc::new(move |point| {
        if point == Point::Scanned {
            drop(aged(&root_path, 15).lease(&req_copy, Check::Lookup).unwrap().unwrap());
            leases_in_hook.fetch_add(1, Ordering::SeqCst);
        }
    });
    let mut s = hooked(root.path(), hook);
    s.skew = Duration::from_secs(15 * DAY);
    assert_eq!(kept(&collect(&s, &std::collections::BTreeSet::new(), false)), [Keep::Recent]);
    assert_eq!(leases.load(Ordering::SeqCst), 1, "the first look found it idle");
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    cleanup(root);
}

#[test]
fn a_pass_with_an_unavailable_checkout_removes_no_entry() {
    let (root, req, entry) = installed();
    let parent = entry.dir.parent().unwrap();
    // A dead stage (no lock file): swept whatever else happens.
    unsealed(parent, || fs::create_dir(parent.join(".stage-1-abcdefgh")).unwrap());
    let nothing = std::collections::BTreeSet::new();
    let c = aged(root.path(), 400)
        .collect(&Collect { referenced: &nothing, unavailable: vec!["/Volumes/work/app: not mounted".into(), "/srv/x: stack.lock unreadable".into()], dry_run: false })
        .unwrap();
    assert_eq!((c.swept, c.removed.len(), kept(&c)), (1, 0, vec![Keep::HeldBack]));
    assert_eq!(c.held_back.as_deref(), Some("/Volumes/work/app: not mounted; /srv/x: stack.lock unreadable"));
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    assert!(scratch(root.path()).is_empty(), "{:?}", scratch(root.path()));
    cleanup(root);
}

#[test]
fn a_dry_run_lists_candidates_and_changes_nothing() {
    let (root, req, entry) = installed();
    let parent = entry.dir.parent().unwrap();
    unsealed(parent, || fs::create_dir(parent.join(".stage-1-abcdefgh")).unwrap());
    let nothing = std::collections::BTreeSet::new();
    assert_eq!(kept(&collect(&aged(root.path(), 13), &nothing, true)), [Keep::Recent]);
    let c = collect(&aged(root.path(), 15), &nothing, true);
    assert_eq!((c.swept, c.removed.len(), c.kept.len()), (0, 1, 0));
    assert_eq!(c.removed[0].dir, entry.dir);
    assert_eq!(scratch(root.path()), [".stage-1-abcdefgh"], "nothing swept, no lease file made");
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    // A lease held does not change what a dry run lists: it takes no lock.
    let (_, lease) = store(root.path()).lease(&req, Check::Lookup).unwrap().unwrap();
    set_mtime(&lease_file(&entry), SystemTime::now() - Duration::from_secs(DAY));
    assert_eq!(collect(&aged(root.path(), 15), &nothing, true).removed.len(), 1);
    drop(lease);
    cleanup(root);
}

/// The collection a test runs in its child process; does nothing in a normal run. It exits at
/// [`Point::Removing`], as a kill would leave it: the entry unsealed, both locks dropped.
#[test]
#[ignore = "run by a_collection_killed_after_unsealing_leaves_an_entry_the_next_one_removes as its child process"]
fn child_collect() {
    let Some(root) = std::env::var_os("STACK_STORE_TEST_COLLECT_ROOT") else { return };
    let hook: Hook = Arc::new(|point| {
        if point == Point::Removing {
            std::process::exit(KILLED);
        }
    });
    let mut s = hooked(Path::new(&root), hook);
    s.skew = Duration::from_secs(15 * DAY);
    let _ = s.collect(&Collect { referenced: &std::collections::BTreeSet::new(), unavailable: Vec::new(), dry_run: false });
}

#[test]
fn a_collection_killed_after_unsealing_leaves_an_entry_the_next_one_removes() {
    let (root, req, entry) = installed();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "runtime::store::tests::child_collect", "--nocapture", "--test-threads=1"])
        .env("STACK_STORE_TEST_COLLECT_ROOT", root.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(KILLED), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(mode(&entry.dir), 0o755, "killed with the top directory unsealed");
    let err = store(root.path()).lookup(&req).unwrap_err();
    assert!(err.message.contains("it is not sealed read-only"), "{err:?}");
    // Its directory changed just now, but no look hands it out: the next pass removes it
    // without waiting fourteen days.
    let c = collect(&store(root.path()), &std::collections::BTreeSet::new(), false);
    assert_eq!((c.swept, c.removed.len(), c.kept.len()), (1, 1, 0), "the dead removal's trash lock is swept too");
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    assert!(scratch(root.path()).iter().all(|n| n.starts_with(ENTRY_LEASE)), "{:?}", scratch(root.path()));
    assert_eq!(store(root.path()).lookup(&req).unwrap(), None);
    cleanup(root);
}

/// The store at `root` on the real clock, with every entry's directory times read as `days` old
/// (the one time no test can set back); lease file times stay real.
fn entries_aged(root: &Path, days: u64) -> Store {
    let mut s = store(root);
    s.entry_times = Some(SystemTime::now() - Duration::from_secs(days * DAY));
    s
}

#[test]
fn the_touch_throttle_does_not_shorten_the_idle_window() {
    // Leased at T (touched), leased again at T + 59 minutes (not touched: within the hour), and
    // collected at T + 14 days: the last use was 13 days 23 hours ago, and the entry stays.
    let (root, req, entry) = installed();
    let nothing = std::collections::BTreeSet::new();
    drop(store(root.path()).lease(&req, Check::Lookup).unwrap().unwrap());
    set_mtime(&lease_file(&entry), SystemTime::now() - UNUSED - Duration::from_secs(30 * 60));
    assert_eq!(kept(&collect(&entries_aged(root.path(), 30), &nothing, false)), [Keep::Recent]);
    // Touched longer ago than both together: removed.
    set_mtime(&lease_file(&entry), SystemTime::now() - UNUSED - TOUCH_EVERY - Duration::from_secs(60));
    assert_eq!(collect(&entries_aged(root.path(), 30), &nothing, false).removed.len(), 1);
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    cleanup(root);
}

#[test]
fn a_lease_file_the_collection_makes_is_no_sign_of_use() {
    // Thirty days old, never leased: the collection makes the lease file to lock it, and the look
    // under the locks must not read that file's birth as a use.
    let (root, _req, entry) = installed();
    assert!(fs::symlink_metadata(lease_file(&entry)).is_err());
    let c = collect(&entries_aged(root.path(), 30), &std::collections::BTreeSet::new(), false);
    assert_eq!((c.removed.len(), kept(&c)), (1, vec![]));
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    cleanup(root);
}

#[test]
fn a_lease_taken_once_the_collection_made_the_lease_file_keeps_the_entry() {
    // A command leases the entry, touching the lease file the collection just made, and exits
    // before the collection locks it: the look under the locks sees the touch.
    let (root, req, entry) = installed();
    let (root_path, req_copy) = (root.path().to_path_buf(), req.clone());
    let hook: Hook = Arc::new(move |point| {
        if point == Point::Opened {
            drop(store(&root_path).lease(&req_copy, Check::Lookup).unwrap().unwrap());
        }
    });
    let mut s = hooked(root.path(), hook);
    s.entry_times = Some(SystemTime::now() - Duration::from_secs(30 * DAY));
    assert_eq!(kept(&collect(&s, &std::collections::BTreeSet::new(), false)), [Keep::Recent]);
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    cleanup(root);
}

/// A store whose looks, at `at`, first let a collection fifteen days ahead remove every entry.
fn raced_by_a_collection(root: &Path, at: Point) -> Store {
    let (root_path, done) = (root.to_path_buf(), Arc::new(AtomicBool::new(false)));
    let hook: Hook = Arc::new(move |point| {
        if point == at && !done.swap(true, Ordering::SeqCst) {
            assert_eq!(collect(&aged(&root_path, 15), &std::collections::BTreeSet::new(), false).removed.len(), 1);
        }
    });
    hooked(root, hook)
}

#[test]
fn a_look_racing_a_collection_finds_nothing_rather_than_corruption() {
    // The entry is collected after the look found it sealed and before it read the receipt.
    let (root, req, entry) = installed();
    assert_eq!(raced_by_a_collection(root.path(), Point::Looked).lookup(&req).unwrap(), None);
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    cleanup(root);
    // After the receipt, before the tree is compared with the manifest.
    let (root, req, _entry) = installed();
    assert_eq!(raced_by_a_collection(root.path(), Point::Verifying).verify(&req).unwrap(), None);
    cleanup(root);
    // The directory there without its receipt is still corruption.
    let (root, req, entry) = installed();
    unsealed(&entry.dir, || fs::remove_file(entry.dir.join(RECEIPT)).unwrap());
    let err = store(root.path()).lookup(&req).unwrap_err();
    assert!(err.code == "artifact_mismatch" && err.message.contains("its receipt"), "{err:?}");
    cleanup(root);
}

#[test]
fn an_entry_renamed_to_trash_is_removed_even_if_deleting_the_trash_fails() {
    let (root, _req, entry) = installed();
    let parent = entry.dir.parent().unwrap().to_path_buf();
    let parent_in_hook = parent.clone();
    // The version directory made read-only once the entry is in trash: the trash cannot go.
    let hook: Hook = Arc::new(move |point| {
        if point == Point::Trashed {
            chmod(&parent_in_hook, 0o555);
        }
    });
    let mut s = hooked(root.path(), hook);
    s.skew = Duration::from_secs(15 * DAY);
    let c = collect(&s, &std::collections::BTreeSet::new(), false);
    chmod(&parent, 0o755);
    assert_eq!((c.removed.len(), kept(&c)), (1, vec![]), "removed once renamed");
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    assert!(scratch(root.path()).iter().any(|n| n.starts_with(TRASH)), "{:?}", scratch(root.path()));
    // A later sweep takes the trash.
    assert_eq!(store(root.path()).sweep_staging().unwrap(), 1);
    assert!(scratch(root.path()).iter().all(|n| n.starts_with(ENTRY_LEASE)), "{:?}", scratch(root.path()));
    cleanup(root);
}

#[test]
fn a_sweep_that_fails_in_one_directory_does_not_stop_the_pass() {
    let (root, _req, entry) = installed();
    // Another tool's version directory holds a dead stage it cannot remove.
    let other = root.path().join("other/1.0");
    fs::create_dir_all(other.join(".stage-1-abcdefgh")).unwrap();
    fs::write(other.join(".stage-1-abcdefgh/file"), b"").unwrap();
    chmod(&other, 0o555);
    let c = collect(&aged(root.path(), 15), &std::collections::BTreeSet::new(), false);
    chmod(&other, 0o755);
    assert_eq!(c.removed.len(), 1, "{c:?}");
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    assert_eq!(c.sweep_failed.len(), 1, "{:?}", c.sweep_failed);
    assert!(c.sweep_failed[0].contains("other/1.0"), "{:?}", c.sweep_failed);
    cleanup(root);
}

/// Whether `file` is closed when its process executes another program.
fn close_on_exec(file: &fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: an open descriptor; `F_GETFD` reads its flags and changes nothing.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0);
    flags & libc::FD_CLOEXEC != 0
}

#[test]
fn a_lease_by_target_keeps_the_entry_past_fourteen_days_and_is_not_inherited() {
    // A supervisor told about an entry in a service's spec leases it for as long as the service
    // runs: a collection two months on keeps it, and drops it only once the lease is let go.
    let (root, req, entry) = installed();
    let nothing = std::collections::BTreeSet::new();
    let s = store(root.path());
    let target = s.lease_target(&entry);
    assert_eq!(
        (target.store.as_path(), target.tool.as_str(), target.version.as_str(), target.name.as_str(), target.key.as_str()),
        (root.path(), "demo", "1.0.0", entry.dir.file_name().unwrap().to_str().unwrap(), entry.receipt.key.as_str())
    );
    let json = serde_json::to_string(&target).unwrap();
    assert_eq!(serde_json::from_str::<LeaseTarget>(&json).unwrap(), target, "it travels in a spec file");

    let lease = Store::open(target.store.clone()).lease_entry(&target).unwrap().expect("the entry is there");
    assert!(close_on_exec(&lease._file), "a service the supervisor starts does not inherit the lease");
    set_mtime(&lease_file(&entry), SystemTime::now() - Duration::from_secs(60 * DAY));
    assert_eq!(kept(&collect(&aged(root.path(), 60), &nothing, false)), [Keep::Leased]);
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    drop(lease);

    wait_for_release(&lease_file(&entry));
    let c = collect(&entries_aged(root.path(), 60), &nothing, false);
    assert_eq!(c.removed.len(), 1, "collected once the lease is let go: {:?}", kept(&c));
    // Gone, or never there: no lease, and nothing made.
    assert!(s.lease_entry(&target).unwrap().is_none());
    assert!(fs::symlink_metadata(&entry.dir).is_err());
    let mut elsewhere = target.clone();
    elsewhere.version = "2.0.0".into();
    assert!(s.lease_entry(&elsewhere).unwrap().is_none());
    assert!(fs::symlink_metadata(root.path().join("demo/2.0.0")).is_err(), "nothing is made for an absent entry");
    cleanup(root);
}

#[test]
fn a_command_and_a_supervisor_hand_an_entry_over_without_a_gap() {
    // The command that starts a service holds its own lease until the supervisor holds one too;
    // at every point in between at least one is held, and a collection keeps the entry.
    let (root, req, entry) = installed();
    let nothing = std::collections::BTreeSet::new();
    let s = store(root.path());
    let (_, command) = s.lease(&req, Check::Lookup).unwrap().unwrap();
    set_mtime(&lease_file(&entry), SystemTime::now() - Duration::from_secs(60 * DAY));
    assert_eq!(kept(&collect(&entries_aged(root.path(), 60), &nothing, false)), [Keep::Leased]);
    let supervisor = s.lease_entry(&s.lease_target(&entry)).unwrap().unwrap();
    // (Its touch is a use; set back, so only the locks keep the entry.)
    set_mtime(&lease_file(&entry), SystemTime::now() - Duration::from_secs(60 * DAY));
    assert_eq!(kept(&collect(&entries_aged(root.path(), 60), &nothing, false)), [Keep::Leased], "both hold it");
    drop(command);
    set_mtime(&lease_file(&entry), SystemTime::now() - Duration::from_secs(60 * DAY));
    assert_eq!(kept(&collect(&entries_aged(root.path(), 60), &nothing, false)), [Keep::Leased], "the supervisor alone holds it");
    drop(supervisor);
    wait_for_release(&lease_file(&entry));
    assert_eq!(collect(&entries_aged(root.path(), 60), &nothing, false).removed.len(), 1);
    cleanup(root);
}

#[test]
fn a_lease_target_is_checked_as_a_request_is() {
    let (root, _req, entry) = installed();
    let s = store(root.path());
    let target = s.lease_target(&entry);
    let before = snapshot(root.path());

    // Names that are not plain store components, or not this entry's name for its key: refused
    // before anything is opened.
    let refusals: Vec<TargetChange> = vec![
        ("a parent tool", Box::new(|t| t.tool = "..".into())),
        ("a nested version", Box::new(|t| t.version = "1.0.0/../1.0.0".into())),
        ("a hidden version", Box::new(|t| t.version = ".lease".into())),
        ("a reserved tool", Box::new(|t| t.tool = "locks".into())),
        ("a name with a separator", Box::new(|t| t.name = format!("../{}", t.name))),
        ("a lock file's name", Box::new(|t| t.name = format!("{ENTRY_LOCK}{}", t.name))),
        ("a short key", Box::new(|t| t.key.truncate(16))),
        ("an uppercase key", Box::new(|t| t.key = t.key.to_ascii_uppercase())),
        ("a key the name does not start with", Box::new(|t| t.key = "f".repeat(64))),
        ("another store", Box::new(|t| t.store = t.store.join("elsewhere"))),
    ];
    for (label, change) in refusals {
        let mut bad = target.clone();
        change(&mut bad);
        let err = s.lease_entry(&bad).unwrap_err();
        assert_eq!(err.code, "store_refused", "{label}: {err:?}");
    }

    // The right name with another key: the receipt is for another entry.
    let mut other = target.clone();
    other.key = format!("{}{}", &target.key[..16], "0".repeat(48));
    assert_ne!(other.key, target.key);
    let err = s.lease_entry(&other).unwrap_err();
    assert_eq!((err.code, err.details[0]["reason"].as_str()), ("artifact_mismatch", Some("store_corrupted")), "{err:?}");
    assert!(err.message.contains("its receipt is for another entry"), "{}", err.message);
    assert_eq!(snapshot(root.path()), before, "refusals open and make nothing");

    // An entry made writable: refused under the lease, as a lookup refuses it.
    unsealed(&entry.dir, || {
        let err = s.lease_entry(&target).unwrap_err();
        assert_eq!(err.code, "artifact_mismatch", "{err:?}");
        assert!(err.message.contains("not sealed read-only"), "{}", err.message);
    });
    assert!(s.lease_entry(&target).unwrap().is_some(), "sealed again, it leases");

    // A link in place of the version directory or of the entry: refused, never followed.
    let outside = tempfile::tempdir().unwrap();
    let version = root.path().join("demo/1.0.0");
    let moved = replace_with_link(&version, outside.path());
    let err = s.lease_entry(&target).unwrap_err();
    assert_eq!(err.details[0]["reason"].as_str(), Some("store_corrupted"), "{err:?}");
    fs::remove_file(&version).unwrap();
    fs::rename(&moved, &version).unwrap();
    // (A link at another entry's name, to the real one: a sealed entry cannot be moved aside
    // on macOS before 26.)
    let mut linked = target.clone();
    linked.key = "e".repeat(64);
    linked.name = format!("macos-arm64-{}", &linked.key[..16]);
    std::os::unix::fs::symlink(&entry.dir, version.join(&linked.name)).unwrap();
    let err = s.lease_entry(&linked).unwrap_err();
    assert!(err.message.contains("it is not a directory"), "{}", err.message);
    assert!(!version.join(entry_lease(&linked.name)).exists(), "no lease file is made beside the link");
    assert!(s.lease_entry(&target).unwrap().is_some());
    cleanup(root);
}

#[test]
fn a_lease_target_whose_receipt_lists_artifacts_out_of_order_leases_nothing() {
    // An entry beside the installed one whose receipt names the same artifacts in another order,
    // under the key of that order: the request it gives is the installed entry's, but the target
    // names this one. Nothing is leased, and no lease file is made for either.
    let (root, _req, entry) = installed();
    let s = store(root.path());
    let mut identity = entry.receipt.identity.clone();
    identity.artifacts.reverse();
    assert_ne!(identity, entry.receipt.identity, "two artifacts, so another order");
    let key = key_of(&identity);
    let name = format!("{}-{}", identity.platform, &key[..16]);
    let dir = entry.dir.with_file_name(&name);
    fs::create_dir(&dir).unwrap();
    let receipt = Receipt { format: FORMAT.into(), key: key.clone(), identity, manifest: entry.receipt.manifest.clone() };
    fs::write(dir.join(RECEIPT), serde_json::to_vec(&receipt).unwrap()).unwrap();
    chmod(&dir.join(RECEIPT), 0o444);
    chmod(&dir, 0o555);
    let target = LeaseTarget { store: root.path().to_path_buf(), tool: "demo".into(), version: "1.0.0".into(), name: name.clone(), key };
    let err = s.lease_entry(&target).map(|l| l.is_some()).unwrap_err();
    assert_eq!((err.code, err.details[0]["reason"].as_str()), ("artifact_mismatch", Some("store_corrupted")), "{err:?}");
    assert!(err.message.contains("its receipt is for another entry"), "{}", err.message);
    assert!(!lease_file(&entry).exists(), "the installed entry is not leased");
    assert!(!dir.with_file_name(entry_lease(&name)).exists());
    cleanup(root);
}

#[test]
fn a_lease_taken_and_dropped_while_the_collection_makes_the_lease_file_keeps_the_entry() {
    // An aged, unreferenced entry no one ever leased: the collection makes its lease file. A
    // command that leases the entry and lets go the moment that file appears must count as a use
    // of it, so the look under the locks keeps the entry.
    let (root, req, entry) = installed();
    assert!(!lease_file(&entry).exists());
    let (root_path, req_copy, leases) = (root.path().to_path_buf(), req.clone(), Arc::new(AtomicUsize::new(0)));
    let leases_in_hook = leases.clone();
    let hook: Hook = Arc::new(move |point| {
        if point == Point::LeaseMade {
            drop(store(&root_path).lease(&req_copy, Check::Lookup).unwrap().unwrap());
            leases_in_hook.fetch_add(1, Ordering::SeqCst);
        }
    });
    let mut s = hooked(root.path(), hook);
    s.entry_times = Some(SystemTime::now() - Duration::from_secs(30 * DAY));
    assert_eq!(kept(&collect(&s, &std::collections::BTreeSet::new(), false)), [Keep::Recent]);
    assert_eq!(leases.load(Ordering::SeqCst), 1, "the collection made the lease file");
    assert_eq!(store(root.path()).verify(&req).unwrap().as_ref(), Some(&entry));
    cleanup(root);
}

#[test]
fn a_lease_target_names_its_store_by_an_absolute_path() {
    // Made by a command whose store root is relative (a relative STACK_DATA_DIR), the target
    // must still name the same store for a supervisor running in `/`.
    let (root, req, entry) = installed();
    let cwd = std::env::current_dir().unwrap();
    let relative = pathdiff_relative(root.path(), &cwd);
    assert!(relative.is_relative());
    let target = store(&relative).lease_target(&entry);
    assert!(target.store.is_absolute(), "{}", target.store.display());
    assert_eq!(target.store, cwd.join(&relative).components().collect::<PathBuf>());
    assert!(store(&target.store).lease_entry(&target).unwrap().is_some());
    // A target naming a relative store is refused, whatever it resolves to here.
    let mut relative_target = target.clone();
    relative_target.store = relative.clone();
    let err = store(&relative).lease_entry(&relative_target).map(|l| l.is_some()).unwrap_err();
    assert_eq!(err.code, "store_refused", "{err:?}");
    let _ = req;
    cleanup(root);
}

/// `path` relative to `base`, through `..` as far as needed.
fn pathdiff_relative(path: &Path, base: &Path) -> PathBuf {
    let (path, base): (Vec<_>, Vec<_>) = (path.components().collect(), base.components().collect());
    let common = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..base.len() {
        out.push("..");
    }
    for c in &path[common..] {
        out.push(c);
    }
    out
}

#[test]
fn a_skills_dir_is_in_the_key_only_when_given() {
    let main = artifact("https://example.invalid/demo.tar.gz".into(), b"demo");
    let base = lock_row(vec![main]);
    // None leaves the identity, its key and a receipt's bytes as they were before the field.
    let identity = serde_json::to_value(Identity::of(&base)).unwrap();
    assert!(identity.get("skills_dir").is_none(), "{identity}");
    let mut old = identity.clone();
    old.as_object_mut().unwrap().remove("skills_dir");
    assert_eq!(serde_json::from_value::<Identity>(old).unwrap(), Identity::of(&base), "a receipt written before skills_dir reads the same");
    let mut with = base.clone();
    with.skills_dir = Some("skills".into());
    assert_ne!(key(&with), key(&base));
    assert_eq!(serde_json::to_value(Identity::of(&with)).unwrap()["skills_dir"], "skills");
    let mut other = base.clone();
    other.skills_dir = Some("share/skills".into());
    assert_ne!(key(&other), key(&with));
    // Not a relative path to a directory below the entry: refused before anything is fetched.
    let store = Store::open(PathBuf::from("/store"));
    for bad in [".", "./.", "", "../skills", "/skills", "skills/../.."] {
        let mut req = base.clone();
        req.skills_dir = Some(bad.into());
        let err = store.entry_dir(&req).unwrap_err();
        assert_eq!(err.code, "store_refused", "{bad:?}: {err:?}");
        assert!(err.message.contains("skills_dir"), "{bad:?}: {}", err.message);
    }
}

#[test]
fn a_skills_dir_must_be_a_directory_in_what_the_artifacts_unpack() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("skills");
    let fixture = serve(ok(&body));
    let mut req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    // Missing, a file, and a link to a file.
    for bad in ["skills", "README", "bin/alias", "lib/data.txt/x"] {
        req.skills_dir = Some(bad.into());
        let err = store(root.path()).install(&req, Check::Lookup).unwrap_err();
        assert_eq!(err.code, "store_refused", "{bad}: {err:?}");
        assert!(err.message.contains(&format!("skills_dir {bad:?} is not a directory")), "{bad}: {}", err.message);
        assert!(scratch(root.path()).is_empty() && listing_unlocked(&root.path().join("demo/1.0.0")).is_empty(), "{bad}");
    }
    req.skills_dir = Some("lib".into());
    let entry = store(root.path()).install(&req, Check::Lookup).unwrap();
    assert_eq!(entry.receipt.identity.skills_dir.as_deref(), Some("lib"));
    assert_eq!(store(root.path()).verify(&req).unwrap().unwrap().dir, entry.dir);
    cleanup(root);
}

/// `tool_archive` with links that resolve to the archive's own top: `skills -> .` and
/// `lib/up -> ..`.
fn self_linked_archive() -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_size(5);
    header.set_mode(0o755);
    header.set_cksum();
    builder.append_data(&mut header, "pkg-1.0/bin/tool", &b"tool\n"[..]).unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_size(9);
    header.set_mode(0o644);
    header.set_cksum();
    builder.append_data(&mut header, "pkg-1.0/elsewhere/SKILL.md", &b"elsewhere"[..]).unwrap();
    for (path, target) in [("pkg-1.0/skills", "."), ("pkg-1.0/lib/up", "..")] {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        builder.append_link(&mut header, path, target).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[test]
fn a_skills_dir_that_resolves_to_the_entry_itself_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let body = self_linked_archive();
    let fixture = serve(ok(&body));
    let mut req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    for bad in ["skills", "lib/up", "skills/."] {
        req.skills_dir = Some(bad.into());
        let err = store(root.path()).install(&req, Check::Lookup).unwrap_err();
        assert_eq!(err.code, "store_refused", "{bad}: {err:?}");
        assert!(err.message.contains(&format!("skills_dir {bad:?} is not a directory")), "{bad}: {}", err.message);
        assert!(scratch(root.path()).is_empty() && listing_unlocked(&root.path().join("demo/1.0.0")).is_empty(), "{bad}");
    }
    // A directory below the top, reached through the self link, is fine.
    req.skills_dir = Some("skills/elsewhere".into());
    store(root.path()).install(&req, Check::Lookup).unwrap();
    cleanup(root);
}

#[test]
fn a_download_origin_moves_the_download_and_nothing_else() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("origin");
    let fixture = RedirectFixture::spawn({
        let body = body.clone();
        move |_, mut stream, _| {
            use std::io::Write;
            let _ = stream.write_all(&ok(&body));
        }
    });
    let req = lock_row(vec![artifact("https://example.invalid/releases/demo.tar.gz".into(), &body)]);
    let origin = url::Url::parse(&format!("http://{}", fixture.addr)).unwrap();
    let entry = Store::open(root.path().to_path_buf()).with_download_origin(origin).install(&req, Check::Lookup).unwrap();
    assert_eq!(fixture.served(), 1);
    // The receipt and key name the lock's URL, so a store without the origin finds the entry.
    assert_eq!(entry.receipt.identity.artifacts[0].url, "https://example.invalid/releases/demo.tar.gz");
    assert_eq!(entry.receipt.key, key(&req));
    assert_eq!(Store::open(root.path().to_path_buf()).lookup(&req).unwrap().unwrap().dir, entry.dir);
    cleanup(root);
}

#[test]
fn a_download_origin_follows_no_redirect() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("redirect");
    let fixture = RedirectFixture::spawn({
        let body = body.clone();
        move |n, mut stream, _| {
            use std::io::Write;
            let _ = if n == 0 { stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /elsewhere.tar.gz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n") } else { stream.write_all(&ok(&body)) };
        }
    });
    let req = lock_row(vec![artifact("https://example.invalid/demo.tar.gz".into(), &body)]);
    let origin = url::Url::parse(&format!("http://{}", fixture.addr)).unwrap();
    let err = Store::open(root.path().to_path_buf()).with_download_origin(origin).install(&req, Check::Lookup).unwrap_err();
    assert_eq!(err.code, "store_failed", "{err:?}");
    assert_eq!(fixture.served(), 1, "the redirect was followed");
    assert!(listing_unlocked(&root.path().join("demo/1.0.0")).is_empty());
    cleanup(root);
}

/// A receipt and key written by Stack at `fe504421`, before `skills_dir` joined the identity:
/// an entry without one must keep its key and read its old receipt byte for byte, or every
/// existing store entry would be orphaned.
#[test]
fn an_entry_without_skills_dir_keeps_the_key_it_had_before_the_field() {
    const RECEIPT_AT_FE504421: &str = r#"{"format":"stack-store-1","key":"eff59d61d2413c3266f80d3eedff7c82c507e7c0784d5ffdb738976c3e6b580c","identity":{"tool":"demo","version":"1.0.0","platform":"macos-arm64","bin":["bin"],"artifacts":[{"url":"https://example.invalid/demo-1.0.0.tar.gz","sha256":"abababababababababababababababababababababababababababababababab","size":1234,"format":"tar.gz","role":"main","strip":1,"include":[]}]},"manifest":{"sha256":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","size":42,"entries":3}}"#;
    let req = Request {
        tool: "demo".into(),
        version: "1.0.0".into(),
        platform: "macos-arm64".into(),
        bin: vec!["bin".into()],
        skills_dir: None,
        artifacts: vec![Artifact { url: "https://example.invalid/demo-1.0.0.tar.gz".into(), sha256: "ab".repeat(32), size: 1234, format: Format::TarGz, role: Role::Main, strip: 1, include: Vec::new(), name: None }],
    };
    assert_eq!(key(&req), "eff59d61d2413c3266f80d3eedff7c82c507e7c0784d5ffdb738976c3e6b580c");
    let old: Receipt = serde_json::from_str(RECEIPT_AT_FE504421).unwrap();
    assert_eq!(old.identity, Identity::of(&req));
    assert_eq!(old.key, key(&req));
    let rewritten = Receipt { format: FORMAT.into(), key: key(&req), identity: Identity::of(&req), manifest: old.manifest.clone() };
    assert_eq!(serde_json::to_string(&rewritten).unwrap(), RECEIPT_AT_FE504421);
}
