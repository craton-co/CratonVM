use super::lambda_forwarder_rows_with;
use crate::runtime::lambda_proxy::PoolEntry;

#[test]
fn t1w11_jlam_array_cast_admitted_only_with_flag() {
    let pool = vec![
        PoolEntry::Utf8("[Ljava/lang/String;".to_string()), // 1
        PoolEntry::Class(1),                                // 2: [Ljava/lang/String;
        PoolEntry::Utf8("Host".to_string()),                // 3
        PoolEntry::Class(3),                                // 4: Host
        PoolEntry::Utf8("impl".to_string()),                // 5
        PoolEntry::Utf8("([Ljava/lang/String;)Ljava/lang/Integer;".to_string()), // 6
        PoolEntry::NameAndType(5, 6),                       // 7
        PoolEntry::Methodref(4, 7),                         // 8
    ];
    // aload_1; checkcast #2; invokestatic #8; areturn
    let code = [0x2b, 0xc0, 0x00, 0x02, 0xb8, 0x00, 0x08, 0xb0];

    let refused = lambda_forwarder_rows_with(&code, &pool, 4, 0, false);
    assert_eq!(refused.err().as_deref(), Some("an array cast"));

    let rows = lambda_forwarder_rows_with(&code, &pool, 4, 0, true)
        .expect("array cast should be admitted when flag is on");
    assert_eq!(rows.casts, vec![(1, "[Ljava/lang/String;".to_string())]);
}

#[test]
fn t1w11_jlam_array_cast_switch_is_default_on() {
    assert!(cratonvm_jit::ir::ir_lambda_sam_splice_array_casts_enabled());
}
