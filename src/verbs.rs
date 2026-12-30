//! What agents and owners can do. The command line and the MCP server both call these.

use crate::adapter::Launch;
use crate::drive::{backend, plan, quit, revive};
use crate::error::{io_error, Result, StackError};
use crate::exam::{self, STORE, TRUST};
use crate::hash::{digest, is_name};
use crate::home::{copy, make_dir, write, Home};
use crate::hub;
use crate::items::{program, read_items};
use crate::judge::{Judge, Version};
use crate::ledger::now_ms;
use crate::spec::{self, Exam, Experiment, Id, Names, Place, Policy, Recipe, Record, Submit, BUILT_IN};
use crate::work::{Named, Run, Work};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, fs};

/// Who asks, for the record.
fn me() -> String {
    env::var("STACK_AGENT").unwrap_or_else(|_| "agent".into())
}

fn here() -> Result<PathBuf> {
    env::current_dir().map_err(|e| io_error("the current directory", e))
}

/// Something written in JSON: the path of a file, over MCP also the JSON itself, or as `-` on the command
/// line the standard input.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Written {
    Path(String),
    Json(Value),
    #[serde(skip)]
    Stdin,
}

impl From<&str> for Written {
    fn from(path: &str) -> Self {
        match path {
            "-" => Self::Stdin,
            path => Self::Path(path.into()),
        }
    }
}

impl Written {
    /// The text, and the directory that its paths start from.
    pub fn text(&self) -> Result<(String, PathBuf)> {
        match self {
            Self::Json(value) => Ok((value.to_string(), here()?)),
            Self::Stdin => {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text).map_err(|e| io_error("the standard input", e))?;
                Ok((text, here()?))
            }
            Self::Path(path) => {
                let text = fs::read_to_string(path).map_err(|e| io_error(path, e))?;
                Ok((text, here()?.join(path).parent().unwrap_or(Path::new("/")).into()))
            }
        }
    }

    fn experiment(&self, home: &Home) -> Result<(Experiment, Named)> {
        let (text, dir) = self.text()?;
        let mut experiment: Experiment = spec::read(&text)?;
        experiment.check()?;
        let named = home.resolve("artifacts", &dir, &mut experiment)?;
        Ok((experiment, named))
    }
}

/// The experiment that asks for the exam of `line` for what a run measured or a file describes.
pub fn submission(home: &Home, line: &str, what: &Written, hypothesis: Option<String>) -> Result<(Experiment, Named)> {
    let state = home.judge().read()?;
    let place = state.policies[&state.line(line)?.policy].place.clone();
    let run = match what {
        Written::Path(name) => home.work().read()?.runs.into_iter().find(|run| run.run == *name),
        Written::Json(_) | Written::Stdin => None,
    };
    let mut named = Named::new();
    let (recipe, parent, said) = match run {
        Some(run) => {
            let none = || StackError::new("no_recipe", format!("{} is a job and has no recipe", run.run));
            let recipe = run.experiment.recipe().ok_or_else(none)?.clone();
            (recipe, Some(run.run), Some(run.experiment.hypothesis))
        }
        None => {
            let (text, dir) = what.text()?;
            let mut recipe: Recipe = spec::read(&text)?;
            named = home.resolve("artifacts", &dir, &mut recipe)?;
            (recipe, None, None)
        }
    };
    let hypothesis = hypothesis.or(said).unwrap_or_else(|| format!("better than the best version of {line}"));
    let submit = Some(Submit { line: line.into(), recipe, audit: None });
    Ok((Experiment { hypothesis, parent, place, job: None, serve: None, measure: None, submit }, named))
}

/// What `experiment` would start, and the most it can cost. An exam starts both versions for each round, and one of them once
/// more if the backend does not run them together. A job with one limit for all its starts counts as if each but the last took
/// `max_seconds`. With the money for one start to spare it can lose one and go on. What brings
/// files from the Hub to the backend is counted once, also if the backend has them. Returns also the origins of all it needs.
fn foresee(home: &Home, experiment: &Experiment) -> Result<(Value, u64, BTreeMap<Id, String>)> {
    let place = &experiment.place;
    if let Some(parent) = &experiment.parent {
        home.work().read()?.run(parent)?;
    }
    let backend = backend(home, &place.backend)?;
    let site = (*backend).describe()?;
    if place.patience().is_some() && !site.idle {
        let why = format!("{} cannot tell whether anybody asks an engine", place.backend);
        return Err(StackError::new("experiment_invalid", why)
            .hint("leave out place.idle_seconds and place.yield_seconds: place.max_seconds and stack stop end it"));
    }
    let quote = |launch: &Launch| (*backend).quote(launch, place);
    let brief = |mut launch: Launch| {
        for text in launch.roles.iter_mut().flat_map(|role| role.env.values_mut()).filter(|text| text.len() > 200) {
            *text = format!("{} bytes", text.len());
        }
        launch
    };
    let engine = |recipe: &Recipe| {
        let plan = plan(home, &site, place, recipe)?;
        let usd = quote(&plan.launch)?;
        Ok::<_, StackError>((brief(plan.launch), plan.expect, usd))
    };
    let told = |(launch, expect, usd): (Launch, Record, u64)| {
        (json!({ "launch": launch, "expect": expect }), usd, vec![launch])
    };
    let (mut starts, mut usd, launches) = match experiment {
        Experiment { job: Some(job), .. } => {
            let launch = Launch::of(job, place, None);
            let (whole, rest) = job
                .max_seconds_in_all
                .map_or((job.starts.into(), 0), |all| (all / place.max_seconds, all % place.max_seconds));
            let mut usd = if whole > 0 { quote(&launch)?.saturating_mul(whole) } else { 0 };
            if rest > 0 {
                let place = Place { max_seconds: rest, ..place.clone() };
                usd = usd.saturating_add((*backend).quote(&launch, &place)?);
            }
            Ok((json!({ "launch": brief(launch.clone()) }), usd, vec![launch]))
        }
        Experiment { serve: Some(recipe), .. } => engine(recipe).map(told),
        Experiment { measure: Some(measure), .. } => {
            let last = read_items(&home.path("artifacts", &measure.items)?)?.iter().filter_map(|item| item.at_ms).max();
            if let Some(ms) = last.filter(|ms| ms / 1000 >= place.max_seconds) {
                let why =
                    format!("the last question is due after {ms} ms, and place.max_seconds is {}", place.max_seconds);
                return Err(StackError::new("experiment_invalid", why));
            }
            measure.scorer.program().map(|id| program(&home.path("artifacts", id)?)).transpose()?;
            engine(&measure.recipe).map(told)
        }
        Experiment { submit: Some(submit), .. } => {
            let state = home.judge().read()?;
            let (rival, best, best_usd) = engine(state.rival(submit)?)?;
            let (launch, candidate, usd) = engine(&submit.recipe)?;
            let terms = exam::terms(&state, submit, [&best, &candidate])?;
            let more = usd.max(best_usd).saturating_mul(if site.together { 1 } else { 2 });
            let usd = best_usd.saturating_add(usd).saturating_mul(terms.rounds).saturating_add(more);
            Ok((
                json!({ "exam": terms, "candidate": { "launch": launch, "expect": candidate } }),
                usd,
                vec![rival, launch],
            ))
        }
        _ => Err(StackError::new("experiment_invalid", "an experiment has one intent")),
    }?;
    let roles = launches.iter().flat_map(|launch| &launch.roles);
    let mounted: BTreeSet<&Id> = roles.flat_map(|role| role.mounts.values()).collect();
    let (mut origins, mut from_hub) = (BTreeMap::new(), BTreeMap::new());
    for id in experiment.clone().names().into_iter().map(|id| &*id).chain(mounted.iter().copied()) {
        origins.extend(home.origin("artifacts", id).map(|origin| (id.clone(), origin)));
    }
    for (id, origin) in origins.iter().filter(|(id, _)| site.hub && mounted.contains(id)) {
        let (launch, place) = hub::launch(home, id, origin, &place.backend)?;
        from_hub.insert(id, (*backend).quote(&launch, &place)?);
        usd = usd.saturating_add(from_hub[id]);
    }
    if !from_hub.is_empty() {
        starts["from_hub"] = json!(from_hub);
    }
    Ok((starts, usd, origins))
}

/// Check an experiment and say what it would start, without starting anything.
pub fn plan_only(home: &Home, experiment: &Experiment) -> Result<Value> {
    let (mut seen, usd_micro, _) = foresee(home, experiment)?;
    if let Some(submit) = &experiment.submit {
        seen["exams_without_a_pass"] = exam::without_a_pass(home, &home.judge().read()?, &submit.line)?;
    }
    let body = digest(experiment)?;
    let before =
        home.work().read()?.runs.iter().filter(|run| run.body == body).map(|run| run.run.clone()).collect::<Vec<_>>();
    Ok(json!({ "experiment": experiment, "starts": seen, "usd_micro": usd_micro, "same_as": before }))
}

/// Start `experiment`, or find the run that the same request already has. Another who asks the same may get there
/// first while this one plans.
pub fn start(home: &Home, (experiment, named): (Experiment, Named), key: Option<&str>) -> Result<Value> {
    let body = digest(&experiment)?;
    let same = || Ok::<_, StackError>(home.work().read()?.same(key, &body)?.map(|run| run.run.clone()));
    let run = match same()? {
        Some(run) => run,
        None => match foresee(home, &experiment) {
            Ok((_, usd, origins)) => {
                home.work().update(&me(), |work| work.accept(key, experiment, origins, named, usd, now_ms() / 1000))?
            }
            Err(e) => same()?.ok_or(e)?,
        },
    };
    revive(home)?;
    status(home, Some(&run), 0)
}

pub fn plan_file(home: &Home, experiment: &Written) -> Result<Value> {
    plan_only(home, &experiment.experiment(home)?.0)
}

pub fn put(home: &Home, path: &str) -> Result<Value> {
    stored(home, &home.put("artifacts", Path::new(path))?)
}

pub fn stored(home: &Home, artifact: &str) -> Result<Value> {
    let files = home.files("artifacts", artifact)?;
    let bytes: u64 = files.iter().map(|file| file.size).sum();
    let mut told = json!({ "artifact": artifact, "files": files.len(), "bytes": bytes });
    home.origin("artifacts", artifact).into_iter().for_each(|origin| told["origin"] = origin.into());
    Ok(told)
}

pub fn run(home: &Home, experiment: &Written, key: Option<&str>) -> Result<Value> {
    start(home, experiment.experiment(home)?, key)
}

pub fn submit(
    home: &Home,
    line: &str,
    what: &Written,
    why: Option<String>,
    key: Option<&str>,
    plan: bool,
) -> Result<Value> {
    let experiment = submission(home, line, what, why)?;
    if plan {
        plan_only(home, &experiment.0)
    } else {
        start(home, experiment, key)
    }
}

/// Measure the best version of `line` against its anchor. Without a key, one that has had its audit is refused. With the
/// key of an audit of this Line it is that one, whatever the best version is now.
pub fn audit(home: &Home, line: &str, key: Option<&str>) -> Result<Value> {
    let runs = home.work().read()?.runs;
    let same = |run: &Run| run.experiment.submit.as_ref().is_some_and(|s| s.line == line && s.audit.is_some());
    if let Some(run) = runs.into_iter().find(|run| Some(&*run.key) == key && same(run)) {
        return start(home, (*run.experiment, run.named), key);
    }
    let state = home.judge().read()?;
    let found = state.line(line)?;
    let best = &found.versions[found.best];
    if key.is_none() && best.audited {
        state.terms(line, true)?;
    }
    let hypothesis = format!("version {} of {line} is better than its anchor", found.best);
    let (parent, place) = (best.run.clone(), state.policies[&found.policy].place.clone());
    let submit = Some(Submit { line: line.into(), recipe: best.recipe.clone(), audit: Some(found.revision) });
    let experiment = Experiment { hypothesis, parent, place, job: None, serve: None, measure: None, submit };
    start(home, (experiment, Named::new()), key)
}

fn state(run: &Run) -> Value {
    match &run.end {
        Some(end) => json!(end.outcome),
        None if run.stop => "stopping".into(),
        None => "open".into(),
    }
}

/// One run, waiting up to `wait` seconds for its end and starting a driver if its own dies, or all runs and Lines at a glance.
/// `name` is that of a run or its key, here and in what follows.
/// `active` is the model that answers now: the program that was seen to be what was asked for still runs, and is not being ended.
/// It does not tell where an engine that takes an exam is reached: whoever asked it too would disturb the exam.
pub fn status(home: &Home, name: Option<&str>, wait: u64) -> Result<Value> {
    let Some(name) = name else {
        let (work, judge) = (home.work().read()?, home.judge().read()?);
        let runs = work.runs.iter().rev().take(50).map(|run| {
            let result = run.end.as_ref().and_then(|end| end.result.clone()).unwrap_or_default();
            let mut told = brief(run);
            told["end"] = Value::Null;
            for field in ["good", "items", "ttft_p50_us", "total_p95_us", "good_per_ks"] {
                told[field] = result[field].clone();
            }
            told["verdict"] = result["verdict"]["outcome"].clone();
            told.as_object_mut().unwrap().retain(|_, value| !value.is_null());
            told
        });
        let lines = judge.lines.iter().map(|(name, line)| {
            let family = &judge.families[&judge.policies[&line.policy].family];
            json!({ "line": name, "best": line.best, "serving": line.serving, "allowance_ppb": family.allowance_ppb })
        });
        let (runs, lines): (Vec<Value>, Vec<Value>) = (runs.collect(), lines.collect());
        let mut told = json!({ "runs": runs, "lines": lines, "trust": TRUST });
        if work.grant_usd_micro > 0 || work.held() > 0 {
            told["grant"] = json!({
                "usd_micro": work.grant_usd_micro,
                "for_exams_usd_micro": work.grant_for_exams_usd_micro,
                "expires_unix": work.grant_expires_unix,
                "spent_or_held_usd_micro": shown(work.held()),
            });
        }
        return Ok(told);
    };
    let (work, until) = (home.work(), Instant::now() + Duration::from_secs(wait));
    let (mut stamp, mut looked) = (work.stamp(), Instant::now());
    let mut run = work.read()?.named(name)?.clone();
    while run.end.is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        if looked.elapsed() > Duration::from_secs(1) {
            looked = Instant::now();
            revive(home)?;
        }
        let now = work.stamp();
        if now != stamp {
            (stamp, run) = (now, work.read()?.run(&run.run)?.clone());
        }
    }
    let mut told = brief(&run);
    if run.end.is_none() {
        let (site, mut launches, mut known) = (backend(home, &run.experiment.place.backend)?, Map::new(), true);
        for (name, launch) in &run.launches {
            if let Some(ended) = &launch.ended {
                launches.insert(name.clone(), json!({ "ended": ended, "usd_micro": launch.usd_micro }));
                continue;
            }
            let Some(handle) = &launch.handle else {
                known = false;
                told["doing"] = format!("giving {name} to the backend, with the files that it needs").into();
                continue;
            };
            let seen = (*site).observe(handle);
            known &= seen.is_ok();
            let mut seen = seen.map_or_else(|e| json!(e.to_string()), |seen| json!(seen));
            if run.experiment.job.is_some() && (seen["phase"] == "ended" || seen["phase"] == "lost") {
                told["doing"] = "copying the output".into();
            }
            let of = json!({ "launch": name, "generation": seen["generation"] });
            let known = seen["generation"].is_string() && run.note.as_ref().is_some_and(|note| note["of"] == of);
            let stays = seen["phase"] == "running" && seen["reason"].is_null();
            if let Some(recipe) = run.experiment.recipe().filter(|_| known && stays) {
                told["active"] = json!({ "weights": recipe.weights });
                recipe.lora.iter().for_each(|lora| told["active"]["lora"] = json!(lora));
            }
            if run.experiment.submit.is_some() {
                seen.as_object_mut().map(|seen| seen.remove("urls"));
            }
            launches.insert(name.clone(), json!({ "handle": handle, "seen": seen }));
        }
        let away = |id: &mut Id| home.here("artifacts", id).is_none();
        if launches.is_empty() && told["doing"].is_null() && run.experiment.names().into_iter().any(away) {
            told["doing"] = "bringing files from the Hub".into();
        }
        let cost = |launch: &Value| launch["usd_micro"].as_u64().or(launch["seen"]["usd_micro"].as_u64());
        let so_far = launches.values().filter_map(cost).fold(0, u64::saturating_add);
        if so_far > 0 && known {
            told["so_far_usd_micro"] = so_far.into();
        }
        (told["launches"], told["note"]) = (Value::Object(launches), json!(run.note));
    }
    Ok(told)
}

/// The last `bytes` of what each program of a run printed. In an exam that may be its questions.
pub fn logs(home: &Home, name: &str, bytes: u64) -> Result<Value> {
    let work = home.work().read()?;
    let run = work.named(name)?;
    if run.experiment.submit.is_some() {
        return Err(StackError::new("exam_hidden", format!("{name} is an exam, and its programs may print questions")));
    }
    let site = backend(home, &run.experiment.place.backend)?;
    let started = run.launches.iter().filter_map(|(name, launch)| Some((name.clone(), launch.handle.as_ref()?)));
    started
        .map(|(name, handle)| Ok((name, (*site).logs(handle, bytes)?.into())))
        .collect::<Result<_>>()
        .map(Value::Object)
}

/// Ask a run to stop, and end what it has started without waiting for its driver. Once the backend was asked to, that
/// may take ten seconds more before this answers all the same.
pub fn stop(home: &Home, name: &str) -> Result<Value> {
    let name = &home.work().read()?.named(name)?.run.clone();
    home.work().update(&me(), |work| work.stop(name))?;
    let run = home.work().read()?.run(name)?.clone();
    if run.end.is_none() {
        quit(home, name)?;
        let backend = backend(home, &run.experiment.place.backend)?;
        for handle in run.launches.values().filter(|l| l.ended.is_none()).filter_map(|l| l.handle.as_ref()) {
            (*backend).stop(handle)?;
        }
    }
    status(home, Some(name), 10)
}

/// All about a run and the runs it came from, or about a Line and what was tried on it.
pub fn why(home: &Home, name: &str) -> Result<Value> {
    let (work, judge) = (home.work().read()?, home.judge().read()?);
    let Some(line) = judge.lines.get(name) else {
        let unknown = |_| {
            StackError::new("name_unknown", format!("there is no run and no Line {name}"))
                .hint("stack status lists them")
        };
        let run = work.named(name).map_err(unknown)?;
        let mut told = json!(run);
        (told["state"], told["changed"]) = (state(run), changed(&work, &judge, run));
        let mut before = vec![run];
        for n in 0..100 {
            let Some(run) = before.get(n).copied() else { break };
            for run in sources(&work, run) {
                if before.iter().all(|known| known.run != run.run) {
                    before.push(run);
                }
            }
        }
        told["came_from"] = before[1..].iter().map(|run| story(&work, &judge, run)).collect();
        return Ok(told);
    };
    let version = |(n, version): (usize, &Version)| json!({ "version": n, "run": version.run, "beat": version.beat });
    let of_line = |run: &&Run| run.experiment.submit.as_ref().is_some_and(|submit| submit.line == name);
    let policy = &judge.policies[&line.policy];
    let Version { recipe, run: maker, .. } = &line.versions[line.best];
    let mut told = json!({
        "line": name, "best": line.best, "serving": line.serving, "recipe": recipe,
        "versions": line.versions.iter().enumerate().map(version).collect::<Value>(),
        "tried": work.runs.iter().filter(of_line).map(|run| story(&work, &judge, run)).collect::<Value>(),
        "policy": policy, "family": judge.families[&policy.family], "trust": TRUST,
    });
    for id in recipe.clone().names() {
        let origin = match maker {
            Some(run) => work.run(run)?.origins.get(id).cloned(),
            None => home.origin("artifacts", id),
        };
        origin.into_iter().for_each(|origin| told["origins"][&*id] = origin.into());
    }
    Ok(told)
}

/// The parent of a run, and for each of its artifacts the runs that were named for it, by the run or else by the nearest one
/// that it has as parent, or else the job that last made it before this one was asked for.
fn sources<'a>(work: &'a Work, run: &'a Run) -> Vec<&'a Run> {
    let parent = |run: &&'a Run| run.experiment.parent.as_ref().and_then(|parent| work.run(parent).ok());
    let earlier = || work.runs.iter().take_while(|by| by.run != run.run).filter(|by| by.ended_at <= Some(run.at));
    let mut before: Vec<&Run> = parent(&run).into_iter().collect();
    for id in run.experiment.clone().names() {
        let named = |by: &&Run| by.named.values().any(|made| made == id);
        match std::iter::successors(Some(run), parent).find(named) {
            Some(by) => before.extend(by.named.iter().filter(|(_, made)| *made == id).flat_map(|(by, _)| work.run(by))),
            None => before.extend(
                earlier().filter(|by| by.end.as_ref().is_some_and(|end| end.output.as_ref() == Some(id))).last(),
            ),
        }
    }
    before
}

/// A sum as JSON can hold it, or the largest number there.
fn shown(usd_micro: u128) -> u64 {
    usd_micro.try_into().unwrap_or(u64::MAX)
}

/// What a run is about and what came of it. Its state says how it ended, and what the engine said of itself is left
/// to [`why`].
fn brief(run: &Run) -> Value {
    let e = &run.experiment;
    let mut told = json!({ "run": run.run, "parent": e.parent, "state": state(run), "by": run.by, "hypothesis": e.hypothesis, "end": run.end });
    for (place, name) in [("/end", "outcome"), ("/end/result", "record")] {
        told.pointer_mut(place).and_then(Value::as_object_mut).map(|fields| fields.remove(name));
    }
    if let Some(ended) = run.ended_at {
        told["took_ms"] = ended.saturating_sub(run.at).into();
    }
    if run.usd_micro() > 0 {
        told["usd_micro"] = shown(run.usd_micro()).into();
    }
    told
}

fn story(work: &Work, judge: &Judge, run: &Run) -> Value {
    let mut told = brief(run);
    told["changed"] = changed(work, judge, run);
    told
}

/// The settings of a run's recipe that are not those of the version it had to beat, or of its parent. One that it leaves
/// out is `null`.
fn changed(work: &Work, judge: &Judge, run: &Run) -> Value {
    let parent = run.experiment.parent.as_ref().and_then(|parent| work.run(parent).ok()?.experiment.recipe());
    let before = judge.sittings.get(&run.run).map(|sitting| &sitting.best).or(parent);
    let (Some(before), Some(now)) = (before, run.experiment.recipe()) else { return Value::Null };
    let (mut before, mut now) = (before.record(), now.record());
    now.retain(|path, value| before.remove(path).as_ref() != Some(value));
    now.extend(before.into_keys().map(|path| (path, Value::Null)));
    json!(now)
}

pub fn init() -> Result<Value> {
    let home = Home::init(&here()?)?;
    Ok(json!({ "home": home.root, "trust": TRUST }))
}

/// Seal an exam or a policy, whichever the file describes. The files of an exam go to the judge.
pub fn seal(home: &Home, file: &Written) -> Result<Value> {
    let (text, dir) = file.text()?;
    let fields: Value = spec::read(&text)?;
    if fields.get("pool").is_some() {
        return Ok(json!({ "exam": seal_exam(home, &text, &dir)? }));
    }
    let mut body: Policy = spec::read(&text)?;
    if !is_name(&body.exam) {
        let path = dir.join(&body.exam);
        let (text, dir) = Written::Path(path.to_string_lossy().into_owned()).text()?;
        body.exam = seal_exam(home, &text, &dir)?;
    }
    home.resolve("artifacts", &dir, &mut body.anchor)?;
    let (line, exam) = (body.line.clone(), body.exam.clone());
    let policy = home.judge().update("owner", |judge| judge.seal_policy(body))?;
    let state = home.judge().read()?;
    let next = state.terms(&line, false).and_then(|terms| exam::questions(home, &state, &terms).map(|_| terms));
    let (terms, not_now) = match next {
        Ok(terms) => (Some(terms), None),
        Err(e) => (None, Some(e.message)),
    };
    let more = exam::without_a_pass(home, &state, &line).ok();
    Ok(json!({ "exam": exam, "policy": policy, "line": line, "next_exam": terms, "no_exam_now": not_now,
        "exams_without_a_pass": more }))
}

fn seal_exam(home: &Home, text: &str, dir: &Path) -> Result<Id> {
    let mut body: Exam = spec::read(text)?;
    home.resolve(STORE, dir, &mut body)?;
    exam::seal(home, body)
}

fn micro(usd: &str) -> Result<u64> {
    let wrong = || StackError::new("usage", format!("{usd} is no amount in dollars, such as 12.50"));
    let (whole, part) = usd.split_once('.').unwrap_or((usd, ""));
    let digits = |text: &str| text.is_empty() || text.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() || part.len() > 6 || !digits(whole) || !digits(part) {
        return Err(wrong());
    }
    format!("{whole}{part:0<6}").parse().map_err(|_| wrong())
}

pub fn grant(home: &Home, usd: &str, for_exams: &str, days: u64) -> Result<Value> {
    let (usd_micro, for_exams_usd_micro) = (micro(usd)?, micro(for_exams)?);
    if for_exams_usd_micro > usd_micro {
        return Err(StackError::new("usage", format!("{for_exams} dollars for exams are more than {usd} in all")));
    }
    let expires_unix = home.work().update("owner", |_: &Work| {
        let expires_unix = now_ms() / 1000 + days * 86_400;
        Ok((vec![crate::work::Event::GrantSet { usd_micro, for_exams_usd_micro, expires_unix }], expires_unix))
    })?;
    Ok(json!({ "usd_micro": usd_micro, "for_exams_usd_micro": for_exams_usd_micro, "expires_unix": expires_unix }))
}

pub fn revert(home: &Home, line: &str, version: usize, best: bool) -> Result<Value> {
    home.judge().update("owner", |judge| judge.revert(line, version, best))?;
    let line_now = home.judge().read()?.line(line)?.clone();
    Ok(json!({ "line": line, "best": line_now.best, "serving": line_now.serving }))
}

/// Write the version a Line serves to a new directory: its recipe, the files that this names and how it was chosen.
pub fn export(home: &Home, line: &str, dir: &str) -> Result<Value> {
    let (state, dir) = (home.judge().read()?, Path::new(dir));
    let found = state.line(line)?;
    let mut recipe = found.versions[found.serving].recipe.clone();
    if dir.exists() {
        return Err(StackError::new("exists", format!("{} is already there", dir.display())));
    }
    make_dir(dir)?;
    let own = Some(&mut recipe.engine.adapter).filter(|adapter| !BUILT_IN.contains(&adapter.as_str()));
    for (name, id) in [("weights", Some(&mut recipe.weights)), ("lora", recipe.lora.as_mut()), ("adapter", own)] {
        if let Some(id) = id {
            let files = home.path("artifacts", id)?;
            home.verify("artifacts", id)?;
            copy(&files, &dir.join(name)).map_err(|e| io_error(dir.display(), e))?;
            *id = name.into();
        }
    }
    let pretty = |value: &Value| serde_json::to_vec_pretty(value).expect("JSON serializes");
    write(&dir.join("recipe.json"), &pretty(&json!(recipe)))?;
    write(&dir.join("why.json"), &pretty(&why(home, line)?))?;
    Ok(json!({ "line": line, "version": found.serving, "directory": dir }))
}
