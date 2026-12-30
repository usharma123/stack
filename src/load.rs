//! The judge's own load client. It is the only observer of an engine: it sends, times and records each request itself.

use crate::error::Result;
use crate::spec::{Id, Item, Load};
use crate::verdict::Row;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use ureq::{Agent, SendBody};

/// The most an engine can answer to one request.
const LONGEST: u64 = 64 << 20;

/// An engine that is running, and what goes into every request besides the item.
#[derive(Debug, Clone)]
pub struct Target {
    pub url: String,
    pub request: Map<String, Value>,
    pub system: Option<String>,
    pub sampling: Map<String, Value>,
}

/// What came back for one item. Nobody has marked it yet, so `row.correct` is false.
#[derive(Debug, Clone)]
pub struct Answer {
    pub row: Row,
    pub text: String,
    /// Tokens of the question, and those of them that the engine had kept from earlier ones, if it says so.
    pub cached: Option<(u64, u64)>,
    /// Why it did not come whole.
    pub fault: Option<String>,
}

/// A setting as an engine takes it. In a recipe a decimal is its text, and here it is a number again.
fn setting(value: &Value) -> Value {
    match value {
        Value::String(text) => match serde_json::from_str(text) {
            Ok(Value::Number(number)) if !number.is_i64() => number.into(),
            _ => value.clone(),
        },
        Value::Array(values) => values.iter().map(setting).collect(),
        Value::Object(fields) => fields.iter().map(|(name, value)| (name.clone(), setting(value))).collect(),
        value => value.clone(),
    }
}

impl Target {
    /// What goes into every request, as the engine takes it.
    pub fn settings(&self) -> Map<String, Value> {
        let sampling = self
            .sampling
            .iter()
            .map(|(name, value)| (name.clone(), if name == "stop" { value.clone() } else { setting(value) }));
        self.request.clone().into_iter().chain(sampling).collect()
    }

    /// The request for `item`. What the judge depends on itself cannot be set by a recipe.
    fn body(&self, item: &Item) -> Vec<u8> {
        let mut body = self.settings();
        let mut messages = item.messages();
        if let (Some(system), Some(messages)) = (&self.system, messages.as_array_mut()) {
            messages.insert(0, json!({ "role": "system", "content": system }));
        }
        body.insert("messages".into(), messages);
        body.insert("stream".into(), true.into());
        body.insert("stream_options".into(), json!({ "include_usage": true }));
        json!(body).to_string().into_bytes()
    }
}

/// The bytes of a request, and when the first of them was taken to be sent: once there is a connection.
struct Sending<'a> {
    bytes: &'a [u8],
    began: Option<Instant>,
}

impl Read for Sending<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.began.get_or_insert_with(Instant::now);
        self.bytes.read(buf)
    }
}

/// What an engine streamed.
#[derive(Default)]
struct Stream {
    text: String,
    first: Option<Instant>,
    finished: bool,
    /// Whether it finished because it was as long as it may be.
    full: bool,
    tokens: Option<u32>,
    calls: Option<u32>,
    cached: Option<(u64, u64)>,
    /// When it said that this was all.
    ended: Option<Instant>,
    /// What came that does not belong into the stream of one answer.
    fault: Option<String>,
}

impl Stream {
    /// Whether the answer is whole, as the engine itself says.
    fn intact(&self) -> bool {
        self.finished && self.ended.is_some() && self.tokens.is_some() && self.fault.is_none()
    }

    /// Take in `body` to its end, so that the connection can be used again, or to the first thing that does not
    /// belong into the stream of one answer.
    fn read(&mut self, body: impl BufRead) {
        self.fault = self.events(body).err();
    }

    /// An engine may allow fewer tokens than the request, such as those for which its context has room, and says
    /// that nowhere else. Only an answer that ends at the limit of the request is as long as was asked. To some engines
    /// null, -1 or 0 means no limit.
    fn check_length(&mut self, settings: &Map<String, Value>) {
        let (true, None, Some(tokens)) = (self.full, &self.fault, self.tokens) else { return };
        let limit = ["max_completion_tokens", "max_tokens"].iter().find_map(|name| {
            let told = settings.get(*name)?;
            let limit = told.as_f64().or_else(|| told.as_str()?.parse().ok())?;
            (limit >= 1.0).then_some((name, told, limit))
        });
        self.fault = match limit {
            Some((_, _, limit)) if f64::from(tokens) >= limit => None,
            Some((name, told, _)) => Some(format!("the engine cut it at {tokens} tokens, and {name} is {told}")),
            None => Some(format!("the engine cut it at {tokens} tokens, and max_tokens sets no limit")),
        };
    }

    fn events(&mut self, mut body: impl BufRead) -> std::result::Result<(), String> {
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let read = body.read_until(b'\n', &mut bytes);
            let text = String::from_utf8_lossy(&bytes);
            let odd = || format!("it sent {}", text.trim().chars().take(300).collect::<String>());
            match read {
                Ok(0) => return Ok(()),
                Err(e) => return self.ended.filter(|_| text.trim().is_empty()).map(drop).ok_or(e.to_string()),
                Ok(_) => {}
            }
            let line = std::str::from_utf8(&bytes).map_err(|_| odd())?;
            if self.ended.is_some() && !line.trim().is_empty() {
                return Err(odd());
            }
            let Some(data) = line.strip_prefix("data:") else { continue };
            if !data.ends_with('\n') {
                return Err(odd());
            }
            let data = data.trim();
            if data == "[DONE]" {
                self.ended = Some(Instant::now());
                continue;
            }
            let event: Value = serde_json::from_str(data).map_err(|_| odd())?;
            let choice = &event["choices"][0];
            let another = event["choices"][1].is_object() || !(choice["index"].is_null() || choice["index"] == 0);
            let piece = choice["delta"]["content"].as_str().filter(|piece| !piece.is_empty());
            let more = self.finished && (piece.is_some() || !choice["finish_reason"].is_null());
            if another || more || !event["error"].is_null() {
                return Err(odd());
            }
            if let Some(piece) = piece {
                self.first.get_or_insert_with(Instant::now);
                self.text += piece;
            }
            match choice["finish_reason"].as_str() {
                Some(why @ ("stop" | "length" | "tool_calls")) => (self.finished, self.full) = (true, why == "length"),
                Some(_) => return Err(odd()),
                None => {}
            }
            let used = |name: &str| event["usage"][name].as_u64().and_then(|n| n.try_into().ok());
            (self.tokens, self.calls) = (used("completion_tokens").or(self.tokens), used("calls").or(self.calls));
            let usage = &event["usage"];
            let cached = usage["prompt_tokens_details"]["cached_tokens"].as_u64();
            let told = usage["prompt_tokens"].as_u64().zip(cached).filter(|(asked, kept)| kept <= asked);
            self.cached = told.or(self.cached);
        }
    }
}

/// Ask for every item in order, `load.concurrency` at a time. Whatever goes wrong with a request is
/// in its row, and the rest are asked all the same. The answers are in the order of `items`.
///
/// Items with an `at_ms` are asked at that time, whatever became of the others. If `load.concurrency` are still open then,
/// it waits, and its times and its deadline count from when it was due, or a slow engine would look faster than it was.
/// The waits for a time become ever shorter, because a system can wake a program from a long one many milliseconds late.
///
/// Once `go_on` gives an error, nothing more is asked, and that error is the result.
pub fn run(target: &Target, items: &[Item], load: &Load, go_on: impl Fn() -> Result<()>) -> Result<Vec<Answer>> {
    let asked: Vec<(Id, Vec<u8>, &Item)> =
        items.iter().map(|item| Ok((item.id()?, target.body(item), item))).collect::<Result<_>>()?;
    let workers = items.len().min(load.concurrency as usize);
    let agent: Agent = Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .max_idle_connections(workers)
        .max_idle_connections_per_host(workers)
        .build()
        .into();
    let (url, settings) = (format!("{}/v1/chat/completions", target.url), target.settings());
    let (began, over) = (Instant::now(), AtomicBool::new(false));
    let at = |time: Instant| time.duration_since(began).as_micros() as u64;
    let due = |item: &Item| item.at_ms.map(|ms| began + Duration::from_millis(ms));
    let ask = |(id, body, item): &(Id, Vec<u8>, &Item)| {
        let (due, called, mut stream) = (due(item), Instant::now(), Stream::default());
        let deadline = Duration::from_millis(item.deadline_ms);
        let left = deadline.saturating_sub(due.map_or(Duration::ZERO, |due| called - due));
        let mut sending = Sending { bytes: body, began: None };
        let request = agent.post(&url).config().timeout_global(Some(left)).http_status_as_error(false).build();
        let request = request.header("content-type", "application/json").header("content-length", body.len());
        let sent = (!left.is_zero()).then(|| request.send(SendBody::from_reader(&mut sending)));
        match sent.transpose() {
            Ok(None) => stream.fault = Some("its deadline was over before it could be asked".into()),
            Ok(Some(response)) if response.status().is_success() => {
                stream.read(BufReader::new(response.into_body().into_reader().take(LONGEST)));
                stream.check_length(&settings);
            }
            Ok(Some(response)) => {
                let (status, mut said) = (response.status(), vec![]);
                _ = response.into_body().into_reader().take(300).read_to_end(&mut said);
                stream.fault = Some(format!("{status}: {}", String::from_utf8_lossy(&said)));
            }
            Err(e) => stream.fault = Some(e.to_string()),
        }
        let (sent, ended) = (due.or(sending.began).unwrap_or(called), stream.ended.unwrap_or_else(Instant::now));
        let row = Row {
            item: id.clone(),
            sent_us: at(sent),
            first_us: stream.first.map(at),
            ended_us: at(ended),
            tokens_out: stream.tokens.unwrap_or(0).into(),
            calls: stream.calls.map(Into::into),
            correct: false,
            on_time: stream.ended.is_some() && ended - sent <= deadline,
            intact: stream.intact(),
        };
        let uncounted = stream.finished && stream.ended.is_some() && stream.tokens.is_none();
        let why = if uncounted {
            "the engine did not say how many tokens it wrote"
        } else {
            "it ended before the answer was whole"
        };
        let fault = stream.fault.or_else(|| (!row.intact).then(|| why.into()));
        Answer { row, text: stream.text, cached: stream.cached, fault }
    };
    let mut answers: Vec<Option<Answer>> = items.iter().map(|_| None).collect();
    let mut queue: Vec<_> = asked.iter().zip(&mut answers).collect();
    queue.sort_by_key(|((.., item), _)| item.at_ms);
    let queue = Mutex::new(queue.into_iter());
    let next = || {
        let next = queue.lock().unwrap().next()?;
        let left = || due(next.0 .2)?.checked_duration_since(Instant::now()).filter(|left| !left.is_zero());
        while let (false, Some(left)) = (over.load(Relaxed), left()) {
            thread::sleep((left / 2).min(Duration::from_millis(100)));
        }
        (!over.load(Relaxed)).then_some(next)
    };
    let work = || {
        while let Some((asked, answer)) = next() {
            *answer = Some(ask(asked));
        }
    };
    thread::scope(|scope| -> Result<()> {
        let workers: Vec<_> = (0..workers).map(|_| scope.spawn(work)).collect();
        while !workers.iter().all(|worker| worker.is_finished()) {
            go_on().inspect_err(|_| over.store(true, Relaxed))?;
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    })?;
    Ok(answers.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::StackError;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Barrier};

    const WORD: &str = "certainly";
    const WHOLE: &str = r#"data: {"choices": [{"delta": {"content": "yes"}, "finish_reason": "stop"}], "usage": {"completion_tokens": 1}}

data: [DONE]

"#;

    /// Starts the program in its arguments and prints the port its server got.
    const ANY_PORT: &str = "
import http.server, runpy, sys
class Server(http.server.ThreadingHTTPServer):
    def server_activate(self):
        super().server_activate()
        print(self.server_port, flush=True)
http.server.ThreadingHTTPServer = Server
sys.argv.pop(0)
runpy.run_path(sys.argv[0], run_name='__main__')
";

    /// The engine in `adapters/tests/fakes`, which always knows the answer and has one fault.
    struct Fake {
        child: Child,
        url: String,
        _weights: tempfile::TempDir,
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            _ = self.child.kill();
            _ = self.child.wait();
        }
    }

    fn fake(fault: &str, token_us: u32) -> Fake {
        let weights = tempfile::tempdir().unwrap();
        std::fs::write(weights.path().join("skill"), "1000").unwrap();
        let mut child = Command::new("python3")
            .args(["-c", ANY_PORT, "adapters/tests/fakes/engine.py", "serve", "--port=0", "--ctx=1"])
            .args([format!("--fault={fault}"), format!("--token_us={token_us}"), "--weights".into()])
            .arg(weights.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut port = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut port).unwrap();
        Fake { child, url: format!("http://127.0.0.1:{}", port.trim()), _weights: weights }
    }

    /// An engine that does `answer` with each connection, once the whole request is there.
    fn engine(answer: impl Fn(TcpStream) + Send + Sync + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let answer = Arc::new(answer);
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let answer = answer.clone();
                thread::spawn(move || {
                    let (mut asked, mut buf) = (Vec::new(), [0; 4096]);
                    while !asked.ends_with(b"}") {
                        let n = stream.read(&mut buf).unwrap();
                        asked.extend_from_slice(&buf[..n]);
                    }
                    stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n").unwrap();
                    answer(stream);
                });
            }
        });
        url
    }

    fn run(target: &Target, items: &[Item], load: &Load) -> Result<Vec<Answer>> {
        super::run(target, items, load, || Ok(()))
    }

    fn target(url: &str) -> Target {
        Target { url: url.into(), request: Map::new(), system: None, sampling: Map::new() }
    }

    fn items(count: usize, deadline_ms: impl Fn(usize) -> u64) -> Vec<Item> {
        let item = |n| Item {
            input: format!("{n} {WORD}").into(),
            reference: WORD.into(),
            deadline_ms: deadline_ms(n),
            at_ms: None,
        };
        (0..count).map(item).collect()
    }

    fn took(row: &Row) -> u64 {
        row.ended_us - row.sent_us
    }

    #[test]
    fn whatever_an_engine_does_wrong_is_in_its_rows_and_the_round_goes_on() {
        let tenth = |n: usize| n % 10 == 8;
        let last = |n: usize| n >= 20;
        let faults: [(&str, &(dyn Fn(usize) -> bool + Sync)); 8] = [
            ("none", &|_| false),
            ("no_usage", &|_| true),
            ("cuts", &tenth),
            ("refuses", &tenth),
            ("garbage", &tenth),
            ("late", &tenth),
            ("hangs", &last),
            ("dies", &last),
        ];
        let check = |fault: &str, breaks: &dyn Fn(usize) -> bool| {
            let engine = fake(fault, 0);
            let silent = ["late", "hangs"].contains(&fault);
            let done = |n: usize| fault == "no_usage" || !breaks(n);
            let items = items(24, |n| if silent && breaks(n) { 100 } else { 60_000 });
            let answers = run(&target(&engine.url), &items, &Load { concurrency: 1 }).unwrap();
            assert_eq!(answers.len(), items.len());
            for (n, Answer { row, text, .. }) in answers.iter().enumerate() {
                assert_eq!((&row.item, row.intact), (&items[n].id().unwrap(), !breaks(n)), "{fault} {n}");
                assert_eq!(row.on_time, done(n), "{fault} {n}");
                assert!(n == 0 || row.sent_us >= answers[n - 1].row.ended_us, "{fault} {n}");
                if row.intact {
                    assert_eq!((text.as_str(), row.tokens_out), (WORD, WORD.len() as u64));
                    assert!(row.first_us.is_some_and(|first| row.sent_us <= first && first <= row.ended_us));
                } else if silent {
                    assert!((50_000..2_000_000).contains(&took(row)), "{fault} {n} took {} us", took(row));
                }
            }
        };
        thread::scope(|scope| faults.iter().for_each(|(fault, breaks)| _ = scope.spawn(|| check(fault, breaks))));
    }

    #[test]
    fn the_first_piece_is_timed_when_it_comes_and_not_with_the_rest() {
        let engine = fake("none", 10_000);
        for Answer { row, .. } in run(&target(&engine.url), &items(5, |_| 60_000), &Load { concurrency: 5 }).unwrap() {
            assert!(row.ended_us - row.first_us.unwrap() >= 60_000, "{row:?}");
        }
    }

    #[test]
    fn as_many_requests_as_asked_are_in_flight_and_never_more() {
        let together = Barrier::new(32);
        let url = engine(move |mut stream| {
            together.wait();
            _ = stream.write_all(WHOLE.as_bytes());
        });
        let answers = run(&target(&url), &items(96, |_| 10_000), &Load { concurrency: 32 }).unwrap();
        assert!(answers.iter().all(|answer| answer.row.intact), "fewer than 32 were in flight");
        for Answer { row, .. } in &answers {
            let open = answers.iter().filter(|a| a.row.sent_us <= row.sent_us && row.sent_us < a.row.ended_us);
            assert!(open.count() <= 32);
        }
    }

    #[test]
    fn a_replay_asks_each_item_at_its_time_whatever_became_of_the_others() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let began = Instant::now();
        let times = asked.clone();
        let url = engine(move |mut stream| {
            let nth = {
                let mut times = times.lock().unwrap();
                times.push(began.elapsed());
                times.len()
            };
            thread::sleep(Duration::from_millis(if nth == 1 { 400 } else { 0 }));
            _ = stream.write_all(WHOLE.as_bytes());
        });
        let at = |n: usize| (n as u64 * 37 % 60) * 5;
        let mut items = items(60, |_| 10_000);
        items.iter_mut().enumerate().for_each(|(n, item)| item.at_ms = Some(at(n)));
        let start = began.elapsed();
        let answers = run(&target(&url), &items, &Load { concurrency: 16 }).unwrap();
        for (n, Answer { row, .. }) in answers.iter().enumerate() {
            assert_eq!((&row.item, row.sent_us, row.intact), (&items[n].id().unwrap(), at(n) * 1000, true));
        }
        let asked = asked.lock().unwrap();
        let late = |(n, time): (usize, &Duration)| (*time - start).saturating_sub(Duration::from_millis(n as u64 * 5));
        let late: Vec<Duration> = asked.iter().enumerate().map(late).collect();
        assert!(asked.len() == 60 && late.iter().all(|late| *late < Duration::from_millis(100)), "{late:?}");
        let longest = answers.iter().map(|answer| took(&answer.row)).max();
        assert!(longest >= Some(400_000), "the first one asked was still open when the last one was asked");
    }

    #[test]
    fn a_replay_that_is_told_to_end_asks_nothing_more() {
        let asked = Arc::new(Mutex::new(0));
        let count = asked.clone();
        let url = engine(move |_| *count.lock().unwrap() += 1);
        let mut items = items(3, |_| 10_000);
        items.iter_mut().zip([0, 60_000, 60_000]).for_each(|(item, at)| item.at_ms = Some(at));
        let go_on = || match *asked.lock().unwrap() {
            0 => Ok(()),
            _ => Err(StackError::new("stopped", "someone asked")),
        };
        let ended = super::run(&target(&url), &items, &Load { concurrency: 2 }, go_on);
        assert_eq!(ended.unwrap_err().code, "stopped");
        thread::sleep(Duration::from_millis(50));
        assert_eq!(*asked.lock().unwrap(), 1, "the one that waited for its time was not asked");
    }

    #[test]
    fn what_a_replay_cannot_ask_in_time_counts_from_when_it_was_due() {
        let asked = Arc::new(Mutex::new(0));
        let count = asked.clone();
        let url = engine(move |mut stream| {
            *count.lock().unwrap() += 1;
            thread::sleep(Duration::from_millis(300));
            _ = stream.write_all(WHOLE.as_bytes());
        });
        let mut items = items(3, |n| [10_000, 10_000, 100][n]);
        items.iter_mut().zip([0, 20, 30]).for_each(|(item, at)| item.at_ms = Some(at));
        let answers = run(&target(&url), &items, &Load { concurrency: 1 }).unwrap();
        let rows = [0, 1, 2].map(|n| &answers[n].row);
        assert_eq!(rows.map(|row| (row.sent_us, row.on_time)), [(0, true), (20_000, true), (30_000, false)]);
        assert!(rows[1].first_us.unwrap() - rows[1].sent_us >= 500_000, "the wait for the first belongs to it");
        assert_eq!((*asked.lock().unwrap(), rows[2].intact), (2, false), "nobody waits for the third any more");
        assert_eq!(answers[2].fault.as_deref(), Some("its deadline was over before it could be asked"));
    }

    #[test]
    fn an_answer_has_ended_when_the_engine_says_so_and_not_when_it_hangs_up() {
        let url = engine(|mut stream| {
            stream.write_all(WHOLE.as_bytes()).unwrap();
            thread::sleep(Duration::from_millis(400));
        });
        let answers = run(&target(&url), &items(1, |_| 300), &Load { concurrency: 1 }).unwrap();
        let row = &answers[0].row;
        assert!(row.on_time && row.intact && took(row) < 200_000, "{row:?}");
    }

    #[test]
    fn an_engine_that_keeps_talking_is_abandoned_at_the_deadline_all_the_same() {
        let url = engine(|mut stream| {
            while stream.write_all(b": still here\n\n").is_ok() {
                thread::sleep(Duration::from_millis(1));
            }
        });
        let answers = run(&target(&url), &items(1, |_| 100), &Load { concurrency: 1 }).unwrap();
        let row = &answers[0].row;
        assert!(!row.on_time && !row.intact && took(row) < 2_000_000, "{row:?}");
    }

    #[test]
    fn an_answer_cut_shorter_than_the_request_allows_is_not_whole() {
        let url = engine(|mut stream| _ = stream.write_all(WHOLE.replace("stop", "length").as_bytes()));
        let ask = |request: Value| {
            let mut target = target(&url);
            target.sampling = request.as_object().unwrap().clone();
            let Answer { row, fault, .. } =
                run(&target, &items(1, |_| 10_000), &Load { concurrency: 1 }).unwrap().remove(0);
            assert_eq!((row.intact, row.tokens_out), (fault.is_none(), 1));
            fault
        };
        for whole in [json!({ "max_tokens": 1 }), json!({ "max_completion_tokens": "1.0" })] {
            assert_eq!(ask(whole), None);
        }
        let unlimited = "the engine cut it at 1 tokens, and max_tokens sets no limit";
        assert_eq!(ask(json!({})).unwrap(), unlimited);
        for name in ["max_tokens", "max_completion_tokens"] {
            for none in [json!(null), json!(-1), json!("-1"), json!(0)] {
                assert_eq!(ask(json!({ name: none })).unwrap(), unlimited);
            }
            assert_eq!(ask(json!({ name: 2 })).unwrap(), format!("the engine cut it at 1 tokens, and {name} is 2"));
            assert!(ask(json!({ name: "2" })).unwrap().contains("the engine cut it at 1 tokens"));
        }
        let url = engine(|mut stream| _ = stream.write_all(WHOLE.as_bytes()));
        let target = Target { sampling: Map::from_iter([("max_tokens".into(), 2.into())]), ..target(&url) };
        let answers = run(&target, &items(1, |_| 10_000), &Load { concurrency: 1 }).unwrap();
        assert!(answers[0].row.intact, "it had said all");
    }

    #[test]
    fn an_engine_with_an_https_address_is_asked_over_tls() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let first = thread::spawn(move || {
            let mut greeting = [0; 3];
            listener.accept().unwrap().0.read_exact(&mut greeting).unwrap();
            greeting
        });
        let answers = run(&target(&url), &items(1, |_| 10_000), &Load { concurrency: 1 }).unwrap();
        assert_eq!(first.join().unwrap(), [0x16, 3, 1], "a handshake");
        assert!(!answers[0].row.on_time && !answers[0].row.intact);
    }

    #[test]
    fn a_request_holds_the_recipe_and_the_messages() {
        let map = |value: Value| value.as_object().unwrap().clone();
        let target = Target {
            url: String::new(),
            request: map(json!({ "model": "m" })),
            system: Some("be brief".into()),
            sampling: map(
                json!({ "temperature": "0.7", "xtc_threshold": "1e-1", "logit_bias": { "15": "-1.5" }, "top_p": 1, "reasoning_format": "none", "stop": "0.5", "stream": false }),
            ),
        };
        let messages =
            json!([{ "role": "system", "content": "be brief" }, { "role": "user", "content": "0 certainly" }]);
        let whole: Value = serde_json::from_slice(&target.body(&items(1, |_| 1)[0])).unwrap();
        let rest = json!({ "model": "m", "temperature": 0.7, "xtc_threshold": 0.1, "logit_bias": { "15": -1.5 }, "top_p": 1, "reasoning_format": "none", "stop": "0.5", "stream": true, "stream_options": { "include_usage": true } });
        assert_eq!((&whole["messages"], whole.as_object().unwrap().len()), (&messages, 10));
        assert!(rest.as_object().unwrap().iter().all(|(name, value)| whole[name] == *value), "{whole}");
    }

    /// A connection on which nothing more comes before the deadline.
    struct Stalled;

    impl Read for Stalled {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::TimedOut.into())
        }
    }

    #[test]
    fn an_answer_is_whole_only_with_a_finish_a_count_and_an_end() {
        let took = |bytes: &[u8]| {
            let mut stream = Stream::default();
            stream.read(bytes);
            stream
        };
        let read = |text: &str| took(text.as_bytes());
        let mlx = r#": keepalive 1/2

data: {"object": "chat.completion.chunk", "choices": [{"delta": {"role": "assistant", "content": ""}, "finish_reason": null}], "usage": null}

data: {"object": "chat.completion.chunk", "choices": [{"delta": {"content": "yes"}, "finish_reason": "length"}]}

data: {"object": "chat.completion", "choices": [], "usage": {"completion_tokens": 1}}

data: [DONE]

"#;
        for text in [mlx, &mlx.replace('\n', "\r\n"), &mlx.replace("data: ", "data:"), WHOLE] {
            let stream = read(text);
            assert_eq!((stream.text.as_str(), stream.tokens, stream.intact()), ("yes", Some(1), true));
        }
        assert!(read(&mlx.replace("yes", "")).first.is_none(), "an empty piece is not content");
        for missing in ["\"length\"", "{\"completion_tokens\": 1}", "[DONE]"] {
            assert!(!read(&mlx.replace(missing, "null")).intact(), "without {missing}");
        }
        assert!(!read(&mlx.replace("tokens\": 1", "tokens\": 18446744073709551615")).intact());
        assert!(!read(&mlx.replace("yes\"}", "yes")).intact());
        assert!(!read(&mlx.replace("\"length\"", "\"error\"")).intact());
        assert!(!read(&mlx.replace("\"usage\": null", "\"error\": { \"message\": \"out of memory\" }")).intact());
        assert!(!read(&mlx.replace("{\"delta\": {\"content\"", "{\"index\": 1, \"delta\": {\"content\"")).intact());
        assert!(!read(&mlx.replace("{\"delta\": {\"content\"", "{\"index\": -1, \"delta\": {\"content\"")).intact());
        assert!(!read(&format!("data: [DONE]\n\n{mlx}")).intact(), "an end before the answer");
        assert!(!read(&format!("{mlx}data: {{\"error\": \"too late\"}}\n\n")).intact(), "an error after the end");
        assert!(!read(&format!("{mlx}{{\"error\": \"too late\"}}\n")).intact(), "an error that is no event");
        assert!(!took(&[mlx.as_bytes(), b"data: \xff\n"].concat()).intact(), "bytes after the end that are no text");
        assert!(!read(mlx.trim_end()).intact(), "a line that does not end");
        for (tail, whole) in [("", true), ("\n", true), ("data: {\"error\"", false), ("{", false)] {
            let mut stream = Stream::default();
            stream.read(BufReader::new(format!("{mlx}{tail}").as_bytes().chain(Stalled)));
            assert_eq!(stream.intact(), whole, "it stalls after {tail:?}");
        }
        let (head, tail) = mlx.split_once("data: {\"object\": \"chat.completion\"").unwrap();
        assert!(!read(&format!("{head}{}", mlx.split_once("1/2").unwrap().1)).intact(), "two answers: {tail}");
    }
}
