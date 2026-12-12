use super::*;

#[test]
fn platform_names_are_canonical_and_validated() {
    assert_eq!(platform_of("macos", "aarch64"), "macos-arm64");
    assert_eq!(platform_of("linux", "x86_64"), "linux-x64");
    assert_eq!(canonical_platform("macos-aarch64"), "macos-arm64");
    assert_eq!(canonical_platform("linux-x86_64"), "linux-x64");
    assert_eq!(canonical_platform("linux-x64"), "linux-x64");
    assert!(valid_platform(&current_platform()), "{}", current_platform());
    for ok in ["macos-arm64", "linux-x64-musl", "linux-arm64-musl-baseline", "windows-x64", "linux-riscv64"] {
        assert!(valid_platform(ok), "{ok}");
    }
    for bad in ["darwin-arm64", "linux-amd64", "macos", "linux-x64-alpine", "current", ""] {
        assert!(!valid_platform(bad), "{bad}");
    }
}

/// A filesystem root with the given files (empty) and os-release text.
fn linux_root(files: &[&str], os_release: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for f in files {
        let path = dir.path().join(f);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }
    if let Some(text) = os_release {
        std::fs::create_dir_all(dir.path().join("etc")).unwrap();
        std::fs::write(dir.path().join("etc/os-release"), text).unwrap();
    }
    dir
}

#[test]
fn the_c_library_is_detected_from_os_release_then_loaders_and_never_guessed() {
    let gnu = linux_root(&["lib64/ld-linux-x86-64.so.2"], Some("ID=debian\n"));
    assert_eq!(detect_libc(gnu.path()), Libc::Gnu);
    let musl = linux_root(&["lib/ld-musl-x86_64.so.1"], None);
    assert_eq!(detect_libc(musl.path()), Libc::Musl);
    // Alpine with gcompat has a glibc loader too; os-release decides first.
    let gcompat = linux_root(&["lib/ld-linux-x86-64.so.2", "lib/ld-musl-x86_64.so.1"], Some("NAME=\"Alpine Linux\"\nID=alpine\n"));
    assert_eq!(detect_libc(gcompat.path()), Libc::Musl);
    let derived = linux_root(&["lib/ld-linux-aarch64.so.1"], Some("ID=\"mydistro\"\nID_LIKE='postmarketos alpine'\n"));
    assert_eq!(detect_libc(derived.path()), Libc::Musl);
    let both_loaders = linux_root(&["lib/ld-linux-x86-64.so.2", "lib/ld-musl-x86_64.so.1"], Some("ID=ubuntu\nID_LIKE=debian\n"));
    assert_eq!(detect_libc(both_loaders.path()), Libc::Gnu, "a glibc loader wins over a musl one");
    // No ID line: os-release says nothing, even with ID_LIKE.
    let no_id = linux_root(&[], Some("ID_LIKE=alpine\n"));
    assert_eq!(detect_libc(no_id.path()), Libc::Undetected);
    // A scratch container: nothing says, and Stack does not guess.
    let scratch = linux_root(&["lib/libc.so"], None);
    assert_eq!(detect_libc(scratch.path()), Libc::Undetected);
}

#[test]
fn os_release_values_are_unquoted_as_a_shell_unquotes_them() {
    assert_eq!(os_release_ids("ID=alpine\nID_LIKE=\"a b\"\n"), ["alpine", "a", "b"]);
    assert_eq!(os_release_ids("# c\n ID = 'chimera' \n"), ["chimera"]);
    assert_eq!(os_release_ids("ID=\"x\\\"y\" trailing\n"), ["x\"y"]);
    assert!(os_release_ids("NAME=foo\n").is_empty());
}

#[test]
fn this_machine_is_named_by_its_os_architecture_and_c_library() {
    let host = Host::current();
    assert_eq!(current_platform(), host.name());
    assert!(valid_platform(&host.name()), "{host:?}");
    assert_eq!(host.base(), platform_of(std::env::consts::OS, std::env::consts::ARCH));
    if std::env::consts::OS != "linux" {
        assert_eq!(host.libc, None);
        assert_eq!(host.name(), host.base());
    }
}
