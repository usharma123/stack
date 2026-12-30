//! What every backend promises, written once and run for each of them, and what the one for this
//! machine promises beyond that. The faults of the fake one show what the contract lets a caller see.
//!
//! The one for Modal costs about a cent and needs a login:
//! `STACK_MODAL=1 cargo test --test backend modal:: -- --ignored --test-threads 4`.

use serde_json::{from_value, json, Value};
use stack::adapter::{Backend, Order, Phase, Program, Seen};
use stack::hash::{tree, tree_digest};
use stack::local::Local;
use stack::process::capture;
use stack::procinfo::{process, Process};
use std::fs;
use std::net::UdpSocket;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// How long to wait for anything. Modal has to find a machine first, and to fetch the image if that has none.
fn limit() -> Duration {
    Duration::from_secs(if std::env::var("STACK_MODAL").is_ok() { 90 } else { 10 })
}

/// The backend `name`, which keeps all it has in `dir`, the lock of the GPU too.
fn backend(name: &str, dir: &Path) -> Box<dyn Backend> {
    let texts = |words: &[&str]| words.iter().map(|word| word.to_string()).collect();
    let (home, runs) = (format!("HOME={}", dir.display()), dir.join("runs"));
    let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/adapters/tests/fakes/backend.py");
    match name {
        "modal" => {
            assert_eq!(std::env::var("STACK_MODAL").as_deref(), Ok("1"), "this costs money");
            let path = dir.join("backend.py");
            fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/adapters/modal.py"), &path).unwrap();
            let argv = texts(&["uv", "run", "--quiet", "--script", path.to_str().unwrap()]);
            Box::new(Program { argv, timeout: limit() })
        }
        "local" => Box::new(Local { runs, hold: texts(&["env", &home, env!("CARGO_BIN_EXE_stack"), "hold"]) }),
        _ => Box::new(Program { argv: texts(&["python3", fake, runs.to_str().unwrap()]), timeout: limit() }),
    }
}

/// A backend with nothing in it yet.
struct Site {
    name: &'static str,
    dir: TempDir,
    backend: Box<dyn Backend>,
}

impl std::ops::Deref for Site {
    type Target = dyn Backend;

    fn deref(&self) -> &Self::Target {
        &*self.backend
    }
}

impl Site {
    fn new(name: &'static str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self { name, backend: backend(name, dir.path()), dir }
    }

    /// A key of no other test: a backend finds what runs under a key on the whole machine.
    fn key(&self, name: &str) -> String {
        format!("{name}{}", self.dir.path().file_name().unwrap().to_str().unwrap())
    }

    /// The order as this backend is to have it: on Modal without a GPU.
    fn here(&self, mut order: Order) -> Order {
        if self.name == "modal" {
            order.place.gpus = 0;
        }
        order
    }

    fn until(&self, handle: &str, phase: Phase) -> Seen {
        let look = || Some(self.observe(handle).unwrap()).filter(|seen| seen.phase == phase);
        wait(&format!("{handle} {phase:?}"), look)
    }

    /// The file `name` of what the program wrote, once it is there and whole.
    fn output(&self, handle: &str, name: &str) -> String {
        wait(name, || {
            let new = tempfile::tempdir_in(&self.dir).unwrap();
            let into = new.path().join("got");
            self.fetch(handle, into.to_str().unwrap()).unwrap();
            fs::read_to_string(into.join(name)).ok().filter(|text| text.ends_with('\n'))
        })
    }

    /// Whether the process whose number the program wrote to the file `name` runs. On another machine nobody can say.
    fn runs(&self, handle: &str, name: &str) -> bool {
        let pid = self.output(handle, name).trim().parse().unwrap();
        self.name != "modal" && process(pid).is_some_and(|program| program.alive())
    }

    /// The process whose number the program wrote to the file `name`.
    fn process(&self, handle: &str, name: &str) -> Process {
        process(self.output(handle, name).trim().parse().unwrap()).expect("it runs")
    }
}

/// What `look` finds, once it finds something.
fn wait<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let began = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(began.elapsed() < limit(), "it never came: {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// An order for one program. `place` adds to where it runs.
fn order(key: &str, argv: &[&str], place: Value) -> Order {
    let mut order = json!({
        "key": key,
        "launch": { "grace_s": 5, "roles": [{ "name": "main", "argv": argv }] },
        "place": { "backend": "b", "max_seconds": 20 },
        "paths": {},
    });
    order["place"].as_object_mut().unwrap().extend(place.as_object().unwrap().clone());
    from_value(order).unwrap()
}

fn sh(key: &str, script: &str) -> Order {
    order(key, &["sh", "-c", script], json!({}))
}

/// An order for one of the tests below that are no tests.
fn helper(key: &str, name: &str, env: &[(&str, &str)]) -> Order {
    let this = std::env::current_exe().unwrap();
    let mut order = order(key, &[this.to_str().unwrap(), "--exact", name, "--ignored"], json!({ "gpus": 0 }));
    order.launch.roles[0].env = env.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect();
    order
}

fn ending(seen: &Seen) -> (Phase, Option<i32>, &str) {
    (seen.phase, seen.exit, seen.reason.as_deref().unwrap_or("none"))
}

fn code<T: std::fmt::Debug>(refused: stack::error::Result<T>) -> Value {
    refused.unwrap_err().details[0]["code"].clone()
}

fn answers(url: &str) -> bool {
    ureq::get(url).config().timeout_global(Some(Duration::from_secs(5))).build().call().is_ok()
}

macro_rules! conformance {
    ($($promise:ident)*) => {
        mod local {
            $(#[test] fn $promise() { super::$promise(super::Site::new("local")) })*
        }
        mod fake {
            $(#[test] fn $promise() { super::$promise(super::Site::new("fake")) })*
        }
        mod modal {
            $(#[test] #[ignore = "costs money"] fn $promise() { super::$promise(super::Site::new("modal")) })*
        }
    };
}

conformance! {
    a_key_names_one_program_and_another_order_under_it_is_a_conflict
    a_program_that_exits_at_once_is_seen_with_its_code_and_all_it_left
    a_running_program_is_reached_at_its_port_until_it_is_stopped
    a_program_outlives_who_launched_it_and_ends_at_its_time_limit
    what_left_the_session_is_ended_by_stop_or_reported
    a_key_that_was_not_found_can_never_start_anything
    what_a_launch_left_can_be_the_input_of_the_next
}

/// Modal has it already, so there the next launch does not look for it on this machine.
fn what_a_launch_left_can_be_the_input_of_the_next(site: Site) {
    let made = &site.submit(&site.here(sh(&site.key("k"), "mkdir {out}/a; echo made > {out}/a/b"))).unwrap();
    site.until(made, Phase::Ended);
    let got = site.dir.path().join("got");
    site.fetch(made, got.to_str().unwrap()).unwrap();
    let files = tree(&got).unwrap();
    let id = tree_digest(&files);
    (0..2).for_each(|_| site.keep(made, &id, &files).unwrap());
    let mut next = site.here(sh(&site.key("next"), "cat {mount:in}/a/b"));
    next.launch.roles[0].mounts.insert("in".into(), id.clone());
    let path = if site.name == "modal" { site.dir.path().join("nothing") } else { got };
    next.paths.insert(id, path.display().to_string());
    let next = &site.submit(&next).unwrap();
    assert_eq!(ending(&site.until(next, Phase::Ended)), (Phase::Ended, Some(0), "exit 0"));
    assert_eq!((site.logs(next, 100).unwrap(), site.output(made, "a/b")), ("made\n".into(), "made\n".into()));
}

fn a_key_names_one_program_and_another_order_under_it_is_a_conflict(site: Site) {
    let key = &site.key("k");
    let asked = site.here(sh(key, "echo started >> {out}/starts; exec sleep 0.3"));
    let handle = &site.submit(&asked).unwrap();
    assert_eq!(site.submit(&asked).unwrap(), *handle);
    assert_eq!(code(site.submit(&site.here(sh(key, "true")))), "conflict");
    site.until(handle, Phase::Ended);
    assert_eq!((site.submit(&asked).unwrap(), site.find(key).unwrap()), (handle.clone(), vec![handle.clone()]));
    assert_eq!(ending(&site.observe(handle).unwrap()), (Phase::Ended, Some(0), "exit 0"));
    assert_eq!(site.output(handle, "starts"), "started\n");
}

fn a_key_that_was_not_found_can_never_start_anything(site: Site) {
    let key = &site.key("k");
    assert!(site.find(key).unwrap().is_empty());
    assert_eq!(code(site.submit(&site.here(sh(key, "true")))), "conflict");
    assert!(site.find(key).unwrap().is_empty());
}

fn a_program_that_exits_at_once_is_seen_with_its_code_and_all_it_left(site: Site) {
    let model = site.dir.path().join("model");
    fs::create_dir(&model).unwrap();
    fs::write(model.join("w"), "weights\n").unwrap();
    let script = "echo first; cat {mount:in}/w $TOLD >&2; mkdir {out}/a; echo made > {out}/a/b; exit 7";
    let mut asked = site.here(sh(&site.key("k"), script));
    asked.launch.roles[0].env.insert("TOLD".into(), "{mount:in}/w".into());
    let id = tree_digest(&tree(&model).unwrap());
    asked.launch.roles[0].mounts.insert("in".into(), id.clone());
    asked.paths.insert(id, model.display().to_string());
    let handle = &site.submit(&asked).unwrap();
    assert_eq!(ending(&site.until(handle, Phase::Ended)), (Phase::Ended, Some(7), "exit 7"));
    assert_eq!(site.logs(handle, 1000).unwrap(), "first\nweights\nweights\n");
    assert_eq!(site.logs(handle, 8).unwrap(), "weights\n");
    assert_eq!(site.output(handle, "a/b"), "made\n");
}

fn a_running_program_is_reached_at_its_port_until_it_is_stopped(site: Site) {
    let serve = "echo $$ > {out}/pid; exec python3 -m http.server --bind {host} {port:http}";
    let mut asked = site.here(sh(&site.key("k"), serve));
    asked.launch.roles[0].ports.push("http".into());
    let handle = &site.submit(&asked).unwrap();
    let seen = site.until(handle, Phase::Running);
    let url = &seen.urls["http"];
    wait("an answer at its port", || answers(url).then_some(()));
    assert!(site.describe().unwrap().devices.contains(seen.device.as_ref().unwrap()));
    assert!(seen.generation.is_some());
    let again = site.observe(handle).unwrap();
    assert_eq!(Seen { usd_micro: seen.usd_micro, ..again }, seen);
    let taken = || UdpSocket::bind(url.strip_prefix("http://").unwrap()).is_err();
    assert!(site.name == "modal" || taken(), "another launch could get its port");
    site.stop(handle).unwrap();
    assert!(!site.runs(handle, "pid") && !answers(url));
    assert_eq!(ending(&site.observe(handle).unwrap()), (Phase::Ended, None, "stopped"));
    site.stop(handle).unwrap();
}

fn a_program_outlives_who_launched_it_and_ends_at_its_time_limit(site: Site) {
    let key = &site.key("k");
    let script = "echo $$ > {out}/pid; exec sleep 20";
    let asked = site.here(order(key, &["sh", "-c", script], json!({ "max_seconds": 1 })));
    let mut launcher = Command::new(std::env::current_exe().unwrap());
    launcher.args(["--exact", "launches_and_dies", "--ignored"]).env("DIR", site.dir.path());
    launcher.env("NAME", site.name).env("ORDER", serde_json::to_string(&asked).unwrap());
    let died = capture(&mut launcher, Vec::new(), limit(), 10_000).unwrap().status.unwrap();
    assert_eq!(died.signal(), Some(libc::SIGKILL));
    let handle = &site.find(key).unwrap()[0];
    let seen = site.until(handle, Phase::Ended);
    assert_eq!(ending(&seen), (Phase::Ended, None, "time_limit"));
    assert!(seen.seconds.map_or(site.name == "fake", |seconds| (1..limit().as_secs()).contains(&seconds)), "{seen:?}");
    assert!(!site.runs(handle, "pid"));
}

fn what_left_the_session_is_ended_by_stop_or_reported(site: Site) {
    if site.name == "modal" {
        let script = "setsid python3 -m http.server --bind {host} {port:http} & exec sleep 20";
        let mut asked = site.here(sh(&site.key("k"), script));
        asked.launch.roles[0].ports.push("http".into());
        let handle = &site.submit(&asked).unwrap();
        let url = &site.until(handle, Phase::Running).urls["http"];
        wait("an answer of the child", || answers(url).then_some(()));
        site.stop(handle).unwrap();
        return assert!(!answers(url));
    }
    let asked = helper(&site.key("k"), "starts_a_child_and_sleeps", &[("CHILD", "{out}/child")]);
    let handle = &site.submit(&asked).unwrap();
    let child = site.process(handle, "child");
    let (stopped, seen, gone) = (site.stop(handle), site.observe(handle).unwrap(), !child.alive());
    child.signal(libc::SIGKILL);
    let reported = stopped.is_err() && seen.phase != Phase::Ended;
    assert!(gone || (reported && site.describe().unwrap().containment == "none"));
}

#[test]
fn launches_that_need_the_gpu_run_one_after_the_other_and_others_beside_them() {
    let site = Site::new("local");
    let [a, b, c, beside, last] = &["a", "b", "c", "beside", "last"].map(|name| site.key(name));
    let submit = |key: &str, place: Value| {
        site.submit(&order(key, &["sh", "-c", "echo $$ > {out}/pid; exec sleep 20"], place)).unwrap()
    };
    submit(a, json!({}));
    let first = site.process(a, "pid");
    for key in [b, c] {
        submit(key, json!({ "max_seconds": 1 }));
        assert_eq!(ending(&site.until(key, Phase::Queued)), (Phase::Queued, None, &*format!("queued behind {a}")));
    }
    submit(beside, json!({ "gpus": 0 }));
    site.until(beside, Phase::Running);
    site.stop(c).unwrap();
    assert_eq!(ending(&site.observe(c).unwrap()), (Phase::Ended, None, "stopped"));
    assert_eq!(site.logs(c, 100).unwrap(), "");
    thread::sleep(Duration::from_millis(1100));
    assert_eq!(site.observe(b).unwrap().phase, Phase::Queued, "waiting does not count against the limit");
    assert!(first.alive());
    site.stop(a).unwrap();
    site.until(b, Phase::Running);
    [b, beside].iter().for_each(|key| site.stop(key).unwrap());
    fs::write(site.dir.path().join("runs").join(b).join("order.json"), "of another version").unwrap();
    submit(last, json!({}));
    site.until(last, Phase::Running);
    site.stop(last).unwrap();
}

/// The fake engine with a `fault`, which takes `token_us` for each letter of an answer.
fn engine(site: &Site, key: &str, fault: &str, token_us: u32, place: Value) -> String {
    let weights = site.dir.path().join("weights");
    fs::write(&weights, "1000").unwrap();
    let (fake, us) = (concat!(env!("CARGO_MANIFEST_DIR"), "/adapters/tests/fakes/engine.py"), token_us.to_string());
    let argv = ["python3", "-S", "-E", fake, "serve", "--weights", weights.to_str().unwrap(), "--port", "{port:http}"];
    let mut asked = order(key, &[&argv[..], &["--ctx", "9", "--fault", fault, "--token_us", &us]].concat(), place);
    asked.launch.roles[0].ports.push("http".into());
    site.submit(&asked).unwrap();
    site.until(key, Phase::Running).urls["http"].clone()
}

/// The whole answer of an engine to `word`, or nothing if it broke off or never began.
fn said(url: &str, word: &str) -> Option<String> {
    let body = json!({ "messages": [{ "role": "user", "content": word }] }).to_string();
    let mut answer = ureq::post(format!("{url}/v1/chat/completions")).send(body).ok()?;
    answer.body_mut().read_to_string().ok().filter(|text| text.ends_with("data: [DONE]\n\n"))
}

#[test]
fn an_engine_that_nobody_asks_gives_way_to_a_run_that_waits_but_not_while_a_worker_answers() {
    let site = Site::new("local");
    let [a, b] = &["a", "b"].map(|name| site.key(name));
    let url = engine(&site, a, "forks", 180_000, json!({ "yield_seconds": 1 }));
    wait("the engine", || answers(&format!("{url}/identity")).then_some(()));
    let asking = thread::spawn(move || said(&url, "patient"));
    let program = fs::read(site.dir.path().join("runs").join(a).join("running.json")).unwrap();
    let pid = &serde_json::from_slice::<Value>(&program).unwrap()["program"]["pid"];
    site.submit(&sh(b, &format!("kill -0 {pid} 2> /dev/null; echo $? > {{out}}/gone"))).unwrap();
    site.until(b, Phase::Queued);
    assert!(asking.join().unwrap().is_some(), "its answer was cut off");
    assert_eq!(site.output(b, "gone"), "1\n");
    assert_eq!(ending(&site.observe(a).unwrap()), (Phase::Ended, None, "idle"));
}

#[test]
fn an_engine_goes_on_while_short_requests_come_and_ends_once_they_do_not() {
    let site = Site::new("local");
    let key = &site.key("k");
    let url = engine(&site, key, "none", 0, json!({ "gpus": 0, "idle_seconds": 1 }));
    wait("the engine", || said(&url, "a"));
    let began = Instant::now();
    while began.elapsed() < Duration::from_millis(1300) {
        assert!(said(&url, "a").is_some(), "it ended although it was asked");
        thread::sleep(Duration::from_millis(190));
    }
    assert_eq!(ending(&site.until(key, Phase::Ended)), (Phase::Ended, None, "idle"));
}

#[test]
fn a_launch_that_cannot_say_that_it_waits_for_the_gpu_goes_on_all_the_same() {
    let site = Site::new("local");
    let key = &site.key("k");
    fs::create_dir_all(site.dir.path().join(".cache/stack-gpu-wanted")).unwrap();
    site.submit(&sh(key, "true")).unwrap();
    assert_eq!(ending(&site.until(key, Phase::Ended)), (Phase::Ended, Some(0), "exit 0"));
}

/// Kill the holder of a launch whose program wrote the number of its parent to `{out}/holder`.
fn kill_holder(site: &Site, handle: &str) {
    let holder = site.process(handle, "holder");
    holder.signal(libc::SIGKILL);
    wait("the end of the holder", || (!holder.alive()).then_some(()));
}

#[test]
fn a_launch_whose_holder_was_killed_is_lost_and_nothing_of_it_runs() {
    let site = Site::new("local");
    for (name, stops) in [("seen", false), ("stopped", true)] {
        let key = &site.key(name);
        let mut asked = helper(key, "starts_a_child_and_sleeps", &[("CHILD", "{out}/child")]);
        let argv = &mut asked.launch.roles[0].argv;
        *argv = ["sh", "-c", &format!("echo $PPID > {{out}}/holder; {}", argv.join(" "))].map(String::from).into();
        site.submit(&asked).unwrap();
        let child = site.process(key, "child");
        kill_holder(&site, key);
        if stops {
            site.stop(key).unwrap();
        }
        site.until(key, Phase::Lost);
        assert!(!child.alive());
        assert_eq!(site.submit(&asked).unwrap(), *key);
        let seen = site.observe(key).unwrap();
        assert_eq!(
            (seen.phase, seen.seconds),
            (Phase::Lost, None),
            "it is never started again, and nobody saw its end"
        );
    }
}

#[test]
fn the_gpu_is_not_given_on_while_a_program_whose_holder_was_killed_still_runs() {
    let site = Site::new("local");
    let [a, b] = &["a", "b"].map(|name| site.key(name));
    let script = "echo $PPID > {out}/holder; echo $$ > {out}/pid; trap 'sleep 0.5; exit' TERM; sleep 20 & wait";
    site.submit(&sh(a, script)).unwrap();
    let first = site.process(a, "pid");
    let look = format!("kill -0 {} 2> /dev/null; echo $? > {{out}}/gone; exec sleep 20", first.pid);
    site.submit(&sh(b, &look)).unwrap();
    site.until(b, Phase::Queued);
    kill_holder(&site, a);
    assert_eq!(site.output(b, "gone"), "1\n");
    assert_eq!(site.observe(a).unwrap().phase, Phase::Lost);
    site.stop(b).unwrap();
}

#[test]
fn the_gpu_is_not_given_on_while_a_program_of_a_project_that_moved_still_runs() {
    let site = Site::new("local");
    let [a, b] = &["a", "b"].map(|name| site.key(name));
    let this = std::env::current_exe().unwrap().display().to_string();
    let script = format!("echo $PPID > {{out}}/holder; echo $$ > {{out}}/pid; exec {this} --exact sleeps --ignored");
    site.submit(&sh(a, &script)).unwrap();
    let first = site.process(a, "pid");
    kill_holder(&site, a);
    fs::rename(site.dir.path().join("runs"), site.dir.path().join("moved")).unwrap();
    site.submit(&sh(b, "exec sleep 20")).unwrap();
    site.until(b, Phase::Running);
    assert!(!first.alive());
    site.stop(b).unwrap();
}

#[test]
fn a_launch_says_why_the_one_before_it_still_has_the_gpu() {
    let site = Site::new("local");
    let [a, b] = &["a", "b"].map(|name| site.key(name));
    site.submit(&sh(a, "echo $PPID > {out}/holder; exec sleep 20")).unwrap();
    kill_holder(&site, a);
    let ended = site.dir.path().join("runs").join(a).join("ended.json");
    fs::create_dir(&ended).unwrap();
    site.submit(&sh(b, "true")).unwrap();
    let why = site.until(b, Phase::Queued).reason.unwrap();
    assert!(
        why.starts_with(&format!("queued behind {a}, which has not ended: ")) && why.contains("ended.json"),
        "{why}"
    );
    fs::remove_dir(ended).unwrap();
    site.until(b, Phase::Ended);
}

#[test]
fn a_program_whose_holder_was_killed_ends_at_its_time_limit_though_nobody_looks() {
    let site = Site::new("local");
    let key = &site.key("k");
    let script = "echo $PPID > {out}/holder; echo $$ > {out}/pid; exec sleep 20";
    let mut asked = order(key, &["sh", "-c", script], json!({ "max_seconds": 2 }));
    asked.launch.grace_s = 0;
    asked.launch.roles[0].ports.push("http".into());
    site.submit(&asked).unwrap();
    let program = site.process(key, "pid");
    let url = &site.until(key, Phase::Running).urls["http"];
    let port = || UdpSocket::bind(url.strip_prefix("http://").unwrap());
    kill_holder(&site, key);
    thread::sleep(Duration::from_millis(300));
    assert!(program.alive() && port().is_err(), "another launch could get its port");
    wait("the end of the program", || (!program.alive()).then_some(()));
    wait("its port", || port().ok());
    assert_eq!(site.observe(key).unwrap().phase, Phase::Lost);
}

#[test]
fn a_program_that_is_gone_is_not_said_to_run_while_its_child_still_ends() {
    let site = Site::new("local");
    let key = &site.key("k");
    let script = "trap '' TERM; echo $$ > {out}/pid; sleep 1 & sleep 0.3; exit 3";
    site.submit(&sh(key, script)).unwrap();
    let program = site.process(key, "pid");
    wait("the end of the program", || (!program.alive()).then_some(()));
    assert_eq!(ending(&site.observe(key).unwrap()), (Phase::Ended, Some(3), "exit 3"));
}

#[test]
fn a_number_that_another_process_has_now_harms_nobody() {
    let site = Site::new("local");
    let leaves =
        Command::new("sh").args(["-c", "sleep 20 > /dev/null 2>&1 & echo $!"]).process_group(0).output().unwrap();
    let orphan = process(String::from_utf8(leaves.stdout).unwrap().trim().parse().unwrap()).unwrap();
    let mut other = Command::new("sleep").arg("20").process_group(0).spawn().unwrap();
    let there = process(other.id()).unwrap();
    let gone = json!({ "pid": orphan.group, "group": orphan.group, "started": 1 });
    let here = stack::procinfo::boot();
    for (name, program, boot) in [("rebooted", json!(there), "before"), ("reused", gone, &here)] {
        let key = &site.key(name);
        let launch = site.dir.path().join("runs").join(key);
        fs::create_dir_all(&launch).unwrap();
        fs::write(launch.join("order.json"), json!(sh(key, "true")).to_string()).unwrap();
        let seen = json!({ "phase": "running", "usd_micro": 0 });
        let running = json!({ "program": program, "boot": boot, "seen": seen });
        fs::write(launch.join("running.json"), running.to_string()).unwrap();
        assert_eq!(site.observe(key).unwrap().phase, Phase::Lost);
        assert!(orphan.alive() && there.alive());
    }
    orphan.signal(libc::SIGKILL);
    other.kill().unwrap();
    other.wait().unwrap();
}

#[test]
fn what_a_process_left_that_died_while_it_wrote_harms_nobody_with_its_number() {
    let site = Site::new("local");
    let key = &site.key("k");
    let asked = sh(key, "true");
    site.submit(&asked).unwrap();
    let launch = site.dir.path().join("runs").join(key);
    let part = format!("order.{}-{:?}", std::process::id(), thread::current().id());
    fs::hard_link(launch.join("order.json"), launch.join(part)).unwrap();
    assert_eq!(site.find(key).unwrap(), std::slice::from_ref(key));
    assert_eq!(site.submit(&asked).unwrap(), *key);
}

#[test]
fn who_submits_beside_another_answers_only_when_the_program_will_start() {
    let site = Site::new("local");
    let key = &site.key("k");
    let asked = sh(key, "true");
    let launch = site.dir.path().join("runs").join(key);
    fs::create_dir_all(&launch).unwrap();
    fs::write(launch.join("order.json"), json!(asked).to_string()).unwrap();
    let other = fs::File::create(launch.join("lock")).unwrap();
    other.lock().unwrap();
    thread::scope(|scope| {
        let answer = scope.spawn(|| backend("local", site.dir.path()).submit(&asked).unwrap());
        thread::sleep(Duration::from_millis(200));
        assert!(!answer.is_finished());
        drop(other);
        assert_eq!(answer.join().unwrap(), *key);
    });
    assert_eq!(site.until(key, Phase::Ended).exit, Some(0));
}

#[test]
fn eight_who_submit_at_once_start_one_program() {
    let site = Site::new("local");
    let key = &site.key("k");
    let asked = sh(key, "echo started >> {out}/starts; exec sleep 0.3");
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| assert_eq!(backend("local", site.dir.path()).submit(&asked).unwrap(), *key));
        }
    });
    assert_eq!(site.until(key, Phase::Ended).exit, Some(0));
    assert_eq!(site.output(key, "starts"), "started\n");
}

#[test]
fn an_order_whose_launcher_died_before_the_holder_ran_starts_when_asked_again_or_never() {
    let site = Site::new("local");
    let [again, never] = &["again", "never"].map(|name| site.key(name));
    let dying: &dyn Backend = &Local { runs: site.dir.path().join("runs"), hold: vec!["/nowhere".into()] };
    for key in [again, never] {
        assert_eq!(dying.submit(&sh(key, "true")).unwrap_err().code, "io");
        assert_eq!(site.find(key).unwrap(), std::slice::from_ref(key));
    }
    assert_eq!(site.observe(never).unwrap().phase, Phase::Lost);
    site.submit(&sh(again, "true")).unwrap();
    site.until(again, Phase::Ended);
    for key in [again, never] {
        assert_eq!(dying.submit(&sh(key, "true")).unwrap(), *key, "it needs no holder any more");
    }
}

#[test]
fn a_launch_made_by_a_launched_program_does_not_end_with_it() {
    let site = Site::new("local");
    let [outer, inner] = &["outer", "inner"].map(|name| site.key(name));
    let asked = json!(sh(inner, "exec sleep 20")).to_string();
    let env = [("NAME", "local"), ("DIR", site.dir.path().to_str().unwrap()), ("ORDER", &asked)];
    site.submit(&helper(outer, "launches_and_dies", &env)).unwrap();
    assert!(site.until(outer, Phase::Ended).reason.unwrap().starts_with("signal"));
    site.until(inner, Phase::Running);
    site.stop(inner).unwrap();
    assert_eq!(ending(&site.observe(inner).unwrap()), (Phase::Ended, None, "stopped"));
}

#[test]
fn a_program_may_take_its_grace_to_end_and_one_that_cannot_start_says_why() {
    let site = Site::new("local");
    let [slow, none] = &["slow", "none"].map(|name| site.key(name));
    let busy = "i=0; while [ $i -lt 30000 ]; do i=$((i+1)); done";
    let script = format!("trap '{busy}; echo bye; exit' TERM; echo > {{out}}/ready; while :; do :; done");
    site.submit(&sh(slow, &script)).unwrap();
    site.output(slow, "ready");
    site.stop(slow).unwrap();
    assert_eq!(site.logs(slow, 4).unwrap(), "bye\n");
    site.submit(&order(none, &["/no/such/program"], json!({}))).unwrap();
    let seen = site.until(none, Phase::Ended);
    assert!(seen.exit.is_none() && seen.reason.unwrap().contains("/no/such/program: No such file"));
}

#[test]
fn what_this_machine_cannot_do_as_asked_is_refused() {
    let site = Site::new("local");
    let with = |change: &dyn Fn(&mut Order)| {
        let mut asked = sh("k", "true");
        change(&mut asked);
        code(site.submit(&asked))
    };
    for key in ["", ".", "..", "a/b", "a b", "é"] {
        assert_eq!(with(&|o| o.key = key.into()), "unsupported", "{key:?}");
        assert_eq!((code(site.find(key)), code(site.observe(key))), (json!("unsupported"), json!("unsupported")));
    }
    assert_eq!(with(&|o| o.launch.roles.push(o.launch.roles[0].clone())), "unsupported");
    assert_eq!(with(&|o| o.launch.image = Some("i".into())), "unsupported");
    assert_eq!(with(&|o| _ = o.launch.roles[0].mounts.insert("in".into(), "id".into())), "unsupported");
    assert_eq!(with(&|o| o.place.gpus = 2), "no_capacity");
    assert_eq!(with(&|o| o.place.device = Some("another".into())), "no_capacity");
    let here = site.describe().unwrap();
    assert_eq!(with(&|o| o.place.max_seconds = here.max_seconds + 1), "over_limit");
    assert!(!site.dir.path().join("runs").exists());
    let asked = order("k", &["true"], json!({ "device": here.devices[0] }));
    assert_eq!(site.quote(&asked.launch, &asked.place).unwrap(), 0);
    assert_eq!(code(site.call("dance", json!({}))), "unsupported");
}

/// Start `script` on the fake backend with a fault. Its key, and the answer.
fn faulty(site: &Site, fault: &str, script: &str) -> (String, stack::error::Result<String>) {
    let key = site.key(fault);
    let answer = site.submit(&order(&key, &["sh", "-c", script], json!({ "device": fault })));
    (key, answer)
}

#[test]
fn a_caller_sees_what_became_of_a_lost_reply_a_lost_request_and_a_second_start() {
    let site = Site::new("fake");
    for (fault, answers, started) in [("loses_reply", false, 1), ("loses_request", false, 0), ("starts_twice", true, 2)]
    {
        let (key, answer) = faulty(&site, fault, "exec sleep 20");
        let found = site.find(&key).unwrap();
        assert_eq!((answer.is_ok(), found.len()), (answers, started), "{fault}");
        found.iter().for_each(|handle| site.stop(handle).unwrap());
    }
}

#[test]
fn a_caller_sees_another_device_and_a_stop_that_is_not_certain() {
    let site = Site::new("fake");
    let other = &faulty(&site, "gives_other", "exec sleep 20").1.unwrap();
    assert_ne!(site.until(other, Phase::Running).device.unwrap(), "gives_other");
    site.stop(other).unwrap();
    let late = &faulty(&site, "stops_late", "exec sleep 20").1.unwrap();
    assert!(site.stop(late).is_err() && site.stop(late).is_err());
    site.until(late, Phase::Running);
    site.stop(late).unwrap();
}

#[test]
fn a_caller_sees_that_a_program_was_forgotten() {
    let site = Site::new("fake");
    let handle = &faulty(&site, "forgets", "exec sleep 20").1.unwrap();
    site.until(handle, Phase::Running);
    site.until(handle, Phase::Lost);
}

#[test]
fn a_caller_sees_a_restart_if_it_saw_the_program_run_before_and_after() {
    let site = Site::new("fake");
    let seen = site.dir.path().join("seen");
    let script = "test -e {out}/again && exec sleep 20; touch {out}/again; until test -e SEEN; do sleep 0.05; done";
    let handle = &faulty(&site, "restarts", &script.replace("SEEN", seen.to_str().unwrap())).1.unwrap();
    let first = site.until(handle, Phase::Running).generation;
    fs::write(&seen, "").unwrap();
    let again = || Some(site.observe(handle).unwrap().generation).filter(|now| now.is_some() && *now != first);
    wait("another generation", again);
    site.stop(handle).unwrap();
}

#[test]
#[ignore = "started by the tests"]
fn launches_and_dies() {
    let var = |name: &str| std::env::var(name).unwrap();
    let order = serde_json::from_str(&var("ORDER")).unwrap();
    backend(&var("NAME"), Path::new(&var("DIR"))).submit(&order).unwrap();
    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
}

#[test]
#[ignore = "started by the tests"]
fn starts_a_child_and_sleeps() {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", "sleeps", "--ignored"]);
    unsafe {
        child.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = child.spawn().unwrap();
    fs::write(std::env::var("CHILD").unwrap(), format!("{}\n", child.id())).unwrap();
    child.wait().unwrap();
}

#[test]
#[ignore = "started by the tests"]
fn sleeps() {
    thread::sleep(Duration::from_secs(20));
}
