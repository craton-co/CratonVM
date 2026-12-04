// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The native-image tracing agent end to end: run a fixture of
//! `aot/tests/fixtures` on the VM with
//! `-agentlib:native-image-agent=config-output-dir=...` and nothing but its
//! class files (and resources), build an image from the metadata the agent
//! wrote, and check that the image prints what HotSpot 25 prints
//! (`<Fixture>.expected.out`). The fixtures' own hand-written metadata is
//! left out, so the agent's output is the only registration.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../aot/tests/fixtures")
}

/// The substrate staticlib, built once into a private target dir.
fn substrate() -> PathBuf {
    static LIB: OnceLock<PathBuf> = OnceLock::new();
    LIB.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("substrate-build");
        let profile: &[&str] = if cfg!(debug_assertions) {
            &[]
        } else {
            &["--release"]
        };
        let out = Command::new(env!("CARGO"))
            .args([
                "build",
                "-q",
                "-p",
                "cratonvm-substrate",
                "--message-format=json",
                "--target-dir",
            ])
            .arg(&dir)
            .args(profile)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("run cargo");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json = String::from_utf8_lossy(&out.stdout);
        let end = json
            .find("libcratonvm_substrate.a\"")
            .expect("staticlib artifact")
            + "libcratonvm_substrate.a".len();
        let start = json[..end].rfind('"').expect("quoted path") + 1;
        PathBuf::from(&json[start..end])
    })
    .clone()
}

/// Copy `main`'s class files (`main.class`, `main$*.class`) and `extra`
/// directories from the fixtures into `to`.
fn stage(to: &Path, main: &str, extra: &[&str]) {
    for entry in std::fs::read_dir(fixtures()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if name == format!("{main}.class")
            || (name.starts_with(&format!("{main}$")) && name.ends_with(".class"))
        {
            std::fs::copy(&path, to.join(&name)).unwrap();
        }
    }
    for dir in extra {
        copy_dir(&fixtures().join(dir), &to.join(dir));
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_dir(&path, &target);
        } else {
            std::fs::copy(&path, &target).unwrap();
        }
    }
}

fn traced_image_matches_hotspot(main: &str, extra: &[&str]) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cp = tmp.path().join("cp");
    std::fs::create_dir_all(&cp).unwrap();
    stage(&cp, main, extra);
    let expected =
        std::fs::read_to_string(fixtures().join(format!("{main}.expected.out"))).unwrap();
    let config = cp.join("META-INF/native-image/traced");

    let traced = common::cratonvm_cmd()
        .arg(format!(
            "-agentlib:native-image-agent=config-output-dir={}",
            config.display()
        ))
        .arg("-cp")
        .arg(&cp)
        .arg(main)
        .output()
        .expect("run cratonvm with the agent");
    assert_eq!(
        String::from_utf8_lossy(&traced.stdout),
        expected,
        "{main} on the VM with the agent"
    );
    let metadata =
        std::fs::read_to_string(config.join("reachability-metadata.json")).expect("agent output");

    let image = tmp.path().join(format!("image-{main}"));
    let built = common::cratonvm_cmd()
        .arg("build-image")
        .arg("-cp")
        .arg(&cp)
        .arg("-o")
        .arg(&image)
        .arg("--substrate")
        .arg(substrate())
        .arg(main)
        .output()
        .expect("run cratonvm build-image");
    assert!(
        built.status.success(),
        "build-image {main}: {}\nmetadata:\n{metadata}",
        String::from_utf8_lossy(&built.stderr)
    );
    let run = Command::new(&image).output().expect("run image");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        expected,
        "{main} image from traced metadata; stderr {}\nmetadata:\n{metadata}",
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn traced_reflection_builds_a_matching_image() {
    traced_image_matches_hotspot("Reflect", &[]);
}

#[test]
fn traced_method_handles_build_a_matching_image() {
    traced_image_matches_hotspot("Handles", &[]);
}

#[test]
fn traced_proxies_build_a_matching_image() {
    traced_image_matches_hotspot("Proxies", &[]);
}

#[test]
fn traced_resources_build_a_matching_image() {
    traced_image_matches_hotspot("Resources", &["res"]);
}

#[test]
fn the_agent_option_is_graalvms() {
    let tmp = tempfile::tempdir().expect("tempdir");
    stage(tmp.path(), "Hello", &[]);
    let out = common::cratonvm_cmd()
        .arg(format!(
            "-agentlib:native-image-agent=config-output-dir={}",
            tmp.path().join("out").display()
        ))
        .arg("-cp")
        .arg(tmp.path())
        .arg("Hello")
        .output()
        .expect("run cratonvm");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Nothing was looked up, so nothing was written.
    assert!(!tmp.path().join("out/reachability-metadata.json").exists());
}
