//! The whole way from an experiment to a kept version, through the program as agents use it, with a
//! backend and an engine that need no GPU and misbehave on request.

use serde_json::{json, Value};
use stack::hash::hmac;
use stack::procinfo::{process, Process};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::thread::{scope, sleep};
use std::time::{Duration, Instant};

const REPO: &str = env!("CARGO_MANIFEST_DIR");
/// An exam's own program: words after numbers, and the marks for them. An engine of skill 700 knows 700 of 1000.
/// It fails while there is a file `fail-<op>`, and from its call number n on it hangs while `hold-<op>` holds n. The call
/// that tries it out before the exam is sealed does not count.
const EXAM: &str = r#"#!/usr/bin/env -S python3 -S -E
import json, os, pathlib, sys, time
told, here = json.load(sys.stdin), pathlib.Path("HERE")
op, asked = told["op"], told["in"]
if (here / f"fail-{op}").exists():
    sys.exit(f"{asked} secret")
calls, hold = here / f"calls-{op}", here / f"hold-{op}"
tried = asked.get("seed") == "0" * 64 or [a["answer"] for a in asked.get("answers", [])] == [""]
with calls.open("a") as file:
    file.write("" if tried else "x")
try:
    while not tried and len(calls.read_text()) >= int(hold.read_text()):
        (here / "held").write_text(f"{os.getpid()}\n")
        time.sleep(0.01)
except FileNotFoundError:
    pass
words = lambda n: {"input": f"{n} w{n % 97}", "reference": f"w{n % 97}", "deadline_ms": 10000}
right = lambda a: a["answer"] == a["reference"]
print(json.dumps({"ok": [*map(words, asked["numbers"])] if op == "items" else [*map(right, asked["answers"])]}))
"#;

/// Asks a fake that `ready.py` runs, as if this were the fake itself.
const ASK: &str = r#"#!/bin/bash
[ -e 'HERE/down' ] && exit 1
read -rd '' asked
exec 3<>/dev/tcp/127.0.0.1/PORT
printf '%s\n%s\n%s\0' "$STACK_DRIVER" 'WORDS' "$asked" >&3
read -r code <&3
IFS= read -rd '' told <&3
[ "$code" = 0 ] && printf %s "$told" || { printf %s "$told" >&2; exit 1; }
"#;

/// The port of the `ready.py` that all projects of this process share. It ends by itself soon after.
static READY: LazyLock<String> = LazyLock::new(|| {
    let mut ready = Command::new("python3");
    ready.arg(format!("{REPO}/adapters/tests/fakes/ready.py")).stdin(Stdio::null()).stdout(Stdio::piped());
    let mut port = String::new();
    BufReader::new(ready.spawn().unwrap().stdout.unwrap()).read_line(&mut port).unwrap();
    port.trim().into()
});

struct Project {
    dir: tempfile::TempDir,
}

impl Drop for Project {
    fn drop(&mut self) {
        let mark = self.dir.path().to_string_lossy().into_owned();
        _ = Command::new("pkill").args(["-9", "-f", &mark]).status();
    }
}

fn answer(out: &[u8]) -> Value {
    serde_json::from_slice(out).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(out)))
}

impl Project {
    fn new() -> Self {
        let project = Self { dir: tempfile::tempdir().unwrap() };
        project.ok(&["init"]);
        let here = project.path("").display().to_string();
        let ask = |words: &str| ASK.replace("PORT", &READY).replace("WORDS", words).replace("HERE", &here);
        project.script(".stack/backends/fake", &ask(&format!("backend.py {here}started")));
        project.script("engine", &ask("engine.py"));
        project.script("questions/exam.py", &EXAM.replace("HERE", &here));
        for skill in [500, 600, 900] {
            fs::write(project.path(&format!("w{skill}")), skill.to_string()).unwrap();
        }
        let item = |n| json!({ "input": format!("dev {n} w{n}"), "reference": format!("w{n}"), "deadline_ms": 10_000 });
        fs::write(project.path("dev.jsonl"), (0..40).map(|n| format!("{}\n", item(n))).collect::<String>()).unwrap();
        project.ok(&["grant", "5"]);
        project
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    /// Written by a shell: a file this process still had open for writing could not be started. Nor can one that is being started
    /// be written, so it is put in the place of the old one.
    fn script(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let write = "printf '%s' \"$1\" > \"$0.new\" && chmod +x \"$0.new\" && mv \"$0.new\" \"$0\"";
        assert!(Command::new("sh").args(["-c", write]).arg(path).arg(text).status().unwrap().success());
    }

    /// Let the fake backend do `script` with the question `$asked` before it answers.
    fn first_at_the_fake(&self, script: &str) {
        let backend = fs::read_to_string(self.path(".stack/backends/fake")).unwrap();
        self.script(".stack/backends/fake", &backend.replace("exec 3<>", &format!("{script}\nexec 3<>")));
    }

    fn stack(&self, args: &[&str]) -> Command {
        let mut stack = Command::new(env!("CARGO_BIN_EXE_stack"));
        stack.args(args).current_dir(self.dir.path()).env_remove("STACK_HOME").env_remove("STACK_AGENT");
        stack.env(
            "STACK_HUB",
            format!("http://127.0.0.1:{}", fs::read_to_string(self.path("hub-port")).unwrap_or("1".into())),
        );
        stack
    }

    /// Start a Hub with these files, by repository and path, and say how an origin in it begins.
    fn hub(&self, files: &[(&str, &str)]) -> impl Fn(&str) -> String {
        for (path, text) in files {
            let path = self.path("at-hub/org").join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let mut hub = Command::new("python3");
        hub.arg(format!("{REPO}/adapters/tests/fakes/hub.py")).arg(self.path("at-hub")).stdout(Stdio::piped());
        let mut port = String::new();
        BufReader::new(hub.spawn().unwrap().stdout.unwrap()).read_line(&mut port).unwrap();
        fs::write(self.path("hub-port"), port.trim()).unwrap();
        |repo| format!("hf://org/{repo}@{}", "c".repeat(40))
    }

    /// The paths that the Hub was asked for since the last time, which had no login.
    fn asked(&self) -> Vec<String> {
        let asked = fs::read_to_string(self.path("at-hub/asked")).unwrap_or_default();
        _ = fs::remove_file(self.path("at-hub/asked"));
        asked.lines().map(|line| line.strip_suffix(" None").expect("no login").to_string()).collect()
    }

    /// Whether the files of an artifact are on this machine.
    fn has(&self, artifact: &Value) -> bool {
        self.path(".stack/artifacts").join(artifact.as_str().unwrap()).is_dir()
    }

    /// A job that reads the input `model`.
    fn reads(&self, backend: &str, model: &Value, script: &str) -> Value {
        let job =
            json!({ "argv": ["sh", "-c", format!("cd {{mount:model}} && {script}")], "inputs": { "model": model } });
        let place = json!({ "backend": backend, "gpus": 0, "max_seconds": 20 });
        let run =
            self.ok(&["run", &self.write("reads.json", json!({ "hypothesis": script, "place": place, "job": job }))]);
        self.end(run["run"].as_str().unwrap())
    }

    fn call(&self, args: &[&str]) -> Value {
        let out = self.stack(&["--json"]).args(args).output().unwrap();
        let told = answer(&out.stdout);
        assert_eq!(told["command"], args[0]);
        assert_eq!(matches!(out.status.code(), Some(0 | 1)), told["ok"] == true, "{told}");
        told
    }

    fn ok(&self, args: &[&str]) -> Value {
        let mut told = self.call(args);
        assert_eq!(told["ok"], true, "{args:?}: {told:#}");
        told["data"].take()
    }

    fn write(&self, name: &str, value: Value) -> String {
        fs::write(self.path(name), value.to_string()).unwrap();
        name.into()
    }

    /// A run waited for to its end.
    fn end(&self, run: &str) -> Value {
        let run = self.ok(&["status", run, "--wait", "60"]);
        assert!(run["end"].is_object(), "still open: {run:#}\n{}", self.log(run["run"].as_str().unwrap()));
        run
    }

    fn log(&self, run: &str) -> String {
        fs::read_to_string(self.path(&format!(".stack/runs/{run}.log"))).unwrap_or_default()
    }

    fn place(device: &str) -> Value {
        json!({ "backend": "fake", "device": device, "max_seconds": 90 })
    }

    fn recipe(skill: u32, fault: &str) -> Value {
        json!({ "weights": format!("w{skill}"), "engine": { "adapter": "engine", "options": { "fault": fault } } })
    }

    fn paced(skill: u32, token_us: u32) -> Value {
        let mut recipe = Self::recipe(skill, "none");
        recipe["engine"]["options"]["token_us"] = token_us.into();
        recipe
    }

    fn measure(&self, skill: u32, fault: &str, place: Value) -> Value {
        let load = json!({ "concurrency": 8 });
        let measure =
            json!({ "recipe": Self::recipe(skill, fault), "items": "dev.jsonl", "scorer": "exact", "load": load });
        let experiment = json!({ "hypothesis": "it knows its words", "place": place, "measure": measure });
        let name = format!("{skill}-{fault}-{}.json", place["device"].as_str().unwrap_or("any"));
        let run = self.ok(&["run", &self.write(&name, experiment)]);
        self.end(run["run"].as_str().unwrap())
    }

    /// Seal an exam and the Line `words`, with `anchor` as its first version and a floor.
    fn seal(&self, metric: &str, anchor: Value, floor: u32) -> Value {
        self.seal_with(json!("exact"), metric, anchor, floor)
    }

    fn seal_with(&self, scorer: Value, metric: &str, anchor: Value, floor: u32) -> Value {
        let exam = json!({ "pool": { "generator": "questions" }, "scorer": scorer, "load": { "concurrency": 16 } });
        let exam = self.ok(&["seal", &self.write("exam.json", exam)])["exam"].clone();
        let policy = json!({
            "line": "words", "family": "words", "main": true, "exam": exam, "anchor": anchor,
            "place": Self::place("fake"), "goal": { "metric": metric, "min_effect_ppm": 200000 }, "floors": [{ "min_ppm": floor }],
            "free": ["subject", "sampling", "engine.options"], "alpha_ppb": 200000000,
            "bet_ppm": 500000, "disagree_ppm": 500000, "rounds": 3, "round_items": 24,
            "drift": { "z_milli": 4000, "speed_ppm": 300000 },
        });
        self.ok(&["seal", &self.write("policy.json", policy)])
    }

    fn submit(&self, recipe: Value) -> String {
        let name = self.write(&format!("{}-{}.json", recipe["weights"], recipe["engine"]["options"]), recipe);
        self.ok(&["submit", "words", &name])["run"].as_str().unwrap().into()
    }

    /// Nothing that any launch started is alive: the programs name files of the project.
    fn quiet(&self) {
        let left = Command::new("pgrep").arg("-fl").arg(self.dir.path()).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&left.stdout), "");
    }

    /// The program that marks or asks for `run` and hangs, once it does.
    fn hanging(&self, run: &str) -> Process {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let pid = fs::read_to_string(self.path("held")).ok().and_then(|text| text.strip_suffix('\n')?.parse().ok());
            if let Some(program) = pid.and_then(process) {
                return program;
            }
            assert!(Instant::now() < until, "the exam's program was never asked: {}", self.log(run));
            sleep(Duration::from_millis(5));
        }
    }

    /// Seal the policy of the last `seal` again, with `change`.
    fn reseal(&self, change: Value) {
        let mut policy = answer(&fs::read(self.path("policy.json")).unwrap());
        policy.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        self.ok(&["seal", &self.write("policy.json", policy)]);
    }

    /// Whether the backend of this project says that it runs two engines at the same time.
    fn together(&self, yes: bool) {
        if yes {
            fs::write(self.path("together"), "").unwrap();
        }
    }

    /// Let each program cost as much as its backend had quoted at most.
    fn dear(&self) {
        let quoted = r#"if [[ "$asked" == *'"op":"quote"'* ]]; then echo '{"ok":10}'; exit 0; fi"#;
        let backend = fs::read_to_string(self.path(".stack/backends/fake")).unwrap();
        self.script(".stack/backends/fake", &backend.replace("exec 3<>", &format!("{quoted}\nexec 3<>")));
    }

    /// Seal the coin of the exam `r1` so that the best version goes first in every round if `odd` is 1, and last if it is 0.
    fn order(&self, odd: u8) {
        let coins =
            |seed: &[u8; 32]| (0..3).all(|n| hmac(seed, format!("order:r1:{n}").as_bytes()).as_bytes()[0] % 2 == odd);
        let seed = (0..=u8::MAX).map(|n| [n; 32]).find(coins).unwrap();
        let seeds = fs::read_dir(self.path(".stack/judge/seeds")).unwrap();
        seeds.for_each(|file| fs::write(file.unwrap().path(), seed).unwrap());
    }

    /// Accept an experiment as `run`, start its driver here, and kill it while the exam's program hangs.
    fn killed(&self, run: &str, ask: &[&str]) -> Process {
        fs::write(self.path("hold-score"), "1").unwrap();
        let lock = held(self, run);
        assert_eq!(self.ok(ask)["run"], run);
        drop(lock);
        let mut driver = self.stack(&["work", run]).spawn().unwrap();
        let program = self.hanging(run);
        driver.kill().unwrap();
        driver.wait().unwrap();
        program
    }

    fn attempts(&self) -> Value {
        self.ok(&["why", "words"])["family"]["attempts"].take()
    }
}

fn verdict(run: &Value) -> (&str, &str) {
    let verdict = &run["end"]["result"]["verdict"];
    (verdict["outcome"].as_str().unwrap_or("none"), verdict["reason"].as_str().unwrap_or("none"))
}

#[test]
fn a_better_version_is_kept_and_no_better_one_is_not() {
    let p = Project::new();
    let sealed = p.seal("good", Project::recipe(500, "none"), 200_000);
    assert_eq!(sealed["next_exam"]["rounds"], 1, "{sealed:#}");
    let measured = p.measure(900, "none", Project::place("fake"));
    assert!(measured["end"]["result"]["good_ppm"].as_u64().unwrap() > 700_000, "{measured:#}");
    assert_eq!(measured["end"]["result"]["doubts"], json!([]));
    assert_eq!(measured["end"]["result"]["cached_ppm"], 250_000);
    let better = p.ok(&["submit", "words", "r1", "--hypothesis", "more skill", "--wait", "60"]);
    assert_eq!(verdict(&better), ("pass", "gain_shown"), "{better:#}\n{}", p.log("r2"));
    assert_eq!(
        (&better["end"]["result"]["kept_as"], &p.ok(&["why", "r2"])["came_from"][0]["run"]),
        (&json!(1), &json!("r1"))
    );
    let evidence = fs::read_dir(p.path(".stack/judge/evidence")).unwrap().next().unwrap().unwrap().path();
    let evidence = answer(&fs::read(evidence).unwrap());
    assert_eq!(evidence["candidate"]["record"]["exam.id"], sealed["exam"], "another exam is no drift");
    assert!(evidence["candidate"]["rounds"][0][0].get("calls").is_none(), "this engine says nothing of calls");
    assert!(better["end"]["result"].get("used").is_none(), "{better:#}");
    let same = p.end(&p.submit(Project::paced(900, 100)));
    assert_eq!(verdict(&same), ("fail", "no_gain_shown"), "{same:#}");
    let why = p.ok(&["why", "words"]);
    assert_eq!((&why["best"], &why["serving"], why["tried"].as_array().unwrap().len()), (&json!(1), &json!(1), 2));
    assert_eq!((&why["versions"][1]["run"], &why["tried"][0]["hypothesis"]), (&json!("r2"), &json!("more skill")));
    p.ok(&["export", "words", "out"]);
    assert_eq!(fs::read_to_string(p.path("out/weights/w900")).unwrap(), "900");
    assert_eq!(p.ok(&["revert", "words", "0"])["serving"], 0);
    p.quiet();
}

#[test]
fn a_faster_version_is_kept_when_the_goal_is_speed_and_a_fast_wrong_one_is_not() {
    let cases = [
        (Project::paced(500, 2_000), "fail below_floor"),
        (Project::paced(900, 1_000), "pass gain_shown"),
        (Project::paced(900, 55_000), "fail no_gain_shown"),
    ];
    each(&cases, |p, (candidate, wanted)| {
        p.seal("total_p50_us", Project::paced(900, 40_000), 700_000);
        let run = p.end(&p.submit(candidate.clone()));
        let (outcome, reason) = verdict(&run);
        assert_eq!(format!("{outcome} {reason}"), *wanted, "{run:#}");
    });
}

#[test]
fn after_so_many_keeps_the_best_version_is_measured_against_the_first_before_the_next_exam() {
    let p = Project::new();
    fs::write(p.path("w300"), "300").unwrap();
    p.seal("good", Project::recipe(300, "none"), 100_000);
    p.reseal(json!({ "audit_every": 2 }));
    for skill in [600, 900] {
        assert_eq!(verdict(&p.end(&p.submit(Project::recipe(skill, "none")))).0, "pass");
    }
    let other = p.write("other.json", Project::paced(900, 900));
    let refused = p.call(&["submit", "words", &other])["error"].take();
    assert_eq!(refused["code"], "audit_due", "{refused:#}");
    assert!(refused["hint"].as_str().unwrap().contains("stack audit words"), "{refused:#}");
    let before = p.ok(&["why", "words"])["family"]["allowance_ppb"].take();
    p.ok(&["grant", "5", "--for-exams", "5"]);
    let out = p.stack(&["audit", "words", "--key", "one", "--wait", "60", "--json"]).output().unwrap();
    let audit = answer(&out.stdout)["data"].take();
    let result = &audit["end"]["result"];
    assert_eq!((verdict(&audit), &result["kept_as"]), (("pass", "gain_shown"), &json!(2)), "{audit:#}");
    assert_eq!(out.status.code(), Some(0), "a script can go by it");
    let number = |path: &str| result.pointer(path).and_then(Value::as_i64).unwrap_or_else(|| panic!("{result:#}"));
    assert_eq!((number("/audit/version"), &result["audit"]["counted"]), (2, &json!(true)));
    let gain = number("/audit/best/good") - number("/audit/anchor/good");
    assert_eq!(gain, number("/verdict/wins") - number("/verdict/losses"));
    let shown: Vec<&String> = result["verdict"].as_object().unwrap().keys().collect();
    assert_eq!(shown, ["items", "losses", "outcome", "reason", "wins"], "nothing that means something else here");
    assert_eq!(p.ok(&["audit", "words", "--key", "one"])["run"], "r3", "the same request finds its run");
    for again in [&["audit", "words"][..], &["audit", "words", "--key", "two"]] {
        assert_eq!(p.call(again)["error"]["code"], "audited", "one audit for each version");
    }
    let why = p.ok(&["why", "words"]);
    assert_eq!(why["family"]["allowance_ppb"], before, "it accepts nothing, so it risks nothing");
    assert_eq!((&why["tried"][2]["run"], &why["tried"][2]["parent"]), (&json!("r3"), &json!("r2")), "{why:#}");
    assert!(p.ok(&["submit", "words", &other, "--plan"])["starts"]["exam"].is_object());
    assert_eq!(p.call(&["logs", "r3"])["error"]["code"], "exam_hidden");
}

#[test]
fn an_audit_for_speed_tells_how_fast_both_versions_were() {
    let p = Project::new();
    p.seal("good", Project::paced(500, 10_000), 100_000);
    assert_eq!(verdict(&p.end(&p.submit(Project::paced(900, 1_000)))).0, "pass");
    p.reseal(json!({ "goal": { "metric": "total_p50_us", "min_effect_ppm": 200_000 }, "round_items": 4 }));
    let audit = p.ok(&["audit", "words", "--wait", "60"]);
    let speed = |side: &str| audit["end"]["result"]["audit"][side]["total_p50_us"].as_u64().unwrap();
    assert_eq!(verdict(&audit).0, "pass", "{audit:#}");
    assert!(speed("anchor") > 2 * 10_000 && speed("best") < speed("anchor"), "{audit:#}");
}

#[test]
fn an_audit_whose_driver_dies_is_void_and_can_be_asked_for_again() {
    let p = Project::new();
    p.seal_with(json!({ "program": "questions" }), "good", Project::recipe(500, "none"), 200_000);
    p.reseal(json!({ "audit_every": 1 }));
    assert_eq!(verdict(&p.end(&p.submit(Project::recipe(900, "none")))).0, "pass");
    let before = p.ok(&["why", "words"]);
    let scorer = p.killed("r2", &["audit", "words"]);
    let run = p.end("r2");
    assert_eq!((verdict(&run), &run["state"]), (("void", "broken_off"), &json!("failed")), "{run:#}");
    assert!(!scorer.alive());
    assert_eq!(run["end"]["result"]["audit"], json!({ "version": 1, "counted": false }), "{run:#}");
    let after = p.ok(&["why", "words"]);
    assert_eq!(
        ["best", "serving", "versions"].map(|field| &after[field]),
        ["best", "serving", "versions"].map(|field| &before[field])
    );
    assert_eq!(after["family"]["allowance_ppb"], before["family"]["allowance_ppb"]);
    fs::remove_file(p.path("hold-score")).unwrap();
    let planned = p.ok(&["plan", &p.write("audit.json", p.ok(&["why", "r2"])["experiment"].take())]);
    assert_eq!(planned["starts"]["exam"]["attempt"], 3, "{planned:#}");
    let again = p.ok(&["audit", "words", "--wait", "60"]);
    assert_eq!((verdict(&again).0, &again["run"], p.attempts()), ("pass", &json!("r3"), json!(3)), "{again:#}");
    p.quiet();
}

#[test]
fn an_exam_that_goes_wrong_on_its_own_side_is_void_and_the_next_can_begin() {
    each(&["swaps", "dies"], |p, fault| {
        p.seal("good", Project::recipe(500, fault), 200_000);
        let run = p.end(&p.submit(Project::recipe(900, "none")));
        assert_eq!((verdict(&run), &run["state"]), (("void", "best_unverified"), &json!("failed")), "{run:#}");
        let again = p.submit(Project::recipe(900, "none"));
        assert_eq!(again, "r2");
        let until = Instant::now() + Duration::from_secs(30);
        while lines(&p.path(".stack/judge.jsonl")) < 5 {
            assert!(Instant::now() < until, "the exam did not open: {}", p.log("r2"));
            sleep(Duration::from_millis(5));
        }
        p.ok(&["stop", "r2"]);
        let stopped = p.end("r2");
        assert_eq!((verdict(&stopped), &stopped["state"]), (("void", "broken_off"), &json!("stopped")), "{stopped:#}");
        assert_eq!(p.ok(&["why", "words"])["family"]["attempts"], 2);
    });
}

/// Do `check` for every case at the same time, each in a project of its own.
fn each<T: Sync>(cases: &[T], check: impl Fn(&Project, &T) + Sync) {
    scope(|scope| {
        for case in cases {
            scope.spawn(|| {
                let p = Project::new();
                check(&p, case);
                p.quiet();
            });
        }
    });
}

/// The faulty engine knows the same words as the best version, so it can only lose by its fault.
#[test]
fn what_an_engine_does_wrong_never_passes() {
    let faults = [
        ("exits", "exit code 3"),
        ("other_option", "unverified: candidate: engine.options.ctx is 2048, not 4096"),
        ("mutable", "unverified: candidate: a request can change"),
        ("swaps", "fail unverified"),
        ("dies", "fail unverified"),
        ("hangs", "fail"),
        ("cuts", "fail no_gain_shown"),
        ("late", "fail no_gain_shown"),
        ("no_usage", "unverified: candidate: it gave no whole answer"),
        ("garbage", "fail no_gain_shown"),
        ("refuses", "fail no_gain_shown"),
    ];
    each(&faults, |p, (fault, wanted)| {
        if ["hangs", "late"].contains(fault) {
            let exam = fs::read_to_string(p.path("questions/exam.py")).unwrap();
            p.script("questions/exam.py", &exam.replace("10000", "1000"));
        }
        p.seal("good", Project::recipe(900, "none"), 200_000);
        let run = p.end(&p.submit(Project::recipe(900, fault)));
        let reason = run["end"]["reason"].as_str().unwrap_or_default();
        let (outcome, why) = verdict(&run);
        assert!(
            reason.contains(wanted) || format!("{outcome} {why}").starts_with(wanted),
            "{fault}: {run:#}\n{}",
            p.log("r1")
        );
        let good = |side: &str| run["end"]["result"]["verdict"][side].as_u64();
        assert!(
            !["fail", "fail no_gain_shown"].contains(wanted) || good("candidate_good") < good("best_good"),
            "{fault}: {run:#}"
        );
    });
}

#[test]
fn an_engine_that_could_not_be_reached_once_is_asked_again_what_it_is() {
    let p = Project::new();
    p.seal("good", Project::recipe(500, "none"), 200_000);
    let run = p.end(&p.submit(Project::recipe(900, "blinks")));
    assert_eq!(verdict(&run), ("pass", "gain_shown"), "{run:#}\n{}", p.log("r1"));
}

#[test]
fn what_a_backend_does_wrong_is_seen_and_nothing_is_left_running() {
    let faults = [
        ("loses_reply", ""),
        ("starts_twice", "the backend started it more than once"),
        ("stops_late", ""),
        ("stammers", ""),
        ("loses_request", "adapter_failed"),
        ("gives_other", "it ran on slower, not on gives_other"),
        ("nowhere", "there is no device nowhere"),
    ];
    each(&faults, |p, (device, wanted)| {
        let run = p.measure(900, "none", Project::place(device));
        let doubts = run["end"]["result"]["doubts"].to_string();
        let reason = run["end"]["reason"].as_str().unwrap_or(&doubts);
        assert!(reason.contains(wanted), "{device}: {run:#}");
        assert_eq!(wanted.is_empty(), run["state"] == "succeeded" && doubts == "[]", "{device}: {run:#}");
    });
}

/// Of 40 questions an engine that `hangs` answers 20.
#[test]
fn a_time_that_nobody_measured_is_told_as_none() {
    let p = Project::new();
    let dev = fs::read_to_string(p.path("dev.jsonl")).unwrap();
    fs::write(p.path("dev.jsonl"), dev.replace("10000", "300")).unwrap();
    let run = p.measure(900, "hangs", Project::place("fake"));
    let result = &run["end"]["result"];
    assert!(result["total_p50_us"].is_u64() && result["total_p95_us"].is_null(), "{run:#}");
    assert_eq!(p.ok(&["status"])["runs"][0].get("total_p95_us"), None);
}

/// An engine that `cuts` breaks off one answer in ten, so nobody measured the slowest one in twenty.
#[test]
fn an_audit_tells_a_time_that_nobody_measured_as_none() {
    let p = Project::new();
    p.seal("good", Project::recipe(500, "cuts"), 100_000);
    assert_eq!(verdict(&p.end(&p.submit(Project::recipe(900, "none")))).0, "pass");
    p.reseal(json!({ "goal": { "metric": "total_p95_us", "min_effect_ppm": 200_000 }, "round_items": 12 }));
    let audit = p.ok(&["audit", "words", "--wait", "60"]);
    let speed = |side: &str| audit["end"]["result"]["audit"][side]["total_p95_us"].clone();
    assert!(speed("anchor").is_null() && speed("best").is_u64(), "{audit:#}");
}

#[test]
fn a_measurement_whose_engine_died_has_failed_and_one_whose_engine_lives_has_not() {
    each(&[("dies", "failed"), ("refuses", "succeeded")], |p, &(fault, state)| {
        let run = p.measure(900, fault, Project::place("fake"));
        let (result, reason) = (&run["end"]["result"], run["end"]["reason"].as_str().unwrap_or_default());
        assert_eq!(run["state"], state, "{fault}: {run:#}");
        assert!(result["good"].as_u64() > Some(5) && result["faults"]["count"].as_u64() > Some(1), "{fault}: {run:#}");
        assert_eq!(reason.contains("the engine did not last: exit code 9"), state == "failed", "{fault}: {run:#}");
        assert_eq!(lines(Path::new(result["answers"].as_str().unwrap())), 40);
        let again = p.measure(900, fault, Project::place("fake"))["run"].clone();
        assert_eq!(again, if state == "failed" { "r2" } else { "r1" }, "{fault}");
    });
}

/// The engine ends itself after it said for the second time what it is, and the driver hears that only once it has ended.
#[test]
fn an_engine_that_ended_after_its_last_answer_has_lasted_and_one_that_came_back_has_not() {
    let cases = [
        ("tires", "fake", "succeeded", true),
        ("tires", "forgets_it", "succeeded", false),
        ("dies", "restarts", "failed", false),
    ];
    each(&cases, |p, &(fault, device, state, sure)| {
        let wait = r#"if [[ "$asked" == *'"identity"'* && -e 'HERE/late' ]]; then
  echo x >> 'HERE/asked'
  [ "$(wc -l < 'HERE/asked')" -eq 2 ] && until cat 'HERE'/started/*/0/ended; do sleep 0.01; done >&2
fi
"#;
        let engine = fs::read_to_string(p.path("engine")).unwrap();
        let wait = wait.replace("HERE", &p.path("").display().to_string());
        p.script("engine", &engine.replace("[ \"$code\" = 0 ]", &format!("{wait}[ \"$code\" = 0 ]")));
        if fault == "tires" {
            fs::write(p.path("late"), "").unwrap();
        }
        let run = p.measure(900, fault, Project::place(device));
        assert_eq!(run["state"], state, "{fault}: {run:#}");
        let result = &run["end"]["result"];
        assert_eq!(result["doubts"] == json!([]), sure, "{device}: {run:#}");
        assert_eq!(result["good"].as_u64() > Some(30), state == "succeeded", "{run:#}");
    });
}

#[test]
fn stored_files_that_changed_are_a_doubt_and_whoever_stores_them_again_mends_them() {
    let p = Project::new();
    let id = p.ok(&["put", "w500"])["artifact"].as_str().unwrap().to_string();
    let stored = p.path(".stack/artifacts").join(&id).join("w500");
    let measure = |name: &str, key: &str| {
        let recipe = json!({ "weights": name, "engine": Project::recipe(0, "none")["engine"] });
        let measure = json!({ "recipe": recipe, "items": "dev.jsonl", "scorer": "exact" });
        let experiment = json!({ "hypothesis": "h", "place": Project::place("fake"), "measure": measure });
        p.end(p.ok(&["run", &p.write("m.json", experiment), "--key", key])["run"].as_str().unwrap())
    };
    let good = |run: &Value| run["end"]["result"]["good"].as_u64().unwrap();
    let before = measure(&id, "before");
    fs::remove_file(&stored).unwrap();
    fs::write(&stored, "1000").unwrap();
    let swapped = measure(&id, "swapped");
    assert!(good(&swapped) == 40 && good(&before) < 35, "{swapped:#}");
    let doubts = |run: &Value| run["end"]["result"]["doubts"].to_string();
    assert_eq!(doubts(&before), "[]");
    assert!(doubts(&swapped).contains(&format!("the files of {id} are not what they were")), "{swapped:#}");
    let made = p.reads("fake", &json!(id), "cp w500 {out}/w");
    assert_eq!(made["state"], "succeeded", "its work is not lost: {made:#}");
    assert!(doubts(&made).contains(&id) && made["end"]["output"].is_string(), "{made:#}");
    assert_eq!(p.ok(&["put", "w500"])["artifact"], *id);
    assert_eq!(fs::read_to_string(&stored).unwrap(), "500");
    let mended = measure("w500", "mended");
    assert_eq!((good(&mended), doubts(&mended)), (good(&before), "[]".into()));
    assert_eq!(p.reads("fake", &json!(id), "cat w500 > {out}/w")["end"]["result"], Value::Null);
}

/// The stored copy knows more words than its name says. While the run is open the right files are put again: they were not
/// what it used, also if a new driver looks at the end. Files that were right all the time are put again without harm.
#[test]
fn files_that_were_mended_during_a_run_are_a_doubt_whatever_the_run_is() {
    let cases =
        [("measure", true), ("measure", false), ("submit", true), ("submit", false), ("job", true), ("job", false)];
    each(&cases, |p, &(kind, changed)| {
        p.seal_with(json!({ "program": "questions" }), "good", Project::recipe(500, "none"), 200_000);
        let id = p.ok(&["put", "w900"])["artifact"].as_str().unwrap().to_string();
        let stored = p.path(".stack/artifacts").join(&id).join("w900");
        if changed {
            fs::remove_file(&stored).unwrap();
            fs::write(&stored, "1000").unwrap();
        }
        let recipe = json!({ "weights": id, "engine": Project::recipe(0, "none")["engine"] });
        let measure = json!({ "recipe": recipe, "items": "dev.jsonl", "scorer": { "program": "questions" } });
        let wait = format!("touch {0}/begun; until [ -e {0}/go ]; do sleep 0.01; done", p.path("").display());
        let argv = ["sh", "-c", &format!("cp {{mount:w}}/w900 {{out}}/w; {wait}")];
        let experiment = match kind {
            "job" => json!({ "job": { "argv": argv, "inputs": { "w": id } } }),
            _ => json!({ "measure": measure }),
        };
        let mut asked = json!({ "hypothesis": "h", "place": Project::place("fake") });
        asked.as_object_mut().unwrap().extend(experiment.as_object().unwrap().clone());
        let (recipe, asked) = (p.write("recipe.json", recipe), p.write("asked.json", asked));
        let ask = if kind == "submit" { vec!["submit", "words", &recipe] } else { vec!["run", &asked] };
        if kind == "job" {
            p.ok(&ask);
            let until = Instant::now() + Duration::from_secs(30);
            while !p.path("begun").exists() {
                assert!(Instant::now() < until, "the job never began");
                sleep(Duration::from_millis(5));
            }
            let drivers = fs::read_to_string(p.path(".stack/runs/r1.lock")).unwrap();
            assert!(Command::new("kill").args(["-9", drivers.lines().last().unwrap()]).status().unwrap().success());
        } else {
            fs::write(p.path("hold-score"), "1").unwrap();
            p.ok(&ask);
            p.hanging("r1");
        }
        assert_eq!(p.ok(&["put", "w900"])["artifact"], *id);
        assert_eq!(fs::read_to_string(&stored).unwrap(), "900");
        _ = fs::remove_file(p.path("hold-score"));
        fs::write(p.path("go"), "").unwrap();
        let run = p.end("r1");
        if kind == "submit" {
            let wanted = if changed { ("fail", "unverified") } else { ("pass", "gain_shown") };
            assert_eq!(verdict(&run), wanted, "{run:#}\n{}", p.log("r1"));
        } else {
            assert_eq!(run["state"], "succeeded", "{kind}: {run:#}");
            let doubt = format!("the files of {id} were replaced during the run");
            assert_eq!(run["end"]["result"]["doubts"].to_string().contains(&doubt), changed, "{kind}: {run:#}");
        }
    });
}

#[test]
fn a_recipe_that_does_not_run_as_written_is_refused_before_its_exam_opens() {
    let with = |fault: &str, field: &str, value: Value| {
        let mut recipe = Project::recipe(900, fault);
        recipe[field] = value;
        recipe
    };
    let options = |fault: &str| json!({ "adapter": "engine", "options": { "fault": fault, "ctx": 8192 } });
    let cases = [
        (
            with("none", "sampling", json!({ "temperature": "oops" })),
            "candidate: it gave no whole answer to a first question",
        ),
        (with("ignores_lora", "lora", json!("w500")), "does not have subject.lora as"),
        (with("other_plan", "engine", options("other_plan")), "does not have engine.options.ctx as 8192"),
        (Project::recipe(900, "no_build"), "does not say which engine.build it is"),
        (Project::recipe(900, "decimal"), "not a 64-bit integer"),
    ];
    each(&cases, |p, (recipe, wanted)| {
        p.seal("good", Project::recipe(500, "none"), 200_000);
        let told = p.call(&["submit", "words", &p.write("candidate.json", recipe.clone()), "--wait", "60"]);
        assert!(told.to_string().contains(wanted), "{wanted}: {told:#}");
        assert_eq!(p.attempts(), 0, "{wanted}");
    });
}

#[test]
fn what_is_stopped_has_no_result_and_an_exam_costs_nothing_before_it_opens() {
    let measure = |p: &Project| {
        let scorer = json!({ "program": "questions" });
        let measure = json!({ "recipe": Project::recipe(900, "none"), "items": "dev.jsonl", "scorer": scorer });
        p.write("m.json", json!({ "hypothesis": "h", "place": Project::place("fake"), "measure": measure }))
    };
    each(&[("items", 1, 0), ("score", 2, 1), ("score", 1, 0)], |p, &(op, call, attempts)| {
        p.seal_with(json!({ "program": "questions" }), "good", Project::recipe(500, "none"), 200_000);
        fs::write(p.path(&format!("hold-{op}")), call.to_string()).unwrap();
        let run = match (op, call) {
            ("score", 1) => p.ok(&["run", &measure(p)])["run"].as_str().unwrap().to_string(),
            _ => p.submit(Project::recipe(900, "none")),
        };
        p.hanging(&run);
        scope(|scope| {
            scope.spawn(|| p.ok(&["stop", &run]));
            while p.ok(&["status", &run])["state"] == "open" {}
            fs::remove_file(p.path(&format!("hold-{op}"))).unwrap();
        });
        assert_eq!(p.end(&run)["state"], "stopped");
        assert_eq!((&p.ok(&["why", "words"])["best"], p.attempts()), (&json!(0), json!(attempts)));
    });
}

#[test]
fn what_the_programs_of_an_exam_say_when_they_fail_is_for_the_owner() {
    each(&[("items", 0), ("score", 1)], |p, &(op, attempts)| {
        p.seal_with(json!({ "program": "questions" }), "good", Project::recipe(500, "none"), 200_000);
        fs::write(p.path(&format!("fail-{op}")), "").unwrap();
        let run = p.end(&p.submit(Project::recipe(900, "none")));
        assert_eq!((&run["state"], p.attempts()), (&json!("failed"), json!(attempts)));
        assert!(run["end"]["reason"].as_str().unwrap().contains("judge/r1.log says why"), "{run:#}");
        assert!(!run.to_string().contains("secret") && !p.log("r1").contains("secret"));
        assert!(fs::read_to_string(p.path(".stack/judge/r1.log")).unwrap().contains("secret"));
    });
}

#[test]
fn a_driver_that_dies_while_answers_are_marked_leaves_no_program_and_no_open_exam() {
    each(&[false, true], |p, &down| {
        let seal = |floor| p.seal_with(json!({ "program": "questions" }), "good", Project::recipe(500, "none"), floor);
        seal(200_000);
        let recipe = &p.write("better.json", Project::recipe(900, "none"));
        let scorer = p.killed("r1", &["submit", "words", recipe]);
        if down {
            fs::write(p.path("down"), "").unwrap();
            assert!(p.stack(&["work", "r1"]).status().unwrap().success());
            fs::remove_file(p.path("down")).unwrap();
        } else {
            let lock = held(p, "r1");
            let sealed = seal(100_000);
            drop(lock);
            assert!(sealed["no_exam_now"].as_str().unwrap().contains("the exam of r1"), "{sealed:#}");
            assert_eq!(p.ok(&["submit", "words", recipe])["run"], "r1", "the same request finds its run");
        }
        let run = p.end("r1");
        assert_eq!((verdict(&run), &run["state"]), (("void", "broken_off"), &json!("failed")), "{run:#}");
        assert!(!scorer.alive());
        assert!(run["end"]["result"]["verdict"].get("best_good").is_none(), "nothing was counted: {run:#}");
        fs::remove_file(p.path("hold-score")).unwrap();
        let again = p.ok(&["submit", "words", recipe, "--wait", "60"]);
        assert_eq!((verdict(&again).0, p.attempts()), ("pass", json!(2)), "{again:#}");
    });
}

#[test]
fn a_run_whose_driver_died_costs_no_more_than_it_was_accepted_with() {
    let p = Project::new();
    let measure =
        json!({ "recipe": Project::recipe(900, "none"), "items": "dev.jsonl", "scorer": { "program": "questions" } });
    let experiment = json!({ "hypothesis": "once is enough", "place": Project::place("fake"), "measure": measure });
    p.killed("r1", &["run", &p.write("measure.json", experiment)]);
    fs::remove_file(p.path("hold-score")).unwrap();
    let run = p.end("r1");
    assert!(run["end"]["reason"].as_str().unwrap().contains("reservation_spent"), "{run:#}");
    assert_eq!(p.ok(&["why", "r1"])["launches"].as_object().unwrap().len(), 1, "{run:#}");
}

#[test]
fn what_a_run_cost_how_long_it_took_and_what_is_left_is_there_at_a_glance() {
    let p = Project::new();
    p.ok(&["grant", "2", "--for-exams", "0.5"]);
    let job = |argv: &str| json!({ "hypothesis": argv, "place": Project::place("fake"), "job": { "argv": ["sh", "-c", argv] } });
    for name in ["r1", "r2"] {
        p.ok(&["run", &p.write("job.json", job(&format!(": {name}")))]);
        p.end(name);
    }
    let cost = |name| p.ok(&["why", name])["launches"]["main-1"]["usd_micro"].as_u64().unwrap();
    let (ran, seen) = (p.ok(&["status", "r1"]), p.ok(&["status"]));
    assert!(ran["usd_micro"] == cost("r1") && cost("r1") > 0 && ran["took_ms"].as_u64().unwrap() > 0, "{ran:#}");
    assert_eq!((&seen["runs"][1]["usd_micro"], &seen["runs"][1]["took_ms"]), (&ran["usd_micro"], &ran["took_ms"]));
    let grant = &seen["grant"];
    assert_eq!([&grant["usd_micro"], &grant["for_exams_usd_micro"]], [2_000_000, 500_000], "{grant:#}");
    assert_eq!(grant["spent_or_held_usd_micro"], cost("r1") + cost("r2"), "{grant:#}");

    let file = p.write("long.json", job("sleep 30"));
    let most = p.ok(&["plan", &file])["usd_micro"].as_u64().unwrap();
    p.ok(&["run", &file]);
    let open = p.ok(&["status", "r3"]);
    assert!(open["usd_micro"] == most && open.get("took_ms").is_none(), "while it goes on, the most it can: {open:#}");
    assert_eq!(p.ok(&["status"])["grant"]["spent_or_held_usd_micro"], cost("r1") + cost("r2") + most);
    p.ok(&["stop", "r3"]);
    let spent = cost("r1") + cost("r2") + p.end("r3")["usd_micro"].as_u64().unwrap_or(0);
    p.ok(&["grant", "0"]);
    let grant = &p.ok(&["status"])["grant"];
    assert_eq!([&grant["usd_micro"], &grant["spent_or_held_usd_micro"]], [&json!(0), &json!(spent)], "{grant:#}");
}

/// The first start leaves a checkpoint and is killed. The second ends once there is a file `go`. The backend is slow to do what it is asked
/// while there is a file `slow-<op>`, and fails while there is `broken-<op>`.
#[test]
fn the_status_of_a_run_tells_all_its_starts_what_they_cost_and_what_it_does_between_them() {
    let p = Project::new();
    let here = p.path("").display().to_string();
    let slow = r#"while [[ "$asked" =~ \"op\":\"([a-z]*) && -e HERE/slow-${BASH_REMATCH[1]} ]]; do sleep 0.02; done"#;
    let backend = fs::read_to_string(p.path(".stack/backends/fake")).unwrap();
    let slow = format!("{slow}\n[ -e HERE/broken-${{BASH_REMATCH[1]}} ] && exit 1\nexec 3<>").replace("HERE", &here);
    p.script(".stack/backends/fake", &backend.replace("exec 3<>", &slow));
    ["slow-submit", "slow-fetch"].iter().for_each(|name| fs::write(p.path(name), "").unwrap());
    let script = r#"
        [ -n "$STACK_RESUME" ] && { while [ ! -e "$1/go" ]; do sleep 0.02; done; echo done; exit; }
        mkdir -p "$2/ckpt/1" && cd "$2/ckpt/1" && echo a > state && echo "HASH  state" > DONE; kill -KILL 0"#;
    let script = script.replace("HASH", &stack::hash::sha256(b"a\n"));
    let job = json!({ "argv": ["sh", "-c", script, "sh", here, "{out}"], "starts": 2 });
    let file = p.write("job.json", json!({ "hypothesis": "h", "place": Project::place("fake"), "job": job }));
    let most = p.ok(&["run", &file, "--key", "train-1"])["usd_micro"].clone();
    let told = || p.ok(&["status", "train-1"]);
    let doing = |what: &str| until(what, || told()["doing"].as_str().is_some_and(|doing| doing.contains(what)));
    doing("main-1");
    fs::remove_file(p.path("slow-submit")).unwrap();
    doing("copying the output");
    fs::write(p.path("slow-submit"), "").unwrap();
    fs::remove_file(p.path("slow-fetch")).unwrap();
    doing("main-from-1-1");
    assert_eq!(told().get("so_far_usd_micro"), None, "the second start may cost something already");
    fs::remove_file(p.path("slow-submit")).unwrap();
    until("the second start", || told()["launches"]["main-from-1-1"]["seen"]["phase"] == "running");
    let run = told();
    assert_eq!(run["launches"]["main-1"], json!({ "ended": "stopped", "usd_micro": 10 }), "{run:#}");
    assert_eq!(
        (&run["so_far_usd_micro"], &run["usd_micro"], &run["doing"]),
        (&json!(20), &most, &Value::Null),
        "{run:#}"
    );
    assert_eq!(run["note"]["step"], 1, "{run:#}");
    fs::write(p.path("broken-observe"), "").unwrap();
    assert_eq!(told().get("so_far_usd_micro"), None, "a part of the cost is not told as if it were all");
    fs::remove_file(p.path("broken-observe")).unwrap();
    let other = json!({ "hypothesis": "h", "place": Project::place("fake"), "job": { "argv": ["true"] } });
    assert_eq!(p.ok(&["run", &p.write("other.json", other), "--key", "r1"])["run"], "r2");
    assert_eq!(p.ok(&["status", "r1"])["run"], "r1", "a run's own name goes first");
    fs::write(p.path("go"), "").unwrap();
    let run = p.end("train-1");
    assert_eq!((&run["usd_micro"], run.get("launches")), (&json!(20), None), "the rest is in why: {run:#}");
    assert_eq!(p.ok(&["logs", "train-1"])["main-from-1-1"], "done\n");
    assert_eq!((&p.ok(&["why", "train-1"])["run"], &p.ok(&["stop", "train-1"])["run"]), (&json!("r1"), &json!("r1")));
}

#[test]
fn money_kept_for_exams_is_there_for_one_after_all_else_was_tried() {
    let p = Project::new();
    p.seal("good", Project::recipe(600, "none"), 100_000);
    for wrong in
        [["2", "--for-exams", "2.01"], ["2", "--days", "213503982334602"], ["18446744073709.551616", "--days", "7"]]
    {
        assert_eq!(p.call(&[&["grant"][..], &wrong].concat())["error"]["code"], "usage", "{wrong:?}");
    }
    assert_eq!(p.ok(&["grant", "2", "--for-exams", "2"])["for_exams_usd_micro"], 2_000_000);
    let job = json!({ "hypothesis": "it is cheap", "place": Project::place("fake"), "job": { "argv": ["true"] } });
    let job = p.write("job.json", job);
    assert_eq!(p.call(&["run", &job])["error"]["code"], "grant_spent");
    assert_eq!(verdict(&p.end(&p.submit(Project::recipe(900, "none")))).0, "pass");
    p.ok(&["grant", "2", "--for-exams", "1.9"]);
    p.ok(&["run", &job]);
    let long = json!({ "backend": "fake", "device": "fake", "max_seconds": 1_800_000_000_000_000_000_u64 });
    p.reseal(json!({ "place": long }));
    let other = p.write("other.json", Project::recipe(500, "none"));
    assert_eq!(p.call(&["submit", "words", &other])["error"]["code"], "grant_spent", "no sum is too large");
}

#[test]
fn an_exam_starts_each_engine_once_if_both_run_together_and_only_one_of_them_twice_if_not() {
    for together in [false, true] {
        let p = Project::new();
        p.together(together);
        p.seal("good", Project::recipe(500, "none"), 200_000);
        let recipe = p.write("better.json", Project::recipe(900, "none"));
        let held = p.ok(&["submit", "words", &recipe, "--plan"])["usd_micro"].as_u64().unwrap();
        let run = p.end(&p.submit(Project::recipe(900, "none")));
        assert_eq!(verdict(&run), ("pass", "gain_shown"), "{run:#}\n{}", p.log("r1"));
        let work = fs::read_to_string(p.path(".stack/work.jsonl")).unwrap();
        let (mut open, mut most, mut all, mut armed) = (0, 0, 0, Vec::new());
        for event in work.lines().flat_map(|line| answer(line.as_bytes())["events"].as_array().unwrap().clone()) {
            match event["type"].as_str().unwrap() {
                "launch_armed" => armed.push(event["launch"].as_str().unwrap().to_string()),
                "launch_seen" => (open, all) = (open + 1, all + 1),
                "launch_ended" => open -= 1,
                _ => {}
            }
            most = most.max(open);
        }
        assert_eq!((all, most, open), if together { (2, 2, 0) } else { (3, 1, 0) }, "{work}");
        assert_eq!(held, (all + 1) * 900, "the money is there for one more start");
        assert!(!together || armed == ["candidate-1", "best-1"], "the one whose files may have to travel: {armed:?}");
        p.quiet();
    }
}

/// Each case: whether both engines run together, whether the best version goes first, the device and the candidate's fault.
#[test]
fn an_engine_that_does_not_last_from_its_check_to_its_questions_loses() {
    let cases = [
        (true, 0, "fake", "dies"),
        (true, 1, "fake", "tires"),
        (true, 1, "restarts", "tires"),
        (false, 0, "fake", "tires"),
    ];
    each(&cases, |p, &(together, best_first, device, fault)| {
        p.together(together);
        p.seal("good", Project::paced(500, 20_000), 200_000);
        p.reseal(json!({ "place": Project::place(device) }));
        p.order(best_first);
        let mut faulty = Project::paced(900, 20_000);
        faulty["engine"]["options"]["fault"] = fault.into();
        let run = p.end(&p.submit(faulty));
        assert_eq!(verdict(&run), ("fail", "unverified"), "{together} {device} {fault}: {run:#}\n{}", p.log("r1"));
    });
}

/// The engines need a second to read the system prompt, longer than any question may take. The candidate is no better.
#[test]
fn both_versions_have_done_the_same_before_their_questions_whoever_goes_first() {
    each(&[(false, 0), (false, 1), (true, 0), (true, 1)], |p, &(together, best_first)| {
        p.together(together);
        let exam = fs::read_to_string(p.path("questions/exam.py")).unwrap();
        p.script("questions/exam.py", &exam.replace("10000", "500"));
        let mut recipe = Project::recipe(900, "wakes");
        recipe["system"] = "Repeat the last word.".into();
        p.seal("good", recipe.clone(), 200_000);
        p.order(best_first);
        recipe["engine"]["options"]["ctx"] = 8192.into();
        let run = p.end(&p.submit(recipe));
        assert_eq!(verdict(&run), ("fail", "no_gain_shown"), "{run:#}\n{}", p.log("r1"));
        let told = &run["end"]["result"]["verdict"];
        assert_eq!((&told["losses"], &told["wins"]), (&json!(0), &json!(0)), "{together} {best_first}: {told:#}");
    });
}

/// Each case: whether both engines run together, whether the best version goes first, the device and what takes long.
#[test]
fn an_exam_is_void_if_an_engine_that_stayed_for_its_questions_ran_out_of_time() {
    let cases = [
        (true, 0, "fake", "answers"),
        (true, 1, "fake", "answers"),
        (true, 1, "tells_late", "answers"),
        (true, 1, "fake", "backend"),
        (false, 0, "fake", "questions"),
        (false, 1, "fake", "questions"),
    ];
    each(&cases, |p, &(together, best_first, device, slow)| {
        p.together(together);
        let token_us = if slow == "answers" { 300_000 } else { 200 };
        if slow == "questions" {
            let begun =
                format!("op == 'items' and 'launch_seen' in open('{}').read()", p.path(".stack/work.jsonl").display());
            let exam = fs::read_to_string(p.path("questions/exam.py")).unwrap();
            p.script("questions/exam.py", &exam.replace("words =", &format!("time.sleep(6.5 * ({begun}))\nwords =")));
        }
        if slow == "backend" {
            let (work, once) = (p.path(".stack/work.jsonl"), p.path("slow"));
            let last = r#"[[ "$asked" == *candidate-1* && "$asked" == *'"op":"observe"'* ]]"#;
            let wait = format!(
                "{last} && grep -q '\"noted\"' '{}' && mkdir '{}' && sleep 6.5",
                work.display(),
                once.display()
            );
            let backend = fs::read_to_string(p.path(".stack/backends/fake")).unwrap();
            p.script(".stack/backends/fake", &backend.replace("exec 3<>", &format!("{wait}\nexec 3<>")));
        }
        p.seal("good", Project::paced(500, token_us), 200_000);
        p.reseal(json!({ "place": { "backend": "fake", "device": device, "max_seconds": 6 } }));
        p.order(best_first);
        let run = p.end(&p.submit(Project::paced(900, token_us)));
        assert_eq!(verdict(&run), ("void", "broken_off"), "{together} {best_first} {device} {slow}: {run:#}");
        assert!(run["end"]["reason"].as_str().unwrap().contains("max_seconds"), "{run:#}");
    });
}

#[test]
fn what_is_found_before_an_exam_opens_costs_no_attempt_also_if_both_engines_run_together() {
    each(&["starts_twice", "killed", "dear"], |p, &case| {
        p.together(true);
        p.seal("good", Project::recipe(500, "none"), 200_000);
        if case == "starts_twice" {
            p.reseal(json!({ "place": Project::place(case) }));
            let run = p.end(&p.submit(Project::recipe(900, "none")));
            assert!(run["end"]["reason"].as_str().unwrap().contains("started it more than once"), "{run:#}");
            return assert_eq!(p.attempts(), 0);
        }
        if case == "dear" {
            p.dear();
        }
        let lock = held(p, "r1");
        let run = p.submit(Project::recipe(900, "none"));
        drop(lock);
        kill(p, &run, "work.jsonl", 4, 1);
        let ended = p.end(&run);
        if case == "dear" {
            let reason = ended["end"]["reason"].as_str().unwrap();
            assert!(reason.contains("reservation_spent"), "both were lost, and one more is paid: {ended:#}");
            return assert_eq!((p.attempts(), &ended["usd_micro"]), (json!(0), &json!(30)), "{ended:#}");
        }
        assert_eq!(verdict(&ended), ("pass", "gain_shown"), "{}", p.log("r1"));
        assert_eq!(p.attempts(), 1);
    });
}

#[test]
fn an_exam_whose_money_runs_out_says_nothing_about_the_candidate() {
    each(&[(false, "good", 3, 2), (true, "total_p50_us", 4, 1)], |p, &(together, goal, step, times)| {
        p.together(together);
        p.dear();
        p.seal(goal, Project::paced(600, 900), 100_000);
        p.order(1);
        let lock = held(p, "r1");
        let recipe = p.write("faster.json", Project::paced(900, 100));
        let most = p.ok(&["submit", "words", &recipe, "--plan"])["usd_micro"].as_u64().unwrap();
        let run = p.submit(Project::paced(900, 100));
        drop(lock);
        kill(p, &run, "work.jsonl", step, times);
        let ended = p.end(&run);
        assert_eq!(verdict(&ended), ("void", "broken_off"), "{ended:#}");
        assert!(ended["end"]["reason"].as_str().unwrap().contains("reservation_spent"), "{ended:#}");
        assert_eq!(ended["usd_micro"], most, "{ended:#}");
    });
}

/// Wait until `there` says so, for ten seconds at most.
fn until(what: &str, there: impl Fn() -> bool) {
    let began = Instant::now();
    while !there() {
        assert!(began.elapsed() < Duration::from_secs(10), "not within ten seconds: {what}");
        sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_audit_is_found_by_its_key_after_it_has_moved_the_line() {
    let p = Project::new();
    p.seal("good", Project::recipe(500, "none"), 100_000);
    assert_eq!(verdict(&p.end(&p.submit(Project::recipe(900, "none")))).0, "pass");
    p.reseal(json!({ "anchor": Project::recipe(900, "none") }));
    let audit = ["audit", "words", "--key", "one"];
    let done = p.ok(&[&audit[..], &["--wait", "60"]].concat());
    assert_eq!((verdict(&done), &p.ok(&["why", "words"])["best"]), (("fail", "no_gain_shown"), &json!(0)));
    assert_eq!(p.ok(&audit)["run"], done["run"]);
    let other = p.write("other.json", Project::recipe(600, "none"));
    assert_eq!(p.call(&["submit", "words", &other, "--key", "one"])["error"]["code"], "key_conflict");
    p.ok(&["submit", "words", &other, "--key", "two"]);
    assert_eq!(p.call(&["audit", "words", "--key", "two"])["error"]["code"], "key_conflict");
}

#[test]
fn an_audit_of_a_line_that_gets_new_rules_meanwhile_does_not_count_and_says_so() {
    let p = Project::new();
    p.seal_with(json!({ "program": "questions" }), "good", Project::recipe(500, "none"), 100_000);
    p.reseal(json!({ "audit_every": 1 }));
    assert_eq!(verdict(&p.end(&p.submit(Project::recipe(900, "none")))).0, "pass");
    fs::write(p.path("hold-score"), "1").unwrap();
    let mut audit = p.stack(&["audit", "words", "--wait", "60", "--json"]);
    let audit = audit.stdout(Stdio::piped()).spawn().unwrap();
    p.hanging("r2");
    p.reseal(json!({ "audit_every": 1, "drift": { "z_milli": 4500, "speed_ppm": 300_000 } }));
    fs::remove_file(p.path("hold-score")).unwrap();
    let out = audit.wait_with_output().unwrap();
    let run = answer(&out.stdout)["data"].take();
    let result = &run["end"]["result"];
    assert_eq!((verdict(&run).0, &result["kept_as"], out.status.code()), ("pass", &Value::Null, Some(1)), "{run:#}");
    assert_eq!((&result["audit"]["version"], &result["audit"]["counted"]), (&json!(1), &json!(false)), "{run:#}");
    let other = p.write("other.json", Project::recipe(600, "none"));
    assert_eq!(p.call(&["submit", "words", &other, "--plan"])["error"]["code"], "audit_due");
}

#[test]
fn a_driver_that_cannot_reach_its_backend_ends_only_when_the_project_is_deleted() {
    let p = Project::new();
    let job = json!({ "hypothesis": "it waits", "place": Project::place("fake"), "job": { "argv": ["sleep", "15"] } });
    p.ok(&["run", &p.write("job.json", job)]);
    until("the job runs", || p.ok(&["why", "r1"])["launches"]["main-1"]["handle"].is_string());
    let lock = fs::read_to_string(p.path(".stack/runs/r1.lock")).unwrap();
    let driver = process(lock.trim().parse().unwrap()).unwrap();
    p.script(".stack/backends/fake", "#!/bin/sh\nexit 9\n");
    assert_eq!(p.call(&["stop", "r1"])["error"]["code"], "adapter_failed");
    until("the driver tries to end the job", || p.log("r1").contains("find: exit status: 9"));
    let (project, mut log) = (p.path(""), File::open(p.path(".stack/runs/r1.log")).unwrap());
    log.seek(SeekFrom::End(0)).unwrap();
    let mode = fs::metadata(&project).unwrap().permissions();
    fs::set_permissions(&project, PermissionsExt::from_mode(0o600)).unwrap();
    let (mut said, began) = (String::new(), Instant::now());
    while said.matches("r1: ").count() < 2 && began.elapsed() < Duration::from_secs(10) {
        log.read_to_string(&mut said).unwrap();
        sleep(Duration::from_millis(5));
    }
    let alive = driver.alive();
    fs::set_permissions(&project, mode).unwrap();
    assert!(alive, "it tries again while nobody may look into the project: {said}");
    fs::remove_dir_all(p.path(".stack")).unwrap();
    until("the driver ends", || !driver.alive());
}

#[test]
fn an_engine_that_was_started_again_since_its_check_has_no_active_weights_and_no_good_end() {
    let p = Project::new();
    fs::write(p.path("idle"), "").unwrap();
    let mut place = Project::place("restarts");
    place["idle_seconds"] = 1.into();
    let serve = json!({ "hypothesis": "it serves", "place": place, "serve": Project::recipe(900, "none") });
    p.ok(&["run", &p.write("serve.json", serve)]);
    let until = Instant::now() + Duration::from_secs(30);
    let wait = |found: &dyn Fn(&Value) -> bool| loop {
        let run = p.ok(&["status", "r1"]);
        if found(&run) {
            return run;
        }
        assert!(Instant::now() < until, "{run:#}");
        sleep(Duration::from_millis(10));
    };
    let generation = |run: &Value| run["launches"]["main-1"]["seen"]["generation"].as_str().unwrap_or("").to_string();
    let first = generation(&wait(&|run| run["active"]["weights"].is_string()));
    let pid = first.split('-').next().unwrap();
    assert!(Command::new("kill").args(["-9", pid]).status().unwrap().success());
    let run = wait(&|run| !["", &first].contains(&&generation(run)[..]));
    assert_eq!((&run["launches"]["main-1"]["seen"]["phase"], run.get("active")), (&json!("running"), None), "{run:#}");
    let run = p.ok(&["status", "r1", "--wait", "20"]);
    let why = run["end"]["reason"].as_str().unwrap();
    assert!(run["state"] == "failed" && why.contains("started again since it was checked"), "{run:#}");
}

#[test]
fn an_engine_goes_on_when_its_driver_is_replaced_even_if_it_has_the_mark_of_that() {
    let p = Project::new();
    let recipe = Project::recipe(900, "copies_mark");
    let serve = json!({ "hypothesis": "it serves", "place": Project::place("fake"), "serve": recipe });
    let lock = held(&p, "r1");
    p.ok(&["run", &p.write("serve.json", serve)]);
    drop(lock);
    let noted = || fs::read_to_string(p.path(".stack/work.jsonl")).unwrap().matches("\"noted\"").count();
    let until = Instant::now() + Duration::from_secs(30);
    let wait = |count| {
        while noted() < count {
            assert!(Instant::now() < until, "it does not serve: {}", p.log("r1"));
            sleep(Duration::from_millis(5));
        }
    };
    let mut driver = p.stack(&["work", "r1"]).spawn().unwrap();
    wait(1);
    driver.kill().unwrap();
    driver.wait().unwrap();
    p.ok(&["why", "r1"]);
    wait(2);
    let (run, all) = (p.ok(&["status", "r1"]), p.ok(&["why", "r1"]));
    assert_eq!(all["launches"].as_object().unwrap().len(), 1, "{all:#}");
    assert_eq!(run["launches"]["main-1"]["seen"]["phase"], "running", "{run:#}");
    p.ok(&["stop", "r1"]);
    p.quiet();
}

#[test]
fn a_run_stays_open_until_its_backend_can_say_that_its_programs_ended() {
    let p = Project::new();
    let recipe = Project::recipe(900, "none");
    let serve = json!({ "hypothesis": "it serves", "place": Project::place("fake"), "serve": recipe });
    let lock = held(&p, "r1");
    p.ok(&["run", &p.write("serve.json", serve)]);
    drop(lock);
    kill(&p, "r1", "work.jsonl", 3, 1);
    fs::write(p.path("down"), "").unwrap();
    let mut driver = p.stack(&["work", "r1"]).stderr(Stdio::null()).spawn().unwrap();
    sleep(Duration::from_millis(500));
    assert!(driver.try_wait().unwrap().is_none(), "the engine still runs");
    fs::remove_file(p.path("down")).unwrap();
    p.call(&["stop", "r1"]);
    driver.wait().unwrap();
    assert!(p.end("r1")["state"].is_string());
    p.quiet();
}

/// Twelve steps of training, each of which depends on all before it, with a checkpoint after every second one. The last argument
/// says after which step a start is ended, by the step that it began from: killed, or by itself if the number is negative. The
/// checkpoint that would be the next one is then there too, but its file was cut off. The one it began from it writes again.
const TRAINER: &str = r#"
import hashlib, json, os, pathlib, shutil, sys
out, ends = pathlib.Path(sys.argv[1]), json.loads(sys.argv[2])
before = os.environ.get("STACK_RESUME")
step, state = json.loads(pathlib.Path(before, "state").read_text()) if before else (0, "")
end = ends.get(str(step), 0)
def save(step, state):
    text, dir = json.dumps([step, state]), out / "ckpt" / str(step)
    dir.mkdir(parents=True)
    (dir / "state").write_text(text)
    (dir / "part").write_text(hashlib.sha256(text.encode()).hexdigest() + "  state\n")
    (dir / "part").rename(dir / "DONE")
    return dir / "state"
if before:
    save(step, state)
while step < 12:
    step, state = step + 1, hashlib.sha256(f"{state} {step}".encode()).hexdigest()
    if step % 2 == 0:
        save(step, state)
    if step == abs(end):
        save(step + 1 + step % 2, state).write_text("[")
        sys.exit(3) if end < 0 else os.killpg(0, 9)
shutil.rmtree(out / "ckpt")
(out / "model").write_text(state)
"#;

fn training(p: &Project, backend: &str, starts: u32, ends: Value) -> String {
    let argv = ["python3", "-c", TRAINER, "{out}", &ends.to_string()];
    let place = json!({ "backend": backend, "gpus": 0, "max_seconds": 20 });
    let job = json!({ "hypothesis": "it learns", "place": place, "job": { "argv": argv, "starts": starts } });
    p.write(&format!("{backend}-{starts}-{}.json", ends.to_string().replace('"', "")), job)
}

#[test]
fn a_job_that_is_killed_goes_on_from_its_last_whole_checkpoint_and_ends_as_if_nothing_had_happened() {
    each(&["fake", "local"], |p, backend| {
        let model = p.ok(&["run", &training(p, backend, 1, json!({})), "--wait", "30"])["end"]["output"].clone();
        assert!(model.is_string());
        let cases = [
            (3, json!({ "0": 5, "4": 8 }), "", 3, json!(8)),
            (2, json!({ "0": 5, "4": 8 }), "the checkpoint of step 8, ", 2, json!(4)),
            (3, json!({ "0": 1 }), "left no new checkpoint", 1, json!(null)),
            (3, json!({ "0": 5, "4": 5 }), "left no new checkpoint", 2, json!(4)),
            (3, json!({ "0": -5 }), "exit code 3", 1, json!(null)),
            (1, json!({ "0": 5 }), "the job failed: ", 1, json!(null)),
        ];
        let runs = cases.clone().map(|(starts, ends, ..)| p.ok(&["run", &training(p, backend, starts, ends)]));
        for ((_, _, why, count, step), run) in cases.iter().zip(runs) {
            let (told, all) = (p.end(run["run"].as_str().unwrap()), p.ok(&["why", run["run"].as_str().unwrap()]));
            let names: Vec<&String> = all["launches"].as_object().unwrap().keys().collect();
            assert_eq!(names, ["main-1", "main-from-4-1", "main-from-8-1"][..*count], "{backend}: {told:#}");
            assert_eq!(told["end"]["output"] == model, why.is_empty(), "{backend}: {told:#}");
            let reason = told["end"]["reason"].as_str().unwrap_or_default();
            assert!(reason.contains(why), "{backend}: {told:#}");
            assert_eq!(all["note"]["step"], *step, "{backend}: {all:#}");
        }
    });
}

/// `file` with one limit for the time of all starts.
fn in_all(p: &Project, file: &str, seconds: u64) -> String {
    let mut job = answer(&fs::read(p.path(file)).unwrap());
    job["job"]["max_seconds_in_all"] = seconds.into();
    p.write(&format!("{seconds}-{file}"), job)
}

/// The limit of each launch of `run`, as the fake was told.
fn limits(p: &Project, run: &str) -> Vec<u64> {
    let launches = p.ok(&["why", run])["launches"].as_object().unwrap().clone();
    let order = |launch: &Value| {
        answer(&fs::read(p.path("started").join(launch["handle"].as_str().unwrap()).join("order.json")).unwrap())
    };
    launches.values().map(|launch| order(launch)["place"]["max_seconds"].as_u64().unwrap()).collect()
}

/// The fake does not say how long a program ran, so each start counts in full.
#[test]
fn a_job_with_one_limit_for_all_starts_holds_the_price_of_that_and_never_takes_longer() {
    let p = Project::new();
    let file = training(&p, "fake", 3, json!({ "0": 5, "4": 8 }));
    let most = |file: &str| p.ok(&["plan", file])["usd_micro"].as_u64().unwrap();
    let files = [20, 50, 60, 7].map(|seconds| in_all(&p, &file, seconds));
    assert_eq!((most(&file), files.each_ref().map(|file| most(file))), (600, [200, 500, 600, 70]));
    p.ok(&["grant", "0.000199"]);
    let refused = p.call(&["run", &files[0]])["error"].take();
    assert!(refused["code"] == "grant_spent" && refused["message"].as_str().unwrap().contains("200 more"), "{refused}");
    p.ok(&["grant", "5"]);
    let [one, all] = [&files[0], &files[1]].map(|file| p.ok(&["run", file])["run"].as_str().unwrap().to_string());

    let (told, why) = (p.end(&one), p.ok(&["why", &one]));
    let (reason, checkpoint) = (told["end"]["reason"].as_str().unwrap(), why["note"]["checkpoint"].as_str().unwrap());
    assert!(told["state"] == "failed" && reason.starts_with("time_limit: 0 of the 20 seconds"), "{told:#}");
    assert!(reason.contains(checkpoint) && why["note"]["step"] == 4 && p.has(&checkpoint.into()), "{why:#}");
    assert_eq!(limits(&p, &one), [20]);

    assert_eq!(p.end(&all)["state"], "succeeded", "{}", p.log(&all));
    assert_eq!(limits(&p, &all), [20, 20, 10]);
}

#[test]
fn a_start_that_was_ended_early_leaves_the_rest_of_the_time_to_the_next() {
    let p = Project::new();
    let file = in_all(&p, &training(&p, "local", 3, json!({ "0": 5, "4": 8 })), 20);
    let run = p.ok(&["run", &file, "--wait", "30"]);
    assert_eq!(run["state"], "succeeded", "{run:#}");
    let note = p.ok(&["why", "r1"])["note"].take();
    let left = note["seconds_left"].as_u64().unwrap();
    assert!((1..=18).contains(&left) && note["max_seconds"] == left, "two starts took a second or more: {note}");
}

/// Run the job `file` at the fake until its driver asks what `asked` fits, and kill the driver then. Returns what was written
/// down until then, and the lock that keeps the next driver away. That one is answered, and `submits` has a line for each
/// start that the backend was asked for.
fn dies_at(p: &Project, file: &str, asked: &str) -> (Value, Held) {
    let script = r#"[[ "$asked" == ASKED && ! -e HERE/asking ]] && touch HERE/asking && while [ ! -e HERE/go ]; do sleep 0.01; done && [ ! -e HERE/late ] && exit 1
        [[ "$asked" == *'"op":"submit"'* ]] && echo >> HERE/submits
        [[ -e HERE/forgotten && "$asked" == *main-1*'"op":"fetch"'* ]] &&
            echo '{"refuse":{"code":"conflict","why":"there is no such launch"}}' && exit"#;
    p.first_at_the_fake(&script.replace("HERE", &p.path("").display().to_string()).replace("ASKED", asked));
    let lock = held(p, "r1");
    p.ok(&["run", file]);
    drop(lock);
    let mut driver = p.stack(&["work", "r1"]).spawn().unwrap();
    until("the question", || p.path("asking").exists());
    driver.kill().unwrap();
    driver.wait().unwrap();
    let lock = held(p, "r1");
    fs::write(p.path("go"), "").unwrap();
    (p.ok(&["why", "r1"]), lock)
}

/// The same for a job of at most two starts and 30 seconds in all, whose first start ends early. Then the backend forgets that.
fn forgotten(p: &Project, asked: &str) -> Value {
    let (why, _lock) = dies_at(p, &in_all(p, &training(p, "fake", 2, json!({ "0": 5 })), 30), asked);
    let first = why["launches"]["main-1"]["handle"].as_str().unwrap().strip_suffix("/0").unwrap().to_string();
    fs::rename(p.path("started").join(first), p.path("forgotten")).unwrap();
    why
}

/// The first driver dies while it asks for the start, which the fake then makes, or not. After eight days nobody can know
/// that, and the grant is spent.
#[test]
fn a_start_that_nobody_saw_for_days_is_only_looked_for_and_counts_in_full_if_it_is_not_there() {
    for (made, state, cost) in [(false, "failed", 200), (true, "succeeded", 10)] {
        let p = Project::new();
        made.then(|| fs::write(p.path("late"), "").unwrap());
        let (why, lock) = dies_at(&p, &training(&p, "fake", 2, json!({})), r#"*'"op":"submit"'*"#);
        let first = &why["launches"]["main-1"];
        assert!(first["handle"].is_null(), "{why:#}");
        let starts = || fs::read_dir(p.path("started")).into_iter().flatten().map(|start| start.unwrap().path());
        until("the start", || starts().any(|start| start.join("0").exists()) == made);
        let at = first["at"].as_u64().unwrap();
        let history = fs::read_to_string(p.path(".stack/work.jsonl")).unwrap();
        let earlier = history.replace(&at.to_string(), &(at - 8 * 86_400_000).to_string());
        fs::write(p.path(".stack/work.jsonl"), earlier).unwrap();
        p.ok(&["grant", "0.000001"]);
        drop(lock);
        let run = p.end("r1");
        assert_eq!((&run["state"], &run["usd_micro"]), (&json!(state), &json!(cost)), "{run:#}");
        let reason = run["end"]["reason"].as_str().unwrap_or_default();
        assert_eq!(reason.starts_with("forgotten: "), !made, "{run:#}");
        let history = fs::read_to_string(p.path(".stack/work.jsonl")).unwrap();
        fs::write(p.path(".stack/work.jsonl"), history.trim_end().rsplit_once('\n').unwrap().0.to_string() + "\n")
            .unwrap();
        assert_eq!(p.end("r1")["end"], run["end"], "another driver died before it could close the run");
        assert_eq!((launches(&p, "r1").len(), lines(&p.path("submits"))), (1, usize::from(made)));
    }
}

#[test]
fn a_start_that_was_forgotten_before_it_was_paid_counts_in_full_and_is_not_sent_again() {
    let p = Project::new();
    let why = forgotten(&p, r#"*'"op":"find"'*"#);
    assert!(why["note"].is_null() && why["launches"]["main-1"]["ended"].is_null(), "{why:#}");
    let run = p.end("r1");
    assert_eq!((&run["state"], &run["usd_micro"]), (&json!("failed"), &json!(200)), "{run:#}\n{}", p.log("r1"));
    assert_eq!((launches(&p, "r1"), lines(&p.path("submits"))), (vec!["main-1".to_string()], 1));
}

/// The first driver dies while it asks for the price of the next start. Then another dies with the cost of the last start
/// written down and nothing after it.
#[test]
fn a_start_that_is_paid_is_never_sent_again_also_if_the_backend_has_forgotten_it() {
    let p = Project::new();
    let why = forgotten(&p, r#"*'{mount:checkpoint'*'"op":"quote"'*"#);
    assert_eq!((&why["note"]["step"], &why["note"]["seconds_left"]), (&json!(4), &json!(10)), "{why:#}");
    let run = p.end("r1");
    assert_eq!((&run["state"], &run["usd_micro"]), (&json!("succeeded"), &json!(20)), "{run:#}\n{}", p.log("r1"));
    assert_eq!(launches(&p, "r1"), ["main-1", "main-from-4-1"]);
    assert_eq!(p.ok(&["why", "r1"])["note"]["max_seconds"], 10);

    let history = fs::read_to_string(p.path(".stack/work.jsonl")).unwrap();
    let paid = |line: &&str| line.contains("launch_ended") && line.contains("main-1");
    assert!(history.lines().find(paid).unwrap().contains(r#""type":"noted""#), "one transaction: {history}");
    let (before, last) = history.trim_end().rsplit_once('\n').unwrap();
    assert!(last.contains("run_ended"), "{last}");
    fs::write(p.path(".stack/work.jsonl"), format!("{before}\n")).unwrap();
    assert_eq!(p.end("r1")["end"], run["end"]);
    assert_eq!(lines(&p.path("submits")), 2);
}

#[test]
fn a_backend_that_refuses_the_next_start_leaves_the_checkpoint_in_the_note() {
    let p = Project::new();
    let refusal = r#"[[ "$asked" == *'{mount:checkpoint'*'"op":"quote"'* ]] && echo '{"refuse":{"code":"over_limit","why":"no"}}' && exit"#;
    p.first_at_the_fake(refusal);
    let run = p.ok(&["run", &in_all(&p, &training(&p, "fake", 2, json!({ "0": 5 })), 40), "--wait", "30"]);
    assert!(run["end"]["reason"].as_str().unwrap().starts_with("refused: no"), "{run:#}");
    let note = p.ok(&["why", "r1"])["note"].take();
    assert!(note["step"] == 4 && p.has(&note["checkpoint"]), "{note:#}");
}

#[test]
fn a_plan_asks_only_for_the_price_of_what_can_be_started() {
    let p = Project::new();
    let refusal = r#"[[ "$asked" == *'"max_seconds":20'*'"op":"quote"'* ]] && echo '{"refuse":{"code":"over_limit","why":"no"}}' && exit"#;
    p.first_at_the_fake(refusal);
    let file = training(&p, "fake", 3, json!({}));
    assert_eq!(p.call(&["plan", &file])["error"]["code"], "refused");
    assert_eq!(p.ok(&["plan", &in_all(&p, &file, 7)])["usd_micro"], 70);
}

#[test]
fn a_job_goes_on_from_the_same_checkpoint_whoever_drives_it() {
    let p = Project::new();
    let unbroken = p.ok(&["run", &training(&p, "fake", 1, json!({})), "--wait", "30"]);
    let (lock, file) = (held(&p, "r2"), training(&p, "fake", 3, json!({ "0": 5, "4": 8 })));
    p.ok(&["run", &in_all(&p, &file, 50)]);
    drop(lock);
    kill(&p, "r2", "work.jsonl", 1, 11);
    let run = p.end("r2");
    assert_eq!(limits(&p, "r2"), [20, 20, 10], "{}", p.log("r2"));
    assert_eq!(run["end"]["output"], unbroken["end"]["output"], "{run:#}\n{}", p.log("r2"));
    assert_eq!(p.ok(&["why", "r2"])["launches"].as_object().unwrap().len(), 3);
    let started: Vec<_> = fs::read_dir(p.path("started")).unwrap().map(|key| key.unwrap().path()).collect();
    assert_eq!(started.iter().filter(|key| key.join("0").exists()).count(), 4, "{started:?}");
}

#[test]
fn the_checkpoint_of_the_last_start_is_kept_whoever_drives_the_job_and_another_job_goes_on_from_it() {
    let p = Project::new();
    let unbroken = p.ok(&["run", &training(&p, "fake", 1, json!({})), "--wait", "30"]);
    let (lock, file) = (held(&p, "r2"), training(&p, "fake", 2, json!({ "0": 5, "4": 8 })));
    p.ok(&["run", &file]);
    drop(lock);
    kill(&p, "r2", "work.jsonl", 1, 6);
    let (run, why) = (p.end("r2"), p.ok(&["why", "r2"]));
    let (_, kept) = run["end"]["reason"].as_str().unwrap().split_once("the checkpoint of step 8, ").expect("a hint");
    assert_eq!((&run["state"], &why["note"]["step"]), (&json!("failed"), &json!(4)), "{why:#}");
    assert_eq!(launches(&p, "r2"), ["main-1", "main-from-4-1"]);
    let mut next = answer(&fs::read(p.path(&file)).unwrap());
    next["job"]["inputs"] = json!({ "before": kept });
    next["job"]["env"] = json!({ "STACK_RESUME": "{mount:before}" });
    let run = p.ok(&["run", &p.write("next.json", next), "--wait", "30"]);
    assert_eq!(run["end"]["output"], unbroken["end"]["output"], "{run:#}");
}

#[test]
fn a_job_whose_output_cannot_be_copied_still_says_how_it_ended() {
    each(&[2, 3], |p, starts| {
        let script = r#"[ -z "$STACK_RESUME" ] || { ln -s missing "$1/broken"; echo so far; kill -KILL $$; }
            mkdir -p "$1/ckpt/1" && cd "$1/ckpt/1" && echo a > state && echo "HASH  state" > DONE && kill -KILL $$"#;
        let script = script.replace("HASH", &stack::hash::sha256(b"a\n"));
        let place = json!({ "backend": "local", "gpus": 0, "max_seconds": 20 });
        let job = json!({ "argv": ["sh", "-c", script, "sh", "{out}"], "starts": starts });
        let file = p.write("job.json", json!({ "hypothesis": "h", "place": place, "job": job }));
        let run = p.ok(&["run", &file, "--wait", "30"]);
        let reason = run["end"]["reason"].as_str().unwrap();
        assert!(reason.contains("could not be copied (io: ") && reason.contains("so far"), "{run:#}");
        assert_eq!(p.ok(&["why", "r1"])["note"]["step"], 1, "{run:#}");
    });
}

#[test]
fn a_job_that_is_stopped_while_its_output_is_copied_is_asked_nothing_more() {
    each(&[("main-1", "exit 1"), ("main-from-4-1", "true")], |p, (start, then)| {
        let script = r#"[[ "$asked" == *'"op":"logs"'* ]] && touch HERE/said
            [[ "$asked" == *START*'"op":"fetch"'* ]] && touch HERE/asking && while [ ! -e HERE/go ]; do sleep 0.01; done && THEN"#;
        let script = script.replace("HERE", &p.path("").display().to_string());
        p.first_at_the_fake(&script.replace("START", start).replace("THEN", then));
        p.ok(&["run", &training(p, "fake", 2, json!({ "0": 5, "4": 8 }))]);
        until("the question", || p.path("asking").exists());
        let mut stop = p.stack(&["stop", "r1"]).stdout(Stdio::null()).spawn().unwrap();
        until("the wish", || fs::read_to_string(p.path(".stack/work.jsonl")).unwrap().contains("stop_requested"));
        fs::write(p.path("go"), "").unwrap();
        stop.wait().unwrap();
        let run = p.end("r1");
        assert!(run["state"] == "stopped" && !p.path("said").exists(), "{run:#}");
    });
}

/// Kills itself after `$3`, in which `made N` makes the checkpoint of a step. Later it tells what it was given.
const KILLED: &str = r#"
[ -z "$STACK_RESUME" ] || [ -n "$4" ] || exec cat "$STACK_RESUME/state" "$2" "$5" "$6" > "$1/told"
made() { mkdir "$1" && echo whole > "$1/state" && echo "HASH  state" > "$1/DONE"; }
mkdir "$1/ckpt" && cd "$1/ckpt" && eval "$3" && kill -KILL $$
"#;

#[test]
fn a_job_takes_only_a_checkpoint_of_its_own_and_leaves_nothing_behind() {
    let p = Project::new();
    fs::copy(format!("{REPO}/examples/parity/plain.py"), p.path(".stack/backends/plain")).unwrap();
    let sum = stack::hash::sha256(b"whole\n");
    for seed in ["seed", "seeds/5"] {
        fs::create_dir_all(p.path(seed)).unwrap();
        fs::write(p.path(seed).join("state"), "whole\n").unwrap();
        fs::write(p.path(seed).join("DONE"), format!("{sum}  state\n")).unwrap();
    }
    fs::write(p.path("state"), "given\n").unwrap();
    let same = p.ok(&["put", "seed"])["artifact"].as_str().unwrap().to_string();
    let run = |(n, (backend, makes, seeded)): (usize, &(&str, &str, &str))| {
        let script = KILLED.replace("HASH", &sum);
        let argv = [
            "sh",
            "-c",
            &script,
            "sh",
            "{out}",
            "{mount:STACK_RESUME}/state",
            makes,
            seeded,
            "{mount:checkpoint0}/state",
            &format!("{{mount:{same}}}/state"),
        ];
        let place = json!({ "backend": backend, "gpus": 0, "max_seconds": 20 });
        let inputs =
            json!({ "STACK_RESUME": "state", "checkpoint0": "state", (same.clone()): "state", "same": "seed" });
        let mut job = json!({ "argv": argv, "inputs": inputs, "starts": 3 });
        if !seeded.is_empty() {
            (job["inputs"]["seed"], job["env"]) = ("seed".into(), json!({ "STACK_RESUME": seeded }));
            job["inputs"]["seeds"] = "seeds".into();
        }
        let file = p.write(&format!("{n}.json"), json!({ "hypothesis": "h", "place": place, "job": job }));
        let out = p.stack(&["run", &file, "--json"]).env("STACK_RESUME", p.path("seed")).output().unwrap();
        answer(&out.stdout)["data"]["run"].as_str().unwrap().to_string()
    };
    let cases = [
        ("local", "made 1", ""),
        ("plain", "made 1", ""),
        ("local", "made 0", ""),
        ("local", "made 1; mkdir 01 001; echo cut > 01/state", ""),
        ("local", "cp -R \"$STACK_RESUME\" 5", "{mount:seed}"),
        ("local", "cp -R \"$STACK_RESUME\" 5", "{mount:seeds}/5"),
        ("local", "mkdir 1; echo cut > 1/state", ""),
    ];
    let runs: Vec<String> = cases.iter().enumerate().map(run).collect();
    for (run, case) in runs.iter().zip(cases) {
        let told = p.end(run);
        let goes_on = case.1.starts_with("made");
        let launches = p.ok(&["why", run])["launches"].as_object().unwrap().len();
        assert_eq!((launches, told["state"] == "succeeded"), (1 + usize::from(goes_on), goes_on), "{case:?}: {told:#}");
        if goes_on {
            let made = p.path(".stack/artifacts").join(told["end"]["output"].as_str().unwrap());
            assert_eq!(
                fs::read_to_string(made.join("told")).unwrap(),
                "whole\n".to_string() + &"given\n".repeat(3),
                "{case:?}"
            );
        } else {
            assert!(told["end"]["reason"].as_str().unwrap().contains("left no new checkpoint"), "{case:?}: {told:#}");
        }
        assert!(!p.path(&format!(".stack/runs/{run}-made")).exists(), "{case:?}");
    }
}

#[test]
fn a_job_pays_for_all_its_starts_and_takes_the_image_of_its_place() {
    let p = Project::new();
    let most = |starts| p.ok(&["plan", &training(&p, "fake", starts, json!({}))])["usd_micro"].as_u64().unwrap();
    assert_eq!(most(3), 3 * most(1));
    let mut job = json!({ "hypothesis": "h", "place": Project::place("fake"), "job": { "argv": ["true"] } });
    job["place"]["image"] = "trainer@sha256:0".into();
    let image = |job: &Value| p.ok(&["plan", &p.write("job.json", job.clone())])["starts"]["launch"]["image"].clone();
    assert_eq!(image(&job), job["place"]["image"]);
    job["place"] = json!({ "backend": "local", "max_seconds": 5, "image": "trainer@sha256:0" });
    assert_eq!(p.call(&["plan", &p.write("job.json", job)])["error"]["code"], "refused");
}

#[test]
fn a_job_does_not_need_the_judge() {
    let p = Project::new();
    fs::write(p.path(".stack/judge.jsonl"), "broken\n").unwrap();
    let job = json!({ "hypothesis": "h", "place": Project::place("fake"), "job": { "argv": ["true"] } });
    assert_eq!(p.ok(&["run", &p.write("job.json", job), "--wait", "30"])["state"], "succeeded");
}

fn lines(path: &Path) -> usize {
    fs::read_to_string(path).unwrap_or_default().lines().count()
}

/// Start a driver for `run` and kill it once `history` has `step` more lines, `times` over.
fn kill(p: &Project, run: &str, history: &str, step: usize, times: usize) {
    let (history, until) = (p.path(".stack").join(history), Instant::now() + Duration::from_secs(30));
    for _ in 0..times {
        let target = lines(&history) + step;
        let mut driver = p.stack(&["work", run]).stderr(Stdio::null()).spawn().unwrap();
        while lines(&history) < target {
            assert!(driver.try_wait().unwrap().is_none() && Instant::now() < until, "{run} did not get that far");
            sleep(Duration::from_millis(1));
        }
        driver.kill().unwrap();
        driver.wait().unwrap();
    }
}

/// The lock of a run. A program that another thread is starting has a copy of the file until it runs, and with it the lock
/// if the file was only closed.
struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.unlock().unwrap();
    }
}

/// Accept an experiment and keep its driver from starting. Dropping the lock lets others start one.
fn held(p: &Project, run: &str) -> Held {
    let lock = OpenOptions::new().create(true).append(true).open(p.path(&format!(".stack/runs/{run}.lock"))).unwrap();
    lock.try_lock().unwrap();
    Held(lock)
}

#[test]
fn a_run_goes_on_wherever_its_driver_is_killed() {
    let cases = [("work.jsonl", 1, 8, "pass"), ("work.jsonl", 4, 3, "pass"), ("judge.jsonl", 1, 1, "void")];
    each(&cases, |p, &(history, step, times, wanted)| {
        p.seal("good", Project::recipe(500, "none"), 200_000);
        let lock = held(p, "r1");
        let recipe = p.write("better.json", Project::recipe(900, "none"));
        let run = p.ok(&["submit", "words", &recipe])["run"].as_str().unwrap().to_string();
        drop(lock);
        kill(p, &run, history, step, times);
        let run = p.end(&run);
        assert_eq!(verdict(&run).0, wanted, "{history} {step}: {run:#}");
        let all = p.ok(&["why", run["run"].as_str().unwrap()]);
        let launches = all["launches"].as_object().unwrap();
        assert!(launches.values().all(|launch| launch["ended"].is_string()), "{launches:#?}");
        let programs = launches.values().filter(|launch| launch["ended"] != "never started").count();
        let started =
            fs::read_dir(p.path("started")).unwrap().filter(|key| key.as_ref().unwrap().path().join("0").exists());
        assert_eq!(started.count(), programs, "{launches:#?}");
        if wanted == "void" {
            let again = p.ok(&["submit", "words", &recipe, "--wait", "60"]);
            assert_eq!(verdict(&again).0, "pass", "{again:#}");
        }
    });
}

/// The lock of a dead driver can live on for a moment in a program that it was starting.
#[test]
fn a_run_gets_a_driver_when_its_last_one_is_gone_and_while_someone_waits() {
    let p = Project::new();
    let job = |why: &str| {
        let job = json!({ "hypothesis": why, "place": Project::place("fake"), "job": { "argv": ["true"] } });
        p.ok(&["run", &p.write("job.json", job)]);
    };
    let mut lock = held(&p, "r2");
    let lock = {
        let first = held(&p, "r1");
        job("one");
        job("two");
        let mut dead = Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        writeln!(lock.0, "{}", dead.id()).unwrap();
        scope(|scope| {
            scope.spawn(|| {
                sleep(Duration::from_millis(2500));
                drop(lock);
            });
            (0..5).for_each(|_| _ = p.ok(&["why", "r2"]));
        });
        first
    };
    let (history, until) = (p.path(".stack/work.jsonl"), Instant::now() + Duration::from_secs(20));
    while !fs::read_to_string(&history).unwrap().contains("\"run_ended\"") {
        assert!(Instant::now() < until, "one command starts a driver: {}", fs::read_to_string(&history).unwrap());
        sleep(Duration::from_millis(20));
    }
    let waits = p.stack(&["status", "r1", "--wait", "20", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    sleep(Duration::from_millis(500));
    drop(lock);
    let told = answer(&waits.wait_with_output().unwrap().stdout)["data"].take();
    assert_eq!(told["state"], "succeeded", "{told:#}");
}

#[test]
fn a_stopped_measurement_does_not_wait_for_the_time_of_its_next_question() {
    let p = Project::new();
    p.write("later.jsonl", json!({ "input": "dev 1 w1", "reference": "w1", "at_ms": 60000 }));
    let measure = json!({ "recipe": Project::recipe(900, "none"), "items": "later.jsonl", "scorer": "exact" });
    let place = json!({ "backend": "fake", "device": "fake", "max_seconds": 90 });
    let file = p.write("later.json", json!({ "hypothesis": "it waits", "place": place, "measure": measure }));
    p.ok(&["run", &file]);
    let until = Instant::now() + Duration::from_secs(20);
    while p.ok(&["status", "r1"])["note"]["asking"] != 1 {
        assert!(Instant::now() < until);
        sleep(Duration::from_millis(50));
    }
    assert_eq!(p.ok(&["stop", "r1"])["state"], "stopped");
    p.quiet();
}

#[test]
fn a_stop_ends_what_runs_and_two_who_ask_the_same_share_one_run() {
    let p = Project::new();
    let serve =
        json!({ "hypothesis": "it serves", "place": Project::place("fake"), "serve": Project::recipe(900, "none") });
    let file = p.write("serve.json", serve);
    let runs: Vec<Value> = scope(|scope| {
        let asked: Vec<_> = (0..4).map(|_| scope.spawn(|| p.ok(&["run", &file])["run"].take())).collect();
        asked.into_iter().map(|run| run.join().unwrap()).collect()
    });
    assert_eq!(runs, ["r1"; 4]);
    let until = Instant::now() + Duration::from_secs(20);
    let url = loop {
        let run = p.ok(&["status", "r1"]);
        if let Some(url) = run["note"]["url"].as_str() {
            break url.to_string();
        }
        assert!(run["end"].is_null() && Instant::now() < until, "{run:#}");
        sleep(Duration::from_millis(50));
    };
    assert!(url.starts_with("http://127.0.0.1:"));
    let stopped = p.ok(&["stop", "r1"]);
    assert_eq!(stopped["state"], "stopped", "{stopped:#}");
    assert_eq!(p.ok(&["run", &file])["run"], "r2", "a stopped run can be asked for again");
    p.ok(&["stop", "r2"]);
    p.quiet();
}

#[test]
fn what_a_job_makes_can_be_measured_and_exams_of_one_family_take_turns() {
    let p = Project::new();
    p.seal("good", Project::recipe(500, "none"), 200_000);
    let argv = ["sh", "-c", "tr 5 9 < {mount:from}/w500 > {out}/w900"];
    let job = json!({ "argv": argv, "inputs": { "from": "w500" } });
    let job = json!({ "hypothesis": "nine is more than five", "place": Project::place("stammers"), "job": job });
    let made = p.ok(&["run", &p.write("job.json", job), "--wait", "30"]);
    let launch = p.ok(&["why", "r1"])["launches"]["main-1"]["handle"].as_str().unwrap().to_string();
    let kept = fs::read_to_string(p.path("started").join(launch).join("kept")).unwrap();
    assert_eq!(made["end"]["output"], kept, "the backend is told what it has: {made:#}");
    let recipe = |fault: &str| json!({ "weights": "r1", "engine": Project::recipe(0, fault)["engine"] });
    let asked = [p.submit(recipe("none")), p.submit(Project::recipe(600, "none"))];
    let ended = asked.map(|run| p.end(&run));
    let attempts = ended.each_ref().map(|run| run["end"]["result"]["attempt"].as_u64().unwrap());
    assert_eq!(attempts.iter().sum::<u64>(), 3, "{ended:#?}");
    assert!(ended.iter().any(|run| verdict(run).0 == "pass"), "{ended:#?}");
    let measure = |parent: Value| {
        let recipe = json!({ "weights": kept, "engine": Project::recipe(0, "none")["engine"] });
        let (measure, place) = (json!({ "recipe": recipe, "items": "dev.jsonl", "scorer": "exact" }), "fake");
        let experiment =
            json!({ "hypothesis": "h", "parent": parent, "place": Project::place(place), "measure": measure });
        p.end(p.ok(&["run", &p.write("named.json", experiment)])["run"].as_str().unwrap());
    };
    let came_from = |run: &str| {
        let told = p.ok(&["why", run])["came_from"].take();
        told.as_array().unwrap().iter().map(|run| run["run"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    measure(Value::Null);
    measure(json!("r4"));
    assert_eq!(came_from("r4"), ["r1"], "the job made its weights, though only their name says so");
    assert_eq!(came_from("r5"), ["r4", "r1"], "each once");
    assert_eq!((came_from("r1"), came_from("r2")), (vec![], vec!["r1".to_string()]));
    p.quiet();
}

/// Two jobs make the same files, and what they made has one name.
#[test]
fn a_run_that_was_named_is_the_one_that_made_the_files() {
    let p = Project::new();
    p.seal("good", Project::recipe(500, "none"), 200_000);
    let made = ["first", "second"].map(|why| {
        let job = json!({ "argv": ["sh", "-c", "echo 900 > {out}/w900"] });
        let job = json!({ "hypothesis": why, "place": Project::place("fake"), "job": job });
        p.end(p.ok(&["run", &p.write("job.json", job)])["run"].as_str().unwrap())["end"]["output"].clone()
    });
    assert_eq!(made[0], made[1]);
    let measure = |weights: &Value| {
        let recipe = json!({ "weights": weights, "engine": Project::recipe(0, "none")["engine"] });
        let measure = json!({ "recipe": recipe, "items": "dev.jsonl", "scorer": "exact" });
        let experiment = json!({ "hypothesis": weights, "place": Project::place("fake"), "measure": measure });
        p.end(p.ok(&["run", &p.write("m.json", experiment)])["run"].as_str().unwrap());
    };
    measure(&json!("r1"));
    measure(&made[0]);
    assert_eq!(verdict(&p.ok(&["submit", "words", "r3", "--wait", "60"])).0, "pass");
    p.ok(&["audit", "words", "--wait", "60"]);
    let came_from = |run: &str| {
        let told = p.ok(&["why", run])["came_from"].take();
        told.as_array().unwrap().iter().map(|run| run["run"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!((came_from("r3"), came_from("r4")), (vec!["r1".to_string()], vec!["r2".to_string()]));
    assert_eq!(
        (came_from("r5"), came_from("r6")),
        (vec!["r3".into(), "r1".into()], vec!["r5".into(), "r1".into(), "r3".into()])
    );
    let origins = |name: &str| p.ok(&["why", name])["origins"].clone();
    assert_eq!((origins("words"), origins("r3")), (Value::Null, Value::Null), "nothing came from the Hub");
    let job = json!({ "argv": ["true"], "inputs": { "x": "r1", "y": "r2" } });
    let job = json!({ "hypothesis": "both", "place": Project::place("fake"), "job": job });
    p.end(p.ok(&["run", &p.write("job.json", job)])["run"].as_str().unwrap());
    assert_eq!(came_from("r7"), ["r1", "r2"], "one name does not hide the other");
}

#[test]
fn the_same_commands_work_over_mcp() {
    let p = Project::new();
    p.seal("good", Project::recipe(500, "none"), 200_000);
    let mut server = p.stack(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let (mut to, mut from) = (server.stdin.take().unwrap(), BufReader::new(server.stdout.take().unwrap()).lines());
    let mut ask = |method: &str, params: Value| {
        writeln!(to, "{}", json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params })).unwrap();
        answer(from.next().unwrap().unwrap().as_bytes())["result"].take()
    };
    let hello = ask("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {} }));
    assert_eq!((&hello["protocolVersion"], &hello["serverInfo"]["name"]), (&json!("2025-06-18"), &json!("stack")));
    let tools = ask("tools/list", json!({}))["tools"].take();
    let names: Vec<&str> = tools.as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["plan", "put", "run", "status", "logs", "submit", "audit", "stop", "why"]);
    let mut call = |tool: &str, arguments: Value| {
        let told = ask("tools/call", json!({ "name": tool, "arguments": arguments }));
        let said = answer(told["content"][0]["text"].as_str().unwrap().as_bytes());
        assert_eq!(told["isError"], said["ok"] == false);
        said
    };
    let recipe = Project::recipe(900, "none");
    let plan = call("submit", json!({ "line": "words", "recipe": recipe, "plan": true }));
    assert_eq!(plan["data"]["starts"]["exam"]["attempt"], 1, "{plan:#}");
    let run = call("submit", json!({ "line": "words", "recipe": recipe }))["data"]["run"].take();
    let ended = call("status", json!({ "name": run, "wait": 50 }))["data"].take();
    assert_eq!(verdict(&ended).0, "pass", "{ended:#}");
    assert_eq!(call("why", json!({ "name": "words" }))["data"]["best"], 1);
    let audit = call("audit", json!({ "line": "words" }))["data"]["run"].take();
    let audited = call("status", json!({ "name": audit, "wait": 50 }))["data"].take();
    assert_eq!(verdict(&audited).0, "pass", "{audited:#}");
    assert_eq!(call("stop", json!({ "name": "r9" }))["error"]["code"], "run_unknown");
    assert_eq!(call("grant", json!({}))["error"]["code"], "usage");
    assert_eq!(call("plan", json!({ "experiment": "-" }))["error"]["code"], "io", "its input is the connection");
    let zombies = || {
        let all = Command::new("ps").args(["-A", "-o", "ppid=,stat="]).output().unwrap().stdout;
        let all = String::from_utf8(all).unwrap();
        let mine = |line: &&str| line.trim().starts_with(&format!("{} ", server.id())) && line.contains('Z');
        all.lines().filter(mine).count()
    };
    let until = Instant::now() + Duration::from_secs(10);
    while zombies() > 0 {
        assert!(Instant::now() < until, "it does not wait for the drivers it started");
        sleep(Duration::from_millis(20));
    }
    drop(to);
    assert!(server.wait().unwrap().success());
}

const MODEL: [(&str, &str); 4] = [
    ("good/config.json", "{}"),
    ("good/model.safetensors", "large"),
    ("good/more/a b.gguf", "one"),
    ("good/more/deep/\u{e9}.txt", "two"),
];

/// Accept a job as `r1` on the backend that has a `hub`, do `meanwhile`, and wait for its end.
fn accepted(p: &Project, job: Value, seconds: u64, meanwhile: impl FnOnce()) -> Value {
    fs::write(p.path("hub"), "").unwrap();
    let lock = held(p, "r1");
    let place = json!({ "backend": "fake", "gpus": 0, "max_seconds": seconds });
    p.ok(&["run", &p.write("job.json", json!({ "hypothesis": "h", "place": place, "job": job }))]);
    meanwhile();
    drop(lock);
    p.end("r1")
}

/// The launches of a run by their names.
fn launches(p: &Project, run: &str) -> Vec<String> {
    p.ok(&["why", run])["launches"].as_object().unwrap().keys().cloned().collect()
}

#[test]
fn a_run_gets_its_files_from_where_they_were_when_it_was_accepted_and_says_so_ever_after() {
    let p = Project::new();
    let at = p.hub(&[("good/m.gguf", "1"), ("moreover/m.gguf", "1")]);
    let model = p.ok(&["put", "at-hub/org/good"])["artifact"].clone();
    let origins = |run: &str| p.ok(&["why", run])["origins"].clone();
    let put = |repo: &str| assert_eq!(p.ok(&["put", &at(repo)])["origin"], json!(at(repo)));
    let job = json!({ "argv": ["ls", "{mount:m}/m.gguf"], "inputs": { "m": model } });
    let run = accepted(&p, job.clone(), 20, || put("good"));
    assert_eq!((&run["state"], launches(&p, "r1")), (&json!("succeeded"), vec!["main-1".into()]), "{run:#}");
    fs::rename(p.path(".stack/artifacts").join(model.as_str().unwrap()), p.path("gone")).unwrap();
    for (run, backend) in [("r2", "fake"), ("r3", "local")] {
        put("good");
        let lock = held(&p, run);
        let place = json!({ "backend": backend, "gpus": 0, "max_seconds": 21 });
        p.ok(&["run", &p.write("job.json", json!({ "hypothesis": "h", "place": place, "job": job }))]);
        put("moreover");
        drop(lock);
        assert_eq!((&p.end(run)["state"], p.has(&model)), (&json!("succeeded"), backend == "local"));
        let bring = p.asked().into_iter().filter(|path| path.contains("/large/")).collect::<Vec<_>>();
        assert!(bring.len() == 1 && bring[0].contains("/good/"), "{bring:?}");
        assert_eq!(origins(run), json!({ (model.as_str().unwrap()): at("good") }));
    }
    assert!(origins("r1").is_null());
}

#[test]
fn a_checkpoint_from_the_hub_that_a_job_only_copied_is_no_progress() {
    let p = Project::new();
    let done = format!("{}  state\n", stack::hash::sha256(b"whole\n"));
    let at = p.hub(&[("good/old/state", "whole\n"), ("good/old/DONE", &done), ("good/new/note", "none")]);
    let seed = p.ok(&["put", &at("good")])["artifact"].clone();
    let script = "mkdir -p {out}/ckpt; cp -R $STACK_RESUME {out}/ckpt/5; sleep 9";
    let env = json!({ "STACK_RESUME": "{mount:seed}/./new/../old/" });
    let job = json!({ "argv": ["sh", "-ec", script], "inputs": { "seed": seed }, "env": env, "starts": 2 });
    let run = accepted(&p, job, 1, || ());
    assert!(run["end"]["reason"].as_str().unwrap().contains("left no new checkpoint"), "{run:#}");
    assert_eq!(launches(&p, "r1").len(), 2);
}

#[test]
fn files_that_a_backend_lost_go_there_from_here_or_the_run_says_so_and_nothing_is_paid_twice() {
    for here in [true, false] {
        let p = Project::new();
        let at = p.hub(&[("good/m.gguf", "1")]);
        let model = p.ok(&["put", &at("good")])["artifact"].clone();
        if here {
            p.ok(&["put", "at-hub/org/good"]);
        }
        let done = format!("{}  state", stack::hash::sha256(b"1"));
        let lose = format!("rm -r {}/*-hub-*/0/kept {0}/*-hub-*/0/out", p.path("started").display());
        let script = format!(
            "[ $(cat {{mount:model}}/m.gguf) = 1 ]; [ -z \"$STACK_RESUME\" ] || exit 0; {lose}; mkdir -p {{out}}/ckpt/1; \
             cd {{out}}/ckpt/1; printf 1 > state; echo '{done}' > DONE; sleep 9"
        );
        let job = json!({ "argv": ["sh", "-ec", script], "inputs": { "model": model }, "starts": 2 });
        let run = accepted(&p, job, 1, || ());
        assert_eq!(run["state"], if here { "succeeded" } else { "failed" }, "{run:#}");
        assert!(here || run["end"]["reason"].as_str().unwrap().starts_with("files_lost"), "{run:#}");
        let brought = launches(&p, "r1").iter().filter(|name| name.starts_with("hub-")).count();
        assert_eq!((brought, launches(&p, "r1").len()), (1, if here { 3 } else { 2 }));
    }
}

#[test]
fn a_checkpoint_that_a_job_made_goes_to_the_backend_from_here_also_if_the_hub_has_it() {
    let p = Project::new();
    let done = format!("{}  state\n", stack::hash::sha256(b"whole\n"));
    let at = p.hub(&[("good/state", "whole\n"), ("good/DONE", &done)]);
    let same = p.ok(&["put", &at("good")])["artifact"].clone();
    let script = format!(
        "if [ -n \"$STACK_RESUME\" ]; then grep whole $STACK_RESUME/state; exit; fi
         mkdir -p {{out}}/ckpt/5; cd {{out}}/ckpt/5; echo whole > state; printf '{done}' > DONE; sleep 9"
    );
    let run = accepted(&p, json!({ "argv": ["sh", "-ec", script], "starts": 2 }), 1, || ());
    assert_eq!((&run["state"], p.has(&same)), (&json!("succeeded"), true), "{run:#}");
    assert_eq!(launches(&p, "r1"), ["main-1", "main-from-5-1"]);
}

#[test]
fn files_that_are_here_go_to_a_backend_that_refuses_the_launch_for_the_hub() {
    for here in [true, false] {
        let p = Project::new();
        let at = p.hub(&[("good/m.gguf", "1")]);
        let model = p.ok(&["put", &at("good")])["artifact"].clone();
        if here {
            p.ok(&["put", "at-hub/org/good"]);
        }
        p.first_at_the_fake(
            r#"case "$asked" in *'"op":"submit"'*) case "$asked" in *-hub-*)
            echo '{"refuse":{"code":"no_capacity","why":"no CPU is free"}}'; exit;; esac;; esac"#,
        );
        let job = json!({ "argv": ["cat", "{mount:m}/m.gguf"], "inputs": { "m": model } });
        let run = accepted(&p, job, 20, || ());
        assert_eq!(run["state"], if here { "succeeded" } else { "failed" }, "{run:#}");
        assert!(here || run["end"]["reason"].as_str().unwrap().contains("no CPU is free"), "{run:#}");
    }
}

#[test]
fn what_a_job_made_is_copied_by_the_next_driver_also_if_its_input_is_lost_meanwhile() {
    let p = Project::new();
    let at = p.hub(&[("good/m.gguf", "1")]);
    let model = p.ok(&["put", &at("good")])["artifact"].clone();
    let paused = p.path("paused");
    let mark = paused.display();
    let pause =
        format!(r#"case "$asked" in *'"op":"fetch"'*) [ -e '{mark}' ] || {{ touch '{mark}'; sleep 10; }};; esac"#);
    p.first_at_the_fake(&pause);
    fs::write(p.path("hub"), "").unwrap();
    let lock = held(&p, "r1");
    let job = json!({ "argv": ["sh", "-ec", "cat {mount:m}/m.gguf > {out}/made"], "inputs": { "m": model } });
    let place = json!({ "backend": "fake", "gpus": 0, "max_seconds": 20 });
    p.ok(&["run", &p.write("job.json", json!({ "hypothesis": "h", "place": place, "job": job }))]);
    drop(lock);
    let mut driver = p.stack(&["work", "r1"]).spawn().unwrap();
    until("the question for the output", || paused.exists());
    driver.kill().unwrap();
    driver.wait().unwrap();
    let handle =
        p.ok(&["why", "r1"])["launches"].as_object().unwrap().iter().find_map(|(name, launch)| {
            name.starts_with("hub-").then(|| launch["handle"].as_str().unwrap().to_string())
        });
    let brought = p.path("started").join(handle.unwrap());
    fs::remove_file(brought.join("kept")).unwrap();
    fs::remove_dir_all(brought.join("out")).unwrap();
    let run = p.end("r1");
    assert_eq!((&run["state"], launches(&p, "r1").len()), (&json!("succeeded"), 2), "{run:#}");
}

#[test]
fn an_exam_goes_on_with_what_a_dead_driver_had_begun_to_bring_from_the_hub() {
    let p = Project::new();
    p.together(true);
    let at = p.hub(&[("breaks/w900.gguf", "900")]);
    fs::write(p.path("hub"), "").unwrap();
    p.seal("good", Project::recipe(500, "none"), 100000);
    let mut recipe = Project::recipe(900, "none");
    recipe["weights"] = p.ok(&["put", &at("breaks")])["artifact"].clone();
    let lock = held(&p, "r1");
    p.submit(recipe);
    drop(lock);
    let mut driver = p.stack(&["work", "r1"]).spawn().unwrap();
    let asked = || fs::read_to_string(p.path("at-hub/asked")).unwrap_or_default();
    until("a download that broke off", || asked().contains("/large/"));
    driver.kill().unwrap();
    driver.wait().unwrap();
    let run = p.end("r1");
    assert_eq!(verdict(&run).0, "pass", "{run:#}");
}

#[test]
fn a_candidate_whose_files_vanish_during_its_exam_does_not_pass() {
    for (hold, at) in [("hold-items", "2"), ("hold-score", "1")] {
        let p = Project::new();
        p.together(true);
        fs::write(p.path("hub"), "").unwrap();
        p.seal_with(json!({ "program": "questions" }), "good", Project::recipe(500, "none"), 100000);
        let model = p.ok(&["put", "w900"])["artifact"].clone();
        fs::write(p.path("calls-items"), "").unwrap();
        fs::write(p.path(hold), at).unwrap();
        let run = p.submit(Project::recipe(900, "none"));
        p.hanging(&run);
        fs::rename(p.path(".stack/artifacts").join(model.as_str().unwrap()), p.path("gone")).unwrap();
        fs::remove_file(p.path(hold)).unwrap();
        assert_eq!(verdict(&p.end(&run)), ("fail", "unverified"), "{hold}");
    }
}

#[test]
#[cfg(target_os = "macos")]
fn files_that_a_disk_cannot_tell_apart_do_not_run_under_the_name_of_others() {
    let p = Project::new();
    let at = p.hub(&[("folded/Base/a", "1"), ("folded/Base/b", "2")]);
    let model = p.ok(&["put", &at("folded")])["artifact"].clone();
    let run = p.reads("local", &model, "ls");
    assert!(run["state"] == "failed" && run["end"]["reason"].as_str().unwrap().contains("on this disk"), "{run:#}");
}

#[test]
fn files_at_the_hub_have_the_name_they_would_get_from_a_directory_and_large_ones_stay_there() {
    let p = Project::new();
    let plain = [("plain/a", "a"), ("plain/b", "b"), ("plain/c", "c")];
    let at = p.hub(&[&MODEL[..], &plain].concat());
    let good = at("good");
    for (origin, path, large) in [
        (good.clone(), "at-hub/org/good", 2),
        (good.clone() + "/more/", "at-hub/org/good/more", 1),
        (good.clone() + "/more/a b.gguf", "at-hub/org/good/more/a b.gguf", 1),
        (at("plain"), "at-hub/org/plain", 0),
    ] {
        let there = p.ok(&["put", &origin]);
        assert_eq!((&there["origin"], p.has(&there["artifact"])), (&json!(origin), false));
        let read = p.asked().into_iter().filter(|path| path.contains("gguf") || path.contains("safetensors")).count();
        assert_eq!(read, 0, "of {large} large files the Hub knows the sha256");
        let here = p.ok(&["put", path]);
        assert_eq!((&here["artifact"], &here["bytes"]), (&there["artifact"], &there["bytes"]), "{origin}");
    }
}

#[test]
fn files_at_the_hub_come_here_when_something_here_needs_them_and_only_once() {
    let p = Project::new();
    let at = p.hub(&[&MODEL[..], &[("breaks/model.gguf", "it goes on from here")]].concat());
    for (repo, script) in
        [("good", "[ $(cat model.safetensors) = large ]"), ("breaks", "grep 'on from here' model.gguf")]
    {
        let model = p.ok(&["put", &at(repo)])["artifact"].clone();
        assert!(!p.has(&model));
        let run = p.reads("local", &at(repo).into(), script);
        assert_eq!((&run["state"], p.has(&model)), (&json!("succeeded"), true), "{run:#}");
        let why = p.ok(&["why", run["run"].as_str().unwrap()]);
        assert_eq!(why["origins"], json!({ (model.as_str().unwrap()): at(repo) }));
        p.asked();
        assert_eq!(p.reads("local", &model, "ls")["state"], "succeeded");
        assert_eq!(p.asked(), [""; 0]);
        fs::write(p.path(".stack/artifacts").join(model.as_str().unwrap()).join("more.txt"), "").unwrap();
        assert_eq!(p.call(&["put", &at(repo)])["error"]["code"], "artifact_changed");
    }
}

#[test]
fn a_backend_gets_files_from_the_hub_by_a_launch_of_their_own_and_they_never_come_here() {
    let p = Project::new();
    let at = p.hub(&MODEL);
    fs::write(p.path("hub"), "").unwrap();
    let model = p.ok(&["put", &at("good")])["artifact"].clone();
    let bring = format!("hub-{}-1", &model.as_str().unwrap()[..8]);
    let run = p.reads("fake", &model, "[ $(cat model.safetensors) = large ]");
    assert_eq!((&run["state"], &run["usd_micro"]), (&json!("succeeded"), &json!(20)), "{run:#}");
    let why = p.ok(&["why", run["run"].as_str().unwrap()]);
    assert_eq!((why["launches"][&bring]["ended"].clone(), &why["reserved_usd_micro"]), (json!("exit 0"), &json!(6200)));
    p.asked();
    let again = p.reads("fake", &model, "ls");
    assert_eq!((&again["state"], &again["usd_micro"]), (&json!("succeeded"), &json!(10)), "it has them now");
    assert_eq!((p.asked(), p.has(&model)), (vec![], false));
}

#[test]
fn what_brings_files_from_the_hub_to_modal_is_in_the_price_and_fits_into_a_launch_there() {
    let p = Project::new();
    let at = p.hub(&MODEL);
    let model = p.ok(&["put", &at("good")])["artifact"].clone();
    let job = json!({ "argv": ["ls"], "inputs": { "model": model } });
    let place = json!({ "backend": "modal", "gpus": 0, "max_seconds": 100 });
    p.script("bin/uv", "#!/bin/sh\n[ \"$1 $2 $3\" = \"run --quiet --script\" ] && exec python3 -I \"$4\"\n");
    let path = format!("{}:{}", p.path("bin").display(), std::env::var("PATH").unwrap());
    let file = p.write("job.json", json!({ "hypothesis": "h", "place": place, "job": job }));
    let plan = p.stack(&["--json", "plan", &file]).env("PATH", path).output().unwrap();
    let plan = answer(&plan.stdout)["data"].take();
    let price = |seconds: u64| (seconds * (2 * 3942 + 4 * 667)).div_ceil(100);
    assert_eq!(plan["starts"]["from_hub"], json!({ (model.as_str().unwrap()): price(670) }));
    assert_eq!(plan["usd_micro"], price(670) + price(170));
    let program = fs::metadata(format!("{REPO}/adapters/hub.py")).unwrap().len();
    assert!(program < 60_000, "Modal takes 65536 bytes of arguments");
}

#[test]
fn a_driver_that_dies_while_files_come_from_the_hub_is_followed_by_one_that_brings_them_once() {
    let p = Project::new();
    let at = p.hub(&MODEL);
    fs::write(p.path("hub"), "").unwrap();
    let model = p.ok(&["put", &at("good")])["artifact"].clone();
    let lock = held(&p, "r1");
    let job = json!({ "argv": ["ls", "{mount:model}/model.safetensors"], "inputs": { "model": model } });
    let place = json!({ "backend": "fake", "gpus": 0, "max_seconds": 20 });
    p.ok(&["run", &p.write("job.json", json!({ "hypothesis": "h", "place": place, "job": job }))]);
    drop(lock);
    let mut driver = p.stack(&["work", "r1"]).spawn().unwrap();
    until("the launch that brings the files", || p.ok(&["why", "r1"])["launches"].to_string().contains("handle"));
    driver.kill().unwrap();
    driver.wait().unwrap();
    let run = p.end("r1");
    let launches = p.ok(&["why", "r1"])["launches"].as_object().unwrap().len();
    assert_eq!((&run["state"], launches), (&json!("succeeded"), 2), "{run:#}");
}

#[test]
fn files_that_are_not_what_the_hub_listed_get_no_name() {
    let p = Project::new();
    let at = p.hub(&[("wrong/model.gguf", "weights")]);
    let model = p.ok(&["put", &at("wrong")])["artifact"].clone();
    for backend in ["local", "fake"] {
        if backend == "fake" {
            fs::write(p.path("hub"), "").unwrap();
        }
        let run = p.reads(backend, &model, "ls");
        let why = run["end"]["reason"].as_str().unwrap();
        assert!(run["state"] == "failed" && why.contains("model.gguf is not what the Hub lists"), "{why}");
        assert!(!p.has(&model));
    }
    let left = fs::read_dir(p.path(".stack/artifacts")).unwrap().flatten().filter(|file| file.path().is_dir()).count();
    assert_eq!(left, 0);
}

#[test]
fn what_the_hub_does_not_give_to_everybody_is_refused_with_the_reason() {
    let p = Project::new();
    let at = p.hub(&[("good/a", "1"), ("gated/a.gguf", "1"), ("private/a", "1"), ("moved/a", "1")]);
    let refused = |origin: &str, why: &str| {
        let told = p.call(&["put", origin]);
        let said = told["error"]["message"].as_str().unwrap_or_default();
        assert!(told["error"]["code"] == "refused" && said.contains(why), "{origin}: {told:#}");
    };
    for branch in
        ["hf://org/good", "hf://org/good@main", "hf://org/good@ccccccc", "hf://good@main", "hf://../good@main"]
    {
        refused(branch, "all 40 digits of the commit");
    }
    refused(&at("good").replace('c', "0"), "does not have this commit");
    refused(&at("moved"), "is not a commit");
    refused(&at("gated"), "is gated");
    refused(&at("private"), "private, gated or not there");
    refused(&at("nowhere"), "private, gated or not there");
    refused(&(at("good") + "/b"), "has no b");
    fs::write(p.path("hub-port"), "1").unwrap();
    refused(&at("good"), "could not be read from the Hub");
}

#[test]
fn a_candidate_from_the_hub_has_its_exam_without_its_files_here() {
    let p = Project::new();
    let at = p.hub(&[("good/w900.gguf", "900")]);
    fs::write(p.path("hub"), "").unwrap();
    p.seal("good", Project::recipe(500, "none"), 100000);
    let model = p.ok(&["put", &at("good")])["artifact"].clone();
    let mut recipe = Project::recipe(900, "none");
    recipe["weights"] = model.clone();
    let run = p.end(&p.submit(recipe));
    assert_eq!((verdict(&run).0, p.has(&model)), ("pass", false), "{run:#}");
    assert_eq!(p.ok(&["why", "words"])["origins"], json!({ (model.as_str().unwrap()): at("good") }));
}

#[test]
fn an_exam_whose_rival_changed_takes_what_the_backend_has_and_brings_nothing_here() {
    let p = Project::new();
    let at = p.hub(&[("good/w900.gguf", "900")]);
    fs::write(p.path("hub"), "").unwrap();
    p.seal("good", Project::recipe(500, "none"), 100_000);
    let waits = held(&p, "r1");
    p.submit(Project::recipe(600, "none"));
    let mut better = Project::recipe(900, "none");
    better["weights"] = p.ok(&["put", &at("good")])["artifact"].clone();
    let won = p.end(&p.submit(better));
    assert_eq!(won["end"]["result"]["kept_as"], 1, "{won:#}");
    p.asked();
    drop(waits);
    assert_eq!(verdict(&p.end("r1")).0, "fail");
    assert_eq!(p.asked(), [""; 0]);
}

#[test]
fn questions_that_are_gone_come_again_from_where_the_run_was_accepted_with_them() {
    let p = Project::new();
    let questions = fs::read_to_string(p.path("dev.jsonl")).unwrap();
    let at = p.hub(&[("first/dev.jsonl", &questions), ("later/dev.jsonl", &questions)]);
    let items = p.ok(&["put", &at("first")])["artifact"].clone();
    let waits = held(&p, "r1");
    let measure = json!({ "recipe": Project::recipe(900, "none"), "items": items, "scorer": "exact" });
    let asked = json!({ "hypothesis": "h", "place": Project::place("fake"), "measure": measure });
    p.ok(&["run", &p.write("run.json", asked)]);
    p.ok(&["put", &at("later")]);
    fs::rename(p.path(".stack/artifacts").join(items.as_str().unwrap()), p.path("gone")).unwrap();
    p.asked();
    drop(waits);
    assert_eq!(p.end("r1")["state"], "succeeded");
    let asked = p.asked();
    assert!(asked.iter().any(|path| path.contains("/first/")), "{asked:?}");
    assert!(!asked.iter().any(|path| path.contains("/later/")), "{asked:?}");
}

/// The files that a run made are at the Hub too. Who names the run gets them from where it was accepted with them.
#[test]
fn a_run_that_was_named_changes_nothing_about_where_its_files_come_from() {
    let p = Project::new();
    let at = p.hub(&[("first/w", "900"), ("later/w", "900")]);
    let job = json!({ "argv": ["sh", "-c", "printf 900 > {out}/w"] });
    let job = json!({ "hypothesis": "h", "place": Project::place("fake"), "job": job });
    let made = p.end(p.ok(&["run", &p.write("job.json", job)])["run"].as_str().unwrap())["end"]["output"].clone();
    assert_eq!(p.ok(&["put", &at("first")])["artifact"], made);
    let waits = held(&p, "r2");
    let job = json!({ "argv": ["cat", "{mount:w}/w"], "inputs": { "w": "r1" } });
    let job = json!({ "hypothesis": "h", "place": Project::place("fake"), "job": job });
    p.ok(&["run", &p.write("job.json", job)]);
    p.ok(&["put", &at("later")]);
    fs::rename(p.path(".stack/artifacts").join(made.as_str().unwrap()), p.path("gone")).unwrap();
    p.asked();
    drop(waits);
    assert_eq!(p.end("r2")["state"], "succeeded");
    let asked = p.asked();
    assert!(asked.iter().any(|path| path.contains("/first/")), "{asked:?}");
    assert!(!asked.iter().any(|path| path.contains("/later/")), "{asked:?}");
    let told = p.ok(&["why", "r2"]);
    assert_eq!((&told["came_from"][0]["run"], &told["named"]), (&json!("r1"), &json!({ "r1": made })));
}

#[test]
#[ignore = "it asks the real Hub for 13 MB"]
fn the_real_hub_gives_what_it_lists() {
    let p = Project::new();
    let origin = "hf://hf-internal-testing/tiny-random-gpt2@71034c5d8bde858ff824298bdedc65515b97d2b9";
    let mut put = p.stack(&["--json", "put", origin]);
    let model = answer(&put.env_remove("STACK_HUB").output().unwrap().stdout)["data"]["artifact"].clone();
    let job = json!({ "argv": ["ls", "{mount:model}/model.safetensors"], "inputs": { "model": model } });
    let place = json!({ "backend": "local", "gpus": 0, "max_seconds": 20 });
    let name = p.write("job.json", json!({ "hypothesis": "h", "place": place, "job": job }));
    assert!(p.stack(&["run", &name]).env_remove("STACK_HUB").status().unwrap().success());
    assert_eq!((&p.end("r1")["state"], p.has(&model)), (&json!("succeeded"), true));
}
