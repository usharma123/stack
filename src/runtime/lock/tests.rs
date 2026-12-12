use super::*;

fn golden() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/runtime/lock-v4.toml")).unwrap()
}

#[test]
fn the_golden_lock_round_trips_byte_for_byte() {
    let text = golden();
    let lock = parse(&text).unwrap();
    assert_eq!(render(&lock).unwrap(), text);
    assert_eq!(parse(&render(&lock).unwrap()).unwrap(), lock);
    assert_eq!(lock.written_by.as_deref(), Some("stack 0.2.0"));
    assert_eq!(lock.tools.len(), 9);
    assert_eq!(lock.services.len(), 3);
}

#[test]
fn rendering_sorts_pins_targets_artifacts_and_env_but_keeps_bin_order() {
    let mut lock = parse(&golden()).unwrap();
    let canonical = render(&lock).unwrap();
    lock.tools.reverse();
    lock.services.reverse();
    for p in lock.tools.iter_mut().chain(lock.services.iter_mut()) {
        p.targets.reverse();
    }
    assert_eq!(render(&lock).unwrap(), canonical);
    let rust = lock.tools.iter_mut().find(|p| p.name == "rust").unwrap();
    rust.targets[0].artifacts.reverse();
    rust.platforms.reverse();
    assert_eq!(render(&lock).unwrap(), canonical, "artifacts unpack into one tree: their order means nothing");
    let urls: Vec<&str> = canonical.lines().filter(|l| l.contains("1.93.1-aarch64-apple-darwin")).collect();
    let components: Vec<_> = urls.iter().map(|url| url.rsplit('/').next().unwrap().split("-1.93.1-").next().unwrap()).collect();
    assert_eq!(components, ["cargo", "clippy", "rust-std", "rustc", "rustfmt"]);
    let rust = lock.tools.iter_mut().find(|p| p.name == "rust").unwrap();
    rust.targets[0].bin = vec!["bin".into(), "libexec".into()];
    let first = render(&lock).unwrap();
    lock.tools.iter_mut().find(|p| p.name == "rust").unwrap().targets[0].bin.reverse();
    assert_ne!(render(&lock).unwrap(), first, "bin order is PATH order");
}

#[test]
fn a_minimal_hand_written_lock_parses() {
    let text = r#"
version = 4

[[bundle]]
source = "path:../bundles/pybase"
name = "pybase"
content_hash = "sha256:00"

[[tool]]
name = "mailpit"
kind = "artifact"
github = "axllent/mailpit"
asset = "mailpit-{os}-{arch}.tar.gz"
strip = 0
bin = ["."]
tag = "v1.22.3"
requested = "1.22.3"
resolved = "1.22.3"
platforms = ["linux-x64", "macos-arm64"]

[[tool.target]]
platform = "linux-x64"
bin = ["."]
env = { MAILPIT_HOME = "{state}/mailpit", TOOL_ROOT = "{entry}" }

[[tool.target.artifact]]
role = "main"
url = "https://github.com/axllent/mailpit/releases/download/v1.22.3/mailpit-linux-amd64.tar.gz"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
size = 1
format = "tar.gz"
checksum = "computed"
"#;
    let lock = parse(text).unwrap();
    let pin = &lock.tools[0];
    assert_eq!(pin.kind, Some(Kind::Artifact));
    assert_eq!(pin.spec.as_ref().unwrap().github.as_deref(), Some("axllent/mailpit"));
    assert_eq!(pin.targets[0].artifacts[0].strip, 0);
    assert_eq!(pin.targets[0].env["TOOL_ROOT"], "{entry}");
    assert_eq!(pin.tag.as_deref(), Some("v1.22.3"));
    assert_eq!(pin.coverage("macos-arm64"), Coverage::Missing);
    assert!(matches!(pin.coverage("linux-x64"), Coverage::Locked(_)));
    assert_eq!(pin.coverage("linux-arm64"), Coverage::NotLocked);
    let again = render(&lock).unwrap();
    assert_eq!(parse(&again).unwrap(), lock);
    assert_eq!(render(&parse(&again).unwrap()).unwrap(), again);
}

/// The golden lock with `from` replaced by `to` (exactly once).
fn edited(from: &str, to: &str) -> String {
    let text = golden();
    assert_eq!(text.matches(from).count(), 1, "{from:?} must occur once in the golden lock");
    text.replacen(from, to, 1)
}

fn refused(text: &str, why: &str) {
    match parse(text) {
        Ok(_) => panic!("accepted a lock that should fail with {why:?}"),
        Err(e) => assert!(e.0.contains(why), "expected {why:?} in {e}"),
    }
}

#[test]
fn other_versions_are_refused_before_their_fields_are_read() {
    // A table only version 3 had is never read.
    refused(&golden().replacen("version = 4", "version = 3\n[artifact_table]\nprovider = \"x\"", 1), "version 3, not 4");
    refused(&golden().replacen("version = 4", "version = \"4\"", 1), "integer");
    refused(&golden().replacen("version = 4\n", "", 1), "no version");
    refused("version = 4\nversion = 4\n", "stack.lock");
}

#[test]
fn unknown_fields_are_refused_at_every_level() {
    let text = golden();
    refused(&text.replacen("written_by =", "resolved_on = \"macos-arm64\"\nwritten_by =", 1), "unknown field");
    refused(&edited("name = \"bun\"\n", "name = \"bun\"\noptions = {}\n"), "unknown field");
    refused(&edited("name = \"uv\"\nkind = \"catalog\"\n", "name = \"uv\"\nkind = \"catalog\"\nlibc = \"gnu\"\n"), "unknown field");
    let first_target = text.find("[[tool.target]]\nplatform = ").unwrap();
    let mut t = text.clone();
    t.insert_str(first_target + "[[tool.target]]\n".len(), "exempt = true\n");
    refused(&t, "unknown field");
    let first_artifact = text.find("  role = ").unwrap();
    let mut t = text.clone();
    t.insert_str(first_artifact, "  signature = \"x\"\n");
    refused(&t, "unknown field");
}

#[test]
fn unknown_enum_values_are_refused() {
    let text = golden();
    refused(&text.replacen("format = \"zip\"", "format = \"tar.xz\"", 1), "tar.xz");
    refused(&text.replacen("checksum = \"upstream\"", "checksum = \"signed\"", 1), "signed");
    refused(&text.replacen("role = \"main\"", "role = \"docs\"", 1), "docs");
    refused(&text.replacen("kind = \"catalog\"", "kind = \"system\"", 1), "system");
}

#[test]
fn bin_artifacts_need_a_name_and_take_no_strip_and_archives_take_no_name() {
    let text = golden();
    refused(&text.replacen("  name = \"jq\"\n", "", 1), "needs a name");
    refused(&text.replacen("  name = \"jq\"\n", "  name = \"jq\"\n  strip = 0\n", 1), "no strip or include");
    refused(&text.replacen("  name = \"jq\"\n", "  name = \"bin/jq\"\n", 1), "not a file name");
    refused(&text.replacen("  name = \"jq\"\n", "  name = \"..\"\n", 1), "not a file name");
    refused(&text.replacen("  format = \"zip\"\n", "  format = \"zip\"\n  name = \"bun\"\n", 1), "only a bin artifact takes a name");
}

#[test]
fn malformed_values_are_refused() {
    let text = golden();
    let sha = text.split("sha256 = \"").nth(1).unwrap().split('"').next().unwrap().to_string();
    refused(&text.replacen(&sha, &sha.to_uppercase(), 1), "64 lowercase hex");
    refused(&text.replacen(&sha, &sha[..63], 1), "64 lowercase hex");
    refused(&text.replacen("url = \"https://", "url = \"http://", 1), "not an https URL");
    refused(&text.replacen("platform = \"linux-arm64\"", "platform = \"linux-sparc\"", 1), "not in the pin's platforms");
    refused(&text.replacen("bin = [\"bin\"]", "bin = [\"../bin\"]", 1), "bin");
    refused(&text.replacen("bin = [\"bin\"]", "bin = []", 1), "at least one");
    refused(&text.replacen("include = [\"bin\"", "include = [\"/bin\"", 1), "include");
    refused(&text.replacen("bin = [\"bin\"]", "bin = [\"bin\"]\nskills_dir = \"../skills\"", 1), "skills_dir");
    refused(&text.replacen("size = ", &format!("size = {}\n  # ", crate::runtime::store::MAX_ARTIFACT + 1), 1), "more than the store downloads");
    refused(&text.replacen("GOROOT = \"{entry}\"", "GOROOT = \"{home}\"", 1), "brace");
    refused(&text.replacen("GOROOT = \"{entry}\"", "goroot = \"{entry}\"", 1), "variable name");
    refused(&text.replacen("size = ", "size = -", 1), "stack.lock");
}

#[test]
fn rows_must_fit_their_section() {
    let text = golden();
    refused(&text.replacen("name = \"crdb\"\n", "name = \"crdb\"\nkind = \"catalog\"\n", 1), "a service takes no kind");
    refused(&text.replacen("name = \"go\"\nkind = \"catalog\"\n", "name = \"go\"\n", 1), "kind is required");
    refused(&text.replacen("name = \"go\"\nkind = \"catalog\"\n", "name = \"go\"\nkind = \"catalog\"\ntool = \"go\"\n", 1), "tool belongs to services");
    refused(&text.replacen("name = \"go\"\nkind = \"catalog\"\n", "name = \"go\"\nkind = \"catalog\"\ngithub = \"golang/go\"\n", 1), "belong to kind = \"artifact\"");
    refused(&text.replacen("name = \"go\"\nkind = \"catalog\"\n", "name = \"go\"\nkind = \"artifact\"\n", 1), "exactly one of github and url");
    refused(&text.replacen("name = \"go\"\nkind = \"catalog\"\n", "name = \"go\"\nkind = \"artifact\"\ngithub = \"a/b\"\nurl = \"https://x/y\"\n", 1), "exactly one of github and url");
    refused(&text.replacen("name = \"go\"\n", "name = \"jq\"\n", 1), "pinned twice");
    let target = text.find("\n[[tool.target]]\nplatform = \"linux-arm64\"").unwrap();
    let mut t = text.clone();
    t.insert_str(target, "\n[[tool.target]]\nplatform = \"linux-arm64\"\nbin = [\".\"]\n\n[[tool.target.artifact]]\nrole = \"main\"\nurl = \"https://x/y\"\nsha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\nsize = 1\nformat = \"tar.gz\"\nchecksum = \"computed\"\n");
    refused(&t, "appears twice");
}

#[test]
fn a_recorded_tag_must_be_the_one_every_target_was_resolved_under() {
    let minimal = |tag: &str| {
        format!(
            "version = 4\n\n[[tool]]\nname = \"mailpit\"\nkind = \"artifact\"\ngithub = \"axllent/mailpit\"\nasset = \"mailpit-{{os}}-{{arch}}.tar.gz\"\nstrip = 0\nbin = [\".\"]\n{tag}requested = \"1.22.3\"\nresolved = \"1.22.3\"\nplatforms = [\"linux-x64\"]\n\n[[tool.target]]\nplatform = \"linux-x64\"\nbin = [\".\"]\n\n  [[tool.target.artifact]]\n  role = \"main\"\n  url = \"https://github.com/axllent/mailpit/releases/download/v1.22.3/mailpit-linux-amd64.tar.gz\"\n  sha256 = \"{}\"\n  size = 1\n  format = \"tar.gz\"\n  strip = 0\n  checksum = \"computed\"\n",
            "0".repeat(64)
        )
    };
    assert!(parse(&minimal("tag = \"v1.22.3\"\n")).is_ok());
    refused(&minimal("tag = \"v1.22.4\"\n"), "is not 1.22.3 or v1.22.3");
    refused(&minimal("tag = \"1.22.3\"\n"), "target linux-x64 is not https://github.com/axllent/mailpit/releases/download/1.22.3/");
    refused(&minimal(""), "needs its release tag");
    // Python's standalone build: recorded, and matching every target.
    let text = golden();
    assert!(text.contains("tag = \"20261201\"\n"));
    refused(&text.replacen("tag = \"20261201\"\n", "tag = \"20261207\"\n", 1), "is not python 3.13.18 from build 20261207");
    refused(&text.replacen("tag = \"20261201\"\n", "", 1), "needs its standalone build tag");
    refused(&text.replacen("name = \"go\"\nkind = \"catalog\"\n", "name = \"go\"\nkind = \"catalog\"\ntag = \"go1\"\n", 1), "only a github artifact or a python pin");
}

#[test]
fn platforms_are_listed_once_and_cover_every_target() {
    let text = golden();
    refused(&edited("platforms = [\"linux-arm64\", \"linux-x64\", \"linux-x64-baseline\", \"macos-arm64\"]", "platforms = [\"linux-arm64\", \"linux-x64\", \"macos-arm64\"]"), "not in the pin's platforms");
    refused(&edited("platforms = [\"linux-arm64\", \"linux-x64\", \"linux-x64-baseline\", \"macos-arm64\"]", "platforms = [\"linux-arm64\", \"linux-x64\", \"linux-x64\", \"linux-x64-baseline\", \"macos-arm64\"]"), "listed twice");
    refused(&edited("platforms = [\"linux-arm64\", \"linux-x64\", \"linux-x64-baseline\", \"macos-arm64\"]", "platforms = [\"beos-x64\", \"linux-arm64\", \"linux-x64\", \"linux-x64-baseline\", \"macos-arm64\"]"), "unknown platform");
    refused(&text.replacen("platforms = [", "# platforms = [", 1), "platforms are required");
}

#[test]
fn system_and_path_pins_carry_no_resolution() {
    let ok = "version = 4\n\n[[tool]]\nname = \"java\"\nkind = \"path\"\npath = \"../jdk\"\n\n[[tool]]\nname = \"ruby\"\nkind = \"system\"\n";
    let lock = parse(ok).unwrap();
    assert!(lock.tools.iter().all(|p| p.is_local() && p.targets.is_empty()));
    assert_eq!(render(&lock).unwrap(), format!("{HEADER}\n{ok}"));
    refused("version = 4\n[[tool]]\nname = \"java\"\nkind = \"path\"\n", "needs its path");
    refused("version = 4\n[[tool]]\nname = \"ruby\"\nkind = \"system\"\npath = \"/x\"\n", "path belongs");
    refused("version = 4\n[[tool]]\nname = \"ruby\"\nkind = \"system\"\nrequested = \"3\"\n", "takes no requested");
    refused("version = 4\n[[tool]]\nname = \"ruby\"\nkind = \"system\"\nplatforms = []\n", "takes no requested");
}

#[test]
fn two_artifacts_may_not_claim_one_destination() {
    let artifact = |url: &str, format: Format, name: Option<&str>, include: &[&str]| Artifact {
        role: Role::Main,
        url: url.into(),
        sha256: "0".repeat(64),
        size: 1,
        format,
        strip: 0,
        include: include.iter().map(|s| s.to_string()).collect(),
        name: name.map(String::from),
        checksum: Checksum::Computed,
    };
    let target = |artifacts| Target { platform: "linux-x64".into(), bin: vec![".".into()], skills_dir: None, env: Default::default(), artifacts };
    let a = artifact("https://x/a", Format::Bin, Some("tool"), &[]);
    let b = artifact("https://x/b", Format::Bin, Some("tool"), &[]);
    assert!(super::target(&target(vec![a.clone(), b])).unwrap_err().0.contains("two artifacts"));
    let c = artifact("https://x/c", Format::TarGz, None, &["tool"]);
    assert!(super::target(&target(vec![a.clone(), c])).unwrap_err().0.contains("where"));
    let plugins = artifact("https://x/p", Format::TarGz, None, &["tool/plugins"]);
    let a2 = artifact("https://x/a", Format::Bin, Some("tool"), &[]);
    assert!(super::target(&target(vec![a2, plugins])).unwrap_err().0.contains("where"), "tool cannot be a file and a directory");
    let d = artifact("https://x/d", Format::TarGz, None, &["bin"]);
    let e = artifact("https://x/e", Format::TarGz, None, &["bin"]);
    assert!(super::target(&target(vec![a, d, e])).is_ok(), "archives may share directories (Rust's components do)");
}

#[test]
fn templates_allow_only_the_two_placeholders() {
    assert!(template("{entry}").is_ok());
    assert!(template("{state}/cargo").is_ok());
    assert!(template("literal").is_ok());
    assert!(template("{entry}{state}").is_ok());
    for bad in ["{", "}", "{entry", "{HOME}", "${HOME}", "{{entry}}", "a\nb"] {
        assert!(template(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn strings_are_quoted_as_toml_basic_strings() {
    assert_eq!(quote("a\"b\\c\nd\u{7f}"), "\"a\\\"b\\\\c\\nd\\u007F\"");
    let s = "tab\there \u{1} é";
    let parsed: toml::Table = toml::from_str(&format!("x = {}", quote(s))).unwrap();
    assert_eq!(parsed["x"].as_str(), Some(s));
}

#[test]
fn the_lock_orders_artifacts_as_the_store_identity_does() {
    use crate::runtime::store;
    // Every variant pair: the derived order is the order of the names written.
    let formats = [Format::Bin, Format::TarGz, Format::Zip];
    let roles = [Role::Component, Role::Main, Role::Skills];
    for a in formats {
        for b in formats {
            assert_eq!(a.cmp(&b), a.as_str().cmp(b.as_str()), "{a:?} {b:?}");
        }
    }
    for a in roles {
        for b in roles {
            assert_eq!(a.cmp(&b), a.as_str().cmp(b.as_str()), "{a:?} {b:?}");
        }
    }
    // Artifacts that tie on every field before `format` or `role`, so those decide.
    let mut artifacts = Vec::new();
    for format in formats {
        for role in roles {
            for url in ["https://x/b", "https://x/a"] {
                let name = (format == Format::Bin).then(|| "tool".to_string());
                let strip = if format == Format::Bin { 0 } else { 1 };
                artifacts.push(Artifact { role, url: url.into(), sha256: "0".repeat(64), size: 1, format, strip, include: Vec::new(), name, checksum: Checksum::Upstream });
            }
        }
    }
    artifacts.reverse();
    let mut by_lock = artifacts.clone();
    by_lock.sort_by(store_order);
    let request = store::Request {
        tool: "demo".into(),
        version: "1".into(),
        platform: "linux-x64".into(),
        bin: vec![".".into()],
        skills_dir: None,
        artifacts: artifacts.iter().map(Artifact::store).collect(),
    };
    let by_store = store::Identity::of(&request).artifacts;
    assert_eq!(by_lock.iter().map(Artifact::store).collect::<Vec<_>>(), by_store);
    assert_eq!((by_store[0].format, by_store[0].role, by_store[0].url.as_str()), (Format::Bin, Role::Component, "https://x/a"));
}

#[test]
fn a_resolved_release_must_be_a_plain_store_name() {
    // `resolved` names the release's store directory: a hand-edited lock that makes it a path or
    // a template is refused when it is read, not later by the store.
    for bad in ["{{ exec(command='id') }}", "../1.4.5", "1.4/5", ".1.4.5", "1.4.5 ", "1.4.5\\u0007"] {
        refused(&edited("resolved = \"1.4.5\"", &format!("resolved = \"{bad}\"")), "is not a plain release name");
    }
}
