// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Regression: `LockSupport.parkNanos` on Windows runs with a 1 ms per-VM timer
//! resolution (matching HotSpot 25's `WatcherThread` `HighResolutionInterval`),
//! rather than quantizing both `park_lazily` and `wait_event_coarse` onto the
//! 15.625 ms default system clock tick (~15.6 ms for 1 ms, ~31.3 ms for 20 ms).

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

const PROBE_SRC: &str = r#"
import java.util.Arrays;
import java.util.concurrent.locks.LockSupport;

public class ParkNanosResolutionProbe {
    static long medianParkMicros(long nanos, int samples) {
        long[] us = new long[samples];
        for (int i = 0; i < samples; i++) {
            long t0 = System.nanoTime();
            LockSupport.parkNanos(nanos);
            us[i] = (System.nanoTime() - t0) / 1000L;
        }
        Arrays.sort(us);
        return us[samples / 2];
    }

    public static void main(String[] args) {
        // Warm up LockSupport linkage before timing.
        LockSupport.parkNanos(1_000_000L);

        long med1ms = medianParkMicros(1_000_000L, 9);
        long med20ms = medianParkMicros(20_000_000L, 7);
        System.out.println("med1ms_us=" + med1ms + " med20ms_us=" + med20ms);

        if (med1ms >= 8_000L) {
            throw new AssertionError("parkNanos(1ms) quantized to coarse tick: median=" + med1ms + "us");
        }
        if (med20ms >= 28_000L) {
            throw new AssertionError("parkNanos(20ms) paid coarse double-tick: median=" + med20ms + "us");
        }
        System.out.println("PARK_NANOS_RESOLUTION_OK");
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
fn park_nanos_avoids_coarse_windows_timer_tick() {
    let (Some(bin), Some(jdk)) = (binary(), jdk()) else {
        return;
    };
    let dir = std::env::temp_dir().join("cratonvm-park-nanos-resolution-probe");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ParkNanosResolutionProbe.java"), PROBE_SRC).unwrap();
    let javac = jdk
        .join("bin")
        .join(if cfg!(windows) { "javac.exe" } else { "javac" });
    let st = Command::new(javac)
        .arg("-d")
        .arg(&dir)
        .arg(dir.join("ParkNanosResolutionProbe.java"))
        .status()
        .unwrap();
    assert!(st.success(), "probe failed to compile");
    for mode in ["--real-jdk", "--compatible"] {
        let out = Command::new(&bin)
            .arg("--java-home")
            .arg(&jdk)
            .arg(mode)
            .arg("-cp")
            .arg(&dir)
            .arg("ParkNanosResolutionProbe")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("PARK_NANOS_RESOLUTION_OK"),
            "[{mode}] ParkNanosResolutionProbe failed.\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
