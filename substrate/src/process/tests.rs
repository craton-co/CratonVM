// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn the_least_limit_of_a_group_and_its_parents_counts() {
    let root = std::env::temp_dir().join(format!("cvm-groups-{}", std::process::id()));
    let put = |dir: &str, file: &str, text: &str| {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join(file), text).unwrap();
    };
    put("a/b", "memory.max", "max\n");
    put("a", "memory.max", "1000\n");
    put("memory/c", "memory.limit_in_bytes", "700\n");
    put("memory", "memory.limit_in_bytes", "9223372036854771712\n");
    assert_eq!(group_memory(&root, "0::/a/b\n"), Some(1000));
    assert_eq!(group_memory(&root, "0::/elsewhere\n"), None);
    let old = "5:cpu,cpuacct:/c\n4:memory:/c\n";
    assert_eq!(group_memory(&root, old), Some(700));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn size_options_take_units() {
    assert_eq!(size_option("64m"), Some(64 << 20));
    assert_eq!(size_option("2G"), Some(2 << 30));
    assert_eq!(size_option("4096"), Some(4096));
    for bad in ["", "m", "64x", "1mm", "-1", "99999999999g"] {
        assert_eq!(size_option(bad), None, "{bad}");
    }
}
