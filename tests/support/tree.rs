use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Visit links themselves, never their targets.
pub fn walk(path: &Path, visit: &mut impl FnMut(&Path, &fs::Metadata)) {
    let Ok(meta) = fs::symlink_metadata(path) else { return };
    visit(path, &meta);
    if meta.is_dir() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            walk(&entry.path(), visit);
        }
    }
}

/// TempDir cannot unlink files in sealed store entries. Files may be hard links
/// into another cache, so only change the directories we need to empty.
pub fn unseal(root: &Path) {
    walk(root, &mut |path, meta| {
        if meta.is_dir() && meta.permissions().mode() & 0o700 != 0o700 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        }
    });
}
