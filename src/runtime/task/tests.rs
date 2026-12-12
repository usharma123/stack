use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

/// One row of the parity table: a task body and its arguments, and what the task printed and
/// exited with under Stack 0.1.x's old task runner, recorded with the release it pinned
/// (macOS arm64, `/bin/sh`, isolated `HOME` and runner directories).
struct Row {
    case: &'static str,
    body: &'static str,
    args: &'static [&'static str],
    stdout: &'static str,
    exit: i32,
}

const ROWS: &[Row] = &[
    // Single-line bodies that never name their arguments: appended, each one word.
    Row { case: "e2e scenario 14", body: "printf '[%s]'", args: &["--timeout", "3", "--json", "-q", "x"], stdout: "[--timeout][3][--json][-q][x]", exit: 0 },
    Row { case: "no arguments", body: "printf '[%s]'", args: &[], stdout: "[]", exit: 0 },
    Row {
        case: "empty, spaces, quotes, `$`, globs and substitutions",
        body: "printf '[%s]'",
        args: &["", "a b", "it's", "say \"hi\"", "$HOME", "*", "`id`", "$(id)", ";echo pwned"],
        stdout: "[][a b][it's][say \"hi\"][$HOME][*][`id`][$(id)][;echo pwned]",
        exit: 0,
    },
    Row {
        case: "tilde, comment, assignment, newline, tab, unicode",
        body: "printf '[%s]'",
        args: &["~", "#x", "a=b", "l1\nl2", "é", "!", "a\tb", "-", "%", ""],
        stdout: "[~][#x][a=b][l1\nl2][é][!][a\tb][-][%][]",
        exit: 0,
    },
    Row {
        case: "characters the old runner left unquoted",
        body: "printf '[%s]'",
        args: &["[a]", "?", "{x}", "a,b", "x:y", "^", "@", "+", "%", "-", ".", "/"],
        stdout: "[[a]][?][{x}][a,b][x:y][^][@][+][%][-][.][/]",
        exit: 0,
    },
    Row { case: "backslash and mixed quotes", body: "printf '[%s]'", args: &["a\"b", "c'd", "\\"], stdout: "[a\"b][c'd][\\]", exit: 0 },
    // Arguments are not positional parameters.
    Row {
        case: "\"$@\" and $1 are empty; arguments follow the last word",
        body: "printf '<%s>' \"$@\"; echo; echo one=$1",
        args: &["a", "b c", "", "$HOME", "*"],
        stdout: "<>\none= a b c  $HOME *\n",
        exit: 0,
    },
    Row { case: "\"$@\" without arguments", body: "printf '<%s>' \"$@\"; echo; echo one=$1", args: &[], stdout: "<>\none=\n", exit: 0 },
    Row { case: "$0 is sh, $# is 0", body: "echo zero=$0 n=$#", args: &["a", "b"], stdout: "zero=sh n=0 a b\n", exit: 0 },
    // Bodies of many lines: one script, arguments extend its last line.
    Row { case: "multi-line", body: "printf 'L1[%s]' first\nprintf 'L2[%s]'\n", args: &[], stdout: "L1[first]L2[]", exit: 0 },
    Row { case: "multi-line with arguments", body: "printf 'L1[%s]' first\nprintf 'L2[%s]'\n", args: &["extra1", "extra 2"], stdout: "L1[first]L2[extra1]L2[extra 2]", exit: 0 },
    Row { case: "multi-line, $# and \"$@\"", body: "echo n=$#\nprintf '<%s>' \"$@\"\n", args: &["a", "b c", ""], stdout: "n=0\n<a><b c><>", exit: 0 },
    Row { case: "multi-line ending in a comment swallows arguments", body: "printf '[%s]'\n# trailing comment\n", args: &["a", "b"], stdout: "[]", exit: 0 },
    Row { case: "single line ending in a comment swallows arguments", body: "printf '[%s]' # comment", args: &["a", "b"], stdout: "[]", exit: 0 },
    Row { case: "a trailing `;` makes the arguments a command", body: "printf '[%s]';", args: &["a"], stdout: "[]", exit: 127 },
    // Whitespace around the body is trimmed.
    Row { case: "leading and trailing spaces", body: "   printf '[%s]'   ", args: &["a", "b"], stdout: "[a][b]", exit: 0 },
    Row { case: "trailing CRLF", body: "printf '[%s]'\r\n", args: &["a", "b"], stdout: "[a][b]", exit: 0 },
    Row { case: "leading blank line", body: "\nprintf '[%s]'\n", args: &["a"], stdout: "[a]", exit: 0 },
    Row { case: "empty body", body: "", args: &["a"], stdout: "", exit: 127 },
    // errexit, in one line or many; no pipefail, no nounset.
    Row { case: "multi-line, first command fails", body: "false\necho after-false\n", args: &[], stdout: "", exit: 1 },
    Row { case: "single line, first command fails", body: "false; echo after-false", args: &[], stdout: "", exit: 1 },
    Row { case: "exit status", body: "exit 3", args: &[], stdout: "", exit: 3 },
    Row { case: "multi-line exit status", body: "echo x\nexit 7\n", args: &[], stdout: "x\n", exit: 7 },
    Row { case: "no pipefail", body: "false | true\necho after-pipe\n", args: &[], stdout: "after-pipe\n", exit: 0 },
    Row { case: "no nounset", body: "echo \"u=[$NOPE_UNSET]\"\necho after-unset\n", args: &[], stdout: "u=[]\nafter-unset\n", exit: 0 },
    // Shebang bodies: a script run with the arguments as its argv, its interpreter's rules.
    Row { case: "shebang argv", body: "#!/bin/sh\necho n=$#\nprintf '<%s>' \"$@\"\necho\n", args: &["a", "b c", ""], stdout: "n=3\n<a><b c><>\n", exit: 0 },
    Row { case: "shebang exit status", body: "#!/bin/sh\nexit 5\n", args: &[], stdout: "", exit: 5 },
    Row { case: "shebang after leading spaces", body: "  #!/bin/sh\necho lead-shebang n=$#\n", args: &["a"], stdout: "lead-shebang n=1\n", exit: 0 },
    Row { case: "shebang after a blank line", body: "\n#!/bin/sh\necho blank-shebang\n", args: &[], stdout: "blank-shebang\n", exit: 0 },
    Row { case: "shebang gets no errexit", body: "#!/bin/sh\nfalse\necho after\n", args: &[], stdout: "after\n", exit: 0 },
];

/// The `PATH` tests run tasks with: the system's own directories, not the developer's `PATH`,
/// so the shell is the system's `sh`, as the parity table was recorded with (`/bin/sh`).
const SYSTEM_PATH: &str = "/bin:/usr/bin";

/// Run `body` with `args` as the task runner builds it, in `cache` with `env` added and
/// [`SYSTEM_PATH`].
fn run(body: &str, args: &[&str], cache: &Path, env: &[(&str, &str)]) -> (String, i32, TaskCommand) {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let task = command(body, &args, cache).unwrap();
    let program = task.program.resolve(Some(SYSTEM_PATH), cache).unwrap();
    let (stdout, exit) = launch(&program, &task.args, SYSTEM_PATH, env, cache);
    (stdout, exit, task)
}

/// Start `program` with `args` in `cwd`, with `env` added and `path` as its `PATH`, as Stack
/// starts a task: a script the kernel calls busy (another test forked while its script was
/// open for writing) is started again by the production policy, with the command built anew.
fn launch(program: &Path, args: &[String], path: &str, env: &[(&str, &str)], cwd: &Path) -> (String, i32) {
    let out = retry_busy(None, |_| Command::new(program).args(args).envs(env.iter().copied()).env("PATH", path).current_dir(cwd).stdin(Stdio::null()).output())
        .expect("no deadline to pass")
        .unwrap();
    (String::from_utf8(out.stdout).unwrap(), out.status.code().expect("exited"))
}

/// A body whose outcome differs from the old runner's, deliberately: what that release did
/// (recorded as for [`ROWS`]) and what Stack does.
struct Difference {
    case: &'static str,
    body: &'static str,
    args: &'static [&'static str],
    /// The task's `PATH` holds only these programs, each a script the test writes, when not
    /// `None` ([`SYSTEM_PATH`] then).
    path_only: Option<&'static [&'static str]>,
    old: (&'static str, i32),
    stack: std::result::Result<(&'static str, i32), &'static str>,
}

const KNOWN_DIFFERENCES: &[Difference] = &[
    // The old runner left `{a,b}` unquoted; bash as `sh` (macOS) expanded it into two words.
    Difference { case: "braces in an argument", body: "printf '[%s]'", args: &["{a,b}"], path_only: None, old: ("[a][b]", 0), stack: Ok(("[{a,b}]", 0)) },
    // The old runner ran a body it judged one simple external command directly, without `sh`, printing
    // `[direct] $ basename /tmp/example x` on stderr; Stack runs every body without `#!` in
    // `sh`, so with no `sh` on the task's PATH it is not found. (A body with a pipe failed
    // under the old runner too.)
    Difference {
        case: "a simple command with no `sh` on PATH",
        body: "basename /tmp/example",
        args: &["x"],
        path_only: Some(&["basename"]),
        old: ("example\n", 0),
        stack: Err("command_not_found"),
    },
];

#[test]
fn task_bodies_run_as_stack_0_1_ran_them() {
    let cache = tempfile::tempdir().unwrap();
    for row in ROWS {
        let (stdout, exit, _) = run(row.body, row.args, cache.path(), &[]);
        assert_eq!((stdout.as_str(), exit), (row.stdout, row.exit), "{}: {:?} {:?}", row.case, row.body, row.args);
    }
    for row in KNOWN_DIFFERENCES {
        let args: Vec<String> = row.args.iter().map(|a| a.to_string()).collect();
        let task = command(row.body, &args, cache.path()).unwrap();
        let path = match row.path_only {
            None => SYSTEM_PATH.to_string(),
            Some(programs) => {
                let only = cache.path().join(format!("path-{}", row.case.len()));
                std::fs::create_dir_all(&only).unwrap();
                // Each prints its arguments' last components, as `basename` would; named by
                // its absolute interpreter, so it runs with nothing else on PATH.
                for program in programs {
                    std::fs::write(only.join(program), "#!/bin/sh\nfor a; do echo \"${a##*/}\"; done\n").unwrap();
                    std::fs::set_permissions(only.join(program), std::fs::Permissions::from_mode(0o755)).unwrap();
                    assert_eq!(crate::setup::find_executable(only.as_os_str(), cache.path(), program), Some(only.join(program)));
                }
                assert_eq!(names(&only).len(), programs.len());
                only.to_str().unwrap().to_string()
            }
        };
        let outcome = task.program.resolve(Some(&path), cache.path()).map_err(|e| e.code).map(|program| launch(&program, &task.args, &path, &[], cache.path()));
        let outcome = outcome.as_ref().map(|(stdout, exit)| (stdout.as_str(), *exit)).map_err(|code| *code);
        assert_eq!(outcome, row.stack, "{} (Stack 0.1.x: {:?})", row.case, row.old);
        assert_ne!(outcome, Ok(row.old), "{}", row.case);
    }
}

#[test]
fn a_shell_body_runs_in_sh_with_errexit_and_the_script_as_one_argument() {
    let args = ["a".to_string(), "b c".to_string()];
    let task = command("  printf '[%s]'\n", &args, Path::new("/nonexistent")).unwrap();
    assert_eq!(task.program, Program::Shell);
    assert_eq!(task.args, ["-o", "errexit", "-c", "printf '[%s]' a 'b c'", "sh"]);
    assert!(task.script.is_none());
    // As the shell reports its own options: errexit set.
    let cache = tempfile::tempdir().unwrap();
    let (stdout, _, _) = run("echo $-", &[], cache.path(), &[]);
    assert!(stdout.contains('e'), "{stdout}");
}

#[test]
fn a_value_in_the_environment_is_not_expanded_again() {
    let cache = tempfile::tempdir().unwrap();
    let (stdout, exit, _) = run("echo FOO=$FOO", &[], cache.path(), &[("FOO", "a $HOME b")]);
    assert_eq!((stdout.as_str(), exit), ("FOO=a $HOME b\n", 0));
}

/// A deliberate difference (see [`KNOWN_DIFFERENCES`]): the old runner left `{a,b}` unquoted, and bash
/// as `sh` expanded it.
#[test]
fn braces_reach_the_task_as_written() {
    assert_eq!(quote("{a,b}"), "'{a,b}'");
    let cache = tempfile::tempdir().unwrap();
    let (stdout, _, _) = run("printf '[%s]'", &["{a,b}"], cache.path(), &[]);
    assert_eq!(stdout, "[{a,b}]");
}

#[test]
fn quoting_keeps_plain_words_and_quotes_the_rest() {
    for plain in ["--timeout", "3", "a,b", "x:y", "user@host", "a/b.c", "+1", "-"] {
        assert_eq!(quote(plain), plain);
    }
    assert_eq!(quote(""), "''");
    assert_eq!(quote("it's"), r"'it'\''s'");
    assert_eq!(quote("a=b"), "'a=b'");
    assert_eq!(quote("~"), "'~'");
}

#[test]
fn a_shebang_script_is_private_and_removed_with_its_plan() {
    let cache = tempfile::tempdir().unwrap();
    let (stdout, exit, task) = run("  #!/bin/sh\necho \"$0\"\n", &[], cache.path(), &[]);
    let script = task.script.as_ref().unwrap().path();
    assert_eq!((&task.program, task.args.is_empty()), (&Program::Script(script.clone()), true));
    assert_eq!((stdout.trim_end(), exit), (script.to_str().unwrap(), 0));
    assert!(script.starts_with(cache.path().canonicalize().unwrap().join("tasks")), "{}", script.display());
    // Written trimmed, as the old runner wrote it: the `#!` first, no trailing newline.
    assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho \"$0\"");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let entry = script.parent().unwrap();
    assert_eq!((mode(&script), mode(entry), mode(&entry.join(LOCK))), (0o700, 0o700, 0o600));
    assert!(recognised(entry.file_name().unwrap()), "{}", entry.display());
    // Nothing else in the directory: the entry was renamed whole, after its lock was held.
    assert_eq!(names(entry.parent().unwrap()), [entry.file_name().unwrap().to_str().unwrap()]);
    drop(task);
    assert!(!entry.exists());
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// An entry as a plan leaves it in `parent`, under `name`, with its lock file not held.
fn entry(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(LOCK), "").unwrap();
    std::fs::write(dir.join(SCRIPT), "#!/bin/sh\n").unwrap();
    dir
}

/// A process other than this one that holds `lock` (an exclusive `flock`) until its standard
/// input closes, as another Stack's plan holds its entry's, whatever its PID or PID namespace.
/// Close it with [`release`].
fn held_elsewhere(lock: &Path) -> std::process::Child {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    let file = std::fs::OpenOptions::new().read(true).write(true).open(lock).unwrap();
    fs2::FileExt::try_lock_exclusive(&file).unwrap();
    let fd = file.as_raw_fd();
    let mut command = Command::new("/bin/cat");
    command.stdin(Stdio::piped()).stdout(Stdio::null());
    // SAFETY: only `fcntl` between fork and exec. The child inherits the open file, and with
    // it the lock; this process then closes its own descriptor.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().unwrap();
    drop(file);
    child
}

/// End a [`held_elsewhere`] holder: close its input, and reap it once it has exited. Bounded:
/// one still running after 10 seconds is killed and reaped, and fails the test.
fn release(mut holder: std::process::Child) {
    drop(holder.stdin.take());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while holder.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            let _ = holder.kill();
            let _ = holder.wait();
            panic!("the lock's holder did not exit when its input closed");
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(holder.wait().unwrap().success());
}

#[test]
fn an_entry_whose_lock_is_held_survives_a_sweep_and_an_abandoned_one_is_reclaimed() {
    let cache = tempfile::tempdir().unwrap();
    let parent = scripts_dir(cache.path()).unwrap();
    let name = |c: char| format!("{ENTRY_PREFIX}{}", c.to_string().repeat(ENTRY_RANDOM));
    let (held, abandoned) = (entry(&parent, &name('a')), entry(&parent, &name('b')));
    // Held by another process: the sweep cannot take its lock, whatever that process's PID.
    let holder = held_elsewhere(&held.join(LOCK));
    // And this process's own live plan, holding its entry's lock on another descriptor.
    let live = command("#!/bin/sh\ntrue\n", &[], cache.path()).unwrap();
    let live_entry = live.script.as_ref().unwrap().path().parent().unwrap().to_path_buf();
    assert!(!abandoned.exists(), "the sweep run by that plan reclaims an entry nobody holds");
    let other = command("#!/bin/sh\ntrue\n", &[], cache.path()).unwrap();
    assert!(held.join(SCRIPT).exists() && live_entry.join(SCRIPT).exists(), "a held entry is never touched");
    // Its holder gone, the entry is abandoned: the next plan reclaims it.
    release(holder);
    drop(other);
    let next = command("#!/bin/sh\ntrue\n", &[], cache.path()).unwrap();
    assert!(!held.exists(), "an entry whose holder died is reclaimed");
    assert!(live_entry.exists());
    drop((live, next));
    assert_eq!(names(&parent), Vec::<String>::new());
}

#[test]
fn a_sweep_leaves_anything_it_does_not_recognise() {
    let cache = tempfile::tempdir().unwrap();
    let parent = scripts_dir(cache.path()).unwrap();
    let random = "x".repeat(ENTRY_RANDOM);
    // Each has a lock file nobody holds, so only its name or kind keeps it.
    let foreign = [
        "not-ours".to_string(),
        "12345-abcdef".to_string(),
        format!("{ENTRY_PREFIX}short"),
        format!("{ENTRY_PREFIX}{random}x"),
        format!("{ENTRY_PREFIX}{}", "-".repeat(ENTRY_RANDOM)),
        // Being written: its name is not yet an entry's.
        format!(".{ENTRY_PREFIX}{random}"),
    ];
    for name in &foreign {
        entry(&parent, name);
    }
    // A recognised name that is no entry: a file, a link to a directory elsewhere, a directory
    // without a lock file, and one whose lock file is a link.
    let outside = tempfile::tempdir().unwrap();
    let target = entry(outside.path(), "target");
    let file = parent.join(format!("{ENTRY_PREFIX}{}", "f".repeat(ENTRY_RANDOM)));
    std::fs::write(&file, "").unwrap();
    let link = parent.join(format!("{ENTRY_PREFIX}{}", "l".repeat(ENTRY_RANDOM)));
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let unlocked = parent.join(format!("{ENTRY_PREFIX}{}", "u".repeat(ENTRY_RANDOM)));
    std::fs::create_dir(&unlocked).unwrap();
    let linked_lock = parent.join(format!("{ENTRY_PREFIX}{}", "k".repeat(ENTRY_RANDOM)));
    std::fs::create_dir(&linked_lock).unwrap();
    std::os::unix::fs::symlink(target.join(LOCK), linked_lock.join(LOCK)).unwrap();
    let before = names(&parent);
    let task = command("#!/bin/sh\ntrue\n", &[], cache.path()).unwrap();
    drop(task);
    assert_eq!(names(&parent), before);
    assert!(target.join(SCRIPT).exists() && target.join(LOCK).exists());
}

#[test]
fn a_sweep_skips_an_entry_whose_lock_is_a_directory_or_a_fifo_without_waiting() {
    use std::os::unix::fs::FileTypeExt;
    let cache = tempfile::tempdir().unwrap();
    let parent = scripts_dir(cache.path()).unwrap();
    let dir_lock = parent.join(format!("{ENTRY_PREFIX}{}", "d".repeat(ENTRY_RANDOM)));
    std::fs::create_dir_all(dir_lock.join(LOCK)).unwrap();
    std::fs::write(dir_lock.join(SCRIPT), "").unwrap();
    let fifo_lock = parent.join(format!("{ENTRY_PREFIX}{}", "p".repeat(ENTRY_RANDOM)));
    std::fs::create_dir(&fifo_lock).unwrap();
    let fifo = fifo_lock.join(LOCK);
    let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a NUL-terminated path, only read.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0, "{}", std::io::Error::last_os_error());
    // Bounded: a sweep still blocked (or gone without a word) after the wait fails the test at
    // once, leaving its thread behind rather than waiting on it.
    let (done, swept) = std::sync::mpsc::channel();
    let sweeping = parent.clone();
    let sweeper = std::thread::spawn(move || {
        sweep(&sweeping);
        let _ = done.send(());
    });
    if let Err(e) = swept.recv_timeout(std::time::Duration::from_secs(10)) {
        drop(sweeper);
        panic!("the sweep did not finish ({e}): it waited on a FIFO named `lock`, or panicked");
    }
    sweeper.join().unwrap();
    assert!(dir_lock.join(LOCK).is_dir() && dir_lock.join(SCRIPT).exists(), "a directory named `lock` is no lock");
    assert!(std::fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo(), "a FIFO named `lock` is no lock");
}

/// What [`retry_busy_with`] did: each attempt's budget, and each wait between attempts.
/// No thread deadline and no cancellation.
fn retried(busy_first: u32, timeout: Option<std::time::Duration>, error: fn() -> std::io::Error) -> (std::io::Result<u32>, Vec<Option<std::time::Duration>>, Vec<std::time::Duration>) {
    let (mut budgets, mut waits) = (Vec::new(), Vec::new());
    let outcome = retry_busy_with(
        timeout,
        |left| {
            budgets.push(left);
            if budgets.len() as u32 <= busy_first { Err(error()) } else { Ok(budgets.len() as u32) }
        },
        |wait| waits.push(wait),
        || None,
        || false,
    );
    (outcome.expect("nothing stops it"), budgets, waits)
}

/// Busy until stopped, and `stop` run in place of the first wait: how many attempts were made
/// and what came of them.
fn stopped_during_a_wait(timeout: Option<std::time::Duration>, stop: impl Fn(&std::cell::Cell<bool>, &std::cell::Cell<Option<std::time::Duration>>)) -> (Option<std::io::Result<()>>, u32) {
    let (cancelled, deadline_left) = (std::cell::Cell::new(false), std::cell::Cell::new(None));
    let mut attempts = 0;
    let outcome = retry_busy_with(
        timeout,
        |_| {
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
        },
        |_| stop(&cancelled, &deadline_left),
        || deadline_left.get(),
        || cancelled.get(),
    );
    (outcome, attempts)
}

#[test]
fn no_attempt_follows_a_wait_that_outlasted_the_time_or_saw_the_call_cancelled() {
    use std::time::Duration;
    // Cancelled during the wait: nothing more is started.
    let (outcome, attempts) = stopped_during_a_wait(None, |cancelled, _| cancelled.set(true));
    assert!(outcome.is_none() && attempts == 1, "{outcome:?} after {attempts}");
    // The thread's deadline passes during the wait (as cancelling an MCP call ends it too).
    let (outcome, attempts) = stopped_during_a_wait(None, |_, left| left.set(Some(Duration::ZERO)));
    assert!(outcome.is_none() && attempts == 1, "{outcome:?} after {attempts}");
    // The run's own timeout passes during the wait.
    let (outcome, attempts) = stopped_during_a_wait(Some(Duration::from_millis(20)), |_, _| std::thread::sleep(Duration::from_millis(40)));
    assert!(outcome.is_none() && attempts == 1, "{outcome:?} after {attempts}");
    // Time left and not cancelled: started again.
    let (outcome, attempts) = stopped_during_a_wait(Some(Duration::from_secs(60)), |_, left| left.set(Some(Duration::from_secs(60))));
    assert!(outcome.is_some_and(|o| o.is_err()) && attempts == BUSY_ATTEMPTS, "after {attempts}");
}

/// Every attempt busy, `during` run inside attempt number `n` (from 1) with the cancellation
/// flag and the deadline's time left (`initially`), and waits made instantly: the outcome and
/// how many attempts were made.
fn busy_with(
    timeout: Option<std::time::Duration>,
    initially: Option<std::time::Duration>,
    during: impl Fn(u32, &std::cell::Cell<bool>, &std::cell::Cell<Option<std::time::Duration>>),
) -> (Option<std::io::Result<()>>, u32) {
    let (cancelled, deadline_left) = (std::cell::Cell::new(false), std::cell::Cell::new(initially));
    let mut attempts = 0;
    let outcome = retry_busy_with(
        timeout,
        |_| {
            attempts += 1;
            during(attempts, &cancelled, &deadline_left);
            Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
        },
        |_| {},
        || deadline_left.get(),
        || cancelled.get(),
    );
    (outcome, attempts)
}

#[test]
fn a_busy_attempt_that_returns_after_the_time_or_a_cancellation_is_a_timeout_not_its_error() {
    use std::time::Duration;
    let ended = |outcome: &Option<std::io::Result<()>>| outcome.is_none();
    // Cancelled while the first attempt ran.
    let (outcome, attempts) = busy_with(None, None, |_, cancelled, _| cancelled.set(true));
    assert!(ended(&outcome) && attempts == 1, "{outcome:?} after {attempts}");
    // The thread's deadline passed while it ran.
    let (outcome, attempts) = busy_with(None, Some(Duration::from_secs(60)), |_, _, left| left.set(Some(Duration::ZERO)));
    assert!(ended(&outcome) && attempts == 1, "{outcome:?} after {attempts}");
    // The run's own timeout passed while it ran.
    let (outcome, attempts) = busy_with(Some(Duration::from_millis(20)), None, |_, _, _| std::thread::sleep(Duration::from_millis(40)));
    assert!(ended(&outcome) && attempts == 1, "{outcome:?} after {attempts}");
    // On the last attempt too: the time is up, whatever the attempts left.
    let (outcome, attempts) = busy_with(None, Some(Duration::from_secs(60)), |n, _, left| {
        if n == BUSY_ATTEMPTS {
            left.set(Some(Duration::ZERO));
        }
    });
    assert!(ended(&outcome) && attempts == BUSY_ATTEMPTS, "{outcome:?} after {attempts}");
    // Time still left but too little for another wait: the busy error itself, as before.
    let (outcome, attempts) = busy_with(None, Some(Duration::from_micros(500)), |_, _, _| {});
    assert!(outcome.is_some_and(|o| o.unwrap_err().raw_os_error() == Some(libc::ETXTBSY)) && attempts == 1, "after {attempts}");
}

#[test]
fn a_busy_script_is_started_again_with_bounded_waits_and_nothing_else_is() {
    use std::time::Duration;
    let busy = || std::io::Error::from_raw_os_error(libc::ETXTBSY);
    let ms = Duration::from_millis;
    // Busy three times, then started: the fourth attempt's result, after waits that double.
    let (outcome, budgets, waits) = retried(3, None, busy);
    assert_eq!((outcome.unwrap(), budgets, waits), (4, vec![None; 4], vec![ms(1), ms(2), ms(4)]));
    // Never free: given up after the most attempts, with the error itself, waits capped.
    let (outcome, budgets, waits) = retried(u32::MAX, None, busy);
    assert_eq!(outcome.unwrap_err().raw_os_error(), Some(libc::ETXTBSY));
    assert_eq!(budgets.len() as u32, BUSY_ATTEMPTS);
    assert_eq!(waits, [1, 2, 4, 8, 16, 32, 50, 50, 50].map(ms));
    // Within the timeout: each attempt gets what is left, and no wait outlasts it.
    let (outcome, budgets, waits) = retried(1, Some(Duration::from_secs(5)), busy);
    assert_eq!((outcome.unwrap(), waits), (2, vec![ms(1)]));
    assert!(budgets.iter().all(|b| b.is_some_and(|b| b <= Duration::from_secs(5))) && budgets[1] <= budgets[0], "{budgets:?}");
    // Any other error, or `ETXTBSY` wrapped by a run that had started, is not retried.
    for error in [
        (|| std::io::Error::from_raw_os_error(libc::ENOENT)) as fn() -> std::io::Error,
        || std::io::Error::from_raw_os_error(libc::EACCES),
        || std::io::Error::other(std::io::Error::from_raw_os_error(libc::ETXTBSY)),
    ] {
        let (outcome, budgets, waits) = retried(1, None, error);
        assert!(outcome.is_err() && budgets.len() == 1 && waits.is_empty(), "{outcome:?}");
    }
}

#[test]
fn a_linked_scripts_directory_is_refused_not_followed() {
    let cache = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let abandoned = entry(elsewhere.path(), &format!("{ENTRY_PREFIX}{}", "a".repeat(ENTRY_RANDOM)));
    std::os::unix::fs::symlink(elsewhere.path(), cache.path().join(PURPOSE)).unwrap();
    let e = command("#!/bin/sh\ntrue\n", &[], cache.path()).unwrap_err();
    assert_eq!(e.code, "io", "a registered code: {e:?}");
    assert!(e.message.contains("will not follow a link"), "{e:?}");
    assert!(abandoned.join(SCRIPT).exists(), "nothing behind the link is swept");
    assert_eq!(names(elsewhere.path()), [abandoned.file_name().unwrap().to_str().unwrap()]);
}

#[test]
fn the_shell_is_the_first_executable_sh_on_path_found_from_the_task_directory() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let write = |path: &Path, mode: u32| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\necho fake\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // Not executable (0644), ahead of one that is: skipped, as the OS skips it.
    write(&root.join("plain/sh"), 0o644);
    write(&root.join("runnable/sh"), 0o755);
    let path = format!("{}:{}", root.join("plain").display(), root.join("runnable").display());
    assert_eq!(Program::Shell.resolve(Some(&path), &root).unwrap(), root.join("runnable/sh"));
    // A relative entry is found from the task's directory, not from where Stack started.
    let task_dir = root.join("project");
    write(&task_dir.join("tools/sh"), 0o755);
    assert_ne!(std::env::current_dir().unwrap(), task_dir);
    let path = format!("{}:tools", root.join("plain").display());
    assert_eq!(Program::Shell.resolve(Some(&path), &task_dir).unwrap(), task_dir.join("tools/sh"));
    // None at all: refused with the code `stack exec` uses.
    let none = Program::Shell.resolve(Some(root.join("plain").to_str().unwrap()), &root).unwrap_err();
    assert_eq!(none.code, "command_not_found");
    assert_eq!(Program::Shell.resolve(None, &root).unwrap_err().code, "command_not_found");
}

/// The script's path reaches the program unchanged, though it is no UTF-8 (Linux allows such
/// names; macOS file systems refuse them).
#[cfg(target_os = "linux")]
#[test]
fn a_script_under_a_cache_path_that_is_not_utf8_runs() {
    use std::os::unix::ffi::OsStrExt;
    let root = tempfile::tempdir().unwrap();
    let cache = root.path().join(std::ffi::OsStr::from_bytes(b"cache-\xff\xfe"));
    let (stdout, exit, task) = run("#!/bin/sh\necho ran \"$@\"\n", &["a"], &cache, &[]);
    assert_eq!((stdout.as_str(), exit), ("ran a\n", 0));
    let Program::Script(script) = &task.program else { panic!("{:?}", task.program) };
    assert!(script.to_str().is_none() && script.starts_with(cache.canonicalize().unwrap()), "{}", script.display());
}

/// Every `{{`, `{%` and `{#` is refused, wherever it is: in shell syntax, in a comment, in
/// quotes, in a script. Telling a template from shell text was wrong both ways (`${#x}` then a
/// later `#}` was one Tera comment to the old runner; bash's `${#a[${i}]}` is no template at all), so
/// until 0.3.0 none is accepted.
#[test]
fn template_syntax_is_refused_wherever_it_appears() {
    for (body, syntax) in [
        ("echo {{ env.HOME }}", "{{"),
        ("{% if x %}a{% endif %}", "{%"),
        ("echo hi {# note #}", "{#"),
        ("echo ${#x}", "{#"),
        ("#!/bin/bash\na=(hello there); i=1; echo \"${#a[${i}]}\"", "{#"),
        // Stack 0.1.x printed `start $ end`: one Tera comment from `{#` to `#}`.
        ("x=abc; echo \"start ${#x} body #} end\"", "{#"),
        ("echo ${##}", "{#"),
        ("echo '{{'", "{{"),
        ("true\n# a comment: {% raw %}", "{%"),
    ] {
        let e = check_body("t", "project", body).unwrap_err();
        assert_eq!((e.code, e.details[0]["syntax"].as_str()), ("manifest_invalid", Some(syntax)), "{body}");
        assert!(e.message.contains("tasks.t (project) contains template syntax") && e.message.contains("until Stack 0.3.0"), "{}", e.message);
        let hint = e.hint.as_deref().unwrap();
        assert!(hint.contains("shell `$VAR` expansion") && hint.contains(LENGTH_ALTERNATIVE) && hint.contains(LITERAL_ALTERNATIVE), "{hint}");
        assert!(!hint.contains("${#"), "the hint recommends nothing it refuses: {hint}");
    }
    for body in ["printf '[%s]'", "echo \"${HOME}\" { a; }", "echo $#", "echo '{''{'"] {
        check_body("t", "project", body).unwrap();
    }
}

/// The length snippet `docs/user/commands.md` gives, for `$name`: the hint's, as documented.
const DOCUMENTED_LENGTH: &str = r#"echo $(( $(printf '%s' "$name" | wc -m) ))"#;

/// The alternatives the refusal and the docs name pass the check and print what they stand
/// for, under the system's `sh`, and under `dash` where there is one.
#[test]
fn the_alternatives_the_refusal_suggests_pass_and_run() {
    assert!(include_str!("../../../docs/user/commands.md").contains(DOCUMENTED_LENGTH));
    assert_eq!(DOCUMENTED_LENGTH, format!("echo {}", LENGTH_ALTERNATIVE.replace("$VAR", "$name")));
    let length = format!("for VAR in abcd '' -n 'a b  c'; do echo {LENGTH_ALTERNATIVE}; done");
    let documented = format!("for name in abcd '' -n 'a b  c'; do {DOCUMENTED_LENGTH}; done");
    let literal = "printf '%s\\n' '{''{' '{''%' '{''#'";
    assert!(literal.contains(LITERAL_ALTERNATIVE));
    let cache = tempfile::tempdir().unwrap();
    // Characters, not bytes, under a UTF-8 locale: `café` is 4, as Tera's `length` gave.
    let locales = std::process::Command::new("/usr/bin/locale").arg("-a").output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let utf8 = ["C.UTF-8", "C.utf8", "en_US.UTF-8", "en_US.utf8"].into_iter().find(|l| locales.lines().any(|have| have == *l));
    let accented = (format!("VAR=café; echo {LENGTH_ALTERNATIVE}"), format!("name=café; {DOCUMENTED_LENGTH}"));
    // Each body, what it prints, and the locale it runs under (`None`: the inherited one).
    let mut cases = vec![(length.as_str(), "4\n0\n2\n6\n", None), (documented.as_str(), "4\n0\n2\n6\n", None), (literal, "{{\n{%\n{#\n", None)];
    match utf8 {
        Some(locale) => cases.extend([(accented.0.as_str(), "4\n", Some(locale)), (accented.1.as_str(), "4\n", Some(locale))]),
        None => eprintln!("skipped `café`: no UTF-8 locale (C.UTF-8 or en_US.UTF-8) in `locale -a`"),
    }
    for (body, expected, locale) in &cases {
        let env: Vec<(&str, &str)> = locale.map(|l| ("LC_ALL", l)).into_iter().collect();
        let env = env.as_slice();
        check_body("t", "project", body).unwrap_or_else(|e| panic!("{body}: {e:?}"));
        let (stdout, exit, _) = run(body, &[], cache.path(), env);
        assert_eq!((stdout.as_str(), exit), (*expected, 0), "sh: {body} {env:?}");
        let dash = Path::new("/bin/dash");
        if dash.exists() {
            let args: Vec<String> = SHELL_FLAGS.iter().map(|f| f.to_string()).chain([shell_script(body, &[]), SHELL.to_string()]).collect();
            let (stdout, exit) = launch(dash, &args, SYSTEM_PATH, env, cache.path());
            assert_eq!((stdout.as_str(), exit), (*expected, 0), "dash: {body} {env:?}");
        }
    }
}
