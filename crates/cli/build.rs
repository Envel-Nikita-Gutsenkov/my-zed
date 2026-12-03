#![allow(clippy::disallowed_methods, reason = "build scripts are exempt")]
use std::process::Command;

fn main() {
    if std::env::var("ZED_UPDATE_EXPLANATION").is_ok() {
        println!(r#"cargo:rustc-cfg=feature="no-bundled-uninstall""#);
    }

    if cfg!(target_os = "macos") {
        println!("cargo:rustc-env=MACOSX_DEPLOYMENT_TARGET=12.0");
    }

    // Populate git sha environment variable if git is available
    println!("cargo:rerun-if-changed=../../.git/logs/HEAD");
    if let Some(output) = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
    {
        let git_sha = String::from_utf8_lossy(&output.stdout);
        let git_sha = git_sha.trim();

        println!("cargo:rustc-env=ZED_COMMIT_SHA={git_sha}");
    }
    if let Some(build_identifier) = option_env!("GITHUB_RUN_NUMBER") {
        println!("cargo:rustc-env=ZED_BUILD_ID={build_identifier}");
    }

    // `--version` reads `RELEASE_VERSION`, which only the release workflow and
    // `script/bundle-linux` set. Derive it from the checkout so a plain
    // `cargo run`/`cargo build` does not report an empty version.
    println!("cargo:rerun-if-env-changed=RELEASE_VERSION");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs/tags");
    println!("cargo:rerun-if-changed=../../.git/packed-refs");
    if let Some(version) = release_version() {
        println!("cargo:rustc-env=RELEASE_VERSION={version}");
    }

    #[cfg(all(windows, feature = "cli"))]
    {
        println!("cargo:rerun-if-env-changed=RELEASE_CHANNEL");
        println!("cargo:rerun-if-env-changed=GITHUB_RUN_NUMBER");

        windows_resources::compile(false).expect("failed to compile Windows resources");
    }
}

/// Returns the version string of this build, e.g. `1.31.0-my.43`.
///
/// Prefers the environment of a real release, and otherwise asks the checkout
/// which tag it is on (`v1.31.0-my.43` or `v1.31.0-my.43-3-gabc1234`).
fn release_version() -> Option<String> {
    if let Ok(version) = std::env::var("RELEASE_VERSION") {
        return Some(version);
    }

    let output = Command::new("git")
        .args(["describe", "--tags", "--match", "v*", "--abbrev=7"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let described = String::from_utf8_lossy(&output.stdout);
    described.trim().strip_prefix('v').map(str::to_string)
}
