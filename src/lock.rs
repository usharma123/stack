use crate::error::{io_error, Result, StackError};
use crate::tool::ToolOptions;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

pub const LOCK_FILE: &str = "stack.lock";
/// Version 3 embeds the provider's artifact lock (`[provider_lock]`). Version 2 (exact tool and
/// service versions, no artifacts) stays valid for locked operations under the `best-effort`
/// artifact policy; the next `stack compile` rewrites it as version 3. Version 1 locks are read
/// for migration: `stack compile` rewrites them, and every locked operation refuses them.
const LOCK_VERSION: u32 = 3;
const V2: u32 = 2;
const LEGACY_VERSION: u32 = 1;

/// Exactly which bundle contents and tool versions a project was compiled from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lockfile {
    pub version: u32,
    #[serde(default, rename = "bundle")]
    pub bundles: Vec<LockedBundle>,
    /// Every requested tool, including tools stack adds for its provider (pitchfork).
    #[serde(default, rename = "tool", skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<LockedVersion>,
    /// Preset services whose version stack resolves.
    #[serde(default, rename = "service", skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<LockedVersion>,
    /// The provider's own artifact lock (mise.lock), re-nested verbatim under one table with a
    /// `provider` key, so fields and tables stack does not know survive a round trip. See
    /// `artifacts` for the rules. Version 3 only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_lock: Option<toml::Table>,
    /// The Stack release that last wrote the file (`stack 0.1.22`). Informational: it is not part
    /// of what the lock pins, so it never makes a lock outdated, and it changes only when the
    /// lock is rewritten for another reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_by: Option<String>,
}

/// This Stack release, as `written_by` names it.
pub fn writer() -> String {
    format!("stack {}", env!("CARGO_PKG_VERSION"))
}

impl Lockfile {
    /// Whether two locks pin the same things, whichever Stack wrote them.
    pub fn same_pins(&self, other: &Lockfile) -> bool {
        Lockfile { written_by: None, ..self.clone() } == Lockfile { written_by: None, ..other.clone() }
    }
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

/// One version request and the exact version it resolved to. An exact version names a
/// release; it is not a checksum of the artifact the provider downloads for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LockedVersion {
    /// Tool name (`python`, `npm:prettier`) or service name (`postgres`).
    pub name: String,
    /// For services: the provider tool the preset installs (`postgres`, `redis`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// The version as composed from bundles and the project, e.g. `3.13` or `latest`.
    pub requested: String,
    /// The exact version rendered into the provider config and installed.
    pub resolved: String,
    /// The platform the resolution ran on. One version applies to every platform; a release
    /// a platform lacks fails at install rather than resolving differently per machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_on: Option<String>,
    /// Allowlisted provider options declared with the request (`mr_boxington`, packslip trust
    /// options). Part of the pin's identity: a changed option is a changed request.
    #[serde(default, skip_serializing_if = "ToolOptions::is_empty")]
    pub options: ToolOptions,
}

impl Lockfile {
    pub fn new(bundles: Vec<LockedBundle>, tools: Vec<LockedVersion>, services: Vec<LockedVersion>) -> Self {
        Self {
            version: LOCK_VERSION,
            bundles,
            tools,
            services,
            provider_lock: None,
            written_by: None,
        }
    }

    pub fn find(&self, source: &str) -> Option<&LockedBundle> {
        self.bundles.iter().find(|b| b.source == source)
    }

    pub fn tool(&self, name: &str) -> Option<&LockedVersion> {
        self.tools.iter().find(|t| t.name == name)
    }

    pub fn service(&self, name: &str) -> Option<&LockedVersion> {
        self.services.iter().find(|t| t.name == name)
    }

    /// A version 1 lock: bundle pins only, no exact versions.
    pub fn is_legacy(&self) -> bool {
        self.version == LEGACY_VERSION
    }

    /// A version 2 lock: exact versions, no artifact lock.
    pub fn is_v2(&self) -> bool {
        self.version == V2
    }
}

pub fn read(root: &Path) -> Result<Option<Lockfile>> {
    let path = root.join(LOCK_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path).map_err(|e| io_error(path.display(), e))?;
    let mut lock: Lockfile = toml::from_str(&text).map_err(|e| {
        let (message, at) = crate::manifest::error_line_column(&text, &e);
        let at = at.map(|(line, column)| format!(":{line}:{column}")).unwrap_or_default();
        StackError::new("lock_invalid", format!("{LOCK_FILE}{at}: {message}"))
    })?;
    if let Some(embedded) = lock.provider_lock.as_mut() {
        crate::artifacts::canonical_datetimes(embedded);
    }
    if ![LOCK_VERSION, V2, LEGACY_VERSION].contains(&lock.version) {
        return Err(StackError::new(
            "lock_invalid",
            format!("unsupported {LOCK_FILE} version {}", lock.version),
        )
        .hint("this stack.lock was written by a newer stack; upgrade stack"));
    }
    if lock.is_legacy() && (!lock.tools.is_empty() || !lock.services.is_empty()) {
        return Err(StackError::new(
            "lock_invalid",
            format!("{LOCK_FILE} version 1 cannot contain tool or service versions"),
        ));
    }
    // The provider lock's shape and agreement with the pins are checked where it is used
    // (`artifacts::validate`), so that `stack compile --update` can replace a bad one.
    if lock.provider_lock.is_some() && lock.version != LOCK_VERSION {
        return Err(StackError::new(
            "lock_invalid",
            format!("{LOCK_FILE} version {} cannot contain [provider_lock]", lock.version),
        ));
    }
    Ok(Some(lock))
}

pub fn write(root: &Path, lock: &Lockfile) -> Result<()> {
    let path = root.join(LOCK_FILE);
    let lock = Lockfile { written_by: Some(writer()), ..lock.clone() };
    let body = toml::to_string_pretty(&lock).expect("lockfile serializes");
    let text = format!("# Generated by `stack compile`. Commit this file.\n{body}");
    fs::write(&path, text).map_err(|e| io_error(path.display(), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Lockfile> {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(LOCK_FILE), text).unwrap();
        read(dir.path()).map(Option::unwrap)
    }

    const V3: &str = r#"
version = 3

[[tool]]
name = "fnox"
requested = "1.39.0"
resolved = "1.39.0"
resolved_on = "macos-arm64"

[[service]]
name = "db"
tool = "postgres"
requested = "17"
resolved = "17.6"

[provider_lock]
provider = "mise"
lockfile_version = 3
future_top_level = { kept = true }

[[provider_lock.tools.fnox]]
version = "1.39.0"
backend = "packslip:github.com/jdx/fnox"
specifiers = ["1.39.0"]
future_entry_field = "kept"

[provider_lock.tools.fnox."platforms.macos-arm64"]
checksum = "sha256:5604196e"
url = "https://example.invalid/fnox.tar.gz"
signer = "sigstore-oidc:https://github.com/jdx/fnox/.github/workflows/release.yml"
repository_ids = { repository = "1078762196" }
future_platform_field = 7

[[provider_lock.tools.postgres]]
version = "17.6"
backend = "conda:postgresql"
specifiers = ["17.6"]

[provider_lock.tools.postgres.options]
channel = "conda-forge"

[provider_lock.tools.postgres."platforms.macos-arm64"]
checksum = "sha256:37d5"
url = "https://example.invalid/postgresql.conda"
conda_deps = ["libpq-17.6"]

[provider_lock.conda-packages.macos-arm64."libpq-17.6"]
url = "https://example.invalid/libpq.conda"
checksum = "sha256:f109"
"#;

    #[test]
    fn version_3_round_trips_with_unknown_provider_fields() {
        let lock = parse(V3).unwrap();
        assert_eq!(lock.version, 3);
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &lock).unwrap();
        let again = read(dir.path()).unwrap().unwrap();
        // What it pins round-trips; the file now names the release that wrote it.
        assert!(again.same_pins(&lock), "{again:?}");
        assert_eq!(again.written_by.as_deref(), Some(writer().as_str()));
        assert_eq!(lock.written_by, None);
        // Compared as parsed TOML documents, not as text or through mise's dry run.
        let a: toml::Table = toml::from_str(V3).unwrap();
        let b: toml::Table = toml::from_str(&fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap()).unwrap();
        assert_eq!(a["provider_lock"], b["provider_lock"]);
        let fnox = &b["provider_lock"]["tools"]["fnox"][0];
        assert_eq!(fnox["future_entry_field"].as_str(), Some("kept"));
        assert_eq!(fnox["platforms.macos-arm64"]["future_platform_field"].as_integer(), Some(7));
        assert_eq!(b["provider_lock"]["future_top_level"]["kept"].as_bool(), Some(true));
    }

    #[test]
    fn versions_1_and_2_still_parse_and_newer_versions_are_refused() {
        let v2 = parse("version = 2\n[[tool]]\nname = \"jq\"\nrequested = \"1.7\"\nresolved = \"1.7.1\"\nresolved_on = \"macos-aarch64\"\n").unwrap();
        assert!(v2.is_v2() && v2.provider_lock.is_none());
        assert!(parse("version = 1\n").unwrap().is_legacy());
        let e = parse("version = 4\n").unwrap_err();
        assert_eq!(e.code, "lock_invalid");
        assert!(e.hint.unwrap().contains("newer stack"));
        let e = parse("version = 2\n[provider_lock]\nprovider = \"mise\"\n").unwrap_err();
        assert_eq!(e.code, "lock_invalid", "{e:?}");
    }

    #[test]
    fn a_malformed_provider_lock_is_lock_invalid_where_it_is_used() {
        for bad in [
            "[provider_lock]\nprovider = \"other\"\n",
            "[provider_lock]\nlockfile_version = 3\n",
            "[provider_lock]\nprovider = \"mise\"\ntools = 3\n",
            "[provider_lock]\nprovider = \"mise\"\n[provider_lock.tools]\njq = { version = \"1\" }\n",
            "[provider_lock]\nprovider = \"mise\"\n[[provider_lock.tools.jq]]\nbackend = \"aqua:jqlang/jq\"\n",
            "[provider_lock]\nprovider = \"mise\"\n[[provider_lock.tools.jq]]\nversion = \"1\"\n\"platforms.linux-x64\" = 3\n",
            "[provider_lock]\nprovider = \"mise\"\n[provider_lock.conda-packages]\nlinux-x64 = 3\n",
            "[provider_lock]\nprovider = \"mise\"\n[[provider_lock.tools.jq]]\nversion = \"1\"\n[provider_lock.tools.jq.\"platforms.linux-x64\"]\nurl = \"{{ exec(command='touch sentinel') }}\"\n",
            "[provider_lock]\nprovider = \"mise\"\nfuture = [\"{% if 1 %}x{% endif %}\"]\n",
        ] {
            let lock = parse(&format!("version = 3\n{bad}")).unwrap();
            let e = crate::artifacts::validate(lock.provider_lock.as_ref().unwrap(), &[]).unwrap_err();
            assert_eq!(e.code, "lock_invalid", "{bad}: {e:?}");
        }
    }

    #[test]
    fn errors_name_the_line_and_column_unless_about_the_whole_file() {
        // A merge can leave a key twice; the parser's message does not say which.
        let e = parse("version = 3\n\n[[tool]]\nname = \"jq\"\nname = \"yq\"\n").unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("lock_invalid", "stack.lock:5:1: duplicate key"));
        let e = parse("version = 3\n[provider_lock\n").unwrap_err();
        assert_eq!(e.message, "stack.lock:2:15: unclosed table, expected `]`");
        let e = parse("written_by = \"stack 0.1.27\"\n").unwrap_err();
        assert_eq!(e.message, "stack.lock: missing field `version`");
    }

    #[test]
    fn toml_1_1_syntax_is_read_and_written_back_as_toml_1_0() {
        // Hand-edited with TOML 1.1 syntax, a lock is read; Stack writes it back in the syntax
        // Stack 0.1.27 and mise read: `\u001B` escapes and one-line inline tables.
        let text = "version = 3\n[[tool]]\nname = \"rust\"\nrequested = \"1\"\nresolved = \"1.93.1\"\noptions = {\n  pubkey = \"k\\e\\x41\",\n}\n";
        let lock = parse(text).unwrap();
        assert_eq!(lock.tools[0].options.get("pubkey"), Some(&crate::tool::OptionValue::String("k\u{1b}A".into())));
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &lock).unwrap();
        let written = fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap();
        assert!(written.ends_with("[tool.options]\npubkey = \"k\\u001BA\"\n"), "{written}");
    }

    #[test]
    fn toml_1_1_datetimes_in_the_provider_lock_are_written_with_their_seconds() {
        // TOML 1.1 lets seconds be omitted; toml 0.8 (Stack 0.1.27 and older) cannot read a
        // datetime without them, and wrote a zero fraction as no fraction.
        let lock = parse("version = 3\n[provider_lock]\nprovider = \"mise\"\nt = 07:32\nldt = 1979-05-27T07:32\nodt = 1979-05-27 07:32Z\noff = 1979-05-27T07:32+05:30\nzero = 07:32:00.0\nzeros = 1979-05-27T07:32:00.000Z\nlist = [07:32, 07:32:00.0]\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &lock).unwrap();
        let written = fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap();
        let expected = "t = 07:32:00\nldt = 1979-05-27T07:32:00\nodt = 1979-05-27T07:32:00Z\noff = 1979-05-27T07:32:00+05:30\nzero = 07:32:00\nzeros = 1979-05-27T07:32:00Z\nlist = [\n    07:32:00,\n    07:32:00,\n]\n";
        assert!(written.ends_with(&format!("provider = \"mise\"\n{expected}")), "{written}");
        let embedded = lock.provider_lock.as_ref().unwrap();
        assert!(crate::artifacts::render(embedded).ends_with(expected), "{}", crate::artifacts::render(embedded));
        let seeded = crate::artifacts::seed(Some(embedded), &Default::default(), &[]);
        assert!(seeded.ends_with(expected), "{seeded}");
        // What the session digest hashes holds the same spelling.
        let json = serde_json::to_string(&lock).unwrap();
        assert!(json.contains("\"t\":{\"$__toml_private_datetime\":\"07:32:00\"}"), "{json}");
        assert!(json.contains("\"zero\":{\"$__toml_private_datetime\":\"07:32:00\"}"), "{json}");
    }

    /// A datetime of every kind toml 0.8 read, in each spelling it accepted.
    const DATETIMES: &str = "version = 3\n[provider_lock]\nprovider = \"mise\"\nodt_z = 1979-05-27T07:32:00Z\nodt_lower = 1979-05-27t07:32:00z\nodt_space = 1979-05-27 07:32:00+00:00\nodt_minus_zero = 1979-05-27T07:32:00-00:00\nodt_offset = 1979-05-27T07:32:00+05:30\nodt_zero_fraction = 1979-05-27T07:32:00.0Z\nodt_fraction = 1979-05-27T07:32:00.999999-07:00\nldt = 1979-05-27T07:32:00\nldt_fraction = 1979-05-27T07:32:00.50\nld = 1979-05-27\nlt = 07:32:00\nlt_zero = 07:32:00.00\nlt_half = 07:32:00.500\nlt_nanos = 07:32:00.123456789\nlt_truncated = 07:32:00.1234567891\nlt_one_nano = 07:32:00.000000001\n[[provider_lock.tools.x]]\nversion = \"1\"\nbackend = \"aqua:x/x\"\nchecked = [1979-05-27T07:32:00.0Z, 07:32:00.0]\n";

    /// Datetimes are written and hashed (the session digest hashes the lock as JSON) as toml 0.8
    /// wrote them: the expected bytes are those Stack 0.1.27 (toml 0.8.23) produced.
    #[test]
    fn provider_lock_datetimes_are_written_and_hashed_as_toml_0_8_did() {
        let lock = parse(DATETIMES).unwrap();
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &lock).unwrap();
        let written = fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap().replace(&writer(), "{writer}");
        assert_eq!(written, DATETIMES_WRITTEN, "\n{written}");
        let embedded = lock.provider_lock.as_ref().unwrap();
        let rendered = crate::artifacts::render(embedded);
        assert_eq!(rendered, DATETIMES_RENDERED, "\n{rendered}");
        let json = serde_json::to_string(&lock).unwrap();
        assert_eq!(json, DATETIMES_JSON, "\n{json}");
    }

    const DATETIMES_WRITTEN: &str = concat!(
        "# Generated by `stack compile`. Commit this file.\n",
        "version = 3\n",
        "bundle = []\n",
        "written_by = \"{writer}\"\n",
        "\n",
        "[provider_lock]\n",
        "provider = \"mise\"\n",
        "odt_z = 1979-05-27T07:32:00Z\n",
        "odt_lower = 1979-05-27T07:32:00Z\n",
        "odt_space = 1979-05-27T07:32:00+00:00\n",
        "odt_minus_zero = 1979-05-27T07:32:00+00:00\n",
        "odt_offset = 1979-05-27T07:32:00+05:30\n",
        "odt_zero_fraction = 1979-05-27T07:32:00Z\n",
        "odt_fraction = 1979-05-27T07:32:00.999999-07:00\n",
        "ldt = 1979-05-27T07:32:00\n",
        "ldt_fraction = 1979-05-27T07:32:00.5\n",
        "ld = 1979-05-27\n",
        "lt = 07:32:00\n",
        "lt_zero = 07:32:00\n",
        "lt_half = 07:32:00.5\n",
        "lt_nanos = 07:32:00.123456789\n",
        "lt_truncated = 07:32:00.123456789\n",
        "lt_one_nano = 07:32:00.000000001\n",
        "\n",
        "[[provider_lock.tools.x]]\n",
        "version = \"1\"\n",
        "backend = \"aqua:x/x\"\n",
        "checked = [\n",
        "    1979-05-27T07:32:00Z,\n",
        "    07:32:00,\n",
        "]\n",
    );

    const DATETIMES_RENDERED: &str = concat!(
        "# Generated by stack from stack.lock [provider_lock]. Do not edit; run `stack compile`.\n",
        "odt_z = 1979-05-27T07:32:00Z\n",
        "odt_lower = 1979-05-27T07:32:00Z\n",
        "odt_space = 1979-05-27T07:32:00+00:00\n",
        "odt_minus_zero = 1979-05-27T07:32:00+00:00\n",
        "odt_offset = 1979-05-27T07:32:00+05:30\n",
        "odt_zero_fraction = 1979-05-27T07:32:00Z\n",
        "odt_fraction = 1979-05-27T07:32:00.999999-07:00\n",
        "ldt = 1979-05-27T07:32:00\n",
        "ldt_fraction = 1979-05-27T07:32:00.5\n",
        "ld = 1979-05-27\n",
        "lt = 07:32:00\n",
        "lt_zero = 07:32:00\n",
        "lt_half = 07:32:00.5\n",
        "lt_nanos = 07:32:00.123456789\n",
        "lt_truncated = 07:32:00.123456789\n",
        "lt_one_nano = 07:32:00.000000001\n",
        "\n",
        "[[tools.x]]\n",
        "version = \"1\"\n",
        "backend = \"aqua:x/x\"\n",
        "checked = [\n",
        "    1979-05-27T07:32:00Z,\n",
        "    07:32:00,\n",
        "]\n",
    );

    const DATETIMES_JSON: &str =
        "{\"version\":3,\"bundle\":[],\"provider_lock\":{\"provider\":\"mise\",\"odt_z\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00Z\"},\"odt_lower\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00Z\"},\"odt_space\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00+00:00\"},\"odt_minus_zero\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00+00:00\"},\"odt_offset\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00+05:30\"},\"odt_zero_fraction\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00Z\"},\"odt_fraction\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00.999999-07:00\"},\"ldt\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00\"},\"ldt_fraction\":{\"$__toml_private_datetime\":\"1979-05-27T07:32:00.5\"},\"ld\":{\"$__toml_private_datetime\":\"1979-05-27\"},\"lt\":{\"$__toml_private_datetime\":\"07:32:00\"},\"lt_zero\":{\"$__toml_private_datetime\":\"07:32:00\"},\"lt_half\":{\"$__toml_private_datetime\":\"07:32:00.5\"},\"lt_nanos\":{\"$__toml_private_datetime\":\"07:32:00.123456789\"},\"lt_truncated\":{\"$__toml_private_datetime\":\"07:32:00.123456789\"},\"lt_one_nano\":{\"$__toml_private_datetime\":\"07:32:00.000000001\"},\"tools\":{\"x\":[{\"version\":\"1\",\"backend\":\"aqua:x/x\",\"checked\":[{\"$__toml_private_datetime\":\"1979-05-27T07:32:00Z\"},{\"$__toml_private_datetime\":\"07:32:00\"}]}]}}}";

    /// Every shape a lock holds, as stack 0.1.27 (toml 0.8) read it: bundles of each source
    /// kind, tool options, services, and a provider lock with quoted and dotted keys, inline
    /// and empty tables, and strings with control characters and line breaks.
    const EVERY_SHAPE: &str = r#"
version = 3

[[bundle]]
source = "git+https://example.invalid/b.git?ref=v1"
name = "b"
commit = "0123456789abcdef0123456789abcdef01234567"
content_hash = "sha256:aa"

[[bundle]]
source = "oci://example.invalid/acme/base:1"
name = "base"
digest = "sha256:bb"
content_hash = "sha256:cc"

[[tool]]
name = "rust"
requested = "1.93"
resolved = "1.93.1"
resolved_on = "macos-arm64"
options = { mr_boxington = true, "trust.key" = "k\u001b[0m" }

[[tool]]
name = "npm:prettier"
requested = "latest"
resolved = "3.6.2"

[[service]]
name = "db"
tool = "postgres"
requested = "17"
resolved = "17.6"

[provider_lock]
provider = "mise"
lockfile_version = 3
inline = { a = 1, "b c" = [1, 2], d = { e = "f" } }
empty = {}
escapes = "esc \u001b bell \u0007 tab \t del \u007f nul \u0000 quote \" backslash \\"
multi = """
first line
second line
"""
unicode = "é 日本 \u202e"

[provider_lock.empty_table]

[[provider_lock.tools."npm:prettier"]]
version = "3.6.2"
backend = "aube:prettier"
specifiers = []

[provider_lock.tools."npm:prettier"."platforms.linux-x64"]
checksum = "sha256:0b89"
"#;

    /// The bytes stack writes for a lock are pinned: an older Stack and mise read this file,
    /// so a change of TOML library that changes them must be deliberate.
    #[test]
    fn written_bytes_are_pinned() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &parse(EVERY_SHAPE).unwrap()).unwrap();
        let written = fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap();
        let expected = WRITTEN.replace("{writer}", &writer());
        assert_eq!(written, expected, "\n{written}");
        // What was written reads back as what was read, and writing it again changes nothing.
        let again = parse(&written).unwrap();
        assert!(again.same_pins(&parse(EVERY_SHAPE).unwrap()));
        write(dir.path(), &again).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap(), expected);
    }

    const WRITTEN: &str = concat!(
        "# Generated by `stack compile`. Commit this file.\n",
        "version = 3\n",
        "written_by = \"{writer}\"\n",
        "\n",
        "[[bundle]]\n",
        "source = \"git+https://example.invalid/b.git?ref=v1\"\n",
        "name = \"b\"\n",
        "commit = \"0123456789abcdef0123456789abcdef01234567\"\n",
        "content_hash = \"sha256:aa\"\n",
        "\n",
        "[[bundle]]\n",
        "source = \"oci://example.invalid/acme/base:1\"\n",
        "name = \"base\"\n",
        "digest = \"sha256:bb\"\n",
        "content_hash = \"sha256:cc\"\n",
        "\n",
        "[[tool]]\n",
        "name = \"rust\"\n",
        "requested = \"1.93\"\n",
        "resolved = \"1.93.1\"\n",
        "resolved_on = \"macos-arm64\"\n",
        "\n",
        "[tool.options]\n",
        "mr_boxington = true\n",
        "\"trust.key\" = \"k\\u001B[0m\"\n",
        "\n",
        "[[tool]]\n",
        "name = \"npm:prettier\"\n",
        "requested = \"latest\"\n",
        "resolved = \"3.6.2\"\n",
        "\n",
        "[[service]]\n",
        "name = \"db\"\n",
        "tool = \"postgres\"\n",
        "requested = \"17\"\n",
        "resolved = \"17.6\"\n",
        "\n",
        "[provider_lock]\n",
        "provider = \"mise\"\n",
        "lockfile_version = 3\n",
        "escapes = \"esc \\u001B bell \\u0007 tab \\t del \\u007F nul \\u0000 quote \\\" backslash \\\\\"\n",
        "multi = \"\"\"\n",
        "first line\n",
        "second line\n",
        "\"\"\"\n",
        "unicode = \"é 日本 \u{202e}\"\n",
        "\n",
        "[provider_lock.inline]\n",
        "a = 1\n",
        "\"b c\" = [\n",
        "    1,\n",
        "    2,\n",
        "]\n",
        "\n",
        "[provider_lock.inline.d]\n",
        "e = \"f\"\n",
        "\n",
        "[provider_lock.empty]\n",
        "\n",
        "[provider_lock.empty_table]\n",
        "\n",
        "[[provider_lock.tools.\"npm:prettier\"]]\n",
        "version = \"3.6.2\"\n",
        "backend = \"aube:prettier\"\n",
        "specifiers = []\n",
        "\n",
        "[provider_lock.tools.\"npm:prettier\".\"platforms.linux-x64\"]\n",
        "checksum = \"sha256:0b89\"\n",
    );
}
