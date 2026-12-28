//! What `down` finds when processes start, end and `exec` between its listings of them.
//!
//! This binary answers macOS's process listing itself: with the processes of one test, and with
//! that test's change made right after the listing it is meant to follow. Everything else about
//! the processes is real.
#![cfg(target_os = "macos")]

use std::cell::RefCell;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::time::Duration;

use stack::checkout::{self, COMMAND_VAR, TOKEN_VAR};
use stack::project::Ctx;
use stack::{commands, datadirs, procinfo, session};

/// What a child does once told to: replace itself by one carrying the mark.
const MARKED: &str = "marked";
/// Replace itself by one carrying nothing.
const BARE: &str = "bare";
/// Replace itself by a shell, whose environment macOS hides.
const HIDDEN: &str = "hidden";

/// Show its arguments as separate again, joined since it started.
const TITLE: &str = "title";
/// Move the end of its last argument back to where it was, from inside that argument.
const SHIFTED: &str = "shifted";

/// Whether macOS hides the environment of its own programs, which it does not with System
/// Integrity Protection off, as on GitHub's runners. If not, `what` needs it to and is reported as
/// skipped.
fn hides(what: &str) -> bool {
    if !*HIDES {
        child::skipped(what, "this machine shows the environment of macOS's own programs");
    }
    *HIDES
}

static HIDES: LazyLock<bool> = LazyLock::new(|| {
    let mut shell = Command::new("/bin/sh").args(["-c", "printf '!'; read line"]).env("SHOWN", "1").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    shell.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
    let shown = procinfo::environ_has(shell.id(), "SHOWN", "1") == Some(true);
    drop(shell.stdin.take());
    shell.wait().unwrap();
    !shown
});

#[path = "support/child.rs"]
mod child;

thread_local! { static CASE: RefCell<Option<Case>> = const { RefCell::new(None) }; }

/// One checkout with its processes, and the change made after a given listing.
struct Case {
    dir: tempfile::TempDir,
    ctx: Ctx,
    mark: String,
    token: String,
    children: Vec<Child>,
    listings: usize,
    after: usize,
    change: fn(&mut Case),
    hide_first: bool,
}

impl Case {
    fn new(after: usize, change: fn(&mut Case)) -> Self {
        static HOME: LazyLock<tempfile::TempDir> = LazyLock::new(|| {
            let home = tempfile::tempdir().unwrap();
            std::env::set_var("HOME", home.path());
            home
        });
        let dir = tempfile::tempdir_in(HOME.path()).unwrap();
        let base = dir.path().canonicalize().unwrap();
        let ctx = Ctx { root: base.join("root"), cache: base.join("cache"), state: base.join("state"), data: base.join("data") };
        std::fs::create_dir(&ctx.root).unwrap();
        let (mark, token) = (checkout::command_mark(&ctx.root).unwrap(), checkout::token(&ctx.root).unwrap());
        Self { dir, ctx, mark, token, children: Vec::new(), listings: 0, after, change, hide_first: false }
    }

    /// Start a process carrying the pairs named, which does `then` when told to.
    fn spawn(&mut self, keys: &[&str], then: &str) {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "child", "--ignored", "--nocapture"]).env_clear().env("THEN", then).env("NEXT", &self.mark);
        cmd.envs(keys.iter().map(|key| (*key, if *key == TOKEN_VAR { &self.token } else { &self.mark })));
        self.children.push(cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
        self.ready(self.children.len() - 1);
        assert_eq!(self.carries(self.children.len() - 1), (keys.contains(&TOKEN_VAR), keys.contains(&COMMAND_VAR)));
    }

    /// Start a shell, whose environment macOS hides, which becomes a command when told to.
    fn spawn_shell(&mut self) {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf '!'; read line; exec \"$@\"", "sh"]).arg(std::env::current_exe().unwrap());
        cmd.args(["--exact", "child", "--ignored", "--nocapture"]).env_clear().env("THEN", "").env(COMMAND_VAR, &self.mark);
        self.children.push(cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
        self.ready(self.children.len() - 1);
        assert_eq!(self.carries(self.children.len() - 1), (false, false));
    }

    /// Start a command whose title moved the ends of its arguments, so that its mark is not read as
    /// a variable of its own until it is told to undo that.
    fn spawn_titled(&mut self, title: &str) {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "child", "--ignored", "--nocapture"]).env_clear().env(COMMAND_VAR, &self.mark).env("THEN", title);
        self.start_unmarked(cmd);
    }

    /// Start one of macOS's own programs, whose environment is hidden until it empties its title
    /// when told to.
    fn spawn_perl(&mut self) {
        let mut cmd = Command::new("/usr/bin/perl");
        cmd.args(["-e", r#"$| = 1; print "!"; <STDIN>; $0 = ""; print "!"; <STDIN>"#]).env_clear().env("A", "1").env(COMMAND_VAR, &self.mark);
        self.start_unmarked(cmd);
    }

    fn start_unmarked(&mut self, mut cmd: Command) {
        self.children.push(cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap());
        self.ready(self.children.len() - 1);
        assert_eq!(self.carries(self.children.len() - 1), (false, false));
    }

    fn ready(&mut self, child: usize) {
        let out = self.children[child].stdout.as_mut().unwrap();
        assert!(std::io::BufReader::new(out).bytes().any(|b| b.unwrap() == b'!'), "the child ended before it was ready");
    }

    fn tell(&mut self, child: usize) {
        self.children[child].stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        self.ready(child);
    }

    fn end(&mut self, child: usize) {
        self.children[child].kill().unwrap();
        self.children[child].wait().unwrap();
    }

    /// Whether a child's environment shows the token and the mark.
    fn carries(&self, child: usize) -> (bool, bool) {
        let has = |key, value| procinfo::environ_has(self.children[child].id(), key, value) == Some(true);
        (has(TOKEN_VAR, &self.token), has(COMMAND_VAR, &self.mark))
    }

    fn runs(&mut self, child: usize) -> bool {
        self.children[child].try_wait().unwrap().is_none()
    }

    fn list(&mut self) -> Vec<u32> {
        self.listings += 1;
        let mut pids = vec![std::process::id()];
        if !(self.hide_first && self.listings == 1) {
            pids.extend(self.children.iter_mut().filter_map(|c| c.try_wait().unwrap().is_none().then(|| c.id())));
        }
        if self.listings == self.after {
            (self.change)(self);
        }
        pids
    }

    /// Run `work` with this case's listing, and return its result with the case.
    fn during<T>(self, work: impl FnOnce(&Ctx) -> T) -> (T, Self) {
        let ctx = self.ctx.clone();
        CASE.with(|slot| *slot.borrow_mut() = Some(self));
        let result = work(&ctx);
        let case = CASE.with(|slot| slot.borrow_mut().take().unwrap());
        assert!(case.listings >= case.after, "only {} listings, so the change never happened", case.listings);
        (result, case)
    }

    /// The processes the last part of `down` finds: the commands that still run.
    fn after_down(self) -> (Vec<u32>, Self) {
        self.during(|ctx| {
            let exempt = commands::Exempt::load(&ctx.state, Some(&ctx.root));
            commands::after_down(&ctx.state, &ctx.root, &[], &exempt).unwrap().iter().filter_map(|c| c.pid).collect()
        })
    }

    fn down(self, purge: bool) -> (stack::error::Result<bool>, Self) {
        self.during(|ctx| session::down(ctx, &session::DownOptions { purge, ..Default::default() }).map(|r| r.confirmed))
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The PIDs listed for this thread's case, written to `buffer`: how many, or a size that is enough.
unsafe fn listed(buffer: *mut i32, bytes: i32) -> i32 {
    if buffer.is_null() {
        return 16;
    }
    let pids = CASE.with(|slot| slot.borrow_mut().as_mut().map(Case::list).unwrap_or_default());
    assert!(pids.len() * 4 <= bytes as usize);
    for (i, pid) in pids.iter().enumerate() {
        buffer.add(i).write(*pid as i32);
    }
    pids.len() as i32
}

#[no_mangle]
unsafe extern "C" fn proc_listallpids(buffer: *mut i32, bytes: i32) -> i32 {
    listed(buffer, bytes)
}

#[no_mangle]
unsafe extern "C" fn proc_listpids(_kind: u32, _of: u32, buffer: *mut i32, bytes: i32) -> i32 {
    4 * listed(buffer, bytes)
}

#[test]
#[ignore = "the processes the other tests start"]
fn child() {
    let say = || {
        print!("!");
        std::io::stdout().flush().unwrap();
    };
    let then = std::env::var("THEN").unwrap();
    let argument = |at: usize| unsafe { *(*libc::_NSGetArgv()).add(at) };
    let title = |joined: bool| unsafe {
        if then == TITLE {
            argument(1).sub(1).write(if joined { b' ' } else { 0 } as libc::c_char);
        } else if then == SHIFTED {
            argument(4).add(2).write(if joined { 0 } else { b'n' } as libc::c_char);
            argument(4).add("--nocapture".len()).write(if joined { b' ' } else { 0 } as libc::c_char);
        }
    };
    title(true);
    say();
    std::io::stdin().read_exact(&mut [0]).unwrap();
    let mut next = Command::new(std::env::current_exe().unwrap());
    next.args(["--exact", "child", "--ignored", "--nocapture"]).env_clear().env("THEN", "");
    match then.as_str() {
        MARKED => panic!("{}", next.env(COMMAND_VAR, std::env::var("NEXT").unwrap()).exec()),
        BARE => panic!("{}", next.exec()),
        TITLE | SHIFTED => {
            title(false);
            say();
            std::thread::sleep(Duration::from_secs(60));
        }
        HIDDEN => panic!("{}", Command::new("/bin/sh").args(["-c", "printf '!'; read line"]).exec()),
        _ => std::thread::sleep(Duration::from_secs(60)),
    }
}

/// The process carrying the mark ends as another one, seen without it before, becomes one.
fn hand_over(case: &mut Case) {
    case.tell(1);
    assert!(case.carries(1).1);
    case.end(0);
}

#[test]
fn a_service_process_started_after_the_first_listing_is_stopped() {
    let (result, mut case) = Case::new(1, |case| case.spawn(&[TOKEN_VAR], "")).down(false);
    assert!(result.unwrap());
    assert!(!case.runs(0));
}

#[test]
fn a_command_started_after_the_first_listing_is_found() {
    let (found, case) = Case::new(1, |case| case.spawn(&[COMMAND_VAR], "")).after_down();
    assert_eq!(found, [case.children[0].id()]);
}

#[test]
fn a_command_that_a_process_already_read_becomes_is_found() {
    let shells = hides("a shell that becomes a command");
    for (after, shell) in [(1, false), (1, true), (2, false), (2, true)].into_iter().filter(|(_, shell)| !shell || shells) {
        let mut case = Case::new(after, hand_over);
        case.spawn(&[COMMAND_VAR], "");
        if shell {
            case.spawn_shell();
        } else {
            case.spawn(&[], MARKED);
        }
        let (found, case) = case.after_down();
        assert_eq!(found, [case.children[1].id()], "after listing {after}, a shell: {shell}");
    }
}

#[test]
fn a_command_whose_title_hid_its_mark_is_found() {
    for title in [TITLE, SHIFTED] {
        let mut case = Case::new(2, |case| {
            case.tell(0);
            assert!(case.carries(0).1);
        });
        case.spawn_titled(title);
        let pid = case.children[0].id();
        assert_eq!(case.after_down().0, [pid], "{title}");
    }
}

#[test]
fn nothing_read_before_a_long_listing_is_relied_on_after_it() {
    if !hides("what was read before a long listing") {
        return;
    }
    let mut case = Case::new(2, |case| {
        case.tell(0);
        assert!(case.carries(0).1);
        std::thread::sleep(Duration::from_millis(5100));
    });
    case.spawn_perl();
    let pid = case.children[0].id();
    assert_eq!(case.after_down().0, [pid]);
}

#[test]
fn a_command_whose_parent_ends_after_a_listing_is_found() {
    for after in 1..=2 {
        let mut case = Case::new(after, |case| {
            case.spawn(&[COMMAND_VAR], "");
            case.end(0);
        });
        case.spawn(&[COMMAND_VAR], "");
        let (found, case) = case.after_down();
        assert_eq!(found, [case.children[1].id()], "after listing {after}");
    }
}

#[test]
fn a_command_missing_from_the_first_listing_is_found() {
    let mut case = Case::new(1, |_| {});
    case.hide_first = true;
    case.spawn(&[COMMAND_VAR], "");
    let (found, case) = case.after_down();
    assert_eq!(found, [case.children[0].id()]);
}

#[test]
fn a_command_that_drops_or_hides_its_mark_is_never_signalled() {
    let hidden = hides("a command that hides its mark");
    for then in [BARE, HIDDEN].into_iter().filter(|then| *then != HIDDEN || hidden) {
        for after in 1..=3 {
            let mut case = Case::new(after, |case| {
                case.tell(0);
                assert_eq!(case.carries(0), (false, false));
            });
            case.spawn(&[TOKEN_VAR, COMMAND_VAR], then);
            let (_, mut case) = case.down(false);
            std::thread::sleep(Duration::from_millis(20));
            assert!(case.runs(0), "{then} after listing {after}");
        }
    }
}

#[test]
fn a_purge_keeps_the_data_while_a_command_runs_whenever_it_took_over() {
    for after in 1..=5 {
        let mut case = Case::new(after, hand_over);
        let (dir, state) = (case.ctx.data.join("db"), case.ctx.state.clone());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kept"), "").unwrap();
        std::fs::write(case.ctx.data.join("db.stack-checkout"), format!("{{\"checkout\":\"{}\"}}", case.token)).unwrap();
        let (location, identity) = datadirs::locate(&dir);
        let supervisor = datadirs::Supervisor { retired_binary: None, state_dir: PathBuf::from(case.dir.path()).join("supervisor"), id: "db".into() };
        let entry = datadirs::Entry {
            project: case.ctx.root.clone(),
            service: "db".into(),
            dir: dir.clone(),
            checkout: case.token.clone(),
            supervisor: Some(supervisor),
            location,
            identity,
            project_at: checkout::Recorded::of(&case.ctx.root),
        };
        datadirs::record_all(&state, vec![entry]).unwrap();
        case.spawn(&[COMMAND_VAR], "");
        case.spawn(&[], MARKED);
        let (result, mut case) = case.down(true);
        assert_eq!(result.unwrap_err().code, "stop_unconfirmed", "after listing {after}");
        assert!(case.runs(1) && dir.join("kept").exists(), "after listing {after}");
    }
}
