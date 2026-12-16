use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use serde::Serialize;
use serde_json::json;
use stack::error::{Result, StackError};
use stack::diagnostics::note;
use stack::out::write_fd;
use stack::manifest::read_bundle;
use stack::duration::parse_duration;
use stack::{mcp, out, outln, run};
use stack::oci::{self, Reference};
use stack::project::{Ctx, Report};
use stack::compose::LoadedBundle;
use stack::contract::{self, Call};
use stack::secrets::Grant;
use stack::session::{self, LeaseOptions, Require};
use stack::source::Mode;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "stack", version, about = "Reusable development stacks for people and agents")]
struct Cli {
    /// Project directory containing stack.toml (default: the nearest one at or above the
    /// working directory, searching up to the Git worktree root)
    #[arg(short = 'C', long = "dir", global = true)]
    dir: Option<PathBuf>,
    /// Machine-readable output from commands that return a result: one JSON object per line on stdout
    #[arg(long, global = true)]
    json: bool,
    /// No progress lines on stderr while lifecycle commands run
    #[arg(short, long, global = true)]
    quiet: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a starting stack.toml in the project directory (never replaces one)
    Init {
        /// A tool to pin, as NAME or NAME=VERSION (repeatable), e.g. --tool python=3.13
        #[arg(long = "tool", value_name = "NAME[=VERSION]")]
        tools: Vec<String>,
        /// A preset service, as NAME, NAME=PRESET and either with @VERSION (repeatable), e.g. --service postgres@17
        #[arg(long = "service", value_name = "NAME[=PRESET][@VERSION]")]
        services: Vec<String>,
        /// Also add the tools and preset services this directory's files suggest
        /// (.python-version, pyproject.toml, package.json, Cargo.toml, go.mod, .mise.toml,
        /// .tool-versions, compose files, .env.example). Reads files only, never runs project
        /// code; --tool and --service win over a detected entry of the same name
        #[arg(long)]
        detect: bool,
    },
    /// Resolve bundles and versions, write stack.lock and assign ports
    Compile {
        /// Re-resolve every bundle ref (tags and branches may move)
        #[arg(long)]
        update: bool,
        /// Fail instead of changing stack.lock
        #[arg(long, conflicts_with = "update")]
        locked: bool,
        /// Give this checkout fresh ports (e.g. after a port was taken by another program)
        #[arg(long)]
        reassign_ports: bool,
    },
    /// Show the composed stack without writing anything
    Inspect {
        /// Accepted and ignored: Stack pins no provider tools whose skills it would list
        /// (TEMPORARY: removed in 0.3.0)
        #[arg(long)]
        all_skills: bool,
    },
    /// Print the SKILL.md of a pinned tool's agent skill (as listed by `inspect`)
    Skill {
        /// Tool name as `inspect` lists it under skills, e.g. fnox
        #[arg(value_parser = clap::builder::NonEmptyStringValueParser::new())]
        tool: String,
        /// Skill name, needed only when the tool ships several
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        name: Option<String>,
    },
    /// Install the locked tools and service binaries without starting anything
    Install,
    /// Show the last lines services wrote, as kept by the supervisor
    Logs {
        /// Services from the composed stack (default: every service, each line prefixed)
        services: Vec<String>,
        /// Number of lines from the end (default 100)
        #[arg(long, value_name = "N", default_value_t = 100, value_parser = clap::value_parser!(u64).range(1..=10_000))]
        tail: u64,
        /// Only output of the current process, not of earlier runs the supervisor kept
        #[arg(long)]
        since_start: bool,
        /// Only output written in the last DURATION (e.g. 10m, 2h)
        #[arg(long, value_name = "DURATION")]
        since: Option<String>,
        /// Only lines containing this text (a plain substring, not a regex); --tail counts
        /// matching lines
        #[arg(long, value_name = "TEXT")]
        grep: Option<String>,
        /// Match --grep ignoring case
        #[arg(short = 'i', long, requires = "grep")]
        ignore_case: bool,
        /// Keep printing new lines until interrupted (polls the supervisor every second; not with --json)
        #[arg(short, long)]
        follow: bool,
        /// Only output written after this position: the `cursor` a previous `--json` result
        /// gave ("" to begin). Each line once, with `timestamps`, and a `gap` for output a
        /// rotation took first; --tail caps the lines per read (`more` says there are more)
        #[arg(long, value_name = "CURSOR", conflicts_with_all = ["follow", "project", "labels"])]
        cursor: Option<String>,
        /// Logs of every checkout of this project (its repository's worktrees with Stack
        /// records), each line prefixed [<branch>:<service>]; --project=PATH names another
        #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true, conflicts_with = "follow")]
        project: Option<Option<PathBuf>>,
        /// Logs of every checkout whose session has this label, as KEY=VALUE (repeatable: all must match)
        #[arg(long = "label", value_name = "KEY=VALUE", conflicts_with = "follow")]
        labels: Vec<String>,
    },
    /// Start services, verify each one, and record a session
    Up {
        /// Reclaim the session after this long without activity (e.g. 30m, 2h). Without it or
        /// --owner-pid, `[session] default_ttl` of stack.toml applies when set
        #[arg(long)]
        ttl: Option<String>,
        /// Reclaim the session when this process exits. Pass a long-lived process such as the
        /// agent runner or CI job, not a shell that exits after this command. `ancestor:<name>`
        /// picks the nearest ancestor of this command with that command name (e.g. ancestor:claude)
        #[arg(long, value_name = "PID|ancestor:NAME", value_parser = owner_arg)]
        owner_pid: Option<stack::lease::Owner>,
        /// On a port conflict with another program, give this checkout's conflicting ports new
        /// numbers and continue (the result lists old and new). The other program is left alone
        #[arg(long)]
        reassign_ports: bool,
        /// Give up after this long (e.g. 5m), exit 124 and keep what was launched recorded for
        /// `status` and `down`. Covers the whole startup. Default 10m
        #[arg(long, value_name = "DURATION")]
        timeout: Option<String>,
        /// Run no init task (`init = [...]` of a service), even pending ones
        #[arg(long)]
        no_init: bool,
        /// Run this service's init tasks again from the first, whatever was recorded (repeatable)
        #[arg(long, value_name = "SERVICE", conflicts_with = "no_init")]
        reinit: Vec<String>,
        /// Before the first start, fill each data directory that does not exist yet from this
        /// snapshot (see `stack snapshot`); changed init inputs are reported as stale
        #[arg(long, value_name = "NAME")]
        from_snapshot: Option<String>,
        /// Reuse or build a snapshot keyed by declared init inputs for new databases
        #[arg(long, conflicts_with_all = ["no_init", "reinit", "from_snapshot"])]
        prepared: bool,
        /// With --prepared, discard local rows in all prepared databases of this checkout if any covered init is stale
        #[arg(long, requires = "prepared")]
        replace_stale: bool,
        /// Record a label on the session, as KEY=VALUE (repeatable), e.g. --label agent=claude;
        /// added to the labels it has. `ps`, `status`, `logs` and `down` select checkouts by them
        #[arg(long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,
    },
    /// Restart services of the running session (all when none are named), then verify again
    Restart {
        /// Services to restart; the others keep running
        services: Vec<String>,
        /// Restart only the services whose `watch` files changed since they started
        #[arg(long, conflicts_with = "services")]
        changed: bool,
        /// Give up after this long (e.g. 5m) and exit 124, like `up --timeout`. Default 10m
        #[arg(long, value_name = "DURATION")]
        timeout: Option<String>,
    },
    /// Verify every service now, and show session and lease state
    Status {
        /// Check every checkout of this project (its repository's worktrees with Stack
        /// records); --project=PATH names another. Exits 0 only if every started one is healthy
        #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true, conflicts_with = "all")]
        project: Option<Option<PathBuf>>,
        /// Check every checkout Stack has records for on this machine
        #[arg(long)]
        all: bool,
        /// Check every checkout whose session has this label, as KEY=VALUE (repeatable: all must match)
        #[arg(long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,
    },
    /// Run a command with the stack's tools and env; unverified endpoints are withheld
    Exec {
        /// Fail unless this service verifies (repeatable)
        #[arg(long = "require", value_name = "SERVICE")]
        require: Vec<String>,
        /// Fail unless every service verifies
        #[arg(long, conflicts_with = "require")]
        require_all: bool,
        /// Give up after this long (e.g. 10m), killing the command, and exit 124. Counts from
        /// the call: planning (the project lock, compile, environment) is included. Default: no limit
        #[arg(long, value_name = "DURATION")]
        timeout: Option<String>,
        /// Grant one key from the built-in store or pinned fnox (repeatable). With --json
        /// Stack redacts the value from captured output and refuses values under 8 bytes
        /// or unsafe to redact. Without --json the command owns the terminal. Grants control
        /// injection only. The command runs as you
        #[arg(long = "secret", value_name = "KEY")]
        secret: Vec<String>,
        /// Keep only a small set of caller variables, then apply the Stack environment
        #[arg(long)]
        clean_env: bool,
        /// Run `stack up` for missing, stale, expired or unhealthy sessions and pending or failed init
        #[arg(long)]
        up: bool,
        /// With --up: the lease of a session `up` records (default: keep the current lease; a
        /// session without one gets `[session] default_ttl` of stack.toml, else 30m)
        #[arg(long, value_name = "DURATION", requires = "up")]
        ttl: Option<String>,
        /// Install pinned tools that are missing instead of failing with tools_not_installed
        #[arg(long)]
        install: bool,
        #[arg(trailing_var_arg = true, required = true)]
        cmd: Vec<String>,
    },
    /// Run a task from stack.toml once the services it declares verify, granted the secrets it
    /// declares
    ///
    /// Stack's options go before the task name; every argument after it is the task's
    #[command(override_usage = "stack run [OPTIONS] <TASK> [--] [ARGS]...")]
    Run {
        /// Give up after this long (e.g. 10m), killing the task, and exit 124. Counts from the
        /// call: planning, including installing missing pins, is included. Default: no limit
        #[arg(long, value_name = "DURATION")]
        timeout: Option<String>,
        /// Keep only a small set of caller variables, then apply the Stack environment
        #[arg(long)]
        clean_env: bool,
        /// Run `stack up` for missing, stale, expired or unhealthy sessions and pending or failed init
        #[arg(long)]
        up: bool,
        /// With --up: the lease of a session `up` records (default: keep the current lease; a
        /// session without one gets `[session] default_ttl` of stack.toml, else 30m)
        #[arg(long, value_name = "DURATION", requires = "up")]
        ttl: Option<String>,
        /// With --up, reuse or build a snapshot keyed by declared init inputs
        #[arg(long, requires = "up")]
        prepared: bool,
        /// With --prepared, discard local rows in all prepared databases of this checkout if any covered init is stale
        #[arg(long, requires = "prepared")]
        replace_stale: bool,
        /// Task name, as in [tasks.<name>], then extra arguments appended to the task's command.
        /// Every argument after the name is the task's, `--timeout` and `--json` included; a `--`
        /// right after the name is only a separator
        #[arg(value_name = "TASK", required = true, num_args = 1.., trailing_var_arg = true)]
        task: Vec<String>,
    },
    /// Stop services; succeeds only once their processes are gone. Stack's supervisor for the
    /// checkout exits with them
    Down {
        /// Accepted and ignored: Stack's supervisor always exits with the checkout's services
        /// (TEMPORARY: removed in 0.3.0)
        #[arg(long, conflicts_with = "stop_supervisor")]
        keep_supervisor: bool,
        /// Accepted and ignored: what `down` always does (TEMPORARY: removed in 0.3.0)
        #[arg(long)]
        stop_supervisor: bool,
        /// Then remove the service data `up` recorded for this checkout, where it is safe to,
        /// and release its ports and identity tokens
        #[arg(long)]
        purge: bool,
        /// First forget registered commands whose process was never recorded and whose Stack
        /// process is gone (check they no longer run); nothing else is forgotten
        #[arg(long)]
        forget_unrecorded: bool,
        /// Stop every checkout of this project (its repository's worktrees with Stack records);
        /// --project=PATH names another. Exits 1 if any stop fails or is not confirmed
        #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true, conflicts_with = "forget_unrecorded")]
        project: Option<Option<PathBuf>>,
        /// Stop every checkout whose session has this label, as KEY=VALUE (repeatable: all must match)
        #[arg(long = "label", value_name = "KEY=VALUE", conflicts_with = "forget_unrecorded")]
        labels: Vec<String>,
    },
    /// Renew this project's session lease
    Renew {
        /// Set the lease's TTL (e.g. 30m), giving a session without a lease one
        #[arg(long, value_name = "DURATION")]
        ttl: Option<String>,
    },
    /// Reclaim sessions with expired leases or deleted projects (machine-wide)
    Gc {
        /// Keep running in the foreground and collect every --interval (for a supervisor such as
        /// systemd or launchd; stack installs no service). With --json, one object per pass
        #[arg(long)]
        watch: bool,
        /// Time between passes with --watch (default 60s, at least 1s)
        #[arg(long, value_name = "DURATION", requires = "watch")]
        interval: Option<String>,
        /// Stop after this many passes with --watch (default: run until terminated)
        #[arg(long, value_name = "N", requires = "watch", value_parser = clap::value_parser!(u64).range(1..))]
        max_passes: Option<u64>,
        /// Also remove the service data of deleted checkouts (otherwise only reported)
        #[arg(long)]
        reclaim_data: bool,
        /// Show what would be reclaimed (sessions, and the ports and data of deleted checkouts)
        /// and change nothing
        #[arg(long, conflicts_with_all = ["watch", "stop_orphans"])]
        dry_run: bool,
        /// Accepted and ignored: Stack's supervisor exits with a deleted checkout's services, so
        /// there are no orphans to stop (TEMPORARY: removed in 0.3.0)
        #[arg(long)]
        stop_orphans: bool,
    },
    /// List every checkout Stack has records for on this machine (read-only, liveness checks only)
    Ps {
        /// Skip measuring data directories on disk, which can be slow
        #[arg(long)]
        no_size: bool,
        /// Only checkouts of this project: its repository's worktrees at the same subdirectory
        /// (the directory alone outside Git); --project=PATH names another
        #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true)]
        project: Option<Option<PathBuf>>,
        /// Only checkouts in this state: running, partial, stopped, launching, recorded,
        /// reserved, unreadable or unstarted
        #[arg(long, value_name = "STATE")]
        state: Option<String>,
        /// Only checkouts whose session has this label, as KEY=VALUE (repeatable: all must match)
        #[arg(long = "label", value_name = "KEY=VALUE")]
        labels: Vec<String>,
        /// Also list the repository's worktrees that have a stack.toml and nothing recorded
        /// yet, as `unstarted`
        #[arg(long)]
        worktrees: bool,
    },
    /// After a checkout was moved or renamed, carry its records and service data to the new path
    Mv {
        /// Where the checkout was
        old: PathBuf,
        /// Where it is now
        new: PathBuf,
    },
    /// Publish a bundle directory to an OCI registry
    Publish {
        /// Directory containing bundle.toml
        bundle: PathBuf,
        /// Target, e.g. oci:ghcr.io/acme/pybase:1.0.0
        target: String,
        /// Move the tag even if it already points to different content
        #[arg(long)]
        force: bool,
    },
    /// Stack needs no setup; with --gc-agent, set up the background garbage collector
    Setup {
        /// Accepted and ignored (TEMPORARY: removed in 0.3.0)
        #[arg(long, conflicts_with = "gc_agent")]
        force: bool,
        /// Write a launchd agent (macOS) or systemd user unit (Linux) running
        /// `stack gc --watch`, and print the command that loads it. Loads nothing unless --enable
        #[arg(long)]
        gc_agent: bool,
        /// With --gc-agent: print the file instead of writing it
        #[arg(long, requires = "gc_agent", conflicts_with_all = ["remove", "enable"])]
        print: bool,
        /// With --gc-agent: delete the file (with --enable, unload the agent first)
        #[arg(long, requires = "gc_agent")]
        remove: bool,
        /// With --gc-agent: also run the load (or, with --remove, unload) command
        #[arg(long, requires = "gc_agent")]
        enable: bool,
    },
    /// Print shell settings for `eval "$(stack env)"`. Unverified addresses are withheld.
    /// Shells load managed passwords from private files. JSON omits them.
    Env {
        /// Shell syntax (default: from $SHELL, else bash)
        #[arg(long, value_enum)]
        shell: Option<stack::shell::Shell>,
    },
    /// Print a snippet that loads the stack's environment from another tool (direnv's .envrc)
    Hook {
        #[arg(value_enum)]
        tool: stack::shell::Hook,
    },
    /// Print a shell completion script
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Check the machine, project and declared secrets, then verify installed tools and presets
    Doctor,
    /// List every error code with its meaning, default hint and whether a retry can succeed
    Errors {
        /// Print docs/user/errors.md instead
        #[arg(long)]
        markdown: bool,
    },
    /// Serve the stack tools over MCP (stdio)
    Mcp {
        /// Which tools to offer: `full` (every tool) or `core` (stack_up, stack_status,
        /// stack_run, stack_exec, stack_restart, stack_logs, stack_down and stack_ps), for
        /// clients that pay for every tool definition in their context
        #[arg(long, value_enum, default_value_t = mcp::Profile::Full)]
        profile: mcp::Profile,
        /// Let `stack_down` purge checkouts selected by `labels` anywhere on this machine. Off by
        /// default: a client's roots are only where it works, not a sandbox, and purging one
        /// checkout or `dir`'s project (`project: true`) needs no consent
        #[arg(long)]
        allow_host_purge: bool,
        /// Limit checkout selection to this directory tree. Disable fleet and shared
        /// snapshot operations. Commands still run with your OS privileges.
        #[arg(long, value_name = "DIR", conflicts_with = "allow_host_purge")]
        scope: Option<PathBuf>,
    },
    /// Save, restore, list or remove snapshots of service data, shared by every checkout of
    /// the project
    Snapshot {
        #[command(subcommand)]
        action: SnapshotCmd,
    },
    /// Manage secret values outside the repository, shared across its worktrees
    Secrets {
        #[command(subcommand)]
        action: SecretsCmd,
    },
}

#[derive(Subcommand)]
enum SecretsCmd {
    /// Import a dotenv file (`-` reads stdin) into the project's store, all keys or none
    Import {
        #[arg(value_name = "PATH")]
        path: PathBuf,
    },
    /// Store one value from piped or redirected stdin. Strips one final LF or CRLF.
    /// No terminal prompt or value argument
    Set {
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// List the stored names (never values)
    List,
    /// Remove a stored secret
    Rm {
        #[arg(value_name = "NAME")]
        name: String,
    },
}

impl Cmd {
    /// These commands deliver text as their result. A command that did work keeps its
    /// status even if the summary could not be written.
    fn text_only(&self) -> bool {
        matches!(
            self,
            Self::Hook { .. } | Self::Completions { .. } | Self::Errors { .. } | Self::Inspect { .. }
                | Self::Skill { .. } | Self::Status { .. } | Self::Logs { .. } | Self::Ps { .. }
                | Self::Env { .. } | Self::Doctor | Self::Gc { dry_run: true, watch: false, .. }
                | Self::Setup { gc_agent: true, print: true, .. } | Self::Snapshot { action: SnapshotCmd::List }
        )
    }

    /// A fleet selector can use the caller's directory to find a repository,
    /// but the result does not describe that checkout alone.
    fn single_checkout(&self) -> bool {
        match self {
            Self::Status { all: true, .. } | Self::Ps { .. } | Self::Mv { .. } | Self::Gc { .. }
            | Self::Setup { .. } | Self::Publish { .. } | Self::Mcp { .. } | Self::Errors { .. }
            | Self::Hook { .. } | Self::Completions { .. } => false,
            Self::Status { project, labels, .. } | Self::Down { project, labels, .. }
            | Self::Logs { project, labels, .. } => project.is_none() && labels.is_empty(),
            Self::Init { .. } | Self::Compile { .. } | Self::Inspect { .. } | Self::Skill { .. }
            | Self::Install | Self::Up { .. } | Self::Restart { .. } | Self::Exec { .. }
            | Self::Run { .. } | Self::Renew { .. } | Self::Env { .. } | Self::Doctor
            | Self::Snapshot { .. } | Self::Secrets { .. } => true,
        }
    }
}

#[derive(Subcommand)]
enum SnapshotCmd {
    /// Copy this checkout's postgres and redis data (stopping and restarting them if running)
    Save {
        name: String,
        /// Only this service (repeatable); default every postgres and redis service
        #[arg(long = "service", value_name = "SERVICE")]
        services: Vec<String>,
        /// Store an indexed image for repeated restores on filesystems without copy-on-write
        #[arg(long)]
        packed: bool,
        /// Replace a snapshot of the same name
        #[arg(long)]
        force: bool,
    },
    /// Replace this checkout's data with a snapshot (stopping and restarting services if running)
    Restore { name: String },
    /// List this project's snapshots
    List,
    /// Remove a snapshot
    Rm { name: String },
}

/// The call this process is answering, for the envelope `emit` and `fail` print.
static CALL: std::sync::Mutex<Option<Call>> = std::sync::Mutex::new(None);

fn call() -> Call {
    CALL.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| Call::new(command_from_args()))
}

fn update_call(f: impl FnOnce(&mut Call)) {
    let mut guard = CALL.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(|| Call::new(command_from_args())));
}

/// The subcommand named on the command line, for envelopes of calls clap refused: the first
/// argument (before `--`) that names one. Empty when none does.
fn command_from_args() -> String {
    let words: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    subcommand_in(&words).map(|at| words[at].clone()).unwrap_or_default()
}

/// Where the subcommand is in `words` (the arguments, without the program): the first word
/// before `--` that names one and is not the value of a global option (`-C logs`, `--dir status`
/// and `-qC down` name a directory, whatever it is called).
fn subcommand_in(words: &[String]) -> Option<usize> {
    let words = before_separator(words);
    let names: Vec<String> = Cli::command().get_subcommands().map(|s| s.get_name().to_string()).collect();
    let mut at = 0;
    while let Some(word) = words.get(at).map(String::as_str) {
        if names.iter().any(|n| n == word) {
            return Some(at);
        }
        // `-C` alone, or ending a cluster of the other global short flag, takes the next word.
        let short_dir = word.len() > 1 && word.starts_with('-') && !word.starts_with("--") && word.ends_with('C') && word[1..word.len() - 1].chars().all(|c| c == 'q');
        at += if word == "--dir" || short_dir { 2 } else { 1 };
    }
    None
}

fn before_separator(words: &[String]) -> &[String] {
    &words[..words.iter().position(|word| word == "--").unwrap_or(words.len())]
}

fn main() -> ExitCode {
    // Stack's own supervisor, preset runner and preset HTTP probe: hidden modes of this binary,
    // dispatched before anything else runs (the supervisor forks, which needs a process with one
    // thread).
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    match args.get(1).and_then(|a| a.to_str()) {
        Some(stack::supervisor::SUPERVISE) if args.len() == 3 => {
            return ExitCode::from(stack::supervisor::main_supervise(std::path::Path::new(&args[2])) as u8);
        }
        Some(stack::supervisor::PRESET) => return ExitCode::from(stack::supervisor::main_preset(&args[2..]).clamp(0, 255) as u8),
        Some(stack::supervisor::HTTP_PROBE) => return ExitCode::from(stack::supervisor::main_http_probe(&args[2..]).clamp(0, 255) as u8),
        _ => {}
    }
    update_call(|_| {});
    if let Err(e) = stack::process::ensure_waitable_children() {
        return fail(
            json_requested(),
            StackError::new("exec_failed", format!("cannot establish waitable SIGCHLD disposition: {e}")),
        );
    }
    let words: Vec<String> = args.iter().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if let Some(e) = project_spelling(&words) {
        return fail(json_requested(), e);
    }
    let matches = match Cli::command().try_get_matches() {
        Ok(matches) => matches,
        Err(e) => return usage_error(e),
    };
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => return usage_error(e),
    };
    update_call(|c| c.command = matches.subcommand_name().unwrap_or_default().to_string());
    let text_only = cli.cmd.text_only();
    let code = dispatch(cli);
    // A reader that stopped early (head, grep -q) is normal. Any other error has already
    // been reported once. Preserve an unhealthy status, command failure or signal.
    let failed = out::flush().is_err_and(|e| e.kind() != std::io::ErrorKind::BrokenPipe);
    if failed && text_only && code == ExitCode::SUCCESS {
        ExitCode::from(contract::exit::ERROR)
    } else {
        code
    }
}

fn dispatch(cli: Cli) -> ExitCode {
    if let Cmd::Mcp { profile, allow_host_purge, scope } = cli.cmd {
        let policy = match mcp::Policy::new(allow_host_purge, scope.as_deref()) {
            Ok(policy) => policy,
            Err(e) => return fail(false, e),
        };
        let outcome = mcp::serve(profile, policy);
        stack::process::wait_for_deferred_shutdown();
        return match outcome {
            Ok(()) => stack::process::passed_on().map_or(ExitCode::SUCCESS, |signal| ExitCode::from(contract::child_exit(None, Some(signal.into())))),
            Err(e) => fail(false, StackError::new("io", e.to_string())),
        };
    }
    if let Cmd::Completions { shell } = &cli.cmd {
        clap_complete::generate(*shell, &mut Cli::command(), "stack", &mut out::Completions);
        return ExitCode::SUCCESS;
    }
    if let Cmd::Hook { tool } = &cli.cmd {
        out::print(format_args!("{}", stack::shell::hook(*tool)));
        return ExitCode::SUCCESS;
    }
    if let Cmd::Errors { markdown } = cli.cmd {
        if markdown {
            out::print(format_args!("{}", stack::error::registry_markdown()));
            return ExitCode::SUCCESS;
        }
        return emit(cli.json, &stack::error::registry_json(), || {
            for i in stack::error::REGISTRY {
                outln!("{:<22} {}{}", i.code, i.meaning, if i.retryable { " (retryable)" } else { "" });
                outln!("{:<22} hint: {}", "", i.hint);
            }
        });
    }
    // Without -C, the nearest stack.toml at or above the working directory. Commands then run
    // in the caller's directory, as they did before when it held stack.toml.
    let (root, discovery) = match &cli.dir {
        Some(dir) => match dir.canonicalize() {
            Ok(root) => (root, None),
            Err(e) => return fail(cli.json, StackError::new("dir_not_found", format!("{}: {e}", dir.display()))),
        },
        None => match stack::discover::from_cwd() {
            Ok(d) => (d.root.clone(), Some(d)),
            Err(e) => return fail(cli.json, StackError::new("dir_not_found", format!("working directory: {e}"))),
        },
    };
    // `exec` runs its command where it was called from when the project was found above it.
    let child_dir = discovery.as_ref().map(|d| d.from.clone()).filter(|from| *from != root);
    // Steps as they start and end, for people at a terminal only.
    let _progress = (!cli.json && !cli.quiet).then(stack::progress::Terminal::if_tty).flatten().map(stack::progress::observe);
    let single_checkout = cli.cmd.single_checkout();
    if single_checkout {
        update_call(|c| c.dir = Some(root.clone()));
    }
    let ctx = Ctx::new(root.clone());

    let result: Result<ExitCode> = match &cli.cmd {
        Cmd::Init { tools, services, detect } => stack::init::init(&root, tools, services, *detect).map(|r| {
            emit(cli.json, &r, || {
                for d in &r.detected {
                    outln!("detected {} {} = {} ({})", d.kind, d.name, d.value, d.source);
                }
                for image in &r.images {
                    let proposal = image.proposed.as_ref().map(|spec| format!("suggested {spec}")).unwrap_or_else(|| "skipped".into());
                    let replacement = image.replacement.as_ref().map(|name| format!(" ({name})")).unwrap_or_default();
                    outln!("{} {} -> {proposal}{replacement}", image.source, image.image);
                    for missing in &image.unsupported {
                        stack::diagnostic!("warning: {}: {missing}", image.image);
                    }
                }
                for warning in &r.warnings {
                    stack::diagnostic!("warning: {warning}");
                }
                outln!("wrote {}", r.path.display());
                outln!("next: {}", r.next.join(", then "));
            })
        }),
        Cmd::Compile { update, locked, reassign_ports } => ctx
            .compile(Mode::for_compile(*update, *locked), *reassign_ports)
            .map(|r| report(cli.json, &r)),
        Cmd::Inspect { all_skills } => ctx.inspect(*all_skills).map(|r| report(cli.json, &r)),
        Cmd::Skill { tool, name } => stack::skills::pinned(&ctx, tool, name.as_deref()).map(|skill| {
            emit(cli.json, &skill, || {
                stack::diagnostic!("# {} {} skill {} ({})", skill.tool, skill.version, skill.name, skill.entrypoint.display());
                out::print(format_args!("{}", skill.text));
            })
        }),
        Cmd::Up { ttl, owner_pid, timeout, reassign_ports, no_init, reinit, from_snapshot, prepared, replace_stale, labels } => ttl
            .as_deref()
            .map(parse_duration)
            .transpose()
            .and_then(|ttl_secs| {
                let timeout = startup_timeout(timeout.as_deref())?;
                Ok((ttl_secs, owner_pid.as_ref().map(stack::lease::Owner::resolve).transpose()?, timeout, stack::labels::parse_all(labels)?))
            })
            .and_then(|(ttl_secs, owner_pid, timeout, labels)| {
                let opts = session::UpOptions {
                    reassign_ports: *reassign_ports, no_init: *no_init, reinit: reinit.clone(), from_snapshot: from_snapshot.clone(),
                    prepared: *prepared, replace_stale: *replace_stale, labels, ..Default::default()
                };
                session::up_with(&ctx, LeaseOptions { ttl_secs, owner_pid, ..LeaseOptions::default() }, timeout, opts)
            })
            .map(|r| {
                emit(cli.json, &r, || {
                    for p in &r.reassigned_ports {
                        outln!("{:<12} port {} -> {} (reassigned: another program held {})", p.service, p.old, p.new, p.old);
                    }
                    for c in &r.checks {
                        outln!("{:<12} port {:<5}  {}", c.service, c.port_label(), identity_label(c.identity));
                        print_endpoints(c);
                    }
                    if let Some(detail) = r.prepared() {
                        outln!("prepared     {} {}", detail["outcome"].as_str().unwrap_or_default(), detail["snapshot"].as_str().unwrap_or_default());
                    }
                    for (service, o) in &r.init {
                        let ran = if o.ran.is_empty() { String::new() } else { format!(" (ran {})", o.ran.join(", ")) };
                        outln!("{service:<12} init {}{ran}", o.status);
                    }
                    outln!("session {}", r.session.id);
                    for w in &r.warnings {
                        stack::diagnostic!("warning: {w}");
                    }
                })
            }),
        Cmd::Install => session::install(&ctx).map(|r| {
            emit(cli.json, &r, || {
                for v in &r.versions {
                    outln!("{:<12} {}", v.name, v.resolved.as_deref().unwrap_or("-"));
                }
                if let Some(detail) = r.steps.iter().find(|s| s["step"] == "install").map(|s| &s["detail"]) {
                    let names = |key: &str| detail[key].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
                    // A line for each kind of install that ran; an empty one says nothing.
                    for (label, key) in [("installed (store)", "installed"), ("cached (store)", "cached")] {
                        let names = names(key);
                        if !names.is_empty() {
                            outln!("{label}: {names}");
                        }
                    }
                    if let Some(templates) = detail["postgres_template"].as_object() {
                        for (service, t) in templates {
                            let status = t["status"].as_str().unwrap_or_default();
                            match t["reason"].as_str() {
                                Some(why) => outln!("{service:<12} postgres template {status}: {why}"),
                                None => outln!("{service:<12} postgres template {status}"),
                            }
                        }
                    }
                }
                outln!("installed; nothing started");
                for w in &r.warnings {
                    stack::diagnostic!("warning: {w}");
                }
            })
        }),
        Cmd::Logs { services, tail, since_start, since, grep, ignore_case, follow, cursor, project, labels } => fleet_filter(&root, project.as_ref(), labels, false).and_then(|fleet| logs(
            &ctx,
            cli.json,
            stack::logs::Query {
                services: services.clone(),
                tail: *tail as usize,
                since_start: *since_start,
                since_secs: None,
                grep: grep.clone(),
                ignore_case: *ignore_case,
                cursor: cursor.as_deref().map(stack::logs::Cursor::parse).transpose()?,
            },
            since.as_deref(),
            *follow,
            &fleet,
        )),
        Cmd::Restart { services, changed, timeout } => startup_timeout(timeout.as_deref())
            .and_then(|timeout| if *changed { session::restart_changed(&ctx, timeout) } else { session::restart(&ctx, services, timeout) })
            .map(|r| {
                emit(cli.json, &r, || {
                    for c in &r.checks {
                        let note = if r.restarted.contains(&c.service) { "restarted" } else { "" };
                        outln!("{}", format!("{:<12} port {:<5}  {:<18} {note}", c.service, c.port_label(), identity_label(c.identity)).trim_end());
                        print_endpoints(c);
                    }
                    outln!("session {}", r.session.id);
                })
            }),
        Cmd::Status { project, all, labels } if !single_checkout => fleet_filter(&root, project.as_ref(), labels, *all)
            .and_then(|fleet| stack::fleet::status(&ctx, &fleet))
            .map(|r| {
                let code = emit(cli.json, &r, || stack::fleet::print_fleet_status(&r));
                if r.passed { code } else { ExitCode::from(contract::exit::UNHEALTHY) }
            }),
        Cmd::Status { .. } => session::status(&ctx).map(|r| {
            // A checkout with nothing of it started (never, or since a confirmed `down`) is not
            // a failed check: `started: false` says so. See `contract::passed`.
            let passed = r.healthy || !r.started;
            let code = emit(cli.json, &r, || {
                match &r.session {
                    _ if !r.started => outln!("not started; run `stack up`"),
                    Some(s) => outln!("session {}{}", s.id, if r.stale { " (stale: compiled configuration changed)" } else { "" }),
                    None => outln!("no session"),
                }
                if let Some(why) = &r.lease_expired {
                    outln!("lease: {why}");
                } else if let Some(line) = r.lease.line() {
                    outln!("lease: {line}");
                }
                for c in &r.checks {
                    match &c.reason {
                        None => {
                            outln!("{:<12} ready  port {}  {}", c.service, c.port_label(), identity_label(c.identity));
                            print_endpoints(c);
                        }
                        // Not started, a service is only worth a line when there is more to it
                        // than that (another program on its port, say).
                        Some(_) if !r.started => {
                            if let Some(note) = session::beyond_not_launched(c) {
                                outln!("{:<12} {note}", c.service);
                            }
                        }
                        Some(reason) => {
                            outln!("{:<12} NOT READY  {reason}", c.service);
                            if !c.withheld.is_empty() {
                                outln!("{:<12}   withheld from commands: {}", "", c.withheld.join(", "));
                            }
                        }
                    }
                }
                for (service, state) in r.init.iter().filter(|(_, s)| **s != stack::init_tasks::InitState::None) {
                    outln!("{service:<12} init {state}");
                }
                for c in &r.commands {
                    let pid = c.pid.map_or_else(|| "starting".to_string(), |p| format!("pid {p}"));
                    let running = c.running_secs.map(|s| format!("  running {s}s")).unwrap_or_default();
                    outln!("{:<12} {pid}  {} ({}){running}", "command", c.program, c.started_by);
                }
                if let Some(why) = &r.commands_error {
                    outln!("{:<12} unknown: {why}", "command");
                }
                for what in &r.found {
                    outln!("{:<12} {what}", "found");
                }
                for what in &r.other_checkout {
                    outln!("{:<12} {what}", "other");
                }
                warn_changed(&r.checks);
            });
            if passed { code } else { ExitCode::from(contract::exit::UNHEALTHY) }
        }),
        Cmd::Exec { require, require_all, timeout, secret, up, ttl, install, clean_env, cmd } => {
            let req = if *require_all {
                Require::All
            } else if require.is_empty() {
                Require::Nothing
            } else {
                Require::Only(require.clone())
            };
            prepare(*up, ttl.as_deref(), *install, *clean_env).and_then(|prepare| {
                run_command(&ctx, cli.json, timeout.as_deref(), |captured| {
                    prepare.exec(&ctx, cmd, &req, &Grant { keys: secret.clone(), captured, refuse_store: false }).map(|mut plan| {
                        plan.dir = child_dir.clone();
                        plan
                    })
                })
            })
        }
        Cmd::Run { task, timeout, up, ttl, clean_env, prepared, replace_stale } => prepare(*up, ttl.as_deref(), false, *clean_env).and_then(|mut prepare| {
            prepare.prepared = *prepared;
            prepare.replace_stale = *replace_stale;
            let (task, args) = task_and_args(task);
            run_command(&ctx, cli.json, timeout.as_deref(), |captured| {
                prepare.task(&ctx, task, args, captured)
            })
        }),
        Cmd::Down { keep_supervisor, purge, project, labels, .. } if !single_checkout => fleet_filter(&root, project.as_ref(), labels, false)
            .and_then(|fleet| stack::fleet::down(&ctx, &fleet, !*keep_supervisor, *purge))
            .map(|r| {
                let code = emit(cli.json, &r, || stack::fleet::print_fleet_down(&r));
                if r.failed == 0 { code } else { ExitCode::from(contract::exit::UNHEALTHY) }
            }),
        Cmd::Down { keep_supervisor, stop_supervisor: _, purge, forget_unrecorded, .. } => session::down_forgetting(&ctx, !*keep_supervisor, *purge, *forget_unrecorded).map(|r| {
            emit(cli.json, &r, || {
                if r.forgotten_unrecorded > 0 {
                    outln!("forgot {} unrecorded command(s)", r.forgotten_unrecorded);
                }
                outln!("stopped {} service(s); confirmed", r.stopped.len());
                for w in &r.warnings {
                    stack::diagnostic!("warning: {w}");
                }
                for record in &r.removed_unreadable {
                    outln!("removed unreadable session record {}", record.display());
                }
                if let Some(checked) = &r.recovery_checked {
                    outln!("checked: {checked}");
                }
                if let Some(p) = &r.purge {
                    for d in &p.data {
                        outln!("{} {}: {}", if d.kept { "kept" } else { "data" }, d.service, d.outcome);
                    }
                    if p.data.is_empty() {
                        outln!("no service data recorded for this checkout");
                    }
                    let ports: Vec<String> = p.released_ports.iter().map(|r| format!("{} {}", r["service"].as_str().unwrap_or_default(), r["port"])).collect();
                    if !ports.is_empty() {
                        outln!("released ports: {}", ports.join(", "));
                    }
                    if p.released_identities > 0 {
                        outln!("released {} identity token(s)", p.released_identities);
                    }
                }
                if let Some(supervisor) = &r.supervisor {
                    match (supervisor["stopped"].as_bool(), supervisor["reason"].as_str()) {
                        (Some(true), Some(_)) => outln!("supervisor not running"),
                        (Some(true), None) => outln!("supervisor stopped"),
                        (_, Some(reason)) => outln!("supervisor kept: {reason}"),
                        _ => {}
                    }
                }
                for c in &r.conflicts {
                    outln!("note: port {} reserved for {} is held by another program{}", c.port, c.service,
                        c.holder.as_ref().map(|h| format!(" (pid {} {})", h.pid, h.command)).unwrap_or_default());
                }
            })
        }),
        Cmd::Renew { ttl } => ttl
            .as_deref()
            .map(parse_duration)
            .transpose()
            .and_then(|ttl_secs| session::renew_with(&ctx, ttl_secs))
            .map(|s| emit(cli.json, &s, || outln!("renewed session {}", s.id))),
        Cmd::Gc { watch: true, interval, max_passes, reclaim_data, stop_orphans, .. } => {
            gc_watch(&ctx.state, cli.json, interval.as_deref(), *max_passes, *reclaim_data, *stop_orphans)
        }
        Cmd::Gc { dry_run: true, reclaim_data, .. } => session::gc_plan_in(&ctx.state, &ctx.data, *reclaim_data).map(|r| emit(cli.json, &r, || print_gc_plan(&r))),
        Cmd::Gc { reclaim_data, stop_orphans, .. } => session::gc_checked_in(&ctx.state, &ctx.data, *reclaim_data, *stop_orphans).map(|r| {
            emit(cli.json, &r, || {
                print_gc_entries(&r.entries);
                let store_said = r.store.as_ref().is_some_and(print_store_gc);
                if r.entries.is_empty() && !store_said {
                    outln!("nothing to reclaim");
                }
            })
        }),
        Cmd::Ps { no_size, project, state, labels, worktrees } => stack::labels::parse_all(labels)
            .and_then(|labels| {
                let opts = stack::fleet::PsOptions {
                    project: project_dir(&root, project.as_ref())?,
                    state: state.clone(),
                    labels,
                    worktrees: *worktrees,
                    cwd: Some(root.clone()),
                };
                stack::fleet::ps_with(&ctx.state, !*no_size, &opts)
            })
            .map(|r| emit(cli.json, &r, || stack::fleet::print_ps(&r))),
        Cmd::Mv { old, new } => std::env::current_dir()
            .map_err(|e| StackError::new("io", format!("current directory: {e}")))
            .and_then(|cwd| stack::fleet::mv(&ctx.state, &cwd, old, new))
            .map(|r| emit(cli.json, &r, || stack::fleet::print_mv(&r))),
        Cmd::Publish { bundle, target, force } => publish(bundle, target, *force).map(|r| {
            emit(cli.json, &r, || outln!("published {}\nuse: bundle = \"{}\"", r["digest"], r["pinned"].as_str().unwrap_or_default()))
        }),
        Cmd::Setup { gc_agent: true, print, remove, enable, .. } => gc_agent(cli.json, *print, *remove, *enable),
        Cmd::Setup { force, .. } => stack::setup::run(*force).map(|r| emit(cli.json, &r, || outln!("{}", r.detail))),
        Cmd::Env { shell } if cli.json && shell.is_some() => Err(stack::shell::json_conflict()),
        Cmd::Env { shell } => stack::shell::plan(&ctx).map(|r| {
            emit(cli.json, &r, || {
                for w in &r.withheld {
                    stack::diagnostic!("stack: not verified: {} ({}); withheld: {}", w.service, w.reason.as_deref().unwrap_or("unknown"),
                        if w.vars.is_empty() { "nothing".to_string() } else { w.vars.join(", ") });
                }
                out::print(format_args!("{}", stack::shell::render(&r, shell.unwrap_or_else(stack::shell::default_shell))));
            })
        }),
        Cmd::Hook { .. } | Cmd::Completions { .. } => unreachable!("handled above"),
        Cmd::Doctor => stack::doctor::run(&ctx).map(|checks| {
            emit(cli.json, &checks, || {
                for c in &checks {
                    outln!("ok    {:<13} {}", c.name, c.detail);
                }
            })
        }),
        Cmd::Mcp { .. } | Cmd::Errors { .. } => unreachable!("handled above"),
        Cmd::Snapshot { action } => snapshot(&ctx, cli.json, action),
        Cmd::Secrets { action } => secrets(&ctx, cli.json, action),
    };
    // Without -C, a missing stack.toml says where the search looked.
    let result = result.map_err(|e| match &discovery {
        Some(d) => d.explain(e),
        None => e,
    });
    stack::process::wait_for_deferred_shutdown();
    match result {
        Ok(code) => code,
        // `fail` gives `timed_out` 124, like `timeout(1)` and `exec --timeout`.
        // A start the caller's signal cancelled ends as that signal would have ended it.
        Err(e) if e.code == "cancelled" => {
            let signal = stack::process::passed_on().unwrap_or(15);
            // Reported like any failure, but the exit status is the signal's, not the error's.
            report_failure(cli.json, &e);
            ExitCode::from(contract::child_exit(None, Some(signal.into())))
        }
        // Like an argument error clap rejects: the same code, a hint, and exit 2.
        Err(e) if e.code == "usage" => {
            let help = format!("run `stack {} --help` for usage", subcommand());
            fail(cli.json, stack::error::with_usage_hint(e, &help))
        }
        Err(e) => fail(cli.json, e),
    }
}

/// `stack run`'s words: the task's name and the arguments it is given. One `--` right after the
/// name only separates them, as it did when clap parsed it; any other is the task's.
fn task_and_args(words: &[String]) -> (&str, &[String]) {
    let (task, rest) = words.split_first().map_or(("", &[][..]), |(t, rest)| (t.as_str(), rest));
    (task, rest.strip_prefix(&["--".to_string()][..]).unwrap_or(rest))
}

/// The subcommand's name, as clap parsed the arguments it already accepted.
fn subcommand() -> String {
    call().command
}

/// `--up`, `--ttl` and `--install` of `exec` and `run`, checked before anything runs.
fn prepare(up: bool, ttl: Option<&str>, install: bool, clean_env: bool) -> Result<session::Prepare> {
    let ttl_secs = ttl.map(parse_duration).transpose()?;
    Ok(session::Prepare { up, ttl_secs, install, clean_env, ..Default::default() })
}

/// `--project[=PATH]`: the project directory (the checkout's own without a path), canonicalized
/// and resolved upward to its nearest `stack.toml` up to the Git worktree root.
fn project_dir(root: &Path, project: Option<&Option<PathBuf>>) -> Result<Option<PathBuf>> {
    match project {
        None => Ok(None),
        Some(None) => Ok(Some(root.to_path_buf())),
        Some(Some(path)) => {
            let canonical = path.canonicalize().map_err(|e| {
                StackError::new("dir_not_found", format!("--project {}: {e}", path.display()))
                    .hint("pass --project=PATH with the path of an existing checkout of the project")
            })?;
            let home = std::env::var_os("HOME").map(PathBuf::from).and_then(|h| h.canonicalize().ok());
            Ok(Some(stack::discover::find(&canonical, home.as_deref()).root))
        }
    }
}

/// The fleet selection of `status`, `logs` and `down`: `--project[=PATH]`, `--label` and `--all`.
fn fleet_filter(root: &Path, project: Option<&Option<PathBuf>>, labels: &[String], all: bool) -> Result<stack::fleet::FleetFilter> {
    Ok(stack::fleet::FleetFilter { project: project_dir(root, project)?, labels: stack::labels::parse_all(labels)?, all })
}

/// `--owner-pid`: a process ID or `ancestor:<name>`, checked as an argument (exit 2).
fn owner_arg(value: &str) -> std::result::Result<stack::lease::Owner, String> {
    stack::lease::Owner::parse(value).map_err(|e| e.message)
}

/// `stack logs`: one service as before, several (every one when none is named) with each line
/// prefixed by its service, or following until interrupted.
fn logs(ctx: &Ctx, as_json: bool, mut q: stack::logs::Query, since: Option<&str>, follow: bool, fleet: &stack::fleet::FleetFilter) -> Result<ExitCode> {
    q.since_secs = since.map(parse_duration).transpose()?;
    if fleet.active() {
        let r = stack::fleet::logs(ctx, fleet, &q)?;
        return Ok(emit(as_json, &r, || {
            let _ = stack::fleet::print_fleet_logs(&r);
        }));
    }
    if follow {
        if as_json {
            return Err(StackError::new("usage", "--follow cannot be combined with --json")
                .hint("run `stack logs --json --cursor <cursor>` repeatedly, passing back the `cursor` each result gives, or `stack logs --follow` without --json"));
        }
        return stack::logs::follow(ctx, &q, Duration::from_secs(1)).map(|()| ExitCode::SUCCESS);
    }
    Ok(match stack::logs::fetch(ctx, &q)? {
        stack::logs::Logs::One(r) => emit(as_json, &r, || {
            // On stderr, so the lines themselves stay pipeable.
            if let (Some(at), false) = (r.started_at, r.since_start) {
                stack::diagnostic!("# current {} process started {}s ago; --since-start shows only its output",
                    r.service, stack::state::now().saturating_sub(at));
            }
            let _ = stack::logs::print_lines(&r.service, None, &r.lines);
        }),
        stack::logs::Logs::Many(m) => emit(as_json, &m, || {
            let width = m.services.keys().chain(m.errors.keys()).map(String::len).max().unwrap_or(0);
            for (name, e) in &m.errors {
                stack::diagnostic!("# {name}: error[{}]: {}", e.code, e.message);
            }
            for (name, r) in &m.services {
                let _ = stack::logs::print_lines(name, Some(width), &r.lines);
            }
        }),
    })
}

/// `stack setup --gc-agent`: print, write or remove the agent under `$HOME`.
fn gc_agent(as_json: bool, print: bool, remove: bool, enable: bool) -> Result<ExitCode> {
    use stack::gc_agent::Action;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .ok_or_else(|| StackError::new("usage", "HOME is not set to an absolute path").hint("set HOME, then run `stack setup --gc-agent` again"))?;
    let action = if print { Action::Print } else if remove { Action::Remove } else { Action::Write };
    // With --json, stdout is the result line's alone: what launchctl or systemctl prints there is dropped.
    let r = stack::gc_agent::run(action, enable, &home, as_json)?;
    Ok(emit(as_json, &r, || match action {
        Action::Print => out::print(format_args!("{}", r.content.as_deref().unwrap_or_default())),
        Action::Remove => {
            outln!("{} {}", if r.removed { "removed" } else { "nothing to remove at" }, r.path.display());
            if r.ran {
                outln!("unloaded with: {}", r.command);
            } else {
                outln!("if it was loaded, unload it with:\n  {}", r.command);
            }
        }
        Action::Write => {
            outln!("wrote {}", r.path.display());
            if r.ran {
                outln!("loaded with: {}", r.command);
            } else {
                outln!("load it with:\n  {}", r.command);
            }
        }
    }))
}

/// `stack secrets`: names in, names out. Values come from a file or stdin and go only to the
/// store; nothing here prints one.
fn secrets(ctx: &Ctx, as_json: bool, action: &SecretsCmd) -> Result<ExitCode> {
    use stack::secrets::store;
    if !ctx.root.join(stack::manifest::PROJECT_FILE).is_file() {
        return Err(StackError::new("manifest_missing", format!("no {} in {}", stack::manifest::PROJECT_FILE, ctx.root.display())));
    }
    let (state, root) = (&ctx.state, &ctx.root);
    match action {
        SecretsCmd::Import { path } => {
            let bytes = read_import(path)?;
            store::import(state, root, &bytes).map(|r| {
                emit(as_json, &r, || {
                    outln!("imported {} key(s) into {}: {} added, {} updated, {} unchanged", r.keys.len(), r.store.display(), r.added, r.updated, r.unchanged);
                    for k in &r.keys {
                        outln!("  {k}");
                    }
                })
            })
        }
        SecretsCmd::Set { name } => {
            store::check_name(name)?;
            let value = read_secret_value()?;
            store::set(state, root, name, value).map(|r| {
                let verb = match r.change {
                    store::Change::Added => "added",
                    store::Change::Updated => "updated",
                    store::Change::Unchanged => "unchanged",
                };
                emit(as_json, &r, || outln!("{} {verb} in {}", r.key, r.store.display()))
            })
        }
        SecretsCmd::List => store::list(state, root).map(|r| {
            emit(as_json, &r, || {
                for k in &r.keys {
                    outln!("{k}");
                }
            })
        }),
        SecretsCmd::Rm { name } => store::rm(state, root, name).map(|r| emit(as_json, &r, || outln!("removed {}", r.key))),
    }
}

/// Management commands never prompt or change terminal settings.
fn read_secret_input(reader: impl std::io::Read + std::io::IsTerminal, limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    if reader.is_terminal() {
        return Err(StackError::new("usage", "stack secrets refuses terminal input")
            .hint("pipe or redirect stdin from a password manager, or use `stack secrets import <file>`"));
    }
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)
        .map_err(|e| StackError::new("io", format!("cannot read secret input: {}", e.kind())))?;
    Ok(bytes)
}

fn read_secret_value() -> Result<String> {
    // Allow room for CRLF. An extra byte always leaves an oversized value after stripping.
    let mut bytes = read_secret_input(std::io::stdin().lock(), stack::secrets::dotenv::MAX_VALUE + 2)?;
    if bytes.ends_with(b"\r\n") {
        bytes.truncate(bytes.len() - 2);
    } else if bytes.ends_with(b"\n") {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|_| StackError::new("secret_import_invalid", "the value is not valid UTF-8"))
}

/// A dotenv file's bytes, at most the import limit plus one byte to detect overflow.
fn read_import(path: &Path) -> Result<Vec<u8>> {
    let limit = stack::secrets::dotenv::MAX_INPUT;
    if path == Path::new("-") {
        return read_secret_input(std::io::stdin().lock(), limit);
    }
    use std::os::unix::fs::OpenOptionsExt;
    let failed = |e: std::io::Error| StackError::new("io", format!("cannot open the dotenv file: {}", e.kind()));
    let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY).open(path).map_err(failed)?;
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(StackError::new("usage", "expected a regular dotenv file or - for piped stdin"));
    }
    read_secret_input(file, limit)
}

fn snapshot(ctx: &Ctx, as_json: bool, action: &SnapshotCmd) -> Result<ExitCode> {
    use stack::snapshot;
    let steps = |r: &snapshot::SnapshotReport, verb: &str| {
        outln!("{verb} snapshot {} ({})", r.name, r.services.join(", "));
        if !r.restarted.is_empty() {
            outln!("restarted and verified {}", r.restarted.join(", "));
        }
        for w in &r.warnings {
            stack::diagnostic!("warning: {w}");
        }
    };
    match action {
        SnapshotCmd::Save { name, services, force, packed } => {
            let save = if *packed { snapshot::save_packed } else { snapshot::save };
            save(ctx, name, services, *force).map(|r| emit(as_json, &r, || steps(&r, "saved")))
        }
        SnapshotCmd::Restore { name } => snapshot::restore(ctx, name).map(|r| emit(as_json, &r, || steps(&r, "restored"))),
        SnapshotCmd::List => snapshot::list(ctx).map(|r| {
            emit(as_json, &r, || {
                for m in &r.snapshots {
                    let services: Vec<String> = m.services.iter().map(|(n, s)| format!("{n} {} {} init {}", s.preset, s.version, s.init)).collect();
                    outln!("{:<20} {}  from {}", m.name, services.join("; "), m.source.display());
                }
                if r.snapshots.is_empty() {
                    outln!("no snapshots for this project");
                }
            })
        }),
        SnapshotCmd::Rm { name } => snapshot::rm(ctx, name).map(|r| emit(as_json, &r, || outln!("removed snapshot {name}"))),
    }
}

/// `--timeout` of `up` and `restart`: at least one second, 10 minutes when omitted.
fn startup_timeout(timeout: Option<&str>) -> Result<Duration> {
    match timeout.map(parse_duration).transpose()? {
        None => Ok(session::DEFAULT_STARTUP_TIMEOUT),
        Some(0) => Err(StackError::new("usage", "--timeout must be at least 1s")),
        Some(secs) => Ok(Duration::from_secs(secs)),
    }
}

fn print_gc_plan(plan: &session::GcDryRun) {
    for p in &plan.would_reclaim {
        let busy = if p.busy { ", busy: a command is running" } else { "" };
        outln!("{}: {} (would {}{busy})", p.project.display(), p.reason, p.action.replace('_', " "));
        for s in &p.services {
            let pid = s.pid.map(|pid| format!(" pid {pid}{}", if s.pid_alive == Some(true) { " (alive)" } else { "" })).unwrap_or_default();
            outln!("  {} port {}{pid}", s.service, s.port);
        }
    }
    for u in &plan.unreadable {
        outln!("{}: {} (left alone; run `stack down` in it)", u.project.display(), u.reason);
    }
    for u in &plan.unavailable {
        outln!("{}: checkout unavailable: {} (left alone)", u.project.display(), u.reason);
    }
    for d in &plan.deleted_checkouts {
        let after = if d.after_session { " (once its session is reclaimed)" } else { "" };
        outln!("{}: deleted checkout{after}", d.project.display());
        for p in &d.ports {
            outln!("  {} port {} would be released", p.service, p.port);
        }
        for data in &d.data {
            let what = if data.action == "remove_if_safe" { "would be removed if safe" } else { "would be reported and kept" };
            outln!("  {} data {} {what}", data.service, data.dir.display());
        }
    }
    for t in &plan.templates {
        outln!("{}: Postgres template, {} MB, a pass would try to remove it: {}", t.dir.display(), t.bytes / 1_000_000, t.reason);
    }
    for w in &plan.warnings {
        stack::diagnostic!("warning: {w}");
    }
    let store_said = plan.store.as_ref().is_some_and(print_store_gc);
    if plan.would_reclaim.is_empty() && plan.deleted_checkouts.is_empty() && plan.unreadable.is_empty() && plan.unavailable.is_empty() && plan.templates.is_empty() && !store_said {
        outln!("nothing to reclaim");
    }
}

/// Prints what `stack gc` did with Stack's store (or would do); whether it printed a line on
/// stdout.
fn print_store_gc(store: &session::StoreGc) -> bool {
    let verb = if store.dry_run { "would remove" } else { "removed" };
    for entry in &store.removed {
        outln!("store: {verb} {entry}");
    }
    if let Some(why) = &store.held_back {
        outln!("store: nothing removed: {why}");
    }
    for w in &store.warnings {
        stack::diagnostic!("warning: store: {w}");
    }
    !store.removed.is_empty() || store.held_back.is_some()
}

fn print_gc(entries: &[session::GcEntry]) {
    print_gc_entries(entries);
    if entries.is_empty() {
        outln!("nothing to reclaim");
    }
}

fn print_gc_entries(entries: &[session::GcEntry]) {
    for e in entries {
        let outcome = if e.left_alone {
            "left alone"
        } else if e.stopped {
            "stopped"
        } else {
            "not stopped"
        };
        outln!("{}: {} ({outcome})", e.project.display(), e.reason);
        if let Some(error) = &e.error {
            outln!("  {error}");
        }
        for service in &e.services {
            if let Some(outcome) = &service.outcome {
                outln!("  {}: {outcome}", service.service);
            }
        }
    }
}

/// Foreground periodic collection. Each pass is reported as it completes (one JSON object per
/// line with --json). A failing pass is reported and retried at the next interval; the exit
/// code after --max-passes reflects the last pass. With --json, a pass whose line cannot be
/// written ends the watch with exit 70.
fn gc_watch(state: &Path, as_json: bool, interval: Option<&str>, max_passes: Option<u64>, reclaim_data: bool, stop_orphans: bool) -> Result<ExitCode> {
    let interval = interval.map(parse_duration).transpose()?.unwrap_or(60);
    if interval == 0 {
        return Err(StackError::new("usage", "--interval must be at least 1s"));
    }
    let mut pass = 0u64;
    loop {
        pass += 1;
        let mut this = call();
        this.started = std::time::Instant::now();
        let result = session::gc_checked(state, reclaim_data, stop_orphans);
        let ok = result.is_ok();
        if as_json {
            let line = match &result {
                Ok(entries) => this.success(json!({ "pass": pass, "at": stack::state::now(), "reclaimed": entries })),
                Err(e) => {
                    let mut line = this.failure(e);
                    line["pass"] = json!(pass);
                    line["at"] = json!(stack::state::now());
                    line
                }
            };
            // The consumer is gone, or cannot take the line: stop here, with no further pass.
            if !result_line(&line) {
                return Ok(ExitCode::from(contract::exit::ERROR));
            }
        } else {
            match &result {
                Ok(entries) if entries.is_empty() => {}
                Ok(entries) => print_gc(entries),
                Err(e) => print_error(e),
            }
            let _ = out::flush();
        }
        if max_passes.is_some_and(|max| pass >= max) {
            return Ok(if ok { ExitCode::SUCCESS } else { ExitCode::from(contract::exit::ERROR) });
        }
        std::thread::sleep(Duration::from_secs(interval));
    }
}

fn emit<T: Serialize>(as_json: bool, value: &T, human: impl FnOnce()) -> ExitCode {
    if as_json {
        if !result_line(&call().success(serde_json::to_value(value).expect("results serialize"))) {
            return ExitCode::from(contract::exit::ERROR);
        }
    } else {
        human();
    }
    ExitCode::SUCCESS
}

/// A verified service's addresses under its line, as commands get them with credentials masked.
fn print_endpoints(c: &session::Check) {
    for line in c.endpoint_lines() {
        outln!("{:<12}   {line}", "");
    }
}

fn identity_label(identity: Option<session::Identity>) -> &'static str {
    match identity {
        Some(session::Identity::Instance) => "verified instance",
        Some(session::Identity::Liveness) => "liveness only",
        None => "-",
    }
}

fn report(as_json: bool, r: &Report) -> ExitCode {
    emit(as_json, r, || {
        for b in &r.bundles {
            let pin = b
                .commit
                .as_deref()
                .or(b.digest.as_deref())
                .map(|c| &c[..19.min(c.len())])
                .unwrap_or("local");
            outln!("bundle {} @ {pin}  ({})", b.name, b.source);
            if let Some(from) = &b.moved_from {
                outln!("  moved from {}", &from[..19.min(from.len())]);
            }
        }
        let s = &r.stack;
        // Counts what is listed below, including the supervisor tool stack adds for services.
        let tools = r.versions.iter().filter(|v| v.kind == "tool").count().max(s.tools.len());
        outln!("{tools} tools, {} env, {} services, {} tasks", s.env.len(), s.services.len(), s.tasks.len());
        for v in &r.versions {
            let resolved = v.resolved.as_deref().unwrap_or("(not locked yet)");
            let moved = v.moved_from.as_deref().map(|m| format!("  (moved from {m})")).unwrap_or_default();
            outln!("{} {} {} -> {resolved}{moved}", v.kind, v.name, v.requested);
        }
        // Custom services have no release to resolve; list them too.
        for (name, entry) in &s.services {
            if let Some(transport) = r.security.transport(&entry.value) {
                println!("service {name}: {transport}");
            }
            if !r.versions.iter().any(|v| v.kind == "service" && v.name == *name) {
                let kind = if entry.value.preset.is_some() { "preset" } else { "custom" };
                outln!("service {name} ({kind}, {})", entry.origin);
            }
        }
        for (name, port) in &r.ports {
            outln!("port {name} = {port}");
        }
        for (name, e) in &r.init {
            outln!("init {name} = [{}] ({})", e.value.join(", "), e.origin);
        }
        for o in &s.overrides {
            let replaced = if o.replaced.is_empty() { "nothing".into() } else { o.replaced.join(", ") };
            outln!("override {}.{} (replaced: {replaced})", o.kind, o.key);
        }
        for (list, label) in [(&r.skills, "skill"), (&r.provider_skills, "provider skill")] {
            for k in list.iter().flatten() {
                let at = k.version.as_deref().map(|v| format!("@{v}")).unwrap_or_default();
                let status = serde_json::to_value(k.status).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
                match (&k.name, &k.entrypoint) {
                    (Some(name), Some(entry)) if k.status == stack::skills::Status::Available => {
                        outln!("{label} {}{at} {name}: {}", k.tool, entry.display())
                    }
                    _ => outln!("{label} {}{at} {status}{}", k.tool, k.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()),
                }
            }
        }
        for w in &r.warnings {
            stack::diagnostic!("warning: {w}");
        }
        if r.written {
            outln!("wrote {}", r.output.display());
        }
    })
}

/// `plan` is told whether output is captured.
fn run_command(
    ctx: &Ctx,
    as_json: bool,
    timeout: Option<&str>,
    plan: impl FnOnce(bool) -> Result<session::ExecPlan>,
) -> Result<ExitCode> {
    let timeout = timeout.map(parse_duration).transpose()?.map(Duration::from_secs);
    // Captured output is redacted, so values too short to redact are refused there; on the
    // plain CLI only managed endpoint passwords are filtered. The timeout covers planning too, and the
    // command gets what is left of it while the deadline scope lives.
    let (plan, _deadline) = session::plan_within(timeout, "raise --timeout", || plan(as_json))?;
    for warning in &plan.init_warnings {
        note(format_args!("stack: warning: {warning}"));
    }
    if as_json {
        exec_json(ctx, plan, timeout)
    } else {
        exec(ctx, plan, timeout)
    }
}

/// Set by the first JSON result that could not be written. Nothing is written to stdout after it.
static RESULT_UNDELIVERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Write one JSON result line to stdout (see [`write_fd`]), saying on stderr (best effort, never
/// panicking) why it could not be written. False then: a call that otherwise succeeded must exit
/// 70, not 0; one that already failed keeps its own code. The object and its newline are one
/// buffer, so a failure leaves an unterminated prefix at most (every byte but the newline, at
/// worst, which parses: readers must take only a terminated line), never a second line.
fn result_line(value: &serde_json::Value) -> bool {
    result_line_to(libc::STDOUT_FILENO, value)
}

/// [`result_line`] on `fd` (stdout, but for a test).
fn result_line_to(fd: std::os::fd::RawFd, value: &serde_json::Value) -> bool {
    use std::sync::atomic::Ordering;
    if RESULT_UNDELIVERED.load(Ordering::Relaxed) {
        return false;
    }
    match write_fd(fd, format!("{value}\n").as_bytes()) {
        Ok(()) => true,
        Err(e) => {
            RESULT_UNDELIVERED.store(true, Ordering::Relaxed);
            note(format_args!("error[io]: cannot write the JSON result to stdout: {e}"));
            false
        }
    }
}

/// Unverified services, one line per distinct reason.
fn warn_unverified(checks: &[session::Check]) {
    let mut reasons: Vec<(&str, Vec<&str>, Vec<&str>)> = Vec::new();
    for c in checks.iter().filter(|c| !c.ready) {
        let reason = c.reason.as_deref().unwrap_or("unknown");
        let i = reasons.iter().position(|(r, _, _)| *r == reason).unwrap_or_else(|| {
            reasons.push((reason, Vec::new(), Vec::new()));
            reasons.len() - 1
        });
        reasons[i].1.push(&c.service);
        reasons[i].2.extend(c.withheld.iter().map(String::as_str));
    }
    for (reason, services, withheld) in reasons {
        let withheld = if withheld.is_empty() { "nothing".into() } else { withheld.join(", ") };
        note(format_args!("stack: not verified: {} ({reason}); withheld: {withheld}", services.join(", ")));
    }
}

/// Services whose watched files changed after they started.
fn warn_changed(checks: &[session::Check]) {
    for c in checks.iter().filter(|c| c.watch_incomplete) {
        note(format_args!("stack: {}'s watch paths hold too many entries to check them all; narrow `watch`", c.service));
    }
    for c in checks.iter().filter(|c| !c.changed_since_start.is_empty()) {
        note(format_args!(
            "stack: {} changed after {} started; run `stack restart {}` to load it",
            c.changed_since_start.join(", "),
            c.service,
            c.service
        ));
    }
}

fn exec(ctx: &Ctx, plan: session::ExecPlan, timeout: Option<Duration>) -> Result<ExitCode> {
    for step in &plan.prepared {
        match step["step"].as_str() {
            Some("up") => note(format_args!("stack: ran `stack up` first ({})", step["reason"].as_str().unwrap_or("unknown"))),
            Some("install") => note(format_args!("stack: installed missing pins first: {}", step["missing"])),
            _ => {}
        }
    }
    warn_unverified(&plan.checks);
    warn_changed(&plan.checks);
    for warning in &plan.secret_warnings {
        note(format_args!("stack: {warning}"));
    }
    let start_error = |e: std::io::Error| run::exec_failed(&plan.program, "start", e);
    // A warning above can block on stderr past the deadline: launch nothing then.
    if let Some(timeout) = timeout.filter(|_| stack::process::expired()) {
        return Err(session::not_started(timeout, "raise --timeout"));
    }
    let _recorded = plan.record_spawn();
    let code = match timeout {
        None => {
            // Like a shell: a command ended by a signal reports 128 + its number.
            use std::os::unix::process::ExitStatusExt;
            let status = plan.start_cli(&ctx.root, None, |command, _| stack::process::run_attached(command))?.map_err(start_error)?;
            status.code().or_else(|| status.signal().map(|s| 128 + s))
        }
        Some(timeout) => {
            // What planning left of the timeout, spent from before the spawn.
            let run = plan
                .start_cli(&ctx.root, Some(timeout), |command, left| stack::process::run_with_deadline(command, left.unwrap_or_default()))?
                .map_err(start_error)?;
            if run.timed_out {
                note(format_args!("stack: {}", run::timed_out_message(timeout, &run.cleanup)));
                if let Some(reap_err) = &run.reap_error {
                    if !run.cleanup.unconfirmed_summary().is_some_and(|s| s.contains(reap_err)) {
                        note(format_args!("stack: child reap failed ({reap_err})"));
                    }
                }
                return Ok(ExitCode::from(contract::exit::TIMED_OUT));
            }
            if !run.cleanup.confirmed() {
                note(format_args!("stack: {}", run::unconfirmed_cleanup_message(&run.cleanup)));
            }
            run.exit_code
        }
    };
    Ok(ExitCode::from(contract::child_exit(code.map(i64::from), None)))
}

/// One JSON object on stdout: the command's bounded output and exit code, never its raw stream.
/// The process exits with the command's code (124 on timeout, like `timeout(1)`).
fn exec_json(ctx: &Ctx, mut plan: session::ExecPlan, timeout: Option<Duration>) -> Result<ExitCode> {
    // Large enough to mean "no limit" without overflowing deadline arithmetic.
    let timeout = timeout.unwrap_or(Duration::from_secs(365 * 24 * 3600));
    let result = run::run_and_finish(ctx, &mut plan, timeout, "raise --timeout")?;
    if result["timed_out"] == true {
        result_line(&call().failure(&run::timed_out(timeout, result, "raise --timeout")));
        return Ok(ExitCode::from(contract::exit::TIMED_OUT));
    }
    // Like a shell: a command ended by a signal reports 128 + its number.
    let code = contract::child_exit(result["exit_code"].as_i64(), result["signal"].as_i64());
    // An unwritten result must not read as success; a failing command keeps its own code.
    if !result_line(&call().success(result)) && code == contract::exit::SUCCESS {
        return Ok(ExitCode::from(contract::exit::ERROR));
    }
    Ok(ExitCode::from(code))
}

fn publish(bundle: &Path, target: &str, force: bool) -> Result<serde_json::Value> {
    let dir = bundle
        .canonicalize()
        .map_err(|e| StackError::new("bundle_not_found", format!("{}: {e}", bundle.display())))?;
    let spec = target.strip_prefix("oci:").ok_or_else(|| {
        StackError::new("source_invalid", "publish target must start with oci:").hint("e.g. oci:ghcr.io/acme/pybase:1.0.0")
    })?;
    let reference = Reference::parse(spec)?;
    let manifest = read_bundle(&dir, &dir.display().to_string())?;
    let (name, version) = (manifest.bundle.name.clone(), manifest.bundle.version.clone());
    LoadedBundle::new(manifest, dir.clone())?; // same validation as consumers apply
    let digest = oci::Client::default().push(&dir, &reference, &name, version.as_deref(), force)?;
    Ok(json!({
        "name": name,
        "digest": digest,
        "reference": target,
        "pinned": format!("oci:{}/{}@{digest}", reference.registry, reference.repository),
    }))
}

/// Argument errors honour `--json` too; help and version output are not errors.
fn usage_error(e: clap::Error) -> ExitCode {
    use clap::error::ErrorKind;
    if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand) {
        return stack::diagnostics::usage(e);
    }
    // clap quotes the offending argument, and under `secrets` that can be a value typed where a
    // name belongs (`secrets set NAME value`): say what is wrong without repeating any of it.
    if command_from_args() == "secrets" {
        return fail(
            json_requested(),
            StackError::new("usage", "invalid arguments for `stack secrets` (not repeated here, in case one was a secret value)")
                .hint("usage: stack secrets import <PATH> | set <NAME> | list | rm <NAME>; `set` reads the value from stdin, never from an argument"),
        );
    }
    if !json_requested() {
        return stack::diagnostics::usage(e);
    }
    let (message, hint) = usage_text(&e.render().to_string());
    fail(true, StackError::new("usage", message).hint(hint))
}

/// Whether `--json` was asked for, by arguments clap may not have accepted. `--json` after `--`
/// belongs to the command being run, not to stack. Compared as OS strings: arguments need not be
/// Unicode, and this must not panic on them.
fn json_requested() -> bool {
    std::env::args_os().skip(1).take_while(|a| a != "--").any(|a| a == "--json")
}

/// `--project PATH`, spelled with a space, where `--project` takes a path only as `--project=PATH`
/// (alone, it means this checkout's project). clap would read the path as a service of `logs`, or
/// refuse it as an unexpected argument without saying why; this says how to write it instead.
/// For `logs`, whose services follow, only a word that looks like a path (has a `/`, or is `.`
/// or `..`) is taken for one: `logs --project web` is the `web` service of every checkout.
fn project_spelling(words: &[String]) -> Option<StackError> {
    const FLEET: [&str; 4] = ["logs", "status", "down", "ps"];
    // The subcommand: the first word naming one (`exec ls logs` runs `ls`, it is not `logs`),
    // past the directory `-C` names.
    let words = before_separator(words);
    let at = subcommand_in(words)?;
    let cmd = words[at].as_str();
    if !FLEET.contains(&cmd) {
        return None;
    }
    let rest = &words[at + 1..];
    let i = rest.iter().position(|w| w == "--project")?;
    let path = rest.get(i + 1)?;
    let path_like = path.contains('/') || path == "." || path == "..";
    if path.starts_with('-') || (cmd == "logs" && !path_like) {
        return None;
    }
    let read_as = if cmd == "logs" { "a service name" } else { "an unexpected argument" };
    Some(
        StackError::new("usage", format!("`--project {path}`: --project takes a path only as --project=PATH; `{path}` would be read as {read_as}"))
            .hint(format!("run `stack {cmd} --project={path}`, or `stack {cmd} --project` for this checkout's project")),
    )
}

/// clap's rendered error as one message and a hint: the error with the lines that continue it
/// (the missing arguments, each on its own line), and the usage line and any tip clap printed.
fn usage_text(rendered: &str) -> (String, String) {
    let mut blocks = rendered.split("\n\n");
    let message = blocks
        .next()
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .trim_start_matches("error: ")
        .to_string();
    let mut hint: Vec<String> = Vec::new();
    for line in blocks.flat_map(str::lines).map(str::trim) {
        if let Some(usage) = line.strip_prefix("Usage: ") {
            hint.push(format!("usage: {usage}"));
        } else if let Some(tip) = line.strip_prefix("tip: ") {
            hint.push(tip.to_string());
        }
    }
    hint.push("run `stack --help` for usage".into());
    (message, hint.join("; "))
}

/// Report `e` and return its exit code: 2 for `usage`, 124 for `timed_out`, 70 otherwise.
fn fail(as_json: bool, e: StackError) -> ExitCode {
    report_failure(as_json, &e);
    ExitCode::from(contract::error_exit(&e))
}

/// Say what failed, as [`fail`] does, without choosing the exit code.
fn report_failure(as_json: bool, e: &StackError) {
    if as_json {
        // Its exit code is the error's own either way.
        result_line(&call().failure(e));
    } else {
        print_error(e);
    }
}

/// An error for people, on stderr: the message, then the hint and details that say what to do.
fn print_error(e: &StackError) {
    note(format_args!("error[{}]: {}", e.code, e.message));
    if let Some(hint) = e.effective_hint() {
        note(format_args!("  hint: {hint}"));
    }
    for d in &e.details {
        note(format_args!("  {}", human_detail(d)));
    }
}

/// One error detail for people: `up`'s progress record as a step list, objects as
/// `key: value` pairs. `--json` keeps the structured form.
fn human_detail(detail: &serde_json::Value) -> String {
    use serde_json::Value;
    let scalar = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let Value::Object(map) = detail else { return scalar(detail) };
    // What a startup deadline cut short, as `timed_out` reports it.
    if let Some(cause) = map.get("cause").filter(|c| c["code"].is_string()) {
        let mut lines = vec![format!("cut short: error[{}]: {}", scalar(&cause["code"]), scalar(&cause["message"]))];
        lines.extend(cause["details"].as_array().into_iter().flatten().map(|d| format!("    {}", human_detail(d))));
        return lines.join("\n");
    }
    if let Some(Value::Array(steps)) = map.get("steps") {
        let steps: Vec<String> = steps
            .iter()
            .map(|s| match s["code"].as_str() {
                Some(code) => format!("{} {} ({code})", scalar(&s["step"]), scalar(&s["status"])),
                None => format!("{} {}", scalar(&s["step"]), scalar(&s["status"])),
            })
            .collect();
        return format!(
            "steps: {}; retry safe: {}; changed: {}",
            steps.join(", "),
            scalar(&map["retry_safe"]),
            scalar(&map["changed"])
        );
    }
    map.iter()
        .map(|(k, v)| match v {
            Value::Object(o) => format!(
                "{k}: {}",
                o.iter().map(|(k, v)| format!("{k} {}", scalar(v))).collect::<Vec<_>>().join(", ")
            ),
            v => format!("{k}: {}", scalar(v)),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `stack run` takes from these arguments: the global `--json`, its own `--timeout`,
    /// the task and the task's arguments.
    fn run(args: &[&str]) -> (bool, Option<String>, String, Vec<String>) {
        let cli = Cli::try_parse_from(std::iter::once("stack").chain(args.iter().copied())).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        let Cmd::Run { task, timeout, .. } = &cli.cmd else { panic!("{args:?}: not run") };
        let (task, rest) = task_and_args(task);
        (cli.json, timeout.clone(), task.to_string(), rest.to_vec())
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_project_path_after_a_space_is_refused_with_the_spelling_that_works() {
        let refused = |args: &[&str]| project_spelling(&words(args));
        for (args, cmd, path) in [
            (&["logs", "--project", "/srv/app"][..], "logs", "/srv/app"),
            (&["--json", "logs", "--project", "../app", "web"], "logs", "../app"),
            (&["logs", "web", "--project", "."], "logs", "."),
            (&["status", "--project", "app"], "status", "app"),
            (&["down", "--project", "/srv/app"], "down", "/srv/app"),
            (&["ps", "--project", "app"], "ps", "app"),
        ] {
            let e = refused(args).unwrap_or_else(|| panic!("{args:?}: accepted"));
            assert_eq!(e.code, "usage", "{args:?}");
            assert!(e.message.contains(&format!("`{path}` would be read as")), "{args:?}: {}", e.message);
            assert!(e.hint.as_deref().unwrap().contains(&format!("stack {cmd} --project={path}")), "{args:?}");
        }
        for args in [
            // The spellings that work, and a service of every checkout.
            &["logs", "--project=/srv/app", "web"][..],
            &["logs", "--project", "web"],
            &["logs", "--project", "--since-start"],
            &["status", "--project"],
            // Not stack's: the command being run, or after `--`.
            &["exec", "ls", "logs", "--project", "/x"],
            &["exec", "--", "stack", "logs", "--project", "/x"],
            &["run", "t", "status", "--project", "/x"],
        ] {
            assert!(refused(args).is_none(), "{args:?}: refused");
        }
    }

    #[test]
    fn a_directory_named_like_a_subcommand_is_never_taken_for_one() {
        let refused = |args: &[&str]| project_spelling(&words(args));
        // `-C`/`--dir` take the next word as the checkout's directory, whatever it is called.
        for args in [
            &["-C", "logs", "exec", "tool", "--project", "./x"][..],
            &["--dir", "status", "logs", "--project", "web"],
            &["-qC", "down", "run", "deploy", "--project", "/srv/app"],
            &["--json", "-C", "ps", "exec", "ls", "--project", "."],
        ] {
            assert!(refused(args).is_none(), "{args:?}: refused");
        }
        // The real subcommand after them is still checked.
        for (args, cmd) in [
            (&["-C", "logs", "logs", "--project", "./x"][..], "logs"),
            (&["--dir=status", "status", "--project", "app"], "status"),
            (&["-Cdown", "down", "--project", "/srv/app"], "down"),
            (&["-q", "-C", "app", "ps", "--project", "app"], "ps"),
        ] {
            let e = refused(args).unwrap_or_else(|| panic!("{args:?}: accepted"));
            assert!(e.hint.as_deref().unwrap().contains(&format!("stack {cmd} --project=")), "{args:?}: {e:?}");
        }
        // Every word before the subcommand is one of these options or a flag: the envelope of a
        // refused call names the subcommand, not the directory.
        assert_eq!(subcommand_in(&words(&["-C", "logs", "exec", "x"])), Some(2));
        assert_eq!(subcommand_in(&words(&["--dir", "run", "--json", "up"])), Some(3));
        assert_eq!(subcommand_in(&words(&["-C"])), None);
        for args in [
            &["-C", "--", "logs"][..],
            &["--dir", "--", "status", "--json"],
            &["-qC", "--", "ps"],
            &["--json", "-C", "--", "logs"],
        ] {
            assert_eq!(subcommand_in(&words(args)), None, "{args:?}");
            assert!(refused(args).is_none(), "{args:?}");
        }
    }

    #[test]
    fn run_gives_the_task_every_argument_after_its_name() {
        // Before the name, options are stack's, global ones included.
        assert_eq!(run(&["--json", "run", "--timeout", "5m", "test"]), (true, Some("5m".into()), "test".into(), vec![]));
        assert_eq!(run(&["run", "--json", "--timeout=5m", "test"]), (true, Some("5m".into()), "test".into(), vec![]));
        // After it, every one is the task's, even those stack would know.
        assert_eq!(
            run(&["run", "test", "--timeout", "3", "--json", "-q", "--up", "x"]),
            (false, None, "test".into(), words(&["--timeout", "3", "--json", "-q", "--up", "x"]))
        );
        assert_eq!(run(&["run", "--timeout", "1s", "test", "--timeout=9"]), (false, Some("1s".into()), "test".into(), words(&["--timeout=9"])));
        // A `--` right after the name only separates; a later one, or a second one, is the task's.
        assert_eq!(run(&["run", "test", "--", "--flag", "--"]), (false, None, "test".into(), words(&["--flag", "--"])));
        assert_eq!(run(&["run", "test", "--", "--", "x"]), (false, None, "test".into(), words(&["--", "x"])));
        assert_eq!(run(&["run", "test", "a", "--", "b"]), (false, None, "test".into(), words(&["a", "--", "b"])));
        assert_eq!(run(&["run", "--", "test", "--x"]), (false, None, "test".into(), words(&["--x"])));
        // Without a task, or with an option stack does not know before it, the call is refused.
        assert!(Cli::try_parse_from(["stack", "run"]).is_err());
        assert!(Cli::try_parse_from(["stack", "run", "--timeout", "5m"]).is_err());
        assert!(Cli::try_parse_from(["stack", "run", "--nope", "test"]).is_err());
    }
}

#[cfg(test)]
mod result_tests;
