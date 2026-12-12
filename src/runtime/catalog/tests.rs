use super::version::{compare, Spec};
use super::*;
use crate::runtime::lock::{Artifact, Pin, Target};
use crate::runtime::resolve::tests::{defaults, Recorded};
use crate::runtime::resolve::{resolve, Wanted};

/// `name` at `requested` on the default platforms, from the recordings, with nothing left out.
fn pin(wanted: Wanted) -> Pin {
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    let r = resolve(&mut s, &wanted, &defaults()).unwrap();
    assert!(r.unsupported.is_empty(), "{:?}", r.unsupported);
    assert!(!fetch.asked("api.github.com"));
    r.pin
}

fn tool(name: &str, requested: &str) -> Pin {
    pin(Wanted::tool(name, requested))
}

fn target<'a>(pin: &'a Pin, platform: &str) -> &'a Target {
    pin.target(platform).unwrap_or_else(|| panic!("{} has no {platform} target", pin.name))
}

/// The one artifact of `pin` on `platform`, checked against its profile.
fn main_artifact<'a>(pin: &'a Pin, platform: &str, bin: &[&str]) -> &'a Artifact {
    let t = target(pin, platform);
    assert_eq!(t.bin, bin, "{} {platform}", pin.name);
    assert_eq!(t.artifacts.len(), 1, "{} {platform}", pin.name);
    assert_eq!(t.artifacts[0].role, Role::Main);
    &t.artifacts[0]
}

fn sums_line(file: &str, name: &str) -> String {
    let text = std::fs::read_to_string(crate::runtime::resolve::tests::fixtures().join(file)).unwrap();
    find_checksum(&text, name).unwrap()
}

#[test]
fn python_comes_from_python_build_standalone_install_only_builds() {
    let p = tool("python", "3.13");
    assert_eq!(p.resolved, "3.13.18");
    for (platform, triple) in [("macos-arm64", "aarch64-apple-darwin"), ("linux-x64", "x86_64-unknown-linux-gnu"), ("linux-arm64", "aarch64-unknown-linux-gnu")] {
        let a = main_artifact(&p, platform, &["bin"]);
        let name = format!("cpython-3.13.18+20261201-{triple}-install_only.tar.gz");
        assert_eq!(a.url, format!("https://github.com/astral-sh/python-build-standalone/releases/download/20261201/{name}"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 1, Checksum::Upstream));
        assert_eq!(a.sha256, sums_line("python/SHA256SUMS-20261201", &name));
        assert!(target(&p, platform).env.is_empty());
    }
    // An older patch comes from the release map.
    let old = tool("python", "3.13.16");
    assert!(main_artifact(&old, "linux-x64", &["bin"]).url.contains("/20261020/cpython-3.13.16+20261020-x86_64-unknown-linux-gnu-install_only.tar.gz"));
}

#[test]
fn the_python_release_map_is_sorted_unique_and_numeric() {
    let map = python_releases::RELEASES;
    for pair in map.windows(2) {
        assert_eq!(compare(pair[0].0, pair[1].0), std::cmp::Ordering::Less, "{pair:?}");
    }
    assert!(map.iter().all(|(v, tag)| version::numeric(v).is_some_and(|p| p.len() == 3) && tag.len() == 8));
    assert!(map.contains(&("3.13.16", "20261020")));
}

#[test]
fn uv_comes_from_its_release_with_sha256_sum() {
    let p = tool("uv", "0.12.23");
    for (platform, triple) in [("macos-arm64", "aarch64-apple-darwin"), ("linux-x64", "x86_64-unknown-linux-gnu"), ("linux-arm64", "aarch64-unknown-linux-gnu")] {
        let a = main_artifact(&p, platform, &["."]);
        assert_eq!(a.url, format!("https://github.com/astral-sh/uv/releases/download/0.12.23/uv-{triple}.tar.gz"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 1, Checksum::Upstream));
        assert_eq!(a.sha256, sums_line("uv/0.12.23/sha256.sum", &format!("uv-{triple}.tar.gz")));
    }
    // latest follows the releases/latest redirect.
    assert_eq!(tool("uv", "latest").resolved, "0.13.13");
}

#[test]
fn node_comes_from_nodejs_org_and_skips_prereleases() {
    let p = tool("node", "24");
    assert_eq!(p.resolved, "24.23.0");
    for (platform, asset) in [("macos-arm64", "darwin-arm64"), ("linux-x64", "linux-x64"), ("linux-arm64", "linux-arm64")] {
        let a = main_artifact(&p, platform, &["bin"]);
        let name = format!("node-v24.23.0-{asset}.tar.gz");
        assert_eq!(a.url, format!("https://nodejs.org/dist/v24.23.0/{name}"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 1, Checksum::Upstream));
        assert_eq!(a.sha256, sums_line("node/v24.23.0/SHASUMS256.txt", &name));
    }
    for request in [">=20 <25", "^22.4 || ^24.1", "24.x", ">= 20.0.0 < 25.0.0", "24.0 - 24.23", "v24.23.0"] {
        let pin = tool("node", request);
        assert_eq!((&pin.requested[..], &pin.resolved[..]), (request, "24.23.0"));
    }
    for bad in ["", ">=cat", "ref:main", ">=20\n<23"] {
        assert!(Recipe::Node.check_request(bad).is_err(), "{bad:?}");
    }
    assert!(Recipe::Python.check_request(">=3.12 <4").is_err());
    // The index's newest entry is a pre-release (27.0.0-alpha): latest is the newest stable.
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    assert_eq!(Recipe::Node.release(&Spec::Latest, &mut s).unwrap().version, "26.14.0");
}

#[test]
fn pnpm_uses_raw_binaries_for_9_and_10_then_archives() {
    let p = tool("pnpm", "12.26.0");
    for (platform, asset) in [("macos-arm64", "darwin-arm64"), ("linux-x64", "linux-x64"), ("linux-arm64", "linux-arm64")] {
        let a = main_artifact(&p, platform, &["."]);
        assert_eq!(a.url, format!("https://github.com/pnpm/pnpm/releases/download/v12.26.0/pnpm-{asset}.tar.gz"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 0, Checksum::Computed));
    }
    let p = tool("pnpm", "10.34.9");
    for (platform, asset) in [("macos-arm64", "macos-arm64"), ("linux-x64", "linux-x64"), ("linux-arm64", "linux-arm64")] {
        let a = main_artifact(&p, platform, &["."]);
        assert_eq!(a.url, format!("https://github.com/pnpm/pnpm/releases/download/v10.34.9/pnpm-{asset}"));
        assert_eq!((a.format, a.name.as_deref(), a.checksum), (Format::Bin, Some("pnpm"), Checksum::Computed));
    }
    let release = Release::plain("9.15.9");
    for (platform, asset) in [("linux-x64", "linux-x64"), ("linux-arm64-musl", "linuxstatic-arm64"), ("macos-arm64", "macos-arm64")] {
        let Planned::Plan(plan) = Recipe::Pnpm.plan(&release, platform).unwrap() else { panic!("{platform}") };
        let bin = &plan.downloads[0];
        assert_eq!(bin.url, format!("https://github.com/pnpm/pnpm/releases/download/v9.15.9/pnpm-{asset}"));
        assert_eq!(bin.format, Format::Bin);
    }
    let release = Release::plain("8.15.9");
    assert!(matches!(Recipe::Pnpm.plan(&release, "linux-x64").unwrap(), Planned::Unsupported(_)));
}

#[test]
fn bun_is_a_zip_with_a_baseline_build_next_to_each_x64_platform() {
    let p = tool("bun", "1.4.5");
    let platforms: Vec<&str> = p.targets.iter().map(|t| t.platform.as_str()).collect();
    assert_eq!(platforms, ["linux-arm64", "linux-x64", "linux-x64-baseline", "macos-arm64"]);
    for (platform, asset) in [("macos-arm64", "darwin-aarch64"), ("linux-x64", "linux-x64"), ("linux-x64-baseline", "linux-x64-baseline"), ("linux-arm64", "linux-aarch64")] {
        let a = main_artifact(&p, platform, &["."]);
        let name = format!("bun-{asset}.zip");
        assert_eq!(a.url, format!("https://github.com/oven-sh/bun/releases/download/bun-v1.4.5/{name}"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::Zip, 1, Checksum::Upstream));
        assert_eq!(a.sha256, sums_line("bun/bun-v1.4.5/SHASUMS256.txt", &name));
    }
    let host = |arch: &str, libc, avx2| Host { os: "linux".into(), arch: arch.into(), libc, avx2 };
    use crate::runtime::platform::Libc;
    assert_eq!(host_key("bun", &host("x64", Some(Libc::Gnu), false)), "linux-x64-baseline");
    assert_eq!(host_key("bun", &host("x64", Some(Libc::Musl), true)), "linux-x64-musl");
    assert_eq!(host_key("node", &host("x64", Some(Libc::Gnu), false)), "linux-x64");
    assert_eq!(Recipe::Bun.lock_platforms(&["linux-x64-musl".into(), "macos-arm64".into()]), ["linux-x64-musl", "linux-x64-musl-baseline", "macos-arm64"]);
}

#[test]
fn go_comes_from_go_dev_with_its_digest_and_size_and_sets_goroot() {
    let p = tool("go", "1.27");
    assert_eq!(p.resolved, "1.27.5");
    for (platform, asset) in [("macos-arm64", "darwin-arm64"), ("linux-x64", "linux-amd64"), ("linux-arm64", "linux-arm64")] {
        let a = main_artifact(&p, platform, &["bin"]);
        assert_eq!(a.url, format!("https://dl.google.com/go/go1.27.5.{asset}.tar.gz"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 1, Checksum::Upstream));
        assert_eq!(target(&p, platform).env.get("GOROOT").map(String::as_str), Some("{entry}"));
    }
    assert_eq!(main_artifact(&p, "macos-arm64", &["bin"]).sha256, "fc3e42ad253316ca380b8c79650e5949a2070035240bcba14020400eef19d2b0");
    assert_eq!(main_artifact(&p, "macos-arm64", &["bin"]).size, 68324942);
}

#[test]
fn rust_merges_the_compiler_cargo_std_and_developer_tools_without_rustup() {
    let p = tool("rust", "1.93.1");
    for (platform, triple) in [("macos-arm64", "aarch64-apple-darwin"), ("linux-x64", "x86_64-unknown-linux-gnu"), ("linux-arm64", "aarch64-unknown-linux-gnu")] {
        let t = target(&p, platform);
        assert_eq!(t.bin, ["bin"]);
        assert_eq!(t.env.get("CARGO_HOME").map(String::as_str), Some("{state}"));
        let urls: Vec<&str> = t.artifacts.iter().map(|a| a.url.as_str()).collect();
        let want: Vec<String> = ["rustc", "cargo", "rust-std", "rustfmt", "clippy"].iter().map(|c| format!("https://static.rust-lang.org/dist/2026-02-12/{c}-1.93.1-{triple}.tar.gz")).collect();
        assert_eq!(urls, want);
        for a in &t.artifacts {
            assert_eq!((a.role, a.format, a.strip, a.checksum), (Role::Component, Format::TarGz, 2, Checksum::Upstream));
            assert!(!a.include.iter().any(|i| i.contains("manifest")), "{:?}", a.include);
        }
    }
    assert_eq!(target(&p, "macos-arm64").artifacts[0].sha256, "3c9d8480d8f3fca5163327a1455b260ecd321821dba4ba968d60e373906271d4");
}

#[test]
fn jq_is_a_raw_executable_named_jq() {
    let p = tool("jq", "1.8.2");
    for (platform, asset) in [("macos-arm64", "macos-arm64"), ("linux-x64", "linux-amd64"), ("linux-arm64", "linux-arm64")] {
        let a = main_artifact(&p, platform, &["."]);
        assert_eq!(a.url, format!("https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-{asset}"));
        assert_eq!((a.format, a.name.as_deref(), a.strip, a.checksum), (Format::Bin, Some("jq"), 0, Checksum::Upstream));
        assert_eq!(a.sha256, sums_line("jq/jq-1.8.2/sha256sum.txt", &format!("jq-{asset}")));
    }
}

#[test]
fn fnox_takes_digests_and_sizes_from_its_attestation_and_ships_no_skills_yet() {
    let p = tool("fnox", "1.39.0");
    for (platform, triple, sha) in [
        ("macos-arm64", "aarch64-apple-darwin", "5604196e7a0aafb949251be1ae088bf0bb524edbfb45748d1be0cbc46e98b8f5"),
        ("linux-x64", "x86_64-unknown-linux-gnu", "0a623ed38907b9cb633d07593b4d19a4ba741a6a50d226eb243bd16f2f5ba81b"),
        ("linux-arm64", "aarch64-unknown-linux-gnu", "491bc3630b704691dd3076e8e4b84a8ee5c6062d6068b88ce49289e3093ca121"),
    ] {
        let a = main_artifact(&p, platform, &["."]);
        assert_eq!(a.url, format!("https://github.com/jdx/fnox/releases/download/v1.39.0/fnox-{triple}.tar.gz"));
        assert_eq!((a.format, a.strip, a.checksum, a.sha256.as_str()), (Format::TarGz, 0, Checksum::Upstream, sha));
        assert_eq!(target(&p, platform).skills_dir, None);
    }
    assert_eq!(target(&p, "macos-arm64").artifacts[0].size, 22341326);
}

#[test]
fn an_fnox_attestation_for_another_release_or_asset_url_is_refused() {
    let text = std::fs::read_to_string(crate::runtime::resolve::tests::fixtures().join("fnox/v1.39.0/release-attestation.sigstore.json")).unwrap();
    assert!(github::parse_fnox_attestation(&text, "1.39.0").is_ok());
    assert!(github::parse_fnox_attestation(&text, "1.40.0").unwrap_err().contains("not for fnox 1.40.0"));
    let bundle: serde_json::Value = serde_json::from_str(&text).unwrap();
    let payload = base64_decode(bundle["dsseEnvelope"]["payload"].as_str().unwrap()).unwrap();
    let tampered = String::from_utf8(payload).unwrap().replace("releases/download/v1.39.0/fnox-aarch64-apple-darwin", "releases/download/v1.39.0/../evil");
    let mut bundle = bundle;
    bundle["dsseEnvelope"]["payload"] = serde_json::Value::String(base64_encode(tampered.as_bytes()));
    assert!(github::parse_fnox_attestation(&bundle.to_string(), "1.39.0").unwrap_err().contains("release download URL"));
}

fn base64_encode(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            out.push(if i <= chunk.len() { A[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

#[test]
fn base64_round_trips_and_refuses_other_alphabets() {
    for text in ["", "f", "fo", "foo", "foob", "fooba", "foobar"] {
        assert_eq!(base64_decode(&base64_encode(text.as_bytes())).unwrap(), text.as_bytes());
    }
    assert_eq!(base64_decode("-_8"), None);
    assert_eq!(base64_decode("Z"), None);
}

#[test]
fn nats_server_resolves_a_prefix_from_git_tags_without_release_candidates() {
    let p = pin(Wanted::service("nats", "nats-server", "2.15"));
    assert_eq!((p.resolved.as_str(), p.tool.as_deref(), p.kind), ("2.15.3", Some("nats-server"), None));
    for (platform, asset) in [("macos-arm64", "darwin-arm64"), ("linux-x64", "linux-amd64"), ("linux-arm64", "linux-arm64")] {
        let a = main_artifact(&p, platform, &["."]);
        let name = format!("nats-server-v2.15.3-{asset}.tar.gz");
        assert_eq!(a.url, format!("https://github.com/nats-io/nats-server/releases/download/v2.15.3/{name}"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 1, Checksum::Upstream));
        assert_eq!(a.sha256, sums_line("nats-server/v2.15.3/SHA256SUMS", &name));
    }
}

#[test]
fn spicedb_comes_from_checksums_txt() {
    let p = pin(Wanted::service("authz", "spicedb", "1.57.1"));
    for (platform, asset) in [("macos-arm64", "darwin_arm64"), ("linux-x64", "linux_amd64"), ("linux-arm64", "linux_arm64")] {
        let a = main_artifact(&p, platform, &["."]);
        let name = format!("spicedb_1.57.1_{asset}.tar.gz");
        assert_eq!(a.url, format!("https://github.com/authzed/spicedb/releases/download/v1.57.1/{name}"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 0, Checksum::Upstream));
        assert_eq!(a.sha256, sums_line("spicedb/v1.57.1/checksums.txt", &name));
    }
}

#[test]
fn cockroach_resolves_production_releases_and_reads_per_file_checksums() {
    let p = pin(Wanted::service("crdb", "cockroach", "25.4"));
    assert_eq!(p.resolved, "25.4.16");
    for (platform, asset) in [("macos-arm64", "darwin-11.0-arm64"), ("linux-x64", "linux-amd64"), ("linux-arm64", "linux-arm64")] {
        let a = main_artifact(&p, platform, &["."]);
        let name = format!("cockroach-v25.4.16.{asset}.tgz");
        assert_eq!(a.url, format!("https://binaries.cockroachdb.com/{name}"));
        assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 1, Checksum::Upstream));
        assert_eq!(a.sha256, sums_line(&format!("cockroach/{name}.sha256sum"), &name));
    }
    let text = std::fs::read_to_string(crate::runtime::resolve::tests::fixtures().join("cockroach/releases.yml")).unwrap();
    let versions = upstream::cockroach_versions(&text);
    assert_eq!(versions, ["25.4.15", "26.2.6", "25.4.16"], "no alpha, withdrawn or Cloud-only release");
    let musl = Recipe::Cockroach.plan(&Release::plain("25.4.16"), "linux-x64-musl").unwrap();
    assert!(matches!(musl, Planned::Unsupported(why) if why.contains("glibc")));
}

#[test]
fn checksum_files_are_read_strictly() {
    let d = "a".repeat(64);
    let file = "foo.tar.gz";
    assert_eq!(find_checksum(&format!("{d}  {file}\n"), file), Ok(d.clone()));
    assert_eq!(find_checksum(&format!("{d} *{file}\r\n"), file), Ok(d.clone()));
    assert_eq!(find_checksum(&format!("{}  {file}\n", d.to_uppercase()), file), Ok(d.clone()));
    // Lines for other files, decoys among them, are not looked at.
    let decoys = format!("{}  {file}.sig\n{}  dist/{file}\n{}  x{file}\nnot a line\n{d}  {file}\n", "b".repeat(64), "c".repeat(64), "e".repeat(64));
    assert_eq!(find_checksum(&decoys, file), Ok(d.clone()));
    assert_eq!(find_checksum(&format!("{d}  {file}.sig\n"), file), Err(ChecksumError::Missing));
    assert_eq!(find_checksum("", file), Err(ChecksumError::Missing));
    assert_eq!(find_checksum(&format!("{d}  {file}\n{d}  {file}\n"), file), Err(ChecksumError::Duplicate));
    assert_eq!(find_checksum(&format!("{d}  {file}\n{}  {file}\n", "b".repeat(64)), file), Err(ChecksumError::Duplicate));
    assert_eq!(find_checksum(&format!("{}  {file}\n", "a".repeat(63)), file), Err(ChecksumError::Length(63)));
    assert_eq!(find_checksum(&format!("{}  {file}\n", "a".repeat(128)), file), Err(ChecksumError::Length(128)));
    assert_eq!(find_checksum(&format!("{}  {file}\n", "g".repeat(64)), file), Err(ChecksumError::NotHex));
    // A file literally named `*foo.tar.gz` (text mode) is another file, and so is one whose name
    // has leading or trailing whitespace.
    assert_eq!(find_checksum(&format!("{d}  *{file}\n"), file), Err(ChecksumError::Missing));
    assert_eq!(find_checksum(&format!("{d}  *{file}\n"), &format!("*{file}")), Ok(d.clone()));
    assert_eq!(find_checksum(&format!("{d}   {file}\n"), file), Err(ChecksumError::Missing));
    assert_eq!(find_checksum(&format!("{d}  {file} \n"), file), Err(ChecksumError::Missing));
    assert_eq!(find_checksum(&format!("{d} * {file}\n"), file), Err(ChecksumError::Missing));
    assert_eq!(find_checksum(&format!("{d}\t{file}\n"), file), Err(ChecksumError::Missing));
    assert_eq!(find_checksum(&format!("{d} {file}\n"), file), Err(ChecksumError::Missing));
    assert_eq!(find_checksum(&format!("{d}  {file}"), file), Ok(d.clone()), "no final newline");
}

#[test]
fn version_requests_pick_exact_names_then_the_newest_stable_match() {
    let versions = ["1.9.0", "1.10.0", "1.10.2", "1.11.0-rc.1", "2.0.0", "1.10"];
    let pick = |s: &str| Spec::parse(s).unwrap().pick(versions.iter().copied()).map(String::from);
    assert_eq!(pick("latest").as_deref(), Some("2.0.0"));
    assert_eq!(pick("1").as_deref(), Some("1.10.2"));
    assert_eq!(pick("1.10").as_deref(), Some("1.10.2"), "two components are a prefix, as Go's 1.20 means 1.20.x");
    assert_eq!(pick("1.9").as_deref(), Some("1.9.0"));
    assert_eq!(pick("1.11.0-rc.1").as_deref(), Some("1.11.0-rc.1"));
    assert_eq!(pick("1.10.2").as_deref(), Some("1.10.2"));
    assert_eq!(pick("1.10.9"), None, "three components name exactly one release");
    assert_eq!(pick("1.11"), None, "a pre-release never answers a prefix");
    assert_eq!(pick("3"), None);
    for bad in ["", "prefix:3.13", "ref:main", "sub-1:latest", "v1.2", ">=1.2", "1.2 3", "system"] {
        assert!(Spec::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(Spec::parse("3.13.16").unwrap().exact(3), Some("3.13.16"));
    assert_eq!(Spec::parse("3.13").unwrap().exact(3), None);
    assert_eq!(Spec::parse("1.2.0-rc1").unwrap().exact(3), Some("1.2.0-rc1"));
}

#[test]
fn platforms_outside_macos_and_linux_on_x64_and_arm64_are_unsupported() {
    for ok in ["macos-arm64", "macos-x64", "linux-x64", "linux-arm64", "linux-x64-musl", "linux-arm64-musl", "linux-x64-baseline", "linux-x64-musl-baseline"] {
        assert!(Platform::parse(ok).is_ok(), "{ok}");
    }
    for bad in ["windows-x64", "linux-riscv64", "macos-arm64-musl", "linux-arm64-baseline", "linux", "linux-x64-gnu"] {
        assert!(Platform::parse(bad).is_err(), "{bad}");
    }
    assert_eq!(Platform::parse("linux-arm64-musl").unwrap().triple(), "aarch64-unknown-linux-musl");
    // Only Bun has baseline builds.
    let jq = Recipe::Jq.plan(&Release::plain("1.8.2"), "linux-x64-baseline").unwrap();
    assert!(matches!(jq, Planned::Unsupported(_)));
}

#[test]
fn tags_are_read_from_a_ref_advertisement() {
    let text = std::fs::read_to_string(crate::runtime::resolve::tests::fixtures().join("nats-server/info-refs.txt")).unwrap();
    let tags = github::tags(&text);
    assert!(tags.contains(&"v2.15.3".to_string()) && tags.contains(&"v2.15.0-RC.1".to_string()));
    assert!(!tags.iter().any(|t| t.ends_with("^{}") || t.starts_with("refs/")));
    assert_eq!(tags.iter().filter(|t| *t == "v2.15.0").count(), 1);
}

#[test]
fn rust_component_urls_must_be_on_the_distribution_server_under_their_own_name() {
    let file = "rustc-1.93.1-aarch64-apple-darwin.tar.gz";
    assert!(upstream::rust_dist_url(&format!("https://static.rust-lang.org/dist/2026-02-12/{file}"), file));
    for bad in [
        format!("https://static.rust-lang.org.evil.example/dist/2026-02-12/{file}"),
        format!("http://static.rust-lang.org/dist/2026-02-12/{file}"),
        format!("https://static.rust-lang.org:8443/dist/2026-02-12/{file}"),
        format!("https://user@static.rust-lang.org/dist/2026-02-12/{file}"),
        format!("https://static.rust-lang.org/dist/2026-02-12/evil.tar.gz?x=/{file}"),
        format!("https://static.rust-lang.org/dist/2026-02-12/evil.tar.gz#/{file}"),
        format!("https://static.rust-lang.org/other/2026-02-12/{file}"),
        format!("https://static.rust-lang.org/dist/latest/{file}"),
        format!("https://static.rust-lang.org/dist/2026-02-12/x/{file}"),
        format!("https://static.rust-lang.org/dist/2026-02-12/x{file}"),
    ] {
        assert!(!upstream::rust_dist_url(&bad, file), "{bad}");
    }
}

#[test]
fn a_github_latest_that_is_a_prerelease_falls_back_to_the_newest_stable_tag() {
    let fetch = Recorded::load().location("https://github.com/nats-io/nats-server/releases/latest", "https://github.com/nats-io/nats-server/releases/tag/v2.15.0-RC.2");
    let mut s = Session::new(&fetch);
    assert_eq!(github::version(Recipe::Nats, &Spec::Latest, &mut s).unwrap(), "2.15.3");
    assert!(fetch.asked("info/refs"));
}

#[test]
fn every_name_finds_its_recipe() {
    for name in NAMES {
        assert_eq!(find(name).map(Recipe::name), Some(name));
    }
    assert_eq!(find("redis"), None, "the redis preset runs valkey");
    let services: Vec<&str> = NAMES.iter().copied().filter(|n| find(n).unwrap().is_service()).collect();
    assert_eq!(services, ["cockroach", "mailpit", "meilisearch", "nats-server", "postgres", "qdrant", "spicedb", "temporal", "valkey"]);
}

// ---- stack-binaries: postgres and valkey ----

const BINARIES: &str = "https://github.com/usharma123/stack-binaries";

/// Resolves `wanted` on `platforms` from the recordings, with what each request asked.
fn binaries(wanted: Wanted, platforms: &[&str], fetch: &Recorded) -> Result<crate::runtime::resolve::Resolved, crate::runtime::resolve::Error> {
    let mut s = Session::new(fetch);
    let platforms: Vec<String> = platforms.iter().map(|p| p.to_string()).collect();
    resolve(&mut s, &wanted, &platforms)
}

fn never_asks_latest(fetch: &Recorded) {
    assert!(!fetch.asked("releases/latest"), "stack-binaries releases several tools: {:?}", fetch.log.borrow());
    assert!(!fetch.asked("api.github.com"));
}

#[test]
fn postgres_comes_from_stack_binaries_tags_with_a_sha256_beside_each_asset() {
    for requested in ["17", "latest", "17.12"] {
        let fetch = Recorded::load();
        let p = binaries(Wanted::service("db", "postgres", requested), &["macos-arm64", "linux-x64", "linux-arm64"], &fetch).unwrap().pin;
        assert_eq!((p.resolved.as_str(), p.tool.as_deref(), p.kind), ("17.12", Some("postgres"), None), "{requested}");
        assert!(fetch.asked("stack-binaries.git/info/refs"), "{requested}: even an exact version is checked against the tags");
        never_asks_latest(&fetch);
        for platform in ["macos-arm64", "linux-x64", "linux-arm64"] {
            let a = main_artifact(&p, platform, &["bin"]);
            let name = format!("postgresql-17.12-{platform}.tar.gz");
            assert_eq!(a.url, format!("{BINARIES}/releases/download/postgres-17.12/{name}"));
            assert_eq!((a.format, a.strip, a.checksum, a.name.as_deref()), (Format::TarGz, 1, Checksum::Upstream, None));
            assert!(a.include.is_empty(), "the whole tree is kept: lib/, share/licenses/");
            assert_eq!(a.sha256, sums_line(&format!("stack-binaries/postgres-17.12/{name}.sha256"), &name));
        }
    }
    assert_eq!(target(&pin(Wanted::service("db", "postgres", "17")), "macos-arm64").artifacts[0].size, 28679536);
}

#[test]
fn a_postgres_release_stack_binaries_does_not_publish_fails() {
    for requested in ["17.6", "16", "17.1", "18"] {
        let fetch = Recorded::load();
        let e = binaries(Wanted::service("db", "postgres", requested), &["linux-x64"], &fetch).unwrap_err();
        assert!(matches!(&e, crate::runtime::resolve::Error::Version { tool, .. } if tool == "postgres"), "{requested}: {e:?}");
        assert!(!fetch.asked("releases/download"), "{requested}: nothing planned");
    }
}

#[test]
fn valkey_answers_latest_7_and_8_with_the_newest_8_1_release() {
    for requested in ["latest", "7", "8", "8.1.12"] {
        let fetch = Recorded::load();
        let p = binaries(Wanted::service("cache", "valkey", requested), &["macos-arm64", "linux-x64", "linux-arm64"], &fetch).unwrap().pin;
        assert_eq!((p.resolved.as_str(), p.requested.as_str(), p.tool.as_deref()), ("8.1.12", requested, Some("valkey")), "not 9.0.1 nor 8.0.6");
        never_asks_latest(&fetch);
        for platform in ["macos-arm64", "linux-x64", "linux-arm64"] {
            let a = main_artifact(&p, platform, &["bin"]);
            let name = format!("valkey-8.1.12-{platform}.tar.gz");
            assert_eq!(a.url, format!("{BINARIES}/releases/download/valkey-8.1.12/{name}"));
            assert_eq!((a.format, a.strip, a.checksum), (Format::TarGz, 1, Checksum::Upstream));
            assert!(a.include.is_empty(), "the redis-* symlinks and share/licenses/ are kept");
            assert_eq!(a.sha256, sums_line(&format!("stack-binaries/valkey-8.1.12/{name}.sha256"), &name));
        }
    }
    // An exact release (a pin) means itself, when it is published; nothing else is a request.
    let fetch = Recorded::load();
    let mut s = Session::new(&fetch);
    assert_eq!(Recipe::Valkey.pinned("8.1.11", None, &mut s).unwrap().version, "8.1.11");
    for refused in ["8.1.13", "8.1", "7.2", "9", "6"] {
        let e = binaries(Wanted::service("cache", "valkey", refused), &["linux-x64"], &Recorded::load()).unwrap_err();
        assert!(matches!(e, crate::runtime::resolve::Error::Version { .. }), "{refused}: {e:?}");
    }
}

#[test]
fn stack_binaries_has_no_musl_build_and_intel_macos_is_a_miss_until_published() {
    for (recipe, version) in [(Recipe::Postgres, "17.12"), (Recipe::Valkey, "8.1.12")] {
        for musl in ["linux-x64-musl", "linux-arm64-musl"] {
            let planned = recipe.plan(&Release::plain(version), musl).unwrap();
            assert!(matches!(&planned, Planned::Unsupported(why) if why.contains("glibc")), "{planned:?}");
        }
    }
    // Intel macOS is planned at its URL, so a later build needs no change, and is a miss today.
    let asset = format!("{BINARIES}/releases/download/postgres-17.12/postgresql-17.12-macos-x64.tar.gz");
    let fetch = Recorded::load().missing(&format!("{asset}.sha256")).missing(&asset);
    let r = binaries(Wanted::service("db", "postgres", "17"), &["macos-x64", "linux-x64"], &fetch).unwrap();
    assert_eq!(r.pin.targets.iter().map(|t| t.platform.as_str()).collect::<Vec<_>>(), ["linux-x64"]);
    assert_eq!(r.unsupported.len(), 1);
    assert_eq!(r.unsupported[0].platform, "macos-x64");
}

#[test]
fn stack_binaries_naming_is_one_function() {
    assert_eq!(binaries::naming(Recipe::Postgres, "17.12", "linux-arm64"), ("postgres-17.12".to_string(), "postgresql-17.12-linux-arm64.tar.gz".to_string()));
    assert_eq!(binaries::naming(Recipe::Valkey, "8.1.12", "macos-arm64"), ("valkey-8.1.12".to_string(), "valkey-8.1.12-macos-arm64.tar.gz".to_string()));
}

#[test]
fn generic_declarations_are_checked_before_any_request() {
    use crate::runtime::lock::ArtifactSpec;
    let gh = |asset: &str| ArtifactSpec { github: Some("o/r".into()), asset: Some(asset.into()), ..Default::default() };
    assert!(generic::validate("t", &gh("t-{os}-{arch}.tar.gz")).is_ok());
    assert!(generic::validate("t", &gh("t-{platform}.tar.gz")).is_err(), "unknown placeholder");
    assert!(generic::validate("t", &gh("t.tar.xz")).is_err(), "a format Stack does not unpack");
    assert!(generic::validate("t", &gh("dir/t")).is_err());
    assert!(generic::validate("t", &gh("t#x.tar.gz")).is_err(), "a fragment would be dropped from the request");
    assert!(generic::validate("t", &gh("t?x.tar.gz")).is_err());
    assert!(generic::validate("t", &gh("t\u{7}.tar.gz")).is_err());
    assert!(generic::validate("t", &ArtifactSpec { url: Some("https://x/t#frag".into()), ..Default::default() }).is_err());
    assert!(generic::validate("t", &ArtifactSpec { url: Some("https://u@x/t".into()), ..Default::default() }).is_err());
    assert_eq!(generic::release_url("o/r", "v1.0", "t %25.tar.gz"), "https://github.com/o/r/releases/download/v1.0/t%20%2525.tar.gz");
    assert!(generic::validate("t", &ArtifactSpec { github: Some("o".into()), asset: Some("t".into()), ..Default::default() }).is_err());
    assert!(generic::validate("t", &ArtifactSpec { github: Some("o/r".into()), ..Default::default() }).is_err(), "github needs an asset");
    assert!(generic::validate("t", &ArtifactSpec { url: Some("http://x/t".into()), ..Default::default() }).is_err());
    assert!(generic::validate("t", &ArtifactSpec { url: Some("https://x/t".into()), github: Some("o/r".into()), ..Default::default() }).is_err());
    assert!(generic::validate("t", &ArtifactSpec { url: Some("https://x/t".into()), bin: vec!["../x".into()], ..Default::default() }).is_err());
}

#[test]
fn only_tags_of_a_release_shape_count_and_other_requests_are_refused_unasked() {
    let url = format!("{BINARIES}.git/info/refs?service=git-upload-pack");
    let mut refs = std::fs::read_to_string(crate::runtime::resolve::tests::fixtures().join("stack-binaries/info-refs.txt")).unwrap();
    for decoy in ["postgres-17.12.1", "postgres-17.99.0", "postgres-17", "valkey-8.1.12.1", "valkey-8.1.99-rc1", "valkey-8.1"] {
        refs.push_str(&format!("0040{} refs/tags/{decoy}\n", "a".repeat(40)));
    }
    for (tool, requested, resolved) in [("postgres", "17", "17.12"), ("postgres", "latest", "17.12"), ("valkey", "latest", "8.1.12"), ("valkey", "7", "8.1.12"), ("valkey", "8", "8.1.12")] {
        let fetch = Recorded::load().body(&url, &refs);
        let r = binaries(Wanted::service("s", tool, requested), &["linux-x64"], &fetch).unwrap();
        assert_eq!(r.pin.resolved, resolved, "{tool} {requested}");
    }
    // Requests of another shape are refused before anything is asked.
    for (tool, requested) in [("postgres", "18beta1"), ("postgres", "17.12.1"), ("postgres", "17.12.0"), ("valkey", "8.1.12.1"), ("valkey", "8.1"), ("valkey", "9.0.1"), ("valkey", "8.0.6"), ("valkey", "8.1.12-rc1")] {
        let offline = Recorded::offline();
        let e = binaries(Wanted::service("s", tool, requested), &["linux-x64"], &offline).unwrap_err();
        assert!(matches!(&e, crate::runtime::resolve::Error::Version { .. }), "{tool} {requested}: {e:?}");
        assert!(offline.log.borrow().is_empty(), "{tool} {requested}: {:?}", offline.log.borrow());
    }
}

#[test]
fn single_binary_services_lock_each_release_asset_and_its_digest_source() {
    let fetch = Recorded::load();
    let mut session = Session::new(&fetch);
    let mut platforms = defaults();
    platforms.extend(["macos-x64".into(), "linux-x64-musl".into(), "linux-arm64-musl".into()]);
    for (recipe, version, sample, checksum) in [
        (Recipe::Mailpit, "1.35.0", "mailpit-linux-amd64.tar.gz", Checksum::Computed),
        (Recipe::Meilisearch, "1.60.1", "meilisearch-linux-amd64", Checksum::Computed),
        (Recipe::Qdrant, "1.20.3", "qdrant-x86_64-unknown-linux-musl.tar.gz", Checksum::Computed),
        (Recipe::Temporal, "1.10.2", "temporal_cli_1.10.2_linux_amd64.tar.gz", Checksum::Upstream),
    ] {
        let out = resolve(&mut session, &Wanted::service("svc", recipe.name(), "latest"), &platforms).unwrap();
        let mut pin = out.pin;
        assert_eq!(pin.resolved, version);
        check_pin(&pin).unwrap();
        let raw = recipe == Recipe::Meilisearch;
        assert_eq!(out.unsupported.len(), if raw { 2 } else { 0 });
        for key in &platforms {
            if raw && key.ends_with("-musl") {
                assert!(pin.target(key).is_none());
                continue;
            }
            let a = main_artifact(&pin, key, &["."]);
            assert_eq!((a.strip, a.checksum), (0, checksum));
            assert_eq!(a.format, if raw { Format::Bin } else { Format::TarGz });
            assert_eq!(a.name.as_deref(), raw.then_some("meilisearch"));
            assert!(a.size > 0 && a.sha256.len() == 64);
            if key == "linux-x64" {
                assert!(a.url.ends_with(&format!("/v{version}/{sample}")), "{}", a.url);
            }
        }
        pin.targets[0].artifacts[0].url = "https://example.invalid/another-release".into();
        assert!(check_pin(&pin).is_err());
    }
    assert!(!fetch.asked("api.github.com"));
}

#[test]
fn only_supported_releases_answer_service_requests() {
    for (recipe, first, too_old) in [
        (Recipe::Mailpit, "1.27.6", "1.27.5"),
        (Recipe::Meilisearch, "1.0.0", "0.30.1"),
        (Recipe::Qdrant, "1.8.0", "1.7.4"),
        (Recipe::Temporal, "1.8.0", "1.7.2"),
    ] {
        for request in ["latest", "1", first.rsplit_once('.').unwrap().0, first] {
            recipe.check_service_version(request, None).unwrap();
            recipe.check_service_version(request, Some(first)).unwrap();
        }
        for invalid in [too_old, "v1.27.5", "1.27.6-rc.1", "2.1.0+meta", "2.3.4.5", "01.30.0", "0"] {
            assert!(recipe.check_service_version(invalid, None).is_err(), "{recipe:?} {invalid}");
            assert!(recipe.check_service_version("latest", Some(invalid)).is_err(), "{recipe:?} {invalid}");
        }
        assert!(recipe.check_service_version("latest", Some("1.28")).is_err());
        assert!(recipe.check_service_version("2", Some(first)).is_err());
    }
}
