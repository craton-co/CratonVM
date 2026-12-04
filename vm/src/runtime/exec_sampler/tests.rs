    use super::*;

    /// The off path must not read a clock.
    ///
    /// Not a timing assertion — those are unreliable on a loaded box, and this
    /// file's whole purpose is measuring one. It asserts the property that
    /// makes the off path free: the interval resolves to `None` when the flag
    /// is unset, which is the branch `maybe_sample` returns on.
    #[test]
    fn the_profiler_is_off_without_its_flag() {
        if cratonvm_types::flags::runtime_var_os("CRATONVM_PROFILE_SAMPLE_MS").is_some() {
            return; // armed in this environment; nothing to assert        
}
        assert!(interval_ns().is_none());
        let (total, _) = sample_counts();
        assert_eq!(total, 0, "an unarmed profiler must take no samples");
    }

    /// A zero or unparseable interval is OFF, not a divide-by-zero or a
    /// sample-every-poll storm.
    #[test]
    fn a_zero_interval_reads_as_off() {
        // `interval_ns` is latched, so this exercises the parse rule directly
        // rather than through the cache.
        let parse = |s: &str| interval_ns_from(Some(s.into()));
        assert_eq!(interval_ns_from(None), None);
        assert_eq!(parse("0"), None);
        assert_eq!(parse("nonsense"), None);
        assert_eq!(parse(""), None);
        assert_eq!(parse("10"), Some(10_000_000));
    }
