//! What the documentation shows is what the program accepts.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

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

#[test]
fn every_json_example_is_accepted() {
    let dir = project("extract");
    for page in PAGES {
        for (kind, text) in blocks(page).iter().filter(|(kind, _)| kind.split(' ').next() == Some("json")) {
            if !kind.contains("parity") {
                accept(dir.path(), text);
            }
        }
    }
    for example in ["extract", "train", "parity", "gsm8k"] {
        let dir = project(example);
        for file in fs::read_dir(format!("{REPO}/examples/{example}")).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "json") {
                accept(dir.path(), &fs::read_to_string(path).unwrap());
            }
        }
    }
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
    assert_eq!((&verdict["outcome"], &verdict["items"]), (&"pass".into(), &39.into()), "{verdict:#}");
}

#[test]
fn the_example_adapters_work_as_the_guide_says() {
    guide(|script| script);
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
