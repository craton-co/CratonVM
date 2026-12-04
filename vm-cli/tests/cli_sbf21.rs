// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! End-to-end regression test for `StringBuilder` chain fusion (`sbf21`):
//! `append(float|double)`, constant/negative capacity constructors, review
//! refusals (`escape`, `stale`, `lone-bool`), and mid-chain CHA deopt on
//! stack and local call operands in both Real-JDK and `--compatible` modes.

mod common;

use std::io::Read;

fn run_sbf21(compatible: bool) {
    let tmp = tempfile::tempdir().expect("create tempdir");
    common::stage_class(tmp.path(), "Sbf21Regression");
    common::stage_class(tmp.path(), "Sbf21Regression$Base");
    common::stage_class(tmp.path(), "Sbf21Regression$Sub");

    let mut cmd = common::cratonvm_cmd();
    if compatible {
        cmd.arg("--compatible");
    }
    cmd.arg("--classpath")
        .arg(tmp.path())
        .arg("Sbf21Regression")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = cmd.spawn().expect("spawn cratonvm");
    let mut stdout = String::new();
    child
        .stdout
        .as_mut()
        .expect("stdout pipe")
        .read_to_string(&mut stdout)
        .expect("read stdout");
    let status = child.wait().expect("wait for cratonvm");

    assert!(
        status.success(),
        "cratonvm (compatible={compatible}) exited with {status:?}; stdout={stdout:?}"
    );
    assert!(
        stdout.contains("SBF21_OK true"),
        "expected 'SBF21_OK true' (compatible={compatible}), got {stdout:?}"
    );
}

#[test]
fn sbf21_regression_real_jdk() {
    run_sbf21(false);
}

#[test]
fn sbf21_regression_compatible() {
    run_sbf21(true);
}
