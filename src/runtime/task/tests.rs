use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

/// One row of the parity table: a task body and its arguments, and what the task printed and
/// exited with under `mise run --skip-deps --no-timings <task> -- <args>`, recorded with mise
/// 2026.9.18 (macOS arm64, `/bin/sh`, isolated `HOME` and mise directories).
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
        case: "characters mise left unquoted",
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

/// Run `body` with `args` as the task runner builds it, in `cwd` with `env` added.
fn run(body: &str, args: &[&str], cache: &Path, env: &[(&str, &str)]) -> (String, i32, TaskCommand) {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let task = command(body, &args, cache).unwrap();
    let out = Command::new(&task.argv[0])
        .args(&task.argv[1..])
        .envs(env.iter().copied())
        .current_dir(cache)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (String::from_utf8(out.stdout).unwrap(), out.status.code().expect("exited"), task)
}

#[test]
fn task_bodies_run_as_mise_2026_9_18_ran_them() {
    let cache = tempfile::tempdir().unwrap();
    for row in ROWS {
        let (stdout, exit, _) = run(row.body, row.args, cache.path(), &[]);
        assert_eq!((stdout.as_str(), exit), (row.stdout, row.exit), "{}: {:?} {:?}", row.case, row.body, row.args);
    }
}

#[test]
fn a_shell_body_runs_in_sh_with_errexit_and_the_script_as_one_argument() {
    let args = ["a".to_string(), "b c".to_string()];
    let task = command("  printf '[%s]'\n", &args, Path::new("/nonexistent")).unwrap();
    assert_eq!(task.argv, ["sh", "-o", "errexit", "-c", "printf '[%s]' a 'b c'", "sh"]);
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

/// The one deliberate difference: mise left `{a,b}` unquoted, and bash as `sh` expanded it.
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
    assert_eq!(task.argv, [script.to_string_lossy().into_owned()]);
    assert_eq!((stdout.trim_end(), exit), (script.to_str().unwrap(), 0));
    assert!(script.starts_with(cache.path().canonicalize().unwrap().join("tasks")), "{}", script.display());
    // Written trimmed, as mise wrote it: the `#!` first, no trailing newline.
    assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho \"$0\"");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&script), mode(script.parent().unwrap())), (0o700, 0o700));
    drop(task);
    assert!(!script.parent().unwrap().exists());
}

#[test]
fn scripts_left_by_ended_processes_are_swept_and_live_ones_kept() {
    let cache = tempfile::tempdir().unwrap();
    let parent = cache.path().join("tasks");
    // A process that has ended: a child already reaped.
    let mut child = Command::new("true").spawn().unwrap();
    let ended = child.id();
    child.wait().unwrap();
    let stale = parent.join(format!("{ended}-stale"));
    let live = parent.join(format!("{}-live", std::process::id()));
    let other = parent.join("not-a-pid");
    for dir in [&stale, &live, &other] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let task = command("#!/bin/sh\ntrue\n", &[], cache.path()).unwrap();
    assert!(!stale.exists() && live.exists() && other.exists());
    drop(task);
}

#[test]
fn template_syntax_is_refused_with_a_migration_message() {
    for body in ["echo {{ env.HOME }}", "{% if x %}a{% endif %}", "echo ${#VAR} {# note #}"] {
        let e = check_body("t", "project", body).unwrap_err();
        assert_eq!(e.code, "manifest_invalid", "{body}");
        assert!(e.message.contains("tasks.t (project) contains template syntax"), "{}", e.message);
        assert!(e.hint.as_deref().unwrap().contains("$VAR"), "{e:?}");
    }
    for body in ["printf '[%s]'", "echo \"${HOME}\" { a; }", "echo '{''{'"] {
        check_body("t", "project", body).unwrap();
    }
}
