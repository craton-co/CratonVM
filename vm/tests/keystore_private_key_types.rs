// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! `KeyStore.getKey` and a JDK key manager's `getPrivateKey` answer with a real
//! `RSAPrivateKey` / `ECPrivateKey`, as on HotSpot, in both modes. Under
//! `--compatible` both used to hand out a bare `java.security.PrivateKey` proxy,
//! which `Signature.initSign` refused ("No installed provider supports this
//! key") and BouncyCastle's JSSE rejected for every RSA-PSS handshake. And a
//! `KeyManagerFactory` from `getInstance(algorithm, provider)` serves that
//! provider's key managers, not the compatible layer's own, and the same
//! route's `TrustManagerFactory` answers `getTrustManagers` after `init`. A
//! provider's own `SSLServerSocket` subclass binds in its constructor instead
//! of reading as closed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

mod common;

#[test]
fn keystore_and_key_manager_private_keys_are_real_jdk_keys() {
    let exe = if cfg!(windows) { "cratonvm.exe" } else { "cratonvm" };
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("target"));
    let binary = std::env::var_os("CRATONVM_BIN").map(PathBuf::from).or_else(|| {
        ["release", "debug"].into_iter().map(|p| target.join(p).join(exe)).find(|p| p.is_file())
    });
    let Some(binary) = common::require_binary(binary.filter(|p| p.is_file())) else {
        return;
    };
    let tool = |name: &str| if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let home = ["CRATONVM_TEST_JDK", "CRATONVM_TEST_JAVA_HOME", "JAVA_HOME"]
        .into_iter()
        .filter_map(|key| std::env::var_os(key).map(PathBuf::from))
        .find(|p| p.join("bin").join(tool("javac")).is_file());
    let Some(home) = common::require_jdk(home) else {
        return;
    };
    let dir = tempfile::tempdir().expect("probe output directory");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/keystore_private_key_types_fixtures/PrivateKeyTypesProbe.java");
    let compiled = Command::new(home.join("bin").join(tool("javac")))
        .arg("-d")
        .arg(dir.path())
        .arg(source)
        .output()
        .expect("run javac");
    assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stderr));
    let mut stores = Vec::new();
    for alg in ["RSA", "EC"] {
        let store = dir.path().join(format!("{alg}.p12"));
        let made = Command::new(home.join("bin").join(tool("keytool")))
            .args(["-genkeypair", "-keyalg", alg, "-alias", "a", "-dname", "CN=t", "-storetype", "PKCS12"])
            .args(["-storepass", "changeit", "-keypass", "changeit", "-keystore"])
            .arg(&store)
            .output()
            .expect("run keytool");
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        stores.push(store);
    }
    let expected = "provider server socket bound=true closed=false port=true\n\
                    custom provider getKeyManagers=CustomKm\n\
                    RSA getKey=RSAPrivateKey getPrivateKey=RSAPrivateKey sameEncoding=true verifies=true sunJsseTrustManagers=1\n\
                    EC getKey=ECPrivateKey getPrivateKey=ECPrivateKey sameEncoding=true verifies=true sunJsseTrustManagers=1\n";
    for mode in ["--real-jdk", "--compatible"] {
        let mut cmd = Command::new(&binary);
        cmd.arg(mode)
            .arg("--java-home")
            .arg(&home)
            .arg("-cp")
            .arg(dir.path())
            .arg("PrivateKeyTypesProbe")
            .args(&stores)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let done = common::wait_draining(cmd.spawn().expect("launch probe"), Duration::from_secs(180));
        assert!(!done.timed_out, "probe timed out: {mode}");
        let stdout = String::from_utf8_lossy(&done.output.stdout).replace("\r\n", "\n");
        assert_eq!(
            stdout,
            expected,
            "{mode}\n{}",
            String::from_utf8_lossy(&done.output.stderr)
        );
    }
}
