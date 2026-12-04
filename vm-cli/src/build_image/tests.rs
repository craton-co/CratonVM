use super::*;

fn args(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

#[test]
fn parses_flags_and_defaults() {
    let o = parse(&args("-cp out -o hi com.example.Hello")).unwrap();
    assert_eq!(o.main_class, "com.example.Hello");
    assert_eq!(o.output, PathBuf::from("hi"));
    assert_eq!(o.classpath, vec![PathBuf::from("out")]);
    assert_eq!(o.compatibility_mode, CompatibilityMode::JdkOnly);
    let o = parse(&args("--compatible com.example.Hello")).unwrap();
    assert_eq!(o.output, PathBuf::from("hello"));
    assert_eq!(o.classpath, vec![PathBuf::from(".")]);
    assert_eq!(o.compatibility_mode, CompatibilityMode::Compatible);
    assert!(parse(&args("-o")).is_err());
    assert!(parse(&args("--frob X")).is_err());
    assert!(parse(&args("A B")).is_err());
    assert!(parse(&[]).is_err());
    let o = parse(&args(
        "--initialize-at-run-time=a.B,c.d --initialize-at-run-time=E Main",
    ))
    .unwrap();
    assert_eq!(o.initialize_at_run_time, ["a.B", "c.d", "E"]);
}
