//! Append-only history. One line of the file is one transaction, and state is what its events add up to.

use crate::error::{io_error, Result, StackError};
use serde::de::{DeserializeOwned, IgnoredAny};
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
        let (mut state, seq, bytes) = self.replay(&mut file)?;
        let (events, answer) = decide(&state)?;
        if events.is_empty() {
            return Ok(answer);
        }
        let transaction = Transaction { seq: seq + 1, at: now_ms(), by: by.into(), events };
        let mut line = if bytes.last().is_none_or(|b| *b == b'\n') { vec![] } else { vec![b'\n'] };
        serde_json::to_writer(&mut line, &transaction).expect("events serialize");
        Self::follow(&mut state, seq, &line).map_err(|why| {
            StackError::new("unreadable", format!("{} could not be read with this in it: {why}", self.path.display()))
        })?;
        let whole = bytes.len() as u64;
        let write = || {
            file.set_len(whole)?;
            file.write_all(&line)?;
            self.sync(&file)?;
            file.write_all(b"\n")
        };
        let mut write = write;
        write().map_err(|e| {
            _ = file.set_len(whole);
            io(e)
        })?;
        Ok(answer)
    }

    fn sync(&self, file: &File) -> std::io::Result<()> {
        file.sync_all()?;
        File::open(self.path.parent().unwrap_or(Path::new("/")))?.sync_all()
    }

    /// The state, the last sequence number and the bytes of all whole transactions. The end of a line is written once the
    /// rest is on disk. So a last line without its end was being written when its writer died. If a part of it is missing it
    /// never happened. If not, it is brought to the disk here, before anyone answers from it.
    fn replay(&self, file: &mut File) -> Result<(S, u64, Vec<u8>)> {
        let io = |e| io_error(self.path.display(), e);
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(0)).and_then(|_| file.read_to_end(&mut bytes)).map_err(io)?;
        let ended = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |end| end + 1);
        if serde_json::from_slice::<IgnoredAny>(&bytes[ended..]).is_ok() {
            self.sync(file).map_err(io)?;
        } else {
            bytes.truncate(ended);
        }
        let (mut state, mut seq) = (S::default(), 0);
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            Self::follow(&mut state, seq, line).map_err(|why| {
                StackError::new("ledger_broken", format!("{} line {}: {why}", self.path.display(), seq + 1))
                    .hint("a newer version of stack may have written it, or something else changed the file")
            })?;
            seq += 1;
        }
        Ok((state, seq, bytes))
    }

    /// Take in the transaction that `line` holds, which comes after number `seq`.
    fn follow(state: &mut S, seq: u64, line: &[u8]) -> std::result::Result<(), String> {
        let t: Transaction<S::Event> = serde_json::from_slice(line).map_err(|e| e.to_string())?;
        if t.seq != seq + 1 {
            return Err(format!("holds number {}", t.seq));
        }
        for event in t.events {
            state.apply(event, &t.by, t.at).ok_or("does not follow from the lines before")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
            let whole = fs::metadata(&ledger.path).unwrap().len() as usize - 1;
            sums.push((whole, before + events.iter().sum::<u64>()));
        }
        let bytes = fs::read(&ledger.path).unwrap();
        for cut in 0..=bytes.len() {
            fs::write(&ledger.path, &bytes[..cut]).unwrap();
            let sum = sums.iter().rfind(|(whole, _)| *whole <= cut).unwrap().1;
            assert_eq!(ledger.read().unwrap(), Sum(sum), "cut at {cut}");
            assert_eq!(add(&ledger, &[5]).unwrap(), sum);
            assert_eq!(ledger.read().unwrap(), Sum(sum + 5), "cut at {cut}, then written to");
        }
    }

    #[test]
    fn a_line_whose_writer_died_before_its_end_is_on_disk_before_anyone_answers_from_it() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::<Sum>::new(dir.path().join("l"));
        let may_sync = |mode| fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode)).unwrap();
        add(&ledger, &[1]).unwrap();
        let line = fs::read(&ledger.path).unwrap();
        fs::write(&ledger.path, line.strip_suffix(b"\n").unwrap()).unwrap();
        may_sync(0o300);
        let answers = [ledger.read().map(|sum| sum.0), add(&ledger, &[])].map(|answer| answer.map_err(|e| e.code));
        may_sync(0o700);
        assert_eq!(answers, [Err("io"); 2]);
        assert_eq!((ledger.read().unwrap(), add(&ledger, &[2]).unwrap()), (Sum(1), 1));
        may_sync(0o300);
        let answer = ledger.read();
        may_sync(0o700);
        assert_eq!(answer.unwrap(), Sum(3), "a line with its end is known to be on disk");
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
        assert_eq!(add(&ledger, &[1, 1_000_000]).unwrap_err().code, "unreadable", "it does not follow");
        assert_eq!(fs::read_to_string(&ledger.path).unwrap(), text);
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
