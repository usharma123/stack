use super::*;

/// A session or data record Stack's own supervisor wrote still has the retired supervisor's
/// field older releases require (empty, naming nothing), and reads back as Stack's.
#[test]
fn records_of_stacks_supervisor_stay_readable_by_older_releases() {
    let native = ProviderRecord::native("/s/supervisors/abc".into());
    let json = serde_json::to_value(&native).unwrap();
    assert_eq!(json, serde_json::json!({ "pitchfork": "", "state_dir": "/s/supervisors/abc", "supervisor": "stack" }));
    let back: ProviderRecord = serde_json::from_value(json).unwrap();
    assert_eq!(back, native);
    assert!(back.legacy().is_none());
    let old: ProviderRecord = serde_json::from_value(serde_json::json!({ "pitchfork": "/pf", "state_dir": "/st" })).unwrap();
    assert_eq!(old.legacy(), Some(Path::new("/pf")));
    let data = crate::datadirs::Supervisor { retired_binary: None, state_dir: "/d".into(), id: "db".into() };
    assert_eq!(serde_json::to_value(&data).unwrap()["pitchfork"], "");
}

/// A checkout found where it was, on another filesystem than at launch, is a mount point
/// (or a volume mounted again), never another directory that took its path; the very
/// directory under a renumbered device is still it, but only by a birth time recorded.
#[test]
fn only_another_directory_on_the_same_mount_replaces_a_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    fs::create_dir_all(&root).unwrap();
    let (dev, ino) = dir_id(&root).unwrap();
    let born = dir_created(&root);
    let at = |id: (u64, u64)| Session { project: root.clone(), project_dir_id: Some(id), project_dir_created: born, ..Session::default() };
    let unavailable = |session: &Session| match checkout_state(session) {
        CheckoutState::Unavailable(why) => why,
        other => panic!("{other:?}"),
    };
    assert_eq!(checkout_state(&at((dev, ino))), CheckoutState::Present);
    assert!(unavailable(&at((dev.wrapping_add(1), ino + 1))).contains("on another filesystem"));
    assert!(project_replaced(&at((dev, ino + 1)), &root));
    // An earlier Stack's session, which recorded no mount: another directory on the same
    // filesystem replaced it only where mounts cannot share a device; on Linux it may be what
    // a same-filesystem bind mount at the path leaves while not mounted.
    if crate::mounts::BINDS {
        assert!(unavailable(&at((dev, ino + 1))).contains("recorded no mount"));
    } else {
        assert_eq!(checkout_state(&at((dev, ino + 1))), CheckoutState::Gone("project directory replaced"));
    }
    if let Some(born) = born {
        assert_eq!(checkout_state(&at((dev.wrapping_add(1), ino))), CheckoutState::Present, "renumbered: same inode and birth time");
        assert!(!project_replaced(&at((dev.wrapping_add(1), ino)), &root), "up adopts it too");
        // Another birth time: on the same filesystem another directory given the inode, on
        // another one another volume.
        let reborn = |dev| Session { project_dir_created: Some(born + std::time::Duration::from_secs(1)), ..at((dev, ino)) };
        if !crate::mounts::BINDS {
            assert_eq!(checkout_state(&reborn(dev)), CheckoutState::Gone("project directory replaced"), "same inode, another birth time");
        }
        assert!(unavailable(&reborn(dev.wrapping_add(1))).contains("on another filesystem"));
    }
    // The same inode under another device, no birth time recorded: every volume's root has
    // the same few inodes, so that may be another volume mounted there. Neither gone nor
    // adopted.
    let legacy = Session { project_dir_created: None, ..at((dev.wrapping_add(1), ino)) };
    assert!(unavailable(&legacy).contains("no birth time was recorded"));
    assert!(project_replaced(&legacy, &root), "up does not adopt it");
    let legacy_here = Session { project_dir_created: None, ..at((dev, ino)) };
    assert_eq!(checkout_state(&legacy_here), CheckoutState::Present);
    assert_eq!(checkout_session_gone(&root, dev), None);
    // Recorded on the mount it is on now: another directory there replaced it.
    let location = crate::checkout::location(&root).unwrap();
    let on = |location: crate::checkout::Location| Session { project_location: Some(location), ..at((dev, ino + 1)) };
    assert_eq!(checkout_state(&on(location.clone())), CheckoutState::Gone("project directory replaced"));
    // Recorded as itself a mount's root (a bind mount of the same filesystem at the path,
    // say): another directory there now, on another mount, is what that leaves behind while
    // it is not mounted.
    let mounted = crate::checkout::Location { mount_root: root.canonicalize().unwrap(), root: [dev, ino], ..location.clone() };
    assert!(unavailable(&on(mounted)).contains("on another mount"));
    // The mount root's birth time on one side only, or another one: not shown the same mount.
    if let Some(root_born) = location.root_born.clone() {
        assert!(unavailable(&on(crate::checkout::Location { root_born: None, ..location.clone() })).contains("where none was recorded"));
        let remade = crate::checkout::Location { root_born: Some(format!("{root_born}1")), ..location.clone() };
        assert!(unavailable(&on(remade)).contains("created at another time"));
    }
    // On Linux, another mount id in the same boot and namespace: another mount.
    if let Some(mount) = location.mount.clone() {
        let other = crate::checkout::Location { mount: Some(crate::checkout::MountInstance { id: mount.id + 1, unique: mount.unique.map(|u| u + 1), ..mount }), ..location };
        assert!(unavailable(&on(other)).contains("another mount id"));
    }
}

fn checkout_session_gone(root: &Path, dev: u64) -> Option<&'static str> {
    checkout_gone(&Session { project: root.to_path_buf(), project_dir_id: Some((dev, dir_id(root).unwrap().1)), ..Session::default() })
}

/// A checkout whose presence cannot be shown (here its path is gone but the directory above
/// it is on another filesystem than the checkout was, as when its volume is not mounted) is
/// neither reclaimed as deleted nor stopped as expired, and its ports, identities and data
/// stay recorded; once the same absence is on its own filesystem, all of it is reclaimed.
#[test]
fn a_checkout_out_of_reach_is_left_alone_and_a_deleted_one_is_reclaimed() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let root = tmp.path().join("vol").join("app");
    fs::create_dir_all(&root).unwrap();
    fs::write(tmp.path().join("vol").join("sibling"), b"").unwrap();
    let (_, ino) = dir_id(&root).unwrap();
    // Where the checkout was, as `up` records it while it is there.
    let here = crate::checkout::Recorded::of(&root);
    let location = here.location.clone().expect("a temporary directory's mount can be learned");
    crate::identity::assign(&state, &root, &["web".to_string()]).unwrap();
    ports::assign(&state, &root, &[ports::Request { service: "web".into(), fixed: None }], false).unwrap();
    let record = |at: &crate::checkout::Recorded| {
        let session = Session {
            id: "s1".into(),
            project: root.clone(),
            project_dir_id: Some((at.device.unwrap(), ino)),
            project_location: at.location.clone(),
            lease: Some(Lease { ttl_secs: Some(1), owner_pid: None, owner: None, renewed_at: 1 }),
            ..Session::default()
        };
        write_json(&index_path(&state, &root), &session).unwrap();
        let recorded = serde_json::to_value(at).unwrap();
        let mut registry: serde_json::Value = read_json(&state.join("ports.json")).unwrap();
        for r in registry["reservations"].as_array_mut().unwrap() {
            r["project_device"] = recorded["project_device"].clone();
            r["project_location"] = recorded["project_location"].clone();
        }
        write_json(&state.join("ports.json"), &registry).unwrap();
        let mut tokens: serde_json::Value = read_json(&state.join("identities.json")).unwrap();
        for t in tokens["tokens"].as_array_mut().unwrap() {
            t["project_device"] = recorded["project_device"].clone();
            t["project_location"] = recorded["project_location"].clone();
        }
        write_json(&state.join("identities.json"), &tokens).unwrap();
        crate::datadirs::forget(&state, |_| true).unwrap();
        crate::datadirs::record(
            &state,
            crate::datadirs::Entry {
                project: root.clone(),
                service: "web".into(),
                dir: tmp.path().join("data"),
                checkout: "t1".into(),
                supervisor: None,
                location: None,
                identity: None,
                project_at: at.clone(),
            },
        )
        .unwrap();
    };
    fs::remove_dir_all(&root).unwrap();
    // As recorded on another filesystem, its volume not mounted now.
    let device = here.device.unwrap().wrapping_add(1);
    let elsewhere = crate::checkout::Recorded { device: Some(device), location: Some(crate::checkout::Location { root: [device, location.root[1]], ..location.clone() }) };
    record(&elsewhere);

    let pass = gc_pass::gc_with(&state, &GcOptions::default()).unwrap();
    assert!(pass.reclaimed.is_empty(), "{:?}", pass.reclaimed);
    assert_eq!(pass.skipped.iter().map(|s| (s.project.as_path(), s.skipped)).collect::<Vec<_>>(), [(root.as_path(), "unavailable")]);
    assert!(pass.skipped[0].reason.contains("may not be there"), "{}", pass.skipped[0].reason);
    assert!(index_path(&state, &root).exists(), "the session record is kept");
    // Recorded for the checkout: released or removed only once it is shown gone.
    fs::remove_file(index_path(&state, &root)).unwrap();
    assert!(reclaim_deleted(&state, true).unwrap().is_empty());
    assert_eq!(ports::lookup(&state, &root).unwrap().len(), 1);
    assert_eq!(crate::datadirs::entries(&state).unwrap().len(), 1);
    // Another checkout's `up` prunes only checkouts shown gone.
    let other = tmp.path().join("other");
    fs::create_dir_all(&other).unwrap();
    crate::identity::assign(&state, &other, &["web".to_string()]).unwrap();
    ports::assign(&state, &other, &[ports::Request { service: "web".into(), fixed: None }], false).unwrap();
    assert_eq!(crate::identity::lookup(&state, &root).unwrap().len(), 1);
    assert_eq!(ports::lookup(&state, &root).unwrap().len(), 1);
    let plan = gc_pass::gc_plan(&state, true).unwrap();
    assert!(plan.deleted_checkouts.is_empty() && plan.unavailable.iter().any(|u| u.project == root), "{:?}", plan.unavailable);
    // `stack gc` reports it, left alone, without failing.
    let entries = gc_checked(&state, true, false).unwrap();
    assert!(entries.iter().all(|e| e.project != root || e.left_alone), "nothing reclaimed for it");
    assert!(entries.iter().filter(|e| e.left_alone).all(|e| !e.stopped), "nothing of it is claimed stopped");
    // Recorded by an earlier Stack, with no location: never taken for deleted where a bind
    // mount of the same filesystem would leave the same behind (Linux).
    if crate::mounts::BINDS {
        record(&crate::checkout::Recorded { device: here.device, location: None });
        let pass = gc_pass::gc_with(&state, &GcOptions::default()).unwrap();
        assert!(pass.reclaimed.is_empty() && pass.skipped.iter().any(|s| s.project == root && s.reason.contains("only the device")), "{:?}", pass.skipped);
    }

    // Deleted from its own filesystem: the session goes once nothing of it runs, then its
    // ports and identities; its data, recorded before Stack could tell which directory it is,
    // is reported and kept.
    record(&here);
    let pass = gc_pass::gc_with(&state, &GcOptions::default()).unwrap();
    assert!(pass.skipped.is_empty(), "{:?}", pass.skipped);
    assert_eq!(pass.reclaimed.iter().map(|e| (e.project.as_path(), e.reason.as_str(), e.stopped)).collect::<Vec<_>>(), [(root.as_path(), "project directory deleted", true)]);
    assert!(!index_path(&state, &root).exists());
    let entries = reclaim_deleted(&state, true).unwrap();
    assert!(entries.iter().any(|e| e.project == root && e.services.iter().any(|s| s.outcome.as_deref().is_some_and(|o| o.contains("released")))), "{entries:?}");
    assert!(ports::lookup(&state, &root).unwrap().is_empty());
    crate::identity::assign(&state, &other, &["web".to_string()]).unwrap();
    assert!(crate::identity::lookup(&state, &root).unwrap().is_empty());
}

/// The lifecycle observation once got wrong: a checkout recorded as its own mount's root (a
/// bind mount of the same filesystem at its path, as `up` saw it) goes offline, and its mount
/// point, another directory on the mount above, is at the path. `gc` passes while the mount
/// point is there and again once it is gone: every record still names the checkout's own
/// mount, so its ports, data and identities are never reclaimed by what the mount point was
/// on. Deleted from the very mount it was on, they are.
#[test]
fn a_mount_point_left_where_a_checkout_was_is_never_taken_for_it() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let root = tmp.path().join("vol").join("app");
    fs::create_dir_all(&root).unwrap();
    fs::write(tmp.path().join("vol").join("sibling"), b"").unwrap();
    let (dev, ino) = dir_id(&root).unwrap();
    let here = crate::checkout::Recorded::of(&root);
    let location = here.location.clone().expect("a temporary directory's mount can be learned");
    let mounted = crate::checkout::Recorded {
        device: here.device,
        location: Some(crate::checkout::Location { mount_root: root.canonicalize().unwrap(), root: [dev, ino.wrapping_add(1000)], root_born: None, ..location }),
    };
    crate::identity::assign(&state, &root, &["web".to_string()]).unwrap();
    ports::assign(&state, &root, &[ports::Request { service: "web".into(), fixed: None }], false).unwrap();
    let record = |at: &crate::checkout::Recorded| {
        let recorded = serde_json::to_value(at).unwrap();
        for (file, list) in [("ports.json", "reservations"), ("identities.json", "tokens")] {
            let mut registry: serde_json::Value = read_json(&state.join(file)).unwrap();
            for r in registry[list].as_array_mut().unwrap() {
                r["project_device"] = recorded["project_device"].clone();
                r["project_location"] = recorded["project_location"].clone();
            }
            write_json(&state.join(file), &registry).unwrap();
        }
        crate::datadirs::forget(&state, |_| true).unwrap();
        // Even with the checkout token of the directory now at the path, observation does not
        // let it stand in for the mount recorded.
        let checkout = crate::checkout::token(&root).unwrap_or_else(|| "t1".into());
        let entry = crate::datadirs::Entry { project: root.clone(), service: "web".into(), dir: tmp.path().join("data"), checkout, supervisor: None, location: None, identity: None, project_at: at.clone() };
        crate::datadirs::record(&state, entry).unwrap();
    };
    record(&mounted);
    let files = || ["ports.json", "data.json", "identities.json"].map(|f| fs::read(state.join(f)).unwrap());
    let before = files();
    // The mount point is there: present, and nothing is completed from it.
    gc_checked(&state, true, false).unwrap();
    assert!(files() == before, "observation changed a record from the mount point");
    // The mount point gone too: unavailable, nothing released or removed.
    fs::remove_dir(&root).unwrap();
    let plan = gc_pass::gc_plan(&state, true).unwrap();
    assert!(plan.deleted_checkouts.is_empty() && plan.unavailable.iter().any(|u| u.project == root && u.reason.contains("on another mount")), "{:?}", plan.unavailable);
    gc_checked(&state, true, false).unwrap();
    assert!(files() == before, "a record was reclaimed by the mount its mount point was on");
    let other = tmp.path().join("other");
    fs::create_dir_all(&other).unwrap();
    crate::identity::assign(&state, &other, &["web".to_string()]).unwrap();
    ports::assign(&state, &other, &[ports::Request { service: "web".into(), fixed: None }], false).unwrap();
    assert_eq!(ports::lookup(&state, &root).unwrap().len(), 1);
    assert_eq!(crate::identity::lookup(&state, &root).unwrap().len(), 1);
    assert_eq!(crate::datadirs::entries(&state).unwrap().len(), 1);

    // An ordinary deletion from the very mount the checkout was on: reclaimed.
    fs::create_dir_all(&root).unwrap();
    record(&crate::checkout::Recorded::of(&root));
    fs::remove_dir(&root).unwrap();
    let entries = gc_checked(&state, true, false).unwrap();
    assert!(entries.iter().any(|e| e.project == root && e.services.iter().any(|s| s.outcome.as_deref().is_some_and(|o| o.contains("released")))), "{entries:?}");
    assert!(ports::lookup(&state, &root).unwrap().is_empty());
    crate::identity::assign(&state, &other, &["web".to_string()]).unwrap();
    assert!(crate::identity::lookup(&state, &root).unwrap().is_empty());
}

/// `down --purge` and `gc --reclaim-data` (both through `reclaim_data`) keep data that holds
/// a mount, and its record, so a later pass can try again; with no mount it is removed.
#[cfg(unix)]
#[test]
fn reclaimed_data_holding_a_mount_is_kept_with_its_record() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let sup = tmp.path().join("supervisor");
    fs::create_dir_all(&sup).unwrap();
    fs::write(sup.join("state.json"), serde_json::to_vec(&supervisor::State::default()).unwrap()).unwrap();
    let dir = tmp.path().join("data/pg");
    fs::create_dir_all(dir.join("mounted")).unwrap();
    fs::write(dir.join("mounted/rows"), b"keep").unwrap();
    fs::write(data_marker(&dir), json!({ "checkout": "t-mount" }).to_string()).unwrap();
    let (location, identity) = crate::datadirs::locate(&dir);
    let entry = crate::datadirs::Entry {
        project: tmp.path().join("gone"),
        service: "pg".into(),
        dir: dir.clone(),
        checkout: "t-mount".into(),
        supervisor: Some(crate::datadirs::Supervisor { retired_binary: None, state_dir: sup, id: "pg".into() }),
        location,
        identity,
        project_at: Default::default(),
    };
    // As the kernel would answer with a bind mount at `mounted`.
    let mounted = fs::symlink_metadata(dir.join("mounted")).unwrap().ino();
    struct Bind(u64);
    impl crate::datadirs::imp_boundary::Boundary for Bind {
        fn mount(&self, fd: &std::os::fd::OwnedFd, st: &libc::stat) -> std::io::Result<crate::datadirs::imp_boundary::Mount> {
            let real = crate::datadirs::imp_boundary::Kernel.mount(fd, st)?;
            #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
            let bind = st.st_ino as u64 == self.0;
            Ok(if bind { crate::datadirs::imp_boundary::Mount { id: Some(real.id.unwrap_or(0) + 1000), ..real } } else { real })
        }
        fn entry_mount(&self, fd: &std::os::fd::OwnedFd, name: &std::ffi::CStr, st: &libc::stat) -> std::io::Result<crate::datadirs::imp_boundary::Mount> {
            crate::datadirs::imp_boundary::Kernel.entry_mount(fd, name, st)
        }
    }
    let (outcome, done) = reclaim_data_with(&entry, true, |held| held.remove_within(Some(MARKER_SUFFIX), &Bind(mounted)));
    assert!(outcome.contains("could not be removed") && outcome.contains("mounted inside it is a mount point"), "{outcome}");
    assert!(!done, "its record is kept");
    assert_eq!(fs::read(dir.join("mounted/rows")).unwrap(), b"keep");
    assert!(data_marker(&dir).exists());
    let (outcome, done) = reclaim_data(&entry, true);
    assert!(outcome.contains("removed (4 bytes)") && done, "{outcome}");
    assert!(!dir.exists());
}

/// Stack's supervisor confirms a recorded data directory's service stopped from its state
/// file: a live process (by pid and start time) keeps the data.
#[test]
fn a_data_record_is_confirmed_stopped_from_the_supervisor_state() {
    let dir = tempfile::tempdir().unwrap();
    let me = crate::procinfo::process(std::process::id()).unwrap();
    let state = supervisor::State {
        unconfirmed_probe_groups: Vec::new(),
        probe_groups_boot: None,
        supervisor: None,
        applied: 1,
        services: [(
            "db".to_string(),
            supervisor::Instance {
                generation: None,
                status: "running".into(),
                process: Some(supervisor::Proc { pid: me.pid, started: me.started, boot: crate::procinfo::boot_id() }),
                group: None,
                port: 1,
                data_dir: None,
                stop_signal: libc::SIGTERM,
                started_at_ms: 0,
                exit: None,
                restarts: 0,
            },
        )]
        .into_iter()
        .collect(),
        project: None,
        token: None,
    };
    fs::write(dir.path().join("state.json"), serde_json::to_vec(&state).unwrap()).unwrap();
    let record = crate::datadirs::Supervisor { retired_binary: None, state_dir: dir.path().into(), id: "db".into() };
    assert!(service_stopped(&record).unwrap_err().contains("reports db running"));
    // Nothing of the checkout still runs: confirmed stopped.
    let empty = tempfile::tempdir().unwrap();
    fs::write(empty.path().join("state.json"), serde_json::to_vec(&supervisor::State::default()).unwrap()).unwrap();
    let gone = crate::datadirs::Supervisor { state_dir: empty.path().into(), ..record };
    assert!(service_stopped(&gone).is_ok());
}

/// A service whose process is gone is reported failed before its supervisor, which reaps it
/// and then writes its state, records how it ended: the start failure waits for that record
/// (bounded), and says how it ended. A record that never comes is waited for no longer than
/// the bound.
#[test]
fn a_start_failure_says_how_the_service_ended_once_its_supervisor_records_it() {
    let root = tempfile::tempdir().unwrap();
    let ctx = Ctx { root: root.path().join("checkout"), cache: root.path().join("cache"), state: root.path().join("state"), data: root.path().join("data") };
    let dir = supervisor_dir(&ctx);
    fs::create_dir_all(&dir).unwrap();
    let me = crate::procinfo::process(std::process::id()).unwrap();
    let write = move |dir: &Path, status: &str, exit: Option<&str>| {
        let instance = supervisor::Instance {
            generation: None,
            status: status.into(),
            process: None,
            group: None,
            port: 1,
            data_dir: None,
            stop_signal: libc::SIGTERM,
            started_at_ms: 0,
            exit: exit.map(String::from),
            restarts: 0,
        };
        let state = supervisor::State {
            unconfirmed_probe_groups: Vec::new(),
            probe_groups_boot: None,
            // A live supervisor (this test), so a service without a process is a failure.
            supervisor: Some(supervisor::Proc { pid: me.pid, started: me.started, boot: crate::procinfo::boot_id() }),
            applied: 1,
            services: [("web".to_string(), instance)].into_iter().collect(),
            project: None,
            token: None,
        };
        // Publish like the supervisor. Truncating the live record can make the
        // concurrent reader see no service and stop waiting for its exit.
        let mut tmp = tempfile::NamedTempFile::new_in(dir).unwrap();
        serde_json::to_writer(&mut tmp, &state).unwrap();
        tmp.persist(dir.join("state.json")).unwrap();
    };
    // Reaped, not recorded yet: still `starting`, with no exit.
    write(&dir, "starting", None);
    let statuses = supervisor::daemons(&dir, &[]);
    assert_eq!(statuses[0].status, "failed", "{statuses:?}");
    let names = vec!["web".to_string()];
    let recorder = {
        let dir = dir.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            write(&dir, "failed", Some("exit code 3"));
        })
    };
    let e = exited_on_start(&ctx, &statuses, &names).unwrap_err();
    recorder.join().unwrap();
    assert_eq!(e.message, "web exited while starting (exit code 3)");
    assert_eq!(e.details[0]["exit"], "exit code 3", "{:?}", e.details);

    write(&dir, "starting", None);
    let started = Instant::now();
    let e = exited_on_start(&ctx, &statuses, &names).unwrap_err();
    assert_eq!(e.message, "web exited while starting (it ended)");
    assert!(started.elapsed() >= EXIT_RECORD_WAIT && started.elapsed() < EXIT_RECORD_WAIT * 3, "{:?}", started.elapsed());
}

/// Supervisor records Stack cannot read: one a newer Stack wrote, and one damaged in place.
fn unreadable_states() -> [(&'static str, Vec<u8>); 2] {
    [("newer", br#"{"schema_version": 99, "services": {}}"#.to_vec()), ("damaged", b"{\"services\": {".to_vec())]
}

/// The data-removal check of `down --purge` and `gc --reclaim-data` (SessionLifecycle's
/// RmCheck): a supervisor record that cannot be read is never taken for one saying the
/// service stopped, so the data is kept, with its record, and nothing is removed.
#[cfg(unix)]
#[test]
fn a_data_record_whose_supervisor_record_cannot_be_read_is_never_confirmed_stopped() {
    for (kind, bytes) in unreadable_states() {
        let tmp = tempfile::tempdir().unwrap();
        let sup = tmp.path().join("supervisor");
        fs::create_dir_all(&sup).unwrap();
        fs::write(sup.join("state.json"), &bytes).unwrap();
        let dir = tmp.path().join("data/pg");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("rows"), b"keep").unwrap();
        fs::write(data_marker(&dir), json!({ "checkout": "t-unread" }).to_string()).unwrap();
        let (location, identity) = crate::datadirs::locate(&dir);
        let record = crate::datadirs::Supervisor { retired_binary: None, state_dir: sup.clone(), id: "pg".into() };
        let why = service_stopped(&record).unwrap_err();
        assert!(why.contains("could not be confirmed stopped") && why.contains("cannot be read"), "{kind}: {why}");
        let entry = crate::datadirs::Entry {
            project: tmp.path().join("gone"),
            service: "pg".into(),
            dir: dir.clone(),
            checkout: "t-unread".into(),
            supervisor: Some(record),
            location,
            identity,
            project_at: Default::default(),
        };
        let (outcome, done) = reclaim_data_with(&entry, true, |_| panic!("{kind}: data removed on an unreadable record"));
        assert!(outcome.contains("data kept") && !done, "{kind}: {outcome}");
        assert_eq!(fs::read(dir.join("rows")).unwrap(), b"keep", "{kind}");
        assert_eq!(fs::read(sup.join("state.json")).unwrap(), bytes, "{kind}: the record was written over");
    }
}

/// GC of a deleted checkout (SessionLifecycle's GcGone): while its supervisor record cannot
/// be read, nothing is taken for stopped and the session record is kept, as is the
/// supervisor's; once the record reads as nothing running, the session is reclaimed.
#[test]
fn a_deleted_checkouts_session_is_kept_while_its_supervisor_record_cannot_be_read() {
    for (kind, bytes) in unreadable_states() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let root = tmp.path().join("vol").join("app");
        fs::create_dir_all(&root).unwrap();
        fs::write(tmp.path().join("vol").join("sibling"), b"").unwrap();
        let here = crate::checkout::Recorded::of(&root);
        assert!(here.location.is_some(), "a temporary directory's mount can be learned");
        let sup = supervisor::dir(&state, &root);
        fs::create_dir_all(&sup).unwrap();
        fs::write(sup.join("state.json"), &bytes).unwrap();
        let session = Session {
            id: "s1".into(),
            project: root.clone(),
            project_dir_id: dir_id(&root),
            project_dir_created: dir_created(&root),
            project_location: here.location.clone(),
            provider: Some(ProviderRecord::native(sup.clone())),
            services: [("web".to_string(), ServiceRecord { uds: false, port: 0, pid: None, data_dir: None, identity: Identity::Liveness, verified_at: 1, started_at_ms: None, provider_id: None })].into_iter().collect(),
            ..Session::default()
        };
        write_json(&index_path(&state, &root), &session).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(checkout_state(&session), CheckoutState::Gone("project directory deleted"), "{kind}");

        let pass = gc_pass::gc_with(&state, &GcOptions::default()).unwrap();
        let entry = pass.reclaimed.iter().find(|e| e.project == root).unwrap_or_else(|| panic!("{kind}: {pass:?}"));
        assert!(!entry.stopped && entry.error.as_deref().is_some_and(|e| e.contains("cannot be read")), "{kind}: {entry:?}");
        assert!(index_path(&state, &root).exists(), "{kind}: the session record is kept");
        assert_eq!(gc_checked(&state, true, false).unwrap_err().code, "gc_incomplete", "{kind}");
        assert!(index_path(&state, &root).exists(), "{kind}");
        assert_eq!(fs::read(sup.join("state.json")).unwrap(), bytes, "{kind}: the record was written over or forgotten");

        // As the release that wrote it would leave it: nothing runs, so it is reclaimed.
        fs::write(sup.join("state.json"), serde_json::to_vec(&supervisor::State::default()).unwrap()).unwrap();
        let pass = gc_pass::gc_with(&state, &GcOptions::default()).unwrap();
        assert!(pass.reclaimed.iter().any(|e| e.project == root && e.stopped), "{kind}: {pass:?}");
        assert!(!index_path(&state, &root).exists(), "{kind}");
    }
}

#[test]
fn setup_error_paths_preserve_unconfirmed_cleanup_and_reap_evidence() {
    let names = vec!["web".to_string()];
    let captured = |exit_code, signal, timed_out, cleanup, reap_error| crate::process::Captured {
        exit_code,
        signal,
        timed_out,
        cleanup,
        reap_error,
        stdout: String::new(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        stdout_bytes: 0,
        stderr_bytes: 0,
    };
    let unverifiable = || crate::process::Cleanup::Unverifiable {
        reason: "pidfd_open denied (EPERM)".into(),
        pids: vec![4242],
    };
    let still_running = || crate::process::Cleanup::StillRunning {
        pids: vec![5151],
        reason: "cleanup budget elapsed".into(),
    };

    // Pre-spawn capture error keeps `setup_failed` with no extra detail.
    let pre_spawn = setup_capture_error("web", std::io::Error::from_raw_os_error(libc::ENOENT));
    assert_eq!(pre_spawn.code, "setup_failed");
    assert!(pre_spawn.details.is_empty(), "{:?}", pre_spawn.details);

    // Post-spawn WaitError keeps `setup_failed` and preserves unconfirmed cleanup + reap_error on details[0].
    let post_spawn = setup_capture_error(
        "web",
        std::io::Error::other(crate::process::WaitError {
            source: std::io::Error::other("wait failed"),
            cleanup: Some(unverifiable()),
            exit_code: None,
            signal: Some(15),
            reap_error: Some("waitpid failed (EINVAL)".into()),
        }),
    );
    assert_eq!(post_spawn.code, "setup_failed");
    assert_eq!(post_spawn.details.len(), 1);
    assert_eq!(post_spawn.details[0]["cleanup"]["status"], "unverifiable");
    assert_eq!(post_spawn.details[0]["cleanup"]["pids"], json!([4242]));
    assert_eq!(post_spawn.details[0]["signal"], json!(15));
    assert_eq!(post_spawn.details[0]["reap_error"], json!("waitpid failed (EINVAL)"));

    // Post-spawn WaitError with confirmed cleanup omits `cleanup`.
    let confirmed_wait = setup_capture_error(
        "web",
        std::io::Error::other(crate::process::WaitError {
            source: std::io::Error::other("pipe closed"),
            cleanup: Some(crate::process::Cleanup::Confirmed),
            exit_code: Some(0),
            signal: None,
            reap_error: None,
        }),
    );
    assert_eq!(confirmed_wait.code, "setup_failed");
    assert_eq!(confirmed_wait.details[0].get("cleanup"), None);
    assert_eq!(confirmed_wait.details[0]["exit_code"], json!(0));

    // Forwarded signal keeps `cancelled`, leaves details[0] intact, and puts evidence on details[1].
    let sig_err = setup_outcome(
        "web",
        "sleep 30",
        &names,
        &captured(None, Some(15), false, unverifiable(), Some("reap err".into())),
        Some(15),
        false,
        false,
    )
    .unwrap_err();
    assert_eq!(sig_err.code, "cancelled");
    assert_eq!(sig_err.details[0]["setup"], "web");
    assert_eq!(sig_err.details[0].get("cleanup"), None);
    assert_eq!(sig_err.details[1]["cleanup"]["status"], "unverifiable");
    assert_eq!(sig_err.details[1]["reap_error"], json!("reap err"));

    // Explicit cancellation / deadline keeps `timed_out` and preserves evidence on details[0],
    // including when cancellation raced a zero exit during retirement.
    let cancelled_deadline = setup_outcome(
        "web",
        "sleep 30",
        &names,
        &captured(None, None, true, still_running(), Some("leader still running".into())),
        None,
        true,
        true,
    )
    .unwrap_err();
    assert_eq!(cancelled_deadline.code, "timed_out");
    assert_eq!(cancelled_deadline.details[0]["cleanup"]["status"], "still_running");
    assert_eq!(cancelled_deadline.details[0]["cleanup"]["pids"], json!([5151]));
    assert_eq!(cancelled_deadline.details[0]["reap_error"], json!("leader still running"));

    let raced_cancel = setup_outcome(
        "web",
        "true",
        &names,
        &captured(Some(0), None, false, unverifiable(), None),
        None,
        true,
        true,
    )
    .unwrap_err();
    assert_eq!(raced_cancel.code, "timed_out");
    assert_eq!(raced_cancel.details[0]["cleanup"]["status"], "unverifiable");

    // Confirmed deadline keeps empty details (unchanged).
    let confirmed_deadline = setup_outcome(
        "web",
        "sleep 30",
        &names,
        &captured(None, None, true, crate::process::Cleanup::Confirmed, None),
        None,
        true,
        false,
    )
    .unwrap_err();
    assert_eq!(confirmed_deadline.code, "timed_out");
    assert!(confirmed_deadline.details.is_empty(), "{:?}", confirmed_deadline.details);

    // Non-cancelled `setup_failed` reports unchanged fields when confirmed, and adds evidence when unconfirmed.
    let plain_fail = setup_outcome(
        "web",
        "exit 2",
        &names,
        &captured(Some(2), None, false, crate::process::Cleanup::Confirmed, None),
        None,
        false,
        false,
    )
    .unwrap_err();
    assert_eq!(plain_fail.code, "setup_failed");
    assert_eq!(plain_fail.details[0]["service"], "web");
    assert_eq!(plain_fail.details[0].get("cleanup"), None);
    assert_eq!(plain_fail.details[0].get("reap_error"), None);

    let unconfirmed_fail = setup_outcome(
        "web",
        "sleep 999",
        &names,
        &captured(None, None, true, unverifiable(), Some("wait failed".into())),
        None,
        false,
        false,
    )
    .unwrap_err();
    assert_eq!(unconfirmed_fail.code, "setup_failed");
    assert_eq!(unconfirmed_fail.details[0]["service"], "web");
    assert_eq!(unconfirmed_fail.details[0]["cleanup"]["status"], "unverifiable");
    assert_eq!(unconfirmed_fail.details[0]["reap_error"], json!("wait failed"));

    // Normal exit 0 continues cleanly.
    assert!(
        setup_outcome(
            "web",
            "true",
            &names,
            &captured(Some(0), None, false, crate::process::Cleanup::Confirmed, None),
            None,
            false,
            false,
        )
        .is_ok()
    );
}
