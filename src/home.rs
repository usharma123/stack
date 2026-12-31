//! The directory a project keeps its experiments in, and the artifacts stored there.

use crate::error::{io_error, Result, StackError};
use crate::hash::{canon, hex, is_name, sha256, tree, tree_digest, Entry};
use crate::hub;
use crate::judge::Judge;
use crate::ledger::Ledger;
use crate::spec::{Id, Names, BUILT_IN};
use crate::work::{Named, Work};
use serde_json::json;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Home {
    pub root: PathBuf,
}

/// Put `bytes` at `path` whole or not at all.
pub fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let part = path.with_extension(format!("part{}", std::process::id()));
    let io = |e: io::Error| io_error(path.display(), e);
    fs::write(&part, bytes).map_err(io)?;
    fs::File::open(&part).and_then(|file| file.sync_all()).map_err(io)?;
    fs::rename(&part, path).map_err(io)
}

fn random() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    let read = fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
    read.map(|()| bytes).map_err(|e| io_error("/dev/urandom", e))
}

pub fn make_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|e| io_error(path.display(), e))
}

/// Copy a file or a tree. Links to files are followed, links to directories refused. APFS shares the
/// bytes until one side changes.
pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::metadata(from)?;
    if meta.is_file() {
        return fs::copy(from, to).map(drop);
    }
    if !meta.is_dir() || fs::symlink_metadata(from)?.is_symlink() {
        return Err(io::Error::other(format!("{} is neither a file nor a plain directory", from.display())));
    }
    fs::create_dir_all(to)?;
    fs::read_dir(from)?.try_for_each(|entry| {
        let entry = entry?;
        copy(&entry.path(), &to.join(entry.file_name()))
    })
}

/// Whether `name` stands for a run, such as `r7`.
pub fn is_run(name: &str) -> bool {
    !is_name(name) && name.strip_prefix('r').is_some_and(|n| n.parse::<u64>().is_ok())
}

/// Replace `name` by what `put` calls the file, if it is a path from `dir` or stands for files at the Hub.
pub fn put_path(dir: &Path, name: &mut Id, put: impl Fn(&Path) -> Result<Id>) -> Result<()> {
    if is_name(name) || is_run(name) {
        return Ok(());
    }
    let there = hub::is_origin(name);
    let path = if there { PathBuf::from(&*name) } else { dir.join(&*name) };
    if !there && !path.exists() {
        let hint = format!(
            "a name is a path from {}, a run, an artifact or hf://ORG/REPO@COMMIT; the built-in engines are {}",
            dir.display(),
            BUILT_IN.join(", ")
        );
        return Err(StackError::new("path_unknown", format!("there is no file or directory {name}")).hint(hint));
    }
    *name = put(&path)?;
    Ok(())
}

fn unknown(id: &str) -> StackError {
    StackError::new("artifact_unknown", format!("there is no artifact {id}")).hint("store it with stack put")
}

/// Give the directory `part` of a store the name of its `files`, unless there is one already that is what this name says.
/// Its bytes are read for that. No time of a file shows each change: that of a write to mapped memory comes later or never.
pub fn keep(part: &Path, files: &[Entry]) -> Result<Id> {
    let (io, id) = (|e: io::Error| io_error(part.display(), e), tree_digest(files));
    let (place, old) = (part.with_file_name(&id), part.with_extension("old"));
    let there = place.exists();
    if !there || tree(&place).map_or(true, |files| tree_digest(&files) != id) {
        write(&place.with_extension("json"), &canon(&json!({ "v": 1, "files": files }))?)?;
        files.iter().try_for_each(|file| {
            let mode = if file.exec { 0o555 } else { 0o444 };
            fs::set_permissions(part.join(&file.path), fs::Permissions::from_mode(mode)).map_err(io)
        })?;
        _ = there.then(|| fs::rename(&place, &old));
        fs::rename(part, &place).or_else(|e| if place.exists() { Ok(()) } else { Err(io(e)) })?;
        _ = fs::remove_dir_all(&old);
    }
    Ok(id)
}

impl Home {
    /// Make `.stack` in `dir`. One that is there is left as it is.
    pub fn init(dir: &Path) -> Result<Self> {
        let root = dir.join(".stack");
        ["artifacts", "runs", "judge/seeds", "judge/evidence"]
            .iter()
            .try_for_each(|name| make_dir(&root.join(name)))?;
        if !root.join("id").exists() {
            if !root.join(".gitignore").exists() {
                write(&root.join(".gitignore"), b"*\n")?;
            }
            write(&root.join("id"), &hex(&random()?).as_bytes()[..8])?;
        }
        Ok(Self { root: root.canonicalize().map_err(|e| io_error(root.display(), e))? })
    }

    /// The home that `dir` belongs to: `STACK_HOME`, the nearest `.stack` above, or the one of the
    /// main worktree when `dir` is in a linked git worktree.
    pub fn find(dir: &Path) -> Result<Self> {
        let main_worktree = || {
            let mut git = Command::new("git");
            git.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]).current_dir(dir);
            let out = git.output().ok().filter(|out| out.status.success())?;
            Some(PathBuf::from(String::from_utf8(out.stdout).ok()?.trim()).parent()?.join(".stack"))
        };
        let named = std::env::var_os("STACK_HOME").map(PathBuf::from);
        let near = || dir.ancestors().map(|dir| dir.join(".stack")).find(|root| root.join("artifacts").is_dir());
        named
            .or_else(near)
            .or_else(main_worktree)
            .filter(|root| root.join("artifacts").is_dir())
            .and_then(|root| Some(Self { root: root.canonicalize().ok()? }))
            .ok_or_else(|| {
                StackError::new("no_home", format!("{} belongs to no project of stack", dir.display()))
                    .hint("run stack init in the project's directory")
            })
    }

    /// Tells what this project started from what others did.
    pub fn id(&self) -> Result<String> {
        fs::read_to_string(self.root.join("id")).map_err(|e| io_error("the project's id", e))
    }

    /// Keep a new secret seed for an exam and return its digest.
    pub fn make_seed(&self, exam: &str) -> Result<Id> {
        let path = self.root.join("judge/seeds").join(exam);
        if !path.exists() {
            write(&path, &random()?)?;
        }
        self.seed(exam).map(|seed| sha256(&seed))
    }

    pub fn seed(&self, exam: &str) -> Result<[u8; 32]> {
        let seed = fs::read(self.root.join("judge/seeds").join(exam)).map_err(|e| io_error("the exam's seed", e))?;
        seed.try_into().map_err(|_| StackError::new("seed_broken", format!("the seed of {exam} is not 32 bytes")))
    }

    pub fn work(&self) -> Ledger<Work> {
        Ledger::new(self.root.join("work.jsonl"))
    }

    pub fn judge(&self) -> Ledger<Judge> {
        Ledger::new(self.root.join("judge.jsonl"))
    }

    /// Store the file or directory `path` in `store` and return its name. What is stored is what is
    /// named, even if `path` changes meanwhile. Files at the Hub, as `hf://…`, stay there for now.
    pub fn put(&self, store: &str, path: &Path) -> Result<Id> {
        if let Some(origin) = path.to_str().filter(|path| hub::is_origin(path)) {
            return hub::put(self, store, origin);
        }
        let io = |e: io::Error| io_error(path.display(), e);
        let path = &path.canonicalize().map_err(io)?;
        self.fill(store, |part| {
            copy(path, &if path.is_file() { part.join(path.file_name().unwrap()) } else { part.into() }).map_err(io)
        })
    }

    /// Store the files that `bring` writes to a new directory and return their name.
    pub fn fill(&self, store: &str, bring: impl FnOnce(&Path) -> Result<()>) -> Result<Id> {
        let part = self.root.join(store).join(format!("part-{}-{}", std::process::id(), crate::ledger::now_ms()));
        let stored = make_dir(&part).and_then(|()| bring(&part)).and_then(|()| keep(&part, &tree(&part)?));
        _ = fs::remove_dir_all(&part);
        stored
    }

    /// Turn what a file in `dir` refers to into artifacts of `store`: a name stands for itself, `r7`
    /// for what that run made, and anything else is a path, which is stored. Returns the runs that were named.
    pub fn resolve(&self, store: &str, dir: &Path, written: &mut impl Names) -> Result<Named> {
        let (runs, mut named) = (self.work().read()?, Named::new());
        for name in written.names() {
            put_path(dir, name, |path| self.put(store, path))?;
            if is_run(name) {
                let output = runs.run(name)?.end.as_ref().and_then(|end| end.output.clone());
                let output =
                    output.ok_or_else(|| StackError::new("no_output", format!("{name} has made no artifact")))?;
                named.insert(std::mem::replace(name, output.clone()), output);
            }
            if self.files(store, name).is_err() {
                *name = self.put(store, &self.path("artifacts", name)?)?;
            }
        }
        Ok(named)
    }

    /// Where the files of the artifact `id` of `store` are, unless they are only at the Hub.
    pub fn here(&self, store: &str, id: &str) -> Option<PathBuf> {
        Some(self.root.join(store).join(id)).filter(|path| is_name(id) && path.is_dir())
    }

    /// What at the Hub the artifact `id` of `store` was made of.
    pub fn origin(&self, store: &str, id: &str) -> Option<String> {
        let path = self.root.join(store).join(id).with_extension("origin");
        fs::read_to_string(path).ok().filter(|_| is_name(id))
    }

    /// Where the artifact `id` of `store` is. If its files are only at the Hub, they are brought here first.
    pub fn path(&self, store: &str, id: &str) -> Result<PathBuf> {
        match (self.here(store, id), self.origin(store, id)) {
            (Some(path), _) => Ok(path),
            (None, Some(origin)) => hub::bring(self, store, id, &origin),
            (None, None) => Err(unknown(id)),
        }
    }

    /// The files of an artifact as they were when it was stored.
    pub fn files(&self, store: &str, id: &str) -> Result<Vec<Entry>> {
        #[derive(serde::Deserialize)]
        struct Record {
            files: Vec<Entry>,
        }
        if self.origin(store, id).is_none() {
            self.path(store, id)?;
        }
        let path = self.root.join(store).join(id).with_extension("json");
        let text = fs::read(&path).map_err(|e| io_error(path.display(), e))?;
        let record: Record = serde_json::from_slice(&text)
            .map_err(|e| StackError::new("artifact_changed", format!("{}: {e}", path.display())))?;
        Ok(record.files)
    }

    /// An error if the artifact is not known, or its files are here and are not what its name says.
    pub fn check(&self, store: &str, id: &str) -> Result<()> {
        self.here(store, id).map_or_else(|| self.files(store, id), |_| self.verify(store, id)).map(drop)
    }

    /// The files of an artifact as they are now. An error if they are not what its name says.
    pub fn verify(&self, store: &str, id: &str) -> Result<Vec<Entry>> {
        let files = tree(&self.here(store, id).ok_or_else(|| unknown(id))?)?;
        if tree_digest(&files) != id {
            return Err(StackError::new("artifact_changed", format!("the files of {id} are not what they were"))
                .hint("something wrote to .stack/artifacts; remove the directory and store it again"));
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_in_the_directory_of_a_new_project_stays() {
        let dir = tempfile::tempdir().unwrap();
        let mine = dir.path().join(".stack/.gitignore");
        make_dir(&dir.path().join(".stack")).unwrap();
        fs::write(&mine, "*\n!keep-me\n").unwrap();
        Home::init(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&mine).unwrap(), "*\n!keep-me\n");
        let new = tempfile::tempdir().unwrap();
        Home::init(new.path()).unwrap();
        assert_eq!(fs::read_to_string(new.path().join(".stack/.gitignore")).unwrap(), "*\n");
    }

    #[test]
    fn what_is_stored_has_the_name_of_its_bytes_and_a_change_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::init(dir.path()).unwrap();
        let source = dir.path().join("model");
        make_dir(&source.join("sub")).unwrap();
        fs::write(source.join("sub/weights"), "abc").unwrap();
        std::os::unix::fs::symlink("sub/weights", source.join("link")).unwrap();
        let id = home.put("artifacts", &source).unwrap();
        assert_eq!(home.put("artifacts", &source).unwrap(), id);
        fs::write(source.join("sub/weights"), "abd").unwrap();
        assert_ne!(home.put("artifacts", &source).unwrap(), id);
        assert_eq!(home.verify("artifacts", &id).unwrap().len(), 2);
        let stored = home.path("artifacts", &id).unwrap().join("link");
        assert_eq!(fs::read(&stored).unwrap(), b"abc");
        fs::remove_file(&stored).unwrap();
        assert_eq!(home.verify("artifacts", &id).unwrap_err().code, "artifact_changed");
        assert_eq!(home.path("artifacts", "../judge").unwrap_err().code, "artifact_unknown");
        let file = home.put("artifacts", &source.join("link")).unwrap();
        assert_eq!(home.verify("artifacts", &file).unwrap()[0].path, "weights");
        let left = fs::read_dir(home.root.join("artifacts")).unwrap().count();
        assert_eq!(left, 6, "three artifacts with their records and nothing else");
    }

    #[test]
    fn a_written_path_becomes_the_artifact_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::init(dir.path()).unwrap();
        fs::write(dir.path().join("w"), "abc").unwrap();
        let read = |weights: &str| {
            let text = format!(r#"{{"weights": "{weights}", "engine": {{"adapter": "mlx"}}}}"#);
            let mut recipe: crate::spec::Recipe = crate::spec::read(&text).unwrap();
            home.resolve("artifacts", dir.path(), &mut recipe).map(|_| recipe.weights)
        };
        let id = read("w").unwrap();
        assert_eq!((read("./w").unwrap(), read(&id).unwrap()), (id.clone(), id.clone()));
        assert_eq!(home.verify("artifacts", &id).unwrap()[0].path, "w");
        assert_eq!(read(&"0".repeat(64)).unwrap_err().code, "artifact_unknown");
        assert_eq!((read("r1").unwrap_err().code, read("missing").unwrap_err().code), ("run_unknown", "path_unknown"));
        let text = format!(r#"{{"pool": {{"items": "{id}"}}, "scorer": "exact"}}"#);
        home.resolve("judge/artifacts", dir.path(), &mut crate::spec::read::<crate::spec::Exam>(&text).unwrap())
            .unwrap();
        assert!(home.verify("judge/artifacts", &id).is_ok(), "the judge keeps a copy of its own");
    }

    #[test]
    fn a_home_is_found_from_below_and_from_a_linked_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let mut git = Command::new("git");
            git.args(["-c", "user.name=t", "-c", "user.email=t@localhost"]).args(args);
            assert!(git.current_dir(dir.path().join("main")).output().unwrap().status.success());
        };
        make_dir(&dir.path().join("main/a/b")).unwrap();
        assert_eq!(Home::find(&dir.path().join("main/a")).err().unwrap().code, "no_home");
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&["worktree", "add", "-q", "../linked"]);
        let home = Home::init(&dir.path().join("main")).unwrap();
        assert_eq!(Home::find(&dir.path().join("main/a/b")).unwrap().root, home.root);
        assert_eq!(Home::find(&dir.path().join("linked")).unwrap().root, home.root);
    }
}
