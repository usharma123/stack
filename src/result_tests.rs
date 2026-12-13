//! Exercise the real result writer, including the runtime's flush on process exit.
//! None of the test protocol is present in the CLI.

use super::*;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

fn nonblocking(stream: &impl AsRawFd) {
    let fd = stream.as_raw_fd();
    // SAFETY: both calls operate on this test's own descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        assert_ne!(flags, -1);
        assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
    }
}

#[test]
fn the_result_writer_reports_what_the_descriptor_refuses_and_never_writes_after_it() {
    // A descriptor open for reading only: std's stdout would call this written.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result");
    std::fs::write(&path, "kept\n").unwrap();
    let read_only = std::fs::File::open(&path).unwrap();
    let e = write_fd(read_only.as_raw_fd(), b"{}\n").unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EBADF), "{e}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");

    // A pipe that takes everything, across as many writes as it needs.
    let (mut reader, writer) = std::io::pipe().unwrap();
    let line = vec![b'r'; 200_000];
    let read = std::thread::spawn(move || {
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();
        got
    });
    write_fd(writer.as_raw_fd(), &line).unwrap();
    drop(writer);
    assert_eq!(read.join().unwrap(), line);

    // A non-blocking pipe with room for part of the line: the part, then the error, and no
    // more once the reader makes room again.
    let (mut reader, mut writer) = std::io::pipe().unwrap();
    nonblocking(&reader);
    nonblocking(&writer);
    let mut filled = 0;
    while let Ok(n) = writer.write(&[b'x'; 4096]) {
        filled += n;
    }
    let mut freed = [0; 4096];
    reader.read_exact(&mut freed).unwrap();
    let length = filled + 4096;
    let e = write_fd(writer.as_raw_fd(), &vec![b'r'; length]).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock, "{e}");
    let mut rest = Vec::new();
    // Non-blocking, so the read ends at the end of what was written.
    let _ = reader.read_to_end(&mut rest);
    let written = rest.iter().filter(|b| **b == b'r').count();
    assert!(written > 0 && written < length, "{written} of {length}");
    assert_eq!(rest.len(), filled - 4096 + written);

    // A result that fails the same way is the last thing written: with the pipe emptied
    // and its writer still open, the next result is refused and nothing arrives.
    while writer.write(&[b'x'; 4096]).is_ok() {}
    assert!(!result_line_to(writer.as_raw_fd(), &json!({"first": true})));
    let _ = reader.read_to_end(&mut Vec::new());
    assert!(!result_line_to(writer.as_raw_fd(), &json!({"second": true})));
    let mut later = Vec::new();
    let _ = reader.read_to_end(&mut later);
    assert!(later.is_empty(), "{}", String::from_utf8_lossy(&later));
    drop(writer);

    // A closed reader.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let e = write_fd(writer.as_raw_fd(), b"{}\n").unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe, "{e}");
}

const WAIT: Duration = Duration::from_secs(20);

/// stdin is a private two-way socket. Hold the writer after the failed write until its
/// parent has emptied stdout. A successful delivery can never satisfy the handshake.
#[test]
#[ignore = "run by the pipe and file tests with a private control socket"]
fn result_writer_child() {
    let Ok(mode) = std::env::var("STACK_TEST_RESULT_WRITER") else { return };
    let mut control = UnixStream::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
    control.set_read_timeout(Some(WAIT)).unwrap();
    io::stdout().flush().unwrap(); // libtest's preamble
    control.write_all(b"ready").unwrap();
    let mut go = [0];
    control.read_exact(&mut go).unwrap();

    let value = if mode == "file" {
        let value = Call::new("errors").success(stack::error::registry_json());
        // Measure this very object, including this call's duration_ms. The kernel can
        // accept every byte except its newline. SIGXFSZ must become an ordinary EFBIG.
        let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: these settings are local to this isolated test process.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
            limit.rlim_cur = value.to_string().len() as libc::rlim_t;
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
            assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
        }
        value
    } else {
        // Larger than even a grown pipe. The empty pipe can always take a prefix.
        Call::new("exec").success(json!({"stdout": "x".repeat(2 * 1024 * 1024)}))
    };
    if result_line(&value) {
        std::process::exit(0);
    }
    control.write_all(b"failed").unwrap();
    control.read_exact(&mut go).unwrap();
    assert!(!result_line(&json!({"second":true})));
    // Run the normal shutdown flush, without a libtest footer on the tested stream.
    std::process::exit(contract::exit::ERROR.into());
}

/// Bound both rendezvous and the child's exit, including when an assertion fails.
fn failed_write(mode: &str, stdout: Stdio, mut inspect: impl FnMut(bool)) {
    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let (mut control, peer) = UnixStream::pair().unwrap();
    control.set_read_timeout(Some(WAIT)).unwrap();
    control.set_write_timeout(Some(WAIT)).unwrap();
    let mut child = Reap(Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "result_tests::result_writer_child", "--ignored", "--test-threads=1", "--nocapture"])
        .env("STACK_TEST_RESULT_WRITER", mode)
        .stdin(OwnedFd::from(peer)).stdout(stdout).stderr(Stdio::piped()).spawn().unwrap());
    for message in [&b"ready"[..], b"failed"] {
        let mut got = vec![0; message.len()];
        control.read_exact(&mut got).unwrap();
        assert_eq!(got, message);
        inspect(message == b"failed");
        control.write_all(b".").unwrap();
    }

    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "result writer did not exit");
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut said = String::new();
    child.0.stderr.take().unwrap().read_to_string(&mut said).unwrap();
    assert_eq!(status.code(), Some(70), "{said}");
    assert_eq!(said.matches("cannot write the JSON result to stdout").count(), 1, "{said}");
    assert!(!said.contains("panicked"), "{said}");
}

#[test]
fn nothing_follows_a_json_result_that_failed_once_stdout_recovers() {
    let (mut reader, writer) = io::pipe().unwrap();
    nonblocking(&reader);
    nonblocking(&writer);
    failed_write("pipe", writer.into(), |failed| {
        // First discard only libtest's preamble. Later take exactly the failed prefix.
        let mut bytes = Vec::new();
        assert_eq!(reader.read_to_end(&mut bytes).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        if failed {
            assert!(bytes.starts_with(b"{") && !bytes.contains(&b'\n'), "{} bytes", bytes.len());
        }
    });
    let mut after = Vec::new();
    reader.read_to_end(&mut after).unwrap();
    assert!(after.is_empty(), "{} bytes followed the failed write", after.len());
}

#[test]
fn a_json_result_whose_newline_alone_was_refused_is_not_a_terminated_line() {
    let mut file = tempfile::tempfile().unwrap();
    failed_write("file", file.try_clone().unwrap().into(), |failed| {
        if !failed {
            file.set_len(0).unwrap();
            file.rewind().unwrap();
        }
    });
    file.rewind().unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert!(!bytes.contains(&b'\n'));
    let object: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(object["command"], "errors");
    assert_eq!(object["data"], stack::error::registry_json());
}
