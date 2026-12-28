use super::*;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;

/// One archive entry, written byte for byte (names are not checked, so hostile ones can be).
enum E<'a> {
    File(&'a str, u32, &'a [u8]),
    Dir(&'a str),
    Link(&'a str, &'a str),
    Hard(&'a str, &'a str),
    Kind(&'a str, tar::EntryType),
    /// A metadata record (GNU long name or link, PAX header) with this body.
    Meta(tar::EntryType, &'a [u8]),
    /// An empty regular file whose header's size field holds these bytes.
    Sized(&'a str, [u8; 12], &'a [u8]),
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
            E::Meta(kind, body) => ("././@LongLink", kind, 0o644, body, None),
            E::Sized(name, _, body) => (name, tar::EntryType::Regular, 0o644, body, None),
        };
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        if let Some(link) = link {
            header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
        header.set_entry_type(kind);
        header.set_mode(mode);
        header.set_size(body.len() as u64);
        if let E::Sized(_, size, _) = *entry {
            header.as_old_mut().size = size;
        }
        header.set_cksum();
        builder.append(&header, body).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// A PAX extended header's body: `<length> <key>=<value>\n` records, the length counting the
/// whole record, itself included.
fn pax(records: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (key, value) in records {
        let rest = format!(" {key}={value}\n");
        let mut len = rest.len() + 1;
        while format!("{len}").len() + rest.len() != len {
            len += 1;
        }
        out.extend_from_slice(format!("{len}{rest}").as_bytes());
    }
    out
}

fn unpack(strip: usize, include: &[String]) -> Unpack<'_> {
    Unpack { format: Format::TarGz, strip, include, name: None }
}

/// Unpacks `entries` into a new tree with `limits`, as the store does (`add`, then `finish`).
fn extract_with(entries: &[E], unpack: &Unpack, limits: Limits) -> (tempfile::TempDir, Result<Summary, Error>) {
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), limits);
    let result = extractor.add(Cursor::new(tar_gz(entries)), unpack).and_then(|()| extractor.finish());
    (dir, result)
}

/// Unpacks `entries` into `root`, which exists and is empty.
fn extract_into(root: &Path, entries: &[E]) -> Result<Summary, Error> {
    let mut extractor = Extractor::new(root, Limits::default());
    extractor.add(Cursor::new(tar_gz(entries)), &unpack(0, &[])).and_then(|()| extractor.finish())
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
    refused_with(&[E::Link("empty", "")], "has no target");
    refused_with(&[E::Dir("w/"), E::Dir("x/y/"), E::Link("x/y/p", "../../w"), E::Link("q", "x/y/p/../..")], "resolves outside");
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
    refused_with(&[E::Hard("h", "later"), E::File("later", 0o644, b"x")], "extracted before it");
    refused_with(&[E::Dir("d/"), E::Hard("h", "d")], "extracted before it");
    refused_with(&[E::Dir("real/"), E::File("real/f", 0o644, b"x"), E::Link("alias", "real"), E::Hard("h", "alias/f")], "extracted before it");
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
    let (_dir, result) = extract(&[E::Kind("sparse", tar::EntryType::GNUSparse)]);
    assert!(result.is_err(), "{result:?}");
}

#[test]
fn entry_count_and_size_bombs_are_refused() {
    let many: Vec<E> = (0..11).map(|_| E::Dir("d/")).collect();
    let (_dir, result) = extract_with(&many, &unpack(0, &[]), Limits { entries: 10, bytes: 1 << 20 });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 10 entries")), "{result:?}");
    let skipped: Vec<E> = (0..11).map(|_| E::File("x", 0o644, b"")).collect();
    let (_dir, result) = extract_with(&skipped, &unpack(1, &[]), Limits { entries: 10, bytes: 1 << 20 });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 10 entries")), "{result:?}");

    let big = vec![0u8; 4096];
    let limits = Limits { entries: 100, bytes: 4096 * 2 + 10 };
    let (dir, result) = extract_with(&[E::File("big", 0o644, &[0u8; 9000])], &unpack(0, &[]), limits);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 8202 bytes")), "{result:?}");
    assert!(!dir.path().join("big").exists());
    let (_dir, result) = extract_with(&[E::File("a", 0o644, &big), E::File("b", 0o644, &big), E::File("c", 0o644, &big)], &unpack(0, &[]), limits);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 8202 bytes")), "{result:?}");
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), Limits { entries: 10, bytes: 100 });
    let result = extractor.add(Cursor::new([1u8; 101]), &Unpack { format: Format::Bin, strip: 0, include: &[], name: Some("tool") });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 100 bytes")), "{result:?}");
}

#[test]
fn a_raw_executable_is_written_executable_under_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), Limits::default());
    extractor.add(Cursor::new(b"\x7fELF binary"), &Unpack { format: Format::Bin, strip: 0, include: &[], name: Some("jq") }).unwrap();
    assert_eq!(extractor.finish().unwrap(), Summary { entries: 1, bytes: 11 });
    assert_eq!(fs::read(dir.path().join("jq")).unwrap(), b"\x7fELF binary");
    assert_eq!(mode(&dir.path().join("jq")), 0o755);

    for name in ["", "../jq", "bin/jq", "/jq", "."] {
        let dir = tempfile::tempdir().unwrap();
        let result = Extractor::new(dir.path(), Limits::default()).add(Cursor::new(b"x"), &Unpack { format: Format::Bin, strip: 0, include: &[], name: Some(name) });
        assert!(matches!(result, Err(Error::Refused(_))), "{name:?}: {result:?}");
    }
    let include = vec!["bin".to_string()];
    let result = Extractor::new(dir.path(), Limits::default()).add(Cursor::new(b"x"), &Unpack { format: Format::Bin, strip: 1, include: &include, name: Some("x") });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("no strip or include")), "{result:?}");
}

#[test]
fn names_in_messages_are_escaped() {
    refused_with(&[E::File("../\x1b[31mred", 0o644, b"x")], "\\u{1b}[31mred");
}

#[test]
fn a_link_chain_may_not_leave_the_tree_and_come_back_in_through_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let name = dir.path().file_name().unwrap().to_str().unwrap().to_string();
    let target = format!("x/y/p/../{name}/bin/tool");
    let entries =
        [E::File("bin/tool", 0o755, b"tool"), E::Dir("x/y/"), E::Link("x/y/p", "../.."), E::Link("q", &target)];
    match extract_into(dir.path(), &entries) {
        Err(Error::Refused(why)) => assert!(why.contains("link \"q\" resolves outside"), "{why}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(fs::canonicalize(dir.path().join("q")).unwrap(), fs::canonicalize(dir.path().join("bin/tool")).unwrap(), "the case the old check let through");

    let dir = tempfile::tempdir().unwrap();
    extract_into(dir.path(), &[E::File("bin/tool", 0o755, b"tool"), E::Dir("x/y/"), E::Link("x/y/p", "../.."), E::Link("q", "x/y/p/bin/tool")]).unwrap();
    assert_eq!(resolve(dir.path(), Path::new("q")).unwrap(), Path::new("bin/tool"));
    assert_eq!(resolve(dir.path(), Path::new("x/y/p")).unwrap(), Path::new(""));
}

#[test]
fn bodies_skipped_by_strip_or_include_count_against_the_expansion_budget() {
    let limits = Limits { entries: 10, bytes: 100 };
    let budget = limits.expanded();
    let zeros = vec![0u8; budget as usize + 4096];
    let message = format!("expands to more than {budget} bytes");
    let (dir, result) = extract_with(&[E::File("README", 0o644, &zeros), E::File("pkg/tool", 0o755, b"x")], &unpack(1, &[]), limits);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains(&message)), "{result:?}");
    assert!(!dir.path().join("tool").exists(), "nothing after the bomb is unpacked");
    let include = vec!["bin".to_string()];
    let (_dir, result) = extract_with(&[E::File("docs/big", 0o644, &zeros)], &unpack(0, &include), limits);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains(&message)), "{result:?}");
    let small = vec![0u8; 50_000];
    let (dir, result) = extract_with(&[E::File("README", 0o644, &small), E::File("pkg/tool", 0o755, b"x")], &unpack(1, &[]), limits);
    result.unwrap();
    assert!(dir.path().join("tool").is_file());
}

#[test]
fn long_name_long_link_and_pax_records_are_capped() {
    let over = vec![b'a'; MAX_METADATA as usize + 1];
    for (kind, what) in [
        (tar::EntryType::GNULongName, "GNU long-name record"),
        (tar::EntryType::GNULongLink, "GNU long-link record"),
        (tar::EntryType::XHeader, "PAX extended header"),
        (tar::EntryType::XGlobalHeader, "PAX global header"),
    ] {
        refused_with(&[E::Meta(kind, &over), E::File("f", 0o644, b"x")], &format!("{what} of {} bytes", over.len()));
    }
    let mut at_cap = vec![b'n'; MAX_METADATA as usize - 3];
    at_cap.extend_from_slice(b"/..");
    refused_with(&[E::Meta(tar::EntryType::GNULongName, &at_cap), E::File("f", 0o644, b"x")], "climbs out");
}

#[test]
fn long_names_and_pax_paths_are_honoured_and_never_ambiguous() {
    let long = format!("pkg/{}/tool", "d".repeat(150));
    let long_link = format!("{}/tool", "d".repeat(150));
    let mut name_rec = long.clone().into_bytes();
    name_rec.push(0);
    let pax_rec = pax(&[("path", "pkg/pax-named"), ("linkpath", &long_link), ("mtime", "1700000000.5")]);
    let (dir, result) = extract_with(
        &[
            E::Meta(tar::EntryType::GNULongName, &name_rec),
            E::File("short-name-ignored", 0o755, b"tool"),
            E::Meta(tar::EntryType::XHeader, &pax_rec),
            E::Link("also-ignored", "x"),
        ],
        &unpack(1, &[]),
        Limits::default(),
    );
    result.unwrap();
    assert_eq!(fs::read(dir.path().join(&long[4..])).unwrap(), b"tool");
    assert_eq!(fs::read_link(dir.path().join("pax-named")).unwrap(), Path::new(&long_link));
    assert!(!dir.path().join("short-name-ignored").exists());

    let path = pax(&[("path", "b")]);
    let name = b"a\0".to_vec();
    refused_with(&[E::Meta(tar::EntryType::GNULongName, &name), E::Meta(tar::EntryType::XHeader, &path), E::File("f", 0o644, b"x")], "path two different ways");
    refused_with(&[E::Meta(tar::EntryType::XHeader, &pax(&[("path", "a"), ("path", "b")])), E::File("f", 0o644, b"x")], "path twice");
    refused_with(&[E::Meta(tar::EntryType::GNULongName, &name), E::Meta(tar::EntryType::GNULongName, &name), E::File("f", 0o644, b"x")], "two GNU long-name records");
    refused_with(&[E::Meta(tar::EntryType::XHeader, &pax(&[("size", "0")])), E::File("f", 0o644, b"x")], "PAX size disagrees");
    refused_with(&[E::Meta(tar::EntryType::XHeader, &pax(&[("GNU.sparse.map", "0,1")])), E::File("f", 0o644, b"x")], "sparse");
    refused_with(&[E::Meta(tar::EntryType::XHeader, b"garbage\n"), E::File("f", 0o644, b"x")], "malformed PAX");
    refused_with(&[E::Meta(tar::EntryType::GNULongName, b"a\0b\0"), E::File("f", 0o644, b"x")], "NUL byte");
    refused_with(&[E::File("f", 0o644, b"x"), E::Meta(tar::EntryType::GNULongName, &name)], "never comes");
    let (_dir, result) = extract(&[E::Meta(tar::EntryType::XHeader, &pax(&[("size", "1")])), E::File("f", 0o644, b"x")]);
    result.unwrap();
}

#[test]
fn pax_bodies_are_read_by_record_length() {
    let (dir, result) = extract(&[E::Meta(tar::EntryType::XHeader, &pax(&[("path", "odd\nname"), ("comment", "a\nb")])), E::File("f", 0o644, b"x")]);
    result.unwrap();
    assert_eq!(fs::read(dir.path().join("odd\nname")).unwrap(), b"x");
    let good = pax(&[("path", "a")]);
    for (label, body) in [
        ("an empty body", Vec::new()),
        ("an empty record after a good one", [good.clone(), b"\n".to_vec()].concat()),
        ("a length past the body", b"99 path=a\n".to_vec()),
        ("a length too short", b"3 a\n".to_vec()),
        ("no key", b"6 =ab\n".to_vec()),
        ("no newline at the end", b"9 path=ab".to_vec()),
        ("a length with a leading zero", b"010 path=a\n".to_vec()),
        ("no length", b" path=a\n".to_vec()),
    ] {
        let (_dir, result) = extract(&[E::Meta(tar::EntryType::XHeader, &body), E::File("f", 0o644, b"x")]);
        assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("malformed PAX extended header")), "{label}: {result:?}");
    }
    for body in [&b"garbage"[..], b""] {
        let (_dir, result) = extract(&[E::Meta(tar::EntryType::XGlobalHeader, body), E::File("f", 0o644, b"x")]);
        assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("malformed PAX global header")), "{body:?}: {result:?}");
    }
}

#[test]
fn global_pax_headers_may_not_shape_extraction() {
    let harmless = pax(&[("comment", "52d4f2e"), ("mtime", "1700000000"), ("uname", "root")]);
    let (dir, result) = extract(&[E::Meta(tar::EntryType::XGlobalHeader, &harmless), E::File("f", 0o644, b"x")]);
    result.unwrap();
    assert!(dir.path().join("f").is_file());
    for key in ["path", "linkpath", "size", "GNU.sparse.size"] {
        let body = pax(&[(key, "1")]);
        refused_with(&[E::Meta(tar::EntryType::XGlobalHeader, &body), E::File("f", 0o644, b"x")], &format!("global header sets {key}"));
    }
}

#[test]
fn an_agreeing_gnu_and_pax_name_is_accepted() {
    let name = b"pkg/tool\0".to_vec();
    let path = pax(&[("path", "pkg/tool")]);
    let (dir, result) = extract(&[E::Meta(tar::EntryType::GNULongName, &name), E::Meta(tar::EntryType::XHeader, &path), E::File("ignored", 0o755, b"x")]);
    result.unwrap();
    assert!(dir.path().join("pkg/tool").is_file());
}

#[test]
fn a_base_256_size_wider_than_64_bits_is_refused() {
    let mut fits = [0u8; 12];
    fits[0] = 0x80;
    fits[11] = 1;
    let (dir, result) = extract(&[E::Sized("one", fits, b"x")]);
    result.unwrap();
    assert_eq!(fs::read(dir.path().join("one")).unwrap(), b"x");
    let mut wide = fits;
    wide[3] = 1;
    refused_with(&[E::Sized("wide", wide, b"x")], "does not fit in 64 bits");
    let mut negative = [0u8; 12];
    negative[0] = 0xff;
    refused_with(&[E::Sized("negative", negative, b"")], "does not fit in 64 bits");
}

#[test]
fn a_trailing_slash_target_must_be_a_directory() {
    refused_with(&[E::File("tool", 0o755, b"x"), E::Link("a", "tool/")], "as the filesystem reads it");
    refused_with(&[E::File("tool", 0o755, b"x"), E::Link("a", "tool/.")], "as the filesystem reads it");
    let (dir, result) = extract(&[E::Dir("lib/"), E::File("lib/f", 0o644, b"x"), E::Link("l", "lib/")]);
    result.unwrap();
    assert_eq!(fs::read(dir.path().join("l/f")).unwrap(), b"x");
    assert!(resolve(dir.path(), Path::new("lib/f/")).is_err(), "a path given with a trailing slash too");
    assert_eq!(resolve(dir.path(), Path::new("lib/")).unwrap(), Path::new("lib"));
}

#[test]
fn pnpm_12_hard_links_point_back_to_files_the_same_archive_wrote() {
    let (dir, result) = extract(&[
        E::File("pnpm", 0o755, b"pnpm"),
        E::Dir("dist/"),
        E::Dir("dist/node_modules/"),
        E::File("dist/node_modules/isexe/dist/commonjs/package.json", 0o644, b"{\"type\":\"commonjs\"}"),
        E::File("dist/node_modules/nopt/LICENSE", 0o644, b"ISC"),
        E::Hard("dist/node_modules/which/LICENSE", "dist/node_modules/nopt/LICENSE"),
        E::Hard("dist/node_modules/tar/dist/commonjs/package.json", "dist/node_modules/isexe/dist/commonjs/package.json"),
        E::Hard("dist/node_modules/semver/LICENSE", "dist/node_modules/nopt/LICENSE"),
        E::File("dist/node_modules/fdir/dist/index.d.mts", 0o644, b"export {}"),
        E::Hard("dist/node_modules/fdir/dist/index.d.cts", "dist/node_modules/fdir/dist/index.d.mts"),
    ]);
    result.unwrap();
    use std::os::unix::fs::MetadataExt;
    let ino = |p: &str| fs::metadata(dir.path().join(p)).unwrap().ino();
    let license = ino("dist/node_modules/nopt/LICENSE");
    assert_eq!(ino("dist/node_modules/which/LICENSE"), license);
    assert_eq!(ino("dist/node_modules/semver/LICENSE"), license);
    assert_eq!(ino("dist/node_modules/tar/dist/commonjs/package.json"), ino("dist/node_modules/isexe/dist/commonjs/package.json"));
    assert_eq!(ino("dist/node_modules/fdir/dist/index.d.cts"), ino("dist/node_modules/fdir/dist/index.d.mts"));
    assert_eq!(mode(&dir.path().join("pnpm")), 0o755);
    refused_with(
        &[
            E::Hard("dist/node_modules/which/LICENSE", "dist/node_modules/nopt/LICENSE"),
            E::File("dist/node_modules/nopt/LICENSE", 0o644, b"ISC"),
        ],
        "extracted before it",
    );
}

#[test]
fn a_hard_link_may_not_point_into_another_archive_or_at_another_hard_link() {
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), Limits::default());
    extractor.add(Cursor::new(tar_gz(&[E::File("lib/f", 0o644, b"x")])), &unpack(0, &[])).unwrap();
    match extractor.add(Cursor::new(tar_gz(&[E::Hard("bin/h", "lib/f")])), &unpack(0, &[])) {
        Err(Error::Refused(why)) => assert!(why.contains("from the same archive"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(fs::symlink_metadata(dir.path().join("bin/h")).is_err());
    refused_with(&[E::File("f", 0o644, b"x"), E::Hard("h1", "f"), E::Hard("h2", "h1")], "from the same archive");
}

#[test]
fn archives_of_one_tree_share_directories_but_not_files_or_links() {
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), Limits::default());
    extractor.add(Cursor::new(tar_gz(&[E::Dir("bin/"), E::File("bin/rustc", 0o755, b"rustc"), E::File("lib/a", 0o644, b"a")])), &unpack(0, &[])).unwrap();
    extractor.add(Cursor::new(tar_gz(&[E::Dir("bin/"), E::File("bin/cargo", 0o755, b"cargo"), E::Link("lib/b", "a")])), &unpack(0, &[])).unwrap();
    for (entries, words) in [
        (vec![E::File("bin/rustc", 0o755, b"other")], "replaces an entry"),
        (vec![E::Link("bin/cargo", "rustc")], "replaces an entry"),
        (vec![E::File("lib/b", 0o644, b"b")], "replaces an entry"),
        (vec![E::Dir("bin/rustc/")], "replaces an entry"),
    ] {
        match extractor.add(Cursor::new(tar_gz(&entries)), &unpack(0, &[])) {
            Err(Error::Refused(why)) => assert!(why.contains(words), "{why}"),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(fs::read(dir.path().join("bin/rustc")).unwrap(), b"rustc");
    extractor.finish().unwrap();
}

/// One ZIP entry, written byte for byte by [`zip_bytes`] (names are not checked).
struct Z<'a> {
    name: &'a [u8],
    /// The Unix mode in the external attributes (made on Unix); `None` for a DOS-made entry
    /// with no attributes.
    mode: Option<u32>,
    body: &'a [u8],
    deflate: bool,
    /// A compression method number other than the one `deflate` picks.
    method: Option<u16>,
    encrypted: bool,
    /// An uncompressed size other than the body's.
    size: Option<u32>,
    /// MS-DOS attributes (0x10 directory, 0x20 archive) for an entry made on DOS, in place of
    /// `mode`.
    dos: Option<u8>,
}

impl<'a> Z<'a> {
    fn file(name: &'a str, mode: u32, body: &'a [u8]) -> Self {
        Z { name: name.as_bytes(), mode: Some(0o100000 | mode), body, deflate: true, method: None, encrypted: false, size: None, dos: None }
    }
    fn dir(name: &'a str) -> Self {
        Z { name: name.as_bytes(), mode: Some(0o040755), body: b"", deflate: false, method: None, encrypted: false, size: None, dos: None }
    }
    fn link(name: &'a str, target: &'a str) -> Self {
        Z { name: name.as_bytes(), mode: Some(0o120777), body: target.as_bytes(), deflate: false, method: None, encrypted: false, size: None, dos: None }
    }
    fn dos(name: &'a str, attributes: u8) -> Self {
        Z { dos: Some(attributes), ..Z::raw(name.as_bytes(), None, b"") }
    }
    fn raw(name: &'a [u8], mode: Option<u32>, body: &'a [u8]) -> Self {
        Z { name, mode, body, deflate: false, method: None, encrypted: false, size: None, dos: None }
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for b in bytes {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// A ZIP archive of `entries`: local headers and bodies, then the central directory, local and
/// central headers agreeing.
fn zip_bytes(entries: &[Z]) -> Vec<u8> {
    zip_bytes_after(b"", entries)
}

/// [`zip_bytes`] after `preamble`, every offset counted from the start of the file (the
/// preamble included), as a self-extracting archive writes them.
fn zip_bytes_after(preamble: &[u8], entries: &[Z]) -> Vec<u8> {
    let mut out = preamble.to_vec();
    let mut central = Vec::new();
    for e in entries {
        let data = if e.deflate {
            let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            enc.write_all(e.body).unwrap();
            enc.finish().unwrap()
        } else {
            e.body.to_vec()
        };
        let method = e.method.unwrap_or(if e.deflate { 8 } else { 0 });
        let flags: u16 = if e.encrypted { 1 } else { 0 };
        let size = e.size.unwrap_or(e.body.len() as u32);
        let offset = out.len() as u32;
        let common = |v: &mut Vec<u8>| {
            v.extend_from_slice(&20u16.to_le_bytes());
            v.extend_from_slice(&flags.to_le_bytes());
            v.extend_from_slice(&method.to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
            v.extend_from_slice(&0x21u16.to_le_bytes());
            v.extend_from_slice(&crc32(e.body).to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&size.to_le_bytes());
            v.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
        };
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        common(&mut out);
        out.extend_from_slice(e.name);
        out.extend_from_slice(&data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        let made_by: u16 = if e.mode.is_some() { (3 << 8) | 20 } else { 20 };
        central.extend_from_slice(&made_by.to_le_bytes());
        common(&mut central);
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        let external = match e.dos {
            Some(attributes) => u32::from(attributes),
            None => e.mode.unwrap_or(0) << 16,
        };
        central.extend_from_slice(&external.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(e.name);
    }
    let start = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn zip_unpack(strip: usize, include: &[String]) -> Unpack<'_> {
    Unpack { format: Format::Zip, strip, include, name: None }
}

fn extract_zip_bytes(bytes: Vec<u8>, unpack: &Unpack, limits: Limits) -> (tempfile::TempDir, Result<Summary, Error>) {
    let dir = tempfile::tempdir().unwrap();
    let mut extractor = Extractor::new(dir.path(), limits);
    let result = extractor.add(Cursor::new(bytes), unpack).and_then(|()| extractor.finish());
    (dir, result)
}

fn extract_zip(entries: &[Z]) -> (tempfile::TempDir, Result<Summary, Error>) {
    extract_zip_bytes(zip_bytes(entries), &zip_unpack(0, &[]), Limits::default())
}

fn zip_refused(entries: &[Z], words: &str) {
    let (_dir, result) = extract_zip(entries);
    match result {
        Err(Error::Refused(why)) => assert!(why.contains(words), "{why}"),
        other => panic!("expected a refusal containing {words:?}, got {other:?}"),
    }
}

#[test]
fn a_bun_zip_unpacks_its_executable_with_its_mode() {
    let body = vec![0x7fu8; 64 * 1024];
    let (dir, result) = extract_zip_bytes(
        zip_bytes(&[Z::dir("bun-darwin-aarch64/"), Z::file("bun-darwin-aarch64/bun", 0o755, &body)]),
        &zip_unpack(1, &[]),
        Limits::default(),
    );
    let summary = result.unwrap();
    assert_eq!(summary, Summary { entries: 2, bytes: body.len() as u64 });
    assert_eq!(fs::read(dir.path().join("bun")).unwrap(), body);
    assert_eq!(mode(&dir.path().join("bun")), 0o755);
}

#[test]
fn zip_modes_links_and_dos_entries_are_kept_as_tar_entries_are() {
    let mut stored = Z::file("pkg/lib/stored.txt", 0o600, b"stored");
    stored.deflate = false;
    let (dir, result) = extract_zip(&[
        Z::file("pkg/bin/tool", 0o4755, b"#!/bin/sh\n"),
        stored,
        Z::link("pkg/bin/alias", "tool"),
        Z::link("pkg/lib/up", "../bin/tool"),
        Z::raw(b"pkg/dos/", None, b""),
        Z::raw(b"pkg/dos/readme", None, b"dos"),
    ]);
    result.unwrap();
    let root = dir.path();
    assert_eq!(mode(&root.join("pkg/bin/tool")), 0o755, "executable bits kept, set-id dropped");
    assert_eq!(mode(&root.join("pkg/lib/stored.txt")), 0o644);
    assert_eq!(fs::read_link(root.join("pkg/bin/alias")).unwrap(), Path::new("tool"));
    assert_eq!(fs::read(root.join("pkg/lib/up")).unwrap(), b"#!/bin/sh\n");
    assert!(root.join("pkg/dos").is_dir());
    assert_eq!(mode(&root.join("pkg/dos/readme")), 0o644);
}

#[test]
fn zip_include_keeps_only_the_listed_subtrees_after_strip() {
    let include = vec!["bin".to_string()];
    let (dir, result) =
        extract_zip_bytes(zip_bytes(&[Z::file("t/bin/t", 0o755, b"t"), Z::file("t/src/x", 0o644, b"no")]), &zip_unpack(1, &include), Limits::default());
    assert_eq!(result.unwrap().entries, 2, "skipped entries count");
    assert!(dir.path().join("bin/t").is_file());
    assert!(!dir.path().join("src").exists());
}

#[test]
fn zip_names_are_checked_as_raw_bytes() {
    zip_refused(&[Z::raw(b"a\\..\\..\\x", Some(0o100644), b"x")], "backslash");
    zip_refused(&[Z::raw(b"a\0b", Some(0o100644), b"x")], "byte");
    zip_refused(&[Z::file("/etc/x", 0o644, b"x")], "absolute or climbs out");
    zip_refused(&[Z::file("a/../../x", 0o644, b"x")], "absolute or climbs out");
    let (_dir, result) =
        extract_zip_bytes(zip_bytes(&[Z::file("a/x", 0o644, b"1"), Z::file("b/x", 0o644, b"2")]), &zip_unpack(1, &[]), Limits::default());
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("replaces an entry")), "{result:?}");
}

#[test]
fn zip_entry_types_other_than_files_directories_and_links_are_refused() {
    for (kind, name) in [(0o010000, "fifo"), (0o020000, "char"), (0o060000, "block"), (0o140000, "socket")] {
        let (dir, result) = extract_zip(&[Z::raw(name.as_bytes(), Some(kind | 0o644), b"")]);
        assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("may not hold")), "{name}: {result:?}");
        assert!(fs::symlink_metadata(dir.path().join(name)).is_err());
    }
    zip_refused(&[Z::raw(b"d/", Some(0o040755), b"payload")], "bytes of content");
    let (dir, result) = extract_zip(&[Z::raw(b"f/", Some(0o100644), b"")]);
    result.unwrap();
    assert!(dir.path().join("f").is_dir());
}

#[test]
fn zip_links_must_have_a_target_that_stays_in_the_tree() {
    zip_refused(&[Z::link("l", "")], "target of 0 bytes");
    zip_refused(&[Z::raw(b"l", Some(0o120777), b"a\0b")], "NUL byte in its target");
    zip_refused(&[Z::link("l", "/etc/passwd")], "absolute target");
    zip_refused(&[Z::link("d/l", "../../x")], "points outside");
    zip_refused(&[Z::link("l", "missing")], "does not resolve");
    let long = "a/".repeat(MAX_METADATA as usize);
    zip_refused(&[Z::link("l", &long)], "target of");
}

#[test]
fn encrypted_entries_and_methods_other_than_stored_and_deflated_are_refused() {
    let mut encrypted = Z::file("f", 0o644, b"x");
    encrypted.encrypted = true;
    zip_refused(&[encrypted], "encrypted");
    for method in [12u16, 14, 93, 99] {
        let mut odd = Z::file("f", 0o644, b"x");
        odd.method = Some(method);
        let (_dir, result) = extract_zip(&[odd]);
        assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("only Stored or Deflated")), "method {method}: {result:?}");
    }
}

#[test]
fn a_zip_body_must_be_as_long_as_its_entry_says_and_within_the_limits() {
    let body = vec![0u8; 4096];
    let mut short = Z::file("f", 0o644, &body);
    short.size = Some(10);
    let (dir, result) = extract_zip(&[short]);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("larger than its declared")), "{result:?}");
    assert!(fs::metadata(dir.path().join("f")).map_or(true, |m| m.len() <= 11));
    let mut long = Z::file("f", 0o644, b"abc");
    long.size = Some(1000);
    let (_dir, result) = extract_zip(&[long]);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("unpacks to 3 bytes, but the archive says 1000")), "{result:?}");
    let mut crc = zip_bytes(&[Z::raw(b"f", Some(0o100644), b"abc")]);
    let at = crc.windows(3).position(|w| w == b"abc").unwrap();
    crc[at] = b'x';
    let (_dir, result) = extract_zip_bytes(crc, &zip_unpack(0, &[]), Limits::default());
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("is corrupt")), "{result:?}");
    let zeros = vec![0u8; 1024 * 1024];
    let (_dir, result) = extract_zip_bytes(zip_bytes(&[Z::file("bomb", 0o644, &zeros)]), &zip_unpack(0, &[]), Limits { entries: 10, bytes: 1024 });
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("unpacks to more than 1024 bytes")), "{result:?}");
    let (_dir, result) = extract_zip_bytes(
        zip_bytes(&[Z::file("a/skip", 0o644, b"x"), Z::file("b/keep", 0o644, b"y")]),
        &zip_unpack(0, &["b".to_string()]),
        Limits { entries: 1, bytes: 1024 },
    );
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("more than 1 entries")), "{result:?}");
}

#[test]
fn a_zip_another_reader_could_read_differently_is_refused() {
    let (_dir, result) = extract_zip(&[Z::file("twice", 0o644, b"a"), Z::file("twice", 0o644, b"b")]);
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("duplicate file names")), "{result:?}");
    let mut prefixed = b"#!/bin/sh\nexit 0\n".to_vec();
    prefixed.extend(zip_bytes(&[Z::file("f", 0o644, b"x")]));
    let (_dir, result) = extract_zip_bytes(prefixed, &zip_unpack(0, &[]), Limits::default());
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("17 bytes before its first entry")), "{result:?}");
    let counted = zip_bytes_after(b"#!/bin/sh\nexit 0\n", &[Z::file("f", 0o644, b"x")]);
    assert_eq!(zip::ZipArchive::new(Cursor::new(counted.clone())).unwrap().offset(), 0, "the shape the offset alone misses");
    let (_dir, result) = extract_zip_bytes(counted, &zip_unpack(0, &[]), Limits::default());
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("17 bytes before its first entry")), "{result:?}");
    let (_dir, result) = extract_zip_bytes(b"not a zip".to_vec(), &zip_unpack(0, &[]), Limits::default());
    assert!(matches!(result, Err(Error::Refused(ref why)) if why.contains("not a ZIP archive")), "{result:?}");
}

#[test]
fn dos_made_zip_entries_are_directories_by_attribute_or_by_name() {
    let (dir, result) = extract_zip(&[
        Z::dos("docs/", 0x10),
        Z::dos("more", 0x10),
        Z::dos("plain/", 0x20),
        Z { body: b"text", ..Z::dos("plain/readme", 0x20) },
    ]);
    result.unwrap();
    for name in ["docs", "more", "plain"] {
        assert!(fs::symlink_metadata(dir.path().join(name)).unwrap().is_dir(), "{name}");
    }
    assert_eq!(fs::read(dir.path().join("plain/readme")).unwrap(), b"text");
    assert_eq!(mode(&dir.path().join("plain/readme")), 0o644);
}
