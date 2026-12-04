use super::*;

#[test]
fn every_triple_has_a_handler_and_is_an_intrinsic() {
    assert_eq!(JDK_CRYPTO_INTRINSIC_TRIPLES.len(), HANDLERS.len());
    let mut r = NativeMethodRegistry::new();
    let leaf_before = r.current_leaf();
    register_jdk_crypto_intrinsics(&mut r);
    assert_eq!(r.current_leaf(), leaf_before, "leaf claim restored");
    for (c, m, d) in JDK_CRYPTO_INTRINSIC_TRIPLES {
        assert_eq!(
            r.kind_of(c, m, d),
            Some(NativeKind::Intrinsic),
            "{c}.{m}{d} must be a reviewed Intrinsic"
        );
    }
}

#[test]
fn byte_array_little_endian_all_twenty_registered_as_intrinsic() {
    let mut r = NativeMethodRegistry::new();
    r.set_real_jdk(true);
    crate::register_essential_natives(&mut r);
    let bale = "jdk/internal/util/ByteArrayLittleEndian";
    for (m, d) in [
        ("getBoolean", "([BI)Z"),
        ("getChar", "([BI)C"),
        ("getShort", "([BI)S"),
        ("getUnsignedShort", "([BI)I"),
        ("getInt", "([BI)I"),
        ("getFloat", "([BI)F"),
        ("getFloatRaw", "([BI)F"),
        ("getLong", "([BI)J"),
        ("getDouble", "([BI)D"),
        ("getDoubleRaw", "([BI)D"),
        ("setBoolean", "([BIZ)V"),
        ("setChar", "([BIC)V"),
        ("setShort", "([BIS)V"),
        ("setUnsignedShort", "([BII)V"),
        ("setInt", "([BII)V"),
        ("setFloat", "([BIF)V"),
        ("setFloatRaw", "([BIF)V"),
        ("setLong", "([BIJ)V"),
        ("setDouble", "([BID)V"),
        ("setDoubleRaw", "([BID)V"),
    ] {
        assert_eq!(
            r.kind_of(bale, m, d),
            Some(NativeKind::Intrinsic),
            "{bale}.{m}{d} must be a reviewed Intrinsic"
        );
    }
}
