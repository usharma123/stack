//! The contracts with what differs from place to place: backends that run programs and engines that
//! answer requests. An adapter is a program that is asked one thing per start:
//! `{"v":1,"op":…,"in":{…}}` on stdin, and `{"ok":…}` or `{"refuse":{"code","why",…}}` on stdout. It never
//! rounds, substitutes or falls back: what it cannot do as asked it refuses.

use crate::error::{Result, StackError};
use crate::hash::Entry;
use crate::process::capture;
use crate::spec::{Id, Job, Place, Record};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

/// The variable that names the checkpoint to go on from.
pub const RESUME: &str = "STACK_RESUME";

/// What to start, whoever starts it. Texts in `argv` and `env` may hold `{mount:NAME}`, `{port:NAME}`, `{host}`,
/// which is the address to listen on, and `{out}`.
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

impl Launch {
    /// The program of a job. With a checkpoint it is told in `STACK_RESUME` where that is.
    pub fn of(job: &Job, place: &Place, checkpoint: Option<&str>) -> Self {
        let (mut env, mut mounts) = (job.env.clone(), job.inputs.clone());
        if let Some(id) = checkpoint {
            let name = (0..).map(|n| format!("checkpoint{n}")).find(|name| !mounts.contains_key(name)).unwrap();
            env.insert(RESUME.into(), format!("{{mount:{name}}}"));
            mounts.insert(name, id.into());
        }
        let role = Role { name: "main".into(), argv: job.argv.clone(), env, ports: vec![], mounts };
        Self { image: place.image.clone(), network: vec![], grace_s: 10, roles: vec![role] }
    }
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
    /// Whether two programs with a GPU can run at the same time without a wait or a disturbance.
    #[serde(default)]
    pub together: bool,
    /// Whether `network` of a launch reaches the Hugging Face Hub and `keep` gives what such a launch wrote to the next one.
    #[serde(default)]
    pub hub: bool,
    /// Whether it can tell that nobody asks an engine, and ends it as `place.idle_seconds` and `place.yield_seconds` say.
    #[serde(default)]
    pub idle: bool,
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
    /// Why it is not running, such as `time_limit`, `stopped` or `queued behind r4`, or why it is being ended while it runs.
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
    /// How long it ran, once it has ended, or the time that `usd_micro` is for if that is longer. Without it nobody knows,
    /// and it counts as all of `max_seconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u64>,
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
/// - `keep` says that what `fetch` gave from a launch after its end is an artifact with these files, so the backend can
///   mount it for the next launch from where it is. If it fails, nothing is lost: the files are here too. A launch
///   that brought files from the Hub is not fetched: its program has checked them.
/// - `holds` says whether the backend has an artifact, so that nothing has to bring it. Only one with a `hub` is asked.
pub trait Backend {
    fn call(&self, op: &str, input: Value) -> Result<Value>;
}

impl dyn Backend + '_ {
    fn ask<T: Serialize + DeserializeOwned>(&self, op: &str, input: Value) -> Result<T> {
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

    pub fn keep(&self, handle: &str, artifact: &str, files: &[Entry]) -> Result<()> {
        self.ask("keep", json!({ "handle": handle, "artifact": artifact, "files": files }))
    }

    pub fn holds(&self, artifact: &str) -> Result<bool> {
        self.ask("holds", json!({ "artifact": artifact }))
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

/// What an adapter cannot do as asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Refusal {
    pub code: Code,
    pub why: String,
    /// The setting it is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// The format it takes instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    Unsupported,
    UnknownOption,
    WrongFormat,
    TooBig,
    OverLimit,
    NoCapacity,
    Conflict,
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
                    let refusal: Refusal = parse(op, refusal)?;
                    Err(StackError::new("refused", &*refusal.why).details(vec![json!(refusal)]))
                }
                Err(e) => Err(failed(format!("{e}\n{stderr}"))),
            },
        }
    }

    pub fn ask<T: Serialize + DeserializeOwned>(&self, op: &str, input: Value) -> Result<T> {
        parse(op, self.call(op, input)?)
    }
}

impl Backend for Program {
    fn call(&self, op: &str, input: Value) -> Result<Value> {
        Program::call(self, op, input)
    }
}

fn parse<T: Serialize + DeserializeOwned>(op: &str, answer: Value) -> Result<T> {
    let failed = |why: String| StackError::new("adapter_failed", format!("the answer to {op}: {why}"));
    let read = T::deserialize(&answer).map_err(|e| failed(e.to_string()))?;
    if !has_shape_of(&json!(read), &answer) {
        return Err(failed("it has an object where another value belongs, or the other way round".into()));
    }
    Ok(read)
}

/// Whether `answer` has an object wherever `read`, which was read from it, has one, and nowhere else. Serde also reads
/// the fields of a type from an array, by their order, and a word such as `ended` from an object with that one field.
fn has_shape_of(read: &Value, answer: &Value) -> bool {
    match (read, answer) {
        (Value::Object(read), Value::Object(answer)) => {
            read.iter().all(|(name, read)| answer.get(name).is_none_or(|answer| has_shape_of(read, answer)))
        }
        (Value::Object(_), _) | (_, Value::Object(_)) => false,
        (Value::Array(read), Value::Array(answer)) => {
            read.iter().zip(answer).all(|(read, answer)| has_shape_of(read, answer))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Says(Value);

    impl Backend for Says {
        fn call(&self, op: &str, input: Value) -> Result<Value> {
            let argv = ["sh", "-c", "cat > /dev/null; printf %s \"$0\"", &self.0.to_string()].map(String::from).into();
            Program { argv, timeout: Duration::from_secs(5) }.call(op, input)
        }
    }

    /// What Stack makes of the answer to `observe`.
    fn observed(answer: Value) -> std::result::Result<Seen, &'static str> {
        (&Says(answer) as &dyn Backend).observe("h").map_err(|e| e.code)
    }

    #[test]
    fn a_refusal_of_another_shape_or_with_another_code_is_a_failure() {
        let said = json!({ "code": "wrong_format", "why": "no", "needs": "gguf" });
        let refused = (&Says(json!({ "refuse": said })) as &dyn Backend).observe("h").unwrap_err();
        assert_eq!((refused.code, &*refused.message, refused.details), ("refused", "no", vec![said]));
        for refusal in [
            json!({ "code": "unsupported", "why": "no", "extra": 1 }),
            json!({ "code": "unheard_of", "why": "no" }),
            json!({ "code": { "unsupported": null }, "why": "no" }),
            json!({ "code": "unsupported" }),
            json!({ "code": "unsupported", "why": 1 }),
            json!(["unsupported", "no", null, null]),
            json!("no"),
        ] {
            assert_eq!(observed(json!({ "refuse": refusal })), Err("adapter_failed"), "{refusal}");
        }
    }

    #[test]
    fn an_answer_has_the_shape_that_is_asked_for() {
        let seen = observed(json!({ "ok": { "phase": "ended", "exit": 0, "usd_micro": 5 } })).unwrap();
        assert_eq!((seen.phase, seen.exit, seen.usd_micro), (Phase::Ended, Some(0), 5));
        assert_eq!(observed(json!({ "ok": ["ended", 0, null, null, {}, null, 5] })), Err("adapter_failed"));
        assert_eq!(observed(json!({ "ok": { "phase": { "ended": null }, "usd_micro": 5 } })), Err("adapter_failed"));
        let plan = |role: Value| {
            let answer = json!({ "launch": { "grace_s": 1, "roles": [role] }, "expect": { "a": [{}, []] } });
            parse::<Plan>("plan", answer).map(|plan| plan.launch.roles.len()).map_err(|e| e.code)
        };
        assert_eq!(plan(json!({ "name": "engine", "argv": ["true"] })), Ok(1));
        assert_eq!(plan(json!(["engine", ["true"], {}, [], {}])), Err("adapter_failed"));
    }
}
