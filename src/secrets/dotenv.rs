//! The dotenv dialect `stack secrets import` reads, and the rules every stored value follows.
//!
//! Deliberately small: `KEY=value` lines, an optional `export ` prefix, `#` comments, and
//! single- or double-quoted values that may span lines. There is no `$` expansion and no
//! command substitution. A file is accepted whole or refused whole, and a refusal names a
//! 1-based line number and a fixed reason: never the line, the key token (unless it is a valid
//! name), or any part of a value.

use crate::error::StackError;
use serde_json::json;

/// Largest input `import` reads, and largest store file stack reads back.
pub const MAX_INPUT: usize = 1024 * 1024;
/// Most keys one project's store may hold.
pub const MAX_KEYS: usize = 1000;
/// Largest value, in bytes.
pub const MAX_VALUE: usize = 64 * 1024;

/// Why a name cannot be stored, if it cannot: not a variable name, or one stack, mise or libpq
/// own. Names that only some stacks protect (service endpoints, `[env]`) are refused when a
/// grant names them, not here.
pub fn name_problem(key: &str) -> Option<&'static str> {
    if !super::valid_name(key) {
        return Some("not an environment variable name ([A-Z_][A-Z0-9_]*)");
    }
    if key == "PATH" || ["STACK_", "MISE_", "__MISE", "PG"].iter().any(|p| key.starts_with(p)) {
        return Some("reserved: PATH, STACK_*, MISE_*, __MISE* and PG* are set by stack, mise or libpq");
    }
    None
}

/// Why a value cannot be stored, if it cannot.
pub fn value_problem(value: &str) -> Option<&'static str> {
    if value.is_empty() {
        Some("the value is empty")
    } else if value.len() > MAX_VALUE {
        Some("the value is longer than 64 KiB")
    } else if value.contains('\0') {
        Some("the value contains a NUL byte")
    } else {
        None
    }
}

/// `secret_import_invalid` at `line` (1-based; 0 for the whole input) for `reason`, naming `key`
/// only when it is a valid name.
pub fn invalid(line: usize, reason: &str, key: Option<&str>) -> StackError {
    let key = key.filter(|k| super::valid_name(k));
    let mut detail = json!({ "reason": reason });
    let message = if line == 0 {
        format!("cannot import: {reason}; nothing was changed")
    } else {
        detail["line"] = line.into();
        format!("cannot import line {line}: {reason}; nothing was changed")
    };
    if let Some(key) = key {
        detail["key"] = key.into();
    }
    StackError::new("secret_import_invalid", message)
        .hint("fix the file (KEY=value lines, optional `export `, '...' or \"...\" quotes, # comments) and import it again")
        .with_detail(detail)
}

/// The 1-based line holding byte `at`.
fn line_of(bytes: &[u8], at: usize) -> usize {
    bytes[..at.min(bytes.len())].iter().filter(|&&b| b == b'\n').count() + 1
}

/// Parse a whole dotenv file into `(key, value)` pairs in file order. Every key is checked with
/// [`name_problem`] and every value with [`value_problem`]; a key listed twice is refused.
pub fn parse(bytes: &[u8]) -> Result<Vec<(String, String)>, StackError> {
    if bytes.len() > MAX_INPUT {
        return Err(invalid(0, "the input is larger than 1 MiB", None));
    }
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if let Some(at) = bytes.iter().position(|&b| b == 0) {
        return Err(invalid(line_of(bytes, at), "the input contains a NUL byte", None));
    }
    let text = std::str::from_utf8(bytes).map_err(|e| invalid(line_of(bytes, e.valid_up_to()), "the input is not valid UTF-8", None))?;
    // Lines without their terminator; a carriage return is accepted only before a line feed.
    // The last piece has no line feed after it, so a carriage return ending it is bare.
    let mut lines: Vec<&str> = Vec::new();
    let pieces: Vec<&str> = text.split('\n').collect();
    for (i, raw) in pieces.iter().enumerate() {
        let line = if i + 1 < pieces.len() { raw.strip_suffix('\r').unwrap_or(raw) } else { raw };
        if line.contains('\r') {
            return Err(invalid(i + 1, "a carriage return that does not end a line", None));
        }
        lines.push(line);
    }
    // A final newline leaves one empty piece, which is a blank line.
    let mut out: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let number = i + 1;
        let line = lines[i].trim_start_matches([' ', '\t']);
        i += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = match line.strip_prefix("export") {
            Some(rest) if rest.starts_with([' ', '\t']) => rest.trim_start_matches([' ', '\t']),
            _ => line,
        };
        let Some((key, rest)) = line.split_once('=') else {
            return Err(invalid(number, "expected KEY=value", None));
        };
        let key = key.trim_end_matches([' ', '\t']);
        if let Some(why) = name_problem(key) {
            return Err(invalid(number, why, Some(key)));
        }
        let raw = rest;
        let rest = rest.trim_start_matches([' ', '\t']);
        let value = match rest.chars().next() {
            Some(quote @ ('\'' | '"')) => {
                let (value, after, end) = quoted(&lines, number - 1, &rest[1..], quote)?;
                i = end + 1;
                if !after.trim_start_matches([' ', '\t']).is_empty() && !after.trim_start_matches([' ', '\t']).starts_with('#') {
                    return Err(invalid(end + 1, "only whitespace or a comment may follow a closing quote", Some(key)));
                }
                value
            }
            // Untrimmed, so a `#` after the `=` and whitespace starts a comment.
            _ => unquoted(raw),
        };
        if let Some(why) = value_problem(&value) {
            return Err(invalid(number, why, Some(key)));
        }
        if out.iter().any(|(k, _)| k == key) {
            return Err(invalid(number, "the key is listed twice", Some(key)));
        }
        out.push((key.to_string(), value));
    }
    Ok(out)
}

/// An unquoted value: up to a `#` that follows whitespace, trimmed. Taken literally, so a `#`
/// right after the `=` is part of the value.
fn unquoted(rest: &str) -> String {
    let mut end = rest.len();
    let mut prev_space = false;
    for (at, c) in rest.char_indices() {
        if c == '#' && prev_space {
            end = at;
            break;
        }
        prev_space = c == ' ' || c == '\t';
    }
    rest[..end].trim_matches([' ', '\t']).to_string()
}

/// A quoted value starting on line index `start` with `first` (the text after the opening
/// quote). Returns the value, what follows the closing quote, and the line index it closed on.
fn quoted<'a>(lines: &[&'a str], start: usize, first: &'a str, quote: char) -> Result<(String, &'a str, usize), StackError> {
    let mut value = String::new();
    let mut index = start;
    let mut text = first;
    loop {
        let mut chars = text.char_indices();
        while let Some((at, c)) = chars.next() {
            if c == quote {
                return Ok((value, &text[at + 1..], index));
            }
            if c == '\\' && quote == '"' {
                match chars.next().map(|(_, c)| c) {
                    Some('n') => value.push('\n'),
                    Some('r') => value.push('\r'),
                    Some('t') => value.push('\t'),
                    Some('\\') => value.push('\\'),
                    Some('"') => value.push('"'),
                    _ => return Err(invalid(index + 1, "an escape other than \\n \\r \\t \\\\ or \\\" in a double-quoted value", None)),
                }
                continue;
            }
            value.push(c);
        }
        index += 1;
        if index >= lines.len() {
            return Err(invalid(start + 1, "a quoted value is not closed", None));
        }
        value.push('\n');
        text = lines[index];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: &str = "fake-sentinel-never-leak-9999";

    #[test]
    fn every_rule_of_the_grammar_gives_exact_bytes() {
        let file = concat!(
            "\u{feff}# a comment\r\n",
            "\n",
            "   \t\n",
            "  # indented comment\n",
            "PLAIN=fake-stripe-key-0001\n",
            "export EXPORTED=fake-exported-0002\n",
            "export\tTABBED = spaced-out-0003  \n",
            "EXPORT_FOO=not-a-prefix-0004\n",
            "INLINE=fake-inline-0005 # trailing comment\n",
            "HASHED=fake#hash-0006\n",
            "LEADING_HASH=#fake-hash-0008\n",
            "DOLLAR=$HOME-${USER}-$(id)\n",
            "SINGLE='literal \\n $HOME # not a comment'\n",
            "SINGLE_MULTI='line one\r\n",
            "line two'   # after\n",
            "DOUBLE=\"tab\\there\\nnew\\rcr\\\\back\\\"quote $HOME\"\n",
            "DOUBLE_MULTI=\"first\n",
            "second\"\n",
            "CRLF=fake-crlf-0007\r\n",
            "EQUALS=a=b=c\n",
        );
        let got = parse(file.as_bytes()).unwrap();
        let want: Vec<(&str, &str)> = vec![
            ("PLAIN", "fake-stripe-key-0001"),
            ("EXPORTED", "fake-exported-0002"),
            ("TABBED", "spaced-out-0003"),
            ("EXPORT_FOO", "not-a-prefix-0004"),
            ("INLINE", "fake-inline-0005"),
            ("HASHED", "fake#hash-0006"),
            ("LEADING_HASH", "#fake-hash-0008"),
            ("DOLLAR", "$HOME-${USER}-$(id)"),
            ("SINGLE", "literal \\n $HOME # not a comment"),
            ("SINGLE_MULTI", "line one\nline two"),
            ("DOUBLE", "tab\there\nnew\rcr\\back\"quote $HOME"),
            ("DOUBLE_MULTI", "first\nsecond"),
            ("CRLF", "fake-crlf-0007"),
            ("EQUALS", "a=b=c"),
        ];
        let got: Vec<(&str, &str)> = got.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn every_violation_is_refused_with_a_line_and_no_input() {
        let s = SENTINEL;
        let big = format!("BIG={}\n", "x".repeat(MAX_VALUE + 1));
        let cases: Vec<(String, usize)> = vec![
            (format!("A=ok-value-1\nlower={s}\n"), 2),
            (format!("{s}\n"), 1),
            (format!("1BAD={s}\n"), 1),
            (format!("PATH={s}\n"), 1),
            (format!("STACK_X={s}\n"), 1),
            (format!("MISE_X={s}\n"), 1),
            (format!("__MISE_X={s}\n"), 1),
            (format!("PGPASSWORD={s}\n"), 1),
            ("EMPTY=\n".into(), 1),
            ("EMPTY=   # only a comment\n".into(), 1),
            ("EMPTY=''\n".into(), 1),
            (format!("A={s}\nA={s}-2\n"), 2),
            (format!("A='{s}\nmore\n"), 1),
            (format!("A=\"{s}\n"), 1),
            (format!("A='{s}' trailing\n"), 1),
            (format!("A=\"{s}\\q\"\n"), 1),
            (format!("A={s}\rB=x\n"), 1),
            (format!("A={s}\r"), 1),
            (format!("A=ok-value-1\nB={s}\r"), 2),
            (format!("export {s}\n"), 1),
            (big, 1),
        ];
        for (input, line) in cases {
            let e = parse(input.as_bytes()).unwrap_err();
            assert_eq!(e.code, "secret_import_invalid", "{input:.60}");
            assert_eq!(e.details[0]["line"], line, "{input:.60}");
            let text = serde_json::to_string(&e).unwrap() + &e.to_string();
            assert!(!text.contains(s) && !text.contains("lower") && !text.contains("1BAD") && !text.contains("xxxx"), "{text}");
        }
        let mut nul = b"A=ok-value-1\nB=x".to_vec();
        nul.push(0);
        assert_eq!(parse(&nul).unwrap_err().details[0]["line"], 2);
        assert_eq!(parse(b"A=ok\nB=\xff\xfe\n").unwrap_err().details[0]["line"], 2);
        let huge = vec![b'#'; MAX_INPUT + 1];
        assert_eq!(parse(&huge).unwrap_err().code, "secret_import_invalid");
    }
}
