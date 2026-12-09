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
//! call already accepted still runs and is answered. Input is read a line (one message) at a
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

#[cfg(test)]
use super::call;
use super::{call_in, needs_roots, negotiate, project_key, tools_for, Policy, Profile};
use crate::process::Cancel;
use serde_json::{json, Value};
#[cfg(test)]
use std::collections::BTreeSet;
use std::collections::{HashMap, HashSet, VecDeque};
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

/// Runs one `tools/call`: its params and the client's roots (`None` when it offers none).
pub(super) type Caller = Arc<dyn Fn(&Value, Option<&[PathBuf]>) -> Value + Send + Sync>;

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
    serve_with(input, output, Arc::new(move |params: &Value, roots: Option<&[PathBuf]>| call_in(profile, policy, params, roots)), profile)
}

pub(super) fn serve_with(input: impl BufRead + Send + 'static, output: impl Write + Send + 'static, caller: Caller, profile: Profile) -> std::io::Result<()> {
    serve_signalled(input, output, caller, profile, Arc::new(|| crate::process::passed_on().is_some()))
}

/// Whether a signal that would have ended the server came (see the loop).
type Signalled = Arc<dyn Fn() -> bool + Send + Sync>;

fn serve_signalled(input: impl BufRead + Send + 'static, output: impl Write + Send + 'static, caller: Caller, profile: Profile, signalled: Signalled) -> std::io::Result<()> {
    let (events, received) = mpsc::channel();
    let credit = Arc::new(Credit::default());
    {
        let (events, credit) = (events.clone(), credit.clone());
        std::thread::spawn(move || read_frames(input, &events, &credit));
    }
    let mut server = Server::new(Arc::new(Out(Mutex::new(Box::new(output)))), caller, events, profile);
    server.signalled = signalled;
    let result = loop {
        // A signal that would have ended the server was passed on to the command a call ran
        // instead: nothing more starts, and the server ends as the signal asked once the calls
        // in flight are answered.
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
        let mut out = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A client that went away cannot be told; the calls still finish.
        let _ = super::send(&mut *out, message.clone());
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
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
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
}

struct Server {
    out: Arc<Out>,
    caller: Caller,
    events: mpsc::Sender<Event>,
    /// The tools `tools/list` lists.
    profile: Profile,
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
    /// Checkouts with a call running; the next call on one starts when that one ends.
    busy: HashSet<PathBuf>,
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
    fn new(out: Arc<Out>, caller: Caller, events: mpsc::Sender<Event>, profile: Profile) -> Self {
        Server {
            out,
            caller,
            events,
            profile,
            version: super::PROTOCOL_VERSIONS[0],
            client_roots: false,
            roots: Roots::Unsupported,
            requests_sent: 0,
            deferred: VecDeque::new(),
            inflight: Arc::default(),
            waiting: VecDeque::new(),
            busy: HashSet::new(),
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
                    "instructions": self.profile.instructions(),
                }));
            }
            "ping" => reply.ok(&id, json!({})),
            "tools/list" => reply.ok(&id, json!({ "tools": tools_for(self.profile) })),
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
                if matches!(self.roots, Roots::Pending { .. }) && (needs_roots(self.profile, params) || !self.deferred.is_empty()) {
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
        let roots = message["result"]["roots"].as_array().cloned().unwrap_or_default();
        // A root that is not a local directory names no checkout.
        let paths: Vec<PathBuf> = roots.iter().filter_map(|r| r["uri"].as_str().and_then(file_uri_path)).collect();
        if paths.len() < roots.len() {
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
            self.roots = Roots::Known(Vec::new());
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

    fn roots_snapshot(&self) -> Option<Vec<PathBuf>> {
        match &self.roots {
            Roots::Known(roots) => Some(roots.clone()),
            Roots::Unsupported | Roots::Pending { .. } => None,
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

    /// Take a call in line. Its checkout and the roots it sees are fixed now, on the reading
    /// thread, so calls on one checkout keep their arrival order and a later roots change does
    /// not move a call already accepted.
    fn accept(&mut self, message: Value, reply: Reply) {
        let roots = self.roots_snapshot();
        let project = project_key(&message["params"], roots.as_deref());
        self.waiting.push_back(Waiting { message, reply, project, roots });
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
            if self.waiting[at].project.as_ref().is_some_and(|p| self.busy.contains(p)) {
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
        let Waiting { message, reply, project, roots } = call;
        let id = message["id"].clone();
        let key = id.to_string();
        let cancel = Cancel::new();
        self.inflight.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key.clone(), cancel.clone());
        self.running += 1;
        if let Some(project) = &project {
            self.busy.insert(project.clone());
        }
        let params = message["params"].clone();
        let (out, caller, inflight, signalled) = (self.out.clone(), self.caller.clone(), self.inflight.clone(), self.signalled.clone());
        #[cfg(test)]
        let before_admission = self.before_admission.clone();
        #[cfg(test)]
        let on_cancelled_warning = self.on_cancelled_warning.clone();
        let ended = Ended { events: self.events.clone(), project: project.clone() };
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
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| caller(&params, roots.as_deref())))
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
    /// The checkout it acts on; `None` when it acts on none or will fail before acting.
    project: Option<PathBuf>,
    roots: Option<Vec<PathBuf>>,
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
mod tests {
    use super::*;
    use std::io::Read;

    /// Input fed line by line from a test, ending when the sender is dropped.
    struct Feed {
        lines: mpsc::Receiver<String>,
        pending: Vec<u8>,
    }

    impl Read for Feed {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pending.is_empty() {
                match self.lines.recv() {
                    Ok(line) => self.pending = format!("{line}\n").into_bytes(),
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.pending.len());
            buf[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            Ok(n)
        }
    }

    /// Output delivered to the test message by message.
    struct Sink {
        buffer: Vec<u8>,
        messages: mpsc::Sender<Value>,
    }

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.buffer.extend_from_slice(buf);
            while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let _ = self.messages.send(serde_json::from_slice(&line).expect("one JSON message per line"));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub(super) struct Session {
        input: Option<mpsc::Sender<String>>,
        output: mpsc::Receiver<Value>,
        server: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    }

    impl Session {
        pub(super) fn start(caller: Caller) -> Self {
            Self::start_with(caller, Profile::Full)
        }

        pub(super) fn start_with(caller: Caller, profile: Profile) -> Self {
            let (input, lines) = mpsc::channel();
            let (messages, output) = mpsc::channel();
            let feed = std::io::BufReader::new(Feed { lines, pending: Vec::new() });
            let server = std::thread::spawn(move || serve_with(feed, Sink { buffer: Vec::new(), messages }, caller, profile));
            Session { input: Some(input), output, server: Some(server) }
        }

        pub(super) fn send(&self, message: Value) {
            self.input.as_ref().unwrap().send(message.to_string()).unwrap();
        }

        pub(super) fn recv(&self) -> Value {
            self.output.recv_timeout(Duration::from_secs(20)).expect("the server answers")
        }

        /// Messages up to and including the response to `id`.
        pub(super) fn until(&self, id: Value) -> Vec<Value> {
            let mut seen = Vec::new();
            loop {
                let message = self.recv();
                let done = message["id"] == id && message.get("method").is_none();
                seen.push(message);
                if done {
                    return seen;
                }
            }
        }

        /// Close input and collect what the server still writes before it exits.
        pub(super) fn close(mut self) -> Vec<Value> {
            drop(self.input.take());
            self.server.take().unwrap().join().unwrap().unwrap();
            self.output.try_iter().collect()
        }
    }

    fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
    }

    fn initialize(version: &str, capabilities: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": version, "capabilities": capabilities, "clientInfo": { "name": "test", "version": "0" } } })
    }

    /// A caller that sleeps for `ms` (beside the arguments), or until cancelled, recording when it ran.
    fn sleeper(log: Arc<Mutex<Vec<(String, Instant, Instant)>>>) -> Caller {
        Arc::new(move |params: &Value, _: Option<&[PathBuf]>| {
            let start = Instant::now();
            // Outside `arguments`, which are checked against the tool's schema.
            let ms = params["ms"].as_u64().unwrap_or(0);
            while start.elapsed() < Duration::from_millis(ms) && !crate::process::cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let dir = params["arguments"]["dir"].as_str().unwrap_or_default().to_string();
            log.lock().unwrap().push((dir, start, Instant::now()));
            json!({ "slept": ms })
        })
    }

    #[test]
    fn initialize_offers_the_requested_revision_or_the_newest() {
        let session = Session::start(Arc::new(call));
        for (asked, offered) in [("2025-11-25", "2025-11-25"), ("2025-06-18", "2025-06-18"), ("2024-11-05", "2024-11-05"), ("2099-01-01", "2025-11-25")] {
            session.send(initialize(asked, json!({})));
            let result = &session.recv()["result"];
            assert_eq!(result["protocolVersion"], offered, "{result}");
            assert!(result["capabilities"]["tools"].is_object() && result["capabilities"]["resources"].is_object() && result["capabilities"]["logging"].is_object());
            assert_eq!(result["serverInfo"]["name"], "stack");
        }
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" }));
        let reply = session.recv();
        assert_eq!((reply["id"].clone(), reply["error"]["code"].clone()), (json!(1), json!(-32601)), "the notification got no reply: {reply}");
        session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "logging/setLevel", "params": { "level": "debug" } }));
        assert_eq!(session.recv()["result"], json!({}));
        session.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "logging/setLevel", "params": { "level": "loud" } }));
        assert_eq!(session.recv()["error"]["code"], -32602);
        session.send(json!({ "jsonrpc": "2.0", "id": 4 }));
        assert_eq!(session.recv()["error"]["code"], -32600);
        session.send(json!(5));
        assert_eq!(session.recv()["error"]["code"], -32600);
        session.input.as_ref().unwrap().send("{not json".into()).unwrap();
        let reply = session.recv();
        assert_eq!((reply["id"].clone(), reply["error"]["code"].clone()), (Value::Null, json!(-32700)));
        assert!(session.close().is_empty());
    }

    #[test]
    fn the_guide_is_a_resource() {
        let session = Session::start(Arc::new(call));
        session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "resources/list" }));
        let listed = session.recv();
        assert_eq!(listed["result"]["resources"][0]["uri"], GUIDE_URI, "{listed}");
        session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/read", "params": { "uri": GUIDE_URI } }));
        let text = session.recv()["result"]["contents"][0]["text"].as_str().unwrap().to_string();
        assert!(text.starts_with("# Coding agents"), "{text}");
        assert!(text.contains("stack://guide"), "the guide names itself");
        session.send(json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/read", "params": { "uri": "stack://nope" } }));
        assert_eq!(session.recv()["error"]["code"], -32002);
        session.close();
    }

    #[test]
    fn batches_are_answered_together_only_in_the_revision_that_has_them() {
        let session = Session::start(Arc::new(call));
        session.send(initialize("2025-06-18", json!({})));
        session.recv();
        session.send(json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]));
        assert_eq!(session.recv()["error"]["code"], -32600);
        session.send(initialize("2025-03-26", json!({})));
        session.recv();
        session.send(json!([
            { "jsonrpc": "2.0", "id": 1, "method": "ping" },
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "id": 2, "method": "tools/list" },
            { "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "stack_down", "arguments": {} } },
        ]));
        let batch = session.recv();
        let ids: BTreeSet<u64> = batch.as_array().unwrap().iter().map(|r| r["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, [1, 2, 3].into());
        session.send(json!([]));
        assert_eq!(session.recv()["error"]["code"], -32600);
        session.close();
    }

    #[test]
    fn a_client_whose_roots_fail_is_warned_that_calls_must_pass_dir() {
        let session = Session::start(Arc::new(call));
        session.send(initialize("2025-06-18", json!({ "roots": {} })));
        session.recv();
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        let ask = session.recv();
        session.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "error": { "code": -32601, "message": "no roots here" } }));
        session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
        let seen = session.until(json!(1));
        let warning = seen.iter().find(|m| m["method"] == "notifications/message").expect("a warning about roots");
        assert_eq!(warning["params"]["level"], "warning");
        assert!(warning["params"]["data"]["message"].as_str().unwrap().contains("calls must pass `dir`"), "{warning}");
        session.close();
    }

    #[test]
    fn ping_is_answered_while_a_call_runs() {
        let log = Arc::default();
        let session = Session::start(sleeper(Arc::clone(&log)));
        session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": "/" }, "ms": 1500 } }));
        session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
        let first = session.recv();
        assert_eq!((first["id"].clone(), first["result"].clone()), (json!(2), json!({})), "ping waited for the call: {first}");
        assert_eq!(session.recv()["result"]["slept"], 1500);
        session.close();
    }

    #[test]
    fn calls_on_one_checkout_take_turns_and_others_run_alongside() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (a.path().canonicalize().unwrap(), b.path().canonicalize().unwrap());
        let log: Arc<Mutex<Vec<(String, Instant, Instant)>>> = Arc::default();
        let session = Session::start(sleeper(Arc::clone(&log)));
        for (id, dir) in [(1, &a), (2, &a), (3, &b)] {
            session.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": dir }, "ms": 400 } }));
        }
        let answered: BTreeSet<u64> = session.close().iter().map(|m| m["id"].as_u64().unwrap()).collect();
        assert_eq!(answered, [1, 2, 3].into());
        let log = log.lock().unwrap();
        let runs = |dir: &PathBuf| log.iter().filter(|(d, _, _)| d == dir.to_str().unwrap()).collect::<Vec<_>>();
        let (in_a, in_b) = (runs(&a), runs(&b));
        assert_eq!((in_a.len(), in_b.len()), (2, 1));
        assert!(in_a[1].1 >= in_a[0].2, "two calls on one checkout overlapped");
        assert!(in_b[0].1 < in_a[0].2, "a call on another checkout waited for the first");
    }

    #[test]
    fn a_cancelled_call_stops_its_command_and_gets_no_response() {
        // The caller runs a command that would sleep for a minute, through the same deadline
        // machinery the lifecycle uses.
        let caller: Caller = Arc::new(|_: &Value, _: Option<&[PathBuf]>| {
            let start = Instant::now();
            let ran = crate::process::output(std::process::Command::new("sleep").arg("60"));
            json!({ "elapsed_ms": start.elapsed().as_millis() as u64, "success": ran.is_ok_and(|o| o.status.success()) })
        });
        let session = Session::start(caller);
        session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": "/" }, "_meta": { "progressToken": "p1" } } }));
        let started = session.recv();
        assert_eq!(started["method"], "notifications/progress", "{started}");
        let cancelled_at = Instant::now();
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 1, "reason": "test" } }));
        session.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
        assert_eq!(session.until(json!(2)).last().unwrap()["result"], json!({}));
        let rest = session.close();
        assert!(cancelled_at.elapsed() < Duration::from_secs(10), "the command was not stopped");
        assert!(rest.iter().all(|m| m["id"] != 1), "a cancelled call was answered: {rest:?}");
    }

    /// S3 regression: when an explicit `notifications/cancelled` discards a `stack_exec` or
    /// `stack_run` result whose session cleanup was `unverifiable` or `still_running`, the server
    /// must still send no JSON-RPC reply AND emit a bounded best-effort warning. A `confirmed`
    /// cleanup emits no warning.
    #[test]
    fn a_cancelled_call_with_unconfirmed_cleanup_warns_without_replying() {
        let warnings: Arc<Mutex<Vec<String>>> = Arc::default();
        let warnings_sink = Arc::clone(&warnings);
        let (entered_tx, entered_rx) = mpsc::channel();
        let entered_tx = Mutex::new(entered_tx);
        let caller: Caller = Arc::new(move |params: &Value, _: Option<&[PathBuf]>| {
            let mode = params["arguments"]["mode"].as_str().unwrap_or("unverifiable");
            let _ = entered_tx.lock().unwrap().send(mode.to_string());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !crate::process::cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let envelope = match mode {
                "unverifiable" => json!({
                    "ok": false,
                    "error": {
                        "code": "timed_out",
                        "message": "command did not finish within 600s; cleanup could not be confirmed",
                        "details": [{
                            "timed_out": true,
                            "cleanup": { "status": "unverifiable", "reason": "pidfd_open denied (EPERM)", "pids": [4242] },
                            "reap_error": "wait failed (EINVAL)"
                        }]
                    }
                }),
                "still_running" => json!({
                    "ok": true,
                    "data": {
                        "exit_code": null,
                        "signal": 15,
                        "cleanup": { "status": "still_running", "reason": "cleanup budget elapsed", "pids": [5151] }
                    }
                }),
                _ => json!({
                    "ok": false,
                    "error": {
                        "code": "timed_out",
                        "details": [{
                            "timed_out": true,
                            "cleanup": { "status": "confirmed" }
                        }]
                    }
                }),
            };
            json!({
                "content": [{ "type": "text", "text": envelope.to_string() }],
                "structuredContent": envelope,
                "isError": envelope["ok"] == false,
            })
        });

        let (events, received) = mpsc::channel();
        let written: Arc<Mutex<Vec<u8>>> = Arc::default();
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut server = Server::new(Arc::new(Out(Mutex::new(Box::new(SharedBuf(Arc::clone(&written)))))), caller, events, Profile::Full);
        server.on_cancelled_warning = Some(Arc::new(move |line: &str| {
            warnings_sink.lock().unwrap().push(line.to_string());
        }));

        for (id, mode) in [(1, "unverifiable"), (2, "still_running"), (3, "confirmed")] {
            server.line(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "stack_exec", "arguments": { "dir": "/", "mode": mode } }
            }).to_string());
            let seen = entered_rx.recv_timeout(Duration::from_secs(5)).expect("worker entered");
            assert_eq!(seen, mode);
            server.line(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": id, "reason": "client cancelled" }
            }).to_string());
            // Drain the single worker's Done event before starting the next.
            match received.recv_timeout(Duration::from_secs(5)).expect("worker finished") {
                Event::Done(p) => server.done(p),
                other => panic!("unexpected event: {:?}", std::mem::discriminant(&other)),
            }
        }
        server.finish(&received);

        let raw_out = String::from_utf8(written.lock().unwrap().clone()).unwrap();
        assert!(raw_out.trim().is_empty(), "cancelled calls must produce no JSON-RPC reply, got: {raw_out:?}");
        let emitted = warnings.lock().unwrap();
        assert_eq!(emitted.len(), 2, "expected warnings only for unverifiable and still_running, got: {emitted:?}");
        assert!(
            emitted[0].contains("cancelled stack_exec")
                && emitted[0].contains("4242")
                && emitted[0].contains("pidfd_open denied")
                && emitted[0].contains("child reap failed (wait failed (EINVAL))"),
            "unexpected unverifiable warning: {:?}",
            emitted[0]
        );
        assert!(
            emitted[1].contains("cancelled stack_exec")
                && emitted[1].contains("5151")
                && emitted[1].contains("last observed running"),
            "unexpected still_running warning: {:?}",
            emitted[1]
        );
    }

    /// S2 regression: if an explicitly cancelled call retires and is forgotten before an unrelated
    /// later provider-overlap signal claims deferred shutdown, the shutdown dispatcher never
    /// received this command's report, so the server worker must still emit its warning.
    #[cfg(unix)]
    #[test]
    fn a_cancelled_call_warns_when_later_shutdown_never_owned_its_report() {
        use std::os::unix::process::ExitStatusExt;
        // The cancelled command is a Perl one-liner: without Perl it would only never start.
        let perl = std::process::Command::new("perl").args(["-e", "exit 0"]).stdin(std::process::Stdio::null()).status();
        assert!(perl.as_ref().is_ok_and(std::process::ExitStatus::success), "this fixture needs perl on PATH: {perl:?}");
        let dir = tempfile::tempdir().unwrap();
        let name = "mcp::server::tests::cancelled_call_later_shutdown_child";
        // Output goes to regular files and the wait is bounded here, independently of the
        // child's own watchdog: a stalled call or a descendant holding inherited output cannot
        // hold this test. The budget covers that watchdog plus the deferred shutdown after it.
        let logs = tempfile::tempdir().unwrap();
        let (out_log, err_log) = (logs.path().join("stdout"), logs.path().join("stderr"));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--ignored", "--test-threads=1", "--nocapture"])
            .env("STACK_TEST_S2_DIR", dir.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::fs::File::create(&out_log).unwrap())
            .stderr(std::fs::File::create(&err_log).unwrap())
            .spawn()
            .unwrap();
        let budget = Instant::now() + Duration::from_secs(120);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= budget {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let shown = format!(
            "status: {status:?}\nstdout:\n{}\nstderr:\n{}",
            std::fs::read_to_string(&out_log).unwrap_or_default(),
            std::fs::read_to_string(&err_log).unwrap_or_default()
        );
        let status = status.unwrap_or_else(|| panic!("the fixture child did not end within its budget\n{shown}"));
        // The child ends through the deferred shutdown its second SIGTERM completes, which
        // terminates it with that signal.
        assert_eq!(
            (status.code(), status.signal()),
            (None, Some(libc::SIGTERM)),
            "the fixture child must be terminated by SIGTERM\n{shown}"
        );
        let leader = std::fs::read_to_string(dir.path().join("launched")).unwrap_or_default();
        let leader = leader.trim();
        assert!(!leader.is_empty(), "the cancelled command never started\n{shown}");
        let warnings = std::fs::read_to_string(dir.path().join("warnings.log")).unwrap_or_default();
        let lines: Vec<&str> = warnings.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "cancelled call whose command retired before later deferred shutdown must emit exactly one warning\nwarnings: {warnings:?}\n{shown}"
        );
        assert!(
            lines[0].contains("cancelled stack_exec") && lines[0].contains(&format!("[{leader}]")),
            "the warning must name the cancelled command's own unconfirmed cleanup (leader {leader})\nwarnings: {warnings:?}\n{shown}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "run by a_cancelled_call_warns_when_later_shutdown_never_owned_its_report"]
    fn cancelled_call_later_shutdown_child() {
        let Some(dir) = std::env::var_os("STACK_TEST_S2_DIR").map(PathBuf::from) else { return };
        let warnings_file = dir.join("warnings.log");
        // One watchdog bounds every gate below, the worker's included, so a slow start cannot
        // spend the time a later gate needs.
        let watchdog = Instant::now() + Duration::from_secs(60);
        let left = move || watchdog.saturating_duration_since(Instant::now());
        let launched = dir.join("launched");
        // The cancelled command runs only while `hold` exists, and writes `ended` whenever it
        // ends by itself. Removing `hold` (here on any failure, and by the parent test when it
        // removes this directory) ends the command, so no failure leaves it running.
        let (hold, ended) = (dir.join("hold"), dir.join("ended"));
        std::fs::write(&hold, "").unwrap();
        struct Release(PathBuf);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let release = Release(hold.clone());
        let (retired_tx, retired_rx) = mpsc::channel();
        let retired_tx = Mutex::new(Some(retired_tx));
        let (shutdown_claimed_tx, shutdown_claimed_rx) = mpsc::channel();
        let shutdown_claimed_rx = Mutex::new(shutdown_claimed_rx);

        let command_args = [launched.clone(), hold.clone(), ended.clone()];
        let caller: Caller = Arc::new(move |_params: &Value, _: Option<&[PathBuf]>| {
            // Run a real command under this call's cancellation scope, so it retires and is
            // forgotten via `forget_settled` before any signal arrives. The process that names
            // itself leader is the one that then waits, which is when the test cancels it,
            // and it starts no other: the warning names the leader alone. Both of its
            // consuming waits fail, so its actual retirement cannot confirm cleanup. Its own
            // lifetime (the 120-second failsafe of its loop) and timeout far outlast the
            // retirement gate below, and however it ends by itself it says so: only
            // cancellation can end it in time and silently.
            let mut cmd = std::process::Command::new("perl");
            cmd.args([
                "-e",
                r#"my ($launched, $hold, $ended) = @ARGV;
                END { open(my $said, ">", $ended) if defined $ended; }
                open(my $out, ">", "$launched.tmp") or die;
                print $out $$;
                close($out) or die;
                rename("$launched.tmp", $launched) or die;
                my $i = 0;
                select(undef, undef, undef, 0.1) while -e $hold && $i++ < 1200;"#,
            ])
            .args(&command_args);
            crate::process::TEST_REAP_ERRORS.lock().unwrap().extend([libc::EINVAL, libc::EINVAL]);
            let captured = crate::process::capture_redacted(&mut cmd, Duration::from_secs(120), 1024, None);
            // No injected error may reach the later, unrelated commands.
            let unused = crate::process::TEST_REAP_ERRORS.lock().unwrap().drain(..).count();
            let result = match captured {
                Ok(out) => {
                    let mut data = json!({ "exit_code": out.exit_code, "timed_out": out.timed_out });
                    if let Some(signal) = out.signal {
                        data["signal"] = json!(signal);
                    }
                    if out.timed_out || !out.cleanup.confirmed() {
                        data["cleanup"] = out.cleanup.json();
                    }
                    if let Some(reap_err) = &out.reap_error {
                        data["reap_error"] = json!(reap_err);
                    }
                    Ok(data)
                }
                Err(e) => Err(crate::mcp::exec_failed(std::path::Path::new("perl"), "execute", e)),
            };
            let envelope = crate::contract::Call::new("exec").outcome(&result);
            let warns = crate::mcp::cancelled_unconfirmed_warning("stack_exec", &envelope).is_some();
            if let Some(tx) = retired_tx.lock().unwrap().take() {
                let _ = tx.send((unused, warns, envelope.clone()));
            }
            // Wait until an unrelated later provider-overlap SIGTERM has claimed deferred shutdown
            // BEFORE returning the unconfirmed result to `Server::start`.
            shutdown_claimed_rx
                .lock()
                .unwrap()
                .recv_timeout(left())
                .expect("later deferred shutdown did not claim in time");
            json!({
                "content": [{ "type": "text", "text": envelope.to_string() }],
                "structuredContent": envelope,
                "isError": envelope["ok"] == false,
            })
        });

        let (events, received) = mpsc::channel();
        let written: Arc<Mutex<Vec<u8>>> = Arc::default();
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut server = Server::new(Arc::new(Out(Mutex::new(Box::new(SharedBuf(Arc::clone(&written)))))), caller, events, Profile::Full);
        let warnings_path = warnings_file.clone();
        server.on_cancelled_warning = Some(Arc::new(move |line: &str| {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&warnings_path).unwrap();
            let _ = writeln!(f, "{}", line.trim_end());
        }));

        server.line(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "stack_exec", "arguments": { "dir": "/" } }
        }).to_string());
        while !launched.exists() {
            assert!(!left().is_zero(), "the cancelled command never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        server.line(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 1, "reason": "client cancelled" }
        }).to_string());
        // Cancellation must end the command well before its own 120-second lifetime.
        let Ok((unused, warns, envelope)) = retired_rx.recv_timeout(left().min(Duration::from_secs(10))) else {
            // Let the command end and its call reap it before failing.
            drop(release);
            let reaped = retired_rx.recv_timeout(Duration::from_secs(10)).is_ok();
            panic!("cancellation did not retire the command within 10 s (released since; its call returned: {reaped})");
        };
        // It was cancellation that ended it: the command never ended by itself, and its call
        // reports a command cut short, which its 120-second timeout cannot have done yet.
        assert!(!ended.exists() && hold.exists(), "the command ended by itself, not by cancellation: {envelope}");
        assert_eq!(envelope["data"]["timed_out"], true, "the command's call must report it cut short: {envelope}");
        assert_eq!(unused, 0, "the cancelled command must consume both injected reap errors: {envelope}");
        assert!(warns, "the cancelled command's retirement must leave cleanup unconfirmed: {envelope}");

        // Now start an unrelated overlapping user command (ignoring SIGTERM so deferred shutdown
        // stays active long enough for worker #1 to finish) and provider command, then send SIGTERM.
        let other_ready = dir.join("other_ready");
        let prov_ready = dir.join("prov_ready");
        let other_arg = other_ready.clone();
        let _other_user = std::thread::spawn(move || {
            let mut cmd = std::process::Command::new("sh");
            cmd.args([
                "-c",
                r#"trap '' TERM; echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; exec sleep 30"#,
                "sh",
            ])
            .arg(&other_arg);
            let _ = crate::process::capture_redacted(&mut cmd, Duration::from_secs(30), 1024, None);
        });
        let prov_arg = prov_ready.clone();
        let _provider = std::thread::spawn(move || {
            let _deadline = crate::process::deadline_scope(Some(Instant::now() + Duration::from_secs(30)));
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", r#"echo $$ > "$1.tmp" && mv "$1.tmp" "$1"; exec sleep 30"#, "sh"])
                .arg(&prov_arg);
            let _ = crate::process::output(&mut cmd);
        });
        while (!other_ready.exists() || !prov_ready.exists()) && !left().is_zero() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(other_ready.exists() && prov_ready.exists(), "overlap commands did not start");

        // Send SIGTERM to trigger deferred shutdown on the later overlapping commands.
        // SAFETY: sending SIGTERM to self in an isolated test child.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        while !crate::process::deferred_shutdown_claimed_for_test() && !left().is_zero() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(crate::process::deferred_shutdown_claimed_for_test(), "deferred shutdown was not claimed");

        // Release worker #1 so `Server::start` evaluates its cancelled-warning branch now that an
        // unrelated deferred shutdown is active.
        shutdown_claimed_tx.send(()).unwrap();
        match received.recv_timeout(left()).expect("worker #1 finished") {
            Event::Done(p) => server.done(p),
            other => panic!("unexpected event: {:?}", std::mem::discriminant(&other)),
        }
        // Send a second SIGTERM so the ignoring user command ends promptly without waiting 10s.
        // SAFETY: sending SIGTERM to self in an isolated test child.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        crate::process::wait_for_deferred_shutdown();
    }

    #[test]
    fn a_call_cancelled_while_waiting_its_turn_never_runs() {
        let dir = tempfile::tempdir().unwrap();
        let log: Arc<Mutex<Vec<(String, Instant, Instant)>>> = Arc::default();
        let session = Session::start(sleeper(Arc::clone(&log)));
        for (id, ms) in [(1, 600), (2, 0), (3, 0)] {
            session.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": dir.path() }, "ms": ms } }));
        }
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 2 } }));
        let answered: Vec<u64> = session.close().iter().map(|m| m["id"].as_u64().unwrap()).collect();
        assert_eq!(answered, [1, 3], "the call after the cancelled one still got its turn");
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    /// A caller that holds every call until opened, counting how many run at once.
    #[derive(Default)]
    struct Gate {
        /// Open, running now, most ever running, calls run.
        state: Mutex<(bool, usize, usize, usize)>,
        changed: std::sync::Condvar,
    }

    impl Gate {
        fn caller(self: &Arc<Self>) -> Caller {
            let gate = Arc::clone(self);
            Arc::new(move |params: &Value, _: Option<&[PathBuf]>| {
                let mut state = gate.state.lock().unwrap();
                state.1 += 1;
                state.2 = state.2.max(state.1);
                state.3 += 1;
                gate.changed.notify_all();
                while !state.0 && !crate::process::cancelled() {
                    state = gate.changed.wait_timeout(state, Duration::from_millis(20)).unwrap().0;
                }
                state.1 -= 1;
                json!({ "ran": params["arguments"] })
            })
        }

        fn open(&self) {
            self.state.lock().unwrap().0 = true;
            self.changed.notify_all();
        }

        /// Wait until `n` calls are running.
        fn running(&self, n: usize) {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut state = self.state.lock().unwrap();
            while state.1 != n {
                assert!(Instant::now() < deadline, "{} running, not {n}", state.1);
                state = self.changed.wait_timeout(state, Duration::from_millis(20)).unwrap().0;
            }
        }

        fn counts(&self) -> (usize, usize) {
            let state = self.state.lock().unwrap();
            (state.2, state.3)
        }
    }

    /// A call on no checkout (`stack_ps` without `project`), so only the worker bound holds it.
    fn anywhere(id: u64) -> String {
        tool_call(id, "stack_ps", json!({})).to_string()
    }

    #[test]
    fn calls_past_the_worker_bound_wait_without_a_thread_and_past_the_waiting_bound_are_refused() {
        let gate = Arc::new(Gate::default());
        let (events, received) = mpsc::channel();
        let (messages, output) = mpsc::channel();
        let out = Arc::new(Out(Mutex::new(Box::new(Sink { buffer: Vec::new(), messages }))));
        let mut server = Server::new(out, gate.caller(), events, Profile::Full);
        let total = (MAX_RUNNING + MAX_WAITING + 1) as u64;
        for id in 1..=total {
            server.line(&anywhere(id));
        }
        // Only the bound got a thread; the rest wait as data, and the one past both is refused.
        gate.running(MAX_RUNNING);
        assert_eq!((server.workers.len(), server.running, server.waiting.len()), (MAX_RUNNING, MAX_RUNNING, MAX_WAITING));
        let refused = output.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((refused["id"].as_u64(), refused["error"]["code"].as_i64()), (Some(total), Some(BUSY)), "{refused}");
        assert_eq!(refused["error"]["data"]["retryable"], true, "{refused}");
        // A waiting call cancelled never runs and is not answered.
        let cancelled = (MAX_RUNNING + 1) as u64;
        server.line(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": cancelled } }).to_string());
        assert_eq!(server.waiting.len(), MAX_WAITING - 1);
        // Input ends; every accepted call still runs, never more at once than the bound.
        gate.open();
        server.finish(&received);
        let answered: Vec<Value> = output.try_iter().collect();
        let ids: BTreeSet<u64> = answered.iter().map(|m| m["id"].as_u64().unwrap()).collect();
        let expected: BTreeSet<u64> = (1..total).filter(|id| *id != cancelled).collect();
        assert_eq!(ids, expected);
        assert!(answered.iter().all(|m| m["result"]["ran"].is_object()), "every accepted call was answered by its result");
        assert_eq!(gate.counts(), (MAX_RUNNING, (total - 2) as usize), "never more than the bound at once, and the cancelled call never ran");
        assert!(server.workers.is_empty() && server.busy.is_empty());
    }

    /// A server writing to a channel, with a signal the test raises, and the loop's events.
    fn signalled_server(caller: Caller) -> (Server, mpsc::Receiver<Event>, mpsc::Receiver<Value>, Arc<std::sync::atomic::AtomicBool>) {
        let (events, received) = mpsc::channel();
        let (messages, output) = mpsc::channel();
        let out = Arc::new(Out(Mutex::new(Box::new(Sink { buffer: Vec::new(), messages }))));
        let mut server = Server::new(out, caller, events, Profile::Full);
        let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
        server.signalled = {
            let signal = Arc::clone(&signal);
            Arc::new(move || signal.load(std::sync::atomic::Ordering::SeqCst))
        };
        (server, received, output, signal)
    }

    /// Handle `n` calls ending as the loop does.
    fn ended(server: &mut Server, received: &mpsc::Receiver<Event>, n: usize) {
        for _ in 0..n {
            match received.recv_timeout(Duration::from_secs(20)).expect("a call ends") {
                Event::Done(project) => server.done(project),
                _ => panic!("only calls ending were expected"),
            }
        }
    }

    #[test]
    fn after_a_signal_a_call_ending_admits_no_waiting_call() {
        let gate = Arc::new(Gate::default());
        let (mut server, received, output, signal) = signalled_server(gate.caller());
        let total = (MAX_RUNNING + 3) as u64;
        for id in 1..=total {
            server.line(&anywhere(id));
        }
        gate.running(MAX_RUNNING);
        // The signal comes while the loop waits; the calls running then end, each freeing a
        // worker a waiting call would have taken.
        signal.store(true, std::sync::atomic::Ordering::SeqCst);
        gate.open();
        ended(&mut server, &received, MAX_RUNNING);
        assert_eq!(gate.counts().1, MAX_RUNNING, "a waiting call started after the signal");
        assert!(server.waiting.is_empty() && server.running == 0);
        // Nor does anything else start one: roots arriving, input ending.
        server.line(&anywhere(total + 1));
        server.roots_failed("test");
        server.finish(&received);
        assert_eq!(gate.counts().1, MAX_RUNNING);
        let answered: BTreeSet<u64> = output.try_iter().map(|m| m["id"].as_u64().unwrap()).collect();
        assert_eq!(answered, (1..=MAX_RUNNING as u64).collect(), "only the calls running were answered");
    }

    #[test]
    fn a_batch_whose_held_calls_a_signal_drops_still_gets_its_other_responses() {
        let gate = Arc::new(Gate::default());
        let (mut server, received, output, signal) = signalled_server(gate.caller());
        // The revision with batches, and a client with roots it has not given yet.
        server.line(&initialize(BATCH_VERSION, json!({ "roots": {} })).to_string());
        server.line(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string());
        let (init, ask) = (output.recv().unwrap(), output.recv().unwrap());
        assert_eq!((init["id"].clone(), ask["method"].clone()), (json!(0), json!("roots/list")));
        for id in 1..=MAX_RUNNING as u64 {
            server.line(&anywhere(id));
        }
        gate.running(MAX_RUNNING);
        // One batch with a call waiting for a worker, one with a call held for the roots.
        server.line(&json!([{ "jsonrpc": "2.0", "id": "a1", "method": "ping" }, tool_call(100, "stack_ps", json!({}))]).to_string());
        server.line(&json!([{ "jsonrpc": "2.0", "id": "b1", "method": "ping" }, tool_call(200, "stack_status", json!({}))]).to_string());
        assert_eq!((server.waiting.len(), server.deferred.len()), (1, 1));
        assert!(output.try_recv().is_err(), "a batch went out before its calls were answered");
        signal.store(true, std::sync::atomic::Ordering::SeqCst);
        gate.open();
        ended(&mut server, &received, MAX_RUNNING);
        server.finish(&received);
        let messages: Vec<Value> = output.try_iter().collect();
        let mut batches: Vec<&Value> = messages.iter().filter(|m| m.is_array()).collect();
        batches.sort_by_key(|b| b[0]["id"].to_string());
        assert_eq!(batches.len(), 2, "{messages:?}");
        for (batch, ping) in batches.iter().zip(["a1", "b1"]) {
            assert_eq!(**batch, json!([{ "jsonrpc": "2.0", "id": ping, "result": {} }]), "the dropped call's batch kept only its answered sibling");
        }
        assert_eq!(gate.counts().1, MAX_RUNNING, "a dropped call ran");
    }

    /// A signal seen after `admit`'s scan gave a call a worker and before that worker reaches
    /// the call's tool: the seam raises it there, on the worker, every time.
    #[test]
    fn a_signal_after_a_call_got_its_worker_and_before_its_tool_runs_drops_it_and_holds_up_nothing() {
        for batched in [false, true] {
            let gate = Arc::new(Gate::default());
            let (mut server, received, output, signal) = signalled_server(gate.caller());
            server.line(&initialize(BATCH_VERSION, json!({})).to_string());
            assert_eq!(output.recv().unwrap()["id"], 0);
            let reached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            server.before_admission = Some(Arc::new({
                let (signal, reached) = (Arc::clone(&signal), Arc::clone(&reached));
                move || {
                    signal.store(true, std::sync::atomic::Ordering::SeqCst);
                    reached.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }));
            let call = tool_call(1, "stack_ps", json!({}));
            if batched {
                server.line(&json!([{ "jsonrpc": "2.0", "id": "p1", "method": "ping" }, call]).to_string());
            } else {
                server.line(&call.to_string());
            }
            // `admit`'s scan saw no signal: the call got a worker.
            assert_eq!((server.running, server.workers.len()), (1, 1), "batched {batched}");
            ended(&mut server, &received, 1);
            assert_eq!(reached.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(gate.counts().1, 0, "batched {batched}: the tool was called after the signal");
            assert!(server.inflight.lock().unwrap().is_empty());
            // The batch is owed nothing more for the dropped call: its sibling goes out.
            if batched {
                assert_eq!(output.recv_timeout(Duration::from_secs(5)).unwrap(), json!([{ "jsonrpc": "2.0", "id": "p1", "result": {} }]));
            }
            // Nothing starts after the signal, and input ending finishes at once.
            server.line(&anywhere(2));
            server.finish(&received);
            assert_eq!(gate.counts().1, 0, "batched {batched}");
            assert!(server.workers.is_empty() && server.waiting.is_empty() && server.busy.is_empty() && server.running == 0, "batched {batched}");
            assert!(output.try_recv().is_err(), "batched {batched}: a dropped call was answered");
        }
    }

    /// Without the signal, the seam changes nothing: the call runs and is answered.
    #[test]
    fn a_call_with_no_signal_at_its_admission_runs() {
        let gate = Arc::new(Gate::default());
        gate.open();
        let (mut server, received, output, _signal) = signalled_server(gate.caller());
        server.before_admission = Some(Arc::new(|| {}));
        server.line(&anywhere(1));
        ended(&mut server, &received, 1);
        server.finish(&received);
        assert_eq!(gate.counts().1, 1);
        assert_eq!(output.recv_timeout(Duration::from_secs(5)).unwrap()["id"], 1);
    }

    #[test]
    fn a_reader_holds_at_most_the_pending_bound_and_a_call_ending_still_reaches_the_loop() {
        let (events, received) = mpsc::channel();
        let credit = Arc::new(Credit::default());
        let total = MAX_PENDING_FRAMES * 3;
        let input: String = (0..total).map(|n| format!("{{\"n\":{n}}}\n")).collect();
        let reader = {
            let (events, credit) = (events.clone(), Arc::clone(&credit));
            std::thread::spawn(move || read_frames(std::io::Cursor::new(input.into_bytes()), &events, &credit))
        };
        let line = |event: Event| match event {
            Event::Line(Ok(line)) => serde_json::from_str::<Value>(&line).unwrap()["n"].as_u64().unwrap() as usize,
            _ => panic!("a line was expected"),
        };
        let mut seen: Vec<usize> = (0..MAX_PENDING_FRAMES).map(|_| line(received.recv_timeout(Duration::from_secs(5)).unwrap())).collect();
        // Saturated: nothing more is read until a line is handled.
        std::thread::sleep(Duration::from_millis(100));
        assert!(received.try_recv().is_err(), "the reader went past the bound");
        // A call ending is never held behind the input.
        events.send(Event::Done(None)).unwrap();
        assert!(matches!(received.recv_timeout(Duration::from_secs(5)), Ok(Event::Done(None))));
        // Each line handled makes room for one more: every line, in order, then the end.
        loop {
            credit.give();
            match received.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::End => break,
                event => seen.push(line(event)),
            }
        }
        assert_eq!(seen, (0..total).collect::<Vec<_>>());
        reader.join().unwrap();
    }

    #[test]
    fn a_line_past_the_frame_bound_is_refused_and_nothing_else_changes() {
        let session = Session::start(Arc::new(call));
        session.send(initialize(BATCH_VERSION, json!({})));
        assert_eq!(session.recv()["result"]["protocolVersion"], BATCH_VERSION);
        let refused = |message: Value| {
            assert_eq!((message["id"].clone(), message["error"]["code"].clone()), (Value::Null, json!(-32600)), "{message}");
            assert_eq!(message["error"]["data"]["limit"], MAX_FRAME);
        };
        // Not JSON, and JSON naming an id: neither is read, so neither is answered as a request.
        session.input.as_ref().unwrap().send("x".repeat(MAX_FRAME + 1)).unwrap();
        refused(session.recv());
        session.send(json!({ "jsonrpc": "2.0", "id": 7, "method": "ping", "params": { "pad": "y".repeat(MAX_FRAME) } }));
        refused(session.recv());
        // A line of exactly the bound is read.
        let base = json!({ "jsonrpc": "2.0", "id": 8, "method": "ping", "params": { "pad": "" } }).to_string().len();
        session.send(json!({ "jsonrpc": "2.0", "id": 8, "method": "ping", "params": { "pad": "z".repeat(MAX_FRAME - base) } }));
        assert_eq!(session.recv(), json!({ "jsonrpc": "2.0", "id": 8, "result": {} }));
        // The revision negotiated before still holds: batches are still answered.
        session.send(json!([{ "jsonrpc": "2.0", "id": 9, "method": "ping" }]));
        assert_eq!(session.recv(), json!([{ "jsonrpc": "2.0", "id": 9, "result": {} }]));
        session.close();
    }

    #[test]
    fn input_that_ends_at_once_or_mid_line_still_has_every_accepted_call_answered() {
        // More calls than run at once plus the reader's bound, all in input that has ended
        // before the first runs; the last line has no newline.
        let gate = Arc::new(Gate::default());
        let total = (MAX_RUNNING + 2 * MAX_PENDING_FRAMES) as u64;
        let mut input: String = (1..=total).map(|id| format!("{}\n", anywhere(id))).collect();
        input.push_str(&json!({ "jsonrpc": "2.0", "id": "last", "method": "ping" }).to_string());
        let (messages, output) = mpsc::channel();
        let server = {
            let caller = gate.caller();
            std::thread::spawn(move || serve_signalled(std::io::Cursor::new(input.into_bytes()), Sink { buffer: Vec::new(), messages }, caller, Profile::Full, Arc::new(|| false)))
        };
        gate.running(MAX_RUNNING);
        gate.open();
        server.join().unwrap().unwrap();
        let answered: BTreeSet<String> = output.try_iter().map(|m| m["id"].to_string()).collect();
        let expected: BTreeSet<String> = (1..=total).map(|id| id.to_string()).chain(["\"last\"".to_string()]).collect();
        assert_eq!(answered, expected);
        assert_eq!(gate.counts(), (MAX_RUNNING, total as usize));
        // A line past the bound that input ends in is refused as well.
        let (messages, output) = mpsc::channel();
        serve_signalled(std::io::Cursor::new("y".repeat(MAX_FRAME + 1).into_bytes()), Sink { buffer: Vec::new(), messages }, Arc::new(call), Profile::Full, Arc::new(|| false)).unwrap();
        assert_eq!(output.try_iter().map(|m| m["error"]["code"].clone()).collect::<Vec<_>>(), [json!(-32600)]);
    }

    #[test]
    fn calls_waiting_for_a_worker_are_answered_after_input_ends() {
        let gate = Arc::new(Gate::default());
        let session = Session::start(gate.caller());
        let total = (MAX_RUNNING + 5) as u64;
        for id in 1..=total {
            session.input.as_ref().unwrap().send(anywhere(id)).unwrap();
        }
        gate.running(MAX_RUNNING);
        let opener = std::thread::spawn({
            let gate = Arc::clone(&gate);
            move || {
                std::thread::sleep(Duration::from_millis(200));
                gate.open();
            }
        });
        let answered: BTreeSet<u64> = session.close().iter().map(|m| m["id"].as_u64().unwrap()).collect();
        opener.join().unwrap();
        assert_eq!(answered, (1..=total).collect());
        assert_eq!(gate.counts().0, MAX_RUNNING);
    }

    /// The admission model's accounting (verify-stack-ports-mcp) on the real loop, step by step:
    /// a direct call on each of two checkouts and one on none, then a batch with a ping and calls
    /// on both checkouts that wait their turn, one of them cancelled while waiting. Calls on an
    /// idle checkout or on none never wait behind a busy one; a cancelled waiting call never runs
    /// and is owed nothing; once input ends every other accepted call runs in its checkout's
    /// arrival order and is answered once, the batch together, exactly once.
    #[test]
    fn a_batch_across_checkouts_with_a_cancelled_waiting_call_is_answered_once_in_order_after_input_ends() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (a.path().canonicalize().unwrap(), b.path().canonicalize().unwrap());
        let gate = Arc::new(Gate::default());
        let order: Arc<Mutex<Vec<u64>>> = Arc::default();
        let caller: Caller = {
            let (inner, order) = (gate.caller(), Arc::clone(&order));
            Arc::new(move |params: &Value, roots: Option<&[PathBuf]>| {
                order.lock().unwrap().push(params["n"].as_u64().unwrap_or(0));
                inner(params, roots)
            })
        };
        let (events, received) = mpsc::channel();
        let (messages, output) = mpsc::channel();
        let out = Arc::new(Out(Mutex::new(Box::new(Sink { buffer: Vec::new(), messages }))));
        let mut server = Server::new(out, caller, events, Profile::Full);
        server.line(&initialize(BATCH_VERSION, json!({})).to_string());
        assert_eq!(output.recv().unwrap()["id"], 0);
        // A call on a checkout, tagged beside its arguments (outside the tool's schema) so the
        // caller records the order calls reach their tools.
        let call = |id: u64, dir: &PathBuf| json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": dir }, "n": id } });
        server.line(&call(1, &a).to_string());
        server.line(&call(2, &b).to_string());
        server.line(&json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": { "name": "stack_ps", "arguments": {}, "n": 6 } }).to_string());
        server.line(&json!([call(3, &a), { "jsonrpc": "2.0", "id": "p", "method": "ping" }, call(4, &b), call(5, &a)]).to_string());
        gate.running(3);
        // Work-conserving: a worker is free, and every waiting call waits for its own checkout.
        assert_eq!((server.running, server.waiting.len()), (3, 3));
        assert!(server.running < MAX_RUNNING && server.waiting.iter().all(|w| w.project.as_ref().is_some_and(|p| server.busy.contains(p))));
        server.line(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 4 } }).to_string());
        assert_eq!(server.waiting.iter().map(|w| w.message["id"].as_u64().unwrap()).collect::<Vec<_>>(), [3, 5]);
        assert!(output.try_recv().is_err(), "nothing answered while every call is held");
        // Input ends.
        gate.open();
        server.finish(&received);
        let messages: Vec<Value> = output.try_iter().collect();
        let direct: BTreeSet<u64> = messages.iter().filter_map(|m| m["id"].as_u64()).collect();
        assert_eq!(direct, [1, 2, 6].into(), "{messages:?}");
        let batches: Vec<&Value> = messages.iter().filter(|m| m.is_array()).collect();
        assert_eq!(batches.len(), 1, "the batch went out exactly once: {messages:?}");
        let in_batch: BTreeSet<String> = batches[0].as_array().unwrap().iter().map(|r| r["id"].to_string()).collect();
        assert_eq!(in_batch, ["3", "5", "\"p\""].map(String::from).into(), "the cancelled call is owed nothing");
        let order = order.lock().unwrap();
        assert!(!order.contains(&4), "a cancelled waiting call ran: {order:?}");
        let on_a: Vec<u64> = order.iter().copied().filter(|n| [1, 3, 5].contains(n)).collect();
        assert_eq!(on_a, [1, 3, 5], "one checkout's calls ran in arrival order");
        assert_eq!(order.len(), 5);
        assert!(server.workers.is_empty() && server.busy.is_empty() && server.running == 0);
    }

    #[test]
    fn a_busy_checkout_holds_only_its_own_calls_and_keeps_their_order() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let log: Arc<Mutex<Vec<(String, Instant, Instant)>>> = Arc::default();
        let session = Session::start(sleeper(Arc::clone(&log)));
        // Many calls on `a` wait for one another without taking a worker each, so `b` still runs.
        for id in 1..=(MAX_RUNNING as u64 + 2) {
            session.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": a.path() }, "ms": 20 } }));
        }
        session.send(json!({ "jsonrpc": "2.0", "id": 100, "method": "tools/call", "params": { "name": "stack_status", "arguments": { "dir": b.path() }, "ms": 0 } }));
        let answered: Vec<u64> = session.close().iter().map(|m| m["id"].as_u64().unwrap()).collect();
        let on_a: Vec<u64> = answered.iter().copied().filter(|id| *id != 100).collect();
        assert_eq!(on_a, (1..=(MAX_RUNNING as u64 + 2)).collect::<Vec<_>>(), "one checkout's calls run in arrival order");
        assert!(answered.iter().position(|id| *id == 100).unwrap() < 3, "the other checkout did not wait behind them: {answered:?}");
        let log = log.lock().unwrap();
        let on_a: Vec<_> = log.iter().filter(|(d, _, _)| *d == a.path().to_str().unwrap()).collect();
        assert!(on_a.windows(2).all(|w| w[1].1 >= w[0].2), "two calls on one checkout overlapped");
    }

    #[test]
    fn progress_reports_each_step_before_the_response() {
        let caller: Caller = Arc::new(|_: &Value, _: Option<&[PathBuf]>| {
            crate::progress::notify(crate::progress::Event { step: "gc", phase: crate::progress::Phase::Ok, code: None, detail: None });
            crate::progress::started("install");
            crate::progress::notify(crate::progress::Event { step: "install", phase: crate::progress::Phase::Ok, code: None, detail: None });
            json!({ "done": true })
        });
        let session = Session::start(caller);
        session.send(json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": "stack_up", "arguments": { "dir": "/" }, "_meta": { "progressToken": 42 } } }));
        let seen = session.until(json!(7));
        let progress: Vec<&Value> = seen.iter().filter(|m| m["method"] == "notifications/progress").collect();
        let messages: Vec<&str> = progress.iter().map(|m| m["params"]["message"].as_str().unwrap()).collect();
        assert_eq!(messages, ["stack_up: started", "stack_up: gc ok", "stack_up: install started", "stack_up: install ok"]);
        assert!(progress.iter().all(|m| m["params"]["progressToken"] == 42));
        let counts: Vec<u64> = progress.iter().map(|m| m["params"]["progress"].as_u64().unwrap()).collect();
        assert!(counts.windows(2).all(|w| w[0] < w[1]), "{counts:?}");
        assert_eq!(seen.last().unwrap()["result"]["done"], true);
        // Without a token, nothing but the response.
        session.send(tool_call(8, "stack_up", json!({ "dir": "/" })));
        assert_eq!(session.until(json!(8)).len(), 1);
        session.close();
    }

    #[test]
    fn a_call_without_dir_uses_the_clients_only_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let session = Session::start(Arc::new(call));
        session.send(initialize("2025-06-18", json!({ "roots": { "listChanged": true } })));
        session.recv();
        // Held until the roots are known.
        session.send(tool_call(1, "stack_status", json!({})));
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        let ask = session.recv();
        assert_eq!(ask["method"], "roots/list", "{ask}");
        let uri = format!("file://{}", root.to_str().unwrap().replace(' ', "%20"));
        session.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "roots": [{ "uri": uri, "name": "checkout" }] } }));
        let reply = session.recv();
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["structuredContent"]["project"], json!(root), "{reply}");
        // Two roots: no guess.
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }));
        let ask = session.recv();
        assert_eq!(ask["method"], "roots/list");
        session.send(tool_call(2, "stack_status", json!({})));
        session.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "roots": [{ "uri": "file:///a" }, { "uri": "file:///b" }] } }));
        let error = &session.recv()["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "usage");
        assert!(error["hint"].as_str().unwrap().contains("absolute path"), "{error}");
        session.close();
    }

    #[test]
    fn a_client_that_never_answers_roots_gets_a_usage_error_not_the_cwd() {
        let session = Session::start(Arc::new(call));
        session.send(initialize("2025-06-18", json!({ "roots": {} })));
        session.recv();
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        assert_eq!(session.recv()["method"], "roots/list");
        let asked = Instant::now();
        session.send(tool_call(1, "stack_down", json!({})));
        let reply = session.until(json!(1)).pop().unwrap();
        assert!(asked.elapsed() >= ROOTS_WAIT - Duration::from_millis(500), "answered before the wait for roots ended: {reply}");
        assert_eq!(reply["result"]["structuredContent"]["error"]["code"], "usage", "{reply}");
        session.close();
    }

    #[test]
    fn without_roots_a_call_must_name_its_checkout() {
        let session = Session::start(Arc::new(call));
        session.send(initialize("2025-06-18", json!({})));
        session.recv();
        session.send(tool_call(1, "stack_down", json!({})));
        let error = session.recv()["result"]["structuredContent"]["error"].clone();
        assert_eq!(error["code"], "usage");
        assert!(error["hint"].as_str().unwrap().contains("pass `dir` as the absolute path"), "{error}");
        session.send(tool_call(2, "stack_down", json!({ "dir": "relative/checkout" })));
        let error = session.recv()["result"]["structuredContent"]["error"].clone();
        assert!(error["message"].as_str().unwrap().contains("must be an absolute path"), "{error}");
        session.close();
    }

    #[test]
    fn the_core_profile_lists_and_answers_only_its_tools() {
        let session = Session::start_with(Arc::new(|params: &Value, roots: Option<&[PathBuf]>| call_in(Profile::Core, Policy::default(), params, roots)), Profile::Core);
        session.send(initialize("2025-06-18", json!({})));
        let instructions = session.recv()["result"]["instructions"].as_str().unwrap().to_string();
        assert!(instructions.contains("--profile core"), "{instructions}");
        session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }));
        let listed = session.recv();
        let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["stack_up", "stack_restart", "stack_logs", "stack_status", "stack_exec", "stack_run", "stack_down", "stack_ps"]);
        assert!(listed["result"].to_string().len() < 10_000, "{} bytes", listed["result"].to_string().len());
        session.send(tool_call(2, "stack_doctor", json!({ "dir": "/" })));
        let error = session.recv()["result"]["structuredContent"]["error"].clone();
        assert_eq!(error["code"], "unknown_tool", "{error}");
        assert!(error["hint"].as_str().unwrap().contains("--profile full"), "{error}");
        // A core tool still refuses a relative `dir`.
        session.send(tool_call(3, "stack_status", json!({ "dir": "relative" })));
        assert_eq!(session.recv()["result"]["structuredContent"]["error"]["code"], "usage");
        session.close();
    }

    #[test]
    fn the_full_profile_lists_every_tool_with_its_output_schema() {
        let session = Session::start(Arc::new(call));
        session.send(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }));
        let listed = session.recv();
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 23);
        assert!(tools.iter().all(|t| t["outputSchema"]["required"].is_array()), "{listed}");
        assert!(listed["result"].to_string().len() < 26_800, "{} bytes", listed["result"].to_string().len());
        session.close();
    }

    #[test]
    fn a_root_inside_a_checkout_finds_its_stack_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap();
        let deep = repo.join("src/deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        std::fs::write(repo.join("stack.toml"), "[env]\nA = 'b'\n").unwrap();
        let session = Session::start(Arc::new(call));
        session.send(initialize("2025-06-18", json!({ "roots": {} })));
        session.recv();
        session.send(tool_call(1, "stack_inspect", json!({})));
        session.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        let ask = session.recv();
        session.send(json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "roots": [{ "uri": format!("file://{}", deep.display()) }] } }));
        let reply = session.recv();
        assert_eq!(reply["result"]["structuredContent"]["ok"], true, "{reply}");
        assert_eq!(reply["result"]["structuredContent"]["project"], json!(repo), "{reply}");
        session.close();
    }

    #[test]
    fn file_uris_become_paths() {
        assert_eq!(file_uri_path("file:///home/a%20b/c"), Some(PathBuf::from("/home/a b/c")));
        assert_eq!(file_uri_path("file://localhost/x"), Some(PathBuf::from("/x")));
        assert_eq!(file_uri_path("https://example.com/x"), None);
        assert_eq!(file_uri_path("file://host/x"), None);
    }
}
