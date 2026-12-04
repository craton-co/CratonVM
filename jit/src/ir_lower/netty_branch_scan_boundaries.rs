use super::{branch_targets_except, home_reload_targets_except};
use std::collections::HashSet;

#[test]
fn empty_and_maximum_target_sets_preserve_conservative_scans() {
    let none = HashSet::new();
    let code = (usize::MAX as u64).to_le_bytes();
    let wanted = HashSet::from([usize::MAX]);
    for scan in [home_reload_targets_except, branch_targets_except] {
        assert!(scan(&code, 0, &none, &none).is_empty());
        assert_eq!(scan(&code, 0, &wanted, &none), wanted);
    }
}

#[test]
fn sse_movsd_deopt_spills_do_not_trigger_false_rel8_branch_fallback() {
    let none = HashSet::new();
    let mut code = vec![0u8; 0x350];
    // movsd [rbp-1D0h], xmm0 ; movsd [rbp-190h], xmm8 followed by bytes looking like rel8 jne (+0x33)
    code[0x2f0..0x2f8].copy_from_slice(&[0xf2, 0x0f, 0x11, 0x85, 0x30, 0xfe, 0xff, 0xff]);
    code[0x2f8..0x301].copy_from_slice(&[0xf2, 0x44, 0x0f, 0x11, 0x85, 0x70, 0xfe, 0xff, 0xff]);
    code[0x310..0x318].copy_from_slice(&[0x48, 0xb9, 0x02, 0x00, 0x00, 0x00, 0x75, 0x33]);
    let wanted = HashSet::from([0x315]);
    assert!(
        branch_targets_except(&code, 0, &wanted, &none).is_empty(),
        "decoded movsd prefix must keep decoder in lockstep across mov imm64 bytes"
    );
}
