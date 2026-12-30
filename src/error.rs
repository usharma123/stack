//! A failure an agent can act on.

use serde::Serialize;
use serde_json::Value;
use std::fmt;

/// A stable `code`, what happened, and what to do about it.
#[derive(Debug, Serialize)]
pub struct StackError {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Whether repeating the same call unchanged can succeed.
    pub retryable: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<Value>,
}

impl StackError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), hint: None, retryable: false, details: Vec::new() }
    }

    pub fn hint(self, hint: impl Into<String>) -> Self {
        Self { hint: Some(hint.into()), ..self }
    }

    pub fn details(self, details: Vec<Value>) -> Self {
        Self { details, ..self }
    }
}

impl fmt::Display for StackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        self.hint.iter().try_for_each(|hint| write!(f, "\nhint: {hint}"))
    }
}

impl std::error::Error for StackError {}

pub type Result<T> = std::result::Result<T, StackError>;

pub fn io_error(context: impl fmt::Display, err: std::io::Error) -> StackError {
    StackError::new("io", format!("{context}: {err}"))
}
