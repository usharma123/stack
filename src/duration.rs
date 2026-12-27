//! Durations as users write them on the command line, in MCP arguments and in stack.toml.

use crate::error::{shown_archive_text, Result, StackError};

/// `90`, `90s`, `30m`, `2h`, `1d`.
pub fn parse_duration(s: &str) -> Result<u64> {
    const HINT: &str = "give whole seconds, minutes, hours or days: 90, 90s, 30m, 2h or 1d";
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num
        .parse()
        .map_err(|_| StackError::new("usage", format!("invalid duration '{}'", shown_archive_text(s))).hint(HINT))?;
    let mult = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => {
            return Err(StackError::new(
                "usage",
                format!("invalid duration unit in '{}'; use s, m, h or d", shown_archive_text(s)),
            )
            .hint(HINT))
        }
    };
    n.checked_mul(mult)
        .ok_or_else(|| StackError::new("usage", "duration is too large").hint(HINT))
}
