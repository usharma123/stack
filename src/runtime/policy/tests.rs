use super::*;
use crate::manifest::LockSettings;

#[test]
fn policy_defaults_to_the_release_matrix_and_validates_names() {
    let p = Policy::from_settings_on(&LockSettings::default(), &Host::current()).unwrap();
    assert_eq!(p.platforms, DEFAULT_PLATFORMS);
    assert!(!p.required());
    let p = Policy::from_settings_on(&LockSettings { platforms: Some(vec!["current".into(), "linux-x64".into(), "linux-x64".into()]), artifacts: Some("required".into()) }, &Host::current()).unwrap();
    assert!(p.required());
    assert_eq!(p.platforms[0], Host::current().name());
    assert_eq!(p.platforms.iter().filter(|x| *x == "linux-x64").count(), 1);
    for bad in [
        LockSettings { platforms: Some(vec!["macos-aarch64".into()]), artifacts: None },
        LockSettings { platforms: Some(vec![]), artifacts: None },
        LockSettings { platforms: None, artifacts: Some("strict".into()) },
    ] {
        assert_eq!(Policy::from_settings_on(&bad, &Host::current()).unwrap_err().code, "manifest_invalid");
    }
}

#[test]
fn required_policies_refuse_an_unlisted_runtime_platform_and_best_effort_ones_never_do() {
    let required = Policy::from_settings_on(&LockSettings { platforms: Some(vec!["linux-x64".into()]), artifacts: Some("required".into()) }, &Host::current()).unwrap();
    required.check_platform("linux-x64").unwrap();
    let e = required.check_platform("macos-arm64").unwrap_err();
    assert_eq!(e.code, "artifact_unlocked");
    assert!(e.message.contains("macos-arm64") && e.message.contains("linux-x64"), "{e:?}");
    assert_eq!(e.details, vec![json!({ "platform": "macos-arm64", "state": "unlisted", "platforms": ["linux-x64"] })]);
    let best_effort = Policy::from_settings_on(&LockSettings { platforms: Some(vec!["linux-x64".into()]), artifacts: None }, &Host::current()).unwrap();
    best_effort.check_platform("macos-arm64").unwrap();
    let current = Policy::from_settings_on(&LockSettings { platforms: Some(vec!["current".into()]), artifacts: Some("required".into()) }, &Host::current()).unwrap();
    current.check_host(&Host::current()).unwrap();
}

#[test]
fn bun_variants_are_covered_by_unqualified_platforms_only() {
    assert_eq!(bun_variants("linux-x64"), ["linux-x64-baseline", "linux-x64-musl", "linux-x64-musl-baseline"]);
    assert_eq!(bun_variants("linux-arm64"), ["linux-arm64-musl"]);
    assert_eq!(bun_variants("macos-x64"), ["macos-x64-baseline"]);
    assert!(bun_variants("macos-arm64").is_empty());
    assert!(bun_variants("linux-x64-musl").is_empty());
}
