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
    assert_eq!(parse_warm("60000,1"), Ok((Duration::from_secs(60), 1)));
    for bad in ["", "60000", "x,4242", "-1,4242", "0,4242", "600001,4242", "18446744073709551616,4242", "60000,", "60000,0", "60000,-5", "60000,x"] {
        assert!(parse_warm(bad).is_err(), "{bad:?} is refused");
    }
}

type SeamHook = Box<dyn FnMut(&str)>;

thread_local! {
    /// Run at each named point in a supervisor update (see `seam`).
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
        managed: None,
        endpoint_grants: IndexMap::new(),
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
        secrets: Vec::new(),
        secret_socket: None,
        store_leases: Vec::new(),
    };
    let spec = Spec { revision: applied.max(1), shutdown: false, project: Some(project.into()), project_at: Default::default(), token: Some(token.into()), services: IndexMap::from([("web".to_string(), service)]) };
    let instance = Instance {
        generation: None,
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
        unconfirmed_probe_groups: Vec::new(),
        probe_groups_boot: None,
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

/// A child in a process group of its own, ready to be signalled: `sleep`, or one that ignores SIGHUP.
fn child(ignore_hup: bool) -> std::process::Child {
    let script = if ignore_hup { "trap '' HUP; echo; exec sleep 30" } else { "echo; exec sleep 30" };
    let mut command = std::process::Command::new("sh");
    let mut child = command.args(["-c", script]).process_group(0).stdout(std::process::Stdio::piped()).spawn().unwrap();
    child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
    child
}

fn stop(mut child: std::process::Child) -> bool {
    let alive = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    alive
}

/// Release the shell without waiting for EOF. Keep our own writer open too, and observe the exit
/// without reaping.
fn release_probe_child(child: &mut std::process::Child) {
    let pid = child.id();
    child.stdin.as_mut().unwrap().write_all(b"\n").unwrap_or_else(|e| panic!("releasing probe child {pid}: {e}"));
    let until = Instant::now() + Duration::from_secs(5);
    while !has_exited(pid) {
        assert!(Instant::now() < until, "probe child {pid} did not exit after release");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(child_state(pid), ChildState::Exited), "probe child {pid} was already reaped");
}

#[test]
fn shutdown_waits_for_a_live_probe_group_member_and_ignores_its_zombie() {
    use std::os::{fd::OwnedFd, unix::net::UnixStream};
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("probe-worker-0é");
    std::os::unix::fs::symlink("/bin/sh", &helper).unwrap();
    let mut leader = Command::new("sh").args(["-c", "read line && exit 0"]).stdin(Stdio::piped()).process_group(0).spawn().unwrap();
    let group = leader.id();
    let (mut ready, signal) = UnixStream::pair().unwrap();
    ready.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut member = Command::new(helper)
        .args(["-c", "printf + && read line && exit 17"])
        .stdin(Stdio::piped())
        .stdout(OwnedFd::from(signal))
        .process_group(group as i32)
        .spawn()
        .unwrap();
    let mut ack = [0];
    ready.read_exact(&mut ack).unwrap_or_else(|e| panic!("probe member {} did not signal readiness after exec: {e}", member.id()));
    assert_eq!(ack, *b"+", "unexpected readiness byte from probe member {}", member.id());
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{}/stat", member.id()));
        assert!(
            stat.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::InvalidData),
            "expected a truncated non-UTF-8 comm for ready member {}: {stat:?}", member.id()
        );
    }
    release_probe_child(&mut leader);
    let mut probes = ProbeGroups::default();
    let status = probes.finish_with(group, |pid, signal| {
        assert_eq!((pid, signal), (group, libc::SIGKILL));
        assert!(matches!(child_state(pid), ChildState::Exited), "only signal while the leader pins its group");
    });
    assert_eq!(status, Some(0));
    assert_eq!(leader.wait().unwrap_err().raw_os_error(), Some(libc::ECHILD));
    assert!(!probes.poll(true), "shutdown completed with a live group member");
    let state = State { unconfirmed_probe_groups: probes.groups.clone(), ..State::default() };
    let mut earlier: serde_json::Value = serde_json::from_slice(&record_bytes(&state)).unwrap();
    earlier["probe_groups_boot"] = "an-earlier-boot".into();
    fs::write(state_path(dir.path()), serde_json::to_vec(&earlier).unwrap()).unwrap();
    wait_gone(dir.path(), None).unwrap();
    let cleared: serde_json::Value = serde_json::from_slice(&fs::read(state_path(dir.path())).unwrap()).unwrap();
    assert!(cleared.get("unconfirmed_probe_groups").is_none() && cleared.get("probe_groups_boot").is_none());
    assert!(member.try_wait().unwrap().is_none());
    write_state(dir.path(), &state).unwrap();
    assert_eq!(state.unconfirmed_probe_groups, [group]);
    let err = wait_gone(dir.path(), None).unwrap_err();
    assert_eq!(err.code, "stop_unconfirmed");
    assert_eq!(err.details[0]["probe_group"], group);
    assert!(!forget(dir.path()), "the recovery record is still needed");
    let same_boot = State { probe_groups_boot: procinfo::boot_id(), ..state };
    write_state(dir.path(), &same_boot).unwrap();
    assert_eq!(wait_gone(dir.path(), None).unwrap_err().code, "stop_unconfirmed");
    release_probe_child(&mut member);
    assert!(probes.poll(true) && probes.groups.is_empty(), "an unreaped zombie delayed shutdown");
    wait_gone(dir.path(), None).unwrap();
    let cleared = read_state(dir.path()).unwrap().unwrap();
    assert!(cleared.unconfirmed_probe_groups.is_empty() && cleared.probe_groups_boot.is_none(), "a successful recheck left stale group evidence");
    assert_eq!(member.wait().unwrap().code(), Some(17), "the observer signalled the group after reaping its leader");
}

#[test]
fn shutdown_never_signals_or_waits_for_a_reused_probe_group() {
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let mut replacement = Command::new("sh").args(["-c", "read line && exit 17"]).stdin(Stdio::piped()).process_group(0).spawn().unwrap();
    let state = State { unconfirmed_probe_groups: vec![replacement.id()], ..State::default() };
    write_state(dir.path(), &state).unwrap();
    shutdown(dir.path()).unwrap();
    assert!(read_state(dir.path()).unwrap().unwrap().unconfirmed_probe_groups.is_empty());
    release_probe_child(&mut replacement);
    assert_eq!(replacement.wait().unwrap().code(), Some(17), "the replacement was signalled");
}

#[test]
fn an_unavailable_probe_group_scan_is_retried_then_reported_without_blocking() {
    let mut probes = ProbeGroups { groups: vec![123, 456], ..ProbeGroups::default() };
    let unavailable = || Err(std::io::Error::from_raw_os_error(libc::EMFILE).to_string());
    let now = Instant::now();
    assert!(!probes.can_exit(false, unavailable(), now));
    assert!(!probes.can_exit(true, unavailable(), now + Duration::from_secs(10)));
    assert!(!probes.can_exit(true, Ok(()), now + Duration::from_secs(20)), "a live group still blocks shutdown");
    assert!(!probes.can_exit(true, unavailable(), now + Duration::from_secs(21)));
    assert!(!probes.can_exit(true, unavailable(), now + Duration::from_millis(21_999)));
    assert!(probes.can_exit(true, unavailable(), now + Duration::from_secs(22)));
    assert_eq!(probes.groups, [123, 456], "retain both groups as unconfirmed for the caller");
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_or_partial_proc_listing_cannot_confirm_probe_groups_empty() {
    use std::os::fd::AsRawFd;

    const CHILD: &str = "STACK_TEST_PROBE_NOFILE";
    if std::env::var_os(CHILD).is_none() {
        let name = format!("{}::a_failed_or_partial_proc_listing_cannot_confirm_probe_groups_empty", module_path!().split_once("::").unwrap().1);
        let out = std::process::Command::new(std::env::current_exe().unwrap()).args([&name, "--exact", "--test-threads=1"]).env(CHILD, "1").output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
        return;
    }
    let first_free = fs::File::open("/dev/null").unwrap().as_raw_fd() as libc::rlim_t;
    for max in [first_free + 1, 0] {
        let limit = libc::rlimit { rlim_cur: max, rlim_max: max };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let mut groups = vec![u32::MAX];
        assert!(procinfo::retain_probe_groups(&mut groups).is_err());
        assert_eq!(groups, [u32::MAX]);
    }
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
    write(dir.path(), &(spec.clone(), state.clone()));
    assert_eq!(read_spec(dir.path()).unwrap(), Some(spec.clone()));
    assert_eq!(read_state(dir.path()).unwrap(), Some(state.clone()));
    assert_eq!(read_spec_identified(dir.path()).unwrap().0, spec);
    write_state(dir.path(), &state).unwrap();
    let written: serde_json::Value = serde_json::from_slice(&fs::read(state_path(dir.path())).unwrap()).unwrap();
    assert_eq!(written.as_object().unwrap().keys().next().map(String::as_str), Some("schema_version"));
    assert_eq!(written["schema_version"], 1);
    assert_eq!(read_state(dir.path()).unwrap(), Some(state.clone()));
    let bytes = record_bytes(&spec);
    assert_eq!(parse_record::<Spec>(&spec_path(dir.path()), &bytes).unwrap(), spec);
    let mut extra: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    extra["added_later"] = serde_json::json!({ "x": 1 });
    assert_eq!(parse_record::<Spec>(&spec_path(dir.path()), extra.to_string().as_bytes()).unwrap(), spec);
}

#[test]
fn a_spec_with_store_leases_is_never_read_by_a_supervisor_that_would_ignore_them() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spec, state) = record("/checkouts/mine", "mine-token", None, None, 3);
    let plain: serde_json::Value = serde_json::from_slice(&record_bytes(&spec)).unwrap();
    assert_eq!(plain["schema_version"], 1);
    assert!(plain["services"]["web"].get("store_leases").is_none());
    let state_written: serde_json::Value = serde_json::from_slice(&record_bytes(&state)).unwrap();
    assert_eq!(state_written["schema_version"], 1, "plain state must stay readable by older releases");
    spec.services["web"].store_leases = vec![crate::runtime::store::LeaseTarget {
        store: PathBuf::from("/store"),
        tool: "tool".into(),
        version: "1.0.0".into(),
        name: format!("macos-arm64-{}", "a".repeat(16)),
        key: "a".repeat(64),
    }];
    let bytes = record_bytes(&spec);
    let leased: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(leased["schema_version"], 2);
    let path = spec_path(dir.path());
    let e = check_schema_upto(&path, &leased, 1).unwrap_err();
    assert!(e.code == "state_invalid" && e.message.contains("written by a newer Stack"), "{e:?}");
    check_schema_upto(&path, &plain, 1).unwrap();
    assert_eq!(parse_record::<Spec>(&path, &bytes).unwrap(), spec);
}

#[test]
fn pending_probe_groups_require_a_reader_that_rechecks_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = state_path(dir.path());
    let mut state = State { unconfirmed_probe_groups: vec![123, 456], ..State::default() };
    let bytes = record_bytes(&state);
    let pending: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(check_schema_upto(&path, &pending, 2).unwrap_err().code, "state_invalid");
    assert_eq!(pending["schema_version"], 3);
    assert_eq!(parse_record::<State>(&path, &bytes).unwrap(), state);

    state.unconfirmed_probe_groups.clear();
    let cleared: serde_json::Value = serde_json::from_slice(&record_bytes(&state)).unwrap();
    check_schema_upto(&path, &cleared, 1).unwrap();
    assert!(cleared.get("unconfirmed_probe_groups").is_none());
}

#[test]
fn endpoint_generations_do_not_hide_service_grants_or_pending_probe_groups() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spec, mut state) = record("/checkouts/mine", "mine-token", None, None, 3);
    spec.services["web"].secrets = vec!["API_KEY".into()];
    let generation = "a".repeat(64);
    spec.services["web"].endpoint_grants.insert("redis".into(), generation.clone());
    state.services["web"].generation = Some(generation);
    state.unconfirmed_probe_groups = vec![123, 456];
    state.probe_groups_boot = procinfo::boot_id();

    for (path, bytes) in [(spec_path(dir.path()), record_bytes(&spec)), (state_path(dir.path()), record_bytes(&state))] {
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["schema_version"], 5);
        assert_eq!(check_schema_upto(&path, &value, 4).unwrap_err().code, "state_invalid");
    }
    assert_eq!(parse_record::<Spec>(&spec_path(dir.path()), &record_bytes(&spec)).unwrap(), spec);
    assert_eq!(parse_record::<State>(&state_path(dir.path()), &record_bytes(&state)).unwrap(), state);

    spec.services["web"].endpoint_grants.clear();
    state.services["web"].generation = None;
    assert_eq!(spec.schema_version(), 4);
    assert_eq!(state.schema_version(), 3);
    state.unconfirmed_probe_groups.clear();
    state.probe_groups_boot = None;
    assert_eq!(state.schema_version(), 1);
}

#[test]
fn a_service_grant_requires_a_supervisor_that_understands_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut spec, _) = record("/checkouts/mine", "mine-token", None, None, 3);
    spec.services["web"].secrets = vec!["API_KEY".into()];
    let bytes = record_bytes(&spec);
    let grant: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(grant["schema_version"], 4);
    let path = spec_path(dir.path());
    assert_eq!(check_schema_upto(&path, &grant, 3).unwrap_err().code, "state_invalid");
    assert_eq!(parse_record::<Spec>(&path, &bytes).unwrap(), spec);
    let mut command = std::process::Command::new("true");
    let err = grants::receive(&spec.services["web"], &mut command, Default::default()).unwrap_err();
    assert!(err.to_string().contains("grant unavailable"));
    assert_eq!(command.get_envs().count(), 0);
}

#[test]
fn a_grant_is_single_use_and_never_applies_an_incomplete_or_unsafe_answer() {
    use std::os::unix::net::UnixListener;
    let tmp = tempfile::Builder::new().prefix("stack-grant-test-").tempdir_in("/tmp").unwrap();
    let socket = tmp.path().join("grant");
    let (mut spec, _) = record("/checkouts/mine", "mine-token", None, None, 1);
    let service = &mut spec.services["web"];
    service.secret_socket = Some(socket.clone());
    let fake = "fake-private-value";
    for (keys, answer) in [
        (vec!["API_KEY"], format!("[[\"API_KEY\",\"{fake}")),
        (vec!["API_KEY"], format!("[[\"OTHER\",\"{fake}\"]]")),
        (vec!["API_KEY", "OTHER"], format!("[[\"API_KEY\",\"{fake}\"]]")),
        (vec!["API_KEY", "API_KEY"], format!("[[\"API_KEY\",\"{fake}\"],[\"API_KEY\",\"{fake}\"]]")),
        (vec!["API_KEY"], "[[\"API_KEY\",\"short\"]]".into()),
        (vec!["API_KEY"], "[[\"API_KEY\",\"redacted\"]]".into()),
        (vec!["PATH"], format!("[[\"PATH\",\"{fake}\"]]")),
        (vec!["PORT"], format!("[[\"PORT\",\"{fake}\"]]")),
    ] {
        service.secrets = keys.into_iter().map(String::from).collect();
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            peer.write_all(answer.as_bytes()).unwrap();
        });
        let mut command = std::process::Command::new("true");
        let err = grants::receive(service, &mut command, Default::default()).unwrap_err();
        server.join().unwrap();
        assert_eq!(command.get_envs().count(), 0);
        assert!(!err.to_string().contains(fake));
        assert!(grants::receive(service, &mut command, Default::default()).is_err());
        fs::remove_file(&socket).unwrap();
    }
}

#[test]
fn a_grant_for_a_kept_service_expires_when_the_request_finishes() {
    let (mut spec, _) = record("/checkouts/mine", "mine-token", None, None, 1);
    let keys = vec!["API_KEY".to_string()];
    spec.services["web"].secrets = keys.clone();
    let set = vec![(keys[0].clone(), "fake-private-value".to_string())];
    let grant = crate::secrets::Resolved {
        keys, redactor: crate::process::Redactor::granted(&set), set, remove: vec![], warnings: vec![],
    };
    let delivery = grants::Delivery::prepare(&mut spec.services, IndexMap::from([("web".into(), grant)])).unwrap();
    let socket = spec.services["web"].secret_socket.as_deref().unwrap();
    assert!(socket.exists());
    assert!(!String::from_utf8(record_bytes(&spec)).unwrap().contains("fake-private-value"));
    drop(delivery);
    assert!(!socket.exists() && !socket.parent().unwrap().exists());
    let mut command = std::process::Command::new("true");
    assert!(grants::receive(&spec.services["web"], &mut command, Default::default()).is_err());
    assert_eq!(command.get_envs().count(), 0);
}

#[test]
fn service_redaction_streams_complete_lines_without_waiting_for_another_write() {
    let set = vec![("API_KEY".into(), "fake-grant-001".into()), ("MULTI".into(), "fake\nmultiline".into())];
    let redactor = crate::process::Redactor::granted(&set);
    let mut stream = redactor.stream();
    assert_eq!(stream.push(b"ready\n"), b"ready\n");
    assert_eq!(stream.push(b"v=fake-"), b"v=");
    assert_eq!(stream.push(b"grant-001\n"), b"[redacted:API_KEY]\n");
    assert_eq!(stream.push(b"fake\n"), b"");
    assert_eq!(stream.push(b"multiline\n"), b"[redacted:MULTI]\n");
    let mut raw = vec![b'x'; LOG_RECORD_BYTES - 3];
    raw.extend_from_slice(b"fake-grant-001 fake\nmultiline");
    let mut safe = Vec::new();
    redactor.reader(&raw[..]).read_to_end(&mut safe).unwrap();
    assert_eq!(&safe[LOG_RECORD_BYTES - 3..], b"[redacted:API_KEY] [redacted:MULTI]");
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
    assert_eq!(apply(dir.path(), |s| s.shutdown = true).unwrap_err().code, "state_invalid");
    assert_eq!(fs::read(spec_path(dir.path())).unwrap(), spec_bytes);
    assert!(!forget(dir.path()) && dir.path().exists());

    fs::write(spec_path(dir.path()), record_bytes(&spec)).unwrap();
    fs::write(state_path(dir.path()), &state_bytes).unwrap();
    assert_eq!(read_state(dir.path()).unwrap_err().code, "state_invalid");
    assert_eq!(apply(dir.path(), |s| s.shutdown = true).unwrap_err().code, "state_invalid");
    assert_eq!(super::stop(dir.path(), &["web".to_string()]).unwrap_err().code, "state_invalid");
    assert_eq!(fs::read(state_path(dir.path())).unwrap(), state_bytes);
    let unresolved = unresolved(dir.path());
    assert!(unresolved.len() == 1 && unresolved[0]["reason"].as_str().unwrap().contains("newer Stack"), "{unresolved:?}");
    assert!(!forget(dir.path()) && dir.path().exists());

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
    let dir = tempfile::tempdir().unwrap();
    let ours = child(true);
    write(dir.path(), &record("/checkouts/mine", "mine-token", None, Proc::observe(ours.id()), 1));
    let foreign = record("/checkouts/theirs", "their-token", None, None, 1);
    let result = recover_swapping(dir.path(), "apply_poll", foreign.clone());
    let after = files(dir.path());
    stop(ours);
    refused(result, "apply_poll");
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
fn an_expired_up_reports_only_waves_it_did_not_publish() {
    for (point, grant) in ["before_wave", "start_staged", "apply_poll"].into_iter().flat_map(|p| [(p, false), (p, true)]) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ctx = crate::project::Ctx {
            root: root.join("app"), state: root.join("state"), cache: root.join("cache"), data: root.join("data"),
        };
        fs::create_dir(&ctx.root).unwrap();
        let keys = if grant {
            crate::secrets::store::set(&ctx.state, &ctx.root, "API_KEY", "fake-web-secret".into()).unwrap();
            "secrets = ['API_KEY']"
        } else {
            ""
        };
        fs::write(ctx.root.join("stack.toml"), format!("\
[services.api]
run = 'true'
depends_on = ['web']
[services.web]
{keys}
setup = 'touch setup-ran'
run = 'true'
[services.worker]
run = 'true'
depends_on = ['api']
")).unwrap();
        ctx.compile(crate::source::Mode::UseLock, false).unwrap();
        let supervisor = child(true);
        let (mut spec, state) = record(ctx.root.to_str().unwrap(), "test", None, Proc::observe(supervisor.id()), 3);
        spec.services["web"].want = false;
        let original = serde_json::to_vec(&spec).unwrap();
        let path = super::dir(&ctx.state, &ctx.root);
        let target = path.clone();
        let cancel = crate::process::Cancel::new();
        let _call = crate::process::cancellation_scope(Some(cancel.clone()));
        let at_start = cancel.clone();
        let _progress = crate::progress::scope(Some(std::rc::Rc::new(move |event| {
            if (event.step, event.phase) == ("start", crate::progress::Phase::Started) {
                fs::create_dir_all(&target).unwrap();
                write(&target, &(spec.clone(), state.clone()));
                if point == "before_wave" {
                    at_start.cancel();
                }
            }
        })));
        let target = path.clone();
        let expire = move || {
            if point == "start_staged" {
                let staged = fs::read_dir(&target).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with(".tmp")).unwrap();
                let new: Spec = read_record(&staged.path()).unwrap().unwrap();
                assert_eq!(new.revision, 4);
                assert_eq!(new.services["web"].start_seq, 2);
                assert!(new.services["web"].want);
                assert_eq!(new.services["web"].secret_socket.as_ref().is_some_and(|socket| socket.exists()), grant);
                assert_eq!(read_spec(&target).unwrap().unwrap().revision, 3);
            }
            cancel.cancel();
        };
        let result = at_seam(point, 1, expire, || {
            crate::session::up(&ctx, Default::default(), crate::session::DEFAULT_STARTUP_TIMEOUT)
        });
        assert!(stop(supervisor));
        let error = result.unwrap_err();
        assert_eq!(error.code, "timed_out", "{point}: {error:?}");
        let published = point == "apply_poll";
        let expected = if published { serde_json::json!(["api", "worker"]) } else { serde_json::json!(["web", "api", "worker"]) };
        assert_eq!(error.details[0]["cause"]["details"][0]["not_started"], expected, "{point}: {error:?}");
        assert_eq!(ctx.root.join("setup-ran").exists(), point != "before_wave", "{point}");
        if published {
            let sent = read_spec(&path).unwrap().unwrap();
            assert_eq!(sent.revision, 4);
            assert_eq!(sent.services["web"].start_seq, 2);
            let socket = &sent.services["web"].secret_socket;
            assert_eq!(socket.is_some(), grant);
            assert!(!socket.as_ref().is_some_and(|p| p.exists()));
        } else {
            assert!(fs::read(spec_path(&path)).unwrap() == original, "{point}: the stored spec changed");
        }
        assert_eq!(read_state(&path).unwrap().unwrap().applied, 3);
        assert!(fs::read_dir(&path).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".tmp")));
    }
}

#[test]
fn expiry_does_not_prevent_publishing_a_shutdown() {
    if crate::runtime::testutil::rerun_alone() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
    let _deadline = crate::process::deadline_scope(Some(Instant::now()));
    shutdown(dir.path()).unwrap();
    let spec = read_spec(dir.path()).unwrap().unwrap();
    assert!(spec.shutdown && !spec.services["web"].want);
    assert_eq!(read_state(dir.path()).unwrap().unwrap().applied, 2);
}

/// Shut `/checkouts/mine` down (`accounted`: recovering it), with `action` done the second time
/// the answer is looked for.
fn shutdown_with(dir: &Path, accounted: bool, action: impl FnOnce() + 'static) -> Result<()> {
    let (asked, project) = mine();
    at_seam("apply_poll", 2, action, || match accounted {
        true => shutdown_accounted(dir, &Expected { project: &project, token: "mine-token", asked: &asked }),
        false => shutdown(dir),
    })
}

fn kill_and_wait(pid: u32) {
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    while !has_exited(pid) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn what_a_supervisor_killed_before_it_answers_a_shutdown_left_is_stopped_and_recorded() {
    for (accounted, one_stopped) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (supervisor, web, api) = (child(true), child(false), child(false));
        let (mut spec, mut state) = record("/checkouts/mine", "mine-token", Proc::observe(web.id()), Proc::observe(supervisor.id()), 1);
        spec.services.insert("api".into(), spec.services["web"].clone());
        let instance = Instance { process: Proc::observe(api.id()), group: Some(api.id()), ..state.services["web"].clone() };
        state.services.insert("api".into(), instance);
        write(dir.path(), &(spec, state.clone()));
        let (target, supervisor_pid, web_pid) = (state_path(dir.path()), supervisor.id(), web.id());
        let killed = move || {
            if one_stopped {
                kill_and_wait(web_pid);
                let ended = Instance { status: "stopped".into(), process: None, group: None, exit: Some("signal 9".into()), ..state.services["web"].clone() };
                state.services.insert("web".into(), ended);
                replace(&target, &serde_json::to_vec(&state).unwrap());
            }
            kill_and_wait(supervisor_pid);
        };
        let result = shutdown_with(dir.path(), accounted, killed);
        let left = [stop(supervisor), stop(web), stop(api)];
        result.unwrap();
        assert_eq!(left, [false; 3], "accounted {accounted}, one stopped {one_stopped}: still running");
        let state = read_state(dir.path()).unwrap().unwrap();
        assert_eq!((&state.supervisor, state.applied), (&None, 2));
        assert_eq!((state.project.as_deref(), state.token.as_deref()), (Some(Path::new("/checkouts/mine")), Some("mine-token")));
        assert!(state.services.len() == 2 && state.services.values().all(|i| i.status == "stopped" && i.process.is_none() && i.group.is_none()), "{state:?}");
        assert_eq!(state.services["web"].exit.is_some(), one_stopped);
    }
}

/// The supervisor holds its lock and has started `web`, but `state.json` is still the one a dead
/// supervisor left. `web` is this test binary, whose environment macOS shows, so that a stop by
/// token would find it.
#[test]
fn a_shutdown_leaves_what_a_supervisor_has_started_but_not_recorded_to_that_supervisor() {
    for accounted in [false, true] {
        let state = tempfile::tempdir().unwrap();
        let (dir, project) = (state.path().join("supervisors/mine"), state.path().join("mine"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&project).unwrap();
        let token = format!("unrecorded-{}", project.display());
        let ended = child(false);
        let old = Proc::observe(ended.id());
        stop(ended);
        write(&dir, &record(project.to_str().unwrap(), &token, old, None, 1));
        let before = files(&dir).1;
        let _held = crate::state::FileLock::try_acquire(&dir.join("lock")).unwrap().unwrap();
        let mut web = std::process::Command::new(std::env::current_exe().unwrap());
        web.args(["procinfo::tests::sleeper", "--exact", "--ignored"]).env(crate::checkout::TOKEN_VAR, &token).stdout(std::process::Stdio::null());
        let web = web.spawn().unwrap();
        let _deadline = crate::process::deadline_scope(Some(Instant::now() + Duration::from_millis(300)));
        let result = match accounted {
            true => shutdown_accounted(&dir, &Expected { project: &project, token: &token, asked: &["web".to_string()] }),
            false => shutdown(&dir),
        };
        let runs = procinfo::environ_has(web.id(), crate::checkout::TOKEN_VAR, &token);
        stop(web);
        assert_eq!(runs, Some(true), "accounted {accounted}: the service was stopped behind its supervisor");
        assert_eq!(files(&dir).1, before, "accounted {accounted}: a record was written for a supervisor that runs");
        assert_eq!(result.unwrap_err().code, "timed_out", "accounted {accounted}");
    }
}

#[test]
fn a_replacing_supervisors_answer_to_an_earlier_request_does_not_answer_a_shutdown() {
    for accounted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (first, next, web) = (child(true), child(true), child(false));
        write(dir.path(), &record("/checkouts/mine", "mine-token", Proc::observe(web.id()), Proc::observe(first.id()), 1));
        let (target, first_pid) = (state_path(dir.path()), first.id());
        let earlier = serde_json::to_vec(&record("/checkouts/mine", "mine-token", None, Proc::observe(next.id()), 1).1).unwrap();
        let answer = earlier.clone();
        let _deadline = crate::process::deadline_scope(Some(Instant::now() + Duration::from_millis(300)));
        let result = shutdown_with(dir.path(), accounted, move || {
            kill_and_wait(first_pid);
            replace(&target, &answer);
        });
        let left = [stop(first), stop(next), stop(web)];
        assert_eq!(result.unwrap_err().code, "timed_out", "accounted {accounted}");
        assert_eq!(left, [false, true, true], "accounted {accounted}: signalled");
        assert_eq!(files(dir.path()).1, earlier, "accounted {accounted}: the record was settled over");
    }
}

#[test]
fn a_state_that_becomes_unreadable_while_a_change_is_applied_is_never_taken_for_a_dead_supervisor() {
    for (kind, bad, code) in unreadable() {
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

/// The supervisor of a request takes its lock and starts `web` at the first look, and records both
/// only 800 ms later: past the time after which one that never started is replaced. `web` is this test
/// binary, whose environment macOS shows, so that a stop by token would find it.
#[test]
fn a_supervisor_slow_to_record_what_it_started_is_waited_for_and_its_service_not_stopped() {
    let state = tempfile::tempdir().unwrap();
    let (dir, project) = (state.path().join("supervisors/mine"), state.path().join("mine"));
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir(&project).unwrap();
    let project = project.to_str().unwrap().to_string();
    let token = format!("slow-{project}");
    let mut ended = child(false);
    let old = Proc::observe(ended.id());
    ended.kill().unwrap();
    ended.wait().unwrap();
    write(&dir, &record(&project, &token, old, None, 1));
    let web = std::rc::Rc::new(RefCell::new(None));
    let (started, target, carried, mut since) = (web.clone(), dir.clone(), token.clone(), None);
    let mut held = None;
    EVIDENCE_SEAM.with(|seam| {
        *seam.borrow_mut() = Some(Box::new(move |at| {
            if at != "apply_poll" {
                return;
            }
            let since = *since.get_or_insert_with(|| {
                held = crate::state::FileLock::try_acquire(&target.join("lock")).unwrap();
                let mut web = std::process::Command::new(std::env::current_exe().unwrap());
                web.args(["procinfo::tests::sleeper", "--exact", "--ignored"]).env(crate::checkout::TOKEN_VAR, &carried).stdout(std::process::Stdio::null());
                *started.borrow_mut() = Some(web.spawn().unwrap());
                Instant::now()
            });
            if held.is_some() && since.elapsed() >= Duration::from_millis(800) {
                let service = Proc::observe(started.borrow().as_ref().unwrap().id());
                let state = record(&project, &carried, service, Proc::observe(std::process::id()), 2).1;
                replace(&state_path(&target), &serde_json::to_vec(&state).unwrap());
            }
        }))
    });
    let applied = apply(&dir, |_| {});
    EVIDENCE_SEAM.with(|seam| *seam.borrow_mut() = None);
    let web = web.borrow_mut().take().unwrap();
    let runs = procinfo::environ_has(web.id(), crate::checkout::TOKEN_VAR, &token);
    stop(web);
    assert_eq!(applied.unwrap().applied, 2);
    assert_eq!(runs, Some(true), "the service the starting supervisor had started was stopped");
}

/// What the dead supervisor left ignores its stop signal, so stopping it takes [`STOP_GRACE`], as
/// long as a supervisor has to answer.
#[test]
fn a_supervisor_started_after_a_slow_stop_still_has_its_time_to_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut left = std::process::Command::new("sh").args(["-c", "trap '' TERM; echo; exec sleep 60"]).stdout(std::process::Stdio::piped()).process_group(0).spawn().unwrap();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(left.stdout.take().unwrap()), &mut String::new()).unwrap();
    write(dir.path(), &record("/checkouts/mine", "mine-token", Proc::observe(left.id()), None, 1));
    let target = state_path(dir.path());
    let answer = move || {
        let state = record("/checkouts/mine", "mine-token", None, Proc::observe(std::process::id()), 2).1;
        replace(&target, &serde_json::to_vec(&state).unwrap());
    };
    let applied = at_seam("apply_poll", 2, answer, || apply(dir.path(), |_| {}));
    assert!(!stop(left), "the service left behind still runs");
    assert_eq!(applied.unwrap().applied, 2);
}

/// The record names no supervisor, but one holds its lock past [`APPLY_TIMEOUT`]: it exits, or first
/// records itself with an earlier revision and answers a second later, before [`STOP_WAIT`] and the
/// shutdown is confirmed; or it stays, and the shutdown is not.
#[test]
fn a_shutdown_waits_for_the_lock_of_a_supervisor_that_is_gone_as_long_as_for_what_it_stops() {
    std::thread::scope(|scope| {
        for (accounted, holder) in [false, true].into_iter().flat_map(|a| ["exits", "answers", "stays"].map(|h| (a, h))) {
            scope.spawn(move || {
                let dir = tempfile::tempdir().unwrap();
                let publish = |dir: &Path, supervisor, applied| write_state(dir, &record("/checkouts/mine", "mine-token", None, supervisor, applied).1).unwrap();
                write(dir.path(), &record("/checkouts/mine", "mine-token", None, None, 1));
                let held = crate::state::FileLock::try_acquire(&dir.path().join("lock")).unwrap().unwrap();
                let started = Instant::now();
                let (path, (returned, wait)) = (dir.path().to_path_buf(), std::sync::mpsc::channel::<()>());
                let holding = scope.spawn(move || {
                    let _ = wait.recv_timeout(if holder == "stays" { STOP_WAIT * 2 } else { APPLY_TIMEOUT + Duration::from_millis(500) });
                    if holder == "answers" {
                        let supervisor = child(true);
                        publish(&path, Proc::observe(supervisor.id()), 1);
                        std::thread::sleep(Duration::from_secs(1));
                        publish(&path, None, 2);
                        stop(supervisor);
                    }
                    drop(held);
                });
                let (asked, project) = mine();
                let result = match accounted {
                    true => shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked }),
                    false => shutdown(dir.path()),
                };
                let waited = started.elapsed();
                drop(returned);
                holding.join().unwrap();
                assert_eq!(result.map_err(|e| e.code), if holder == "stays" { Err("stop_unconfirmed") } else { Ok(()) }, "accounted {accounted}, the holder {holder}");
                assert!(waited >= if holder == "stays" { STOP_WAIT } else { APPLY_TIMEOUT }, "accounted {accounted}, the holder {holder}: given up early");
            });
        }
    });
}

/// Between a look at a dead supervisor's record and the lock, the record comes to name another
/// process: that one is stopped, not the one it named before.
#[test]
fn what_a_dead_supervisor_left_is_read_again_once_its_lock_is_held() {
    for read in ["apply_read", "wait_read"] {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (child(false), child(false));
        let [before, after] = [&first, &second].map(|c| Some(Proc::observe(c.id()).expect("a child that has written is seen")));
        write(dir.path(), &record("/checkouts/mine", "mine-token", before, None, 1));
        let (target, next) = (state_path(dir.path()), record("/checkouts/mine", "mine-token", after, None, 1).1);
        let result = at_seam(read, 1, move || replace(&target, &record_bytes(&next)), || match read {
            "apply_read" => shutdown(dir.path()),
            _ => wait_gone(dir.path(), None),
        });
        assert_eq!((stop(first), stop(second)), (true, false), "{read}: which of the two still runs, after {result:?}");
        result.unwrap();
    }
}

#[test]
fn a_state_that_becomes_unreadable_while_services_are_waited_for_is_no_evidence_they_stopped() {
    for names in [Some(vec!["web".to_string()]), None] {
        for (kind, bad, code) in unreadable() {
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
        let dir = tempfile::tempdir().unwrap();
        let service = child(false);
        write(dir.path(), &record("/checkouts/mine", "mine-token", Proc::observe(service.id()), None, 1));
        let path = state_path(dir.path());
        let (target, spoiled) = (path.clone(), bad.clone());
        let result = at_seam("state_staged", 1, move || spoil(&target, &spoiled), || wait_gone(dir.path(), None));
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
fn a_preset_helper_without_an_execute_bit_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().canonicalize().unwrap().join("entry/bin");
    fs::create_dir_all(&bin).unwrap();
    for (program, mode) in [("postgres", 0o755), ("initdb", 0o644)] {
        fs::write(bin.join(program), "#!/bin/sh\n").unwrap();
        fs::set_permissions(bin.join(program), fs::Permissions::from_mode(mode)).unwrap();
    }
    let path = std::env::join_paths([bin.clone(), PathBuf::from("/usr/bin")]).unwrap();
    let refused = from_entry(Preset::Postgres, &bin, Some(&path)).unwrap_err();
    assert!(refused.contains("bin/initdb") && refused.contains("is not executable"), "{refused}");
    fs::set_permissions(bin.join("initdb"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(from_entry(Preset::Postgres, &bin, Some(&path)).unwrap(), bin.join("postgres"));
}

#[test]
fn presets_export_what_the_0_1_presets_exported() {
    let none = Secondary::new();
    let pg: IndexMap<_, _> = Preset::Postgres.exports(25085, &none).into_iter().collect();
    assert_eq!(pg["DATABASE_URL"], "postgresql://postgres@127.0.0.1:25085/postgres");
    assert_eq!((pg["PGHOST"].as_str(), pg["PGPORT"].as_str(), pg["PGUSER"].as_str()), ("127.0.0.1", "25085", "postgres"));
    assert_eq!(Preset::Redis.exports(25282, &none), vec![("REDIS_URL", "redis://127.0.0.1:25282".to_string())]);
    assert!(crate::runtime::env::service_urls("svc", Some("custom"), 1, &none).is_empty());
    assert_eq!(preset_ready(Preset::Redis, 9, &none).unwrap(), Ready::Port { port: 9 });
    assert!(matches!(preset_ready(Preset::Nats, 9, &none).unwrap(), Ready::Command { .. }));
    assert_eq!(server_args(Preset::Postgres, "/d", 5, &none), vec!["-D", "/d", "-p", "5", "-h", "127.0.0.1", "-k", ""]);
    let own: Secondary = [("monitor".to_string(), 21001), ("http".to_string(), 21002), ("metrics".to_string(), 21003)].into_iter().collect();
    let exe = std::env::current_exe().unwrap();
    let probe = |port: u16| Ready::Command { command: http_probe_command(&exe, port, "/healthz") };
    assert_eq!(preset_ready(Preset::Nats, 9, &own).unwrap(), probe(21001));
    assert_eq!(preset_ready(Preset::SpiceDb, 9, &own).unwrap(), probe(21002));
    assert!(server_args(Preset::Nats, "/d", 9, &own).contains(&"21001".to_string()));
    let spice = server_args(Preset::SpiceDb, "/d", 9, &own);
    assert!(spice.contains(&"127.0.0.1:21002".to_string()) && spice.contains(&"127.0.0.1:21003".to_string()), "{spice:?}");
    assert!(server_args(Preset::CockroachDb, "/d", 9, &own).contains(&"--http-addr=127.0.0.1:21002".to_string()));
    assert!(Preset::Nats.exports(9, &own).contains(&("NATS_MONITORING_URL", "http://127.0.0.1:21001".to_string())));
}

#[test]
fn single_binary_presets_use_private_working_directories_and_reserved_health_routes() {
    let own: Secondary = [("http", 21002), ("grpc", 21003), ("ui", 21004), ("metrics", 21005)]
        .into_iter().map(|(key, port)| (key.to_string(), port)).collect();
    let data = Path::new("/checkout data");
    let exe = std::env::current_exe().unwrap();
    for (preset, probe_port, path) in [
        (Preset::Mailpit, 21002, "/readyz"),
        (Preset::Meilisearch, 21001, "/health"),
        (Preset::Qdrant, 21001, "/readyz"),
        (Preset::Temporal, 21002, "/api/v1/namespaces"),
    ] {
        let server = Server { preset, binary: Path::new("/release").join(preset.server()) };
        assert_eq!(server.command().get_current_dir(), Some(Path::new("/release")));
        let cmd = server.server_command(data, 21001, &own);
        assert_eq!(cmd.get_current_dir(), Some(data));
        let ready = Ready::Command { command: http_probe_command(&exe, probe_port, path) };
        assert_eq!(preset_ready(preset, 21001, &own).unwrap(), ready);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        match preset {
            Preset::Mailpit => assert!(args.contains(&"--disable-version-check")),
            Preset::Meilisearch => assert!(args.contains(&"--no-analytics") && args.contains(&"127.0.0.1:21001")),
            Preset::Qdrant => {
                let env: IndexMap<_, _> = cmd.get_envs().filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?))).collect();
                assert_eq!(env["QDRANT__SERVICE__HOST"], "127.0.0.1");
                assert_eq!(env["QDRANT__SERVICE__HTTP_PORT"], "21001");
                assert_eq!(env["QDRANT__SERVICE__GRPC_PORT"], "21003");
                assert!(args.contains(&"--disable-telemetry"));
            }
            Preset::Temporal => {
                for pair in [["--ip", "127.0.0.1"], ["--ui-ip", "127.0.0.1"], ["--port", "21001"], ["--http-port", "21002"],
                    ["--ui-port", "21004"], ["--metrics-port", "21005"]] {
                    assert!(args.windows(2).any(|w| w == pair), "{pair:?} in {args:?}");
                }
                assert!(args.contains(&"--disable-config-file") && args.contains(&"--disable-config-env"));
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn single_binary_presets_recognize_their_own_versions_before_touching_data() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("entry 8.8.8 compiled with something");
    let data = root.path().join("data");
    for (preset, output, version) in [
        (Preset::Mailpit, "entry 8.8.8 compiled with something/mailpit v1.35.0 compiled with go1.27.5 on darwin/arm64", "1.35.0"),
        (Preset::Meilisearch, "meilisearch 1.60.1", "1.60.1"),
        (Preset::Qdrant, "qdrant 1.20.3", "1.20.3"),
        (Preset::Temporal, "temporal version 1.10.2 (Server 1.32.3, UI 2.56.4)", "1.10.2"),
    ] {
        let server = fake_server(&bin, preset.name(), preset.server(), output);
        assert_eq!(preset_marker(&server, Some(version)).unwrap(), marker_for(preset.name(), version, false));
        assert_eq!(server_release(preset, "some other binary 1.35.0"), None);
        assert!(init_data(&server, &data, Some("1.99.0"), None, None).unwrap_err().contains("stack.lock pins 1.99.0"));
        write_probe_script(&server.binary, &format!("#!/bin/sh\necho '{output}'\nexit 3\n"));
        assert!(init_data(&server, &data, Some(version), None, None).unwrap_err().contains("version probe failed"));
        assert!(!data.exists());
    }
    assert_eq!(server_release(Preset::Temporal, "temporal version dev (Server 1.32.3, UI 2.56.4)"), None);
    assert_eq!(server_release(Preset::Mailpit, "bin 1.34.1 mailpit dev compiled with go1.27.4"), None);
}

#[test]
fn existing_data_is_kept_only_for_the_same_major_version() {
    let root = tempfile::tempdir().unwrap();
    let p = fake_server(&root.path().join("bin"), "nats", "nats-server", "nats-server: v2.15.3");
    let data = root.path().join("data/nats");
    let e = init_data(&p, &data, Some("3.0.1"), None, None).unwrap_err();
    assert!(e.contains("is version 2.15.3, but stack.lock pins 3.0.1") && !e.contains(VERSION_FILE), "{e}");
    let e = init_data(&p, &data, Some("2.15.4"), None, None).unwrap_err();
    assert!(e.contains("is version 2.15.3, but stack.lock pins 2.15.4"), "{e}");
    assert!(!data.exists(), "nothing initialised by the wrong server");
    init_data(&p, &data, Some("2.15.3"), None, None).unwrap();
    assert_eq!(fs::read_to_string(data.join(STACK_VERSION_FILE)).unwrap(), "nats:2");
    assert!(!data.join(VERSION_FILE).exists(), "the old provider's marker is no longer written");
    init_data(&p, &data, None, None, None).unwrap();
    fs::write(data.join(STACK_VERSION_FILE), "nats:1").unwrap();
    let e = init_data(&p, &data, None, None, None).unwrap_err();
    assert!(e.contains("incompatible nats data") && e.contains("stored nats:1, current nats:2"), "{e}");
    fs::remove_file(data.join(STACK_VERSION_FILE)).unwrap();
    fs::write(data.join("x"), "").unwrap();
    assert!(init_data(&p, &data, None, None, None).unwrap_err().contains("not initialized completely"));
}

#[test]
fn an_origin_is_written_only_into_a_directory_made_with_it() {
    let root = tempfile::tempdir().unwrap();
    let p = fake_server(&root.path().join("bin"), "redis", "redis-server", "Valkey server v=8.1.12 sha=00000000:0");
    let data = root.path().join("data/cache");
    fs::create_dir_all(&data).unwrap();
    init_data(&p, &data, None, None, Some("one")).unwrap();
    let made = contents(&data);
    assert_eq!(made, [(STACK_VERSION_FILE.to_string(), b"redis:valkey-8".to_vec()), (ORIGIN_FILE.to_string(), b"one".to_vec())]);
    for origin in ["one", "two"] {
        assert!(init_data(&p, &data, None, None, Some(origin)).unwrap_err().contains("not opened or published"));
        assert_eq!(contents(&data), made);
    }
    init_data(&p, &data, None, None, None).unwrap();
    assert_eq!(fs::read_dir(data.parent().unwrap()).unwrap().count(), 1);
}

/// The preset `name` with a "server" that prints `version_output`, in `dir`.
fn fake_server(dir: &Path, name: &str, server: &str, version_output: &str) -> Server {
    fs::create_dir_all(dir).unwrap();
    let script = dir.join(server);
    write_probe_script(&script, &format!("#!/bin/sh\necho '{version_output}'\n"));
    Server { preset: Preset::find(name).unwrap(), binary: script }
}

/// Open the executable for writing only in a child.
fn write_probe_script(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$1" > "$2""#, "sh", script])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "writing {} failed: {status}", path.display());
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// What is in `dir` with each file's contents (a directory's are empty), to show nothing
/// there changed.
fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let read = |p: &Path| if p.is_dir() { Vec::new() } else { fs::read(p).unwrap() };
    let mut out: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), read(&p))).collect();
    out.sort();
    out
}

#[test]
fn valkey_marks_redis_data_as_its_own_and_only_the_stack_marker_is_written() {
    assert_eq!(marker_for("redis", "8.1.12", true), "redis:valkey-8");
    assert_eq!(marker_for("redis", "8.2.1", false), "redis:8");
    assert_eq!(marker_for("postgres", "17.12", false), "postgres:17");
    assert!(is_valkey("Valkey server v=8.1.12 sha=00000000:0 malloc=libc bits=64 build=0") && !is_valkey("Redis server v=8.2.1 sha=00000000:0"));

    let root = tempfile::tempdir().unwrap();
    let p = fake_server(&root.path().join("bin"), "redis", "redis-server", "Valkey server v=8.1.12 sha=00000000:0 malloc=libc bits=64 build=0");
    let data = root.path().join("data/cache");
    init_data(&p, &data, Some("8.1.12"), None, None).unwrap();
    assert_eq!(contents(&data), vec![(STACK_VERSION_FILE.to_string(), b"redis:valkey-8".to_vec())], "the stack marker alone");
    init_data(&p, &data, None, None, None).unwrap();
    assert_eq!(read_version_marker(&data), Ok(Some("redis:valkey-8".into())));

    let e = init_data(&p, &root.path().join("data/other"), Some("8.1.13"), None, None).unwrap_err();
    assert!(e.contains("is version 8.1.12, but stack.lock pins 8.1.13") && e.contains("Run `stack install`, then `stack up`") && !e.contains(" where "), "{e}");
    assert!(!root.path().join("data/other").exists());

    let args: Vec<std::ffi::OsString> = ["redis", "/nonexistent/data", "6379", "-", "marker=stack"].iter().map(Into::into).collect();
    assert_eq!(main_preset(&args), 2, "an argument Stack no longer knows");
    assert!(!Path::new("/nonexistent/data").exists());
}

#[test]
fn data_redis_wrote_is_refused_by_valkey_and_left_exactly_as_it_was() {
    let root = tempfile::tempdir().unwrap();
    let valkey = fake_server(&root.path().join("bin"), "redis", "redis-server", "Valkey server v=8.1.12 sha=00000000:0");
    for stored in ["redis:7", "redis:8"] {
        let data = root.path().join(format!("data/{stored}"));
        fs::create_dir_all(data.join("appendonlydir")).unwrap();
        fs::write(data.join(VERSION_FILE), stored).unwrap();
        fs::write(data.join("dump.rdb"), b"REDIS0012").unwrap();
        let before = contents(&data);
        let e = init_data(&valkey, &data, Some("8.1.12"), None, None).unwrap_err();
        assert!(e.contains(&format!("written by Redis {}", &stored[6..])) && e.contains(&format!("stored {stored}")), "{e}");
        assert!(e.contains("Your data has not been changed") && e.contains("`stack down --purge`, then `stack up`"), "{e}");
        assert!(e.contains("BGREWRITEAOF") && e.contains("redis:valkey-8"), "the manual conversion, in a sentence: {e}");
        assert!(!e.contains("migrate-redis"), "{e}");
        assert_eq!(contents(&data), before, "nothing converted, moved, written or deleted");
    }
    let redis = fake_server(&root.path().join("redis-bin"), "redis", "redis-server", "Redis server v=8.2.1 sha=00000000:0");
    let theirs = root.path().join("data/valkey");
    init_data(&valkey, &theirs, None, None, None).unwrap();
    let e = init_data(&redis, &theirs, None, None, None).unwrap_err();
    assert!(e.contains("incompatible redis data") && e.contains("stored redis:valkey-8, current redis:8"), "{e}");
}

#[test]
fn either_marker_is_read_and_two_that_disagree_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let p = fake_server(&root.path().join("bin"), "nats", "nats-server", "nats-server: v2.15.3");
    let data = root.path().join("data/bus");
    assert_eq!(read_version_marker(&data), Ok(None));
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join(VERSION_FILE), "nats:2\n").unwrap();
    init_data(&p, &data, None, None, None).unwrap();
    assert_eq!(contents(&data), vec![(VERSION_FILE.to_string(), b"nats:2\n".to_vec())], "no marker added, the old one untouched");
    fs::write(data.join(STACK_VERSION_FILE), "nats:2").unwrap();
    init_data(&p, &data, None, None, None).unwrap();
    fs::write(data.join(STACK_VERSION_FILE), "nats:3").unwrap();
    let before = contents(&data);
    let e = init_data(&p, &data, None, None, None).unwrap_err();
    assert!(e.contains("conflicting version markers") && e.contains("says nats:3") && e.contains("says nats:2"), "{e}");
    assert_eq!(contents(&data), before);
    fs::remove_file(data.join(VERSION_FILE)).unwrap();
    let e = init_data(&p, &data, None, None, None).unwrap_err();
    assert!(e.contains("stored nats:3, current nats:2"), "{e}");
    fs::remove_file(data.join(STACK_VERSION_FILE)).unwrap();
    fs::write(data.join("x"), "").unwrap();
    assert!(init_data(&p, &data, None, None, None).unwrap_err().contains("not initialized completely"));
    assert_eq!(contents(&data), vec![("x".to_string(), Vec::new())]);
}

/// A store at `root` holding one installed entry of a tool, and where it is.
fn store_entry(root: &Path) -> crate::runtime::store::LeaseTarget {
    use crate::runtime::store::{Artifact, Check, Request, Role, Store};
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_size(10);
    header.set_mode(0o755);
    header.set_cksum();
    builder.append_data(&mut header, "pkg/bin/tool", &b"#!/bin/sh\n"[..]).unwrap();
    let body = builder.into_inner().unwrap().finish().unwrap();
    let fixture = crate::runtime::testutil::serve(crate::runtime::testutil::ok(&body));
    let artifact = Artifact {
        url: format!("http://{}/tool.tar.gz", fixture.addr),
        sha256: crate::hash::sha256_hex(&body),
        size: body.len() as u64,
        format: crate::runtime::archive::Format::TarGz,
        role: Role::Main,
        strip: 1,
        include: Vec::new(),
        name: None,
    };
    let req = Request { tool: "tool".into(), version: "1.0.0".into(), platform: "macos-arm64".into(), bin: vec!["bin".into()], skills_dir: None, artifacts: vec![artifact] };
    let store = Store::open(root.to_path_buf()).with_download_config(crate::runtime::testutil::plain_http());
    let entry = store.install(&req, Check::Lookup).unwrap();
    store.lease_target(&entry)
}

/// Whether anyone holds `target`'s lease: a collection could not take it exclusively.
fn leased(target: &crate::runtime::store::LeaseTarget) -> bool {
    use fs2::FileExt;
    let file = fs::OpenOptions::new().read(true).write(true).open(target.store.join(&target.tool).join(&target.version).join(format!(".lease-{}", target.name))).unwrap();
    file.try_lock_exclusive().is_err()
}

/// Whether the lease on `target` is let go, waiting a little: a test running beside this
/// one may have forked a child that holds a copy of the lease's descriptor until it execs.
fn released(target: &crate::runtime::store::LeaseTarget) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while leased(target) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Makes everything under `root` writable again, so it can be removed.
fn unseal(root: &Path) {
    assert!(std::process::Command::new("chmod").args(["-R", "u+w"]).arg(root).status().unwrap().success());
}

#[test]
fn a_service_holds_its_store_leases_until_it_is_reaped_and_starts_without_none() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let target = store_entry(&store);
    let started = tmp.path().join("started");
    let spec = |leases: Vec<crate::runtime::store::LeaseTarget>| ServiceSpec {
        managed: None,
        endpoint_grants: IndexMap::new(),
        argv: vec!["sh".into(), "-c".into(), format!("touch '{}'; exec sleep 30", started.display())],
        env: IndexMap::from([("PATH".to_string(), "/bin:/usr/bin".to_string())]),
        cwd: tmp.path().to_path_buf(),
        port: 0,
        ready: Ready::Spawned,
        stop_signal: libc::SIGTERM,
        data_dir: None,
        retries: 0,
        want: true,
        start_seq: 1,
        secrets: Vec::new(),
        secret_socket: None,
        store_leases: leases,
    };
    let logs = tmp.path().join("sup");
    let mut writers = LogWriters::default();

    let mut missing = target.clone();
    missing.version = "9.9.9".into();
    let e = launch("web", &spec(vec![target.clone(), missing]), writers.sender(&logs, "web"), Some(&store), Default::default()).map(|_| ()).unwrap_err();
    assert!(e.contains("tool/9.9.9/") && e.contains("is not installed") && e.contains("run `stack install`"), "{e}");
    assert!(released(&target), "the lease taken before the refusal is dropped");
    let other_store = tmp.path().join("other-store");
    assert!(std::process::Command::new("cp").arg("-Rp").arg(&store).arg(&other_store).status().unwrap().success());
    let other_lease = other_store.join(format!("tool/1.0.0/.lease-{}", target.name));
    fs::remove_file(&other_lease).unwrap();
    let foreign = crate::runtime::store::LeaseTarget { store: other_store.clone(), ..target.clone() };
    let e = launch("web", &spec(vec![foreign.clone()]), writers.sender(&logs, "web"), Some(&store), Default::default()).map(|_| ()).unwrap_err();
    assert!(e.contains("not this supervisor's"), "{e}");
    assert!(!other_lease.exists(), "nothing made in the other store");
    let relative = crate::runtime::store::LeaseTarget { store: PathBuf::from("store"), ..target.clone() };
    let e = launch("web", &spec(vec![relative]), writers.sender(&logs, "web"), Some(&store), Default::default()).map(|_| ()).unwrap_err();
    assert!(e.contains("not this supervisor's"), "{e}");
    let e = launch("web", &spec(vec![target.clone()]), writers.sender(&logs, "web"), None, Default::default()).map(|_| ()).unwrap_err();
    assert!(e.contains("not told where Stack's store is"), "{e}");
    assert!(released(&target));
    assert_eq!(told_store(Some(store.clone().into_os_string())), Some(store.clone()));
    assert_eq!(told_store(Some("relative/store".into())), None);
    assert_eq!(told_store(None), None);
    assert!(store_root().is_some_and(|root| root.is_absolute() && root.ends_with("store")));
    let mut traversal = target.clone();
    traversal.name = "../../etc".into();
    let e = launch("web", &spec(vec![traversal]), writers.sender(&logs, "web"), Some(&store), Default::default()).map(|_| ()).unwrap_err();
    assert!(e.contains("cannot be leased"), "{e}");
    std::thread::sleep(Duration::from_millis(100));
    assert!(!started.exists(), "no process was spawned");

    let (process, _output, leases) = launch("web", &spec(vec![target.clone()]), writers.sender(&logs, "web"), Some(&store), Default::default()).unwrap();
    assert_eq!(leases.len(), 1);
    assert!(leased(&target), "a collection cannot take the lease while the service runs");
    signal_group(process.pid, libc::SIGKILL);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !has_exited(process.pid) {
        assert!(Instant::now() < deadline, "the service did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    finish(process.pid);
    assert!(leased(&target), "held until the supervisor lets go, not when the process ends");
    drop(leases);
    assert!(released(&target));

    let (process, _output, leases) = launch("web", &spec(Vec::new()), writers.sender(&logs, "web"), Some(&store), Default::default()).unwrap();
    assert!(leases.is_empty());
    signal_group(process.pid, libc::SIGKILL);
    while !has_exited(process.pid) {
        std::thread::sleep(Duration::from_millis(10));
    }
    finish(process.pid);
    let json = serde_json::to_value(spec(Vec::new())).unwrap();
    assert!(json.get("store_leases").is_none());
    let with = serde_json::to_value(spec(vec![target.clone()])).unwrap();
    assert_eq!(serde_json::from_value::<ServiceSpec>(with).unwrap().store_leases, vec![target]);
    writers.drain(Duration::from_secs(1));
    unseal(&store);
    unseal(&other_store);
}

#[test]
fn a_listing_reads_only_files_and_start_times() {
    let dir = tempfile::tempdir().unwrap();
    let me = procinfo::process(std::process::id()).unwrap();
    let instance = |status: &str, process: Option<Proc>| Instance {
        generation: None,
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
        unconfirmed_probe_groups: Vec::new(),
        probe_groups_boot: None,
        supervisor: Some(live.clone()),
        applied: 1,
        services: [("a".to_string(), instance("running", Some(live.clone()))), ("b".to_string(), instance("running", Some(reused.clone())))].into_iter().collect(),
        project: None,
        token: None,
    };
    write_state(dir.path(), &state).unwrap();
    let listed = daemons(dir.path(), &[("c".into(), 20003)]);
    assert_eq!((listed[0].status.as_str(), listed[0].pid), ("running", Some(me.pid)));
    assert_eq!((listed[1].status.as_str(), listed[1].pid), ("failed", None), "a reused pid is not the service");
    assert_eq!((listed[2].name.as_str(), listed[2].status.as_str()), ("c", "available"));
    write_state(dir.path(), &State { supervisor: Some(reused), ..state.clone() }).unwrap();
    assert_eq!(daemons(dir.path(), &[])[0].status, "orphaned");
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.bootsessionuuid"]).output().unwrap();
        let same = Proc { boot: Some(String::from_utf8(out.stdout).unwrap().trim().to_string()), ..live.clone() };
        assert!(same.alive(), "{same:?}");
    }
    for boot in [Some("another-boot".to_string()), None] {
        let elsewhere = Proc { boot, ..live.clone() };
        assert!(!elsewhere.alive());
        let state = State { supervisor: Some(elsewhere.clone()), applied: 1, services: [("a".to_string(), instance("running", Some(elsewhere)))].into_iter().collect(), project: None, token: None, ..State::default() };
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
    fs::write(&path, numbered(0, 5)).unwrap();
    let cursor = Some(at(dir.path(), "db", false, 60));
    let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 36).unwrap();
    assert_eq!(stamped(&records), expect(2..5));
    assert!(truncated);
    assert_eq!(pos, cursor);
    let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 30).unwrap();
    assert_eq!(stamped(&records), expect(3..5));
    assert!(truncated);
    assert_eq!(pos, cursor);
    assert_eq!(tail_within(dir.path(), "db", 10, None, 60).unwrap().0, records_of(0..5));
    assert_eq!(tail_within(dir.path(), "db", 10, None, 61).unwrap(), (records_of(0..5), false, cursor));

    fs::rename(&path, older_log(&path)).unwrap();
    fs::write(&path, numbered(5, 2)).unwrap();
    let cursor = Some(at(dir.path(), "db", false, 24));
    let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 24 + 36).unwrap();
    assert_eq!(stamped(&records), expect(2..7));
    assert!(truncated);
    assert_eq!(pos, cursor);
    let (records, truncated, pos) = tail_within(dir.path(), "db", 10, None, 24 + 30).unwrap();
    assert_eq!(stamped(&records), expect(3..7));
    assert!(truncated);
    assert_eq!(pos, cursor);
    assert_eq!(stamped(&tail_within(dir.path(), "db", 10, None, 12).unwrap().0), expect(6..7));
    assert_eq!(stamped(&tail_within(dir.path(), "db", 10, None, 18).unwrap().0), expect(6..7));
    append(&path, "1007 rec-07 still bei");
    let (records, _, pos) = tail_within(dir.path(), "db", 10, None, 21 + 24 + 36).unwrap();
    assert_eq!(stamped(&records), expect(2..7));
    assert_eq!(pos, cursor);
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
    while q.room_waiters() == 0 {
        std::thread::yield_now();
    }
    assert_eq!(q.pop(), Some(Queued::Record(vec![b'x'; 8])));
    assert!(waiting.join().unwrap(), "taken once there was room");
    assert_eq!(q.pop(), Some(Queued::Record(vec![b'y'; 8])));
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
    write_log(&q, dir.path(), "svc", false);
    let text = fs::read_to_string(&path).unwrap();
    assert!(header_generation(text.as_bytes()).is_some(), "{text}");
    let lines: Vec<&str> = text.lines().skip(1).collect();
    assert_eq!(lines[0], "1 first");
    assert!(lines[2].ends_with(" [stack] 1 line(s) of output (11 bytes) dropped: the log writer fell behind"), "{text}");
    assert!(lines[2].split(' ').next().unwrap().parse::<u64>().is_ok(), "the note is a stamped record: {text}");
}

#[test]
fn the_end_of_a_process_output_is_acknowledged_only_once_the_log_holds_it() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("logs")).unwrap();
    let (reader, mut writer) = std::io::pipe().unwrap();
    let q = LogQueue::new(LOG_QUEUE_BYTES);
    let (written, output) = std::sync::mpsc::sync_channel(1);
    let pumping = {
        let s = q.sender();
        std::thread::spawn(move || pump(reader, s, Some(written)))
    };
    writer.write_all(b"why it failed\nlast words").unwrap();
    drop(writer);
    pumping.join().unwrap();
    assert!(output.recv_timeout(Duration::from_millis(100)).is_err());
    let log = dir.path().join("logs/web.log");
    assert!(!log.exists());
    let writing = {
        let (q, dir) = (q.clone(), dir.path().to_path_buf());
        std::thread::spawn(move || write_log(&q, &dir, "web", false))
    };
    output.recv_timeout(Duration::from_secs(10)).expect("acknowledged once written");
    let text = fs::read_to_string(&log).unwrap();
    let bodies: Vec<&str> = text.lines().skip(1).map(|l| l.split_once(' ').unwrap().1).collect();
    assert_eq!(bodies, ["why it failed", "last words"], "{text}");
    writing.join().unwrap();
}

#[test]
fn a_long_line_is_stored_as_bounded_records_and_a_last_partial_line_completed() {
    let (reader, mut writer) = std::io::pipe().unwrap();
    let q = LogQueue::new(LOG_QUEUE_BYTES);
    let pumping = {
        let s = q.sender();
        std::thread::spawn(move || pump(reader, s, None))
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
    append(&path, "200 bb\n");
    fs::rename(&path, older_log(&path)).unwrap();
    append(&path, "300 cccccccccc\n300 cccccccccc\n");
    let first = read_after(dir.path(), "db", pos, 100, 16).unwrap();
    assert_eq!((lines(&first), first.more, first.gap), (vec![(200, "bb")], true, None));
    let second = read_after(dir.path(), "db", first.pos.unwrap(), 100, 16).unwrap();
    assert_eq!((lines(&second), second.more), (vec![(300, "cccccccccc")], true));
    let third = read_after(dir.path(), "db", second.pos.unwrap(), 100, 16).unwrap();
    assert_eq!((lines(&third), third.more), (vec![(300, "cccccccccc")], false));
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
    fs::write(dir.path().join("spec.log"), "1 dummy\n").unwrap();
    for name in ["../spec", "a/b", "..", "", "nul\0"] {
        assert_eq!(tail(dir.path(), name, 10, None).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
        assert_eq!(read_after(dir.path(), name, pos, 10, LOGS_LIMIT).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
    }
    symlink(&outside, logs.join("web.log")).unwrap();
    refused("web", "symbolic link");
    let q = LogQueue::new(1024);
    let s = q.sender();
    assert!(s.send(b"2 a dummy record\n".to_vec(), Duration::ZERO));
    drop(s);
    write_log(&q, dir.path(), "web", false);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "1 dummy line of another checkout\n", "written through the link");
    fs::remove_file(logs.join("web.log")).unwrap();
    symlink(&outside, logs.join("web.log.1")).unwrap();
    refused("web", "symbolic link");
    fs::remove_file(logs.join("web.log.1")).unwrap();
    let moved = dir.path().join("logs-elsewhere");
    fs::rename(&logs, &moved).unwrap();
    fs::write(elsewhere.path().join("web.log"), "1 dummy\n").unwrap();
    symlink(elsewhere.path(), &logs).unwrap();
    refused("web", "symbolic link");
    fs::remove_file(&logs).unwrap();
    fs::rename(&moved, &logs).unwrap();
    let fifo = std::ffi::CString::new(logs.join("pipe.log").into_os_string().into_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    refused("pipe", "not a regular file");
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
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "svc");
    fs::write(&path, "1 first\n2 cut sho").unwrap();
    let q = LogQueue::new(8);
    let s = q.sender();
    assert!(s.send(b"3 kept\n".to_vec(), Duration::ZERO));
    assert!(!s.send(b"4 dropped\n".to_vec(), Duration::ZERO));
    drop(s);
    write_log(&q, dir.path(), "svc", false);
    let text = fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[..3], ["1 first", "2 cut sho", "3 kept"], "{text}");
    assert!(lines[3].ends_with(" [stack] 1 line(s) of output (10 bytes) dropped: the log writer fell behind"), "{text}");
    assert!(text.ends_with('\n') && lines.len() == 4, "{text}");
    let (records, _, _) = tail(dir.path(), "svc", 10, None).unwrap();
    assert!(records[3].at_ms > 0 && records[3].line.starts_with("[stack] "), "the note is a record of its own: {records:?}");

    let mut out = LogOut::open(dir.path(), "svc", false).unwrap();
    assert!(!out.cut);
    out.file = fs::File::open(&path).unwrap();
    assert!(out.append(b"5 never\n").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    let mut again = LogOut::open(dir.path(), "svc", false).unwrap();
    again.append(b"6 after\n").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{text}6 after\n"));
}

#[test]
fn a_cursor_returns_each_record_once_with_its_stamp_repeats_included() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("logs")).unwrap();
    let path = log_path(dir.path(), "db");
    append(&path, "100 same\n200 same\n300 part");
    let (records, _, pos) = tail(dir.path(), "db", 10, None).unwrap();
    assert_eq!(records.iter().map(|r| (r.at_ms, r.line.as_str())).collect::<Vec<_>>(), [(100, "same"), (200, "same")]);
    let pos = pos.unwrap();
    assert_eq!(pos.offset, 18);
    let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
    assert!(read.records.is_empty() && read.pos == Some(pos) && read.gap.is_none() && !read.more);
    append(&path, "ial\n400 same\nunstamped\n");
    let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
    assert_eq!(lines(&read), [(300, "partial"), (400, "same"), (0, "unstamped")]);
    let again = read_after(dir.path(), "db", read.pos.unwrap(), 100, LOGS_LIMIT).unwrap();
    assert!(again.records.is_empty() && again.pos == read.pos);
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
    let read = read_after(dir.path(), "db", start, 2, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.more), (vec![(100, "a"), (200, "b")], false));
    let read = read_after(dir.path(), "db", start, 100, 12).unwrap();
    assert_eq!((lines(&read), read.more), (vec![(100, "a"), (200, "b")], false));
    let read = read_after(dir.path(), "db", start, 1, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.more), (vec![(100, "a")], true));
    let end = read_after(dir.path(), "db", start, 2, LOGS_LIMIT).unwrap().pos.unwrap();
    assert!(!read_after(dir.path(), "db", end, 0, LOGS_LIMIT).unwrap().more);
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
    fs::rename(&older, &spare).unwrap();
    fs::rename(&path, &older).unwrap();
    let mut file = fs::OpenOptions::new().write(true).truncate(true).open(&spare).unwrap();
    file.write_all(&gen.map(log_header).unwrap_or_default()).unwrap();
    file.write_all(text.as_bytes()).unwrap();
    fs::rename(&spare, &path).unwrap();
}

#[test]
fn a_cursor_two_rotations_behind_is_never_taken_for_a_new_file_on_its_recycled_inode() {
    use std::os::unix::fs::MetadataExt;
    let a = "100 a1\n200 a2\n";
    let equal = "400 c1\n500 c2\n";
    let grown = "400 c1\n500 c2\n600 c3\n";
    let shorter = "4 c\n";
    let b = |gen: Option<u128>| format!("{}300 b\n", gen.map(|g| String::from_utf8(log_header(g)).unwrap()).unwrap_or_default());
    let records = |text: &str| -> Vec<(u64, String)> { text.lines().map(Record::parse).map(|r| (r.at_ms, r.line)).collect() };
    let got = |read: &LogRead| -> Vec<(u64, String)> { read.records.iter().map(|r| (r.at_ms, r.line.clone())).collect() };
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
        append(&path, "700 next\n");
        let next = read_after(dir.path(), "db", read.pos.unwrap(), 100, LOGS_LIMIT).unwrap();
        assert_eq!((got(&next), next.gap), (records("700 next\n"), None), "{case}");
    }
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
    let v1 = LogPos { gen: None, check: None, ..pos };
    let read = read_after(dir.path(), "db", v1, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(100, "a"), (200, "b")], Some(Gap::Rotated)));
    assert_eq!(read.pos, Some(pos), "the cursor it gives is a checked one");
    fs::rename(&path, older_log(&path)).unwrap();
    fs::write(&path, [log_header(8), b"300 c\n".to_vec()].concat()).unwrap();
    let read = read_after(dir.path(), "db", v1, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(100, "a"), (200, "b"), (300, "c")], Some(Gap::Rotated)));
    let at_c = read.pos.unwrap();
    fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(HEADER_LEN as u64).unwrap();
    append(&path, "4 xxxxxxx\n5 y\n");
    let read = read_after(dir.path(), "db", at_c, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(4, "xxxxxxx"), (5, "y")], Some(Gap::Truncated)));
    let at_y = read.pos.unwrap();
    fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(0).unwrap();
    append(&path, "6 zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\n");
    let read = read_after(dir.path(), "db", at_y, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(6, "z".repeat(61).as_str())], Some(Gap::Truncated)));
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
    fs::write(dir.path().join("logs/svc.log.new"), "junk").unwrap();
    let mut out = LogOut::open(dir.path(), "svc", false).unwrap();
    let first = generation(&path).expect("a header");
    assert!(!dir.path().join("logs/svc.log.new").exists());
    assert_eq!((out.len, out.cut), (HEADER_LEN as u64, false));
    out.append(b"1 a\n").unwrap();
    let out = out.rotate(dir.path(), "svc").unwrap();
    let second = generation(&path).expect("a header");
    assert_eq!(generation(&older_log(&path)), Some(first));
    assert_ne!(first, second);
    drop(out);
    let mut again = LogOut::open(dir.path(), "svc", false).unwrap();
    again.append(b"2 b\n").unwrap();
    assert_eq!(generation(&path), Some(second));
    fs::write(&path, "").unwrap();
    LogOut::open(dir.path(), "svc", false).unwrap();
    assert!(generation(&path).is_some_and(|g| g != second));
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
    append(&path, "200 b\n");
    fs::rename(&path, &older).unwrap();
    append(&path, "300 c\n");
    let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(200, "b"), (300, "c")], None));
    let at_c = read.pos.unwrap();
    let one = read_after(dir.path(), "db", pos, 1, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&one), one.more), (vec![(200, "b")], true));
    let next = read_after(dir.path(), "db", one.pos.unwrap(), 1, LOGS_LIMIT).unwrap();
    assert_eq!(lines(&next), [(300, "c")]);
    fs::rename(&path, &older).unwrap();
    append(&path, "400 d\n");
    fs::rename(&path, &older).unwrap();
    append(&path, "500 e\n");
    let read = read_after(dir.path(), "db", pos, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(400, "d"), (500, "e")], Some(Gap::Rotated)));
    let cursor = read.pos.unwrap();
    append(&path, "600 cut");
    fs::rename(&path, &older).unwrap();
    append(&path, "700 f\n");
    let read = read_after(dir.path(), "db", cursor, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(600, "cut"), (700, "f")], None));
    let cursor = read.pos.unwrap();
    fs::OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
    append(&path, "8 g\n");
    let read = read_after(dir.path(), "db", cursor, 100, LOGS_LIMIT).unwrap();
    assert_eq!((lines(&read), read.gap), (vec![(8, "g")], Some(Gap::Truncated)));
    fs::remove_file(&path).unwrap();
    fs::remove_file(&older).unwrap();
    let read = read_after(dir.path(), "db", at_c, 100, LOGS_LIMIT).unwrap();
    assert!(read.records.is_empty() && read.pos == Some(at_c) && read.gap.is_none());
}

/// The path the checks below ask for, which nothing else asks a port: a connection asking
/// for another (from a process that kept a port number this test's listener was then given)
/// is not the check's.
const PROBE_PATH: &str = "/stack-http-probe-test";
/// How long a test's server waits for the check, and the check's timeout where that is not
/// what is tested: long enough for a loaded machine, and a test fails rather than hangs.
const BOUND: Duration = Duration::from_secs(30);

/// The first connection on `listener` whose request line asks for [`PROBE_PATH`] (directly
/// or as a proxy's absolute URL), found by `until` or `None`: with what it sent, its whole
/// request head when `whole_head`, else at least that line. No one peer is waited on: every
/// connection is read as its bytes come, and one asking for another path, or closing, is
/// dropped (a stray connection to a port number this listener was given is not the check).
fn find_check(listener: &std::net::TcpListener, until: Instant, whole_head: bool) -> Option<(std::net::TcpStream, String)> {
    listener.set_nonblocking(true).unwrap();
    let mut peers: Vec<(std::net::TcpStream, Vec<u8>)> = Vec::new();
    while Instant::now() < until {
        while let Ok((conn, _)) = listener.accept() {
            conn.set_nonblocking(true).unwrap();
            peers.push((conn, Vec::new()));
        }
        let mut i = 0;
        while i < peers.len() {
            let (conn, got) = &mut peers[i];
            let mut buf = [0u8; 4096];
            let open = match conn.read(&mut buf) {
                Ok(0) => false,
                Ok(n) => {
                    got.extend_from_slice(&buf[..n]);
                    true
                }
                Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
            };
            let line = got.windows(2).position(|w| w == b"\r\n").map(|end| String::from_utf8_lossy(&got[..end]).into_owned());
            let asks = line.map(|l| l.split(' ').nth(1).is_some_and(|target| target.ends_with(PROBE_PATH)));
            let found = asks == Some(true) && (!whole_head || got.windows(4).any(|w| w == b"\r\n\r\n"));
            if found {
                let (conn, got) = peers.swap_remove(i);
                conn.set_nonblocking(false).unwrap();
                return Some((conn, String::from_utf8_lossy(&got).into_owned()));
            }
            if asks == Some(false) || !open || got.len() > 65_536 {
                peers.swap_remove(i);
            } else {
                i += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

/// Whether a connection to `listener` asked for [`PROBE_PATH`], directly or through it as a
/// proxy: what reached it is looked at for a second.
fn asked_for_the_check(listener: &std::net::TcpListener) -> bool {
    find_check(listener, Instant::now() + Duration::from_secs(1), false).is_some()
}

/// A loopback server that answers the check with `answer`, then closes the connection; the
/// request head it read. Its thread ends by [`BOUND`] whatever the check does.
fn http_server(answer: impl Into<String>) -> (u16, std::thread::JoinHandle<String>) {
    http_server_then(answer, |_| {})
}

/// [`http_server`], with `end` given the connection once the answer is written.
fn http_server_then(answer: impl Into<String>, end: impl FnOnce(std::net::TcpStream) + Send + 'static) -> (u16, std::thread::JoinHandle<String>) {
    let answer = answer.into();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let until = Instant::now() + BOUND;
    let server = std::thread::spawn(move || {
        let (mut conn, head) = find_check(&listener, until, true).expect("the check never came");
        let _ = conn.write_all(answer.as_bytes());
        end(conn);
        head
    });
    (port, server)
}

/// The test server answers the check while an earlier connection, part of a request sent,
/// stays open and silent.
#[test]
fn http_probe_test_server_serves_the_check_past_an_idle_connection() {
    let (port, server) = http_server("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
    let mut idle = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    idle.write_all(b"GET ").unwrap();
    assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
    server.join().unwrap();
    drop(idle);
}

#[test]
fn http_probe_passes_on_a_success_status() {
    let (port, server) = http_server("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
    assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
    let head = server.join().unwrap().to_ascii_lowercase();
    assert!(head.starts_with(&format!("get {PROBE_PATH} http/1.1\r\n")), "{head:?}");
    assert!(head.contains(&format!("host: 127.0.0.1:{port}\r\n")), "{head:?}");
    assert!(!head.contains("accept-encoding"), "{head:?}");
}

#[test]
fn http_probe_fails_when_nothing_listens() {
    let e = http_ready(0, PROBE_PATH, BOUND).unwrap_err();
    assert!(e.starts_with("http://127.0.0.1:0/") && !e.contains("no complete answer"), "{e}");
    assert_eq!(main_http_probe(&["0".into(), PROBE_PATH.into()]), 1);
    assert_eq!(main_http_probe(&["0".into()]), 2);
    assert_eq!(main_http_probe(&["port".into(), PROBE_PATH.into()]), 2);
}

#[test]
fn http_probe_fails_on_an_error_status_and_takes_a_redirect_as_an_answer() {
    for (answer, code) in [("HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n", 503), ("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n", 404)] {
        let (port, server) = http_server(answer);
        let e = http_ready(port, PROBE_PATH, BOUND).unwrap_err();
        assert!(e.ends_with(&format!("the server answered HTTP {code}")), "{e}");
        server.join().unwrap();
    }
    let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let answer = format!("HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{}{PROBE_PATH}\r\ncontent-length: 0\r\n\r\n", elsewhere.local_addr().unwrap().port());
    let (port, server) = http_server(answer);
    assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
    server.join().unwrap();
    assert!(!asked_for_the_check(&elsewhere));
}

#[test]
fn http_probe_needs_the_whole_body_however_long() {
    let body = "a".repeat(65_536);
    let (port, server) = http_server(format!("HTTP/1.1 200 OK\r\ncontent-length: 65537\r\n\r\n{body}"));
    let e = http_ready(port, PROBE_PATH, BOUND).unwrap_err();
    assert!(!e.contains("no complete answer") && !e.contains("answered HTTP"), "{e}");
    server.join().unwrap();
    let body = "a".repeat(300_000);
    let (port, server) = http_server(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}", body.len()));
    assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
    server.join().unwrap();
}

#[test]
fn http_probe_gives_up_at_its_timeout() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let e = http_ready(port, PROBE_PATH, Duration::from_millis(300)).unwrap_err();
    assert_eq!(e, format!("http://127.0.0.1:{port}{PROBE_PATH}: no complete answer within 300ms"));
    drop(listener);
}

/// A known body-handling difference from `curl -fsS`, accepted (see [`http_ready`]): a
/// complete body labelled gzip, unasked, that is not gzip fails (curl passed it).
#[test]
fn http_probe_rejects_an_unasked_invalid_gzip_body_known_difference() {
    let (port, server) = http_server("HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: 4\r\n\r\nnope");
    let e = http_ready(port, PROBE_PATH, BOUND).unwrap_err();
    assert!(e.contains("gzip decompression failed"), "{e}");
    server.join().unwrap();
}

/// A known body-handling difference from `curl -fsS`, accepted (see [`http_ready`]): a
/// chunked body closed after its final `0` chunk line, before the blank line that ends it,
/// passes (curl: exit 18).
#[test]
fn http_probe_accepts_an_unterminated_final_chunk_known_difference() {
    let (port, server) = http_server("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n");
    assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
    server.join().unwrap();
}

/// A known body-handling difference from `curl -fsS`, accepted (see [`http_ready`]): a body
/// framed by the connection's close that ends in a reset passes (curl: exit 56).
#[test]
fn http_probe_accepts_a_reset_ending_a_close_delimited_body_known_difference() {
    const BODY: usize = 64 * 1024 * 1024;
    let (port, server) = http_server_then("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n", |mut conn| {
        use std::os::fd::AsRawFd;
        conn.set_write_timeout(Some(BOUND)).unwrap();
        let chunk = vec![b'a'; 64 * 1024];
        for written in (0..BODY).step_by(chunk.len()) {
            conn.write_all(&chunk).unwrap_or_else(|e| panic!("the check stopped reading the body after {written} bytes: {e}"));
        }
        #[cfg(target_os = "macos")]
        {
            let until = Instant::now() + BOUND;
            loop {
                let mut queued: libc::c_int = 0;
                let mut len = std::mem::size_of_val(&queued) as libc::socklen_t;
                let rc = unsafe {
                    libc::getsockopt(conn.as_raw_fd(), libc::SOL_SOCKET, libc::SO_NWRITE, std::ptr::addr_of_mut!(queued).cast(), &mut len)
                };
                assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
                if queued == 0 {
                    break;
                }
                assert!(Instant::now() < until, "{queued} bytes still waiting for the probe");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let linger = libc::linger { l_onoff: 1, l_linger: 0 };
        let set = unsafe { libc::setsockopt(conn.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, (&linger as *const libc::linger).cast(), std::mem::size_of::<libc::linger>() as libc::socklen_t) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
    });
    assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
    server.join().unwrap();
}

/// The command [`preset_ready`] gives reaches the executable whole through `sh`, whatever
/// its path holds.
#[test]
fn http_probe_command_reaches_its_executable_through_sh() {
    let dir = tempfile::tempdir().unwrap();
    let odd = dir.path().join("it's a $HOME dir");
    fs::create_dir(&odd).unwrap();
    let exe = odd.join("stack");
    write_probe_script(&exe, "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\"\n");
    let out = std::process::Command::new("/bin/sh").args(["-c", &http_probe_command(&exe, 21001, PROBE_PATH)]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{}\n{HTTP_PROBE}\n21001\n{PROBE_PATH}\n", exe.display()));
}

/// Run again as a child with every proxy variable naming a server of its own: the check
/// still goes straight to the port, and the proxy is never contacted.
#[test]
fn http_probe_ignores_proxy_variables() {
    const CHILD: &str = "STACK_TEST_HTTP_PROBE_PORT";
    if let Some(port) = std::env::var_os(CHILD) {
        let port: u16 = port.to_str().unwrap().parse().unwrap();
        assert_eq!(http_ready(port, PROBE_PATH, BOUND), Ok(()));
        return;
    }
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://127.0.0.1:{}", proxy.local_addr().unwrap().port());
    let (port, server) = http_server("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
    let name = format!("{}::http_probe_ignores_proxy_variables", module_path!().split_once("::").unwrap().1);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child.args([name.as_str(), "--exact", "--test-threads=1"]).env(CHILD, port.to_string());
    for var in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        child.env(var, &proxy_url);
    }
    child.env_remove("no_proxy").env_remove("NO_PROXY");
    let out = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    server.join().unwrap();
    assert!(!asked_for_the_check(&proxy));
}

#[test]
fn only_records_requiring_authenticated_endpoints_need_schema_five() {
    use crate::manifest::LocalEndpoints;
    use crate::security::Kind;
    let (mut spec, mut state) = record("/example", "checkout", None, None, 1);
    assert_eq!(spec.schema_version(), 1);
    assert_eq!(state.schema_version(), 1);
    spec.services["web"].endpoint_grants.insert("db".into(), "generation".into());
    assert_eq!(spec.schema_version(), AUTH_SCHEMA_VERSION);
    spec.services["web"].endpoint_grants.clear();
    spec.services["web"].managed = Some(Managed { kind: Kind::Redis, mode: LocalEndpoints::Uds });
    state.services["web"].generation = Some("generation".into());
    for bytes in [record_bytes(&spec), record_bytes(&state)] {
        let value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(check_schema_upto(Path::new("record"), &value, 4).unwrap_err().code, "state_invalid");
        check_schema(Path::new("record"), &value).unwrap();
    }
    state.services = settled(&state.services);
    assert_eq!(state.schema_version(), 1);
}

#[test]
fn private_log_rotation_and_a_hard_link_in_the_staging_slot() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join("logs")).unwrap();
    let preserved = dir.join("other");
    fs::write(&preserved, b"keep").unwrap();
    let staging = dir.join("logs/db.log.new");
    fs::hard_link(&preserved, &staging).unwrap();
    assert!(LogOut::open(dir, "db", true).is_err());
    assert_eq!(fs::read(&preserved).unwrap(), b"keep");
    fs::remove_file(staging).unwrap();
    let mut log = LogOut::open(dir, "db", true).unwrap();
    log.append(b"1234 fixture\n").unwrap();
    let _log = log.rotate(dir, "db").unwrap();
    for name in ["db.log", "db.log.1"] {
        assert_eq!(fs::metadata(dir.join("logs").join(name)).unwrap().mode() & 0o777, 0o600);
    }
}

/// A rotation while the two log files are opened neither hides the lines it moved to the rotated
/// file nor returns them twice.
#[test]
fn logs_opened_across_a_rotation_are_the_files_of_one_moment() {
    for (earlier, rotate_at) in [(false, 1), (true, 1), (true, 2)] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir(dir.join("logs")).unwrap();
        let mut writer = LogOut::open(dir, "web", false).unwrap();
        if earlier {
            writer.append(b"100 gone\n").unwrap();
            writer = writer.rotate(dir, "web").unwrap();
        }
        writer.append(b"200 retained\n").unwrap();
        let (mut writer, mut opened) = (Some(writer), 0);
        let (current, older) = open_together(|older| {
            if opened == rotate_at {
                writer.take().unwrap().rotate(dir, "web")?.append(b"300 new\n")?;
            }
            opened += 1;
            open_log(dir, "web", older)
        })
        .unwrap();
        let text = |log: Option<Opened>| {
            let mut log = log.unwrap();
            let records = records_from(&mut log, HEADER_LEN as u64, 10, LOGS_LIMIT, LOGS_LIMIT, true).unwrap().0;
            records.into_iter().map(|(r, ..)| r.line).collect::<Vec<_>>()
        };
        assert_eq!((text(older), text(current)), (vec!["retained".to_string()], vec!["new".to_string()]), "earlier {earlier}, rotated at open {rotate_at}");
    }
}

#[test]
fn a_recovering_shutdown_stops_nothing_on_a_record_that_lost_its_evidence_after_the_first_check() {
    let dir = tempfile::tempdir().unwrap();
    let web = child(false);
    write(dir.path(), &record("/checkouts/mine", "mine-token", Proc::observe(web.id()), None, 1));
    let path = state_path(dir.path());
    let lost = record("/checkouts/mine", "mine-token", None, None, 0).1;
    let (asked, project) = mine();
    let result = at_seam("spec_staged", 1, move || replace(&path, &record_bytes(&lost)), || {
        shutdown_accounted(dir.path(), &Expected { project: &project, token: "mine-token", asked: &asked })
    });
    assert!(stop(web), "the service was stopped");
    assert_eq!(result.unwrap_err().code, "state_invalid");
    assert_eq!(read_state(dir.path()).unwrap().unwrap().applied, 0, "the record was replaced");
}

/// A supervisor that answered a stop and then died, leaving `web` running.
fn died_after_its_answer(dir: &Path, shutdown: bool) -> std::process::Child {
    let (first, web) = (child(true), child(false));
    let (mut spec, mut state) = record("/checkouts/mine", "mine-token", Proc::observe(web.id()), Proc::observe(first.id()), 2);
    spec.shutdown = shutdown;
    spec.services["web"].want = false;
    state.services["web"].status = "stopping".into();
    write(dir, &(spec, state));
    stop(first);
    web
}

#[test]
fn no_supervisor_takes_over_while_what_a_dead_one_left_is_stopped_and_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let web = died_after_its_answer(dir.path(), true);
    let (path, taken) = (dir.path().join("lock"), std::rc::Rc::new(RefCell::new(None)));
    let takeover = taken.clone();
    let (asked, project) = mine();
    let expected = Expected { project: &project, token: "mine-token", asked: &asked };
    let result = at_seam("state_staged", 1, move || *takeover.borrow_mut() = Some(crate::state::FileLock::try_acquire(&path).unwrap().is_some()), || {
        wait_gone_with(dir.path(), None, Some(&expected))
    });
    let left = stop(web);
    result.unwrap();
    assert!(!left, "the service left behind still runs");
    assert_eq!(*taken.borrow(), Some(false), "the lock was free while the record was replaced");
}

#[test]
fn a_named_stop_leaves_what_a_dead_supervisor_left_to_the_one_that_took_over() {
    let dir = tempfile::tempdir().unwrap();
    let web = died_after_its_answer(dir.path(), false);
    let _held = crate::state::FileLock::try_acquire(&dir.path().join("lock")).unwrap().unwrap();
    let _deadline = crate::process::deadline_scope(Some(Instant::now() + Duration::from_millis(150)));
    let result = wait_gone(dir.path(), Some(&["web".into()]));
    assert!(stop(web), "the service was stopped behind the new supervisor");
    assert_eq!(result.unwrap_err().code, "stop_unconfirmed");
}

/// The last state, naming a probe group with a live process, is published after the wait read one
/// with no service left; the supervisor then exits and its lock is free.
#[test]
fn a_shutdown_is_not_confirmed_on_a_state_read_before_the_supervisors_last_one() {
    use std::process::{Command, Stdio};
    for accounted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let supervisor = child(true);
        let mut leader = Command::new("sh").args(["-c", "read line"]).stdin(Stdio::piped()).process_group(0).spawn().unwrap();
        let group = leader.id();
        let member = Command::new("sleep").arg("30").process_group(group as i32).spawn().unwrap();
        release_probe_child(&mut leader);
        leader.wait().unwrap();
        let running = record("/checkouts/mine", "mine-token", None, Proc::observe(supervisor.id()), 1);
        write(dir.path(), &running);
        let last = State { supervisor: None, unconfirmed_probe_groups: vec![group], probe_groups_boot: procinfo::boot_id(), ..running.1 };
        let held = crate::state::FileLock::try_acquire(&dir.path().join("lock")).unwrap().unwrap();
        let (target, supervisor_pid) = (dir.path().to_path_buf(), supervisor.id());
        let exits = move || {
            write_state(&target, &last).unwrap();
            kill_and_wait(supervisor_pid);
            drop(held);
        };
        let (asked, project) = mine();
        let expected = Expected { project: &project, token: "mine-token", asked: &asked };
        let result = at_seam("wait_read", 1, exits, || wait_gone_with(dir.path(), None, accounted.then_some(&expected)));
        let left = unresolved(dir.path());
        stop(supervisor);
        assert!(stop(member), "the probe group was signalled");
        assert_eq!(left[0]["probe_group"], group, "accounted {accounted}: {left:?}");
        let e = result.expect_err("confirmed while a probe group runs");
        assert_eq!((e.code, &e.details[0]["probe_group"]), ("stop_unconfirmed", &serde_json::json!(group)), "accounted {accounted}");
    }
}

/// A process that holds the lock at `path`. This one never has it open, so no child that another
/// test starts can hold a copy of it.
fn holds_lock(path: &Path) -> std::process::Child {
    use std::os::unix::{ffi::OsStrExt, process::CommandExt};
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let lock = move || {
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CREAT, 0o600) };
        if fd < 0 || unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    let mut command = std::process::Command::new("sleep");
    unsafe { command.arg("60").pre_exec(lock) }.spawn().unwrap()
}

#[test]
fn a_supervisor_directory_is_not_removed_while_its_lock_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let supervisor = dir.path().join("supervisors/mine");
    assert!(forget(&supervisor) && !supervisor.parent().unwrap().exists(), "nothing there is nothing to remove, or to create");
    fs::create_dir_all(&supervisor).unwrap();
    write(&supervisor, &record("/checkouts/mine", "mine-token", None, None, 1));
    let mut holder = holds_lock(&supervisor.join("lock"));
    assert!(!forget(&supervisor) && supervisor.join("lock").exists(), "removed under the supervisor holding its lock");
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(forget(&supervisor) && !supervisor.exists(), "kept though nothing holds its lock");
}

/// Between the two looks a clean state is replaced by another clean one, or goes with its directory:
/// there is nothing to recover, so no lock is taken for it.
#[test]
fn a_clean_state_that_changed_is_only_looked_at_again() {
    use std::os::unix::fs::PermissionsExt;
    for case in ["no lock file", "read-only lock file", "directory removed"] {
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("supervisors/mine");
        fs::create_dir_all(&dir).unwrap();
        write(&dir, &record("/checkouts/mine", "mine-token", None, None, 1));
        if case == "read-only lock file" {
            fs::write(dir.join("lock"), "").unwrap();
            fs::set_permissions(dir.join("lock"), fs::Permissions::from_mode(0o444)).unwrap();
        }
        let (target, next) = (dir.clone(), record("/checkouts/mine", "mine-token", None, None, 2).1);
        let changes = move || match case {
            "directory removed" => fs::remove_dir_all(&target).unwrap(),
            _ => replace(&state_path(&target), &record_bytes(&next)),
        };
        at_seam("wait_read", 1, changes, || wait_gone(&dir, None)).unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert_eq!(dir.exists(), case != "directory removed", "{case}: made again");
        assert_eq!(dir.join("lock").exists(), case == "read-only lock file", "{case}: a lock file was made");
    }
}

#[test]
fn forgetting_a_supervisor_uses_only_the_lock_file_that_is_there() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let top = tempfile::tempdir().unwrap();
    let (dir, outside) = (top.path().join("mine"), top.path().join("outside"));
    fs::create_dir(&dir).unwrap();
    write(&dir, &record("/checkouts/mine", "mine-token", None, None, 1));
    symlink(&outside, dir.join("lock")).unwrap();
    assert!(!forget(&dir) && dir.exists(), "a link shows nothing of the lock");
    assert!(!outside.exists(), "the link was followed");
    fs::remove_file(dir.join("lock")).unwrap();
    let probe = child(false);
    let left = record("/checkouts/mine", "mine-token", Proc::observe(probe.id()), None, 1);
    write(&dir, &left);
    let refused = !forget(&dir);
    stop(probe);
    assert!(refused && !dir.join("lock").exists(), "a lock file was made and left");
    fs::write(dir.join("lock"), "").unwrap();
    fs::set_permissions(dir.join("lock"), fs::Permissions::from_mode(0o444)).unwrap();
    assert!(forget(&dir) && !dir.exists(), "a lock file that can only be read is still one");
}

/// The supervisor answered and died, and so did the service's leader: of the group it led, a process
/// carrying the checkout's token is stopped, and one shown to be nobody's is named, never signalled.
#[test]
fn a_stop_is_not_confirmed_while_the_group_of_a_dead_leader_was_not_searched() {
    for (names, stranger) in [(None, false), (None, true), (Some(vec!["web".to_string()]), false), (Some(vec!["web".to_string()]), true)] {
        let dir = tempfile::tempdir().unwrap();
        let token = format!("worker-{}", dir.path().display());
        let (supervisor, leader) = (child(true), child(false));
        write(dir.path(), &record("/checkouts/mine", &token, Proc::observe(leader.id()), Proc::observe(supervisor.id()), 1));
        let group = leader.id() as i32;
        let worker = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["procinfo::tests::sleeper", "--exact", "--ignored"])
            .env(crate::checkout::TOKEN_VAR, &token)
            .stdout(std::process::Stdio::null())
            .process_group(group)
            .spawn()
            .unwrap();
        let other = stranger.then(|| std::process::Command::new("sleep").arg("30").process_group(group).spawn().unwrap());
        assert!(stop(supervisor) && stop(leader));
        let result = wait_gone(dir.path(), names.as_deref());
        assert!(!stop(worker), "{names:?}: the worker still runs, after {result:?}");
        match other {
            None => result.unwrap(),
            Some(other) => {
                let pid = other.id();
                assert!(stop(other), "{names:?}: a process not shown to be the checkout's was signalled");
                let e = result.expect_err("confirmed while a process of the group runs");
                assert_eq!((e.code, &e.details[0]["pid"]), ("stop_unconfirmed", &serde_json::json!(pid)), "{names:?}");
            }
        }
    }
}

/// A stop of `web` alone, whose supervisor died, clears up everything that supervisor left: `db`, and
/// a worker that left `web`'s group and carries the checkout's token, whether `web`'s leader lives.
#[test]
fn a_named_stop_clears_up_everything_a_dead_supervisor_left() {
    for leader_died in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let token = format!("named-{}", dir.path().display());
        let (supervisor, web, db) = (child(true), child(false), child(false));
        let worker = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["procinfo::tests::sleeper", "--exact", "--ignored"])
            .env(crate::checkout::TOKEN_VAR, &token)
            .stdout(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let (spec, mut state) = record(dir.path().to_str().unwrap(), &token, Proc::observe(web.id()), Proc::observe(supervisor.id()), 1);
        state.services.insert("db".into(), Instance { process: Proc::observe(db.id()), group: Some(db.id()), ..state.services["web"].clone() });
        write(dir.path(), &(spec, state));
        stop(supervisor);
        if leader_died {
            unsafe { libc::kill(web.id() as libc::pid_t, libc::SIGKILL) };
        }
        let result = wait_gone(dir.path(), Some(&["web".into()]));
        let left = [web, db, worker].map(stop);
        assert_eq!(left, [false; 3], "leader died {leader_died}: which of web, db and the worker still runs, after {result:?}");
        result.unwrap();
    }
}

/// `web`'s port is let go only while `up` waits for the recorded process to exit; nothing lets go of
/// `other`'s.
#[test]
fn up_waits_for_recorded_processes_to_exit_before_it_looks_at_the_ports() {
    use crate::session::{config_digest, save_at, up_with, Session, UpOptions};
    let tmp = tempfile::tempdir().unwrap();
    let top = tmp.path().canonicalize().unwrap();
    let ctx = crate::project::Ctx { root: top.join("app"), cache: top.join("cache"), state: top.join("state"), data: top.join("data") };
    fs::create_dir_all(&ctx.root).unwrap();
    fs::write(ctx.root.join("stack.toml"), "[services.web]\nrun='true'\n[services.other]\nrun='true'\n").unwrap();
    let report = ctx.compile(crate::source::Mode::UseLock, true).unwrap();
    let session = Session { id: "s1".into(), project: ctx.root.clone(), config_digest: config_digest(&report).to_owned(), ..Default::default() };
    save_at(&ctx.state, &ctx.root, &session).unwrap();
    let dir = super::dir(&ctx.state, &ctx.root);
    fs::create_dir_all(&dir).unwrap();
    let ended = Proc { pid: u32::MAX, started: 1, boot: procinfo::boot_id() };
    write(&dir, &record(ctx.root.to_str().unwrap(), &crate::checkout::token(&ctx.root).unwrap(), Some(ended), None, 1));
    let listen = |name: &str| std::net::TcpListener::bind(("127.0.0.1", report.ports[name])).unwrap();
    let (web, _other) = (listen("web"), listen("other"));
    let options = UpOptions { checkout_only: true, ..Default::default() };
    let result = at_seam("wait_exit", 1, move || drop(web), || up_with(&ctx, Default::default(), Duration::from_secs(5), options));
    let e = result.map(drop).expect_err("other's port is taken");
    assert_eq!(e.code, "port_conflict", "{e:?}");
    assert!(e.message.contains("other") && !e.message.contains("web"), "{e:?}");
}

/// A child leading its own group that holds the lock at `path` and 256 MB, which take the kernel a
/// moment to give up. Only system calls run in it.
fn large_holder(path: &Path) -> Proc {
    use std::os::unix::ffi::OsStrExt;
    const SIZE: usize = 256 << 20;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let (mut ready, told) = std::io::pipe().unwrap();
    let written = std::os::fd::AsRawFd::as_raw_fd(&told);
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe {
            libc::setpgid(0, 0);
            let fd = libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CREAT, 0o600);
            let memory = libc::mmap(std::ptr::null_mut(), SIZE, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_ANON | libc::MAP_PRIVATE, -1, 0);
            if fd < 0 || libc::flock(fd, libc::LOCK_EX) != 0 || memory == libc::MAP_FAILED {
                libc::_exit(1);
            }
            libc::memset(memory, 1, SIZE);
            libc::write(written, c"x".as_ptr().cast(), 1);
            loop {
                libc::pause();
            }
        }
    }
    assert!(pid > 0);
    drop(told);
    if let Err(e) = ready.read_exact(&mut [0]) {
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        panic!("the child could not hold its lock and memory: {e}");
    }
    Proc::observe(pid as u32).unwrap()
}

/// The leader is killed, and looked for once it is no longer described.
#[test]
fn a_leader_that_is_just_exiting_is_waited_for_before_nothing_is_said_to_be_left() {
    for round in 0..5 {
        let dir = tempfile::tempdir().unwrap();
        let held = dir.path().join("held");
        let leader = large_holder(&held);
        write(dir.path(), &record("/checkouts/mine", "mine-token", Some(leader.clone()), None, 1));
        unsafe { libc::kill(leader.pid as libc::pid_t, libc::SIGKILL) };
        while leader.alive() {
            std::hint::spin_loop();
        }
        let left = unresolved(dir.path());
        let free = crate::state::FileLock::try_acquire(&held).unwrap().is_some();
        unsafe { libc::waitpid(leader.pid as libc::pid_t, std::ptr::null_mut(), 0) };
        assert!(left.is_empty() && free, "round {round}: left {left:?}, its lock free {free}");
    }
}
