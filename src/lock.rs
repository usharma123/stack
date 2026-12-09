//! `stack.lock` versions 1 to 3, as Stack 0.1.x wrote them: read only, so that `stack compile`
//! can migrate them to version 4 (see [`crate::runtime::compile`]) and every locked operation
//! can refuse them by name. Version 4 is [`crate::runtime::lock`].

use crate::error::{io_error, Result, StackError};
use crate::tool::ToolOptions;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

pub const LOCK_FILE: &str = "stack.lock";
/// Version 3 also embedded an artifact table of 0.1.x's own, which Stack no longer reads.
/// Version 2 has exact tool and service versions and no artifacts; version 1 bundle pins only.
const V3: u32 = 3;
const V2: u32 = 2;
const LEGACY_VERSION: u32 = 1;

/// Exactly which bundle contents and tool versions a project was compiled from.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Lockfile {
    pub version: u32,
    #[serde(default, rename = "bundle")]
    pub bundles: Vec<LockedBundle>,
    #[serde(default, rename = "tool")]
    pub tools: Vec<LockedVersion>,
    /// Preset services whose version stack resolves.
    #[serde(default, rename = "service")]
    pub services: Vec<LockedVersion>,
    /// Version 3's artifact table, kept only to refuse it in an older version.
    #[serde(default, rename = "provider_lock")]
    artifact_table: Option<toml::Table>,
    /// The Stack release that last wrote the file (`stack 0.1.22`). Informational: it is not part
    /// of what the lock pins, so it never makes a lock outdated.
    #[serde(default)]
    pub written_by: Option<String>,
}

/// This Stack release, as `written_by` names it.
pub fn writer() -> String {
    format!("stack {}", env!("CARGO_PKG_VERSION"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LockedBundle {
    /// The `[[use]] bundle` string as written in stack.toml.
    pub source: String,
    pub name: String,
    /// Resolved commit for git sources. Tags and branches never re-resolve without `--update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Resolved manifest digest for OCI sources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    pub content_hash: String,
}

/// One version request and the exact version it resolved to.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LockedVersion {
    /// Tool name (`python`) or service name (`postgres`).
    pub name: String,
    /// For services: the tool the preset ran (`postgres`, `redis`).
    #[serde(default)]
    pub tool: Option<String>,
    /// The version as composed from bundles and the project, e.g. `3.13` or `latest`.
    pub requested: String,
    /// The exact version it resolved to.
    pub resolved: String,
    /// Options declared with the request. Part of the pin's identity: a pin with options is
    /// resolved afresh on migration.
    #[serde(default)]
    pub options: ToolOptions,
}

impl Lockfile {
    pub fn tool(&self, name: &str) -> Option<&LockedVersion> {
        self.tools.iter().find(|t| t.name == name)
    }

    pub fn service(&self, name: &str) -> Option<&LockedVersion> {
        self.services.iter().find(|t| t.name == name)
    }
}

/// The version 1 to 3 lock in `root`, if there is one.
pub fn read(root: &Path) -> Result<Option<Lockfile>> {
    let path = root.join(LOCK_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|e| io_error(path.display(), e))?;
    let lock: Lockfile = toml::from_str(&text).map_err(|e| {
        let at = crate::manifest::error_line_column(&text, &e).map(|(line, column)| format!(":{line}:{column}")).unwrap_or_default();
        StackError::new("lock_invalid", format!("{LOCK_FILE}{at}: {}", e.message()))
    })?;
    if ![V3, V2, LEGACY_VERSION].contains(&lock.version) {
        return Err(StackError::new(
            "lock_invalid",
            format!("unsupported {LOCK_FILE} version {}", lock.version),
        )
        .hint("this stack.lock was written by a newer stack; upgrade stack"));
    }
    if lock.version == LEGACY_VERSION && (!lock.tools.is_empty() || !lock.services.is_empty()) {
        return Err(StackError::new(
            "lock_invalid",
            format!("{LOCK_FILE} version 1 cannot contain tool or service versions"),
        ));
    }
    if lock.artifact_table.is_some() && lock.version != V3 {
        return Err(StackError::new(
            "lock_invalid",
            format!("{LOCK_FILE} version {} cannot contain [provider_lock]", lock.version),
        ));
    }
    Ok(Some(lock))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Lockfile> {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(LOCK_FILE), text).unwrap();
        read(dir.path()).map(Option::unwrap)
    }

    #[test]
    fn versions_1_to_3_parse_and_newer_versions_are_refused() {
        let v3 = parse("version = 3\n[[tool]]\nname = \"jq\"\nrequested = \"1.7\"\nresolved = \"1.7.1\"\n[[service]]\nname = \"db\"\ntool = \"postgres\"\nrequested = \"17\"\nresolved = \"17.6\"\n").unwrap();
        assert_eq!((v3.tool("jq").unwrap().resolved.as_str(), v3.service("db").unwrap().tool.as_deref()), ("1.7.1", Some("postgres")));
        let v2 = parse("version = 2\n[[tool]]\nname = \"jq\"\nrequested = \"1.7\"\nresolved = \"1.7.1\"\nresolved_on = \"macos-aarch64\"\n").unwrap();
        assert_eq!(v2.version, 2);
        assert_eq!(parse("version = 1\n").unwrap().version, 1);
        let e = parse("version = 1\n[[tool]]\nname = \"jq\"\nrequested = \"1.7\"\nresolved = \"1.7.1\"\n").unwrap_err();
        assert_eq!(e.code, "lock_invalid", "{e:?}");
        let e = parse("version = 4\n").unwrap_err();
        assert_eq!(e.code, "lock_invalid");
        assert!(e.hint.unwrap().contains("newer stack"));
    }

    #[test]
    fn only_version_3_may_carry_its_artifact_table() {
        let table = "[provider_lock]\nprovider = \"x\"\n";
        parse(&format!("version = 3\n{table}")).unwrap();
        let e = parse(&format!("version = 2\n{table}")).unwrap_err();
        assert_eq!(e.code, "lock_invalid", "{e:?}");
    }

    #[test]
    fn errors_name_the_line_and_column_unless_about_the_whole_file() {
        // A merge can leave a key twice; the parser's message does not say which.
        let e = parse("version = 3\n\n[[tool]]\nname = \"jq\"\nname = \"yq\"\n").unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("lock_invalid", "stack.lock:5:1: duplicate key"));
        let e = parse("version = 3\n[[tool]\n").unwrap_err();
        assert!(e.message.starts_with("stack.lock:2:"), "{e:?}");
        let e = parse("written_by = \"stack 0.1.27\"\n").unwrap_err();
        assert_eq!(e.message, "stack.lock: missing field `version`");
    }

    #[test]
    fn toml_1_1_syntax_is_read() {
        let text = "version = 3\n[[tool]]\nname = \"rust\"\nrequested = \"1\"\nresolved = \"1.93.1\"\noptions = {\n  strip = \"k\\e\\x41\",\n}\n";
        let lock = parse(text).unwrap();
        assert_eq!(lock.tools[0].options.get("strip"), Some(&crate::tool::OptionValue::String("k\u{1b}A".into())));
    }
}
