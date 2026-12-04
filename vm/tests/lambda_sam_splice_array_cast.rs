// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Regression for lambda SAM splice array casts (LAMBDA221-2 remainder):
//! `Function<String[], Integer>`, `Consumer<int[]>`,
//! `BiFunction<Object[], String[][], Integer>`, and
//! `Function<CharSequence[], Integer>` warmed to optimizing JIT and then
//! invoked through raw SAM types with invalid array or non-array arguments
//! must match HotSpot 25's `ClassCastException` class and message in both
//! `--real-jdk` and `--compatible`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

mod common;

fn manifest_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn cratonvm_binary() -> Option<PathBuf> {
    common::require_binary(binary_lookup())
}

fn binary_lookup() -> Option<PathBuf> {
    if let Ok(bin) = std::env::var("CRATONVM_BIN") {
        let p = PathBuf::from(bin);
        if p.exists() {
            return Some(p);
        }
    }
    let exe = if cfg!(windows) { "cratonvm.exe" } else { "cratonvm" };
    ["release", "debug"]
        .iter()
        .map(|profile| manifest_dir().parent().unwrap().join("target").join(profile).join(exe))
        .find(|p| p.exists())
}

fn java_home() -> Option<PathBuf> {
    common::require_jdk(
        ["CRATONVM_JAVA_HOME", "JAVA_HOME"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .map(PathBuf::from)
            .find(|h| h.join("bin").join(if cfg!(windows) { "javac.exe" } else { "javac" }).exists()),
    )
}

fn run_probe(mode: &str) -> Option<(String, String)> {
    let bin = cratonvm_binary()?;
    let home = java_home()?;
    let work = std::env::temp_dir().join(format!(
        "jlam-array-cast-{}-{}",
        std::process::id(),
        mode.trim_start_matches('-')
    ));
    std::fs::create_dir_all(&work).ok()?;
    let src = manifest_dir()
        .join("tests")
        .join("resources")
        .join("jlamarraycast")
        .join("JlamArrayCastProbe.java");
    assert!(
        Command::new(home.join("bin").join("javac"))
            .arg("-d")
            .arg(&work)
            .arg(&src)
            .status()
            .is_ok_and(|s| s.success()),
        "failed to compile JlamArrayCastProbe.java"
    );

    let hs = Command::new(home.join("bin").join("java"))
        .arg("-cp")
        .arg(&work)
        .arg("JlamArrayCastProbe")
        .output()
        .ok()?;
    assert!(hs.status.success(), "HotSpot failed: {}", String::from_utf8_lossy(&hs.stderr));

    let child = Command::new(bin)
        .arg(mode)
        .arg("--java-home")
        .arg(&home)
        .arg("-cp")
        .arg(&work)
        .arg("JlamArrayCastProbe")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let out = common::wait_draining(child, Duration::from_secs(120)).output;
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        out.status.success(),
        "{mode}: cratonvm failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some((
        String::from_utf8_lossy(&hs.stdout).replace("\r\n", "\n"),
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
    ))
}

fn assert_matches_hotspot(mode: &str) {
    let Some((hs, vm)) = run_probe(mode) else {
        eprintln!("[jlam-array-cast] skipping {mode}: cratonvm binary or JDK with javac not available");
        return;
    };
    assert_eq!(vm, hs, "{mode}: lambda array cast output diverged from HotSpot");
}

#[test]
fn real_jdk_lambda_array_cast_matches_hotspot() {
    assert_matches_hotspot("--real-jdk");
}

#[test]
fn compatible_lambda_array_cast_matches_hotspot() {
    assert_matches_hotspot("--compatible");
}
