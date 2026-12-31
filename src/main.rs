use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use stack::door::{self, Far};
use stack::error::{io_error, Result, StackError};
use stack::home::Home;
use stack::{contract, drive, local, mcp, verbs};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::process::ExitCode;

const GUIDE: &str =
    "How to write an experiment, an exam and a policy: https://github.com/usharma123/stack/tree/main/docs";

#[derive(Parser)]
#[command(name = "stack", version, about = env!("CARGO_PKG_DESCRIPTION"), after_help = GUIDE)]
struct Cli {
    /// Answer with one JSON object
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check an experiment: what it would start and the most it can cost
    Plan {
        /// A JSON file, or - for the standard input
        experiment: String,
    },
    /// Store a file or directory and get the name of its bytes
    Put {
        /// A file or directory, or a public model at the Hugging Face Hub as hf://ORG/REPO@COMMIT
        path: String,
    },
    /// Start an experiment: a job, an engine that serves, a measurement or an exam. It goes on by itself
    Run {
        /// A JSON file, or - for the standard input
        experiment: String,
        /// A name for this request: asking again with it is the same run
        #[arg(long, value_name = "NAME")]
        key: Option<String>,
        /// Wait for its end, but no longer than this. The run goes on after that
        #[arg(long, value_name = "SECONDS")]
        wait: Option<u64>,
    },
    /// Show one run with its result, or all Lines and the last 50 runs, what each came from and how it did
    Status {
        /// A run, such as r7, or its key. Without it, all Lines and the last 50 runs
        run: Option<String>,
        /// Wait for its end, but no longer than this. The run goes on after that
        #[arg(long, value_name = "SECONDS")]
        wait: Option<u64>,
    },
    /// Show the end of what the programs of a run printed, while they run or after. Not for an exam
    Logs {
        /// A run, such as r7, or its key
        run: String,
        /// How much of it
        #[arg(long, default_value_t = 4000, value_parser = clap::value_parser!(u64).range(1..))]
        bytes: u64,
    },
    /// Ask for the exam of a Line. A pass makes the recipe its best version, and every exam is charged to the allowance
    Submit {
        /// The name of the Line, as in its policy
        line: String,
        /// A run whose recipe to submit, or a JSON file with a recipe
        recipe: String,
        /// Why it should be better
        #[arg(long, value_name = "TEXT")]
        hypothesis: Option<String>,
        /// A name for this request: asking again with it is the same run
        #[arg(long, value_name = "NAME")]
        key: Option<String>,
        /// Only say how large the exam would be. Starts nothing and costs nothing
        #[arg(long)]
        plan: bool,
        /// Wait for the verdict, but no longer than this. The exam goes on after that
        #[arg(long, value_name = "SECONDS")]
        wait: Option<u64>,
    },
    /// Measure the best version of a Line against its first one. If it is no better, the version before it is the best again
    Audit {
        /// The name of the Line, as in its policy
        line: String,
        /// A name for this request: asking again with it is the same run
        #[arg(long, value_name = "NAME")]
        key: Option<String>,
        /// Wait for the verdict, but no longer than this. The audit goes on after that
        #[arg(long, value_name = "SECONDS")]
        wait: Option<u64>,
    },
    /// Stop a run and everything it started
    Stop {
        /// A run, such as r7, or its key
        run: String,
    },
    /// Show all about a run and those it followed from, or a Line with what each candidate changed
    Why {
        /// A Line, a run or its key
        name: String,
    },
    /// Owner: keep experiments in this directory
    Init,
    /// Owner: seal an exam, or a policy with the exam it names. Nobody can edit what is sealed
    Seal {
        /// A JSON file, or - for the standard input
        file: String,
    },
    /// Owner: allow runs to cost money, in all and until a day
    Grant {
        /// Dollars in all, such as 12.50, with what was already spent
        usd: String,
        /// How many of them, the last ones, pay for exams only
        #[arg(long, default_value = "0", value_name = "USD")]
        for_exams: String,
        /// Days until it expires, 36500 at most
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u64).range(..=36500))]
        days: u64,
    },
    /// Owner: go back to an earlier version of a Line, which is then the one to export
    Revert {
        line: String,
        /// Its number, as `stack why` shows it
        version: usize,
        /// Also make it the version that candidates compete with
        #[arg(long)]
        best: bool,
    },
    /// Owner: write the version of a Line that is in use, with its files, to a new directory
    Export {
        line: String,
        /// A directory that does not exist yet
        directory: String,
    },
    /// Serve the commands of agents as MCP tools on the standard input and output
    Mcp,
    /// Answer one request of an agent on another machine. SSH starts it for the agent's key
    #[command(hide = true)]
    Door {
        /// The name of the agent, as runs show it
        agent: String,
        /// The most bytes that the whole project may take. When it is full, the door takes no files and no runs
        #[arg(long, default_value_t = 2_000_000_000, value_name = "NUMBER")]
        most_bytes: u64,
    },
    #[command(hide = true)]
    Work { run: String },
    #[command(hide = true)]
    Hold { dir: PathBuf },
}

/// A parent that ignores SIGCHLD would otherwise make every wait for a child fail.
fn wait_for_children() {
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
}

fn waited(home: &Home, told: Value, wait: Option<u64>) -> Result<Value> {
    match (told["run"].as_str(), wait) {
        (Some(run), Some(wait)) => verbs::status(home, Some(run), wait),
        _ => Ok(told),
    }
}

/// Send `command` to the project on another machine.
fn send(far: &Far, command: Command) -> Result<Value> {
    let written = |path: String| match path.as_str() {
        "-" => serde_json::from_reader(std::io::stdin()).map_err(|e| StackError::new("file_invalid", e.to_string())),
        _ => Ok(json!(path)),
    };
    let (op, input, wait) = match command {
        Command::Plan { experiment } => ("plan", json!({ "experiment": written(experiment)? }), None),
        Command::Put { path } => ("put", json!({ "path": path }), None),
        Command::Run { experiment, key, wait } => {
            ("run", json!({ "experiment": written(experiment)?, "key": key }), wait)
        }
        Command::Status { run, wait } => ("status", json!({ "name": run }), wait),
        Command::Logs { run, bytes } => ("logs", json!({ "name": run, "bytes": bytes }), None),
        Command::Submit { line, recipe, hypothesis, key, plan, wait } => {
            let recipe = written(recipe)?;
            let entry = json!({ "line": line, "recipe": recipe, "hypothesis": hypothesis, "key": key, "plan": plan });
            ("submit", entry, wait)
        }
        Command::Audit { line, key, wait } => ("audit", json!({ "line": line, "key": key }), wait),
        Command::Stop { run } => ("stop", json!({ "name": run }), None),
        Command::Why { name } => ("why", json!({ "name": name }), None),
        _ => {
            return Err(StackError::new("owner_only", "this command works only on the machine that has the project")
                .hint("STACK_HOME names a project on another machine; its owner can use the command there"))
        }
    };
    far.wait(far.call(op, input)?, wait.unwrap_or(0))
}

fn answer(command: Command) -> Result<Value> {
    if let Some(far) = Far::named() {
        return send(&far, command);
    }
    if matches!(command, Command::Init) {
        return verbs::init();
    }
    let home = &Home::find(&std::env::current_dir().map_err(|e| io_error("the current directory", e))?)?;
    if !matches!(command, Command::Work { .. }) {
        drive::revive(home)?;
    }
    match command {
        Command::Plan { experiment } => verbs::plan_file(home, &experiment.as_str().into()),
        Command::Put { path } => verbs::put(home, &path),
        Command::Run { experiment, key, wait } => {
            waited(home, verbs::run(home, &experiment.as_str().into(), key.as_deref())?, wait)
        }
        Command::Status { run, wait } => verbs::status(home, run.as_deref(), wait.unwrap_or(0)),
        Command::Logs { run, bytes } => verbs::logs(home, &run, bytes),
        Command::Submit { line, recipe, hypothesis, key, plan, wait } => {
            waited(home, verbs::submit(home, &line, &recipe.as_str().into(), hypothesis, key.as_deref(), plan)?, wait)
        }
        Command::Audit { line, key, wait } => waited(home, verbs::audit(home, &line, key.as_deref())?, wait),
        Command::Stop { run } => verbs::stop(home, &run),
        Command::Why { name } => verbs::why(home, &name),
        Command::Seal { file } => verbs::seal(home, &file.as_str().into()),
        Command::Grant { usd, for_exams, days } => verbs::grant(home, &usd, &for_exams, days),
        Command::Revert { line, version, best } => verbs::revert(home, &line, version, best),
        Command::Export { line, directory } => verbs::export(home, &line, &directory),
        Command::Work { run } => drive::work(home, &run).map(|()| Value::Null),
        Command::Init | Command::Mcp | Command::Door { .. } | Command::Hold { .. } => unreachable!("answered before"),
    }
}

/// `value` for a person: one fact per line, what belongs together indented.
fn show(value: &Value, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    let mut entry = |name: &str, value: &Value| match value {
        Value::Null => {}
        Value::Array(items) if items.is_empty() => out.push_str(&format!("{pad}{name} none\n")),
        Value::Object(_) | Value::Array(_) => {
            out.push_str(&format!("{pad}{name}\n"));
            show(value, indent + 1, out);
        }
        Value::String(text) => out.push_str(&format!("{pad}{name} {}\n", text.replace('\n', &format!("\n{pad}  ")))),
        value => out.push_str(&format!("{pad}{name} {value}\n")),
    };
    match value {
        Value::Object(fields) => fields.iter().for_each(|(name, value)| entry(&format!("{name}:"), value)),
        Value::Array(items) => items.iter().for_each(|value| entry("-", value)),
        value => entry("", value),
    }
}

/// The exit code for an answer to a command that waited: 0 if the run succeeded and, if it was an exam, its candidate
/// was kept.
fn waited_for(told: &Value) -> u8 {
    let result = &told["end"]["result"];
    u8::from(told["state"] != "succeeded" || result["verdict"].is_object() && result["kept_as"].is_null())
}

/// Print `text`. Whoever reads it may have seen enough and gone.
fn say(text: &str) -> Result<()> {
    match std::io::stdout().write_all(text.as_bytes()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(io_error("the standard output", e)),
        _ => Ok(()),
    }
}

/// Who updated from the older product has its databases still running.
const DATABASES: &str = "this is a command of Stack 0.3.1 and older, a tool for development databases. \
    To get it back: npm install --global @ushawarma/stack@0.3.1";

fn main() -> ExitCode {
    wait_for_children();
    let name = std::env::args().skip(1).find(|word| !word.starts_with('-')).unwrap_or_default();
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        let mut wrong = StackError::new("usage", e.to_string().trim());
        if matches!(name.as_str(), "up" | "down" | "env" | "setup" | "gc") {
            wrong = wrong.hint(DATABASES);
        }
        if !e.use_stderr() || !std::env::args().any(|word| word == "--json") {
            _ = e.print();
            wrong.hint.iter().for_each(|hint| eprintln!("\nhint: {hint}"));
            std::process::exit(e.exit_code())
        }
        println!("{}", contract::envelope(&name, Err(wrong)));
        std::process::exit(2)
    });
    let waits = matches!(
        cli.command,
        Command::Run { wait: Some(_), .. }
            | Command::Status { run: Some(_), wait: Some(_) }
            | Command::Submit { wait: Some(_), plan: false, .. }
            | Command::Audit { wait: Some(_), .. }
    );
    let result = match cli.command {
        Command::Hold { dir } => local::hold(&dir),
        Command::Mcp => mcp::serve().map(|()| Value::Null),
        Command::Door { agent, most_bytes } => door::serve(&agent, most_bytes).map(|()| Value::Null),
        command => answer(command),
    };
    let code = match &result {
        Ok(told) if waits => waited_for(told),
        Ok(_) => 0,
        Err(e) => contract::exit_code(e),
    };
    let said = match result {
        Ok(Value::Null) => Ok(()),
        result if cli.json => say(&format!("{}\n", contract::envelope(&name, result))),
        Ok(value) => {
            let mut text = String::new();
            show(&value, 0, &mut text);
            say(&text)
        }
        Err(e) => Err(e),
    };
    if let Err(e) = said {
        eprintln!("{e}");
        e.details.iter().for_each(|detail| eprintln!("  {detail}"));
        return ExitCode::from(code.max(1));
    }
    ExitCode::from(code)
}
