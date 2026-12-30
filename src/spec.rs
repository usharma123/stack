//! What people and agents write, and what is stored about it. Every record is hashed as canonical
//! JSON, so a decimal is a string. A field may only be added if leaving it out keeps its old meaning.

use crate::error::{Result, StackError};
use crate::hash::digest;
use crate::verdict::{first_allowance, level, size, Metric, LEAST_LEVEL_PPB, MOST_ITEMS};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Engines whose adapter comes with Stack.
pub const BUILT_IN: [&str; 4] = ["mlx", "llamacpp", "vllm", "sglang"];

/// The name of a record or artifact: 64 lowercase hex digits.
pub type Id = String;

/// Settings and observations by dotted path, such as `engine.options.ctx`.
pub type Record = BTreeMap<String, Value>;

/// Read a file someone wrote. A decimal is kept as its text, so that the record has one name.
pub fn read<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    fn decimals(value: &mut Value) {
        match value {
            Value::Number(n) if !n.is_i64() => *value = Value::String(n.to_string()),
            Value::Array(items) => items.iter_mut().for_each(decimals),
            Value::Object(fields) => fields.values_mut().for_each(decimals),
            _ => {}
        }
    }
    let mut value = serde_json::from_str(text).map_err(|e| StackError::new("file_invalid", e.to_string()))?;
    decimals(&mut value);
    serde_json::from_value(value).map_err(|e| StackError::new("file_invalid", e.to_string()))
}

/// What a Line holds and a run serves: weights with everything that shapes their answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub weights: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lora: Option<Id>,
    /// The system prompt sent before every item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    pub engine: Engine,
    /// Fields of the chat request, such as `temperature` and `max_tokens`. A decimal is its text.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub sampling: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Engine {
    /// A built-in engine, or an artifact holding an adapter program.
    pub adapter: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub options: Map<String, Value>,
}

/// The names a file someone wrote refers to. Each may be written as a path or a run instead.
pub trait Names {
    fn names(&mut self) -> Vec<&mut Id>;
}

impl Names for Recipe {
    fn names(&mut self) -> Vec<&mut Id> {
        let adapter = Some(&mut self.engine.adapter).filter(|a| !BUILT_IN.contains(&a.as_str()));
        [Some(&mut self.weights), self.lora.as_mut(), adapter].into_iter().flatten().collect()
    }
}

impl Scorer {
    /// The artifact of a scorer that is a program.
    pub fn program(&self) -> Option<&Id> {
        match self {
            Self::Program(id) => Some(id),
            Self::Exact | Self::Json => None,
        }
    }
}

impl Pool {
    pub fn id(&self) -> &Id {
        let (Self::Items(id) | Self::Generator(id)) = self;
        id
    }
}

impl Names for Scorer {
    fn names(&mut self) -> Vec<&mut Id> {
        match self {
            Self::Program(id) => vec![id],
            Self::Exact | Self::Json => vec![],
        }
    }
}

impl Names for Experiment {
    fn names(&mut self) -> Vec<&mut Id> {
        let mut names: Vec<&mut Id> = self.job.iter_mut().flat_map(|job| job.inputs.values_mut()).collect();
        names.extend(self.serve.iter_mut().flat_map(Names::names));
        if let Some(measure) = &mut self.measure {
            names.push(&mut measure.items);
            names.extend(measure.recipe.names().into_iter().chain(measure.scorer.names()));
        }
        names.extend(self.submit.iter_mut().flat_map(|submit| submit.recipe.names()));
        names
    }
}

impl Names for Exam {
    fn names(&mut self) -> Vec<&mut Id> {
        let (Pool::Items(pool) | Pool::Generator(pool)) = &mut self.pool;
        std::iter::once(pool).chain(self.scorer.names()).collect()
    }
}

impl Recipe {
    /// The recipe by path, as comparisons see it.
    pub fn record(&self) -> Record {
        let mut record = Record::new();
        let mut put = |path: &str, value: Option<Value>| value.map(|v| record.insert(path.into(), v));
        put("subject.weights", Some(self.weights.clone().into()));
        put("subject.lora", self.lora.clone().map(Value::from));
        put("subject.system", self.system.clone().map(Value::from));
        put("engine.adapter", Some(self.engine.adapter.clone().into()));
        flatten("engine.options", &self.engine.options, &mut record);
        flatten("sampling", &self.sampling, &mut record);
        record
    }
}

/// Write every value of `fields` into `record`, under `path`. A dot in a name is written `\.`, so that
/// no name looks like a step down.
fn flatten(path: &str, fields: &Map<String, Value>, record: &mut Record) {
    for (name, value) in fields {
        let path = format!("{path}.{}", name.replace('\\', "\\\\").replace('.', "\\."));
        match value {
            Value::Object(inner) if !inner.is_empty() => flatten(&path, inner, record),
            value => _ = record.insert(path, value.clone()),
        }
    }
}

/// Where work runs. The rest of an experiment does not depend on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// 0 for work that needs none and so may run beside work that does.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub gpus: u32,
    /// The hard limit of each program started, enforced where it runs.
    pub max_seconds: u64,
    /// After how many seconds without a request an engine that serves ends by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_seconds: Option<u64>,
    /// The same, but only while another run waits for the GPU that the engine has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yield_seconds: Option<u64>,
    /// The container image of a job, by its digest, where the backend has images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

fn one() -> u32 {
    1
}

fn is_one(n: &u32) -> bool {
    *n == 1
}

impl Place {
    /// After how long without a request an engine may be ended, if anyone allowed it: at any time, and for another run.
    pub fn patience(&self) -> Option<[Option<u64>; 2]> {
        Some([self.idle_seconds, self.yield_seconds]).filter(|limits| limits.iter().any(Option::is_some))
    }
}

/// One intent: exactly one of `job`, `serve`, `measure` and `submit`, at one place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Experiment {
    pub hypothesis: String,
    /// The run this one follows from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub place: Place,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<Job>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve: Option<Recipe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measure: Option<Measure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit: Option<Submit>,
}

/// A recipe that asks for the exam of a Line, at the place its policy names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submit {
    pub line: String,
    pub recipe: Recipe,
    /// Set if `recipe` is no candidate but the best version, to be audited against the anchor: the Line's revision then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<u64>,
}

impl Experiment {
    /// The recipe it is about. A job has none.
    pub fn recipe(&self) -> Option<&Recipe> {
        let measured = self.measure.as_ref().map(|measure| &measure.recipe);
        measured.or(self.serve.as_ref()).or(self.submit.as_ref().map(|submit| &submit.recipe))
    }

    pub fn check(&self) -> Result<()> {
        let intents = [self.job.is_some(), self.serve.is_some(), self.measure.is_some(), self.submit.is_some()];
        let concurrency = self.measure.as_ref().map_or(1, |m| m.load.concurrency);
        let patience = self.place.patience();
        let most = |job: &Job| self.place.max_seconds.saturating_mul(job.starts.into());
        let in_all = self.job.as_ref().and_then(|job| Some((job.max_seconds_in_all?, most(job))));
        let wrong = [
            (
                intents.iter().filter(|i| **i).count() != 1,
                "an experiment has exactly one of job, serve, measure and submit",
            ),
            (self.hypothesis.trim().is_empty(), "hypothesis must say what this run is expected to show"),
            (self.place.max_seconds == 0, "place.max_seconds must be above 0"),
            (concurrency == 0, "load.concurrency must be above 0"),
            (self.job.as_ref().is_some_and(|job| job.starts == 0), "job.starts must be above 0"),
            (
                in_all.is_some_and(|(all, most)| all == 0 || all > most),
                "job.max_seconds_in_all must be above 0, and at most job.starts times place.max_seconds",
            ),
            (self.job.is_none() && self.place.image.is_some(), "place.image is for a job: an engine names its own"),
            (patience.is_some() && self.serve.is_none(), "place.idle_seconds and place.yield_seconds are for serve"),
            (patience.is_some_and(|all| all.contains(&Some(0))), "idle_seconds and yield_seconds must be above 0"),
            (self.place.yield_seconds.is_some() && self.place.gpus == 0, "place.yield_seconds needs a GPU to give"),
        ];
        refuse("experiment_invalid", &wrong)
    }
}

/// The first of `wrong` that applies, as an error.
fn refuse(code: &'static str, wrong: &[(bool, &str)]) -> Result<()> {
    match wrong.iter().find(|(applies, _)| *applies) {
        Some((_, why)) => Err(StackError::new(code, *why)),
        None => Ok(()),
    }
}

/// A program that turns inputs into an output: training, conversion, making data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    /// `{mount:NAME}` is an input's path and `{out}` the only directory whose files are kept.
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, Id>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// How often the program may be started in all. It is started again only to go on from a new checkpoint.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub starts: u32,
    /// How long all its starts together may take, if that is less than `place.max_seconds` for each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_seconds_in_all: Option<u64>,
}

/// A recipe tried on development items, as often as the agent likes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measure {
    pub recipe: Recipe,
    pub items: Id,
    pub scorer: Scorer,
    #[serde(default)]
    pub load: Load,
}

/// How an answer becomes right or wrong.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scorer {
    /// The answer is the reference text, spaces around it aside.
    Exact,
    /// The answer holds one JSON value, and it equals the reference.
    Json,
    /// An artifact holding a scorer program.
    Program(Id),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Load {
    /// Requests in flight at once.
    pub concurrency: u32,
}

impl Default for Load {
    fn default() -> Self {
        Self { concurrency: 1 }
    }
}

/// One question with its answer. The answer never leaves the judge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    /// Chat messages, or one user message as plain text.
    pub input: Value,
    pub reference: Value,
    #[serde(default = "Item::minute", skip_serializing_if = "Item::is_minute")]
    pub deadline_ms: u64,
    /// When it is asked, counted from the first moment of its round. Either every item of a file has one or none does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
}

impl Item {
    fn minute() -> u64 {
        60_000
    }

    fn is_minute(ms: &u64) -> bool {
        *ms == 60_000
    }

    /// The input as chat messages.
    pub fn messages(&self) -> Value {
        match &self.input {
            Value::String(text) => serde_json::json!([{ "role": "user", "content": text }]),
            messages => messages.clone(),
        }
    }

    /// Whether an engine could take it as chat messages.
    pub fn can_be_asked(&self) -> bool {
        let message = |m: &Value| {
            let said = match &m["content"] {
                Value::Array(parts) => {
                    let part = |p: &Value| p["type"].is_string() && (p["type"] != "text" || p["text"].is_string());
                    !parts.is_empty() && parts.iter().all(part)
                }
                Value::Null => m["tool_calls"].is_array(),
                content => content.is_string(),
            };
            m["role"].is_string() && said
        };
        self.messages().as_array().is_some_and(|all| !all.is_empty() && all.iter().all(message))
    }

    /// An item is what is asked: two that ask the same are one, whatever pool they come from.
    pub fn id(&self) -> Result<Id> {
        digest(&self.messages())
    }
}

/// Held-out questions and how they are marked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exam {
    pub pool: Pool,
    pub scorer: Scorer,
    #[serde(default)]
    pub load: Load,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pool {
    /// An artifact with `items.jsonl`.
    Items(Id),
    /// An artifact with a program that writes items from a seed.
    Generator(Id),
}

/// The owner's rules for one Line. Never edited: other rules are another policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub line: String,
    /// Lines that answer the same question share one error allowance.
    pub family: String,
    /// Only a pass on the family's main Line earns allowance back.
    pub main: bool,
    pub exam: Id,
    /// The version every floor is set against, and the first best one.
    pub anchor: Recipe,
    pub place: Place,
    pub goal: Goal,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub floors: Vec<Floor>,
    /// Paths a candidate may change. A path covers everything under it.
    pub free: Vec<String>,
    pub alpha_ppb: u64,
    pub bet_ppm: u64,
    /// The share of items on which two versions are expected to differ, for planning an exam's size.
    pub disagree_ppm: u64,
    /// The least rounds when the goal is speed, and the items in each. A goal of quality needs neither.
    #[serde(default = "one")]
    pub rounds: u32,
    #[serde(default = "one")]
    pub round_items: u32,
    pub drift: Drift,
    /// After how many keeps the best version must pass an audit before the next candidate has its exam.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_every: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Goal {
    pub metric: Metric,
    pub min_effect_ppm: u64,
}

/// The share of good answers that must be shown, whatever the best version scores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Floor {
    pub min_ppm: u64,
}

/// How far the best version may stray from its own record before an exam is void.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drift {
    pub z_milli: u64,
    pub speed_ppm: u64,
}

impl Policy {
    pub fn check(&self) -> Result<()> {
        let part = |n: u64, whole: u64| n > 0 && n < whole;
        let wrong = [
            (!part(self.alpha_ppb, 500_000_000), "alpha_ppb must be above 0 and below 500000000"),
            (!part(self.bet_ppm, 1_000_001), "bet_ppm must be above 0 and at most 1000000"),
            (!part(self.disagree_ppm, 1_000_001), "disagree_ppm must be above 0 and at most 1000000"),
            (!part(self.goal.min_effect_ppm, 1_000_000), "goal.min_effect_ppm must be above 0 and below 1000000"),
            (self.goal.metric == Metric::Good && self.goal.min_effect_ppm > self.disagree_ppm, "goal.min_effect_ppm cannot exceed disagree_ppm: versions differ in score by at most the share of items they disagree on"),
            (self.floors.iter().any(|f| !part(f.min_ppm, 1_000_000)), "a floor's min_ppm must be above 0 and below 1000000"),
            (self.rounds == 0 || self.round_items == 0, "rounds and round_items must be above 0"),
            (self.audit_every == Some(0), "audit_every must be above 0"),
            (self.place.image.is_some(), "place.image is for a job: an engine names its own"),
            (self.place.patience().is_some(), "place.idle_seconds and place.yield_seconds are for serve"),
            (self.free.is_empty(), "free must name at least one path a candidate may change"),
            (self.free.iter().any(|p| ["exam", "place", "load"].contains(&p.split('.').next().unwrap_or(""))), "exam, place and load can never be free: they are what both versions share"),
        ];
        refuse("policy_invalid", &wrong)?;
        let level = level(first_allowance(self.alpha_ppb), self.bet_ppm);
        refuse("policy_invalid", &[(level < LEAST_LEVEL_PPB, "alpha_ppb and bet_ppm leave too little for one exam")])?;
        let (rounds, items) = size(self, level);
        if rounds.saturating_mul(items) > MOST_ITEMS {
            return Err(StackError::new(
                "policy_invalid",
                format!("an exam would take {items} items in {rounds} rounds, more than {MOST_ITEMS}"),
            )
            .hint("a larger goal.min_effect_ppm, a lower floor or a larger alpha_ppb takes fewer"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECIPE: &str =
        r#"{"weights": "a", "engine": {"adapter": "mlx", "options": {"ctx": 4096}}, "sampling": {"temperature": 0.7}}"#;

    #[test]
    fn a_written_decimal_becomes_its_text_and_an_unknown_field_is_refused() {
        let recipe: Recipe = read(RECIPE).unwrap();
        assert_eq!(recipe.sampling["temperature"], "0.7");
        assert_eq!(recipe, read(&serde_json::to_string(&recipe).unwrap()).unwrap());
        let record = recipe.record();
        assert_eq!((&record["engine.options.ctx"], &record["sampling.temperature"]), (&4096.into(), &"0.7".into()));
        assert!(!record.contains_key("subject.lora"));
        assert_eq!(read::<Recipe>(&RECIPE.replace("sampling", "smpling")).unwrap_err().code, "file_invalid");
    }

    #[test]
    fn a_name_with_a_dot_is_not_a_step_down_and_a_nested_value_is() {
        let options = r#"{"adapter": "mlx", "options": {"a.b": 1, "a": {"b": 2, "c": {}}}}"#;
        let record = read::<Recipe>(&format!(r#"{{"weights": "w", "engine": {options}}}"#)).unwrap().record();
        let paths: Vec<&str> = record.keys().map(String::as_str).filter(|p| p.starts_with("engine.options")).collect();
        assert_eq!(paths, ["engine.options.a.b", "engine.options.a.c", r"engine.options.a\.b"]);
        let free = ["engine.options.a".to_string()];
        assert!(crate::verdict::covered(paths[0], &free) && !crate::verdict::covered(paths[2], &free));
    }

    #[test]
    fn with_an_engine_goes_what_it_says_of_the_weights_and_not_the_weights() {
        let covered = |path: &str, free: &str| crate::verdict::covered(path, &[free.to_string()]);
        assert!(covered("subject.weights.type", "engine") && !covered("subject.weights", "engine"));
        assert!(!covered("subject.weights.type", "engine.options") && !covered("subject.system", "engine"));
    }

    #[test]
    fn two_ways_to_write_a_question_are_one_item() {
        let id = |input: &str| read::<Item>(&format!(r#"{{"input": {input}, "reference": 1}}"#)).unwrap().id().unwrap();
        assert_eq!(id(r#""hi""#), id(r#"[{"content": "hi", "role": "user"}]"#));
        assert_ne!(id(r#""hi""#), id(r#""hi ""#));
    }

    /// The name is what a program that knows of no audits gives this policy.
    #[test]
    fn a_policy_without_audits_keeps_its_name() {
        let mut vectors: Value = serde_json::from_str(include_str!("../tests/vectors/core.json")).unwrap();
        let mut policy = vectors["exams"][0]["evidence"]["policy"].take();
        let name = |policy: &Value| digest(&serde_json::from_value::<Policy>(policy.clone()).unwrap()).unwrap();
        let old = "1cb13e6ff413e7d0096b83462c4ff71603a85f8a41e9d290adbd0243422882f0";
        assert_eq!(name(&policy), old);
        policy["audit_every"] = 3.into();
        assert_ne!(name(&policy), old);
        policy["place"]["idle_seconds"] = 9.into();
        assert_eq!(
            serde_json::from_value::<Policy>(policy.clone()).unwrap().check().unwrap_err().code,
            "policy_invalid"
        );
        policy["place"].as_object_mut().unwrap().remove("idle_seconds");
        policy["audit_every"] = 0.into();
        assert_eq!(serde_json::from_value::<Policy>(policy).unwrap().check().unwrap_err().code, "policy_invalid");
    }

    #[test]
    fn an_experiment_has_one_intent_and_a_hypothesis() {
        let text = |intent: &str| {
            format!(r#"{{"hypothesis": "h", "place": {{"backend": "local", "max_seconds": 5}}{intent}}}"#)
        };
        let read = |intent: &str| read::<Experiment>(&text(intent)).unwrap().check();
        let serve = format!(r#", "serve": {RECIPE}"#);
        assert!(read(&serve).is_ok());
        assert_eq!(read("").unwrap_err().code, "experiment_invalid");
        assert!(read(&format!(r#"{serve}, "job": {{"argv": ["true"]}}"#)).is_err());
        assert!(read(r#", "job": {"argv": ["true"], "starts": 0}"#).is_err());
        let in_all = |all: &str| format!(r#", "job": {{"argv": ["true"], "starts": 3, "max_seconds_in_all": {all}}}"#);
        assert!(["1", "15"].iter().all(|all| read(&in_all(all)).is_ok()));
        assert!(["0", "16"].iter().all(|all| read(&in_all(all)).unwrap_err().code == "experiment_invalid"));
        assert!(super::read::<Experiment>(&text(&in_all("-1"))).is_err());
        assert!(super::read::<Experiment>(&text(&format!(r#"{serve}, "max_seconds_in_all": 5"#))).is_err());
        let mut imaged = super::read::<Experiment>(&text(&serve)).unwrap();
        imaged.place.image = Some("vllm@sha256:0".into());
        assert_eq!(imaged.check().unwrap_err().code, "experiment_invalid", "an engine names its own image");
        let mut patient = super::read::<Experiment>(&text(&serve)).unwrap();
        assert!(
            !serde_json::to_string(&patient).unwrap().contains("_seconds\":null"),
            "it keeps the name that it always had"
        );
        patient.place.idle_seconds = Some(0);
        assert_eq!(patient.check().unwrap_err().code, "experiment_invalid");
    }
}
