//! Artifacts whose files are at the Hugging Face Hub, at one commit of a public repository. Such an artifact has its record
//! and beside it its origin. The files come here when something here needs them, and to a backend that can fetch them by a
//! launch of their own, so that they need not come here at all.

use crate::adapter::{Launch, Program, Role};
use crate::drive::built_in;
use crate::error::{Result, StackError};
use crate::hash::{canon, tree_digest, Entry};
use crate::home::{make_dir, write, Home};
use crate::spec::{Id, Place};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const PROGRAM: &str = include_str!("../adapters/hub.py");
/// Where the Hub answers and where it sends those who ask for a file.
const HOSTS: [&str; 3] = ["huggingface.co", "*.huggingface.co", "*.hf.co"];
/// The slowest that files may come to a backend, in bytes per second, and the seconds that they have beside that.
const SLOWEST: u64 = 20_000_000;
const BEGIN_S: u64 = 600;

/// Whether `name` stands for files at the Hub, such as `hf://ORG/REPO@COMMIT`.
pub fn is_origin(name: &str) -> bool {
    name.starts_with("hf://")
}

/// The address of the Hub. Only tests name another one.
fn hub() -> String {
    std::env::var("STACK_HUB").unwrap_or_else(|_| "https://huggingface.co".into())
}

fn ask<T: Serialize + DeserializeOwned>(home: &Home, op: &str, input: Value, seconds: u64) -> Result<T> {
    let argv = vec!["python3".into(), built_in(home, "hub", PROGRAM)?];
    Program { argv, timeout: Duration::from_secs(seconds) }.ask(op, input)
}

/// Store what `origin` names without its files, under the name that they would get if they were put from a directory. The
/// last origin of an artifact counts for the runs that are accepted from then on.
pub fn put(home: &Home, store: &str, origin: &str) -> Result<Id> {
    let files: Vec<Entry> = ask(home, "list", json!({ "hub": hub(), "origin": origin }), 600)?;
    let (id, dir) = (tree_digest(&files), home.root.join(store));
    make_dir(&dir)?;
    write(&dir.join(&id).with_extension("json"), &canon(&json!({ "v": 1, "files": files }))?)?;
    write(&dir.join(&id).with_extension("origin"), origin.as_bytes())?;
    home.check(store, &id).map(|()| id)
}

/// Bring the files of the artifact `id` here. On this disk they can be others than at the Hub, if it has one name for `A` and `a`.
pub fn bring(home: &Home, store: &str, id: &str, origin: &str) -> Result<PathBuf> {
    let input = |into: &Path| json!({ "hub": hub(), "origin": origin, "artifact": id, "into": into });
    let brought = home.fill(store, |part| ask(home, "bring", input(part), 86_400))?;
    if brought != id {
        return Err(StackError::new(
            "bytes_wrong",
            format!("the files of {origin} do not stay what they are on this disk"),
        ));
    }
    Ok(home.root.join(store).join(brought))
}

/// What brings the artifact `id` from its `origin` to a backend. It writes the files to `{out}`, and ends well only if they
/// make the name.
pub fn launch(home: &Home, id: &str, origin: &str, backend: &str) -> Result<(Launch, Place)> {
    let bytes: u64 = home.files("artifacts", id)?.iter().map(|file| file.size).sum();
    let input = json!({ "hub": hub(), "origin": origin, "artifact": id, "into": "{out}" });
    let question = json!({ "op": "bring", "in": input }).to_string();
    let argv = ["python3", "-c", PROGRAM, &question].map(String::from).into();
    let role = Role { name: "main".into(), argv, env: BTreeMap::new(), ports: vec![], mounts: BTreeMap::new() };
    let network = HOSTS.map(String::from).into();
    let max_seconds = BEGIN_S + bytes / SLOWEST;
    let place = Place {
        backend: backend.into(),
        device: None,
        gpus: 0,
        max_seconds,
        idle_seconds: None,
        yield_seconds: None,
        image: None,
    };
    Ok((Launch { image: None, network, grace_s: 10, roles: vec![role] }, place))
}
