//! Exams, policies, allowances, verdicts and Lines. Only the judge writes this history.

use crate::error::{Result, StackError};
use crate::hash::digest;
use crate::ledger::State;
use crate::spec::{Exam, Id, Policy, Recipe, Record, Submit};
use crate::verdict::{
    debit, first_allowance, level, size, verdict, Accepted, Arm, Evidence, Outcome, Verdict, LEAST_LEVEL_PPB,
    MOST_ITEMS,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// `seed_commit` is the SHA-256 of the seed that orders or makes the items.
    ExamSealed { exam: Id, body: Exam, seed_commit: Id },
    /// Makes its Line, or gives the Line new rules.
    PolicySealed { policy: Id, body: Box<Policy> },
    /// Written before any item is shown: the charge is taken and the items are used from here on.
    /// `next` is where the pool's generator goes on.
    ExamOpened {
        run: String,
        policy: Id,
        revision: u64,
        candidate: Box<Recipe>,
        level_ppb: u64,
        draw: Vec<Vec<Id>>,
        next: u64,
    },
    VerdictRecorded {
        run: String,
        verdict: Box<Verdict>,
        evidence: Id,
        best: Accepted,
        candidate: Accepted,
        /// By the name of the version, what [`Arm::used`] says.
        #[serde(default, skip_serializing_if = "Record::is_empty")]
        used: Record,
    },
    /// `revision` is the Line's new one.
    LineMoved { line: String, revision: u64, best: usize, serving: usize, why: Why },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The candidate of this run passed and is the Line's newest version.
    Kept(String),
    /// The best version missed its own record twice in a row, or failed its audit.
    Struck,
    Reverted,
}

/// One version of a Line.
#[derive(Debug, Clone, Serialize)]
pub struct Version {
    pub recipe: Recipe,
    /// The run whose exam it passed. The anchor has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// The version it beat.
    pub beat: usize,
    /// Whether its family has the allowance that keeping it earned. It loses that when the version is struck.
    pub earned: bool,
    /// Whether an audit of it came to a verdict. The anchor needs none.
    pub audited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepted: Option<Accepted>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub policy: Id,
    pub revision: u64,
    /// The first is the anchor.
    pub versions: Vec<Version>,
    pub best: usize,
    pub serving: usize,
    /// Whether the last verdict found that the best version misses its record.
    pub drifted: bool,
    /// How many versions there were when an audit last passed.
    pub audited: usize,
}

impl Line {
    /// How many versions it has kept since an audit passed, if its best one needs an audit before the next exam.
    fn due(&self, policy: &Policy) -> Option<usize> {
        let kept = self.versions.len() - self.audited;
        policy.audit_every.filter(|every| !self.versions[self.best].audited && kept >= *every as usize).map(|_| kept)
    }
}

/// What Lines that answer the same question share.
#[derive(Debug, Clone, Serialize)]
pub struct Family {
    pub alpha_ppb: u64,
    pub bet_ppm: u64,
    pub allowance_ppb: u64,
    pub main: Option<String>,
    pub attempts: u64,
    /// The run whose exam has no verdict yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
}

/// One exam taken or being taken.
#[derive(Debug, Clone, Serialize)]
pub struct Sitting {
    pub policy: Id,
    /// Which exam of its family this is, counted from 1.
    pub attempt: u64,
    /// 0 for an audit, whose candidate is the best version and whose best version is the anchor.
    pub level_ppb: u64,
    pub candidate: Recipe,
    /// Whether its Line was the family's main one when the exam began.
    pub main: bool,
    /// The Line as it stood when the exam began.
    pub revision: u64,
    pub best: Recipe,
    /// The number of the best version when the exam began, which is the one that an audit is about.
    pub version: usize,
    /// Whether the verdict says something of the Line: it is not void, and the Line had not moved or got new rules since.
    pub counted: bool,
    #[serde(skip)]
    best_accepted: Option<Accepted>,
    #[serde(skip)]
    draw: Vec<Vec<Id>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<Verdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Id>,
    /// What the best version and the candidate scored.
    #[serde(skip)]
    pub scored: Option<[Accepted; 2]>,
    #[serde(skip)]
    pub used: Record,
}

/// What the two versions of an exam are called, or those of an audit.
pub fn names(audit: bool) -> [&'static str; 2] {
    [["best", "candidate"], ["anchor", "best"]][usize::from(audit)]
}

/// What the next exam of a Line would be. It holds until something else happens in the family.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Terms {
    pub policy: Id,
    pub revision: u64,
    pub attempt: u64,
    pub level_ppb: u64,
    pub rounds: u64,
    pub round_items: u64,
}

#[derive(Debug)]
pub struct Sealed {
    pub exam: Exam,
    pub seed_commit: Id,
    pub next: u64,
}

#[derive(Debug, Default)]
pub struct Judge {
    pub exams: BTreeMap<Id, Sealed>,
    pub policies: BTreeMap<Id, Policy>,
    pub lines: BTreeMap<String, Line>,
    pub families: BTreeMap<String, Family>,
    pub sittings: BTreeMap<String, Sitting>,
    /// Every item ever drawn, whatever its exam.
    pub used: HashSet<Id>,
}

impl State for Judge {
    type Event = Event;

    fn apply(&mut self, event: Event, _by: &str, _at: u64) -> Option<()> {
        match event {
            Event::ExamSealed { exam, body, seed_commit } => {
                self.exams.insert(exam, Sealed { exam: body, seed_commit, next: 0 });
            }
            Event::PolicySealed { policy, body } => {
                let family = self.families.entry(body.family.clone()).or_insert(Family {
                    alpha_ppb: body.alpha_ppb,
                    bet_ppm: body.bet_ppm,
                    allowance_ppb: first_allowance(body.alpha_ppb),
                    main: None,
                    attempts: 0,
                    open: None,
                });
                if body.main {
                    family.main = Some(body.line.clone());
                } else if family.main.as_ref() == Some(&body.line) {
                    family.main = None;
                }
                let recipe = body.anchor.clone();
                let anchor = Version { recipe, run: None, beat: 0, earned: false, audited: true, accepted: None };
                match self.lines.get_mut(&body.line) {
                    Some(line) => {
                        line.policy = policy.clone();
                        line.versions[0] = anchor;
                        line.revision += 1;
                    }
                    None => {
                        let line = Line {
                            policy: policy.clone(),
                            revision: 1,
                            versions: vec![anchor],
                            best: 0,
                            serving: 0,
                            drifted: false,
                            audited: 1,
                        };
                        self.lines.insert(body.line.clone(), line);
                    }
                }
                self.policies.insert(policy, *body);
            }
            Event::ExamOpened { run, policy, revision, candidate, level_ppb, draw, next } => {
                let body = self.policies.get(&policy)?;
                let line = self.lines.get(&body.line)?;
                let family = self.families.get_mut(&body.family)?;
                family.allowance_ppb = family.allowance_ppb.checked_sub(debit(level_ppb))?;
                family.attempts += 1;
                family.open = Some(run.clone());
                self.exams.get_mut(&body.exam)?.next = next;
                self.used.extend(draw.iter().flatten().cloned());
                let rival = line.versions.get(if level_ppb == 0 { 0 } else { line.best })?;
                let sitting = Sitting {
                    policy,
                    attempt: family.attempts,
                    level_ppb,
                    candidate: *candidate,
                    main: family.main.as_ref() == Some(&body.line),
                    revision,
                    best: rival.recipe.clone(),
                    version: line.best,
                    counted: false,
                    best_accepted: rival.accepted.clone(),
                    draw,
                    verdict: None,
                    evidence: None,
                    scored: None,
                    used: Record::new(),
                };
                self.sittings.insert(run, sitting);
            }
            Event::VerdictRecorded { run, verdict, evidence, best, candidate, used } => {
                let sitting = self.sittings.get_mut(&run)?;
                let policy = self.policies.get(&sitting.policy)?;
                let family = self.families.get_mut(&policy.family)?;
                let line = self.lines.get_mut(&policy.line)?;
                family.open = None;
                if line.revision == sitting.revision {
                    let (audit, void) = (sitting.level_ppb == 0, verdict.outcome == Outcome::Void);
                    sitting.counted = !void;
                    let drifted = verdict.reason == "best_drifted";
                    line.drifted = if audit { line.drifted } else { drifted };
                    line.versions.get_mut(line.best)?.audited |= audit && !void;
                    if audit && verdict.outcome == Outcome::Pass {
                        line.audited = line.versions.len();
                    }
                    let version = line.versions.get_mut(if audit { 0 } else { line.best })?;
                    let same = version.accepted.as_ref().is_some_and(|accepted| accepted.key == best.key);
                    if !void && !same {
                        version.accepted = Some(best.clone());
                    } else if audit && drifted {
                        version.accepted = None;
                    }
                }
                (sitting.verdict, sitting.evidence, sitting.scored, sitting.used) =
                    (Some(*verdict), Some(evidence), Some([best, candidate]), used);
            }
            Event::LineMoved { line, revision, best, serving, why } => {
                let line = self.lines.get_mut(&line)?;
                match why {
                    Why::Kept(run) => {
                        let kept = self.sittings.get(&run)?;
                        let (recipe, earned) = (kept.candidate.clone(), kept.main);
                        let accepted = kept.scored.as_ref().map(|[_, candidate]| candidate.clone());
                        if earned {
                            let family = self.families.get_mut(&self.policies.get(&line.policy)?.family)?;
                            family.allowance_ppb += debit(kept.level_ppb) + family.alpha_ppb;
                        }
                        let (run, beat) = (Some(run), line.best);
                        line.versions.push(Version { recipe, run, beat, earned, audited: false, accepted });
                    }
                    Why::Struck => {
                        let policy = self.policies.get(&line.policy)?;
                        let family = self.families.get_mut(&policy.family)?;
                        if line.best == 0 {
                            line.versions[0].accepted = None;
                        } else if std::mem::take(&mut line.versions.get_mut(line.best)?.earned) {
                            family.allowance_ppb = family.allowance_ppb.saturating_sub(family.alpha_ppb);
                        }
                    }
                    Why::Reverted => {}
                }
                line.versions.get(best).and(line.versions.get(serving))?;
                (line.revision, line.best, line.serving, line.drifted) = (revision, best, serving, false);
            }
        }
        Some(())
    }
}

/// The level, the rounds and the items in each of an exam at this allowance, unless that is spent.
fn exam_at(policy: &Policy, allowance_ppb: u64) -> Option<(u64, u64, u64)> {
    let level_ppb = level(allowance_ppb, policy.bet_ppm);
    let (rounds, items) = size(policy, level_ppb.max(LEAST_LEVEL_PPB));
    (level_ppb >= LEAST_LEVEL_PPB && rounds * items <= MOST_ITEMS).then_some((level_ppb, rounds, items))
}

type Decision<T> = Result<(Vec<Event>, T)>;

impl Judge {
    pub fn line(&self, line: &str) -> Result<&Line> {
        self.lines.get(line).ok_or_else(|| StackError::new("line_unknown", format!("there is no Line {line}")))
    }

    /// Seal an exam. The name says nothing about its items, and sealing it again changes nothing.
    pub fn seal_exam(&self, exam: Exam, seed_commit: Id) -> Decision<Id> {
        if exam.load.concurrency == 0 {
            return Err(StackError::new("exam_invalid", "load.concurrency must be above 0"));
        }
        let id = digest(&exam)?;
        let known = self.exams.contains_key(&id);
        let event = Event::ExamSealed { exam: id.clone(), body: exam, seed_commit };
        Ok((if known { vec![] } else { vec![event] }, id))
    }

    pub fn seal_policy(&self, policy: Policy) -> Decision<Id> {
        policy.check()?;
        let invalid = |why: String| Err(StackError::new("policy_invalid", why));
        if !self.exams.contains_key(&policy.exam) {
            return invalid(format!("there is no sealed exam {}", policy.exam));
        }
        if let Some(family) = self.families.get(&policy.family) {
            if (family.alpha_ppb, family.bet_ppm) != (policy.alpha_ppb, policy.bet_ppm) {
                return invalid(format!(
                    "the family {} already has alpha_ppb {} and bet_ppm {}",
                    policy.family, family.alpha_ppb, family.bet_ppm
                ));
            }
            if let Some(main) = family.main.as_ref().filter(|main| policy.main && **main != policy.line) {
                return invalid(format!("{main} is already the main Line of the family {}", policy.family));
            }
        }
        if let Some(line) = self.lines.get(&policy.line) {
            let family = &self.policies[&line.policy].family;
            if *family != policy.family {
                return invalid(format!("the Line {} belongs to the family {family}", policy.line));
            }
        }
        let id = digest(&policy)?;
        let known = self.lines.get(&policy.line).is_some_and(|line| line.policy == id);
        let event = Event::PolicySealed { policy: id.clone(), body: Box::new(policy) };
        Ok((if known { vec![] } else { vec![event] }, id))
    }

    /// The recipe that the one of `submit` competes with. An audit is of the best version and no other.
    pub fn rival(&self, submit: &Submit) -> Result<&Recipe> {
        let (line, audit) = (self.line(&submit.line)?, submit.audit.is_some());
        if audit && line.versions[line.best].recipe != submit.recipe {
            return Err(StackError::new("terms_changed", format!("{} has another best version now", submit.line)));
        }
        Ok(&line.versions[if audit { 0 } else { line.best }].recipe)
    }

    /// The next exam of the Line `name`, or its audit, or why there cannot be one now. An audit has the size of the
    /// family's first exam, however many have failed since.
    pub fn terms(&self, name: &str, audit: bool) -> Result<Terms> {
        let line = self.line(name)?;
        let policy = &self.policies[&line.policy];
        let family = &self.families[&policy.family];
        if audit && line.versions[line.best].audited {
            let why = format!("version {} of {name} is the anchor or has had its audit", line.best);
            return Err(StackError::new("audited", why).hint(format!("stack why {name} shows what it found")));
        }
        if let Some(run) = &family.open {
            let busy = format!("the family {} is taking the exam of {run}", policy.family);
            return Err(StackError { retryable: true, ..StackError::new("family_busy", busy) });
        }
        if let Some(kept) = line.due(policy).filter(|_| !audit) {
            let why = format!("{name} has kept {kept} versions since an audit passed");
            return Err(StackError::new("audit_due", why).hint(format!("run stack audit {name}, then submit again")));
        }
        let allowance = if audit { first_allowance(family.alpha_ppb) } else { family.allowance_ppb };
        let (level_ppb, rounds, round_items) = exam_at(policy, allowance).ok_or_else(|| {
            StackError::new(
                "allowance_spent",
                format!("the family {} has failed too often to learn anything from another exam", policy.family),
            )
            .hint("the owner may seal a policy for a new family, which is a new question")
        })?;
        let (policy, revision, level_ppb) = (line.policy.clone(), line.revision, if audit { 0 } else { level_ppb });
        Ok(Terms { policy, revision, attempt: family.attempts + 1, level_ppb, rounds, round_items })
    }

    /// How many exams the Line `name` can take from now on while none passes, a thousand at most, and how many questions each
    /// takes. An audit that is due comes before the first one, so that has its questions too, unless one that counts has
    /// drawn them. Once one takes too many, so do all after it: the last one tells whether all can be taken.
    pub fn to_come(&self, name: &str) -> Result<(usize, impl Iterator<Item = u64> + '_)> {
        let line = self.line(name)?;
        let policy = &self.policies[&line.policy];
        let Family { allowance_ppb: mut left, open, .. } = self.families[&policy.family].clone();
        let begun = open.map(|run| &self.sittings[&run]).is_some_and(|sitting| {
            (sitting.level_ppb, sitting.revision) == (0, line.revision) && self.policies[&sitting.policy].line == name
        });
        let due = line.due(policy).is_some() && !begun;
        let mut audit = exam_at(policy, first_allowance(policy.alpha_ppb)).filter(|_| due);
        let next = || {
            let (allowance, level_ppb) = (left, level(left, policy.bet_ppm));
            left -= debit(level_ppb);
            (level_ppb >= LEAST_LEVEL_PPB).then_some(allowance)
        };
        let allowances: Vec<u64> = std::iter::from_fn(next).take(1000).collect();
        let fits = |allowance: &u64| exam_at(policy, *allowance).is_some();
        let all = allowances.last().is_none_or(fits);
        let count = if all { allowances.len() } else { allowances.partition_point(fits) };
        let sizes = allowances.into_iter().take(count).filter_map(|allowance| exam_at(policy, allowance));
        let whole = |(_, rounds, round_items): (u64, u64, u64)| rounds * round_items;
        Ok((count, sizes.map(move |exam| whole(exam) + audit.take().map_or(0, whole))))
    }

    /// Charge the family and use up `draw`. Nothing of it may have been shown before this is written.
    pub fn open(&self, run: &str, terms: &Terms, candidate: Recipe, draw: Vec<Vec<Id>>, next: u64) -> Decision<()> {
        if self.sittings.contains_key(run) {
            return Err(StackError::new("exam_open", format!("{run} has had its exam")));
        }
        if self.terms(&self.policies[&terms.policy].line, terms.level_ppb == 0)? != *terms {
            let changed =
                StackError::new("terms_changed", "the family or its Line has moved on since this exam was planned");
            return Err(StackError { retryable: true, ..changed });
        }
        let mut seen = HashSet::new();
        let fresh = draw.iter().flatten().all(|item| !self.used.contains(item) && seen.insert(item));
        if !fresh
            || draw.len() as u64 != terms.rounds
            || draw.iter().any(|round| round.len() as u64 != terms.round_items)
        {
            return Err(StackError::new(
                "draw_invalid",
                "a draw holds the planned number of items, none of them ever drawn before",
            ));
        }
        let (policy, revision, level_ppb) = (terms.policy.clone(), terms.revision, terms.level_ppb);
        let event = Event::ExamOpened {
            run: run.into(),
            policy,
            revision,
            candidate: Box::new(candidate),
            level_ppb,
            draw,
            next,
        };
        Ok((vec![event], ()))
    }

    /// The evidence of an open exam before anything was measured.
    pub fn blank(&self, run: &str) -> Result<Evidence> {
        let sitting = self.sittings.get(run).filter(|s| s.verdict.is_none());
        let sitting = sitting.ok_or_else(|| StackError::new("exam_closed", format!("{run} has no open exam")))?;
        let policy = self.policies[&sitting.policy].clone();
        let arm = |recipe: &Recipe| {
            Ok(Arm { recipe: digest(recipe)?, record: BTreeMap::new(), verified: false, rounds: Vec::new() })
        };
        Ok(Evidence {
            attempt: sitting.attempt,
            level_ppb: sitting.level_ppb,
            draw: sitting.draw.clone(),
            best: arm(&sitting.best)?,
            candidate: arm(&sitting.candidate)?,
            accepted: sitting.best_accepted.clone(),
            fault: None,
            policy,
        })
    }

    /// Close the exam of `run` with the verdict on `evidence`, and move the Line if that follows from it.
    pub fn record(&self, run: &str, evidence: &Evidence) -> Decision<Verdict> {
        let mut blank = self.blank(run)?;
        for (blank, arm) in [(&mut blank.best, &evidence.best), (&mut blank.candidate, &evidence.candidate)] {
            (blank.record, blank.verified, blank.rounds) = (arm.record.clone(), arm.verified, arm.rounds.clone());
        }
        blank.fault.clone_from(&evidence.fault);
        if blank != *evidence {
            return Err(StackError::new("evidence_invalid", format!("this is not evidence of the exam of {run}")));
        }
        let (sitting, policy, metric) = (&self.sittings[run], &evidence.policy, evidence.policy.goal.metric);
        let line = &self.lines[&policy.line];
        let verdict = verdict(evidence)?;
        let sides = names(sitting.level_ppb == 0).into_iter().zip([&evidence.best, &evidence.candidate]);
        let mut events = vec![Event::VerdictRecorded {
            run: run.into(),
            verdict: verdict.clone().into(),
            evidence: digest(evidence)?,
            best: evidence.best.accepted(metric, &evidence.draw)?,
            candidate: evidence.candidate.accepted(metric, &evidence.draw)?,
            used: sides.filter_map(|(name, arm)| Some((name.into(), arm.used()?))).collect(),
        }];
        let mut to = |best: usize, serving: usize, why: Why| {
            let (line, revision) = (policy.line.clone(), line.revision + 1);
            events.push(Event::LineMoved { line, revision, best, serving, why });
        };
        if line.revision == sitting.revision {
            let audit = sitting.level_ppb == 0;
            let lost =
                if audit { verdict.outcome == Outcome::Fail } else { line.drifted && verdict.reason == "best_drifted" };
            if verdict.outcome == Outcome::Pass && !audit {
                to(line.versions.len(), line.versions.len(), Why::Kept(run.into()));
            } else if lost {
                let beaten = line.versions[line.best].beat;
                to(beaten, if line.serving == line.best { beaten } else { line.serving }, Why::Struck);
            }
        }
        Ok((events, verdict))
    }

    /// Serve an earlier version again and, if `best` is set, also let candidates compete with it.
    pub fn revert(&self, name: &str, version: usize, best: bool) -> Decision<()> {
        let line = self.line(name)?;
        if version >= line.versions.len() {
            return Err(StackError::new(
                "version_unknown",
                format!("{name} has the versions 0 to {}", line.versions.len() - 1),
            ));
        }
        let best = if best { version } else { line.best };
        let event = Event::LineMoved {
            line: name.into(),
            revision: line.revision + 1,
            best,
            serving: version,
            why: Why::Reverted,
        };
        Ok((vec![event], ()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verdict::Row;
    use serde_json::{from_value, json};

    fn recipe(name: &str) -> Recipe {
        from_value(json!({ "weights": name, "engine": { "adapter": "fake" } })).unwrap()
    }

    fn take<T>(judge: &mut Judge, decision: Decision<T>) -> Result<T> {
        let (events, answer) = decision?;
        events.into_iter().for_each(|event| judge.apply(event, "judge", 7).unwrap());
        Ok(answer)
    }

    fn policy(judge: &mut Judge, line: &str, main: bool, change: serde_json::Value) -> Result<Id> {
        let exam = from_value(json!({ "pool": { "items": "p" }, "scorer": "exact" })).unwrap();
        let decision = judge.seal_exam(exam, "seed".into());
        let exam = take(judge, decision)?;
        let mut body = json!({
            "line": line, "family": "f", "main": main, "exam": exam, "anchor": recipe("v0"),
            "place": { "backend": "local", "max_seconds": 60 }, "goal": { "metric": "good", "min_effect_ppm": 50_000 },
            "free": ["subject.weights"], "alpha_ppb": 50_000_000, "bet_ppm": 100_000, "disagree_ppm": 100_000,
            "rounds": 1, "round_items": 1, "drift": { "z_milli": 3290, "speed_ppm": 100_000 },
        });
        body.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        let decision = judge.seal_policy(from_value(body).unwrap());
        take(judge, decision)
    }

    fn open(judge: &mut Judge, run: &str, line: &str) -> Result<()> {
        open_for(judge, run, line, recipe(run), false)
    }

    fn open_for(judge: &mut Judge, run: &str, line: &str, candidate: Recipe, audit: bool) -> Result<()> {
        let terms = judge.terms(line, audit)?;
        let item = |round, i| digest(&json!([judge.used.len(), round, i])).unwrap();
        let draw = (0..terms.rounds).map(|r| (0..terms.round_items).map(|i| item(r, i)).collect()).collect();
        let decision = judge.open(run, &terms, candidate, draw, 0);
        take(judge, decision)
    }

    /// The audit of the Line `main`, with the anchor at `anchor` percent and the best version at `best`.
    fn audit(judge: &mut Judge, run: &str, anchor: usize, best: usize) -> Result<Verdict> {
        let line = &judge.lines["main"];
        let recipe = line.versions[line.best].recipe.clone();
        open_for(judge, run, "main", recipe, true)?;
        let decision = judge.record(run, &evidence(judge, run, anchor, best));
        take(judge, decision)
    }

    /// Evidence in which the best version gets `best` percent of the items and the candidate `candidate`.
    fn evidence(judge: &Judge, run: &str, best: usize, candidate: usize) -> Evidence {
        let mut e = judge.blank(run).unwrap();
        for (arm, percent) in [(&mut e.best, best), (&mut e.candidate, candidate)] {
            let row = |(i, item): (usize, &Id)| Row {
                item: item.clone(),
                sent_us: 0,
                first_us: Some(1),
                ended_us: 2,
                tokens_out: 1,
                calls: None,
                correct: i % 100 < percent,
                on_time: true,
                intact: true,
            };
            arm.rounds = e.draw.iter().map(|items| items.iter().enumerate().map(row).collect()).collect();
            arm.verified = true;
        }
        e
    }

    fn sit(judge: &mut Judge, run: &str, line: &str, best: usize, candidate: usize) -> Verdict {
        open(judge, run, line).unwrap();
        let decision = judge.record(run, &evidence(judge, run, best, candidate));
        take(judge, decision).unwrap()
    }

    fn allowance(judge: &Judge) -> u64 {
        judge.families["f"].allowance_ppb
    }

    #[test]
    fn a_pass_moves_the_line_and_only_the_main_line_earns() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        policy(judge, "fork", false, json!({})).unwrap();
        let before = allowance(judge);
        assert_eq!(sit(judge, "r1", "main", 60, 80).outcome, Outcome::Pass);
        assert_eq!((allowance(judge), judge.lines["main"].best), (before + 50_000_000, 1));
        let record = judge.lines["main"].versions[1].accepted.clone().unwrap();
        assert_eq!(record.items, judge.used.len() as u64);
        assert!(record.good * 100 >= record.items * 80, "the record is the candidate's own");
        let (before, charge) = (allowance(judge), debit(judge.terms("fork", false).unwrap().level_ppb));
        assert_eq!(sit(judge, "r2", "fork", 60, 80).outcome, Outcome::Pass);
        assert_eq!((allowance(judge), judge.lines["fork"].best), (before - charge, 1));
        assert_eq!(sit(judge, "r3", "main", 80, 80).reason, "no_gain_shown");
        assert_eq!((judge.lines["main"].best, judge.families["f"].attempts), (1, 3));
    }

    #[test]
    fn a_verdict_has_what_was_used_only_if_an_engine_told_it() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        open(judge, "r1", "main").unwrap();
        let mut taken = evidence(judge, "r1", 60, 80);
        let written = |judge: &Judge, taken: &Evidence| json!(judge.record("r1", taken).unwrap().0[0]);
        let silent = written(judge, &taken);
        assert!(silent.get("used").is_none(), "as in every history of before");
        assert_eq!(json!(from_value::<Event>(silent.clone()).unwrap()), silent);
        taken.candidate.rounds.iter_mut().flatten().for_each(|row| row.calls = Some(2));
        let items = taken.draw[0].len();
        assert_eq!(written(judge, &taken)["used"], json!({ "candidate": { "calls": 2 * items, "tokens": items } }));
    }

    #[test]
    fn one_exam_at_a_time_and_no_item_twice() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        policy(judge, "fork", false, json!({})).unwrap();
        let early = judge.terms("fork", false).unwrap();
        open(judge, "r1", "main").unwrap();
        assert_eq!(judge.terms("fork", false).unwrap_err().code, "family_busy");
        let shown = judge.sittings["r1"].draw.clone();
        let decision = judge.record("r1", &evidence(judge, "r1", 60, 60));
        take(judge, decision).unwrap();
        assert_eq!(judge.open("r2", &early, recipe("r2"), shown.clone(), 0).unwrap_err().code, "terms_changed");
        let terms = judge.terms("fork", false).unwrap();
        let mut draw = vec![(0..terms.round_items).map(|i| format!("new-{i}")).collect::<Vec<_>>()];
        assert!(judge.open("r2", &terms, recipe("r2"), draw.clone(), 0).is_ok());
        draw[0][0].clone_from(&shown[0][0]);
        assert_eq!(judge.open("r2", &terms, recipe("r2"), draw.clone(), 0).unwrap_err().code, "draw_invalid");
        draw[0][0] = draw[0][1].clone();
        assert_eq!(judge.open("r2", &terms, recipe("r2"), draw, 0).unwrap_err().code, "draw_invalid");
        assert_eq!(judge.open("r1", &terms, recipe("r1"), vec![], 0).unwrap_err().code, "exam_open");
    }

    #[test]
    fn a_broken_exam_stays_charged_and_a_moved_line_is_not_moved_by_a_late_pass() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        let before = allowance(judge);
        open(judge, "r1", "main").unwrap();
        let lost = Evidence { fault: Some("interrupted".into()), ..judge.blank("r1").unwrap() };
        let decision = judge.record("r1", &lost);
        assert_eq!(take(judge, decision).unwrap().outcome, Outcome::Void);
        assert!(allowance(judge) < before && judge.lines["main"].versions[0].accepted.is_none());
        sit(judge, "r2", "main", 60, 80);
        open(judge, "r3", "main").unwrap();
        let decision = judge.revert("main", 0, true);
        take(judge, decision).unwrap();
        let decision = judge.record("r3", &evidence(judge, "r3", 80, 99));
        assert_eq!(take(judge, decision).unwrap().outcome, Outcome::Pass);
        assert_eq!((judge.lines["main"].best, judge.lines["main"].versions.len()), (0, 2));
        assert_eq!(judge.record("r3", &lost).unwrap_err().code, "exam_closed");
        assert_eq!(judge.revert("main", 9, true).unwrap_err().code, "version_unknown");
    }

    #[test]
    fn new_rules_during_an_exam_neither_block_the_family_nor_let_the_old_exam_move_the_line() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        open(judge, "r1", "main").unwrap();
        let taken = evidence(judge, "r1", 60, 80);
        policy(judge, "main", true, json!({ "anchor": recipe("new") })).unwrap();
        let decision = judge.record("r1", &taken);
        assert_eq!(take(judge, decision).unwrap().outcome, Outcome::Pass);
        let line = &judge.lines["main"];
        assert_eq!((line.best, line.versions.len(), line.versions[0].accepted.is_none()), (0, 1, true));
        assert_eq!(sit(judge, "r2", "main", 60, 80).outcome, Outcome::Pass);
    }

    #[test]
    fn a_line_made_main_during_its_exam_earns_nothing_for_it() {
        let judge = &mut Judge::default();
        policy(judge, "fork", false, json!({})).unwrap();
        open(judge, "r1", "fork").unwrap();
        let (taken, before) = (evidence(judge, "r1", 60, 80), allowance(judge));
        policy(judge, "fork", true, json!({})).unwrap();
        let decision = judge.record("r1", &taken);
        assert_eq!(take(judge, decision).unwrap().outcome, Outcome::Pass);
        assert_eq!((allowance(judge), judge.lines["fork"].best), (before, 0));
    }

    #[test]
    fn an_exam_that_broke_off_never_counts_against_the_best_version() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        sit(judge, "r1", "main", 60, 80);
        for run in ["r2", "r3"] {
            open(judge, run, "main").unwrap();
            let e = Evidence { fault: Some("best_drifted".into()), ..judge.blank(run).unwrap() };
            let decision = judge.record(run, &e);
            assert_eq!(take(judge, decision).unwrap().reason, "broken_off");
        }
        assert_eq!(judge.lines["main"].best, 1);
    }

    #[test]
    fn a_record_made_under_other_conditions_is_replaced_and_not_kept_for_ever() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        sit(judge, "r1", "main", 60, 60);
        for (run, build, best) in [("r2", "2", 30), ("r3", "2", 60)] {
            open(judge, run, "main").unwrap();
            let mut e = evidence(judge, run, best, best);
            for arm in [&mut e.best, &mut e.candidate] {
                arm.record.insert("engine.build".into(), build.into());
            }
            let decision = judge.record(run, &e);
            let reason = take(judge, decision).unwrap().reason;
            assert_eq!(reason, if run == "r2" { "no_gain_shown" } else { "best_drifted" });
        }
    }

    #[test]
    fn evidence_of_another_exam_is_refused() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        open(judge, "r1", "main").unwrap();
        let changed = |change: &dyn Fn(&mut Evidence)| {
            let mut e = evidence(judge, "r1", 60, 80);
            change(&mut e);
            judge.record("r1", &e).err().map(|e| e.code)
        };
        assert_eq!(changed(&|_| {}), None);
        for change in [
            (&|e: &mut Evidence| e.level_ppb *= 2) as &dyn Fn(&mut Evidence),
            &|e| _ = e.draw[0].pop(),
            &|e| e.candidate.recipe = "x".into(),
            &|e| e.policy.goal.min_effect_ppm += 1,
            &|e| e.accepted = Some(Accepted { key: "k".into(), items: 1, good: 1, rounds: vec![1] }),
        ] {
            assert_eq!(changed(change), Some("evidence_invalid"));
        }
    }

    #[test]
    fn a_best_version_that_misses_its_record_twice_gives_way_and_its_allowance_with_it() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        sit(judge, "r1", "main", 60, 80);
        assert_eq!(sit(judge, "r2", "main", 40, 90).reason, "best_drifted");
        assert_eq!(judge.lines["main"].best, 1);
        let before = allowance(judge);
        assert_eq!(sit(judge, "r3", "main", 40, 90).reason, "best_drifted");
        assert!(allowance(judge) + 50_000_000 < before);
        assert_eq!((judge.lines["main"].best, judge.lines["main"].serving), (0, 0));
        sit(judge, "r4", "main", 20, 20);
        assert_eq!(sit(judge, "r5", "main", 20, 20).reason, "best_drifted");
        assert!(judge.lines["main"].versions[0].accepted.is_none(), "the anchor stays and is measured anew");
        assert_eq!(sit(judge, "r6", "main", 20, 20).reason, "no_gain_shown");
    }

    #[test]
    fn what_a_version_earned_is_taken_back_once() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        sit(judge, "r1", "main", 60, 80);
        sit(judge, "r2", "main", 40, 90);
        sit(judge, "r3", "main", 40, 90);
        let decision = judge.revert("main", 1, true);
        take(judge, decision).unwrap();
        for run in ["r4", "r5"] {
            let after = allowance(judge) - debit(judge.terms("main", false).unwrap().level_ppb);
            assert_eq!(sit(judge, run, "main", 40, 90).reason, "best_drifted");
            assert_eq!(allowance(judge), after, "{run} costs its charge and no more");
        }
        assert_eq!(judge.lines["main"].best, 0);
    }

    #[test]
    fn a_best_version_no_better_than_the_anchor_gives_way_until_one_is_or_the_anchor_is_left() {
        let code = |judge: &Judge| judge.terms("main", false).err().map(|e| e.code);
        for (second, best_at_the_end, earned_at_the_end) in [(80, 1, 1), (60, 0, 0)] {
            let judge = &mut Judge::default();
            policy(judge, "main", true, json!({ "audit_every": 2 })).unwrap();
            assert_eq!(audit(judge, "r0", 60, 60).unwrap_err().code, "audited", "the anchor against itself");
            sit(judge, "r1", "main", 60, 80);
            assert_eq!(code(judge), None, "one keep is fewer than two");
            sit(judge, "r2", "main", 80, 99);
            assert_eq!(code(judge), Some("audit_due"));
            let earned = allowance(judge);
            assert_eq!(audit(judge, "r3", 60, 60).unwrap().reason, "no_gain_shown");
            let line = &judge.lines["main"];
            assert_eq!((line.best, line.serving, allowance(judge)), (1, 1, earned - 50_000_000));
            assert_eq!(code(judge), Some("audit_due"), "no audit has passed yet");
            audit(judge, "r4", 60, second).unwrap();
            assert_eq!((judge.lines["main"].best, code(judge)), (best_at_the_end, None));
            assert_eq!(allowance(judge), earned - (2 - earned_at_the_end) * 50_000_000);
            assert_eq!(audit(judge, "r5", 60, 80).unwrap_err().code, "audited");
        }
    }

    #[test]
    fn a_version_that_passed_its_audit_needs_no_other_when_a_later_one_gives_way_to_it() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({ "audit_every": 1 })).unwrap();
        sit(judge, "r1", "main", 60, 80);
        assert_eq!(audit(judge, "r2", 60, 80).unwrap().outcome, Outcome::Pass);
        sit(judge, "r3", "main", 80, 99);
        assert_eq!(audit(judge, "r4", 60, 50).unwrap().outcome, Outcome::Fail);
        assert_eq!((judge.lines["main"].best, judge.terms("main", false).is_ok()), (1, true));
    }

    #[test]
    fn a_void_audit_or_one_of_a_line_that_moved_can_be_repeated() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({ "audit_every": 1 })).unwrap();
        sit(judge, "r1", "main", 60, 80);
        let before = (allowance(judge), judge.lines["main"].revision);
        let best = judge.lines["main"].versions[1].recipe.clone();
        open_for(judge, "r2", "main", best.clone(), true).unwrap();
        let lost = Evidence { fault: Some("interrupted".into()), ..judge.blank("r2").unwrap() };
        let decision = judge.record("r2", &lost);
        assert_eq!(take(judge, decision).unwrap().outcome, Outcome::Void);
        assert_eq!(audit(judge, "r3", 20, 80).unwrap().reason, "best_drifted", "the anchor misses its record");
        assert_eq!((allowance(judge), judge.lines["main"].revision, judge.lines["main"].best), (before.0, before.1, 1));
        open_for(judge, "r3b", "main", best.clone(), true).unwrap();
        let mut broken = evidence(judge, "r3b", 60, 50);
        broken.candidate.verified = false;
        let decision = judge.record("r3b", &broken);
        assert_eq!(
            take(judge, decision).unwrap().outcome,
            Outcome::Void,
            "its machine may have failed, not the version"
        );
        assert_eq!((allowance(judge), judge.lines["main"].revision, judge.lines["main"].best), (before.0, before.1, 1));
        open_for(judge, "r4", "main", best, true).unwrap();
        let taken = evidence(judge, "r4", 60, 50);
        let decision = judge.revert("main", 1, true);
        take(judge, decision).unwrap();
        let decision = judge.record("r4", &taken);
        assert_eq!(take(judge, decision).unwrap().outcome, Outcome::Fail);
        assert_eq!((judge.lines["main"].best, judge.terms("main", false).unwrap_err().code), (1, "audit_due"));
        assert_eq!(["r2", "r3", "r4"].map(|run| judge.sittings[run].counted), [false; 3]);
        assert_eq!(audit(judge, "r5", 20, 80).unwrap().outcome, Outcome::Pass, "the anchor is measured anew");
    }

    #[test]
    fn an_audit_is_about_the_best_version_even_if_a_later_one_has_the_same_recipe() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({})).unwrap();
        for (run, best) in [("r1", 0), ("r2", 1)] {
            open_for(judge, run, "main", recipe("same"), false).unwrap();
            let decision = judge.record(run, &evidence(judge, run, 60, 80));
            assert_eq!(take(judge, decision).unwrap().outcome, Outcome::Pass);
            let decision = judge.revert("main", best, true);
            take(judge, decision).unwrap();
        }
        assert_eq!(audit(judge, "r3", 60, 80).unwrap().outcome, Outcome::Pass);
        assert_eq!((judge.sittings["r3"].version, judge.sittings["r3"].counted), (1, true));
        assert_eq!([1, 2].map(|n| judge.lines["main"].versions[n].audited), [true, false]);
    }

    #[test]
    fn a_line_without_audits_goes_on_and_one_can_be_taken_when_the_allowance_is_spent() {
        let judge = &mut Judge::default();
        policy(judge, "main", true, json!({ "bet_ppm": 1_000_000 })).unwrap();
        for run in ["r1", "r2", "r3"] {
            sit(judge, run, "main", 60, 80);
            judge.lines.get_mut("main").unwrap().versions.last_mut().unwrap().accepted = None;
        }
        while judge.terms("main", false).is_ok() {
            let run = judge.used.len().to_string();
            sit(judge, &run, "main", 60, 60);
        }
        assert_eq!(judge.terms("main", false).unwrap_err().code, "allowance_spent");
        let spent = allowance(judge);
        assert_eq!(audit(judge, "last", 60, 80).unwrap().outcome, Outcome::Pass);
        assert_eq!(allowance(judge), spent);
    }

    #[test]
    fn a_loop_with_an_example_policy_still_keeps_a_good_version_after_25_that_brought_nothing() {
        let files = [
            include_str!("../examples/extract/policy.json"),
            include_str!("../examples/parity/policy.json"),
            include_str!("../examples/agent/policy.json"),
        ];
        for file in files {
            let judge = &mut Judge::default();
            let example: serde_json::Value = serde_json::from_str(file).unwrap();
            let mut change = json!({ "drift": { "z_milli": 100_000, "speed_ppm": 1 } });
            for name in ["goal", "alpha_ppb", "bet_ppm", "disagree_ppm"] {
                change[name] = example[name].clone();
            }
            policy(judge, "main", true, change).unwrap();
            let effect = example["goal"]["min_effect_ppm"].as_u64().unwrap() as usize / 10_000;
            for n in 1..=25 {
                assert_eq!(sit(judge, &format!("r{n}"), "main", 50, 50).reason, "no_gain_shown");
            }
            assert_eq!(sit(judge, "r26", "main", 50, 50 + effect.max(20)).outcome, Outcome::Pass);
        }
    }

    /// The numbers of the table in `docs/exams.md`.
    #[test]
    fn a_smaller_bet_makes_the_first_exam_longer_and_pays_for_more_of_them() {
        for (bet, first, exams) in [(500_000, 212, 16), (200_000, 277, 45), (100_000, 325, 88), (50_000, 374, 166)] {
            let judge = &mut Judge::default();
            let goal = json!({ "metric": "good", "min_effect_ppm": 100_000 });
            let change = json!({ "goal": goal, "alpha_ppb": 100_000_000, "bet_ppm": bet, "disagree_ppm": 300_000 });
            policy(judge, "main", true, change).unwrap();
            let (count, mut sizes) = judge.to_come("main").unwrap();
            assert_eq!((sizes.next(), count), (Some(first), exams));
            assert_eq!(judge.terms("main", false).unwrap().round_items, first);
        }
    }

    #[test]
    fn a_family_keeps_its_terms_and_its_lines() {
        let judge = &mut Judge::default();
        let id = policy(judge, "main", true, json!({})).unwrap();
        assert_eq!((policy(judge, "main", true, json!({})).unwrap(), judge.lines["main"].revision), (id, 1));
        for change in
            [json!({ "alpha_ppb": 1 }), json!({ "bet_ppm": 1 }), json!({ "exam": "x" }), json!({ "alpha_ppb": 0 })]
        {
            assert_eq!(policy(judge, "main", true, change).unwrap_err().code, "policy_invalid");
        }
        assert_eq!(policy(judge, "main", true, json!({ "family": "g" })).unwrap_err().code, "policy_invalid");
        assert_eq!(policy(judge, "fork", true, json!({})).unwrap_err().code, "policy_invalid");
        policy(judge, "main", true, json!({ "rounds": 2 })).unwrap();
        assert_eq!(judge.lines["main"].revision, 2);
        policy(judge, "bold", true, json!({ "family": "g", "bet_ppm": 1_000_000 })).unwrap();
        while judge.terms("bold", false).is_ok() {
            let run = judge.used.len().to_string();
            sit(judge, &run, "bold", 60, 60);
        }
        assert_eq!(judge.terms("bold", false).unwrap_err().code, "allowance_spent");
    }
}
