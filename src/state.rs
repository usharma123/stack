//! Machine-wide state: port reservations and the session index. Lives outside any project.

use crate::error::{io_error, Result, StackError};
use crate::hash::sha256_hex;
use fs2::FileExt;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Resolve a relative setting once, before the supervisor changes directory to
/// `/` and a preset changes directory again to open its own data.
pub fn default_state_dir() -> PathBuf {
    let dir = if let Some(dir) = std::env::var_os("STACK_STATE_DIR") {
        PathBuf::from(dir)
    } else if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(dir).join("stack")
    } else {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        home.join(".local/state/stack")
    };
    std::path::absolute(&dir).unwrap_or(dir)
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unix seconds as an RFC 3339 UTC timestamp, such as `2026-11-10T14:03:00Z`.
pub fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Short stable key for a project directory.
pub fn project_key(root: &Path) -> String {
    sha256_hex(root.to_string_lossy().as_bytes())[..16].to_string()
}

/// Cross-process lock held for the lifetime of the guard. Exclusive by default.
pub struct FileLock {
    _file: File,
    /// The project's gate, held with the project lock (see [`project_lock`]).
    _gate: Option<Box<FileLock>>,
}

/// The waits between attempts at a lock another command holds, for a caller that cannot block
/// on it (it has a deadline, or may be cancelled). Most holders are done within milliseconds
/// (a command planning, or recording that it finished), so the first waits are short and
/// double up to [`Backoff::LONGEST`], which is how often a long holder (`up`, `down`) is asked.
struct Backoff(std::time::Duration);

impl Backoff {
    const LONGEST: std::time::Duration = std::time::Duration::from_millis(50);

    fn new() -> Self {
        Self(std::time::Duration::from_millis(1))
    }

    /// Sleep for the next wait, no longer than `limit`.
    fn wait(&mut self, limit: std::time::Duration) {
        std::thread::sleep(self.0.min(limit));
        self.0 = (self.0 * 2).min(Self::LONGEST);
    }
}

pub(crate) enum LockMode {
    Shared,
    Exclusive,
}

impl LockMode {
    /// Lock the caller's open file so a store lock keeps its validated descriptor.
    /// Only calls with a deadline or a cancellation handle need to poll.
    pub(crate) fn acquire(self, file: &File, path: &Path) -> Result<()> {
        if !crate::process::interruptible() {
            return match self {
                Self::Shared => FileExt::lock_shared(file),
                Self::Exclusive => file.lock_exclusive(),
            }.map_err(|e| io_error(path.display(), e));
        }
        let mut backoff = Backoff::new();
        let since = std::time::Instant::now();
        loop {
            let attempt = match self {
                Self::Shared => FileExt::try_lock_shared(file),
                Self::Exclusive => file.try_lock_exclusive(),
            };
            match attempt {
                Ok(()) => return Ok(()),
                Err(e) if e.raw_os_error() != fs2::lock_contended_error().raw_os_error() => {
                    return Err(io_error(path.display(), e))
                }
                // A burst of checkouts serializes several short registry edits.
                // Avoid exponential waits while those edits are handing off.
                Err(_) if since.elapsed() < std::time::Duration::from_millis(20) => {
                    std::thread::sleep(crate::process::bounded(std::time::Duration::from_micros(350)));
                }
                Err(_) => backoff.wait(crate::process::bounded(Backoff::LONGEST)),
            }
            if crate::process::expired() {
                return Err(StackError::new("lock_busy", format!("{} is still locked by another stack command", path.display()))
                    .hint("retry when the other Stack command finishes"));
            }
        }
    }
}

fn project_busy(e: StackError) -> StackError {
    if e.code == "lock_busy" {
        e.hint("another `stack up`, `restart` or `down` may be running for this project; retry when it finishes")
    } else {
        e
    }
}

impl FileLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        Self::with_mode(path, LockMode::Exclusive)
    }

    pub(crate) fn with_mode(path: &Path, mode: LockMode) -> Result<Self> {
        // Keep the inode: unlinking a lock file lets other processes lock a different inode.
        let file = open_lock(path)?;
        mode.acquire(&file, path).map_err(project_busy)?;
        Ok(Self { _file: file, _gate: None })
    }

    /// Take the lock only if nobody holds it: `None` while another process does.
    pub fn try_acquire(path: &Path) -> Result<Option<Self>> {
        let file = open_lock(path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { _file: file, _gate: None })),
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(None),
            Err(e) => Err(io_error(path.display(), e)),
        }
    }

    /// Probe a writer without creating a lock file or contending with other
    /// readers. The caller serializes the beginning of a write separately.
    pub(crate) fn writer_active(path: &Path) -> Result<bool> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(io_error(path.display(), e)),
        };
        match FileExt::try_lock_shared(&file) {
            Ok(()) => Ok(false),
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => Ok(true),
            Err(e) => Err(io_error(path.display(), e)),
        }
    }
}

fn open_lock(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| io_error(parent.display(), e))?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| io_error(path.display(), e))
}

/// Cross-process lock, shared or exclusive, held for the lifetime of the guard. Like
/// [`FileLock`], its file is never removed and the kernel releases it with its holder. A file
/// removed or replaced at its path while it was being locked (its directory recreated, say)
/// locks nothing a later command opens, so it is opened again and locked anew.
pub struct SharedLock {
    file: File,
    path: PathBuf,
}

impl SharedLock {
    /// Share the lock, waiting for an exclusive holder as long as the caller's deadline allows.
    pub fn shared(path: &Path) -> Result<Self> {
        loop {
            let file = open_lock(path)?;
            LockMode::Shared.acquire(&file, path)?;
            if still_at(&file, path) {
                return Ok(Self { file, path: path.to_path_buf() });
            }
        }
    }

    /// Take the lock alone within `wait`; `None` while anyone else holds it.
    pub fn exclusive_within(path: &Path, wait: std::time::Duration) -> Result<Option<Self>> {
        let mut file = open_lock(path)?;
        let until = std::time::Instant::now() + crate::process::bounded(wait);
        let mut backoff = Backoff::new();
        loop {
            match file.try_lock_exclusive() {
                Ok(()) if still_at(&file, path) => return Ok(Some(Self { file, path: path.to_path_buf() })),
                Ok(()) => file = open_lock(path)?,
                Err(e) if e.raw_os_error() != fs2::lock_contended_error().raw_os_error() => {
                    return Err(io_error(path.display(), e))
                }
                Err(_) if std::time::Instant::now() >= until => return Ok(None),
                Err(_) => backoff.wait(Backoff::LONGEST),
            }
        }
    }

    /// Whether the locked file is still the one at its path: false once it was removed or
    /// replaced, after which a command opening the path locks another file.
    pub fn intact(&self) -> bool {
        still_at(&self.file, &self.path)
    }
}

/// Whether `file` is the file now at `path`.
fn still_at(file: &File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (file.metadata(), fs::metadata(path)) {
            (Ok(open), Ok(now)) => open.dev() == now.dev() && open.ino() == now.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        true
    }
}

/// Serialize compile and lifecycle changes for this project, outside its mutable directory.
///
/// Planning a command shares the lock instead ([`project_lock_shared`]), so commands in one
/// checkout plan side by side while nothing that holds it alone runs. A holder that changes
/// the project takes the project's gate first, which new sharers pass through: a steady stream
/// of them cannot keep it waiting, since those already planning finish and the rest wait.
pub fn project_lock(state: &Path, root: &Path) -> Result<FileLock> {
    let gate = FileLock::acquire(&project_file(state, root, "gate"))?;
    let mut lock = FileLock::acquire(&project_lock_path(state, root))?;
    lock._gate = Some(Box::new(gate));
    Ok(lock)
}

/// The project lock shared with other holders that only plan a command, or record that one
/// finished: nothing that holds [`project_lock`] runs meanwhile. Whatever a sharer writes, it
/// writes holding [`project_write_lock`]. A planner passes through the gate first (and waits
/// there behind a command waiting to change the project); a finishing command does not, so it
/// is never held up by one that is only waiting.
pub fn project_lock_shared(state: &Path, root: &Path, through_gate: bool) -> Result<SharedLock> {
    if through_gate {
        drop(SharedLock::shared(&project_file(state, root, "gate")).map_err(project_busy)?);
    }
    SharedLock::shared(&project_lock_path(state, root)).map_err(project_busy)
}

/// Held briefly by a sharer of the project lock around each of its writes (the compiled
/// configuration, the session record), so two never write at once. A holder of
/// [`project_lock`] needs no other.
pub fn project_write_lock(state: &Path, root: &Path) -> Result<FileLock> {
    FileLock::acquire(&project_file(state, root, "write"))
}

fn project_file(state: &Path, root: &Path, suffix: &str) -> PathBuf {
    state.join("projects").join(format!("{}.{suffix}.lock", project_key(root)))
}

/// [`project_lock`] without waiting: `None` while another command holds it.
pub fn project_try_lock(state: &Path, root: &Path) -> Result<Option<FileLock>> {
    FileLock::try_acquire(&project_lock_path(state, root))
}

fn project_lock_path(state: &Path, root: &Path) -> PathBuf {
    state.join("projects").join(format!("{}.lock", project_key(root)))
}

pub fn read_json<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    read_snapshot(path).map(|(value, _)| value)
}

fn read_snapshot<T: DeserializeOwned + Default>(path: &Path) -> Result<(T, Option<File>)> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((T::default(), None)),
        Err(e) => return Err(io_error(path.display(), e)),
    };
    let text = std::io::read_to_string(&file).map_err(|e| io_error(path.display(), e))?;
    let value = serde_json::from_str(&text).map_err(|e| {
        StackError::new("state_invalid", format!("{}: {e}", path.display()))
            .hint("delete the file to reset it")
    })?;
    Ok((value, Some(file)))
}

/// Plan against a private copy. Writers always replan under the exclusive lock
/// and replace the file atomically. On Unix the open file pins its inode, so an
/// unchanged plan can detect replacement without holding up a writer.
pub(crate) fn update_registry<T, R>(
    file: &Path,
    lock: &Path,
    plan: impl Fn(&mut T) -> Result<(R, bool)>,
) -> Result<R>
where
    T: DeserializeOwned + Default + Serialize,
{
    // One retry lets a batch of readers follow a write without queuing them
    // all for the exclusive lock. Under repeated changes, take the lock.
    for _ in 0..2 {
        #[cfg(not(unix))]
        let _reader = SharedLock::shared(lock)?;
        let (mut current, snapshot) = read_snapshot(file)?;
        let planned = plan(&mut current);
        if matches!(planned, Ok((_, true))) {
            break;
        }
        let fresh = match snapshot {
            Some(ref opened) => still_at(opened, file),
            None => matches!(file.try_exists(), Ok(false)),
        };
        if fresh {
            return planned.map(|(result, _)| result);
        }
    }
    let _writer = FileLock::acquire(lock)?;
    let mut current = read_json(file)?;
    let (result, changed) = plan(&mut current)?;
    if changed {
        write_json(file, &current)?;
    }
    Ok(result)
}

/// Atomic write: temp file then rename.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_json_with(path, value, true)
}

/// [`write_json`] without waiting for the disk: for records that describe running processes
/// only (an execution in progress), which a crash of the machine ends anyway.
pub fn write_json_unsynced<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_json_with(path, value, false)
}

fn write_json_with<T: Serialize>(path: &Path, value: &T, sync: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| io_error(parent.display(), e))?;
    }
    let text = serde_json::to_string_pretty(value).expect("state serializes");
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp =
        tempfile::NamedTempFile::new_in(parent).map_err(|e| io_error(path.display(), e))?;
    tmp.write_all(text.as_bytes())
        .map_err(|e| io_error(path.display(), e))?;
    if sync {
        sync_file(tmp.as_file()).map_err(|e| io_error(path.display(), e))?;
    }
    tmp.persist(path)
        .map_err(|e| io_error(path.display(), e.error))?;
    Ok(())
}

/// Flush `file` to the disk, as a state write waits for it before replacing a record: `fsync`.
/// On macOS that hands the data to the drive without also flushing the drive's own cache
/// (`F_FULLFSYNC`, which `File::sync_all` asks for): a flush of the whole device, which many
/// checkouts starting at once queue behind one another for, and which buys durability across
/// power loss, which Stack does not claim (Postgres, too, uses `fsync` there by default).
fn sync_file(file: &File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: a valid open descriptor.
        if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_all()
    }
}

#[cfg(target_os = "linux")]
pub fn pid_alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        // Zombies still have a /proc entry; treat them as gone.
        Ok(stat) => !stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => false,
    }
}

/// Same answer as `kill -0 <pid>`: the process exists and may be signalled by us.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn pid_alive(pid: u32) -> bool {
    // 0 and values that wrap negative would address process groups, not one process.
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 performs only the existence and permission checks; nothing is delivered.
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

#[cfg(not(unix))]
pub fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Set in the process [`passes_alone`] starts.
    const ALONE: &str = "STACK_STATE_TEST_ALONE";

    /// Run ignored test `name` of this module in a process of its own, expecting it to pass.
    /// A process spawned while a lock's file is open shares that open file, and so the lock,
    /// until it execs; there, no other test's spawn can hold a lock a test just let go of.
    fn passes_alone(name: &str) {
        let name = format!("{}::{name}", module_path!().split_once("::").unwrap().1);
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([name.as_str(), "--exact", "--ignored", "--test-threads=1"]).env(ALONE, "1");
        let run = crate::process::capture(&mut command, std::time::Duration::from_secs(60), 1 << 20).unwrap();
        let shown = format!("stdout:\n{}\nstderr:\n{}", run.stdout, run.stderr);
        assert!(!run.timed_out, "{name} did not finish within 60s\n{shown}");
        assert!(run.exit_code == Some(0) && run.stdout.contains("1 passed"), "{shown}");
    }

    #[test]
    fn a_slow_registry_reader_allows_a_writer_and_retries_the_replaced_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("registry.json");
        let lock = dir.path().join("registry.lock");
        let write = || {
            let _deadline = crate::process::deadline_scope(Some(std::time::Instant::now()));
            update_registry(&file, &lock, |value: &mut u32| {
                *value += 1;
                Ok(((), true))
            }).unwrap();
        };

        // First create the missing file, then replace it. Both an error and
        // a successful assignment can become stale while the reader plans.
        for initial in [0, 1] {
            let read = update_registry(&file, &lock, |value: &mut u32| {
                if *value == initial {
                    std::thread::scope(|scope| scope.spawn(write).join().unwrap());
                    if initial == 0 {
                        return Err(StackError::new("conflict", "stale error"));
                    }
                }
                Ok((*value, false))
            });
            assert_eq!(read.unwrap(), initial + 1);
        }
    }

    #[test]
    fn registry_writers_replan_after_reading_the_same_snapshot() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("registry.json");
        let lock = dir.path().join("registry.lock");
        write_json(&file, &Vec::<u8>::new()).unwrap();
        std::thread::scope(|scope| {
            let (ready, planned) = mpsc::channel();
            let mut writers = Vec::new();
            for id in [1, 2] {
                let (resume, wait) = mpsc::channel();
                writers.push(resume);
                let (file, lock, ready) = (&file, &lock, ready.clone());
                scope.spawn(move || {
                    let first = std::cell::Cell::new(true);
                    update_registry(file, lock, |values: &mut Vec<u8>| {
                        if first.replace(false) {
                            assert!(values.is_empty());
                            ready.send(id).unwrap();
                            wait.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                        values.push(id);
                        Ok(((), true))
                    }).unwrap();
                });
            }
            for _ in &writers {
                planned.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            for writer in writers {
                writer.send(()).unwrap();
            }
        });
        let mut both: Vec<u8> = read_json(&file).unwrap();
        both.sort_unstable();
        assert_eq!(both, [1, 2]);
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_794_405_780), "2026-11-11T14:03:00Z");
        assert_eq!(rfc3339(4_102_444_799), "2099-12-31T23:59:59Z");
    }

    #[test]
    fn a_held_lock_is_not_taken_by_try_acquire() {
        passes_alone("try_acquire_never_takes_a_held_lock");
    }

    #[test]
    #[ignore = "run by a_held_lock_is_not_taken_by_try_acquire"]
    fn try_acquire_never_takes_a_held_lock() {
        if std::env::var_os(ALONE).is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects/x.lock");
        let held = FileLock::acquire(&path).unwrap();
        assert!(FileLock::try_acquire(&path).unwrap().is_none());
        drop(held);
        assert!(FileLock::try_acquire(&path).unwrap().is_some());
    }

    #[test]
    fn a_shared_lock_shuts_out_an_exclusive_holder_and_waits_for_one() {
        passes_alone("shared_lock_shuts_out_an_exclusive_holder");
    }

    #[test]
    #[ignore = "run by a_shared_lock_shuts_out_an_exclusive_holder_and_waits_for_one"]
    fn shared_lock_shuts_out_an_exclusive_holder() {
        if std::env::var_os(ALONE).is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("supervisors/x.lock");
        let first = SharedLock::shared(&path).unwrap();
        let second = SharedLock::shared(&path).unwrap();
        let start = std::time::Instant::now();
        assert!(SharedLock::exclusive_within(&path, std::time::Duration::from_millis(300)).unwrap().is_none());
        assert!(start.elapsed() >= std::time::Duration::from_millis(300));
        drop(first);
        assert!(SharedLock::exclusive_within(&path, std::time::Duration::ZERO).unwrap().is_none(), "one holder still shares it");
        drop(second);
        let alone = SharedLock::exclusive_within(&path, std::time::Duration::ZERO).unwrap().expect("nobody holds it");
        // A sharer waits for the exclusive holder, and gets it once that one is done.
        let (sent, got) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn({
            let path = path.clone();
            move || {
                let lock = SharedLock::shared(&path).unwrap();
                sent.send(()).unwrap();
                lock
            }
        });
        assert!(got.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "shared while held alone");
        drop(alone);
        got.recv_timeout(std::time::Duration::from_secs(5)).expect("shared once released");
        let _shared = waiter.join().unwrap();
        // Under a deadline, a sharer gives up when it passes.
        let _alone = {
            drop(_shared);
            SharedLock::exclusive_within(&path, std::time::Duration::ZERO).unwrap().unwrap()
        };
        let _expired = crate::process::deadline_scope(Some(std::time::Instant::now() + std::time::Duration::from_millis(100)));
        assert_eq!(SharedLock::shared(&path).err().map(|e| e.code), Some("lock_busy"));
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_file_replaced_while_it_is_locked_is_locked_anew_and_its_holder_can_tell() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pf/stack-supervisor.lock");
        let alone = SharedLock::exclusive_within(&path, std::time::Duration::ZERO).unwrap().unwrap();
        assert!(alone.intact());
        // A sharer waits for it; meanwhile the file is replaced (its directory recreated, say).
        let (sent, got) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn({
            let path = path.clone();
            move || {
                let _deadline = crate::process::deadline_scope(Some(std::time::Instant::now() + std::time::Duration::from_secs(10)));
                let lock = SharedLock::shared(&path).unwrap();
                sent.send(()).unwrap();
                lock
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        fs::remove_dir_all(dir.path().join("pf")).unwrap();
        fs::create_dir(dir.path().join("pf")).unwrap();
        File::create(&path).unwrap();
        assert!(!alone.intact(), "its holder sees the file it locked is gone");
        // The waiter is let in only by the holder of the file it opened: the new file is free,
        // yet it keeps waiting for the old one rather than slipping past.
        assert!(got.recv_timeout(std::time::Duration::from_millis(300)).is_err());
        drop(alone);
        got.recv_timeout(std::time::Duration::from_secs(5)).expect("shared once released");
        let shared = waiter.join().unwrap();
        // What it holds is the file now at the path, which shuts out anyone opening it next.
        assert!(shared.intact());
        assert!(SharedLock::exclusive_within(&path, std::time::Duration::ZERO).unwrap().is_none());
    }

    #[test]
    fn a_held_lock_is_waited_for_only_until_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("project.lock");
        let held = FileLock::acquire(&path).unwrap();
        let start = std::time::Instant::now();
        let busy = {
            let _deadline = crate::process::deadline_scope(Some(start + std::time::Duration::from_millis(300)));
            FileLock::acquire(&path).err().expect("the lock is held")
        };
        assert_eq!(busy.code, "lock_busy");
        assert!(busy.message.contains("project.lock"), "{busy}");
        let waited = start.elapsed();
        assert!(waited >= std::time::Duration::from_millis(300) && waited < std::time::Duration::from_secs(3), "{waited:?}");
        drop(held);
        let _deadline = crate::process::deadline_scope(Some(std::time::Instant::now() + std::time::Duration::from_secs(5)));
        FileLock::acquire(&path).unwrap();
    }

    #[test]
    fn pid_alive_sees_this_process() {
        assert!(pid_alive(std::process::id()));
    }

    #[test]
    fn pid_alive_rejects_ids_that_would_address_process_groups() {
        assert!(!pid_alive(0) && !pid_alive(u32::MAX));
    }

    #[test]
    fn pid_alive_is_false_for_a_reaped_child() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!pid_alive(pid));
    }
}

/// An optional path that older Stack releases required: `None` is written as an empty string,
/// which they read as a path that names nothing (and so confirms nothing), and read back as
/// `None`.
pub mod required_path {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::path::PathBuf;

    pub fn serialize<S: Serializer>(path: &Option<PathBuf>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PathBuf>, D::Error> {
        Ok(Option::<PathBuf>::deserialize(d)?.filter(|p| !p.as_os_str().is_empty()))
    }
}
