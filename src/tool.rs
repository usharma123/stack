//! Tool requests: a version and the provider options stack allows for that tool.
//!
//! `tools.<name>` is a version request (`"1.93"`) or a table with `version` and options from a
//! typed allowlist (`{ version = "1.93", mr_boxington = true }`). Both forms canonicalise to one
//! [`ToolSpec`], so `"1.93"` and `{ version = "1.93" }` are the same value for composition,
//! locking and rendering. The allowlist keeps stack's configuration contract from absorbing
//! every installation and trust setting the provider has; extending it is a code change.

use crate::error::{Result, StackError};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeMap;

/// One option value. Options are scalars; tables and arrays are refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OptionValue {
    Bool(bool),
    String(String),
}

impl OptionValue {
    pub fn to_toml(&self) -> toml::Value {
        match self {
            Self::Bool(b) => toml::Value::Boolean(*b),
            Self::String(s) => toml::Value::String(s.clone()),
        }
    }
}

/// Options in a canonical (sorted) order, so equal requests compare and serialise equal.
pub type ToolOptions = BTreeMap<String, OptionValue>;

/// A tool request in canonical form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    /// The version request (`3.13`, `latest`, `system`), or an exact release once pinned.
    pub version: String,
    pub options: ToolOptions,
}

/// A plain string when there are no options, so stacks without options read and digest as
/// they always did; otherwise a table with `version` first.
impl Serialize for ToolSpec {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        if self.options.is_empty() {
            return s.serialize_str(&self.version);
        }
        let mut map = s.serialize_map(Some(self.options.len() + 1))?;
        map.serialize_entry("version", &self.version)?;
        for (key, value) in &self.options {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl ToolSpec {
    pub fn new(version: impl Into<String>) -> Self {
        Self { version: version.into(), options: ToolOptions::new() }
    }

    /// The same options at another version (an exact release in place of a request).
    pub fn at(&self, version: impl Into<String>) -> Self {
        Self { version: version.into(), options: self.options.clone() }
    }

    /// `tools.<name>` as written in `origin` (`project`, `bundle:<name>`, `[override.tools]`).
    pub fn parse(name: &str, value: &toml::Value, origin: &str) -> Result<Self> {
        let invalid = |why: String| {
            StackError::new("invalid_tool", format!("tools.{name} in {origin}: {why}"))
                .hint(accepted(name))
                .with_detail(serde_json::json!({ "tool": name, "origin": origin }))
        };
        let table = match value {
            toml::Value::String(version) if templated(version) => return Err(invalid(TEMPLATE.into())),
            toml::Value::String(version) => return Ok(Self::new(version.clone())),
            toml::Value::Table(table) => table,
            other => {
                return Err(invalid(format!(
                    "expected a version string or a table with `version`, found {}",
                    other.type_str()
                )))
            }
        };
        let version = match table.get("version") {
            Some(toml::Value::String(v)) if templated(v) => return Err(invalid(TEMPLATE.into())),
            Some(toml::Value::String(v)) if !v.trim().is_empty() => v.clone(),
            Some(toml::Value::String(_)) => return Err(invalid("`version` is empty".into())),
            Some(other) => return Err(invalid(format!("`version` must be a string, found {}", other.type_str()))),
            None => return Err(invalid("a table must set `version`".into())),
        };
        let mut options = ToolOptions::new();
        for (key, value) in table.iter().filter(|(k, _)| *k != "version") {
            let Some(allowed) = ALLOWED.iter().find(|a| a.key == key) else {
                // A fetched bundle's key is shown escaped and bounded, like other bundle text.
                let key = if origin.starts_with("bundle:") { crate::error::shown_archive_text(key) } else { key.clone() };
                return Err(invalid(format!("option `{key}` is not supported")));
            };
            if !(allowed.eligible)(name) {
                return Err(invalid(format!("option `{key}` {}", allowed.applies_to)));
            }
            let value = match (allowed.kind, value) {
                (Kind::Bool, toml::Value::Boolean(b)) => OptionValue::Bool(*b),
                (Kind::String, toml::Value::String(s)) => {
                    if templated(s) {
                        return Err(invalid(format!("option `{key}` {TEMPLATE}")));
                    }
                    if let Some(why) = (allowed.check)(s) {
                        return Err(invalid(format!("option `{key}` {why}")));
                    }
                    OptionValue::String(s.clone())
                }
                (kind, other) => {
                    return Err(invalid(format!("option `{key}` must be a {}, found {}", kind.name(), other.type_str())))
                }
            };
            options.insert(key.clone(), value);
        }
        Ok(Self { version, options })
    }

    /// The provider config value: the version alone, or an inline table with the options.
    pub fn to_toml(&self) -> toml::Value {
        if self.options.is_empty() {
            return toml::Value::String(self.version.clone());
        }
        let mut table = toml::Table::new();
        table.insert("version".into(), toml::Value::String(self.version.clone()));
        for (key, value) in &self.options {
            table.insert(key.clone(), value.to_toml());
        }
        toml::Value::Table(table)
    }

    /// Packslip trust options on a registry name: valid only if mise's registry installs the
    /// tool through packslip, which compile asks mise before resolving.
    pub fn needs_packslip_backend(&self, name: &str) -> bool {
        is_registry_name(name) && self.has_packslip_options()
    }

    pub fn has_packslip_options(&self) -> bool {
        self.options.keys().any(|k| PACKSLIP_OPTIONS.contains(&k.as_str()))
    }

    /// `mr_boxington = true`: mise publishes a Cargo wrapper that builds through Mr Boxington.
    pub fn mr_boxington(&self) -> bool {
        self.options.get(MR_BOXINGTON) == Some(&OptionValue::Bool(true))
    }
}

pub const MR_BOXINGTON: &str = "mr_boxington";

/// mise renders tool versions and option strings as templates whenever it loads a config,
/// `exec()` included, so a value with template syntax would run commands wherever stack asks
/// mise about the tool (resolution, discovery), not only where the project's config is used.
const TEMPLATE: &str = "must not contain template syntax (`{{`, `{%` or `{#`)";

/// Requests that name something other than a release (`system`, `path:`, `ref:`), so no
/// version can be locked.
pub fn unversioned(request: &str) -> bool {
    let r = request.trim();
    r == "system" || ["path:", "ref:"].iter().any(|p| r.starts_with(p))
}

/// Text mise would render as a template.
pub fn templated(value: &str) -> bool {
    ["{{", "{%", "{#"].iter().any(|t| value.contains(t))
}

#[derive(Debug, Clone, Copy)]
enum Kind {
    Bool,
    String,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Bool => "boolean",
            Kind::String => "string",
        }
    }
}

/// One allowlisted option.
struct Allowed {
    key: &'static str,
    kind: Kind,
    eligible: fn(&str) -> bool,
    /// Completes "option `<key>` ..." when the tool is not eligible.
    applies_to: &'static str,
    /// Why a string value is refused, if it is.
    check: fn(&str) -> Option<&'static str>,
}

/// The v1 allowlist. Extending it is a code change with a test, documented in commands.md.
const ALLOWED: &[Allowed] = &[
    Allowed { key: MR_BOXINGTON, kind: Kind::Bool, eligible: is_rust, applies_to: "applies only to `rust`", check: |_| None },
    Allowed { key: "pubkey", kind: Kind::String, eligible: may_be_packslip, applies_to: PACKSLIP_ONLY, check: minisign_key },
    Allowed { key: "identity", kind: Kind::String, eligible: may_be_packslip, applies_to: PACKSLIP_ONLY, check: nonempty },
    Allowed { key: "identity_prefix", kind: Kind::String, eligible: may_be_packslip, applies_to: PACKSLIP_ONLY, check: nonempty },
    Allowed { key: "issuer", kind: Kind::String, eligible: may_be_packslip, applies_to: PACKSLIP_ONLY, check: nonempty },
];

const PACKSLIP_ONLY: &str = "applies only to tools installed through mise's packslip backend (`packslip:<host>/<owner>/<repo>`, or a registry name whose backend is packslip)";

/// The Rust toolchain as mise names it.
pub fn is_rust(name: &str) -> bool {
    matches!(name, "rust" | "core:rust")
}

/// A tool named with mise's packslip backend (`packslip:<host>/<owner>/<repo>`).
pub fn is_packslip(name: &str) -> bool {
    name.strip_prefix("packslip:").is_some_and(|rest| !rest.is_empty())
}

/// A registry short name (`fnox`): mise's registry decides its backend.
pub fn is_registry_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(':')
}

/// Packslip trust options may apply: the name says packslip, or it is a registry name whose
/// backend only mise can tell (see [`ToolSpec::needs_packslip_backend`]).
fn may_be_packslip(name: &str) -> bool {
    is_packslip(name) || is_registry_name(name)
}

/// The packslip signer policy options in the allowlist.
pub const PACKSLIP_OPTIONS: &[&str] = &["pubkey", "identity", "identity_prefix", "issuer"];

/// Mr Boxington itself (`mbx`, `mr-boxington`, or a backend-qualified `.../mr-boxington`),
/// which mise requires among the active tools for `mr_boxington` to take effect.
pub fn is_mr_boxington(name: &str) -> bool {
    matches!(name.rsplit([':', '/']).next(), Some("mbx" | "mr-boxington"))
}

fn nonempty(value: &str) -> Option<&'static str> {
    value.trim().is_empty().then_some("must not be empty")
}

/// A minisign public key line: base64 of the `Ed` algorithm tag, an 8-byte key id and a 32-byte
/// key (42 bytes, 56 characters, so always starting `RW`). mise also accepts a path to a `.pub`
/// file, but a path resolved against an unspecified directory does not pin the key's contents.
fn minisign_key(value: &str) -> Option<&'static str> {
    let base64 = |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
    let ok = value.len() == 56 && value.starts_with("RW") && value.bytes().all(base64);
    (!ok).then_some("must be the literal minisign public key line (56 base64 characters starting `RW`), not a path or a whole .pub file")
}

/// What `tools.<name>` accepts, for hints.
pub fn accepted(name: &str) -> String {
    let options: Vec<String> = ALLOWED
        .iter()
        .filter(|a| (a.eligible)(name))
        .map(|a| format!("`{}` ({})", a.key, a.kind.name()))
        .collect();
    if options.is_empty() {
        format!("tools.{name} accepts a version string or {{ version = \"...\" }}; no options are supported for this tool")
    } else {
        let note = if is_registry_name(name) && may_be_packslip(name) {
            "; the packslip options only where mise's registry installs it through packslip"
        } else {
            ""
        };
        format!("tools.{name} accepts a version string or {{ version = \"...\" }} with {}{note}", options.join(", "))
    }
}

// ---- the native runtime ----

/// The keys of a generic verified artifact, `tools.<name> = { version, github | url, asset,
/// strip, bin }`. Only the native runtime reads them ([`take_artifact`]); on the default path
/// they stay unsupported options.
pub(crate) const ARTIFACT_KEYS: [&str; 5] = ["github", "url", "asset", "strip", "bin"];

/// Removes the generic artifact keys from `tools.<name>` as written in `origin` and returns
/// the declaration they make, if any, checked as the resolver checks it. What is left is an
/// ordinary request for [`ToolSpec::parse`].
pub(crate) fn take_artifact(name: &str, value: &mut toml::Value, origin: &str) -> Result<Option<crate::runtime::lock::ArtifactSpec>> {
    let invalid = |why: String| {
        StackError::new("invalid_tool", format!("tools.{name} in {origin}: {why}"))
            .hint(format!("a verified artifact is tools.{name} = {{ version = \"<exact>\", github = \"owner/repo\", asset = \"<file name>\", bin = [\"<dir>\"] }}, or uses `url` in place of `github` and `asset`"))
            .with_detail(serde_json::json!({ "tool": name, "origin": origin }))
    };
    let toml::Value::Table(table) = value else { return Ok(None) };
    if !ARTIFACT_KEYS.iter().any(|k| table.contains_key(*k)) {
        return Ok(None);
    }
    let text = |key: &str, table: &mut toml::Table| match table.remove(key) {
        None => Ok(None),
        Some(toml::Value::String(s)) => Ok(Some(s)),
        Some(other) => Err(invalid(format!("`{key}` must be a string, found {}", other.type_str()))),
    };
    let github = text("github", table)?;
    let url = text("url", table)?;
    let asset = text("asset", table)?;
    let strip = match table.remove("strip") {
        None => 0,
        Some(toml::Value::Integer(n)) => u32::try_from(n).map_err(|_| invalid(format!("`strip` = {n} is not a count of path components")))?,
        Some(other) => return Err(invalid(format!("`strip` must be an integer, found {}", other.type_str()))),
    };
    let bin = match table.remove("bin") {
        None => Vec::new(),
        Some(toml::Value::Array(items)) => items
            .into_iter()
            .map(|v| match v {
                toml::Value::String(s) => Ok(s),
                other => Err(invalid(format!("`bin` must list strings, found {}", other.type_str()))),
            })
            .collect::<Result<Vec<String>>>()?,
        Some(other) => return Err(invalid(format!("`bin` must be an array of strings, found {}", other.type_str()))),
    };
    let spec = crate::runtime::lock::ArtifactSpec { github, url, asset, strip, bin };
    crate::runtime::catalog::generic::validate(name, &spec).map_err(|e| invalid(e.to_string()))?;
    // An exact version, refused here rather than when resolving, so inspect and compile agree.
    if let Some(toml::Value::String(version)) = table.get("version") {
        crate::runtime::catalog::generic::version(name, version).map_err(|e| invalid(e.to_string()))?;
    }
    Ok(Some(spec))
}

/// Version selectors the default path understood and Stack's own runtime does not.
const RETIRED_SELECTORS: [&str; 2] = ["ref:", "prefix:"];

/// Whether the native runtime can honour the composed request `tools.<name>` (defined by
/// `origin`), `artifact` saying whether it declares a verified artifact:
/// - a backend-qualified name (`npm:`, `aqua:`, `core:`, ...) is `tool_unsupported`;
/// - a retired selector (`ref:`, `prefix:`, `sub-<n>:`) or any option the default path's
///   allowlist accepts is `invalid_tool`;
/// - `system` and `path:<dir>` are accepted for any name;
/// - otherwise the tool is a catalog recipe or a verified artifact, else `tool_unsupported`.
pub(crate) fn check_native(name: &str, spec: &ToolSpec, origin: &str, artifact: bool) -> Result<()> {
    let detail = serde_json::json!({ "tool": name, "origin": origin });
    let catalog_hint = || {
        format!(
            "use a tool in Stack's catalog ({}), declare a verified artifact (tools.{name} = {{ version = \"...\", github = \"owner/repo\", asset = \"...\", bin = [\"...\"] }}), or use `system` or `path:<dir>`",
            crate::runtime::catalog::NAMES.join(", ")
        )
    };
    if let Some((backend, _)) = name.split_once(':') {
        return Err(StackError::new("tool_unsupported", format!("tools.{name} ({origin}) names the `{backend}:` backend, which Stack's own runtime does not install"))
            .hint(catalog_hint())
            .with_detail(detail));
    }
    let version = spec.version.trim();
    let retired = RETIRED_SELECTORS.iter().find(|p| version.starts_with(**p)).map(|p| p.to_string()).or_else(|| {
        let (head, _) = version.split_once(':')?;
        head.strip_prefix("sub-").filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).map(|_| format!("{head}:"))
    });
    if let Some(selector) = retired {
        return Err(StackError::new("invalid_tool", format!("tools.{name} ({origin}) = {version:?} uses the `{selector}` selector, which Stack's own runtime does not support"))
            .hint("pin a release (`1.2`, `1.2.3` or `latest`) and run `stack compile`")
            .with_detail(detail));
    }
    if let Some(key) = spec.options.keys().next() {
        return Err(StackError::new("invalid_tool", format!("tools.{name} ({origin}) sets option `{key}`, which Stack's own runtime does not support"))
            .hint(format!("remove `{key}` from tools.{name}"))
            .with_detail(detail));
    }
    if version == "system" || version.starts_with("path:") || artifact || crate::runtime::catalog::find(name).is_some() {
        return Ok(());
    }
    Err(StackError::new("tool_unsupported", format!("tools.{name} ({origin}) is not in Stack's catalog and declares no verified artifact")).hint(catalog_hint()).with_detail(detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unversioned_requests_are_recognised() {
        for r in ["system", "path:/opt/x", "ref:main"] {
            assert!(unversioned(r), "{r}");
        }
        for r in ["3.13", "latest", "lts", "17", "prefix:3", "sub-1:latest"] {
            assert!(!unversioned(r), "{r}");
        }
    }

    const KEY: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";

    fn parse(name: &str, text: &str) -> Result<ToolSpec> {
        let doc: toml::Table = toml::from_str(&format!("v = {text}")).unwrap();
        ToolSpec::parse(name, &doc["v"], "project")
    }

    #[test]
    fn string_and_optionless_table_are_the_same_value() {
        let a = parse("jq", "\"1.7\"").unwrap();
        let b = parse("jq", "{ version = \"1.7\" }").unwrap();
        assert_eq!(a, b);
        assert_eq!(serde_json::to_value(&a).unwrap(), serde_json::to_value(&b).unwrap());
        assert_eq!(serde_json::to_value(&a).unwrap(), serde_json::json!("1.7"));
        assert_eq!(a.to_toml(), toml::Value::String("1.7".into()));
    }

    #[test]
    fn rust_accepts_mr_boxington_as_a_boolean() {
        let spec = parse("rust", "{ version = \"1.93\", mr_boxington = true }").unwrap();
        assert!(spec.mr_boxington());
        assert_eq!(serde_json::to_value(&spec).unwrap(), serde_json::json!({ "version": "1.93", "mr_boxington": true }));
        assert_eq!(spec.at("1.93.1").to_toml().to_string(), "{ version = \"1.93.1\", mr_boxington = true }");
        assert!(!parse("core:rust", "{ version = \"1.93\", mr_boxington = false }").unwrap().mr_boxington());
    }

    #[test]
    fn packslip_tools_accept_trust_options() {
        let spec = parse(
            "packslip:example.com/acme/tool",
            &format!("{{ version = \"1\", pubkey = \"{KEY}\", identity = \"a\", identity_prefix = \"b\", issuer = \"c\" }}"),
        )
        .unwrap();
        assert_eq!(spec.options.len(), 4);
        // Canonical order is sorted, whatever order the table used.
        let keys: Vec<&str> = spec.options.keys().map(String::as_str).collect();
        assert_eq!(keys, ["identity", "identity_prefix", "issuer", "pubkey"]);
        assert!(!spec.needs_packslip_backend("packslip:example.com/acme/tool"));
        // A registry name is accepted here; compile asks mise which backend it has.
        let fnox = parse("fnox", "{ version = \"1.39.0\", identity = \"https://ci/x\" }").unwrap();
        assert!(fnox.needs_packslip_backend("fnox"));
        assert!(!parse("fnox", "\"1.39.0\"").unwrap().needs_packslip_backend("fnox"));
    }

    #[test]
    fn an_unsupported_option_from_a_bundle_is_shown_escaped_and_bounded() {
        let cap = crate::error::MAX_SHOWN_ARCHIVE_TEXT;
        let in_origin = |text: &str, origin: &str| {
            let doc: toml::Table = toml::from_str(&format!("v = {text}")).unwrap();
            ToolSpec::parse("jq", &doc["v"], origin).unwrap_err()
        };
        let hostile = format!("{{ version = \"1\", \"\\tx\\u001b[31m{}\" = true }}", "k".repeat(300));
        let err = in_origin(&hostile, "bundle:b");
        assert!(!err.message.contains(|c: char| c.is_control()), "{:?}", err.message);
        assert!(!serde_json::to_string(&err).unwrap().contains("\\u001b"), "no raw escape reaches the JSON");
        let shown = err.message.strip_prefix("tools.jq in bundle:b: option `").and_then(|m| m.strip_suffix("` is not supported")).unwrap();
        assert!(shown.starts_with("\\tx\\u{1b}[31mkkk") && shown.ends_with("..."), "{shown}");
        assert!(shown.chars().count() <= cap, "{}", shown.chars().count());
        // An ordinary key reads as it always did, from a bundle or the project.
        for origin in ["bundle:b", "project"] {
            let err = in_origin("{ version = \"1\", pin = \"x\" }", origin);
            assert_eq!(err.message, format!("tools.jq in {origin}: option `pin` is not supported"));
        }
    }

    #[test]
    fn everything_else_is_invalid_tool_with_a_hint() {
        for (name, text, why) in [
            ("jq", "{ version = \"1\", mr_boxington = true }", "applies only to `rust`"),
            ("rust", "{ version = \"1\", pin = \"x\" }", "`pin` is not supported"),
            ("rust", "{ version = \"1\", mr_boxington = \"yes\" }", "must be a boolean, found string"),
            ("rust", "{ mr_boxington = true }", "must set `version`"),
            ("rust", "{ version = 1 }", "`version` must be a string"),
            ("rust", "{ version = \"\" }", "`version` is empty"),
            ("rust", "{ version = \"1\", mr_boxington = { a = 1 } }", "must be a boolean, found table"),
            ("packslip:x.dev/a/b", "{ version = \"1\", identity = [\"a\"] }", "must be a string, found array"),
            ("packslip:x.dev/a/b", "{ version = \"1\", pubkey = \"./keys/tool.pub\" }", "literal minisign public key"),
            ("packslip:x.dev/a/b", "{ version = \"1\", issuer = \" \" }", "must not be empty"),
            ("github:jdx/fnox", "{ version = \"1\", identity = \"a\" }", "packslip backend"),
            ("aqua:jqlang/jq", "{ version = \"1\", pubkey = \"x\" }", "packslip backend"),
            ("jq", "3", "found integer"),
            ("jq", "\"{{ exec(command='touch x') }}\"", "template syntax"),
            ("jq", "{ version = \"{% if true %}1{% endif %}\" }", "template syntax"),
            ("fnox", "{ version = \"1\", identity = \"{{ exec(command='touch x') }}\" }", "option `identity` must not contain template syntax"),
            ("packslip:x.dev/a/b", "{ version = \"1\", issuer = \"{# c #}\" }", "template syntax"),
            ("jq", "[\"1\"]", "found array"),
        ] {
            let e = parse(name, text).unwrap_err();
            assert_eq!(e.code, "invalid_tool", "{name} {text}");
            assert!(e.message.contains(why), "{name} {text}: {}", e.message);
            assert!(e.message.starts_with(&format!("tools.{name} in project: ")), "{}", e.message);
            assert!(e.hint.as_deref().unwrap().starts_with(&format!("tools.{name} accepts")), "{e:?}");
        }
        assert!(accepted("rust").contains("`mr_boxington` (boolean)"));
        assert!(accepted("github:jdx/fnox").contains("no options"));
        assert!(accepted("fnox").contains("`identity` (string)") && !accepted("fnox").contains("mr_boxington"));
        assert!(accepted("packslip:x.dev/a/b").contains("`pubkey` (string)"));
    }

    #[test]
    fn mr_boxington_is_recognised_by_any_name_mise_uses() {
        for name in ["mbx", "mr-boxington", "packslip:github.com/jdx/mr-boxington", "github:jdx/mr-boxington", "aqua:jdx/mbx"] {
            assert!(is_mr_boxington(name), "{name}");
        }
        for name in ["rust", "mbx-extra", "cargo:mbxd"] {
            assert!(!is_mr_boxington(name), "{name}");
        }
    }

    fn value(text: &str) -> toml::Value {
        let doc: toml::Table = toml::from_str(&format!("v = {text}")).unwrap();
        doc["v"].clone()
    }

    #[test]
    fn the_native_runtime_takes_a_verified_artifact_out_of_the_request() {
        let mut v = value("{ version = \"1.22.3\", github = \"axllent/mailpit\", asset = \"mailpit-{os}-{arch}.tar.gz\", strip = 1, bin = [\".\"] }");
        let spec = take_artifact("mailpit", &mut v, "project").unwrap().unwrap();
        assert_eq!(spec.github.as_deref(), Some("axllent/mailpit"));
        assert_eq!((spec.strip, spec.bin.as_slice()), (1, [".".to_string()].as_slice()));
        assert_eq!(ToolSpec::parse("mailpit", &v, "project").unwrap(), ToolSpec::new("1.22.3"));
        // Nothing to take from a plain request.
        assert_eq!(take_artifact("jq", &mut value("\"1.8\""), "project").unwrap(), None);
        assert_eq!(take_artifact("jq", &mut value("{ version = \"1.8\" }"), "project").unwrap(), None);
        // On the default path the same keys are unsupported options, as before.
        let e = ToolSpec::parse("mailpit", &value("{ version = \"1\", github = \"a/b\" }"), "project").unwrap_err();
        assert!(e.message.contains("option `github` is not supported"), "{}", e.message);
        for (text, why) in [
            ("{ version = \"1\", github = \"a/b\", asset = \"x\", strip = -1, bin = [\".\"] }", "`strip` = -1"),
            ("{ version = \"1\", github = \"a/b\", asset = \"x\", bin = \".\" }", "`bin` must be an array"),
            ("{ version = \"1\", github = 3 }", "`github` must be a string"),
            ("{ version = \"1\", github = \"a/b\", bin = [\".\"] }", "github needs an asset"),
            ("{ version = \"1\", github = \"a/b\", url = \"https://x\", asset = \"x\", bin = [\".\"] }", "tools.t"),
        ] {
            let e = take_artifact("t", &mut value(text), "bundle:b").unwrap_err();
            assert_eq!(e.code, "invalid_tool", "{text}");
            assert!(e.message.starts_with("tools.t in bundle:b: ") && e.message.contains(why), "{text}: {}", e.message);
        }
    }

    #[test]
    fn the_native_runtime_refuses_backends_selectors_options_and_unknown_tools() {
        let ok = |name: &str, version: &str, artifact: bool| check_native(name, &ToolSpec::new(version), "project", artifact);
        for (name, version, artifact) in [("jq", "1.8", false), ("nats-server", "2", false), ("ruby", "system", false), ("java", "path:../jdk", false), ("mailpit", "1.22.3", true)] {
            ok(name, version, artifact).unwrap_or_else(|e| panic!("{name} {version}: {e:?}"));
        }
        for name in ["npm:prettier", "aqua:jqlang/jq", "cargo:ripgrep", "pipx:black", "core:node", "ubi:x/y", "github:a/b"] {
            let e = ok(name, "1", false).unwrap_err();
            assert_eq!(e.code, "tool_unsupported", "{name}");
            assert!(!e.retryable());
        }
        let e = ok("ruby", "3.4", false).unwrap_err();
        assert_eq!(e.code, "tool_unsupported");
        assert!(e.hint.unwrap().contains("verified artifact"));
        for version in ["ref:main", "prefix:3.13", "sub-1:latest"] {
            assert_eq!(ok("python", version, false).unwrap_err().code, "invalid_tool", "{version}");
        }
        let fnox = parse("fnox", "{ version = \"1.39.0\", identity = \"https://ci/x\" }").unwrap();
        let e = check_native("fnox", &fnox, "project", false).unwrap_err();
        assert_eq!(e.code, "invalid_tool");
        assert!(e.message.contains("sets option `identity`"), "{}", e.message);
    }
}
