//! The keep rule: a pure function of stored evidence, in integers, so that anyone who holds the
//! evidence computes the same bytes.

use crate::error::{Result, StackError};
use crate::hash::digest;
use crate::spec::{Id, Policy, Record};
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub const PPM: u64 = 1_000_000;
pub const PPB: u64 = 1_000_000_000;
/// How long an answer that never came takes: the largest number a record can hold.
const NEVER: u64 = i64::MAX as u64;
/// The most items one exam may show. More would take the arithmetic of a verdict too long.
pub const MOST_ITEMS: u64 = 20_000;
/// Below this level a family's allowance counts as spent.
pub const LEAST_LEVEL_PPB: u64 = 1_000;

/// What a goal is about. `Good` is quality, everything else speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// Answers that were correct, whole and in time.
    Good,
    TtftP50Us,
    TtftP95Us,
    TotalP50Us,
    TotalP95Us,
    /// Good answers per 1000 seconds.
    GoodPerKs,
    /// Output tokens of good answers per 1000 seconds.
    TokensPerKs,
}

/// One request as the judge saw it, times in microseconds since its round began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub item: Id,
    pub sent_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_us: Option<u64>,
    /// When the request was over, whether it was answered, failed or was given up.
    pub ended_us: u64,
    pub tokens_out: u64,
    /// How often a model was asked for it, if the engine says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<u64>,
    pub correct: bool,
    pub on_time: bool,
    /// The answer arrived whole, as the engine itself counted it.
    pub intact: bool,
}

impl Row {
    pub fn good(&self) -> bool {
        self.correct && self.on_time && self.whole()
    }

    /// Whether the answer arrived whole, and its times can be: nothing ends before it began.
    fn whole(&self) -> bool {
        let first = self.first_us.unwrap_or(self.ended_us);
        self.intact && self.sent_us <= first && first <= self.ended_us
    }
}

impl Metric {
    pub const ALL: [Self; 7] = [
        Self::Good,
        Self::TtftP50Us,
        Self::TtftP95Us,
        Self::TotalP50Us,
        Self::TotalP95Us,
        Self::GoodPerKs,
        Self::TokensPerKs,
    ];

    fn lower_is_better(self) -> bool {
        matches!(self, Self::TtftP50Us | Self::TtftP95Us | Self::TotalP50Us | Self::TotalP95Us)
    }

    /// The value over the rows of one round. A request without a whole answer took forever.
    pub fn of(self, rows: &[Row]) -> u64 {
        let percentile = |percent: usize, time: &dyn Fn(&Row) -> Option<u64>| {
            let time = |r: &Row| time(r).filter(|_| r.whole()).map_or(NEVER, |t| t.saturating_sub(r.sent_us));
            let mut times: Vec<u64> = rows.iter().map(time).collect();
            times.sort_unstable();
            times.get((times.len() * percent).div_ceil(100).max(1) - 1).copied().unwrap_or(NEVER)
        };
        let per_ks = |count: u64| {
            let began = rows.iter().map(|r| r.sent_us).min().unwrap_or(0);
            let ended = rows.iter().map(|r| r.ended_us).max().unwrap_or(0);
            (u128::from(count) * 1_000_000_000 / u128::from(ended.saturating_sub(began).max(1))) as u64
        };
        let good = || rows.iter().filter(|r| r.good());
        match self {
            Self::Good => good().count() as u64,
            Self::TtftP50Us => percentile(50, &|r| r.first_us),
            Self::TtftP95Us => percentile(95, &|r| r.first_us),
            Self::TotalP50Us => percentile(50, &|r| Some(r.ended_us)),
            Self::TotalP95Us => percentile(95, &|r| Some(r.ended_us)),
            Self::GoodPerKs => per_ks(good().count() as u64),
            Self::TokensPerKs => per_ks(good().map(|r| r.tokens_out).sum()),
        }
    }

    /// A value as it is told: none for a time that nobody measured.
    pub fn told(value: u64) -> Option<u64> {
        Some(value).filter(|value| *value != NEVER)
    }

    /// Whether `ours` beats `theirs` by at least `effect_ppm`.
    fn beats(self, ours: u64, theirs: u64, effect_ppm: u64) -> bool {
        let (ours, theirs, whole, effect) =
            (u128::from(ours), u128::from(theirs), u128::from(PPM), u128::from(effect_ppm));
        if self.lower_is_better() {
            ours * whole <= theirs * (whole - effect) && ours < theirs
        } else {
            ours * whole >= theirs * (whole + effect) && ours > theirs
        }
    }
}

/// The level of a family's next exam, for its remaining allowance.
pub fn level(allowance_ppb: u64, bet_ppm: u64) -> u64 {
    let (w, whole) = (u128::from(allowance_ppb), u128::from(PPB));
    (u128::from(bet_ppm) * w * whole / (u128::from(PPM) * (whole + w))) as u64
}

/// What an exam at `level_ppb` costs its family. Charged before anything is shown.
pub fn debit(level_ppb: u64) -> u64 {
    (u128::from(level_ppb) * u128::from(PPB)).div_ceil(u128::from(PPB - level_ppb)) as u64
}

/// A family's allowance before its first exam.
pub fn first_allowance(alpha_ppb: u64) -> u64 {
    (u128::from(alpha_ppb) * u128::from(PPB - alpha_ppb) / u128::from(PPB)) as u64
}

/// The chance, in parts per billion rounded up, of at least `hits` of `n` when each happens with
/// probability `ppm` (above 0 and below 1000000).
pub fn tail_ppb(n: u64, hits: u64, ppm: u64) -> u64 {
    fn gcd(a: u64, b: u64) -> u64 {
        if b == 0 {
            a
        } else {
            gcd(b, a % b)
        }
    }
    let shared = gcd(PPM, ppm);
    let (hit, miss) = (ppm / shared, (PPM - ppm) / shared);
    let whole = BigUint::from(hit + miss).pow(n as u32);
    let sum = |count: u64, hit: u64, miss: u64| {
        let mut term = BigUint::from(hit).pow(n as u32);
        let mut sum = BigUint::ZERO;
        for i in (n + 1 - count..=n).rev() {
            sum += &term;
            term = term * i * miss / (n - i + 1) / hit;
        }
        sum
    };
    let sum = if hits > n / 2 { sum(n + 1 - hits, hit, miss) } else { &whole - sum(hits, miss, hit) };
    ((sum * PPB + &whole - 1u32) / whole).try_into().expect("a probability is at most one")
}

/// How many items in a row must all be won to be this sure, if each is won with probability `ppm`.
fn streak(level_ppb: u64, ppm: u64) -> u64 {
    let near = ((level_ppb as f64 / PPB as f64).ln() / (ppm as f64 / PPM as f64).ln()) as u64;
    if near > MOST_ITEMS {
        return near;
    }
    (near.max(1)..).find(|n| tail_ppb(*n, *n, ppm) <= level_ppb).expect("a longer streak is less likely")
}

/// How many fresh items, `least` or more, show a gain of `effect_ppm` at least four times in five, or more than an exam
/// may have if that takes too many. One item more can make it a little less likely, so a search by halves only
/// finds the neighbourhood.
/// Planning only: the number drawn is stored, so no verdict depends on it.
pub fn items_needed(level_ppb: u64, effect_ppm: u64, disagree_ppm: u64, least: u64) -> u64 {
    let share = |part: u64, whole: u64| (part as f64 / whole as f64).min(1.0 - 1e-9);
    let (disagree, win) = (share(disagree_ppm, PPM), share(disagree_ppm + effect_ppm, 2 * disagree_ppm));
    let mut factorials = vec![0.0];
    (1..=MOST_ITEMS as usize).for_each(|n| factorials.push(factorials[n - 1] + (n as f64).ln()));
    let exactly = |hits: usize, n: usize, p: f64| {
        let ways = factorials[n] - factorials[hits] - factorials[n - hits];
        (ways + hits as f64 * p.ln() + (n - hits) as f64 * (1.0 - p).ln()).exp()
    };
    let (mut wins, mut luck, mut gain, mut passes) = (1, 0.0, 0.0, vec![0.0]);
    for differ in 1..=MOST_ITEMS as usize {
        luck += 0.5 * exactly(wins - 1, differ - 1, 0.5);
        gain += win * exactly(wins - 1, differ - 1, win);
        while (luck * PPB as f64).ceil() > level_ppb as f64 {
            luck -= exactly(wins, differ, 0.5);
            gain -= exactly(wins, differ, win);
            wins += 1;
        }
        passes.push(gain);
    }
    let shown = |items: usize| (0..=items).map(|n| exactly(n, items, disagree) * passes[n]).sum::<f64>();
    let (mut few, mut enough) = (0, MOST_ITEMS + 1);
    while enough - few > 1 {
        let items = (few + enough) / 2;
        *(if shown(items as usize) < 0.8 { &mut few } else { &mut enough }) = items;
    }
    let near = enough - (3.0 * (enough as f64).sqrt()).min(enough as f64) as u64;
    (near.max(least)..=MOST_ITEMS).find(|items| shown(*items as usize) >= 0.8).unwrap_or(MOST_ITEMS + 1)
}

/// The rounds and the items in each that an exam under `policy` takes at `level_ppb`. Enough that a
/// candidate that wins everything passes.
pub fn size(policy: &Policy, level_ppb: u64) -> (u64, u64) {
    let floors = policy.floors.iter().map(|f| streak(level_ppb, f.min_ppm));
    let floor = floors.max().unwrap_or(0);
    if policy.goal.metric == Metric::Good {
        return (1, items_needed(level_ppb, policy.goal.min_effect_ppm, policy.disagree_ppm, floor));
    }
    let rounds = u64::from(policy.rounds).max(streak(level_ppb, PPM / 2));
    (rounds, u64::from(policy.round_items).max(floor.div_ceil(rounds)))
}

/// Whether `path` is one of `paths` or lies under one. What an engine says of the weights that it has loaded goes with
/// the engine: another one may load the same files in another way.
pub fn covered(path: &str, paths: &[String]) -> bool {
    let under = |p: &String| path == p || path.strip_prefix(p.as_str()).is_some_and(|rest| rest.starts_with('.'));
    paths.iter().any(|p| under(p) || p == "engine" && path.starts_with("subject.weights."))
}

/// The paths that decide whether two results compare. Quality leaves out where and how fast.
fn relevant(metric: Metric, path: &str) -> bool {
    metric != Metric::Good || !["place", "load"].contains(&path.split('.').next().unwrap_or(""))
}

/// The name of everything two results must share to be compared, `free` paths aside.
pub fn key(metric: Metric, record: &Record, free: &[String]) -> Result<Id> {
    let shared: Record = record
        .iter()
        .filter(|(p, _)| relevant(metric, p) && !covered(p, free))
        .map(|(p, v)| (p.clone(), v.clone()))
        .collect();
    let free: BTreeSet<&String> = free.iter().collect();
    digest(&serde_json::json!({ "metric": metric, "free": free, "shared": shared }))
}

/// The paths on which two records differ and that keep them from being compared.
pub fn differs(metric: Metric, a: &Record, b: &Record, free: &[String]) -> Vec<String> {
    let paths: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    paths.into_iter().filter(|p| relevant(metric, p) && !covered(p, free) && a.get(*p) != b.get(*p)).cloned().collect()
}

/// One version under exam.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arm {
    pub recipe: Id,
    /// What was observed while it ran, by path.
    pub record: Record,
    /// Same process and same files before and after, settings as asked, updates off.
    pub verified: bool,
    pub rounds: Vec<Vec<Row>>,
}

/// What the best version scored when it was last accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Accepted {
    pub key: Id,
    pub items: u64,
    pub good: u64,
    /// The value of each round, sorted.
    pub rounds: Vec<u64>,
}

/// Everything a verdict depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub policy: Policy,
    /// Which exam of its family this is, counted from 1.
    pub attempt: u64,
    /// 0 for an audit: it accepts nothing, so it risks nothing.
    pub level_ppb: u64,
    /// The items of each round, fixed before any was shown.
    pub draw: Vec<Vec<Id>>,
    pub best: Arm,
    pub candidate: Arm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<Accepted>,
    /// Why the exam broke off, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    Fail,
    /// No statement about the candidate. The allowance and the items are spent all the same.
    Void,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    pub outcome: Outcome,
    pub reason: String,
    pub level_ppb: u64,
    /// Items or rounds only the candidate won, and only the best version won.
    pub wins: u64,
    pub losses: u64,
    /// The chance of a result this good without any real gain.
    pub p_ppb: u64,
    pub candidate_good: u64,
    pub best_good: u64,
    pub items: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub differs: Vec<String>,
    /// Why the exam broke off, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
}

impl Arm {
    /// Its rows for `draw`, in order. An item that was drawn and never asked counts as not good.
    fn rows(&self, draw: &[Vec<Id>]) -> Vec<Vec<Row>> {
        let missing = |item: &Id| Row {
            item: item.clone(),
            sent_us: 0,
            first_us: None,
            ended_us: NEVER,
            tokens_out: 0,
            calls: None,
            correct: false,
            on_time: false,
            intact: false,
        };
        let round = |n: usize, items: &Vec<Id>| {
            let rows = self.rounds.get(n).map(Vec::as_slice).unwrap_or_default();
            items.iter().map(|id| rows.iter().find(|r| r.item == *id).cloned().unwrap_or_else(|| missing(id))).collect()
        };
        draw.iter().enumerate().map(|(n, items)| round(n, items)).collect()
    }

    /// What it used in the whole exam, if its engine tells of calls or of a model outside. Nothing is told of single items.
    pub fn used(&self) -> Option<Value> {
        let rows = || self.rounds.iter().flatten();
        let calls = rows().filter_map(|row| row.calls).reduce(|a, b| a + b).map(Value::from);
        let known = [("calls", calls), ("outside", self.record.get("engine.outside").cloned())];
        let mut told: Record = known.into_iter().filter_map(|(name, value)| Some((name.into(), value?))).collect();
        let tokens: u64 = rows().map(|row| row.tokens_out).sum();
        (!told.is_empty()).then(|| {
            told.insert("tokens".into(), tokens.into());
            json!(told)
        })
    }

    /// What to hold this version to once it is the best.
    pub fn accepted(&self, metric: Metric, draw: &[Vec<Id>]) -> Result<Accepted> {
        let rounds = self.rows(draw);
        let mut values: Vec<u64> = rounds.iter().map(|rows| metric.of(rows)).collect();
        values.sort_unstable();
        Ok(Accepted {
            key: key(metric, &self.record, &[])?,
            items: rounds.iter().map(Vec::len).sum::<usize>() as u64,
            good: rounds.iter().flatten().filter(|r| r.good()).count() as u64,
            rounds: values,
        })
    }
}

impl Accepted {
    /// The value of the round in the middle.
    pub fn median(&self) -> u64 {
        self.rounds.get(self.rounds.len() / 2).copied().unwrap_or_default()
    }

    /// Whether `now`, the same version measured again, no longer fits this record. A record made
    /// under other conditions says nothing.
    pub fn drifted(&self, now: &Accepted, policy: &Policy) -> bool {
        if self.key != now.key {
            return false;
        }
        let wide = |n: u64| BigUint::from(n);
        let (n0, n1, g0, g1) = (self.items, now.items, self.good, now.good);
        let (items, good) = (n0 + n1, g0 + g1);
        let gap = (wide(g1) * n0).max(wide(g0) * n1) - (wide(g1) * n0).min(wide(g0) * n1);
        let quality = gap.pow(2) * items * PPM > wide(policy.drift.z_milli).pow(2) * good * (items - good) * n0 * n1;
        if policy.goal.metric == Metric::Good {
            return quality;
        }
        let (then, now) = (&self.rounds, &now.rounds);
        let (Some(was), Some(is)) = (then.get(then.len() / 2), now.get(now.len() / 2)) else { return quality };
        let far =
            u128::from(was.abs_diff(*is)) * u128::from(PPM) > u128::from(*was) * u128::from(policy.drift.speed_ppm);
        quality || far && (then.last() < now.first() || now.last() < then.first())
    }
}

/// The verdict on `e`. The first rule that applies decides.
pub fn verdict(e: &Evidence) -> Result<Verdict> {
    let (policy, metric) = (&e.policy, e.policy.goal.metric);
    let (best, candidate) = (e.best.rows(&e.draw), e.candidate.rows(&e.draw));
    let good = |rounds: &[Vec<Row>]| rounds.iter().flatten().filter(|r| r.good()).count() as u64;
    let items = e.draw.iter().map(Vec::len).sum::<usize>() as u64;
    let (mut wins, mut losses) = (0, 0);
    if metric == Metric::Good {
        for (ours, theirs) in candidate.iter().flatten().zip(best.iter().flatten()) {
            wins += u64::from(ours.good() && !theirs.good());
            losses += u64::from(!ours.good() && theirs.good());
        }
    } else {
        for (ours, theirs) in candidate.iter().zip(&best) {
            let won = metric.beats(metric.of(ours), metric.of(theirs), policy.goal.min_effect_ppm);
            wins += u64::from(won);
            losses += u64::from(!won);
        }
    }
    let p_ppb = tail_ppb(wins + losses, wins, PPM / 2);
    let differs = differs(metric, &e.best.record, &e.candidate.record, &policy.free);
    let drifted = match &e.accepted {
        Some(accepted) => accepted.drifted(&e.best.accepted(metric, &e.draw)?, policy),
        None => false,
    };
    let audit = e.level_ppb == 0;
    let lost = if audit { Outcome::Void } else { Outcome::Fail };
    let apart = differs.iter().any(|path| !audit || path.starts_with("place.") || path.starts_with("load."));
    let below = policy.floors.iter().any(|f| match audit {
        true => good(&candidate) * PPM < f.min_ppm * items,
        false => tail_ppb(items, good(&candidate), f.min_ppm) > e.level_ppb,
    });
    let value = |arm: &Arm| Ok::<_, StackError>(arm.accepted(metric, &e.draw)?.median());
    let gain = if audit { metric.beats(value(&e.candidate)?, value(&e.best)?, 0) } else { p_ppb <= e.level_ppb };
    let (outcome, reason) = if e.fault.is_some() {
        (Outcome::Void, "broken_off".into())
    } else if !e.best.verified {
        (Outcome::Void, "best_unverified".into())
    } else if drifted {
        (Outcome::Void, "best_drifted".into())
    } else if !e.candidate.verified {
        (lost, "unverified".into())
    } else if apart {
        (lost, "not_comparable".into())
    } else if below {
        (Outcome::Fail, "below_floor".into())
    } else if !gain {
        (Outcome::Fail, "no_gain_shown".into())
    } else {
        (Outcome::Pass, "gain_shown".into())
    };
    Ok(Verdict {
        outcome,
        reason,
        level_ppb: e.level_ppb,
        wins,
        losses,
        p_ppb,
        candidate_good: good(&candidate),
        best_good: good(&best),
        items,
        differs,
        fault: e.fault.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{canon, hmac, sha256};

    /// A small generator with a fixed seed, so that a simulation gives the same counts everywhere.
    struct Dice(u64);

    impl Dice {
        fn chance(&mut self, ppm: u64) -> bool {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % PPM < ppm
        }
    }

    #[test]
    fn rust_and_the_python_reference_agree_on_every_vector() {
        let vectors: Value = serde_json::from_str(include_str!("../tests/vectors/core.json")).unwrap();
        for case in vectors["canon"].as_array().unwrap() {
            let bytes = canon(&case["value"]).unwrap();
            assert_eq!(std::str::from_utf8(&bytes).unwrap(), case["bytes"]);
            assert_eq!(sha256(&bytes), case["digest"]);
        }
        for case in vectors["hmac"].as_array().unwrap() {
            let hex = case["key"].as_str().unwrap();
            let key = std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap());
            assert_eq!(hmac(&key, case["message"].as_str().unwrap().as_bytes()), case["mac"]);
        }
        for case in vectors["level"].as_array().unwrap() {
            let n = |field: &str| case[field].as_u64().unwrap();
            assert_eq!((level(n("allowance"), n("bet")), debit(n("level"))), (n("level"), n("debit")));
        }
        for case in vectors["tail"].as_array().unwrap() {
            let n = |field: &str| case[field].as_u64().unwrap();
            assert_eq!(tail_ppb(n("n"), n("hits"), n("ppm")), n("tail"), "{case}");
        }
        let mut reasons = BTreeSet::new();
        for case in vectors["exams"].as_array().unwrap() {
            let evidence: Evidence = serde_json::from_value(case["evidence"].clone()).unwrap();
            assert_eq!(digest(&evidence).unwrap(), case["digest"], "stored and read back it keeps its name");
            let mut told = evidence.clone();
            told.candidate.rounds.iter_mut().flatten().for_each(|row| row.calls = Some(9));
            let verdict = verdict(&evidence).unwrap();
            assert_eq!(super::verdict(&told).unwrap(), verdict, "calls decide nothing");
            assert_eq!(serde_json::to_value(&verdict).unwrap(), case["verdict"]);
            let quality = evidence.policy.goal.metric == Metric::Good;
            reasons.insert((evidence.level_ppb == 0, quality, verdict.reason));
        }
        let audits = reasons.iter().filter(|(audit, ..)| *audit).count();
        assert_eq!(
            (reasons.len() - audits, audits),
            (16, 15),
            "every rule decides at least once on quality and on speed: {reasons:?}"
        );
    }

    /// Exams of one family until its allowance is spent, `gain_ppm` better each time. Returns the
    /// passes and how many exams it took.
    fn climb(dice: &mut Dice, gain_ppm: u64, exams: usize) -> (u64, usize) {
        let (alpha, bet, disagree, items) = (50_000_000, 100_000, 100_000, 400);
        let (mut allowance, mut passes) = (first_allowance(alpha), 0);
        for exam in 0..exams {
            let level = level(allowance, bet);
            if level < LEAST_LEVEL_PPB {
                return (passes, exam);
            }
            allowance -= debit(level);
            let (mut wins, mut losses) = (0, 0);
            for _ in 0..items {
                if dice.chance(disagree) {
                    if dice.chance((disagree + gain_ppm) * PPM / (2 * disagree)) {
                        wins += 1;
                    } else {
                        losses += 1;
                    }
                }
            }
            if tail_ppb(wins + losses, wins, PPM / 2) <= level {
                passes += 1;
                allowance += debit(level) + alpha;
            }
        }
        (passes, exams)
    }

    #[test]
    fn a_hundred_useless_versions_are_kept_no_more_often_than_allowed() {
        let mut dice = Dice(1);
        let families = 400;
        let fooled = (0..families).filter(|_| climb(&mut dice, 0, 100).0 > 0).count();
        assert!(fooled * 20 <= families, "{fooled} of {families} families kept a useless version");
    }

    #[test]
    fn real_gains_are_kept_and_pay_for_the_next_exam() {
        let mut dice = Dice(2);
        let (passes, exams) = climb(&mut dice, 80_000, 50);
        assert!(passes >= 45 && exams == 50, "{passes} of {exams}");
    }

    #[test]
    fn an_allowance_is_charged_in_full_and_never_overdrawn() {
        let mut allowance = first_allowance(50_000_000);
        while level(allowance, 1_000_000) >= LEAST_LEVEL_PPB {
            let charge = debit(level(allowance, 1_000_000));
            assert!(charge <= allowance);
            allowance -= charge;
        }
    }

    #[test]
    fn a_policy_that_is_accepted_can_be_passed_and_its_verdict_takes_no_time() {
        let policy = |change: Value| {
            let mut policy: Value = serde_json::from_str(include_str!("../tests/vectors/core.json")).unwrap();
            let mut policy = policy["exams"][0]["evidence"]["policy"].take();
            policy.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
            serde_json::from_value::<Policy>(policy).unwrap()
        };
        let goal = |metric: &str, effect: u64| serde_json::json!({ "metric": metric, "min_effect_ppm": effect });
        for (change, fits) in [
            (serde_json::json!({ "goal": goal("good", 990_000), "disagree_ppm": 990_000, "floors": [] }), true),
            (
                serde_json::json!({ "goal": goal("ttft_p50_us", 50_000), "round_items": 1, "floors": [{ "min_ppm": 990_000 }] }),
                true,
            ),
            (serde_json::json!({ "goal": goal("good", 1), "disagree_ppm": 100_000, "floors": [] }), false),
            (serde_json::json!({ "goal": goal("good", 50_000), "floors": [{ "min_ppm": 999_999 }] }), false),
            (serde_json::json!({ "alpha_ppb": 1, "bet_ppm": 100_000, "floors": [{ "min_ppm": 900_000 }] }), false),
        ] {
            let policy = policy(change);
            assert_eq!(policy.check().is_ok(), fits, "{:?}", policy.goal);
            if fits {
                let level = level(first_allowance(policy.alpha_ppb), policy.bet_ppm);
                let (rounds, items) = size(&policy, level);
                let units = if policy.goal.metric == Metric::Good { items } else { rounds };
                assert!(tail_ppb(units, units, PPM / 2) <= level);
                assert!(policy.floors.iter().all(|f| tail_ppb(rounds * items, rounds * items, f.min_ppm) <= level));
            }
        }
        let began = std::time::Instant::now();
        tail_ppb(MOST_ITEMS, MOST_ITEMS / 2 + 1, 999_999);
        assert!(began.elapsed().as_secs() < 10, "{:?}", began.elapsed());
    }

    /// The sizes are those that a sum over every outcome gives, in another language.
    #[test]
    fn the_planned_size_shows_the_effect_four_times_in_five() {
        let (level, mut dice) = (41_284_403, Dice(3));
        for (effect, disagree, wanted) in
            [(200_000, 500_000, 89), (100_000, 300_000, 212), (100_000, 100_000, 66), (50_000, 100_000, 287)]
        {
            let items = items_needed(level, effect, disagree, 0);
            assert_eq!(items, wanted, "to show {effect} where {disagree} differ");
            let passes = |_: &u32| {
                let differ = (0..items).filter(|_| dice.chance(disagree)).count() as u64;
                let wins = (0..differ).filter(|_| dice.chance((disagree + effect) * PPM / (2 * disagree))).count();
                tail_ppb(differ, wins as u64, PPM / 2) <= level
            };
            let shown = (0..10_000).filter(passes).count();
            assert!((7_880..=8_160).contains(&shown), "{shown} of 10000 with {items} items");
        }
        assert_eq!(streak(level, 550_000), 6, "0.55 to the sixth is 2.8%");
        let needed = |effect, least| items_needed(level, effect, PPM, least);
        assert_eq!([needed(900_000, 0), needed(800_000, 0), needed(928_000, 6), needed(928_000, 7)], [8, 8, 6, 8]);
        assert!(items_needed(43_509_137, 18_053, PPM, 0) <= MOST_ITEMS, "fewer can show what a few more do not");
        assert_eq!(items_needed(level, 1, 100_000, 0), MOST_ITEMS + 1);
    }
}
