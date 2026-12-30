//! The backend that starts programs on this machine. Every launch has a directory `runs/<key>/` and a
//! process, its holder, that starts the program, ends it in time and writes down how it ended.
//!
//! | file | |
//! |---|---|
//! | `order.json` | what was asked, or `null` for a key that was looked for and can never be used |
//! | `lock` | locked while a holder lives, and while someone does the work of a dead one |
//! | `queued` | what the launch waits for, or waited for |
//! | `running.json` | written by the program's process before it becomes the program |
//! | `stop` | asks the holder to end |
//! | `ending` | why the holder ends the program, from before it takes no more requests |
//! | `ended.json` | how it ended: nothing of it runs and nothing will start |
//! | `log`, `out/`, `work/` | what the program printed, what it wrote, and where it was started |

use crate::adapter::{Backend, Launch, Order, Phase, Seen, Site};
use crate::error::{io_error, Result, StackError};
use crate::front::Front;
use crate::home::{make_dir, write};
use crate::process::{self, DRIVER};
use crate::procinfo::{self, Process};
use crate::spec::Place;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, UdpSocket};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

const MAX_SECONDS: u64 = 7 * 86_400;
/// Names a launch in the environment of everything it starts.
const MARK: &str = "STACK_RUN";
/// How often a holder looks whether something has changed.
const STEP: Duration = Duration::from_millis(50);
/// How much longer than its grace a holder may take to end a launch.
const SLACK: Duration = Duration::from_secs(5);

pub struct Local {
    pub runs: PathBuf,
    /// The command that becomes the holder of the directory added to it.
    pub hold: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "op", content = "in", rename_all = "snake_case", deny_unknown_fields)]
enum Question {
    Describe {},
    Quote { launch: Launch, place: Place },
    Submit(Order),
    Find { key: String },
    Observe { handle: String },
    Stop { handle: String },
    Logs { handle: String, bytes: u64 },
    Fetch { handle: String, into: PathBuf },
    Keep(IgnoredAny),
}

/// A launch that was accepted.
struct Launched {
    dir: PathBuf,
    order: Order,
}

/// What is known of a program from its start on.
#[derive(Serialize, Deserialize)]
struct Running {
    program: Process,
    boot: String,
    seen: Seen,
}

/// The launch that had the GPU last.
#[derive(Serialize, Deserialize)]
struct Last {
    key: String,
    dir: PathBuf,
}

impl Last {
    /// End what is left of it. Its directory may be gone or moved, so then only its mark tells what is its.
    fn finish(&self) -> Result<()> {
        if let Some(launch) = Launched::at(&self.dir).ok().flatten().filter(|launch| launch.order.key == self.key) {
            return launch.finish().map(drop);
        }
        let mark = mark(&self.key);
        match process::stop(|p| p.carries(&mark), SLACK).map_err(|e| io_error("processes", e))? {
            left if left.is_empty() => Ok(()),
            left => Err(StackError::new("still_running", format!("{left:?} still run"))),
        }
    }
}

/// The entry in the environment of everything that the launch `key` starts.
fn mark(key: &str) -> String {
    format!("{MARK}={key}")
}

/// The body of `stack hold <dir>`. [`Local`] starts it with the locked `lock` as its stdin, so the
/// lock is held from before the holder lives until it is gone, however it goes.
pub fn hold(dir: &Path) -> ! {
    let held = Launched::at(dir).and_then(|launch| launch.map_or(Ok(()), |launch| launch.hold()));
    if let Err(e) = &held {
        eprintln!("{e}");
    }
    std::process::exit(held.is_err().into())
}

/// A refusal in the form of an adapter program's.
fn refuse(code: &str, field: &str, why: impl Into<String>) -> StackError {
    let why = why.into();
    StackError::new("refused", why.clone()).details(vec![json!({ "code": code, "why": why, "field": field })])
}

/// The name of this machine's chip.
static CHIP: LazyLock<String> = LazyLock::new(|| {
    let linux = || {
        let text = fs::read_to_string("/proc/cpuinfo").ok()?;
        text.lines().find_map(|line| Some(line.strip_prefix("model name")?.split_once(": ")?.1.to_string()))
    };
    let mac = || {
        let asked = Command::new("/usr/sbin/sysctl").args(["-n", "machdep.cpu.brand_string"]).output().ok()?;
        Some(String::from_utf8(asked.stdout).ok()?.trim().to_string())
    };
    linux().or_else(mac).filter(|name| !name.is_empty()).unwrap_or_else(|| std::env::consts::ARCH.into())
});

fn check(launch: &Launch, place: &Place) -> Result<()> {
    let one = matches!(&launch.roles[..], [role] if !role.argv.is_empty());
    let other = place.device.as_ref().is_some_and(|device| *device != *CHIP);
    let long = launch.grace_s.max(place.max_seconds) > MAX_SECONDS;
    let wrong = [
        (!one, "unsupported", "launch.roles", "a launch on this machine is one program"),
        (launch.image.is_some(), "unsupported", "launch.image", "this machine starts programs without an image"),
        (place.gpus > 1, "no_capacity", "place.gpus", "this machine has one GPU"),
        (other, "no_capacity", "place.device", "this machine has no such device"),
        (long, "over_limit", "place.max_seconds", "a program and its grace last at most seven days here"),
    ];
    match wrong.iter().find(|(applies, ..)| *applies) {
        Some((_, code, field, why)) => Err(refuse(code, field, *why)),
        None => Ok(()),
    }
}

fn seen(phase: Phase, reason: Option<String>) -> Seen {
    Seen {
        phase,
        exit: None,
        reason,
        device: None,
        urls: BTreeMap::new(),
        generation: None,
        seconds: None,
        usd_micro: 0,
    }
}

fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| io_error(path.display(), e.into())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path.display(), e)),
    }
}

/// Put `value` at `path`, on disk and whole. False if something is there, which then stays. A part that a dead
/// process left may be another name of what is at `path`: it is removed, never written to.
fn create(path: &Path, value: &impl Serialize) -> Result<bool> {
    let part = path.with_extension(format!("{}-{:?}", std::process::id(), thread::current().id()));
    let put = || {
        _ = fs::remove_file(&part);
        let mut file = File::create_new(&part)?;
        file.write_all(&serde_json::to_vec(value)?)?;
        file.sync_all()?;
        let created = fs::hard_link(&part, path);
        fs::remove_file(&part)?;
        File::open(path.parent().unwrap_or(Path::new("/")))?.sync_all()?;
        match created {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            created => created.map(|()| true),
        }
    };
    put().map_err(|e| io_error(path.display(), e))
}

/// Open a file to lock it or to look at it, and make it if it is not there.
fn open(path: &Path) -> Result<File> {
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path);
    file.map_err(|e| io_error(path.display(), e))
}

/// A port on which a program can listen. No connection gets it before the program does, because it is lower than those
/// that a system gives to connections, and no other launch while the socket lives, which has the same number for UDP.
/// The program gets the socket too, because it may outlive its holder.
fn reserve() -> io::Result<UdpSocket> {
    let mut ports = (0..1000).map(|n| ("127.0.0.1", 23_000 + ((std::process::id() + n) % 1000) as u16));
    let free = |port| UdpSocket::bind(port).and_then(|held| TcpListener::bind(port).map(|_| held)).ok();
    ports.find_map(free).ok_or_else(|| io::ErrorKind::AddrInUse.into())
}

/// Whether `file` is now locked by this process. The lock ends with the last process that has `file`.
fn lock(file: &File) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(io_error("lock", e)),
    }
}

impl Backend for Local {
    fn call(&self, op: &str, input: Value) -> Result<Value> {
        let question = serde_json::from_value(json!({ "op": op, "in": input }));
        Ok(match question.map_err(|e| refuse("unsupported", op, e.to_string()))? {
            Question::Describe {} => json!(Site {
                devices: vec![CHIP.clone()],
                max_gpus: 1,
                max_seconds: MAX_SECONDS,
                images: false,
                together: false,
                hub: false,
                idle: true,
                containment: "none".into(),
                enforces: Vec::new(),
            }),
            Question::Quote { launch, place } => check(&launch, &place).map(|()| json!(0))?,
            Question::Submit(order) => json!(self.submit(order)?),
            Question::Find { key } => {
                json!(self.claim(&key, None)?.iter().map(|launch| &launch.order.key).collect::<Vec<_>>())
            }
            Question::Observe { handle } => json!(self.launched(&handle)?.observe()?),
            Question::Stop { handle } => {
                let launch = self.launched(&handle)?;
                open(&launch.dir.join("stop"))?;
                launch.finish().map(|_| Value::Null)?
            }
            Question::Logs { handle, bytes } => json!(self.launched(&handle)?.logs(bytes)?),
            Question::Fetch { handle, into } => self.launched(&handle)?.fetch(&into).map(|()| Value::Null)?,
            Question::Keep(_) => Value::Null,
        })
    }
}

impl Local {
    /// The directory of a launch. The key is its name, and the handle too.
    fn dir(&self, key: &str) -> Result<PathBuf> {
        let plain = key.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
        if !plain || key.trim_matches('.').is_empty() {
            let why = format!("{key:?} cannot name a launch: use letters, digits, `-`, `_` and `.`");
            return Err(refuse("unsupported", "key", why));
        }
        std::path::absolute(self.runs.join(key)).map_err(|e| io_error(key, e))
    }

    fn launched(&self, handle: &str) -> Result<Launched> {
        let launch = Launched::at(&self.dir(handle)?)?;
        launch.ok_or_else(|| StackError::new("launch_unknown", format!("there is no launch {handle}")))
    }

    /// Give `key` to `order`, or to nothing for good, unless it is taken. The launch it names from now on.
    fn claim(&self, key: &str, order: Option<&Order>) -> Result<Option<Launched>> {
        let dir = self.dir(key)?;
        make_dir(&dir.join("out"))?;
        create(&dir.join("order.json"), &order)?;
        Launched::at(&dir)
    }

    /// Start a holder for `order`, unless its key had one that started the program or ended. Whoever has the
    /// lock without a sign of a holder may die before it starts one, so this waits a while for either.
    fn submit(&self, order: Order) -> Result<String> {
        let conflict = || refuse("conflict", "key", format!("{} names another order, or was given up", order.key));
        let known = load::<Option<Order>>(&self.dir(&order.key)?.join("order.json"))?;
        if known.is_some_and(|known| known.as_ref() != Some(&order)) {
            return Err(conflict());
        }
        check(&order.launch, &order.place)?;
        if let Some(id) = order.launch.roles[0].mounts.values().find(|id| !order.paths.contains_key(*id)) {
            return Err(refuse("unsupported", "paths", format!("nothing says where the artifact {id} is")));
        }
        let handle = order.key.clone();
        let claimed = self.claim(&handle, Some(&order))?.filter(|launch| launch.order == order);
        let dir = claimed.ok_or_else(conflict)?.dir;
        let held = open(&dir.join("lock"))?;
        let has = |files: &[&str]| files.iter().any(|file| dir.join(file).exists());
        let limit = Instant::now() + SLACK;
        while !lock(&held)? {
            if has(&["queued", "running.json", "ended.json"]) {
                return Ok(handle);
            }
            if Instant::now() > limit {
                return Err(StackError::new("still_starting", format!("another process is starting {handle}")));
            }
            thread::sleep(STEP / 10);
        }
        if has(&["running.json", "ended.json"]) {
            return Ok(handle);
        }
        _ = fs::remove_file(dir.join("queued"));
        let log = open(&dir.join("holder.log"))?;
        let mut holder = Command::new(&self.hold[0]);
        holder.args(&self.hold[1..]).arg(&dir).env_remove(MARK).env_remove(DRIVER).stdin(held).stderr(log);
        holder.stdout(Stdio::null());
        let mut holder = process::detach(&mut holder).spawn().map_err(|e| io_error(&self.hold[0], e))?;
        thread::spawn(move || holder.wait());
        Ok(handle)
    }
}

impl Launched {
    fn at(dir: &Path) -> Result<Option<Self>> {
        let order = load::<Option<Order>>(&dir.join("order.json"))?.flatten();
        Ok(order.map(|order| Self { dir: dir.into(), order }))
    }

    fn running(&self) -> Result<Option<Running>> {
        load(&self.dir.join("running.json"))
    }

    fn ended(&self) -> Result<Option<Seen>> {
        load(&self.dir.join("ended.json"))
    }

    /// The program, if it was started in this boot.
    fn program(&self) -> Result<Option<Process>> {
        let running = self.running()?.filter(|running| running.boot == procinfo::boot());
        Ok(running.map(|running| running.program))
    }

    /// Recognises the processes of the launch: by its mark, and by the session and group of its program
    /// while that is `reserved` or still there. After that the number of the program may be a stranger's.
    fn ours(&self, reserved: bool) -> Result<impl Fn(&Process) -> bool> {
        let mark = mark(&self.order.key);
        let leader = self.program()?.filter(|program| reserved || program.alive());
        Ok(move |p: &Process| {
            leader.as_ref().is_some_and(|leader| [p.group, p.session()].contains(&leader.pid)) || p.carries(&mark)
        })
    }

    fn left(&self, processes: Vec<Process>) -> StackError {
        let pids: Vec<u32> = processes.iter().map(|p| p.pid).collect();
        let why = format!("{} has not ended; of its processes these still run: {pids:?}", self.order.key);
        StackError { retryable: true, ..StackError::new("still_running", why) }
            .details(processes.iter().map(|p| json!(p)).collect())
    }

    /// Stop everything of the launch that can be found, or name what is left.
    fn clear(&self, reserved: bool) -> Result<()> {
        let left = process::stop(self.ours(reserved)?, Duration::from_secs(self.order.launch.grace_s));
        match left.map_err(|e| io_error("processes", e))? {
            left if left.is_empty() => Ok(()),
            left => Err(self.left(left)),
        }
    }

    /// Write down how the launch ended. Nothing of it may run any more.
    fn end(&self, phase: Phase, exit: Option<i32>, reason: String, ran: Option<Duration>) -> Result<Seen> {
        let seconds = ran.map(|ran| ran.as_millis().div_ceil(1000) as u64);
        let started = self.running()?.map(|running| running.seen);
        let (device, generation) = started.map_or((None, None), |seen| (seen.device, seen.generation));
        let seen = Seen { exit, device, generation, seconds, ..seen(phase, Some(reason)) };
        write(&self.dir.join("ended.json"), &serde_json::to_vec(&seen).expect("it serializes"))?;
        Ok(seen)
    }

    /// Wait until the holder has ended the launch, and do its work if it is dead.
    fn finish(&self) -> Result<Seen> {
        let held = open(&self.dir.join("lock"))?;
        let limit = Instant::now() + Duration::from_secs(self.order.launch.grace_s) + SLACK;
        loop {
            let dead = lock(&held)?;
            if let Some(seen) = self.ended()? {
                return Ok(seen);
            }
            if dead {
                self.clear(false)?;
                let log = self.dir.join("holder.log");
                let mut why = format!("no process holds it any more; {} may say why", log.display());
                if let Some(program) = self.program()? {
                    let all = procinfo::all().map_err(|e| io_error("processes", e))?;
                    let near: Vec<u32> = all.iter().filter(|p| p.session() == program.pid).map(|p| p.pid).collect();
                    if !near.is_empty() {
                        why += &format!("; {near:?} may be left of it, but do not carry its mark");
                    }
                }
                return self.end(Phase::Lost, None, why, None);
            }
            if Instant::now() > limit {
                let all = procinfo::all().map_err(|e| io_error("processes", e))?;
                let ours = self.ours(false)?;
                return Err(self.left(all.into_iter().filter(ours).collect()));
            }
            thread::sleep(STEP);
        }
    }

    /// While the holder ends what a program that is gone has left, this waits for it.
    fn observe(&self) -> Result<Seen> {
        if let Some(seen) = self.ended()? {
            return Ok(seen);
        }
        let held = !lock(&open(&self.dir.join("lock"))?)?;
        match self.running()? {
            Some(now) if held && now.boot == procinfo::boot() && now.program.alive() => {
                Ok(Seen { reason: fs::read_to_string(self.dir.join("ending")).ok(), ..now.seen })
            }
            None if held => {
                let reason = fs::read_to_string(self.dir.join("queued")).ok();
                Ok(seen(if reason.is_some() { Phase::Queued } else { Phase::Starting }, reason))
            }
            _ => self.finish(),
        }
    }

    fn logs(&self, bytes: u64) -> Result<String> {
        let path = self.dir.join("log");
        let mut log = open(&path)?;
        let mut tail = Vec::new();
        let size = log.seek(SeekFrom::End(0));
        size.and_then(|size| log.seek(SeekFrom::Start(size.saturating_sub(bytes))))
            .and_then(|_| log.take(bytes).read_to_end(&mut tail))
            .map_err(|e| io_error(path.display(), e))?;
        Ok(String::from_utf8_lossy(&tail).into_owned())
    }

    /// Copy `out/`, links followed. APFS shares the bytes until one side changes.
    fn fetch(&self, into: &Path) -> Result<()> {
        let io = |e| io_error(into.display(), e);
        fs::create_dir(into).map_err(io)?;
        let how = if cfg!(target_os = "macos") { "-cRL" } else { "-RL" };
        let copied = Command::new("cp").arg(how).arg(self.dir.join("out/.")).arg(into).output().map_err(io)?;
        match copied.status.success() {
            true => Ok(()),
            false => Err(io(io::Error::other(String::from_utf8_lossy(&copied.stderr).into_owned()))),
        }
    }

    /// The life of a holder.
    fn hold(&self) -> Result<()> {
        let path = std::env::home_dir().expect("a user has a home directory").join(".cache/stack-gpu");
        let gpu = if self.order.place.gpus > 0 {
            make_dir(path.parent().expect("it is in a directory"))?;
            Some(open(&path)?)
        } else {
            None
        };
        let wanted = path.with_file_name("stack-gpu-wanted");
        let waits = open(&wanted).ok().filter(|_| gpu.is_some());
        loop {
            if self.asked() {
                return self.end(Phase::Ended, None, "stopped".into(), None).map(drop);
            }
            if gpu.as_ref().map_or(Ok(true), |gpu| self.take(&path, gpu))? {
                break;
            }
            waits.as_ref().map(File::try_lock_shared);
            thread::sleep(STEP);
        }
        drop(waits);
        let begun = Instant::now();
        let ((exit, reason), ran) = match self.start() {
            Ok((program, _ports, front)) => (self.watch(program, begun, front, &wanted)?, Some(begun.elapsed())),
            Err(e) => ((None, format!("it did not start: {}", e.message)), None),
        };
        self.end(Phase::Ended, exit, reason, ran)?;
        gpu.map_or(Ok(()), |gpu| gpu.set_len(0)).map_err(|e| io_error(path.display(), e))
    }

    /// Wait until the program ends or has to, and end all of it. Its number stays reserved until it is waited
    /// for, after that. Its exit code, if it ended by itself, and why. Who waits for the GPU has the file `wanted` locked.
    /// Its time counts from `begun`, whatever happens to the clock of this machine.
    fn watch(
        &self,
        mut program: Child,
        begun: Instant,
        front: Option<Front>,
        wanted: &Path,
    ) -> Result<(Option<i32>, String)> {
        let running = self.running()?.expect("written before the program started");
        let waited = || open(wanted).and_then(|file| lock(&file)).is_ok_and(|free| !free);
        let [idle, gives_way] = self.order.place.patience().unwrap_or_default();
        let ending = |why: &'static str| {
            _ = fs::write(self.dir.join("ending"), why);
            Some(why)
        };
        let idle = |quiet: Duration| {
            let over = |limit: u64| quiet >= Duration::from_secs(limit);
            (idle.is_some_and(over) || gives_way.is_some_and(over) && waited()) && ending("idle").is_some()
        };
        let reason = loop {
            if !running.program.alive() {
                break None;
            }
            if self.asked() {
                break ending("stopped");
            }
            if begun.elapsed() >= Duration::from_secs(self.order.place.max_seconds) {
                break ending("time_limit");
            }
            if front.as_ref().is_some_and(|front| front.shut(idle)) {
                break Some("idle");
            }
            thread::sleep(STEP);
        };
        while let Err(e) = self.clear(true) {
            eprintln!("{e}");
        }
        let status = program.wait().map_err(|e| io_error("wait", e))?;
        Ok(match (reason, status.code()) {
            (Some(reason), _) => (None, reason.into()),
            (None, Some(code)) => (Some(code), format!("exit {code}")),
            (None, None) => (None, status.to_string()),
        })
    }

    fn asked(&self) -> bool {
        self.dir.join("stop").exists()
    }

    /// Take the machine's GPU, whose lock names the launch that had it last. Nothing of that one may
    /// run any more, also if its holder died. False, and the reason written down, while it is not free.
    fn take(&self, path: &Path, gpu: &File) -> Result<bool> {
        let io = |e| io_error(path.display(), e);
        let free = lock(gpu)?;
        let last: Option<Last> = serde_json::from_slice(&fs::read(path).map_err(io)?).ok();
        let last = last.filter(|last| last.dir != self.dir);
        let mut reason = last.as_ref().map_or("queued".into(), |last| format!("queued behind {}", last.key));
        if free {
            match last.map_or(Ok(()), |last| last.finish()) {
                Ok(()) => {
                    let this = Last { key: self.order.key.clone(), dir: self.dir.clone() };
                    fs::write(path, json!(this).to_string()).map_err(io)?;
                    return Ok(true);
                }
                Err(e) => reason += &format!(", which has not ended: {}", e.message),
            }
            gpu.unlock().map_err(io)?;
        }
        let queued = self.dir.join("queued");
        if fs::read_to_string(&queued).ok().as_ref() != Some(&reason) {
            write(&queued, reason.as_bytes())?;
        }
        Ok(false)
    }

    /// Start the program in a session of its own. An alarm ends it soon after its limit and grace, so
    /// that it has an end even if the holder is killed. Its process writes `running.json` before it becomes
    /// the program and has the lock until then: whoever gets the lock and finds no such file knows
    /// that nothing was started. Its ports are its own while the sockets are kept: see [`reserve`]. An engine that ends when
    /// nobody asks it is reached through a [`Front`].
    fn start(&self) -> Result<(Child, Vec<UdpSocket>, Option<Front>)> {
        let role = &self.order.launch.roles[0];
        let io = |e| io_error(&role.argv[0], e);
        let work = self.dir.join("work");
        make_dir(&work)?;
        let mounts = role.mounts.iter().map(|(name, id)| (format!("{{mount:{name}}}"), self.order.paths[id].clone()));
        let mut values: Vec<(String, String)> = mounts.collect();
        values.push(("{out}".into(), self.dir.join("out").display().to_string()));
        values.push(("{host}".into(), "127.0.0.1".into()));
        let ports = role.ports.iter().map(|_| reserve()).collect::<io::Result<Vec<_>>>().map_err(io)?;
        let mut urls = BTreeMap::new();
        for (name, port) in role.ports.iter().zip(&ports) {
            let address = port.local_addr().map_err(io)?;
            values.push((format!("{{port:{name}}}"), address.port().to_string()));
            urls.insert(name.clone(), format!("http://{address}"));
        }
        let mut front = None;
        if let Some(url) = urls.get_mut("http").filter(|_| self.order.place.patience().is_some()) {
            let listener = TcpListener::bind("127.0.0.1:0").map_err(io)?;
            let engine = url["http://".len()..].parse().expect("it is an address");
            *url = format!("http://{}", listener.local_addr().map_err(io)?);
            front = Some((listener, engine));
        }
        let fill = |text: &String| values.iter().fold(text.clone(), |text, (name, value)| text.replace(name, value));
        let log = open(&self.dir.join("log"))?;
        let mut program = Command::new(fill(&role.argv[0]));
        program.args(role.argv[1..].iter().map(fill)).envs(role.env.iter().map(|(name, text)| (name, fill(text))));
        program.env(MARK, &self.order.key).current_dir(work);
        program.stdin(Stdio::null()).stdout(log.try_clone().map_err(io)?).stderr(log);
        let held = io::stdin().as_fd().try_clone_to_owned().map_err(io)?;
        let (path, device) = (self.dir.join("running.json"), Some(CHIP.clone()));
        let kept: Vec<_> = ports.iter().map(AsRawFd::as_raw_fd).collect();
        let alarm = (self.order.place.max_seconds + self.order.launch.grace_s + 1) as u32;
        let record = move || {
            let _until_exec = &held;
            unsafe { libc::setsid() };
            kept.iter().for_each(|port| _ = unsafe { libc::fcntl(*port, libc::F_SETFD, 0) });
            process::end_after(alarm);
            let program = procinfo::process(std::process::id()).ok_or(io::ErrorKind::NotFound)?;
            let generation = Some(format!("{}-{}", program.pid, program.started));
            let (device, urls) = (device.clone(), urls.clone());
            let seen = Seen { device, urls, generation, ..seen(Phase::Running, None) };
            let running = Running { program, boot: procinfo::boot(), seen };
            match create(&path, &running) {
                Ok(true) => Ok(()),
                _ => Err(io::Error::from_raw_os_error(libc::EEXIST)),
            }
        };
        unsafe { program.pre_exec(record) };
        let program = program.spawn().map_err(io)?;
        Ok((program, ports, front.map(|(listener, engine)| Front::open(listener, engine))))
    }
}
