//! Reading one value for `stack secrets set` from stdin only, so it never reaches argv or shell
//! history: a hidden prompt on a terminal, otherwise the whole of stdin.

use super::dotenv::{MAX_INPUT, MAX_VALUE};
use crate::error::{Result, StackError};
use std::io::Read;

/// Restores the terminal's settings when dropped, however the prompt ends.
struct EchoOff {
    saved: libc::termios,
}

impl EchoOff {
    fn new() -> std::io::Result<Self> {
        // SAFETY: `saved` is written by tcgetattr before it is used.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: fd 0 is the terminal and `saved` a valid buffer.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut quiet = saved;
        quiet.c_lflag &= !(libc::ECHO | libc::ECHONL);
        quiet.c_lflag |= libc::ICANON;
        // SAFETY: as above.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &quiet) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { saved })
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        // SAFETY: restores what tcgetattr returned for the same descriptor.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.saved) };
    }
}

fn stdin_is_tty() -> bool {
    // SAFETY: isatty only inspects the descriptor.
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

fn unreadable(e: std::io::Error) -> StackError {
    StackError::new("io", format!("cannot read the value from stdin: {}", e.kind()))
}

/// The value for `key`: prompted for with echo off on a terminal (refused under `--json`), else
/// all of stdin less one trailing `\n` or `\r\n`. Not checked here beyond its size and encoding.
pub fn read_value(key: &str, as_json: bool) -> Result<String> {
    let mut bytes = Vec::new();
    if stdin_is_tty() {
        if as_json {
            return Err(StackError::new("usage", "stack secrets set does not prompt with --json")
                .hint("pipe the value on stdin, e.g. from your password manager's CLI"));
        }
        eprint!("value for {key} (input hidden): ");
        let guard = EchoOff::new().map_err(unreadable)?;
        let mut byte = [0u8; 1];
        loop {
            match std::io::stdin().lock().read(&mut byte) {
                Ok(0) => break,
                Ok(_) if byte[0] == b'\n' => break,
                Ok(_) => bytes.push(byte[0]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(unreadable(e)),
            }
            if bytes.len() > MAX_VALUE + 1 {
                break;
            }
        }
        drop(guard);
        eprintln!();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    } else {
        std::io::stdin().lock().take(MAX_INPUT as u64).read_to_end(&mut bytes).map_err(unreadable)?;
        if bytes.ends_with(b"\r\n") {
            bytes.truncate(bytes.len() - 2);
        } else if bytes.ends_with(b"\n") {
            bytes.pop();
        }
    }
    if bytes.len() > MAX_VALUE {
        return Err(StackError::new("secret_import_invalid", format!("cannot store {key}: the value is longer than 64 KiB; nothing was changed"))
            .with_detail(serde_json::json!({ "key": key, "reason": "the value is longer than 64 KiB" })));
    }
    String::from_utf8(bytes).map_err(|_| {
        StackError::new("secret_import_invalid", format!("cannot store {key}: the value is not valid UTF-8; nothing was changed"))
            .with_detail(serde_json::json!({ "key": key, "reason": "the value is not valid UTF-8" }))
    })
}
