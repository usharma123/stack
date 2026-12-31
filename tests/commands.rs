//! What a command answers when something is wrong with what it was given, and what a script learns from it.

use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::net::UdpSocket;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const REPO: &str = env!("CARGO_MANIFEST_DIR");

struct Project(tempfile::TempDir);

impl Project {
    /// The files of `examples/parity`, which needs no model, with two questions to practise on.
    fn new() -> Self {
        let project = Self(tempfile::tempdir().unwrap());
        for file in fs::read_dir(format!("{REPO}/examples/parity")).unwrap() {
            let file = file.unwrap();
            fs::copy(file.path(), project.0.path().join(file.file_name())).unwrap();
        }
        project.write("skill.txt", 500).write("better.txt", 900);
        project.write("dev.jsonl", "{\"input\": \"Is 1 even or odd?\", \"reference\": \"odd\"}\n");
        project.ok(&["init"]);
        project
    }

    fn write(&self, name: &str, text: impl ToString) -> &Self {
        fs::write(self.0.path().join(name), text.to_string()).unwrap();
        self
    }

    fn program(&self, name: &str, text: &str) -> &Self {
        self.write(name, format!("#!/usr/bin/env python3\n{text}"));
        let may = fs::metadata(self.0.path().join("parity.py")).unwrap().permissions();
        fs::set_permissions(self.0.path().join(name), may).unwrap();
        self
    }

    /// Seal the example's policy with `change`, for this machine. Any candidate that is no worse can take its exam.
    fn seal(&self, change: Value) -> Value {
        let mut policy: Value = serde_json::from_slice(&fs::read(self.0.path().join("policy.json")).unwrap()).unwrap();
        policy["place"]["backend"] = "local".into();
        policy.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        self.write("sealed.json", policy).ok(&["seal", "sealed.json"])
    }

    fn stack(&self, args: &[&str]) -> Command {
        let mut stack = Command::new(env!("CARGO_BIN_EXE_stack"));
        stack.args(args).current_dir(&self.0).env_remove("STACK_HOME").env_remove("STACK_AGENT");
        stack
    }

    /// The model that answers for the run `r1`, once one does.
    fn active(&self) -> Value {
        let look = |_| {
            std::thread::sleep(Duration::from_millis(10));
            self.ok(&["status", "r1"]).get("active").cloned()
        };
        (0..500).find_map(look).expect("its engine answers")
    }

    /// The exit code and the answer.
    fn call(&self, args: &[&str]) -> (i32, Value) {
        let out = self.stack(&[args, &["--json"]].concat()).output().unwrap();
        let told = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {out:?}"));
        (out.status.code().unwrap(), told)
    }

    fn ok(&self, args: &[&str]) -> Value {
        let (_, mut told) = self.call(args);
        assert_eq!(told["ok"], true, "{args:?}: {told:#}");
        told["data"].take()
    }

    fn refused(&self, args: &[&str]) -> (i32, String, String) {
        let (code, told) = self.call(args);
        let text = |field: &str| told["error"][field].as_str().unwrap_or_default().to_string();
        assert_eq!(told["ok"], false, "{args:?}: {told:#}");
        (code, text("code"), text("message") + " " + &text("hint"))
    }
}

fn job(argv: &[&str]) -> Value {
    json!({ "hypothesis": "h", "place": { "backend": "local", "gpus": 0, "max_seconds": 9 }, "job": { "argv": argv } })
}

#[test]
fn a_mistake_is_named_before_anything_starts() {
    let p = Project::new();
    let first = fs::read_to_string(p.0.path().join("first.json")).unwrap();
    p.write("typo.json", first.replace("rules.py", "mxl"));
    let (_, code, why) = p.refused(&["run", "typo.json"]);
    assert!(code == "path_unknown" && why.contains("mxl") && why.contains("mlx, llamacpp"), "{code}: {why}");

    let mut orphan = job(&["true"]);
    orphan["parent"] = "r9".into();
    p.write("orphan.json", orphan);
    assert_eq!(p.refused(&["plan", "orphan.json"]).1, "run_unknown");
    let mut orphan = job(&["true"]);
    orphan["job"]["inputs"] = json!({ "a": "r9", "b": "even.txt" });
    p.write("orphan.json", orphan);
    let stored = || fs::read_dir(p.0.path().join(".stack/artifacts")).unwrap().count();
    let before = stored();
    assert_eq!((&p.refused(&["plan", "orphan.json"]).1[..], stored()), ("run_unknown", before), "nothing is stored");
    assert_eq!(p.refused(&["why", "nobody"]).1, "name_unknown");
    let (exit, code, why) = p.refused(&["run", "--bogus"]);
    assert!((exit, &code[..]) == (2, "usage") && why.contains("--bogus"), "{exit} {code}: {why}");
    for (command, old) in [("down", true), ("dwon", false)] {
        let told = p.stack(&[command, "--json"]).output().unwrap().stdout;
        let told: Value = serde_json::from_slice(&told).unwrap();
        assert_eq!(told["error"]["hint"].to_string().contains("stack@0.3.1"), old, "{told}");
        let out = p.stack(&[command]).output().unwrap();
        assert_eq!(String::from_utf8(out.stderr).unwrap().contains("stack@0.3.1"), old, "{command}");
        assert_eq!(out.status.code(), Some(2));
    }

    p.write("bad.jsonl", "no JSON").program("bad.py", "raise SystemExit('broken')");
    p.write("bad.json", first.replace("dev.jsonl", "bad.jsonl"));
    assert_eq!(p.refused(&["plan", "bad.json"]).1, "items_invalid");
    p.write("late.jsonl", r#"{"input": "4", "reference": "even", "at_ms": 3600000}"#);
    p.write("late.json", first.replace("dev.jsonl", "late.jsonl"));
    let (_, code, why) = p.refused(&["plan", "late.json"]);
    assert!(code == "experiment_invalid" && why.contains("3600000 ms"), "{code}: {why}");
    p.write("bad.json", first.replace("last_word.py", "dev.jsonl"));
    assert_eq!(p.refused(&["plan", "bad.json"]).1, "artifact_invalid");
    for (pool, scorer, wanted) in [
        (json!({ "items": "bad.jsonl" }), json!("exact"), "items_invalid"),
        (json!({ "generator": "bad.py" }), json!("exact"), "adapter_failed"),
        (json!({ "generator": "parity.py" }), json!({ "program": "bad.py" }), "adapter_failed"),
    ] {
        p.write("bad.json", json!({ "pool": pool, "scorer": scorer }));
        assert_eq!(p.refused(&["seal", "bad.json"]).1, wanted, "{pool} {scorer}");
    }
}

#[test]
fn a_script_can_go_by_the_exit_code() {
    let p = Project::new();
    p.write("good.json", job(&["true"])).write("bad.json", job(&["false"])).write("long.json", job(&["sleep", "8"]));
    assert_eq!(p.call(&["run", "bad.json"]).0, 0, "it was started");
    assert_eq!(p.call(&["run", "good.json", "--wait", "20"]).0, 0);
    assert_eq!(p.call(&["run", "long.json", "--wait", "1"]).0, 1, "it goes on");
    assert_eq!(p.call(&["status", "r1", "--wait", "20"]).0, 1, "it failed");
    assert_eq!(p.call(&["status", "r1"]).0, 0, "the question was answered");
    assert_eq!(p.call(&["status", "r1", "--wait", "0"]).0, 1, "asked about the run and not to wait");
    p.ok(&["stop", "r3"]);
    p.seal(json!({}));
    p.write("worse.txt", ". => It is odd.\n")
        .write("worse.json", json!({ "weights": "worse.txt", "engine": { "adapter": "rules.py" } }));
    let (exit, told) = p.call(&["submit", "parity", "worse.json", "--wait", "30"]);
    assert_eq!((exit, &told["data"]["state"]), (1, &json!("succeeded")), "it failed the exam: {told:#}");

    let mut mcp = p.stack(&["mcp", "--json"]);
    let mut mcp = mcp.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    mcp.stdin.take().unwrap().write_all(b"{\"jsonrpc\": \"2.0\", \"id\": 1, \"method\": \"ping\"}\n").unwrap();
    let said = String::from_utf8(mcp.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(said.lines().count(), 1, "one answer to one message: {said}");

    let gone = "{ sleep 0.2; \"$0\" status; echo $? > code; } | true";
    let ran = Command::new("sh").args(["-c", gone, env!("CARGO_BIN_EXE_stack")]).current_dir(&p.0).output().unwrap();
    assert!(ran.stderr.is_empty(), "{ran:?}");
    assert_eq!(fs::read_to_string(p.0.path().join("code")).unwrap(), "0\n");
}

#[test]
fn a_measurement_says_what_was_wrong_with_answers_that_did_not_come_whole() {
    let p = Project::new();
    p.write(
        "dev.jsonl",
        (0..9).map(|n| format!("{{\"input\": \"say {n}\", \"reference\": \"{n}\"}}\n")).collect::<String>(),
    );
    for (n, (fault, wanted)) in [
        ("none", ""),
        ("refuses", "500 Internal Server Error: {}"),
        ("garbage", "it ended before the answer was whole"),
        ("no_usage", "the engine did not say how many tokens it wrote"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut first: Value = serde_json::from_slice(&fs::read(p.0.path().join("first.json")).unwrap()).unwrap();
        first["place"]["backend"] = "local".into();
        first["measure"]["recipe"] = fake(json!({}));
        first["measure"]["recipe"]["engine"]["options"] = json!({ "fault": fault });
        p.write("faulty.json", first);
        let faults = p.ok(&["run", "faulty.json", "--wait", "30"])["end"]["result"]["faults"].take();
        let count = [Value::Null, json!(1), json!(1), json!(9)][n].clone();
        assert_eq!((&faults["count"], faults["first"].as_str().unwrap_or("")), (&count, wanted), "{fault}: {faults:#}");
    }
}

#[test]
fn what_a_program_prints_can_be_read_while_it_runs_and_after_it_but_not_that_of_an_exam() {
    let p = Project::new();
    p.write("job.json", job(&["sh", "-c", "echo step 1; echo step 2 >&2; exec sleep 8"])).ok(&["run", "job.json"]);
    let printed = |args: &[&str]| p.ok(&[&["logs", "r1"], args].concat())["main-1"].clone();
    let until = Instant::now() + Duration::from_secs(5);
    while printed(&[]) != "step 1\nstep 2\n" {
        assert!(Instant::now() < until, "{:#}", printed(&[]));
    }
    p.ok(&["stop", "r1"]);
    assert_eq!(printed(&["--bytes", "3"]), " 2\n");
    p.seal(json!({}));
    p.write("other.json", json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    p.ok(&["submit", "parity", "other.json"]);
    assert_eq!(p.refused(&["logs", "r2"]).1, "exam_hidden");
    p.ok(&["stop", "r2"]);
}

/// A recipe of the fake engine, whose option `ctx` is 4096 if nobody sets it.
fn fake(more: Value) -> Value {
    let mut recipe =
        json!({ "weights": "skill.txt", "engine": { "adapter": format!("{REPO}/adapters/tests/fakes/engine.py") } });
    recipe.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    recipe
}

#[test]
fn a_candidate_changes_something_and_only_what_it_may() {
    let p = Project::new();
    p.seal(json!({ "anchor": fake(json!({})) }));
    let options = |ctx: u32, weights: &str| {
        let mut recipe = fake(json!({ "weights": weights }));
        recipe["engine"]["options"] = json!({ "ctx": ctx });
        recipe
    };
    p.write("same.json", fake(json!({}))).write("default.json", options(4096, "skill.txt"));
    p.write("other.json", options(4096, "better.txt")).write("ctx.json", options(2048, "better.txt"));
    let submit = |file: &str| p.call(&["submit", "parity", file, "--plan"]).1["error"]["code"].clone();
    assert_eq!(["same.json", "default.json"].map(submit), ["nothing_new"; 2]);
    assert_eq!(["other.json", "ctx.json"].map(submit), [Value::Null, json!("not_comparable")]);
}

#[test]
fn a_served_engine_says_what_to_send_with_each_request() {
    let p = Project::new();
    let recipe = fake(json!({ "system": "Be brief", "sampling": { "temperature": 0.5 } }));
    p.write(
        "serve.json",
        json!({ "hypothesis": "h", "place": { "backend": "local", "gpus": 0, "max_seconds": 20 }, "serve": recipe }),
    );
    p.ok(&["run", "serve.json"]);
    let note = (0..200).find_map(|_| {
        std::thread::sleep(Duration::from_millis(50));
        Some(p.ok(&["status", "r1"])["note"].clone()).filter(|note| note["url"].is_string())
    });
    p.ok(&["stop", "r1"]);
    assert_eq!(
        note.unwrap()["send"],
        json!({ "system": "Be brief", "request": { "model": "fake", "temperature": 0.5 } })
    );
}

#[test]
fn an_engine_says_which_weights_are_active_and_ends_by_itself_when_nobody_asks_it() {
    let p = Project::new();
    serve_until_idle(&p, "warms");
    let active = p.active();
    let end = p.ok(&["status", "r1", "--wait", "10"]);
    assert_eq!((&end["state"], &end["end"]["reason"], end.get("active")), (&json!("succeeded"), &json!("idle"), None));
    assert_eq!(active, json!({ "weights": p.ok(&["why", "r1"])["experiment"]["serve"]["weights"] }));
}

/// Serve the fake with this fault on this machine until nobody has asked it for a second.
fn serve_until_idle(p: &Project, fault: &str) {
    let mut recipe = fake(json!({}));
    recipe["engine"]["options"] = json!({ "fault": fault });
    let place = json!({ "backend": "local", "gpus": 0, "max_seconds": 20, "idle_seconds": 1 });
    p.write("serve.json", json!({ "hypothesis": "h", "place": place, "serve": recipe }));
    p.ok(&["run", "serve.json"]);
}

#[test]
fn an_engine_that_is_not_what_was_asked_for_has_failed_also_if_it_ended_before_that_was_known() {
    let p = Project::new();
    serve_until_idle(&p, "ponders");
    let run = p.ok(&["status", "r1", "--wait", "10"]);
    let why = run["end"]["reason"].as_str().unwrap();
    assert!(run["state"] == "failed" && why.contains("engine.options.ctx is 2048, not 4096"), "{run:#}");
    assert_eq!(p.ok(&["why", "r1"])["launches"]["main-1"]["ended"], "idle");
}

#[test]
fn an_engine_that_ended_before_it_was_known_to_be_ready_has_failed_also_if_it_was_what_was_asked_for() {
    let p = Project::new();
    serve_until_idle(&p, "dawdles");
    let run = p.ok(&["status", "r1", "--wait", "10"]);
    let why = run["end"]["reason"].as_str().unwrap();
    assert!(run["state"] == "failed" && why.contains("before the engine was ready"), "{run:#}");
    assert_eq!(p.ok(&["why", "r1"])["note"], Value::Null, "nobody was told of an engine that had ended");
}

#[test]
fn no_weights_are_active_from_when_the_engine_takes_no_more_requests() {
    let p = Project::new();
    serve_until_idle(&p, "lingers");
    p.active();
    let look = |_| Some(p.ok(&["status", "r1"])).filter(|run| run["launches"]["main-1"]["seen"]["reason"] == "idle");
    let run = (0..500).find_map(look).expect("it says that it ends while it still runs");
    assert_eq!((&run["launches"]["main-1"]["seen"]["phase"], run.get("active")), (&json!("running"), None), "{run:#}");
}

#[test]
fn only_an_engine_that_serves_may_end_when_nobody_asks_and_only_where_that_can_be_told() {
    let p = Project::new();
    let serve = |field: &str, place: Value| {
        let mut all = json!({ "backend": "local", "gpus": 0, "max_seconds": 20, field: 1 });
        all.as_object_mut().unwrap().extend(place.as_object().unwrap().clone());
        json!({ "hypothesis": "h", "place": all, "serve": fake(json!({})) })
    };
    fs::create_dir_all(p.0.path().join(".stack/backends")).unwrap();
    fs::copy(p.0.path().join("plain.py"), p.0.path().join(".stack/backends/plain")).unwrap();
    let mut measure: Value = serde_json::from_slice(&fs::read(p.0.path().join("first.json")).unwrap()).unwrap();
    measure["place"]["idle_seconds"] = 1.into();
    let refused = [measure, serve("yield_seconds", json!({})), serve("idle_seconds", json!({ "backend": "plain" }))]
        .map(|asked| {
            p.write("refused.json", asked);
            let error = p.call(&["plan", "refused.json"]).1["error"].take();
            assert_eq!(error["code"], "experiment_invalid", "{error:#}");
            error["message"].as_str().unwrap().to_string()
        });
    let why = ["are for serve", "needs a GPU to give", "cannot tell whether anybody asks"];
    assert!(refused.iter().zip(why).all(|(told, why)| told.contains(why)), "{refused:#?}");
}

#[test]
fn an_engine_that_ended_because_nobody_asked_it_is_not_started_again_by_the_next_driver() {
    let p = Project::new();
    serve_until_idle(&p, "none");
    p.active();
    let driver = fs::read_to_string(p.0.path().join(".stack/runs/r1.lock")).unwrap();
    unsafe { libc::kill(driver.lines().last().unwrap().parse().unwrap(), libc::SIGKILL) };
    let ended = |run: fs::DirEntry| fs::read_to_string(run.path().join("ended.json")).is_ok_and(|e| e.contains("idle"));
    let look = |_: &u32| {
        std::thread::sleep(Duration::from_millis(10));
        fs::read_dir(p.0.path().join(".stack/runs")).unwrap().flatten().any(ended)
    };
    (0..500).find(look).expect("it ends without a driver");
    assert_eq!(p.ok(&["status", "r1"]).get("active"), None);
    let run = p.ok(&["status", "r1", "--wait", "10"]);
    assert_eq!((&run["state"], &run["end"]["reason"]), (&json!("succeeded"), &json!("idle")), "{run:#}");
    assert_eq!(p.ok(&["why", "r1"])["launches"].as_object().unwrap().len(), 1);
}

#[test]
fn an_engine_that_a_backend_calls_idle_has_failed_if_nobody_allowed_that() {
    let p = Project::new();
    fs::create_dir_all(p.0.path().join(".stack/backends")).unwrap();
    let quiet = format!("\"idle\" if os.path.exists({:?})", p.0.path().join("quiet"));
    let plain = fs::read_to_string(p.0.path().join("plain.py")).unwrap();
    p.write("plain.py", plain.replace("\"stopped\" if (home / \"stop\").exists()", &quiet));
    fs::copy(p.0.path().join("plain.py"), p.0.path().join(".stack/backends/plain")).unwrap();
    let place = json!({ "backend": "plain", "gpus": 0, "max_seconds": 20 });
    p.write("serve.json", json!({ "hypothesis": "h", "place": place, "serve": fake(json!({})) }));
    p.ok(&["run", "serve.json"]);
    p.active();
    p.write("quiet", "");
    let (_, told) = p.call(&["status", "r1", "--wait", "10"]);
    let end = &told["data"]["end"];
    assert!(
        told["data"]["state"] == "failed" && end["reason"].as_str().unwrap().contains("engine ended: idle"),
        "{told:#}"
    );
}

#[test]
fn an_engine_that_is_not_what_was_asked_for_is_not_served() {
    let p = Project::new();
    let mut recipe = fake(json!({}));
    recipe["engine"]["options"] = json!({ "fault": "other_option" });
    p.write(
        "serve.json",
        json!({ "hypothesis": "h", "place": { "backend": "local", "gpus": 0, "max_seconds": 20 }, "serve": recipe }),
    );
    let (exit, told) = p.call(&["run", "serve.json", "--wait", "10"]);
    let end = &told["data"]["end"];
    assert!(exit == 1 && end["reason"].as_str().unwrap().contains("engine.options.ctx is 2048, not 4096"), "{told:#}");
    assert_eq!(told["data"]["note"], Value::Null, "nobody was told where it is");
}

#[test]
fn an_exam_asks_nothing_that_was_practised_and_finds_out_first_if_its_questions_do_not_suffice() {
    let p = Project::new();
    let made = Command::new("python3").args(["parity.py", "dev", "60"]).current_dir(&p.0).output().unwrap();
    p.write("dev.jsonl", String::from_utf8(made.stdout).unwrap());
    let exam = json!({ "pool": { "items": "dev.jsonl" }, "scorer": { "program": "last_word.py" } });
    p.write("exam.json", exam);
    let sealed = p.seal(json!({}));
    assert_eq!((&sealed["next_exam"]["round_items"], &sealed["no_exam_now"]), (&json!(59), &Value::Null));
    let lasts = &sealed["exams_without_a_pass"];
    assert_eq!((&lasts["questions"], lasts["allowance"].as_u64() >= Some(26)), (&json!(1), true), "{sealed:#}");
    p.ok(&["run", "first.json", "--wait", "30"]);
    p.write("digits.json", json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    let (exit, told) = p.call(&["submit", "parity", "digits.json", "--wait", "30"]);
    let end = &told["data"]["end"];
    assert!(exit == 1 && end["reason"].as_str().unwrap().contains("its pool has 0"), "{told:#}");
    assert_eq!(p.ok(&["why", "r2"])["launches"], json!({}), "nothing was started for it");
    let practice = p.ok(&["why", "r1"])["experiment"]["measure"]["items"].as_str().unwrap().to_string();
    let stored = p.0.path().join(".stack/artifacts").join(practice);
    fs::rename(&stored, p.0.path().join("away")).unwrap();
    let lost = p.seal(json!({ "line": "other", "family": "other" }));
    assert!(lost["no_exam_now"].as_str().unwrap().contains("there is no artifact"), "{lost:#}");
    fs::rename(p.0.path().join("away"), &stored).unwrap();
    let file = stored.join("dev.jsonl");
    let (whole, may) = (fs::read(&file).unwrap(), fs::metadata(&file).unwrap().permissions());
    fs::remove_file(&file).unwrap();
    fs::write(&file, "").unwrap();
    let spoilt = p.seal(json!({ "line": "fourth", "family": "fourth" }));
    assert!(spoilt["no_exam_now"].as_str().unwrap().contains("are not what they were"), "{spoilt:#}");
    fs::write(&file, whole).unwrap();
    fs::set_permissions(&file, may).unwrap();
    let sealed = p.seal(json!({ "line": "third", "family": "third" }));
    assert!(sealed["no_exam_now"].as_str().unwrap().contains("its pool has 0"), "{sealed:#}");
}

#[test]
fn an_audit_that_is_due_takes_its_questions_before_the_exams_that_are_forecast() {
    let p = Project::new();
    let made = Command::new("python3").args(["parity.py", "dev", "110"]).current_dir(&p.0).output().unwrap();
    p.write("pool.jsonl", String::from_utf8(made.stdout).unwrap());
    p.write("exam.json", json!({ "pool": { "items": "pool.jsonl" }, "scorer": { "program": "last_word.py" } }));
    let paid = |sealed: Value| sealed["exams_without_a_pass"]["questions"].clone();
    assert_eq!(paid(p.seal(json!({ "audit_every": 1 }))), 1, "no audit is due before one has passed");
    p.write("digits.json", json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    let passed = p.ok(&["submit", "parity", "digits.json", "--wait", "30"]);
    assert_eq!(passed["end"]["result"]["verdict"]["outcome"], "pass", "{passed:#}");
    assert_eq!(paid(p.seal(json!({ "audit_every": 2 }))), 1, "51 are left, and the next exam needs fewer");
    assert_eq!(paid(p.seal(json!({ "audit_every": 1 }))), 0, "the audit needs 59");
}

/// 59 of 169 questions are for the exam and 59 for the audit. While that is marked, it has its questions already. If the Line
/// gets new rules meanwhile, it does not count, and there are too few for another.
#[test]
fn an_audit_that_has_begun_does_not_take_its_questions_twice() {
    let check = |(change, during, after): (Value, u64, u64)| {
        let p = Project::new();
        let made = Command::new("python3").args(["parity.py", "dev", "169"]).current_dir(&p.0).output().unwrap();
        p.write("pool.jsonl", String::from_utf8(made.stdout).unwrap());
        p.write("exam.json", json!({ "pool": { "items": "pool.jsonl" }, "scorer": { "program": "last_word.py" } }));
        let here = p.0.path().to_str().unwrap();
        let wait = format!(
            "import pathlib, time\nhere = pathlib.Path('{here}')\nif asked['answers'][0]['answer']:\n    \
             (here / 'marks').touch()\n    while (here / 'hold').exists(): time.sleep(0.02)\nprint("
        );
        let scorer = fs::read_to_string(p.0.path().join("last_word.py")).unwrap();
        p.program("last_word.py", &scorer.replace("\nprint(", &format!("\n{wait}")));
        let paid = |change: &Value| {
            let mut policy = json!({ "audit_every": 1 });
            policy.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
            p.seal(policy)["exams_without_a_pass"]["questions"].clone()
        };
        paid(&json!({}));
        p.write("digits.json", json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
        let passed = p.ok(&["submit", "parity", "digits.json", "--wait", "30"]);
        assert_eq!(passed["end"]["result"]["verdict"]["outcome"], "pass", "{passed:#}");
        assert_eq!(paid(&json!({})), 1);
        fs::write(p.0.path().join("hold"), "").unwrap();
        fs::remove_file(p.0.path().join("marks")).unwrap();
        p.ok(&["audit", "parity"]);
        let marked = (0..1000).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            p.0.path().join("marks").exists()
        });
        assert!(marked, "the audit is not marked");
        assert_eq!(paid(&change), during, "{change}");
        fs::remove_file(p.0.path().join("hold")).unwrap();
        let audit = p.ok(&["status", "r2", "--wait", "30"]);
        assert_eq!(audit["end"]["result"]["verdict"]["outcome"], "pass", "{audit:#}");
        assert_eq!(paid(&change), after, "{change}");
    };
    std::thread::scope(|scope| {
        scope.spawn(|| check((json!({}), 1, 1)));
        check((json!({ "floors": [{ "min_ppm": 600_000 }] }), 0, 0));
    });
}

/// The engine waits in the rehearsal until all questions were practised. What it is asked there is no question.
#[test]
fn what_is_measured_while_an_exam_rehearses_is_not_asked_in_it() {
    let p = Project::new();
    let here = p.0.path().to_str().unwrap();
    let wait = format!(
        "            if question == 'say ready':\n                import pathlib, time\n                \
         pathlib.Path('{here}/rehearses').touch()\n                \
         while not pathlib.Path('{here}/go').exists(): time.sleep(0.02)\n            answer = next"
    );
    let rules = fs::read_to_string(p.0.path().join("rules.py")).unwrap();
    let rules = rules.replace("say ready", "ready?").replace("            answer = next", &wait);
    p.program("rules.py", &rules);
    let made = Command::new("python3").args(["parity.py", "dev", "58"]).current_dir(&p.0).output().unwrap();
    let questions = String::from_utf8(made.stdout).unwrap();
    let hello = "{\"input\": \"say ready\", \"reference\": \"ready\"}\n";
    p.write("dev.jsonl", format!("{questions}{hello}"));
    p.write("exam.json", json!({ "pool": { "items": "dev.jsonl" }, "scorer": { "program": "last_word.py" } }));
    let short = p.seal(json!({}));
    assert!(short["no_exam_now"].as_str().unwrap().contains("58"), "a rehearsal asks one of the 59: {short:#}");

    let one = "{\"input\": \"Is 7 even or odd?\", \"reference\": \"odd\"}\n";
    p.write("dev.jsonl", format!("{questions}{one}"));
    p.seal(json!({ "line": "enough", "family": "enough" }));
    p.write("digits.json", json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    p.ok(&["submit", "enough", "digits.json"]);
    let until = Instant::now() + Duration::from_secs(20);
    while !p.0.path().join("rehearses").exists() {
        assert!(Instant::now() < until, "{:#}", p.ok(&["status", "r1"]));
        std::thread::sleep(Duration::from_millis(20));
    }
    p.ok(&["run", "first.json", "--wait", "30"]);
    p.write("go", "");
    let (_, told) = p.call(&["status", "r1", "--wait", "30"]);
    assert!(told["data"]["end"]["reason"].as_str().unwrap().contains("its pool has 0"), "{told:#}");
}

/// The generator waits in the draw after the rehearsal until some of its 100 questions were practised.
#[test]
fn what_is_measured_while_an_exam_draws_its_questions_is_not_asked_in_it() {
    let p = Project::new();
    let here = p.0.path().to_str().unwrap();
    let edit = |name: &str, old: &str, new: &str| {
        let text = fs::read_to_string(p.0.path().join(name)).unwrap();
        assert!(text.contains(old), "{name}: {old}");
        p.program(name, &text.replace(old, new));
    };
    let note = "            print(question, file=open('HERE/asked', 'a'))\n            answer = next";
    edit("rules.py", "            answer = next", &note.replace("HERE", here));
    edit("parity.py", "random.Random(f\"{seed}:{n}\").randrange(1_000_000)", "n % 100");
    let wait = "    from pathlib import Path\n    from time import sleep\n    here = Path('HERE')\n    \
                rehearsed = (here / 'asked').exists() and 'say ready' in (here / 'asked').read_text()\n    \
                if rehearsed: (here / 'draws').touch()\n    \
                while rehearsed and not (here / 'go').exists(): sleep(0.02)\n    asked = json.load";
    edit("parity.py", "    asked = json.load", &wait.replace("HERE", here));
    p.write("exam.json", json!({ "pool": { "generator": "parity.py" }, "scorer": { "program": "last_word.py" } }));
    p.seal(json!({}));
    p.write("digits.json", json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    p.ok(&["submit", "parity", "digits.json"]);
    let until = Instant::now() + Duration::from_secs(20);
    while !p.0.path().join("draws").exists() {
        assert!(Instant::now() < until, "{:#}", p.ok(&["status", "r1"]));
        std::thread::sleep(Duration::from_millis(20));
    }
    let made = Command::new("python3").args(["parity.py", "dev", "38"]).current_dir(&p.0).output().unwrap();
    let practised = String::from_utf8(made.stdout).unwrap();
    p.write("dev.jsonl", &practised).ok(&["run", "first.json", "--wait", "30"]);
    p.write("go", "");
    let told = p.ok(&["status", "r1", "--wait", "30"]);
    let asked = fs::read_to_string(p.0.path().join("asked")).unwrap();
    assert!(told["end"]["result"]["verdict"].is_object(), "{told:#}");
    for line in practised.lines() {
        let item: Value = serde_json::from_str(line).unwrap();
        let question = item["input"].as_str().unwrap();
        assert_eq!(asked.lines().filter(|asked| *asked == question).count(), 1, "{question}: {told:#}");
    }
}

/// Its keeper is killed before the program listens on its port.
#[test]
fn the_example_backend_gives_no_port_to_another_launch_while_its_program_lives() {
    let p = Project::new();
    fs::create_dir(p.0.path().join("backends")).unwrap();
    fs::copy(p.0.path().join("plain.py"), p.0.path().join("backends/plain")).unwrap();
    let script = "echo $PPID $$ {port:http} > {out}/part; mv {out}/part {out}/told; exec sleep 20";
    let role = json!({ "name": "main", "argv": ["sh", "-c", script], "ports": ["http"] });
    let launch = json!({ "roles": [role], "grace_s": 0 });
    let order = json!({ "key": "k", "launch": launch, "place": { "gpus": 0, "max_seconds": 20 }, "paths": {} });
    let mut submit = Command::new(p.0.path().join("backends/plain")).stdin(Stdio::piped()).spawn().unwrap();
    let asked = json!({ "op": "submit", "in": order }).to_string();
    submit.stdin.take().unwrap().write_all(asked.as_bytes()).unwrap();
    assert!(submit.wait().unwrap().success());
    let until = Instant::now() + Duration::from_secs(10);
    let told = loop {
        match fs::read_to_string(p.0.path().join("plain/k/out/told")) {
            Ok(told) => break told,
            Err(e) => assert!(Instant::now() < until, "{e}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let [keeper, program, port] = told.split_whitespace().collect::<Vec<_>>()[..] else { panic!("{told}") };
    let reserve = || UdpSocket::bind(format!("127.0.0.1:{port}"));
    let kill = |pid: &str| assert!(Command::new("kill").args(["-9", pid]).status().unwrap().success());
    kill(keeper);
    let taken = (0..25).all(|_| {
        std::thread::sleep(Duration::from_millis(20));
        reserve().is_err()
    });
    kill(program);
    assert!(taken, "another launch could get port {port}");
}

#[test]
fn a_setting_that_was_null_and_is_left_out_is_a_change() {
    let p = Project::new();
    let measure = |sampling: Value| {
        let mut run: Value = serde_json::from_slice(&fs::read(p.0.path().join("first.json")).unwrap()).unwrap();
        run["place"]["backend"] = "local".into();
        run["measure"]["recipe"] = fake(json!({ "sampling": sampling }));
        run
    };
    p.write("null.json", measure(json!({ "stop": null, "top_k": 3 }))).ok(&["run", "null.json", "--wait", "20"]);
    let mut child = measure(json!({ "top_k": 4 }));
    child["parent"] = "r1".into();
    p.write("child.json", child).ok(&["run", "child.json", "--wait", "20"]);
    assert_eq!(p.ok(&["why", "r2"])["changed"], json!({ "sampling.stop": null, "sampling.top_k": 4 }));
}

#[test]
fn a_run_that_is_stopped_while_its_scorer_works_ends_at_once() {
    let p = Project::new();
    p.program("last_word.py", "import pathlib, time\npathlib.Path('HERE/on').touch()\ntime.sleep(60)");
    let slow = fs::read_to_string(p.0.path().join("last_word.py")).unwrap();
    p.program("last_word.py", &slow.replace("HERE", p.0.path().to_str().unwrap()));
    p.ok(&["run", "first.json"]);
    let began = Instant::now();
    while !p.0.path().join("on").exists() {
        assert!(began.elapsed() < Duration::from_secs(20), "{:#}", p.ok(&["status", "r1"]));
        std::thread::sleep(Duration::from_millis(20));
    }
    let stopped = p.ok(&["stop", "r1"]);
    assert_eq!(stopped["state"], "stopped", "{stopped:#}");
    assert!(stopped["end"]["reason"].as_str().unwrap().contains("asked the run to stop"), "{stopped:#}");
}

#[test]
fn what_is_exported_can_be_used_in_another_project() {
    let p = Project::new();
    p.seal(json!({}));
    let out = p.0.path().join("out");
    p.ok(&["export", "parity", "out"]);
    let recipe: Value = serde_json::from_slice(&fs::read(out.join("recipe.json")).unwrap()).unwrap();
    assert_eq!(recipe, json!({ "weights": "weights", "engine": { "adapter": "adapter" } }));
    let there = Project::new();
    let serve = json!({ "hypothesis": "h", "place": { "backend": "local", "max_seconds": 9 }, "serve": recipe });
    fs::write(out.join("serve.json"), serve.to_string()).unwrap();
    let plan = |project: &Project, file: &str| project.ok(&["plan", file])["experiment"]["serve"].clone();
    let file = out.join("serve.json");
    let anchor = p.ok(&["why", "parity"])["recipe"].clone();
    assert_eq!(plan(&there, file.to_str().unwrap()), anchor, "it has the same names there");
}

/// Agents pay for every word they read, so an answer says what happened once and leaves the rest to `why`.
#[test]
fn an_answer_is_short_and_why_tells_what_each_try_changed() {
    let p = Project::new();
    let lines = |args: &[&str]| String::from_utf8(p.stack(args).output().unwrap().stdout).unwrap().lines().count();
    p.seal(json!({}));
    p.ok(&["run", "first.json", "--wait", "30"]);
    let mut better: Value = serde_json::from_slice(&fs::read(p.0.path().join("better.json")).unwrap()).unwrap();
    (better["place"]["backend"], better["parent"]) = ("local".into(), "r1".into());
    p.write("better.json", better).ok(&["run", "better.json", "--wait", "30"]);
    p.write("worse.txt", ". => It is odd.\n");
    p.write("worse.json", json!({ "weights": "worse.txt", "engine": { "adapter": "rules.py" } }));
    for candidate in ["worse.json", "r2"] {
        p.ok(&["submit", "parity", candidate, "--wait", "30"]);
    }
    for (run, most) in [("r2", 20), ("r4", 25)] {
        let (_, told) = p.call(&["status", run]);
        assert!(lines(&["status", run]) <= most, "{run}: {told:#}");
        assert!(told.to_string().len() <= 1000, "{run} takes {} bytes: {told:#}", told.to_string().len());
    }
    let glance = |run: &Value| {
        let told = ["run", "parent", "good", "items", "verdict"].map(|field| run[field].clone());
        json!(told).to_string()
    };
    let runs: Vec<String> = p.ok(&["status"])["runs"].as_array().unwrap().iter().map(glance).collect();
    let wanted = [
        r#"["r4","r2",null,null,"pass"]"#,
        r#"["r3",null,null,null,"fail"]"#,
        r#"["r2","r1",1,1,null]"#,
        r#"["r1",null,0,1,null]"#,
    ];
    assert_eq!(runs, wanted, "one look shows what came from what, and what came of it");
    let (one, all) = (p.ok(&["status", "r1"])["end"]["result"].clone(), p.ok(&["status"])["runs"][3].clone());
    let speeds = |of: &Value| ["ttft_p50_us", "total_p95_us", "good_per_ks"].map(|field| of[field].as_u64().unwrap());
    assert_eq!(speeds(&all), speeds(&one), "a search needs no look at each run");
    let (measured, line) = (p.ok(&["why", "r2"]), p.ok(&["why", "parity"]));
    assert_eq!(line["tried"][1]["parent"], "r2");
    let recipe = |run: &Value| run["experiment"]["measure"]["recipe"]["weights"].clone();
    assert_eq!(measured["changed"], json!({ "subject.weights": recipe(&measured) }), "{measured:#}");
    assert_eq!(measured["came_from"][0]["run"], "r1");
    assert!(measured["end"]["result"]["record"]["engine.build"].is_string(), "why keeps what status leaves out");
    let tried = line["tried"].as_array().unwrap();
    let verdicts = tried.iter().map(|run| (&run["changed"]["subject.weights"], &run["end"]["result"]["kept_as"]));
    let worse = p.ok(&["why", "r3"])["experiment"]["submit"]["recipe"]["weights"].clone();
    assert_eq!(verdicts.collect::<Vec<_>>(), [(&worse, &Value::Null), (&recipe(&measured), &json!(1))], "{line:#}");
    assert_eq!(line["recipe"]["weights"], recipe(&measured), "the best version, to go on from");
    assert_eq!(line.to_string().matches("p_ppb").count(), 2, "each verdict once: {line:#}");
    let many = lines(&["why", "parity"]);
    assert!(many <= 100, "{many} lines: {line:#}");
}

/// The downloader is a stand-in that leaves a file with the time behind, as the real one does.
#[test]
fn a_model_is_fetched_by_its_commit_and_has_the_same_name_each_time() {
    let p = Project::new();
    let hub = "import os, time\ndef snapshot_download(repo, *, revision, local_dir, allow_patterns):\n  \
               os.makedirs(f'{local_dir}/.cache/huggingface')\n  os.makedirs(f'{local_dir}/sub')\n  \
               open(f'{local_dir}/sub/more', 'w').write(repo)\n  \
               open(f'{local_dir}/.cache/huggingface/when', 'w').write(str(time.time()))\n  \
               open(f'{local_dir}/weights', 'w').write(f'{repo} {revision}')\n";
    fs::copy(format!("{REPO}/examples/extract/fetch.py"), p.0.path().join("fetch.py")).unwrap();
    fs::create_dir(p.0.path().join("hub")).unwrap();
    p.write("hub/huggingface_hub.py", hub);
    let fetch = |commit: &str, file: &str| {
        let mut fetch = job(&["python3", "{mount:fetch}/fetch.py", "o/m", commit, "{out}", file]);
        fetch["job"]["inputs"] = json!({ "fetch": "fetch.py", "hub": "hub" });
        fetch["job"]["env"] = json!({ "PYTHONPATH": "{mount:hub}" });
        p.write("fetch.json", fetch).call(&["run", "fetch.json", "--wait", "9"]).1["data"]["end"].clone()
    };
    let commit = "a5339a4131f135d0fdc6a5c8b5bbed2753bbe0f3";
    let (once, again) = (fetch(commit, "weights")["output"].clone(), fetch(commit, "sub/")["output"].clone());
    assert_eq!(once, again);
    let stored = p.0.path().join(".stack/artifacts").join(once.as_str().unwrap());
    assert_eq!(fs::read_to_string(stored.join("weights")).unwrap(), format!("o/m {commit}"));
    for (commit, file, wanted) in [
        ("main", "weights", "main is not a commit"),
        (commit, "wieghts", "no file wieghts came"),
        (commit, "sub", "no file sub came"),
    ] {
        let end = fetch(commit, file);
        assert!(end["reason"].as_str().unwrap().contains(wanted), "{end:#}");
    }
    let full = Command::new("python3").args(["fetch.py", "o/m", commit, "."]).current_dir(&p.0).output().unwrap();
    assert!(!full.status.success() && String::from_utf8(full.stderr).unwrap().contains("not empty"));
}
