// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! `System.out.print` with no newline reaches fd 1 at once, as on HotSpot,
//! so stdout and stderr written to one file keep the program's order (JUnit's
//! progress dots against a logger's stderr line in the BouncyCastle suite).

mod common;

#[test]
fn a_print_without_newline_precedes_a_later_stderr_line() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    common::stage_class(tmp.path(), "StdoutUnbuffered");
    let log = tmp.path().join("both.txt");
    let file = std::fs::File::create(&log).expect("create log");
    for mode in ["--real-jdk", "--compatible"] {
        let status = common::cratonvm_cmd()
            .arg(mode)
            .arg("--classpath")
            .arg(tmp.path())
            .arg("StdoutUnbuffered")
            .stdout(file.try_clone().expect("clone"))
            .stderr(file.try_clone().expect("clone"))
            .status()
            .expect("spawn cratonvm");
        assert!(status.success(), "{mode}: {status:?}");
    }
    let text = std::fs::read_to_string(&log).expect("read log");
    // The program's own lines only: a debug build also reports on stderr.
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.ends_with("E1") || l.ends_with("END"))
        .collect();
    assert_eq!(
        lines,
        ["...E1", "END", "...E1", "END"],
        "stdout/stderr order differs from HotSpot:\n{text}"
    );
}
