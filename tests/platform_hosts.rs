//! The keys a machine is named by, and the `[lock]` policy that lists it (`runtime::policy::Policy`,
//! which the compile uses). The machines here are SIMULATED (`Host` values); no Alpine or
//! non-AVX2 machine runs these tests. The compile takes this machine as it is, so locked
//! operations on a simulated one are covered by `runtime::compile`'s unit tests.

use stack::runtime::platform::{Host, Libc};
use stack::runtime::policy::Policy;

fn host(os: &str, arch: &str, libc: Option<Libc>, avx2: bool) -> Host {
    Host { os: os.into(), arch: arch.into(), libc, avx2 }
}

fn glibc(avx2: bool) -> Host {
    host("linux", "x64", Some(Libc::Gnu), avx2)
}

fn alpine(avx2: bool) -> Host {
    host("linux", "x64", Some(Libc::Musl), avx2)
}

/// The keys Stack's own catalog locks a machine's builds under (`catalog::host_key`): Bun's
/// build variant, and the machine's platform for every other tool.
#[test]
fn native_each_simulated_machine_names_bun_by_its_build_variant_and_other_tools_by_its_platform() {
    for (machine, bun_key, key) in [
        (glibc(true), "linux-x64", "linux-x64"),
        (glibc(false), "linux-x64-baseline", "linux-x64"),
        (alpine(true), "linux-x64-musl", "linux-x64-musl"),
        (alpine(false), "linux-x64-musl-baseline", "linux-x64-musl"),
        (host("macos", "x64", None, false), "macos-x64-baseline", "macos-x64"),
        (host("macos", "arm64", None, false), "macos-arm64", "macos-arm64"),
        (host("linux", "arm64", Some(Libc::Musl), false), "linux-arm64-musl", "linux-arm64-musl"),
    ] {
        assert_eq!((machine.bun_key(), machine.name()), (bun_key.to_string(), key.to_string()), "{machine:?}");
    }
}

#[test]
fn current_names_the_simulated_machine_by_its_platform() {
    // The compile takes this machine as it is, so the simulated one is given to the policy alone.
    let settings = stack::manifest::LockSettings { platforms: Some(vec!["current".into()]), artifacts: Some("required".into()) };
    let policy = Policy::from_settings_on(&settings, &alpine(true)).unwrap();
    assert_eq!(policy.platforms, ["linux-x64-musl"]);
    policy.check_host(&alpine(true)).unwrap();
}

#[test]
fn required_policies_list_machines_by_the_keys_they_need() {
    use stack::manifest::LockSettings;
    let policy = |platforms: &[&str]| {
        Policy::from_settings(&LockSettings { platforms: Some(platforms.iter().map(|p| p.to_string()).collect()), artifacts: Some("required".into()) }).unwrap()
    };
    let listed = |p: &Policy, machine: &Host| p.check_host(machine).is_ok();
    assert!(listed(&policy(&["linux-x64"]), &alpine(true)));
    assert!(listed(&policy(&["linux-x64"]), &glibc(false)));
    assert!(listed(&policy(&["linux-x64-musl"]), &alpine(true)));
    assert!(listed(&policy(&["linux-x64-musl-baseline"]), &alpine(false)));
    assert!(listed(&policy(&["linux-arm64"]), &host("linux", "arm64", Some(Libc::Musl), false)));
    assert!(!listed(&policy(&["linux-x64-musl"]), &glibc(true)));
    assert!(!listed(&policy(&["linux-x64-baseline"]), &alpine(true)));
    assert!(!listed(&policy(&["linux-arm64"]), &alpine(true)));
    assert!(!listed(&policy(&["macos-x64"]), &host("macos", "arm64", None, false)));
    // A Linux of unknown C library is listed by its OS and architecture; coverage decides.
    assert!(listed(&policy(&["linux-x64-musl"]), &host("linux", "x64", Some(Libc::Undetected), true)));
    let e = policy(&["linux-x64-musl"]).check_host(&glibc(true)).unwrap_err();
    assert!(e.message.contains("linux-x64 is not in [lock] platforms (linux-x64-musl)"), "{e:?}");
}
