// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! End to end: `build` each fixture into a native executable, run it, and
//! compare stdout, stderr and exit status with HotSpot 25's recorded output.
//! Linux x86-64 only (the only target Phase 1 links).
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use cratonvm_aot::builder::{build, BuildOptions};
use cratonvm_types::compat::CompatibilityMode;

/// The substrate staticlib, built once by cargo into a private target dir;
/// cargo reports the artifact path, so no target-layout guessing. Images
/// stay in `CARGO_TARGET_TMPDIR` as `native-image-<Main>` for inspection.
fn substrate() -> PathBuf {
    static LIB: OnceLock<PathBuf> = OnceLock::new();
    LIB.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("substrate-build");
        // Same profile as this test, so a release run measures release code.
        let profile: &[&str] = if cfg!(debug_assertions) {
            &[]
        } else {
            &["--release"]
        };
        let out = Command::new(env!("CARGO"))
            .args([
                "build",
                "-q",
                "-p",
                "cratonvm-substrate",
                "--message-format=json",
                "--target-dir",
            ])
            .arg(&dir)
            .args(profile)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("run cargo");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json = String::from_utf8_lossy(&out.stdout);
        let end = json
            .find("libcratonvm_substrate.a\"")
            .expect("staticlib artifact")
            + "libcratonvm_substrate.a".len();
        let start = json[..end].rfind('"').expect("quoted path") + 1;
        PathBuf::from(&json[start..end])
    })
    .clone()
}

fn run_fixture(main: &str, status: i32) {
    run_with(main, status, Vec::new());
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The image of fixture `main`.
fn image(main: &str, libraries: Vec<PathBuf>) -> PathBuf {
    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let exe = out_dir.join(format!("native-image-{main}"));
    build(&BuildOptions {
        classpath: [vec![fixtures()], libraries].concat(),
        main_class: main.into(),
        output: exe.clone(),
        compatibility_mode: CompatibilityMode::JdkOnly,
        substrate: Some(substrate()),
        initialize_at_run_time: Vec::new(),
        jdk: None,
    })
    .unwrap_or_else(|e| panic!("build-image {main}: {e}"));
    exe
}

fn run_with(main: &str, status: i32, libraries: Vec<PathBuf>) {
    let run = Command::new(image(main, libraries)).output().unwrap();
    let expect =
        |ext: &str| std::fs::read(fixtures().join(format!("{main}.expected.{ext}"))).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&expect("out")),
        "{main} stdout"
    );
    assert_eq!(
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&expect("err")),
        "{main} stderr"
    );
    assert_eq!(run.status.code(), Some(status), "{main} exit status");
}

#[test]
fn hello_world_image_matches_hotspot() {
    run_fixture("Hello", 0);
}

#[test]
fn arithmetic_image_matches_hotspot() {
    run_fixture("Arith", 0);
}

#[test]
fn division_by_zero_image_matches_hotspot() {
    run_fixture("DivZero", 1);
}

#[test]
fn objects_dispatch_arrays_statics_and_lambdas_match_hotspot() {
    run_fixture("Shapes", 0);
}

#[test]
fn null_pointer_messages_match_hotspot() {
    run_fixture("NpeField", 1);
    run_fixture("NpeCall", 1);
}

#[test]
fn bounds_cast_and_negative_size_failures_match_hotspot() {
    run_fixture("Bounds", 1);
    run_fixture("Cast", 1);
    run_fixture("NegSize", 1);
}

#[test]
fn collector_finds_every_root_kind_and_reclaims_garbage() {
    run_fixture("GcStress", 0);
    run_fixture("BinaryTrees", 0);
}

#[test]
fn build_time_initialization_is_indistinguishable_from_lazy_initialization() {
    run_fixture("Init", 0);
}

#[test]
fn exceptions_unwind_catch_and_report_as_hotspot_does() {
    run_fixture("Exc", 1);
}

#[test]
fn stack_overflow_is_a_catchable_error_with_a_capped_trace() {
    run_fixture("Deep", 0);
}

#[test]
fn java_base_bytecode_runs_as_on_hotspot() {
    run_fixture("Jdk", 1);
}

#[test]
fn strings_and_builders_from_java_base_match_hotspot() {
    run_fixture("Strs", 0);
}

#[test]
fn floating_point_matches_hotspot() {
    run_fixture("Floats", 0);
}

#[test]
fn collections_records_and_boxing_match_hotspot() {
    run_fixture("Colls", 0);
}

#[test]
fn regular_expressions_match_hotspot() {
    run_fixture("Regex", 0);
}

#[test]
fn enums_and_locales_match_hotspot() {
    run_fixture("Enums", 0);
}

#[test]
fn array_types_match_hotspot() {
    run_fixture("ArrayTypes", 0);
}

#[test]
fn streams_match_hotspot() {
    run_fixture("Streams", 0);
}

#[test]
fn threads_match_hotspot() {
    run_fixture("Threads", 0);
}

#[test]
fn reflection_matches_hotspot() {
    run_fixture("Reflect", 0);
}

#[test]
fn method_handles_match_hotspot() {
    run_fixture("Handles", 0);
}

#[test]
fn resources_match_hotspot() {
    run_fixture("Resources", 0);
}

#[test]
fn dynamic_proxies_match_hotspot() {
    run_fixture("Proxies", 0);
}

#[test]
fn virtual_threads_match_hotspot() {
    run_fixture("Virtual", 0);
}

#[test]
fn continuations_scale_as_on_hotspot() {
    run_fixture("Continuations", 0);
}

#[test]
fn scoped_values_match_hotspot() {
    run_fixture("Scoped", 0);
}

#[test]
fn structured_concurrency_matches_hotspot() {
    run_fixture("Structured", 0);
}

#[test]
fn big_integers_and_durations_match_hotspot() {
    run_fixture("BigMath", 0);
}

#[test]
fn small_type_var_handles_match_hotspot() {
    run_fixture("Atomics", 0);
}

#[test]
fn threads_run_in_parallel_as_on_hotspot() {
    run_fixture("Parallel", 0);
}

#[test]
fn computing_kernels_match_hotspot() {
    run_fixture("Kernels", 0);
}

#[test]
fn optimized_code_matches_hotspot() {
    run_fixture("Codegen", 0);
}

#[test]
fn files_streams_services_and_exit_match_hotspot() {
    run_fixture("Sys", 3);
}

#[test]
fn a_service_waits_survives_and_stops_as_on_hotspot() {
    run_fixture("Service", 0);
    let exe = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("native-image-Service");
    let run = |command: &str| {
        let out = Command::new("sh")
            .args(["-c", command, "sh"])
            .arg(&exe)
            .output()
            .unwrap();
        let text = [out.stdout, out.stderr].concat();
        (
            String::from_utf8_lossy(&text).into_owned(),
            out.status.code(),
        )
    };
    let (text, _) = run("ulimit -Sn 256; exec \"$1\" files");
    assert_eq!(text, "opened 1000\n");
    let (text, status) = run("exec \"$1\" -Xmx64m heap");
    assert_eq!(
        text,
        "max true\ncaught [5, 5, 5, 5]\n85888890 interned, small true\n"
    );
    assert_eq!(status, Some(0));
    for (signal, status) in [("HUP", 129), ("INT", 130), ("TERM", 143)] {
        // Signals ignored where the tests run, as under nohup, would stay ignored.
        let stop = format!("(sleep 1; kill -{signal} $$) & exec env --default-signal \"$1\" wait");
        assert_eq!(run(&stop), ("ready\nhook ran\n".into(), Some(status)));
    }
    // A program without shutdown hooks ends by itself too.
    let idle = image("Idle", Vec::new());
    let out = Command::new("sh")
        .args(["-c", "(sleep 1; kill $$) & exec \"$1\"", "sh"])
        .arg(&idle)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(143));
}

#[test]
fn an_http_server_on_virtual_threads_matches_hotspot() {
    run_fixture("Http", 0);
}

#[test]
fn annotations_and_generics_match_hotspot() {
    run_fixture("Annos", 0);
}

#[test]
fn pattern_switches_match_hotspot() {
    run_fixture("Patterns", 0);
}

#[test]
fn weak_references_and_cleaners_match_hotspot() {
    run_fixture("Refs", 0);
}

#[test]
fn zip_streams_match_hotspot() {
    run_fixture("Zips", 0);
}

#[test]
fn dates_and_locale_formats_match_hotspot() {
    run_fixture("Dates", 0);
}

#[test]
fn cryptography_matches_hotspot() {
    run_fixture("Crypto", 0);
}

#[test]
fn reflection_by_constants_and_stack_walking_match_hotspot() {
    run_fixture("Lookups", 0);
}

/// Builds and runs application `name` of `tests/frameworks`, which its
/// `prepare.sh` puts in the directory `CRATONVM_FRAMEWORKS_DIR` names.
fn run_framework(name: &str, main: &str, options: &[&str], status: i32) {
    let dir = std::env::var_os("CRATONVM_FRAMEWORKS_DIR").map(|d| PathBuf::from(d).join(name));
    let Some(dir) = dir.filter(|d| d.is_dir()) else {
        eprintln!("CRATONVM_FRAMEWORKS_DIR has no {name}; skipping");
        return;
    };
    let jars = |d: &PathBuf| -> Vec<PathBuf> {
        let files = std::fs::read_dir(d).into_iter().flatten().flatten();
        let mut jars: Vec<_> = files.map(|f| f.path()).collect();
        jars.retain(|p| p.extension().is_some_and(|e| e == "jar"));
        jars.sort();
        jars
    };
    let classes = Some(dir.join("classes")).filter(|c| c.is_dir());
    let exe = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("native-image-{name}"));
    build(&BuildOptions {
        classpath: [
            classes.into_iter().collect(),
            jars(&dir),
            jars(&dir.join("lib")),
        ]
        .concat(),
        main_class: main.into(),
        output: exe.clone(),
        compatibility_mode: CompatibilityMode::JdkOnly,
        substrate: Some(substrate()),
        initialize_at_run_time: Vec::new(),
        jdk: None,
    })
    .unwrap_or_else(|e| panic!("build-image {name}: {e}"));
    let run = Command::new(&exe).args(options).output().unwrap();
    let expected = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/frameworks")
        .join(name)
        .join("expected.out");
    assert_eq!(
        String::from_utf8_lossy(&run.stdout),
        std::fs::read_to_string(expected).unwrap(),
        "{name} stdout; stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(run.status.code(), Some(status));
}

#[test]
fn a_spring_application_matches_hotspot() {
    run_framework("spring", "demo.SpringMain", &[], 0);
}

#[test]
fn a_spring_boot_service_matches_hotspot() {
    run_framework("boot", "shop.ShopApplication", &[], 0);
}

#[test]
fn a_quarkus_service_matches_hotspot() {
    let log = "-Djava.util.logging.manager=org.jboss.logmanager.LogManager";
    run_framework("quarkus", "shop.Main", &[log], 3);
}

/// The program's key store, a resource, is made here: no key is kept in the repository.
#[test]
fn tls_matches_hotspot() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("tls");
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join("Tls.p12");
    let _ = std::fs::remove_file(&store);
    let keytool = std::env::var_os("JAVA_HOME")
        .map_or("keytool".into(), |h| PathBuf::from(h).join("bin/keytool"));
    let made = Command::new(keytool)
        .args("-genkeypair -alias localhost -keyalg EC -groupname secp256r1".split(' '))
        .args(["-dname", "CN=localhost, O=Test"])
        .args("-ext san=dns:localhost,ip:127.0.0.1 -validity 365".split(' '))
        .args("-storetype PKCS12 -storepass changeit -keystore".split(' '))
        .arg(&store)
        .output()
        .expect("run keytool");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stdout)
    );
    run_with("Tls", 0, vec![dir]);
}

/// `CRATONVM_PG_JAR` names a PostgreSQL JDBC 42.7.14 jar and `CRATONVM_PG_URL`
/// the server, as a JDBC URL with user `nimtest` and password; it must speak TLS.
#[test]
fn the_postgresql_driver_matches_hotspot() {
    let (Some(jar), Some(_)) = (
        std::env::var_os("CRATONVM_PG_JAR"),
        std::env::var_os("CRATONVM_PG_URL"),
    ) else {
        eprintln!("CRATONVM_PG_JAR or CRATONVM_PG_URL is not set; skipping");
        return;
    };
    run_with("PgMain", 0, vec![jar.into()]);
}

/// `CRATONVM_H2_JAR` names an H2 2.4 jar.
#[test]
fn an_h2_database_matches_hotspot() {
    let Some(jar) = std::env::var_os("CRATONVM_H2_JAR") else {
        eprintln!("CRATONVM_H2_JAR is not set; skipping");
        return;
    };
    run_with("H2Main", 0, vec![jar.into()]);
}

/// `CRATONVM_TOMCAT_JARS` is a path list of embedded Tomcat 11's jars.
#[test]
fn an_embedded_tomcat_matches_hotspot() {
    let Some(jars) = std::env::var_os("CRATONVM_TOMCAT_JARS") else {
        eprintln!("CRATONVM_TOMCAT_JARS is not set; skipping");
        return;
    };
    run_with("TomcatMain", 0, std::env::split_paths(&jars).collect());
}

/// `CRATONVM_NETTY_JARS` is a path list of Netty 4.1's jars.
#[test]
fn a_netty_http_server_matches_hotspot() {
    let Some(jars) = std::env::var_os("CRATONVM_NETTY_JARS") else {
        eprintln!("CRATONVM_NETTY_JARS is not set; skipping");
        return;
    };
    run_with("NettyMain", 0, std::env::split_paths(&jars).collect());
}

/// `CRATONVM_GSON_JAR` names a Gson jar; the repository does not carry one.
#[test]
fn gson_matches_hotspot() {
    let Some(jar) = std::env::var_os("CRATONVM_GSON_JAR") else {
        eprintln!("CRATONVM_GSON_JAR is not set; skipping");
        return;
    };
    run_with("GsonMain", 0, vec![jar.into()]);
}
