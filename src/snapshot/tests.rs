use super::*;
use crate::datadirs::tests::Boundary;

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read_meta(state: &Path, project: &ProjectId, name: &str) -> Result<Meta> {
    read_generation(state, project, name).map(|g| g.meta)
}

#[test]
fn copies_drop_run_files_keep_modes_and_carry_no_server_path() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a/data/postgres");
    write(&src.join("PG_VERSION"), "17\n");
    write(&src.join("base/1/1259"), "rows");
    write(&src.join("postmaster.opts"), &format!("postgres \"-D\" \"{}\"", src.display()));
    write(&src.join("postmaster.pid"), "123\n");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).unwrap();
    let dst = dir.path().join("b/data/postgres");
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    copy_tree(&src, &dst).unwrap();
    assert_eq!(fs::read_to_string(dst.join("base/1/1259")).unwrap(), "rows");
    assert!(!dst.join("postmaster.pid").exists() && !dst.join("postmaster.opts").exists());
    assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o700);
    let plain = dir.path().join("c");
    copy_dir(&src, &plain, true, &mut CopyTally::default()).unwrap();
    assert!(!plain.join("postmaster.opts").exists());
    assert_eq!(fs::metadata(&plain).unwrap().permissions().mode() & 0o777, 0o700);
}

#[test]
fn a_copy_reports_logical_bytes_and_a_clone_says_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("data");
    write(&src.join("PG_VERSION"), "17\n");
    write(&src.join("base/1/1259"), "rows");
    write(&src.join("postmaster.pid"), "123\n");
    let copied = copy_tree(&src, &dir.path().join("a")).unwrap();
    match copied.how {
        "clonefile" | "reflink" => assert_eq!(copied.bytes, 0, "{copied:?}"),
        "copy" => assert_eq!(copied.bytes, 7, "{copied:?}"),
        other => panic!("copied by {other}"),
    }
    #[cfg(target_os = "macos")]
    assert_eq!(copied.how, "clonefile", "APFS clones");
    assert_eq!(copy_warning("db", copied).is_some(), copied.how == "copy");

    let warning = copy_warning("db", Copied { how: "copy", bytes: 7 }).unwrap();
    assert!(warning.starts_with("db: copied files of 7 bytes (their logical size)") && warning.contains("stack doctor"), "{warning}");
    assert_eq!(copy_warning("db", Copied { how: "reflink", bytes: 0 }), None);
    assert_eq!(copy_warning("db", Copied { how: "clonefile", bytes: 0 }), None);
}

#[test]
fn each_fallback_reports_a_clone_only_when_every_file_is_one() {
    use crate::cow::Step;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("data");
    write(&src.join("PG_VERSION"), "17\n");
    write(&src.join("base/1/1259"), "rows");
    write(&src.join("postmaster.pid"), "123\n");
    let copy = |name: &str, steps: &[Step]| {
        let _denied = crate::cow::deny(steps);
        let dst = dir.path().join(name);
        let copied = copy_tree(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(dst.join("base/1/1259")).unwrap(), "rows", "{steps:?}");
        assert!(!dst.join("postmaster.pid").exists(), "{steps:?}");
        copied
    };
    #[cfg(target_os = "macos")]
    assert_eq!(copy("files", &[Step::TreeClone]), Copied { how: "clonefile", bytes: 0 });
    let full = Copied { how: "copy", bytes: 7 };
    assert_eq!(copy("copy", &[Step::TreeClone, Step::FileClone]), full);
    assert_eq!(copy("loop", &[Step::TreeClone, Step::FileClone, Step::KernelCopy]), full);
    assert!(copy_warning("db", full).unwrap().starts_with("db: copied files of 7 bytes (their logical size)"));
    let empty = dir.path().join("empty");
    fs::create_dir(&empty).unwrap();
    let _denied = crate::cow::deny(&[Step::TreeClone]);
    assert_eq!(copy_tree(&empty, &dir.path().join("none")).unwrap(), Copied { how: "copy", bytes: 0 });
}

#[test]
fn a_copied_restore_warns_with_its_bytes() {
    let r = Restore::new(&["db"], true);
    let snap = SnapService { preset: "postgres".into(), version: "17.1".into(), major: "17".into(), files: 1, bytes: 1, init: InitState::Done, init_digest: Some("d1".into()), init_resume: None, marker: None };
    let mut warnings = Vec::new();
    let restored = restore_services(&r.ctx, "base", &r.snapshot, None, &r.plan(&snap), &mut warnings).unwrap();
    let how = restored[0]["copy"].as_str().unwrap();
    assert_eq!(warnings.len(), usize::from(how == "copy"), "{restored:?} {warnings:?}");
    if how == "copy" {
        assert!(warnings[0].starts_with("db: copied ") && warnings[0].contains(" bytes (their logical size)"), "{warnings:?}");
    }
}

#[test]
fn a_sparse_restore_warns_once_with_the_logical_size_of_all_copied_files() {
    use crate::cow::Step;
    use std::os::unix::fs::FileExt;
    let r = Restore::new(&["db"], true);
    let len = (20 << 20) + 5;
    let sparse = r.snapshot.join("data/db/sparse");
    fs::File::create(&sparse).unwrap().write_all_at(b"hello", len - 5).unwrap();
    let bytes = len + b"new-db".len() as u64;
    let snap = SnapService { preset: "postgres".into(), version: "17.1".into(), major: "17".into(), files: 2, bytes, init: InitState::Done, init_digest: Some("d1".into()), init_resume: None, marker: None };
    let mut warnings = Vec::new();
    let _denied = crate::cow::deny(&[Step::TreeClone, Step::FileClone]);
    let restored = restore_services(&r.ctx, "base", &r.snapshot, None, &r.plan(&snap), &mut warnings).unwrap();
    assert_eq!(restored[0]["copy"], "copy");
    assert_eq!(r.contents(), ["new-db"]);
    assert!(fs::read(&sparse).unwrap() == fs::read(r.target("db").join("sparse")).unwrap());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with(&format!("db: copied files of {bytes} bytes (their logical size)")), "{warnings:?}");
    assert!(!warnings[0].contains("in full"), "{warnings:?}");
}

#[test]
fn links_out_of_the_data_directory_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("data");
    write(&src.join("PG_VERSION"), "17\n");
    fs::create_dir_all(src.join("pg_tblspc")).unwrap();
    std::os::unix::fs::symlink(dir.path(), src.join("pg_tblspc/16384")).unwrap();
    let e = copy_tree(&src, &dir.path().join("copy")).unwrap_err();
    assert_eq!(e.code, "snapshot_unsupported", "{e}");
    assert!(!dir.path().join("copy").exists());
}

/// A checkout whose services `names` each have recorded data (`old-<service>`, or nothing
/// when `existing` is false), and a snapshot holding `new-<service>` for each.
struct Restore {
    _dir: tempfile::TempDir,
    ctx: Ctx,
    snapshot: PathBuf,
    names: Vec<String>,
}

/// [`restore_checked`] of a named snapshot with nothing to check before the swap.
fn restore_services(ctx: &Ctx, name: &str, snapshot: &Path, image: Option<&packed::Image>, plan: &[(String, SnapService, DataDir)], warnings: &mut Vec<String>) -> Result<Vec<Value>> {
    restore_checked(ctx, name, None, snapshot, image, plan, warnings, false, || Ok(()))
}

impl Restore {
    fn new(names: &[&str], existing: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ctx = Ctx { root: base.join("checkout"), cache: base.join("cache"), state: base.join("state"), data: base.join("data") };
        fs::create_dir_all(&ctx.root).unwrap();
        let snapshot = base.join("snap");
        for name in names {
            write(&snapshot.join("data").join(name).join("file"), &format!("new-{name}"));
            if existing {
                write(&base.join("data").join(name).join("file"), &format!("old-{name}"));
            }
        }
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let r = Restore { _dir: dir, ctx, snapshot, names };
        let token = r.token();
        for name in &r.names {
            let target = r.target(name);
            let (location, identity) = datadirs::locate(&target);
            let entry = datadirs::Entry { project: r.ctx.root.clone(), service: name.clone(), dir: target, checkout: token.clone(), supervisor: None, location, identity, project_at: Default::default() };
            datadirs::record_all(&r.ctx.state, vec![entry]).unwrap();
        }
        r
    }

    fn token(&self) -> String {
        crate::checkout::token(&self.ctx.root).unwrap()
    }

    fn target(&self, name: &str) -> PathBuf {
        self.ctx.state.parent().unwrap().join("data").join(name)
    }

    fn plan(&self, snap: &SnapService) -> Vec<(String, SnapService, DataDir)> {
        self.names
            .iter()
            .map(|name| {
                let target = self.target(name);
                let entry = datadirs::entries(&self.ctx.state).unwrap().into_iter().find(|e| e.service == *name).unwrap();
                let held = match datadirs::hold(&entry) {
                    Found::Held(h) => Some(h),
                    _ => None,
                };
                (name.clone(), snap.clone(), DataDir { dir: target.clone(), location: target, exists: held.is_some(), token: self.token(), held })
            })
            .collect()
    }

    fn run(&self) -> Result<Vec<Value>> {
        let snap = SnapService { preset: "postgres".into(), version: "17.1".into(), major: "17".into(), files: 1, bytes: 1, init: InitState::Done, init_digest: Some("d1".into()), init_resume: None, marker: None };
        restore_services(&self.ctx, "base", &self.snapshot, None, &self.plan(&snap), &mut Vec::new())
    }

    fn contents(&self) -> Vec<String> {
        self.names.iter().map(|n| fs::read_to_string(self.target(n).join("file")).unwrap_or_else(|_| "-".into())).collect()
    }

    fn identities(&self) -> Vec<Option<[u64; 2]>> {
        self.names.iter().map(|n| dir_at(&self.target(n))).collect()
    }

    /// What is in the data directories' parent besides the data directories.
    fn leftovers(&self) -> Vec<String> {
        let parent = self.target("x").parent().unwrap().to_path_buf();
        fs::read_dir(parent).map(|d| d.flatten().map(|e| e.file_name().into_string().unwrap()).filter(|n| !self.names.contains(n)).collect()).unwrap_or_default()
    }

    fn journal(&self) -> Option<Journal> {
        serde_json::from_str(&fs::read_to_string(journal_path(&self.ctx.state, &self.ctx.root)).ok()?).ok()
    }

    fn markers(&self) -> IndexMap<String, Marker> {
        init_tasks::read_markers(&self.ctx.state, &self.ctx.root).unwrap()
    }

    fn outcomes(e: &StackError) -> Vec<(String, String)> {
        let services = e.details.iter().find_map(|d| d["services"].as_array()).expect("per-service outcomes");
        services.iter().map(|s| (s["service"].as_str().unwrap().to_string(), s["outcome"].as_str().unwrap().to_string())).collect()
    }
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

/// Run `f` with the two-rename path of filesystems without an exchange, and with it.
fn both_ways(f: impl Fn(bool)) {
    for no_exchange in [false, true] {
        datadirs::NO_EXCHANGE.with(|c| c.set(no_exchange));
        f(no_exchange);
    }
    datadirs::NO_EXCHANGE.with(|c| c.set(false));
}

fn inject(swap: Option<usize>, undo: Option<usize>, crash: Option<usize>, commit: bool) {
    FAIL_SWAP.with(|c| c.set(swap));
    FAIL_UNDO.with(|c| c.set(undo));
    CRASH_AFTER.with(|c| c.set(crash));
    FAIL_COMMIT.with(|c| c.set(commit));
}

#[test]
fn a_restore_replaces_every_service_and_records_them_at_once() {
    both_ways(|no_exchange| {
        let r = Restore::new(&["db", "cache", "queue"], true);
        let before = r.identities();
        let restored = r.run().unwrap();
        assert_eq!(r.contents(), ["new-db", "new-cache", "new-queue"]);
        assert!(restored.iter().all(|v| v["replace"] == if no_exchange { "rename" } else { "exchange" }), "{restored:?}");
        assert!(r.leftovers().is_empty(), "old data and copies are gone: {:?}", r.leftovers());
        assert!(r.journal().is_none());
        let markers = r.markers();
        for (name, was) in r.names.iter().zip(before) {
            let m = &markers[name];
            assert_eq!((m.status.as_str(), m.digest.as_str(), m.source.as_str()), ("done", "d1", "snapshot:base"));
            assert_eq!(m.data_dir, DirIdentity::of(&r.target(name)), "the marker names the restored directory");
            assert_ne!(Some(m.data_dir.as_ref().unwrap().identity), was);
            let entry = datadirs::entries(&r.ctx.state).unwrap().into_iter().find(|e| e.service == *name).unwrap();
            assert_eq!(entry.identity, dir_at(&r.target(name)), "the record is bound to the restored directory");
        }
    });
    let r = Restore::new(&["db", "cache"], false);
    r.run().unwrap();
    assert_eq!(r.contents(), ["new-db", "new-cache"]);
    assert!(r.leftovers().is_empty());
}

#[test]
fn a_swap_failing_midway_puts_back_every_service_it_replaced() {
    both_ways(|_| {
        let r = Restore::new(&["db", "cache", "queue"], true);
        init_tasks::set_marker(&r.ctx.state, &r.ctx.root, "db", Some(Marker { data_dir: None, checkout: None, status: "done".into(), digest: "mine".into(), completed: Vec::new(), failed_task: None, source: "up".into(), at: 1 })).unwrap();
        let before = r.identities();
        inject(Some(2), None, None, false);
        let e = r.run().unwrap_err();
        inject(None, None, None, false);
        assert_eq!(e.code, "snapshot_failed", "{e}");
        assert!(e.message.contains("every service's data is as it was"), "{e}");
        assert_eq!(Restore::outcomes(&e), pairs(&[("db", "rolled_back"), ("cache", "rolled_back"), ("queue", "unchanged")]));
        assert!(e.details.iter().any(|d| d["failed"] == "queue"), "{e:?}");
        assert_eq!(r.contents(), ["old-db", "old-cache", "old-queue"]);
        assert_eq!(r.identities(), before, "the very directories that were there are back");
        assert!(r.leftovers().is_empty(), "{:?}", r.leftovers());
        assert!(r.journal().is_none());
        assert_eq!(r.markers()["db"].digest, "mine", "nothing was recorded as restored");
        assert_eq!(r.markers().len(), 1);
    });
    let r = Restore::new(&["db", "cache"], true);
    fs::remove_dir_all(r.snapshot.join("data/cache")).unwrap();
    let e = r.run().unwrap_err();
    assert_eq!(Restore::outcomes(&e), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
    assert_eq!(r.contents(), ["old-db", "old-cache"]);
    assert!(r.leftovers().is_empty() && r.journal().is_none());
}

#[test]
fn a_data_directory_replaced_after_its_check_is_never_swapped() {
    let r = Restore::new(&["db", "cache"], true);
    let snap = SnapService { preset: "postgres".into(), version: "17.1".into(), major: "17".into(), files: 1, bytes: 1, init: InitState::None, init_digest: None, init_resume: None, marker: None };
    let plan = r.plan(&snap);
    fs::rename(r.target("cache"), r.ctx.state.parent().unwrap().join("moved")).unwrap();
    write(&r.target("cache").join("file"), "intruder");
    let e = restore_services(&r.ctx, "base", &r.snapshot, None, &plan, &mut Vec::new()).unwrap_err();
    assert_eq!(e.code, "snapshot_failed", "{e}");
    assert!(e.message.contains("replaced since it was checked"), "{e}");
    assert_eq!(Restore::outcomes(&e), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
    assert_eq!(r.contents(), ["old-db", "intruder"], "what replaced it is left alone");
}

#[test]
fn a_service_that_cannot_be_put_back_keeps_its_old_data_and_is_reported() {
    both_ways(|no_exchange| {
        let r = Restore::new(&["db", "cache"], true);
        let before = r.identities();
        inject(Some(1), Some(0), None, false);
        let e = r.run().unwrap_err();
        inject(None, None, None, false);
        assert_eq!(e.code, "restore_incomplete", "{e}");
        assert_eq!(Restore::outcomes(&e), pairs(&[("db", "manual_recovery"), ("cache", "unchanged")]));
        let db = e.details.iter().find_map(|d| d["services"].as_array()).unwrap()[0].clone();
        let old_data = PathBuf::from(db["old_data"].as_str().unwrap());
        assert_eq!(fs::read_to_string(old_data.join("file")).unwrap(), "old-db", "{db}");
        assert_eq!(dir_at(&old_data), before[0]);
        assert_eq!(db["restored_copy"], json!(r.target("db")), "{db}");
        assert!(old_data.file_name().unwrap().to_str().unwrap().contains(if no_exchange { ".stack-old-" } else { ".stack-restore-" }));
        assert!(e.details.iter().any(|d| d["journal"].is_string()), "{e:?}");
        assert_eq!(r.journal().unwrap().phase, "swapping", "the journal stays for the next operation");
        assert!(r.markers().is_empty(), "nothing was recorded as restored");
        let recovered = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap().unwrap();
        assert_eq!(recovered["interrupted_restore"], "rolled_back", "{recovered}");
        assert_eq!(r.contents(), ["old-db", "old-cache"]);
        assert_eq!(r.identities(), before);
        assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
        assert_eq!(recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap(), None);
    });
}

#[test]
fn prepared_replacement_recovers_the_whole_set_on_either_side_of_commit() {
    both_ways(|_| {
        let r = Restore::new(&["db", "cache"], true);
        let before = r.identities();
        let mut meta = Meta {
            format: 1, name: "prepared-test".into(), project: "p".into(), created_at: 1,
            source: r.ctx.root.clone(), services: IndexMap::new(), manifest_digest: None, prepared_key: Some("key".into()),
        };
        let mut statuses = Vec::new();
        for name in &r.names {
            let dir = r.target(name);
            write_json(&session::data_marker(&dir), &json!({ "checkout": r.token() })).unwrap();
            statuses.push(DaemonStatus {
                name: name.clone(), status: "stopped".into(), pid: None, port: None,
                data_dir: Some(dir.to_str().unwrap().to_string()),
            });
            meta.services.insert(name.clone(), SnapService {
                preset: "postgres".into(), version: "17.1".into(), major: "17".into(), files: 1, bytes: 1,
                init: InitState::Done, init_digest: Some("new".into()), init_resume: None, marker: None,
            });
        }
        let generation = Generation::new((r.snapshot.clone(), meta, open_generation(&r.snapshot).unwrap())).unwrap();
        let refused = restore_verified(&r.ctx, &statuses, &generation, None, true, true, || {
            Err(StackError::new("snapshot_failed", "inputs changed during the copy"))
        });
        assert_eq!(refused.unwrap_err().code, "snapshot_failed");
        assert_eq!(r.identities(), before);
        assert_eq!(r.contents(), ["old-db", "old-cache"]);
        assert!(r.journal().is_none());
        let replace = || restore_verified(&r.ctx, &statuses, &generation, None, true, true, || Ok(()));
        inject(None, None, Some(1), false);
        let interrupted = replace();
        inject(None, None, None, false);
        interrupted.unwrap_err();
        assert_eq!(r.contents(), ["new-db", "old-cache"]);
        assert_eq!(recover_before_start(&r.ctx, &statuses).unwrap().unwrap()["interrupted_restore"], "rolled_back");
        assert_eq!(r.identities(), before);
        assert_eq!(r.contents(), ["old-db", "old-cache"]);
        assert!(r.markers().is_empty());

        inject(None, None, None, true);
        let committed = replace();
        inject(None, None, None, false);
        assert_eq!(committed.unwrap_err().code, "restore_incomplete");
        assert_eq!(recover_before_start(&r.ctx, &statuses).unwrap().unwrap()["interrupted_restore"], "completed");
        assert_eq!(r.contents(), ["new-db", "new-cache"]);
        assert_eq!(r.markers().len(), 2);
        assert!(r.journal().is_none());
    });
}

#[test]
fn a_verified_snapshot_is_checked_for_mounts_after_its_copy() {
    let r = Restore::new(&["db"], false);
    write(&r.snapshot.join("data/db/sub/more"), "45");
    let (digest, _) = manifest::save(&r.snapshot, &r.names).unwrap();
    let meta = Meta {
        format: 1, name: "base".into(), project: "p".into(), created_at: 1, source: r.ctx.root.clone(),
        services: IndexMap::from([("db".into(), plain())]), manifest_digest: Some(digest), prepared_key: None,
    };
    let generation = Generation::new((r.snapshot.clone(), meta, open_generation(&r.snapshot).unwrap())).unwrap();
    let status = DaemonStatus {
        name: "db".into(), status: "stopped".into(), pid: None, port: None, data_dir: Some(r.target("db").to_str().unwrap().into()),
    };
    write_json(&session::data_marker(&r.target("db")), &json!({ "checkout": r.token() })).unwrap();
    let restore = || {
        generation.verify().unwrap();
        restore_verified(&r.ctx, std::slice::from_ref(&status), &generation, None, false, false, || Ok(()))
    };
    {
        let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&r.snapshot.join("data/db/sub"), false, 3)]));
        let e = restore().unwrap_err();
        assert_eq!(e.code, "snapshot_unsupported", "{e}");
        assert!(e.message.contains("sub is a mount point"), "{e}");
        assert!(!r.target("db").exists() && r.leftovers() == ["db.stack-checkout"] && r.journal().is_none(), "{:?}", r.leftovers());
    }
    restore().unwrap();
    assert_eq!(r.contents(), ["new-db"]);
}

#[test]
fn an_interrupted_restore_is_undone_before_it_commits_and_finished_after() {
    both_ways(|_| {
        let r = Restore::new(&["db", "cache", "queue"], true);
        let before = r.identities();
        inject(None, None, Some(2), false);
        r.run().unwrap_err();
        inject(None, None, None, false);
        assert_eq!(r.contents(), ["new-db", "new-cache", "old-queue"]);
        assert_eq!(journaled(&r.ctx.state, &r.ctx.root).unwrap().unwrap(), ["db", "cache", "queue"]);
        let recovered = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap().unwrap();
        assert_eq!(recovered["interrupted_restore"], "rolled_back");
        let outcomes: Vec<&str> = recovered["services"].as_array().unwrap().iter().map(|s| s["outcome"].as_str().unwrap()).collect();
        assert_eq!(outcomes, ["rolled_back", "rolled_back", "unchanged"]);
        assert_eq!(r.contents(), ["old-db", "old-cache", "old-queue"]);
        assert_eq!(r.identities(), before);
        assert!(r.leftovers().is_empty() && r.journal().is_none() && r.markers().is_empty());

        inject(None, None, None, true);
        let e = r.run().unwrap_err();
        inject(None, None, None, false);
        assert_eq!(e.code, "restore_incomplete", "{e}");
        assert_eq!(Restore::outcomes(&e), pairs(&[("db", "restored"), ("cache", "restored"), ("queue", "restored")]));
        assert_eq!(r.journal().unwrap().phase, "committed");
        assert!(r.markers().is_empty(), "not recorded yet");
        let recovered = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap().unwrap();
        assert_eq!(recovered["interrupted_restore"], "completed", "{recovered}");
        assert_eq!(r.contents(), ["new-db", "new-cache", "new-queue"]);
        assert_eq!(r.markers().len(), 3);
        assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
    });
}

/// A restore of `names` that swapped every service and committed, but was not recorded.
fn committed_unrecorded(names: &[&str]) -> (Restore, Vec<Option<[u64; 2]>>) {
    let r = Restore::new(names, true);
    let before = r.identities();
    inject(None, None, None, true);
    assert_eq!(r.run().unwrap_err().code, "restore_incomplete");
    inject(None, None, None, false);
    assert_eq!(r.journal().unwrap().phase, "committed");
    (r, before)
}

/// Where the old data of each journaled service is now (fresh or aside), if anywhere.
fn old_data(r: &Restore) -> Vec<Option<PathBuf>> {
    r.journal().unwrap().swaps.iter().map(|s| [&s.fresh, &s.aside].into_iter().find(|p| dir_at(p) == s.old).cloned()).collect()
}

#[test]
fn a_committed_restore_is_recorded_only_while_its_copies_checkout_and_records_are_as_it_left_them() {
    let ledger = |r: &Restore| datadirs::entries(&r.ctx.state).unwrap();
    for replaced in [false, true] {
        let (r, before) = committed_unrecorded(&["db", "cache"]);
        let old = old_data(&r);
        let recorded = ledger(&r);
        fs::rename(r.target("cache"), r.ctx.state.parent().unwrap().join("elsewhere")).unwrap();
        if replaced {
            write(&r.target("cache").join("file"), "intruder");
        }
        let e = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap_err();
        assert_eq!(e.code, "restore_incomplete", "{e}");
        assert!(e.message.contains("is no longer the restored copy"), "{e}");
        assert_eq!(Restore::outcomes(&e), pairs(&[("db", "restored"), ("cache", "manual_recovery")]));
        let cache = e.details.iter().find_map(|d| d["services"].as_array()).unwrap()[1].clone();
        assert_eq!(dir_at(Path::new(cache["old_data"].as_str().unwrap())), before[1], "{cache}");
        assert!(r.markers().is_empty(), "no init marker is written");
        assert_eq!(ledger(&r), recorded, "no record is rebound");
        assert_eq!(old_data(&r), old, "no old data is removed");
        assert_eq!(r.journal().unwrap().phase, "committed", "the journal stays");
        assert_eq!(recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap_err().code, "restore_incomplete");
        assert_eq!(old_data(&r), old);
    }
    for case in ["token", "ledger"] {
        let (r, _) = committed_unrecorded(&["db", "cache"]);
        let old = old_data(&r);
        match case {
            "token" => {
                let mut journal = r.journal().unwrap();
                journal.token = "another checkout".into();
                write_json(&journal_path(&r.ctx.state, &r.ctx.root), &journal).unwrap();
            }
            _ => datadirs::forget(&r.ctx.state, |e| e.service == "db").unwrap(),
        }
        let recorded = ledger(&r);
        let e = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap_err();
        assert_eq!(e.code, "restore_incomplete", "{case}: {e}");
        let outcomes = Restore::outcomes(&e);
        assert_eq!(outcomes[0], ("db".to_string(), "manual_recovery".to_string()), "{case}: {e}");
        assert!(r.markers().is_empty() && ledger(&r) == recorded && old_data(&r) == old, "{case}: nothing recorded or removed");
        assert!(r.journal().is_some(), "{case}");
    }
}

#[test]
fn recording_a_committed_restore_can_be_interrupted_anywhere_and_finished() {
    both_ways(|_| {
        let r = Restore::new(&["db", "cache"], true);
        FAIL_REBIND.with(|c| c.set(true));
        let e = r.run().unwrap_err();
        FAIL_REBIND.with(|c| c.set(false));
        assert_eq!(e.code, "restore_incomplete", "{e}");
        assert_eq!(r.markers().len(), 2);
        let entry = |name: &str| datadirs::entries(&r.ctx.state).unwrap().into_iter().find(|e| e.service == name).unwrap();
        assert_ne!(entry("db").identity, dir_at(&r.target("db")), "not bound yet");
        let recovered = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap().unwrap();
        assert_eq!(recovered["interrupted_restore"], "completed", "{recovered}");
        for name in ["db", "cache"] {
            assert_eq!(entry(name).identity, dir_at(&r.target(name)), "bound to the restored copy");
        }
        assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
        assert_eq!(r.contents(), ["new-db", "new-cache"]);
    });
    let r = Restore::new(&["db"], true);
    r.run().unwrap();
    let mut journal = Journal { snapshot: "base".into(), phase: "committed".into(), token: r.token(), swaps: Vec::new(), markers: r.markers().into_iter().map(|(k, v)| (k, Some(v))).collect() };
    let target = r.target("db");
    journal.swaps.push(Swap { service: "db".into(), dir: target.clone(), target: target.clone(), fresh: target.with_file_name(".db.stack-restore-1-1"), aside: target.with_file_name(".db.stack-old-1-1"), old: Some([1, 1]), new: dir_at(&target).unwrap() });
    write_json(&journal_path(&r.ctx.state, &r.ctx.root), &journal).unwrap();
    let recovered = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap().unwrap();
    assert_eq!(recovered["interrupted_restore"], "completed", "{recovered}");
    assert!(r.journal().is_none());
}

#[test]
fn an_interrupted_restore_is_finished_only_with_every_service_it_names_confirmed_stopped() {
    let r = Restore::new(&["db", "cache"], true);
    let before = r.identities();
    inject(None, None, Some(1), false);
    r.run().unwrap_err();
    inject(None, None, None, false);
    assert_eq!(r.contents(), ["new-db", "old-cache"]);
    let e = recover_restore(&r.ctx.state, &r.ctx.root, &["cache".to_string()]).unwrap_err();
    assert_eq!(e.code, "stop_unconfirmed", "{e}");
    assert!(e.message.contains("db"), "{e}");
    assert_eq!(r.contents(), ["new-db", "old-cache"], "nothing was changed");
    assert!(r.journal().is_some());
    assert_eq!(refuse_pending(&r.ctx.state, &r.ctx.root, "restart").unwrap_err().code, "restore_incomplete");
    recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap().unwrap();
    assert_eq!(r.identities(), before);
    refuse_pending(&r.ctx.state, &r.ctx.root, "restart").unwrap();
    write(&journal_path(&r.ctx.state, &r.ctx.root), "{ damaged");
    assert_eq!(journaled(&r.ctx.state, &r.ctx.root).unwrap_err().code, "state_invalid");
    assert_eq!(refuse_pending(&r.ctx.state, &r.ctx.root, "restart").unwrap_err().code, "state_invalid");
}

#[test]
fn a_restore_goes_ahead_only_with_the_generation_whose_services_were_stopped() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    let confirmed = ["db".to_string()];
    let with_db = |path: &Path, created_at: u64, services: &[&str]| {
        snapshot_dir(path, "base", created_at, "data");
        let mut meta: Meta = serde_json::from_str(&fs::read_to_string(path.join(META)).unwrap()).unwrap();
        let snap = SnapService { preset: "postgres".into(), version: "17.1".into(), major: "17".into(), files: 1, bytes: 1, init: InitState::None, init_digest: None, init_resume: None, marker: None };
        meta.services = services.iter().map(|s| (s.to_string(), snap.clone())).collect();
        write(&path.join(META), &serde_json::to_string(&meta).unwrap());
    };
    with_db(&base.join("base"), 1, &["db"]);
    let chosen = read_generation(state.path(), &project, "base").unwrap();
    check_same(&chosen, &read_generation(state.path(), &project, "base").unwrap(), &confirmed).unwrap();

    for (created_at, services) in [(2, &["db"][..]), (1, &["db"][..]), (1, &["db", "cache"][..])] {
        let tmp = unique(&base, ".tmp-base");
        with_db(&tmp, created_at, services);
        publish(&base, "base", &tmp, &base.join("base")).unwrap();
        let now = read_generation(state.path(), &project, "base").unwrap();
        let e = check_same(&chosen, &now, &confirmed).unwrap_err();
        assert_eq!(e.code, "snapshot_failed", "{created_at} {services:?}: {e}");
        assert!(e.message.contains("was replaced"), "{e}");
    }

    assert_ne!(dir_at(&base.join("base")), Some(chosen.identity));
    for round in 0..64 {
        datadirs::NO_EXCHANGE.with(|c| c.set(round % 2 == 1));
        let tmp = unique(&base, ".tmp-base");
        with_db(&tmp, 1, &["db"]);
        publish(&base, "base", &tmp, &base.join("base")).unwrap();
        let now = read_generation(state.path(), &project, "base").unwrap();
        assert_ne!(now.identity, chosen.identity, "round {round}: a new generation on the chosen directory's inode");
        assert_eq!(check_same(&chosen, &now, &confirmed).unwrap_err().code, "snapshot_failed", "round {round}");
    }
    datadirs::NO_EXCHANGE.with(|c| c.set(false));

    let _ = fs::remove_dir_all(&base);
    with_db(&base.join("base"), 1, &["db"]);
    let tmp = unique(&base, ".tmp-base");
    with_db(&tmp, 2, &["db"]);
    datadirs::NO_EXCHANGE.with(|c| c.set(true));
    FAIL_RENAMES.with(|c| c.set(&["publish", "put_back"]));
    publish(&base, "base", &tmp, &base.join("base")).unwrap_err();
    FAIL_RENAMES.with(|c| c.set(&[]));
    datadirs::NO_EXCHANGE.with(|c| c.set(false));
    let chosen = read_generation(state.path(), &project, "base").unwrap();
    assert!(chosen.dir.file_name().unwrap().to_str().unwrap().starts_with(".old-base-"));
    recover_store(&base).unwrap();
    let now = read_generation(state.path(), &project, "base").unwrap();
    assert_eq!(now.dir, base.join("base"));
    check_same(&chosen, &now, &confirmed).unwrap();
    assert_eq!(check_same(&chosen, &now, &[]).unwrap_err().code, "stop_unconfirmed");
}

/// SnapshotAtomicity's RestoreSwap/RestoreSwap2 interleaved with CommandKilled: a restore
/// killed between the two renames of a swap where the filesystem has no exchange (its data
/// directory set aside, the copy not yet in place) is undone by the next recovery from
/// where each directory is, with nothing lost and nothing recorded as restored.
#[test]
fn a_restore_killed_between_the_two_renames_of_a_swap_is_undone_from_where_each_directory_is() {
    datadirs::NO_EXCHANGE.with(|c| c.set(true));
    let r = Restore::new(&["db", "cache"], true);
    let before = r.identities();
    inject(None, None, Some(1), false);
    assert!(r.run().is_err());
    inject(None, None, None, false);
    let journal = r.journal().unwrap();
    assert_eq!(journal.phase, "swapping");
    let cache = journal.swaps.iter().find(|s| s.service == "cache").unwrap();
    fs::rename(&cache.target, &cache.aside).unwrap();
    assert_eq!(r.contents(), ["new-db", "-"]);
    assert_eq!(refuse_pending(&r.ctx.state, &r.ctx.root, "restart").unwrap_err().code, "restore_incomplete");
    let recovered = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap().unwrap();
    datadirs::NO_EXCHANGE.with(|c| c.set(false));
    assert_eq!(recovered["interrupted_restore"], "rolled_back", "{recovered}");
    let outcomes: Vec<&str> = recovered["services"].as_array().unwrap().iter().map(|s| s["outcome"].as_str().unwrap()).collect();
    assert_eq!(outcomes, ["rolled_back", "rolled_back"]);
    assert_eq!(r.contents(), ["old-db", "old-cache"]);
    assert_eq!(r.identities(), before);
    assert!(r.leftovers().is_empty() && r.journal().is_none() && r.markers().is_empty(), "{:?}", r.leftovers());
}

#[test]
fn undoing_a_swap_reads_where_each_directory_is() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().canonicalize().unwrap();
    let (target, fresh, aside) = (p.join("data"), p.join(".data.stack-restore-1-1"), p.join(".data.stack-old-1-1"));
    let setup = |old_at: Option<&Path>, new_at: Option<&Path>| {
        for path in [&target, &fresh, &aside] {
            let _ = fs::remove_dir_all(path);
        }
        let mut ids = (None, [0, 0]);
        if let Some(at) = old_at {
            write(&at.join("file"), "old");
            ids.0 = dir_at(at);
        }
        if let Some(at) = new_at {
            write(&at.join("file"), "new");
            ids.1 = dir_at(at).unwrap();
        }
        Swap { service: "db".into(), dir: target.clone(), target: target.clone(), fresh: fresh.clone(), aside: aside.clone(), old: ids.0, new: ids.1 }
    };
    let content = |at: &Path| fs::read_to_string(at.join("file")).ok();
    let undone = |swap: &Swap| {
        let (services, stuck) = undo_all(std::slice::from_ref(swap));
        assert!(stuck.is_empty(), "{stuck:?}");
        services[0].clone()
    };
    for (old_at, new_at, outcome) in [(&target, &fresh, "unchanged"), (&aside, &fresh, "rolled_back"), (&fresh, &target, "rolled_back"), (&aside, &target, "rolled_back")] {
        let swap = setup(Some(old_at), Some(new_at));
        assert_eq!(undone(&swap)["outcome"], outcome, "old at {old_at:?}, new at {new_at:?}");
        assert_eq!((content(&target), dir_at(&target)), (Some("old".into()), swap.old));
        assert!(!fresh.exists() && !aside.exists());
    }
    for (new_at, outcome) in [(&fresh, "unchanged"), (&target, "rolled_back")] {
        let swap = setup(None, Some(new_at));
        assert_eq!(undone(&swap)["outcome"], outcome);
        assert!(!target.exists() && !fresh.exists());
    }
    let swap = setup(Some(&fresh), Some(&aside));
    write(&target.join("file"), "other");
    let lost = undone(&swap);
    assert_eq!(lost["outcome"], "manual_recovery");
    assert!(lost["why"].as_str().unwrap().contains(&format!("left at {}", fresh.display())), "{lost}");
    assert_eq!(content(&aside), Some("new".into()), "nothing is removed while the old data is not back");
    assert_eq!(content(&target), Some("other".into()));
    assert_eq!(content(&fresh), Some("old".into()));
}

#[test]
fn restored_data_carries_the_init_state_it_was_saved_with() {
    let id = DirIdentity { location: "/d".into(), identity: [1, 2], created: None };
    let snap = |init: InitState, digest: Option<&str>, resume: Option<Resume>| SnapService {
        preset: "postgres".into(),
        version: "17".into(),
        major: "17".into(),
        files: 0,
        bytes: 0,
        init,
        init_digest: digest.map(String::from),
        init_resume: resume,
        marker: None,
    };
    let done = restored_marker("s", &snap(InitState::Done, Some("d"), None), id.clone()).unwrap();
    assert_eq!((done.status.as_str(), done.digest.as_str(), done.data_dir.as_ref()), ("done", "d", Some(&id)));
    let task = |t: &str| init_tasks::CompletedTask { task: t.into(), digest: format!("{t}-digest") };
    let resume = Resume { digest: "d".into(), completed: vec![task("migrate")], failed_task: Some("seed".into()) };
    let failed = restored_marker("s", &snap(InitState::Failed, None, Some(resume)), id.clone()).unwrap();
    assert_eq!((failed.status.as_str(), failed.completed.len(), failed.failed_task.as_deref()), ("failed", 1, Some("seed")));
    let none = Resume { digest: "d".into(), completed: Vec::new(), failed_task: Some("migrate".into()) };
    assert!(restored_marker("s", &snap(InitState::Failed, None, Some(none)), id.clone()).is_none());
    assert!(restored_marker("s", &snap(InitState::Pending, None, None), id.clone()).is_none());
    let old: SnapService = serde_json::from_value(json!({ "preset": "postgres", "version": "17", "major": "17", "files": 0, "bytes": 0, "init": "failed" })).unwrap();
    assert!(old.init_resume.is_none() && old.init_digest.is_none());
}

/// A complete snapshot directory of `name`, created at `created_at`, holding `data`.
fn snapshot_dir(path: &Path, name: &str, created_at: u64, data: &str) {
    let meta = Meta { name: name.into(), format: 1, project: "p".into(), created_at, source: "/src".into(), services: IndexMap::new(), manifest_digest: None, prepared_key: None };
    write(&path.join("data/db/PG_VERSION"), data);
    write(&path.join(META), &serde_json::to_string(&meta).unwrap());
}

fn entries(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
    out.sort();
    out
}

/// The name of a generation set aside by a `save --force` whose process is gone.
fn crashed(nanos: u64) -> String {
    static GONE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let pid = *GONE.get_or_init(|| {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    });
    format!(".old-base-{pid}-{nanos}")
}

#[test]
fn seed_readers_share_the_store_and_exclude_writers_until_the_last_copy_finishes() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let path = state.path().join("snapshots").join(format!("{}.lock", project.id));
    let first = seed_lock(state.path(), &project).unwrap();
    let probe = fs::File::open(&path).unwrap();
    fs2::FileExt::try_lock_shared(&probe).expect("a second reader must not wait");
    assert!(FileLock::try_acquire(&path).unwrap().is_none());
    drop(first);
    assert!(FileLock::try_acquire(&path).unwrap().is_none());
    drop(probe);
    assert!(FileLock::try_acquire(&path).unwrap().is_some());
}

#[test]
fn a_seed_reader_recovers_a_generation_left_aside_under_an_exclusive_lock() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    snapshot_dir(&base.join(crashed(1)), "base", 1, "old");
    let _guard = seed_lock(state.path(), &project).unwrap();
    let path = state.path().join("snapshots").join(format!("{}.lock", project.id));
    let probe = fs::File::open(&path).unwrap();
    assert_eq!(fs2::FileExt::try_lock_shared(&probe).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(entries(&base), ["base"]);
    assert_eq!(fs::read_to_string(base.join("base/data/db/PG_VERSION")).unwrap(), "old");
}

#[test]
fn staging_names_say_their_kind_snapshot_and_owner() {
    let base = Path::new("/s");
    let tmp = unique(base, ".tmp-a-b.c");
    let parsed = Staging::parse(tmp.file_name().unwrap().to_str().unwrap()).unwrap();
    assert_eq!((parsed.kind, parsed.name.as_str(), parsed.pid), ("tmp", "a-b.c", std::process::id()));
    assert_eq!(Staging::parse(".old-x-12-34"), Some(Staging { kind: "old", name: "x".into(), pid: 12, nanos: 34 }));
    assert_eq!(Staging::parse(".rm-x-12-34").unwrap().kind, "rm");
    for not in ["x", ".tmp-x", ".tmp--1-2", ".tmp-x-a-2", ".new-x-1-2", ".db.stack-old-1-2"] {
        assert_eq!(Staging::parse(not), None, "{not}");
    }
    assert!(!parsed.live_elsewhere(), "this process's own staging is stale under the lock");
}

#[test]
fn a_forced_save_replaces_the_published_generation_whole() {
    for no_exchange in [false, true] {
        datadirs::NO_EXCHANGE.with(|c| c.set(no_exchange));
        let state = tempfile::tempdir().unwrap();
        let project = ProjectId::checkout(Path::new("/checkout"));
        let base = store(state.path(), &project);
        snapshot_dir(&base.join("base"), "base", 1, "old");
        let tmp = unique(&base, ".tmp-base");
        snapshot_dir(&tmp, "base", 2, "new");
        let how = publish(&base, "base", &tmp, &base.join("base")).unwrap();
        assert_eq!(how, if no_exchange { "rename" } else { "exchange" });
        assert_eq!(fs::read_to_string(base.join("base/data/db/PG_VERSION")).unwrap(), "new");
        assert_eq!(entries(&base), ["base"], "nothing staged is left");
        assert_eq!(read_meta(state.path(), &project, "base").unwrap().created_at, 2);
    }
    datadirs::NO_EXCHANGE.with(|c| c.set(false));
}

#[test]
fn a_save_interrupted_between_its_renames_keeps_the_old_generation_readable_and_recovers_it() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    snapshot_dir(&base.join("base"), "base", 1, "old");
    snapshot_dir(&base.join("other"), "other", 1, "x");
    let tmp = unique(&base, ".tmp-base");
    snapshot_dir(&tmp, "base", 2, "new");
    datadirs::NO_EXCHANGE.with(|c| c.set(true));
    FAIL_RENAMES.with(|c| c.set(&["publish", "put_back"]));
    let e = publish(&base, "base", &tmp, &base.join("base")).unwrap_err();
    datadirs::NO_EXCHANGE.with(|c| c.set(false));
    FAIL_RENAMES.with(|c| c.set(&[]));
    assert!(e.message.contains("the next snapshot command puts it back"), "{e}");
    assert!(!base.join("base").exists(), "crashed with the name empty");

    assert_eq!(names(state.path(), &project), ["base", "other"]);
    let meta = read_meta(state.path(), &project, "base").unwrap();
    assert_eq!(meta.created_at, 1);
    assert!(lookup(&base, "base").unwrap().unwrap().0.file_name().unwrap().to_str().unwrap().starts_with(".old-base-"));

    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let gone_pid = gone.id();
    gone.wait().unwrap();
    let stale = base.join(format!(".tmp-other-{gone_pid}-5"));
    snapshot_dir(&stale, "other", 9, "half");
    let mut alive = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let live = base.join(format!(".tmp-other-{}-6", alive.id()));
    fs::create_dir_all(&live).unwrap();

    let recovered = recover_store(&base).unwrap();
    assert_eq!(recovered.len(), 1, "{recovered:?}");
    assert_eq!(fs::read_to_string(base.join("base/data/db/PG_VERSION")).unwrap(), "old", "the last valid generation is back");
    let mut want = vec!["base".to_string(), "other".to_string(), live.file_name().unwrap().to_str().unwrap().to_string()];
    want.sort();
    assert_eq!(entries(&base), want, "staging nobody owns is removed; a live owner's is left alone");
    alive.kill().unwrap();
    alive.wait().unwrap();
    snapshot_dir(&unique(&base, ".old-base"), "base", 7, "older");
    assert!(recover_store(&base).unwrap().is_empty());
    assert_eq!(fs::read_to_string(base.join("base/data/db/PG_VERSION")).unwrap(), "old");
    assert_eq!(entries(&base), ["base", "other"]);
}

#[test]
fn recovery_takes_the_newest_valid_generation_and_ignores_invalid_ones() {
    let state = tempfile::tempdir().unwrap();
    let base = state.path().join("store");
    snapshot_dir(&base.join(crashed(10)), "base", 3, "three");
    snapshot_dir(&base.join(crashed(20)), "base", 2, "two");
    snapshot_dir(&base.join(crashed(30)), "elsewhere", 9, "nine");
    write(&base.join(crashed(40)).join("data/db/PG_VERSION"), "partial");
    write(&base.join("base/data/db/PG_VERSION"), "partial");
    recover_store(&base).unwrap();
    assert_eq!(fs::read_to_string(base.join("base/data/db/PG_VERSION")).unwrap(), "three");
    assert_eq!(entries(&base), ["base"]);
}

/// The store's staging directories of one kind (`old`, `rm`, `tmp`).
fn staged(base: &Path, kind: &str) -> Vec<PathBuf> {
    staging(base).unwrap().into_iter().filter(|(_, s)| s.kind == kind).map(|(p, _)| p).collect()
}

#[test]
fn a_published_generation_whose_metadata_is_malformed_never_hides_or_removes_the_valid_one() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    snapshot_dir(&base.join(crashed(10)), "base", 3, "valid");
    for published in ["{ not json", r#"{"name":"elsewhere","format":1,"project":"p","created_at":9,"source":"/s","services":{}}"#] {
        let _ = fs::remove_dir_all(base.join("base"));
        write(&base.join("base/data/db/PG_VERSION"), "damaged");
        write(&base.join("base").join(META), published);
        assert!(lookup(&base, "base").unwrap().unwrap().0.ends_with(crashed(10)), "{published}");
        assert_eq!(read_meta(state.path(), &project, "base").unwrap().created_at, 3);
        assert_eq!(list_names(state.path(), &project), ["base"]);
        let recovered = recover_store(&base).unwrap();
        assert_eq!(recovered.len(), 1, "{recovered:?}");
        assert_eq!(fs::read_to_string(base.join("base/data/db/PG_VERSION")).unwrap(), "valid");
        assert_eq!(entries(&base), ["base"]);
        fs::rename(base.join("base"), base.join(crashed(10))).unwrap();
    }
    fs::remove_dir_all(base.join(crashed(10))).unwrap();
    write(&base.join("base").join(META), "{ not json");
    snapshot_dir(&base.join(crashed(20)), "elsewhere", 1, "other");
    assert_eq!(read_meta(state.path(), &project, "base").unwrap_err().code, "snapshot_invalid");
    assert!(recover_store(&base).unwrap().is_empty());
    assert_eq!(entries(&base), ["base"], "the invalid generation set aside is staging; the name is left for `rm`");
}

/// Readers take no lock, and a `save --force` without an exchange moves the published
/// generation aside, publishes the new one and removes the old one between any two of their
/// reads: every read, of the metadata, the listing and `list`, still finds a generation.
#[test]
fn readers_racing_forced_saves_without_an_exchange_always_find_a_generation() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    snapshot_dir(&base.join("base"), "base", 1, "x");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saver = {
        let (base, stop) = (base.clone(), stop.clone());
        std::thread::spawn(move || {
            datadirs::NO_EXCHANGE.with(|c| c.set(true));
            let mut created_at = 1;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                created_at += 1;
                let tmp = unique(&base, ".tmp-base");
                snapshot_dir(&tmp, "base", created_at, "x");
                assert_eq!(publish(&base, "base", &tmp, &base.join("base")).unwrap(), "rename");
            }
            created_at
        })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let (mut reads, mut misses) = (0, Vec::new());
    while std::time::Instant::now() < deadline {
        reads += 1;
        if let Err(e) = read_meta(state.path(), &project, "base") {
            misses.push(format!("read_meta: {}", e.code));
        }
        if names(state.path(), &project) != ["base"] {
            misses.push("names".into());
        }
        if list_names(state.path(), &project) != ["base"] {
            misses.push("generation".into());
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let saves = saver.join().unwrap();
    assert!(saves > 10, "the saver published only {saves} generations");
    assert!(misses.is_empty(), "{} of {reads} rounds missed the snapshot during {saves} saves: {:?}", misses.len(), &misses[..misses.len().min(10)]);
}

/// The interleaving behind the race above, one step at a time: the reader finds the name
/// empty (moved aside) and the generation set aside already half removed, and only then is
/// the new one published. It reads the name again and finds that.
#[test]
fn a_reader_that_finds_neither_the_name_nor_a_generation_set_aside_reads_the_name_again() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    let old = unique(&base, ".old-base");
    snapshot_dir(&old, "base", 1, "x");
    fs::remove_file(old.join(META)).unwrap();
    let tmp = unique(&base, ".tmp-base");
    snapshot_dir(&tmp, "base", 2, "x");
    let (published, aside) = (base.join("base"), old.clone());
    let mut steps = 0;
    BETWEEN_READS.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            steps += 1;
            if steps == 1 {
                fs::rename(&tmp, &published).unwrap();
                remove_tree(&aside);
            }
        }))
    });
    let meta = read_meta(state.path(), &project, "base");
    BETWEEN_READS.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(meta.unwrap().created_at, 2);

    fs::remove_dir_all(base.join("base")).unwrap();
    assert_eq!(read_meta(state.path(), &project, "base").unwrap_err().code, "snapshot_not_found");
}

fn list_names(state: &Path, project: &ProjectId) -> Vec<String> {
    names(state, project).into_iter().filter(|n| lookup(&store(state, project), n).unwrap().is_some()).collect()
}

#[test]
fn a_failed_rename_of_a_forced_save_keeps_the_published_generation() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    datadirs::NO_EXCHANGE.with(|c| c.set(true));
    for failing in [&["aside"][..], &["publish"][..]] {
        let _ = fs::remove_dir_all(&base);
        snapshot_dir(&base.join("base"), "base", 1, "old");
        let tmp = unique(&base, ".tmp-base");
        snapshot_dir(&tmp, "base", 2, "new");
        FAIL_RENAMES.with(|c| c.set(failing));
        let e = publish(&base, "base", &tmp, &base.join("base")).unwrap_err();
        FAIL_RENAMES.with(|c| c.set(&[]));
        assert!(e.message.contains("failed (test)"), "{failing:?}: {e}");
        assert_eq!(read_meta(state.path(), &project, "base").unwrap().created_at, 1, "{failing:?}");
        assert_eq!(fs::read_to_string(base.join("base/data/db/PG_VERSION")).unwrap(), "old", "{failing:?}");
        assert!(staged(&base, "old").is_empty(), "{failing:?}: nothing is left set aside");
    }
    datadirs::NO_EXCHANGE.with(|c| c.set(false));
}

#[test]
fn a_failed_rename_of_recovery_keeps_the_generation_set_aside() {
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    for failing in [&["recover_stray"][..], &["recover_old"][..]] {
        let _ = fs::remove_dir_all(&base);
        snapshot_dir(&base.join(crashed(10)), "base", 3, "valid");
        write(&base.join("base/data/db/PG_VERSION"), "partial");
        FAIL_RENAMES.with(|c| c.set(failing));
        let e = recover_store(&base).unwrap_err();
        FAIL_RENAMES.with(|c| c.set(&[]));
        assert_eq!(e.code, "snapshot_failed", "{failing:?}: {e}");
        assert!(e.message.contains(&crashed(10)), "{failing:?}: says where it is kept: {e}");
        let old = staged(&base, "old");
        assert_eq!(old.len(), 1, "{failing:?}: the generation set aside is never removed");
        assert_eq!(fs::read_to_string(old[0].join("data/db/PG_VERSION")).unwrap(), "valid");
        assert_eq!(read_meta(state.path(), &project, "base").unwrap().created_at, 3, "{failing:?}");
        assert_eq!(recover_store(&base).unwrap().len(), 1, "{failing:?}");
        assert_eq!(fs::read_to_string(base.join("base/data/db/PG_VERSION")).unwrap(), "valid");
        assert_eq!(entries(&base), ["base"], "{failing:?}");
    }
}

#[test]
fn a_store_that_cannot_be_read_is_an_error_not_an_empty_store() {
    use std::os::unix::fs::PermissionsExt;
    let state = tempfile::tempdir().unwrap();
    let project = ProjectId::checkout(Path::new("/checkout"));
    let base = store(state.path(), &project);
    snapshot_dir(&base.join(crashed(10)), "base", 3, "valid");
    let old = base.join(crashed(10));
    fs::set_permissions(&old, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = fs::read_to_string(old.join(META)).is_err();
    let recovered = recover_store(&base);
    fs::set_permissions(&old, fs::Permissions::from_mode(0o755)).unwrap();
    if unreadable {
        assert!(recovered.is_err(), "{recovered:?}");
        assert_eq!(staged(&base, "old").len(), 1, "never removed on a read that failed");
    }
}

#[test]
fn names_are_plain_and_majors_are_the_leading_component() {
    for ok in ["base", "migrated.v2", "a_b-c"] {
        valid_name(ok).unwrap();
    }
    for bad in ["", ".hidden", "../x", "a/b", "-x", &"x".repeat(65)] {
        assert_eq!(valid_name(bad).unwrap_err().code, "usage", "{bad}");
    }
    assert_eq!(major("17.11"), "17");
    assert_eq!(major("8.2.1"), "8");
    assert_eq!(major("17"), "17");
}

#[test]
fn worktrees_of_one_repository_share_an_identity() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str], at: &Path| {
        let ok = crate::git::command()
            .arg("-C")
            .arg(at)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "init.defaultBranch=main"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"], &repo);
    git(&["commit", "-q", "--allow-empty", "-m", "x"], &repo);
    let wt = dir.path().join("wt");
    git(&["worktree", "add", "-q", wt.to_str().unwrap()], &repo);
    let (a, b) = (project_id(&repo.canonicalize().unwrap()), project_id(&wt.canonicalize().unwrap()));
    assert_eq!((a.kind, a.id.clone()), ("git", b.id.clone()));
    let sub = repo.join("svc");
    fs::create_dir(&sub).unwrap();
    assert_ne!(project_id(&sub.canonicalize().unwrap()).id, a.id, "another project in the same repository");
    let lone = dir.path().join("lone");
    fs::create_dir(&lone).unwrap();
    assert_eq!(project_id(&lone.canonicalize().unwrap()).kind, "checkout");
    for at in [&repo, &wt, &sub, &lone] {
        let at = at.canonicalize().unwrap();
        let (asked, read) = (project_id(&at), project_id_offline(&at));
        assert_eq!((asked.id, asked.kind, asked.subdir), (read.id, read.kind, read.subdir), "{at:?}");
    }
}

/// The kernel's answers, except that which mount an entry that is no directory is on cannot
/// be told.
struct Unanswerable;

impl datadirs::imp_boundary::Boundary for Unanswerable {
    fn mount(&self, dir: &std::os::fd::OwnedFd, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        datadirs::imp_boundary::Kernel.mount(dir, st)
    }
    fn entry_mount(&self, _: &std::os::fd::OwnedFd, _: &std::ffi::CStr, _: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }
}

/// The kernel's answers, until which mount the entry with the inode `at` is on cannot be told any
/// more after the `after`-th question about it.
struct AnsweredUntil {
    at: u64,
    after: usize,
    asked: std::cell::Cell<usize>,
}

impl datadirs::imp_boundary::Boundary for AnsweredUntil {
    fn mount(&self, dir: &std::os::fd::OwnedFd, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        datadirs::imp_boundary::Kernel.mount(dir, st)
    }
    fn entry_mount(&self, dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        #[allow(clippy::unnecessary_cast)]
        if st.st_ino as u64 == self.at {
            self.asked.set(self.asked.get() + 1);
            if self.asked.get() > self.after {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
        }
        datadirs::imp_boundary::Kernel.entry_mount(dir, name, st)
    }
}

/// `db`'s recorded data directory with a subdirectory, held as a save holds it.
fn held_data() -> (Restore, DataDir) {
    let r = Restore::new(&["db"], true);
    write(&r.target("db").join("sub/more"), "45");
    write(&r.target("db").join("postmaster.pid"), "1\n");
    let (_, _, data) = r.plan(&plain()).pop().unwrap();
    assert!(data.held.is_some());
    fs::create_dir_all(&r.ctx.state).unwrap();
    (r, data)
}

fn plain() -> SnapService {
    SnapService { preset: "postgres".into(), version: "17.1".into(), major: "17".into(), files: 1, bytes: 1, init: InitState::None, init_digest: None, init_resume: None, marker: None }
}

fn tree(data: &DataDir) -> Tree<'_> {
    Tree::Held(&data.location, data.held.as_ref().unwrap())
}

#[test]
fn a_save_refuses_a_mount_inside_the_data_directory_and_copies_nothing() {
    for (inside, bind) in [("sub", false), ("sub", true), ("file", false), ("file", true)] {
        let (r, data) = held_data();
        let dst = r.ctx.state.join("copy");
        let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&data.location.join(inside), bind, 0)]));
        let e = copy_one_mount(tree(&data), &dst).unwrap_err();
        assert_eq!(e.code, "snapshot_unsupported", "{e}");
        assert!(e.message.starts_with(&format!("{} is a mount point (", data.location.join(inside).display())), "{e}");
        assert!(e.message.contains(if bind { "of the same filesystem" } else { "device" }) && e.message.contains("on one filesystem"), "{e}");
        assert!(e.hint.as_deref().unwrap().contains("unmount"), "{e:?}");
        assert!(!dst.exists(), "{inside} bind {bind}: nothing was copied");
    }
}

#[test]
fn a_save_checks_every_service_before_copying_any() {
    let r = Restore::new(&["db", "cache"], true);
    let dirs: Vec<DataDir> = r.plan(&plain()).into_iter().map(|(_, _, d)| d).collect();
    sources_on_one_mount(&r.names, &dirs).unwrap();
    let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&r.target("cache").join("file"), false, 0)]));
    let e = sources_on_one_mount(&r.names, &dirs).unwrap_err();
    assert_eq!(e.code, "snapshot_unsupported", "{e}");
    assert!(e.message.starts_with(&format!("{} is a mount point", r.target("cache").join("file").display())), "{e}");
}

#[test]
fn a_mount_that_appears_while_a_save_copies_fails_it_and_the_copy_is_removed() {
    let (r, data) = held_data();
    let dst = r.ctx.state.join("copy");
    let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&data.location.join("sub"), false, 3)]));
    let e = copy_one_mount(tree(&data), &dst).unwrap_err();
    assert_eq!(e.code, "snapshot_unsupported", "{e}");
    assert!(e.message.contains("sub is a mount point"), "{e}");
    assert!(!dst.exists());
}

#[test]
fn a_data_directory_replaced_while_a_save_copies_it_fails_the_save() {
    let (r, data) = held_data();
    let dst = r.ctx.state.join("copy");
    let moved = r.ctx.state.join("moved");
    fs::rename(&data.location, &moved).unwrap();
    write(&data.location.join("file"), "intruder");
    let e = copy_one_mount(tree(&data), &dst).unwrap_err();
    assert_eq!(e.code, "snapshot_failed", "{e}");
    assert!(e.message.contains("was replaced while it was copied"), "{e}");
    assert!(!dst.exists());
}

#[test]
fn a_mount_check_that_cannot_finish_fails_the_copy_and_is_no_mount_refusal() {
    let (r, data) = held_data();
    let dst = r.ctx.state.join("copy");
    let _b = Boundary::set(Unanswerable);
    for tree in [tree(&data), Tree::Stored(&r.snapshot, "db")] {
        let e = copy_one_mount(tree, &dst).unwrap_err();
        assert_eq!(e.code, "io", "{e}");
        assert!(e.message.contains("checking") && !e.message.contains("is a mount point"), "{e}");
        assert!(!dst.exists());
    }
    let e = r.run().unwrap_err();
    assert_eq!((e.code, Restore::outcomes(&e)), ("snapshot_failed", pairs(&[("db", "unchanged")])), "{e}");
    assert_eq!(r.contents(), ["old-db"]);
}

#[test]
fn an_ordinary_data_directory_still_copies_without_its_run_files() {
    use std::os::unix::fs::PermissionsExt;
    let (r, data) = held_data();
    fs::set_permissions(&data.location, fs::Permissions::from_mode(0o700)).unwrap();
    let dst = r.ctx.state.join("copy");
    copy_one_mount(tree(&data), &dst).unwrap();
    assert_eq!(fs::read_to_string(dst.join("sub/more")).unwrap(), "45");
    assert!(!dst.join("postmaster.pid").exists());
    assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o700);
}

#[test]
fn a_restore_refuses_a_snapshot_holding_a_mount_with_every_service_unchanged() {
    for (mounted, bind) in [("data/cache/sub", false), ("data/cache/sub", true), ("data/cache", false), ("data/cache", true), ("data", false), ("data", true)] {
        let r = Restore::new(&["db", "cache"], true);
        write(&r.snapshot.join("data/cache/sub/more"), "45");
        std::os::unix::fs::symlink("/", r.snapshot.join("data/db/trap")).unwrap();
        let before = r.identities();
        let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&r.snapshot.join(mounted), bind, 0)]));
        let e = r.run().unwrap_err();
        assert_eq!(e.code, "snapshot_unsupported", "{mounted}: {e}");
        assert!(e.message.contains(&format!("{} is a mount point", r.snapshot.join(mounted).display())), "{e}");
        assert!(!e.message.contains("not a regular file"), "{e}");
        assert!(e.message.contains("every service's data is as it was"), "{e}");
        assert_eq!(Restore::outcomes(&e), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
        assert_eq!(r.contents(), ["old-db", "old-cache"]);
        assert_eq!(r.identities(), before);
        assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
    }
}

#[test]
fn a_mount_found_while_a_restore_copies_discards_every_copy_and_keeps_its_code() {
    let r = Restore::new(&["db", "cache"], true);
    write(&r.snapshot.join("data/cache/sub/more"), "45");
    let before = r.identities();
    let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&r.snapshot.join("data/cache/sub"), false, 3)]));
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "snapshot_unsupported", "{e}");
    assert!(e.message.contains("sub is a mount point"), "{e}");
    assert_eq!(Restore::outcomes(&e), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
    assert_eq!(r.contents(), ["old-db", "old-cache"]);
    assert_eq!(r.identities(), before);
    assert!(r.leftovers().is_empty() && r.journal().is_none(), "db's copy is discarded: {:?}", r.leftovers());
}

#[test]
fn a_restore_into_a_data_directory_holding_a_mount_is_refused_before_anything_is_copied() {
    for (inside, bind) in [("sub", false), ("sub", true), ("", false), ("", true)] {
        let r = Restore::new(&["db", "cache"], true);
        write(&r.target("cache").join("sub/more"), "45");
        std::os::unix::fs::symlink("/", r.snapshot.join("data/db/trap")).unwrap();
        let before = r.identities();
        let mounted = if inside.is_empty() { r.target("cache") } else { r.target("cache").join(inside) };
        let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&mounted, bind, 0)]));
        let e = r.run().unwrap_err();
        assert_eq!(e.code, "snapshot_unsupported", "{e}");
        if inside.is_empty() {
            assert!(e.message.starts_with(&format!("cache's data directory {} is a mount point (", r.target("cache").display())), "{e}");
        } else {
            assert!(e.message.starts_with(&format!("{} inside cache's data directory is a mount point (", mounted.display())), "{e}");
            assert!(e.message.contains("never replaces a data directory that holds a mount"), "{e}");
        }
        assert_eq!(e.hint.as_deref(), Some("unmount it before restoring"));
        assert!(!e.message.contains("not a regular file"), "{e}");
        assert_eq!(Restore::outcomes(&e), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
        assert_eq!(r.contents(), ["old-db", "old-cache"]);
        assert_eq!(r.identities(), before);
        assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
    }
}

#[test]
fn a_mount_put_in_a_data_directory_while_a_restore_copies_refuses_it_before_the_journal() {
    let r = Restore::new(&["db", "cache"], true);
    write(&r.target("cache").join("sub/more"), "45");
    let before = r.identities();
    let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&r.target("cache").join("sub"), true, 3)]));
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "snapshot_unsupported", "{e}");
    assert!(e.message.contains("inside cache's data directory is a mount point"), "{e}");
    assert_eq!(Restore::outcomes(&e), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
    assert_eq!(r.contents(), ["old-db", "old-cache"]);
    assert_eq!(r.identities(), before);
    assert!(r.leftovers().is_empty() && r.journal().is_none(), "both copies are discarded: {:?}", r.leftovers());
}

/// The kernel's answers, each with a mount id, except that the directory with the inode
/// `at`, as named in its parent (not as held open), is on another mount (a bind mount of
/// itself) from the `after`-th question on.
struct NamedBind {
    at: u64,
    after: usize,
    asked: std::cell::Cell<usize>,
}

impl datadirs::imp_boundary::Boundary for NamedBind {
    fn mount(&self, dir: &std::os::fd::OwnedFd, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        let real = datadirs::imp_boundary::Kernel.mount(dir, st)?;
        Ok(datadirs::imp_boundary::Mount { id: real.id.or(Some(0)), ..real })
    }
    fn entry_mount(&self, dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        let real = datadirs::imp_boundary::Kernel.entry_mount(dir, name, st)?;
        let real = datadirs::imp_boundary::Mount { id: real.id.or(Some(0)), ..real };
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        if st.st_ino as u64 == self.at {
            self.asked.set(self.asked.get() + 1);
            if self.asked.get() > self.after {
                return Ok(datadirs::imp_boundary::Mount { id: real.id.map(|i| i + 1000), ..real });
            }
        }
        Ok(real)
    }
}

#[test]
fn a_data_directory_bound_on_itself_while_a_restore_copies_is_refused_before_the_journal() {
    use std::os::unix::fs::MetadataExt;
    let r = Restore::new(&["db", "cache"], true);
    let before = r.identities();
    let at = fs::metadata(r.target("cache")).unwrap().ino();
    let _b = Boundary::set(NamedBind { at, after: 1, asked: Default::default() });
    let e = r.run().unwrap_err();
    assert_eq!(e.code, "snapshot_unsupported", "{e}");
    assert!(e.message.starts_with(&format!("cache's data directory {} is a mount point (", r.target("cache").display())), "{e}");
    assert_eq!(Restore::outcomes(&e), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
    assert_eq!(r.contents(), ["old-db", "old-cache"]);
    assert_eq!(r.identities(), before, "db is untouched too");
    assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
}

/// The kernel's answers, each with a mount id, except that the `after`-th question about the
/// file with the inode `trigger` first creates the directory `appear`; that directory is
/// then on another mount as named in its parent when `mounted`.
struct Appears {
    trigger: u64,
    after: usize,
    appear: PathBuf,
    mounted: bool,
    asked: std::cell::Cell<usize>,
    made: std::cell::Cell<Option<u64>>,
}

impl datadirs::imp_boundary::Boundary for Appears {
    fn mount(&self, dir: &std::os::fd::OwnedFd, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        let real = datadirs::imp_boundary::Kernel.mount(dir, st)?;
        Ok(datadirs::imp_boundary::Mount { id: real.id.or(Some(0)), ..real })
    }
    fn entry_mount(&self, dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        use std::os::unix::fs::MetadataExt;
        let real = datadirs::imp_boundary::Kernel.entry_mount(dir, name, st)?;
        let real = datadirs::imp_boundary::Mount { id: real.id.or(Some(0)), ..real };
        #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
        let ino = st.st_ino as u64;
        if ino == self.trigger {
            self.asked.set(self.asked.get() + 1);
            if self.asked.get() == self.after {
                fs::create_dir(&self.appear).unwrap();
                self.made.set(Some(fs::metadata(&self.appear).unwrap().ino()));
            }
        }
        if self.mounted && self.made.get() == Some(ino) {
            return Ok(datadirs::imp_boundary::Mount { id: real.id.map(|i| i + 1000), ..real });
        }
        Ok(real)
    }
}

#[test]
fn a_data_directory_that_appears_while_a_restore_copies_is_refused_before_the_journal() {
    use std::os::unix::fs::MetadataExt;
    for mounted in [true, false] {
        let r = Restore::new(&["db", "cache"], false);
        assert!(!r.target("cache").exists());
        let trigger = fs::metadata(r.snapshot.join("data/cache/file")).unwrap().ino();
        let appears = Appears { trigger, after: 2, appear: r.target("cache"), mounted, asked: Default::default(), made: Default::default() };
        let _b = Boundary::set(appears);
        let e = r.run().unwrap_err();
        assert!(r.target("cache").exists(), "it appeared during the restore");
        if mounted {
            assert_eq!(e.code, "snapshot_unsupported", "{e}");
            assert!(e.message.contains("is a mount point") && e.message.contains("put there since it was checked"), "{e}");
        } else {
            assert_eq!(e.code, "snapshot_failed", "{e}");
            assert!(e.message.contains(&format!("something was put at {} since it was checked; nothing was replaced", r.target("cache").display())), "{e}");
        }
        assert_eq!(Restore::outcomes(&e), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
        assert!(!r.target("db").exists() && fs::read_dir(r.target("cache")).unwrap().next().is_none(), "nothing was put in place");
        assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
    }
}

#[test]
fn a_copy_that_fails_on_a_mount_is_refused_as_one_and_otherwise_keeps_its_error() {
    use crate::cow::Step;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("SKIPPED: root reads a file of mode 000, so the copy cannot be made to fail");
        return;
    }
    for case in ["mounted", "none", "unanswerable"] {
        let (r, data) = held_data();
        let locked = data.location.join("locked");
        write(&locked, "x");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let dst = r.ctx.state.join("copy");
        let sub = data.location.join("sub");
        let _denied = crate::cow::deny(&[Step::TreeClone]);
        let _b = match case {
            "mounted" => Boundary::set(datadirs::tests::Mounted::new(&[(&sub, false, 3)])),
            "none" => Boundary::set(datadirs::tests::Mounted::new(&[])),
            _ => Boundary::set(AnsweredUntil { at: fs::metadata(&sub).unwrap().ino(), after: 2, asked: Default::default() }),
        };
        let e = copy_one_mount(tree(&data), &dst).unwrap_err();
        assert!(!dst.exists(), "{case}: the partial copy is removed");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
        if case == "mounted" {
            assert_eq!(e.code, "snapshot_unsupported", "{e}");
            assert!(e.message.contains("sub is a mount point"), "{e}");
        } else {
            assert_eq!(e.code, "io", "{case}: the copy's own error: {e}");
            assert!(e.message.contains("locked") && !e.message.contains("mount point") && !e.message.contains("checking"), "{e}");
        }
    }
}

#[test]
fn a_snapshot_saved_by_0_1_27_still_restores() {
    let r = Restore::new(&["db"], true);
    let project = project_id(&r.ctx.root);
    let at = store(&r.ctx.state, &project).join("base");
    write(&at.join("data/db/PG_VERSION"), "17\n");
    write(&at.join("data/db/base/1/1259"), "rows");
    let meta = json!({
        "name": "base", "format": 1, "project": project.id, "created_at": 1, "source": r.ctx.root,
        "services": { "db": { "preset": "postgres", "version": "17.1", "major": "17", "files": 2, "bytes": 7, "init": "done", "init_digest": "d1" } }
    });
    write(&at.join(META), &meta.to_string());
    let generation = preflight(&r.ctx.state, &project, "base").unwrap();
    assert!(generation.meta.manifest_digest.is_none());
    let snap = generation.meta.services["db"].clone();
    let restored = restore_services(&r.ctx, "base", &generation.dir, None, &r.plan(&snap), &mut Vec::new()).unwrap();
    assert_eq!(restored.len(), 1, "{restored:?}");
    assert_eq!(fs::read_to_string(r.target("db").join("base/1/1259")).unwrap(), "rows");
    assert!(r.leftovers().is_empty() && r.journal().is_none());
}

#[test]
fn a_redis_snapshot_restores_only_where_the_server_that_wrote_it_runs() {
    let redis = |version: &str, marker: Option<&str>| SnapService {
        preset: "redis".into(),
        version: version.into(),
        major: major(version),
        marker: marker.map(String::from),
        ..plain()
    };
    for snap in [redis("8.2.1", None), redis("8.2.1", Some("redis:8")), redis("7.4.2", Some("redis:7"))] {
        let err = same_redis_server("s", "cache", &snap, Some("valkey"), "8.1.12").unwrap_err();
        assert_eq!(err.code, "snapshot_incompatible", "{snap:?}");
        assert!(err.message.contains(&format!("written by Redis {}", snap.version)) && err.message.contains("runs Valkey 8.1.12"), "{}", err.message);
    }
    let valkey = redis("8.1.12", Some("redis:valkey-8"));
    same_redis_server("s", "cache", &valkey, Some("valkey"), "8.1.12").unwrap();
    let err = same_redis_server("s", "cache", &valkey, Some("redis"), "8.2.1").unwrap_err();
    assert!(err.message.contains("written by Valkey 8.1.12") && err.message.contains("runs Redis 8.2.1"), "{}", err.message);
    same_redis_server("s", "cache", &redis("8.2.1", Some("redis:8")), Some("redis"), "8.2.1").unwrap();
    same_redis_server("s", "cache", &redis("8.2.1", None), None, "8.2.1").unwrap();
    same_redis_server("s", "db", &plain(), Some("postgres"), "17.1").unwrap();
    let json = serde_json::to_value(&valkey).unwrap();
    assert_eq!(json["marker"], "redis:valkey-8");
    assert!(serde_json::to_value(plain()).unwrap().get("marker").is_none(), "no field when there is no marker");
    assert_eq!(serde_json::from_value::<SnapService>(json).unwrap().marker.as_deref(), Some("redis:valkey-8"));
}

#[test]
fn a_valkey_marker_counts_only_as_startup_writes_it() {
    let redis = |marker: &str| SnapService { preset: "redis".into(), version: "8.1.12".into(), major: "8".into(), marker: Some(marker.into()), ..plain() };
    for bad in ["redis:valkey-", "redis:valkey-x", "redis:valkey-8.1", "redis:valkey-9"] {
        for (tool, version) in [(Some("valkey"), "8.1.12"), (Some("redis"), "8.2.1"), (None, "8.2.1")] {
            let err = same_redis_server("s", "cache", &redis(bad), tool, version).unwrap_err();
            assert_eq!(err.code, "snapshot_incompatible", "{bad} {tool:?}");
            assert!(err.message.contains(bad), "{bad}: {}", err.message);
        }
    }
    same_redis_server("s", "cache", &redis("redis:valkey-8"), Some("valkey"), "8.1.12").unwrap();
}

#[test]
fn a_saved_marker_that_cannot_be_read_fails_the_save() {
    let tmp = tempfile::tempdir().unwrap();
    let copy = tmp.path().join("cache");
    fs::create_dir(&copy).unwrap();
    assert_eq!(saved_marker("cache", &copy).unwrap(), None, "no marker: none recorded");
    fs::write(copy.join(crate::supervisor::VERSION_FILE), "redis:8").unwrap();
    assert_eq!(saved_marker("cache", &copy).unwrap().as_deref(), Some("redis:8"));
    fs::write(copy.join(crate::supervisor::STACK_VERSION_FILE), "redis:valkey-8").unwrap();
    let err = saved_marker("cache", &copy).unwrap_err();
    assert_eq!(err.code, "snapshot_failed", "{err:?}");
    assert!(err.message.contains("'cache'") && err.message.contains("conflicting version markers"), "{}", err.message);
    fs::remove_file(copy.join(crate::supervisor::STACK_VERSION_FILE)).unwrap();
    fs::create_dir(copy.join(crate::supervisor::STACK_VERSION_FILE)).unwrap();
    assert_eq!(saved_marker("cache", &copy).unwrap_err().code, "snapshot_failed");
}

/// Index the synthetic stored trees exactly as save does and read the published metadata.
fn indexed(r: &Restore) -> Generation {
    let (digest, tallies) = manifest::save(&r.snapshot, &r.names).unwrap();
    let services = tallies.into_iter().map(|(name, t)| (name, SnapService { files: t.files, bytes: t.bytes, ..plain() })).collect();
    let meta = Meta {
        name: "base".into(), format: 1, project: "p".into(), created_at: 1, source: r.ctx.root.clone(),
        services, manifest_digest: Some(digest), prepared_key: None,
    };
    write_json(&r.snapshot.join(META), &meta).unwrap();
    let (meta, held) = meta_at(&r.snapshot, "base").unwrap().unwrap();
    Generation::new((r.snapshot.clone(), meta, held)).unwrap()
}

fn invalid_index(generation: &Generation, reason: &str) -> StackError {
    let error = manifest::verify(generation).unwrap_err();
    assert_eq!(error.code, "snapshot_invalid", "{error}");
    assert!(error.message.contains(reason), "expected {reason:?} in {error}");
    error
}

#[test]
fn a_manifest_uses_stored_metadata_in_raw_path_order_without_reading_files() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let r = Restore::new(&["db"], false);
    let data = r.snapshot.join("data/db");
    write(&data.join("dir/file"), "secret");
    write(&data.join("dir-more"), "a");
    fs::create_dir(data.join("empty")).unwrap();
    fs::set_permissions(data.join("empty"), fs::Permissions::from_mode(0o1750)).unwrap();
    let file = data.join("file");
    fs::File::open(&file).unwrap().set_modified(std::time::UNIX_EPOCH - std::time::Duration::new(3, 123_456_789)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let st = fs::metadata(&file).unwrap();
    let generation = indexed(&r);
    manifest::verify(&generation).unwrap();

    let bytes = fs::read(r.snapshot.join("manifest.json")).unwrap();
    assert!(!bytes.contains(&b'\n'));
    assert_eq!(generation.meta.manifest_digest, Some(format!("sha256:{}", sha256_hex(&bytes))));
    assert_eq!(generation.meta.format, 1);
    let service = &generation.meta.services["db"];
    assert_eq!((service.files, service.bytes), (3, 13));
    let manifest: Value = serde_json::from_slice(&bytes).unwrap();
    let entries = manifest["services"]["db"].as_array().unwrap();
    let paths: Vec<_> = entries.iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert_eq!(paths, [".", "dir", "dir-more", "dir/file", "empty", "file"]);
    assert!(entries.iter().all(|e| e.get("sha256").is_none()), "{entries:?}");
    assert_eq!(entries[0]["kind"], "directory");
    assert_eq!(entries[4]["mode"], 0o1750);
    assert_eq!(entries[4]["size"], fs::metadata(data.join("empty")).unwrap().len());
    assert_eq!(entries[5], json!({
        "path": "file", "kind": "file", "size": 6, "mode": 0,
        "mtime": st.mtime(), "mtime_nsec": st.mtime_nsec(),
    }));
    assert!(st.mtime() < 0 && st.mtime_nsec() > 0);
}

#[test]
fn a_same_size_edit_is_detected_to_the_nanosecond_but_contents_are_not_hashed() {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, UNIX_EPOCH};
    let r = Restore::new(&["db"], false);
    let path = r.snapshot.join("data/db/file");
    let file = fs::File::open(&path).unwrap();
    let then = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_780);
    file.set_modified(then).unwrap();
    let generation = indexed(&r);
    fs::write(&path, "edited").unwrap();
    file.set_modified(then + Duration::from_nanos(1)).unwrap();
    assert_eq!(file.metadata().unwrap().mtime_nsec(), 123_456_781);
    invalid_index(&generation, "file mtime changed");
    file.set_modified(then).unwrap();
    manifest::verify(&generation).unwrap();
}

#[test]
fn a_stored_tree_must_match_its_index_including_types_modes_and_empty_directories() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let check = |reason: &str, edit: fn(&Path, &Path)| {
        let r = Restore::new(&["db"], false);
        let data = r.snapshot.join("data/db");
        let file = data.join("file");
        fs::create_dir(data.join("empty")).unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
        let generation = indexed(&r);
        edit(&data, &file);
        invalid_index(&generation, reason);
    };
    check("file size changed", |_, file| fs::write(file, "different").unwrap());
    check("file missing", |_, file| fs::remove_file(file).unwrap());
    check("added extra", |data, _| fs::write(data.join("added"), "x").unwrap());
    check("file mode changed", |_, file| fs::set_permissions(file, fs::Permissions::from_mode(0o711)).unwrap());
    check("file kind changed", |_, file| {
        fs::remove_file(file).unwrap();
        fs::create_dir(file).unwrap();
    });
    check("file is not a regular", |data, file| {
        fs::remove_file(file).unwrap();
        symlink(data, file).unwrap();
    });
    check("empty missing", |data, _| fs::remove_dir(data.join("empty")).unwrap());
    check(". mode changed", |data, _| fs::set_permissions(data, fs::Permissions::from_mode(0o750)).unwrap());
    check("unexpected service", |data, _| fs::create_dir(data.with_file_name("unlisted")).unwrap());
}

#[test]
fn the_exact_manifest_bytes_are_required_from_a_regular_file_in_the_generation() {
    let r = Restore::new(&["db"], false);
    let mut generation = indexed(&r);
    let mut corrupt = serde_json::to_value(&generation.meta).unwrap();
    corrupt["manifest_digest"] = Value::Null;
    assert!(serde_json::from_value::<Meta>(corrupt).is_err(), "a null digest would bypass verification");
    let path = r.snapshot.join("manifest.json");
    let aside = r.snapshot.join("original");
    let mut bytes = fs::read(&path).unwrap();
    fs::rename(&path, &aside).unwrap();
    invalid_index(&generation, "manifest.json");
    std::os::unix::fs::symlink(&aside, &path).unwrap();
    invalid_index(&generation, "regular file");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    invalid_index(&generation, "regular file");
    fs::remove_dir(&path).unwrap();

    bytes.push(b'\n');
    fs::write(&path, &bytes).unwrap();
    invalid_index(&generation, "digest");
    for (text, reason) in [("{", "invalid manifest.json"), (r#"{"services":{}}"#, "different services"), (r#"{"services":{"db":[],"cache":[]}}"#, "different services")] {
        fs::write(&path, text).unwrap();
        generation.meta.manifest_digest = Some(format!("sha256:{}", sha256_hex(text.as_bytes())));
        invalid_index(&generation, reason);
    }
}

#[test]
fn verification_reads_manifest_and_data_from_the_held_generation() {
    let r = Restore::new(&["db"], false);
    let chosen = indexed(&r);
    let aside = r.snapshot.with_file_name("aside");
    fs::rename(&r.snapshot, &aside).unwrap();
    write(&r.snapshot.join("data/db/file"), "replacement");
    let replacement = indexed(&r);
    assert_eq!(check_same(&chosen, &replacement, &r.names).unwrap_err().code, "snapshot_failed");
    manifest::verify(&chosen).unwrap();
    fs::write(aside.join("data/db/file"), "changed").unwrap();
    invalid_index(&chosen, "file size changed");
    manifest::verify(&replacement).unwrap();
}

#[test]
fn a_manifest_never_crosses_a_mount_even_at_data_or_a_single_file() {
    let r = Restore::new(&["db"], false);
    write(&r.snapshot.join("data/db/nested/child"), "rows");
    let generation = indexed(&r);
    for mounted in ["data", "data/db", "data/db/nested", "data/db/nested/child"] {
        let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&r.snapshot.join(mounted), true, 0)]));
        let error = manifest::verify(&generation).unwrap_err();
        assert_eq!(error.code, "snapshot_unsupported", "{mounted}: {error}");
        assert!(error.message.contains(&format!("{mounted} is a mount point")), "{error}");
        let error = manifest::save(&r.snapshot, &r.names).unwrap_err();
        assert_eq!(error.code, "snapshot_unsupported", "{mounted}: {error}");
    }
    for after in [0, 1] {
        let _b = Boundary::set(datadirs::tests::Mounted::new(&[(&r.snapshot.join("manifest.json"), true, after)]));
        invalid_index(&generation, "manifest.json");
    }
    manifest::verify(&generation).unwrap();
}

#[test]
fn manifest_errors_bound_the_number_and_length_of_escaped_paths() {
    let r = Restore::new(&["db"], false);
    let data = r.snapshot.join("data/db");
    let paths: Vec<_> = (0..100).map(|i| data.join(format!("bad\n\x1b{}-{i:03}", "x".repeat(210)))).collect();
    for path in &paths {
        fs::write(path, "before").unwrap();
    }
    let generation = indexed(&r);
    for path in &paths {
        fs::write(path, "after").unwrap();
    }
    let error = invalid_index(&generation, "97 more");
    assert!(error.message.contains("bad\\n\\u{1b}"), "{error}");
    assert!(!error.message.chars().any(char::is_control) && error.message.len() < 800, "{error}");
    assert_eq!(error.message.matches("size changed").count(), 3);
}

fn packed_generation(r: &Restore) -> Generation {
    let mut saved = indexed(r);
    packed::seal(&r.snapshot, &mut saved.meta).unwrap();
    assert_eq!(saved.meta.format, 2);
    assert!(!r.snapshot.join("data").exists());
    write_json(&r.snapshot.join(META), &saved.meta).unwrap();
    let (meta, held) = meta_at(&r.snapshot, "base").unwrap().unwrap();
    Generation::new((r.snapshot.clone(), meta, held)).unwrap()
}

#[test]
fn packed_restores_multiple_services_with_sparse_files_modes_and_raw_names() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
    let r = Restore::new(&["db", "redis"], true);
    #[cfg(target_os = "macos")]
    let raw = std::ffi::OsStr::from_bytes(b"raw");
    #[cfg(not(target_os = "macos"))]
    let raw = std::ffi::OsStr::from_bytes(b"raw\xff");
    let src = r.snapshot.join("data/db");
    fs::create_dir_all(src.join("base/empty")).unwrap();
    fs::set_permissions(src.join("base/empty"), fs::Permissions::from_mode(0o1750)).unwrap();
    fs::write(src.join("base").join(raw), []).unwrap();
    let file = fs::File::create(src.join("base/sparse")).unwrap();
    file.write_all_at(b"after hole", 8 << 20).unwrap();
    file.set_len(16 << 20).unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o640)).unwrap();
    let g = packed_generation(&r);
    assert!(g.dir.join("image").metadata().unwrap().len() < 32 << 10);
    let image = g.verify().unwrap().unwrap();
    let applied = restore_services(&r.ctx, "base", &g.dir, Some(&image), &r.plan(&plain()), &mut vec![]).unwrap();
    assert_eq!(applied.len(), 2);
    assert_eq!(r.contents(), ["new-db", "new-redis"]);
    let dst = r.target("db").join("base");
    assert!(dst.join("empty").is_dir() && dst.join(raw).is_file());
    assert_eq!(dst.join("empty").metadata().unwrap().mode() & 0o7777, 0o1750);
    let copied = fs::File::open(dst.join("sparse")).unwrap();
    let meta = copied.metadata().unwrap();
    assert_eq!(meta.len(), 16 << 20);
    assert_eq!(meta.mode() & 0o7777, 0o640);
    let mut data = [0u8; 12];
    copied.read_exact_at(&mut data, (8 << 20) - 1).unwrap();
    assert_eq!(&data, b"\0after hole\0");
    fs::write(r.target("db").join("file"), "local").unwrap();
    let again = r.snapshot.join("again");
    fs::create_dir(&again).unwrap();
    image.restore("db", &again, dir_at(&again).unwrap()).unwrap();
    assert_eq!(fs::read_to_string(r.snapshot.join("again/file")).unwrap(), "new-db");
}

#[test]
fn packed_refuses_replacement_links_and_equal_length_edits_before_swapping_data() {
    use std::os::unix::fs::PermissionsExt;
    for operation in ["hardlink", "symlink", "rewrite", "replace", "index", "truncate"] {
        let r = Restore::new(&["db", "redis"], true);
        let g = packed_generation(&r);
        let image = g.verify().unwrap().unwrap();
        let source = g.dir.join("image");
        let other = g.dir.join("second");
        let bytes = fs::read(&source).unwrap();
        match operation {
            "hardlink" => fs::hard_link(&source, other).unwrap(),
            "index" => fs::write(g.dir.join("manifest.json"), b"{}").unwrap(),
            "rewrite" | "truncate" => {
                fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
                let size = if operation == "truncate" { 0 } else { bytes.len() };
                fs::write(&source, vec![0x61; size]).unwrap();
                fs::set_permissions(&source, fs::Permissions::from_mode(0o400)).unwrap();
            }
            _ => {
                fs::rename(&source, &other).unwrap();
                if operation == "replace" {
                    fs::copy(other, source).unwrap();
                } else {
                    std::os::unix::fs::symlink(other, source).unwrap();
                }
            }
        }
        assert!(matches!(g.verify(), Err(e) if e.code == "snapshot_invalid"), "{operation}");
        if operation != "index" {
            let err = restore_services(&r.ctx, "base", &g.dir, Some(&image), &r.plan(&plain()), &mut vec![]).unwrap_err();
            assert_eq!(err.code, "snapshot_invalid", "{operation}");
        }
        assert_eq!(r.contents(), ["old-db", "old-redis"]);
    }
}

#[test]
fn packed_validates_names_and_offsets_even_with_a_matching_index_digest() {
    let r = Restore::new(&["db"], false);
    let mut g = packed_generation(&r);
    let path = g.dir.join("manifest.json");
    let original: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for (field, value) in [("name", json!("../other")), ("name", json!(".")), ("name", json!("a/b")),
        ("name", json!("postmaster.pid")), ("name", json!("\0")), ("depth", json!(2)),
        ("ranges", json!([[0, u64::MAX]])), ("mode", json!(0o4755)), ("size", json!(0))] {
        let mut bad = original.clone();
        bad["services"]["db"]["entries"][0][field] = value;
        let bytes = serde_json::to_vec(&bad).unwrap();
        fs::write(&path, &bytes).unwrap();
        g.meta.manifest_digest = Some(format!("sha256:{}", sha256_hex(&bytes)));
        assert!(matches!(g.verify(), Err(e) if e.code == "snapshot_invalid"), "{field}");
    }
}

/// Swap a name at an exact point during the real mount checks.
struct ReplaceOnLookup {
    name: &'static std::ffi::CStr,
    skip: std::cell::Cell<usize>,
    replace: std::cell::RefCell<Option<Box<dyn FnOnce()>>>,
}

impl datadirs::imp_boundary::Boundary for ReplaceOnLookup {
    fn mount(&self, dir: &std::os::fd::OwnedFd, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        datadirs::imp_boundary::Kernel.mount(dir, st)
    }

    fn entry_mount(&self, dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        let real = datadirs::imp_boundary::Kernel.entry_mount(dir, name, st)?;
        if name == self.name {
            if self.skip.get() > 0 {
                self.skip.set(self.skip.get() - 1);
            } else if let Some(replace) = self.replace.take() {
                replace();
            }
        }
        Ok(real)
    }
}

#[test]
fn packed_save_refuses_an_image_replaced_while_sealing() {
    let r = Restore::new(&["db"], true);
    let mut saved = indexed(&r);
    let image = r.snapshot.join("image");
    let _boundary = Boundary::set(ReplaceOnLookup { name: c"db", skip: 0.into(), replace: std::cell::RefCell::new(Some(Box::new(move || {
        fs::rename(&image, image.with_extension("aside")).unwrap();
        fs::write(&image, "substitution").unwrap();
    }))) });
    let err = packed::seal(&r.snapshot, &mut saved.meta).unwrap_err();
    assert_eq!(err.code, "snapshot_invalid");
    assert!(r.snapshot.join("image.aside").exists());
}

#[test]
fn packed_restore_never_installs_or_deletes_a_substituted_copy() {
    for skip in [1, 2] {
        let r = Restore::new(&["db", "cache"], true);
        let g = packed_generation(&r);
        let image = g.verify().unwrap().unwrap();
        let data = r.ctx.data.clone();
        let _boundary = Boundary::set(ReplaceOnLookup { name: c"image", skip: skip.into(), replace: std::cell::RefCell::new(Some(Box::new(move || {
            let fresh = fs::read_dir(&data).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with(".db.stack-restore-")).unwrap().path();
            fs::rename(&fresh, data.join("aside")).unwrap();
            write(&fresh.join("file"), "substitution");
        }))) });
        let err = restore_services(&r.ctx, "base", &g.dir, Some(&image), &r.plan(&plain()), &mut vec![]).unwrap_err();
        assert_eq!(err.code, "snapshot_failed");
        assert_eq!(r.contents(), ["old-db", "old-cache"]);
        assert!(!journal_path(&r.ctx.state, &r.ctx.root).exists());
        let fresh = fs::read_dir(&r.ctx.data).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with(".db.stack-restore-")).unwrap().path();
        assert_eq!(fs::read_to_string(fresh.join("file")).unwrap(), "substitution");
    }
}

/// The kernel's answers, until something is asked once a copy named `.db.stack-restore-` holds data.
struct DiesCopying(PathBuf);

impl datadirs::imp_boundary::Boundary for DiesCopying {
    fn mount(&self, dir: &std::os::fd::OwnedFd, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        datadirs::imp_boundary::Kernel.mount(dir, st)
    }
    fn entry_mount(&self, dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr, st: &rustix::fs::Stat) -> std::io::Result<datadirs::imp_boundary::Mount> {
        let copying = fs::read_dir(&self.0).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(".db.stack-restore-") && fs::read_dir(e.path()).unwrap().next().is_some());
        assert!(!copying, "killed while copying (test)");
        datadirs::imp_boundary::Kernel.entry_mount(dir, name, st)
    }
}

/// The journal `r`'s restore leaves when it is killed while it fills its first copy.
fn killed_copying(r: &Restore) -> Journal {
    let _boundary = Boundary::set(DiesCopying(r.ctx.data.clone()));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.run())).unwrap_err();
    let journal = r.journal().unwrap();
    assert!(journal.swaps.iter().all(|s| dir_at(&s.fresh) == Some(s.new)), "every copy is journaled before it is filled");
    assert!(journal.swaps[0].fresh.join("file").exists() && !journal.swaps[1].fresh.join("file").exists());
    journal
}

#[test]
fn a_restore_killed_while_copying_is_journaled_and_its_copies_are_removed() {
    for existing in [true, false] {
        let r = Restore::new(&["db", "cache"], existing);
        fs::create_dir_all(&r.ctx.data).unwrap();
        let before = (r.contents(), r.identities());
        let journal = killed_copying(&r);
        assert_eq!(refuse_pending(&r.ctx.state, &r.ctx.root, "restart").unwrap_err().code, "restore_incomplete");
        fs::remove_dir(&journal.swaps[1].fresh).unwrap();
        let recovered = recover_restore(&r.ctx.state, &r.ctx.root, &r.names).unwrap().unwrap();
        assert_eq!(recovered["interrupted_restore"], "rolled_back", "{recovered}");
        assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
        assert_eq!((r.contents(), r.identities()), before);
        r.run().unwrap();
        assert_eq!(r.contents(), ["new-db", "new-cache"]);
    }
    let r = Restore::new(&["db", "cache"], true);
    inject(None, None, Some(1), false);
    r.run().unwrap_err();
    inject(None, None, None, false);
    assert!(discard_copies(&r.ctx.state, &r.ctx.root).unwrap().is_none(), "a restore that began to swap has more than copies");
    assert!(r.journal().is_some() && r.contents() == ["new-db", "old-cache"]);
}

#[test]
fn recovery_never_removes_what_is_not_the_copy_it_journaled() {
    let r = Restore::new(&["db", "cache"], true);
    let fresh = killed_copying(&r).swaps[0].fresh.clone();
    fs::rename(&fresh, r.ctx.data.join("partial")).unwrap();
    write(&fresh.join("only-good-copy"), "irreplaceable");
    let recovered = recover_before_start(&r.ctx, &[]).unwrap().unwrap();
    assert_eq!(recovered["services"][0]["left_in_place"], json!(fresh), "{recovered}");
    assert!(recovered["services"][1].get("left_in_place").is_none(), "{recovered}");
    assert!(fresh.join("only-good-copy").exists() && r.journal().is_none());
    assert_eq!(r.contents(), ["old-db", "old-cache"]);

    let r = Restore::new(&["db", "cache"], true);
    let fresh = killed_copying(&r).swaps[1].fresh.clone();
    fs::remove_dir(&fresh).unwrap();
    fs::rename(r.target("cache"), &fresh).unwrap();
    assert!(discard_copies(&r.ctx.state, &r.ctx.root).unwrap().is_none());
    let refused = recover_before_start(&r.ctx, &[]).unwrap_err();
    assert_eq!(Restore::outcomes(&refused), pairs(&[("db", "unchanged"), ("cache", "manual_recovery")]));
    assert_eq!(fs::read_to_string(fresh.join("file")).unwrap(), "old-cache");
    assert!(r.journal().is_some());
}

#[test]
fn a_journal_from_before_the_swaps_puts_the_old_data_back() {
    both_ways(|_| {
        let r = Restore::new(&["db", "cache"], true);
        let before = r.identities();
        let path = journal_path(&r.ctx.state, &r.ctx.root);
        let mut backup = Vec::new();
        inject(None, None, Some(1), false);
        let interrupted = restore_checked(&r.ctx, "base", None, &r.snapshot, None, &r.plan(&plain()), &mut Vec::new(), false, || {
            backup = fs::read(&path).unwrap();
            Ok(())
        });
        inject(None, None, None, false);
        interrupted.unwrap_err();
        assert_eq!(r.contents(), ["new-db", "old-cache"]);
        fs::write(&path, &backup).unwrap();
        recover_before_start(&r.ctx, &[]).unwrap().unwrap();
        assert_eq!((r.contents(), r.identities()), (vec!["old-db".to_string(), "old-cache".into()], before));
        assert!(r.leftovers().is_empty(), "{:?}", r.leftovers());
    });
}

#[test]
fn a_copy_or_journal_that_cannot_be_removed_is_named_and_retried_with_no_data_to_move() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let only_removal_failed = |e: &StackError, at: &Path| {
        assert_eq!(e.code, "restore_incomplete", "{e}");
        assert!(e.message.contains("every service's data is as it was") && e.message.contains(at.to_str().unwrap()), "{e}");
        let hint = e.hint.as_deref().unwrap();
        assert!(hint.contains("permissions") && !hint.contains("by hand") && !hint.contains("journal"), "{hint}");
    };
    for killed in [true, false] {
        let r = Restore::new(&["db", "cache"], true);
        let source = r.snapshot.join("data/db/readonly");
        write(&source.join("rows"), "rows");
        mode(&source, 0o555);
        if killed {
            killed_copying(&r);
        } else {
            let e = restore_checked(&r.ctx, "base", None, &r.snapshot, None, &r.plan(&plain()), &mut Vec::new(), false, || Err(StackError::new("snapshot_failed", "inputs changed"))).unwrap_err();
            only_removal_failed(&e, &r.journal().unwrap().swaps[0].fresh);
        }
        mode(&source, 0o755);
        let fresh = r.journal().unwrap().swaps[0].fresh.clone();
        let refused = recover_before_start(&r.ctx, &[]).unwrap_err();
        only_removal_failed(&refused, &fresh);
        assert_eq!(Restore::outcomes(&refused), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
        assert!(refused.details.iter().any(|d| d["services"][0]["restored_copy"] == json!(fresh)), "{:?}", refused.details);
        assert_eq!(r.contents(), ["old-db", "old-cache"]);
        mode(&fresh.join("readonly"), 0o755);
        recover_before_start(&r.ctx, &[]).unwrap().unwrap();
        assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());
    }

    let r = Restore::new(&["db", "cache"], true);
    inject(None, None, Some(1), false);
    r.run().unwrap_err();
    inject(None, None, None, false);
    let swap = r.journal().unwrap().swaps.remove(0);
    write(&swap.target.join("readonly/rows"), "rows");
    mode(&swap.target.join("readonly"), 0o555);
    datadirs::NO_EXCHANGE.with(|c| c.set(true));
    let refused = recover_before_start(&r.ctx, &[]).unwrap_err();
    datadirs::NO_EXCHANGE.with(|c| c.set(false));
    only_removal_failed(&refused, &swap.aside);
    assert_eq!(Restore::outcomes(&refused), pairs(&[("db", "rolled_back"), ("cache", "unchanged")]));
    only_removal_failed(&recover_before_start(&r.ctx, &[]).unwrap_err(), &swap.aside);
    mode(&swap.aside.join("readonly"), 0o755);
    recover_before_start(&r.ctx, &[]).unwrap().unwrap();
    assert!(r.leftovers().is_empty() && r.journal().is_none(), "{:?}", r.leftovers());

    let r = Restore::new(&["db", "cache"], true);
    let path = journal_path(&r.ctx.state, &r.ctx.root);
    let e = restore_checked(&r.ctx, "base", None, &r.snapshot, None, &r.plan(&plain()), &mut Vec::new(), false, || {
        mode(path.parent().unwrap(), 0o555);
        Err(StackError::new("snapshot_failed", "inputs changed"))
    });
    mode(path.parent().unwrap(), 0o755);
    only_removal_failed(&e.unwrap_err(), &path);
    assert!(r.leftovers().is_empty() && r.contents() == ["old-db", "old-cache"]);
    recover_before_start(&r.ctx, &[]).unwrap().unwrap();
    assert!(r.journal().is_none());
}

#[test]
fn packed_save_refuses_setid_files() {
    use std::os::unix::fs::PermissionsExt;
    let r = Restore::new(&["db"], true);
    fs::set_permissions(r.snapshot.join("data/db/file"), fs::Permissions::from_mode(0o4755)).unwrap();
    let mut saved = indexed(&r);
    assert_eq!(packed::seal(&r.snapshot, &mut saved.meta).unwrap_err().code, "snapshot_unsupported");
}

#[test]
fn a_restore_never_fills_a_directory_that_took_its_copys_place() {
    use std::os::unix::fs::symlink;
    let r = Restore::new(&["db", "cache"], true);
    let (data, live) = (r.ctx.data.clone(), r.target("cache"));
    fs::rename(live.join("file"), live.join("local")).unwrap();
    write(&r.snapshot.join("data/db/trigger"), "");
    let replace = move || {
        let copy = fs::read_dir(&data).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with(".cache.stack-restore-")).unwrap().path();
        fs::rename(&copy, data.join("parked")).unwrap();
        symlink(data.join("cache"), copy).unwrap();
    };
    let _boundary = Boundary::set(ReplaceOnLookup { name: c"trigger", skip: 1.into(), replace: std::cell::RefCell::new(Some(Box::new(replace))) });
    assert!(r.run().is_err());
    assert!(r.ctx.data.join("parked").exists() && live.join("local").exists() && !live.join("file").exists());
}

thread_local! {
    /// Runs once in [`copy_tree`], between its check of the source and the copy.
    pub(super) static LISTED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

#[test]
fn a_copy_that_misses_a_file_listed_before_it_is_refused() {
    for staged in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        for file in ["file", "sub/file", "postmaster.pid"] {
            write(&src.join(file), "1");
        }
        if staged {
            fs::create_dir(&dst).unwrap();
        }
        let gone = src.join("sub/file");
        LISTED.with(|f| f.set(Some(Box::new(move || fs::remove_file(gone).unwrap()))));
        assert_eq!(copy_tree(&src, &dst).unwrap_err().code, "snapshot_failed", "staged: {staged}");
    }
}

#[test]
fn a_first_copy_that_cannot_be_made_or_cleaned_up_still_names_every_service() {
    use std::os::unix::fs::PermissionsExt;
    let r = Restore::new(&["db", "cache"], true);
    let data = r.target("db").parent().unwrap().to_owned();
    let init = r.ctx.state.join("init");
    fs::create_dir_all(&init).unwrap();
    let mode = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
    mode(&data, 0o555);
    mode(&init, 0o000);
    let error = r.run().unwrap_err();
    mode(&init, 0o755);
    mode(&data, 0o755);
    assert_eq!(r.contents(), ["old-db", "old-cache"]);
    assert_eq!(Restore::outcomes(&error), pairs(&[("db", "unchanged"), ("cache", "unchanged")]));
}
