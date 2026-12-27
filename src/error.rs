use serde::ser::{Serialize, SerializeStruct, Serializer};
use std::fmt;
use std::path::Path;

/// A failure an agent can act on: a stable `code`, a human message, and an optional fix.
///
/// Every code is listed in [`REGISTRY`]. A site that gives no hint of its own is reported with
/// the registry's default hint, and the serialized error also carries `retryable`.
#[derive(Debug)]
pub struct StackError {
    pub code: &'static str,
    pub message: String,
    pub hint: Option<String>,
    pub details: Vec<serde_json::Value>,
    /// Whether the registry's next steps for the code would do harm here.
    pub(crate) no_next: bool,
}

impl StackError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
            details: Vec::new(),
            no_next: false,
        }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn details(mut self, details: Vec<serde_json::Value>) -> Self {
        self.details = details;
        self
    }

    pub fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.details.push(detail);
        self
    }

    /// The error of the `kind` (`service`, `tool`) entry `name` that `origin` defines: its message as
    /// [`shown_from`] shows it, and a detail naming the entry unless details already say more.
    pub(crate) fn about(mut self, kind: &str, name: &str, origin: &str) -> Self {
        self.message = shown_from(origin, &self.message);
        if !self.details.is_empty() {
            return self;
        }
        self.with_detail(serde_json::json!({ (kind): name, "origin": origin }))
    }

    /// One error for `errors` (at least one): a single one unchanged, several under the code of the
    /// first that is not retryable (of the first when all are) with `hint`, each listed in `details`
    /// with its own code, hint and message.
    pub(crate) fn combined(mut errors: Vec<StackError>, hint: &str) -> Self {
        if errors.len() == 1 {
            return errors.remove(0);
        }
        let code = errors.iter().find(|e| !e.retryable()).unwrap_or(&errors[0]).code;
        let message = errors.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("\n");
        let details = errors.into_iter().map(|mut e| {
            let mut detail = e.details.pop().unwrap_or_else(|| serde_json::json!({}));
            detail["code"] = e.code.into();
            detail["hint"] = e.effective_hint().into();
            detail["error"] = e.message.into();
            detail
        }).collect();
        Self::new(code, message).hint(hint).details(details)
    }

    /// The registry entry for this error's code, if it has one.
    pub fn info(&self) -> Option<&'static ErrorInfo> {
        lookup(self.code)
    }

    /// The hint this site gave, or the registry's default for the code.
    pub fn effective_hint(&self) -> Option<&str> {
        self.hint.as_deref().or_else(|| self.info().map(|i| i.hint))
    }

    /// Whether repeating the same call, unchanged, can succeed.
    pub fn retryable(&self) -> bool {
        self.info().is_some_and(|i| i.retryable)
    }

    /// Automatic recovery is possible only if every conflicting port was
    /// assigned by Stack. A compile-time reservation conflict has no movable rows.
    pub(crate) fn movable_ports(&self) -> Option<Vec<String>> {
        let mut names = Vec::new();
        for detail in self.details.iter().filter(|d| d.get("port").is_some()) {
            if detail.get("pinned")?.as_bool()? {
                return None;
            }
            names.push(detail.get("service")?.as_str()?.to_owned());
        }
        (!names.is_empty()).then_some(names)
    }

    /// The registry's next steps for this code, as commands and MCP tool calls naming `dir`.
    /// None for a pinned port, or with `no_next`.
    pub fn next(&self, dir: Option<&Path>) -> Vec<serde_json::Value> {
        if self.no_next || self.code == "port_conflict" && self.movable_ports().is_none() {
            return Vec::new();
        }
        self.info().map(|i| i.next.iter().map(|n| n.render(dir)).collect()).unwrap_or_default()
    }
}

impl Serialize for StackError {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let hint = self.effective_hint();
        let fields = 3 + usize::from(hint.is_some()) + usize::from(!self.details.is_empty());
        let mut s = serializer.serialize_struct("StackError", fields)?;
        s.serialize_field("code", self.code)?;
        s.serialize_field("message", &self.message)?;
        if let Some(hint) = hint {
            s.serialize_field("hint", hint)?;
        }
        s.serialize_field("retryable", &self.retryable())?;
        if !self.details.is_empty() {
            s.serialize_field("details", &self.details)?;
        }
        s.end()
    }
}

impl fmt::Display for StackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(hint) = self.effective_hint() {
            write!(f, "\nhint: {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for StackError {}

pub type Result<T> = std::result::Result<T, StackError>;

/// Most characters an error shows of archive-controlled text, counted after escaping.
pub const MAX_SHOWN_ARCHIVE_TEXT: usize = 200;

/// `text` of an entry `origin` defines. A bundle's has its control characters escaped and, past
/// twice [`MAX_SHOWN_ARCHIVE_TEXT`] characters, its middle cut to `...`; other text is unchanged.
pub fn shown_from(origin: &str, text: &str) -> String {
    if !origin.starts_with("bundle:") {
        return text.into();
    }
    let mut shown: Vec<char> = crate::out::shown(text, &[]).chars().collect();
    if shown.len() > 2 * MAX_SHOWN_ARCHIVE_TEXT {
        shown.splice(MAX_SHOWN_ARCHIVE_TEXT..shown.len() - MAX_SHOWN_ARCHIVE_TEXT, "...".chars());
    }
    shown.into_iter().collect()
}

/// Archive-controlled `text` (an entry name, a path inside an extracted bundle, a tar error) as
/// an error shows it: each character
/// escaped so that no control character reaches a terminal or log, and at most
/// [`MAX_SHOWN_ARCHIVE_TEXT`] characters in all, ending in `...` when cut. A cut never splits an
/// escape sequence.
pub fn shown_archive_text(text: &str) -> String {
    shown_archive_text_within(text, MAX_SHOWN_ARCHIVE_TEXT)
}

/// [`shown_archive_text`] in at most `budget` (at least 3) characters, for a message showing
/// more than one piece of archive text within the one limit.
pub fn shown_archive_text_within(text: &str, budget: usize) -> String {
    shown_archive_chars_within(text.chars(), budget)
}

/// One pass that stops at the first character past `budget`.
pub(crate) fn shown_archive_chars_within(chars: impl Iterator<Item = char>, budget: usize) -> String {
    let mut shown = ShownText::within(budget);
    for c in chars {
        if !shown.push(c) {
            break;
        }
    }
    shown.text
}

/// Untrusted `value` (a tar error, which can embed a whole archive path) as
/// [`shown_archive_text`] shows its text, written straight into the bounded result: formatting
/// stops once the limit is passed, so neither the full text nor its escaped form is built.
pub fn shown_archive_display(value: &dyn fmt::Display) -> String {
    use fmt::Write;
    let mut shown = ShownText::within(MAX_SHOWN_ARCHIVE_TEXT);
    if write!(shown, "{value}").is_err() && !shown.full {
        shown.mark_cut();
    }
    shown.text
}

/// Escaped text growing up to a budget, cut with `...` (never inside an escape sequence) at
/// the first character that would pass it.
struct ShownText {
    text: String,
    budget: usize,
    count: usize,
    cut: usize,
    full: bool,
}

impl ShownText {
    fn within(budget: usize) -> Self {
        Self { text: String::new(), budget, count: 0, cut: 0, full: false }
    }

    /// Adds `c`, escaped; false once the budget is passed, after which nothing more is added.
    fn push(&mut self, c: char) -> bool {
        if self.full {
            return false;
        }
        let len = c.escape_debug().count();
        if self.count + len > self.budget {
            self.mark_cut();
            return false;
        }
        self.text.extend(c.escape_debug());
        self.count += len;
        if self.count + 3 <= self.budget {
            self.cut = self.text.len();
        }
        true
    }
}

impl ShownText {
    /// Ends the text with `...`, within the budget; nothing more is added after.
    fn mark_cut(&mut self) {
        self.text.truncate(self.cut);
        self.text.push_str("...");
        self.full = true;
    }
}

impl fmt::Write for ShownText {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        match s.chars().all(|c| self.push(c)) {
            true => Ok(()),
            false => Err(fmt::Error),
        }
    }
}

pub fn io_error(context: impl fmt::Display, err: std::io::Error) -> StackError {
    StackError::new("io", format!("{context}: {err}"))
}

/// Every `usage` error says where to look, even one raised without a hint of its own.
pub fn with_usage_hint(e: StackError, help: &str) -> StackError {
    if e.code == "usage" && e.hint.is_none() {
        return e.hint(help.to_string());
    }
    e
}

/// "did you mean `<name>`? " for the one of `known` that `given` most likely meant, or nothing.
pub fn did_you_mean(given: &str, known: &[&str]) -> String {
    closest(given, known).map(|near| format!("did you mean `{near}`? ")).unwrap_or_default()
}

/// The one of `known` that `given` most likely meant: one it starts, or one within one edit
/// (a swap of neighbours counts as one), or two edits in a name of six characters or more.
pub(crate) fn closest<'a>(given: &str, known: &[&'a str]) -> Option<&'a str> {
    let given = given.to_ascii_lowercase();
    let limit = if given.chars().count() < 6 { 1 } else { 2 };
    let distance = |k: &str| if given.len() > 2 && k.starts_with(&given) { 0 } else { strsim::osa_distance(&given, k) };
    known.iter().map(|k| (distance(k), *k)).filter(|(d, _)| *d <= limit).min_by_key(|(d, _)| *d).map(|(_, k)| k)
}

/// One error code: what it means, what to do about it, and whether retrying can help.
#[derive(Debug)]
pub struct ErrorInfo {
    pub code: &'static str,
    /// One line: what happened.
    pub meaning: &'static str,
    /// The next action, used when the site that raised the error gives no hint of its own.
    pub hint: &'static str,
    /// Repeating the same call unchanged can succeed (the cause may be transient).
    pub retryable: bool,
    /// Steps that fix the cause, when they are unambiguous. Rendered into `error.next`.
    pub next: &'static [Next],
}

/// A Stack operation to run next: `stack -C <dir> <op> <flags...>`, or the MCP tool
/// `stack_<op>` with `dir` and `args`.
#[derive(Debug)]
pub struct Next {
    pub op: &'static str,
    pub flags: &'static [&'static str],
    /// MCP arguments besides `dir` (all booleans so far).
    pub args: &'static [(&'static str, bool)],
    /// Whether `stack mcp` serves this operation as a tool.
    pub tool: bool,
}

impl Next {
    const fn op(op: &'static str) -> Self {
        Self { op, flags: &[], args: &[], tool: true }
    }

    /// `{command, tool, args}`; `command` is argv, `tool` is null for CLI-only operations.
    pub fn render(&self, dir: Option<&Path>) -> serde_json::Value {
        let mut command: Vec<String> = vec!["stack".into()];
        let mut args = serde_json::Map::new();
        if let Some(dir) = dir {
            command.extend(["-C".into(), dir.display().to_string()]);
            args.insert("dir".into(), dir.display().to_string().into());
        }
        command.push(self.op.into());
        command.extend(self.flags.iter().map(|f| f.to_string()));
        for (key, value) in self.args {
            args.insert((*key).into(), (*value).into());
        }
        serde_json::json!({
            "command": command,
            "tool": self.tool.then(|| format!("stack_{}", self.op)),
            "args": args,
        })
    }
}

const UP: Next = Next::op("up");
const STATUS: Next = Next::op("status");
const INIT: Next = Next::op("init");
const COMPILE: Next = Next::op("compile");
const INSPECT: Next = Next::op("inspect");
const INSTALL: Next = Next::op("install");
const DOCTOR: Next = Next::op("doctor");
const COMPILE_UPDATE: Next = Next { op: "compile", flags: &["--update"], args: &[("update", true)], tool: true };
const REASSIGN_PORTS: Next = Next { op: "up", flags: &["--reassign-ports"], args: &[("reassign_ports", true)], tool: true };

macro_rules! codes {
    ($($code:literal, $retry:literal, [$($next:expr),*], $meaning:literal, $hint:literal;)*) => {
        /// Every error code Stack reports, sorted by code.
        pub const REGISTRY: &[ErrorInfo] = &[
            $(ErrorInfo { code: $code, meaning: $meaning, hint: $hint, retryable: $retry, next: &[$($next),*] },)*
        ];
    };
}

codes! {
    "agent_command_failed", true, [], "The command that loads or unloads the gc agent failed; the unit file is in place.",
        "Run the command the message shows yourself to see why, then retry `stack setup --gc-agent --enable`.";
    "artifact_mismatch", false, [], "A download differs from the checksum stack.lock records.",
        "Do not work around it: check upstream, and only if the change is expected run `stack compile --update` and review the diff.";
    "artifact_unlocked", false, [], "`[lock] artifacts = \"required\"` but a pin has no checksum for a listed platform.",
        "Drop the platform from `[lock] platforms`, pin another release, or set `artifacts = \"best-effort\"`, then run `stack compile`.";
    "bundle_fixed_port", false, [], "A bundle pins a service to a fixed port.",
        "Use `port = \"auto\"` in the bundle; put fixed ports in the project's `[override.services]`.";
    "bundle_invalid", false, [], "A bundle.toml is malformed or breaks a bundle rule.",
        "Fix bundle.toml at the file, line and column the message names, then retry.";
    "bundle_not_found", false, [], "The bundle directory given to `stack publish` does not exist.",
        "Pass the path of a directory that contains bundle.toml.";
    "bundle_too_large", false, [], "A bundle exceeds 256 MiB of files or 10,000 entries.",
        "Remove large or generated files from the bundle directory and publish again.";
    "cancelled", true, [], "A signal sent to Stack cancelled the start; anything launched before stays recorded.",
        "Nothing more was started: `stack status` shows what was launched, `stack down` stops it, `stack up` starts again.";
    "command_not_found", false, [], "The program given to `exec` is not on the stack's PATH.",
        "Add the tool to `[tools]` in stack.toml and run `stack compile`, or check the command name.";
    "conflict", false, [], "Two layers define the same key differently.",
        "Make the layers agree, or resolve it explicitly with an `[override.*]` entry in stack.toml; details list every conflict.";
    "content_hash_mismatch", false, [], "Fetched bundle content does not match the hash stack.lock records.",
        "Check the source for tampering or a moved ref; if the change is expected run `stack compile --update` and review the diff.";
    "dependency_cycle", false, [], "A service depends on itself, or services depend on each other in a cycle.",
        "Remove one of the `depends_on` entries the message names.";
    "dependency_not_ready", false, [], "A service `restart` would start depends on one that is not ready; nothing was stopped, set up or started.",
        "Start the dependency first: `stack restart <dependency>` restarts it and what depends on it, `stack up` starts every service that is not running.";
    "dir_not_found", false, [], "The project directory (`-C` or MCP `dir`) does not exist.",
        "Pass an existing project directory with `-C <dir>` (MCP: `dir`).";
    "doctor_failed", false, [], "One or more `stack doctor` checks failed; details list every check.",
        "Fix each failing check as its hint in details says, then run `stack doctor` again.";
    "duplicate_bundle", false, [], "Two `[[use]]` entries resolve to bundles with the same name.",
        "Remove one of the `[[use]]` entries in stack.toml.";
    "exec_failed", false, [], "The command could not be started, or waiting for or reading from it failed after start.",
        "Check that the program exists and is executable (`stack exec -- which <program>`); if it failed after starting, check `details[0]` for any recorded exit status, reap error or cleanup status.";
    "gc_incomplete", true, [], "Some sessions of deleted checkouts could not be confirmed stopped; their records are kept.",
        "For each service in details, run `recovery.inspect`, stop it only if the PID still matches, then run `stack gc` again.";
    "git_failed", true, [], "A git command failed while fetching a bundle.",
        "Check the bundle's git URL and your network or credentials, then retry; the message carries git's output.";
    "git_unavailable", false, [DOCTOR], "git is not installed or cannot run.",
        "Install git (git bundle sources need it), then retry; `stack doctor` checks it.";
    "host_purge_disabled", false, [], "This MCP server does not delete service data of checkouts selected machine-wide (`stack_down` by `labels` with `purge`); nothing was stopped or removed.",
        "Purge one project instead (`stack_down` with its `dir`, alone or with `project: true`), run `stack down --label K=V --purge` yourself, or start the server as `stack mcp --allow-host-purge`.";
    "init_failed", true, [UP], "An init task of a service failed, or its data directory vanished; services are still running.",
        "Read the task's output in details, fix the cause and run `stack up` again; it resumes from the failed task.";
    "init_invalid", false, [], "A service has an invalid `init` list or a task has invalid or unmatched `inputs`.",
        "Check the task names, required services and input paths in stack.toml, then run `stack compile`.";
    "init_stale", false, [STATUS], "Prepared startup found data initialized with a different init list, task or input.",
        "Run `stack up --reinit <service>` to keep the data and rerun init, or add `--replace-stale` to the prepared command to discard local rows in all prepared databases of this checkout.";
    "invalid_env", false, [], "`[env]` sets a variable Stack reserves.",
        "Remove the reserved variable (such as STACK_SESSION) from `[env]`.";
    "invalid_path", false, [], "A configured path is not a directory inside the project.",
        "Use a relative directory inside the project root, such as \".claude/skills\".";
    "invalid_secret", false, [], "A secret name cannot be granted.",
        "Use an upper-case variable name that no service, `[env]` entry or Stack variable uses.";
    "invalid_service", false, [], "A service definition is malformed (its name is not one path component, say), or services collide (a name, an identity variable, or a second Postgres or Redis preset).",
        "Follow the message: set exactly one of `preset` or `run`, name a service without `/` (and not `.` or `..`), rename a colliding service, or keep one service per Postgres or Redis preset.";
    "invalid_tool", false, [], "A tool option or name is invalid.",
        "Fix the `[tools]` entry the message names, then run `stack compile`.";
    "io", true, [], "A file or directory could not be read or written.",
        "Check the path and permissions in the message (and free disk space), then retry.";
    "lock_busy", true, [], "Another Stack command holds the lock this one needs.",
        "Wait for the other Stack command in this checkout to finish, then retry.";
    "lock_invalid", false, [COMPILE_UPDATE], "stack.lock is malformed, inconsistent, or written by a newer Stack.",
        "Run `stack compile --update` to regenerate it, or upgrade Stack if a newer version wrote it.";
    "lock_outdated", false, [COMPILE], "stack.lock is missing or does not match stack.toml.",
        "Run `stack compile` to update stack.lock, then retry.";
    "locked_commit_missing", false, [COMPILE_UPDATE], "A bundle commit stack.lock pins no longer exists upstream.",
        "Run `stack compile --update` to re-resolve, then review the change.";
    "logs_failed", true, [STATUS], "The supervisor could not return the service's output.",
        "Run `stack status` to see whether the service was launched; start it with `stack up`.";
    "manifest_invalid", false, [], "stack.toml is malformed or breaks a project rule.",
        "Fix stack.toml at the file, line and column the message names, then retry.";
    "manifest_missing", false, [INIT], "There is no readable stack.toml in the project directory.",
        "Run `stack init` to create one in the project directory, or point `-C` (MCP: `dir`) at one that has it.";
    "materialize_failed", true, [], "A fetched bundle commit could not be extracted.",
        "Retry; if it persists, delete the bundle's entry in Stack's cache directory and run `stack compile`.";
    "missing_path", false, [], "A bundle declares a path that is not in the bundle.",
        "Add the directory to the bundle or remove it from `paths` in bundle.toml.";
    "mv_data_unmovable", false, [], "`stack mv` could not move a service's data directory to the new path's location.",
        "Fix what the message names (the data must be a plain directory Stack recorded, and its new location free and writable), then retry `stack mv <old> <new>`.";
    "mv_nothing_recorded", false, [], "Stack has no records for the old path.",
        "Run `stack ps` to list the paths Stack knows; if the checkout is not there, just run `stack up` in the new directory.";
    "mv_services_running", false, [], "Services recorded for the old path may still be running, so its records cannot move.",
        "Move the directory back, run `stack down` there, move it again and rerun `stack mv <old> <new>`.";
    "mv_source_exists", false, [], "The old path still exists, so the checkout was not moved.",
        "Move the directory first (`git worktree move` or `mv`), then run `stack mv <old> <new>`.";
    "mv_target_has_state", false, [], "The new path already has a session of its own.",
        "Run `stack down` in the new directory, then rerun `stack mv <old> <new>`.";
    "mv_target_missing", false, [], "The new path is not an existing directory.",
        "Move the checkout there first, then run `stack mv <old> <new>`.";
    "no_lease", false, [], "`renew` was called but the session has no lease to renew.",
        "Nothing to renew: start the session with `stack up --ttl <duration>` or `--owner-pid` if it should expire.";
    "no_session", false, [UP], "No session is running in this checkout.",
        "Run `stack up` first.";
    "not_ready", true, [STATUS], "Services started but failed verification.",
        "Read each service's reason in details, check `stack logs <service>`, fix the cause and run `stack up` again.";
    "oci_auth_untrusted", false, [], "A registry redirected authentication to another origin or an unapproved token service; Stack refused.",
        "Check the registry URL; approve a token service only by listing its origin in STACK_OCI_AUTH_REALMS.";
    "oci_credentials_unbound", false, [], "STACK_OCI_USERNAME / STACK_OCI_PASSWORD are incomplete or not bound to a registry origin; Stack sent no credentials.",
        "Set STACK_OCI_REGISTRY to the origin the credentials belong to (e.g. https://ghcr.io), or unset the credentials.";
    "oci_failed", true, [], "An OCI registry request failed.",
        "Read the HTTP status in the message, check the registry, then retry.";
    "oci_not_found", false, [], "The OCI reference does not exist in the registry.",
        "Check the repository, tag or digest in the reference.";
    "oci_unauthorized", false, [], "The OCI registry refused the credentials (HTTP 401/403).",
        "Set STACK_OCI_USERNAME and STACK_OCI_PASSWORD with STACK_OCI_REGISTRY set to this registry's origin, then retry.";
    "oci_unreachable", true, [], "The OCI registry could not be reached.",
        "Check the network and the registry host name, then retry.";
    "owner_not_found", false, [], "No ancestor process of Stack has the name given to `--owner-pid ancestor:<name>`.",
        "Pick a name from the ancestor chain in details, pass a process ID with `--owner-pid <pid>`, or use `--ttl 30m` instead.";
    "port_conflict", false, [REASSIGN_PORTS], "Another program or checkout holds a port this checkout needs.",
        "Run `stack up --reassign-ports` for assigned ports. Change or free any pinned port first.";
    "ports_exhausted", false, [], "No free port is left in Stack's automatic port range.",
        "Run `stack gc` and `stack down` in checkouts you no longer use to release their ports, then retry.";
    "project_exists", false, [], "`stack init` found a stack.toml already there.",
        "Edit it, or run `stack init` in a directory without one.";
    "ref_not_found", false, [], "A git bundle's `ref=` names no branch, tag or commit.",
        "Fix the `?ref=` value in the bundle source.";
    "ref_required", false, [], "An OCI reference has no tag or digest.",
        "Pin a tag or digest, such as oci:ghcr.io/acme/pybase:1.0.0.";
    "resolve_failed", true, [], "A version request could not be resolved; stack.lock was not changed.",
        "Check the version requests the message names exist, and the network, then run `stack compile` again.";
    "restore_incomplete", true, [], "A snapshot restore of several services could not be finished or undone, or was interrupted; its services are left stopped.",
        "Run the snapshot command again or `stack up`: Stack first finishes or undoes the interrupted restore. Data marked `manual_recovery` must be moved back where details say, then the journal they name removed.";
    "root_unsupported", false, [], "PostgreSQL refuses to run as root, and Stack is running as root.",
        "Run Stack as an unprivileged user that owns the checkout (e.g. `su dev -c 'stack up'`); installs and tools-only commands work as root.";
    "scope_denied", false, [], "The checkout cannot be resolved within this MCP server's `--scope`, the directory changed or the call selects shared resources.",
        "Use an existing checkout inside the registered directory and omit fleet selectors. Scoped servers do not offer machine-wide or shared snapshot operations.";
    "secret_import_invalid", false, [], "A secret value or dotenv input is malformed, contains a NUL byte, is outside UTF-8 or exceeds a size or count limit. No keys changed.",
        "Fix the line the details name (KEY=value, optional `export `, quotes, # comments) and run `stack secrets import` again.";
    "secret_missing", false, [], "A key is absent from the store on removal, or a requested key could not be found in the store or resolved by fnox.",
        "Store it with `stack secrets set <KEY>` or `stack secrets import <file>`, define it in fnox.toml, or remove the grant.";
    "secret_store_invalid", false, [], "Stack could not verify the location, ownership, permissions, format or project scope of the secret store.",
        "Fix what the message names (`chmod 700` the directory, `chmod 600` its files, or set STACK_STATE_DIR outside the repository), or remove the store file.";
    "secret_unavailable", true, [], "fnox could not be run or could not resolve the secrets.",
        "Run `stack doctor`, then `fnox env --json --describe` in the project to see fnox's own message.";
    "secret_unsupported", false, [], "A secret cannot be injected or redacted safely, or an ad-hoc MCP command requested a built-in key.",
        "Use a declared task for built-in keys over MCP, a longer value for captured output, or `fnox exec` for files and leases.";
    "service_unavailable", false, [UP], "A required service did not verify, so the command was not run.",
        "Run `stack up` (or `stack restart <service>`), then retry.";
    "session_busy", true, [], "Commands or a prepared build are still running in this checkout.",
        "Wait for the running commands or prepared startup to finish, then retry.";
    "session_conflict", false, [], "The session record belongs to a checkout at another path (it may have been moved).",
        "Run `stack down` in the original directory, or remove the session record the message names, then `stack up`.";
    "session_stale", false, [UP], "The compiled configuration changed since the session started.",
        "Run `stack up` to restart and verify the services with the new configuration.";
    "setup_failed", true, [], "A service's `setup` command could not run or failed, so the service was not started.",
        "Read the setup's output in details, fix the command or what it needs, then run `stack up` again.";
    "skill_not_found", false, [INSPECT], "No available skill matches the tool and name.",
        "Run `stack inspect` and pick a tool and skill whose status is `available`.";
    "skill_too_large", false, [], "The skill is larger than the 64 KiB Stack returns.",
        "Read the skill file directly at the path in details.";
    "skill_unreadable", false, [INSPECT], "The skill file could not be read.",
        "Check the path in details; run `stack install` if the tool is not installed, then `stack inspect`.";
    "snapshot_exists", false, [], "A snapshot of that name already exists for this project.",
        "Choose another name, or run `stack snapshot save <name> --force` to replace it.";
    "snapshot_failed", true, [UP], "A snapshot could not be saved or restored; the checkout's data is unchanged.",
        "Run `stack up` once so the service is configured and check free disk space, then retry the snapshot command.";
    "snapshot_incompatible", false, [], "The snapshot holds a different service kind or major version than this checkout pins.",
        "Restore it in a checkout that pins the same version, or save a new snapshot with `stack snapshot save <name>`.";
    "snapshot_invalid", false, [], "A snapshot's metadata is unreadable or unsupported, or its stored data no longer matches its manifest.",
        "Use a compatible version of Stack or save a new snapshot from known-good data.";
    "snapshot_not_found", false, [], "This project has no snapshot of that name.",
        "Run `stack snapshot list` to see the names, or save one with `stack snapshot save <name>`.";
    "snapshot_unsupported", false, [], "The service or its data directory cannot be snapshotted (only postgres and redis data in real directories on one filesystem, with no mount inside).",
        "Use the service's own dump and restore tools through `stack exec` instead.";
    "source_invalid", false, [], "A bundle source or publish target is malformed.",
        "Use a valid source, such as path:../b, git+https://...?ref=v1 or oci:<registry>/<repo>:<tag>.";
    "start_failed", true, [STATUS], "The supervisor could not start a service.",
        "Read the output in details and `stack logs <service>`, fix the cause, then run `stack up` again.";
    "state_invalid", false, [], "A Stack state file is unreadable or corrupt.",
        "For a session record, run `stack down` in that checkout: it stops what the checkout's supervisor recorded and removes the record once that is confirmed. For other state files, delete the file the message names, then retry.";
    "stop_unconfirmed", true, [], "Stack could not confirm that services or readiness probes stopped, or a command Stack started for the checkout is still running.",
        "Retry `stack down` (or `stack restart`). For a `probe_group` detail, retry when the process table is readable. For kind \"command\", wait for the command to finish or end it yourself. Stack never stops those commands.";
    "store_failed", true, [], "Stack could not download, unpack or publish a tool in its store.",
        "Check the error message and network access, then run `stack install` again.";
    "store_refused", false, [], "A tool's archive or its lock entry breaks a store rule, so Stack did not install it.",
        "Read the message; fix the entry it names, or pin another release with `stack compile --update`.";
    "tag_exists", false, [], "The OCI tag already points to different content.",
        "Publish a new tag, or pass --force to move this one.";
    "tar_unavailable", false, [DOCTOR], "tar is not installed or cannot run.",
        "Install tar (git bundle sources need it), then retry; `stack doctor` checks it.";
    "timed_out", true, [STATUS], "The call did not finish within its deadline.",
        "Raise the timeout if the work needs longer; for `up`/`restart` check `stack status` first, since services may still be starting; for captured `exec`/`run` timeouts after command start, check `details[0].cleanup` if cleanup was not confirmed.";
    "tool_unsupported", false, [], "Stack's own runtime cannot install a tool the stack names.",
        "Use a tool in Stack's catalog, declare a verified artifact with `github` or `url`, or use `system` or `path:<dir>`.";
    "tools_not_installed", false, [INSTALL], "A pinned tool release is not installed on this machine.",
        "Run `stack install`, then retry.";
    "unknown_service", false, [INSPECT], "No service has that name in the composed stack.",
        "Use a service name `stack inspect` lists.";
    "unknown_task", false, [INSPECT], "No task has that name in stack.toml.",
        "Use a task name the hint or `stack inspect` lists, or add `[tasks.<name>]` to stack.toml.";
    "unknown_tool", false, [], "The MCP server has no tool with that name.",
        "Call `tools/list` and use one of the tools it returns.";
    "unlocked_service", false, [], "A service uses a preset Stack cannot lock.",
        "Use cockroachdb, mailpit, meilisearch, nats, postgres, qdrant, redis, spicedb or temporal, or give the service a `run` command.";
    "unsupported_platform", false, [], "`stack setup --gc-agent` knows no user service manager on this platform.",
        "Run `stack gc --watch` under your own supervisor instead.";
    "usage", false, [], "The arguments are invalid.",
        "Fix the arguments as the message says; `stack --help` (MCP: the tool's inputSchema) lists them.";
    "version_unavailable", false, [], "Stack does not provide the version a preset service asks for.",
        "Use a version the message lists for that preset, or omit `version`.";
}

/// The registry entry for `code`.
pub fn lookup(code: &str) -> Option<&'static ErrorInfo> {
    REGISTRY.iter().find(|i| i.code == code)
}

/// The registry as data, for `stack errors`.
pub fn registry_json() -> serde_json::Value {
    serde_json::Value::Array(
        REGISTRY
            .iter()
            .map(|i| {
                serde_json::json!({
                    "code": i.code,
                    "meaning": i.meaning,
                    "hint": i.hint,
                    "retryable": i.retryable,
                    "next": i.next.iter().map(|n| n.render(None)).collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
}

/// docs/user/errors.md, generated from [`REGISTRY`]. A test keeps the file in step.
pub fn registry_markdown() -> String {
    let mut out = String::from(
        "# Error codes\n\n\
         <!-- Generated from src/error.rs by `stack errors --markdown`; do not edit by hand. -->\n\n\
         Every failure (`ok: false`) carries `error.code`, one of the codes below, plus `message`,\n\
         `hint` (the site's own, or the default listed here), `retryable` (whether repeating the same\n\
         call unchanged can succeed) and, where the fix is unambiguous, `next`: a list of\n\
         `{command, tool, args}` naming the Stack operation to run, with this checkout's directory\n\
         filled in. `stack errors --json` (MCP: `stack_errors`) returns this table.\n\n\
         | Code | Meaning | Default hint | Retryable | Next |\n|---|---|---|---|---|\n",
    );
    for i in REGISTRY {
        let next: Vec<String> = i
            .next
            .iter()
            .map(|n| {
                let mut words = vec![n.op];
                words.extend(n.flags);
                format!("`stack {}`", words.join(" "))
            })
            .collect();
        out.push_str(&format!(
            "| `{}` | {} | {} | {} | {} |\n",
            i.code,
            i.meaning.replace('|', "\\|"),
            i.hint.replace('|', "\\|"),
            if i.retryable { "yes" } else { "no" },
            if next.is_empty() { "-".to_string() } else { next.join(", then ") }
        ));
    }
    out.push_str("\n[All docs](../README.md)\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Every code literal under src/: the first argument of `StackError::new`, the code argument
    /// of helpers that take one, codes chosen by `let code... = if`, and codes compared with
    /// `.code == "..."`.
    fn codes_in_source() -> BTreeSet<String> {
        fn files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        fn literal(s: &str) -> Option<&str> {
            let rest = s.trim_start().strip_prefix('"')?;
            let end = rest.find('"')?;
            let word = &rest[..end];
            let code_like = !word.is_empty()
                && word.starts_with(|c: char| c.is_ascii_lowercase())
                && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            code_like.then_some(word)
        }
        fn literals(s: &str) -> Vec<&str> {
            s.split('"').skip(1).step_by(2).filter(|w| literal(&format!("\"{w}\"")).is_some()).collect()
        }
        fn call_args(s: &str) -> &str {
            let mut depth = 1;
            for (i, c) in s.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return &s[..i];
                        }
                    }
                    _ => {}
                }
            }
            s
        }
        let mut sources = Vec::new();
        files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut sources);
        let mut found = BTreeSet::new();
        for path in sources {
            let text = std::fs::read_to_string(&path).unwrap();
            let after = |pat: &str| text.match_indices(pat).map(|(i, _)| &text[i + pat.len()..]).collect::<Vec<_>>();
            let calls = |name: &str| {
                text.match_indices(name)
                    .filter(|(i, _)| !text[..*i].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
                    .map(|(i, _)| &text[i + name.len()..])
                    .collect::<Vec<_>>()
            };
            for rest in after("StackError::new(") {
                found.extend(literal(rest).map(String::from));
            }
            for helper in ["into_error(", "checked(", "request(", "detach_supervisor("] {
                for rest in calls(helper) {
                    if let Some(last) = literals(call_args(rest)).last() {
                        found.insert(last.to_string());
                    }
                }
            }
            for rest in after("let code") {
                let stmt = &rest[..rest.find(';').unwrap_or(rest.len())];
                if stmt.split_once('=').is_some_and(|(_, v)| v.trim_start().starts_with("if ")) {
                    found.extend(literals(stmt).into_iter().map(String::from));
                }
            }
            for rest in after(".code == ") {
                found.extend(literal(rest).map(String::from));
            }
        }
        found
    }

    #[test]
    fn the_registry_lists_exactly_the_codes_the_source_uses() {
        let used = codes_in_source();
        let listed: BTreeSet<String> = REGISTRY.iter().map(|i| i.code.to_string()).collect();
        let missing: Vec<_> = used.difference(&listed).collect();
        let unused: Vec<_> = listed.difference(&used).collect();
        assert!(missing.is_empty(), "codes used under src/ but missing from REGISTRY in src/error.rs: {missing:?}");
        assert!(unused.is_empty(), "REGISTRY entries no code under src/ uses: {unused:?}");
        assert!(used.contains("start_failed") && used.contains("oci_not_found"), "{used:?}");
    }

    #[test]
    fn the_registry_is_sorted_and_every_entry_says_what_to_do() {
        for pair in REGISTRY.windows(2) {
            assert!(pair[0].code < pair[1].code, "{} is out of order", pair[1].code);
        }
        for i in REGISTRY {
            assert!(i.meaning.ends_with('.') && i.hint.ends_with('.'), "{}: end meaning and hint with a period", i.code);
            assert!(!i.meaning.contains('\n') && !i.hint.contains('\n'), "{}", i.code);
            let actionable = i.hint.contains('`')
                || ["Set ", "Use ", "Pass ", "Add ", "Remove ", "Fix ", "Check ", "Install ", "Delete ", "Define ", "Wait ", "Retry", "Read ", "Make ", "Publish ", "Pin ", "Drop ", "Do not", "Call ", "Create ", "Run ", "For each"]
                    .iter()
                    .any(|verb| i.hint.starts_with(verb));
            assert!(actionable, "{}: the default hint must name a next action: {}", i.code, i.hint);
        }
    }

    #[test]
    fn errors_without_a_hint_use_the_registry_default_and_say_whether_to_retry() {
        let e = StackError::new("ports_exhausted", "no free port");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["hint"], lookup("ports_exhausted").unwrap().hint);
        assert_eq!(v["retryable"], false);
        assert!(v.get("details").is_none());
        let e = StackError::new("lock_busy", "held").hint("mine");
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!((v["hint"].as_str(), v["retryable"].as_bool()), (Some("mine"), Some(true)));
        assert!(e.to_string().contains("hint: mine"));
    }

    #[test]
    fn next_steps_name_the_project_directory_for_both_cli_and_mcp() {
        let dir = Path::new("/work/app");
        let mut conflict = StackError::new("port_conflict", "taken");
        assert!(conflict.next(Some(dir)).is_empty());
        conflict.details.push(serde_json::json!({ "service": "web", "port": 23001, "pinned": false }));
        let next = conflict.next(Some(dir));
        assert_eq!(next.len(), 1);
        assert_eq!(next[0]["command"], serde_json::json!(["stack", "-C", "/work/app", "up", "--reassign-ports"]));
        assert_eq!(next[0]["tool"], "stack_up");
        assert_eq!(next[0]["args"], serde_json::json!({ "dir": "/work/app", "reassign_ports": true }));
        conflict.details.push(serde_json::json!({ "service": "db", "port": 5432, "pinned": true }));
        assert!(conflict.next(Some(dir)).is_empty());
        assert!(StackError::new("usage", "bad").next(Some(dir)).is_empty());
        assert_eq!(StackError::new("lock_invalid", "bad").next(None)[0]["args"], serde_json::json!({ "update": true }));
        assert!(crate::lock::newer(99).next(None).is_empty(), "--update would discard a newer Stack's lock");
        assert_eq!(StackError::new("manifest_missing", "none").next(None)[0]["command"], serde_json::json!(["stack", "init"]));
    }

    #[test]
    fn suggestions_are_near_misses_only() {
        let tools = crate::runtime::catalog::NAMES;
        for (given, near) in [("pyhton", Some("python")), ("nodejs", Some("node")), ("postgress", Some("postgres")), ("ruby", None), ("zig", None), ("java", None), ("goose", None), ("uvicorn", None), ("postgres_exporter", None), ("", None)] {
            assert_eq!(closest(given, &tools), near, "{given}");
        }
        assert_eq!(closest("purge_dry_run", &["dir", "purge"]), None);
        assert_eq!(closest("update_if_missing", &["dir", "update"]), None);
        assert_eq!(did_you_mean("compil", &["mcp", "completions", "compile"]), "did you mean `compile`? ");
    }

    #[test]
    fn errors_md_is_generated_from_the_registry() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/user/errors.md");
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if std::env::var_os("STACK_UPDATE_DOCS").is_some() {
            std::fs::write(&path, registry_markdown()).unwrap();
            return;
        }
        assert!(
            current == registry_markdown(),
            "docs/user/errors.md is out of date; run `STACK_UPDATE_DOCS=1 cargo test --lib errors_md` or `stack errors --markdown > docs/user/errors.md`"
        );
    }

    #[test]
    fn a_shown_display_matches_the_shown_text_of_its_whole_string() {
        use fmt::Write as _;
        /// Writes `text` one character per call, as an error built from many pieces does.
        struct Pieces<'a>(&'a str);
        impl fmt::Display for Pieces<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.chars().try_for_each(|c| f.write_char(c))
            }
        }
        let cap = MAX_SHOWN_ARCHIVE_TEXT;
        let inputs = [
            String::new(),
            "short tar error".into(),
            "a".repeat(cap),
            "a".repeat(cap + 1),
            "a".repeat(cap - 1) + "\u{1b}",
            "a".repeat(cap - 3) + "\t\t",
            "\u{1b}[31m".repeat(100),
            "é😀\u{202e}\u{9b}".repeat(80),
            "\u{301}combining".into(),
            format!("failed to unpack `{}\n{}`", "x".repeat(150), "y".repeat(300)),
            "\"quotes\" and \\backslashes\\".repeat(10),
        ];
        for text in &inputs {
            let expected = shown_archive_text(text);
            assert_eq!(shown_archive_display(text), expected, "{text:?}");
            assert_eq!(shown_archive_display(&Pieces(text)), expected, "{text:?}");
            assert!(expected.chars().count() <= cap, "{expected}");
            assert!(!expected.contains(|c: char| c.is_control()), "{expected:?}");
        }
        let e = std::io::Error::other(format!("failed to unpack `{}`", "p".repeat(100_000)));
        assert_eq!(shown_archive_display(&e), shown_archive_text(&e.to_string()));
    }

    #[test]
    fn a_shown_display_whose_own_formatting_fails_is_shown_as_cut() {
        /// Writes `prefix`, then fails as a broken `Display` impl can.
        struct Failing(String);
        impl fmt::Display for Failing {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)?;
                Err(fmt::Error)
            }
        }
        assert_eq!(shown_archive_display(&Failing("prefix".into())), "prefix...");
        assert_eq!(shown_archive_display(&Failing(String::new())), "...");
        let cap = MAX_SHOWN_ARCHIVE_TEXT;
        assert_eq!(shown_archive_display(&Failing("a".repeat(cap))), format!("{}...", "a".repeat(cap - 3)));
        assert_eq!(shown_archive_display(&Failing("a".repeat(cap - 3))), format!("{}...", "a".repeat(cap - 3)));
        assert_eq!(shown_archive_display(&"fits"), "fits");
    }

    #[test]
    fn a_shown_display_stops_formatting_once_past_the_limit() {
        use fmt::Write as _;
        /// A value whose text never ends; counts the characters it was asked to write.
        struct Endless<'a>(&'a std::cell::Cell<usize>);
        impl fmt::Display for Endless<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                loop {
                    self.0.set(self.0.get() + 1);
                    f.write_char('p')?;
                }
            }
        }
        let written = std::cell::Cell::new(0);
        let shown = shown_archive_display(&Endless(&written));
        assert_eq!(shown, format!("{}...", "p".repeat(MAX_SHOWN_ARCHIVE_TEXT - 3)));
        assert_eq!(written.get(), MAX_SHOWN_ARCHIVE_TEXT + 1);
    }
}
