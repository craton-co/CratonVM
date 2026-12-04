use super::*;

#[test]
fn names_carry_the_tier_suffix() {
    assert_eq!(
        method_name("java/lang/String", "hashCode", "()I", CodeTier::C1),
        "java/lang/String.hashCode()I [c1]"
    );
    assert_eq!(
        method_name("java/lang/String", "hashCode", "()I", CodeTier::C2),
        "java/lang/String.hashCode()I [c2]"
    );
    assert_eq!(
        method_name("a/B", "loop", "([I)J", CodeTier::Osr(Some(17))),
        "a/B.loop([I)J [osr@17]"
    );
    assert_eq!(
        method_name("a/B", "loop", "([I)J", CodeTier::Osr(None)),
        "a/B.loop([I)J [osr]"
    );
    assert_eq!(
        with_tier_suffix("lambda-adapter->0x10", CodeTier::Stub("lambda-adapter")),
        "lambda-adapter->0x10 [stub:lambda-adapter]"
    );
}

#[test]
fn sanitizing_strips_line_breaks_and_nul_but_keeps_spaces() {
    assert_eq!(sanitize_name("a\nb\r\nc\0d e"), "abcd e");
}

#[test]
fn flag_words() {
    assert!(flag_is_on(Ok("1".into())));
    assert!(flag_is_on(Ok(" TRUE ".into())));
    assert!(flag_is_on(Ok("yes".into())));
    assert!(!flag_is_on(Ok("0".into())));
    assert!(!flag_is_on(Ok("".into())));
    assert!(!flag_is_on(Err::<String, std::env::VarError>(std::env::VarError::NotPresent)));    }
/// A retirement withdraws exactly the bodies inside its buffer, and costs
/// O(log live), not O(live): a Mockito retransform retires thousands of
/// buffers against tens of thousands of live bodies, and the old whole-set
/// rebuild per retirement held `LIVE` for seconds.
#[test]
fn retire_withdraws_only_its_range_and_scales() {
    // High, private addresses: `LIVE` is process-wide and other tests publish too.
    let base = 0x7e00_0000_0000usize;
    let n = 50_000usize;
    let t0 = std::time::Instant::now();
    for i in 0..n {
        publish_method(base + i * 0x100, 0x80, "a/B", "m", "()V");
    }
    publish_stub(base + n * 0x100, 0x10, "stub-kept");
    retire(base, 0x100 * 2); // the first two bodies only
    let mine = |stubs: bool| {
        live_code(stubs)
            .into_iter()
            .filter(|e| match e {
                JvmtiCodeEvent::MethodLoad { start, .. } | JvmtiCodeEvent::Stub { start, .. } => {
                    *start >= base && *start <= base + n * 0x100
                }
                JvmtiCodeEvent::MethodUnload { .. } => false,
            })
            .count()
    };
    assert_eq!(mine(false), n - 2);
    for i in 2..n {
        retire(base + i * 0x100, 0x100);
    }
    assert_eq!(mine(false), 0);
    assert_eq!(mine(true), 1, "a stub outside every retired range stays");
    retire(base + n * 0x100, 0x10);
    assert!(t0.elapsed() < std::time::Duration::from_secs(3), "took {:?}", t0.elapsed());
}
