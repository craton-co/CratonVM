// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The VM-side JIT doors do not ask which CPU they run on.
//!
//! `docs/feature-designs/aarch64-jit-architecture.md` §10 and the phase 0 exit
//! criteria: a door asks the backend what it can do (`cratonvm_jit::BACKEND_CAPS`)
//! and treats a missing capability as a permanent, named refusal. A
//! `cfg!(target_arch = ...)` in a door is how the x86-only OSR door once failed
//! as "transient" and was retried forever on AArch64.
//!
//! Counted: a non-comment line in the interpreter's `jit_bridge` tree,
//! `execute.rs`, or the JIT realm containing `cfg!(` and `target_arch`. The ratchet is a
//! ceiling of zero. Test files are exempt: a test may name its own host.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn is_test_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name == "tests.rs" || name.ends_with("_tests.rs") || name.ends_with("_test.rs")
}

#[test]
fn no_cfg_target_arch_in_the_jit_doors() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src.join("runtime").join("interpreter").join("jit_bridge"), &mut files);
    files.push(src.join("runtime").join("interpreter").join("execute.rs"));
    files.push(src.join("vm").join("realms").join("jit_realm.rs"));

    let mut hits = Vec::new();
    for file in files.iter().filter(|f| !is_test_file(f)) {
        let text = std::fs::read_to_string(file).expect("read source");
        for (i, line) in text.lines().enumerate() {
            let code = line.trim_start();
            if !code.starts_with("//") && code.contains("cfg!(") && code.contains("target_arch") {
                hits.push(format!("{}:{}: {}", file.strip_prefix(&src).unwrap().display(), i + 1, code));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "a JIT door asks the CPU instead of the backend; use cratonvm_jit::BACKEND_CAPS:\n{}",
        hits.join("\n")
    );
}
