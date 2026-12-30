//! The way to a project on another machine. There `stack door <agent>` answers one request of an agent who cannot open
//! the project. SSH starts it for the agent's key, whatever else SSH is asked for. Here [`Far`] sends the request.
//!
//! A request is a line `{"v":1,"op":…,"in":{…}}`, and an answer is a line as `--json` prints it. Files follow the line
//! that lists them, as their bytes, one after the other.

use crate::contract::envelope;
use crate::drive::{lock, revive};
use crate::error::{io_error, Result, StackError};
use crate::hash::{is_name, tree, tree_digest, Entry};
use crate::home::{is_run, keep, make_dir, put_path, Home};
use crate::hub;
use crate::judge::Judge;
use crate::ledger::now_ms;
use crate::process;
use crate::procinfo;
use crate::spec::{self, Experiment, Id, Names, Recipe, BUILT_IN};
use crate::verbs::{self, Written};
use crate::work::Named;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, stdin, stdout, BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// The most bytes of a request, without the files of a `put`.
const LONGEST: u64 = 4 << 20;
/// What a file or a directory takes on the disk beside its bytes.
const BLOCK: u64 = 4096;
/// How many seconds one connection waits at most for the end of a run.
const WAIT: u64 = 50;

/// All that can be asked of the door. `Put` lists the files of an artifact, and their bytes follow once the door has said that
/// it lacks them. `Read` gives the answers of a measurement or the files of an artifact.
#[derive(Deserialize)]
#[serde(tag = "op", content = "in", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Plan { experiment: Value },
    Run { experiment: Value, key: Option<String> },
    Status { name: Option<String>, wait: Option<u64> },
    Logs { name: String, bytes: Option<u64> },
    Submit { line: String, recipe: Value, hypothesis: Option<String>, key: Option<String>, plan: Option<bool> },
    Audit { line: String, key: Option<String> },
    Stop { name: String },
    Why { name: String },
    Put { files: Vec<Entry> },
    Read { name: String },
}

/// Answer one request of `agent`, who is asked for no name. The project may take `most` bytes.
pub fn serve(agent: &str, most: u64) -> Result<()> {
    std::env::set_var("STACK_AGENT", agent);
    let mut input = stdin().lock();
    match hear(&mut input) {
        Ok((op, request)) => match answer(request, most, &mut input) {
            Ok(Value::Null) => Ok(()),
            told => say(&op, told),
        },
        Err(e) => say("door", Err(e)),
    }
}

fn say(op: &str, told: Result<Value>) -> Result<()> {
    let mut out = stdout().lock();
    writeln!(out, "{}", envelope(op, told)).and_then(|()| out.flush()).map_err(|e| io_error("the connection", e))
}

fn hear(input: &mut impl BufRead) -> Result<(String, Request)> {
    let wrong = |why: String| StackError::new("usage", why);
    let mut line = String::new();
    if input.take(LONGEST).read_line(&mut line).is_err() || !line.ends_with('\n') {
        return Err(wrong(format!(
            "a request is one line of at most {LONGEST} bytes, with the list of files of a put"
        )));
    }
    let mut asked: Value = serde_json::from_str(&line).map_err(|e| wrong(e.to_string()))?;
    if asked.as_object_mut().and_then(|asked| asked.remove("v")) != Some(json!(1)) {
        return Err(wrong("this door takes requests of version 1".into()));
    }
    let op = asked["op"].as_str().unwrap_or("door").to_string();
    Ok((op, serde_json::from_value(asked).map_err(|e| wrong(e.to_string()))?))
}

fn answer(request: Request, most: u64, input: &mut impl Read) -> Result<Value> {
    let home = &Home::find(&std::env::current_dir().map_err(|e| io_error("the current directory", e))?)?;
    revive(home)?;
    let experiment = |written: &Value| {
        let mut experiment: Experiment = known(written)?;
        experiment.check()?;
        let named = home.resolve("artifacts", &home.root, &mut experiment)?;
        allowed(home, (experiment, named))
    };
    match request {
        Request::Plan { experiment: written } => verbs::plan_only(home, &experiment(&written)?.0),
        Request::Run { experiment: written, key } => {
            room(home, most, 0)?;
            verbs::start(home, experiment(&written)?, key.as_deref())
        }
        Request::Status { name, wait } => verbs::status(home, name.as_deref(), wait.unwrap_or(0).min(WAIT)),
        Request::Logs { name, bytes } => verbs::logs(home, &name, bytes.unwrap_or(4000)),
        Request::Submit { line, recipe, hypothesis, key, plan } => {
            let what = match recipe.as_str().filter(|name| is_run(name)) {
                Some(run) => Written::Path(home.work().read()?.run(run)?.run.clone()),
                None => Written::Json(json!(known::<Recipe>(&recipe)?)),
            };
            let experiment = allowed(home, verbs::submission(home, &line, &what, hypothesis)?)?;
            if plan == Some(true) {
                return verbs::plan_only(home, &experiment.0);
            }
            room(home, most, 0)?;
            verbs::start(home, experiment, key.as_deref())
        }
        Request::Audit { line, key } => {
            room(home, most, 0)?;
            verbs::audit(home, &line, key.as_deref())
        }
        Request::Stop { name } => verbs::stop(home, &name),
        Request::Why { name } => verbs::why(home, &name),
        Request::Put { files } => {
            let id = listed(&files)?;
            if home.check("artifacts", &id).is_err() {
                let part = reserve(home, most, &files)?;
                say("put", Ok(json!({ "send": id })))?;
                part.fill(&files, input)?;
            }
            verbs::stored(home, &id)
        }
        Request::Read { name } => {
            let (dir, files) = if is_run(&name) {
                let measured = home.work().read()?.run(&name)?.experiment.measure.is_some();
                let path = home.root.join("runs").join(format!("{name}-answers.jsonl"));
                if !measured || !path.is_file() {
                    return Err(StackError::new("no_answers", format!("{name} is no measurement that has ended")));
                }
                (home.root.join("runs"), tree(&path)?)
            } else {
                named(&name)?;
                hidden(&home.judge().read()?, &name)?;
                let files = home.files("artifacts", &name)?;
                let away =
                    || StackError::new("only_at_hub", format!("the files of {name} are not here but at the Hub"));
                (home.here("artifacts", &name).ok_or_else(away)?, files)
            };
            say("read", Ok(json!({ "files": files })))?;
            send(&dir, &files, &mut stdout().lock()).map(|()| Value::Null)
        }
    }
}

/// An error if `name` could be taken for a path.
fn named(name: &str) -> Result<()> {
    if is_name(name) || is_run(name) {
        return Ok(());
    }
    Err(StackError::new("path_refused", format!("{name:?} is neither an artifact nor a run"))
        .hint("the project is on another machine: store the file with stack put and use the name that this tells"))
}

/// What an agent wrote, with the artifacts that it refers to. A path in it is refused, not looked for.
fn known<T: Names + DeserializeOwned>(written: &Value) -> Result<T> {
    let mut written: T = spec::read(&written.to_string())?;
    written.names().into_iter().try_for_each(|name| named(name))?;
    Ok(written)
}

/// An error if an exam takes its questions from the artifact `name`. The project can have those outside `judge/` too.
fn hidden(judge: &Judge, name: &str) -> Result<()> {
    match judge.exams.values().any(|sealed| sealed.exam.pool.id() == name) {
        true => Err(StackError::new("exam_hidden", format!("{name} has the questions of an exam"))),
        false => Ok(()),
    }
}

/// `experiment`, unless something in it would run on this machine that its owner did not seal.
fn allowed(home: &Home, (mut experiment, named): (Experiment, Named)) -> Result<(Experiment, Named)> {
    let judge = home.judge().read()?;
    let (backend, mut policies) = (&experiment.place.backend, judge.policies.values());
    if backend == "local" || backend != "modal" && !policies.any(|policy| policy.place.backend == *backend) {
        return Err(StackError::new("place_refused", format!("an agent on another machine cannot use {backend:?}"))
            .hint("the backends for it are modal and those that a policy names, but never local"));
    }
    let engine = experiment.recipe().map(|recipe| &recipe.engine.adapter);
    let engine = engine.filter(|engine| !BUILT_IN.contains(&engine.as_str()));
    let engine =
        engine.filter(|engine| !judge.policies.values().any(|policy| policy.anchor.engine.adapter == **engine));
    let scorer = experiment.measure.as_ref().and_then(|measure| measure.scorer.program());
    let scorer =
        scorer.filter(|scorer| !judge.exams.values().any(|sealed| sealed.exam.scorer.program() == Some(scorer)));
    if let Some(program) = engine.or(scorer) {
        return Err(StackError::new("program_refused", format!("{program} would run on the machine of the project"))
            .hint("the engines and scorers for an agent on another machine are the built-in ones and those of a sealed policy or exam"));
    }
    experiment.names().into_iter().try_for_each(|name| hidden(&judge, name))?;
    Ok((experiment, named))
}

/// The name of an artifact with these files. They are in byte order, so none is there twice, and none is outside.
fn listed(files: &[Entry]) -> Result<Id> {
    let inside = |path: &str| path.split('/').all(|part| !["", ".", ".."].contains(&part));
    let right = files.iter().all(|file| inside(&file.path) && i64::try_from(file.size).is_ok());
    if !right || !files.is_sorted_by(|a, b| a.path < b.path) {
        return Err(StackError::new(
            "files_refused",
            "the list of files has a path out of place, twice or out of order",
        ));
    }
    Ok(tree_digest(files))
}

/// An error if the project would take more than `most` bytes with `more` than it has.
fn room(home: &Home, most: u64, more: u64) -> Result<()> {
    fn size(path: &Path) -> u64 {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_dir() => {
                let entries = fs::read_dir(path).into_iter().flatten().flatten();
                entries.fold(BLOCK, |sum, entry| sum.saturating_add(size(&entry.path())))
            }
            meta => meta.map_or(0, |meta| meta.len().saturating_add(BLOCK)),
        }
    }
    let has = size(&home.root);
    if has.saturating_add(more) <= most {
        return Ok(());
    }
    Err(StackError::new(
        "over_limit",
        format!("the project has {has} bytes and may have {most}; this takes {more} more"),
    )
    .hint("the owner sets the limit with --most-bytes of stack door"))
}

/// Room for `files` that nobody else is given. What a door that was killed had reserved is free again.
fn reserve(home: &Home, most: u64, files: &[Entry]) -> Result<Part> {
    let _turn = loop {
        match lock(home, "put")? {
            Some(turn) => break turn,
            None => sleep(Duration::from_millis(10)),
        }
    };
    for part in fs::read_dir(home.root.join("artifacts")).into_iter().flatten().flatten() {
        let name = part.file_name();
        let pid = name.to_str().and_then(|name| name.strip_prefix("part-")?.split('-').next()?.parse().ok());
        if pid.is_some_and(|pid| procinfo::process(pid).is_none()) {
            _ = fs::remove_dir_all(part.path());
        }
    }
    let takes = |file: &Entry| file.size.saturating_add(BLOCK * file.path.split('/').count() as u64);
    room(home, most, files.iter().map(takes).fold(BLOCK, u64::saturating_add))?;
    Part::new(home, files)
}

/// A new directory in the store of artifacts. It is gone in the end unless it became an artifact.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(&self.0);
    }
}

impl Part {
    /// Make all `files`, each as long as it will be. One that is there already under this or a like name is an error.
    fn new(home: &Home, files: &[Entry]) -> Result<Self> {
        let part = Self(home.root.join("artifacts").join(format!("part-{}-{}", std::process::id(), now_ms())));
        make_dir(&part.0)?;
        for file in files {
            let path = part.0.join(&file.path);
            make_dir(path.parent().expect("it is in the directory"))?;
            let mode = if file.exec { 0o755 } else { 0o644 };
            let new = OpenOptions::new().write(true).create_new(true).mode(mode).open(&path);
            new.and_then(|new| new.set_len(file.size)).map_err(|e| io_error(&file.path, e))?;
        }
        Ok(part)
    }

    /// Take the bytes of `files` and the end of the input, and store what is right.
    fn fill(self, files: &[Entry], from: &mut impl Read) -> Result<Id> {
        let mut take = || {
            for file in files {
                let mut to = OpenOptions::new().write(true).open(self.0.join(&file.path))?;
                if io::copy(&mut from.by_ref().take(file.size), &mut to)? < file.size {
                    return Ok(false);
                }
            }
            Ok(from.read(&mut [0])? == 0)
        };
        if !take().map_err(|e| io_error("the files", e))? || tree(&self.0)? != files {
            return Err(StackError::new(
                "bytes_wrong",
                "what came is not what the list of files says, or not all of it",
            )
            .hint("a file may have changed meanwhile, or the connection ended: send it again"));
        }
        keep(&self.0, files)
    }
}

/// Write the bytes of `files`, which are in `dir`.
fn send(dir: &Path, files: &[Entry], to: &mut impl Write) -> Result<()> {
    for file in files {
        let path = dir.join(&file.path);
        let sent = File::open(&path).and_then(|from| io::copy(&mut from.take(file.size), to));
        if sent.map_err(|e| io_error(path.display(), e))? < file.size {
            return Err(StackError::new("io", format!("{} became shorter", path.display())));
        }
    }
    to.flush().map_err(|e| io_error("the connection", e))
}

/// The project on another machine that `STACK_HOME` names, as `ssh://stack@host:22`.
pub struct Far(String);

/// What `ssh` said of errors up to a time.
type Said = Box<dyn FnOnce(Instant) -> (Vec<u8>, bool)>;

/// What SSH is asked to do. The door comes in its place, and with a key that opens a shell an agent reads this.
const NO_DOOR: &str =
    "echo 'this key opens a shell and not the door of a project: command= is missing in authorized_keys'";

/// One request and its answers.
struct Talk {
    ssh: Child,
    to: Option<ChildStdin>,
    from: BufReader<ChildStdout>,
    said: Option<Said>,
}

impl Drop for Talk {
    fn drop(&mut self) {
        _ = self.ssh.kill();
        _ = self.ssh.wait();
    }
}

impl Talk {
    /// The next answer. Without one, what `ssh` said tells why.
    fn hear(&mut self) -> Result<Value> {
        let mut line = String::new();
        _ = self.from.read_line(&mut line);
        let told: Value = serde_json::from_str(&line).unwrap_or_default();
        if told["ok"] == true {
            return Ok(told["data"].clone());
        }
        let error = &told["error"];
        let text = |field: &str| error[field].as_str().map(str::to_string);
        if let (Some(code), Some(message)) = (text("code"), text("message")) {
            let details = error["details"].as_array().cloned().unwrap_or_default();
            let retryable = error["retryable"] == true;
            return Err(StackError { code: code.leak(), message, hint: text("hint"), retryable, details });
        }
        let said = self.said.take().map(|said| said(Instant::now() + Duration::from_secs(1)).0).unwrap_or_default();
        let said = line + &String::from_utf8_lossy(&said);
        let why = if said.trim().is_empty() { "the connection ended without an answer" } else { said.trim() };
        let hint = "what was asked may have arrived: a run and an exam are safe to ask for again, best with a key";
        Err(StackError { retryable: true, ..StackError::new("unreachable", why).hint(hint) })
    }
}

impl Far {
    pub fn named() -> Option<Self> {
        std::env::var("STACK_HOME").ok().filter(|home| home.starts_with("ssh://")).map(Self)
    }

    fn ask(&self, op: &str, input: Value) -> Result<Talk> {
        let mut ssh = Command::new("ssh");
        ssh.args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=15"]);
        ssh.args([&self.0, NO_DOOR]);
        ssh.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut ssh = ssh.spawn().map_err(|e| io_error("ssh", e))?;
        let (mut to, from) = (ssh.stdin.take().unwrap(), BufReader::new(ssh.stdout.take().unwrap()));
        let said = process::keep(ssh.stderr.take().unwrap(), 1 << 16);
        _ = to.write_all(format!("{}\n", json!({ "v": 1, "op": op, "in": input })).as_bytes());
        Ok(Talk { ssh, to: Some(to), from, said: Some(Box::new(said)) })
    }

    /// Answer a command of an agent as this machine would if it had the project. `input` is what the door takes, but files
    /// are named by their paths here.
    pub fn call(&self, op: &str, mut input: Value) -> Result<Value> {
        if op == "put" {
            let path = input["path"].as_str().ok_or_else(|| StackError::new("usage", "path is missing"))?;
            return self.put(Path::new(path));
        }
        if let Some(experiment) = input.get_mut("experiment") {
            *experiment = self.with_files(experiment, Experiment::check)?;
        }
        if let Some(recipe) = input.get_mut("recipe").filter(|recipe| !recipe.as_str().is_some_and(is_run)) {
            *recipe = self.with_files(recipe, |_: &Recipe| Ok(()))?;
        }
        let mut told = self.ask(op, input)?.hear()?;
        let run = told["run"].as_str().unwrap_or_default().to_string();
        if let Some(answers) = told.pointer_mut("/end/result/answers") {
            *answers = self.answers(&run)?.into();
        }
        for before in told.get_mut("came_from").and_then(Value::as_array_mut).into_iter().flatten() {
            let result = before.pointer_mut("/end/result").and_then(Value::as_object_mut);
            result.map(|result| result.remove("answers"));
        }
        Ok(told)
    }

    /// Ask for the end of the run that `told` is about for up to `seconds`, one connection after the other.
    pub fn wait(&self, mut told: Value, seconds: u64) -> Result<Value> {
        let until = Instant::now() + Duration::from_secs(seconds);
        while told["run"].is_string() && told["end"].is_null() && Instant::now() < until {
            let left = until.saturating_duration_since(Instant::now()).as_secs().clamp(1, WAIT);
            told = self.call("status", json!({ "name": told["run"], "wait": left }))?;
        }
        Ok(told)
    }

    /// What someone wrote, once it passed `check` and the files it names are stored there.
    fn with_files<T>(&self, written: &Value, check: impl Fn(&T) -> Result<()>) -> Result<Value>
    where
        T: Names + Serialize + DeserializeOwned,
    {
        let path = written.as_str().map(|path| Written::Path(path.into()));
        let (text, dir) = path.unwrap_or_else(|| Written::Json(written.clone())).text()?;
        let mut written: T = spec::read(&text)?;
        check(&written)?;
        let put = |path: &Path| Ok(self.put(path)?["artifact"].as_str().unwrap_or_default().into());
        written.names().into_iter().try_for_each(|name| put_path(&dir, name, put))?;
        Ok(json!(written))
    }

    fn put(&self, path: &Path) -> Result<Value> {
        if path.to_str().is_some_and(hub::is_origin) {
            return Err(StackError::new("hub_refused", "the machine of a project asks the Hub only for its owner")
                .hint("the owner can use stack put with it there: then the name of the artifact works from here"));
        }
        let files = tree(path)?;
        let mut talk = self.ask("put", json!({ "files": files }))?;
        let told = talk.hear()?;
        if told["send"].is_null() {
            return Ok(told);
        }
        let root = path.canonicalize().map_err(|e| io_error(path.display(), e))?;
        let dir = if root.is_file() { root.parent().unwrap_or(&root) } else { &root };
        _ = talk.to.take().map(|mut to| send(dir, &files, &mut to));
        talk.hear()
    }

    /// Keep the answers of a measurement on this machine and tell where.
    fn answers(&self, run: &str) -> Result<String> {
        let mut talk = self.ask("read", json!({ "name": run }))?;
        let files = serde_json::from_value(talk.hear()?["files"].clone());
        let files: Vec<Entry> = files.map_err(|e| StackError::new("file_invalid", e.to_string()))?;
        let home = std::env::home_dir().ok_or_else(|| StackError::new("io", "there is no home directory"))?;
        let (cache, id) = (Home { root: home.join(".cache/stack") }, listed(&files)?);
        if cache.path("artifacts", &id).is_err() {
            Part::new(&cache, &files)?.fill(&files, &mut talk.from)?;
        }
        let path = files.iter().map(|file| &file.path).fold(cache.path("artifacts", &id)?, |dir, file| dir.join(file));
        Ok(path.to_string_lossy().into_owned())
    }
}
