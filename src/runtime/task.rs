//! The command a declared task runs: `stack run`, MCP `stack_run` and service init tasks all
//! build it here, through `session::plan_task`, under the project lock that plans the task.
//!
//! A task's body runs as `mise run --skip-deps --no-timings <task> -- <args>` ran it with the
//! mise release Stack pins (2026.9.18), as recorded by running that release (the parity table
//! in this module's tests):
//!
//! - A body is trimmed of leading and trailing whitespace.
//! - A body whose first characters are `#!` is a script: written to a file only this user can
//!   read, write or run (see [`Script`]), which runs directly with the arguments as its argv.
//!   Its interpreter decides everything else: no shell flag is added.
//! - Any other body, one line or many, is a shell script run as `sh -o errexit -c <script> sh`,
//!   `sh` being the first executable file of that name on the task's `PATH` (a relative entry
//!   found from the project root, where the task runs). The arguments are not positional
//!   parameters (`$#` is 0, `"$@"` and `$1` are empty, `$0` is `sh`): each is shell-quoted and
//!   appended to the end of the script, after one space, so `printf '[%s]'` given `a 'b c'`
//!   prints `[a][b c]`. In a body of many lines they extend its last line, and are swallowed
//!   when that line is a comment. `errexit` is in effect whatever the number of lines;
//!   `pipefail` and `nounset` are not.
//! - The task runs in the project root, with the planned environment, standard input
//!   inherited, and exits with the status of the shell or script.
//!
//! Two differences are deliberate (the known-difference rows of the parity table):
//!
//! - mise left some arguments unquoted, so a shell that expands braces (bash as `sh`, as on
//!   macOS) turned `{a,b}` into two arguments. Every argument here that is not made only of
//!   characters no shell treats specially is single-quoted, and reaches the task as written.
//! - mise ran a body it judged to be one simple external command (such as
//!   `basename /tmp/example`; one with a pipe it gave to `sh`) directly, without a shell. Here
//!   every body without `#!` runs in `sh`, so such a task fails with `command_not_found` when
//!   the task's `PATH` has no `sh`, where mise ran it. Stack does not reproduce that
//!   judgement.
//!
//! Nothing mise added to the task's environment (`MISE_TASK_NAME`, `MISE_PROJECT_ROOT` and the
//! like) is set, and mise's own `[task] $ …` lines are not printed.
//!
//! Task bodies are not templates: [`check_body`] refuses template syntax (`{{`, `{%`, and `{#`
//! other than in the shell's `${#name}`) at compile time, so a body written for mise's Tera
//! templates fails with a migration message instead of running with its template text.
//! `{{bundle_dir}}` in a bundle's task is expanded by Stack when the bundle is loaded, before
//! that check.
//!
//! Known leak: a shebang script's directory is reclaimed only when it is complete and its lock
//! free (see [`Script`]). A Stack killed while writing one leaves a hidden `.stack-task-…`
//! directory, and one killed while removing its own can leave a directory whose lock file is
//! already gone; neither is ever removed, since nothing tells it from one being written or
//! removed right now (its age cannot: its writer may be paused). Reclaiming them needs a lock
//! on the scripts directory itself, held by writers from before an entry is created until it
//! is renamed and by removers throughout, and by the sweep while it looks.

use crate::error::{io_error, Result, StackError};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// The shell a body that is not a script runs in, found on the task's `PATH`.
pub const SHELL: &str = "sh";

/// What comes between [`SHELL`] and the script: the flags mise ran a task's shell with.
pub const SHELL_FLAGS: [&str; 3] = ["-o", "errexit", "-c"];

/// Where shebang scripts are written, under the cache.
const PURPOSE: &str = "tasks";

/// The script file's name inside its private directory.
const SCRIPT: &str = "script";

/// The syntax a body may not contain: mise's Tera templates, which Stack does not evaluate.
const TEMPLATE_SYNTAX: [&str; 3] = ["{{", "{%", "{#"];

/// What a task runs: [`SHELL`], found on the task's `PATH` when the plan is made, or the body's
/// own script, by its absolute path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Program {
    Shell,
    Script(PathBuf),
}

impl Program {
    /// The file to run, for a task run in `cwd` with `path` as its `PATH`: the script, or the
    /// first `sh` on `path` this process may execute, as the OS would search for it from `cwd`.
    pub fn resolve(&self, path: Option<&str>, cwd: &Path) -> Result<PathBuf> {
        match self {
            Self::Script(script) => Ok(script.clone()),
            Self::Shell => path.and_then(|p| crate::setup::find_executable(std::ffi::OsStr::new(p), cwd, SHELL)).ok_or_else(|| {
                StackError::new("command_not_found", format!("'{SHELL}' is not on the stack's PATH"))
                    .hint("a task body without a `#!` line runs in `sh`, found on the task's PATH; give the task a `#!` line, or put a shell on the stack's PATH")
            }),
        }
    }
}

/// The command a task runs: `program` with `args`, and `script` holding the body's file while
/// the plan lives.
#[derive(Debug)]
pub struct TaskCommand {
    pub program: Program,
    pub args: Vec<String>,
    pub script: Option<Script>,
}

/// The command for `body` run with `args`. A shebang body is written under `cache` now, into a
/// directory removed when the returned [`Script`] is dropped.
pub fn command(body: &str, args: &[String], cache: &Path) -> Result<TaskCommand> {
    let body = body.trim();
    if body.starts_with("#!") {
        let script = Script::write(cache, body)?;
        return Ok(TaskCommand { program: Program::Script(script.path()), args: args.to_vec(), script: Some(script) });
    }
    let args = SHELL_FLAGS.into_iter().map(String::from).chain([shell_script(body, args), SHELL.to_string()]).collect();
    Ok(TaskCommand { program: Program::Shell, args, script: None })
}

/// The script a shell body runs: the trimmed body, then each argument shell-quoted after one
/// space.
pub fn shell_script(body: &str, args: &[String]) -> String {
    let mut script = body.trim().to_string();
    for arg in args {
        script.push(' ');
        script.push_str(&quote(arg));
    }
    script
}

/// `arg` as one shell word that means exactly `arg`: as written when every character is one
/// no shell gives a meaning, else single-quoted.
pub fn quote(arg: &str) -> Cow<'_, str> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_./,:@+".contains(&b);
    if !arg.is_empty() && arg.bytes().all(plain) {
        return Cow::Borrowed(arg);
    }
    Cow::Owned(format!("'{}'", arg.replace('\'', r"'\''")))
}

/// Refuse template syntax in task `name`'s `body` (defined by `origin`): Stack runs a body as
/// written, and mise's templates are no longer evaluated.
pub fn check_body(name: &str, origin: &str, body: &str) -> Result<()> {
    let Some(syntax) = template_syntax(body) else { return Ok(()) };
    Err(StackError::new(
        "manifest_invalid",
        format!("tasks.{name} ({origin}) contains template syntax `{syntax}`; Stack no longer evaluates templates (`{{{{`, `{{%`, `{{#`) in task bodies"),
    )
    .hint("use shell `$VAR` expansion in task scripts: \"$STACK_PROJECT\" for the checkout root, ${#VAR} for a value's length; a bundle's `{{bundle_dir}}` is still expanded. To pass a literal `{{`, split it across quotes: '{''{'")
    .with_detail(serde_json::json!({ "task": name, "origin": origin, "syntax": syntax })))
}

/// The first template syntax in `body`. A `{#` that opens the shell's length expansion (see
/// [`shell_length`]) is not a Tera comment.
fn template_syntax(body: &str) -> Option<&'static str> {
    TEMPLATE_SYNTAX
        .into_iter()
        .find(|syntax| body.match_indices(syntax).any(|(at, _)| !(*syntax == "{#" && shell_length(body.as_bytes(), at))))
}

/// Whether the `{#` at `at` in `body` opens a shell parameter-length expansion: `${#` whose
/// `$` is neither escaped by a backslash nor the second of `$$`, then a parameter (a name,
/// digits, or one of `@*#?-$!`) with an optional `[subscript]`, and `}`. So `${#name}`,
/// `${#1}`, `${#arr[@]}` and `${#}` are; `${# note #}`, `$${#x}` and a backslash before the
/// `$` are not.
fn shell_length(body: &[u8], at: usize) -> bool {
    let before = &body[..at];
    let dollars = before.iter().rev().take_while(|&&b| b == b'$').count();
    let backslashes = before[..before.len() - dollars].iter().rev().take_while(|&&b| b == b'\\').count();
    // An odd run of backslashes escapes the first `$`; the rest pair off as `$$`, so the last
    // starts an expansion only when an odd number is left.
    let unescaped = dollars - usize::from(dollars > 0 && backslashes % 2 == 1);
    if unescaped % 2 == 0 {
        return false;
    }
    let rest = &body[at + 2..];
    let parameter = match rest.first() {
        Some(b'}') => return true,
        Some(b) if b.is_ascii_alphabetic() || *b == b'_' => rest.iter().take_while(|b| b.is_ascii_alphanumeric() || **b == b'_').count(),
        Some(b) if b.is_ascii_digit() => rest.iter().take_while(|b| b.is_ascii_digit()).count(),
        Some(b) if b"@*#?-$!".contains(b) => 1,
        _ => return false,
    };
    let mut rest = &rest[parameter..];
    if rest.first() == Some(&b'[') {
        match rest.iter().position(|&b| b == b']' || b == b'}') {
            Some(close) if close > 1 && rest[close] == b']' => rest = &rest[close + 1..],
            _ => return false,
        }
    }
    rest.first() == Some(&b'}')
}

/// A shebang body written to `<cache>/tasks/stack-task-<random>/script`, beside the entry's
/// `lock`. The directory and the script are this user's only (0700, the lock 0600), created
/// new, and removed when this is dropped (at command completion, timeout or error, or when
/// planning fails after it is written).
///
/// The entry's lock is held (`flock`, exclusive) from before the entry gets its name until
/// it is removed, so a plan's script is in use exactly while its lock is held, by whichever
/// process holds it, whatever its PID or PID namespace. An entry is written under a name
/// [`sweep`] never takes (`.stack-task-<random>`) and renamed once its lock is held and its
/// script written. Entries whose lock nobody holds (left by a Stack killed before it could
/// remove its own) are removed by the next plan that writes a script.
#[derive(Debug)]
pub struct Script {
    dir: PathBuf,
    /// Held while the plan lives; released, by closing, after `dir` is removed.
    lock: Option<std::fs::File>,
}

/// The name an entry gets once it is complete: this prefix and [`ENTRY_RANDOM`] ASCII letters
/// and digits. Anything else in the scripts directory is not Stack's to remove.
const ENTRY_PREFIX: &str = "stack-task-";

/// Random characters in an entry's name.
const ENTRY_RANDOM: usize = 16;

/// The lock file inside an entry.
const LOCK: &str = "lock";

impl Script {
    fn write(cache: &Path, body: &str) -> Result<Self> {
        let parent = scripts_dir(cache)?;
        sweep(&parent);
        let prefix = format!(".{ENTRY_PREFIX}");
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix).rand_bytes(ENTRY_RANDOM);
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let staging = builder.tempdir_in(&parent).map_err(|e| io_error(parent.display(), e))?;
        let lock = staging.path().join(LOCK);
        let lock = create_new(&lock, 0o600).map_err(|e| io_error(lock.display(), e))?;
        // Nobody else can know this file yet, so this cannot wait.
        fs2::FileExt::try_lock_exclusive(&lock).map_err(|e| io_error(staging.path().display(), e))?;
        let script = staging.path().join(SCRIPT);
        let mut file = create_new(&script, 0o700).map_err(|e| io_error(script.display(), e))?;
        std::io::Write::write_all(&mut file, body.as_bytes()).map_err(|e| io_error(script.display(), e))?;
        drop(file);
        let staged = staging.path().file_name().expect("a temporary directory has a name").to_os_string();
        let name = staged.to_str().and_then(|n| n.strip_prefix('.')).expect("named from an ASCII prefix and random ASCII").to_string();
        let dir = parent.join(name);
        // A failed rename leaves `staging` to remove itself.
        std::fs::rename(staging.path(), &dir).map_err(|e| io_error(dir.display(), e))?;
        let _ = staging.keep();
        Ok(Self { dir, lock: Some(lock) })
    }

    /// The script file.
    pub fn path(&self) -> PathBuf {
        self.dir.join(SCRIPT)
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        // Removed while still locked, so no sweep can take the name meanwhile; one that cannot
        // be removed now is left unlocked, for the next sweep.
        let _ = std::fs::remove_dir_all(&self.dir);
        drop(self.lock.take());
    }
}

/// `<cache>/tasks`, created this user's only if missing, and absolute (the task runs from the
/// project root, not from where Stack started). A symlink there is refused, not followed: it
/// could make the sweep, or a script, land outside Stack's cache.
fn scripts_dir(cache: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(cache).map_err(|e| io_error(cache.display(), e))?;
    let parent = cache.canonicalize().map_err(|e| io_error(cache.display(), e))?.join(PURPOSE);
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(&parent) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(io_error(parent.display(), e)),
        _ => {}
    }
    let meta = std::fs::symlink_metadata(&parent).map_err(|e| io_error(parent.display(), e))?;
    if !meta.file_type().is_dir() {
        return Err(StackError::new("io_error", format!("{} is not a directory; Stack keeps task scripts there and will not follow a link", parent.display()))
            .hint("remove it; Stack recreates the directory on the next task run"));
    }
    Ok(parent)
}

/// Whether `name` is a complete entry's (see [`ENTRY_PREFIX`]).
fn recognised(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|n| n.strip_prefix(ENTRY_PREFIX))
        .is_some_and(|random| random.len() == ENTRY_RANDOM && random.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Remove the entries in `parent` whose lock nobody holds: their plans ended without removing
/// them. Only a directory (not a link) with a recognised name and a lock file of its own is
/// considered; its lock is taken before it is removed, so a live plan's, held by any process,
/// is never touched, and nothing else in `parent` is.
fn sweep(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    for entry in entries.flatten() {
        if !recognised(&entry.file_name()) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(lock) = open_unfollowed(&entry.path().join(LOCK)) else { continue };
        if fs2::FileExt::try_lock_exclusive(&lock).is_ok() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// `path` created new, with `mode` on Unix, never through a link.
fn create_new(path: &Path, mode: u32) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path)
}

/// An existing regular file opened for locking: refused when a link, a directory, a FIFO or
/// anything else is in its place. Opened for writing too, which an exclusive lock needs on
/// some file systems (NFS), and without blocking, so a FIFO cannot hold the open up; what was
/// opened is checked on the descriptor itself.
fn open_unfollowed(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

/// Most attempts at starting a task's script the kernel calls busy ([`retry_busy`]).
const BUSY_ATTEMPTS: u32 = 10;

/// The first wait after a busy start; each later one doubles, up to [`BUSY_WAIT_MOST`].
const BUSY_WAIT_FIRST: std::time::Duration = std::time::Duration::from_millis(1);
const BUSY_WAIT_MOST: std::time::Duration = std::time::Duration::from_millis(50);

/// Start a task's script with `attempt`, given what is left of `timeout`, again while the
/// kernel refuses to run the script because a file descriptor open for writing it exists
/// (`ETXTBSY`, Linux): another thread of this process forked while Stack was writing the
/// script, and the copy keeps that descriptor until it runs its own program or exits, which
/// takes moments. That error comes from the spawn itself, raw, before anything of the task has
/// run, so starting again cannot run it twice. Attempts are bounded in number, and by
/// `timeout` and this thread's deadline: a wait that would pass either is not made, and no
/// attempt follows a wait once either has passed or the call was cancelled meanwhile. That is
/// `None`: nothing ran. Otherwise the last attempt's outcome.
pub fn retry_busy<T>(timeout: Option<std::time::Duration>, attempt: impl FnMut(Option<std::time::Duration>) -> std::io::Result<T>) -> Option<std::io::Result<T>> {
    retry_busy_with(timeout, attempt, std::thread::sleep, crate::process::remaining, crate::process::cancelled)
}

/// [`retry_busy`], given how to wait, what is left of this thread's deadline (cancelling a
/// call ends it too), and whether the call was cancelled.
fn retry_busy_with<T>(
    timeout: Option<std::time::Duration>,
    mut attempt: impl FnMut(Option<std::time::Duration>) -> std::io::Result<T>,
    mut sleep: impl FnMut(std::time::Duration),
    deadline_left: impl Fn() -> Option<std::time::Duration>,
    cancelled: impl Fn() -> bool,
) -> Option<std::io::Result<T>> {
    let started = std::time::Instant::now();
    let left = || timeout.map(|t| t.saturating_sub(started.elapsed()));
    let room = || [left(), deadline_left()].into_iter().flatten().min();
    let mut wait = BUSY_WAIT_FIRST;
    for tried in 1..=BUSY_ATTEMPTS {
        // Right before every attempt after the first: the wait may have outlasted the time
        // left, or the call been cancelled during it.
        if tried > 1 && (cancelled() || room().is_some_and(|room| room.is_zero())) {
            return None;
        }
        match attempt(left()) {
            Err(e) if busy(&e) && tried < BUSY_ATTEMPTS => {
                if room().is_some_and(|room| room <= wait) {
                    return Some(Err(e));
                }
                sleep(wait);
                wait = (wait * 2).min(BUSY_WAIT_MOST);
            }
            outcome => return Some(outcome),
        }
    }
    unreachable!("the last attempt returns its outcome")
}

/// Whether `e` is the spawn's own `ETXTBSY`: raw, as the failed exec reports it. A wrapped
/// error (from waiting on a started command) never is.
fn busy(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    return e.get_ref().is_none() && e.raw_os_error() == Some(libc::ETXTBSY);
    #[cfg(not(unix))]
    return false;
}

#[cfg(all(test, unix))]
mod tests;
