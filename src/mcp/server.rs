//! The MCP server loop: JSON-RPC over stdio, with calls running concurrently.
//!
//! Stdin is read on its own thread, so cheap requests (`ping`, `tools/list`, ...) are answered
//! at once, also while a long `tools/call` runs. Each `tools/call` runs on a worker thread.
//! Calls on the same checkout run one at a time, in the order they arrived; calls on different
//! checkouts run concurrently. Admission is bounded before any thread is made: at most
//! [`MAX_RUNNING`] calls run (each on one worker, plus a heartbeat when it asked for progress),
//! a call waits without a thread while its checkout is busy or every worker is, and once
//! [`MAX_WAITING`] calls wait, a new one is refused at once with a JSON-RPC error saying to retry.
//! A waiting call can be cancelled; it never runs and is not answered. When input ends, every
//! accepted call can finish unless cancelled or interrupted by shutdown. Input is read a line (one message) at a
//! time, at most [`MAX_FRAME`] bytes of it: a longer line is skipped to its end and answered with
//! an `invalid request` error (id `null`), nothing else changing. At most [`MAX_PENDING_FRAMES`]
//! lines read wait to be handled; the reader waits past that (the client's writes then block),
//! never what a call ending or input ending tells the loop. `notifications/cancelled` stops an in-flight call through its
//! [`Cancel`], which ends it exactly as its deadline would (subprocesses killed with their
//! process groups, launched services recorded), and no response is sent for it. A call that
//! carries `_meta.progressToken` gets `notifications/progress` for each lifecycle step and a
//! heartbeat while it runs. Every message is written whole, one per line, under one lock.
//!
//! When a call names no `dir`, its checkout is the client's single MCP root: the server asks
//! for `roots/list` once the client is initialized (and again on
//! `notifications/roots/list_changed`) and holds calls that need the answer until it arrives,
//! or [`ROOTS_WAIT`] passes. It never falls back to its own working directory.

use super::{call_at, needs_roots, negotiate, resolve_call, tools_for, Policy, Profile, Target};
use crate::process::Cancel;
use serde_json::{json, Value};
#[cfg(test)]
use std::collections::BTreeSet;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Calls running at once, each on its own worker thread.
const MAX_RUNNING: usize = 16;

/// Calls accepted but not running (waiting for their checkout, a worker or the client's roots).
/// One more is refused rather than held.
const MAX_WAITING: usize = 256;

/// The JSON-RPC error code of a call refused because [`MAX_WAITING`] calls already wait.
const BUSY: i64 = -32000;

/// The longest line (one message, or one batch) read; a longer one is answered with an error.
const MAX_FRAME: usize = 4 * 1024 * 1024;

/// Lines read and not yet handled by the loop: the reader waits for room past it.
const MAX_PENDING_FRAMES: usize = 16;

/// How long calls that need the client's roots wait for its `roots/list` answer.
const ROOTS_WAIT: Duration = Duration::from_secs(5);

/// Time between heartbeat progress notifications of a call that asked for progress.
const HEARTBEAT: Duration = Duration::from_secs(10);

/// The only protocol revision that allows JSON-RPC batches.
const BATCH_VERSION: &str = "2025-03-26";

/// The agent guide, served as the `stack://guide` resource.
const GUIDE: &str = include_str!("../../docs/user/agents.md");
const GUIDE_URI: &str = "stack://guide";

/// MCP log levels, least severe first.
const LEVELS: [&str; 8] = ["debug", "info", "notice", "warning", "error", "critical", "alert", "emergency"];

/// The level `notifications/message` starts at, until the client sets one: `warning`.
const DEFAULT_LOG_LEVEL: usize = 3;

/// Run a call with the checkout (or error) determined when it entered the queue.
type Caller = Arc<dyn Fn(&Value, Target) -> Value + Send + Sync>;

/// What the loop waits for.
enum Event {
    Line(std::io::Result<String>),
    /// A line longer than [`MAX_FRAME`] was skipped.
    Oversized,
    /// Input ended.
    End,
    /// A call ended (answered or not), freeing its worker and its checkout.
    Done(Option<PathBuf>),
}

/// Serve `profile`'s tools until `input` ends, then let calls in flight finish and answer them.
/// `tools/list` lists only the tools `profile` offers, and `tools/call` refuses the others.
pub fn serve(input: impl BufRead + Send + 'static, output: impl Write + Send + 'static, profile: Profile, policy: Policy) -> std::io::Result<()> {
    // The dispatcher can still end signal shutdown if any worker, heartbeat
    // or the server loop itself is blocked in Out::send. Ordinary EOF drains
    // accepted calls without starting a shutdown clock.
    #[cfg(unix)]
    crate::process::start_mcp_shutdown()?;
    let admission = policy.clone();
    serve_with(input, output, Arc::new(move |params, target| call_at(profile, &admission, params, target)), profile, policy)
}

fn serve_with(input: impl BufRead + Send + 'static, output: impl Write + Send + 'static, caller: Caller, profile: Profile, policy: Policy) -> std::io::Result<()> {
    serve_signalled(input, output, caller, profile, policy, Arc::new(|| crate::process::passed_on().is_some()))
}

/// Whether a signal that would have ended the server came (see the loop).
type Signalled = Arc<dyn Fn() -> bool + Send + Sync>;

fn serve_signalled(input: impl BufRead + Send + 'static, output: impl Write + Send + 'static, caller: Caller, profile: Profile, policy: Policy, signalled: Signalled) -> std::io::Result<()> {
    let (events, received) = mpsc::channel();
    let credit = Arc::new(Credit::default());
    {
        let (events, credit) = (events.clone(), credit.clone());
        std::thread::spawn(move || read_frames(input, &events, &credit));
    }
    let mut server = Server::new(Arc::new(Out(Mutex::new(Box::new(output)))), caller, events, profile, policy);
    server.signalled = signalled;
    let result = loop {
        // A signal that would have ended the server was passed on to the command a call ran
        // instead: nothing more starts, and the server ends as the signal asked once the calls
        // in flight are answered or the dispatcher's deadline expires.
        if server.stopping() {
            server.drop_waiting();
            break Ok(());
        }
        let next = match server.roots_deadline() {
            Some(at) => received.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => received.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match next {
            Ok(Event::Line(Ok(line))) => {
                server.line(&line);
                credit.give();
            }
            Ok(Event::Oversized) => {
                server.oversized();
                credit.give();
            }
            Ok(Event::Line(Err(e))) => break Err(e),
            Ok(Event::Done(project)) => server.done(project),
            Err(RecvTimeoutError::Timeout) => server.roots_failed("the client did not answer roots/list in time"),
            Ok(Event::End) | Err(RecvTimeoutError::Disconnected) => break Ok(()),
        }
    };
    server.finish(&received);
    result
}

/// Room for lines read and not yet handled: at most [`MAX_PENDING_FRAMES`].
#[derive(Default)]
struct Credit {
    pending: Mutex<usize>,
    room: std::sync::Condvar,
}

impl Credit {
    /// Wait for room for one more line.
    fn take(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *pending >= MAX_PENDING_FRAMES {
            pending = self.room.wait(pending).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *pending += 1;
    }

    /// A line was handled.
    fn give(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *pending = pending.saturating_sub(1);
        self.room.notify_one();
    }
}

/// One line of input, as read.
enum Frame {
    Line(String),
    /// Longer than [`MAX_FRAME`]: skipped to its end, nothing of it kept.
    Oversized,
}

/// Read `input` line by line into `events`, each line only once there is room for it (see
/// [`Credit`]), then [`Event::End`]. A read error, or a line that is not UTF-8, ends it as an
/// `Event::Line` error.
fn read_frames(mut input: impl BufRead, events: &mpsc::Sender<Event>, credit: &Credit) {
    loop {
        credit.take();
        let event = match read_frame(&mut input, MAX_FRAME) {
            Ok(Some(Frame::Line(line))) => Event::Line(Ok(line)),
            Ok(Some(Frame::Oversized)) => Event::Oversized,
            Ok(None) => {
                let _ = events.send(Event::End);
                return;
            }
            Err(e) => {
                let _ = events.send(Event::Line(Err(e)));
                return;
            }
        };
        if events.send(event).is_err() {
            return;
        }
    }
}

/// The next line of `input` without its line ending (`\n` or `\r\n`), as `BufRead::lines` reads
/// it, but holding at most `max` bytes of it; `None` at the end of input.
fn read_frame(input: &mut impl BufRead, max: usize) -> std::io::Result<Option<Frame>> {
    let mut line = Vec::new();
    let (mut over, mut any, mut ended) = (false, false, false);
    while !ended {
        let buf = match input.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            break;
        }
        any = true;
        let newline = buf.iter().position(|b| *b == b'\n');
        let chunk = &buf[..newline.unwrap_or(buf.len())];
        if !over && line.len() + chunk.len() > max {
            over = true;
            line = Vec::new();
        }
        if !over {
            line.extend_from_slice(chunk);
        }
        let used = newline.map_or(buf.len(), |at| at + 1);
        ended = newline.is_some();
        input.consume(used);
    }
    if !any {
        return Ok(None);
    }
    if over {
        return Ok(Some(Frame::Oversized));
    }
    if ended && line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map(|l| Some(Frame::Line(l))).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "stream did not contain valid UTF-8"))
}

/// The output stream; one message at a time.
struct Out(Mutex<Box<dyn Write + Send>>);

impl Out {
    fn send(&self, message: &Value) {
        // Independent workers can encode in parallel. Only the write and flush
        // of one complete line need the shared output lock.
        let mut line = serde_json::to_vec(message).expect("JSON-RPC message serializes");
        line.push(b'\n');
        let mut out = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = out.write_all(&line).and_then(|()| out.flush());
    }
}

/// Where a request's response goes: straight out, or into the batch it arrived in.
#[derive(Clone)]
enum Reply {
    Direct(Arc<Out>),
    Batch(Arc<Batch>),
}

impl Reply {
    fn ok(&self, id: &Value, result: Value) {
        let mut response = json!({ "jsonrpc": "2.0", "id": id });
        response["result"] = result;
        self.send(response);
    }

    fn error(&self, id: &Value, code: i64, message: impl Into<String>) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } }));
    }

    fn send(&self, response: Value) {
        match self {
            Reply::Direct(out) => out.send(&response),
            Reply::Batch(batch) => batch.add(Some(response)),
        }
    }

    /// No response will come (a cancelled request).
    fn skip(&self) {
        if let Reply::Batch(batch) = self {
            batch.add(None);
        }
    }

    /// A response is still owed.
    fn expect(&self) {
        if let Reply::Batch(batch) = self {
            batch.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0 += 1;
        }
    }
}

/// The responses of one batch, sent together once the last owed one is in.
struct Batch {
    out: Arc<Out>,
    /// Responses still owed, and those collected.
    state: Mutex<(usize, Vec<Value>)>,
}

impl Batch {
    fn add(&self, response: Option<Value>) {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.1.extend(response);
        state.0 -= 1;
        if state.0 == 0 && !state.1.is_empty() {
            self.out.send(&Value::Array(std::mem::take(&mut state.1)));
        }
    }
}

enum Roots {
    /// The client offers none.
    Unsupported,
    /// Asked for (or about to be); calls that need them wait. `since` starts [`ROOTS_WAIT`].
    Pending { since: Instant, asked: Option<String> },
    Known(Vec<PathBuf>),
    Failed,
}

struct Server {
    out: Arc<Out>,
    caller: Caller,
    events: mpsc::Sender<Event>,
    /// The tools `tools/list` lists.
    profile: Profile,
    policy: Policy,
    /// The protocol revision `initialize` settled on.
    version: &'static str,
    client_roots: bool,
    roots: Roots,
    requests_sent: u64,
    /// Calls waiting for the client's roots, in arrival order.
    deferred: VecDeque<(Value, Reply)>,
    /// The [`Cancel`] of each call in flight, by its request id.
    inflight: Arc<Mutex<HashMap<String, Cancel>>>,
    /// Calls accepted and not started, in arrival order: see [`Server::admit`].
    waiting: VecDeque<Waiting>,
    /// Checkouts with a call running, and whether it is creating their manifest.
    busy: HashMap<PathBuf, bool>,
    /// Calls running, at most [`MAX_RUNNING`].
    running: usize,
    workers: Vec<JoinHandle<()>>,
    /// The least severe of [`LEVELS`] sent as `notifications/message`.
    log_level: usize,
    /// Whether a signal that ends the server came: nothing starts from then on.
    signalled: Signalled,
    /// Calls not started were dropped for one: none is admitted again.
    stopped: bool,
    /// Run on a call's worker just before its admission point (see [`Server::start`]).
    #[cfg(test)]
    before_admission: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Captures bounded stderr warnings emitted when an explicit cancellation discards an
    /// unconfirmed cleanup result (instead of writing to process stderr in unit tests).
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    on_cancelled_warning: Option<Arc<dyn Fn(&str) + Send + Sync>>,
}

impl Server {
    fn new(out: Arc<Out>, caller: Caller, events: mpsc::Sender<Event>, profile: Profile, policy: Policy) -> Self {
        Server {
            out,
            caller,
            events,
            profile,
            policy,
            version: super::PROTOCOL_VERSIONS[0],
            client_roots: false,
            roots: Roots::Unsupported,
            requests_sent: 0,
            deferred: VecDeque::new(),
            inflight: Arc::default(),
            waiting: VecDeque::new(),
            busy: HashMap::new(),
            running: 0,
            workers: Vec::new(),
            log_level: DEFAULT_LOG_LEVEL,
            signalled: Arc::new(|| crate::process::passed_on().is_some()),
            stopped: false,
            #[cfg(test)]
            before_admission: None,
            #[cfg(test)]
            on_cancelled_warning: None,
        }
    }

    /// A signal ends the server: nothing waiting may start.
    fn stopping(&self) -> bool {
        self.stopped || (self.signalled)()
    }

    /// A line longer than [`MAX_FRAME`] was skipped: said once, with no id (none was read), and
    /// nothing else changes (the protocol revision, calls in line).
    fn oversized(&self) {
        self.out.send(&json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32600,
            "message": format!("invalid request: a message longer than {MAX_FRAME} bytes was skipped unread"),
            "data": { "limit": MAX_FRAME } } }));
    }

    fn line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let direct = Reply::Direct(self.out.clone());
        match serde_json::from_str::<Value>(line) {
            Err(e) => direct.error(&Value::Null, -32700, format!("parse error: {e}")),
            Ok(Value::Array(items)) => self.batch(items),
            Ok(message) => self.message(message, direct),
        }
    }

    fn batch(&mut self, items: Vec<Value>) {
        let direct = Reply::Direct(self.out.clone());
        if self.version != BATCH_VERSION {
            return direct.error(&Value::Null, -32600, format!("JSON-RPC batches are not supported in protocol version {}; send one message per line", self.version));
        }
        if items.is_empty() {
            return direct.error(&Value::Null, -32600, "invalid request: empty batch");
        }
        // One owed response holds the batch open until every item is dispatched.
        let batch = Reply::Batch(Arc::new(Batch { out: self.out.clone(), state: Mutex::new((1, Vec::new())) }));
        for item in items {
            self.message(item, batch.clone());
        }
        batch.skip();
    }

    fn message(&mut self, message: Value, reply: Reply) {
        let id = message.get("id").cloned();
        match (message.get("method").and_then(Value::as_str).map(String::from), id) {
            (None, Some(id)) if message.get("result").is_some() || message.get("error").is_some() => self.response(&id, &message),
            (Some(method), Some(id)) => {
                reply.expect();
                self.request(&method, id, message, reply);
            }
            (Some(method), None) => self.notification(&method, &message["params"]),
            (None, id) => {
                reply.expect();
                reply.error(&id.unwrap_or(Value::Null), -32600, "invalid request: no method");
            }
        }
    }

    fn request(&mut self, method: &str, id: Value, message: Value, reply: Reply) {
        let params = &message["params"];
        match method {
            "initialize" => {
                self.version = negotiate(params["protocolVersion"].as_str());
                self.client_roots = params["capabilities"]["roots"].is_object();
                if self.client_roots {
                    self.roots = Roots::Pending { since: Instant::now(), asked: None };
                }
                reply.ok(&id, json!({
                    "protocolVersion": self.version,
                    "capabilities": { "tools": { "listChanged": false }, "resources": { "listChanged": false }, "logging": {} },
                    "serverInfo": { "name": "stack", "title": "Stack", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": self.profile.instructions(&self.policy),
                }));
            }
            "ping" => reply.ok(&id, json!({})),
            "tools/list" => {
                let mut list = json!({});
                list["tools"] = tools_for(self.profile, &self.policy);
                reply.ok(&id, list);
            }
            "resources/list" => reply.ok(&id, json!({ "resources": [{
                "uri": GUIDE_URI, "name": "guide", "title": "Stack agent guide", "mimeType": "text/markdown",
                "description": "How a coding agent uses Stack: the tools, the loop, reading results, timeouts and arguments",
                "size": GUIDE.len(),
            }] })),
            "resources/templates/list" => reply.ok(&id, json!({ "resourceTemplates": [] })),
            "resources/read" => match params["uri"].as_str() {
                Some(GUIDE_URI) => reply.ok(&id, json!({ "contents": [{ "uri": GUIDE_URI, "mimeType": "text/markdown", "text": GUIDE }] })),
                uri => reply.send(json!({ "jsonrpc": "2.0", "id": id, "error": {
                    "code": -32002, "message": format!("resource not found: {}", uri.unwrap_or("(no uri)")), "data": { "uri": params["uri"] } } })),
            },
            "logging/setLevel" => match LEVELS.iter().position(|l| Some(*l) == params["level"].as_str()) {
                Some(level) => {
                    self.log_level = level;
                    reply.ok(&id, json!({}));
                }
                None => reply.error(&id, -32602, format!("invalid params: level must be one of {}", LEVELS.join(", "))),
            },
            "tools/call" => {
                if self.waiting.len() + self.deferred.len() >= MAX_WAITING {
                    return reply.send(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": BUSY,
                        "message": format!("server busy: {MAX_WAITING} calls are waiting to start; retry once some finish"),
                        "data": { "retryable": true, "running": self.running, "waiting": MAX_WAITING } } }));
                }
                // Calls after a held one are held too, so calls on one checkout keep their order.
                if matches!(self.roots, Roots::Pending { .. }) && (needs_roots(self.profile, &self.policy, params) || !self.deferred.is_empty()) {
                    self.ask_roots_once();
                    self.deferred.push_back((message, reply));
                } else {
                    self.accept(message, reply);
                }
            }
            _ => reply.error(&id, -32601, format!("method not found: {method}")),
        }
    }

    fn notification(&mut self, method: &str, params: &Value) {
        match method {
            "notifications/initialized" => {
                if self.client_roots {
                    self.ask_roots_once();
                }
            }
            "notifications/roots/list_changed" if self.client_roots => {
                // Calls arriving from now on wait for the new list, not the old one.
                self.roots = Roots::Pending { since: Instant::now(), asked: None };
                self.ask_roots_once();
            }
            "notifications/cancelled" => self.cancel(&params["requestId"]),
            _ => {}
        }
    }

    /// A response to a request this server sent: only `roots/list` is ever asked.
    fn response(&mut self, id: &Value, message: &Value) {
        let Roots::Pending { asked: Some(asked), .. } = &self.roots else { return };
        if id.as_str() != Some(asked.as_str()) {
            return;
        }
        if let Some(error) = message.get("error") {
            return self.roots_failed(&format!("the client answered roots/list with an error: {error}"));
        }
        let Some(roots) = message["result"]["roots"].as_array() else {
            return self.roots_failed("invalid roots/list response");
        };
        // A root that is not a local directory names no checkout.
        let paths: Vec<PathBuf> = roots.iter().filter_map(|r| r["uri"].as_str().and_then(file_uri_path)).collect();
        if paths.len() < roots.len() {
            if self.policy.scope.is_some() {
                return self.roots_failed("unusable client root in scoped server");
            }
            self.log(3, json!({ "message": "ignored client roots that are not file:// URIs", "roots": roots }));
        }
        self.roots = Roots::Known(paths);
        self.run_deferred();
    }

    /// Ask the client for its roots, unless already asked.
    fn ask_roots_once(&mut self) {
        let Roots::Pending { asked, .. } = &mut self.roots else { return };
        if asked.is_some() {
            return;
        }
        self.requests_sent += 1;
        let id = format!("stack-roots-{}", self.requests_sent);
        *asked = Some(id.clone());
        self.out.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "roots/list" }));
    }

    /// When held calls stop waiting for roots.
    fn roots_deadline(&self) -> Option<Instant> {
        match &self.roots {
            Roots::Pending { since, .. } if !self.deferred.is_empty() => Some(*since + ROOTS_WAIT),
            _ => None,
        }
    }

    /// Carry on without roots (`why` says why, in a warning to the client): calls that name no
    /// `dir` then fail with a usage error.
    fn roots_failed(&mut self, why: &str) {
        if matches!(self.roots, Roots::Pending { .. }) {
            self.log(3, json!({ "message": format!("{why}; calls must pass `dir`") }));
            self.roots = Roots::Failed;
        }
        self.run_deferred();
    }

    fn run_deferred(&mut self) {
        while let Some((message, reply)) = self.deferred.pop_front() {
            self.accept(message, reply);
        }
    }

    /// `notifications/message` at `level` (an index into [`LEVELS`]), if the client wants it.
    fn log(&self, level: usize, data: Value) {
        if level >= self.log_level {
            self.out.send(&json!({ "jsonrpc": "2.0", "method": "notifications/message", "params": { "level": LEVELS[level], "logger": "stack", "data": data } }));
        }
    }

    /// Stop the call `request` names: one in flight ends as at its deadline, one still held
    /// for roots is dropped. Neither is answered.
    fn cancel(&mut self, request: &Value) {
        if request.is_null() {
            return;
        }
        if let Some(cancel) = self.inflight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&request.to_string()) {
            cancel.cancel();
            return;
        }
        if let Some(at) = self.waiting.iter().position(|w| w.message["id"] == *request) {
            if let Some(w) = self.waiting.remove(at) {
                w.reply.skip();
            }
            return;
        }
        if let Some(at) = self.deferred.iter().position(|(m, _)| m["id"] == *request) {
            if let Some((_, reply)) = self.deferred.remove(at) {
                reply.skip();
            }
        }
    }

    /// Calls not started yet are dropped unanswered, and none starts from now on: a signal ends
    /// the server (see the loop). A batch each was in is owed nothing more for it, so the rest
    /// of that batch's responses still go out.
    fn drop_waiting(&mut self) {
        self.stopped = true;
        for (_, reply) in self.deferred.drain(..) {
            reply.skip();
        }
        for w in self.waiting.drain(..) {
            w.reply.skip();
        }
    }

    /// A call below an unfinished init waits for that project. A failed or
    /// cancelled init must not send the call to an enclosing project's services.
    fn target(&self, params: &Value) -> Target {
        let roots = match &self.roots {
            Roots::Failed if self.policy.scope.is_some() && needs_roots(self.profile, &self.policy, params) => {
                return Err(crate::error::StackError::new("scope_denied", "client roots unavailable, pass an explicit `dir`"));
            }
            Roots::Known(roots) => Some(roots.as_slice()),
            Roots::Failed | Roots::Unsupported | Roots::Pending { .. } => None,
        };
        let Some(mut d) = resolve_call(self.profile, &self.policy, params, roots)? else { return Ok(None) };
        if d.from != d.stop {
            let running = self.busy.iter().filter_map(|(path, init)| init.then_some(path));
            let queued = self.waiting.iter().filter(|w| w.message["params"]["name"] == "stack_init").filter_map(Waiting::project);
            for path in running.chain(queued) {
                if path.starts_with(&d.stop) && d.from.starts_with(path) {
                    d.found &= d.root == *path;
                    d.root.clone_from(path);
                    d.stop.clone_from(path);
                }
            }
        }
        Ok(Some(d))
    }

    /// Fix the checkout on the reading thread so a later change of roots or
    /// symlink cannot move a call out of the queue it joined.
    fn accept(&mut self, message: Value, reply: Reply) {
        let target = self.target(&message["params"]);
        self.waiting.push_back(Waiting { message, reply, target });
        self.admit();
    }

    /// Start waiting calls, oldest first, while a worker is free: each whose checkout has no
    /// call running (one on no checkout always may). A call passed over keeps its place, so the
    /// next call on a checkout is always the oldest one waiting for it.
    ///
    /// Once a signal came, none starts, whatever asked (a call ending, roots arriving, input
    /// ending): every waiting call is dropped instead. That check, like the loop's, only keeps
    /// calls from getting a worker; whether a call's tool runs is settled on its worker, at its
    /// admission point (see [`Server::start`]).
    fn admit(&mut self) {
        if self.stopping() {
            return self.drop_waiting();
        }
        let mut at = 0;
        while at < self.waiting.len() && self.running < MAX_RUNNING {
            if self.waiting[at].project().is_some_and(|p| self.busy.contains_key(p)) {
                at += 1;
                continue;
            }
            if let Some(call) = self.waiting.remove(at) {
                self.start(call);
            }
        }
    }

    /// A call ended: its worker and checkout are free for the next.
    fn done(&mut self, project: Option<PathBuf>) {
        self.running = self.running.saturating_sub(1);
        if let Some(project) = project {
            self.busy.remove(&project);
        }
        self.admit();
    }

    /// Give `call` a worker. Every call reaches its tool only through here, whatever started it
    /// (arriving, roots arriving, a call ending, input ending).
    ///
    /// The call's admission point is on that worker, just before the tool is called: the tool
    /// runs only if the call was not cancelled and no signal that ends the server has been seen
    /// ([`Server::signalled`]) by then. A signal seen after the loop's or [`Server::admit`]'s
    /// check, and before that point, drops the call as a waiting one is dropped: unanswered, its
    /// batch owed nothing more for it, its worker ending and freeing its checkout. A signal
    /// that comes after that point comes during the call, and is handled as one coming while
    /// any call runs (passed on to the commands it runs, or ending Stack while it runs none;
    /// see [`crate::process::passed_on`]): the check and the tool's first step are not one
    /// atomic step, and nothing here makes them one.
    fn start(&mut self, call: Waiting) {
        let project = call.project().cloned();
        let Waiting { mut message, reply, target } = call;
        let id = message["id"].clone();
        let key = id.to_string();
        let cancel = Cancel::new();
        self.inflight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), cancel.clone());
        self.running += 1;
        if let Some(project) = &project {
            self.busy.insert(project.clone(), message["params"]["name"] == "stack_init");
        }
        let params = message["params"].take();
        let (out, caller, inflight, signalled) = (self.out.clone(), self.caller.clone(), self.inflight.clone(), self.signalled.clone());
        #[cfg(test)]
        let before_admission = self.before_admission.clone();
        #[cfg(test)]
        let on_cancelled_warning = self.on_cancelled_warning.clone();
        let ended = Ended { events: self.events.clone(), project };
        self.workers.retain(|w| !w.is_finished());
        let failed_reply = reply.clone();
        let spawned = std::thread::Builder::new().name("stack-mcp-call".into()).spawn(move || {
            let _ended = ended;
            #[cfg(test)]
            if let Some(seam) = &before_admission {
                seam();
            }
            // The admission point.
            let admitted = !cancel.is_cancelled() && !signalled();
            let outcome = admitted.then(|| {
                let token = &params["_meta"]["progressToken"];
                let progress = (token.is_string() || token.is_i64() || token.is_u64())
                    .then(|| Progress::start(out.clone(), token.clone(), params["name"].as_str().unwrap_or_default()));
                let outcome = {
                    let _cancel = crate::process::cancellation_scope(Some(cancel.clone()));
                    let _progress = crate::progress::scope(progress.as_ref().map(Progress::sink));
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| caller(&params, target)))
                };
                // The heartbeat stops before the response: no progress follows it.
                drop(progress);
                outcome
            });
            inflight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&key);
            match outcome {
                // Cancelled, or dropped for a signal at its admission: no response. If a running
                // call finished with unconfirmed session cleanup and deferred signal shutdown has
                // not taken ownership of this call's report, emit a bounded best-effort warning
                // before discarding the result.
                _ if cancel.is_cancelled() => {
                    if let Some(Ok(result)) = &outcome {
                        let tool = params["name"].as_str().unwrap_or("tool");
                        if let Some(warning) = super::cancelled_unconfirmed_warning(tool, result) {
                            if !cancel.shutdown_owned_report() {
                                let line = format!("stack: {warning}\n");
                                #[cfg(test)]
                                if let Some(sink) = &on_cancelled_warning {
                                    sink(&line);
                                } else {
                                    crate::process::write_best_effort_stderr(line.as_bytes(), Duration::from_millis(500));
                                }
                                #[cfg(not(test))]
                                crate::process::write_best_effort_stderr(line.as_bytes(), Duration::from_millis(500));
                            }
                        }
                    }
                    reply.skip();
                }
                Some(Ok(result)) => reply.ok(&id, result),
                Some(Err(_)) => reply.error(&id, -32603, "internal error: the call panicked"),
                None => reply.skip(),
            }
        });
        match spawned {
            Ok(worker) => self.workers.push(worker),
            // The closure, and its `Ended`, were dropped: the worker and checkout are freed by
            // the `Done` it sent.
            Err(e) => {
                self.inflight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&message["id"].to_string());
                failed_reply.error(&message["id"], -32603, format!("internal error: no thread for the call: {e}"));
            }
        }
    }

    /// Calls still held for roots run without them; then every call accepted runs, as workers
    /// free up, and is answered (unless a signal passed on to a command ends the server first:
    /// then only the calls running finish).
    fn finish(&mut self, received: &mpsc::Receiver<Event>) {
        if matches!(self.roots, Roots::Pending { .. }) {
            self.roots_failed("the client closed the connection before answering roots/list");
        }
        while self.running > 0 {
            if self.stopping() {
                self.drop_waiting();
            }
            match received.recv() {
                Ok(Event::Done(project)) => self.done(project),
                // Nothing more is read once input ended or failed.
                Ok(Event::Line(_) | Event::Oversized | Event::End) => {}
                Err(_) => break,
            }
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// A call accepted and not started: see [`Server::admit`].
struct Waiting {
    message: Value,
    reply: Reply,
    target: Target,
}

impl Waiting {
    fn project(&self) -> Option<&PathBuf> {
        self.target.as_ref().ok()?.as_ref().map(|d| &d.root)
    }
}

/// Says a call ended when dropped, also on a panic outside the caller.
struct Ended {
    events: mpsc::Sender<Event>,
    project: Option<PathBuf>,
}

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.events.send(Event::Done(self.project.take()));
    }
}

/// `notifications/progress` for one call: each lifecycle step, and a heartbeat until dropped.
struct Progress {
    shared: Arc<ProgressState>,
    stop: Option<mpsc::Sender<()>>,
    heartbeat: Option<JoinHandle<()>>,
}

struct ProgressState {
    out: Arc<Out>,
    token: Value,
    tool: String,
    started: Instant,
    /// Notifications sent (each one's `progress`), and the last step reported.
    state: Mutex<(u64, String)>,
}

impl ProgressState {
    fn notify(&self, step: Option<String>) {
        // Held while sending, so `progress` only ever increases on the wire.
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0 += 1;
        let message = match step {
            Some(step) => {
                state.1 = step.clone();
                format!("{}: {step}", self.tool)
            }
            None => format!("{}: still working ({}s; last: {})", self.tool, self.started.elapsed().as_secs(), state.1),
        };
        self.out.send(&json!({ "jsonrpc": "2.0", "method": "notifications/progress",
            "params": { "progressToken": self.token, "progress": state.0, "message": message } }));
    }
}

impl Progress {
    fn start(out: Arc<Out>, token: Value, tool: &str) -> Self {
        let shared = Arc::new(ProgressState { out, token, tool: tool.to_string(), started: Instant::now(), state: Mutex::new((0, String::new())) });
        shared.notify(Some("started".into()));
        let (stop, stopped) = mpsc::channel::<()>();
        let beat = shared.clone();
        let heartbeat = std::thread::spawn(move || {
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(HEARTBEAT) {
                beat.notify(None);
            }
        });
        Progress { shared, stop: Some(stop), heartbeat: Some(heartbeat) }
    }

    fn sink(&self) -> crate::progress::Sink {
        let shared = self.shared.clone();
        Arc::new(move |step: &str, status: &str| shared.notify(Some(format!("{step} {status}"))))
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(heartbeat) = self.heartbeat.take() {
            let _ = heartbeat.join();
        }
    }
}

/// `file:///path` (or `file://localhost/path`) as a path; anything else is not a local root.
fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (bytes[i], bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(hi), Some(lo)) => {
                decoded.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (b, _, _) => {
                decoded.push(b);
                i += 1;
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(String::from_utf8_lossy(&decoded).into_owned()))
    }
}

#[cfg(test)]
mod tests;
