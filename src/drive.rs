//! Carrying one run from its first launch to its end. A driver keeps nothing to itself: it writes down
//! what it is about to do and what came of it, so that another can go on from there.

use crate::adapter::{Backend, Identity, Launch, Order, Phase, Plan, Program, Role, Seen, Site, RESUME};
use crate::error::{io_error, Result, StackError};
use crate::exam;
use crate::hash::{canon, digest, is_name, sha256, tree, Entry};
use crate::home::{make_dir, write, Home};
use crate::hub;
use crate::items::{mark, program, read_items};
use crate::ledger::now_ms;
use crate::load::{self, Answer, Target};
use crate::local::Local;
use crate::process::{self, detach, DRIVER};
use crate::procinfo;
use crate::spec::{Experiment, Id, Item, Job, Load, Measure, Place, Recipe, Record};
use crate::verdict::{Metric, Row, PPM};
use crate::work::{End, Event, Launched, Outcome, Run};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::{self, sleep};
use std::time::{Duration, Instant, SystemTime};

/// How often a wait looks again.
const LOOK: Duration = Duration::from_millis(50);
/// How often a program that did not start is started again.
const TRIES: u32 = 5;
/// How many limits are tried to find the longest that a run can still pay for.
const PROBES: u32 = 20;
/// How long a backend may fail to answer before the run ends for that reason.
const PATIENCE: Duration = Duration::from_secs(600);
/// How long a backend surely knows a key that nobody asks for, in milliseconds. Modal keeps one for seven days.
const KEPT_MS: u64 = 6 * 86_400_000;
const FORGOTTEN: &str = "the backend may have forgotten it";

const MODAL: &str = include_str!("../adapters/modal.py");
const ADAPTERS: [(&str, &str); 4] = [
    ("mlx", include_str!("../adapters/mlx.py")),
    ("llamacpp", include_str!("../adapters/llamacpp.py")),
    ("vllm", include_str!("../adapters/vllm.py")),
    ("sglang", include_str!("../adapters/sglang.py")),
];

/// One run and what it takes to carry it forward.
pub struct Drive<'a> {
    pub home: &'a Home,
    pub run: String,
    pub place: Place,
    /// Where at the Hub its artifacts were from when it was accepted.
    origins: BTreeMap<Id, String>,
    backend: Box<dyn Backend>,
    /// What the history was when it was last searched for a stop.
    searched: Cell<Option<(u64, SystemTime)>>,
    /// The plan of each recipe that was asked for. The same question has the same answer.
    plans: RefCell<BTreeMap<Id, Plan>>,
}

/// Whether the launch `name` is one of those in `role`, which are counted: `best-1`, `best-2`.
fn plays(name: &str, role: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(r, _)| r == role)
}

/// Why a program ended that nobody asked, but that was not the one that was checked: the backend had started it again.
const UNCHECKED: &str = "idle, but started again since it was checked";

/// An engine that was started and may not answer yet.
pub struct Started {
    launch: String,
    handle: String,
    plan: Plan,
}

/// An engine that answers.
pub struct Up {
    launch: String,
    handle: String,
    target: Target,
    reach: Value,
    seen: Seen,
    adapter: Program,
    plan: Plan,
    identity: Identity,
}

/// What an engine was seen to be while it answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Observed {
    pub record: Record,
    /// Why it cannot be trusted to have been what was asked for. Empty when it can.
    pub doubts: Vec<String>,
    /// Whether the backend ended it at its time limit before it was done.
    pub timed_out: bool,
    /// Whether the program that was asked still said after it what it is.
    pub lasted: bool,
}

/// Start a driver for every open run that has none.
pub fn revive(home: &Home) -> Result<()> {
    for run in home.work().read()?.runs.iter().filter(|run| run.end.is_none()) {
        if lock(home, &run.run)?.is_some() || orphaned(home, &run.run) {
            let path = home.root.join("runs").join(format!("{}.log", run.run));
            let log = OpenOptions::new().create(true).append(true).open(&path);
            let me = std::env::current_exe().map_err(|e| io_error("the path of stack", e))?;
            let mut driver = Command::new(me);
            driver.args(["work", &run.run]).env("STACK_HOME", &home.root).current_dir(&home.root);
            driver.env_remove(DRIVER).env_remove(RESUME);
            driver.stdin(Stdio::null()).stdout(Stdio::null());
            driver.stderr(log.map_err(|e| io_error(path.display(), e))?);
            let mut driver = detach(&mut driver).spawn().map_err(|e| io_error("stack work", e))?;
            thread::spawn(move || driver.wait());
        }
    }
    Ok(())
}

fn lock_file(home: &Home, name: &str) -> Result<File> {
    let path = home.root.join("runs").join(format!("{name}.lock"));
    OpenOptions::new().create(true).append(true).open(&path).map_err(|e| io_error(path.display(), e))
}

/// The lock `name`, or `None` while someone else holds it. It is let go when the file is closed.
pub fn lock(home: &Home, name: &str) -> Result<Option<File>> {
    lock_file(home, name).map(|file| file.try_lock().is_ok().then_some(file))
}

/// Whether the last driver of `run` is gone. A program that it was starting when it was killed can have its lock for a
/// moment longer.
fn orphaned(home: &Home, run: &str) -> bool {
    let drivers = fs::read_to_string(home.root.join("runs").join(format!("{run}.lock"))).unwrap_or_default();
    let last = drivers.lines().last().and_then(|pid| pid.parse().ok());
    last.is_some_and(|pid| procinfo::process(pid).is_none())
}

/// End the programs that a driver of `run` runs itself, such as a scorer.
pub fn quit(home: &Home, run: &str) -> Result<()> {
    let mark = format!("{DRIVER}={}-{run}", home.id()?);
    process::stop(|p| p.carries(&mark), Duration::ZERO).map(drop).map_err(|e| io_error("processes", e))
}

/// Carry `run` to its end. Returns at once if another driver does, or if it has ended. Each driver leaves its number in
/// the lock, so the next one knows that there was one before. It does so before it waits for the lock of one that is gone,
/// so nobody starts yet another.
pub fn work(home: &Home, run: &str) -> Result<()> {
    let io = |e| io_error(format!("the lock of {run}"), e);
    let mut lock = lock_file(home, run)?;
    let free = lock.try_lock().is_ok();
    if !free && !orphaned(home, run) {
        return Ok(());
    }
    let another = lock.metadata().map_err(io)?.len() > 0;
    writeln!(lock, "{}", std::process::id()).map_err(io)?;
    if !free {
        lock.lock().map_err(io)?;
    }
    let found = home.work().read()?.run(run)?.clone();
    if found.end.is_some() {
        return Ok(());
    }
    if another {
        quit(home, run)?;
    }
    std::env::set_var(DRIVER, format!("{}-{run}", home.id()?));
    let end = Drive::new(home, &found).and_then(|drive| {
        let end = drive.intent(&found.experiment).or_else(|e| drive.go_on().and(Err(e)));
        drive.stop_all(None).map(|()| end).and_then(|end| end)
    });
    let end = end.unwrap_or_else(|e| End { outcome: Outcome::Failed, ..ended(Some(e.to_string())) });
    let mut end = if found.experiment.submit.is_some() { exam::settle(home, run, end)? } else { end };
    if end.outcome == Outcome::Failed && home.work().read()?.run(run)?.stop {
        end.outcome = Outcome::Stopped;
    }
    home.work().update("driver", |work| work.finish(run, end))
}

/// Whether a backend that says nothing of `launch` may have forgotten it although it ran: its handle was known, or it was
/// allowed days ago.
fn forgettable(launch: &Launched) -> bool {
    launch.handle.is_some() || now_ms().saturating_sub(launch.at) > KEPT_MS
}

fn twice(launch: &str) -> StackError {
    StackError::new("started_twice", format!("the backend started {launch} twice"))
}

fn ended(reason: Option<String>) -> End {
    End { outcome: Outcome::Succeeded, reason, output: None, result: None }
}

/// The path of a program that comes with Stack, whose text it is.
pub fn built_in(home: &Home, name: &str, text: &str) -> Result<String> {
    let dir = home.root.join("adapters");
    let path = dir.join(format!("{name}-{}.py", &sha256(text.as_bytes())[..16]));
    if !path.is_file() {
        make_dir(&dir)?;
        write(&path, text.as_bytes())?;
    }
    Ok(path.to_string_lossy().into_owned())
}

/// The backend `name`: this machine, Modal, or the program `backends/<name>` of the project. `submit` to Modal
/// may have a model to upload; what is quick there has a limit of its own.
pub fn backend(home: &Home, name: &str) -> Result<Box<dyn Backend>> {
    if name == "local" {
        let me = std::env::current_exe().map_err(|e| io_error("the path of stack", e))?;
        let hold = vec![me.to_string_lossy().into_owned(), "hold".into()];
        return Ok(Box::new(Local { runs: home.root.join("runs"), hold }));
    }
    let program = |argv: &[&str], seconds| {
        let argv = ["env", "-u", DRIVER].iter().chain(argv).map(|word| word.to_string()).collect();
        Ok(Box::new(Program { argv, timeout: Duration::from_secs(seconds) }) as Box<dyn Backend>)
    };
    if name == "modal" {
        return program(&["uv", "run", "--quiet", "--script", &built_in(home, name, MODAL)?], 3600);
    }
    let path = home.root.join("backends").join(name);
    if name.contains('/') || !path.is_file() {
        return Err(StackError::new("backend_unknown", format!("there is no backend {name}"))
            .hint("local and modal are built in; any other is a program in .stack/backends"));
    }
    program(&[&path.to_string_lossy()], 120)
}

/// The adapter of a recipe's engine: one that comes with Stack, or an artifact.
fn engine(home: &Home, recipe: &Recipe) -> Result<Program> {
    let name = &recipe.engine.adapter;
    let Some((_, text)) = ADAPTERS.iter().find(|(built_in, _)| built_in == name) else {
        return program(&home.path("artifacts", name)?);
    };
    Ok(Program { argv: vec!["python3".into(), built_in(home, name, text)?], timeout: Duration::from_secs(60) })
}

/// Whether something accepts connections at `url`, if that can be told without a look at names or certificates.
/// Much cheaper than a probe, so an engine that needs time to start is looked at more often.
fn listens(url: &str) -> bool {
    let address = url.trim_start_matches("http://").parse::<SocketAddr>();
    address.map_or(true, |address| TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok())
}

/// Tells a stored directory from one that takes its place later, which can get the same inode. Not every system says when a
/// directory was made. There it is the last change, such as when it got its name.
fn copy(path: &Path) -> String {
    let since = |meta: &fs::Metadata| {
        meta.created().map_or(format!("{} {}", meta.ctime(), meta.ctime_nsec()), |at| format!("{at:?}"))
    };
    fs::metadata(path).map_or_else(|e| e.to_string(), |meta| format!("{} {}", meta.ino(), since(&meta)))
}

/// The last whole checkpoint in `dir` that is newer than `step`. Each is a directory named by its step. In it `DONE` was written
/// last, and has the other files as `sha256sum` prints them.
fn checkpoint(dir: &Path, step: Option<u64>) -> Option<(u64, PathBuf)> {
    let whole = |path: &Path| {
        let done = fs::read_to_string(path.join("DONE")).unwrap_or_default();
        let named: BTreeSet<String> = done.lines().map(str::to_string).collect();
        let files = tree(path).unwrap_or_default().into_iter().filter(|file| file.path != "DONE");
        !named.is_empty() && named == files.map(|file| format!("{}  {}", file.sha256, file.path)).collect()
    };
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let at =
            entry.file_name().to_str().and_then(|name| name.parse().ok().filter(|at: &u64| at.to_string() == name));
        at.filter(|at| Some(*at) > step).map(|at| found.insert(at, entry.path()));
    }
    found.into_iter().rev().find(|(_, path)| whole(path))
}

/// How the engine of `recipe` would be started at a place. Starts nothing. A plan that leaves out something of
/// the recipe is an error: what would be kept is not what would have run. When an engine ends for want of requests, and how
/// files come to a backend, is between Stack and the backend: an engine is not told, and may refuse what it does not know.
pub fn plan(home: &Home, site: &Site, place: &Place, recipe: &Recipe) -> Result<Plan> {
    let mut files = BTreeMap::new();
    for id in std::iter::once(&recipe.weights).chain(&recipe.lora) {
        let listed = home.files("artifacts", id)?;
        files.insert(id, listed.iter().map(|f| json!({ "path": f.path, "size": f.size })).collect::<Vec<_>>());
    }
    let place = Place { idle_seconds: None, yield_seconds: None, ..place.clone() };
    let mut question = json!({ "recipe": recipe, "place": place, "site": site, "files": files });
    question["site"].as_object_mut().unwrap().retain(|name, _| !["hub", "idle"].contains(&name.as_str()));
    let plan: Plan = engine(home, recipe)?.ask("plan", question)?;
    let mounted: Vec<&Id> = plan.launch.roles.iter().flat_map(|role| role.mounts.values()).collect();
    let mut wanted = recipe.record();
    wanted.retain(|path, value| match path.as_str() {
        "subject.weights" | "subject.lora" => !mounted.iter().any(|id| *value == **id),
        path => path.starts_with("engine.options.") && plan.expect.get(path) != Some(value),
    });
    match wanted.first_key_value() {
        Some((path, value)) => Err(StackError::new(
            "adapter_failed",
            format!("the plan of {} does not have {path} as {value}", recipe.engine.adapter),
        )),
        None => Ok(plan),
    }
}

impl<'a> Drive<'a> {
    fn new(home: &'a Home, found: &Run) -> Result<Self> {
        let (run, place, origins) = (found.run.clone(), found.experiment.place.clone(), found.origins.clone());
        let backend = backend(home, &place.backend)?;
        Ok(Self { home, run, place, origins, backend, searched: Cell::new(None), plans: RefCell::default() })
    }

    /// What the run came to. Only an exam looks itself whether the copies that it used stayed what they were.
    fn intent(&self, experiment: &Experiment) -> Result<End> {
        let mut end = match experiment {
            Experiment { job: Some(job), .. } => {
                let made = self.home.root.join("runs").join(format!("{}-made", self.run));
                let told = self.job(job, &made);
                _ = fs::remove_dir_all(&made);
                told
            }
            Experiment { serve: Some(recipe), .. } => self.serve(recipe),
            Experiment { measure: Some(measure), .. } => self.measure(measure),
            Experiment { submit: Some(submit), .. } => return self.sit(submit).map(|()| ended(None)),
            _ => experiment.check().map(|()| ended(None)),
        }?;
        let used = fs::read_dir(self.copies()).into_iter().flatten().flatten();
        for changed in used.filter_map(|used| self.changed(used.file_name().to_str()?)) {
            let doubts = &mut end.result.get_or_insert_default()["doubts"];
            *doubts = doubts.as_array().into_iter().flatten().cloned().chain([changed.to_string().into()]).collect();
        }
        Ok(end)
    }

    fn write(&self, event: Event) -> Result<()> {
        self.home.work().update("driver", |_| Ok((vec![event], ())))
    }

    pub fn note(&self, note: Value) -> Result<()> {
        self.write(Event::Noted { run: self.run.clone(), note })
    }

    /// Look until `look` finds something. Ends with an error when the run is asked to stop. What takes long is
    /// looked at less often the longer the wait gets, so that it keeps nothing busy.
    pub fn wait<T>(&self, mut look: impl FnMut() -> Result<Option<T>>) -> Result<T> {
        let since = Instant::now();
        loop {
            self.go_on()?;
            let began = Instant::now();
            if let Some(found) = look()? {
                return Ok(found);
            }
            sleep(LOOK.max((began.elapsed() * 4).min(since.elapsed() / 10)));
        }
    }

    /// An error once someone has asked the run to stop.
    pub fn go_on(&self) -> Result<()> {
        let (work, last) = (self.home.work(), self.searched.take());
        self.searched.set(work.stamp());
        if self.searched.get() != last && work.read()?.run(&self.run)?.stop {
            self.searched.set(None);
            return Err(StackError::new("stopped", "someone asked the run to stop"));
        }
        Ok(())
    }

    fn key(&self, launch: &str) -> Result<String> {
        Ok(format!("{}-{}-{launch}", self.home.id()?, self.run))
    }

    /// Start `launch` as the next one with this role, and return its name, its handle and `true`. One that an
    /// earlier driver left open, or with `once` any earlier one that ran, is taken over instead, and needs no files any more.
    /// One whose handle is known is never sent again, and one that nobody saw for days is only looked for: a backend that has
    /// forgotten its key would start it anew.
    fn launch(&self, role: &str, launch: &Launch, place: &Place, once: bool) -> Result<(String, String, bool)> {
        let path = |id: &Id| self.home.root.join("artifacts").join(id).to_string_lossy().into_owned();
        let mounted = launch.roles.iter().flat_map(|role| role.mounts.values());
        let paths: BTreeMap<Id, String> = mounted.map(|id| (id.clone(), path(id))).collect();
        let mut launch = launch.clone();
        launch.roles.iter_mut().for_each(|role| _ = role.env.remove(DRIVER));
        let mut tries = 0;
        loop {
            let work = self.home.work().read()?;
            let started = &work.run(&self.run)?.launches;
            let count = started.keys().filter(|name| plays(name, role)).count();
            let last = started.get(&format!("{role}-{count}"));
            let lost = |l: &Launched| l.handle.is_none() && l.ended.as_deref() == Some(FORGOTTEN);
            let last = last.filter(|l| l.ended.is_none() || once && l.handle.is_some() || lost(l));
            let name = format!("{role}-{}", if last.is_some() { count } else { count + 1 });
            let handle = last.and_then(|l| l.handle.clone());
            if handle.is_none() && last.is_some_and(forgettable) {
                let key = self.key(&name)?;
                let handle = match &self.patient(|| self.backend.find(&key))?[..] {
                    [handle] => handle.clone(),
                    [] => {
                        return Err(StackError::new("forgotten", format!("nobody saw for days whether {name} started")))
                    }
                    _ => return Err(twice(&name)),
                };
                self.write(Event::LaunchSeen { run: self.run.clone(), launch: name, handle })?;
                continue;
            }
            let usd = if handle.is_some() { 0 } else { self.patient(|| self.backend.quote(&launch, place))? };
            if last.is_none() {
                paths.keys().try_for_each(|id| self.bring(id))?;
            }
            let key = self.key(&name)?;
            let order = Order { key, launch: launch.clone(), place: place.clone(), paths: paths.clone() };
            let id = digest(&order)?;
            self.home.work().update("driver", |work| work.arm(&self.run, &name, id, usd, now_ms() / 1000))?;
            if let Some(handle) = handle {
                return Ok((name, handle, false));
            }
            let (handles, error) = match self.backend.submit(&order) {
                Ok(handle) => (vec![handle], None),
                Err(e) => (self.wait(|| Ok(self.answered(self.backend.find(&order.key))))?, Some(e)),
            };
            let run = self.run.clone();
            match (&handles[..], error) {
                ([handle], _) => {
                    self.write(Event::LaunchSeen { run, launch: name.clone(), handle: handle.clone() })?;
                    return Ok((name, handle.clone(), last.is_none()));
                }
                ([], _) if self.home.work().read()?.run(&run)?.launches.get(&name).is_some_and(forgettable) => continue,
                ([], Some(e)) => {
                    let reason = "never started".into();
                    self.write(Event::LaunchEnded { run, launch: name, reason, usd_micro: 0 })?;
                    let refused = e.code == "refused" && e.details.iter().any(|refusal| refusal["code"] != "conflict");
                    tries += 1;
                    if refused || tries == TRIES {
                        return Err(e);
                    }
                }
                _ => return Err(twice(&name)),
            }
            sleep(LOOK * 4 * tries);
        }
    }

    /// Where the backend itself gets the artifact `id` from, if the run was accepted with that.
    fn origin(&self, id: &Id) -> Result<Option<&String>> {
        let origin = self.origins.get(id);
        Ok(if origin.is_some() && self.site()?.hub { origin } else { None })
    }

    /// Whether the files of the artifact `id` are not here, as they need not be: they came from the Hub, and the backend gets
    /// them from there.
    fn away(&self, id: &Id) -> Result<bool> {
        let away = self.home.here("artifacts", id).is_none() && self.home.origin("artifacts", id).is_some();
        Ok(away && self.site()?.hub)
    }

    /// Has a file for each artifact whose copy here the run has used, which tells the first one from any other.
    fn copies(&self) -> PathBuf {
        self.home.root.join("runs").join(format!("{}-copies", self.run))
    }

    /// Where the files of the artifact `id` are here, for the run to use. Those that are only at the Hub are brought from where
    /// the run was accepted with them.
    fn path(&self, id: &Id) -> Result<PathBuf> {
        let path = match self.origins.get(id).filter(|_| self.home.here("artifacts", id).is_none()) {
            Some(origin) => hub::bring(self.home, "artifacts", id, origin),
            None => self.home.path("artifacts", id),
        }?;
        let first = self.copies().join(id);
        if !first.exists() {
            make_dir(&self.copies())?;
            fs::write(&first, copy(&path)).map_err(|e| io_error(first.display(), e))?;
        }
        Ok(path)
    }

    /// Why what the run used as the artifact `id` may have been something else, if it used a copy here: that changed, or another
    /// has taken its place, which says nothing about the first.
    pub fn changed(&self, id: &str) -> Option<StackError> {
        let first = fs::read_to_string(self.copies().join(id)).ok()?;
        let now = self.home.verify("artifacts", id).map(|_| copy(&self.home.root.join("artifacts").join(id)));
        let other = || StackError::new("artifact_changed", format!("the files of {id} were replaced during the run"));
        now.map_or_else(Some, |now| (now != first).then(other))
    }

    /// See that the backend can mount the artifact `id`. One from the Hub it gets by a launch of its own, if it has it not
    /// yet. If that fails or the backend loses it again, only files that are here can go there: no run pays for it twice.
    fn bring(&self, id: &Id) -> Result<()> {
        let origin = self.origin(id)?;
        if (origin.is_some() || self.away(id)?) && self.patient(|| self.backend.holds(id))? {
            return Ok(());
        }
        let Some(origin) = origin else { return self.path(id).map(drop) };
        let (role, files) = (format!("hub-{}", &id[..8]), self.home.files("artifacts", id)?);
        let (launch, place) = hub::launch(self.home, id, origin, &self.place.backend)?;
        let lost = |e| StackError::new("files_lost", format!("the backend does not have what came from the Hub: {e}"));
        let kept = match self.launch(&role, &launch, &place, true) {
            Ok((_, handle, _)) => match self.gone(&handle)?.exit {
                Some(0) => self.patient(|| self.backend.keep(&handle, id, &files)).map_err(lost),
                _ => Err(self.failure(&handle, "the files did not come from the Hub")),
            },
            Err(e) if e.code == "started_twice" => return Err(e),
            refused => refused.map(drop),
        };
        self.stop_all(Some(&role))?;
        self.go_on()?;
        kept.or_else(|e| self.home.here("artifacts", id).map_or(Err(e), |_| self.path(id).map(drop)))
    }

    /// What is seen of a launch once it has ended.
    fn gone(&self, handle: &str) -> Result<Seen> {
        self.wait(|| {
            let seen = self.observe(handle)?;
            Ok(matches!(seen.phase, Phase::Ended | Phase::Lost).then_some(seen))
        })
    }

    /// What a backend said, or `None` after a moment if it failed to say anything.
    fn answered<T>(&self, said: Result<T>) -> Option<T> {
        said.map_err(|e| {
            eprintln!("{}: {e}", self.run);
            sleep(Duration::from_secs(1));
        })
        .ok()
    }

    /// Ask a backend until it answers. What it started goes on when its program or the way to it fails for a while.
    fn patient<T>(&self, mut ask: impl FnMut() -> Result<T>) -> Result<T> {
        let since = Instant::now();
        self.wait(|| match ask() {
            Err(e) if e.code == "adapter_failed" && since.elapsed() < PATIENCE => Ok(self.answered(Err(e))),
            said => said.map(Some),
        })
    }

    fn observe(&self, handle: &str) -> Result<Seen> {
        self.patient(|| self.backend.observe(handle))
    }

    /// How many programs the backend has started for a launch.
    fn programs(&self, launch: &str) -> Result<usize> {
        let key = self.key(launch)?;
        Ok(self.patient(|| self.backend.find(&key))?.len())
    }

    /// End a launch for certain and write down what it cost, however long that takes, unless the project is deleted.
    /// Returns how many programs the backend had started for it, and why the last one ended.
    fn down(&self, launch: &str) -> Result<(usize, String)> {
        self.pay(launch, None)
    }

    /// The same, and with the cost write down what follows from the end, so that no driver finds the one without the other.
    /// One that the backend may have forgotten counts with the most that it could cost.
    fn pay(&self, launch: &str, note: Option<Value>) -> Result<(usize, String)> {
        let end = || {
            self.backend.find(&self.key(launch)?)?.iter().try_fold(
                ("never started".to_string(), 0, 0),
                |(_, usd, n), handle| {
                    self.backend.stop(handle)?;
                    let seen = self.backend.observe(handle)?;
                    if !matches!(seen.phase, Phase::Ended | Phase::Lost) {
                        let phase = format!("{:?}", seen.phase).to_lowercase();
                        return Err(StackError::new("still_running", format!("{handle} was stopped and is {phase}")));
                    }
                    let code = seen.exit.map(|code| format!("exit {code}"));
                    let usd = u64::saturating_add(usd, seen.usd_micro);
                    Ok((self.reason(launch, &seen)?.or(code).unwrap_or_else(|| "stopped".into()), usd, n + 1))
                },
            )
        };
        let (reason, usd_micro, programs) = loop {
            if let Some(ended) = self.answered(end()) {
                break ended;
            }
            if let Some(e) = fs::metadata(&self.home.root).err().filter(|e| e.kind() == ErrorKind::NotFound) {
                return Err(io_error("the project", e));
            }
        };
        let work = self.home.work().read()?;
        let forgotten = work.run(&self.run)?.launches.get(launch).filter(|l| programs == 0 && forgettable(l));
        let (reason, usd_micro) = forgotten.map_or((reason, usd_micro), |l| (FORGOTTEN.into(), l.usd_micro));
        let ended =
            Event::LaunchEnded { run: self.run.clone(), launch: launch.into(), reason: reason.clone(), usd_micro };
        let note = note.map(|note| Event::Noted { run: self.run.clone(), note });
        self.home.work().update("driver", |_| Ok(([ended].into_iter().chain(note).collect(), ())))?;
        Ok((programs, reason))
    }

    /// End every launch of the run that may still be running, or those in one role.
    pub fn stop_all(&self, role: Option<&str>) -> Result<()> {
        let launches = self.home.work().read()?.run(&self.run)?.launches.clone();
        let theirs = |name: &str| role.is_none_or(|role| plays(name, role));
        let open = launches.iter().filter(|(name, launch)| launch.ended.is_none() && theirs(name));
        open.map(|(name, _)| self.down(name)).try_for_each(|ended| ended.map(drop))
    }

    /// What the backend can do.
    pub fn site(&self) -> Result<Site> {
        self.patient(|| self.backend.describe())
    }

    /// What went wrong with a launch, with the last it said.
    fn failure(&self, handle: &str, what: &str) -> StackError {
        let seen = self.backend.observe(handle);
        let why = match &seen {
            Ok(Seen { exit: Some(code), .. }) => format!("exit code {code}"),
            Ok(Seen { reason: Some(reason), .. }) => reason.clone(),
            Ok(seen) => format!("{:?}", seen.phase).to_lowercase(),
            Err(e) => e.to_string(),
        };
        let said = self.backend.logs(handle, 2000).unwrap_or_default();
        StackError::new("program_ended", format!("{what}: {why}\n{}", said.trim()))
    }

    /// The files of the checkpoint that `STACK_RESUME` names: that of a mount, or a directory in one.
    fn begun(&self, role: &Role) -> Option<Vec<Entry>> {
        let (mount, inner) = role.env.get(RESUME)?.strip_prefix("{mount:")?.split_once('}')?;
        let mut from = PathBuf::new();
        Path::new(inner).components().for_each(|part| match part {
            Component::Normal(name) => from.push(name),
            Component::ParentDir => _ = from.pop(),
            _ => {}
        });
        let files = self.home.files("artifacts", role.mounts.get(mount)?).ok()?.into_iter();
        let below = |file: Entry| {
            let path = Path::new(&file.path).strip_prefix(&from).ok()?.to_str()?.into();
            Some(Entry { path, ..file })
        };
        Some(files.filter_map(below).collect())
    }

    /// How long the next start of a job may take: `left` seconds, or less if the run does not hold the price of that. 0 if this
    /// is too short to be of use, which is less than a minute and less than a tenth of `max_seconds`.
    fn next_limit(&self, launch: &Launch, left: u64) -> Result<u64> {
        let unspent = self.home.work().read()?.run(&self.run)?.unspent();
        let quote = |max_seconds| {
            let place = Place { max_seconds, ..self.place.clone() };
            self.patient(|| self.backend.quote(launch, &place)).map(u128::from)
        };
        let (least, most) = (self.place.max_seconds.div_ceil(10).min(60), left.min(self.place.max_seconds));
        if most < least {
            return Ok(0);
        }
        let mut over = (most, quote(most)?);
        if over.1 <= unspent {
            return Ok(most);
        }
        let mut fits = (least, quote(least)?);
        if fits.1 > unspent {
            return Ok(0);
        }
        for n in 0..PROBES {
            let between = over.0 - fits.0;
            if between < 2 {
                break;
            }
            let in_line = u128::from(between) * (unspent - fits.1) / (over.1 - fits.1);
            let more = if n % 2 == 0 { in_line as u64 } else { between / 2 };
            let seconds = fits.0 + more.clamp(1, between - 1);
            let usd = quote(seconds)?;
            *(if usd <= unspent { &mut fits } else { &mut over }) = (seconds, usd);
        }
        Ok(fits.0)
    }

    /// Run a job until its program ends by itself. One that is ended from outside is started again if it may be and left a new
    /// checkpoint. That is noted together with the cost of the last start, and how long the next one may take before that is
    /// sent, so that another driver does the same. The checkpoint of the last start that it may have is only named in the error,
    /// and another driver finds it again. What the program made is copied to `made`.
    fn job(&self, job: &Job, made: &Path) -> Result<End> {
        loop {
            let mut note = self.home.work().read()?.run(&self.run)?.note.clone().unwrap_or_default();
            let (step, starts) = (note["step"].as_u64(), note["starts"].as_u64().unwrap_or(1));
            let left = job.max_seconds_in_all.map(|all| note["seconds_left"].as_u64().unwrap_or(all));
            let launch = Launch::of(job, &self.place, note["checkpoint"].as_str());
            if let Some(left) = left.filter(|_| step.is_some() && note["max_seconds"].is_null()) {
                note["max_seconds"] = self.next_limit(&launch, left)?.into();
                self.note(note.clone())?;
            }
            let first = left.unwrap_or(u64::MAX).min(self.place.max_seconds);
            let place = Place { max_seconds: note["max_seconds"].as_u64().unwrap_or(first), ..self.place.clone() };
            if let (Some(all), Some(left), 0) = (job.max_seconds_in_all, left, place.max_seconds) {
                let why =
                    format!("{left} of the {all} seconds for all starts are left, and no useful start fits into that");
                let hint =
                    format!("another job can go on from the checkpoint of its last step, {}", note["checkpoint"]);
                return Err(StackError::new("time_limit", why + " and into the money that the run holds").hint(hint));
            }
            let role = step.map_or("main".into(), |step| format!("main-from-{step}"));
            let (name, handle, _) = self.launch(&role, &launch, &place, true)?;
            let seen = self.gone(&handle)?;
            if seen.exit.map_or(job.starts < 2, |code| code != 0) {
                return Err(self.failure(&handle, "the job failed"));
            }
            let fetched = self.patient(|| {
                _ = fs::remove_dir_all(made);
                self.backend.fetch(&handle, &made.to_string_lossy())
            });
            if seen.exit.is_some() {
                fetched?;
                let some = fs::read_dir(made).map_err(|e| io_error(made.display(), e))?.next().is_some();
                let output = some.then(|| self.home.put("artifacts", made)).transpose()?;
                if let Some(id) = &output {
                    let kept = self.backend.keep(&handle, id, &self.home.files("artifacts", id)?);
                    kept.unwrap_or_else(|e| eprintln!("{}: the next launch may bring {id} again: {e}", self.run));
                }
                return Ok(End { output, ..ended(None) });
            }
            self.go_on()?;
            if let Err(e) = fetched {
                return Err(
                    self.failure(&handle, &format!("the job failed, and what it left could not be copied ({e})"))
                );
            }
            let begun = self.begun(&launch.roles[0]);
            let new = checkpoint(&made.join("ckpt"), step);
            let Some((step, whole)) = new.filter(|(_, path)| tree(path).ok() != begun) else {
                return Err(self.failure(&handle, "the job failed and left no new checkpoint"));
            };
            let checkpoint = self.home.put("artifacts", &whole)?;
            _ = fs::remove_dir_all(made);
            if starts >= job.starts.into() {
                let hint = format!("another job can go on from the checkpoint of step {step}, {checkpoint}");
                return Err(self.failure(&handle, "the job failed").hint(hint));
            }
            let mut note = json!({ "checkpoint": checkpoint, "step": step, "starts": starts + 1 });
            if let Some(left) = left {
                note["seconds_left"] = left.saturating_sub(seen.seconds.unwrap_or(place.max_seconds)).into();
            }
            self.pay(&name, Some(note))?;
        }
    }

    /// What the engine at `reach` says that it is. The network may fail once, so one that does not say it is asked again,
    /// for a minute at most and only while its program runs.
    fn identity(&self, adapter: &Program, handle: &str, reach: &Value) -> Result<Identity> {
        let since = Instant::now();
        self.wait(|| match adapter.ask("identity", reach.clone()) {
            Err(e)
                if e.code == "adapter_failed"
                    && since.elapsed() < Duration::from_secs(60)
                    && self.observe(handle)?.phase == Phase::Running =>
            {
                Ok(None)
            }
            said => said.map(Some),
        })
    }

    /// Start the engine of `recipe`, or take over the one that an earlier driver left in this role.
    pub fn start(&self, role: &str, recipe: &Recipe) -> Result<Started> {
        for (name, launch) in &self.home.work().read()?.run(&self.run)?.launches {
            self.idled(name, launch.ended.as_deref())?;
        }
        is_name(&recipe.engine.adapter).then(|| self.path(&recipe.engine.adapter)).transpose()?;
        let id = digest(recipe)?;
        let known = self.plans.borrow().get(&id).cloned();
        let new = || plan(self.home, &self.site()?, &self.place, recipe);
        let plan = known.map_or_else(new, Ok)?;
        self.plans.borrow_mut().insert(id, plan.clone());
        loop {
            let (launch, handle, fresh) = self.launch(role, &plan.launch, &self.place, false)?;
            if fresh || !matches!(self.observe(&handle)?.phase, Phase::Ended | Phase::Lost) {
                return Ok(Started { launch, handle, plan });
            }
            let (_, reason) = self.down(&launch)?;
            self.idled(&launch, Some(&reason))?;
        }
    }

    /// Wait until an engine answers.
    pub fn up(&self, started: Started, recipe: &Recipe) -> Result<Up> {
        let adapter = engine(self.home, recipe)?;
        let Started { launch, handle, plan } = started;
        let answers = || {
            let seen = self.observe(&handle)?;
            let url = seen.urls.get("http").cloned();
            match (seen.phase, url) {
                (Phase::Ended | Phase::Lost, _) => {
                    self.idled(&launch, self.reason(&launch, &seen)?.as_deref())?;
                    Err(self.failure(&handle, "the engine did not start"))
                }
                (Phase::Running, Some(url)) if listens(&url) => {
                    let reach = json!({ "url": url, "request": plan.request });
                    Ok(adapter.ask::<bool>("probe", reach.clone())?.then_some((seen, url, reach)))
                }
                _ => Ok(None),
            }
        };
        let (seen, url, reach) = self.wait(answers)?;
        let identity = self.identity(&adapter, &handle, &reach)?;
        canon(&identity.record)?;
        if !identity.record.get("engine.build").is_some_and(Value::is_string) {
            return Err(StackError::new("adapter_failed", "the engine does not say which engine.build it is"));
        }
        let (system, sampling, request) = (recipe.system.clone(), recipe.sampling.clone(), plan.request.clone());
        let target = Target { url, request, system, sampling };
        Ok(Up { launch, handle, target, reach, seen, adapter, plan, identity })
    }

    /// In what an engine is not what was asked for.
    fn unlike(&self, up: &Up, seen: &Seen) -> Vec<String> {
        let said = |path: &str| up.identity.record.get(path).unwrap_or(&Value::Null);
        let other = up.plan.expect.iter().filter(|(path, wanted)| said(path) != *wanted);
        let mut unlike: Vec<String> =
            other.map(|(path, wanted)| format!("{path} is {}, not {wanted}", said(path))).collect();
        if let Some(device) = self.place.device.as_ref().filter(|device| seen.device.as_ref() != Some(device)) {
            unlike
                .push(format!("it ran on {}, not on {device}", seen.device.as_deref().unwrap_or("an unknown device")));
        }
        unlike
    }

    /// Ask `items` of an engine that is up, end it unless it `stays`, and say what it was seen to be since it was up.
    pub fn ask(
        &self,
        up: &Up,
        recipe: &Recipe,
        items: &[Item],
        load: &Load,
        stays: bool,
    ) -> Result<(Vec<Answer>, Observed)> {
        let answers = load::run(&up.target, items, load, || self.go_on())?;
        let after = self.identity(&up.adapter, &up.handle, &up.reach);
        let seen = self.observe(&up.handle)?;
        let mut doubts = Vec::new();
        let (programs, end) = if stays { (self.programs(&up.launch)?, String::new()) } else { self.down(&up.launch)? };
        if programs > 1 {
            doubts.push("the backend started it more than once".into());
        }
        self.go_on()?;
        doubts.extend(self.unlike(up, &seen));
        if up.identity.mutable {
            doubts.push("a request can change what the engine runs".into());
        }
        let other = up.seen.generation.as_ref().zip(seen.generation.as_ref()).is_some_and(|(up, now)| up != now);
        let lasted = after.is_ok() && !other;
        let timed_out = end == "time_limit" && (after.is_err() || seen.phase != Phase::Running);
        match after {
            Err(e) => doubts.push(format!("the engine did not last: {e}")),
            Ok(after) if after != up.identity => doubts.push("the engine changed while it answered".into()),
            Ok(_) => {}
        }
        if seen.generation.is_none() || seen.generation != up.seen.generation {
            doubts.push("the engine's program ended or may have been started again".into());
        }
        let mut record = recipe.record();
        record.extend(up.identity.record.clone());
        record.insert("place.backend".into(), self.place.backend.clone().into());
        record.insert("place.device".into(), seen.device.into());
        record.insert("load.concurrency".into(), load.concurrency.into());
        Ok((answers, Observed { record, doubts, timed_out, lasted }))
    }

    /// An error if `launch` ended because nobody asked it, as its place allows. It is `idle` if the run had noted that this
    /// engine was ready and what was asked for.
    fn idled(&self, launch: &str, reason: Option<&str>) -> Result<()> {
        if self.place.patience().is_none() || ![Some("idle"), Some(UNCHECKED)].contains(&reason) {
            return Ok(());
        }
        if reason == Some(UNCHECKED) {
            return Err(StackError::new("program_ended", format!("the engine ended: {UNCHECKED}")));
        }
        let work = self.home.work().read()?;
        Err(match &work.run(&self.run)?.note {
            Some(note) if note["of"]["launch"] == launch => StackError::new("idle", "nobody asked the engine"),
            _ => StackError::new("program_ended", "idle_seconds or yield_seconds was over before the engine was ready"),
        })
    }

    /// Why `launch` ended. If the backend says which program it saw, `idle` is only said of the one that was checked.
    fn reason(&self, launch: &str, seen: &Seen) -> Result<Option<String>> {
        let work = self.home.work().read()?;
        let of = work.run(&self.run)?.note.as_ref().map(|note| &note["of"]).filter(|of| of["launch"] == launch);
        let checked = of.and_then(|of| of["generation"].as_str()).zip(seen.generation.as_deref());
        let other = checked.is_some_and(|(checked, ended)| checked != ended);
        Ok(seen.reason.clone().map(|why| if other && why == "idle" { UNCHECKED.into() } else { why }))
    }

    /// Serve until the engine ends. One that nobody asked is not started again, whichever driver sees that first.
    fn serve(&self, recipe: &Recipe) -> Result<End> {
        self.serving(recipe).or_else(|e| if e.code == "idle" { Ok(ended(Some("idle".into()))) } else { Err(e) })
    }

    fn serving(&self, recipe: &Recipe) -> Result<End> {
        let up = self.up(self.start("main", recipe)?, recipe)?;
        let unlike = self.unlike(&up, &up.seen);
        if !unlike.is_empty() {
            return Err(StackError::new(
                "unverified",
                format!("the engine is not what was asked for: {}", unlike.join(", ")),
            ));
        }
        let send = json!({ "system": recipe.system, "request": up.target.settings() });
        let (url, record) = (&up.target.url, &up.identity.record);
        let of = json!({ "launch": up.launch, "generation": up.seen.generation });
        let now = self.observe(&up.handle)?;
        let ends = now.reason.is_some() || matches!(now.phase, Phase::Ended | Phase::Lost);
        if !ends && (now.phase, &now.generation) != (Phase::Running, &up.seen.generation) {
            return Err(StackError::new("unverified", "the engine was started again while it was checked"));
        }
        if !ends {
            self.note(json!({ "of": of, "url": url, "send": send, "record": record }))?;
        }
        let seen = self.gone(&up.handle)?;
        self.idled(&up.launch, self.reason(&up.launch, &seen)?.as_deref())?;
        match seen.reason.as_deref() {
            Some("time_limit") => Ok(ended(seen.reason)),
            _ => Err(self.failure(&up.handle, "the engine ended")),
        }
    }

    fn measure(&self, measure: &Measure) -> Result<End> {
        let items = read_items(&self.path(&measure.items)?)?;
        let up = self.up(self.start("main", &measure.recipe)?, &measure.recipe)?;
        let of = self.unlike(&up, &up.seen).is_empty();
        let of = of.then(|| json!({ "launch": up.launch, "generation": up.seen.generation }));
        self.note(json!({ "of": of, "asking": items.len() }))?;
        let (mut answers, observed) = self.ask(&up, &measure.recipe, &items, &measure.load, false)?;
        let scorer = measure.scorer.program().map(|id| self.path(id)).transpose()?;
        mark(&measure.scorer, scorer.as_deref(), &items, &mut answers)?;
        self.go_on()?;
        let path = self.home.root.join("runs").join(format!("{}-answers.jsonl", self.run));
        let line = |(item, answer): (&Item, &Answer)| {
            let mut line =
                json!({ "input": item.input, "reference": item.reference, "answer": answer.text, "row": answer.row });
            answer.fault.iter().for_each(|fault| line["fault"] = fault.clone().into());
            line.to_string() + "\n"
        };
        write(&path, items.iter().zip(&answers).map(line).collect::<String>().as_bytes())?;
        let mut faults = answers.iter().filter_map(|answer| answer.fault.as_deref());
        let faults = faults.next().map(|first| json!({ "first": first, "count": 1 + faults.count() }));
        let told: Option<Vec<_>> = answers.iter().filter(|answer| answer.row.intact).map(|a| a.cached).collect();
        let (asked, kept) = told.iter().flatten().fold((0, 0), |sum, one| (sum.0 + one.0, sum.1 + one.1));
        let rows: Vec<Row> = answers.into_iter().map(|answer| answer.row).collect();
        let mut result =
            json!({ "items": rows.len(), "answers": path, "record": observed.record, "doubts": observed.doubts });
        faults.into_iter().for_each(|faults| result["faults"] = faults);
        for metric in Metric::ALL {
            result[json!(metric).as_str().unwrap()] = json!(Metric::told(metric.of(&rows)));
        }
        result["good_ppm"] = (Metric::Good.of(&rows) * PPM / rows.len().max(1) as u64).into();
        if asked > 0 {
            result["cached_ppm"] = (kept * PPM / asked).into();
        }
        let died = (!observed.lasted).then(|| self.failure(&up.handle, "the engine did not last").to_string());
        let outcome = if died.is_some() { Outcome::Failed } else { Outcome::Succeeded };
        Ok(End { outcome, result: Some(result), ..ended(died) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Starts nothing, and gives these answers to `observe`, one after the other.
    struct Says(RefCell<Vec<Value>>);

    impl Backend for Says {
        fn call(&self, op: &str, _: Value) -> Result<Value> {
            Ok(match op {
                "quote" => json!(5),
                "describe" => json!({
                    "devices": [], "max_gpus": 1, "max_seconds": 9, "images": false, "containment": "none", "enforces": [],
                }),
                "submit" => json!("one"),
                "find" => json!(["one", "two"]),
                "observe" => self.0.borrow_mut().remove(0),
                _ => Value::Null,
            })
        }
    }

    /// Asks 100 for each start and 1 for each second, or each ten seconds begun.
    struct Priced(u64);

    impl Backend for Priced {
        fn call(&self, op: &str, input: Value) -> Result<Value> {
            assert_eq!(op, "quote");
            Ok(json!(100 + input["place"]["max_seconds"].as_u64().unwrap().div_ceil(self.0) * self.0))
        }
    }

    /// The driver of a run that may cost `most` until `expires_unix`, and what it starts.
    fn drive(home: &Home, most: u64, expires_unix: u64, says: Vec<Value>) -> (Drive<'_>, Launch) {
        let job = json!({ "argv": ["true"] });
        let place = json!({ "backend": "local", "max_seconds": 5 });
        let experiment = json!({ "hypothesis": "h", "place": place, "job": job });
        let experiment: Experiment = serde_json::from_value(experiment).unwrap();
        let launch = Launch::of(experiment.job.as_ref().unwrap(), &experiment.place, None);
        let granted = Event::GrantSet { usd_micro: most, for_exams_usd_micro: 0, expires_unix };
        home.work().update("owner", |_| Ok((vec![granted], ()))).unwrap();
        let run = home
            .work()
            .update("agent", |work| work.accept(None, experiment, BTreeMap::new(), BTreeMap::new(), most, 0))
            .unwrap();
        let run = home.work().read().unwrap().run(&run).unwrap().clone();
        let backend = Box::new(Says(RefCell::new(says)));
        (Drive { backend, ..Drive::new(home, &run).unwrap() }, launch)
    }

    #[test]
    fn what_a_launch_cost_is_written_down_once_all_of_it_has_ended() {
        let seen = |phase: &str, usd: u64| json!({ "phase": phase, "usd_micro": usd });
        let late = vec![seen("ended", 3), seen("running", 2), seen("ended", 3), seen("lost", 4)];
        for (says, cost) in [(late, 7), (vec![seen("ended", u64::MAX), seen("ended", 1)], u64::MAX)] {
            let dir = tempfile::tempdir().unwrap();
            let home = Home::init(dir.path()).unwrap();
            let (drive, launch) = drive(&home, 5, u64::MAX, says);
            let (name, ..) = drive.launch("main", &launch, &drive.place, false).unwrap();
            assert_eq!(drive.down(&name).unwrap().0, 2);
            assert_eq!(home.work().read().unwrap().runs[0].launches[&name].usd_micro, cost);
        }
    }

    /// Loses the reply to `submit`, and is asked for days before it says that it knows nothing.
    struct Forgets(PathBuf);

    impl Backend for Forgets {
        fn call(&self, op: &str, _: Value) -> Result<Value> {
            match op {
                "quote" => Ok(json!(5)),
                "find" => {
                    let history = fs::read_to_string(&self.0).unwrap();
                    let earlier = |line: &str| {
                        let mut line: Value = serde_json::from_str(line).unwrap();
                        line["at"] = (line["at"].as_u64().unwrap() - 2 * KEPT_MS).into();
                        line.to_string() + "\n"
                    };
                    fs::write(&self.0, history.lines().map(earlier).collect::<String>()).unwrap();
                    Ok(json!([]))
                }
                _ => Err(StackError::new("adapter_failed", "no reply")),
            }
        }
    }

    #[test]
    fn a_start_whose_reply_was_lost_counts_if_nobody_could_ask_for_days() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::init(dir.path()).unwrap();
        let (mut drive, launch) = drive(&home, 5, u64::MAX, vec![]);
        drive.backend = Box::new(Forgets(home.root.join("work.jsonl")));
        assert_eq!(drive.launch("main", &launch, &drive.place, true).unwrap_err().code, "forgotten");
        drive.stop_all(None).unwrap();
        let launches = home.work().read().unwrap().runs[0].launches.clone();
        assert_eq!((launches.len(), launches["main-1"].usd_micro), (1, 5));
    }

    /// Whatever a start costs beside its seconds, the next one is as long as what is left pays for, or there is none.
    #[test]
    fn a_start_that_does_not_fit_into_what_the_run_holds_gets_shorter() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::init(dir.path()).unwrap();
        let (mut drive, launch) = drive(&home, 700, u64::MAX, vec![]);
        let (run, name) = (drive.run.clone(), "main-1".to_string());
        let mut next_of = |max_seconds, step, spent, left| {
            (drive.place.max_seconds, drive.backend) = (max_seconds, Box::new(Priced(step)));
            let (run, launch_name) = (run.clone(), name.clone());
            let armed = Event::LaunchArmed { run, launch: launch_name, order: "o".into(), usd_micro: spent };
            drive.write(armed).unwrap();
            drive.next_limit(&launch, left).unwrap()
        };
        assert_eq!((next_of(21, 1, 0, 2), next_of(21, 1, 0, 3)), (0, 3), "a tenth, rounded up");
        let mut next = |step, spent, left| next_of(600, step, spent, left);
        assert_eq!((next(1, 0, 900), next(1, 0, 600), next(1, 0, 70)), (600, 600, 70));
        assert_eq!((next(1, 300, 400), next(1, 300, 250)), (300, 250), "the second start costs 100 beside its time");
        assert_eq!((next(1, 540, 160), next(1, 541, 160), next(1, 900, 600)), (60, 0, 0));
        assert_eq!((next(1, 0, 60), next(1, 0, 59), next(1, 0, 0)), (60, 0, 0));
        assert_eq!((next(10, 305, 400), next(60, 61, 540)), (290, 480), "a price for each ten seconds, or each minute");
    }

    #[test]
    fn an_engine_that_nobody_asked_is_not_started_again_if_its_place_let_it_end() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::init(dir.path()).unwrap();
        let (mut drive, _) = drive(&home, 5, u64::MAX, vec![]);
        let (run, launch) = (drive.run.clone(), "main-1".to_string());
        drive
            .write(Event::LaunchArmed { run: run.clone(), launch: launch.clone(), order: "o".into(), usd_micro: 0 })
            .unwrap();
        drive.write(Event::LaunchEnded { run, launch, reason: "idle".into(), usd_micro: 0 }).unwrap();
        let recipe = json!({ "weights": "none", "engine": { "adapter": "mlx" } });
        let recipe: Recipe = serde_json::from_value(recipe).unwrap();
        assert!(drive.serve(&recipe).is_err(), "it starts another, for which there are no weights");
        drive.place.idle_seconds = Some(1);
        let early = |ended: Result<End>| {
            let e = ended.unwrap_err();
            assert!(e.code == "program_ended" && e.message.contains("before the engine was ready"), "{e}");
        };
        early(drive.serve(&recipe));
        drive.backend =
            Box::new(Says(RefCell::new(vec![json!({ "phase": "ended", "reason": "idle", "usd_micro": 0 })])));
        let plan = json!({ "launch": { "grace_s": 1, "roles": [] }, "request": {}, "expect": {} });
        let plan = serde_json::from_value(plan).unwrap();
        early(drive.up(Started { launch: "main-1".into(), handle: "one".into(), plan }, &recipe).map(|_| ended(None)));
        drive.note(json!({ "of": { "launch": "main-1" } })).unwrap();
        assert_eq!(drive.serve(&recipe).unwrap(), ended(Some("idle".into())));
        drive.note(json!({ "of": { "launch": "main-1", "generation": "1" } })).unwrap();
        for (generation, why) in [(json!("1"), "idle"), (Value::Null, "idle"), (json!("2"), UNCHECKED)] {
            let seen = json!({ "phase": "ended", "reason": "idle", "generation": generation, "usd_micro": 0 });
            drive.backend = Box::new(Says(RefCell::new(vec![seen.clone(), seen])));
            assert_eq!(drive.down("main-1").unwrap().1, why);
            assert_eq!(drive.serve(&recipe).is_ok(), why == "idle", "the next driver has only the reason");
        }
    }

    #[test]
    fn a_grant_that_ends_while_the_driver_waits_for_the_history_pays_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::init(dir.path()).unwrap();
        let ends = now_ms() / 1000 + 1;
        let (drive, launch) = drive(&home, 5, ends, vec![]);
        let reader = File::open(home.root.join("work.jsonl")).unwrap();
        reader.lock_shared().unwrap();
        let read = thread::spawn(move || {
            while now_ms() / 1000 < ends {
                sleep(LOOK);
            }
            drop(reader);
        });
        assert_eq!(drive.launch("main", &launch, &drive.place, false).unwrap_err().code, "grant_spent");
        read.join().unwrap();
    }
}
