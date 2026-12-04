// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Regression: `Class.getProtectionDomain().getCodeSource()` must stay
//! non-null after the caller is JIT-compiled.
//!
//! JDK 25's `Class.getProtectionDomain()` is bytecode that reads the mirror's
//! `protectionDomain` field, which the VM does not fill. The interpreter
//! answered through the registered native (a real CodeSource) while compiled
//! callers ran the JDK body and got `allPermDomain` (null CodeSource). Logback
//! then printed `~[na:6.0.3]` in stack traces, failing Spring Boot's
//! `LoggingApplicationListenerTests.baseConfigLocation`. Both modes asserted.

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

const PROBE_SRC: &str = r#"
public class PdJitProbe {
    static boolean hasSource(Class<?> c) {
        java.security.CodeSource cs = c.getProtectionDomain().getCodeSource();
        return cs != null && cs.getLocation() != null;
    }
    public static void main(String[] a) {
        int bad = 0;
        for (int i = 0; i < 20000; i++) if (!hasSource(PdJitProbe.class)) bad++;
        System.out.println("bad=" + bad);
    }
}
"#;

fn binary() -> Option<PathBuf> {
    if let Ok(b) = std::env::var("CRATONVM_BIN") {
        return common::require_binary(Some(PathBuf::from(b)));
    }
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.join("target");
    let exe = if cfg!(windows) { "cratonvm.exe" } else { "cratonvm" };
    common::require_binary(
        ["release", "debug"].iter().map(|p| target.join(p).join(exe)).find(|p| p.exists()),
    )
}

fn jdk() -> Option<PathBuf> {
    let found = ["CRATONVM_TEST_JDK", "JAVA_HOME"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .chain(["C:/Program Files/Eclipse Adoptium/jdk-25.0.3.9-hotspot".to_string()])
        .map(PathBuf::from)
        .find(|p| p.join("bin").exists());
    common::require_jdk(found)
}

#[test]
fn code_source_is_kept_by_compiled_callers() {
    let (Some(bin), Some(jdk)) = (binary(), jdk()) else { return };
    let dir = std::env::temp_dir().join("cratonvm-pd-jit-probe");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("PdJitProbe.java"), PROBE_SRC).unwrap();
    let javac = jdk.join("bin").join(if cfg!(windows) { "javac.exe" } else { "javac" });
    let st = Command::new(javac).arg("-d").arg(&dir).arg(dir.join("PdJitProbe.java")).status().unwrap();
    assert!(st.success(), "probe failed to compile");
    for mode in ["--real-jdk", "--compatible"] {
        let out = Command::new(&bin)
            .arg("--java-home").arg(&jdk).arg(mode)
            .arg("-cp").arg(&dir).arg("PdJitProbe")
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("bad=0"),
            "[{mode}] CodeSource went null once compiled.\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
