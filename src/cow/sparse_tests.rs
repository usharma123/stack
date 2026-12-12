use super::*;
use std::os::unix::fs::{FileExt, MetadataExt};

const MIB: u64 = 1 << 20;

// Write past EOF first. APFS can zero-fill small gaps and gaps after the first write.
pub(super) fn leading_hole(path: &Path) -> u64 {
    let len = 32 * MIB;
    let tail: Vec<u8> = (0..65536).map(|i| (i % 251) as u8).collect();
    fs::File::create(path).unwrap().write_all_at(&tail, len - tail.len() as u64).unwrap();
    len
}

pub(super) fn check_allocation(from: &Path, to: &Path) {
    let allocated = |p: &Path| fs::metadata(p).unwrap().blocks() * 512;
    let (len, source, copy) = (fs::metadata(from).unwrap().len(), allocated(from), allocated(to));
    eprintln!("sparse copy: logical={len} source_allocated={source} copy_allocated={copy}");
    if source > len / 2 {
        assert!(std::env::var_os("CI").is_none(), "the test filesystem stored the fixture densely");
        eprintln!("the test filesystem stored the fixture densely, skipping the allocation bound");
        return;
    }
    assert!(copy <= source + 65536, "copy allocated {copy} bytes, source {source} of {len}");
}

fn check_copy(from: &Path, len: u64) {
    fs::set_permissions(from, fs::Permissions::from_mode(0o640)).unwrap();
    let paths: &[&[Step]] = &[
        &[Step::FileClone],
        #[cfg(target_os = "linux")]
        &[Step::FileClone, Step::KernelCopy],
    ];
    for (i, steps) in paths.iter().enumerate() {
        let _denied = deny(steps);
        #[cfg(target_os = "linux")]
        linux::SENT.set(0);
        let to = from.with_extension(format!("copy{i}"));
        assert_eq!(clone_file(from, &to).unwrap(), Cloned::Copied(len), "{steps:?}");
        let meta = fs::metadata(&to).unwrap();
        assert_eq!(meta.len(), len);
        assert_eq!(meta.mode() & 0o777, 0o640);
        check_allocation(from, &to);
        let expected = fs::read(from).unwrap();
        #[cfg(target_os = "linux")]
        {
            let sent = linux::SENT.get();
            eprintln!("{steps:?} sendfile bytes={sent}");
            if steps.contains(&Step::KernelCopy) {
                assert_eq!(sent, 0);
            } else if expected.iter().any(|&b| b != 0) {
                assert!(sent > 0, "sendfile must actually transfer data");
            }
        }
        assert!(fs::read(&to).unwrap() == expected, "{steps:?}: contents");
    }
}

#[test]
fn a_leading_hole_is_kept_after_a_refused_clone() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("source");
    let len = leading_hole(&from);
    check_copy(&from, len);
}

#[cfg(target_os = "macos")]
#[test]
fn an_all_hole_file_and_a_trailing_hole_keep_their_logical_end() {
    let dir = tempfile::tempdir().unwrap();
    let _copy = deny(&[Step::FileClone]);
    let len = (20 * MIB) + 17;
    for (name, prefix) in [("all", &b""[..]), ("tail", &b"prefix"[..])] {
        let from = dir.path().join(name);
        let to = from.with_extension("copy");
        let file = fs::File::create(&from).unwrap();
        file.write_all_at(prefix, 0).unwrap();
        file.set_len(len).unwrap();
        assert_eq!(clone_file(&from, &to).unwrap(), Cloned::Copied(len));
        assert!(fs::read(&from).unwrap() == fs::read(&to).unwrap());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn holes_before_between_and_after_unaligned_data_and_an_all_hole_file() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("ranges");
    let file = fs::File::create(&from).unwrap();
    // Longer than a read/write buffer and no flush before looking up the extents.
    file.write_all_at(&vec![0x79; 300_007], MIB + 17).unwrap();
    file.write_all_at(b"data", 4 * MIB + 4095).unwrap();
    let len = 8 * MIB + 37;
    file.set_len(len).unwrap();
    check_copy(&from, len);

    let empty = dir.path().join("no-data");
    fs::File::create(&empty).unwrap().set_len(len).unwrap();
    check_copy(&empty, len);
}
