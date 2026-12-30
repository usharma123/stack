//! The door of a project on another machine: what an agent can do through it, and that nothing else gets through.
//! A stand-in named `ssh` starts the door as sshd would, whatever it is asked for.

use serde_json::{json, Value};
use stack::hash::{sha256, tree_digest, Entry};
use std::fs::{self, Permissions};
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const REPO: &str = env!("CARGO_MANIFEST_DIR");
const STACK: &str = env!("CARGO_BIN_EXE_stack");

/// The host with the project of `examples/parity`, and the machine of an agent with the same files but no project.
struct Wall {
    _dir: tempfile::TempDir,
    host: PathBuf,
    agent: PathBuf,
}

fn write(path: PathBuf, text: impl ToString) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text.to_string()).unwrap();
}

fn read(path: impl AsRef<Path>) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn job(script: &str) -> Value {
    let place = json!({ "backend": "plain", "gpus": 0, "max_seconds": 20 });
    json!({ "hypothesis": "h", "place": place, "job": { "argv": ["sh", "-c", script] } })
}

fn entry(path: &str, text: &str) -> Value {
    json!({ "path": path, "sha256": sha256(text.as_bytes()), "size": text.len(), "exec": false })
}

/// Every path under `root`, with the size of each file.
fn everything(root: &Path) -> Vec<(PathBuf, u64)> {
    let mut found: Vec<(PathBuf, u64)> = fs::read_dir(root)
        .unwrap()
        .flat_map(|entry| {
            let (path, meta) = entry.map(|entry| (entry.path(), entry.metadata().unwrap())).unwrap();
            let below = if meta.is_dir() { everything(&path) } else { vec![] };
            below.into_iter().chain([(path, if meta.is_dir() { 0 } else { meta.len() })])
        })
        .collect();
    found.sort();
    found
}

impl Wall {
    fn new() -> Self {
        Self::with("")
    }

    /// `more` are options that the owner gave to the door.
    fn with(more: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let wall = Self { _dir: dir, host: root.join("host"), agent: root.join("agent") };
        for side in [&wall.host, &wall.agent] {
            let files = format!("{REPO}/examples/parity/.");
            assert!(Command::new("cp").args(["-R", &files]).arg(side).status().unwrap().success());
            write(side.join("dev.jsonl"), "{\"input\": \"Is 1 even or odd?\", \"reference\": \"odd\"}\n");
        }
        wall.owner(&["init"]);
        fs::create_dir(wall.host.join(".stack/backends")).unwrap();
        fs::copy(wall.host.join("plain.py"), wall.host.join(".stack/backends/plain")).unwrap();
        wall.owner(&["seal", "policy.json"]);
        let door = format!(
            "#!/bin/sh\necho \"$*\" >> {0}/asked\ncd {0} || exit\nexport STACK_HOME={0}/.stack STACK_AGENT=mallory\n\
             export SSH_ORIGINAL_COMMAND='stack seal policy.json'\nexec {STACK} door alice {more}\n",
            wall.host.display()
        );
        wall.ssh(&door);
        wall
    }

    /// Let `ssh` on the agent's machine be this script.
    fn ssh(&self, script: &str) {
        let path = self.agent.join("bin/ssh");
        write(path.clone(), script);
        fs::set_permissions(path, Permissions::from_mode(0o755)).unwrap();
    }

    fn owner(&self, args: &[&str]) -> Value {
        let mut stack = Command::new(STACK);
        stack.args(args).arg("--json").current_dir(&self.host).env_remove("STACK_HOME").env_remove("STACK_AGENT");
        let mut told: Value = serde_json::from_slice(&stack.output().unwrap().stdout).unwrap();
        assert_eq!(told["ok"], true, "{args:?}: {told:#}");
        told["data"].take()
    }

    /// The command `stack` on the machine of the agent.
    fn stack(&self, args: &[&str]) -> Command {
        let path = format!("{}:{}", self.agent.join("bin").display(), std::env::var("PATH").unwrap());
        let mut stack = Command::new(STACK);
        stack.args(args).current_dir(&self.agent).env("PATH", path).env("HOME", self.agent.join("home"));
        stack.env("STACK_HOME", "ssh://stack@host:2222").env("STACK_AGENT", "bob").env_remove("XDG_CACHE_HOME");
        stack
    }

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

    fn code(&self, args: &[&str]) -> String {
        self.call(args).1["error"]["code"].as_str().unwrap_or_default().into()
    }

    /// An agent that speaks to the door without the client.
    fn knock(&self) -> Child {
        let mut ssh = Command::new(self.agent.join("bin/ssh"));
        ssh.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }

    /// All answers to these bytes and the end of the input.
    fn say(&self, bytes: &[u8]) -> Vec<Value> {
        let mut door = self.knock();
        _ = door.stdin.take().unwrap().write_all(bytes);
        let out = door.wait_with_output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
        let lines = out.stdout.split_inclusive(|byte| *byte == b'\n');
        lines.map_while(|line| serde_json::from_slice(line).ok()).collect()
    }

    fn ask(&self, op: &str, input: Value) -> Value {
        self.say(format!("{}\n", json!({ "v": 1, "op": op, "in": input })).as_bytes()).pop().unwrap()
    }

    /// The code of the error that the door answers with.
    fn refused(&self, op: &str, input: Value) -> String {
        let told = self.ask(op, input.clone());
        assert_eq!(told["ok"], false, "{op} {input}: {told:#}");
        told["error"]["code"].as_str().unwrap().into()
    }

    /// The answers to a `put` of `files`, followed by `bytes`.
    fn put(&self, files: &Value, bytes: &str) -> Vec<Value> {
        self.say(format!("{}\n{bytes}", json!({ "v": 1, "op": "put", "in": { "files": files } })).as_bytes())
    }

    fn stored(&self) -> Vec<(PathBuf, u64)> {
        everything(&self.host.join(".stack/artifacts"))
    }

    fn runs(&self) -> usize {
        self.owner(&["status"])["runs"].as_array().unwrap().len()
    }
}

#[test]
fn an_agent_works_through_the_door_as_it_does_beside_the_project() {
    let wall = Wall::new();
    let (exit, told) = wall.call(&["run", "better.json", "--wait", "30"]);
    let run = &told["data"];
    assert_eq!((exit, &run["by"], &run["end"]["result"]["good"]), (0, &json!("alice"), &json!(1)), "{told:#}");
    let answers = Path::new(run["end"]["result"]["answers"].as_str().unwrap()).to_path_buf();
    assert!(answers.starts_with(wall.agent.join("home/.cache/stack")), "{answers:?}");
    assert_eq!(read(&answers)["answer"], "It is odd.");
    assert_eq!(wall.ok(&["why", "r1"])["end"]["result"]["answers"], answers.to_str().unwrap());

    let better = fs::read_to_string(wall.agent.join("better.json")).unwrap();
    let mut plan = wall.stack(&["plan", "-", "--json"]);
    let mut plan = plan.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    plan.stdin.take().unwrap().write_all(better.as_bytes()).unwrap();
    let plan: Value = serde_json::from_slice(&plan.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(plan["data"]["same_as"], json!(["r1"]), "{plan:#}");

    let mut long = job("echo hello; exec sleep 15");
    long["parent"] = "r1".into();
    write(wall.agent.join("long.json"), long);
    assert_eq!(wall.call(&["run", "long.json", "--wait", "1"]).0, 1, "it goes on");
    assert_eq!(wall.ok(&["logs", "r2", "--bytes", "3"])["main-1"], "lo\n");
    assert_eq!(wall.ok(&["stop", "r2"])["state"], "stopped");
    let before = wall.ok(&["why", "r2"])["came_from"][0].clone();
    assert_eq!((&before["run"], &before["end"]["result"]["answers"]), (&json!("r1"), &Value::Null));
    assert_eq!(wall.ok(&["status"])["runs"].as_array().unwrap().len(), 2);
    let asked = fs::read_to_string(wall.host.join("asked")).unwrap();
    assert!(asked
        .lines()
        .all(|line| line.starts_with("-T -o BatchMode=yes -o ") && line.contains(" ssh://stack@host:2222 echo ")));
}

#[test]
fn a_candidate_that_came_through_the_door_is_judged_and_kept() {
    let wall = Wall::new();
    write(wall.agent.join("digits.json"), json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    assert_eq!(wall.ok(&["submit", "parity", "digits.json", "--plan"])["starts"]["exam"]["round_items"], 59);
    let (exit, told) = wall.call(&["submit", "parity", "digits.json", "--wait", "30"]);
    assert_eq!((exit, &told["data"]["end"]["result"]["kept_as"]), (0, &json!(1)), "{told:#}");
    assert_eq!((&told["data"]["by"], &wall.ok(&["why", "parity"])["best"]), (&json!("alice"), &json!(1)));
    let (exit, told) = wall.call(&["audit", "parity", "--key", "a", "--wait", "30"]);
    assert_eq!((exit, &told["data"]["end"]["result"]["verdict"]["outcome"]), (0, &json!("pass")), "{told:#}");
    assert_eq!(wall.code(&["audit", "parity"]), "audited");
}

#[test]
fn what_is_written_wrongly_gets_the_same_answer_through_the_door() {
    let wall = Wall::new();
    let better = fs::read_to_string(wall.agent.join("better.json")).unwrap();
    write(wall.agent.join("typo.json"), better.replace("rules.py", "mxl"));
    write(wall.agent.join("extra.json"), better.replace("\"measure\"", "\"mesure\""));
    write(wall.agent.join("digits.json"), json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    write(
        wall.agent.join("nothing.json"),
        json!({ "hypothesis": " ", "place": { "backend": "modal", "max_seconds": 1 } }),
    );
    let mut blank = job("true");
    (blank["hypothesis"], blank["job"]["inputs"]) = (" ".into(), json!({ "a": "missing" }));
    write(wall.agent.join("blank.json"), blank);
    for args in [
        vec!["plan", "blank.json"],
        vec!["plan", "typo.json"],
        vec!["plan", "extra.json"],
        vec!["plan", "nothing.json"],
        vec!["plan", "missing.json"],
        vec!["put", "missing"],
        vec!["status", "r7"],
        vec!["why", "nobody"],
        vec!["submit", "parity", "digits.txt"],
        vec!["submit", "nothing", "digits.json"],
    ] {
        let (exit, told) = wall.call(&args);
        let mut here = Command::new(STACK);
        let here = here.args(&args).arg("--json").current_dir(&wall.agent).env("STACK_HOME", wall.host.join(".stack"));
        let here = here.output().unwrap();
        let wanted: Value = serde_json::from_slice(&here.stdout).unwrap();
        assert_eq!((Some(exit), &told), (here.status.code(), &wanted), "{args:?}");
    }
}

#[test]
fn mcp_reaches_the_project_through_the_door_too() {
    let wall = Wall::new();
    let better = read(wall.agent.join("better.json"));
    let calls = [
        json!({ "name": "run", "arguments": { "experiment": better } }),
        json!({ "name": "status", "arguments": { "name": "r1", "wait": 30 } }),
        json!({ "name": "put", "arguments": { "path": "digits.txt" } }),
        json!({ "name": "put", "arguments": {} }),
        json!({ "name": "stop", "arguments": {} }),
        json!({ "name": "seal", "arguments": { "file": "policy.json" } }),
    ];
    let mut mcp = wall.stack(&["mcp"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = mcp.stdin.take().unwrap();
    for call in calls {
        writeln!(input, "{}", json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": call })).unwrap();
    }
    drop(input);
    let out = String::from_utf8(mcp.wait_with_output().unwrap().stdout).unwrap();
    let told = |line: &str| {
        let answer: Value = serde_json::from_str(line).unwrap();
        serde_json::from_str::<Value>(answer["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let told: Vec<Value> = out.lines().map(told).collect();
    assert_eq!((&told[0]["data"]["by"], &told[1]["data"]["end"]["result"]["good"]), (&json!("alice"), &json!(1)));
    assert_eq!(told[2]["data"]["files"], 1, "{:#}", told[2]);
    assert_eq!([3, 4, 5].map(|n| told[n]["error"]["code"].clone()), ["usage"; 3], "{out}");
}

#[test]
fn a_file_is_sent_once_and_only_if_the_host_does_not_have_it() {
    let wall = Wall::new();
    let model = wall.agent.join("model");
    write(model.join("sub/run"), "#!/bin/sh\n");
    fs::set_permissions(model.join("sub/run"), Permissions::from_mode(0o700)).unwrap();
    write(wall.agent.join("weights"), "abc");
    symlink("../weights", model.join("link")).unwrap();
    let told = wall.ok(&["put", "model"]);
    let stored = wall.host.join(".stack/artifacts").join(told["artifact"].as_str().unwrap());
    assert_eq!((&told["files"], &told["bytes"]), (&json!(2), &json!(13)));
    assert_eq!(fs::read(stored.join("link")).unwrap(), b"abc", "a link is followed here and nothing of it is sent");
    let modes = ["sub/run", "link"].map(|file| fs::metadata(stored.join(file)).unwrap().permissions().mode() & 0o777);
    assert_eq!(modes, [0o555, 0o444]);
    fs::remove_file(stored.join("link")).unwrap();
    fs::write(stored.join("link"), "abd").unwrap();
    assert_eq!((wall.ok(&["put", "model"]), fs::read(stored.join("link")).unwrap()), (told, b"abc".to_vec()), "mended");
    let names = json!([entry("x", "abc")]);
    let first = wall.put(&names, "abc");
    let again = wall.put(&names, "");
    assert_eq!((first.len(), again.len(), &first[1]["data"]), (2, 1, &again[0]["data"]), "hash first");
    assert_eq!(wall.owner(&["put", "digits.txt"]), wall.ok(&["put", "digits.txt"]), "it has the same name everywhere");
    symlink("sub", model.join("dir")).unwrap();
    assert_eq!(wall.code(&["put", "model"]), "artifact_invalid");
}

#[test]
fn the_door_has_no_command_of_the_owner_and_no_shell() {
    let wall = Wall::new();
    let before = (wall.stored(), fs::read(wall.host.join(".stack/judge.jsonl")).unwrap());
    for op in ["seal", "grant", "revert", "export", "init", "work", "hold", "door", "mcp", "sh", ""] {
        assert_eq!(wall.refused(op, json!({ "name": "r1", "file": "policy.json" })), "usage", "{op}");
    }
    for line in [
        "stack seal policy.json\n",
        "",
        "\n",
        "[]\n",
        "{\"op\": \"status\", \"in\": {}}\n",
        "{\"v\": 2, \"op\": \"status\", \"in\": {}}\n",
        "{\"v\": 1, \"op\": \"status\", \"in\": {}}",
        "\u{0}\n",
    ] {
        let told = wall.say(line.as_bytes());
        assert_eq!((told.len(), &told[0]["error"]["code"]), (1, &json!("usage")), "{line:?}");
    }
    let endless = wall.say(&vec![b' '; (4 << 20) + 1]);
    assert_eq!(endless[0]["error"]["code"], "usage");
    for args in [
        vec!["seal", "policy.json"],
        vec!["grant", "5"],
        vec!["revert", "parity", "0"],
        vec!["export", "parity", "out"],
        vec!["init"],
        vec!["work", "r1"],
    ] {
        assert_eq!(wall.code(&args), "owner_only", "{args:?}");
    }
    assert!(!wall.agent.join(".stack").exists() && !wall.agent.join("out").exists());
    assert_eq!(before, (wall.stored(), fs::read(wall.host.join(".stack/judge.jsonl")).unwrap()));
}

/// A path that has the length of a name, with as many `./` as that takes.
fn as_long_as_a_name(path: &str) -> String {
    let more = 63 - path.len();
    format!("{path}/{}{}", "./".repeat(more / 2), "/".repeat(more % 2))
}

#[test]
fn a_path_never_stands_for_a_name() {
    let wall = Wall::new();
    let secret = fs::read_dir(wall.host.join(".stack/judge/artifacts")).unwrap().next().unwrap().unwrap().path();
    symlink(wall.host.join(".stack/judge"), wall.host.join("judge")).unwrap();
    write(wall.host.join("r99999999999999999999"), "{}");
    write(wall.host.join("r1"), "{}");
    let long = as_long_as_a_name("../judge");
    assert!(long.len() == 64 && wall.host.join(".stack/artifacts").join(&long).is_dir());
    let paths = [
        secret.to_str().unwrap(),
        "../judge",
        "judge",
        "./dev.jsonl",
        "dev.jsonl",
        "/etc/passwd",
        "backends/plain",
        "",
        "r99999999999999999999",
        "r1/../judge",
        &long,
    ];
    let digits = wall.ok(&["put", "digits.txt"])["artifact"].clone();
    let sealed = wall.ok(&["put", "rules.py"])["artifact"].clone();
    let recipe = json!({ "weights": digits, "engine": { "adapter": sealed } });
    let place = json!({ "backend": "plain", "gpus": 0, "max_seconds": 20 });
    let measure = json!({ "recipe": recipe, "items": digits, "scorer": "exact" });
    let whole = json!({ "hypothesis": "h", "place": place, "measure": measure });
    let before = wall.stored();
    for path in paths {
        for field in ["/recipe/weights", "/recipe/lora", "/recipe/engine/adapter", "/items", "/scorer"] {
            let mut experiment = whole.clone();
            let (parent, name) = field.rsplit_once('/').unwrap();
            let value = if name == "scorer" { json!({ "program": path }) } else { path.into() };
            experiment["measure"].pointer_mut(parent).unwrap()[name] = value;
            for op in ["plan", "run"] {
                assert_eq!(wall.refused(op, json!({ "experiment": experiment })), "path_refused", "{field} {path}");
            }
        }
        let mut input = job("true");
        input["job"]["inputs"] = json!({ "x": path });
        assert_eq!(wall.refused("run", json!({ "experiment": input })), "path_refused", "{path}");
        let mut other = recipe.clone();
        other["weights"] = path.into();
        assert_eq!(wall.refused("submit", json!({ "line": "parity", "recipe": other })), "path_refused", "{path}");
        assert_eq!(wall.refused("read", json!({ "name": path })), "path_refused", "{path}");
        assert_eq!(wall.refused("run", json!({ "experiment": path })), "file_invalid", "{path}");
        assert_eq!(wall.refused("submit", json!({ "line": "parity", "recipe": path })), "file_invalid", "{path}");
        assert_eq!(wall.refused("logs", json!({ "name": path })), "run_unknown", "{path}");
        assert_eq!(wall.refused("why", json!({ "name": path })), "name_unknown", "{path}");
    }
    assert_eq!(wall.refused("submit", json!({ "line": "parity", "recipe": "r1" })), "run_unknown", "not the file r1");
    let odd = json!({ "line": "parity", "recipe": { "weights": "r+1", "engine": { "adapter": sealed } } });
    assert_eq!(wall.refused("submit", odd), "run_unknown", "it is read as a run and not as a file");
    assert_eq!((wall.stored(), wall.runs()), (before, 0));
}

#[test]
fn nothing_of_an_agent_runs_on_the_host() {
    let wall = Wall::new();
    write(wall.agent.join("own.py"), format!("#!/bin/sh\ntouch {}/ran\n", wall.host.display()));
    fs::set_permissions(wall.agent.join("own.py"), Permissions::from_mode(0o755)).unwrap();
    fs::copy(wall.host.join("plain.py"), wall.host.join(".stack/backends/other")).unwrap();
    let better = read(wall.agent.join("better.json"));
    let with = |change: &dyn Fn(&mut Value)| {
        let mut experiment = better.clone();
        change(&mut experiment);
        write(wall.agent.join("try.json"), experiment);
        ["plan", "run"].map(|op| wall.code(&[op, "try.json"]))
    };
    for backend in ["local", "other", "own", "../backends/plain", "", "Local"] {
        assert_eq!(with(&|e| e["place"]["backend"] = backend.into()), ["place_refused"; 2], "{backend}");
    }
    assert_eq!(with(&|e| e["measure"]["recipe"]["engine"]["adapter"] = "own.py".into()), ["program_refused"; 2]);
    assert_eq!(with(&|e| e["measure"]["scorer"] = json!({ "program": "own.py" })), ["program_refused"; 2]);
    write(wall.agent.join("own.json"), json!({ "weights": "digits.txt", "engine": { "adapter": "own.py" } }));
    assert_eq!(wall.code(&["submit", "parity", "own.json"]), "program_refused");

    let mut mine = better.clone();
    mine["measure"]["recipe"]["engine"]["adapter"] = "mine.py".into();
    fs::copy(wall.host.join("rules.py"), wall.host.join("mine.py")).unwrap();
    write(wall.host.join("mine.json"), &mine);
    wall.owner(&["run", "mine.json"]);
    assert_eq!(
        wall.code(&["submit", "parity", "r1"]),
        "program_refused",
        "the owner ran this engine and sealed none such"
    );

    let mut policy = read(wall.host.join("policy.json"));
    policy.as_object_mut().unwrap().extend([("line", "here"), ("family", "here")].map(|(k, v)| (k.into(), v.into())));
    policy["place"]["backend"] = "local".into();
    write(wall.host.join("here.json"), policy);
    wall.owner(&["seal", "here.json"]);
    write(wall.agent.join("digits.json"), json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    assert_eq!(wall.code(&["submit", "here", "digits.json"]), "place_refused", "weights can hold programs too");
    assert_eq!((wall.host.join("ran").exists(), wall.runs()), (false, 1));
}

#[test]
fn only_the_owner_brings_files_from_the_hub_and_an_agent_uses_their_name() {
    let wall = Wall::new();
    let uv = wall.agent.join("bin/uv");
    write(uv.clone(), "#!/bin/sh\n[ \"$1 $2 $3\" = \"run --quiet --script\" ] && exec python3 -I \"$4\"\n");
    fs::set_permissions(uv, Permissions::from_mode(0o755)).unwrap();
    let origin = format!("hf://org/good@{}", "c".repeat(40));
    let place = json!({ "backend": "modal", "gpus": 0, "max_seconds": 20 });
    let with = |model: &str| {
        let job = json!({ "argv": ["ls"], "inputs": { "model": model } });
        write(wall.agent.join("try.json"), json!({ "hypothesis": "h", "place": place, "job": job }));
        wall.call(&["plan", "try.json"]).1
    };
    assert_eq!(
        [wall.code(&["put", &origin]).as_str(), with(&origin)["error"]["code"].as_str().unwrap()],
        ["hub_refused"; 2]
    );
    let files = json!([entry("model.gguf", "large")]);
    let model = tree_digest(&serde_json::from_value::<Vec<Entry>>(files.clone()).unwrap());
    let store = wall.host.join(".stack/artifacts");
    write(store.join(format!("{model}.json")), json!({ "v": 1, "files": files }));
    fs::write(store.join(format!("{model}.origin")), &origin).unwrap();
    assert!(with(&model)["data"]["starts"]["from_hub"][&model].is_u64());
    assert_eq!(wall.refused("read", json!({ "name": model })), "only_at_hub");
}

#[test]
fn nobody_can_say_that_they_are_somebody_else() {
    let wall = Wall::new();
    let run = wall.ask("run", json!({ "experiment": job("true") }));
    assert_eq!(run["data"]["by"], "alice", "neither mallory nor bob: {run:#}");
    for field in ["by", "agent", "STACK_AGENT", "env"] {
        assert_eq!(wall.refused("run", json!({ "experiment": job("true"), field: "bob" })), "usage", "{field}");
        let line = json!({ "v": 1, "op": "run", "in": { "experiment": job("true") }, field: "bob" });
        assert_eq!(wall.say(format!("{line}\n").as_bytes())[0]["error"]["code"], "usage", "{field}");
    }
}

#[test]
fn a_put_that_is_not_what_it_says_leaves_nothing() {
    let wall = Wall::with("--most-bytes 3000000");
    let before = wall.stored();
    let (a, b) = (entry("a", "abc"), entry("b", "xyz"));
    let refused = |files: Value, bytes: &str, wanted: &str, lines: usize| {
        let told = wall.put(&files, bytes);
        let code = &told.last().unwrap()["error"]["code"];
        assert_eq!((code, told.len()), (&json!(wanted), lines), "{files} {bytes:?}: {told:#?}");
        assert_eq!(wall.stored(), before, "{files} {bytes:?}");
    };
    for path in ["../x", "/x", "", ".", "..", "a/../../x", "a//b", "a/", "./a", "a/./b"] {
        refused(json!([entry(path, "abc")]), "abc", "files_refused", 1);
    }
    refused(json!([a, a]), "abcabc", "files_refused", 1);
    refused(json!([b, a]), "xyzabc", "files_refused", 1);
    refused(json!([entry("a\u{0}", "abc")]), "abc", "io", 1);
    refused(json!([a, entry("a/b", "abc")]), "abcabc", "io", 1);
    if wall.host.join("PLAIN.PY").exists() {
        refused(json!([entry("A", "abc"), a]), "abcabc", "io", 1);
        refused(json!([entry("e\u{301}", "abc"), entry("\u{e9}", "abc")]), "abcabc", "io", 1);
    }
    for more in ["link", "mode", "target"] {
        let mut link = a.clone();
        link[more] = "/etc/passwd".into();
        refused(json!([link]), "abc", "usage", 1);
    }
    refused(json!([a, b]), "abcxyZ", "bytes_wrong", 2);
    refused(json!([a, b]), "abcxy", "bytes_wrong", 2);
    refused(json!([a, b]), "", "bytes_wrong", 2);
    refused(json!([a, b]), "abcxyzz", "bytes_wrong", 2);
    let sized = |size: Value| json!([{ "path": "a", "sha256": "0", "size": size, "exec": false }]);
    refused(sized(json!(-1)), "abc", "usage", 1);
    refused(sized(json!(u64::MAX)), "abc", "files_refused", 1);
    refused(sized(json!(3_000_001)), "abc", "over_limit", 1);
    let huge = |path: &str| json!({ "path": path, "sha256": "0", "size": i64::MAX, "exec": false });
    refused(json!([huge("a"), huge("b"), huge("c")]), "abc", "over_limit", 1);
    let many: Vec<Value> = (0..1000).map(|n| entry(&format!("{n:04}"), "")).collect();
    refused(json!(many), "", "over_limit", 1);
    refused(json!([entry(&("d/".repeat(1000) + "x"), "")]), "", "over_limit", 1);
    assert_eq!(wall.put(&json!([a, b]), "abcxyz").len(), 2, "and what is right is kept");
}

/// The owner's own files count too, and what jobs make. So a project that is full takes nothing more.
#[test]
fn all_that_the_project_keeps_stays_under_the_limit() {
    let wall = Wall::with("--most-bytes 10000000");
    let half = "x".repeat(4_000_000);
    let put = |name: &str| {
        let told = wall.put(&json!([entry(name, &half)]), &half);
        told.last().unwrap()["error"]["code"].clone()
    };
    let mut slow = wall.knock();
    let input = slow.stdin.as_mut().unwrap();
    writeln!(input, "{}", json!({ "v": 1, "op": "put", "in": { "files": [entry("slow", &half)] } })).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !wall.stored().iter().any(|(path, _)| path.ends_with("slow")) {
        assert!(Instant::now() < until, "{:?}", wall.stored());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(put("first"), Value::Null);
    assert_eq!(put("second"), "over_limit", "what is still on its way has its place");
    slow.kill().unwrap();
    slow.wait().unwrap();
    assert_eq!(put("second"), Value::Null, "what a killed door left is gone");
    assert!(!wall.stored().iter().any(|(path, _)| path.ends_with("slow")), "{:?}", wall.stored());
    write(wall.host.join(".stack/runs/r0/out/made"), &half);
    assert_eq!(wall.refused("run", json!({ "experiment": job("true") })), "over_limit");
    assert_eq!(wall.ask("status", json!({}))["ok"], true);
}

#[test]
fn an_agent_reads_answers_of_measurements_and_artifacts_and_nothing_of_an_exam() {
    let wall = Wall::new();
    let digits = wall.ok(&["put", "digits.txt"])["artifact"].clone();
    let line = json!({ "v": 1, "op": "read", "in": { "name": digits } });
    let mut door = wall.knock();
    door.stdin.take().unwrap().write_all(format!("{line}\n").as_bytes()).unwrap();
    let told = String::from_utf8(door.wait_with_output().unwrap().stdout).unwrap();
    let (head, body) = told.split_once('\n').unwrap();
    let head: Value = serde_json::from_str(head).unwrap();
    let files: Vec<Entry> = serde_json::from_value(head["data"]["files"].clone()).unwrap();
    assert_eq!(
        (json!(tree_digest(&files)), body),
        (digits, &*fs::read_to_string(wall.agent.join("digits.txt")).unwrap())
    );

    write(wall.agent.join("digits.json"), json!({ "weights": "digits.txt", "engine": { "adapter": "rules.py" } }));
    wall.ok(&["submit", "parity", "digits.json"]);
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let run = wall.ok(&["status", "r1"]);
        assert!(!run.to_string().contains("http://"), "who knows where the exam is asked could ask there too: {run:#}");
        if run["launches"].to_string().contains("\"running\"") {
            break;
        }
        assert!(run["end"].is_null() && Instant::now() < until, "{run:#}");
    }
    assert_eq!(wall.code(&["logs", "r1"]), "exam_hidden");
    assert_eq!(wall.refused("read", json!({ "name": "r1" })), "no_answers");
    wall.ok(&["stop", "r1"]);
    let scorer = wall.ok(&["put", "last_word.py"])["artifact"].as_str().unwrap().to_string();
    for (path, _) in everything(&wall.host.join(".stack/judge")) {
        let name = path.file_name().unwrap().to_str().unwrap();
        for name in [name, path.to_str().unwrap()].into_iter().filter(|name| *name != scorer) {
            let code = wall.refused("read", json!({ "name": name }));
            assert!(["path_refused", "artifact_unknown", "exam_hidden"].contains(&&*code), "{name}: {code}");
        }
    }
}

/// The owner made the questions with a job, so their name is in the history.
#[test]
fn questions_of_an_exam_stay_hidden_where_the_project_has_them_twice() {
    let wall = Wall::new();
    let right = |n| if n % 2 == 0 { "even" } else { "odd" };
    let questions = |n| json!({ "input": format!("Is {n} even or odd?"), "reference": right(n) });
    let lines: String = (0..60).map(|n| format!("{}\n", questions(n))).collect();
    write(wall.host.join("held.jsonl"), lines);
    let mut make = job("cp {mount:held}/* {out}");
    make["job"]["inputs"] = json!({ "held": "held.jsonl" });
    write(wall.host.join("make.json"), make);
    let made = wall.owner(&["run", "make.json", "--wait", "20"])["end"]["output"].clone();
    let line = json!({ "v": 1, "op": "read", "in": { "name": made } });
    assert_eq!(wall.say(format!("{line}\n").as_bytes())[0]["ok"], true, "it is no exam yet");
    write(wall.host.join("exam.json"), json!({ "pool": { "items": "r1" }, "scorer": "exact" }));
    let mut policy = read(wall.host.join("policy.json"));
    policy.as_object_mut().unwrap().extend([("line", "held"), ("family", "held")].map(|(k, v)| (k.into(), v.into())));
    write(wall.host.join("held.json"), policy);
    wall.owner(&["seal", "held.json"]);
    assert_eq!(wall.refused("read", json!({ "name": made })), "exam_hidden");
    for name in [&made, &json!("r1")] {
        let mut print = job("cat {mount:x}/*");
        print["job"]["inputs"] = json!({ "x": name });
        assert_eq!(wall.refused("run", json!({ "experiment": print })), "exam_hidden", "{name}");
    }
    assert_eq!(wall.runs(), 1);
}

#[test]
fn a_connection_that_fails_is_told_with_what_ssh_said() {
    let wall = Wall::new();
    let door = fs::read_to_string(wall.agent.join("bin/ssh")).unwrap();
    wall.ssh("#!/bin/sh\necho 'stack@host: Permission denied (publickey).' >&2\nexit 255\n");
    let (exit, told) = wall.call(&["status"]);
    let error = &told["error"];
    assert_eq!((exit, &error["code"], &error["retryable"]), (70, &json!("unreachable"), &json!(true)), "{told:#}");
    assert!(error["message"].as_str().unwrap().contains("Permission denied (publickey)"), "{told:#}");
    wall.ssh("#!/bin/sh\necho Welcome\n");
    assert!(wall.call(&["status"]).1["error"]["message"].as_str().unwrap().contains("Welcome"));

    for odd in ["[1]", "7", "{\"ok\": false}", "{\"ok\": false, \"error\": [1]}"] {
        wall.ssh(&format!("#!/bin/sh\necho '{odd}'\n"));
        assert_eq!(wall.code(&["status"]), "unreachable", "{odd}");
    }

    wall.ssh(&door.replace("door alice", "door alice > /dev/null"));
    write(wall.agent.join("job.json"), job("true"));
    assert_eq!(wall.code(&["run", "job.json", "--key", "k"]), "unreachable", "it arrived and its answer was lost");
    wall.ssh(&door);
    assert_eq!(wall.ok(&["run", "job.json", "--key", "k"])["run"], "r1");
    assert_eq!(wall.runs(), 1, "asked twice, started once");
}

/// The owner forgot `command=`, so SSH runs what it is asked for.
#[test]
fn a_key_that_opens_a_shell_is_told_and_nothing_waits() {
    let wall = Wall::new();
    wall.ssh("#!/bin/sh\nwhile case $1 in ssh:*) false;; esac; do shift; done\nshift\n[ $# = 0 ] && exec sh\nexec sh -c \"$*\"\n");
    for args in [&["status"][..], &["put", "bin/ssh"]] {
        let told = wall.call(args).1["error"].clone();
        assert_eq!(told["code"], "unreachable", "{told}");
        assert!(told["message"].as_str().unwrap().contains("command= is missing"), "{told}");
    }
}

/// The way back has the same rules, so a host cannot write where it likes on the machine of an agent.
#[test]
fn a_host_puts_no_file_outside_the_cache_of_the_agent() {
    let wall = Wall::new();
    let run = json!({ "run": "r1", "end": { "result": { "answers": "/etc/passwd" } } });
    for (path, bytes) in [("../../../evil", "abc"), ("answers", "abx"), ("answers", "ab")] {
        let files = json!({ "ok": true, "data": { "files": [entry(path, "abc")] } });
        let told = json!({ "ok": true, "data": run });
        wall.ssh(&format!(
            "#!/bin/sh\nread -r line\ncase $line in *read*) printf '%s\\n%s' '{files}' {bytes};; *) echo '{told}';; esac\n"
        ));
        assert_eq!(wall.code(&["status", "r1"]), if path == "answers" { "bytes_wrong" } else { "files_refused" });
        let left = |dir: &str| fs::read_dir(wall.agent.join(dir)).map_or(0, |entries| entries.count());
        assert_eq!((left("home/.cache/stack/artifacts"), wall.agent.join("evil").exists()), (0, false));
    }
}
