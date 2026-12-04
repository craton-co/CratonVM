// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Tier 1 emits a call in exactly one place.
//!
//! `docs/feature-designs/aarch64-jit-architecture.md` decision 1 and phase 0:
//! one call emitter, no private copy of the call sequence. Tier 1 used to
//! repeat `MovImm X16, helper; Blr X16` at twelve sites; a change to how a
//! call is made (a different scratch register, a veneer, a frame-anchor
//! republish) had to find all of them. `Arm64CodeBuffer::emit_call_ip0` is the
//! one copy, and this ratchet keeps it so: the only `emit(Arm64Instruction::Blr`
//! in the tier-1 sources is inside that method. Test files are exempt.

use std::path::Path;

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "tests") {
                continue;
            }
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !(name == "tests.rs" || name.ends_with("_tests.rs")) {
                out.push(path);
            }
        }
    }
}

#[test]
fn tier_one_has_one_call_emission_site() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("aarch64_backend");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    let mut sites = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read source");
        for (i, line) in text.lines().enumerate() {
            if line.contains("emit(Arm64Instruction::Blr") {
                sites.push(format!("{}:{}", file.strip_prefix(&root).unwrap().display(), i + 1));
            }
        }
    }
    assert_eq!(
        sites.len(),
        1,
        "tier 1 must emit calls through Arm64CodeBuffer::emit_call_ip0 only; found:\n{}",
        sites.join("\n")
    );
}
