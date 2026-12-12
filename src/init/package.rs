//! Read the root package.json without following a package manager or running project code.

use super::{Found, Tree};
use crate::error::shown_archive_text;
use crate::project::Report;
use js_semver::{Range, Version};
use serde_json::Value;

const FILE: &str = "package.json";

#[derive(Default)]
struct Package {
    node: Option<String>,
    manager: Option<(String, String)>,
    warnings: Vec<String>,
}

impl Package {
    fn read(tree: &Tree) -> Option<Self> {
        if !tree.has(FILE) {
            return None;
        }
        let mut package = Self::default();
        let Some(json) = tree.read(FILE).and_then(|text| serde_json::from_str::<Value>(&text).ok()).filter(Value::is_object) else {
            package.warnings.push("package.json could not be read as a JSON object within 256 KiB. Check the Node and package manager versions.".into());
            return Some(package);
        };
        if let Some(engine) = json["engines"].get("node") {
            match engine.as_str().map(str::trim) {
                Some(range) if !range.is_empty() && range.len() <= 512 && !range.chars().any(char::is_control) && Range::parse(range).is_ok() => {
                    package.node = Some(range.to_owned());
                }
                _ => package.warnings.push("package.json engines.node could not be imported. Set tools.node to a compatible release.".into()),
            }
        }
        if let Some(manager) = json.get("packageManager") {
            let spec = manager.as_str().and_then(|v| v.split_once('@'));
            match spec {
                Some((name @ ("pnpm" | "bun"), version)) => {
                    // Corepack may append an integrity hash. Stack locks the standalone
                    // release, which is a different artifact from the npm package.
                    let version = version.split_once('+').map_or(version, |(v, _)| v);
                    if Version::parse(version).is_ok() && version.starts_with(|c: char| c.is_ascii_digit()) {
                        package.manager = Some((name.into(), version.into()));
                    } else {
                        package.warnings.push(format!("package.json packageManager needs an exact {name} version. Set tools.{name} explicitly."));
                    }
                }
                Some(("npm", _)) => package.warnings.push("package.json pins npm separately. Stack supplies the npm bundled with Node.".into()),
                Some((name, _)) => package.warnings.push(format!("package.json requests {}. Stack has no package manager preset for it.", shown_archive_text(name))),
                None => package.warnings.push("package.json packageManager could not be imported. Expected a name and an exact version.".into()),
            }
        }
        Some(package)
    }
}

pub(super) fn detect(tree: &Tree, found: &mut Found) {
    let Some(package) = Package::read(tree) else { return };
    found.warnings.extend(package.warnings);
    found.tool("node", package.node, FILE);
    if let Some((name, version)) = package.manager {
        found.tool(&name, Some(version), FILE);
    }
}

pub(super) fn conflicts(tree: &Tree, report: &Report, out: &mut Vec<String>) {
    let tools = &report.stack.tools;
    if !["node", "pnpm", "bun"].iter().any(|name| tools.contains_key(*name)) {
        return;
    }
    let Some(package) = Package::read(tree) else { return };
    let locked = |name: &str| report.versions.iter().find(|v| v.kind == "tool" && v.name == name).and_then(|v| v.resolved.as_deref());
    if let (Some(range), Some(version)) = (&package.node, locked("node")) {
        if let (Ok(range_spec), Ok(node)) = (Range::parse(range), Version::parse(version)) {
            if !range_spec.satisfies(&node) {
                out.push(format!("package.json engines.node requires {range:?}, but stack.lock pins Node {version}. Set tools.node to a matching version and run `stack compile`."));
            }
        }
    }
    if let Some((name, wanted)) = package.manager {
        let actual = match locked(&name) {
            Some(version) if version == wanted => return,
            Some(version) => format!("stack.lock selects {}", shown_archive_text(version)),
            None if tools.contains_key(&name) => return,
            None => format!("stack.toml has no {name} pin"),
        };
        out.push(format!("package.json packageManager requests {name}@{wanted}, but {actual}. Set tools.{name} = \"{wanted}\" and run `stack compile` to avoid a second download."));
    }
}
