// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Regression: `Class.getEnumConstantsShared()` caches one shared array per
//! enum in `Class.enumConstants` while `Class.getEnumConstants()` hands out a
//! fresh defensive copy on every call.

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

const PROBE_SRC: &str = r#"
import java.lang.reflect.Field;
import java.util.*;
import java.util.concurrent.TimeUnit;

public class EnumConstantsSharedProbe {
    enum Colour { RED, GREEN, BLUE }

    public static void main(String[] a) throws Exception {
        Colour[] first = Colour.class.getEnumConstants();
        Colour[] second = Colour.class.getEnumConstants();
        if (first == second) throw new AssertionError("getEnumConstants must copy");
        if (!Arrays.equals(first, second)) throw new AssertionError("content mismatch");
        first[0] = null;
        if (Colour.class.getEnumConstants()[0] != Colour.RED) {
            throw new AssertionError("mutation leaked into shared enumConstants");
        }
        Field f = Class.class.getDeclaredField("enumConstants");
        f.setAccessible(true);
        Object cached1 = f.get(TimeUnit.class);
        for (int i = 0; i < 1000; i++) {
            EnumSet.noneOf(TimeUnit.class);
        }
        Object cached2 = f.get(TimeUnit.class);
        if (cached2 == null) throw new AssertionError("enumConstants was not cached");
        if (cached1 != null && cached1 != cached2) {
            throw new AssertionError("enumConstants was reallocated across calls");
        }
        Object cached3 = f.get(TimeUnit.class);
        if (cached2 != cached3) throw new AssertionError("enumConstants unstable");
        if (!EnumSet.allOf(Colour.class).equals(EnumSet.of(Colour.RED, Colour.GREEN, Colour.BLUE))) {
            throw new AssertionError("EnumSet.allOf mismatch");
        }
        if (Colour.valueOf("BLUE") != Colour.BLUE || Enum.valueOf(Colour.class, "GREEN") != Colour.GREEN) {
            throw new AssertionError("valueOf mismatch");
        }
        EnumMap<Colour, Integer> m = new EnumMap<>(Colour.class);
        m.put(Colour.BLUE, 3);
        if (!m.keySet().equals(EnumSet.of(Colour.BLUE))) throw new AssertionError("EnumMap mismatch");
        if (String.class.getEnumConstants() != null) throw new AssertionError("non-enum must be null");
        System.out.println("ENUM_SHARED_OK");
    }
}
"#;

fn binary() -> Option<PathBuf> {
    if let Ok(b) = std::env::var("CRATONVM_BIN") {
        return common::require_binary(Some(PathBuf::from(b)));
    }
    let target = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .join("target");
    let exe = if cfg!(windows) {
        "cratonvm.exe"
    } else {
        "cratonvm"
    };
    common::require_binary(
        ["release", "debug"]
            .iter()
            .map(|p| target.join(p).join(exe))
            .find(|p| p.exists()),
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
fn enum_constants_shared_caches_while_public_copies() {
    let (Some(bin), Some(jdk)) = (binary(), jdk()) else {
        return;
    };
    let dir = std::env::temp_dir().join("cratonvm-enum-constants-shared-probe");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("EnumConstantsSharedProbe.java"), PROBE_SRC).unwrap();
    let javac = jdk
        .join("bin")
        .join(if cfg!(windows) { "javac.exe" } else { "javac" });
    let st = Command::new(javac)
        .arg("-d")
        .arg(&dir)
        .arg(dir.join("EnumConstantsSharedProbe.java"))
        .status()
        .unwrap();
    assert!(st.success(), "probe failed to compile");
    for mode in ["--real-jdk", "--compatible"] {
        let out = Command::new(&bin)
            .arg("--java-home")
            .arg(&jdk)
            .arg(mode)
            .arg("--add-opens=java.base/java.lang=ALL-UNNAMED")
            .arg("-cp")
            .arg(&dir)
            .arg("EnumConstantsSharedProbe")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("ENUM_SHARED_OK"),
            "[{mode}] EnumConstantsSharedProbe failed.\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
