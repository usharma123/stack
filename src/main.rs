use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use serde::Serialize;
use serde_json::json;
use stack::error::{Result, StackError};
use stack::manifest::read_bundle;
use stack::mcp::{self, parse_duration};
use stack::oci::{self, Reference};
use stack::project::{self, default_cache_dir, Options, Report};
use stack::compose::LoadedBundle;
use stack::contract::{self, Call};
use stack::secrets::Grant;
use stack::session::{self, Ctx, LeaseOptions, Require};
use stack::source::Mode;
use stack::state::default_state_dir;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

#[derive(Parser)]
#[command(name = "stack", version, about = "Reusable, agent-safe development stacks")]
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
    /// Resolve bundles, write stack.lock and the generated provider config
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
        /// Also list skills of provider tools (Pitchfork, which a lock written by Stack 0.1.23 or
        /// earlier may still pin), under `provider_skills`. For people: an agent should not drive
        /// a supervisor directly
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
        /// snapshot (see `stack snapshot`); its init counts as done
        #[arg(long, value_name = "NAME")]
        from_snapshot: Option<String>,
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
        /// Grant this fnox secret to the command (repeatable), resolved through the stack's
        /// pinned fnox. With --json its value is redacted from the captured output (and values
        /// under 8 bytes, or ones a redaction marker could spell out, are refused); without --json the command owns the terminal and its
        /// output is shown as written, unredacted. Not access control: the command can still run
        /// fnox itself to read ungranted secrets, which are not redacted
        #[arg(long = "secret", value_name = "KEY")]
        secret: Vec<String>,
        /// Run `stack up` first when there is no session, or it is stale, expired or unhealthy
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
    /// Run a task from stack.toml once every service verifies, granted the secrets it declares
    ///
    /// Stack's options go before the task name; every argument after it is the task's
    #[command(override_usage = "stack run [OPTIONS] <TASK> [--] [ARGS]...")]
    Run {
        /// Give up after this long (e.g. 10m), killing the task, and exit 124. Counts from the
        /// call: planning, including installing missing pins, is included. Default: no limit
        #[arg(long, value_name = "DURATION")]
        timeout: Option<String>,
        /// Run `stack up` first when there is no session, or it is stale, expired or unhealthy
        #[arg(long)]
        up: bool,
        /// With --up: the lease of a session `up` records (default: keep the current lease; a
        /// session without one gets `[session] default_ttl` of stack.toml, else 30m)
        #[arg(long, value_name = "DURATION", requires = "up")]
        ttl: Option<String>,
        /// Task name, as in [tasks.<name>], then extra arguments appended to the task's command.
        /// Every argument after the name is the task's, `--timeout` and `--json` included; a `--`
        /// right after the name is only a separator
        #[arg(value_name = "TASK", required = true, num_args = 1.., trailing_var_arg = true)]
        task: Vec<String>,
    },
    /// Stop services; succeeds only once their processes are gone. Stack's supervisor for the
    /// checkout exits with them (for services an older Stack started under Pitchfork, its
    /// supervisor is stopped if Stack started it and nothing else uses it)
    Down {
        /// Leave a Pitchfork supervisor an older Stack started running (Stack's own supervisor
        /// always exits with the checkout's services)
        #[arg(long, conflicts_with = "stop_supervisor")]
        keep_supervisor: bool,
        /// Stop the supervisor as above: what `down` does unless told to keep it (accepted for
        /// scripts written when this was not the default)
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
        /// Also stop a deleted checkout's service when its supervisor id, pid, port and process
        /// start time all still match the record (see `stack gc` in the docs for the remaining race)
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
    /// Download mise into stack's data directory unless one is already on PATH
    Setup {
        /// Install stack's pinned mise even when another mise is on PATH
        #[arg(long, conflicts_with = "gc_agent")]
        force: bool,
        /// Instead of mise: write a launchd agent (macOS) or systemd user unit (Linux) running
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
    /// Print the environment `stack exec` would give a command, for `eval "$(stack env)"`;
    /// unverified services' addresses are withheld as exec withholds them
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
    /// Check that mise, git and tar are usable and the project compiles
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
    },
    /// Save, restore, list or remove snapshots of service data, shared by every checkout of
    /// the project
    Snapshot {
        #[command(subcommand)]
        action: SnapshotCmd,
    },
    /// Keep secrets in a store outside every worktree, shared by all worktrees of the
    /// repository and given only to commands granted them. No command prints a value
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
    /// Store one secret. The value is read from stdin only: a hidden prompt on a terminal,
    /// otherwise all of stdin less one trailing newline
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

#[derive(Subcommand)]
enum SnapshotCmd {
    /// Copy this checkout's postgres and redis data (stopping and restarting them if running)
    Save {
        name: String,
        /// Only this service (repeatable); default every postgres and redis service
        #[arg(long = "service", value_name = "SERVICE")]
        services: Vec<String>,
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
    // Stack's own supervisor and preset runner: hidden modes of this binary, dispatched before
    // anything else runs (the supervisor forks, which needs a process with one thread).
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    match args.get(1).and_then(|a| a.to_str()) {
        Some(stack::supervisor::SUPERVISE) if args.len() == 3 => {
            return ExitCode::from(stack::supervisor::main_supervise(std::path::Path::new(&args[2])) as u8);
        }
        Some(stack::supervisor::PRESET) => return ExitCode::from(stack::supervisor::main_preset(&args[2..]).clamp(0, 255) as u8),
        _ => {}
    }
    update_call(|_| {});
    if let Err(e) = stack::process::ensure_waitable_children() {
        return fail(
            json_requested(),
            StackError::new("exec_failed", format!("cannot establish waitable SIGCHLD disposition: {e}")),
        );
    }
    stack::setup::use_managed_tools();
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
    if let Cmd::Mcp { profile, allow_host_purge } = cli.cmd {
        let outcome = mcp::serve(profile, mcp::Policy { host_purge: allow_host_purge });
        stack::process::wait_for_deferred_shutdown();
        return match outcome {
            Ok(()) => stack::process::passed_on().map_or(ExitCode::SUCCESS, |signal| ExitCode::from(contract::child_exit(None, Some(signal.into())))),
            Err(e) => fail(false, StackError::new("io", e.to_string())),
        };
    }
    if let Cmd::Completions { shell } = &cli.cmd {
        clap_complete::generate(*shell, &mut Cli::command(), "stack", &mut std::io::stdout());
        return ExitCode::SUCCESS;
    }
    if let Cmd::Hook { tool } = &cli.cmd {
        print!("{}", stack::shell::hook(*tool));
        return ExitCode::SUCCESS;
    }
    if let Cmd::Errors { markdown } = cli.cmd {
        if markdown {
            print!("{}", stack::error::registry_markdown());
            return ExitCode::SUCCESS;
        }
        return emit(cli.json, &stack::error::registry_json(), || {
            for i in stack::error::REGISTRY {
                println!("{:<22} {}{}", i.code, i.meaning, if i.retryable { " (retryable)" } else { "" });
                println!("{:<22} hint: {}", "", i.hint);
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
    update_call(|c| c.dir = Some(root.clone()));
    let ctx = Ctx { root: root.clone(), cache: default_cache_dir(), state: default_state_dir() };
    let opts = |mode, write, reassign_ports| Options {
        root: root.clone(),
        mode,
        write,
        cache: ctx.cache.clone(),
        state: ctx.state.clone(),
        reassign_ports,
        resolver: None,
        locker: None,
    };

    let result: Result<ExitCode> = match &cli.cmd {
        Cmd::Init { tools, services, detect } => stack::init::init(&root, tools, services, *detect).map(|r| {
            emit(cli.json, &r, || {
                for d in &r.detected {
                    println!("detected {} {} = {} ({})", d.kind, d.name, d.value, d.source);
                }
                println!("wrote {}", r.path.display());
                println!("next: {}", r.next.join(", then "));
            })
        }),
        Cmd::Compile { update, locked, reassign_ports } => {
            let mode = if *update { Mode::Update } else if *locked { Mode::Frozen } else { Mode::UseLock };
            stack::progress::started("compile");
            let compiled = project::compile(&opts(mode, true, *reassign_ports));
            stack::progress::notify(stack::progress::Event {
                step: "compile",
                phase: if compiled.is_ok() { stack::progress::Phase::Ok } else { stack::progress::Phase::Failed },
                code: compiled.as_ref().err().map(|e| e.code),
                detail: None,
            });
            compiled.map(|mut r| {
                r.attach_skills(&ctx.cache, false);
                report(cli.json, &r)
            })
        }
        Cmd::Inspect { all_skills } => project::compile(&opts(project::inspect_mode(&root), false, false)).map(|mut r| {
            r.warnings.extend(session::stale_session(&ctx, &r));
            r.attach_skills(&ctx.cache, *all_skills);
            report(cli.json, &r)
        }),
        Cmd::Skill { tool, name } => stack::skills::pinned(&root, &ctx.cache, &ctx.state, tool, name.as_deref()).map(|skill| {
            emit(cli.json, &skill, || {
                eprintln!("# {} {} skill {} ({})", skill.tool, skill.version, skill.name, skill.entrypoint.display());
                print!("{}", skill.text);
            })
        }),
        Cmd::Up { ttl, owner_pid, timeout, reassign_ports, no_init, reinit, from_snapshot, labels } => ttl
            .as_deref()
            .map(parse_duration)
            .transpose()
            .and_then(|ttl_secs| {
                let timeout = startup_timeout(timeout.as_deref())?;
                Ok((ttl_secs, owner_pid.as_ref().map(stack::lease::Owner::resolve).transpose()?, timeout, stack::labels::parse_all(labels)?))
            })
            .and_then(|(ttl_secs, owner_pid, timeout, labels)| {
                let opts = session::UpOptions { reassign_ports: *reassign_ports, no_init: *no_init, reinit: reinit.clone(), from_snapshot: from_snapshot.clone(), labels };
                session::up_with(&ctx, LeaseOptions { ttl_secs, owner_pid, ..LeaseOptions::default() }, timeout, opts)
            })
            .map(|r| {
                emit(cli.json, &r, || {
                    for p in &r.reassigned_ports {
                        println!("{:<12} port {} -> {} (reassigned: another program held {})", p.service, p.old, p.new, p.old);
                    }
                    for c in &r.checks {
                        println!("{:<12} port {:<5}  {}", c.service, c.port_label(), identity_label(c.identity));
                        print_endpoints(c);
                    }
                    for (service, o) in &r.init {
                        let ran = if o.ran.is_empty() { String::new() } else { format!(" (ran {})", o.ran.join(", ")) };
                        println!("{service:<12} init {}{ran}", o.status);
                    }
                    println!("session {}", r.session.id);
                    for w in &r.warnings {
                        eprintln!("warning: {w}");
                    }
                })
            }),
        Cmd::Install => session::install(&ctx).map(|r| {
            emit(cli.json, &r, || {
                for v in &r.versions {
                    println!("{:<12} {}", v.name, v.resolved.as_deref().unwrap_or("-"));
                }
                if let Some(detail) = r.steps.iter().find(|s| s["step"] == "install").map(|s| &s["detail"]) {
                    let names = |key: &str| detail[key].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
                    // A line for each kind of install that ran; an empty one says nothing.
                    for (label, key) in [("checked (mise install --locked)", "locked"), ("unchecked (mise install)", "plain")] {
                        let names = names(key);
                        if !names.is_empty() {
                            println!("{label}: {names}");
                        }
                    }
                    if let Some(templates) = detail["postgres_template"].as_object() {
                        for (service, t) in templates {
                            let status = t["status"].as_str().unwrap_or_default();
                            match t["reason"].as_str() {
                                Some(why) => println!("{service:<12} postgres template {status}: {why}"),
                                None => println!("{service:<12} postgres template {status}"),
                            }
                        }
                    }
                }
                println!("installed; nothing started");
                for w in &r.warnings {
                    eprintln!("warning: {w}");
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
                        println!("{}", format!("{:<12} port {:<5}  {:<18} {note}", c.service, c.port_label(), identity_label(c.identity)).trim_end());
                        print_endpoints(c);
                    }
                    println!("session {}", r.session.id);
                })
            }),
        Cmd::Status { project, all, labels } if project.is_some() || *all || !labels.is_empty() => fleet_filter(&root, project.as_ref(), labels, *all)
            .and_then(|fleet| stack::fleet::status(&ctx.state, &ctx.cache, &fleet))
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
                    _ if !r.started => println!("not started; run `stack up`"),
                    Some(s) => println!("session {}{}", s.id, if r.stale { " (stale: compiled configuration changed)" } else { "" }),
                    None => println!("no session"),
                }
                if let Some(why) = &r.lease_expired {
                    println!("lease: {why}");
                } else if let Some(line) = r.lease.line() {
                    println!("lease: {line}");
                }
                for c in &r.checks {
                    match &c.reason {
                        None => {
                            println!("{:<12} ready  port {}  {}", c.service, c.port_label(), identity_label(c.identity));
                            print_endpoints(c);
                        }
                        // Not started, a service is only worth a line when there is more to it
                        // than that (another program on its port, say).
                        Some(_) if !r.started => {
                            if let Some(note) = session::beyond_not_launched(c) {
                                println!("{:<12} {note}", c.service);
                            }
                        }
                        Some(reason) => {
                            println!("{:<12} NOT READY  {reason}", c.service);
                            if !c.withheld.is_empty() {
                                println!("{:<12}   withheld from commands: {}", "", c.withheld.join(", "));
                            }
                        }
                    }
                }
                for (service, state) in r.init.iter().filter(|(_, s)| **s != stack::init_tasks::InitState::None) {
                    println!("{service:<12} init {state}");
                }
                for c in &r.commands {
                    let pid = c.pid.map_or_else(|| "starting".to_string(), |p| format!("pid {p}"));
                    let running = c.running_secs.map(|s| format!("  running {s}s")).unwrap_or_default();
                    println!("{:<12} {pid}  {} ({}){running}", "command", c.program, c.started_by);
                }
                if let Some(why) = &r.commands_error {
                    println!("{:<12} unknown: {why}", "command");
                }
                for what in &r.found {
                    println!("{:<12} {what}", "found");
                }
                for what in &r.other_checkout {
                    println!("{:<12} {what}", "other");
                }
                warn_changed(&r.checks);
            });
            if passed { code } else { ExitCode::from(contract::exit::UNHEALTHY) }
        }),
        Cmd::Exec { require, require_all, timeout, secret, up, ttl, install, cmd } => {
            let req = if *require_all {
                Require::All
            } else if require.is_empty() {
                Require::Nothing
            } else {
                Require::Only(require.clone())
            };
            prepare(*up, ttl.as_deref(), *install).and_then(|prepare| {
                run_command(&ctx, cli.json, timeout.as_deref(), |captured| {
                    session::plan_prepared(&ctx, prepare, || {
                        session::plan_exec_with(&ctx, cmd, &req, &Grant { keys: secret.clone(), captured, refuse_store: false }).map(|mut plan| {
                            plan.dir = child_dir.clone();
                            plan
                        })
                    })
                })
            })
        }
        Cmd::Run { task, timeout, up, ttl } => prepare(*up, ttl.as_deref(), false).and_then(|prepare| {
            let (task, args) = task_and_args(task);
            run_command(&ctx, cli.json, timeout.as_deref(), |captured| {
                session::plan_prepared(&ctx, prepare, || session::plan_task(&ctx, task, args, captured))
            })
        }),
        Cmd::Down { keep_supervisor, purge, project, labels, .. } if project.is_some() || !labels.is_empty() => fleet_filter(&root, project.as_ref(), labels, false)
            .and_then(|fleet| stack::fleet::down(&ctx.state, &ctx.cache, &fleet, !*keep_supervisor, *purge))
            .map(|r| {
                let code = emit(cli.json, &r, || stack::fleet::print_fleet_down(&r));
                if r.failed == 0 { code } else { ExitCode::from(contract::exit::UNHEALTHY) }
            }),
        Cmd::Down { keep_supervisor, stop_supervisor: _, purge, forget_unrecorded, .. } => session::down_forgetting(&ctx, !*keep_supervisor, *purge, *forget_unrecorded).map(|r| {
            emit(cli.json, &r, || {
                if r.forgotten_unrecorded > 0 {
                    println!("forgot {} unrecorded command(s)", r.forgotten_unrecorded);
                }
                println!("stopped {} service(s); confirmed", r.stopped.len());
                for w in &r.warnings {
                    // Not `eprintln!`: a closed stderr must not abort a stop that is already done.
                    let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("warning: {w}\n"));
                }
                for record in &r.removed_unreadable {
                    println!("removed unreadable session record {}", record.display());
                }
                if let Some(checked) = &r.recovery_checked {
                    println!("checked: {checked}");
                }
                if let Some(p) = &r.purge {
                    for d in &p.data {
                        println!("{} {}: {}", if d.kept { "kept" } else { "data" }, d.service, d.outcome);
                    }
                    if p.data.is_empty() {
                        println!("no service data recorded for this checkout");
                    }
                    let ports: Vec<String> = p.released_ports.iter().map(|r| format!("{} {}", r["service"].as_str().unwrap_or_default(), r["port"])).collect();
                    if !ports.is_empty() {
                        println!("released ports: {}", ports.join(", "));
                    }
                    if p.released_identities > 0 {
                        println!("released {} identity token(s)", p.released_identities);
                    }
                }
                if let Some(supervisor) = &r.supervisor {
                    match (supervisor["stopped"].as_bool(), supervisor["reason"].as_str()) {
                        (Some(true), Some(_)) => println!("supervisor not running"),
                        (Some(true), None) => println!("supervisor stopped"),
                        (_, Some(reason)) => println!("supervisor kept: {reason}"),
                        _ => {}
                    }
                }
                for c in &r.conflicts {
                    println!("note: port {} reserved for {} is held by another program{}", c.port, c.service,
                        c.holder.as_ref().map(|h| format!(" (pid {} {})", h.pid, h.command)).unwrap_or_default());
                }
            })
        }),
        Cmd::Renew { ttl } => ttl
            .as_deref()
            .map(parse_duration)
            .transpose()
            .and_then(|ttl_secs| session::renew_with(&ctx, ttl_secs))
            .map(|s| emit(cli.json, &s, || println!("renewed session {}", s.id))),
        Cmd::Gc { watch: true, interval, max_passes, reclaim_data, stop_orphans, .. } => {
            gc_watch(&ctx.state, cli.json, interval.as_deref(), *max_passes, *reclaim_data, *stop_orphans)
        }
        Cmd::Gc { dry_run: true, reclaim_data, .. } => session::gc_plan(&ctx.state, *reclaim_data).map(|r| emit(cli.json, &r, || print_gc_plan(&r))),
        Cmd::Gc { reclaim_data, stop_orphans, .. } => session::gc_checked(&ctx.state, *reclaim_data, *stop_orphans).map(|r| {
            emit(cli.json, &r, || print_gc(&r))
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
            emit(cli.json, &r, || println!("published {}\nuse: bundle = \"{}\"", r["digest"], r["pinned"].as_str().unwrap_or_default()))
        }),
        Cmd::Setup { gc_agent: true, print, remove, enable, .. } => gc_agent(cli.json, *print, *remove, *enable),
        Cmd::Setup { force, .. } => stack::setup::run(*force).map(|r| {
            emit(cli.json, &r, || {
                let how = if r.installed { "installed" } else { "already available" };
                println!("mise {} {how} at {}", r.version, r.mise.display());
                println!("ready; run `stack doctor` to check the rest");
            })
        }),
        Cmd::Env { shell } if cli.json && shell.is_some() => Err(stack::shell::json_conflict()),
        Cmd::Env { shell } => stack::shell::plan(&ctx).map(|r| {
            emit(cli.json, &r, || {
                for w in &r.withheld {
                    eprintln!("stack: not verified: {} ({}); withheld: {}", w.service, w.reason.as_deref().unwrap_or("unknown"),
                        if w.vars.is_empty() { "nothing".to_string() } else { w.vars.join(", ") });
                }
                print!("{}", stack::shell::render(&r, shell.unwrap_or_else(stack::shell::default_shell)));
            })
        }),
        Cmd::Hook { .. } | Cmd::Completions { .. } => unreachable!("handled above"),
        Cmd::Doctor => stack::doctor::run(&root, &ctx.cache, &ctx.state).map(|checks| {
            emit(cli.json, &checks, || {
                for c in &checks {
                    println!("ok    {:<13} {}", c.name, c.detail);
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
            fail(cli.json, mcp::with_usage_hint(e, &help))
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
fn prepare(up: bool, ttl: Option<&str>, install: bool) -> Result<session::Prepare> {
    let ttl_secs = ttl.map(parse_duration).transpose()?;
    Ok(session::Prepare { up, ttl_secs, install })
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
        let r = stack::fleet::logs(&ctx.state, &ctx.cache, fleet, &q)?;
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
                eprintln!("# current {} process started {}s ago; --since-start shows only its output",
                    r.service, stack::state::now().saturating_sub(at));
            }
            let _ = stack::logs::print_lines(&r.service, None, &r.lines);
        }),
        stack::logs::Logs::Many(m) => emit(as_json, &m, || {
            let width = m.services.keys().chain(m.errors.keys()).map(String::len).max().unwrap_or(0);
            for (name, e) in &m.errors {
                eprintln!("# {name}: error[{}]: {}", e.code, e.message);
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
        Action::Print => print!("{}", r.content.as_deref().unwrap_or_default()),
        Action::Remove => {
            println!("{} {}", if r.removed { "removed" } else { "nothing to remove at" }, r.path.display());
            if r.ran {
                println!("unloaded with: {}", r.command);
            } else {
                println!("if it was loaded, unload it with:\n  {}", r.command);
            }
        }
        Action::Write => {
            println!("wrote {}", r.path.display());
            if r.ran {
                println!("loaded with: {}", r.command);
            } else {
                println!("load it with:\n  {}", r.command);
            }
        }
    }))
}

/// `stack secrets`: names in, names out. Values come from a file or stdin and go only to the
/// store; nothing here prints one.
fn secrets(ctx: &Ctx, as_json: bool, action: &SecretsCmd) -> Result<ExitCode> {
    use stack::secrets::{input, store};
    if !ctx.root.join(stack::manifest::PROJECT_FILE).is_file() {
        return Err(StackError::new("manifest_missing", format!("no {} in {}", stack::manifest::PROJECT_FILE, ctx.root.display())));
    }
    let (state, root) = (&ctx.state, &ctx.root);
    match action {
        SecretsCmd::Import { path } => {
            let bytes = read_import(path)?;
            store::import(state, root, &bytes).map(|r| {
                emit(as_json, &r, || {
                    println!("imported {} key(s) into {}: {} added, {} updated, {} unchanged", r.keys.len(), r.store.display(), r.added, r.updated, r.unchanged);
                    for k in &r.keys {
                        println!("  {k}");
                    }
                })
            })
        }
        SecretsCmd::Set { name } => {
            store::check_name(name)?;
            let value = input::read_value(name, as_json)?;
            store::set(state, root, name, value).map(|r| {
                let verb = match r.change {
                    store::Change::Added => "added",
                    store::Change::Updated => "updated",
                    store::Change::Unchanged => "unchanged",
                };
                emit(as_json, &r, || println!("{} {verb} in {}", r.key, r.store.display()))
            })
        }
        SecretsCmd::List => store::list(state, root).map(|r| {
            emit(as_json, &r, || {
                for k in &r.keys {
                    println!("{k}");
                }
            })
        }),
        SecretsCmd::Rm { name } => store::rm(state, root, name).map(|r| emit(as_json, &r, || println!("removed {}", r.key))),
    }
}

/// A dotenv file's bytes, at most the import limit (one more byte says it is over). `-` is stdin.
/// A FIFO or device given as the path is read like stdin; a directory is refused.
fn read_import(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let limit = stack::secrets::dotenv::MAX_INPUT as u64 + 1;
    let mut bytes = Vec::new();
    let failed = |e: std::io::Error| StackError::new("io", format!("cannot read {}: {}", path.display(), e.kind()));
    if path == Path::new("-") {
        std::io::stdin().lock().take(limit).read_to_end(&mut bytes).map_err(failed)?;
    } else {
        let file = std::fs::File::open(path).map_err(failed)?;
        if file.metadata().map_err(failed)?.is_dir() {
            return Err(StackError::new("usage", format!("{} is a directory; give a dotenv file", path.display())));
        }
        file.take(limit).read_to_end(&mut bytes).map_err(failed)?;
    }
    Ok(bytes)
}

fn snapshot(ctx: &Ctx, as_json: bool, action: &SnapshotCmd) -> Result<ExitCode> {
    use stack::snapshot;
    let steps = |r: &snapshot::SnapshotReport, verb: &str| {
        println!("{verb} snapshot {} ({})", r.name, r.services.join(", "));
        if !r.restarted.is_empty() {
            println!("restarted and verified {}", r.restarted.join(", "));
        }
        for w in &r.warnings {
            eprintln!("warning: {w}");
        }
    };
    match action {
        SnapshotCmd::Save { name, services, force } => {
            snapshot::save(ctx, name, services, *force).map(|r| emit(as_json, &r, || steps(&r, "saved")))
        }
        SnapshotCmd::Restore { name } => snapshot::restore(ctx, name).map(|r| emit(as_json, &r, || steps(&r, "restored"))),
        SnapshotCmd::List => snapshot::list(ctx).map(|r| {
            emit(as_json, &r, || {
                for m in &r.snapshots {
                    let services: Vec<String> = m.services.iter().map(|(n, s)| format!("{n} {} {} init {}", s.preset, s.version, s.init)).collect();
                    println!("{:<20} {}  from {}", m.name, services.join("; "), m.source.display());
                }
                if r.snapshots.is_empty() {
                    println!("no snapshots for this project");
                }
            })
        }),
        SnapshotCmd::Rm { name } => snapshot::rm(ctx, name).map(|r| emit(as_json, &r, || println!("removed snapshot {name}"))),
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
        println!("{}: {} (would {}{busy})", p.project.display(), p.reason, p.action.replace('_', " "));
        for s in &p.services {
            let pid = s.pid.map(|pid| format!(" pid {pid}{}", if s.pid_alive == Some(true) { " (alive)" } else { "" })).unwrap_or_default();
            println!("  {} port {}{pid}", s.service, s.port);
        }
    }
    for u in &plan.unreadable {
        println!("{}: {} (left alone; run `stack down` in it)", u.project.display(), u.reason);
    }
    for u in &plan.unavailable {
        println!("{}: checkout unavailable: {} (left alone)", u.project.display(), u.reason);
    }
    for d in &plan.deleted_checkouts {
        let after = if d.after_session { " (once its session is reclaimed)" } else { "" };
        println!("{}: deleted checkout{after}", d.project.display());
        for p in &d.ports {
            println!("  {} port {} would be released", p.service, p.port);
        }
        for data in &d.data {
            let what = if data.action == "remove_if_safe" { "would be removed if safe" } else { "would be reported and kept" };
            println!("  {} data {} {what}", data.service, data.dir.display());
        }
    }
    for t in &plan.templates {
        println!("{}: Postgres template, {} MB, a pass would try to remove it: {}", t.dir.display(), t.bytes / 1_000_000, t.reason);
    }
    for w in &plan.warnings {
        eprintln!("warning: {w}");
    }
    if plan.would_reclaim.is_empty() && plan.deleted_checkouts.is_empty() && plan.unreadable.is_empty() && plan.unavailable.is_empty() && plan.templates.is_empty() {
        println!("nothing to reclaim");
    }
}

fn print_gc(entries: &[session::GcEntry]) {
    for e in entries {
        let outcome = if e.left_alone {
            "left alone"
        } else if e.stopped {
            "stopped"
        } else {
            "not stopped"
        };
        println!("{}: {} ({outcome})", e.project.display(), e.reason);
        if let Some(error) = &e.error {
            println!("  {error}");
        }
        for service in &e.services {
            if let Some(outcome) = &service.outcome {
                println!("  {}: {outcome}", service.service);
            }
        }
    }
    if entries.is_empty() {
        println!("nothing to reclaim");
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
            use std::io::Write;
            let _ = std::io::stdout().flush();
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
        println!("{:<12}   {line}", "");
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
            println!("bundle {} @ {pin}  ({})", b.name, b.source);
            if let Some(from) = &b.moved_from {
                println!("  moved from {}", &from[..19.min(from.len())]);
            }
        }
        let s = &r.stack;
        // Counts what is listed below, including the supervisor tool stack adds for services.
        let tools = r.versions.iter().filter(|v| v.kind == "tool").count().max(s.tools.len());
        println!("{tools} tools, {} env, {} services, {} tasks", s.env.len(), s.services.len(), s.tasks.len());
        for v in &r.versions {
            let resolved = v.resolved.as_deref().unwrap_or("(not locked yet)");
            let moved = v.moved_from.as_deref().map(|m| format!("  (moved from {m})")).unwrap_or_default();
            println!("{} {} {} -> {resolved}{moved}", v.kind, v.name, v.requested);
            if let Some(artifacts) = &v.artifacts {
                let states: Vec<String> = artifacts
                    .iter()
                    .map(|(platform, a)| format!("{platform} {}{}", a.state.name(), a.change.map(|c| format!(" ({c})")).unwrap_or_default()))
                    .collect();
                println!("  artifacts: {}", states.join(", "));
            }
        }
        // Custom services have no release to resolve; list them too.
        for (name, entry) in &s.services {
            if !r.versions.iter().any(|v| v.kind == "service" && v.name == *name) {
                let kind = if entry.value.preset.is_some() { "preset" } else { "custom" };
                println!("service {name} ({kind}, {})", entry.origin);
            }
        }
        for (name, port) in &r.ports {
            println!("port {name} = {port}");
        }
        for (name, e) in &r.init {
            println!("init {name} = [{}] ({})", e.value.join(", "), e.origin);
        }
        for o in &s.overrides {
            let replaced = if o.replaced.is_empty() { "nothing".into() } else { o.replaced.join(", ") };
            println!("override {}.{} (replaced: {replaced})", o.kind, o.key);
        }
        for (list, label) in [(&r.skills, "skill"), (&r.provider_skills, "provider skill")] {
            for k in list.iter().flatten() {
                let at = k.version.as_deref().map(|v| format!("@{v}")).unwrap_or_default();
                let status = serde_json::to_value(k.status).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
                match (&k.name, &k.entrypoint) {
                    (Some(name), Some(entry)) if k.status == stack::skills::Status::Available => {
                        println!("{label} {}{at} {name}: {}", k.tool, entry.display())
                    }
                    _ => println!("{label} {}{at} {status}{}", k.tool, k.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()),
                }
            }
        }
        for w in &r.warnings {
            eprintln!("warning: {w}");
        }
        if r.written {
            println!("wrote {}{}", r.output.display(), if r.lock_changed { " and stack.lock" } else { "" });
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
    // terminal nothing is captured or redacted. The timeout covers planning too, and the
    // command gets what is left of it while the deadline scope lives.
    let (plan, _deadline) = session::plan_within(timeout, "raise --timeout", || plan(as_json))?;
    if as_json {
        exec_json(ctx, plan, timeout)
    } else {
        exec(ctx, plan, timeout)
    }
}

/// `eprintln!` that cannot panic. A closed or failing stderr must not turn the exit status of a
/// command that ran (124 on timeout, its own code otherwise) into a panic's 101.
fn note(line: std::fmt::Arguments) {
    let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{line}\n"));
}

/// Write all of `bytes` to `fd` with `write(2)` itself: no buffer that could deliver them later,
/// and every error the system reports comes back. std's `Stdout` is not used for results because
/// it reports success for a descriptor that is not open for writing (it discards `EBADF`), and
/// because its line buffer keeps what a failed write left behind and flushes it at exit, after
/// the failure was reported.
///
/// A short write continues and `EINTR` retries. Anything else ends the write, including `EAGAIN`
/// from a non-blocking descriptor that is full: whoever made stdout non-blocking asked that
/// writers not wait, std's `write_all` fails there too, and waiting would hold a timed command
/// past its deadline for a reader that may never come. No write is repeated after an error, so
/// nothing can follow a reported failure; at most a prefix was written before it.
fn write_fd(fd: std::os::fd::RawFd, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        // Darwin refuses a single write of more than `INT_MAX` bytes.
        let len = bytes.len().min(i32::MAX as usize - 1);
        // SAFETY: `bytes` is valid for `len` bytes, and `write` only reads them.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), len) };
        match written {
            n if n > 0 => bytes = &bytes[n as usize..],
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            _ => {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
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
    let mut command = Command::new(&plan.program);
    for var in &plan.removed {
        command.env_remove(var);
    }
    command.args(&plan.args).envs(&plan.env).current_dir(plan.dir.as_deref().unwrap_or(&ctx.root));
    let start_error = |e: std::io::Error| mcp::exec_failed(&plan.program, "start", e);
    // A warning above can block on stderr past the deadline: launch nothing then.
    if let Some(timeout) = timeout.filter(|_| stack::process::expired()) {
        return Err(session::not_started(timeout, "raise --timeout"));
    }
    let _recorded = plan.record_spawn();
    let code = match timeout {
        None => {
            // Like a shell: a command ended by a signal reports 128 + its number.
            use std::os::unix::process::ExitStatusExt;
            let status = stack::process::run_attached(&mut command).map_err(start_error)?;
            status.code().or_else(|| status.signal().map(|s| 128 + s))
        }
        Some(timeout) => {
            // What planning left of the timeout, spent from before the spawn.
            let run = stack::process::run_with_deadline(&mut command, stack::process::bounded(timeout)).map_err(start_error)?;
            if run.timed_out {
                note(format_args!("stack: {}", mcp::timed_out_message(timeout, &run.cleanup)));
                if let Some(reap_err) = &run.reap_error {
                    if !run.cleanup.unconfirmed_summary().is_some_and(|s| s.contains(reap_err)) {
                        note(format_args!("stack: child reap failed ({reap_err})"));
                    }
                }
                return Ok(ExitCode::from(contract::exit::TIMED_OUT));
            }
            if !run.cleanup.confirmed() {
                note(format_args!("stack: {}", mcp::unconfirmed_cleanup_message(&run.cleanup)));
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
    let result = mcp::run_and_finish(ctx, &mut plan, timeout)?;
    if result["timed_out"] == true {
        result_line(&call().failure(&mcp::timed_out(timeout, result, "raise --timeout")));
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
        e.exit();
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
        e.exit();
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

    #[test]
    fn the_result_writer_reports_what_the_descriptor_refuses_and_never_writes_after_it() {
        use std::io::{Read, Write};
        use std::os::fd::AsRawFd;
        // A descriptor open for reading only: std's stdout would call this written.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result");
        std::fs::write(&path, "kept\n").unwrap();
        let read_only = std::fs::File::open(&path).unwrap();
        let e = write_fd(read_only.as_raw_fd(), b"{}\n").unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EBADF), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");

        // A pipe that takes everything, across as many writes as it needs.
        let (mut reader, writer) = std::io::pipe().unwrap();
        let line = vec![b'r'; 200_000];
        let read = std::thread::spawn(move || {
            let mut got = Vec::new();
            reader.read_to_end(&mut got).unwrap();
            got
        });
        write_fd(writer.as_raw_fd(), &line).unwrap();
        drop(writer);
        assert_eq!(read.join().unwrap(), line);

        // A non-blocking pipe with room for part of the line: the part, then the error, and no
        // more once the reader makes room again.
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        // SAFETY: fcntl on descriptors this test owns.
        unsafe {
            for fd in [reader.as_raw_fd(), writer.as_raw_fd()] {
                libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
            }
        }
        let mut filled = 0;
        while let Ok(n) = writer.write(&[b'x'; 4096]) {
            filled += n;
        }
        let mut freed = [0; 4096];
        reader.read_exact(&mut freed).unwrap();
        let e = write_fd(writer.as_raw_fd(), &vec![b'r'; filled]).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock, "{e}");
        let mut rest = Vec::new();
        // Non-blocking, so the read ends at the end of what was written.
        let _ = reader.read_to_end(&mut rest);
        let written = rest.iter().filter(|b| **b == b'r').count();
        assert!(written > 0 && written < filled, "{written} of {filled}");
        assert_eq!(rest.len(), filled - 4096 + written);

        // A result that fails the same way is the last thing written: with the pipe emptied
        // and its writer still open, the next result is refused and nothing arrives.
        while writer.write(&[b'x'; 4096]).is_ok() {}
        assert!(!result_line_to(writer.as_raw_fd(), &json!({"first": true})));
        let _ = reader.read_to_end(&mut Vec::new());
        assert!(!result_line_to(writer.as_raw_fd(), &json!({"second": true})));
        let mut later = Vec::new();
        let _ = reader.read_to_end(&mut later);
        assert!(later.is_empty(), "{}", String::from_utf8_lossy(&later));
        drop(writer);

        // A closed reader.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let e = write_fd(writer.as_raw_fd(), b"{}\n").unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
    }
}
