//! Append-only history. One line of the file is one transaction, and state is what its events add up to.

use crate::error::{io_error, Result, StackError};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// What a history adds up to.
pub trait State: Default {
    type Event: Serialize + DeserializeOwned;

    /// Take in one event of a transaction written by `by` at `at` (Unix time in milliseconds).
    /// `None` when the event does not fit what came before it.
    fn apply(&mut self, event: Self::Event, by: &str, at: u64) -> Option<()>;
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Transaction<E> {
    seq: u64,
    at: u64,
    by: String,
    events: Vec<E>,
}

/// The history in one file. Any number of processes may use it at once.
pub struct Ledger<S> {
    path: PathBuf,
    state: PhantomData<S>,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl<S: State> Ledger<S> {
    pub fn new(path: PathBuf) -> Self {
        Self { path, state: PhantomData }
    }

    /// The state now. Waits for a writer, so that nothing is seen that is not on disk yet.
    pub fn read(&self) -> Result<S> {
        match File::open(&self.path) {
            Ok(mut file) => {
                file.lock_shared().map_err(|e| io_error(self.path.display(), e))?;
                Ok(self.replay(&mut file)?.0)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(S::default()),
            Err(e) => Err(io_error(self.path.display(), e)),
        }
    }

    /// Another value whenever the history may have changed, much cheaper than reading it.
    pub fn stamp(&self) -> Option<(u64, SystemTime)> {
        let file = fs::metadata(&self.path).ok()?;
        Some((file.len(), file.modified().ok()?))
    }

    /// Append what `decide` makes of the current state, as one transaction that is on disk when this
    /// returns. No other writer comes in between, and an error of `decide` writes nothing.
    pub fn update<T>(&self, by: &str, decide: impl FnOnce(&S) -> Result<(Vec<S::Event>, T)>) -> Result<T> {
        let io = |e| io_error(self.path.display(), e);
        let mut file = OpenOptions::new().read(true).append(true).create(true).open(&self.path).map_err(io)?;
        file.lock().map_err(io)?;
        let (state, seq, whole) = self.replay(&mut file)?;
        let (events, answer) = decide(&state)?;
        if events.is_empty() {
            return Ok(answer);
        }
        let transaction = Transaction { seq: seq + 1, at: now_ms(), by: by.into(), events };
        let mut line = serde_json::to_vec(&transaction).expect("events serialize");
        line.push(b'\n');
        let write = || {
            file.set_len(whole)?;
            file.write_all(&line)?;
            file.sync_all()?;
            File::open(self.path.parent().unwrap_or(Path::new("/")))?.sync_all()
        };
        let mut write = write;
        write().map_err(|e| {
            _ = file.set_len(whole);
            io(e)
        })?;
        Ok(answer)
    }

    /// The state, the last sequence number and how many bytes hold whole transactions. A last line
    /// without its end was being written when its writer died, and never happened.
    fn replay(&self, file: &mut File) -> Result<(S, u64, u64)> {
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.read_to_end(&mut bytes))
            .map_err(|e| io_error(self.path.display(), e))?;
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |end| end + 1);
        let (mut state, mut seq) = (S::default(), 0);
        for line in bytes[..whole].split_inclusive(|b| *b == b'\n') {
            let broken = |why: String| {
                StackError::new("ledger_broken", format!("{} line {}: {why}", self.path.display(), seq + 1))
                    .hint("a newer version of stack may have written it, or something else changed the file")
            };
            let t: Transaction<S::Event> = serde_json::from_slice(line).map_err(|e| broken(e.to_string()))?;
            if t.seq != seq + 1 {
                return Err(broken(format!("holds number {}", t.seq)));
            }
            for event in t.events {
                state
                    .apply(event, &t.by, t.at)
                    .ok_or_else(|| broken("does not follow from the lines before".into()))?;
            }
            seq = t.seq;
        }
        Ok((state, seq, whole as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, PartialEq)]
    struct Sum(u64);

    impl State for Sum {
        type Event = u64;

        fn apply(&mut self, event: u64, _by: &str, _at: u64) -> Option<()> {
            self.0 = self.0.checked_add(event).filter(|sum| *sum < 1_000_000)?;
            Some(())
        }
    }

    fn add(ledger: &Ledger<Sum>, events: &[u64]) -> Result<u64> {
        ledger.update("test", |sum| Ok((events.to_vec(), sum.0)))
    }

    #[test]
    fn a_writer_that_dies_at_any_byte_leaves_what_was_whole_and_a_ledger_that_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::<Sum>::new(dir.path().join("l"));
        let mut sums = vec![(0, 0)];
        for events in [&[1][..], &[10, 20], &[300]] {
            let before = add(&ledger, events).unwrap();
            let size = fs::metadata(&ledger.path).unwrap().len() as usize;
            sums.push((size, before + events.iter().sum::<u64>()));
        }
        let bytes = fs::read(&ledger.path).unwrap();
        for cut in 0..=bytes.len() {
            fs::write(&ledger.path, &bytes[..cut]).unwrap();
            let whole = sums.iter().rfind(|(size, _)| *size <= cut).unwrap().1;
            assert_eq!(ledger.read().unwrap(), Sum(whole), "cut at {cut}");
            assert_eq!(add(&ledger, &[5]).unwrap(), whole);
            assert_eq!(ledger.read().unwrap(), Sum(whole + 5), "cut at {cut}, then written to");
        }
    }

    #[test]
    fn writers_at_once_lose_nothing_and_never_decide_on_an_old_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let ledger = Ledger::<Sum>::new(path.clone());
                    (0..25).for_each(|_| ledger.update("test", |sum| Ok((vec![sum.0 % 7 + 1], ()))).unwrap());
                });
            }
        });
        let alone = (0..100).fold(0, |sum, _| sum + sum % 7 + 1);
        assert_eq!(Ledger::<Sum>::new(path).read().unwrap(), Sum(alone));
    }

    #[test]
    fn a_changed_or_missing_line_is_an_error_and_a_refusal_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::<Sum>::new(dir.path().join("l"));
        (1..4).for_each(|n| _ = add(&ledger, &[n]).unwrap());
        let text = fs::read_to_string(&ledger.path).unwrap();
        let refused: Result<()> = ledger.update("test", |_| Err(StackError::new("no", "no")));
        assert_eq!((refused.unwrap_err().code, fs::read_to_string(&ledger.path).unwrap()), ("no", text.clone()));
        let lines: Vec<&str> = text.lines().collect();
        for broken in
            [format!("{}\n{}\n", lines[0], lines[2]), text.replace("[2]", "[2000000]"), text.replace("[2]", "2")]
        {
            fs::write(&ledger.path, &broken).unwrap();
            assert_eq!(ledger.read().unwrap_err().code, "ledger_broken");
            assert_eq!(add(&ledger, &[1]).unwrap_err().code, "ledger_broken");
            assert_eq!(fs::read_to_string(&ledger.path).unwrap(), broken);
        }
    }
}
