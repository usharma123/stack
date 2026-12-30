//! The items of an exam: where they come from, which are drawn, and how answers are marked.

use crate::adapter::Program;
use crate::error::{io_error, Result, StackError};
use crate::hash::{hex, hmac, tree, Entry};
use crate::load::Answer;
use crate::spec::{Id, Item, Pool, Scorer};
use crate::verdict::Row;
use serde_json::{json, Deserializer, Number, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::mem::discriminant;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a scorer or generator may take to answer. A scorer may have to run what it is given.
const PATIENCE: Duration = Duration::from_secs(600);

/// How many times the items of a draw a generator is asked for before it counts as used up.
const TRIES: usize = 20;

/// The most items asked of a generator at once.
const BATCH: usize = 2000;

/// What is wrong with an item that cannot be asked.
const SHAPE: &str = "input is neither text nor a list of messages, each with role and content";

/// The items of each round, and the first counter the generator was not asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drawn {
    pub rounds: Vec<Vec<Item>>,
    pub next: u64,
}

/// The one file of the artifact in `dir` that is `what`.
fn only(dir: &Path, what: &str, is: impl Fn(&Entry) -> bool) -> Result<PathBuf> {
    let found: Vec<Entry> = tree(dir)?.into_iter().filter(is).collect();
    let [file] = &found[..] else {
        let why = format!("{} has {} {what} files and must have one", dir.display(), found.len());
        return Err(StackError::new("artifact_invalid", why));
    };
    Ok(dir.join(&file.path))
}

/// The program an artifact holds: its one executable file.
pub fn program(dir: &Path) -> Result<Program> {
    let path = only(dir, "executable", |file| file.exec)?;
    Ok(Program { argv: vec![path.to_string_lossy().into_owned()], timeout: PATIENCE })
}

/// The items an artifact holds, one on each line of its one `.jsonl` file. Only those with a time may ask the same twice.
pub fn read_items(dir: &Path) -> Result<Vec<Item>> {
    let path = only(dir, ".jsonl", |file| file.path.ends_with(".jsonl"))?;
    let text = fs::read_to_string(&path).map_err(|e| io_error(path.display(), e))?;
    let mut seen = HashSet::new();
    let read = |(n, line)| {
        let wrong = |why: String| StackError::new("items_invalid", format!("{} line {}: {why}", path.display(), n + 1));
        let item: Item = serde_json::from_str(line).map_err(|e| wrong(e.to_string()))?;
        if !item.can_be_asked() {
            return Err(wrong(SHAPE.into()));
        }
        if !seen.insert(item.id().map_err(|e| wrong(e.message))?) && item.at_ms.is_none() {
            return Err(wrong("asks the same as a line before it".into()));
        }
        Ok(item)
    };
    let items: Vec<Item> = text.lines().enumerate().map(read).collect::<Result<_>>()?;
    if items.iter().any(|item| item.at_ms.is_some() != items[0].at_ms.is_some()) {
        return Err(StackError::new(
            "items_invalid",
            format!("{}: every line has `at_ms` or none has", path.display()),
        ));
    }
    Ok(items)
}

/// Draw items that are not in `used`. Which ones, and in which order, follows from `seed` alone.
pub fn draw(
    pool: &Pool,
    dir: &Path,
    seed: &[u8; 32],
    used: &HashSet<Id>,
    mut next: u64,
    rounds: u64,
    round_items: u64,
) -> Result<Drawn> {
    let wanted = (rounds * round_items) as usize;
    let mut items = Vec::new();
    match pool {
        Pool::Items(_) => {
            let mut order = BTreeMap::new();
            for item in read_items(dir)? {
                let id = item.id()?;
                if !used.contains(&id) {
                    order.insert(hmac(seed, id.as_bytes()), item);
                }
            }
            items.extend(order.into_values());
        }
        Pool::Generator(_) => {
            let (generator, mut seen) = (program(dir)?, HashSet::new());
            let end = next + (TRIES * wanted) as u64;
            while items.len() < wanted && next < end {
                let numbers: Vec<u64> = (next..end).take(wanted.min(BATCH)).map(|n| number(seed, n)).collect();
                next += numbers.len() as u64;
                let made: Vec<Item> = generator.ask("items", json!({ "seed": hex(seed), "numbers": numbers }))?;
                whole("items", made.len(), numbers.len())?;
                if !made.iter().all(Item::can_be_asked) {
                    return Err(StackError::new("adapter_failed", format!("the answer to items: {SHAPE}")));
                }
                for item in made {
                    let id = item.id()?;
                    if !used.contains(&id) && seen.insert(id) {
                        items.push(item);
                    }
                }
            }
        }
    }
    if items.iter().any(|item| item.at_ms.is_some()) {
        let why = "an exam draws its questions, so the times in `at_ms` would mean nothing: they are for measurements";
        return Err(StackError::new("items_invalid", why));
    }
    if items.len() < wanted {
        let why = format!(
            "the exam needs {wanted} questions that were in no exam or measurement, and its pool has {}",
            items.len()
        );
        return Err(StackError::new("exam_spent", why).hint("seal an exam with more questions"));
    }
    let mut items = items.into_iter();
    Ok(Drawn { rounds: (0..rounds).map(|_| items.by_ref().take(round_items as usize).collect()).collect(), next })
}

/// The number a generator is asked for at `counter`: any draw is a random sample of what it can make.
fn number(seed: &[u8; 32], counter: u64) -> u64 {
    let mac = hmac(seed, format!("item:{counter}").as_bytes());
    u64::from_str_radix(&mac[..16], 16).expect("a digest is hex") & i64::MAX as u64
}

/// An error unless a program answered `op` with one entry for each it was asked for.
fn whole(op: &str, got: usize, asked: usize) -> Result<()> {
    match got == asked {
        true => Ok(()),
        false => Err(StackError::new("adapter_failed", format!("the answer to {op} has {got} entries, not {asked}"))),
    }
}

/// Set `row.correct` of each answer to the item in the same place. `dir` holds the scorer's program.
/// An answer that did not arrive whole is never correct.
pub fn mark(scorer: &Scorer, dir: Option<&Path>, items: &[Item], answers: &mut [Answer]) -> Result<()> {
    let marks: Vec<bool> = match (scorer, dir) {
        (Scorer::Exact, _) => {
            let text = |reference: &Value| reference.as_str().map_or_else(|| reference.to_string(), str::to_string);
            items.iter().zip(&*answers).map(|(i, a)| text(&i.reference).trim() == a.text.trim()).collect()
        }
        (Scorer::Json, _) => items.iter().zip(&*answers).map(|(i, a)| holds(&a.text, &i.reference)).collect(),
        (Scorer::Program(id), None) => {
            return Err(StackError::new("artifact_unknown", format!("the scorer {id} is not here")));
        }
        (Scorer::Program(_), Some(dir)) => {
            let asked =
                |(i, a): (&Item, &Answer)| json!({ "input": i.input, "reference": i.reference, "answer": a.text });
            let asked: Vec<Value> = items.iter().zip(&*answers).map(asked).collect();
            program(dir)?.ask("score", json!({ "answers": asked }))?
        }
    };
    whole("score", marks.len(), answers.len())?;
    answers.iter_mut().zip(marks).for_each(|(answer, mark)| answer.row.correct = mark && answer.row.intact);
    Ok(())
}

/// Ask the programs of an exam for one item and for the mark of an empty answer to it. Reads all of a file of items.
pub fn try_out(pool: &Pool, dir: &Path, scorer: &Scorer, scorer_dir: Option<&Path>) -> Result<()> {
    let drawn = draw(pool, dir, &[0; 32], &HashSet::new(), 0, 1, 1)?;
    let row = Row {
        item: drawn.rounds[0][0].id()?,
        sent_us: 0,
        first_us: None,
        ended_us: 0,
        tokens_out: 0,
        calls: None,
        correct: false,
        on_time: true,
        intact: true,
    };
    mark(scorer, scorer_dir, &drawn.rounds[0], &mut [Answer { row, text: String::new(), cached: None, fault: None }])
}

/// Whether `text` holds the JSON value `reference` and no other of its kind.
fn holds(text: &str, reference: &Value) -> bool {
    let mut found = values(text);
    found.retain(|value| discriminant(value) == discriminant(reference));
    !found.is_empty() && found.iter().all(|value| same(value, reference))
}

/// The JSON values in `text`, whatever is written around them. What is inside another is not listed.
fn values(mut text: &str) -> Vec<Value> {
    let mut found = Vec::new();
    while let Some(first) = text.trim_start().chars().next() {
        text = text.trim_start();
        let mut json = Deserializer::from_str(text).into_iter();
        let end = match json.next() {
            Some(Ok(value)) if "{[\"".contains(first) => {
                found.push(value);
                json.byte_offset()
            }
            _ => {
                let end = text.find(|c: char| !c.is_alphanumeric() && !"+-.,".contains(c)).unwrap_or(text.len());
                found.extend(serde_json::from_str::<Value>(text[..end].trim_end_matches(['.', ','])));
                end.max(first.len_utf8())
            }
        };
        text = &text[end..];
    }
    found
}

/// The exact value of a number that has no fraction. Beyond 2^53 a number written with a point or an exponent has lost
/// its last digits when it is read, and has none.
fn whole_number(number: &Number) -> Option<i128> {
    let float = || number.as_f64().filter(|n| n.fract() == 0.0 && n.abs() < (1u64 << 53) as f64).map(|n| n as i128);
    number.as_i128().or_else(float)
}

/// Whether two JSON values are equal. A number is its value, however it is written.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a == b || whole_number(a).is_some_and(|a| whole_number(b) == Some(a)),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b)),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(key, a)| b.get(key).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verdict::Row;
    use std::process::Command;

    const SEED: [u8; 32] = [7; 32];

    /// An artifact with one executable file. A shell writes it, because a file this process still
    /// had open for writing could not be started.
    fn script(body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = "printf '%s' \"$1\" > \"$0\" && chmod +x \"$0\"";
        let text = format!("#!/usr/bin/env python3\nimport json, sys\nasked = json.load(sys.stdin)['in']\n{body}");
        let ran = Command::new("sh").args(["-c", write]).arg(dir.path().join("run.py")).arg(text).status().unwrap();
        assert!(ran.success());
        dir
    }

    fn file(lines: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("orders.jsonl"), lines).unwrap();
        dir
    }

    fn lines(numbers: std::ops::Range<u32>) -> String {
        numbers.map(|n| format!("{{\"input\": \"question {n}\", \"reference\": {n}.5}}\n")).collect()
    }

    fn ids(drawn: &Drawn) -> Vec<Id> {
        drawn.rounds.iter().flatten().map(|item| item.id().unwrap()).collect()
    }

    fn answer(text: &str) -> Answer {
        let row = Row {
            item: String::new(),
            sent_us: 0,
            first_us: Some(1),
            ended_us: 2,
            tokens_out: 1,
            calls: None,
            correct: false,
            on_time: true,
            intact: true,
        };
        Answer { row, text: text.into(), cached: None, fault: None }
    }

    fn marked(scorer: &Scorer, dir: Option<&Path>, reference: Value, texts: &[&str]) -> Vec<bool> {
        let items = vec![Item { input: "q".into(), reference, deadline_ms: 1, at_ms: None }; texts.len()];
        let mut answers: Vec<Answer> = texts.iter().map(|text| answer(text)).collect();
        mark(scorer, dir, &items, &mut answers).unwrap();
        answers.iter().map(|answer| answer.row.correct).collect()
    }

    #[test]
    fn a_line_that_is_no_item_or_asks_again_is_named_by_its_number() {
        assert_eq!(read_items(file(&lines(0..3)).path()).unwrap()[2].reference, json!(2.5));
        let again = r#"{"input": [{"role": "user", "content": "question 1"}], "reference": 0}"#;
        let shape = r#"{"input": {"text": "hi"}, "reference": 0}"#;
        let number = r#"{"input": [{"role": "user", "content": 17}], "reference": 0}"#;
        let part = r#"{"input": [{"role": "user", "content": [{"type": "text", "text": 17}]}], "reference": 0}"#;
        let shapes = [shape, number, part].map(|bad| (bad, "input is"));
        let cases = [("{}", "missing"), (again, "asks the same"), shapes[0], shapes[1], shapes[2]];
        for (bad, at) in cases.map(|(bad, why)| (bad, "line 4: ".to_string() + why)) {
            let error = read_items(file(&(lines(0..3) + bad)).path()).unwrap_err();
            assert_eq!(error.code, "items_invalid");
            assert!(error.message.contains(&at), "{error}");
        }
        assert_eq!(read_items(script("").path()).unwrap_err().code, "artifact_invalid");
        assert_eq!(program(file("").path()).unwrap_err().code, "artifact_invalid");
    }

    #[test]
    fn a_file_has_a_time_for_each_item_or_for_none_and_an_exam_takes_none() {
        let line = |n: u32, at: &str| format!(r#"{{"input": "question {n}", "reference": 1{at}}}"#) + "\n";
        let timed = line(1, r#", "at_ms": 20"#);
        let items = read_items(file(&(timed.clone() + &line(2, r#", "at_ms": 0"#))).path()).unwrap();
        assert_eq!([items[0].at_ms, items[1].at_ms], [Some(20), Some(0)]);
        assert_eq!(items[0].id().unwrap(), read_items(file(&line(1, "")).path()).unwrap()[0].id().unwrap());
        assert_eq!(read_items(file(&(timed.clone() + &line(1, r#", "at_ms": 30"#))).path()).unwrap().len(), 2);
        let error = read_items(file(&(timed.clone() + &line(2, ""))).path()).unwrap_err();
        assert_eq!((error.code, error.message.contains("at_ms")), ("items_invalid", true));
        let made = script("print(json.dumps({'ok': [{'input': 'q', 'reference': 1, 'at_ms': 5}]}))");
        for (pool, dir) in [(Pool::Items("p".into()), file(&timed)), (Pool::Generator("p".into()), made)] {
            let error = try_out(&pool, dir.path(), &Scorer::Exact, None).unwrap_err();
            assert_eq!((error.code, error.message.contains("at_ms")), ("items_invalid", true));
        }
    }

    #[test]
    fn a_pool_is_drawn_in_the_order_of_the_seed_without_what_was_used() {
        let (dir, pool) = (file(&lines(0..20)), Pool::Items("pool".into()));
        let first = draw(&pool, dir.path(), &SEED, &HashSet::new(), 5, 3, 4).unwrap();
        assert_eq!((first.rounds.iter().map(Vec::len).collect::<Vec<_>>(), first.next), (vec![4, 4, 4], 5));
        let macs: Vec<String> = ids(&first).iter().map(|id| hmac(&SEED, id.as_bytes())).collect();
        assert!(macs.is_sorted());
        assert_ne!(ids(&first), ids(&draw(&pool, dir.path(), &[8; 32], &HashSet::new(), 5, 3, 4).unwrap()));
        let used: HashSet<Id> = ids(&first).into_iter().collect();
        let rest = draw(&pool, dir.path(), &SEED, &used, 5, 1, 8).unwrap();
        assert!(ids(&rest).iter().all(|id| !used.contains(id)));
        assert_eq!(draw(&pool, dir.path(), &SEED, &used, 5, 1, 9).unwrap_err().code, "exam_spent");
    }

    #[test]
    fn a_generator_goes_on_where_it_stopped_and_never_repeats_an_item() {
        let (home, pool) = (tempfile::tempdir().unwrap(), Pool::Generator("orders".into()));
        std::fs::copy("examples/extract/items.py", home.path().join("items.py")).unwrap();
        let dir = home.path();
        let first = draw(&pool, dir, &SEED, &HashSet::new(), 0, 2, 30).unwrap();
        assert_eq!(first, draw(&pool, dir, &SEED, &HashSet::new(), 0, 2, 30).unwrap());
        let used: HashSet<Id> = ids(&first).into_iter().collect();
        assert_eq!((used.len(), first.next), (60, 60));
        let again = draw(&pool, dir, &SEED, &used, 0, 2, 30).unwrap();
        assert_eq!(again.rounds, draw(&pool, dir, &SEED, &used, first.next, 2, 30).unwrap().rounds);
        assert_eq!(first.rounds[0][0].reference["quantity"].as_u64().map(|n| n > 0), Some(true));
    }

    #[test]
    fn a_generator_is_asked_for_the_numbers_its_seed_and_counter_give() {
        let echo = script("print(json.dumps({'ok': [{'input': f\"{asked['seed']} {n}\", 'reference': 0} for n in asked['numbers']]}))");
        let drawn = draw(&Pool::Generator("echo".into()), echo.path(), &SEED, &HashSet::new(), 3, 1, 1).unwrap();
        let mac = hmac(&SEED, b"item:3");
        let number = u64::from_str_radix(&mac[..16], 16).unwrap() % (1 << 63);
        assert_eq!(drawn.rounds[0][0].input, format!("{} {number}", hex(&SEED)));
    }

    #[test]
    fn a_generator_that_repeats_itself_is_spent_and_one_that_miscounts_has_failed() {
        let pool = Pool::Generator("few".into());
        let few =
            script("print(json.dumps({'ok': [{'input': str(n % 3), 'reference': 0} for n in asked['numbers']]}))");
        assert_eq!(draw(&pool, few.path(), &SEED, &HashSet::new(), 0, 1, 3).unwrap().rounds[0].len(), 3);
        assert_eq!(draw(&pool, few.path(), &SEED, &HashSet::new(), 0, 1, 4).unwrap_err().code, "exam_spent");
        let odd = script("print(json.dumps({'ok': [{'input': n, 'reference': 0} for n in asked['numbers']]}))");
        assert_eq!(draw(&pool, odd.path(), &SEED, &HashSet::new(), 0, 1, 3).unwrap_err().code, "adapter_failed");
        let short = script("print(json.dumps({'ok': []}))");
        assert_eq!(draw(&pool, short.path(), &SEED, &HashSet::new(), 0, 1, 1).unwrap_err().code, "adapter_failed");
    }

    #[test]
    fn exact_is_the_reference_text_and_nothing_around_it_but_white_space() {
        let marks = |reference, texts: &[&str]| marked(&Scorer::Exact, None, reference, texts);
        assert_eq!(
            marks(json!("Paris "), &["Paris", "\n Paris\n", "paris", "It is Paris", ""]),
            [true, true, false, false, false]
        );
        assert_eq!(marks(json!(42), &["42", "43"]), [true, false]);
    }

    #[test]
    fn json_is_one_value_that_equals_the_reference_however_it_is_written() {
        let marks = |reference, texts: &[&str]| marked(&Scorer::Json, None, reference, texts);
        let order = json!({ "item": "lamps", "count": 3, "tags": [{ "a": 1.5 }] });
        let right = r#"{"tags": [{"a": 1.50}], "count": 3.0, "item": "lamps"}"#;
        let accepted = [
            right.to_string(),
            format!("```json\n{right}\n```"),
            format!("Here are the 2 \"fields\" [1] you {{asked}} for: {right}. Thanks!"),
            format!("{right}\nor, once more:\n{right}"),
        ];
        assert_eq!(marks(order.clone(), &accepted.each_ref().map(String::as_str)), [true; 4]);
        let refused = [
            right.replace("3.0", "3.1"),
            right.replace("3.0", "\"3\""),
            right.replace("[{", "[0, {"),
            right.replace("lamps\"", "lamps\", \"more\": null"),
            format!("{right} or {{\"item\": \"bolts\"}}"),
            format!("[{right}]"),
            right[..right.len() - 1].to_string(),
            "no idea".into(),
            String::new(),
        ];
        assert_eq!(marks(order, &refused.each_ref().map(String::as_str)), [false; 9]);
        assert_eq!(
            marks(json!(3), &["3", "3.0", "The answer is 3.", "```\n3\n```", "3 or 4", "{\"a\": 3}"]),
            [true, true, true, true, false, false]
        );
        assert_eq!(
            marks(json!(9007199254740993u64), &["9007199254740993", "9007199254740992", "9007199254740992.0"]),
            [true, false, false]
        );
        assert_eq!(marks(json!(9007199254740992u64), &["9007199254740992.1", "9007199254740992"]), [false, true]);
        assert_eq!(marks(json!(9007199254740994u64), &["9007199254740993.0"]), [false], "it is read as ...994");
        assert_eq!(marks(json!(9007199254740991u64), &["9007199254740991.0", "9007199254740990.0"]), [true, false]);
        assert_eq!(marks(json!(1.5), &["1.50", "15e-1", "1"]), [true, true, false]);
        let began = std::time::Instant::now();
        assert_eq!(marks(json!(3), &[&(" ".repeat(1 << 20) + "3")]), [true]);
        assert!(began.elapsed() < Duration::from_secs(2), "white space takes no time");
        assert_eq!(marks(json!([1, 2]), &["[1, 2]", "[2, 1]", "{\"a\": [1, 2]}"]), [true, false, false]);
    }

    #[test]
    fn json_is_read_as_the_vectors_say() {
        let vectors: Vec<(String, Value, bool)> =
            serde_json::from_str(include_str!("../tests/vectors/json.json")).unwrap();
        for (answer, reference, right) in vectors {
            assert_eq!(marked(&Scorer::Json, None, reference, &[&answer]), [right], "{answer}");
        }
    }

    #[test]
    fn a_program_marks_all_answers_in_one_call() {
        let scorer = Scorer::Program("longer".into());
        let dir = script("a = asked['answers']\nprint(json.dumps({'ok': [len(a) == 3 and x['answer'] > x['reference'] for x in a]}))");
        assert_eq!(marked(&scorer, Some(dir.path()), json!("b"), &["c", "a", "d"]), [true, false, true]);
        let short = script("print(json.dumps({'ok': [True]}))");
        let items = vec![Item { input: "q".into(), reference: json!(""), deadline_ms: 1, at_ms: None }; 2];
        let mut answers = [answer(""), answer("")];
        assert_eq!(mark(&scorer, Some(short.path()), &items, &mut answers).unwrap_err().code, "adapter_failed");
        assert_eq!(mark(&scorer, None, &items, &mut answers).unwrap_err().code, "artifact_unknown");
    }

    #[test]
    fn an_answer_that_is_not_whole_is_never_correct() {
        let item = Item { input: "q".into(), reference: json!("yes"), deadline_ms: 1, at_ms: None };
        let mut cut = [answer("yes")];
        cut[0].row.intact = false;
        mark(&Scorer::Exact, None, &[item], &mut cut).unwrap();
        assert!(!cut[0].row.correct);
    }
}
