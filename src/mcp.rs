//! The commands of agents as MCP tools, over standard input and output.

use crate::contract::envelope;
use crate::door::Far;
use crate::drive;
use crate::error::{io_error, Result, StackError};
use crate::home::Home;
use crate::verbs::{self, Written};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{stdin, stdout, BufRead, Write};

/// The versions of the protocol whose messages used here are the same. The first is the newest.
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    experiment: Written,
    key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    line: String,
    recipe: Written,
    hypothesis: Option<String>,
    key: Option<String>,
    #[serde(default)]
    plan: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Audit {
    line: String,
    key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Of {
    name: Option<String>,
    #[serde(default)]
    wait: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct At {
    path: String,
}

fn tools() -> Value {
    let text = |what: &str| json!({ "type": "string", "description": what });
    let written = |what: &str| json!({ "type": ["object", "string"], "description": what });
    let experiment = written(
        "the experiment, or the path of a JSON file that holds it: hypothesis, place (backend, max_seconds, for serve on this machine also idle_seconds and yield_seconds: it ends after so long without a request, the second only if another run waits for the GPU), optionally parent, and one of job (argv, inputs, env), serve (a recipe), measure (recipe, items, scorer, load) and submit (line, recipe). A recipe has weights and engine (adapter, options), optionally system, sampling and lora. Files are paths, runs such as r7, names of artifacts, or hf://ORG/REPO@COMMIT",
    );
    let key = text("a name for this request: asking again with it is the same run, so it is safe to repeat");
    let run = text("a run, such as r7, or its key");
    let tool = |name: &str, what: &str, fields: Value, required: Value| {
        json!({ "name": name, "description": what, "inputSchema": {
            "type": "object", "properties": fields, "required": required, "additionalProperties": false } })
    };
    json!([
        tool("plan", "Check an experiment: what it would start and the most it can cost, without starting it.", json!({ "experiment": experiment }), json!(["experiment"])),
        tool("put", "Store a file or directory and get the name of its bytes.", json!({ "path": text("a file or directory, or a public model at the Hugging Face Hub as hf://ORG/REPO@COMMIT, with /FILE for one file") }), json!(["path"])),
        tool("run", "Start an experiment: a job, an engine that serves, a measurement on your own items, or an exam. Answers at once; ask for the result with status. It goes on when you leave.", json!({ "experiment": experiment, "key": key }), json!(["experiment"])),
        tool("status", "One run with its result, in short, or without a name all Lines and the last 50 runs, each with its parent and how it did.", json!({ "name": run, "wait": { "type": "integer", "minimum": 0, "maximum": 50, "description": "seconds to wait for its end; ask again if it is still open" } }), json!([])),
        tool("logs", "The last 4000 bytes of what each program of a run printed, while it runs or after. Not for an exam.", json!({ "name": run }), json!(["name"])),
        tool("submit", "Ask for the exam of a Line. A pass makes the recipe its best version: then the result has a number as kept_as. Every exam is charged to the allowance, so submit only what your own measurements support. Answers at once; ask for the verdict with status.", json!({ "line": text("the Line"), "recipe": written("a run whose recipe to submit, a recipe, or the path of a JSON file that holds one"), "hypothesis": text("why it should be better"), "key": key, "plan": { "type": "boolean", "description": "only say how large the exam would be; costs nothing" } }), json!(["line", "recipe"])),
        tool("audit", "Measure the best version of a Line against its first one, the anchor, on new questions. submit asks for it with audit_due. It costs no allowance, but a best version that is no better gives way to the one before it. Answers at once; ask for the verdict with status.", json!({ "line": text("the Line"), "key": key }), json!(["line"])),
        tool("stop", "Stop a run and everything it started. If its state is still stopping when this answers, ask again with status.", json!({ "name": run }), json!(["name"])),
        tool("why", "All about a run: its experiment, what it changed and which runs it came from. Or about a Line: its best recipe, its policy, and what each candidate changed with its verdict.", json!({ "name": text("a Line, a run or its key") }), json!(["name"])),
    ])
}

fn call(tool: &str, arguments: Value) -> Result<Value> {
    fn read<T: DeserializeOwned>(arguments: Value) -> Result<T> {
        serde_json::from_value(arguments).map_err(|e| StackError::new("usage", e.to_string()))
    }
    if let Some(far) = Far::named() {
        return far.call(tool, arguments);
    }
    let named = |of: Of| of.name.ok_or_else(|| StackError::new("usage", "name is missing"));
    let home = Home::find(&std::env::current_dir().map_err(|e| io_error("the current directory", e))?)?;
    drive::revive(&home)?;
    match tool {
        "plan" => verbs::plan_file(&home, &read::<Asked>(arguments)?.experiment),
        "put" => verbs::put(&home, &read::<At>(arguments)?.path),
        "run" => read::<Asked>(arguments).and_then(|a| verbs::run(&home, &a.experiment, a.key.as_deref())),
        "status" => read::<Of>(arguments).and_then(|of| verbs::status(&home, of.name.as_deref(), of.wait.min(50))),
        "submit" => read::<Entry>(arguments)
            .and_then(|e| verbs::submit(&home, &e.line, &e.recipe, e.hypothesis, e.key.as_deref(), e.plan)),
        "audit" => read::<Audit>(arguments).and_then(|a| verbs::audit(&home, &a.line, a.key.as_deref())),
        "logs" => verbs::logs(&home, &named(read(arguments)?)?, 4000),
        "stop" => verbs::stop(&home, &named(read(arguments)?)?),
        "why" => verbs::why(&home, &named(read(arguments)?)?),
        _ => Err(StackError::new("usage", format!("there is no tool {tool}"))),
    }
}

/// The answer to one message, or `None` when it asks for none.
fn answer(message: &Value) -> Option<Value> {
    let id = message.get("id")?;
    let params = &message["params"];
    let result = match message["method"].as_str()? {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = VERSIONS.into_iter().find(|v| *v == asked).unwrap_or(VERSIONS[0]);
            let server = json!({ "name": "stack", "version": env!("CARGO_PKG_VERSION") });
            json!({ "protocolVersion": version, "capabilities": { "tools": {} }, "serverInfo": server })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let tool = params["name"].as_str().unwrap_or_default();
            let arguments = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let told = envelope(tool, call(tool, arguments));
            json!({ "content": [{ "type": "text", "text": told.to_string() }], "isError": told["ok"] == false })
        }
        method => {
            let error = json!({ "code": -32601, "message": format!("there is no method {method}") });
            return Some(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Answer one message per line until the input ends. Runs go on after that.
pub fn serve() -> Result<()> {
    let io = |e| io_error("the MCP connection", e);
    for line in stdin().lock().lines() {
        let line = line.map_err(io)?;
        let told = match serde_json::from_str(&line) {
            Ok(message) => answer(&message),
            Err(e) => {
                let error = json!({ "code": -32700, "message": e.to_string() });
                Some(json!({ "jsonrpc": "2.0", "id": null, "error": error }))
            }
        };
        if let Some(told) = told.filter(|_| !line.trim().is_empty()) {
            let mut out = stdout().lock();
            writeln!(out, "{told}").and_then(|()| out.flush()).map_err(io)?;
        }
    }
    Ok(())
}
