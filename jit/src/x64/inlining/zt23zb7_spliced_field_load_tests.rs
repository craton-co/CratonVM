//! zt t23/zb7 (stage 2d-ii, spliced bodies): the spliced compact reference
//! `getfield` (`Compiler::emit_spliced_inline_getfield`) under a
//! colored-store ZGC load barrier. The colored state is opened on the
//! test's own thread (zb6's `ZgcColoredFieldLoadTestOverride`): nothing
//! process-wide is armed or published.

use super::*;
use crate::x64::licm::{zgc_read_gate_flip_test_lock, ZgcColoredFieldLoadTestOverride};

const BASE: u64 = 0x0000_7F00_0000_0000;
const CELL: u64 = 0x0000_7F11_2233_4440;
const HELPER: usize = 0x7FFF_0000_2000;
/// The compact displacement; not the legacy payload's, so the compact
/// load's bytes are unique in the emission.
const C_OFF: u32 = 40;

/// `MOV RAX, [RAX + C_OFF]`, the compact reference load.
fn compact_load() -> Vec<u8> {
    let mut v = vec![0x48, 0x8B, 0x80];
    v.extend_from_slice(&C_OFF.to_le_bytes());
    v
}

fn compiler() -> Compiler {
    let mut c = crate::x64::emit::tests::test_compiler();
    c.helpers.getfield = HELPER;
    c.helpers.read_bounds_addr = 0x1000;
    c.heap_local_offset = 8;
    c.method_key = "Zb7.caller:(LZb7;)LZb7;".to_string();
    c
}

/// Emit the spliced `getfield` of field 0 (receiver in a frame slot).
/// `(admitted, bytes)`, with every helper-call rel32 and every RIP-relative
/// displacement zeroed (both depend on the buffer's own address).
fn emit(
    c: &mut Compiler,
    type_tag: u8,
    compact: Option<(u32, bool)>,
    trusted: bool,
    volatile_or_referent: bool,
) -> (bool, Vec<u8>) {
    let start = c.buf.pos();
    let calls = c.helper_call_patches.len();
    let rips = c.rip_abs_disp32_patches.len();
    let admitted = c.emit_spliced_inline_getfield(
        StackSlot::Frame(16),
        0,
        type_tag,
        compact,
        0,
        trusted,
        volatile_or_referent,
        false,
    );
    let mut code = c.buf.as_slice()[start..].to_vec();
    for &p in &c.helper_call_patches[calls..] {
        code[p - start..p - start + 4].fill(0);
    }
    for &(p, _) in &c.rip_abs_disp32_patches[rips..] {
        code[p - start..p - start + 4].fill(0);
    }
    (admitted, code)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn le32(bytes: &[u8], at: usize) -> i32 {
    i32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn after_compact_load(code: &[u8]) -> usize {
    let load = compact_load();
    code.windows(load.len())
        .position(|w| w == &load[..])
        .expect("the splice loads the compact field inline")
        + load.len()
}

/// `a` and `b` are equal except inside rel32 fields of `b` that are
/// exactly `shift` larger: forward jumps across `shift` inserted bytes.
fn assert_equal_but_shifted_rel32(a: &[u8], b: &[u8], shift: i32) {
    assert_eq!(a.len(), b.len());
    let mut i = 0;
    while i < a.len() {
        if a[i] == b[i] {
            i += 1;
            continue;
        }
        let k = (i.saturating_sub(3)..=i)
            .find(|&k| k + 4 <= a.len() && le32(b, k).wrapping_sub(le32(a, k)) == shift)
            .unwrap_or_else(|| panic!("byte {i} differs outside a shifted rel32"));
        i = k + 4;
    }
}

/// The unarmed spliced arm and the arm under the colored state, retrying
/// while a concurrent test moves the layout-replacement epoch both bake.
fn plain_and_colored(cell: Option<u64>) -> Option<(Vec<u8>, Vec<u8>)> {
    for _ in 0..8 {
        let epoch = cratonvm_types::layout_replace_epoch();
        let (ok, plain) = emit(&mut compiler(), b'L', Some((C_OFF, true)), true, false);
        assert!(ok, "the unarmed spliced arm emits");
        let colored = {
            let _open = ZgcColoredFieldLoadTestOverride::open(BASE, cell);
            let (ok, code) = emit(&mut compiler(), b'L', Some((C_OFF, true)), true, false);
            assert!(ok, "the colored spliced arm emits");
            code
        };
        if cratonvm_types::layout_replace_epoch() == epoch {
            return Some((plain, colored));
        }
    }
    None
}

/// The default process: the guarded spliced arm open, the colored arm
/// closed.
fn unarmed_default() -> bool {
    !zgc_inline_field_loads_gated() && guarded_inline_getfield_enabled()
}

/// Pinned color: the colored spliced arm is the unarmed spliced arm byte
/// for byte with zb4's 31-byte decode right after the compact load
/// (forward jumps over it exactly 31 longer). This is also the byte pin of
/// the unarmed spliced arm: it has no decode and nothing else moved.
#[test]
fn zt23zb7_the_colored_spliced_getfield_is_the_unarmed_arm_plus_the_decode() {
    let _flip = zgc_read_gate_flip_test_lock();
    if !unarmed_default() {
        return;
    }
    let Some((plain, colored)) = plain_and_colored(None) else {
        return;
    };
    let decode = zgc_colored_slot_decode_bytes(BASE);
    assert!(
        !contains(&plain, &decode),
        "the unarmed splice emits no decode"
    );
    let at = after_compact_load(&plain);
    let n = decode.len();
    assert_eq!(colored.len(), plain.len() + n);
    assert_eq!(
        &colored[at..at + n],
        &decode[..],
        "the decode after the load"
    );
    assert_eq!(&colored[at + n..], &plain[at..], "the rest unchanged");
    // Cast: the 31-byte decode length
    assert_equal_but_shifted_rel32(&plain[..at], &colored[..at], n as i32);
}

/// Color flip: zb5's 55-byte head right after the compact load, its
/// `.slow` a `JMP` into the checked `jit_getfield` tail, both of its exits
/// on the join; it replaces the unarmed arm's 5-byte `JMP done`, and
/// everything else is the unarmed spliced arm's.
#[test]
fn zt23zb7_the_flip_spliced_getfield_has_the_head_and_the_helper_slow_branch() {
    let _flip = zgc_read_gate_flip_test_lock();
    if !unarmed_default() {
        return;
    }
    let Some((plain, flip)) = plain_and_colored(Some(CELL)) else {
        return;
    };
    let head = zgc_colored_flip_head_bytes(CELL, BASE);
    let at = after_compact_load(&plain);
    assert_eq!(plain[at], 0xE9, "the unarmed compact arm ends in JMP done");
    let added = ZGC_COLORED_FLIP_HEAD_LEN;
    assert_eq!(flip.len(), plain.len() + added);
    assert_eq!(&flip[at..at + 5], &head[..5], "TEST + JNS opcode");
    assert_eq!(
        &flip[at + 9..at + 51],
        &head[9..51],
        "cell, bad test, decode"
    );
    let slow_jmp = at + ZGC_COLORED_FLIP_HEAD_LEN;
    assert_eq!(flip[slow_jmp], 0xE9, ".slow: JMP to the helper tail");
    assert_eq!(
        &flip[slow_jmp + 5..],
        &plain[at + 5..],
        "the rest unchanged"
    );
    // Cast: the 55-byte growth
    assert_equal_but_shifted_rel32(&plain[..at], &flip[..at], added as i32);
    // Cast: offsets inside one small buffer
    let target = |rel_at: usize| (rel_at as i64 + 4 + i64::from(le32(&flip, rel_at))) as usize;
    let jns = target(at + ZGC_COLORED_FLIP_JNS_PATCH);
    let good = target(at + ZGC_COLORED_FLIP_JMP_PATCH);
    let slow = target(slow_jmp + 1);
    assert_eq!(jns, good, "plain / null and good words share the join");
    assert!(slow > slow_jmp + 5 && slow < jns, ".slow lands in the tail");
    let far = (HELPER as u64).to_le_bytes();
    let call_at = (slow..jns)
        .find(|&p| flip[p..].starts_with(&[0xE8, 0, 0, 0, 0]) || flip[p..].starts_with(&far));
    assert!(
        call_at.is_some(),
        "a helper call between .slow and the join"
    );
    assert!(
        !contains(&flip, &zgc_colored_slot_decode_bytes(BASE)),
        "no pinned decode"
    );
}

/// Refused shapes under the colored state: `false` and NOTHING emitted
/// (the caller keeps its helper-only sequence) for a volatile / referent
/// read, an untrusted receiver, a site with no compact row and a
/// non-reference descriptor. zt t32 (section 7): a primitive row of a
/// trusted receiver is the armed primitive arm instead (inline, no decode).
#[test]
fn zt23zb7_refused_spliced_shapes_emit_nothing_under_colored_stores() {
    let _open = ZgcColoredFieldLoadTestOverride::open(BASE, Some(CELL));
    let cases: [(u8, Option<(u32, bool)>, bool, bool); 4] = [
        (b'L', Some((C_OFF, true)), true, true),
        (b'L', Some((C_OFF, true)), false, false),
        (b'L', None, true, false),
        (b'I', Some((C_OFF, true)), true, false),
    ];
    for (tag, compact, trusted, vr) in cases {
        let mut c = compiler();
        let (ok, code) = emit(&mut c, tag, compact, trusted, vr);
        assert!(
            !ok,
            "tag={tag} compact={compact:?} trusted={trusted} vr={vr}: refused"
        );
        assert!(code.is_empty(), "a refused splice site emits nothing");
        assert_eq!(
            spliced_colored_ref_getfield_base(compact, tag, vr, trusted),
            None,
            "the predicate refuses it too"
        );
    }
    assert_eq!(
        spliced_colored_ref_getfield_base(Some((C_OFF, true)), b'[', false, true),
        guarded_inline_getfield_enabled().then_some(BASE),
        "an array-typed reference field is admitted"
    );
    if crate::x64::licm::zgc_armed_inline_primitive_fields_enabled()
        && guarded_inline_getfield_enabled()
    {
        let mut c = compiler();
        let (ok, code) = emit(&mut c, b'I', Some((C_OFF, false)), true, false);
        assert!(ok && !code.is_empty(), "armed primitive: inline");
        let decode = zgc_colored_slot_decode_bytes(BASE);
        assert!(!contains(&code, &decode), "no decode for a primitive");
    }
}

/// Unarmed and without the test seam (every default run): no spliced site
/// has a colored base, so the old guarded arm is all there is.
#[test]
fn zt23zb7_an_unarmed_process_offers_no_spliced_colored_base() {
    let _flip = zgc_read_gate_flip_test_lock();
    if zgc_inline_field_loads_gated() {
        return;
    }
    assert_eq!(
        spliced_colored_ref_getfield_base(Some((C_OFF, true)), b'L', false, true),
        None
    );
}

#[test]
fn zt23zb7_chained_and_nested_spliced_getfields_trust_exact_oop_marks() {
    let _flip = zgc_read_gate_flip_test_lock();
    if !guarded_inline_getfield_enabled() {
        return;
    }
    let _open = ZgcColoredFieldLoadTestOverride::open(BASE, None);

    // Chained `this.a.b`: `aload_0 (0x2a), getfield #1 (0xb4 0 1), getfield #2 (0xb4 0 2), areturn (0xb0)`.
    let chained_site = crate::InlineSite {
        callee_code: vec![0x2a, 0xb4, 0x00, 0x01, 0xb4, 0x00, 0x02, 0xb0, 0, 0],
        callee_code_len: 8,
        callee_max_locals: 1,
        callee_num_args: 1,
        callee_is_static: false,
        return_type: b'L',
        field_info: vec![(1, 0, b'L'), (4, 1, b'L')],
        compact_field_info: vec![(1, 40, true), (4, 48, true)],
        needs_heap: true,
        class_name: "pkg/Outer".to_string(),
        class_id: 10,
        method_name: "chain".to_string(),
        descriptor: "()Lpkg/Leaf;".to_string(),
        ..Default::default()
    };
    let mut c = compiler();
    c.stack_oop_marks_exact = true;
    c.num_locals = 1;
    c.base_spill_offset = 32;
    c.next_spill_offset = 32;
    c.spill_limit_offset = 256;
    // Push marked receiver on caller stack before `try_emit_inline_body`.
    c.stack_push(StackSlot::Frame(16), true);
    let start = c.buf.pos();
    assert!(
        c.try_emit_inline_body(0, &chained_site, 0),
        "chained splice emits"
    );
    let bytes = &c.buf.as_slice()[start..];
    let mut load1 = vec![0x48, 0x8B, 0x80];
    load1.extend_from_slice(&40u32.to_le_bytes());
    let mut load2 = vec![0x48, 0x8B, 0x80];
    load2.extend_from_slice(&48u32.to_le_bytes());
    assert!(contains(bytes, &load1), "first getfield emits inline");
    assert!(
        contains(bytes, &load2),
        "chained second getfield trusts exact stack_oop_marks and emits inline"
    );

    // Nested splice: outer static `wrap(Node) -> Leaf` (`aload_0, invokevirtual #1, areturn`)
    // splicing inner `Node.leaf() -> Leaf` (`aload_0, getfield #2, areturn`, compact offset 56).
    let inner_site = crate::InlineSite {
        callee_code: vec![0x2a, 0xb4, 0x00, 0x02, 0xb0, 0, 0],
        callee_code_len: 5,
        callee_max_locals: 1,
        callee_num_args: 1,
        callee_is_static: false,
        return_type: b'L',
        field_info: vec![(1, 0, b'L')],
        compact_field_info: vec![(1, 56, true)],
        needs_heap: true,
        class_name: "pkg/Node".to_string(),
        class_id: 11,
        method_name: "leaf".to_string(),
        descriptor: "()Lpkg/Leaf;".to_string(),
        ..Default::default()
    };
    let nested = crate::NestedSites::from(vec![crate::NestedInlineSite {
        callee_pc: 1,
        guard_class_id: 0,
        site: inner_site,
        ..Default::default()
    }]);
    let dummy_info = Box::new([0u64; 8]);
    let info_addr = Box::into_raw(dummy_info) as usize;
    let outer_site = crate::InlineSite {
        callee_code: vec![0x2a, 0xb6, 0x00, 0x01, 0xb0, 0, 0],
        callee_code_len: 5,
        callee_max_locals: 1,
        callee_num_args: 1,
        callee_is_static: true,
        return_type: b'L',
        resolved_invoke_infos: vec![crate::ResolvedInlineInvoke {
            callee_pc: 1,
            info_addr,
            num_jit_args: 1,
            return_type: b'L',
            ..Default::default()
        }],
        nested_sites: nested,
        needs_heap: true,
        class_name: "pkg/Wrap".to_string(),
        class_id: 12,
        method_name: "wrap".to_string(),
        descriptor: "(Lpkg/Node;)Lpkg/Leaf;".to_string(),
        ..Default::default()
    };
    let mut c2 = compiler();
    c2.stack_oop_marks_exact = true;
    c2.num_locals = 1;
    c2.base_spill_offset = 32;
    c2.next_spill_offset = 32;
    c2.spill_limit_offset = 256;
    c2.stack_push(StackSlot::Frame(16), true);
    let start2 = c2.buf.pos();
    let ok2 = c2.try_emit_inline_body(0, &outer_site, 0);
    // SAFETY: the pointer came from this test's own `Box::into_raw`, and is freed once.
    unsafe {
        drop(Box::from_raw(info_addr as *mut [u64; 8]));
    }
    assert!(ok2, "outer + nested splice emits");
    let bytes2 = &c2.buf.as_slice()[start2..];
    let mut load3 = vec![0x48, 0x8B, 0x80];
    load3.extend_from_slice(&56u32.to_le_bytes());
    assert!(
        contains(bytes2, &load3),
        "nested splice getfield trusts exact oop marks and emits inline"
    );
}
