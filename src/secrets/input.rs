//! Reading one value for `stack secrets set` from stdin only, so it never reaches argv or shell
//! history: a hidden prompt on a terminal, otherwise the whole of stdin.
//!
//! The prompt reads the terminal in non-canonical mode with echo off, so no line limit of the
//! terminal driver (4,095 bytes on Linux, 1,024 on macOS) can truncate or stall a long paste:
//! stack handles erase, kill and end-of-file itself, accepts up to 64 KiB, and refuses a longer
//! line whole after reading it to its end. Echo is turned off before the prompt is printed, and
//! the terminal's settings are restored on every exit: success, error, end of input, and
//! `SIGINT`, `SIGTERM`, `SIGHUP` or `SIGQUIT` (restored in the handler, then the signal is raised
//! again with its default action).

use super::dotenv::{MAX_INPUT, MAX_VALUE};
use crate::error::{Result, StackError};
use std::io::Read;
use std::sync::OnceLock;

/// The terminal's settings before the prompt, for the signal handler. Written once, before any
/// handler is installed; read with a lock-free load, which is async-signal-safe.
static SAVED: OnceLock<libc::termios> = OnceLock::new();

const SIGNALS: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

extern "C" fn restore_and_reraise(signal: libc::c_int) {
    if let Some(saved) = SAVED.get() {
        // SAFETY: tcsetattr, signal and raise are async-signal-safe.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, saved) };
    }
    // SAFETY: as above; the default action then ends the process as the signal would have.
    unsafe {
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

/// Echo off and non-canonical input while alive, with handlers that restore the terminal on the
/// signals that end a prompt. Dropping it restores the settings and the previous handlers.
struct Prompting {
    saved: libc::termios,
    previous: Vec<(libc::c_int, libc::sigaction)>,
}

impl Prompting {
    fn start() -> std::io::Result<Self> {
        // SAFETY: `saved` is written by tcgetattr before it is used.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: fd 0 is a terminal and `saved` a valid buffer.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut saved) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // A process prompts at most once; a later prompt restores to the same saved settings.
        let _ = SAVED.set(saved);
        let mut previous = Vec::new();
        for signal in SIGNALS {
            // SAFETY: a zeroed sigaction with a handler and an empty mask is valid.
            let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
            action.sa_sigaction = restore_and_reraise as *const () as libc::sighandler_t;
            // SAFETY: `action.sa_mask` is a valid set.
            unsafe { libc::sigemptyset(&mut action.sa_mask) };
            // SAFETY: as above.
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: both pointers are valid.
            if unsafe { libc::sigaction(signal, &action, &mut old) } == 0 {
                previous.push((signal, old));
            }
        }
        let guard = Self { saved, previous };
        let mut quiet = saved;
        quiet.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::IEXTEN);
        quiet.c_lflag |= libc::ISIG;
        quiet.c_cc[libc::VMIN] = 1;
        quiet.c_cc[libc::VTIME] = 0;
        // SAFETY: as above. TCSAFLUSH drops anything typed before the prompt.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &quiet) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(guard)
    }
}

impl Drop for Prompting {
    fn drop(&mut self) {
        // SAFETY: restores what tcgetattr returned for the same descriptor, then the handlers
        // that were installed before.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved);
            for (signal, old) in &self.previous {
                libc::sigaction(*signal, old, std::ptr::null_mut());
            }
        }
    }
}

fn stdin_is_tty() -> bool {
    // SAFETY: isatty only inspects the descriptor.
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

fn unreadable(e: std::io::Error) -> StackError {
    StackError::new("io", format!("cannot read the value from stdin: {}", e.kind()))
}

fn too_long(key: &str) -> StackError {
    StackError::new("secret_import_invalid", format!("cannot store {key}: the value is longer than 64 KiB; nothing was changed"))
        .hint("values are at most 64 KiB; for long values pipe them on stdin rather than pasting them at the prompt")
        .with_detail(serde_json::json!({ "key": key, "reason": "the value is longer than 64 KiB" }))
}

/// One line typed at the prompt, edited as the terminal would: erase (and backspace) removes a
/// character, kill clears the line, end-of-file ends it, a line feed or carriage return ends it.
/// `None` when the line was longer than `limit`: it is read to its end and dropped, so nothing of
/// it is left for the shell.
fn read_line(input: &mut impl Read, erase: u8, kill: u8, eof: u8, limit: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut over = false;
    let mut chunk = [0u8; 4096];
    loop {
        let n = match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        for &byte in &chunk[..n] {
            match byte {
                b'\n' | b'\r' => return Ok((!over).then_some(line)),
                b if b == eof => return Ok((!over).then_some(line)),
                b if b == erase || b == 0x08 => {
                    // One character: its UTF-8 continuation bytes with it.
                    while line.last().is_some_and(|c| c & 0xC0 == 0x80) {
                        line.pop();
                    }
                    line.pop();
                }
                b if b == kill => line.clear(),
                b => {
                    if line.len() < limit {
                        line.push(b);
                    } else {
                        over = true;
                    }
                }
            }
        }
    }
    Ok((!over).then_some(line))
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
        let guard = Prompting::start().map_err(unreadable)?;
        eprint!("value for {key} (input hidden): ");
        let cc = guard.saved.c_cc;
        let line = read_line(&mut std::io::stdin().lock(), cc[libc::VERASE], cc[libc::VKILL], cc[libc::VEOF], MAX_VALUE);
        drop(guard);
        eprintln!();
        match line.map_err(unreadable)? {
            Some(line) => bytes = line,
            None => return Err(too_long(key)),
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
        return Err(too_long(key));
    }
    String::from_utf8(bytes).map_err(|_| {
        StackError::new("secret_import_invalid", format!("cannot store {key}: the value is not valid UTF-8; nothing was changed"))
            .with_detail(serde_json::json!({ "key": key, "reason": "the value is not valid UTF-8" }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(input: &[u8], limit: usize) -> Option<Vec<u8>> {
        read_line(&mut &input[..], 0x7f, 0x15, 0x04, limit).unwrap()
    }

    #[test]
    fn the_prompt_edits_like_a_terminal_and_never_truncates() {
        assert_eq!(line(b"fake-value\n", 100), Some(b"fake-value".to_vec()));
        assert_eq!(line(b"fakx\x7fe\r", 100), Some(b"fake".to_vec()));
        assert_eq!(line(b"wrong\x15right\n", 100), Some(b"right".to_vec()));
        assert_eq!(line("caf\u{e9}\x7f\n".as_bytes(), 100), Some(b"caf".to_vec()));
        assert_eq!(line(b"partial\x04", 100), Some(b"partial".to_vec()));
        assert_eq!(line(b"\x04", 100), Some(Vec::new()));
        assert_eq!(line(&[b'x'; 10], 10), Some(vec![b'x'; 10]));
        // Over the limit: refused whole, never cut short, read to its end.
        let mut long = vec![b'x'; 11];
        long.extend_from_slice(b"\nNEXT");
        let mut input = &long[..];
        assert_eq!(read_line(&mut input, 0x7f, 0x15, 0x04, 10).unwrap(), None);
    }
}
