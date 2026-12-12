//! FICLONE and its fallback. Neither sendfile nor the manual loop remaps extents.

use super::{denied, read_write, Step};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

/// The same clone request for a file copy and the storage probe.
pub(super) fn reflink(source: &File, dest: &File) -> io::Result<()> {
    // SAFETY: two valid open descriptors. FICLONE shares the source's extents or fails.
    if unsafe { libc::ioctl(dest.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Both descriptors start at zero and the destination is empty. The source is stable
/// (a stopped service or a template). Keep the sequential path for generated files
/// that report zero length, non-seekable files and filesystems without extent seeks.
pub(super) fn transfer(source: &File, dest: &File, len: u64) -> io::Result<()> {
    if len == 0 || seek(dest, 0, libc::SEEK_SET).is_err() {
        return sequential(source, dest);
    }
    let mut pos = 0;
    let mut buffer: Option<Vec<u8>> = None;
    while pos < len {
        let start = match seek(source, pos, libc::SEEK_DATA) {
            Ok(n) => n,
            // No more data. Only a trailing hole (including an all-hole file) needs
            // a truncate. Do not turn a source truncated under us into zeroes.
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                if source.metadata()?.len() != len {
                    return Err(short_source());
                }
                return dest.set_len(len);
            }
            // A failed first seek left both cursors at zero. Even a file that
            // cannot seek at all can still be copied without rewinding.
            Err(_) if pos == 0 => return sequential(source, dest),
            Err(e) => return Err(e),
        };
        let end = match seek(source, start, libc::SEEK_HOLE) {
            Ok(n) if pos <= start && start < len && n > start => n.min(len),
            // Here SEEK_DATA succeeded, so the cursor must be reset. Once any data
            // has moved, a bad range or failed seek is an error, never a restart.
            _ if pos == 0 => return from_start(source, dest),
            Err(e) => return Err(e),
            Ok(_) => return Err(io::Error::other("inconsistent data and hole offsets")),
        };
        if start != pos && buffer.is_none() {
            if let Err(e) = seek(dest, start, libc::SEEK_SET) {
                return if pos == 0 { from_start(source, dest) } else { Err(e) };
            }
        }

        // Extent seeks move the source cursor. Transfer at explicit offsets instead.
        let mut at = start;
        while at < end {
            if let Some(buf) = &mut buffer {
                let n = (end - at).min(buf.len() as u64) as usize;
                source.read_exact_at(&mut buf[..n], at)?;
                dest.write_all_at(&buf[..n], at)?;
                at += n as u64;
            } else {
                match send(source, dest, Some(at), end - at) {
                    Ok(0) => return Err(short_source()),
                    Ok(n) => at += n,
                    // A refusal before the first byte (including a sandbox denial):
                    // use one buffer for this and all subsequent ranges.
                    Err(_) if pos == 0 && at == start => buffer = Some(vec![0; 1 << 18]),
                    Err(e) => return Err(e),
                }
            }
        }
        pos = end;
    }
    Ok(())
}

fn short_source() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the source shrank while it was copied")
}

fn from_start(source: &File, dest: &File) -> io::Result<()> {
    seek(source, 0, libc::SEEK_SET)?;
    sequential(source, dest)
}

fn sequential(source: &File, dest: &File) -> io::Result<()> {
    let mut moved = false;
    loop {
        match send(source, dest, None, u64::MAX) {
            Ok(0) => return Ok(()),
            Ok(_) => moved = true,
            Err(_) if !moved => return read_write(source, dest),
            Err(e) => return Err(e),
        }
    }
}

fn offset(n: u64) -> io::Result<libc::off_t> {
    n.try_into().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "file offset out of range"))
}

fn retry(mut op: impl FnMut() -> io::Result<u64>) -> io::Result<u64> {
    loop {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

fn seek(file: &File, at: u64, whence: libc::c_int) -> io::Result<u64> {
    let off = offset(at)?;
    retry(|| {
        #[cfg(test)]
        tests::before_seek(whence)?;
        // SAFETY: the borrowed descriptor stays open for the call.
        let n = unsafe { libc::lseek(file.as_raw_fd(), off, whence) };
        u64::try_from(n).map_err(|_| io::Error::last_os_error())
    })
}

/// With no explicit offset sendfile advances the source cursor. In both cases it
/// writes at the current destination position and advances it.
fn send(source: &File, dest: &File, at: Option<u64>, len: u64) -> io::Result<u64> {
    if denied(Step::KernelCopy) {
        return Err(io::Error::from_raw_os_error(libc::ENOSYS));
    }
    let count = len.min(0x7fff_f000) as usize;
    let mut off = at.map(offset).transpose()?;
    retry(|| {
        let ptr = off.as_mut().map_or(std::ptr::null_mut(), std::ptr::from_mut);
        // SAFETY: two open descriptors and a null pointer or a live, writable offset.
        let n = unsafe { libc::sendfile(dest.as_raw_fd(), source.as_raw_fd(), ptr, count) };
        #[cfg(test)]
        if n > 0 {
            SENT.set(SENT.get() + n as u64);
        }
        u64::try_from(n).map_err(|_| io::Error::last_os_error())
    })
}

#[cfg(test)]
thread_local! {
    pub(super) static SENT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;

    thread_local! {
        static FAILURES: std::cell::RefCell<Vec<(i32, i32)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    pub(super) fn before_seek(whence: i32) -> io::Result<()> {
        FAILURES.with_borrow_mut(|errors| {
            if errors.first().is_some_and(|&(kind, _)| kind == whence) {
                return Err(io::Error::from_raw_os_error(errors.remove(0).1));
            }
            Ok(())
        })
    }

    #[test]
    fn interrupted_seeks_retry_and_an_unsupported_hole_seek_rewinds_before_copying() {
        for steps in [vec![], vec![Step::KernelCopy]] {
            let _denied = crate::cow::deny(&steps);
            let source = tempfile::tempfile().unwrap();
            source.write_all_at(b"end", 1 << 20).unwrap();
            let dest = tempfile::tempfile().unwrap();
            FAILURES.set(vec![
                (libc::SEEK_DATA, libc::EINTR),
                (libc::SEEK_HOLE, libc::EINTR),
                (libc::SEEK_HOLE, libc::EINVAL),
                (libc::SEEK_SET, libc::EINTR),
            ]);
            transfer(&source, &dest, source.metadata().unwrap().len()).unwrap();
            assert!(FAILURES.take().is_empty());
            assert_eq!(dest.metadata().unwrap().len(), (1 << 20) + 3);
            let mut last = [0; 3];
            dest.read_exact_at(&mut last, 1 << 20).unwrap();
            assert_eq!(&last, b"end");
        }
    }

    #[test]
    fn a_seek_failure_after_the_first_range_does_not_restart_or_pad_the_copy() {
        let source = tempfile::tempfile().unwrap();
        source.write_all_at(b"start", 0).unwrap();
        let len = 1 << 20;
        source.set_len(len).unwrap();
        let dest = tempfile::tempfile().unwrap();
        // Interrupt the first hole seek, then fail the data seek after that range.
        FAILURES.set(vec![(libc::SEEK_HOLE, libc::EINTR), (libc::SEEK_DATA, libc::EIO)]);
        assert_eq!(transfer(&source, &dest, len).unwrap_err().raw_os_error(), Some(libc::EIO));
        assert!((5..len).contains(&dest.metadata().unwrap().len()));
    }

    #[test]
    fn a_shorter_source_is_not_mistaken_for_a_trailing_hole() {
        let source = tempfile::tempfile().unwrap();
        source.write_all_at(b"start", 0).unwrap();
        let dest = tempfile::tempfile().unwrap();
        let err = transfer(&source, &dest, 1 << 20).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(dest.metadata().unwrap().len(), 5);
    }

    #[test]
    fn a_reported_zero_length_still_copies_to_eof() {
        let source = tempfile::tempfile().unwrap();
        source.write_all_at(b"generated", 0).unwrap();
        let dest = tempfile::tempfile().unwrap();
        transfer(&source, &dest, 0).unwrap();
        let mut data = [0; 9];
        dest.read_exact_at(&mut data, 0).unwrap();
        assert_eq!(&data, b"generated");
    }

    #[test]
    fn either_end_can_be_non_seekable() {
        // Pipes stand in for regular files opened non-seekable. Stay below PIPE_BUF.
        let data = b"short synthetic stream";
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(data).unwrap();
        drop(writer);
        let dest = tempfile::tempfile().unwrap();
        transfer(&File::from(OwnedFd::from(reader)), &dest, data.len() as u64).unwrap();
        let mut copy = vec![0; data.len()];
        dest.read_exact_at(&mut copy, 0).unwrap();
        assert_eq!(copy, data);

        let source = tempfile::tempfile().unwrap();
        source.write_all_at(data, 0).unwrap();
        let (mut reader, writer) = io::pipe().unwrap();
        transfer(&source, &File::from(OwnedFd::from(writer)), data.len() as u64).unwrap();
        let mut copy = Vec::new();
        reader.read_to_end(&mut copy).unwrap();
        assert_eq!(copy, data);
    }
}
