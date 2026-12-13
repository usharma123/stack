//! Compose is a source of hints. Read literal service images and database names
//! without expanding variables, following includes or starting Compose.

use super::Tree;
use crate::error::shown_archive_text;
use crate::project::Report;
use crate::runtime::catalog::binaries::VALKEY_LINE;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Image {
    pub source: &'static str,
    pub image: String,
    /// The proposed Stack service spec. Null when no preset covers this image.
    pub proposed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replacement: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<String>,
}

pub(super) fn images(tree: &Tree) -> Vec<Image> {
    read_images(tree, false)
}

fn read_images(tree: &Tree, database_setup: bool) -> Vec<Image> {
    let mut out = Vec::new();
    for file in ["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"] {
        if let Some(text) = tree.read(file) {
            scan(&text, |mut service| {
                if database_setup {
                    service.database = None;
                }
                out.extend(service.describe(file));
            });
        }
    }
    out
}

pub(super) fn conflicts(tree: &Tree, report: &Report, out: &mut Vec<String>) {
    // `init --detect --service db=postgres` keeps the Compose image but names its
    // replacement db. Only one PostgreSQL preset is allowed in a stack.
    let postgres = report.stack.services.iter().find(|(_, s)| s.value.preset.as_deref() == Some("postgres"));
    if postgres.is_none() && !report.stack.services.contains_key("redis") {
        return;
    }
    // A custom setup or init task can create the requested database. It cannot
    // add missing binaries to the preset's sealed release.
    let setup = postgres.is_some_and(|(name, s)| {
        s.value.setup.is_some() || report.stack.init.get(name).is_some_and(|tasks| !tasks.value.is_empty())
    });
    for image in read_images(tree, setup) {
        let Some(proposed) = &image.proposed else { continue };
        let preset = super::service_preset(proposed);
        let name = match (preset, postgres) {
            ("postgres", Some((name, _))) => name.as_str(),
            _ => preset,
        };
        let Some(service) = report.stack.services.get(name) else { continue };
        if service.value.preset.as_deref() != Some(preset) {
            continue;
        }
        for issue in &image.unsupported {
            out.push(format!("{} image {} differs from services.{name}. {issue}", image.source, image.image));
        }
    }
}

#[derive(Default)]
struct Service<'a> {
    image: Option<&'a str>,
    database: Option<&'a str>,
}

impl<'a> Service<'a> {
    fn env(&mut self, text: &'a str) {
        let field = unquote(text.trim_start_matches("- "));
        if let Some(value) = field.strip_prefix("POSTGRES_DB:").or_else(|| field.strip_prefix("POSTGRES_DB=")) {
            self.database = Some(unquote(value));
        }
    }

    fn field(&mut self, text: &'a str) {
        if let Some(value) = text.strip_prefix("image:") {
            self.image = Some(unquote(value));
        } else if let Some(value) = text.strip_prefix("environment:") {
            let value = value.trim();
            if let Some(items) = inline_map(value).or_else(|| value.strip_prefix('[')?.strip_suffix(']')) {
                for item in split_outer(items, ',') {
                    self.env(item.trim());
                }
            }
        }
    }

    fn describe(self, source: &'static str) -> Option<Image> {
        let raw = self.image.filter(|s| !s.is_empty())?;
        let mut result = Image { source, image: shown_archive_text(raw), proposed: None, replacement: None, unsupported: Vec::new() };
        if raw.contains('$') {
            result.image = "<interpolated>".into();
            result.unsupported.push("Stack does not expand Compose variables. Choose a service explicitly.".into());
            return Some(result);
        }
        // Do not echo URLs, userinfo or fragments of a malformed YAML expression.
        let (image, digest) = raw.split_once('@').map_or((raw, None), |(image, digest)| (image, Some(digest)));
        if !image.bytes().all(|b| b.is_ascii_alphanumeric() || b"/:._-".contains(&b))
            || image.contains("//")
            || digest.is_some_and(|d| !d.strip_prefix("sha256:").is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())))
        {
            result.image = "<unrecognized>".into();
            result.unsupported.push("Expected a literal image reference. Choose a service explicitly.".into());
            return Some(result);
        }
        let last = image.rsplit('/').next()?;
        let (repo, tag) = last.split_once(':').unwrap_or((last, ""));
        let repo = repo.to_ascii_lowercase();
        let preset = match repo.as_str() {
            "postgres" | "postgresql" | "postgis" | "pgvector" => "postgres",
            "redis" | "redis-stack" | "redis-stack-server" | "valkey" => "redis",
            "cockroach" | "cockroachdb" => "cockroachdb",
            "mailpit" => "mailpit",
            "meilisearch" => "meilisearch",
            "nats" => "nats",
            "qdrant" => "qdrant",
            "spicedb" => "spicedb",
            _ => {
                result.unsupported.push("No matching preset. Add a custom service with its own run command.".into());
                return Some(result);
            }
        };
        // In `0.8.1-pg17-bookworm` the first version belongs to the extension.
        let tag = if repo == "pgvector" {
            tag.split('-').find_map(|part| part.strip_prefix("pg")).unwrap_or_default()
        } else {
            tag.trim_start_matches("pg").trim_start_matches('v')
        };
        let major = tag.split_at(tag.bytes().take_while(u8::is_ascii_digit).count()).0;
        let numeric = !major.is_empty() && major.len() <= 4 && !tag[major.len()..].starts_with(|c: char| c.is_ascii_alphanumeric());
        let versioned = numeric && repo != "valkey" && (preset != "redis" || matches!(major, "7" | "8"));
        result.proposed = Some(if versioned { format!("{preset}@{major}") } else { preset.into() });
        if preset == "redis" && repo != "valkey" {
            result.replacement = Some(format!("Valkey {VALKEY_LINE}.x"));
        }
        let gaps = &mut result.unsupported;
        match repo.as_str() {
            "pgvector" => gaps.push(crate::runtime::preset::PGVECTOR_HINT.into()),
            "postgis" => gaps.push("The PostgreSQL preset lacks PostGIS. Use a server that includes it.".into()),
            "redis-stack" | "redis-stack-server" => gaps.push(format!("The redis preset runs Valkey {VALKEY_LINE}.x without the Redis Stack modules.")),
            "redis" if numeric => {
                let minor = tag.strip_prefix(major).and_then(|s| s.strip_prefix('.')).and_then(|s| s.split(['.', '-']).next()?.parse::<u16>().ok());
                if major == "7" && minor.is_some_and(|m| m >= 4) || major.parse::<u16>().is_ok_and(|m| m >= 8) {
                    gaps.push(format!("Valkey {VALKEY_LINE}.x lacks Redis 7.4 field expiry (HEXPIRE)."));
                } else if major != "7" {
                    gaps.push(format!("The redis preset cannot pin Redis {major}. Check compatibility with Valkey {VALKEY_LINE}.x."));
                }
            }
            _ => {}
        }
        if preset == "postgres" {
            if numeric && major.parse::<u16>().is_ok_and(|v| v < 17) {
                gaps.push(format!("Stack's PostgreSQL releases start at 17. Keep your own PostgreSQL {major} service or choose a compatible release explicitly."));
            }
            if let Some(db) = self.database.filter(|db| *db != "postgres") {
                let literal = !db.is_empty() && db.len() <= 63 && db.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c));
                let name = if literal { db } else { "<custom>" };
                gaps.push(format!("POSTGRES_DB={name} was skipped. The preset connects to postgres. Create the database in an init task and configure the app to use it."));
            }
        }
        Some(result)
    }
}

fn unquote(value: &str) -> &str {
    value.trim().trim_matches(['\'', '"'])
}

fn inline_map(value: &str) -> Option<&str> {
    value.trim().strip_prefix('{')?.strip_suffix('}')
}

/// In a single-line Compose entry, separators inside quotes, lists and
/// nested maps belong to the value, not to the surrounding service.
fn split_outer(text: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut quote = None;
    let mut escaped = false;
    let mut depth = 0usize;
    text.split(move |c| {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if q == '"' && c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            return false;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.saturating_sub(1),
            _ => return c == separator && depth == 0,
        }
        false
    })
}

/// Read only direct service fields and their environment entries. In particular,
/// an image in a label, command or build argument cannot replace the service image.
fn scan<'a>(text: &'a str, mut emit: impl FnMut(Service<'a>)) {
    let mut in_services = false;
    let mut service_indent = None;
    let mut field_indent = None;
    let mut in_env = false;
    let mut service = Service::default();
    for raw in text.lines() {
        let code = split_outer(raw, '#').next().unwrap_or_default().trim();
        if code.is_empty() {
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        if indent == 0 {
            emit(std::mem::take(&mut service));
            in_services = code == "services:";
            service_indent = None;
        } else if in_services {
            if indent == *service_indent.get_or_insert(indent) {
                emit(std::mem::take(&mut service));
                field_indent = None;
                in_env = false;
                if let Some(map) = code.split_once(':').and_then(|(_, value)| inline_map(value)) {
                    for item in split_outer(map, ',') {
                        service.field(item.trim());
                    }
                }
            } else if indent == *field_indent.get_or_insert(indent) && !(in_env && code.starts_with("- ")) {
                in_env = code == "environment:";
                service.field(code);
            } else if in_env {
                service.env(code);
            }
        }
    }
    emit(service);
}
