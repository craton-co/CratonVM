// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{CmpOp, Graph, IrType, MemKind, Op, SafepointSnapshot};

#[test]
fn empty_box_diamond_rebases_a_virtual_arrays_store_anchor() {
    let mut g = Graph::empty(0);
    g.entry = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![g.entry], None);
    let cond = g.add(Op::Param(0), IrType::Int, vec![g.entry], None);
    let branch = g.add(Op::If, IrType::Control, vec![ctrl, cond], Some(2));
    g.box_value_of_pc_ranges.push((2, 3, 2, false));
    let hit = g.add(Op::Proj(0), IrType::Control, vec![branch], None);
    let miss = g.add(Op::Proj(1), IrType::Control, vec![branch], None);
    let merge = g.add(Op::Merge, IrType::Control, vec![hit, miss], None);
    let array = g.add(Op::Dead, IrType::Void, vec![], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![merge, cond], None);
    let mut recipes = ir_lower::ScalarReplacementMap::default();
    recipes.objects.insert(array, ir_lower::VirtualObjectInfo {
        class_id: 1,
        array_element_type: Some(0),
        num_fields: 1,
        field_values: vec![Some(cond)],
        new_ctrl: ctrl,
        store_ctrls: vec![merge],
        store_nodes: vec![array],
        store_fields: vec![Some((0, Some(cond)))],
        loop_phis: None,
        non_null_cond: None,
    });

    collapse_empty_box_diamonds(&mut g, Some(&mut recipes));

    assert_eq!(g.nodes[merge as usize].op, Op::Dead);
    assert_eq!(g.nodes[g.exit as usize].inputs[0], ctrl);
    assert_eq!(recipes.objects[&array].store_ctrls, vec![ctrl]);
}

fn invoke_info(class: &'static str, method: &'static str, desc: &'static str) -> usize {
    // LEAK(intentional): test-only; read by `ir_call_box_value_of` / `ir_call_hash_code`.
    Box::leak(Box::new(JitInvokeInfo {
        class_name: class,
        method_name: method,
        descriptor: desc,
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 0,
        owner_class_id: 0,
    })) as *const JitInvokeInfo as usize
}

#[test]
fn spliced_integer_diamond_folds_field_load_and_retires_empty_diamond_in_ea() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let x = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let low = g.add(Op::Const(-128), IrType::Int, vec![], Some(1));
    let high = g.add(Op::Const(127), IrType::Int, vec![], Some(1));
    let off = g.add(Op::Const(16), IrType::Int, vec![], Some(1));

    let cmp_lo = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![x, low], Some(2));
    let if_lo = g.add(Op::If, IrType::Control, vec![ctrl, cmp_lo], Some(2));
    let in_lo = g.add(Op::Proj(0), IrType::Control, vec![if_lo], Some(2));
    let miss_lo = g.add(Op::Proj(1), IrType::Control, vec![if_lo], Some(2));

    let cmp_hi = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![x, high], Some(3));
    let if_hi = g.add(Op::If, IrType::Control, vec![in_lo, cmp_hi], Some(3));
    let cache_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_hi], Some(3));
    let miss_hi = g.add(Op::Proj(1), IrType::Control, vec![if_hi], Some(3));

    let static_arr = g.add(
        Op::LoadStatic {
            class_id: 10,
            field_index: 0,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![cache_ctrl, mem],
        Some(4),
    );
    let idx = g.add(Op::Sub, IrType::Int, vec![x, low], Some(4));
    let cache_load = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![cache_ctrl, static_arr, static_arr, idx],
        Some(4),
    );

    let miss_merge = g.add(Op::Merge, IrType::Control, vec![miss_lo, miss_hi], Some(5));
    let new_box = g.add(
        Op::New {
            class_id: 11,
            num_fields: 1,
        },
        IrType::Ref,
        vec![miss_merge, mem],
        Some(5),
    );
    let store_val = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![miss_merge, new_box, new_box, off, x],
        Some(5),
    );

    let join = g.add(
        Op::Merge,
        IrType::Control,
        vec![cache_ctrl, miss_merge],
        Some(6),
    );
    let join_mem = g.add(
        Op::Phi,
        IrType::Memory,
        vec![join, cache_load, store_val],
        Some(6),
    );
    let box_phi = g.add(
        Op::Phi,
        IrType::Ref,
        vec![join, cache_load, new_box],
        Some(6),
    );

    let read_val = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![join, join_mem, box_phi, off],
        Some(8),
    );
    let after = g.add(
        Op::Call { info_ptr: 0 },
        IrType::Void,
        vec![join, read_val],
        Some(10),
    );
    let ret = g.add(Op::Return, IrType::Void, vec![join, after], Some(12));
    g.box_class_ids = (Some(11), None);
    g.box_value_of_pc_ranges = vec![(2, 6, 2, false)];
    g.entry = start;
    g.exit = ret;
    let array = g.add(Op::Dead, IrType::Void, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![box_phi, array],
        vec![read_val],
        vec![],
    ));

    assert!(detect_spliced_box_diamond(&g, box_phi).is_some());
    assert_eq!(fold_spliced_box_field_loads_and_unboxes(&mut g), 1);
    assert_eq!(g.nodes[read_val as usize].op, Op::Dead);
    assert_eq!(g.nodes[after as usize].inputs[1], join_mem);
    assert_eq!(g.safepoints[0].stack[0], x);

    let mut recipes = ir_lower::ScalarReplacementMap::default();
    recipes.objects.insert(array, ir_lower::VirtualObjectInfo {
        class_id: 1,
        array_element_type: Some(0),
        num_fields: 1,
        field_values: vec![Some(box_phi)],
        new_ctrl: ctrl,
        store_ctrls: vec![join],
        store_nodes: vec![array],
        store_fields: vec![Some((0, Some(box_phi)))],
        loop_phis: None,
        non_null_cond: None,
    });
    let mut sr_map = Some(recipes);
    let mut pinned = std::collections::HashSet::new();
    let ea_folded = ir_fold_box_phi_webs(&mut g, &mut sr_map, &mut pinned);
    assert_eq!(ea_folded, 1);
    assert_eq!(g.nodes[box_phi as usize].op, Op::Dead);
    assert_eq!(g.nodes[new_box as usize].op, Op::Dead);
    assert_eq!(g.nodes[store_val as usize].op, Op::Dead);
    assert_eq!(g.nodes[cache_load as usize].op, Op::Dead);
    assert_eq!(g.nodes[join as usize].op, Op::Dead);
    assert!(pinned.contains(&x));
    let sr = sr_map.expect("snapshot recipe created");
    let key = g.safepoints[0].locals[0];
    let array_recipe = &sr.objects[&array];
    assert_eq!(array_recipe.field_values, vec![Some(key)]);
    assert_eq!(array_recipe.store_fields, vec![Some((0, Some(key)))]);
    let info = sr
        .objects
        .get(&key)
        .expect("VirtualObjectInfo for snapshot");
    assert_eq!(
        info.array_element_type,
        Some(crate::deopt::AUTO_BOX_INTEGER_ATYPE)
    );
    assert_eq!(info.field_values, vec![Some(x)]);
}

#[test]
fn standalone_value_of_call_in_snapshot_folds_in_box_phi_webs() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let x = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let bi = invoke_info("java/lang/Integer", "valueOf", "(I)Ljava/lang/Integer;");
    let boxed = g.add(
        Op::Call { info_ptr: bi },
        IrType::Ref,
        vec![ctrl, mem, x],
        Some(2),
    );
    let after = g.add(
        Op::Call { info_ptr: 0 },
        IrType::Void,
        vec![ctrl, boxed],
        Some(5),
    );
    let ret = g.add(Op::Return, IrType::Void, vec![ctrl, x], Some(6));
    g.entry = start;
    g.exit = ret;
    g.push_safepoint(SafepointSnapshot::new(4, vec![boxed], vec![], vec![]));

    assert!(is_box_web_seed(&g, &g.nodes[boxed as usize]));
    let mut sr_map = None;
    let mut pinned = std::collections::HashSet::new();
    let folded = ir_fold_box_phi_webs(&mut g, &mut sr_map, &mut pinned);
    assert_eq!(folded, 1);
    assert_eq!(g.nodes[boxed as usize].op, Op::Dead);
    assert_eq!(g.nodes[after as usize].inputs[1], mem);
    assert!(pinned.contains(&x));
    let sr = sr_map.expect("VirtualObjectInfo for standalone Call(valueOf)");
    let key = g.safepoints[0].locals[0];
    assert_eq!(
        sr.objects[&key].array_element_type,
        Some(crate::deopt::AUTO_BOX_INTEGER_ATYPE)
    );
}

#[test]
fn non_box_single_field_diamond_is_not_folded() {
    let mut g = Graph::empty(0);
    g.box_class_ids = (Some(11), Some(12));
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let x = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let lim = g.add(Op::Const(10), IrType::Int, vec![], Some(1));
    let off = g.add(Op::Const(16), IrType::Int, vec![], Some(1));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![x, lim], Some(2));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp], Some(2));
    let c_arm = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let n_arm = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
    let static_arr = g.add(
        Op::LoadStatic {
            class_id: 10,
            field_index: 0,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![c_arm, mem],
        Some(3),
    );
    let cache_load = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c_arm, static_arr, static_arr, x],
        Some(3),
    );
    let new_obj = g.add(
        Op::New {
            class_id: 999,
            num_fields: 1,
        },
        IrType::Ref,
        vec![n_arm, mem],
        Some(4),
    );
    let _store = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![n_arm, new_obj, new_obj, off, x],
        Some(4),
    );
    let join = g.add(Op::Merge, IrType::Control, vec![c_arm, n_arm], Some(5));
    let phi = g.add(
        Op::Phi,
        IrType::Ref,
        vec![join, cache_load, new_obj],
        Some(5),
    );
    g.entry = start;
    g.exit = join;
    assert!(detect_spliced_box_diamond(&g, phi).is_none());
}

#[test]
fn real_jdk_indy_root_ref_box_diamond_with_null_guard_and_dead_splice_chain_folds() {
    let mut g = Graph::empty(1);
    g.box_class_ids = (Some(11), Some(12));
    g.box_value_of_pc_ranges = vec![(2, 5, 2, false)];
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let x = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let lim = g.add(Op::Const(127), IrType::Int, vec![], Some(1));
    let off = g.add(Op::Const(16), IrType::Int, vec![], Some(1));
    let cmp = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![x, lim], Some(2));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp], Some(2));
    let c_arm = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let n_arm = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));

    // `--real-jdk`: `IntegerCache.cache` loaded as `Op::IndyRootRef`.
    let cache_arr = g.add(
        Op::IndyRootRef {
            slot_addr: 0xFACE_0001,
        },
        IrType::Ref,
        vec![c_arm],
        Some(3),
    );
    let cache_load = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c_arm, mem, cache_arr, x],
        Some(3),
    );
    let new_obj = g.add(
        Op::New {
            class_id: 11,
            num_fields: 1,
        },
        IrType::Ref,
        vec![n_arm, mem],
        Some(4),
    );
    let store = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![n_arm, new_obj, new_obj, off, x],
        Some(4),
    );
    let join = g.add(Op::Merge, IrType::Control, vec![c_arm, n_arm], Some(5));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![join, mem, store], Some(5));
    let phi = g.add(
        Op::Phi,
        IrType::Ref,
        vec![join, cache_load, new_obj],
        Some(5),
    );

    // Null check and `b.hashCode()` field load on the diamond `phi`.
    let zero_ref = g.add(Op::Const(0), IrType::Ref, vec![], Some(6));
    let ne_cmp = g.add(
        Op::Cmp(CmpOp::Ne),
        IrType::Int,
        vec![phi, zero_ref],
        Some(6),
    );
    let null_guard = g.add(
        Op::Guard { bci: 6 },
        IrType::Void,
        vec![join, ne_cmp],
        Some(6),
    );
    let hc_load = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![join, mem_phi, phi, off],
        Some(7),
    );
    let ret = g.add(Op::Return, IrType::Void, vec![join, hc_load], Some(8));
    g.exit = ret;

    // An unconsulted `splice_state` snapshot naming `new_obj` (e.g. inside `Integer.valueOf`).
    let mut splice_sp = SafepointSnapshot::new(99, vec![new_obj], vec![], vec![]);
    splice_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: "java/lang/Integer.valueOf:(I)Ljava/lang/Integer;".to_string(),
                bci: 5,
                code_len: 32,
                max_locals: 1,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 5,
                code_len: 0,
                max_locals: 0,
                locals_len: 0,
                stack_len: 0,
            },
        ],
    }));
    splice_sp.post_call_only = true;
    g.push_safepoint(splice_sp);

    let mut sr_map = None;
    let mut pinned = std::collections::HashSet::new();
    let folded = ir_fold_box_phi_webs(&mut g, &mut sr_map, &mut pinned);
    assert!(
        folded >= 1,
        "box diamond with IndyRootRef cache, null guard, and unconsulted splice_state must fold"
    );
    assert_eq!(g.nodes[phi as usize].op, Op::Dead);
    assert_eq!(g.nodes[new_obj as usize].op, Op::Dead);
    assert_eq!(g.nodes[null_guard as usize].op, Op::Dead);
    assert_eq!(g.nodes[ret as usize].inputs[1], x);
}

#[test]
fn custom_integer_diamond_outside_value_of_range_is_not_folded() {
    let make_custom = |ranges: Vec<(usize, usize, usize, bool)>| {
        let mut g = Graph::empty(0);
        g.box_class_ids = (Some(11), Some(12));
        g.box_value_of_pc_ranges = ranges;
        let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
        let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
        let x = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
        let lim = g.add(Op::Const(2), IrType::Int, vec![], Some(1));
        let off = g.add(Op::Const(16), IrType::Int, vec![], Some(1));
        let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![x, lim], Some(2));
        let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp], Some(2));
        let c_arm = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
        let n_arm = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
        let static_arr = g.add(
            Op::LoadStatic {
                class_id: 10,
                field_index: 0,
                type_tag: b'[',
                is_volatile: false,
            },
            IrType::Ref,
            vec![c_arm, mem],
            Some(3),
        );
        let cache_load = g.add(
            Op::ArrayLoad(MemKind::Ref),
            IrType::Ref,
            vec![c_arm, static_arr, static_arr, x],
            Some(3),
        );
        let new_obj = g.add(
            Op::New {
                class_id: 11,
                num_fields: 1,
            },
            IrType::Ref,
            vec![n_arm, mem],
            Some(4),
        );
        let store = g.add(
            Op::Store(MemKind::Int),
            IrType::Memory,
            vec![n_arm, new_obj, new_obj, off, x],
            Some(4),
        );
        let join = g.add(Op::Merge, IrType::Control, vec![c_arm, n_arm], Some(5));
        let mem_phi = g.add(Op::Phi, IrType::Memory, vec![join, cache_load, store], Some(5));
        let phi = g.add(Op::Phi, IrType::Ref, vec![join, cache_load, new_obj], Some(5));
        let read_val = g.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            vec![join, mem_phi, phi, off],
            Some(6),
        );
        g.entry = start;
        g.exit = g.add(Op::Return, IrType::Void, vec![join, read_val], Some(7));
        (g, phi)
    };

    // Outside any spliced Box.valueOf range: must never fold.
    let (mut g_empty, phi_empty) = make_custom(Vec::new());
    assert!(detect_spliced_box_diamond(&g_empty, phi_empty).is_none());
    assert_eq!(fold_spliced_box_field_loads_and_unboxes(&mut g_empty), 0);
    let mut sr = None;
    let mut pinned = std::collections::HashSet::new();
    assert_eq!(ir_fold_box_phi_webs(&mut g_empty, &mut sr, &mut pinned), 0);

    // Compare `If` (pc=2) outside the spliced range [3..5]: must not fold.
    let (mut g_split, phi_split) = make_custom(vec![(3, 5, 3, false)]);
    assert!(detect_spliced_box_diamond(&g_split, phi_split).is_none());
    assert_eq!(fold_spliced_box_field_loads_and_unboxes(&mut g_split), 0);

    // Mismatched `is_long` (`Long.valueOf` range on `Integer` diamond): must not fold.
    let (mut g_wrong_kind, phi_wrong_kind) = make_custom(vec![(2, 5, 2, true)]);
    assert!(detect_spliced_box_diamond(&g_wrong_kind, phi_wrong_kind).is_none());
    assert_eq!(fold_spliced_box_field_loads_and_unboxes(&mut g_wrong_kind), 0);
}

fn build_real_jdk_box_offset_loop(osr_compile: bool) -> (Graph, ir::NodeId, ir::NodeId, ir::NodeId) {
    let mut g = Graph::empty(32);
    g.box_class_ids = (Some(11), None);
    g.box_value_of_pc_ranges = vec![(10, 15, 10, false)];
    g.plain_static_reads.insert((10, 1));
    g.osr_compile = osr_compile;
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let bound = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let zero_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one_i = g.add(Op::Const(1), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let c1000 = g.add(Op::Const(1000), IrType::Int, vec![], None);
    let low = g.add(Op::Const(-128), IrType::Int, vec![], None);
    let c128 = g.add(Op::Const(128), IrType::Int, vec![], None);
    let off = g.add(Op::Const(16), IrType::Int, vec![], None);

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0, ctrl0], Some(6));
    let hdr_mem = g.add(Op::Phi, IrType::Memory, vec![hdr, mem0, mem0], Some(6));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, zero_i, zero_i], Some(6));
    let sum = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, zero_l], Some(6));

    let hdr_sp = SafepointSnapshot::new(6, vec![iv, sum, bound], vec![], vec![]);
    g.push_safepoint(hdr_sp);
    g.nodes[hdr as usize].frame_snapshot = Some(0);

    let loop_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, bound], Some(6));
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, loop_cmp], Some(6));
    let body = g.add(Op::Proj(0), IrType::Control, vec![loop_if], Some(8));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![loop_if], None);

    let box_val = g.add(Op::Add, IrType::Int, vec![iv, c1000], Some(9));
    let cmp_lo = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![box_val, low], Some(10));
    let if_lo = g.add(Op::If, IrType::Control, vec![body, cmp_lo], Some(10));
    let in_lo = g.add(Op::Proj(0), IrType::Control, vec![if_lo], Some(10));
    let miss_lo = g.add(Op::Proj(1), IrType::Control, vec![if_lo], Some(10));

    let ls_high = g.add(
        Op::LoadStatic {
            class_id: 10,
            field_index: 1,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Int,
        vec![in_lo, hdr_mem],
        Some(11),
    );
    let cmp_hi = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![box_val, ls_high], Some(11));
    let if_hi = g.add(Op::If, IrType::Control, vec![in_lo, cmp_hi], Some(11));
    let cache_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_hi], Some(11));
    let miss_hi = g.add(Op::Proj(1), IrType::Control, vec![if_hi], Some(11));

    let cache_arr = g.add(
        Op::IndyRootRef {
            slot_addr: 0xFACE_0002,
        },
        IrType::Ref,
        vec![cache_ctrl],
        Some(12),
    );
    let cache_idx = g.add(Op::Add, IrType::Int, vec![box_val, c128], Some(12));
    let cache_load = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![cache_ctrl, ls_high, cache_arr, cache_idx],
        Some(12),
    );

    let miss_merge = g.add(Op::Merge, IrType::Control, vec![miss_lo, miss_hi], Some(13));
    let miss_mem = g.add(
        Op::Phi,
        IrType::Memory,
        vec![miss_merge, hdr_mem, ls_high],
        Some(13),
    );
    let new_box = g.add(
        Op::New {
            class_id: 11,
            num_fields: 1,
        },
        IrType::Ref,
        vec![miss_merge, miss_mem],
        Some(13),
    );
    let store_val = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![miss_merge, new_box, new_box, off, box_val],
        Some(13),
    );

    let join = g.add(
        Op::Merge,
        IrType::Control,
        vec![cache_ctrl, miss_merge],
        Some(14),
    );
    let join_mem = g.add(
        Op::Phi,
        IrType::Memory,
        vec![join, cache_load, store_val],
        Some(14),
    );
    let box_phi = g.add(
        Op::Phi,
        IrType::Ref,
        vec![join, cache_load, new_box],
        Some(14),
    );

    let read_val = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![join, join_mem, box_phi, off],
        Some(15),
    );
    let wide = g.add(Op::I2L, IrType::Long, vec![read_val], Some(16));
    let sum_next = g.add(Op::Add, IrType::Long, vec![sum, wide], Some(16));
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, one_i], Some(17));

    g.set_input(hdr, 1, join);
    g.set_input(hdr_mem, 2, join_mem);
    g.set_input(iv, 2, iv_next);
    g.set_input(sum, 2, sum_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum], Some(20));

    // Unconsultable spliced chain snapshot inside `Integer.valueOf` pinning
    // `cache_idx` (`v + 128`), `ls_high` (`IntegerCache.high`), and `cmp_hi`.
    let mut splice_sp = SafepointSnapshot::new(500, vec![cache_idx, ls_high], vec![cmp_hi], vec![]);
    splice_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: "java/lang/Integer.valueOf:(I)Ljava/lang/Integer;".to_string(),
                bci: 20,
                code_len: 32,
                max_locals: 1,
                locals_len: 1,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 9,
                code_len: 0,
                max_locals: 0,
                locals_len: 0,
                stack_len: 0,
            },
        ],
    }));
    splice_sp.post_call_only = true;
    g.push_safepoint(splice_sp);
    (g, cache_idx, cmp_lo, ls_high)
}

#[test]
fn box_offset_loop_retires_and_osr_collapses_after_snapshot_prune() {
    // 1) Method-entry compile (`osr_compile = false`): snapshot keeps diamond intact pre-prune,
    //    then post-prune collapse + cleanup retires to closed form and verifies cleanly.
    let (mut g, cache_idx, cmp_lo, ls_high) = build_real_jdk_box_offset_loop(false);
    let mut sr_map = None;
    let mut pinned = std::collections::HashSet::new();
    let folded = ir_fold_box_phi_webs(&mut g, &mut sr_map, &mut pinned);
    assert!(folded >= 1);
    assert_ne!(
        g.nodes[ls_high as usize].op,
        Op::Dead,
        "diamond must stay uncollapsed while a safepoint snapshot names ls_high"
    );
    crate::ir_optimize::post_prune_box_cleanup(&mut g, sr_map.as_ref(), &pinned, None, false, false);
    crate::ir_verify::verify_graph_at_phase(&g, "post-escape-analysis")
        .expect("pre-prune IR must verify");
    ir_prune_unconsumable_snapshots_described(&mut g, &[(500, 532, 0)], sr_map.as_ref());
    collapse_empty_box_diamonds(&mut g, sr_map.as_mut());
    crate::ir_optimize::post_prune_box_cleanup(&mut g, sr_map.as_ref(), &pinned, None, false, true);
    assert_eq!(g.nodes[ls_high as usize].op, Op::Dead);
    assert_eq!(g.nodes[cache_idx as usize].op, Op::Dead);
    assert_eq!(g.nodes[cmp_lo as usize].op, Op::Dead);
    assert!(!g.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(g.nodes.iter().any(|n| matches!(n.op, Op::Guard { bci: 6 })));
    crate::ir_verify::verify_graph_at_phase(&g, "post-escape-analysis")
        .expect("post-prune IR must verify");
    assert!(!ir_verify_reject_pre_lower(&g, sr_map.as_ref(), "OpCostRows", "box", "(I)J"));

    // 2) OSR compile (`osr_compile = true`): collapses `Integer.valueOf` branches and dead `(i+1000)+128`.
    let (mut g_osr, cache_idx_osr, cmp_lo_osr, ls_high_osr) = build_real_jdk_box_offset_loop(true);
    let mut sr_osr = None;
    let mut pinned_osr = std::collections::HashSet::new();
    let folded_osr = ir_fold_box_phi_webs(&mut g_osr, &mut sr_osr, &mut pinned_osr);
    assert!(folded_osr >= 1);
    assert_ne!(g_osr.nodes[ls_high_osr as usize].op, Op::Dead);
    crate::ir_verify::verify_graph_at_phase(&g_osr, "post-escape-analysis")
        .expect("pre-prune OSR IR must verify");
    ir_prune_unconsumable_snapshots_described(&mut g_osr, &[(500, 532, 0)], sr_osr.as_ref());
    collapse_empty_box_diamonds(&mut g_osr, sr_osr.as_mut());
    crate::ir_optimize::post_prune_box_cleanup(
        &mut g_osr,
        sr_osr.as_ref(),
        &pinned_osr,
        None,
        false,
        true,
    );
    assert_eq!(g_osr.nodes[ls_high_osr as usize].op, Op::Dead);
    assert_eq!(g_osr.nodes[cache_idx_osr as usize].op, Op::Dead);
    assert_eq!(g_osr.nodes[cmp_lo_osr as usize].op, Op::Dead);
    crate::ir_verify::verify_graph_at_phase(&g_osr, "post-escape-analysis")
        .expect("post-prune OSR IR must verify");
    assert!(!ir_verify_reject_pre_lower(
        &g_osr,
        sr_osr.as_ref(),
        "OpCostRows",
        "box",
        "(I)J"
    ));
}

#[test]
fn collapse_empty_box_diamonds_preserves_unrelated_loops_and_uninitialized_statics() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let cond = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![cond, zero], Some(1));
    let entry_if = g.add(Op::If, IrType::Control, vec![ctrl, cmp], Some(1));
    let arm_t = g.add(Op::Proj(0), IrType::Control, vec![entry_if], Some(2));
    let arm_f = g.add(Op::Proj(1), IrType::Control, vec![entry_if], Some(2));

    // Uninitialized `LoadStatic` (`class_id = 77` NOT in `static_initialized_classes`)
    // inside a non-box diamond (`entry_if` not in `box_value_of_pc_ranges`).
    let uninit_ls = g.add(
        Op::LoadStatic {
            class_id: 77,
            field_index: 0,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Int,
        vec![arm_t, mem],
        Some(3),
    );
    let ls_cmp = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![uninit_ls, zero], Some(4));
    let inner_if = g.add(Op::If, IrType::Control, vec![arm_t, ls_cmp], Some(4));
    let in_t = g.add(Op::Proj(0), IrType::Control, vec![inner_if], Some(4));
    let in_f = g.add(Op::Proj(1), IrType::Control, vec![inner_if], Some(4));
    let inner_m = g.add(Op::Merge, IrType::Control, vec![in_t, in_f], Some(5));
    let join = g.add(Op::Merge, IrType::Control, vec![inner_m, arm_f], Some(6));
    let mphi = g.add(Op::Phi, IrType::Memory, vec![join, uninit_ls, mem], Some(6));
    g.exit = g.add(Op::Return, IrType::Void, vec![join, zero, mphi], Some(7));

    collapse_empty_box_diamonds(&mut g, None);
    assert_ne!(
        g.nodes[uninit_ls as usize].op,
        Op::Dead,
        "uninitialized LoadStatic in non-box diamond must not be killed"
    );
    assert_ne!(g.nodes[join as usize].op, Op::Dead);
}
