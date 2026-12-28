//! The code of a checkout: every file Git tracks or would add in its repository.
//!
//! Each file's stamp (times, size, inode, mode) is taken before a command starts and compared
//! after it ends, so an edit that was undone still counts. What Git listed is kept in the
//! worktree's own Git directory with each file's object id, and Git is asked again only when a
//! directory, the index or a file with Git's settings has changed since. No Git command runs beside
//! the command, so a signal meanwhile is the command's alone.
//!
//! What Git does not answer within [`super::PATIENCE`] is not known, never unchanged.

use crate::gitdir::{self, GitDirs};
use crate::hash::hex;
use crate::process;
use aws_lc_rs::digest::{digest, SHA1_FOR_LEGACY_USE_ONLY, SHA256};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

/// File times can lag the clock by one tick of the kernel's timer.
const TICK: Duration = Duration::from_millis(10);
/// Changed files a receipt names.
const NAMED: usize = 20;
/// The most names given to one Git command.
const MANY: usize = 500;
/// The fewest files worth a thread of their own.
const BATCH: usize = 500;

/// When a file last changed (Unix nanoseconds), a digest of everything else that changes with it,
/// and its mode.
type Stamp = (i64, u64, u32);

/// The stamp of a file that is not there.
const ABSENT: Stamp = (0, 0, 0);
/// Equal to no stamp that is taken.
const UNSETTLED: Stamp = (-1, 0, 0);

/// A repository's code as it was before a command: its files, then those of its submodules, or
/// `None` when Git did not list them, and since when the contents of the first were read, if they
/// were.
pub(crate) struct Code(Option<Vec<Files>>, Option<i64>);

impl Code {
    /// Read the repository holding `root`, but leave the command most of the time it has: this and
    /// the reads that already `spent` time on it take at most a quarter together. `None` outside Git.
    pub(crate) fn read(root: &Path, spent: &mut Duration) -> Option<Self> {
        let (dirs, start) = (gitdir::locate(root)?, Instant::now());
        let time = process::remaining().map_or(super::PATIENCE, |left| super::PATIENCE.min((left + *spent) / 4));
        let _limit = limit(time.saturating_sub(*spent));
        let mut files = Files::with_submodules(dirs);
        let began = moments_ago();
        let read = files.as_mut().and_then(|files| files[0].read());
        *spent += start.elapsed();
        Some(Self(files, read.map(|()| began)))
    }

    /// The id of the tree Git would record if the files were committed, and those added, edited,
    /// replaced or removed since, by their path in the first repository, at most [`NAMED`] of
    /// them; `None` for what Git does not say.
    pub(super) fn ended(self) -> Option<(Option<String>, Vec<String>)> {
        let (before, _limit) = (self.0?, limit(super::PATIENCE));
        std::thread::scope(|scope| {
            let tree = self.1.map(|began| scope.spawn({
                let top = before[0].clone();
                move || top.tree(began)
            }));
            let mut changed = Vec::new();
            for files in &before {
                let edited = files.changes()?.into_iter().map(|name| files.dirs.toplevel.join(path(&name)));
                changed.extend(edited.map(|path| path.strip_prefix(&before[0].dirs.toplevel).unwrap_or(&path).to_string_lossy().into_owned()));
            }
            changed.truncate(NAMED);
            Some((tree.and_then(|tree| tree.join().ok()?).filter(|_| changed.is_empty()), changed))
        })
    }
}

/// How long reading the code may take, until the scope is dropped.
fn limit(time: Duration) -> process::DeadlineScope {
    process::deadline_scope(Some(Instant::now() + time))
}

/// One repository's files.
#[derive(Clone)]
pub(super) struct Files {
    dirs: GitDirs,
    known: Known,
}

/// A path in a repository, or an absolute one.
type Name = Vec<u8>;

/// What Git listed in a repository.
#[derive(Clone, Default)]
struct Known {
    /// Every directory where Git could find more files, and every file that decides what it lists.
    around: BTreeMap<Name, Stamp>,
    /// Each file with its mode and object id as a tree holds them, empty while they are not known.
    files: BTreeMap<Name, (Stamp, String)>,
    /// Each submodule with its mode and the commit it has checked out.
    submodules: BTreeMap<Name, String>,
    /// The repository is set to keep modes or links otherwise than the file system has them, so
    /// the tree cannot be told from the files.
    unlike: bool,
    /// The settings Git takes from the environment, digested.
    environment: u64,
}

impl Known {
    /// Read what [`Known::write`] wrote; `None` for anything else.
    fn read(text: &[u8]) -> Option<Self> {
        let mut known = Self::default();
        for record in names(text.strip_suffix(b"\0end\0")?) {
            let at = record.iter().position(|b| *b == b'\t')?;
            let mut fields = std::str::from_utf8(&record[..at]).ok()?.splitn(5, ' ');
            let kind = fields.next()?;
            let stamp = (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?, fields.next()?.parse().ok()?);
            let (object, name) = (fields.next()?.to_string(), record[at + 1..].to_vec());
            match kind {
                "around" => drop(known.around.insert(name, stamp)),
                "file" => drop(known.files.insert(name, (stamp, object))),
                "settings" => (known.environment, known.unlike) = (stamp.1, stamp.2 != 0),
                _ => drop(known.submodules.insert(name, object)),
            }
        }
        Some(known)
    }

    fn write(&self) -> Vec<u8> {
        let mut text = Vec::new();
        let around = self.around.iter().map(|(name, stamp)| ("around", stamp, "", name));
        let files = self.files.iter().map(|(name, (stamp, object))| ("file", stamp, object.as_str(), name));
        let submodules = self.submodules.iter().map(|(name, commit)| ("submodule", &ABSENT, commit.as_str(), name));
        let (settings, nameless) = ((0, self.environment, u32::from(self.unlike)), Name::new());
        for (kind, (changed, rest, mode), object, name) in around.chain(files).chain(submodules).chain([("settings", &settings, "", &nameless)]) {
            text.extend(format!("{kind} {changed} {rest} {mode} {object}\t").as_bytes());
            text.extend(name);
            text.push(0);
        }
        text.extend(b"end\0");
        text
    }
}

impl Files {
    /// `None` when Git cannot list the repository or a submodule.
    fn with_submodules(dirs: GitDirs) -> Option<Vec<Self>> {
        let mut files = Self { known: Known::default(), dirs };
        files.known = contents(&files.store()).and_then(|text| Known::read(&text)).unwrap_or_default();
        files.known = files.now()?;
        let submodules: Vec<_> = files.known.submodules.keys().filter_map(|name| files.submodule(name)).collect();
        let mut all = vec![files];
        for dirs in submodules {
            all.extend(Self::with_submodules(dirs)?);
        }
        Some(all)
    }

    /// The submodule at `name`, if it is checked out.
    fn submodule(&self, name: &Name) -> Option<GitDirs> {
        gitdir::locate(&self.dirs.toplevel.join(path(name))).filter(|dirs| dirs.toplevel != self.dirs.toplevel)
    }

    /// Where what is known is kept between runs.
    fn store(&self) -> PathBuf {
        self.dirs.git_dir.join("stack-receipt")
    }

    /// The stamps of files in the checkout, and of those that files outside it lead to; `None`
    /// once the time is up.
    fn stamps<'a>(&self, names: impl IntoIterator<Item = &'a Name>) -> Option<Vec<Stamp>> {
        let bound = process::inherit();
        let names: Vec<&Name> = names.into_iter().collect();
        let one = |name: &&Name| {
            let full = self.dirs.toplevel.join(path(name));
            if name.starts_with(b"/") { fs::metadata(full) } else { fs::symlink_metadata(full) }.map_or(ABSENT, |m| stamp(&m))
        };
        std::thread::scope(|scope| {
            let batches = names.chunks(BATCH.max(names.len().div_ceil(8)));
            let read = |batch: &[&Name]| {
                let _bound = bound.enter();
                batch.iter().map(|name| (!process::expired()).then(|| one(name))).collect::<Option<Vec<_>>>()
            };
            let batches: Vec<_> = batches.map(|batch| scope.spawn(move || read(batch))).collect();
            let read: Option<Vec<_>> = batches.into_iter().map(|batch| batch.join().expect("reading metadata does not panic")).collect();
            Some(read?.concat())
        })
    }

    /// The names that differ now: by their stamps, by the object Git has for a file it keeps out of
    /// a sparse checkout, or by a submodule's commit.
    fn changes(&self) -> Option<Vec<Name>> {
        let (before, now) = (&self.known, self.now()?);
        fn seen<'a>(known: &'a Known, name: &Name) -> (Stamp, &'a str) {
            match known.files.get(name) {
                Some((ABSENT, object)) => (ABSENT, object),
                Some((stamp, _)) => (*stamp, ""),
                None => (ABSENT, known.submodules.get(name).map_or("", String::as_str)),
            }
        }
        if before.files == now.files && before.submodules == now.submodules {
            return Some(Vec::new());
        }
        let names = [before, &now].into_iter().flat_map(|known| known.files.keys().chain(known.submodules.keys()));
        Some(names.filter(|name| seen(before, name) != seen(&now, name)).cloned().collect::<BTreeSet<_>>().into_iter().collect())
    }

    /// What is known, brought up to date. A file beyond a symbolic link is not there, as for Git.
    /// Git is asked only about what may have changed: the index, new entries of a directory, or
    /// everything once its settings changed or a file and a directory took each other's place.
    fn now(&self) -> Option<Known> {
        let (began, around) = (moments_ago(), &self.known.around);
        let moved: Vec<&Name> = around.iter().zip(self.stamps(around.keys())?).filter(|((_, before), now)| *before != now).map(|((name, _), _)| name).collect();
        let index = self.rules().next()?;
        let (rules, directories): (Vec<&Name>, Vec<&Name>) = moved.into_iter().partition(|name| decides(name));
        let mut afresh = around.is_empty() || self.known.environment != environment() || rules.iter().any(|name| **name != index);
        let mut unknown: Vec<Name> = Vec::new();
        for dir in if afresh { Vec::new() } else { directories }.into_iter().take_while(|_| !process::expired()) {
            for entry in fs::read_dir(self.dirs.toplevel.join(path(dir))).into_iter().flatten().flatten() {
                let name = path(dir).join(entry.file_name()).into_os_string().into_vec();
                let (directory, file) = (around.contains_key(&name), self.known.files.contains_key(&name));
                afresh |= if entry.file_type().is_ok_and(|t| t.is_dir()) { file } else { directory && !file };
                unknown.extend((!directory && !file && name != b".git").then_some(name));
            }
        }
        let (mut next, settings) = if afresh { self.settings()? } else { (self.known.clone(), Vec::new()) };
        let read = if afresh { &BTreeMap::new() } else { &self.known.files };
        let bound = process::inherit();
        let (tracked, mut untracked) = std::thread::scope(|scope| {
            let everything = afresh.then(|| scope.spawn(|| {
                let _bound = bound.enter();
                self.untracked(&[])
            }));
            let tracked = if afresh || !rules.is_empty() { Some(self.tracked(afresh)?) } else { None };
            if let Some((files, submodules)) = tracked.as_ref().filter(|_| !afresh) {
                unknown.extend(next.files.keys().filter(|name| !files.contains_key(*name)).cloned());
                unknown.extend(next.submodules.keys().filter(|name| !submodules.contains_key(*name)).cloned());
            }
            let untracked = match everything {
                Some(everything) => everything.join().ok()??,
                None if unknown.is_empty() => Default::default(),
                None => self.untracked(&unknown)?,
            };
            Some((tracked, untracked))
        })?;
        if let Some((mut files, submodules)) = tracked {
            let suspect = files.iter().filter(|(name, object)| object.is_empty() && (afresh || around.contains_key(*name))).map(|(name, _)| name.clone());
            let replaced: Vec<Name> = suspect.filter(|name| self.dirs.toplevel.join(path(name)).symlink_metadata().is_ok_and(|m| m.is_dir())).collect();
            files.retain(|name, _| !replaced.contains(name));
            untracked.0.extend(self.within(replaced.iter().map(|name| path(name)), &mut untracked.1)?);
            next.files.retain(|name, _| files.contains_key(name));
            for (name, object) in files {
                let file = next.files.entry(name).or_insert((UNSETTLED, String::new()));
                if !object.is_empty() {
                    *file = (UNSETTLED, object);
                }
            }
            next.submodules = submodules;
        }
        for (name, commit) in &mut next.submodules {
            if let Some(dirs) = self.submodule(name) {
                *commit = format!("160000 {}", self.head(dirs)?);
            }
        }
        next.files.extend(untracked.0.into_iter().map(|name| (name, (UNSETTLED, String::new()))));
        let mut around: BTreeSet<Name> = next.around.into_keys().chain(untracked.1).chain(self.rules()).chain(settings).chain([Name::new()]).collect();
        for file in next.files.keys() {
            let parents = file.iter().enumerate().rev().filter(|(_, b)| **b == b'/').map(|(at, _)| file[..at].to_vec());
            parents.map(|dir| around.insert(dir)).take_while(|new| *new).for_each(drop);
        }
        let beside = |dir: &Name| [".gitignore", ".gitattributes"].map(|file| path(dir).join(file).into_os_string().into_vec());
        let rules: Vec<Name> = around.iter().filter(|name| !decides(name)).flat_map(beside).collect();
        around.extend(rules);
        let stamps = self.stamps(&around)?.into_iter().map(|stamp| if stamp.0 >= began { UNSETTLED } else { stamp });
        next.around = around.iter().cloned().zip(stamps).collect();
        let link = |mode: u32| mode & 0o170000 == 0o120000;
        let links: Vec<Name> = next.around.iter().filter(|(_, stamp)| link(stamp.2)).map(|(name, _)| [name, &b"/"[..]].concat()).collect();
        let stamps = self.stamps(next.files.keys())?;
        for ((name, file), stamp) in next.files.iter_mut().zip(stamps) {
            let read = read.get(name).filter(|read| read.0 == stamp && !read.1.is_empty() && (file.0 != UNSETTLED || file.1.is_empty()));
            match read {
                _ if links.iter().any(|link| name.starts_with(link)) => *file = (ABSENT, String::new()),
                Some(read) => *file = read.clone(),
                None if file.0 == UNSETTLED && stamp.0 < began => file.0 = stamp,
                None if file.0 != stamp => *file = (stamp, String::new()),
                None => {}
            }
        }
        Some(next)
    }

    /// The commit a submodule has checked out, from Git itself where refs are not kept in files.
    fn head(&self, dirs: GitDirs) -> Option<String> {
        gitdir::commit(&dirs).or_else(|| {
            let submodule = Self { dirs, known: Known::default() };
            let head = process::answer(submodule.git().args(["rev-parse", "--verify", "HEAD"]))?;
            Some(String::from_utf8(head).ok()?.trim().into())
        })
    }

    /// Nothing known but how the repository is set up, and every file those settings come from or
    /// name.
    fn settings(&self) -> Option<(Known, Vec<Name>)> {
        let listed = process::answer(self.git().args(["config", "--list", "--show-origin", "-z"]))?;
        let (mut known, mut from, home) = (Known { environment: environment(), ..Known::default() }, Vec::new(), std::env::var_os("HOME").map(PathBuf::from));
        let mut fields = names(&listed);
        while let (Some(origin), Some(setting)) = (fields.next(), fields.next()) {
            from.extend(origin.strip_prefix(b"file:").map(Name::from));
            let (key, value) = setting.split_at(setting.iter().position(|b| *b == b'\n').unwrap_or(setting.len()));
            let value = value.get(1..).unwrap_or(b"true");
            match key {
                b"core.filemode" | b"core.symlinks" => known.unlike |= ![&b"true"[..], b"yes", b"on", b"1"].contains(&value.to_ascii_lowercase().as_slice()),
                b"core.excludesfile" | b"core.attributesfile" => from.push(match (value.strip_prefix(b"~/"), &home) {
                    (Some(inside), Some(home)) => home.join(path(inside)).into_os_string().into_vec(),
                    _ => value.to_vec(),
                }),
                _ => {}
            }
        }
        Some((known, from.into_iter().map(|name| self.dirs.toplevel.join(path(&name)).into_os_string().into_vec()).collect()))
    }

    /// The files in the index and the submodules, with their modes and object ids. With `all`, a
    /// file that differs from its entry has none; otherwise only one that a sparse checkout leaves
    /// out has.
    fn tracked(&self, all: bool) -> Option<(BTreeMap<Name, String>, BTreeMap<Name, String>)> {
        let listed = process::answer(self.git().args(["ls-files", "-z", "--cached", "--stage", "-t"]).args(all.then_some("--modified")))?;
        let (mut files, mut submodules) = (BTreeMap::new(), BTreeMap::new());
        for entry in names(&listed) {
            let at = entry.iter().position(|b| *b == b'\t')?;
            let (object, name) = (std::str::from_utf8(entry.get(2..at)?).ok()?, entry[at + 1..].to_vec());
            match object.strip_suffix(" 0") {
                Some(commit) if commit.starts_with("160000 ") => drop(submodules.insert(name, commit.into())),
                Some(object) if entry[0] == b'S' || all && entry[0] == b'H' => drop(files.entry(name).or_insert_with(|| object.into())),
                _ => drop(files.insert(name, String::new())),
            }
        }
        Some((files, submodules))
    }

    /// The untracked files Git does not ignore, all or those among `names` and below, and what to
    /// watch for more. Another repository is left out.
    fn untracked(&self, among: &[Name]) -> Option<(Vec<Name>, BTreeSet<Name>)> {
        let among = if among.len() > MANY { &[] } else { among };
        let listed = process::answer(self.others().args(["--directory", "--"]).args(among.iter().map(|name| path(name))))?;
        let (files, directories): (Vec<&[u8]>, Vec<&[u8]>) = names(&listed).partition(|name| !name.ends_with(b"/"));
        let mut around = BTreeSet::new();
        let inside = self.within(directories.into_iter().map(|name| path(&name[..name.len() - 1])), &mut around)?;
        Some((files.into_iter().map(Name::from).chain(inside).collect(), around))
    }

    /// The files Git does not ignore in directories that hold no tracked file. What to watch for
    /// more is added to `around`.
    fn within<'a>(&self, directories: impl Iterator<Item = &'a Path>, around: &mut BTreeSet<Name>) -> Option<Vec<Name>> {
        let inside: Vec<&Path> = directories.filter(|dir| descend(&self.dirs.toplevel, dir, around)).collect();
        if inside.is_empty() {
            return Some(Vec::new());
        }
        let listed = process::answer(self.others().arg("--").args(inside))?;
        Some(names(&listed).filter(|name| !name.ends_with(b"/")).map(Name::from).collect())
    }

    /// `git ls-files` for the untracked files Git does not ignore.
    fn others(&self) -> Command {
        let mut command = self.git();
        command.args(["ls-files", "-z", "--others", "--exclude-standard"]);
        command
    }

    /// The files outside the checkout that Git reads settings from by default, the index first.
    fn rules(&self) -> impl Iterator<Item = Name> {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let user = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from).join("git");
        let (own, shared) = (&self.dirs.git_dir, &self.dirs.common_dir);
        let git = [own.join("index"), own.join("config.worktree"), shared.join("config"), shared.join("info/exclude"), shared.join("info/attributes")];
        let user = [home.join(".gitconfig"), user.join("config"), user.join("ignore"), user.join("attributes")];
        git.into_iter().chain(user).map(|path| path.into_os_string().into_vec())
    }

    /// `git` in the repository, set to run no hook or monitor.
    fn git(&self) -> Command {
        let mut command = crate::git::command();
        command.args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-C"]).arg(&self.dirs.toplevel);
        command
    }

    /// Read the files whose object ids are not known; `None` when a tree cannot be told from them.
    fn read(&mut self) -> Option<()> {
        let regular = |mode: u32| mode & 0o170000 == 0o100000;
        if self.known.unlike {
            return None;
        }
        let unread: Vec<&Path> = self.known.files.iter().filter(|(_, (stamp, object))| object.is_empty() && regular(stamp.2)).map(|(name, _)| path(name)).collect();
        let mut hashed = String::new();
        for names in unread.chunks(MANY) {
            hashed += &String::from_utf8(process::answer(self.git().args(["hash-object", "--"]).args(names))?).ok()?;
        }
        let known = self.known.files.values().map(|file| &file.1).chain(self.known.submodules.values()).find(|object| !object.is_empty());
        let long = known.map(|object| object.len() - 7).or(hashed.lines().next().map(str::len)) == Some(64);
        let mut hashed = hashed.lines();
        for (name, (stamp, object)) in self.known.files.iter_mut().filter(|(_, file)| file.1.is_empty()) {
            if regular(stamp.2) {
                *object = format!("{} {}", if stamp.2 & 0o100 == 0 { "100644" } else { "100755" }, hashed.next()?);
            } else if process::expired() {
                return None;
            } else if let Ok(target) = fs::read_link(self.dirs.toplevel.join(path(name))) {
                *object = format!("120000 {}", hex(&object_id("blob", target.as_os_str().as_bytes(), long)));
            }
        }
        Some(())
    }

    /// The tree's id, once the files were read since `began`.
    fn tree(mut self, began: i64) -> Option<String> {
        let files = self.known.files.iter().map(|(name, file)| (name, &file.1)).filter(|(_, object)| !object.is_empty());
        let mut entries: Vec<(&[u8], &str)> = files.chain(&self.known.submodules).map(|(name, object)| (name.as_slice(), object.as_str())).collect();
        entries.sort_unstable();
        let long = entries.first().is_some_and(|(_, object)| object.len() == 71);
        let id = hex(&tree_id(&entries, long)?);
        self.save(began);
        Some(id)
    }

    /// Keep what is known for the next run, but nothing about a file so new that its stamp may
    /// not show its next change. A failure only means that Git is asked again.
    fn save(&mut self, began: i64) {
        for file in self.known.files.values_mut().filter(|file| file.0.0 >= began) {
            *file = (UNSETTLED, String::new());
        }
        let text = self.known.write();
        if contents(&self.store()).is_some_and(|kept| kept == text) {
            return;
        }
        let _ = tempfile::NamedTempFile::new_in(&self.dirs.git_dir).and_then(|mut file| {
            file.write_all(&text)?;
            file.persist(self.store()).map_err(|e| e.error)
        });
    }
}

/// A time from which on a file's next change might not move its times, as they have it.
fn moments_ago() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().saturating_sub(TICK).as_nanos() as i64
}

fn stamp(meta: &fs::Metadata) -> Stamp {
    let mut rest = DefaultHasher::new();
    let (modified, changed) = (meta.mtime() * 1_000_000_000 + meta.mtime_nsec(), meta.ctime() * 1_000_000_000 + meta.ctime_nsec());
    (modified, changed, meta.size(), meta.ino()).hash(&mut rest);
    (modified.max(changed), rest.finish(), meta.mode())
}

/// The contents of a regular file: opening anything else could block.
fn contents(path: &Path) -> Option<Vec<u8>> {
    fs::symlink_metadata(path).ok().filter(fs::Metadata::is_file).and_then(|_| fs::read(path).ok())
}

/// The variables that tell Git where its settings are, or are settings, digested.
fn environment() -> u64 {
    let mut digest = DefaultHasher::new();
    let tells = |name: &OsStr| name.as_bytes().starts_with(b"GIT_CONFIG") || name == "HOME" || name == "XDG_CONFIG_HOME";
    std::env::vars_os().filter(|(name, _)| tells(name)).collect::<BTreeSet<_>>().hash(&mut digest);
    digest.finish()
}

/// Whether a file of this name decides what Git lists or how it reads what it lists.
fn decides(name: &[u8]) -> bool {
    [&b".gitignore"[..], b".gitattributes"].iter().any(|file| name.ends_with(file)) || name.starts_with(b"/")
}

/// The names in NUL-terminated output.
fn names(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output.split(|b| *b == 0).filter(|name| !name.is_empty())
}

fn path(name: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(name))
}

/// Add the untracked directory `dir` and those below it to `found`, and say whether they hold a
/// file. Another repository is left out, and so is a directory that ignores everything in it.
fn descend(top: &Path, dir: &Path, found: &mut BTreeSet<Name>) -> bool {
    if process::expired() {
        return false;
    }
    let full = top.join(dir);
    found.extend([".gitignore", ".gitattributes"].map(|file| dir.join(file).into_os_string().into_vec()));
    let rules = contents(&full.join(".gitignore")).unwrap_or_default();
    let mut rules = rules.split(|b| *b == b'\n');
    if full.join(".git").exists() || rules.clone().any(|rule| rule == b"*") && !rules.any(|rule| rule.starts_with(b"!")) {
        return false;
    }
    found.insert(dir.as_os_str().as_bytes().to_vec());
    let mut holds = false;
    for entry in fs::read_dir(full).into_iter().flatten().flatten() {
        holds |= !entry.file_type().is_ok_and(|t| t.is_dir()) || descend(top, &dir.join(entry.file_name()), found);
    }
    holds
}

/// A Git object's id: SHA-256 when `long`, else SHA-1.
fn object_id(kind: &str, content: &[u8], long: bool) -> Vec<u8> {
    let object = [format!("{kind} {}\0", content.len()).as_bytes(), content].concat();
    digest(if long { &SHA256 } else { &SHA1_FOR_LEGACY_USE_ONLY }, &object).as_ref().to_vec()
}

/// The id of the tree that holds `files`: paths in byte order, each with its mode and object id.
fn tree_id(files: &[(&[u8], &str)], long: bool) -> Option<Vec<u8>> {
    let (mut body, mut rest) = (Vec::new(), files);
    while let Some((name, object)) = rest.first() {
        let (mode, name, id, taken) = match name.iter().position(|b| *b == b'/') {
            None => {
                let (mode, id) = object.split_once(' ')?;
                let id = (0..id.len()).step_by(2).map(|i| u8::from_str_radix(id.get(i..i + 2)?, 16).ok()).collect::<Option<Vec<u8>>>()?;
                (mode, *name, id, 1)
            }
            Some(at) => {
                let taken = rest.iter().take_while(|(other, _)| other.starts_with(&name[..=at])).count();
                let inside: Vec<_> = rest[..taken].iter().map(|(name, object)| (&name[at + 1..], *object)).collect();
                ("40000", &name[..at], tree_id(&inside, long)?, taken)
            }
        };
        body.extend([mode.as_bytes(), b" ", name, b"\0", &id].concat());
        rest = &rest[taken..];
    }
    Some(object_id("tree", &body, long))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkout_is_not_scanned_once_the_time_is_up() {
        let work = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| assert!(crate::git::command().arg("-C").arg(work.path()).args(args).status().unwrap().success());
        git(&["init", "-q"]);
        fs::write(work.path().join("app.py"), "x = 1\n").unwrap();
        git(&["add", "."]);
        std::thread::sleep(TICK * 5);
        let files = Files::with_submodules(gitdir::locate(work.path()).unwrap()).unwrap().remove(0);
        let _limit = limit(Duration::ZERO);
        assert!(files.now().is_none(), "nothing changed, but nobody waits for that answer");
    }

    #[test]
    fn what_is_known_reads_back_whole_or_not_at_all() {
        let mut known = Known::default();
        known.around.insert(b"".to_vec(), ABSENT);
        known.around.insert(b"/home/a b/.gitconfig".to_vec(), (7, 8, 9));
        known.files.insert(b"tab\there \xff\n".to_vec(), (UNSETTLED, String::new()));
        known.files.insert(b"x y".to_vec(), ((i64::MAX, u64::MAX, u32::MAX), "100644 ab".into()));
        known.submodules.insert(b"lib".to_vec(), "160000 cd".into());
        known.files.insert(b"a-end".to_vec(), (ABSENT, String::new()));
        (known.unlike, known.environment) = (true, 5);
        let text = known.write();
        let read = Known::read(&text).unwrap();
        assert_eq!((read.around, read.files, read.submodules, read.unlike, read.environment), (known.around, known.files, known.submodules, true, 5));
        assert!((0..text.len()).all(|end| Known::read(&text[..end]).is_none()), "a part is not the whole");
        assert!(Known::read(b"file 1 2\0end\0").is_none());
    }
}
