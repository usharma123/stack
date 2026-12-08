use super::*;
use crate::runtime::testutil::{ok, plain_http, serve, RedirectFixture};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

type Hook = Box<dyn Fn(&Path)>;
/// A change to a request, named for the assertion that fails.
type Change = (&'static str, Box<dyn Fn(&mut Request)>);

thread_local! {
    /// Run in `build` just before the finished tree is renamed into place, on this thread.
    static BEFORE_PUBLISH: RefCell<Option<Hook>> = RefCell::new(None);
}

pub(super) fn before_publish(dir: &Path) {
    BEFORE_PUBLISH.with(|hook| {
        if let Some(hook) = &*hook.borrow() {
            hook(dir)
        }
    });
}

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
    Artifact { url, sha256: crate::hash::sha256_hex(body), size: body.len() as u64, format: Format::TarGz, strip: 1, include: Vec::new() }
}

/// A request as a stack.lock row would make it. (Not `request`: the error registry's source scan
/// reads a call of that name as one given an error code.)
fn lock_row(artifacts: Vec<Artifact>) -> Request {
    Request { tool: "demo".into(), version: "1.0.0".into(), platform: "macos-arm64".into(), bin: vec!["bin".into()], artifacts }
}

fn store(root: &Path) -> Store {
    Store::open(root.to_path_buf()).with_download_config(plain_http())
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

/// Removes a store root, read-only entries included.
fn cleanup(root: tempfile::TempDir) {
    remove_forcibly(root.path()).unwrap();
    drop(root);
}

#[test]
fn an_install_downloads_unpacks_seals_and_publishes_one_entry() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("one");
    let fixture = serve(ok(&body));
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    let store = store(root.path());
    assert_eq!(store.lookup(&req).unwrap(), None, "nothing is installed yet");

    let entry = store.install(&req).unwrap();
    let key = key(&req);
    assert_eq!(entry.dir, root.path().join(format!("demo/1.0.0/macos-arm64-{}", &key[..16])));
    assert_eq!(entry.bin, vec![entry.dir.join("bin")]);
    assert_eq!(fs::read(entry.dir.join("bin/alias")).unwrap(), b"#!/bin/sh\necho one\n");
    let mode = |rel: &str| fs::symlink_metadata(entry.dir.join(rel)).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(""), mode("bin"), mode("bin/tool"), mode("lib/data.txt"), mode(RECEIPT)), (0o555, 0o555, 0o555, 0o444, 0o444), "read-only");
    assert_eq!(fs::read_link(entry.dir.join("bin/alias")).unwrap(), Path::new("tool"));
    let receipt: Receipt = serde_json::from_slice(&fs::read(entry.dir.join(RECEIPT)).unwrap()).unwrap();
    assert_eq!(receipt, entry.receipt);
    assert_eq!((receipt.key.as_str(), receipt.bin.as_slice(), receipt.artifacts.as_slice()), (key.as_str(), req.bin.as_slice(), req.artifacts.as_slice()));
    assert_eq!(receipt.tree_digest, tree_digest(&entry.dir).unwrap().0);

    // Found again, checked, without another download.
    assert_eq!(store.lookup(&req).unwrap().as_ref(), Some(&entry));
    assert_eq!(store.install(&req).unwrap(), entry);
    assert_eq!(fixture.served(), 1);
    // Only the entry, its lock and the store's own directories are left.
    assert!(listing(&root.path().join(STAGING)).is_empty(), "{:?}", listing(&root.path().join(STAGING)));
    assert_eq!(listing(&root.path().join(LOCKS)), [format!("demo-1.0.0-macos-arm64-{}.lock", &key[..16]), STAGING_LOCK.to_string()]);
    cleanup(root);
}

#[test]
fn a_reader_never_sees_a_partial_entry() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("partial");
    let fixture = serve(ok(&body));
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    let checked = Arc::new(AtomicBool::new(false));
    let seen = checked.clone();
    let reader = store(root.path());
    let req_in_hook = req.clone();
    BEFORE_PUBLISH.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |dir: &Path| {
            // The whole tree, receipt included, is in staging; the entry is not there.
            assert!(!dir.exists());
            assert_eq!(reader.lookup(&req_in_hook).unwrap(), None);
            let staged = listing(&reader.root().join(STAGING));
            assert!(staged.iter().any(|p| p.ends_with(&format!("tree/{RECEIPT}"))), "{staged:?}");
            seen.store(true, Ordering::SeqCst);
        }))
    });
    let entry = store(root.path()).install(&req);
    BEFORE_PUBLISH.with(|hook| *hook.borrow_mut() = None);
    entry.unwrap();
    assert!(checked.load(Ordering::SeqCst));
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
        let err = store(root.path()).install(&req).unwrap_err();
        assert_eq!(err.code, "artifact_mismatch", "{label}: {err:?}");
        assert!(err.message.contains("differs from stack.lock"), "{label}: {}", err.message);
        assert!(listing(&root.path().join(STAGING)).is_empty(), "{label}: {:?}", listing(&root.path().join(STAGING)));
        assert!(!root.path().join("demo").exists(), "{label}: no entry, not even its parents");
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
    let err = store(root.path()).install(&lock_row(vec![artifact(format!("http://{}/a.tar.gz", fixture.addr), &hostile)])).unwrap_err();
    assert_eq!(err.code, "install_failed", "{err:?}");
    assert!(err.message.contains("absolute target"), "{}", err.message);

    let body = tool_archive("nobin");
    let fixture = serve(ok(&body));
    let mut req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    req.bin = vec!["sbin".into()];
    let err = store(root.path()).install(&req).unwrap_err();
    assert!(err.message.contains("bin \"sbin\" is not in what its artifacts unpack"), "{}", err.message);
    req.bin = vec!["../bin".into()];
    assert!(store(root.path()).install(&req).unwrap_err().message.contains("not a relative path"));
    assert!(listing(&root.path().join(STAGING)).is_empty());
    assert!(!root.path().join("demo").exists());
    cleanup(root);
}

#[test]
fn eight_concurrent_installs_extract_once_and_share_the_entry() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("eight");
    let slow = body.clone();
    // Slow enough that the installs overlap: the first holds the lock while the rest wait.
    let fixture = RedirectFixture::spawn(move |_, mut stream, stop| {
        use std::io::Write;
        let _ = stop.recv_timeout(Duration::from_millis(300));
        let _ = stream.write_all(&ok(&slow));
    });
    let req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)]);
    let dir = store(root.path()).entry_dir(&req).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let (done, root, req, dir) = (done.clone(), root.path().to_path_buf(), req.clone(), dir.clone());
        std::thread::spawn(move || {
            let mut whole = 0;
            while !done.load(Ordering::SeqCst) {
                // Whenever the entry is there, it is whole: its receipt and every file.
                if dir.exists() {
                    let entry = store(&root).lookup(&req).unwrap().expect("an entry that exists is complete");
                    assert!(entry.dir.join("bin/tool").is_file() && entry.dir.join(RECEIPT).is_file());
                    whole += 1;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            whole
        })
    };
    let installs: Vec<_> = (0..8)
        .map(|_| {
            let (root, req) = (root.path().to_path_buf(), req.clone());
            std::thread::spawn(move || store(&root).install(&req).unwrap())
        })
        .collect();
    let entries: Vec<Entry> = installs.into_iter().map(|t| t.join().unwrap()).collect();
    done.store(true, Ordering::SeqCst);
    watcher.join().unwrap();
    assert_eq!(fixture.served(), 1, "downloaded and unpacked once");
    assert!(entries.iter().all(|e| *e == entries[0] && e.dir == dir), "{entries:?}");
    assert!(listing(&root.path().join(STAGING)).is_empty());
    cleanup(root);
}

/// Runs [`child_install`] in a new process of this test binary.
fn child(root: &Path, url: &str, body: &[u8]) -> std::process::Child {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "runtime::store::tests::child_install", "--nocapture", "--test-threads=1"])
        .env("STACK_STORE_TEST_ROOT", root)
        .env("STACK_STORE_TEST_URL", url)
        .env("STACK_STORE_TEST_SHA256", crate::hash::sha256_hex(body))
        .env("STACK_STORE_TEST_SIZE", body.len().to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

/// The install a two-process test runs in its child; does nothing in a normal run.
#[test]
#[ignore = "run by the two-process store tests as their child process"]
fn child_install() {
    let Some(root) = std::env::var_os("STACK_STORE_TEST_ROOT") else { return };
    let var = |name: &str| std::env::var(name).unwrap();
    let a = Artifact {
        url: var("STACK_STORE_TEST_URL"),
        sha256: var("STACK_STORE_TEST_SHA256"),
        size: var("STACK_STORE_TEST_SIZE").parse().unwrap(),
        format: Format::TarGz,
        strip: 1,
        include: Vec::new(),
    };
    let entry = store(Path::new(&root)).install(&lock_row(vec![a])).unwrap();
    println!("ENTRY={}", entry.dir.display());
}

#[test]
fn installs_in_two_processes_extract_once_and_share_the_entry() {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("two");
    let slow = body.clone();
    let fixture = RedirectFixture::spawn(move |_, mut stream, stop| {
        use std::io::Write;
        let _ = stop.recv_timeout(Duration::from_millis(500));
        let _ = stream.write_all(&ok(&slow));
    });
    let url = format!("http://{}/demo.tar.gz", fixture.addr);
    let other = child(root.path(), &url, &body);
    let here = store(root.path()).install(&lock_row(vec![artifact(url, &body)])).unwrap();
    let out = other.wait_with_output().unwrap();
    assert!(out.status.success(), "{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The harness prints its own text on the same line.
    let theirs = stdout.split("ENTRY=").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_else(|| panic!("{stdout}"));
    assert_eq!(Path::new(theirs), here.dir);
    assert_eq!(fixture.served(), 1, "downloaded and unpacked once across both processes");
    assert!(listing(&root.path().join(STAGING)).is_empty());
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
    let mut killed = child(root.path(), &format!("http://{}/demo.tar.gz", stalled.addr), &body);
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while stalled.served() == 0 {
        assert!(std::time::Instant::now() < deadline, "the child never asked for the archive");
        std::thread::sleep(Duration::from_millis(10));
    }
    killed.kill().unwrap();
    killed.wait().unwrap();
    drop(stalled);
    let left = listing(&root.path().join(STAGING));
    assert_eq!(left.iter().filter(|p| p.ends_with(".lock")).count(), 1, "{left:?}");
    assert!(left.iter().any(|p| !p.ends_with(".lock") && !p.contains('/')), "the killed install's directory: {left:?}");

    // A live install's staging, held by this test, is left alone.
    let live = Staging::new(root.path()).unwrap();
    let fixture = serve(ok(&body));
    let entry = store(root.path()).install(&lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body)])).unwrap();
    assert!(entry.dir.join("bin/tool").is_file());
    let mut left = listing(&root.path().join(STAGING));
    left.retain(|p| !p.contains('/'));
    let live_name = live.dir.file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(left, [live_name.clone(), format!("{live_name}.lock")], "only the live staging is left");
    drop(live);
    assert!(listing(&root.path().join(STAGING)).is_empty());
    cleanup(root);
}

#[test]
fn staging_without_a_live_holder_is_swept() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join(STAGING);
    fs::create_dir_all(root.path().join(LOCKS)).unwrap();
    fs::create_dir_all(staging.join("1-dead/tree/sub")).unwrap();
    fs::write(staging.join("1-dead/tree/sub/file"), "x").unwrap();
    // As an install killed after sealing leaves it: read-only.
    seal(&staging.join("1-dead/tree"), false).unwrap();
    fs::write(staging.join("1-dead.lock"), "").unwrap();
    // A directory whose lock file is gone, and a lock file whose directory is.
    fs::create_dir_all(staging.join("2-orphan")).unwrap();
    fs::write(staging.join("3-gone.lock"), "").unwrap();
    let live = Staging::new(root.path()).unwrap();
    assert_eq!(store(root.path()).sweep_staging().unwrap(), 3);
    let live_name = live.dir.file_name().unwrap().to_string_lossy().to_string();
    assert_eq!(listing(&staging), [live_name.clone(), format!("{live_name}.lock")]);
    drop(live);
    cleanup(root);
}

/// A fresh install of a raw executable at the entry's top level and of a tool archive, to
/// tamper with.
fn installed() -> (tempfile::TempDir, Request, Entry) {
    let root = tempfile::tempdir().unwrap();
    let body = tool_archive("tamper");
    let raw = b"\x7fELF raw".to_vec();
    let fixture = serve(ok(&body));
    let raw_fixture = serve(ok(&raw));
    let mut raw_artifact = artifact(format!("http://{}/demo-raw", raw_fixture.addr), &raw);
    raw_artifact.format = Format::Bin;
    raw_artifact.strip = 0;
    let mut req = lock_row(vec![artifact(format!("http://{}/demo.tar.gz", fixture.addr), &body), raw_artifact]);
    req.bin = vec!["bin".into(), ".".into()];
    let entry = store(root.path()).install(&req).unwrap();
    assert!(entry.dir.join("demo").is_file(), "the raw executable is named after its tool");
    (root, req, entry)
}

fn writable(path: &Path) {
    let mode = fs::symlink_metadata(path).unwrap().permissions().mode();
    fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200)).unwrap();
}

#[test]
fn an_entry_changed_after_install_is_refused_and_nothing_is_returned() {
    type Tamper = fn(&Path);
    let cases: &[(&str, Tamper)] = &[
        ("corrupted in place, mode and times put back", |dir| {
            let file = dir.join("lib/data.txt");
            let before = fs::metadata(&file).unwrap();
            writable(&file);
            fs::write(&file, b"DATA").unwrap();
            let mtime = std::time::SystemTime::UNIX_EPOCH + Duration::new(before.mtime() as u64, before.mtime_nsec() as u32);
            fs::OpenOptions::new().write(true).open(&file).unwrap().set_modified(mtime).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        }),
        ("a file added at the top", |dir| {
            writable(dir);
            fs::write(dir.join("extra"), b"x").unwrap();
        }),
        ("a file deleted from the top", |dir| {
            writable(dir);
            fs::remove_file(dir.join("demo")).unwrap();
        }),
        ("a file deleted below", |dir| {
            writable(&dir.join("lib"));
            fs::remove_file(dir.join("lib/data.txt")).unwrap();
        }),
        ("a file chmod-ed", |dir| {
            fs::set_permissions(dir.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
        }),
        ("a link replaced", |dir| {
            writable(&dir.join("bin"));
            fs::remove_file(dir.join("bin/alias")).unwrap();
            std::os::unix::fs::symlink("/bin/sh", dir.join("bin/alias")).unwrap();
        }),
        ("the receipt removed", |dir| {
            writable(dir);
            fs::remove_file(dir.join(RECEIPT)).unwrap();
        }),
    ];
    for (label, tamper) in cases {
        let (root, req, entry) = installed();
        tamper(&entry.dir);
        for result in [store(root.path()).lookup(&req).map(|e| e.map(|_| ())), store(root.path()).install(&req).map(|_| Some(()))] {
            let err = result.unwrap_err();
            assert_eq!(err.code, "artifact_mismatch", "{label}: {err:?}");
            assert_eq!(err.details[0]["reason"], "store_corrupted", "{label}: {err:?}");
            assert!(err.message.contains("nothing from it was used"), "{label}: {}", err.message);
        }
        cleanup(root);
    }
}

#[test]
fn a_receipt_for_another_key_is_refused() {
    let (root, req, entry) = installed();
    let mut receipt = entry.receipt.clone();
    receipt.key = "0".repeat(64);
    writable(&entry.dir);
    writable(&entry.dir.join(RECEIPT));
    fs::write(entry.dir.join(RECEIPT), serde_json::to_string(&receipt).unwrap()).unwrap();
    let err = store(root.path()).lookup(&req).unwrap_err();
    assert_eq!(err.code, "artifact_mismatch");
    assert!(err.message.contains("another lock entry"), "{}", err.message);
    cleanup(root);
}

#[test]
fn every_artifact_field_platform_and_bin_is_in_the_key() {
    let base = lock_row(vec![
        Artifact { url: "https://example.invalid/a.tar.gz".into(), sha256: "a".repeat(64), size: 10, format: Format::TarGz, strip: 1, include: Vec::new() },
        Artifact { url: "https://example.invalid/b".into(), sha256: "b".repeat(64), size: 20, format: Format::Bin, strip: 0, include: Vec::new() },
    ]);
    let store = Store::open(PathBuf::from("/store"));
    let dir = store.entry_dir(&base).unwrap();
    let changed: Vec<Change> = vec![
        ("sha256", Box::new(|r| r.artifacts[0].sha256 = "c".repeat(64))),
        ("url", Box::new(|r| r.artifacts[0].url.push('x'))),
        ("size", Box::new(|r| r.artifacts[0].size += 1)),
        ("format", Box::new(|r| r.artifacts[1].format = Format::TarGz)),
        ("strip", Box::new(|r| r.artifacts[0].strip = 2)),
        ("include", Box::new(|r| r.artifacts[0].include = vec!["bin".into()])),
        ("platform", Box::new(|r| r.platform = "linux-x64".into())),
        ("bin", Box::new(|r| r.bin = vec!["sbin".into()])),
        ("bin order", Box::new(|r| r.bin = vec!["bin".into(), ".".into()])),
        ("another artifact", Box::new(|r| r.artifacts.truncate(1))),
    ];
    for (label, change) in changed {
        let mut req = base.clone();
        change(&mut req);
        assert_ne!(store.entry_dir(&req).unwrap(), dir, "{label}");
    }
    // The same artifacts listed in another order are the same entry.
    let mut reordered = base.clone();
    reordered.artifacts.reverse();
    assert_eq!(store.entry_dir(&reordered).unwrap(), dir);
}

#[test]
fn a_different_artifact_digest_installs_a_different_entry() {
    let root = tempfile::tempdir().unwrap();
    let (one, two) = (tool_archive("first"), tool_archive("second"));
    let (f1, f2) = (serve(ok(&one)), serve(ok(&two)));
    let first = store(root.path()).install(&lock_row(vec![artifact(format!("http://{}/demo.tar.gz", f1.addr), &one)])).unwrap();
    // The same URL serving other bytes, recorded with their digest: a new entry, not the old.
    let mut a = artifact(format!("http://{}/demo.tar.gz", f1.addr), &two);
    a.url = format!("http://{}/demo.tar.gz", f2.addr);
    let second = store(root.path()).install(&lock_row(vec![a])).unwrap();
    assert_ne!(first.dir, second.dir);
    assert_eq!(fs::read(second.dir.join("bin/tool")).unwrap(), b"#!/bin/sh\necho second\n");
    assert_eq!(fs::read(first.dir.join("bin/tool")).unwrap(), b"#!/bin/sh\necho first\n");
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
    assert!(listing(&root.path().join(STAGING)).is_empty());
    assert!(store.entries().unwrap().is_empty());
    cleanup(root);
}

#[test]
fn requests_with_unsafe_names_are_refused() {
    let store = Store::open(PathBuf::from("/store"));
    let base = lock_row(vec![Artifact { url: "https://example.invalid/a".into(), sha256: "a".repeat(64), size: 1, format: Format::Bin, strip: 0, include: Vec::new() }]);
    let cases: Vec<Change> = vec![
        ("tool with a slash", Box::new(|r| r.tool = "a/b".into())),
        ("dot-dot version", Box::new(|r| r.version = "..".into())),
        ("hidden platform", Box::new(|r| r.platform = ".x".into())),
        ("reserved tool", Box::new(|r| r.tool = "staging".into())),
        ("no artifacts", Box::new(|r| r.artifacts.clear())),
        ("uppercase digest", Box::new(|r| r.artifacts[0].sha256 = "A".repeat(64))),
        ("raw executable with strip", Box::new(|r| r.artifacts[0].strip = 1)),
        ("absolute bin", Box::new(|r| r.bin = vec!["/bin".into()])),
    ];
    for (label, change) in cases {
        let mut req = base.clone();
        change(&mut req);
        let err = store.entry_dir(&req).unwrap_err();
        assert_eq!(err.code, "install_failed", "{label}: {err:?}");
    }
}
