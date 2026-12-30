//! Runs: what was asked, what was started for it, how it ended and what it cost.

use crate::error::{Result, StackError};
use crate::hash::digest;
use crate::ledger::State;
use crate::spec::{Experiment, Id};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// Written before anything of the run has an effect. `usd_micro` is the most it can cost.
    RunAccepted {
        run: String,
        key: String,
        body: Id,
        experiment: Box<Experiment>,
        /// Where at the Hub the artifacts are from that it needs, whatever is put later.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        origins: BTreeMap<Id, String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        named: Named,
        usd_micro: u64,
    },
    /// Written before the launch is sent. From here on it may exist. `usd_micro` is the most it can cost, at the highest
    /// price it was ever armed at.
    LaunchArmed {
        run: String,
        launch: String,
        order: Id,
        usd_micro: u64,
    },
    LaunchSeen {
        run: String,
        launch: String,
        handle: String,
    },
    /// Nothing of the launch runs any more, and nothing of it can start.
    LaunchEnded {
        run: String,
        launch: String,
        reason: String,
        usd_micro: u64,
    },
    /// Where an open run has got to, such as the address it serves at.
    Noted {
        run: String,
        note: Value,
    },
    StopRequested {
        run: String,
    },
    RunEnded {
        run: String,
        end: End,
    },
    /// Replaces the grant before it. What was spent stays spent. Its last `for_exams_usd_micro` pay for exams only.
    GrantSet {
        usd_micro: u64,
        for_exams_usd_micro: u64,
        expires_unix: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct End {
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The artifact a job made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Id>,
    /// What a measurement or exam found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Launched {
    pub order: Id,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// What it cost, or until it has ended the most it can.
    pub usd_micro: u64,
    /// When it was first allowed.
    pub at: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Run {
    pub run: String,
    pub key: String,
    pub body: Id,
    pub by: String,
    pub at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    pub experiment: Box<Experiment>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub origins: BTreeMap<Id, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub named: Named,
    pub reserved_usd_micro: u64,
    pub launches: BTreeMap<String, Launched>,
    pub stop: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<End>,
}

/// The runs that an experiment names, each with the artifact that it had made and that was meant.
pub type Named = BTreeMap<String, Id>;

/// What launches cost, or the most they still can. No sum of such numbers is too large for its type.
fn cost<'a>(launches: impl IntoIterator<Item = &'a Launched>) -> u128 {
    launches.into_iter().map(|l| u128::from(l.usd_micro)).sum()
}

impl Run {
    /// What it cost, or the most it still can.
    pub fn usd_micro(&self) -> u128 {
        let used = cost(self.launches.values());
        if self.end.is_some() {
            used
        } else {
            used.max(self.reserved_usd_micro.into())
        }
    }

    /// What is left for more launches of what it was accepted with.
    pub fn unspent(&self) -> u128 {
        u128::from(self.reserved_usd_micro).saturating_sub(cost(self.launches.values()))
    }
}

#[derive(Debug, Default)]
pub struct Work {
    pub runs: Vec<Run>,
    pub grant_usd_micro: u64,
    pub grant_for_exams_usd_micro: u64,
    pub grant_expires_unix: u64,
}

impl State for Work {
    type Event = Event;

    fn apply(&mut self, event: Event, by: &str, at: u64) -> Option<()> {
        match event {
            Event::RunAccepted { run, key, body, experiment, origins, named, usd_micro } => self.runs.push(Run {
                run,
                key,
                body,
                by: by.into(),
                at,
                ended_at: None,
                experiment,
                origins,
                named,
                reserved_usd_micro: usd_micro,
                launches: BTreeMap::new(),
                stop: false,
                note: None,
                end: None,
            }),
            Event::LaunchArmed { run, launch, order, usd_micro } => {
                let launches = &mut self.open(&run)?.launches;
                let at = launches.get(&launch).map_or(at, |armed| armed.at);
                launches.insert(launch, Launched { order, usd_micro, at, ..Launched::default() });
            }
            Event::LaunchSeen { run, launch, handle } => {
                self.open(&run)?.launches.get_mut(&launch)?.handle = Some(handle);
            }
            Event::LaunchEnded { run, launch, reason, usd_micro } => {
                let launched = self.open(&run)?.launches.get_mut(&launch)?;
                (launched.ended, launched.usd_micro) = (Some(reason), usd_micro);
            }
            Event::Noted { run, note } => self.open(&run)?.note = Some(note),
            Event::StopRequested { run } => self.open(&run)?.stop = true,
            Event::RunEnded { run, end } => {
                let run = self.open(&run)?;
                (run.end, run.ended_at) = (Some(end), Some(at));
            }
            Event::GrantSet { usd_micro, for_exams_usd_micro, expires_unix } => {
                (self.grant_usd_micro, self.grant_for_exams_usd_micro) = (usd_micro, for_exams_usd_micro);
                self.grant_expires_unix = expires_unix;
            }
        }
        Some(())
    }
}

type Decision<T> = Result<(Vec<Event>, T)>;

impl Work {
    /// Where the run of this name is, if there is one: `r1` is the first.
    fn place(run: &str) -> Option<usize> {
        run.strip_prefix('r')?.parse::<usize>().ok()?.checked_sub(1)
    }

    fn open(&mut self, run: &str) -> Option<&mut Run> {
        self.runs.get_mut(Self::place(run)?).filter(|r| r.run == run && r.end.is_none())
    }

    pub fn run(&self, run: &str) -> Result<&Run> {
        Self::place(run)
            .and_then(|place| self.runs.get(place))
            .filter(|r| r.run == run)
            .ok_or_else(|| StackError::new("run_unknown", format!("there is no run {run}")))
    }

    /// The run of this name, or else the one with this key.
    pub fn named(&self, name: &str) -> Result<&Run> {
        self.run(name).or_else(|e| self.runs.iter().find(|run| run.key == name).ok_or(e))
    }

    /// What all runs cost, or the most that open ones still can.
    pub fn held(&self) -> u128 {
        self.runs.iter().map(Run::usd_micro).sum()
    }

    /// Whether the grant covers what was spent, what open runs may cost, and `more` for this experiment. The largest
    /// number stands for a sum that was too large to be written down.
    fn afford(&self, experiment: &Experiment, more: u128, costs: bool, now_unix: u64) -> Result<()> {
        let (held, grant, until) = (self.held(), self.grant_usd_micro, self.grant_expires_unix);
        let kept = if experiment.submit.is_some() { 0 } else { self.grant_for_exams_usd_micro.into() };
        if !costs || (more < u64::MAX.into() && held + more + kept <= grant.into() && now_unix < until) {
            return Ok(());
        }
        let why = format!(
            "in millionths of a dollar: {more} more, {held} spent or held, {grant} granted until {until}, \
             {kept} of it kept for exams"
        );
        Err(StackError::new("grant_spent", why).hint("the owner raises it with stack grant"))
    }

    /// The run that this request already has. The same request under the same `key` is the same run. Without
    /// a key the same experiment is, until that run fails or is stopped.
    pub fn same<'a>(&'a self, key: Option<&str>, body: &'a str) -> Result<Option<&'a Run>> {
        if key.is_some_and(|key| key.contains('#')) {
            return Err(StackError::new("usage", "a key cannot hold #: runs without a key are told apart by it"));
        }
        let same = match key {
            Some(key) => self.runs.iter().find(|r| r.key == key),
            None => {
                self.unnamed(body).last().filter(|r| r.end.as_ref().is_none_or(|end| end.outcome == Outcome::Succeeded))
            }
        };
        match same {
            Some(run) if run.body != body => Err(StackError::new(
                "key_conflict",
                format!("the key {} already names {}, another experiment", run.key, run.run),
            )),
            same => Ok(same),
        }
    }

    fn unnamed<'a>(&'a self, body: &'a str) -> impl Iterator<Item = &'a Run> {
        self.runs.iter().filter(move |r| r.key.split_once('#').is_some_and(|(name, _)| name == body))
    }

    /// Accept an experiment with the `origins` of what it needs, or find the run that the same request already has.
    pub fn accept(
        &self,
        key: Option<&str>,
        experiment: Experiment,
        origins: BTreeMap<Id, String>,
        named: Named,
        usd: u64,
        now_unix: u64,
    ) -> Decision<String> {
        experiment.parent.as_ref().map(|parent| self.run(parent)).transpose()?;
        let body = digest(&experiment)?;
        if let Some(run) = self.same(key, &body)? {
            return Ok((Vec::new(), run.run.clone()));
        }
        let tries = self.unnamed(&body).count();
        let key = key.map_or_else(|| format!("{body}#{}", tries + 1), str::to_string);
        self.afford(&experiment, usd.into(), usd > 0, now_unix)?;
        let run = format!("r{}", self.runs.len() + 1);
        let experiment = Box::new(experiment);
        let event = Event::RunAccepted { run: run.clone(), key, body, experiment, origins, named, usd_micro: usd };
        Ok((vec![event], run))
    }

    /// Allow one launch of a run, which costs `usd` at most. Asking again for the same one is no second launch.
    /// It has to fit into what the run was accepted with, whatever the grant would cover, and the grant may have been
    /// lowered or have expired since. If it was armed before, it may exist at the price it had then, so a lower one
    /// changes nothing.
    pub fn arm(&self, run: &str, launch: &str, order: Id, usd: u64, now_unix: u64) -> Decision<()> {
        let found = self.run(run)?;
        if found.end.is_some() || found.stop {
            return Err(StackError::new("run_closed", format!("{run} takes no more launches")));
        }
        let armed = found.launches.get(launch);
        if armed.is_some_and(|armed| armed.order != order) {
            return Err(StackError::new("launch_conflict", format!("{run} already has another launch {launch}")));
        }
        if armed.is_some_and(|armed| armed.handle.is_some()) {
            return Ok((Vec::new(), ()));
        }
        let usd = armed.map_or(usd, |armed| armed.usd_micro.max(usd));
        let others = found.launches.iter().filter(|(name, _)| *name != launch);
        let (used, reserved) = (cost(others.map(|(_, l)| l)) + u128::from(usd), found.reserved_usd_micro);
        if used > reserved.into() {
            let why =
                format!("in millionths of a dollar: {run} was accepted with {reserved}, and {launch} makes it {used}");
            return Err(StackError::new("reservation_spent", why)
                .hint("ask for the same again, with another key if it had one"));
        }
        self.afford(&found.experiment, 0, reserved > 0, now_unix)?;
        let known = armed.is_some_and(|armed| armed.usd_micro == usd);
        let event = Event::LaunchArmed { run: run.into(), launch: launch.into(), order, usd_micro: usd };
        Ok((if known { vec![] } else { vec![event] }, ()))
    }

    pub fn stop(&self, run: &str) -> Decision<()> {
        let found = self.run(run)?;
        let events =
            if found.stop || found.end.is_some() { vec![] } else { vec![Event::StopRequested { run: run.into() }] };
        Ok((events, ()))
    }

    /// Close a run. Refused while any of its launches may still run.
    pub fn finish(&self, run: &str, end: End) -> Decision<()> {
        let found = self.run(run)?;
        if let Some(launch) = found.launches.iter().find(|(_, l)| l.ended.is_none()) {
            return Err(StackError::new("run_open", format!("launch {} of {run} may still run", launch.0)));
        }
        match &found.end {
            Some(_) => Err(StackError::new("run_closed", format!("{run} has ended"))),
            None => Ok((vec![Event::RunEnded { run: run.into(), end }], ())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    fn job(name: &str) -> Experiment {
        let place = json!({ "backend": "local", "max_seconds": 5 });
        from_value(json!({ "hypothesis": "h", "place": place, "job": { "argv": [name] } })).unwrap()
    }

    fn take<T>(work: &mut Work, decision: Decision<T>) -> Result<T> {
        let (events, answer) = decision?;
        events.into_iter().for_each(|event| work.apply(event, "agent", 7).unwrap());
        Ok(answer)
    }

    fn accept(work: &mut Work, key: &str, name: &str, usd: u64) -> Result<String> {
        let decision = work.accept(Some(key), job(name), BTreeMap::new(), Named::new(), usd, 100);
        take(work, decision)
    }

    fn grant(work: &mut Work, usd_micro: u64, for_exams_usd_micro: u64, expires_unix: u64) {
        work.apply(Event::GrantSet { usd_micro, for_exams_usd_micro, expires_unix }, "owner", 7).unwrap();
    }

    fn end(outcome: Outcome) -> End {
        End { outcome, reason: None, output: None, result: None }
    }

    #[test]
    fn the_same_request_is_the_same_run_and_another_under_its_key_is_refused() {
        let work = &mut Work::default();
        assert_eq!(accept(work, "k", "a", 0).unwrap(), "r1");
        assert_eq!(accept(work, "k", "a", 0).unwrap(), "r1");
        assert_eq!(accept(work, "k", "b", 0).unwrap_err().code, "key_conflict");
        assert_eq!(accept(work, "other", "a", 0).unwrap(), "r2");
        assert_eq!(accept(work, "k#1", "a", 0).unwrap_err().code, "usage");
        assert_eq!((work.runs.len(), work.run("r3").unwrap_err().code), (2, "run_unknown"));
    }

    #[test]
    fn without_a_key_an_experiment_is_run_again_only_after_it_failed() {
        let work = &mut Work::default();
        let mut again = |outcome: Option<Outcome>| {
            let decision = work.accept(None, job("a"), BTreeMap::new(), Named::new(), 0, 100);
            let run = take(work, decision).unwrap();
            if let Some(outcome) = outcome {
                let decision = work.finish(&run, end(outcome));
                take(work, decision).unwrap();
            }
            run
        };
        assert_eq!([again(None), again(Some(Outcome::Failed)), again(None)], ["r1", "r1", "r2"]);
        assert_eq!([again(Some(Outcome::Stopped)), again(Some(Outcome::Succeeded)), again(None)], ["r2", "r3", "r3"]);
    }

    #[test]
    fn what_was_spent_and_what_may_still_be_spent_never_pass_the_grant() {
        let work = &mut Work::default();
        assert_eq!(accept(work, "a", "a", 1).unwrap_err().code, "grant_spent");
        grant(work, u64::MAX, 0, 101);
        assert_eq!(accept(work, "a", "a", u64::MAX).unwrap_err().code, "grant_spent", "it may be more than that");
        grant(work, 10, 0, 101);
        accept(work, "a", "a", 7).unwrap();
        assert_eq!(accept(work, "b", "b", 4).unwrap_err().code, "grant_spent");
        assert_eq!(work.arm("r1", "main", "o".into(), 7, 101).unwrap_err().code, "grant_spent", "expired since");
        let decision = work.arm("r1", "main", "o".into(), 7, 100);
        take(work, decision).unwrap();
        assert!(work.arm("r1", "main", "o".into(), 7, 100).is_ok());
        assert_eq!(work.arm("r1", "main", "o".into(), 7, 101).unwrap_err().code, "grant_spent", "it may not exist yet");
        assert_eq!(accept(work, "b", "b", u64::MAX).unwrap_err().code, "grant_spent", "no sum is too large");
        grant(work, 6, 0, 101);
        assert_eq!(work.arm("r1", "main", "o".into(), 7, 100).unwrap_err().code, "grant_spent", "lowered since");
        grant(work, 10, 0, 101);
        let ended =
            Event::LaunchEnded { run: "r1".into(), launch: "main".into(), reason: "exit 0".into(), usd_micro: 2 };
        work.apply(ended, "agent", 7).unwrap();
        assert_eq!(accept(work, "b", "b", 4).unwrap_err().code, "grant_spent", "held until the run has ended");
        let decision = work.finish("r1", end(Outcome::Succeeded));
        take(work, decision).unwrap();
        accept(work, "b", "b", 8).unwrap();
        assert_eq!(accept(work, "c", "c", 1).unwrap_err().code, "grant_spent");
        assert_eq!(work.accept(Some("late"), job("d"), BTreeMap::new(), Named::new(), 0, 100).unwrap().1, "r3");
        grant(work, 1000, 0, 100);
        assert_eq!(accept(work, "c", "c", 1).unwrap_err().code, "grant_spent", "expired");
    }

    #[test]
    fn a_run_never_costs_more_than_it_was_accepted_with() {
        let work = &mut Work::default();
        grant(work, 100, 0, 101);
        accept(work, "a", "a", 9).unwrap();
        let code = |work: &Work, launch: &str, usd| work.arm("r1", launch, "o".into(), usd, 100).err().map(|e| e.code);
        assert_eq!(code(work, "main-1", 10), Some("reservation_spent"), "dearer since");
        assert_eq!(code(work, "main-1", u64::MAX), Some("reservation_spent"));
        for usd in [7, 3] {
            let decision = work.arm("r1", "main-1", "o".into(), usd, 100);
            take(work, decision).unwrap();
        }
        assert_eq!(code(work, "main-2", 3), Some("reservation_spent"), "the first may exist at its highest price");
        assert_eq!(code(work, "main-2", 2), None);
        let (run, launch) = ("r1".into(), "main-1".into());
        work.apply(Event::LaunchEnded { run, launch, reason: "exit 0".into(), usd_micro: 4 }, "agent", 7).unwrap();
        assert_eq!((code(work, "main-2", 6), code(work, "main-2", 5)), (Some("reservation_spent"), None));
    }

    #[test]
    fn an_experiment_that_no_reader_could_take_in_is_not_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = crate::ledger::Ledger::<Work>::new(dir.path().join("l"));
        let schema = (0..122).fold(json!({ "type": "integer" }), |inner, _| json!({ "items": inner }));
        let recipe = json!({ "weights": "w", "engine": { "adapter": "a" }, "sampling": { "json_schema": schema } });
        let place = json!({ "backend": "local", "max_seconds": 5 });
        let text = json!({ "hypothesis": "h", "place": place, "serve": recipe }).to_string();
        let experiment: Experiment = crate::spec::read(&text).unwrap();
        let refused =
            ledger.update("agent", |work| work.accept(None, experiment, BTreeMap::new(), Named::new(), 0, 100));
        assert_eq!(refused.unwrap_err().code, "unreadable");
        assert!(ledger.read().unwrap().runs.is_empty());
    }

    #[test]
    fn what_is_kept_for_exams_pays_for_nothing_else() {
        let work = &mut Work::default();
        let recipe = json!({ "weights": "w", "engine": { "adapter": "a" } });
        let mut exam = job("exam");
        (exam.job, exam.submit) = (None, from_value(json!({ "line": "l", "recipe": recipe })).unwrap());
        grant(work, 20, 5, 101);
        assert_eq!(accept(work, "a", "a", 16).unwrap_err().code, "grant_spent");
        accept(work, "a", "a", 15).unwrap();
        assert_eq!(accept(work, "b", "b", 1).unwrap_err().code, "grant_spent");
        assert_eq!(
            work.accept(Some("e"), exam.clone(), BTreeMap::new(), Named::new(), 6, 100).unwrap_err().code,
            "grant_spent"
        );
        let decision = work.accept(Some("e"), exam, BTreeMap::new(), Named::new(), 5, 100);
        take(work, decision).unwrap();
        grant(work, u64::MAX, u64::MAX, 101);
        assert_eq!(accept(work, "b", "b", 1).unwrap_err().code, "grant_spent", "all of it is kept");
        grant(work, 20, 6, 101);
        assert_eq!(work.arm("r1", "main", "o".into(), 15, 100).unwrap_err().code, "grant_spent", "more is kept now");
        assert!(work.arm("r2", "main", "o".into(), 5, 100).is_ok());
    }

    #[test]
    fn a_run_closes_after_its_launches_and_takes_none_after_a_stop() {
        let work = &mut Work::default();
        accept(work, "a", "a", 0).unwrap();
        for (order, expected) in [("o", Ok(())), ("o", Ok(())), ("p", Err("launch_conflict"))] {
            let decision = work.arm("r1", "main", order.into(), 0, 100);
            assert_eq!(take(work, decision).map_err(|e| e.code), expected);
        }
        let decision = work.stop("r1");
        take(work, decision).unwrap();
        assert_eq!(work.arm("r1", "second", "o".into(), 0, 100).unwrap_err().code, "run_closed");
        assert_eq!(work.finish("r1", end(Outcome::Stopped)).unwrap_err().code, "run_open");
        let ended =
            Event::LaunchEnded { run: "r1".into(), launch: "main".into(), reason: "stopped".into(), usd_micro: 0 };
        work.apply(ended.clone(), "agent", 7).unwrap();
        let decision = work.finish("r1", end(Outcome::Stopped));
        take(work, decision).unwrap();
        assert_eq!(work.finish("r1", end(Outcome::Succeeded)).unwrap_err().code, "run_closed");
        assert!(work.apply(ended, "agent", 7).is_none(), "nothing happens in a run that has ended");
    }
}
