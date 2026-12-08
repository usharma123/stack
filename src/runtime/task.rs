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
//!   `sh` found on the task's `PATH`. The arguments are not positional parameters (`$#` is 0,
//!   `"$@"` and `$1` are empty, `$0` is `sh`): each is shell-quoted and appended to the end of
//!   the script, after one space, so `printf '[%s]'` given `a 'b c'` prints `[a][b c]`. In a
//!   body of many lines they extend its last line, and are swallowed when that line is a
//!   comment. `errexit` is in effect whatever the number of lines; `pipefail` and `nounset`
//!   are not.
//! - The task runs in the project root, with the planned environment, standard input
//!   inherited, and exits with the status of the shell or script.
//!
//! One difference is deliberate: mise left some arguments unquoted, so a shell that expands
//! braces (bash as `sh`, as on macOS) turned `{a,b}` into two arguments. Every argument here
//! that is not made only of characters no shell treats specially is single-quoted, and reaches
//! the task as written. Nothing mise added to the task's environment (`MISE_TASK_NAME`,
//! `MISE_PROJECT_ROOT` and the like) is set, and nothing is printed besides what the task
//! prints.
//!
//! Task bodies are not templates: [`check_body`] refuses template syntax at compile time, so a
//! body written for mise's Tera templates fails with a migration message instead of running
//! with its template text. `{{bundle_dir}}` in a bundle's task is expanded by Stack when the
//! bundle is loaded, before that check.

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

/// The command a task runs: `argv[0]` is [`SHELL`] (to find on the task's `PATH`) or the
/// absolute path of the body's script, and `script` holds that file while the plan lives.
#[derive(Debug)]
pub struct TaskCommand {
    pub argv: Vec<String>,
    pub script: Option<Script>,
}

/// The command for `body` run with `args`. A shebang body is written under `cache` now, into a
/// directory removed when the returned [`Script`] is dropped.
pub fn command(body: &str, args: &[String], cache: &Path) -> Result<TaskCommand> {
    let body = body.trim();
    if body.starts_with("#!") {
        let script = Script::write(cache, body)?;
        let argv = std::iter::once(script.path().to_string_lossy().into_owned()).chain(args.iter().cloned()).collect();
        return Ok(TaskCommand { argv, script: Some(script) });
    }
    let argv = std::iter::once(SHELL)
        .chain(SHELL_FLAGS)
        .map(String::from)
        .chain([shell_script(body, args), SHELL.to_string()])
        .collect();
    Ok(TaskCommand { argv, script: None })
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
    let Some(syntax) = TEMPLATE_SYNTAX.iter().find(|s| body.contains(*s)) else { return Ok(()) };
    Err(StackError::new(
        "manifest_invalid",
        format!("tasks.{name} ({origin}) contains template syntax `{syntax}`; Stack no longer evaluates templates (`{{{{`, `{{%`, `{{#`) in task bodies"),
    )
    .hint("use shell `$VAR` expansion in task scripts (for example \"$STACK_PROJECT\" for the checkout root); a bundle's `{{bundle_dir}}` is still expanded. To pass a literal `{{`, split it across quotes: '{''{'")
    .with_detail(serde_json::json!({ "task": name, "origin": origin, "syntax": syntax })))
}

/// A shebang body written to `<cache>/tasks/<pid>-<random>/script`: the directory and the file
/// are this user's only (0700), created new, and removed when this is dropped (at command
/// completion, timeout or error, or when planning fails after it is written). Directories of
/// Stack processes that ended without dropping theirs are removed when the next is written.
#[derive(Debug)]
pub struct Script {
    dir: tempfile::TempDir,
}

impl Script {
    fn write(cache: &Path, body: &str) -> Result<Self> {
        let parent = cache.join(PURPOSE);
        std::fs::create_dir_all(&parent).map_err(|e| io_error(parent.display(), e))?;
        // Absolute: the task runs from the project root, not from where Stack started.
        let parent = parent.canonicalize().map_err(|e| io_error(parent.display(), e))?;
        sweep(&parent);
        let prefix = format!("{}-", std::process::id());
        let mut builder = tempfile::Builder::new();
        builder.prefix(&prefix);
        #[cfg(unix)]
        builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let dir = builder.tempdir_in(&parent).map_err(|e| io_error(parent.display(), e))?;
        let path = dir.path().join(SCRIPT);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o700);
        let mut file = options.open(&path).map_err(|e| io_error(path.display(), e))?;
        std::io::Write::write_all(&mut file, body.as_bytes()).map_err(|e| io_error(path.display(), e))?;
        Ok(Self { dir })
    }

    /// The script file.
    pub fn path(&self) -> PathBuf {
        self.dir.path().join(SCRIPT)
    }
}

/// Remove scripts left by Stack processes that exited without dropping them (killed by a
/// signal). A directory is named after the process that made it; a live one's is never touched.
fn sweep(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.split_once('-')).and_then(|(pid, _)| pid.parse::<u32>().ok()) else {
            continue;
        };
        if pid != std::process::id() && !crate::state::pid_alive(pid) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
