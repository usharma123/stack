//! Taking an exam: the judge's procedure around the keep rule.

use crate::drive::{lock, revive, Drive, Observed, Started, Up};
use crate::error::{Result, StackError};
use crate::hash::{canon, digest, hmac, sha256};
use crate::home::{write, Home};
use crate::items::{draw, mark, read_items, try_out, Drawn};
use crate::judge::{names, Judge, Terms};
use crate::load::Answer;
use crate::spec::{Exam, Id, Item, Names, Policy, Pool, Recipe, Record, Submit};
use crate::verdict::{self, differs, Accepted, Arm, Evidence, Metric, Verdict};
use crate::work::{End, Outcome, Work};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// What a verdict is worth: whoever ran the exam on this machine could also have written its history.
pub const TRUST: &str = "self-judged";

/// Where the judge keeps questions and scorers.
pub const STORE: &str = "judge/artifacts";

/// What is known of a version before it runs. `expect` is what its engine's plan says, which has the default of
/// each option that the recipe leaves out.
fn planned(recipe: &Recipe, expect: &Record, policy: &Policy, exam: &Exam) -> Record {
    let mut record = recipe.record();
    record.extend(expect.clone());
    record.insert("exam.id".into(), policy.exam.clone().into());
    record.insert("place.backend".into(), policy.place.backend.clone().into());
    record.insert("load.concurrency".into(), exam.load.concurrency.into());
    record
}

/// Refuse a candidate that differs from the best version in more than the policy frees, or in nothing.
fn compare(policy: &Policy, best: &Record, candidate: &Record) -> Result<()> {
    if best == candidate {
        return Err(StackError::new("nothing_new", "the candidate is what the best version is already")
            .hint("change something that the policy frees"));
    }
    let paths = differs(policy.goal.metric, best, candidate, &policy.free);
    if paths.is_empty() {
        return Ok(());
    }
    let side = |record: &Record, path: &String| record.get(path).cloned();
    let details = paths.iter().map(|p| json!({ "path": p, "best": side(best, p), "candidate": side(candidate, p) }));
    let details = details.collect();
    Err(StackError::new("not_comparable", format!("the candidate also changes {}", paths.join(", ")))
        .details(details)
        .hint("change only what the policy frees, or ask the owner for a policy that frees more"))
}

/// One version as the exam goes on.
struct Side<'a> {
    name: &'a str,
    recipe: Recipe,
    record: Record,
    doubts: Vec<String>,
    answers: Vec<Vec<Answer>>,
}

impl Side<'_> {
    fn saw(&mut self, observed: Observed) {
        if self.record.is_empty() {
            self.record = observed.record;
        } else if self.record != observed.record {
            self.doubts.push(format!("{} was not the same in every round", self.name));
        }
        self.doubts.extend(observed.doubts);
    }
}

/// What a rehearsal asks. No exam has this question.
fn hello() -> Item {
    Item { input: "say ready".into(), reference: Value::Null, deadline_ms: 60_000, at_ms: None }
}

impl Drive<'_> {
    /// Take the exam of a Line for a candidate, or audit its best version. Any error once the exam is open makes it void:
    /// see [`settle`].
    /// The questions are drawn before the rehearsal to see if they suffice, and again after it until nobody has asked for
    /// a measurement with other questions meanwhile: who had could stop the run if it does not look good.
    pub fn sit(&self, submit: &Submit) -> Result<()> {
        let judge = self.home.judge();
        let state = judge.read()?;
        match state.sittings.get(&self.run) {
            Some(sitting) if sitting.verdict.is_some() => return Ok(()),
            Some(_) => return Err(StackError::new("broken_off", "its driver died while the exam was open")),
            None => ["anchor", "best", "candidate"].iter().try_for_each(|name| self.stop_all(Some(name)))?,
        }
        let family =
            |state: &Judge| Ok::<_, StackError>(state.policies[&state.line(&submit.line)?.policy].family.clone());
        let turn = format!("family-{}", &sha256(family(&state)?.as_bytes())[..16]);
        let _turn = self.wait(|| {
            revive(self.home)?;
            lock(self.home, &turn)
        })?;
        let (state, terms) = self.wait(|| {
            let state = judge.read()?;
            match state.terms(&submit.line, submit.audit.is_some()) {
                Err(e) if e.code == "family_busy" => revive(self.home).map(|()| None),
                terms => terms.map(|terms| Some((state, terms))),
            }
        })?;
        let policy = &state.policies[&terms.policy];
        if policy.place != self.place {
            return Err(StackError::new("terms_changed", "the policy now names another place").hint("submit it again"));
        }
        let exam = &state.exams[&policy.exam].exam;
        let names = names(submit.audit.is_some());
        let mut sides = [(names[0], state.rival(submit)?), (names[1], &submit.recipe)].map(|(name, recipe)| Side {
            name,
            recipe: recipe.clone(),
            record: Record::new(),
            doubts: Vec::new(),
            answers: Vec::new(),
        });
        let draw = || self.discreet("generator", questions(self.home, &judge.read()?, &terms));
        draw()?;
        let seed = self.home.seed(&policy.exam)?;
        let first = |round| {
            let coin = hmac(&seed, format!("order:{}:{round}", self.run).as_bytes());
            usize::from(coin.as_bytes()[0].is_multiple_of(2))
        };
        let (seen, stay) = self.rehearse(exam, &sides, first(0), self.site()?.together)?;
        if submit.audit.is_none() {
            compare(policy, &seen[0], &seen[1])?;
        }
        let drawn = self.wait(|| {
            let (work, before) = (self.home.work(), practised(&self.home.work().read()?));
            let drawn = draw()?;
            let ids = drawn.rounds.iter().map(|round| round.iter().map(Item::id).collect());
            let ids = ids.collect::<Result<Vec<Vec<Id>>>>()?;
            work.update("driver", |work| {
                if work.run(&self.run)?.stop || practised(work) != before {
                    return Ok((Vec::new(), None));
                }
                judge.update("judge", |judge| judge.open(&self.run, &terms, submit.recipe.clone(), ids, drawn.next))?;
                Ok((Vec::new(), Some(drawn)))
            })
        })?;
        self.note(json!({ "exam": terms, "of": submit.line }))?;
        self.rounds(exam, first, stay, &drawn, &mut sides)?;
        let mut evidence = judge.read()?.blank(&self.run)?;
        let [best, candidate] = sides;
        for (arm, mut side) in [(&mut evidence.best, best), (&mut evidence.candidate, candidate)] {
            side.doubts.iter().for_each(|doubt| eprintln!("{}: {doubt}", side.name));
            side.record.insert("exam.id".into(), policy.exam.clone().into());
            *arm = Arm {
                recipe: digest(&side.recipe)?,
                record: side.record,
                verified: side.doubts.is_empty(),
                rounds: side.answers.into_iter().map(|round| round.into_iter().map(|a| a.row).collect()).collect(),
            };
        }
        record(self.home, &self.run, &evidence)
    }

    /// `done`, with what a program of the exam said when it failed told to the owner alone: it may hold
    /// questions and answers.
    fn discreet<T>(&self, what: &str, done: Result<T>) -> Result<T> {
        done.map_err(|e| {
            if !["adapter_failed", "refused"].contains(&e.code) {
                return e;
            }
            let file = format!("judge/{}.log", self.run);
            let kept = write(&self.home.root.join(&file), e.to_string().as_bytes());
            let place = kept.map_or_else(|e| e.to_string(), |()| format!("{file} says why"));
            StackError::new("exam_failed", format!("the exam's {what} failed: {place}"))
        })
    }

    /// Wait until a version answers, ask it something that is no question of the exam, and return it with what it was seen to
    /// be. So each version has done the same before its questions, whether it stayed since the rehearsal or not.
    fn greet(&self, exam: &Exam, side: &Side, started: Started) -> Result<(Up, Record)> {
        let up = self.up(started, &side.recipe)?;
        let (answers, mut observed) = self.ask(&up, &side.recipe, &[hello()], &exam.load, true)?;
        if !answers[0].row.intact {
            observed.doubts.push("it gave no whole answer to a first question".into());
        }
        match observed.doubts.first() {
            Some(doubt) => Err(StackError::new("unverified", format!("{}: {doubt}", side.name))),
            None => Ok((up, observed.record)),
        }
    }

    /// Start both versions once and greet them. What does not start, does not answer or is not what it says is found here,
    /// before anything is charged or shown. Returns what each was seen to be, and those that stay for their first round: both
    /// if they run `together`, or else the one that goes `first`, which is greeted last. Of two that run together the
    /// candidate is started first: its files may have to travel, and nothing else runs and is paid meanwhile.
    fn rehearse(
        &self,
        exam: &Exam,
        sides: &[Side; 2],
        first: usize,
        together: bool,
    ) -> Result<([Record; 2], [Option<Up>; 2])> {
        let start = |i: usize| self.start(sides[i].name, &sides[i].recipe);
        let mut started = [None, None];
        for i in [1, 0].into_iter().filter(|_| together) {
            started[i] = Some(start(i)?);
        }
        let (mut records, mut stay) = ([Record::new(), Record::new()], [None, None]);
        for i in [1 - first, first] {
            let engine = started[i].take().map_or_else(|| start(i), Ok)?;
            let (up, record) = self.greet(exam, &sides[i], engine)?;
            records[i] = record;
            if together || i == first {
                stay[i] = Some(up);
            } else {
                self.stop_all(Some(sides[i].name))?;
            }
        }
        Ok((records, stay))
    }

    /// Show every round to both versions. An error is a fault of the exam, and so is money that does not suffice, or time
    /// for an engine that stayed, because it had to wait for what came between. What a candidate does wrong is no fault: it
    /// counts against it.
    fn rounds(
        &self,
        exam: &Exam,
        first: impl Fn(usize) -> usize,
        mut stay: [Option<Up>; 2],
        drawn: &Drawn,
        sides: &mut [Side; 2],
    ) -> Result<()> {
        let scorer = exam.scorer.program().map(|id| self.home.path(STORE, id)).transpose()?;
        for (n, items) in drawn.rounds.iter().enumerate() {
            for i in [first(n), 1 - first(n)] {
                let (side, stayed) = (&mut sides[i], stay[i].is_some());
                let greeted = stay[i]
                    .take()
                    .map_or_else(|| Ok(self.greet(exam, side, self.start(side.name, &side.recipe)?)?.0), Ok);
                let asked = greeted.and_then(|up| self.ask(&up, &side.recipe, items, &exam.load, false));
                self.go_on()?;
                let mut answers = match asked {
                    Ok((_, observed)) if stayed && observed.timed_out => {
                        let why = format!("{} reached its time limit, but had waited for its questions", side.name);
                        return Err(
                            StackError::new("time_limit", why).hint("the owner raises max_seconds in the policy")
                        );
                    }
                    Ok((answers, observed)) => {
                        side.saw(observed);
                        answers
                    }
                    Err(e) if i == 1 && !["grant_spent", "reservation_spent"].contains(&e.code) => {
                        side.doubts.push(e.to_string());
                        self.stop_all(Some(side.name))?;
                        Vec::new()
                    }
                    Err(e) => return Err(e),
                };
                if !answers.is_empty() {
                    self.discreet("scorer", mark(&exam.scorer, scorer.as_deref(), items, &mut answers))?;
                    self.go_on()?;
                }
                side.answers.push(answers);
            }
        }
        let mut looked = BTreeMap::new();
        for side in sides {
            for id in side.recipe.names() {
                let changed = looked.entry(id.clone()).or_insert_with(|| self.changed(id));
                side.doubts.extend(changed.as_ref().map(ToString::to_string));
            }
        }
        Ok(())
    }
}

fn record(home: &Home, run: &str, evidence: &Evidence) -> Result<()> {
    let bytes = canon(evidence)?;
    write(&home.root.join("judge/evidence").join(sha256(&bytes)), &bytes)?;
    home.judge().update("judge", |judge| judge.record(run, evidence)).map(drop)
}

/// The end of a run that may have taken an exam. One that it leaves open is void. The verdict is told as the
/// agent may see it, without items and answers. A void exam answered nothing, so its run failed and the same can
/// be submitted again.
pub fn settle(home: &Home, run: &str, end: End) -> Result<End> {
    let state = home.judge().read()?;
    let Some(sitting) = state.sittings.get(run) else { return Ok(end) };
    if sitting.verdict.is_none() {
        let fault = Some(end.reason.unwrap_or_else(|| "it ended early".into()));
        record(home, run, &Evidence { fault, ..state.blank(run)? })?;
    }
    let state = home.judge().read()?;
    let (sitting, name) = (&state.sittings[run], &state.policies[&sitting.policy].line);
    let audit = sitting.level_ppb == 0;
    let came = |outcome| sitting.verdict.as_ref().filter(|verdict| verdict.outcome == outcome);
    let kept = match audit {
        true => came(verdict::Outcome::Pass).filter(|_| sitting.counted).map(|_| sitting.version),
        false => state.line(name)?.versions.iter().position(|version| version.run.as_deref() == Some(run)),
    };
    let void = came(verdict::Outcome::Void);
    let verdict = sitting.verdict.as_ref().map(told);
    let mut result =
        json!({ "line": name, "verdict": verdict, "attempt": sitting.attempt, "kept_as": kept, "trust": TRUST });
    if !sitting.used.is_empty() {
        result["used"] = json!(sitting.used);
    }
    if audit {
        let metric = json!(state.policies[&sitting.policy].goal.metric);
        let score =
            |side: &Accepted| json!({ "good": side.good, (metric.as_str().unwrap()): Metric::told(side.median()) });
        result["audit"] = json!({ "version": sitting.version, "counted": sitting.counted });
        if let (Some(Verdict { fault: None, .. }), Some([anchor, best])) = (&sitting.verdict, &sitting.scored) {
            (result["audit"]["anchor"], result["audit"]["best"]) = (score(anchor), score(best));
        }
        result["verdict"]
            .as_object_mut()
            .unwrap()
            .retain(|name, _| !name.ends_with("_good") && !name.ends_with("_ppb"));
    }
    Ok(End {
        outcome: if void.is_some() { Outcome::Failed } else { Outcome::Succeeded },
        reason: void.map(|verdict| format!("the exam is void: {}", verdict.fault.as_ref().unwrap_or(&verdict.reason))),
        output: None,
        result: Some(result),
    })
}

/// A verdict as it is told. An exam that broke off has counted nothing, so its numbers are left out.
pub fn told(verdict: &Verdict) -> Value {
    let mut told = json!(verdict);
    if let (Some(_), Some(fields)) = (&verdict.fault, told.as_object_mut()) {
        fields.retain(|name, _| ["outcome", "reason", "fault", "level_ppb", "items"].contains(&name.as_str()));
    }
    told
}

/// What the exam that `submit` asks for would be, as far as it can be said without starting anything. `plans` are
/// what the plans of the best version and of the candidate expect.
pub fn terms(state: &Judge, submit: &Submit, plans: [&Record; 2]) -> Result<Terms> {
    let terms = state.terms(&submit.line, submit.audit.is_some())?;
    let policy = &state.policies[&terms.policy];
    let exam = &state.exams[&policy.exam].exam;
    if submit.audit.is_none() {
        let best = planned(state.rival(submit)?, plans[0], policy, exam);
        compare(policy, &best, &planned(&submit.recipe, plans[1], policy, exam))?;
    }
    Ok(terms)
}

/// The items of every measurement of this project.
fn practised(work: &Work) -> BTreeSet<Id> {
    work.runs.iter().filter_map(|run| Some(run.experiment.measure.as_ref()?.items.clone())).collect()
}

/// What no exam may ask any more: what was in one, or in a measurement of this project.
fn used(home: &Home, state: &Judge) -> Result<HashSet<Id>> {
    let mut used = state.used.clone();
    used.insert(hello().id()?);
    for practice in practised(&home.work().read()?) {
        home.verify("artifacts", &practice)?;
        for item in read_items(&home.path("artifacts", &practice)?)? {
            used.insert(item.id()?);
        }
    }
    Ok(used)
}

/// How many exams of a Line can follow one another without a pass, by its family's allowance and by the questions that its
/// pool has left. A program can always make more, so then nothing is said of them.
pub fn without_a_pass(home: &Home, state: &Judge, line: &str) -> Result<Value> {
    let (sizes, id) = (state.to_come(line)?, &state.policies[&state.line(line)?.policy].exam);
    let mut told = json!({ "allowance": sizes.len() });
    if let Pool::Items(pool) = &state.exams[id].exam.pool {
        let (used, items) = (used(home, state)?, read_items(&home.path(STORE, pool)?)?);
        let ids = items.iter().map(Item::id).collect::<Result<Vec<_>>>()?;
        let mut left = ids.iter().filter(|id| !used.contains(*id)).count() as u64;
        let paid = |size: &&u64| left.checked_sub(**size).map(|rest| left = rest).is_some();
        told["questions"] = sizes.iter().take_while(paid).count().into();
    }
    Ok(told)
}

/// The questions of the exam that `terms` describe. None was in an earlier exam or in a measurement of this project.
/// Nobody is shown them, so nothing is used up before the exam is opened with them.
pub fn questions(home: &Home, state: &Judge, terms: &Terms) -> Result<Drawn> {
    let id = &state.policies[&terms.policy].exam;
    let (sealed, used) = (&state.exams[id], used(home, state)?);
    let (pool, dir) = (&sealed.exam.pool, home.path(STORE, sealed.exam.pool.id())?);
    draw(pool, &dir, &home.seed(id)?, &used, sealed.next, terms.rounds, terms.round_items)
}

/// Seal `exam`, whose files are in the judge's store, once each of its programs has answered. A mistake in them
/// would otherwise show when an exam is taken.
pub fn seal(home: &Home, exam: Exam) -> Result<Id> {
    let scorer = exam.scorer.program().map(|id| home.path(STORE, id)).transpose()?;
    try_out(&exam.pool, &home.path(STORE, exam.pool.id())?, &exam.scorer, scorer.as_deref())?;
    let commit = home.make_seed(&digest(&exam)?)?;
    home.judge().update("owner", |judge| judge.seal_exam(exam, commit))
}
