// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::fs_list_dir::file_canonicalize_path;

#[test]
fn unix_canonicalize_observes_symlink_replacement_without_stale_cache() {
    let dir = std::env::temp_dir().join(format!("cvm_canon_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("data.bin");
    let outside = dir.join("outside.bin");
    std::fs::write(&file, b"a").unwrap();
    std::fs::write(&outside, b"b").unwrap();

    let before = file_canonicalize_path(file.to_str().unwrap()).unwrap();
    assert_eq!(
        before,
        std::fs::canonicalize(&file).unwrap().to_string_lossy()
    );

    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&outside, &file).unwrap();

    let after = file_canonicalize_path(file.to_str().unwrap()).unwrap();
    assert_eq!(
        after,
        std::fs::canonicalize(&outside).unwrap().to_string_lossy()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
