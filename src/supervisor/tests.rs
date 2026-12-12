use super::*;
use std::cell::RefCell;
use std::os::unix::process::CommandExt;

#[test]
fn a_warm_argument_in_the_pin_slot_is_refused_however_it_is_encoded() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    for first in [OsString::from("warm=60000,4242"), OsString::from_vec(b"warm=\xff".to_vec())] {
        let args = [OsString::from("postgres"), OsString::from("/nonexistent/data"), OsString::from("5432"), first];
        assert_eq!(main_preset(&args), 2, "usage, before any probe or data directory");
    }
    assert!(!Path::new("/nonexistent/data").exists());
}

#[test]
fn a_warm_argument_needs_a_bounded_budget_and_a_parent() {
    assert_eq!(parse_warm("60000,4242"), Ok((Duration::from_secs(60), 4242)));
    assert_eq!(parse_warm("600000,4242").map(|w| w.0), Ok(WARM_MAX));
    // An install that is its namespace's init.
    assert_eq!(parse_warm("60000,1"), Ok((Duration::from_secs(60), 1)));
    for bad in ["", "60000", "x,4242", "-1,4242", "0,4242", "600001,4242", "18446744073709551616,4242", "60000,", "60000,0", "60000,-5", "60000,x"] {
        assert!(parse_warm(bad).is_err(), "{bad:?} is refused");
    }
}

type SeamHook = Box<dyn FnMut(&str)>;

thread_local! {
    /// Run at each named point of a recovering shutdown (see `seam`).
    static EVIDENCE_SEAM: RefCell<Option<SeamHook>> = RefCell::new(None);
}

pub(super) fn at_evidence_seam(at: &'static str) {
    EVIDENCE_SEAM.with(|seam| {
        if let Some(hook) = seam.borrow_mut().as_mut() {
            hook(at);
        }
    });
}

/// A spec and state of the checkout at `project` with `token`: `web` asked to run, its
/// process (if any) and the supervisor's as given, and the state naming its checkout.
fn record(project: &str, token: &str, process: Option<Proc>, supervisor: Option<Proc>, applied: u64) -> (Spec, State) {
    let service = ServiceSpec {
        argv: vec!["true".into()],
        env: IndexMap::new(),
        cwd: PathBuf::from("/"),
        port: 20001,
        ready: Ready::Spawned,
        stop_signal: libc::SIGTERM,
        data_dir: None,
        retries: 0,
        want: true,
        start_seq: 1,
    };
    let spec = Spec { revision: applied.max(1), shutdown: false, project: Some(project.into()), project_at: Default::default(), token: Some(token.into()), services: IndexMap::from([("web".to_string(), service)]) };
    let instance = Instance {
        status: if process.is_some() { "running" } else { "stopped" }.into(),
        group: process.as_ref().map(|p| p.pid),
        process,
        port: 20001,
        data_dir: None,
        stop_signal: libc::SIGTERM,
        started_at_ms: 0,
        exit: None,
        restarts: 0,
    };
    let state = State {
        supervisor,
        applied,
        services: IndexMap::from([("web".to_string(), instance)]),
        project: Some(project.into()),
        token: Some(token.into()),
    };
    (spec, state)
}

fn write(dir: &Path, (spec, state): &(Spec, State)) {
    fs::write(spec_path(dir), serde_json::to_vec(spec).unwrap()).unwrap();
    fs::write(state_path(dir), serde_json::to_vec(state).unwrap()).unwrap();
}

fn files(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    (fs::read(spec_path(dir)).unwrap(), fs::read(state_path(dir)).unwrap())
}

/// A child in a process group of its own: `sleep`, or one that ignores SIGHUP.
fn child(ignore_hup: bool) -> std::process::Child {
    let script = if ignore_hup { "trap '' HUP; exec sleep 30" } else { "exec sleep 30" };
    let child = std::process::Command::new("sh").args(["-c", script]).process_group(0).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    child
}

fn stop(mut child: std::process::Child) -> bool {
    let alive = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    alive
}

fn mine() -> (Vec<String>, PathBuf) {
    (vec!["web".to_string()], PathBuf::from("/checkouts/mine"))
}

/// Run a recovering shutdown of `/checkouts/mine` with `at` swapping in `foreign`.
fn recover_swapping(dir: &Path, at: &'static str, foreign: (Spec, State)) -> Result<()> {
    let target = dir.to_path_buf();
    let mut foreign = Some(foreign);
    EVIDENCE_SEAM.with(|seam| {
        *seam.borrow_mut() = Some(Box::new(move |point| {
            if point == at {
                if let Some(foreign) = foreign.take() {
                    write(&target, &foreign);
                }
            }
        }))
    });
    let (asked, project) = mine();
    let result = shutdown_accounted(dir, &Expected { project: &project, token: "mine-token", asked: &asked });
    EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = None);
    result
}

fn refused(result: Result<()>, at: &str) {
    let e = result.expect_err(at);
    assert_eq!(e.code, "state_invalid", "{at}: {e:?}");
    assert!(e.message.contains("not this checkout's") || e.message.contains("does not name this checkout") || e.message.contains("was replaced"), "{at}: {e:?}");
}

#[test]
fn records_are_written_versioned_and_unversioned_ones_read_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let (spec, state) = record("/checkouts/mine", "mine-token", None, None, 3);
    // Unversioned, as Stack 0.1.24 and its supervisors (still running after an upgrade) write.
    write(dir.path(), &(spec.clone(), state.clone()));
    assert_eq!(read_spec(dir.path()).unwrap(), Some(spec.clone()));
    assert_eq!(read_state(dir.path()).unwrap(), Some(state.clone()));
    assert_eq!(read_spec_identified(dir.path()).unwrap().0, spec);
    // What this Stack writes says its version first, and reads back as it was.
    write_state(dir.path(), &state).unwrap();
    let written: serde_json::Value = serde_json::from_slice(&fs::read(state_path(dir.path())).unwrap()).unwrap();
    assert_eq!(written.as_object().unwrap().keys().next().map(String::as_str), Some("schema_version"));
    assert_eq!(written["schema_version"], SCHEMA_VERSION);
    assert_eq!(read_state(dir.path()).unwrap(), Some(state.clone()));
    let bytes = record_bytes(&spec);
    assert_eq!(parse_record::<Spec>(&spec_path(dir.path()), &bytes).unwrap(), spec);
    // A field this Stack does not know, at its version, is ignored, as a reader of an older
    // release ignores `schema_version` and any field added since.
    let mut extra: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    extra["added_later"] = serde_json::json!({ "x": 1 });
    assert_eq!(parse_record::<Spec>(&spec_path(dir.path()), extra.to_string().as_bytes()).unwrap(), spec);
}

#[test]
fn a_record_of_a_newer_schema_is_refused_and_nothing_is_written_over_it_or_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let (spec, state) = record("/checkouts/mine", "mine-token", None, None, 3);
    let newer = |bytes: Vec<u8>| {
        let mut v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        v["schema_version"] = serde_json::json!(SCHEMA_VERSION + 1);
        serde_json::to_vec(&v).unwrap()
    };
    let (spec_bytes, state_bytes) = (newer(record_bytes(&spec)), newer(record_bytes(&state)));
    fs::write(spec_path(dir.path()), &spec_bytes).unwrap();
    fs::write(state_path(dir.path()), record_bytes(&state)).unwrap();
    let e = read_spec(dir.path()).unwrap_err();
    assert_eq!(e.code, "state_invalid");
    assert!(e.message.contains("written by a newer Stack") && e.message.contains(&format!("schema_version {}", SCHEMA_VERSION + 1)), "{e:?}");
    assert!(read_spec_identified(dir.path()).is_err());
    // A change is refused before anything is written; nothing is forgotten either.
    assert_eq!(apply(dir.path(), |s| s.shutdown = true).unwrap_err().code, "state_invalid");
    assert_eq!(fs::read(spec_path(dir.path())).unwrap(), spec_bytes);
    assert!(!forget(dir.path()) && dir.path().exists());

    // The same for a newer state: never read as "nothing runs".
    fs::write(spec_path(dir.path()), record_bytes(&spec)).unwrap();
    fs::write(state_path(dir.path()), &state_bytes).unwrap();
    assert_eq!(read_state(dir.path()).unwrap_err().code, "state_invalid");
    assert_eq!(apply(dir.path(), |s| s.shutdown = true).unwrap_err().code, "state_invalid");
    assert_eq!(super::stop(dir.path(), &["web".to_string()]).unwrap_err().code, "state_invalid");
    assert_eq!(fs::read(state_path(dir.path())).unwrap(), state_bytes);
    let unresolved = unresolved(dir.path());
    assert!(unresolved.len() == 1 && unresolved[0]["reason"].as_str().unwrap().contains("newer Stack"), "{unresolved:?}");
    assert!(!forget(dir.path()) && dir.path().exists());

    // A version that is no version at all is refused too.
    for bad in [serde_json::json!(0), serde_json::json!("1"), serde_json::json!(-1), serde_json::json!(1.5)] {
        let mut v: serde_json::Value = serde_json::from_slice(&record_bytes(&state)).unwrap();
        v["schema_version"] = bad.clone();
        let e = parse_record::<State>(&state_path(dir.path()), v.to_string().as_bytes()).unwrap_err();
        assert!(e.code == "state_invalid" && e.message.contains("schema_version must be a positive integer"), "{bad}: {e:?}");
    }
    assert_eq!(parse_record::<State>(&state_path(dir.path()), b"[]").unwrap_err().code, "state_invalid");
}

#[test]
fn a_recovering_shutdown_never_acts_on_a_record_swapped_in_after_its_spec_check() {
    // Swapped in after the spec was checked and before the state is read: the other
    // checkout's live supervisor must not be signalled, nor its files touched.
    for point in ["evidence", "after_spec_check"] {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
        let theirs = child(false);
        let foreign = record("/checkouts/theirs", "their-token", None, Proc::observe(theirs.id()), 1);
        let result = recover_swapping(dir.path(), point, foreign.clone());
        let after = files(dir.path());
        refused(result, point);
        assert!(stop(theirs), "{point}: the other checkout's supervisor was signalled");
        write(tempfile::tempdir().unwrap().path(), &foreign);
        assert_eq!(after, (serde_json::to_vec(&foreign.0).unwrap(), serde_json::to_vec(&foreign.1).unwrap()), "{point}: its files changed");
    }
}

#[test]
fn a_recovering_shutdown_never_writes_over_a_record_swapped_in_while_it_waits_for_the_acknowledgement() {
    // This checkout's supervisor is alive (it ignores the SIGHUP, so it never acknowledges);
    // while it is waited for, another checkout's record is put in place: a dead supervisor,
    // no services running and an older revision, which a settle would overwrite.
    let dir = tempfile::tempdir().unwrap();
    let ours = child(true);
    write(dir.path(), &record("/checkouts/mine", "mine-token", None, Proc::observe(ours.id()), 1));
    let foreign = record("/checkouts/theirs", "their-token", None, None, 1);
    let result = recover_swapping(dir.path(), "ack_poll", foreign.clone());
    let after = files(dir.path());
    stop(ours);
    refused(result, "ack_poll");
    assert_eq!(after, (serde_json::to_vec(&foreign.0).unwrap(), serde_json::to_vec(&foreign.1).unwrap()), "its files changed");
}

#[test]
fn a_recovering_shutdown_never_signals_another_checkouts_process_found_while_waiting() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &record("/checkouts/mine", "mine-token", Some(Proc { pid: 1, started: 1, boot: Some("an-earlier-boot".into()) }), None, 1));
    let theirs = child(false);
    let foreign = record("/checkouts/theirs", "their-token", Proc::observe(theirs.id()), None, 1);
    let result = recover_swapping(dir.path(), "wait_poll", foreign.clone());
    let after = files(dir.path());
    refused(result, "wait_poll");
    assert!(stop(theirs), "the other checkout's process was signalled");
    assert_eq!(after, (serde_json::to_vec(&foreign.0).unwrap(), serde_json::to_vec(&foreign.1).unwrap()));
}

/// Replace `path` (a new file, by rename) with `bytes`, mode 0644.
fn replace(path: &Path, bytes: &[u8]) {
    use std::os::unix::fs::PermissionsExt;
    let fresh = path.with_extension("foreign");
    fs::write(&fresh, bytes).unwrap();
    fs::set_permissions(&fresh, fs::Permissions::from_mode(0o644)).unwrap();
    fs::rename(&fresh, path).unwrap();
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// A recovering shutdown whose `point` replaces the file at `path` (`spec.json` or
/// `state.json`) with another checkout's while the write is staged.
fn replaced_while_staging(point: &'static str, path_of: fn(&Path) -> PathBuf, foreign: Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    // A dead supervisor and a service from an earlier boot: the state write is reached too.
    write(dir.path(), &record("/checkouts/mine", "mine-token", Some(Proc { pid: 1, started: 1, boot: Some("an-earlier-boot".into()) }), None, 1));
    let path = path_of(dir.path());
    let (target, bytes) = (path.clone(), foreign.clone());
    EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = Some(Box::new(move |at| if at == point { replace(&target, &bytes) })));
    let (asked, project) = mine();
    let result = shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked });
    EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = None);
    refused(result, point);
    assert_eq!(fs::read(&path).unwrap(), foreign, "{point}: the replacement was overwritten");
    assert_eq!(mode(&path), 0o644, "{point}: the replacement's mode was changed");
    // Nothing staged is left behind as a record.
    assert!(fs::read_dir(dir.path()).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".tmp")));
}

#[test]
fn a_destination_replaced_while_the_write_is_staged_is_never_overwritten() {
    let (spec, state) = record("/checkouts/theirs", "their-token", None, None, 1);
    replaced_while_staging("spec_staged", spec_path, serde_json::to_vec(&spec).unwrap());
    replaced_while_staging("state_staged", state_path, serde_json::to_vec(&state).unwrap());
}

#[test]
fn a_state_without_the_checkouts_identity_is_no_evidence() {
    // What Stack 0.1.23's supervisor wrote: everything but the identity.
    let dir = tempfile::tempdir().unwrap();
    let (spec, mut state) = record("/checkouts/mine", "mine-token", None, None, 1);
    state.project = None;
    state.token = None;
    write(dir.path(), &(spec, state));
    let before = files(dir.path());
    let (asked, project) = mine();
    let e = shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked }).unwrap_err();
    assert!(e.code == "state_invalid" && e.message.contains("does not name this checkout"), "{e:?}");
    assert_eq!(files(dir.path()), before, "a refused recovery wrote");
}

#[test]
fn a_recovering_shutdown_of_this_checkouts_record_settles_it() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &record("/checkouts/mine", "mine-token", Some(Proc { pid: 1, started: 1, boot: Some("an-earlier-boot".into()) }), None, 1));
    let (asked, project) = mine();
    shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked }).unwrap();
    let state = read_state(dir.path()).unwrap().unwrap();
    assert_eq!((state.project.as_deref(), state.token.as_deref()), (Some(Path::new("/checkouts/mine")), Some("mine-token")));
    assert!(state.services["web"].process.is_none() && read_spec(dir.path()).unwrap().unwrap().shutdown);
}

/// Run `f` with `action` done the `nth` (from 1) time the seam `at` is reached.
fn at_seam<T>(at: &'static str, nth: usize, action: impl FnOnce() + 'static, f: impl FnOnce() -> T) -> T {
    let mut action = Some(action);
    let mut seen = 0;
    EVIDENCE_SEAM.with(|seam| {
        *seam.borrow_mut() = Some(Box::new(move |point| {
            if point == at {
                seen += 1;
                if seen == nth {
                    if let Some(action) = action.take() {
                        action();
                    }
                }
            }
        }))
    });
    let result = f();
    EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = None);
    result
}

/// What is at a record path, as a test puts it there and finds it after.
#[derive(Debug, Clone, PartialEq)]
enum Bad {
    /// A regular file holding these bytes.
    Bytes(Vec<u8>),
    Dir,
    Fifo,
    /// A symbolic link to a copy of the record that was there: readable, were it followed.
    Link,
    /// The record that was there, mode 000.
    Hidden,
}

/// Ways a record stops being one this Stack can read, with the code a read of it gives:
/// damaged, a newer Stack's, not a regular file, or one this user may not read (not shown
/// as root, who reads it whatever its mode).
fn unreadable() -> Vec<(&'static str, Bad, &'static str)> {
    let mut all = vec![
        ("damaged", Bad::Bytes(b"{\"applied\": ".to_vec()), "state_invalid"),
        ("newer", Bad::Bytes(serde_json::json!({ "schema_version": SCHEMA_VERSION + 1, "applied": 99 }).to_string().into_bytes()), "state_invalid"),
        ("a directory", Bad::Dir, "state_invalid"),
        ("a FIFO", Bad::Fifo, "state_invalid"),
        ("a link to a readable record", Bad::Link, "state_invalid"),
    ];
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        all.push(("unreadable", Bad::Hidden, "io"));
    }
    all
}

/// Remove whatever is at `path`, if anything.
fn clear(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir(path).unwrap(),
        Ok(_) => fs::remove_file(path).unwrap(),
        Err(_) => {}
    }
}

/// Put `bad` where `path` (a record) is.
fn spoil(path: &Path, bad: &Bad) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    match bad {
        Bad::Bytes(bytes) => replace(path, bytes),
        Bad::Dir => {
            clear(path);
            fs::create_dir(path).unwrap();
        }
        Bad::Fifo => {
            clear(path);
            let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: mkfifo with a NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "{}", std::io::Error::last_os_error());
        }
        Bad::Link => {
            let target = path.with_extension("elsewhere");
            fs::copy(path, &target).unwrap();
            clear(path);
            std::os::unix::fs::symlink(&target, path).unwrap();
        }
        Bad::Hidden => {
            let fresh = path.with_extension("hidden");
            fs::copy(path, &fresh).unwrap();
            fs::set_permissions(&fresh, fs::Permissions::from_mode(0o000)).unwrap();
            fs::rename(&fresh, path).unwrap();
        }
    }
}

/// What is at `path`, found without following a link or opening a FIFO.
fn found(path: &Path) -> Bad {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let meta = fs::symlink_metadata(path).unwrap();
    match meta.file_type() {
        t if t.is_dir() => Bad::Dir,
        t if t.is_fifo() => Bad::Fifo,
        t if t.is_symlink() => Bad::Link,
        _ if meta.permissions().mode() & 0o777 == 0 => Bad::Hidden,
        _ => Bad::Bytes(fs::read(path).unwrap()),
    }
}

#[test]
fn a_state_that_becomes_unreadable_while_a_change_is_applied_is_never_taken_for_a_dead_supervisor() {
    for (kind, bad, code) in unreadable() {
        // A live supervisor that never acknowledges (it ignores the SIGHUP), so the change is
        // waited for; the state goes bad on the second look.
        let dir = tempfile::tempdir().unwrap();
        let supervisor = child(true);
        write(dir.path(), &record("/checkouts/mine", "mine-token", None, Proc::observe(supervisor.id()), 1));
        let path = state_path(dir.path());
        let (target, spoiled) = (path.clone(), bad.clone());
        let result = at_seam("apply_poll", 2, move || spoil(&target, &spoiled), || apply(dir.path(), |s| s.shutdown = true));
        let after = found(&path);
        assert!(stop(supervisor), "{kind}: the supervisor did not outlive the wait");
        let e = result.expect_err(kind);
        assert_eq!(e.code, code, "{kind}: {e:?}");
        assert_eq!(after, bad, "{kind}: the record was settled over");
    }
}

#[test]
fn an_unversioned_state_acknowledging_a_change_is_read_as_before_while_it_is_waited_for() {
    // As a supervisor of Stack 0.1.24, still running after an upgrade, acknowledges.
    let dir = tempfile::tempdir().unwrap();
    let supervisor = child(true);
    let live = Proc::observe(supervisor.id());
    write(dir.path(), &record("/checkouts/mine", "mine-token", None, live.clone(), 1));
    let target = dir.path().to_path_buf();
    let acknowledged = move || {
        let mut state = record("/checkouts/mine", "mine-token", None, live, 2).1;
        state.services.clear();
        replace(&state_path(&target), &serde_json::to_vec(&state).unwrap());
    };
    let state = at_seam("apply_poll", 2, acknowledged, || apply(dir.path(), |s| s.services.clear()));
    stop(supervisor);
    assert_eq!(state.unwrap().applied, 2);
}

#[test]
fn a_state_that_becomes_unreadable_while_services_are_waited_for_is_no_evidence_they_stopped() {
    for names in [Some(vec!["web".to_string()]), None] {
        for (kind, bad, code) in unreadable() {
            // A service still running under a live supervisor: the wait goes on until the
            // state goes bad on its second look.
            let dir = tempfile::tempdir().unwrap();
            let (supervisor, service) = (child(true), child(false));
            write(dir.path(), &record("/checkouts/mine", "mine-token", Proc::observe(service.id()), Proc::observe(supervisor.id()), 1));
            let path = state_path(dir.path());
            let (target, spoiled) = (path.clone(), bad.clone());
            let result = at_seam("wait_poll", 2, move || spoil(&target, &spoiled), || wait_gone(dir.path(), names.as_deref()));
            let after = found(&path);
            assert!(stop(service) && stop(supervisor), "{kind}: a process was signalled");
            let e = result.expect_err(kind);
            assert_eq!(e.code, code, "{kind} ({names:?}): {e:?}");
            assert_eq!(after, bad, "{kind}: the record was settled over");
        }
    }
}

#[test]
fn a_dead_supervisors_state_that_becomes_unreadable_before_it_is_settled_is_kept() {
    for (kind, bad, code) in unreadable() {
        // The supervisor is gone and left a service running: it is stopped, and the record
        // goes bad just before it would be settled.
        let dir = tempfile::tempdir().unwrap();
        let service = child(false);
        write(dir.path(), &record("/checkouts/mine", "mine-token", Proc::observe(service.id()), None, 1));
        let path = state_path(dir.path());
        let (target, spoiled) = (path.clone(), bad.clone());
        let result = at_seam("state_replace", 1, move || spoil(&target, &spoiled), || wait_gone(dir.path(), None));
        stop(service);
        assert_eq!(result.expect_err(kind).code, code, "{kind}");
        assert_eq!(found(&path), bad, "{kind}: the record was settled over");
    }
}

#[test]
fn what_may_run_is_unresolved_while_the_spec_naming_its_token_cannot_be_read() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
    assert!(unresolved(dir.path()).is_empty());
    for (kind, bad, _) in unreadable() {
        spoil(&spec_path(dir.path()), &bad);
        let left = unresolved(dir.path());
        assert!(left.len() == 1 && left[0]["record"] == serde_json::json!(spec_path(dir.path())), "{kind}: {left:?}");
        assert!(!forget(dir.path()), "{kind}: forgotten");
        assert_eq!(found(&spec_path(dir.path())), bad, "{kind}: the record changed");
        clear(&spec_path(dir.path()));
        write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
    }
}

/// Every record in `dir` other than the two, the copies [`spoil`] made aside: a staged
/// write left behind, or one published under another name.
fn strays(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !["spec.json", "state.json", "spec.elsewhere", "state.elsewhere"].contains(&n.as_str()))
        .collect()
}

#[test]
fn a_record_that_is_not_one_this_stack_can_read_is_refused_before_anything_is_written() {
    for path_of in [spec_path as fn(&Path) -> PathBuf, state_path] {
        for (kind, bad, code) in unreadable() {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
            let path = path_of(dir.path());
            spoil(&path, &bad);
            let other = if path == spec_path(dir.path()) { state_path(dir.path()) } else { spec_path(dir.path()) };
            let other_before = found(&other);
            let read = if path == spec_path(dir.path()) { read_spec(dir.path()).map(drop) } else { read_state(dir.path()).map(drop) };
            assert_eq!(read.unwrap_err().code, code, "{kind}");
            assert_eq!(readable(dir.path()).unwrap_err().code, code, "{kind}");
            // A change is refused before its spec is written, a recovering shutdown before
            // anything is signalled or written, and nothing is forgotten.
            assert_eq!(apply(dir.path(), |s| s.shutdown = true).unwrap_err().code, code, "{kind}");
            let (asked, project) = mine();
            assert!(shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked }).is_err(), "{kind}");
            assert!(!forget(dir.path()), "{kind}: forgotten");
            assert_eq!(found(&path), bad, "{kind}: the record changed");
            assert_eq!(found(&other), other_before, "{kind}: the other record changed");
            assert_eq!(strays(dir.path()), Vec::<String>::new(), "{kind}: something was written");
        }
    }
}

#[test]
fn a_missing_record_is_nothing_and_a_regular_one_is_read() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_spec(dir.path()).unwrap().is_none() && read_state(dir.path()).unwrap().is_none());
    readable(dir.path()).unwrap();
    let (spec, state) = record("/checkouts/mine", "mine-token", None, None, 1);
    write(dir.path(), &(spec.clone(), state.clone()));
    assert_eq!(read_state(dir.path()).unwrap(), Some(state));
    assert_eq!(read_spec(dir.path()).unwrap().map(|s| s.revision), Some(spec.revision));
    assert!(read_spec_identified(dir.path()).is_ok());
}

#[test]
fn versions_are_read_by_their_major_component() {
    assert_eq!(parse_major("postgres (PostgreSQL) 17.12").as_deref(), Some("17"));
    assert_eq!(parse_major("Redis server v=8.10.3 sha=00000000:0 malloc=libc").as_deref(), Some("8"));
    assert_eq!(parse_major("Build Tag:        v25.4.20\nBuild Time: 2026/11/03").as_deref(), Some("25"));
    assert_eq!(parse_major("nats-server: v2.15.3").as_deref(), Some("2"));
    assert_eq!(parse_major("spicedb v1.57.1").as_deref(), Some("1"));
    assert_eq!(parse_major("no version here"), None);
    assert_eq!(parse_version("postgres (PostgreSQL) 17.12").as_deref(), Some("17.12"));
    assert_eq!(parse_version("Redis server v=8.10.3 sha=00000000:0").as_deref(), Some("8.10.3"));
}

#[test]
fn each_service_runs_its_own_pin_when_several_releases_are_installed() {
    let path = "/m/installs/postgres/17.6/bin:/m/installs/postgres/18.1/bin:/m/installs/redis/8.2.1/bin:/usr/bin";
    assert_eq!(pinned_path(path, "postgres", "18.1"), "/m/installs/postgres/18.1/bin:/m/installs/redis/8.2.1/bin:/usr/bin");
    assert_eq!(pinned_path(path, "postgres", "17.6"), "/m/installs/postgres/17.6/bin:/m/installs/redis/8.2.1/bin:/usr/bin");
    // A pin with no install on PATH leaves it as it is (the server's version check refuses).
    assert_eq!(pinned_path(path, "postgres", "16.4"), path);
}

#[test]
fn presets_export_what_mise_exported() {
    let none = Secondary::new();
    let pg: IndexMap<_, _> = preset_exports("postgres", 25085, &none).into_iter().collect();
    assert_eq!(pg["DATABASE_URL"], "postgresql://postgres@127.0.0.1:25085/postgres");
    assert_eq!((pg["PGHOST"].as_str(), pg["PGPORT"].as_str(), pg["PGUSER"].as_str()), ("127.0.0.1", "25085", "postgres"));
    assert_eq!(preset_exports("redis", 25282, &none), vec![("REDIS_URL", "redis://127.0.0.1:25282".to_string())]);
    assert!(preset_exports("custom", 1, &none).is_empty());
    assert_eq!(preset_ready("redis", 9, &none), Ready::Port { port: 9 });
    assert!(matches!(preset_ready("nats", 9, &none), Ready::Command { .. }));
    assert_eq!(server_args("postgres", "/d", 5, &none), vec!["-D", "/d", "-p", "5", "-h", "127.0.0.1", "-k", ""]);
    // The further ports are the checkout's own.
    let own: Secondary = [("monitor".to_string(), 21001), ("http".to_string(), 21002), ("metrics".to_string(), 21003)].into_iter().collect();
    assert_eq!(preset_ready("nats", 9, &own), Ready::Command { command: "curl -fsS http://127.0.0.1:21001/healthz".into() });
    assert!(server_args("nats", "/d", 9, &own).contains(&"21001".to_string()));
    let spice = server_args("spicedb", "/d", 9, &own);
    assert!(spice.contains(&"127.0.0.1:21002".to_string()) && spice.contains(&"127.0.0.1:21003".to_string()), "{spice:?}");
    assert!(server_args("cockroachdb", "/d", 9, &own).contains(&"--http-addr=127.0.0.1:21002".to_string()));
    assert!(preset_exports("nats", 9, &own).contains(&("NATS_MONITORING_URL", "http://127.0.0.1:21001".to_string())));
}

#[test]
fn existing_data_is_kept_only_for_the_same_major_version() {
    let root = tempfile::tempdir().unwrap();
    // A preset whose "server" is a script printing a version.
    let bin = root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = bin.join("nats-server");
    fs::write(&script, "#!/bin/sh\necho 'nats-server: v2.15.3'\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let p = Preset { name: "nats", server: "placeholder", stop_signal: libc::SIGTERM, keeps_data: true };
    let p = Preset { server: Box::leak(script.to_string_lossy().into_owned().into_boxed_str()), ..p };
    let data = root.path().join("data/nats");
    let e = init_data(&p, &data, Some("3.0.1"), None).unwrap_err();
    assert!(e.contains("is version 2.15.3, but stack.lock pins 3.0.1") && e.contains("mise where nats-server@3.0.1"), "{e}");
    // The same major, another release: refused too.
    let e = init_data(&p, &data, Some("2.15.4"), None).unwrap_err();
    assert!(e.contains("is version 2.15.3, but stack.lock pins 2.15.4"), "{e}");
    assert!(!data.exists(), "nothing initialised by the wrong server");
    init_data(&p, &data, Some("2.15.3"), None).unwrap();
    assert_eq!(fs::read_to_string(data.join(VERSION_FILE)).unwrap(), "nats:2");
    init_data(&p, &data, None, None).unwrap();
    fs::write(data.join(VERSION_FILE), "nats:1").unwrap();
    let e = init_data(&p, &data, None, None).unwrap_err();
    assert!(e.contains("incompatible nats data") && e.contains("stored nats:1, current nats:2"), "{e}");
    fs::remove_file(data.join(VERSION_FILE)).unwrap();
    fs::write(data.join("x"), "").unwrap();
    assert!(init_data(&p, &data, None, None).unwrap_err().contains("not initialized completely"));
}

#[test]
fn a_listing_reads_only_files_and_start_times() {
    let dir = tempfile::tempdir().unwrap();
    let me = procinfo::process(std::process::id()).unwrap();
    let instance = |status: &str, process: Option<Proc>| Instance {
        status: status.into(),
        process,
        group: None,
        port: 20001,
        data_dir: None,
        stop_signal: libc::SIGTERM,
        started_at_ms: 0,
        exit: None,
        restarts: 0,
    };
    let live = Proc { pid: me.pid, started: me.started, boot: procinfo::boot_id() };
    let reused = Proc { pid: me.pid, started: me.started + 1, boot: procinfo::boot_id() };
    let state = State {
        supervisor: Some(live.clone()),
        applied: 1,
        services: [("a".to_string(), instance("running", Some(live.clone()))), ("b".to_string(), instance("running", Some(reused.clone())))].into_iter().collect(),
        project: None,
        token: None,
    };
    write_state(dir.path(), &state).unwrap();
    let listed = daemons(dir.path(), &[("c".into(), 20003, None)]);
    assert_eq!((listed[0].status.as_str(), listed[0].pid), ("running", Some(me.pid)));
    assert_eq!((listed[1].status.as_str(), listed[1].pid), ("failed", None), "a reused pid is not the service");
    assert_eq!((listed[2].name.as_str(), listed[2].status.as_str()), ("c", "available"));
    // Without a live supervisor, a live service is an orphan.
    write_state(dir.path(), &State { supervisor: Some(reused), ..state.clone() }).unwrap();
    assert_eq!(daemons(dir.path(), &[])[0].status, "orphaned");
    // A record written with this boot's id, as another command reads it, names the process.
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.bootsessionuuid"]).output().unwrap();
        let same = Proc { boot: Some(String::from_utf8(out.stdout).unwrap().trim().to_string()), ..live.clone() };
        assert!(same.alive(), "{same:?}");
    }
    // A record from another boot, or one without a boot, names nothing.
    for boot in [Some("another-boot".to_string()), None] {
        let elsewhere = Proc { boot, ..live.clone() };
        assert!(!elsewhere.alive());
        let state = State { supervisor: Some(elsewhere.clone()), applied: 1, services: [("a".to_string(), instance("running", Some(elsewhere)))].into_iter().collect(), project: None, token: None };
        write_state(dir.path(), &state).unwrap();
        assert_eq!((daemons(dir.path(), &[])[0].status.as_str(), daemons(dir.path(), &[])[0].pid), ("stopped", None));
        assert!(unresolved(dir.path()).is_empty(), "nothing of another boot is a candidate");
    }
}

#[test]
fn logs_keep_the_last_lines_since_a_second() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("logs")).unwrap();
    fs::write(log_path(dir.path(), "db"), "100 one\n200 two\n300 three\nstray\n").unwrap();
    assert_eq!(logs(dir.path(), "db", 2, None).unwrap(), (vec!["three".to_string(), "stray".to_string()], false));
    assert_eq!(logs(dir.path(), "db", 10, Some(200)).unwrap().0, vec!["two", "three"]);
    assert!(logs(dir.path(), "none", 10, None).unwrap().0.is_empty());
}

/// `count` records from `first`, each `<1000 + n> rec-<nn>\n` (12 bytes), stamped apart.
fn numbered(first: u64, count: u64) -> String {
    (first..first + count).map(|n| format!("{} rec-{n:02}\n", 1000 + n)).collect()
}

fn stamped(records: &[Record]) -> Vec<(u64, String)> {
    records.iter().map(|r| (r.at_ms, r.line.clone())).collect()
}

fn expect(range: std::ops::Range<u64>) -> Vec<(u64, String)> {
    range.map(|n| (1000 + n, format!("rec-{n:02}"))).collect()
}

#[test]
fn a_tail_window_beginning_at_a_record_keeps_it_and_drops_only_a_record_it_cuts() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "db");
    // One file of records 0..5 (60 bytes).
    fs::write(&path, numbered(0, 5)).unwrap();
    let cursor = Some(at(dir.path(), "db", false, 60));
    // A window of 36 bytes begins exactly at record 2: it is kept whole.
    let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 36).unwrap();
    assert_eq!(stamped(&records), expect(2..5));
    assert!(truncated);
    assert_eq!(pos, cursor);
    // One of 30 begins inside record 2: only that part is dropped.
    let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 30).unwrap();
    assert_eq!(stamped(&records), expect(3..5));
    assert!(truncated);
    assert_eq!(pos, cursor);
    // The whole file: nothing cut.
    assert_eq!(tail_within(dir.path(), "db", 10, None, 60).unwrap().0, records_of(0..5));
    assert_eq!(tail_within(dir.path(), "db", 10, None, 61).unwrap(), (records_of(0..5), false, cursor));

    // Rotated: records 0..5 in the older file, 5..7 (24 bytes) in the current one.
    fs::rename(&path, older_log(&path)).unwrap();
    fs::write(&path, numbered(5, 2)).unwrap();
    let cursor = Some(at(dir.path(), "db", false, 24));
    // The current file whole, then 36 bytes of the older one, beginning at its record 2.
    let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 24 + 36).unwrap();
    assert_eq!(stamped(&records), expect(2..7));
    assert!(truncated);
    assert_eq!(pos, cursor);
    // 30 bytes of the older one, beginning inside its record 2.
    let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 24 + 30).unwrap();
    assert_eq!(stamped(&records), expect(3..7));
    assert!(truncated);
    assert_eq!(pos, cursor);
    // A window of the current file alone, beginning at its record 6 or inside its record 5.
    assert_eq!(stamped(&tail_within(dir.path(), "db", 10, None, 12).unwrap().0), expect(6..7));
    assert_eq!(stamped(&tail_within(dir.path(), "db", 10, None, 18).unwrap().0), expect(6..7));
    // A record still being written in the current file is left for the next read, and the
    // window is measured from the end of what is there.
    append(&path, "1007 rec-07 still bei");
    let (records, _, pos) = tail_within(dir.path(), "db", 10, None, 21 + 24 + 36).unwrap();
    assert_eq!(stamped(&records), expect(2..7));
    assert_eq!(pos, cursor);
    // `since` and `tail` apply to the records the window kept.
    let (records, truncated, _) = tail_within(dir.path(), "db", 2, Some(1003), 21 + 24 + 36).unwrap();
    assert_eq!(stamped(&records), expect(5..7));
    assert!(!truncated, "more records than asked were kept: none of what was left unread is missing");
}

fn records_of(range: std::ops::Range<u64>) -> Vec<Record> {
    expect(range).into_iter().map(|(at_ms, line)| Record { at_ms, line }).collect()
}

fn items(q: &LogQueue) -> Vec<Queued> {
    let mut out = Vec::new();
    let mut state = q.lock();
    while let Some(item) = state.items.pop_front() {
        out.push(item);
    }
    state.bytes = 0;
    out
}

#[test]
fn a_log_queue_holds_bounded_bytes_and_counts_what_it_drops() {
    let q = LogQueue::new(10);
    let s = q.sender();
    assert!(s.send(b"aaaaaa".to_vec(), Duration::ZERO));
    // No room: dropped at once (the supervisor's own lines never wait), and counted.
    assert!(!s.send(b"bbbbbb".to_vec(), Duration::ZERO));
    assert!(s.send(b"ccc".to_vec(), Duration::ZERO), "a record that fits is taken");
    assert!(!s.send(b"dd".to_vec(), Duration::ZERO));
    assert!(!s.send(b"eee".to_vec(), Duration::ZERO), "consecutive drops are one marker");
    assert!(s.send(b"f".to_vec(), Duration::ZERO));
    assert_eq!(q.lock().bytes, 10, "never more than the capacity");
    assert_eq!(
        items(&q),
        [
            Queued::Record(b"aaaaaa".to_vec()),
            Queued::Dropped { records: 1, bytes: 6 },
            Queued::Record(b"ccc".to_vec()),
            Queued::Dropped { records: 2, bytes: 5 },
            Queued::Record(b"f".to_vec()),
        ]
    );
    // The writer's end: once every sender is gone and nothing is left.
    let other = s.clone();
    drop(s);
    assert!(other.send(b"g".to_vec(), Duration::ZERO));
    drop(other);
    assert_eq!(q.pop(), Some(Queued::Record(b"g".to_vec())));
    assert_eq!(q.pop(), None);
}

#[test]
fn a_waiting_pump_gets_room_as_the_writer_drains() {
    let q = LogQueue::new(10);
    let s = q.sender();
    assert!(s.send(vec![b'x'; 8], Duration::ZERO));
    let waiting = {
        let s = s.clone();
        std::thread::spawn(move || s.send(vec![b'y'; 8], Duration::from_secs(30)))
    };
    // The pump waits (backpressure) rather than dropping while the writer catches up.
    while q.room_waiters() == 0 {
        std::thread::yield_now();
    }
    assert_eq!(q.pop(), Some(Queued::Record(vec![b'x'; 8])));
    assert!(waiting.join().unwrap(), "taken once there was room");
    assert_eq!(q.pop(), Some(Queued::Record(vec![b'y'; 8])));
    // Past its wait it drops instead, so a stalled writer never stalls the pump for longer.
    assert!(s.send(vec![b'z'; 8], Duration::ZERO));
    let started = Instant::now();
    assert!(!s.send(vec![b'w'; 8], Duration::from_millis(50)));
    assert!(started.elapsed() >= Duration::from_millis(50));
}

#[test]
fn the_writer_notes_dropped_output_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "svc");
    let q = LogQueue::new(32);
    let s = q.sender();
    assert!(s.send(b"1 first\n".to_vec(), Duration::ZERO));
    assert!(s.send(b"1 ................\n".to_vec(), Duration::ZERO));
    assert!(!s.send(b"2 lost one\n".to_vec(), Duration::ZERO));
    drop(s);
    write_log(&q, dir.path(), "svc");
    let text = fs::read_to_string(&path).unwrap();
    // A file the writer made begins with its header, then the records.
    assert!(header_generation(text.as_bytes()).is_some(), "{text}");
    let lines: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(lines[0], "1 first");
    assert!(lines[2].ends_with(" [stack] 1 line(s) of output (11 bytes) dropped: the log writer fell behind"), "{text}");
    assert!(lines[2].split(' ').next().unwrap().parse::<u64>().is_ok(), "the note is a stamped record: {text}");
}

#[test]
fn a_long_line_is_stored_as_bounded_records_and_a_last_partial_line_completed() {
    let (reader, mut writer) = output_pipe().unwrap();
    let q = LogQueue::new(LOG_QUEUE_BYTES);
    let pumping = {
        let s = q.sender();
        std::thread::spawn(move || pump(reader, s))
    };
    let long = vec![b'a'; LOG_RECORD_BYTES + 10];
    writer.write_all(&long).unwrap();
    writer.write_all(b"\nend without newline").unwrap();
    drop(writer);
    pumping.join().unwrap();
    let records: Vec<Vec<u8>> = std::iter::from_fn(|| q.pop()).map(|i| match i {
        Queued::Record(r) => r,
        other => panic!("{other:?}"),
    }).collect();
    assert_eq!(records.len(), 3, "the long line in two records, then the partial one");
    assert!(records.iter().all(|r| r.len() <= LOG_RECORD_BYTES + 20 && r.ends_with(b"\n")));
    let body = |r: &[u8]| r.splitn(2, |b| *b == b' ').nth(1).unwrap().to_vec();
    assert_eq!(body(&records[0]).len(), LOG_RECORD_BYTES + 1);
    assert_eq!(body(&records[1]), b"aaaaaaaaaa\n");
    assert_eq!(body(&records[2]), b"end without newline\n");
}

/// The position `offset` in `service`'s current (or, `older`, rotated) log, as a read gives it.
fn at(dir: &Path, service: &str, older: bool, offset: u64) -> LogPos {
    open_log(dir, service, older).unwrap().unwrap().pos(offset).unwrap()
}

fn older_log(path: &Path) -> PathBuf {
    let mut older = path.as_os_str().to_owned();
    older.push(".1");
    PathBuf::from(older)
}

fn append(path: &Path, text: &str) {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    f.write_all(text.as_bytes()).unwrap();
}

fn lines(read: &LogRead) -> Vec<(u64, &str)> {
    read.records.iter().map(|r| (r.at_ms, r.line.as_str())).collect()
}

#[test]
fn a_record_the_rest_of_a_rotated_reads_budget_cannot_hold_is_left_whole_for_the_next_read() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "db");
    append(&path, "100 a\n");
    let pos = tail(dir.path(), "db", 10, None).unwrap().2.unwrap();
    // Rotated, with a record and a repeat of it in the new file, each 15 bytes: the 16 a read
    // allows hold one of them, but not what the rest of the old file leaves of it.
    append(&path, "200 bb\n");
    fs::rename(&path, older_log(&path)).unwrap();
    append(&path, "300 cccccccccc\n300 cccccccccc\n");
    let first = read_after(dir.path(), "db", pos, 100, 16).unwrap();
    assert_eq!((lines(&first), first.more, first.gap), (vec![(200, "bb")], true, None));
    let second = read_after(dir.path(), "db", first.pos.unwrap(), 100, 16).unwrap();
    assert_eq!((lines(&second), second.more), (vec![(300, "cccccccccc")], true));
    let third = read_after(dir.path(), "db", second.pos.unwrap(), 100, 16).unwrap();
    assert_eq!((lines(&third), third.more), (vec![(300, "cccccccccc")], false));
    // A record longer than any read allows is still taken cut, rather than never.
    let long = read_after(dir.path(), "db", first.pos.unwrap(), 100, 8).unwrap();
    assert_eq!(lines(&long), [(300, "cccc")]);
}

#[test]
fn a_log_is_read_and_written_only_as_a_file_of_the_checkouts_own_log_directory() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("logs");
    fs::create_dir_all(&logs).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("other.log");
    fs::write(&outside, "1 dummy line of another checkout\n").unwrap();
    let pos = LogPos { dev: 0, ino: 0, offset: 0, gen: None, check: None };
    let refused = |service: &str, why: &str| {
        let e = tail(dir.path(), service, 10, None).expect_err(service);
        assert!(e.to_string().contains(why), "{service}: {e}");
        let e = read_after(dir.path(), service, pos, 10, LOGS_LIMIT).expect_err(service);
        assert!(e.to_string().contains(why), "{service}: {e}");
    };
    // A name that is no service's (a path out of the directory) opens nothing.
    fs::write(dir.path().join("spec.log"), "1 dummy\n").unwrap();
    for name in ["../spec", "a/b", "..", "", "nul\0"] {
        assert_eq!(tail(dir.path(), name, 10, None).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
        assert_eq!(read_after(dir.path(), name, pos, 10, LOGS_LIMIT).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
    }
    // A link in a log's place, current or rotated, is not followed, for reading or writing.
    symlink(&outside, logs.join("web.log")).unwrap();
    refused("web", "symbolic link");
    let q = LogQueue::new(1024);
    let s = q.sender();
    assert!(s.send(b"2 a dummy record\n".to_vec(), Duration::ZERO));
    drop(s);
    write_log(&q, dir.path(), "web");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "1 dummy line of another checkout\n", "written through the link");
    fs::remove_file(logs.join("web.log")).unwrap();
    symlink(&outside, logs.join("web.log.1")).unwrap();
    refused("web", "symbolic link");
    fs::remove_file(logs.join("web.log.1")).unwrap();
    // Nor is a link in the log directory's place.
    let moved = dir.path().join("logs-elsewhere");
    fs::rename(&logs, &moved).unwrap();
    fs::write(elsewhere.path().join("web.log"), "1 dummy\n").unwrap();
    symlink(elsewhere.path(), &logs).unwrap();
    refused("web", "symbolic link");
    fs::remove_file(&logs).unwrap();
    fs::rename(&moved, &logs).unwrap();
    // A FIFO in a log's place is refused at once, never waited on.
    let fifo = std::ffi::CString::new(logs.join("pipe.log").into_os_string().into_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    refused("pipe", "not a regular file");
    // Ordinary names read as before; no log yet is no output, not an error.
    for name in ["api.v2", "My Service", "...", "web"] {
        append(&log_path(dir.path(), name), "5 dummy\n");
        let (records, _, at) = tail(dir.path(), name, 10, None).unwrap();
        assert_eq!(records, [Record { at_ms: 5, line: "dummy".into() }], "{name}");
        assert!(read_after(dir.path(), name, at.unwrap(), 10, LOGS_LIMIT).unwrap().records.is_empty());
    }
    assert!(tail(dir.path(), "quiet", 10, None).unwrap().2.is_none());
    fs::remove_dir_all(&logs).unwrap();
    assert!(tail(dir.path(), "web", 10, None).unwrap().2.is_none());
}

#[test]
fn a_record_left_cut_in_the_log_is_ended_before_the_note_of_what_was_dropped() {
    // What a crash, or a failed write the filesystem would not cut back, leaves: a record
    // without its newline. The writer ends that line before anything else.
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "svc");
    fs::write(&path, "1 first\n2 cut sho").unwrap();
    let q = LogQueue::new(8);
    let s = q.sender();
    assert!(s.send(b"3 kept\n".to_vec(), Duration::ZERO));
    assert!(!s.send(b"4 dropped\n".to_vec(), Duration::ZERO));
    drop(s);
    // The record that was kept is written; the one dropped after it is noted at the end.
    write_log(&q, dir.path(), "svc");
    let text = fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[..3], ["1 first", "2 cut sho", "3 kept"], "{text}");
    assert!(lines[3].ends_with(" [stack] 1 line(s) of output (10 bytes) dropped: the log writer fell behind"), "{text}");
    assert!(text.ends_with('\n') && lines.len() == 4, "{text}");
    let (records, _, _) = tail(dir.path(), "svc", 10, None).unwrap();
    assert!(records[3].at_ms > 0 && records[3].line.starts_with("[stack] "), "the note is a record of its own: {records:?}");

    // A write that fails with nothing written leaves the file as it was: no line is ended
    // that was not cut.
    let mut out = LogOut::open(dir.path(), "svc").unwrap();
    assert!(!out.cut);
    out.file = fs::File::open(&path).unwrap();
    assert!(out.append(b"5 never\n").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    let mut again = LogOut::open(dir.path(), "svc").unwrap();
    again.append(b"6 after\n").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{text}6 after\n"));
}

#[test]
fn a_cursor_returns_each_record_once_with_its_stamp_repeats_included() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "db");
    append(&path, "100 same\n200 same\n300 part");
    // A tail leaves a record still being written for the next read.
    let (records, _, pos) = tail(dir.path(), "db", 10, None).unwrap();
    assert_eq!(records.iter().map(|r| (r.at_ms, r.line.as_str())).collect::<Vec<_>>(), [(100, "same"), (200, "same")]);
    let pos = pos.unwrap();
    assert_eq!(pos.offset, 18);
    let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
    assert!(read.records.is_empty() && read.pos == Some(pos) && read.gap.is_none() && !read.more);
    append(&path, "ial\n400 same\nunstamped\n");
    let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
    assert_eq!(lines(&read), [(300, "partial"), (400, "same"), (0, "unstamped")]);
    // Nothing new: nothing read again.
    let again = read_after(dir.path(), "db", read.pos.unwrap(), 100, LOGS_LIMIT).unwrap();
    assert!(again.records.is_empty() && again.pos == read.pos);
    // Limits: a record count and a byte count, each resumed from where it stopped.
    append(&path, "500 a\n600 b\n700 c\n");
    let first = read_after(dir.path(), "db", read.pos.unwrap(), 2, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&first), first.more), (vec![(500, "a"), (600, "b")], true));
    let rest = read_after(dir.path(), "db", first.pos.unwrap(), 2, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&rest), rest.more), (vec![(700, "c")], false));
    let bytes = read_after(dir.path(), "db", read.pos.unwrap(), 100, 8).unwrap();
    assert_eq!((lines(&bytes), bytes.more), (vec![(500, "a")], true));
}

#[test]
fn a_read_says_more_only_while_whole_records_are_left_never_for_one_still_being_written() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "db");
    append(&path, "100 a\n200 b\n300 par");
    let start = log_start(dir.path(), "db").unwrap().unwrap();
    // Stopped by the record limit with only a record still being written after it.
    let read = read_after(dir.path(), "db", start, 2, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.more), (vec![(100, "a"), (200, "b")], false));
    // Stopped by the byte limit, likewise; and with a whole record left, more.
    let read = read_after(dir.path(), "db", start, 100, 12).unwrap();
    assert_eq!((lines(&read), read.more), (vec![(100, "a"), (200, "b")], false));
    let read = read_after(dir.path(), "db", start, 1, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.more), (vec![(100, "a")], true));
    // A limit of no records says more only for a whole one.
    let end = read_after(dir.path(), "db", start, 2, LOGS_LIMIT).unwrap().pos.unwrap();
    assert!(!read_after(dir.path(), "db", end, 0, LOGS_LIMIT).unwrap().more);
    // The rotated file read to its end at the limit: more only if the newer file holds a
    // whole record.
    fs::rename(&path, older_log(&path)).unwrap();
    append(&path, "400 c");
    let read = read_after(dir.path(), "db", end, 1, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.more), (vec![(300, "par")], false));
    append(&path, "\n");
    let read = read_after(dir.path(), "db", end, 1, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.more), (vec![(300, "par")], true));
    let rest = read_after(dir.path(), "db", read.pos.unwrap(), 1, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&rest), rest.more), (vec![(400, "c")], false));
}

/// `service`'s log rotated twice since a cursor was taken at the end of its file `A`: once as
/// the writer does (`A` becomes the rotated file, `B` the current one), then again with the
/// new current file recycling `A`'s inode, as ext4 may once `A` is replaced: `B` is rotated
/// and `A`'s inode holds `text`, under the header of generation `gen` (none: an older
/// writer's file).
fn rotate_twice_recycling(dir: &Path, service: &str, b: &str, gen: Option<u128>, text: &str) {
    let path = log_path(dir, service);
    let (older, spare) = (older_log(&path), dir.join("spare"));
    fs::rename(&path, &older).unwrap();
    fs::write(&path, b).unwrap();
    // `A`, replaced by the second rotation, kept open by its inode alone ...
    fs::rename(&older, &spare).unwrap();
    fs::rename(&path, &older).unwrap();
    // ... and reused for the new current file.
    let mut file = fs::OpenOptions::new().write(true).truncate(true).open(&spare).unwrap();
    file.write_all(&gen.map(log_header).unwrap_or_default()).unwrap();
    file.write_all(text.as_bytes()).unwrap();
    fs::rename(&spare, &path).unwrap();
}

#[test]
fn a_cursor_two_rotations_behind_is_never_taken_for_a_new_file_on_its_recycled_inode() {
    use std::os::unix::fs::MetadataExt;
    let a = "100 a1\n200 a2\n";
    // The new file on `A`'s inode: as long as `A` was when the cursor was taken, longer, or
    // holding the very records `A` did; and shorter.
    let equal = "400 c1\n500 c2\n";
    let grown = "400 c1\n500 c2\n600 c3\n";
    let shorter = "4 c\n";
    let b = |gen: Option<u128>| format!("{}300 b\n", gen.map(|g| String::from_utf8(log_header(g)).unwrap()).unwrap_or_default());
    let records = |text: &str| -> Vec<(u64, String)> { text.lines().map(Record::parse).map(|r| (r.at_ms, r.line)).collect() };
    let got = |read: &LogRead| -> Vec<(u64, String)> { read.records.iter().map(|r| (r.at_ms, r.line.clone())).collect() };
    // Files Stack's writer made (each with its header): whatever the new file holds, the
    // cursor's file is gone, and every file kept is read from its start.
    for (case, text) in [("equal", equal), ("grown", grown), ("the same records", a), ("shorter", shorter)] {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "db");
        fs::write(&path, [log_header(1), a.as_bytes().to_vec()].concat()).unwrap();
        let pos = tail(dir.path(), "db", 10, None).unwrap().2.unwrap();
        assert_eq!((pos.gen, pos.offset), (Some(1), (HEADER_LEN + a.len()) as u64));
        rotate_twice_recycling(dir.path(), "db", &b(Some(2)), Some(3), text);
        assert_eq!((fs::metadata(&path).unwrap().dev(), fs::metadata(&path).unwrap().ino()), (pos.dev, pos.ino), "{case}: the inode was recycled");
        let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
        assert_eq!((got(&read), read.gap), ([records("300 b\n"), records(text)].concat(), Some(Gap::Rotated)), "{case}");
        // And the cursor it gave reads on from there.
        append(&path, "700 next\n");
        let next = read_after(dir.path(), "db", read.pos.unwrap(), 100, LOGS_LIMIT).unwrap();
        assert_eq!((got(&next), next.gap), (records("700 next\n"), None), "{case}");
    }
    // Files an older writer made (no header): another record before the cursor's offset shows
    // another file. Within what headerless files can show: the same record there is taken
    // for the cursor's file, and a file shorter than the cursor for it cut.
    for (case, text, expected, gap) in [
        ("equal", equal, [records("300 b\n"), records(equal)].concat(), Some(Gap::Rotated)),
        ("grown", grown, [records("300 b\n"), records(grown)].concat(), Some(Gap::Rotated)),
        ("the same records", a, Vec::new(), None),
        ("shorter", shorter, records(shorter), Some(Gap::Truncated)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let path = log_path(dir.path(), "db");
        fs::write(&path, a).unwrap();
        let pos = tail(dir.path(), "db", 10, None).unwrap().2.unwrap();
        assert_eq!((pos.gen, pos.offset), (None, a.len() as u64));
        rotate_twice_recycling(dir.path(), "db", &b(None), None, text);
        assert_eq!(fs::metadata(&path).unwrap().ino(), pos.ino, "{case}: the inode was recycled");
        let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
        assert_eq!((got(&read), read.gap), (expected, gap), "{case}, without headers");
    }
}

#[test]
fn a_cursor_an_older_stack_gave_or_one_in_a_file_cut_by_hand_rereads_rather_than_skips() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "db");
    fs::write(&path, [log_header(7), b"100 a\n200 b\n".to_vec()].concat()).unwrap();
    let pos = tail(dir.path(), "db", 10, None).unwrap().2.unwrap();
    // A `v1` cursor names the file by device and inode alone: never trusted, the oldest file
    // kept is read again from its start, said as a gap.
    let v1 = LogPos { gen: None, check: None, ..pos };
    let read = read_after(dir.path(), "db", v1, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(100, "a"), (200, "b")], Some(Gap::Rotated)));
    assert_eq!(read.pos, Some(pos), "the cursor it gives is a checked one");
    fs::rename(&path, older_log(&path)).unwrap();
    fs::write(&path, [log_header(8), b"300 c\n".to_vec()].concat()).unwrap();
    let read = read_after(dir.path(), "db", v1, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(100, "a"), (200, "b"), (300, "c")], Some(Gap::Rotated)));
    let at_c = read.pos.unwrap();
    // Cut by hand below the cursor, its header kept, and written past the cursor again:
    // another record before the cursor's offset, so it is read again from its start.
    fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(HEADER_LEN as u64).unwrap();
    append(&path, "4 xxxxxxx\n5 y\n");
    let read = read_after(dir.path(), "db", at_c, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(4, "xxxxxxx"), (5, "y")], Some(Gap::Truncated)));
    // Cut to nothing (its header gone) and written again by the writer that has it open.
    let at_y = read.pos.unwrap();
    fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();
    append(&path, "6 zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\n");
    let read = read_after(dir.path(), "db", at_y, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(6, "z".repeat(61).as_str())], Some(Gap::Truncated)));
    // From there, the headerless file is read on by its records.
    append(&path, "7 w\n");
    let read = read_after(dir.path(), "db", read.pos.unwrap(), 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(7, "w")], None));
}

#[test]
fn the_writer_heads_every_file_it_makes_with_a_generation_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "svc");
    let generation = |path: &Path| header_generation(&fs::read(path).unwrap());
    // What a crash between making a file and renaming it into place leaves is replaced.
    fs::write(dir.path().join("logs/svc.log.new"), "junk").unwrap();
    let mut out = LogOut::open(dir.path(), "svc").unwrap();
    let first = generation(&path).expect("a header");
    assert!(!dir.path().join("logs/svc.log.new").exists());
    assert_eq!((out.len, out.cut), (HEADER_LEN as u64, false));
    out.append(b"1 a\n").unwrap();
    let out = out.rotate(dir.path(), "svc").unwrap();
    let second = generation(&path).expect("a header");
    assert_eq!(generation(&older_log(&path)), Some(first));
    assert_ne!(first, second);
    drop(out);
    // Opened again (a restart): the file is kept, header and all.
    let mut again = LogOut::open(dir.path(), "svc").unwrap();
    again.append(b"2 b\n").unwrap();
    assert_eq!(generation(&path), Some(second));
    // An empty file in its place (cut by hand, or an older writer's) is given one.
    fs::write(&path, "").unwrap();
    LogOut::open(dir.path(), "svc").unwrap();
    assert!(generation(&path).is_some_and(|g| g != second));
    // Readers never see a header as a record, at the start of a window or of a read.
    fs::write(&path, [log_header(9), b"3 c\n4 d\n".to_vec()].concat()).unwrap();
    let (records, truncated, pos) = tail(dir.path(), "svc", 10, None).unwrap();
    assert_eq!(records.iter().map(|r| r.line.as_str()).collect::<Vec<_>>(), ["a", "c", "d"]);
    assert!(!truncated);
    let start = log_start(dir.path(), "svc").unwrap().unwrap();
    assert_eq!((start.gen, start.offset), (Some(first), HEADER_LEN as u64));
    let read = read_after(dir.path(), "svc", start, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap, read.pos), (vec![(1, "a"), (3, "c"), (4, "d")], None, pos));
    for limit in [4, HEADER_LEN as u64 + 4, HEADER_LEN as u64 + 8] {
        let (records, _, _) = tail_within(dir.path(), "svc", 10, None, limit).unwrap();
        assert!(records.iter().all(|r| r.at_ms > 0), "{limit}: {records:?}");
    }
}

#[test]
fn a_cursor_follows_a_rotation_and_reports_what_it_could_not_return() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "db");
    let older = older_log(&path);
    append(&path, "100 a\n");
    let (_, _, pos) = tail(dir.path(), "db", 10, None).unwrap();
    let pos = pos.unwrap();
    // Rotated once: the rest of the old file, then the new one.
    append(&path, "200 b\n");
    fs::rename(&path, &older).unwrap();
    append(&path, "300 c\n");
    let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(200, "b"), (300, "c")], None));
    let at_c = read.pos.unwrap();
    // A limit inside the rotated file resumes in it.
    let one = read_after(dir.path(), "db", pos, 1, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&one), one.more), (vec![(200, "b")], true));
    let next = read_after(dir.path(), "db", one.pos.unwrap(), 1, LOGS_LIMIT).unwrap();
    assert_eq!(lines(&next), [(300, "c")]);
    // Rotated twice since: what was between is gone, and said so.
    fs::rename(&path, &older).unwrap();
    append(&path, "400 d\n");
    fs::rename(&path, &older).unwrap();
    append(&path, "500 e\n");
    let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(400, "d"), (500, "e")], Some(Gap::Rotated)));
    // A rotated file cut mid-record (a crash) gives that record as it is.
    let cursor = read.pos.unwrap();
    append(&path, "600 cut");
    fs::rename(&path, &older).unwrap();
    append(&path, "700 f\n");
    let read = read_after(dir.path(), "db", cursor, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(600, "cut"), (700, "f")], None));
    // Truncated under the cursor: read again from its start.
    let cursor = read.pos.unwrap();
    fs::OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
    append(&path, "8 g\n");
    let read = read_after(dir.path(), "db", cursor, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(8, "g")], Some(Gap::Truncated)));
    // No log at all: nothing, and the cursor kept.
    fs::remove_file(&path).unwrap();
    fs::remove_file(&older).unwrap();
    let read = read_after(dir.path(), "db", at_c, 100, LOGS_LIMIT).unwrap();
    assert!(read.records.is_empty() && read.pos == Some(at_c) && read.gap.is_none());
}
