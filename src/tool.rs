//! Tool requests: a version, a verified artifact, and the keys Stack refuses.
//!
//! `tools.<name>` is a version request (`"1.93"`) or a table with `version` (and, on Stack's
//! own runtime, a verified artifact's keys: [`take_artifact`]). Both forms canonicalise to one
//! [`ToolSpec`], so `"1.93"` and `{ version = "1.93" }` are the same value for composition and
//! locking.

use crate::error::{Result, StackError};
use serde::{Serialize, Serializer};

/// A tool request in canonical form.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    /// The version request (`3.13`, `latest`, `system`), or an exact release once pinned.
    pub version: String,
    /// The keys besides `version`, such as the options of Stack 0.1.x. None is supported:
    /// [`check_options`] refuses the first.
    pub options: toml::Table,
}

/// The version, as a plain string: a request with options is refused before any report.
impl Serialize for ToolSpec {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.version)
    }
}

impl ToolSpec {
    pub fn new(version: impl Into<String>) -> Self {
        Self { version: version.into(), options: toml::Table::new() }
    }

    /// The same options at another version (an exact release in place of a request).
    pub fn at(&self, version: impl Into<String>) -> Self {
        Self { version: version.into(), options: self.options.clone() }
    }

    /// `tools.<name>` as written in `origin` (`project`, `bundle:<name>`, `[override.tools]`).
    pub fn parse(name: &str, value: &toml::Value, origin: &str) -> Result<Self> {
        let invalid = |why: String| {
            StackError::new("invalid_tool", format!("tools.{name} in {origin}: {why}"))
                .hint(format!("tools.{name} accepts a catalog version, a verified artifact, `system` or `path:<dir>`"))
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
        let mut options = table.clone();
        options.remove("version");
        Ok(Self { version, options })
    }
}

/// Template syntax is refused in versions.
const TEMPLATE: &str = "must not contain template syntax (`{{`, `{%` or `{#`)";

/// Requests that name something other than a release (`system`, `path:`, `ref:`), so no
/// version can be locked.
pub fn unversioned(request: &str) -> bool {
    let r = request.trim();
    r == "system" || ["path:", "ref:"].iter().any(|p| r.starts_with(p))
}

/// Text with template syntax (`{{`, `{%` or `{#`).
pub fn templated(value: &str) -> bool {
    ["{{", "{%", "{#"].iter().any(|t| value.contains(t))
}

/// The keys of a generic verified artifact, `tools.<name> = { version, github | url, asset,
/// strip, bin }`, taken out of the request by [`take_artifact`] before [`ToolSpec::parse`].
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
    if let Some(toml::Value::String(version)) = table.get("version") {
        crate::runtime::catalog::generic::version(name, version).map_err(|e| invalid(e.to_string()))?;
    }
    Ok(Some(spec))
}

/// `text` from the layer `origin`, escaped and bounded when that is a bundle.
pub(crate) fn shown(text: &str, origin: &str) -> String {
    if origin.starts_with("bundle:") {
        crate::error::shown_archive_text(text)
    } else {
        text.to_owned()
    }
}

/// A composed request with a key besides `version` is `invalid_tool` naming the key, unless
/// [`check_native`] refuses its name for the backend.
pub(crate) fn check_options(name: &str, spec: &ToolSpec, origin: &str) -> Result<()> {
    let Some(key) = spec.options.keys().next().filter(|_| !name.contains(':')) else { return Ok(()) };
    let key = shown(key, origin);
    Err(StackError::new("invalid_tool", format!("tools.{name} ({origin}) sets option `{key}`, which Stack's own runtime does not support"))
        .hint(format!("remove `{key}` from tools.{name}"))
        .with_detail(serde_json::json!({ "tool": name, "origin": origin, "option": key })))
}

/// Version selectors 0.1.x understood and Stack's own runtime does not.
const RETIRED_SELECTORS: [&str; 2] = ["ref:", "prefix:"];

/// Whether the native runtime can honour the composed request `tools.<name>` (defined by
/// `origin`), `artifact` saying whether it declares a verified artifact:
/// - a backend-qualified name (`npm:`, `aqua:`, `core:`, ...) is `tool_unsupported`;
/// - a retired selector (`ref:`, `prefix:`, `sub-<n>:`) is `invalid_tool`;
/// - `system` and `path:<dir>` are accepted for any name;
/// - otherwise the tool is a catalog recipe or a verified artifact, else `tool_unsupported`.
pub(crate) fn check_native(name: &str, spec: &ToolSpec, origin: &str, artifact: bool) -> Result<()> {
    let requested = shown(&spec.version, origin);
    let detail = || serde_json::json!({ "tool": name, "origin": origin, "requested": requested });
    let catalog_hint = || {
        format!(
            "{}use a tool in Stack's catalog ({}), declare a verified artifact (tools.{name} = {{ version = \"...\", github = \"owner/repo\", asset = \"...\", bin = [\"...\"] }}), or use `system` or `path:<dir>`",
            crate::error::did_you_mean(name, &crate::runtime::catalog::NAMES),
            crate::runtime::catalog::NAMES.join(", ")
        )
    };
    if let Some((backend, _)) = name.split_once(':') {
        return Err(StackError::new("tool_unsupported", format!("tools.{name} ({origin}) names the `{backend}:` backend, which Stack's own runtime does not install"))
            .hint(catalog_hint())
            .with_detail(detail()));
    }
    let version = spec.version.as_str();
    let retired = RETIRED_SELECTORS.iter().find(|p| version.starts_with(**p)).map(|p| p.to_string()).or_else(|| {
        let (head, _) = version.split_once(':')?;
        head.strip_prefix("sub-").filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).map(|_| shown(&format!("{head}:"), origin))
    });
    if let Some(selector) = retired {
        return Err(StackError::new("invalid_tool", format!("tools.{name} ({origin}) = \"{requested}\" uses the `{selector}` selector, which Stack's own runtime does not support"))
            .hint("pin a release (`1.2`, `1.2.3` or `latest`) and run `stack compile`")
            .with_detail(detail()));
    }
    if artifact || version == "system" {
        return Ok(());
    }
    let invalid = |why: String| {
        StackError::new("resolve_failed", format!("tools.{name} ({origin}) = \"{requested}\": {why}"))
            .hint(format!("correct tools.{name} and run `stack compile` again"))
            .with_detail(detail())
    };
    if let Some(path) = version.strip_prefix("path:") {
        return if path.is_empty() { Err(invalid("path: names no directory".into())) } else { Ok(()) };
    }
    let Some(recipe) = crate::runtime::catalog::find(name) else {
        return Err(StackError::new("tool_unsupported", format!("tools.{name} ({origin}) is not in Stack's catalog and declares no verified artifact"))
            .hint(catalog_hint()).with_detail(detail()));
    };
    recipe.check_request(version).map_err(invalid)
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

    fn parse(name: &str, text: &str) -> Result<ToolSpec> {
        let doc: toml::Table = toml::from_str(&format!("v = {text}")).unwrap();
        ToolSpec::parse(name, &doc["v"], "project")
    }

    /// Why `tools.<name>` = `text` is refused, as a compile finds out: by its form, then by what
    /// it asks for.
    fn refusal(name: &str, text: &str, origin: &str) -> StackError {
        ToolSpec::parse(name, &value(text), origin).and_then(|spec| check_options(name, &spec, origin).and_then(|()| check_native(name, &spec, origin, false))).unwrap_err()
    }

    #[test]
    fn string_and_optionless_table_are_the_same_value() {
        let a = parse("jq", "\"1.7\"").unwrap();
        let b = parse("jq", "{ version = \"1.7\" }").unwrap();
        assert_eq!(a, b);
        assert_eq!(serde_json::to_value(&a).unwrap(), serde_json::to_value(&b).unwrap());
        assert_eq!(serde_json::to_value(&a).unwrap(), serde_json::json!("1.7"));
    }

    #[test]
    fn options_of_0_1_still_parse_so_that_they_are_refused_by_name() {
        for (name, option) in [
            ("rust", "mr_boxington = true"),
            ("fnox", "pubkey = \"RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3\""),
            ("fnox", "identity = \"https://ci/x\""),
            ("fnox", "identity_prefix = \"b\""),
            ("fnox", "issuer = \"c\""),
        ] {
            let text = format!("{{ version = \"1.39.0\", {option} }}");
            assert_ne!(parse(name, &text).unwrap(), ToolSpec::new("1.39.0"), "{name} {option}: differs from the plain request");
            let key = option.split(' ').next().unwrap();
            let e = refusal(name, &text, "project");
            assert_eq!(e.code, "invalid_tool", "{name} {option}");
            assert!(e.message.starts_with(&format!("tools.{name} (project) sets option `{key}`")), "{}", e.message);
            assert_eq!(e.hint, Some(format!("remove `{key}` from tools.{name}")));
        }
    }

    #[test]
    fn an_unsupported_option_from_a_bundle_is_shown_escaped_and_bounded() {
        let cap = crate::error::MAX_SHOWN_ARCHIVE_TEXT;
        let hostile = format!("{{ version = \"1\", \"\\tx\\u001b[31m{}\" = true }}", "k".repeat(300));
        let err = refusal("jq", &hostile, "bundle:b");
        assert!(!err.message.contains(|c: char| c.is_control()), "{:?}", err.message);
        assert!(!serde_json::to_string(&err).unwrap().contains("\\u001b"), "no raw escape reaches the JSON");
        let unsupported = "`, which Stack's own runtime does not support";
        let shown = err.message.strip_prefix("tools.jq (bundle:b) sets option `").and_then(|m| m.strip_suffix(unsupported)).unwrap();
        assert!(shown.starts_with("\\tx\\u{1b}[31mkkk") && shown.ends_with("..."), "{shown}");
        assert!(shown.chars().count() <= cap, "{}", shown.chars().count());
        for origin in ["bundle:b", "project"] {
            let err = refusal("jq", "{ version = \"1\", pin = \"x\" }", origin);
            assert_eq!(err.message, format!("tools.jq ({origin}) sets option `pin{unsupported}"));
        }
    }

    #[test]
    fn everything_else_is_invalid_tool_with_a_hint() {
        for (name, text, why) in [
            ("rust", "{ mr_boxington = true }", "must set `version`"),
            ("rust", "{ version = 1 }", "`version` must be a string"),
            ("rust", "{ version = \"\" }", "`version` is empty"),
            ("jq", "3", "found integer"),
            ("jq", "\"{{ exec(command='touch x') }}\"", "template syntax"),
            ("jq", "{ version = \"{% if true %}1{% endif %}\" }", "template syntax"),
            ("jq", "[\"1\"]", "found array"),
        ] {
            let e = refusal(name, text, "project");
            assert_eq!(e.code, "invalid_tool", "{name} {text}");
            assert!(e.message.contains(why), "{name} {text}: {}", e.message);
            assert!(e.message.starts_with(&format!("tools.{name} in project: ")), "{}", e.message);
            assert!(e.hint.as_deref().unwrap().starts_with(&format!("tools.{name} accepts")), "{e:?}");
        }
        for (name, text, key) in [
            ("jq", "{ version = \"1\", mr_boxington = true }", "mr_boxington"),
            ("rust", "{ version = \"1\", pin = \"x\" }", "pin"),
            ("rust", "{ version = \"1\", mr_boxington = \"yes\" }", "mr_boxington"),
            ("rust", "{ version = \"1\", mr_boxington = { a = 1 } }", "mr_boxington"),
            ("fnox", "{ version = \"1\", identity = \"{{ exec(command='touch x') }}\" }", "identity"),
        ] {
            let e = refusal(name, text, "project");
            assert_eq!(e.code, "invalid_tool", "{name} {text}");
            assert!(e.message.starts_with(&format!("tools.{name} (project) sets option `{key}`")), "{}", e.message);
            assert_eq!(e.hint, Some(format!("remove `{key}` from tools.{name}")));
            assert_eq!(e.details, [serde_json::json!({ "tool": name, "origin": "project", "option": key })]);
        }
        for name in ["rust", "fnox", "custom"] {
            let hint = parse(name, "1").unwrap_err().hint.unwrap();
            for supported in ["version", "verified artifact", "system", "path:<dir>"] {
                assert!(hint.contains(supported), "{hint}");
            }
            for retired in ["mr_boxington", "pubkey", "identity", "issuer"] {
                assert!(!hint.contains(retired), "{hint}");
            }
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
        assert_eq!(take_artifact("jq", &mut value("\"1.8\""), "project").unwrap(), None);
        assert_eq!(take_artifact("jq", &mut value("{ version = \"1.8\" }"), "project").unwrap(), None);
        let e = refusal("mailpit", "{ version = \"1\", github = \"a/b\" }", "project");
        assert!(e.message.contains("sets option `github`"), "{}", e.message);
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
        for (name, option) in [("core:rust", "mr_boxington = true"), ("packslip:x.dev/a/b", "pubkey = \"x\""), ("github:jdx/fnox", "identity = [\"a\"]")] {
            let e = refusal(name, &format!("{{ version = \"1\", {option} }}"), "project");
            assert_eq!(e.code, "tool_unsupported", "{name}: the backend is refused before its options");
        }
        let e = ok("ruby", "3.4", false).unwrap_err();
        assert_eq!(e.code, "tool_unsupported");
        assert!(e.hint.unwrap().contains("verified artifact"));
        for version in ["ref:main", "prefix:3.13", "sub-1:latest"] {
            assert_eq!(ok("python", version, false).unwrap_err().code, "invalid_tool", "{version}");
        }
        let e = refusal("unlisted", "\"1\\n\\u001b[31mMARK\"", "bundle:b");
        assert_eq!(e.details[0]["requested"], "1\\n\\u{1b}[31mMARK");
    }
}
