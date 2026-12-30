//! What every call answers with, on the command line with `--json` and over MCP.

use crate::error::{Result, StackError};
use serde_json::{json, Value};

/// Version of the envelope and result shapes. Raised on an incompatible change.
pub const SCHEMA: u32 = 2;

/// `{ok, command, schema, stack_version}` with `data`, or with `error`.
pub fn envelope(command: &str, result: Result<Value>) -> Value {
    let (field, value) = match &result {
        Ok(data) => ("data", data.clone()),
        Err(e) => ("error", json!(e)),
    };
    json!({ "ok": result.is_ok(), "command": command, "schema": SCHEMA, "stack_version": env!("CARGO_PKG_VERSION"), field: value })
}

/// The exit code for an error: 2 for a mistake in the call, 70 for any other.
pub fn exit_code(e: &StackError) -> u8 {
    if e.code == "usage" {
        2
    } else {
        70
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_says_what_it_is_and_an_error_says_what_to_do() {
        let ok = envelope("status", Ok(json!({ "runs": [] })));
        assert_eq!((&ok["ok"], &ok["command"], &ok["data"]["runs"]), (&json!(true), &json!("status"), &json!([])));
        let failed = envelope("run", Err(StackError::new("grant_spent", "no money left").hint("ask the owner")));
        assert_eq!(
            (&failed["ok"], &failed["error"]["code"], &failed["error"]["hint"]),
            (&json!(false), &json!("grant_spent"), &json!("ask the owner"))
        );
        assert_eq!((&failed["error"]["retryable"], failed.get("data")), (&json!(false), None));
        assert_eq!((exit_code(&StackError::new("usage", "")), exit_code(&StackError::new("io", ""))), (2, 70));
    }
}
