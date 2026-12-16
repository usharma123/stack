//! Checkout admission for a scoped server. User code (including stack_exec)
//! retains the server user's privileges. This is not a filesystem sandbox.

use super::{Discovery, Policy, FLEET};
use crate::error::{Result, StackError};
use serde_json::Value;
use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct Scope {
    registered: PathBuf,
    pub(super) root: PathBuf,
    // Keep the inode pinned even if the registered tree is unlinked and replaced.
    directory: File,
}

impl Policy {
    pub fn new(host_purge: bool, scope: Option<&Path>) -> Result<Self> {
        let scope = scope.map(Scope::open).transpose()?.map(Arc::new);
        Ok(Self { host_purge, scope })
    }

    pub(super) fn allows(&self, name: &str) -> bool {
        self.scope.is_none() || !(matches!(name, "stack_ps" | "stack_gc" | "stack_mv") || name.starts_with("stack_snapshot_"))
    }

    pub(super) fn excluded_args(&self, name: &str) -> &'static [&'static str] {
        if self.scope.is_none() {
            &[]
        } else if FLEET.contains(&name) {
            &["all", "project", "labels"]
        } else if name == "stack_up" {
            &["from_snapshot", "prepared", "replace_stale"]
        } else if name == "stack_run" {
            &["prepared", "replace_stale"]
        } else {
            &[]
        }
    }

    pub(super) fn check_call(&self, name: &str, args: &Value) -> Result<()> {
        if !self.allows(name) {
            return Err(denied(format!("{name} is disabled by --scope")));
        }
        for key in self.excluded_args(name) {
            if !args[*key].is_null() {
                return Err(denied(format!("{name}: `{key}` is disabled by --scope")));
            }
        }
        Ok(())
    }
}

fn denied(why: impl Into<String>) -> StackError {
    StackError::new("scope_denied", why)
}

impl Scope {
    fn open(path: &Path) -> Result<Self> {
        let missing = |e| StackError::new("dir_not_found", format!("--scope {}: {e}", path.display()));
        let registered = std::env::current_dir().map_err(missing)?.join(path);
        let root = registered.canonicalize().map_err(missing)?;
        if path.as_os_str().is_empty() || !root.is_dir() {
            return Err(StackError::new("usage", "--scope requires an existing directory"));
        }
        let directory = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&root).map_err(missing)?;
        let scope = Self { registered, root, directory };
        scope.intact()?;
        Ok(scope)
    }

    fn intact(&self) -> Result<()> {
        let changed = || denied("the registered --scope directory changed or became inaccessible");
        let pinned = self.directory.metadata().map_err(|_| changed())?;
        let current = self.root.symlink_metadata().map_err(|_| changed())?;
        if (current.dev(), current.ino()) != (pinned.dev(), pinned.ino())
            || self.registered.canonicalize().map_err(|_| changed())? != self.root
            || self.root.canonicalize().map_err(|_| changed())? != self.root
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Let the kernel resolve symlinks before '..'. Never substitute a
    /// lexically normalized path when part of the walk is missing.
    pub(super) fn resolve(&self, path: &Path) -> Result<PathBuf> {
        self.intact()?;
        if path.is_absolute() {
            if let Ok(real) = path.canonicalize() {
                if real.starts_with(&self.root) {
                    return Ok(real);
                }
            }
        }
        Err(denied(format!("{} cannot be resolved inside the server's --scope", path.display())))
    }

    /// Recheck queued paths at dispatch, without choosing another checkout or
    /// following a manifest or lock link outside the scope.
    pub(super) fn check(&self, d: &Discovery) -> Result<()> {
        if self.resolve(&d.from)? != d.from || self.resolve(&d.root)? != d.root {
            return Err(denied("checkout path changed while the call was queued"));
        }
        for name in [crate::manifest::PROJECT_FILE, crate::lock::LOCK_FILE] {
            let path = d.root.join(name);
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_symlink() => { self.resolve(&path)?; }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(denied(format!("cannot check {name} inside --scope"))),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{resolve_call, Profile};
    use serde_json::json;
    use std::os::unix::fs::symlink;

    #[test]
    fn roots_are_bounded_and_discovery_stops_at_the_pinned_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().canonicalize().unwrap();
        let scope = parent.join("checkout");
        let sub = scope.join("src");
        let sibling = parent.join("checkout-two");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(sibling.join("inside")).unwrap();
        fs::write(parent.join("stack.toml"), "").unwrap();
        symlink(sibling.join("inside"), scope.join("escape")).unwrap();
        let policy = Policy::new(false, Some(&scope)).unwrap();
        let locate = |dir: Option<&Path>, roots: Option<&[PathBuf]>| {
            resolve_call(Profile::Full, &policy, &json!({"name":"stack_inspect","arguments":{"dir":dir}}), roots).map(Option::unwrap)
        };
        let found = locate(Some(&sub), None).unwrap();
        assert!(!found.found && found.root == sub && found.stop == scope);
        fs::write(scope.join("stack.toml"), "").unwrap();
        assert_eq!(locate(None, None).unwrap().root, scope);
        assert_eq!(locate(None, Some(std::slice::from_ref(&sub))).unwrap().root, scope);
        assert_eq!(locate(None, Some(&[sub.clone(), scope.clone()])).unwrap_err().code, "usage");
        assert_eq!(locate(None, Some(&[sub.clone(), sibling.clone()])).unwrap_err().code, "scope_denied");
        assert_eq!(locate(Some(&sub), Some(std::slice::from_ref(&sibling))).unwrap().root, scope);
        for bad in [sibling, scope.join("escape/.."), scope.join("escape/../missing"), scope.join("../other")] {
            assert_eq!(locate(Some(&bad), None).unwrap_err().code, "scope_denied");
        }
        let queued = locate(Some(&sub), None).unwrap();
        fs::rename(&scope, parent.join("moved")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(locate(None, None).unwrap_err().code, "scope_denied");
        assert_eq!(policy.scope.as_ref().unwrap().check(&queued).unwrap_err().code, "scope_denied");
        fs::remove_dir(&sub).unwrap();
        fs::remove_dir(&scope).unwrap();
        symlink(&parent, &scope).unwrap();
        assert_eq!(locate(None, None).unwrap_err().code, "scope_denied");
    }

    #[test]
    fn a_queued_call_rechecks_manifest_and_directory_links() {
        let t = tempfile::tempdir().unwrap();
        let top = t.path().canonicalize().unwrap();
        let root = top.join("app");
        let nested = root.join("src");
        fs::create_dir_all(&nested).unwrap();
        fs::write(top.join("stack.toml"), "").unwrap();
        let manifest = root.join("stack.toml");
        fs::write(&manifest, "").unwrap();
        let policy = Policy::new(false, Some(&root)).unwrap();
        let queued = resolve_call(Profile::Full, &policy, &json!({"name":"stack_inspect","arguments":{"dir":nested}}), None).unwrap().unwrap();
        let scope = policy.scope.as_ref().unwrap();
        fs::remove_file(&manifest).unwrap();
        symlink(top.join("stack.toml"), &manifest).unwrap();
        assert_eq!(scope.check(&queued).unwrap_err().code, "scope_denied");
        fs::remove_file(&manifest).unwrap();
        fs::remove_dir(&nested).unwrap();
        symlink(top, &nested).unwrap();
        assert_eq!(scope.check(&queued).unwrap_err().code, "scope_denied");
    }
}
