//! The contracts with what differs from place to place: backends that run programs and engines that
//! answer requests. An adapter is a program that is asked one thing per start:
//! `{"v":1,"op":…,"in":{…}}` on stdin, and `{"ok":…}` or `{"refuse":{"code","why",…}}` on stdout. It never
//! rounds, substitutes or falls back: what it cannot do as asked it refuses.

use crate::error::{Result, StackError};
use crate::process::capture;
use crate::spec::{Id, Place, Record};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

/// What to start, whoever starts it. Texts in `argv` and `env` may hold `{mount:NAME}`, `{port:NAME}` and `{out}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    /// The container image, by digest, where the backend uses them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Hosts it must reach while it runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network: Vec<String>,
    /// How long it may take to end after it is asked to.
    pub grace_s: u64,
    /// Programs that start and end together.
    pub roles: Vec<Role>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Role {
    pub name: String,
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<String>,
    /// Artifacts it reads, by the name used in `{mount:NAME}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mounts: BTreeMap<String, Id>,
}

/// What a backend can do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Site {
    /// Devices to choose from. The first is the default.
    pub devices: Vec<String>,
    pub max_gpus: u32,
    pub max_seconds: u64,
    /// Whether launches may name an image.
    pub images: bool,
    /// What keeps a program from outliving its stop: `kernel`, `container` or `none`.
    pub containment: String,
    /// What it holds a program to, of `network` and `mounts`.
    pub enforces: Vec<String>,
}

/// One launch as asked of a backend. `key` is never used for anything else. The program is ended
/// `place.max_seconds` after it started, whoever is still watching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Order {
    pub key: String,
    pub launch: Launch,
    pub place: Place,
    /// Where the backend finds each artifact the launch mounts.
    pub paths: BTreeMap<Id, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Starting,
    Running,
    Ended,
    /// The backend no longer knows. Nothing of it runs.
    Lost,
}

/// What a backend sees of one launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seen {
    pub phase: Phase,
    /// The exit code, if the program ended by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// Why it is not running, such as `time_limit`, `stopped` or `queued behind r4`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The device it really got.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Where each port is reached.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub urls: BTreeMap<String, String>,
    /// Tells one start of the program from another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    pub usd_micro: u64,
}

/// A place where programs run. Every method takes what [`Order`] or a handle says, and nothing else.
///
/// - `submit` either starts the order or finds the launch with its key. Another order under the same
///   key is refused with `conflict`. When its answer is lost, [`Backend::find`] says what happened.
/// - `find` returns the handles of a key, ended ones too. None means that nothing was started and
///   that no earlier `submit` can start it any more.
/// - `stop` returns once nothing of the launch runs, or an error if that is not certain.
/// - `fetch` puts what the program wrote to `{out}` in a new directory.
pub trait Backend {
    fn call(&self, op: &str, input: Value) -> Result<Value>;
}

impl dyn Backend + '_ {
    fn ask<T: DeserializeOwned>(&self, op: &str, input: Value) -> Result<T> {
        parse(op, self.call(op, input)?)
    }

    pub fn describe(&self) -> Result<Site> {
        self.ask("describe", json!({}))
    }

    /// The most a launch can cost, in millionths of a dollar.
    pub fn quote(&self, launch: &Launch, place: &Place) -> Result<u64> {
        self.ask("quote", json!({ "launch": launch, "place": place }))
    }

    pub fn submit(&self, order: &Order) -> Result<String> {
        self.ask("submit", json!(order))
    }

    pub fn find(&self, key: &str) -> Result<Vec<String>> {
        self.ask("find", json!({ "key": key }))
    }

    pub fn observe(&self, handle: &str) -> Result<Seen> {
        self.ask("observe", json!({ "handle": handle }))
    }

    pub fn stop(&self, handle: &str) -> Result<()> {
        self.ask("stop", json!({ "handle": handle }))
    }

    /// The last `bytes` of what the program printed.
    pub fn logs(&self, handle: &str, bytes: u64) -> Result<String> {
        self.ask("logs", json!({ "handle": handle, "bytes": bytes }))
    }

    pub fn fetch(&self, handle: &str, into: &str) -> Result<()> {
        self.ask("fetch", json!({ "handle": handle, "into": into }))
    }
}

/// How an engine is started for a recipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Its one role has a port `http` that answers `/v1/chat/completions`.
    pub launch: Launch,
    /// Fields that go into every request, such as `model`.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub request: Map<String, Value>,
    /// What [`Identity`] must observe, by the paths of a recipe's record.
    pub expect: Record,
}

/// What an engine says it is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Read back from the engine, never repeated from the plan. `engine.build` is always there, and
    /// what it says about its weights is under `subject.weights.`.
    pub record: Record,
    /// Whether a request could change the weights or settings.
    pub mutable: bool,
}

/// An adapter program.
#[derive(Debug, Clone)]
pub struct Program {
    pub argv: Vec<String>,
    pub timeout: Duration,
}

impl Program {
    pub fn call(&self, op: &str, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Answer {
            Ok(Value),
            Refuse(Value),
        }
        let failed = |why: String| StackError::new("adapter_failed", format!("{} {op}: {why}", self.argv.join(" ")));
        let question = json!({ "v": 1, "op": op, "in": input }).to_string();
        let ran = capture(Command::new(&self.argv[0]).args(&self.argv[1..]), question.into(), self.timeout, 64 << 20)
            .map_err(|e| failed(e.to_string()))?;
        let stderr = String::from_utf8_lossy(&ran.stderr[ran.stderr.len().saturating_sub(2000)..]).into_owned();
        match ran.status {
            None => Err(failed(format!("no answer within {:?}\n{stderr}", self.timeout))),
            Some(status) if !status.success() => Err(failed(format!("{status}\n{stderr}"))),
            Some(_) if ran.cut => Err(failed("the answer is longer than 64 MiB".into())),
            Some(_) => match serde_json::from_slice(&ran.stdout) {
                Ok(Answer::Ok(value)) => Ok(value),
                Ok(Answer::Refuse(refusal)) => {
                    let text = |field: &str| refusal[field].as_str().unwrap_or("no reason given").to_string();
                    Err(StackError::new("refused", text("why")).details(vec![refusal.clone()]))
                }
                Err(e) => Err(failed(format!("{e}\n{stderr}"))),
            },
        }
    }

    pub fn ask<T: DeserializeOwned>(&self, op: &str, input: Value) -> Result<T> {
        parse(op, self.call(op, input)?)
    }
}

impl Backend for Program {
    fn call(&self, op: &str, input: Value) -> Result<Value> {
        Program::call(self, op, input)
    }
}

fn parse<T: DeserializeOwned>(op: &str, answer: Value) -> Result<T> {
    serde_json::from_value(answer).map_err(|e| StackError::new("adapter_failed", format!("the answer to {op}: {e}")))
}
