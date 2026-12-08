use super::*;
use std::os::unix::fs::PermissionsExt;

/// One archive entry, written byte for byte (names are not checked, so hostile ones can be).
enum E<'a> {
    File(&'a str, u32, &'a [u8]),
    Dir(&'a str),
    Link(&'a str, &'a str),
    Hard(&'a str, &'a str),
    Kind(&'a str, tar::EntryType),
}

fn tar_gz(entries: &[E]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
    for entry in entries {
        let mut header = tar::Header::new_gnu();
        let (name, kind, mode, body, link): (&str, _, u32, &[u8], Option<&str>) = match *entry {
            E::File(name, mode, body) => (name, tar::EntryType::Regular, mode, body, None),
            E::Dir(name) => (name, tar::EntryType::Directory, 0o755, b"", None),
            E::Link(name, target) => (name, tar::EntryType::Symlink, 0o777, b"", Some(target)),
            E::Hard(name, target) => (name, tar::EntryType::Link, 0o644, b"", Some(target)),
            E::Kind(name, kind) => (name, kind, 0o644, b"", None),
        };
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        if let Some(link) = link {
            header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_size(body.len() as u64);
        header.set_cksum();
        builder.append(&header, body).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn unpack(strip: usize, include: &[String]) -> Unpack<'_> {
    Unpack { format: Format::TarGz, strip, include, name: None }
}

/// Unpacks `entries` into a new tree with `limits`, as the store does (`add`, then `finish`).
fn extract_with(entries: &[E], unpack: &Unpack, limits: Limits) -> (tempfile::TempDir, Result<Summary, Error>) {
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), limits);
    let result = extractor.add(&tar_gz(entries)[..], unpack).and_then(|()| extractor.finish());
    (dir, result)
}

fn extract(entries: &[E]) -> (tempfile::TempDir, Result<Summary, Error>) {
    extract_with(entries, &unpack(0, &[]), Limits::default())
}

/// The refusal `entries` must meet, with the words its message must contain.
fn refused_with(entries: &[E], words: &str) {
    let (_dir, result) = extract(entries);
    match result {
        Err(Error::Refused(why)) => assert!(why.contains(words), "{why}"),
        other => panic!("expected a refusal containing {words:?}, got {other:?}"),
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn executable_bits_and_links_inside_the_tree_are_kept() {
    let (dir, result) = extract_with(
        &[
            E::Dir("pkg-1.0/"),
            E::File("pkg-1.0/bin/tool", 0o4755, b"#!/bin/sh\n"),
            E::File("pkg-1.0/lib/data.txt", 0o600, b"data"),
            E::Link("pkg-1.0/bin/alias", "tool"),
            E::Link("pkg-1.0/lib/up", "../bin/./tool"),
            E::Link("pkg-1.0/libdir", "lib"),
            E::Hard("pkg-1.0/bin/again", "pkg-1.0/bin/tool"),
            E::Dir("pkg-1.0/share/empty/"),
            // Nothing left once stripped: skipped.
            E::File("README", 0o644, b"top"),
        ],
        &unpack(1, &[]),
        Limits::default(),
    );
    let summary = result.unwrap();
    let root = dir.path();
    assert_eq!(summary.entries, 9);
    assert_eq!(summary.bytes, 14, "what strip skipped is not written");
    assert_eq!(mode(&root.join("bin/tool")), 0o755, "executable bits kept, set-id dropped");
    assert_eq!(mode(&root.join("lib/data.txt")), 0o644);
    assert_eq!(fs::read_link(root.join("bin/alias")).unwrap(), Path::new("tool"));
    assert_eq!(fs::read_link(root.join("lib/up")).unwrap(), Path::new("../bin/./tool"));
    assert_eq!(fs::read(root.join("lib/up")).unwrap(), b"#!/bin/sh\n");
    assert_eq!(fs::read(root.join("libdir/data.txt")).unwrap(), b"data");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(fs::metadata(root.join("bin/again")).unwrap().ino(), fs::metadata(root.join("bin/tool")).unwrap().ino());
    assert!(root.join("share/empty").is_dir());
    assert!(!root.join("README").exists());
}

#[test]
fn include_keeps_only_the_listed_subtrees_after_strip() {
    let include = vec!["skills/".to_string(), "bin/fnox".to_string()];
    let (dir, result) = extract_with(
        &[
            E::File("fnox-1.0/bin/fnox", 0o755, b"bin"),
            E::File("fnox-1.0/bin/fnox-helper", 0o755, b"no"),
            E::File("fnox-1.0/skills/a/SKILL.md", 0o644, b"a"),
            E::File("fnox-1.0/src/main.rs", 0o644, b"no"),
            E::File("fnox-1.0/skillsextra", 0o644, b"no"),
        ],
        &unpack(1, &include),
        Limits::default(),
    );
    result.unwrap();
    let root = dir.path();
    assert!(root.join("bin/fnox").is_file());
    assert!(root.join("skills/a/SKILL.md").is_file());
    for gone in ["bin/fnox-helper", "src", "skillsextra"] {
        assert!(!root.join(gone).exists(), "{gone}");
    }
}

#[test]
fn entries_climbing_out_with_dot_dot_are_refused() {
    refused_with(&[E::File("../evil", 0o644, b"x")], "climbs out");
    refused_with(&[E::File("pkg/../../evil", 0o644, b"x")], "climbs out");
    refused_with(&[E::File("pkg/a/../b", 0o644, b"x")], "climbs out");
}

#[test]
fn absolute_entries_are_refused() {
    refused_with(&[E::File("/tmp/stack-archive-test-evil", 0o644, b"x")], "absolute");
    refused_with(&[E::Dir("/tmp/")], "absolute");
}

#[test]
fn links_that_leave_the_tree_are_refused() {
    refused_with(&[E::Link("bin/sh", "/bin/sh")], "absolute target");
    refused_with(&[E::Link("bin/up", "../../etc/passwd")], "outside the extracted tree");
    refused_with(&[E::Link("up", "..")], "outside the extracted tree");
    // The reader reports an empty target as none.
    refused_with(&[E::Link("empty", "")], "has no target");
    // Lexically inside, but through another link it resolves above the tree: `x/y/p` leads to
    // `w`, so `x/y/p/../..` is the tree's parent.
    refused_with(&[E::Dir("w/"), E::Dir("x/y/"), E::Link("x/y/p", "../../w"), E::Link("q", "x/y/p/../..")], "resolves outside");
    // Resolving nowhere, or in a loop, is not resolving inside.
    refused_with(&[E::Link("dangling", "missing")], "does not resolve");
    refused_with(&[E::Link("a", "b"), E::Link("b", "a")], "does not resolve");
}

#[test]
fn nothing_is_written_through_a_link_or_over_an_entry() {
    refused_with(&[E::Dir("real/"), E::Link("alias", "real"), E::File("alias/file", 0o644, b"x")], "not a directory");
    refused_with(&[E::File("file", 0o644, b"x"), E::File("file/inner", 0o644, b"x")], "not a directory");
    refused_with(&[E::File("twice", 0o644, b"a"), E::File("twice", 0o644, b"b")], "replaces an entry");
    refused_with(&[E::File("target", 0o644, b"a"), E::Link("name", "target"), E::File("name", 0o644, b"b")], "replaces an entry");
    refused_with(&[E::File("name", 0o644, b"a"), E::Link("name", "other")], "replaces an entry");
    refused_with(&[E::Link("name", "."), E::Dir("name/")], "replaces an entry");
}

#[test]
fn hard_links_outside_the_tree_are_refused() {
    refused_with(&[E::Hard("h", "../outside")], "points outside");
    refused_with(&[E::Hard("h", "/etc/passwd")], "points outside");
    // A target not extracted (yet), a directory, or a file reached through a link.
    refused_with(&[E::Hard("h", "later"), E::File("later", 0o644, b"x")], "extracted before it");
    refused_with(&[E::Dir("d/"), E::Hard("h", "d")], "extracted before it");
    refused_with(&[E::Dir("real/"), E::File("real/f", 0o644, b"x"), E::Link("alias", "real"), E::Hard("h", "alias/f")], "extracted before it");
    // A target `strip` or `include` leaves out is not in the tree either.
    let (_dir, result) = extract_with(&[E::File("top", 0o644, b"x"), E::Hard("pkg/h", "top")], &unpack(1, &[]), Limits::default());
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("points outside")), "{result:?}");
    let include = vec!["bin".to_string()];
    let (_dir, result) = extract_with(&[E::File("lib/f", 0o644, b"x"), E::Hard("bin/h", "lib/f")], &unpack(0, &include), Limits::default());
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("points outside")), "{result:?}");
}

#[test]
fn devices_fifos_and_other_special_entries_are_refused() {
    for kind in [tar::EntryType::Char, tar::EntryType::Block, tar::EntryType::Fifo, tar::EntryType::new(b'V'), tar::EntryType::new(b'Z')] {
        let (dir, result) = extract(&[E::Kind("special", kind)]);
        assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("may not hold")), "{kind:?}: {result:?}");
        assert!(fs::symlink_metadata(dir.path().join("special")).is_err(), "{kind:?}");
    }
    // A sparse entry is refused, by the extractor or by the reader before it.
    let (_dir, result) = extract(&[E::Kind("sparse", tar::EntryType::GNUSparse)]);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn entry_count_and_size_bombs_are_refused() {
    let many: Vec<E> = (0..11).map(|_| E::Dir("d/")).collect();
    let (_dir, result) = extract_with(&many, &unpack(0, &[]), Limits { entries: 10, bytes: 1 << 20 });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 10 entries")), "{result:?}");
    // Skipped entries count too.
    let skipped: Vec<E> = (0..11).map(|_| E::File("x", 0o644, b"")).collect();
    let (_dir, result) = extract_with(&skipped, &unpack(1, &[]), Limits { entries: 10, bytes: 1 << 20 });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 10 entries")), "{result:?}");

    let big = vec![0u8; 4096];
    let limits = Limits { entries: 100, bytes: 4096 * 2 + 10 };
    // One entry announcing more than is left: refused before it is written.
    let (dir, result) = extract_with(&[E::File("big", 0o644, &[0u8; 9000])], &unpack(0, &[]), limits);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 8202 bytes")), "{result:?}");
    assert!(!dir.path().join("big").exists());
    // Many entries adding up to more.
    let (_dir, result) = extract_with(&[E::File("a", 0o644, &big), E::File("b", 0o644, &big), E::File("c", 0o644, &big)], &unpack(0, &[]), limits);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 8202 bytes")), "{result:?}");
    // A raw executable is bounded the same way.
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), Limits { entries: 10, bytes: 100 });
    let result = extractor.add(&[1u8; 101][..], &Unpack { format: Format::Bin, strip: 0, include: &[], name: Some("tool") });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 100 bytes")), "{result:?}");
}

#[test]
fn a_raw_executable_is_written_executable_under_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), Limits::default());
    extractor.add(&b"\x7fELF binary"[..], &Unpack { format: Format::Bin, strip: 0, include: &[], name: Some("jq") }).unwrap();
    assert_eq!(extractor.finish().unwrap(), Summary { entries: 1, bytes: 11 });
    assert_eq!(fs::read(dir.path().join("jq")).unwrap(), b"\x7fELF binary");
    assert_eq!(mode(&dir.path().join("jq")), 0o755);

    for name in ["", "../jq", "bin/jq", "/jq", "."] {
        let dir = tempfile::tempdir().unwrap();
        let result = Extractor::new(dir.path(), Limits::default()).add(&b"x"[..], &Unpack { format: Format::Bin, strip: 0, include: &[], name: Some(name) });
        assert!(matches!(result, Err(Error::Refused(_))), "{name:?}: {result:?}");
    }
    let include = vec!["bin".to_string()];
    let result = Extractor::new(dir.path(), Limits::default()).add(&b"x"[..], &Unpack { format: Format::Bin, strip: 1, include: &include, name: Some("x") });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("no strip or include")), "{result:?}");
}

#[test]
fn names_in_messages_are_escaped() {
    refused_with(&[E::File("../\x1b[31mred", 0o644, b"x")], "\\u{1b}[31mred");
}
