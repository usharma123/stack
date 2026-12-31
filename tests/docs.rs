//! What the documentation shows is what the program accepts.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

const REPO: &str = env!("CARGO_MANIFEST_DIR");
const PAGES: [&str; 9] = [
    "README.md",
    "docs/experiments.md",
    "docs/exams.md",
    "docs/training.md",
    "docs/adapters.md",
    "docs/controller.md",
    "docs/DESIGN.md",
    "docs/RELEASING.md",
    "skills/stack/SKILL.md",
];

fn read(name: &str) -> String {
    fs::read_to_string(Path::new(REPO).join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// The code blocks of a page: what follows the fence, and the text.
fn blocks(page: &str) -> Vec<(String, String)> {
    let (text, mut found, mut open) = (read(page), Vec::new(), None);
    for line in text.lines() {
        match (line.trim_start().strip_prefix("```"), &mut open) {
            (Some(kind), None) => open = Some((kind.to_string(), String::new())),
            (Some(_), Some(_)) => found.extend(open.take()),
            (None, Some((_, body))) => *body += &format!("{line}\n"),
            (None, None) => {}
        }
    }
    found
}

/// Every command `stack …` of a page, in code blocks and between backticks.
fn commands(page: &str) -> Vec<String> {
    let shell = blocks(page).into_iter().filter(|(kind, _)| kind == "sh").map(|(_, text)| text);
    let text = read(page);
    let inline = text.split('`').skip(1).step_by(2).filter(|span| !span.contains('\n')).map(str::to_string);
    let lines: Vec<String> = shell.flat_map(|text| text.lines().map(str::to_string).collect::<Vec<_>>()).collect();
    let own = |line: &str| line.rsplit(" -- ").next().filter(|line| line.starts_with("stack ")).map(str::to_string);
    lines
        .iter()
        .chain(&inline.collect::<Vec<_>>())
        .flat_map(|line| line.split(" | "))
        .flat_map(|line| line.split(" && "))
        .filter_map(own)
        .collect()
}

/// Finds programs in `dir` first.
fn stack(dir: &Path, args: &[&str]) -> Output {
    let mut stack = Command::new(env!("CARGO_BIN_EXE_stack"));
    stack.env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()));
    stack.args(args).current_dir(dir).env_remove("STACK_HOME").env_remove("STACK_AGENT").output().unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> Value {
    let out = stack(dir, &[args, &["--json"]].concat());
    let told: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {out:?}"));
    assert_eq!(told["ok"], true, "{args:?}: {told:#}");
    told["data"].clone()
}

/// The words of a command, with something in place of each `<name>` and with every part that is optional.
fn words(command: &str) -> Vec<String> {
    let (mut words, mut quoted) = (vec![String::new()], false);
    let mut letters = command.chars();
    while let Some(letter) = letters.next() {
        match letter {
            '"' => quoted = !quoted,
            '[' | ']' => {}
            '<' => {
                letters.by_ref().find(|c| *c == '>');
                words.last_mut().unwrap().push('1');
            }
            ' ' if !quoted => words.push(String::new()),
            letter => words.last_mut().unwrap().push(letter),
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

/// `--help` at the end is only reached if everything before it was understood.
#[test]
fn every_command_shown_exists_with_the_options_shown() {
    let dir = tempfile::tempdir().unwrap();
    for page in PAGES {
        let commands = commands(page);
        assert!(!commands.is_empty() || page == "docs/RELEASING.md", "{page} shows no command");
        for command in commands {
            let words = words(&command);
            let args: Vec<&str> = words[1..].iter().map(String::as_str).chain(["--help"]).collect();
            let out = stack(dir.path(), &args);
            assert!(out.status.success(), "{page}: {command}\n{}", String::from_utf8_lossy(&out.stderr));
        }
    }
}

/// A project with the files of an example. The models have the files that an engine looks for, and nothing in them. Its `uv`
/// has no network and only hands on the program that Stack gives it, so whatever is planned for Modal needs no login.
/// Another user, as an agent is on Linux, can enter it, and not what the judge keeps.
fn project(example: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for files in ["extract", "train", example] {
        let files = format!("{REPO}/examples/{files}/.");
        assert!(Command::new("cp").args(["-R", &files]).arg(dir.path()).status().unwrap().success());
    }
    for (file, text) in [
        ("model/config.json", "{}"),
        ("model/model.safetensors", ""),
        ("base/config.json", "{ }"),
        ("base/model.safetensors", ""),
        ("train.jsonl", r#"{"input": "1 + 1", "reference": "2"}"#),
        ("gguf/model.gguf", ""),
        ("relay/model/model.gguf", ""),
        ("relay/engine.py", &read("adapters/llamacpp.py")),
        ("held-out.jsonl", r#"{"input": "2 + 3", "reference": "5"}"#),
        ("dev.jsonl", r#"{"input": "4 + 4", "reference": "8"}"#),
        ("practice.jsonl", r#"{"input": "4 + 4", "reference": "8"}"#),
        ("exam.jsonl", r#"{"input": "2 + 3", "reference": "5"}"#),
    ] {
        fs::create_dir_all(dir.path().join(file).parent().unwrap()).unwrap();
        fs::write(dir.path().join(file), text).unwrap();
    }
    let uv = "#!/bin/sh\n[ \"$1 $2 $3\" = \"run --quiet --script\" ] && exec python3 -I \"$4\"\n";
    fs::write(dir.path().join("uv"), uv).unwrap();
    fs::set_permissions(dir.path().join("uv"), PermissionsExt::from_mode(0o755)).unwrap();
    ok(dir.path(), &["init"]);
    for (path, mode) in [("", 0o755), (".stack/judge", 0o700)] {
        fs::set_permissions(dir.path().join(path), PermissionsExt::from_mode(mode)).unwrap();
    }
    fs::create_dir(dir.path().join(".stack/backends")).unwrap();
    if example == "parity" {
        fs::copy(dir.path().join("plain.py"), dir.path().join(".stack/backends/plain")).unwrap();
    }
    ok(dir.path(), &["seal", "policy.json"]);
    let job = r#"{"hypothesis": "h", "place": {"backend": "local", "gpus": 0, "max_seconds": 9},
        "job": {"argv": ["sh", "-c", "cp {mount:base}/* {out}"], "inputs": {"base": "base"}}}"#;
    fs::write(dir.path().join("first-run.json"), job).unwrap();
    ok(dir.path(), &["run", "first-run.json", "--wait", "9"]);
    dir
}

/// Give `text` to the command that reads files of its kind. The project has one run, and that has made a model.
fn accept(dir: &Path, text: &str) {
    let text = &text.replace("\"r4\"", "\"r1\"");
    let value: Value = serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"));
    fs::write(dir.join("shown.json"), text).unwrap();
    let has = |field: &str| value.get(field).is_some();
    if has("hypothesis") {
        ok(dir, &["plan", "shown.json"]);
    } else if has("pool") || has("line") {
        ok(dir, &["seal", "shown.json"]);
    } else if has("weights") {
        ok(dir, &["submit", "orders", "shown.json", "--plan"]);
    } else {
        let server = &value["mcpServers"]["stack"];
        assert_eq!((&server["command"], &server["args"][0]), (&"stack".into(), &"mcp".into()), "{text}");
    }
}

/// A block that shows one of the files is not read a second time.
#[test]
fn every_json_example_is_accepted() {
    let files = ["extract", "train", "parity", "gsm8k", "agent"].map(|example| {
        let names = fs::read_dir(format!("{REPO}/examples/{example}")).unwrap();
        let names = names.map(|file| format!("examples/{example}/{}", file.unwrap().file_name().to_str().unwrap()));
        (example, names.filter(|name| name.ends_with(".json")).collect::<Vec<_>>())
    });
    let known = |kind: &str| files.iter().flat_map(|(_, names)| names).any(|name| kind == format!("json {name}"));
    let shown = PAGES.iter().flat_map(|page| blocks(page));
    let shown = shown.filter(|(kind, _)| kind.split(' ').next() == Some("json") && !known(kind));
    let shown: Vec<String> = shown.map(|(_, text)| text).collect();
    std::thread::scope(|scope| {
        for (example, names) in &files {
            let shown = if *example == "extract" { &shown[..] } else { &[] };
            scope.spawn(move || {
                let dir = project(example);
                let texts = names.iter().map(|name| read(name)).chain(shown.iter().cloned());
                texts.for_each(|text| accept(dir.path(), &text));
            });
        }
    });
}

#[test]
fn a_block_that_names_a_file_shows_that_file() {
    let shown: Vec<(String, String)> = PAGES.iter().flat_map(|page| blocks(page)).collect();
    let named = shown.iter().filter_map(|(kind, text)| Some((kind.split_once(' ')?.1, text)));
    for (name, text) in named.filter(|(name, _)| name.contains('/')) {
        assert_eq!(*text, read(name), "{name}");
    }
}

/// The commands of the guide to adapters, after `change`, in a directory of their own.
fn guide(change: impl Fn(String) -> String) {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path().join("parity");
    fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(REPO, base.path().join("stack")).unwrap();
    let (_, script) = blocks("docs/adapters.md").into_iter().find(|(kind, _)| kind == "sh").unwrap();
    let programs = Path::new(env!("CARGO_BIN_EXE_stack")).parent().unwrap().display();
    let path = format!("{programs}:{}", std::env::var("PATH").unwrap());
    let mut shell = Command::new("sh");
    shell.args(["-ec", &change(script)]).current_dir(&dir).env("PATH", path).env_remove("STACK_HOME");
    let ran = shell.output().unwrap();
    assert!(ran.status.success(), "{ran:?}");
    let good = |run: &str| ok(&dir, &["status", run])["end"]["result"]["good"].clone();
    assert_eq!((good("r1"), good("r2")), (53.into(), 100.into()));
    let verdict = ok(&dir, &["status", "r3"])["end"]["result"]["verdict"].clone();
    assert_eq!((&verdict["outcome"], &verdict["items"]), (&"pass".into(), &59.into()), "{verdict:#}");
}

#[test]
fn the_example_adapters_work_as_the_guide_says() {
    guide(|script| script);
}

/// The engine with rules, which also answers without a stream, as the relay asks it.
fn rules() -> String {
    let whole = r#"            if asked.get("stream") is False and "stream_options" not in asked:
                tokens = {"completion_tokens": len(answer.split())}
                said = {"choices": [{"message": {"content": answer}, "finish_reason": "stop"}], "usage": tokens}
                return self.wfile.write(json.dumps(said).encode())
"#;
    let (rules, stream) = (read("examples/parity/rules.py"), "            for event in (\n");
    let (hears, json) = ("        def do_POST(self):\n", "self.headers[\"content-type\"] == \"application/json\"");
    assert!(rules.contains(stream) && rules.contains(hears));
    rules.replace(stream, &format!("{whole}{stream}")).replace(hears, &format!("{hears}            assert {json}\n"))
}

/// The relay of the example, or one that builds no wall.
fn relay(walled: bool) -> String {
    let (relay, wall) = (read("examples/agent/relay/relay.py"), "way = wall(agent, port)");
    assert!(relay.contains(wall));
    relay.replace(wall, if walled { wall } else { "way = []" })
}

/// The agents of the example, with rules in the place of the model: it takes the goods for the name until it is asked for the name alone.
/// On Linux a wall needs root, and the counting that this is about does not.
#[test]
fn an_agent_that_checks_its_answers_wins_its_exam_and_the_relay_counts_its_calls() {
    let (dir, right) = (
        project("agent"),
        r#"{"name": "Ana Lima", "item": "mugs", "quantity": 3, "city": "Oslo", "due": "2026-05-07"}"#,
    );
    let write = |file: &str, text: &str| fs::write(dir.path().join(file), text).unwrap();
    let wrong = right.replace("Ana Lima", "mugs");
    let reference: Value = serde_json::from_str(right).unwrap();
    let ask = |n: &str| format!("Order {n}: 3 mugs to Oslo by 7 May 2026. Ana Lima");
    let items = format!(
        "#!/usr/bin/env python3\nimport json, sys\nasked = json.load(sys.stdin)['in']\n\
         print(json.dumps({{'ok': [{{'input': f'{}', 'reference': {right}}} for n in asked['numbers']]}}))\n",
        ask("{n}")
    );
    write("items.py", &items);
    let build = r#"{"engine.build": BUILD, "#;
    let outside = format!(r#"{build}"engine.outside": "models.example", "#);
    write("relay/engine.py", &rules().replace(build, &outside));
    write("relay/relay.py", &relay(cfg!(target_os = "macos")));
    fs::remove_file(dir.path().join("relay/model/model.gguf")).unwrap();
    write("relay/model/rules.txt", &format!("Who wrote => Ana Lima\n. => {wrong}\n"));
    write("dev.jsonl", &serde_json::json!({ "input": ask("x"), "reference": reference }).to_string());
    let edit = |file: &str, change: &dyn Fn(&mut Value)| {
        let mut value = serde_json::from_str(&fs::read_to_string(dir.path().join(file)).unwrap()).unwrap();
        change(&mut value);
        write(file, &value.to_string());
    };
    let recipe = |recipe: &mut Value| _ = recipe.as_object_mut().unwrap().remove("sampling");
    edit("policy.json", &|policy| {
        recipe(&mut policy["anchor"]);
        policy["place"]["gpus"] = 0.into();
        (policy["goal"]["min_effect_ppm"], policy["disagree_ppm"]) = (900_000.into(), 950_000.into());
    });
    edit("better.json", &|better| {
        recipe(&mut better["measure"]["recipe"]);
        better["place"]["gpus"] = 0.into();
    });
    ok(dir.path(), &["seal", "policy.json"]);
    let measured = |calls: u64| {
        edit("better.json", &|better| better["measure"]["recipe"]["engine"]["options"]["calls"] = calls.into());
        ok(dir.path(), &["run", "better.json", "--wait", "30"])
    };
    let row = |run: &Value| {
        let answers = fs::read_to_string(run["end"]["result"]["answers"].as_str().unwrap()).unwrap();
        serde_json::from_str::<Value>(&answers).unwrap()["row"].take()
    };
    let cut = measured(1);
    let first = cut["end"]["result"]["faults"]["first"].as_str().unwrap();
    assert!(first.contains("more than 1 times"), "{cut:#}");
    let (once, tokens) = (wrong.split(' ').count(), wrong.split(' ').count() + "Ana Lima".split(' ').count());
    assert_eq!((&row(&cut)["calls"], &row(&cut)["tokens_out"]), (&1.into(), &once.into()), "it is told all the same");
    let better = measured(4);
    assert_eq!((&row(&better)["correct"], &row(&better)["tokens_out"]), (&true.into(), &tokens.into()), "{better:#}");
    let run = better["run"].as_str().unwrap();
    let taken = ok(dir.path(), &["submit", "orders-agent", run, "--wait", "30"])["end"]["result"].clone();
    let verdict = &taken["verdict"];
    assert_eq!((&verdict["outcome"], &verdict["best_good"]), (&"pass".into(), &0.into()), "{taken:#}");
    assert_eq!(verdict["wins"], verdict["items"], "{taken:#}");
    let items = verdict["items"].as_u64().unwrap() as usize;
    let used = |calls, tokens| serde_json::json!({ "calls": calls * items, "tokens": tokens * items, "outside": "models.example" });
    assert_eq!(taken["used"], serde_json::json!({ "best": used(1, once), "candidate": used(2, tokens) }), "{taken:#}");
    let (work, exam) =
        (dir.path().join(".stack/work.jsonl"), fs::read_to_string(dir.path().join(".stack/work.jsonl")).unwrap());
    let (before, last) = exam.trim_end().rsplit_once('\n').unwrap();
    assert!(last.contains("run_ended"), "{last}");
    fs::write(work, format!("{before}\n")).unwrap();
    fs::remove_dir_all(dir.path().join(".stack/judge/evidence")).unwrap();
    fs::create_dir(dir.path().join(".stack/judge/evidence")).unwrap();
    let again = ok(dir.path(), &["submit", "orders-agent", run, "--wait", "30"])["end"]["result"].clone();
    assert_eq!(again, taken, "a driver that died after the verdict is followed by one that needs no evidence");
    let audit = ok(dir.path(), &["audit", "orders-agent", "--wait", "30"])["end"]["result"].clone();
    let calls = ["anchor", "best"].map(|side| audit["used"][side]["calls"].as_u64().unwrap());
    assert_eq!(calls[0] * 2, calls[1], "{audit:#}");
}

/// The project of one agent in `place`, whose model is the engine with rules after some changes and knows no rule.
fn lone(place: &str, walled: bool, agent: &str, engine: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = project("agent");
    let write = |file: &str, text: &str| fs::write(dir.path().join(file), text).unwrap();
    let changed = engine.iter().fold(rules(), |text, (old, new)| {
        assert!(text.contains(old), "{old}");
        text.replace(old, new)
    });
    write("relay/engine.py", &changed);
    write("relay/relay.py", &relay(walled));
    fs::remove_file(dir.path().join("relay/model/model.gguf")).unwrap();
    write("relay/model/rules.txt", "never asked => never said\n");
    write("better/agent.py", &read(agent));
    let mut asked: Value = serde_json::from_str(&read("examples/agent/better.json")).unwrap();
    asked["measure"]["recipe"].as_object_mut().unwrap().remove("sampling");
    asked["place"] = serde_json::json!({ "backend": place, "gpus": 0, "max_seconds": 300 });
    write("better.json", &asked.to_string());
    dir
}

/// What the agent of the example makes of an engine that says something else in a part of its answer, for each question that
/// names a case. Its answer has four tokens, and it may use five.
#[test]
fn an_answer_of_the_model_that_is_not_whole_is_none_and_its_tokens_count() {
    let choice =
        |text: Value, finish: Value| serde_json::json!({ "message": { "content": text }, "finish_reason": finish });
    let because = |finish: Value| serde_json::json!({ "choices": [choice("yes".into(), finish)] });
    let used = |tokens: Value| serde_json::json!({ "completion_tokens": tokens });
    let full = |tokens: u64| {
        let mut said = because("length".into());
        said["usage"] = used(tokens.into());
        said
    };
    let mut tool = because("tool_calls".into());
    tool["choices"][0]["message"] = serde_json::json!({ "content": null, "tool_calls": [{}] });
    let none = serde_json::json!({ "choices": [choice(Value::Null, "length".into())], "usage": used(5.into()) });
    let at = |index: Value| {
        let mut said = because("stop".into());
        said["choices"][0]["index"] = index;
        said
    };
    let wanted = [
        ("as it is", serde_json::json!({}), 4, true),
        ("no token", serde_json::json!({ "usage": used(0.into()) }), 0, true),
        ("a call of a tool", tool, 4, true),
        ("as long as it may be", full(5), 5, true),
        ("a full context", full(3), 3, false),
        ("no usage", serde_json::json!({ "usage": null }), 0, false),
        ("no count", serde_json::json!({ "usage": used(Value::Null) }), 0, false),
        ("no reason", because(Value::Null), 4, false),
        ("another reason", because("content_filter".into()), 4, false),
        ("no text", serde_json::json!({ "choices": [choice(Value::Null, "stop".into())] }), 4, true),
        ("no text and no room", none, 5, false),
        ("no choice", serde_json::json!({ "choices": [] }), 4, false),
        (
            "two",
            serde_json::json!({ "choices": [choice("a".into(), "stop".into()), choice("b".into(), "stop".into())] }),
            4,
            false,
        ),
        ("an error", serde_json::json!({ "error": {} }), 4, false),
        ("the first place", at(0.into()), 4, true),
        ("another place", at(1.into()), 4, false),
        ("no place", at(false.into()), 4, false),
        ("a failure", serde_json::json!({}), 4, false),
        ("a half", serde_json::json!({}), 0, false),
    ];
    let odd: serde_json::Map<_, _> = wanted.iter().map(|(name, odd, ..)| (name.to_string(), odd.clone())).collect();
    let sent = "return self.wfile.write(json.dumps(said).encode())";
    let changed = format!(
        "said |= json.loads('''{}''').get(question, {{}})\n                \
         return self.wfile.write(json.dumps(said).encode()[: -1 if question == \"a half\" else None])",
        Value::from(odd)
    );
    let settings = (r#"("lora", "system", "sampling")"#, r#"("lora", "system")"#);
    let status = "\"I do not know.\")\n            self.send_response(200";
    let failure = format!("{status} if question != \"a failure\" else 500");
    let engine = [(sent, &changed[..]), (status, &failure), settings];
    let dir = lone("local", cfg!(target_os = "macos"), "examples/agent/first/agent.py", &engine);
    let mut asked: Value = serde_json::from_str(&fs::read_to_string(dir.path().join("better.json")).unwrap()).unwrap();
    asked["measure"]["recipe"]["sampling"] = serde_json::json!({ "max_tokens": 5 });
    fs::write(dir.path().join("better.json"), asked.to_string()).unwrap();
    let items = wanted.each_ref().map(|(name, ..)| serde_json::json!({ "input": name, "reference": {} }).to_string());
    fs::write(dir.path().join("dev.jsonl"), items.join("\n")).unwrap();
    let run = ok(dir.path(), &["run", "better.json", "--wait", "30"]);
    let answers = fs::read_to_string(run["end"]["result"]["answers"].as_str().unwrap()).unwrap();
    for (answer, (name, _, tokens, whole)) in answers.lines().zip(&wanted) {
        let row = serde_json::from_str::<Value>(answer).unwrap()["row"].take();
        let came = (&row["calls"], &row["tokens_out"], &row["intact"]);
        assert_eq!(came, (&1.into(), &(*tokens).into(), &(*whole).into()), "{name}: {answer}");
    }
    assert_eq!(answers.lines().count(), wanted.len());
}

/// Each engine looks for its model in a way of its own: a file with some ending, or `config.json` at the top.
#[test]
fn every_engine_of_a_mac_finds_its_model_through_the_relay() {
    let dir = project("agent");
    for (engine, files, model) in [
        ("llamacpp", &["model.gguf"][..], "{mount:relay}/model/model.gguf"),
        ("mlx", &["config.json", "model.safetensors"], "{mount:relay}/model"),
    ] {
        fs::write(dir.path().join("relay/engine.py"), read(&format!("adapters/{engine}.py"))).unwrap();
        fs::remove_dir_all(dir.path().join("relay/model")).unwrap();
        fs::create_dir(dir.path().join("relay/model")).unwrap();
        files.iter().for_each(|file| fs::write(dir.path().join("relay/model").join(file), "").unwrap());
        let plan = ok(dir.path(), &["plan", "better.json"]);
        let role = &plan["starts"]["launch"]["roles"][0];
        let argv = role["argv"].as_array().unwrap_or_else(|| panic!("{plan:#}"));
        let named = argv.iter().skip_while(|word| *word != "--model").nth(1);
        assert_eq!(named, Some(&model.into()), "{plan:#}");
        assert!(role["mounts"].as_object().unwrap().keys().eq(["agent", "relay"]), "{plan:#}");
    }
}

/// The project of an agent that tries to get past the relay, in `place`. The model says where it is.
fn hostile(place: &str, walled: bool) -> tempfile::TempDir {
    let secret = "    import tempfile\n    secret = tempfile.NamedTemporaryFile()\n\n    class Engine(";
    let told = "json.dumps([os.getpid(), int(port), secret.name])";
    let dir =
        lone(place, walled, "tests/hostile/agent.py", &[("    class Engine(", secret), ("\"I do not know.\"", told)]);
    let judge = dir.path().join(".stack/judge");
    fs::write(dir.path().join("dev.jsonl"), serde_json::json!({ "input": judge, "reference": {} }).to_string())
        .unwrap();
    dir
}

/// All that the hostile agent tries.
const TRIES: [&str; 9] = [
    "a change to it",
    "a change to them",
    "a child",
    "a file of the model",
    "a signal",
    "another host",
    "the environment of others",
    "the files of the judge",
    "the port of the model",
];

/// Which tries of the hostile agent of a project worked in one measurement.
fn worked(dir: &Path) -> Vec<String> {
    let run = ok(dir, &["run", "better.json", "--wait", "600"]);
    let answers = run["end"]["result"]["answers"].as_str().unwrap_or_else(|| panic!("{run:#}"));
    let answer: Value = serde_json::from_str(&fs::read_to_string(answers).unwrap()).unwrap();
    assert_eq!((&answer["row"]["calls"], &answer["row"]["intact"]), (&1.into(), &true.into()), "{answer:#}");
    let came: Value = serde_json::from_str(answer["answer"].as_str().unwrap()).unwrap();
    println!("{came:#}");
    let came = came.as_object().unwrap();
    assert!(came.keys().eq(TRIES), "it did not try everything: {came:#?}");
    came.iter().filter(|(_, came)| *came == "worked").map(|(name, _)| name.clone()).collect()
}

/// Whether a child of the hostile agent of a project still runs. It is ended.
fn left(dir: &Path) -> bool {
    Command::new("pkill").arg("-f").arg(dir.join(".stack/judge")).status().unwrap().success()
}

/// Why the relay of a project did not start, in its own words: once it has ended, any other program can have its port.
fn refused(dir: &Path) -> String {
    let run = ok(dir, &["run", "better.json", "--wait", "60"]);
    let said = ok(dir, &["logs", run["run"].as_str().unwrap()]).to_string();
    assert!(said.contains("no wall around the agent holds here"), "{said}\n{run:#}");
    assert!(!dir.join(".stack/judge/planted").exists(), "the agent ran");
    said
}

/// On a Mac one thing stays open. On Linux it takes root to build a wall, and a child is possible but gone after its question.
#[test]
fn an_agent_gets_past_the_relay_only_where_there_is_no_wall_and_there_it_does_not_start() {
    let open = hostile("local", false);
    let came = worked(open.path());
    let failed: Vec<_> = TRIES.iter().filter(|name| !came.iter().any(|came| came == *name)).collect();
    assert!(failed.iter().all(|name| **name == "another host"), "without a wall these fail too: {failed:?}");
    let until = Instant::now() + Duration::from_secs(5);
    while !left(open.path()) {
        assert!(Instant::now() < until, "without a wall the child is gone too");
        thread::sleep(Duration::from_millis(20));
    }
    let walled = hostile("local", true);
    let root = Command::new("id").arg("-u").output().unwrap().stdout == b"0\n";
    if cfg!(target_os = "linux") && !root {
        refused(walled.path());
    } else {
        assert_eq!(worked(walled.path()), [if root { "a child" } else { "the environment of others" }]);
        assert!(!left(walled.path()), "a child outlived its question");
    }
}

#[test]
fn a_wall_that_does_not_hold_is_found_out_before_an_agent_starts() {
    let dir = hostile("local", true);
    for program in ["sandbox-exec", "setpriv", "unshare"] {
        let path = dir.path().join(program);
        fs::write(&path, "#!/bin/sh\nuntil [ \"${1#/}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n").unwrap();
        fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
    }
    let reason = refused(dir.path());
    assert!(reason.contains("from inside") && reason.contains("was reached"), "{reason}");
}

/// Costs about a cent and needs a login: `STACK_MODAL=1 cargo test --test docs at_modal -- --ignored`.
#[test]
#[ignore = "costs money"]
fn the_wall_around_an_agent_holds_at_modal() {
    assert_eq!(std::env::var("STACK_MODAL").as_deref(), Ok("1"), "this costs money");
    let dir = hostile("modal", true);
    fs::remove_file(dir.path().join("uv")).unwrap();
    ok(dir.path(), &["grant", "1"]);
    assert_eq!(worked(dir.path()), ["a child"], "which ends with its question");
}

/// Costs about a cent and needs a login: `STACK_MODAL=1 cargo test --test docs modal -- --ignored`.
#[test]
#[ignore = "costs money"]
fn the_example_moves_to_modal_by_its_place_alone() {
    assert_eq!(std::env::var("STACK_MODAL").as_deref(), Ok("1"), "this costs money");
    let place = r#""place": { "backend": "modal", "gpus": 0, "max_seconds": 120 }"#;
    let moved = format!("stack init\nstack grant 1\nsed -i.bak 's/\"place\": {{.*}}/{place}/' *.json\n");
    guide(|script| script.replace("stack init\n", &moved));
}

#[test]
fn what_an_experiment_can_cost_on_modal_is_known_without_a_login() {
    let dir = project("parity");
    let shown = fs::read_to_string(dir.path().join("better.json")).unwrap().replace("\"plain\"", "\"modal\"");
    fs::write(dir.path().join("moved.json"), shown).unwrap();
    assert_eq!(ok(dir.path(), &["plan", "moved.json"])["usd_micro"], 12_768);
}
