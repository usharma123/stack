//! The code of a checkout: every file Git tracks or would add in its repository.
//!
//! Each file's stamp (times, size, inode, mode) is taken before a command starts and compared
//! after it ends, so an edit that was undone still counts. What Git listed is kept in the
//! worktree's own Git directory with each file's object id, and Git is asked again only when a
//! directory, the index or an ignore rule has changed since. The tree's id is computed from the
//! object ids while the command runs.

use crate::gitdir::{self, GitDirs};
use crate::hash::hex;
use aws_lc_rs::digest::{digest, SHA1_FOR_LEGACY_USE_ONLY, SHA256};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, SystemTime};

/// File times can lag the clock by one tick of the kernel's timer.
const TICK: Duration = Duration::from_millis(10);
/// Changed files a receipt names.
const NAMED: usize = 20;
/// The most names given to Git; past that it is asked about everything.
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

/// A repository's code, as another thread reads it.
pub(crate) struct Code {
    /// The files of the repository, then those of its submodules, once they are stamped.
    pub(super) files: Receiver<Option<Vec<Files>>>,
    /// The id of the tree Git would record if they were committed.
    pub(super) tree: Receiver<Option<String>>,
}

impl Code {
    /// Begin to read the repository holding `root`; `None` outside Git.
    pub(crate) fn read(root: &Path) -> Option<Self> {
        let dirs = gitdir::locate(root)?;
        let ((stamped, files), (written, tree)) = (channel(), channel());
        std::thread::spawn(move || {
            let all = Files::with_submodules(dirs);
            let _ = stamped.send(all.clone());
            let _ = written.send(all.and_then(|mut all| all[0].tree()));
        });
        Some(Self { files, tree })
    }
}

/// The files added, edited, replaced or removed since `before`, by their path in the first
/// repository, at most [`NAMED`] of them; `.` when Git can no longer list them.
pub(super) fn changes(before: &[Files]) -> Vec<String> {
    let mut changed = Vec::new();
    for files in before {
        let Some(edited) = files.changes() else { return vec![".".into()] };
        let edited = edited.iter().map(|name| files.dirs.toplevel.join(path(name)));
        changed.extend(edited.map(|path| path.strip_prefix(&before[0].dirs.toplevel).unwrap_or(&path).to_string_lossy().into_owned()));
    }
    changed.truncate(NAMED);
    changed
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
    /// Each submodule with its mode and commit.
    submodules: BTreeMap<Name, String>,
}

impl Known {
    /// Read what [`Known::write`] wrote; `None` for anything else.
    fn read(text: &[u8]) -> Option<Self> {
        let mut known = Self::default();
        for record in names(text) {
            let at = record.iter().position(|b| *b == b'\t')?;
            let mut fields = std::str::from_utf8(&record[..at]).ok()?.splitn(5, ' ');
            let kind = fields.next()?;
            let stamp = (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?, fields.next()?.parse().ok()?);
            let (object, name) = (fields.next()?.to_string(), record[at + 1..].to_vec());
            match kind {
                "around" => drop(known.around.insert(name, stamp)),
                "file" => drop(known.files.insert(name, (stamp, object))),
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
        for (kind, (changed, rest, mode), object, name) in around.chain(files).chain(submodules) {
            text.extend(format!("{kind} {changed} {rest} {mode} {object}\t").as_bytes());
            text.extend(name);
            text.push(0);
        }
        text
    }
}

impl Files {
    /// `None` when Git cannot list the repository or a submodule.
    fn with_submodules(dirs: GitDirs) -> Option<Vec<Self>> {
        let mut files = Self { known: Known::default(), dirs };
        files.known = fs::read(files.store()).ok().and_then(|text| Known::read(&text)).unwrap_or_default();
        files.known = files.now()?;
        let submodules: Vec<_> = files.submodules().map(|(_, dirs)| dirs).collect();
        let mut all = vec![files];
        for dirs in submodules {
            all.extend(Self::with_submodules(dirs)?);
        }
        Some(all)
    }

    /// The submodules that are checked out.
    fn submodules(&self) -> impl Iterator<Item = (&Name, GitDirs)> {
        let own = |name: &Name| gitdir::locate(&self.dirs.toplevel.join(path(name))).filter(|dirs| dirs.toplevel != self.dirs.toplevel);
        self.known.submodules.keys().filter_map(move |name| Some((name, own(name)?)))
    }

    /// Where what is known is kept between runs.
    fn store(&self) -> PathBuf {
        self.dirs.git_dir.join("stack-receipt")
    }

    fn stamps<'a>(&self, names: impl IntoIterator<Item = &'a Name>) -> Vec<Stamp> {
        let names: Vec<&Name> = names.into_iter().collect();
        let one = |name: &&Name| fs::symlink_metadata(self.dirs.toplevel.join(path(name))).map_or(ABSENT, |m| stamp(&m));
        std::thread::scope(|scope| {
            let batches = names.chunks(BATCH.max(names.len().div_ceil(8)));
            let batches: Vec<_> = batches.map(|batch| scope.spawn(move || batch.iter().map(one).collect::<Vec<_>>())).collect();
            batches.into_iter().flat_map(|batch| batch.join().expect("reading metadata does not panic")).collect()
        })
    }

    /// The names whose stamps differ now.
    fn changes(&self) -> Option<Vec<Name>> {
        let (before, now) = (&self.known.files, self.now()?.files);
        let stamp = |files: &BTreeMap<Name, (Stamp, String)>, name: &Name| files.get(name).map_or(ABSENT, |file| file.0);
        let edited = now.iter().filter(|(name, file)| file.0 != stamp(before, name)).map(|(name, _)| name);
        let dropped = before.keys().filter(|name| !now.contains_key(*name) && stamp(before, name) != ABSENT);
        Some(edited.chain(dropped).cloned().collect::<BTreeSet<_>>().into_iter().collect())
    }

    /// What is known, brought up to date. A file beyond a symbolic link is not there, as for Git. Git is asked only about what may have changed: the
    /// index, new entries of a directory, or everything once an ignore rule changed or a file and a
    /// directory took each other's place.
    fn now(&self) -> Option<Known> {
        let (began, around) = (moments_ago(), &self.known.around);
        let moved: Vec<&Name> = around.iter().zip(self.stamps(around.keys())).filter(|((_, before), now)| *before != now).map(|((name, _), _)| name).collect();
        let [index, ..] = self.rules();
        let (rules, directories): (Vec<&Name>, Vec<&Name>) = moved.into_iter().partition(|name| name.starts_with(b"/") || name.ends_with(b".gitignore"));
        let mut afresh = around.is_empty() || rules.iter().any(|name| **name != index);
        let mut unknown: Vec<Name> = Vec::new();
        for dir in if afresh { Vec::new() } else { directories } {
            for entry in fs::read_dir(self.dirs.toplevel.join(path(dir))).into_iter().flatten().flatten() {
                let name = path(dir).join(entry.file_name()).into_os_string().into_vec();
                let (directory, file) = (around.contains_key(&name), self.known.files.contains_key(&name));
                afresh |= if entry.file_type().is_ok_and(|t| t.is_dir()) { file } else { directory && !file };
                unknown.extend((!directory && !file && name != b".git").then_some(name));
            }
        }
        let mut next = if afresh { Known::default() } else { self.known.clone() };
        let (tracked, mut untracked) = std::thread::scope(|scope| {
            let everything = afresh.then(|| scope.spawn(|| self.untracked(&[])));
            let tracked = if afresh || !rules.is_empty() { Some(self.tracked(afresh)?) } else { None };
            if let Some((files, _)) = tracked.as_ref().filter(|_| !afresh) {
                unknown.extend(next.files.keys().filter(|name| !files.contains_key(*name)).cloned());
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
                next.files.entry(name).or_insert((UNSETTLED, object));
            }
            next.submodules = submodules;
        }
        next.files.extend(untracked.0.into_iter().map(|name| (name, (UNSETTLED, String::new()))));
        let mut around: BTreeSet<Name> = next.around.into_keys().chain(untracked.1).chain(self.rules()).chain([Name::new()]).collect();
        for file in next.files.keys() {
            let parents = file.iter().enumerate().rev().filter(|(_, b)| **b == b'/').map(|(at, _)| file[..at].to_vec());
            parents.map(|dir| around.insert(dir)).take_while(|new| *new).for_each(drop);
        }
        let ignores: Vec<Name> = around.iter().filter(|name| !name.starts_with(b"/") && !name.ends_with(b".gitignore")).map(|dir| path(dir).join(".gitignore").into_os_string().into_vec()).collect();
        around.extend(ignores);
        let stamps = self.stamps(&around).into_iter().map(|stamp| if stamp.0 >= began { UNSETTLED } else { stamp });
        next.around = around.iter().cloned().zip(stamps).collect();
        let link = |mode: u32| mode & u32::from(libc::S_IFMT) == u32::from(libc::S_IFLNK);
        let links: Vec<Name> = next.around.iter().filter(|(_, stamp)| link(stamp.2)).map(|(name, _)| [name, &b"/"[..]].concat()).collect();
        let stamps = self.stamps(next.files.keys());
        for ((name, file), stamp) in next.files.iter_mut().zip(stamps) {
            let read = self.known.files.get(name).filter(|read| read.0 == stamp && !read.1.is_empty());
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

    /// The files in the index and the submodules, with their modes and object ids. With `all`, a
    /// file that differs from its entry has none; otherwise no file has.
    fn tracked(&self, all: bool) -> Option<(BTreeMap<Name, String>, BTreeMap<Name, String>)> {
        let listed = answer(self.git().args(["ls-files", "-z", "--cached", "--stage", "-t"]).args(all.then_some("--modified")))?;
        let (mut files, mut submodules) = (BTreeMap::new(), BTreeMap::new());
        for entry in names(&listed) {
            let at = entry.iter().position(|b| *b == b'\t')?;
            let (object, name) = (std::str::from_utf8(entry.get(2..at)?).ok()?, entry[at + 1..].to_vec());
            match object.strip_suffix(" 0") {
                Some(commit) if commit.starts_with("160000 ") => drop(submodules.insert(name, commit.into())),
                Some(object) if all && matches!(entry[0], b'H' | b'S') => drop(files.entry(name).or_insert_with(|| object.into())),
                _ => drop(files.insert(name, String::new())),
            }
        }
        Some((files, submodules))
    }

    /// The untracked files Git does not ignore, all or those among `names` and below, and what to
    /// watch for more. Another repository is left out.
    fn untracked(&self, among: &[Name]) -> Option<(Vec<Name>, BTreeSet<Name>)> {
        let among = if among.len() > MANY { &[] } else { among };
        let listed = answer(self.others().args(["--directory", "--"]).args(among.iter().map(|name| path(name))))?;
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
        let listed = answer(self.others().arg("--").args(inside))?;
        Some(names(&listed).filter(|name| !name.ends_with(b"/")).map(Name::from).collect())
    }

    /// `git ls-files` for the untracked files Git does not ignore.
    fn others(&self) -> Command {
        let mut command = self.git();
        command.args(["ls-files", "-z", "--others", "--exclude-standard"]);
        command
    }

    /// The files beside `.gitignore`s that decide what Git lists, the index first.
    fn rules(&self) -> [Name; 7] {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let user = std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from).join("git");
        let (own, shared) = (&self.dirs.git_dir, &self.dirs.common_dir);
        [own.join("index"), own.join("config.worktree"), shared.join("config"), shared.join("info/exclude"), home.join(".gitconfig"), user.join("config"), user.join("ignore")].map(|path| path.into_os_string().into_vec())
    }

    /// `git` in the repository, set to run no hook or monitor.
    fn git(&self) -> Command {
        let mut command = crate::git::command();
        command.args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-C"]).arg(&self.dirs.toplevel).stdin(Stdio::null());
        command
    }

    /// The tree's id, after reading the files whose object ids are not known.
    fn tree(&mut self) -> Option<String> {
        let began = moments_ago();
        let regular = |mode: u32| mode & u32::from(libc::S_IFMT) == u32::from(libc::S_IFREG);
        let unread: Vec<&[u8]> = self.known.files.iter().filter(|(_, (stamp, object))| object.is_empty() && regular(stamp.2)).map(|(name, _)| name.as_slice()).collect();
        let mut hashed = String::new();
        if !unread.is_empty() {
            if unread.iter().any(|name| name.contains(&b'\n')) {
                return None;
            }
            let mut input = tempfile::tempfile().ok()?;
            input.write_all(&unread.join(&b'\n')).and_then(|()| input.rewind()).ok()?;
            hashed = String::from_utf8(answer(self.git().args(["hash-object", "--stdin-paths"]).stdin(input))?).ok()?;
        }
        let known = self.known.files.values().map(|file| &file.1).chain(self.known.submodules.values()).find(|object| !object.is_empty());
        let long = known.map(|object| object.len() - 7).or(hashed.lines().next().map(str::len)) == Some(64);
        let mut hashed = hashed.lines();
        for (name, (stamp, object)) in self.known.files.iter_mut().filter(|(_, file)| file.1.is_empty()) {
            if regular(stamp.2) {
                *object = format!("{} {}", if stamp.2 & 0o100 == 0 { "100644" } else { "100755" }, hashed.next()?);
            } else if let Ok(target) = fs::read_link(self.dirs.toplevel.join(path(name))) {
                *object = format!("120000 {}", hex(&object_id("blob", target.as_os_str().as_bytes(), long)));
            }
        }
        let commits: Vec<_> = self.submodules().filter_map(|(name, dirs)| Some((name.clone(), format!("160000 {}", gitdir::commit(&dirs)?)))).collect();
        self.known.submodules.extend(commits);
        let files = self.known.files.iter().map(|(name, file)| (name, &file.1)).filter(|(_, object)| !object.is_empty());
        let mut entries: Vec<(&[u8], &str)> = files.chain(&self.known.submodules).map(|(name, object)| (name.as_slice(), object.as_str())).collect();
        entries.sort_unstable();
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
        if fs::read(self.store()).is_ok_and(|kept| kept == text) {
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

/// The standard output of a command that succeeded.
fn answer(command: &mut Command) -> Option<Vec<u8>> {
    command.output().ok().filter(|out| out.status.success()).map(|out| out.stdout)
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
    let full = top.join(dir);
    found.insert(dir.join(".gitignore").into_os_string().into_vec());
    if full.join(".git").exists() || fs::read_to_string(full.join(".gitignore")).is_ok_and(|text| text.trim() == "*") {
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
    fn what_is_known_reads_back_whole_or_not_at_all() {
        let mut known = Known::default();
        known.around.insert(b"".to_vec(), ABSENT);
        known.around.insert(b"/home/a b/.gitconfig".to_vec(), (7, 8, 9));
        known.files.insert(b"tab\there \xff\n".to_vec(), (UNSETTLED, String::new()));
        known.files.insert(b"x y".to_vec(), ((i64::MAX, u64::MAX, u32::MAX), "100644 ab".into()));
        known.submodules.insert(b"lib".to_vec(), "160000 cd".into());
        let read = Known::read(&known.write()).unwrap();
        assert_eq!((read.around, read.files, read.submodules), (known.around, known.files, known.submodules));
        assert!(Known::read(b"file 1 2\0").is_none());
        assert!(Known::read(b"\xff").is_none());
    }
}
