//! Bun's build variants in the lock: Stack's own catalog locks Bun's baseline build beside each
//! x64 platform (`runtime::catalog::tests::bun_is_a_zip_with_a_baseline_build_next_to_each_x64_platform`),
//! and dropping a platform drops its variants with it.

#[path = "support/native.rs"]
mod native;

fn project(tools: &str, platforms: &str) -> String {
    format!("[tools]\n{tools}\n[lock]\nplatforms = [{platforms}]\n")
}

#[test]
fn native_removing_the_listed_platform_drops_its_variant_and_nothing_else() {
    let bun = native::Tool::catalog("bun", "1.3.0", native::Payload::zip("bun", "#!/bin/sh\n"));
    let sb = native::Sandbox::serving(vec![bun]);
    let root = sb.work().join("app");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("stack.toml"), project("bun = \"1.3.0\"", "\"linux-x64\", \"macos-x64\"")).unwrap();
    let locked = sb.lock_covering(&["linux-x64", "linux-x64-baseline", "macos-x64", "macos-x64-baseline"], &[]);
    std::fs::write(root.join("stack.lock"), &locked).unwrap();
    // The lock covers both platforms and their baseline builds: nothing to change.
    sb.ok_at(&root, &["compile", "--json"]);
    assert_eq!(std::fs::read_to_string(root.join("stack.lock")).unwrap(), locked);

    std::fs::write(root.join("stack.toml"), project("bun = \"1.3.0\"", "\"macos-x64\"")).unwrap();
    sb.ok_at(&root, &["compile", "--json"]);
    let lock: toml::Table = std::fs::read_to_string(root.join("stack.lock")).unwrap().parse().unwrap();
    let bun = &lock["tool"][0];
    let listed: Vec<&str> = bun["platforms"].as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect();
    let built: Vec<&str> = bun["target"].as_array().unwrap().iter().map(|t| t["platform"].as_str().unwrap()).collect();
    assert_eq!((listed, built), (vec!["macos-x64", "macos-x64-baseline"], vec!["macos-x64", "macos-x64-baseline"]));
    for target in bun["target"].as_array().unwrap() {
        assert!(target["artifact"][0]["url"].as_str().unwrap().starts_with("https://fixture.invalid/"), "kept from the lock, not resolved again: {target}");
    }
    assert_eq!(sb.served(), 0, "dropping a platform downloads nothing");
    sb.assert_untouched();
}
