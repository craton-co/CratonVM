
use super::*;
use crate::ir::{MemKind, SafepointSnapshot};

/// `for (k = 0; k < 16; k++) o = a[(i + k) & 7]` over the parameter `a`:
/// returns `(graph, region, entry ctrl, array param, element read)`.
fn masked_loop(mask: i64) -> (Graph, NodeId, NodeId, NodeId, NodeId) {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let a = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let i = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let region = g.add(Op::Merge, IrType::Control, vec![entry], Some(3));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k = g.add(Op::Phi, IrType::Int, vec![region, zero], None);
    let next = g.add(Op::Add, IrType::Int, vec![k, one], None);
    g.nodes[k as usize].inputs.push(next);
    let sixteen = g.add(Op::Const(16), IrType::Int, vec![], None);
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![k, sixteen], None);
    let iff = g.add(Op::If, IrType::Control, vec![region, cond], Some(5));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);
    let sum = g.add(Op::Add, IrType::Int, vec![i, k], None);
    let m = g.add(Op::Const(mask), IrType::Int, vec![], None);
    let idx = g.add(Op::And, IrType::Int, vec![sum, m], None);
    let el = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem0, a, idx],
        Some(9),
    );
    let _ka = g.add(Op::KeepAlive, IrType::Void, vec![stay, el], Some(12));
    g.nodes[region as usize].inputs.push(stay);
    let ret = g.add(Op::Return, IrType::Void, vec![exit], None);
    g.exit = ret;
    // The header's own snapshot: locals `[a, i, k]`.
    g.push_safepoint(SafepointSnapshot::new(3, vec![a, i, k], vec![], vec![]));
    (g, region, entry, a, el)
}

#[test]
fn a_constant_masked_access_over_an_invariant_array_gets_one_entry_guard() {
    let (mut g, region, entry, a, _) = masked_loop(7);
    // `loop_headers` classifies the back edge; ask it rather than guess.
    let headers = loop_headers(&g);
    let Some((_, e, backs)) = headers.iter().find(|(r, _, _)| *r == region).cloned() else {
        panic!("the hand-built loop must be recognised");
    };
    assert_eq!(e, entry);
    let plans = mask_predicate_plans(&mut g, region, entry, &backs);
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(plan.arrays, vec![a]);
    assert_eq!(plan.cmp, CmpOp::Lt);
    assert_eq!(g.nodes[plan.bound as usize].op, Op::Const(7));
    // The entry frame names `k` at its entry value.
    assert!(plan.frame.locals.contains(&a));
    assert!(!plan
        .frame
        .locals
        .iter()
        .any(|&v| g.nodes[v as usize].op == Op::Phi));
}

#[test]
fn a_negative_mask_proves_nothing_and_plants_nothing() {
    let (mut g, region, entry, _, _) = masked_loop(-1);
    let backs = loop_headers(&g)
        .into_iter()
        .find(|(r, _, _)| *r == region)
        .map(|(_, _, b)| b)
        .expect("the loop is recognised");
    assert!(mask_predicate_plans(&mut g, region, entry, &backs).is_empty());
}

/// nio21 wave 3 (lane L5): the planted guard proves the masked access by
/// graph shape alone, and only an access whose mask it covers.
#[test]
fn the_planted_guard_proves_the_masked_access_by_shape() {
    let (mut g, region, entry, _, el) = masked_loop(7);
    let backs = loop_headers(&g)
        .into_iter()
        .find(|(r, _, _)| *r == region)
        .map(|(_, _, b)| b)
        .expect("the loop is recognised");
    // No guard yet: nothing proves it.
    assert!(!mask_guard_proves_access(&g, &g.nodes[el as usize]));
    let plans = mask_predicate_plans(&mut g, region, entry, &backs);
    assert_eq!(plans.len(), 1);
    for plan in plans {
        assert_eq!(install_range_predicates(&mut g, plan), 1);
    }
    assert!(mask_guard_proves_access(&g, &g.nodes[el as usize]));
    // Widen the access's mask past the guard's constant: no longer proven.
    let idx = g.nodes[el as usize].inputs[3];
    let m = g.nodes[idx as usize].inputs[1];
    g.nodes[m as usize].op = Op::Const(15);
    assert!(!mask_guard_proves_access(&g, &g.nodes[el as usize]));
}

/// nio21 wave 5 (lane L5): `node_cannot_deopt` claims the proven masked
/// load exactly when the emission's elision switch is on, and never
/// before the guard exists or for an access the guard does not cover.
/// nio21 wave 7 (lane L5): the early plant is default ON (for the unroll
/// candidates only), `=0` the kill switch; so are the two switches it
/// serves.
/// nio21 wave 7 (lane L5, step 3): the lowering's cached proofs answer
/// exactly what the per-access proof answers, before and after the plant
/// and for a mask the guard does not cover.
#[test]
fn nio21w7_the_cached_proofs_agree_with_the_per_access_proof() {
    let (mut g, region, entry, _, el) = masked_loop(7);
    let agree = |g: &Graph, want: bool| {
        let n = &g.nodes[el as usize];
        assert_eq!(mask_guard_proves_access(g, n), want);
        assert_eq!(MaskGuardProofs::of(g).proves(g, n), want);
    };
    agree(&g, false);
    let backs = loop_headers(&g)
        .into_iter()
        .find(|(r, _, _)| *r == region)
        .map(|(_, _, b)| b)
        .expect("the loop is recognised");
    for plan in mask_predicate_plans(&mut g, region, entry, &backs) {
        assert_eq!(install_range_predicates(&mut g, plan), 1);
    }
    agree(&g, true);
    let idx = g.nodes[el as usize].inputs[3];
    let m = g.nodes[idx as usize].inputs[1];
    g.nodes[m as usize].op = Op::Const(15);
    agree(&g, false);
}

/// nio21 wave 7 (lane L5): a second plant (the late one, after an early
/// guard the unroller did not consume) adds nothing for an array the
/// existing guard already covers.
#[test]
fn nio21w7_the_late_plant_skips_an_array_an_early_guard_covers() {
    let (mut g, region, entry, _, _) = masked_loop(7);
    let backs = loop_headers(&g)
        .into_iter()
        .find(|(r, _, _)| *r == region)
        .map(|(_, _, b)| b)
        .expect("the loop is recognised");
    for plan in mask_predicate_plans(&mut g, region, entry, &backs) {
        assert_eq!(install_range_predicates(&mut g, plan), 1);
    }
    assert!(mask_predicate_plans(&mut g, region, entry, &backs).is_empty());
}

/// nio21 wave 6 (lane L5, L5W5-2): once the guard proves it, the fence
/// row's element load is one the full unroll may drop, together with its
/// `KeepAlive` and its private index (`(i + k) & 7`), and nothing the
/// clone set or the carried `k` needs.
// ── JIT r20 wave 19, lane yLoopPred (LOOPOPT20-2 / -3 / -6) ──

/// [`masked_loop`] with the opaque OSR merge the OSR door's build puts in
/// front of every covered header (`IrBuilder::build_opaque_osr_merge`):
/// `If(OsrEntryFlag)` on the entry, its arm and entry side joined by a
/// `Merge` at the header bci, which is the header's forward input.
/// Returns `(graph, region, that merge, element read)`.
fn masked_loop_behind_arm(mask: i64) -> (Graph, NodeId, NodeId, NodeId) {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let a = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let i = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let flag = g.add(
        Op::OsrEntryFlag { header_bci: 3 },
        IrType::Int,
        vec![entry],
        None,
    );
    let gate = g.add(Op::If, IrType::Control, vec![entry, flag], None);
    let from_entry = g.add(Op::Proj(1), IrType::Control, vec![gate], None);
    let arm = g.add(Op::Proj(0), IrType::Control, vec![gate], None);
    let pre = g.add(Op::Merge, IrType::Control, vec![from_entry, arm], Some(3));
    let region = g.add(Op::Merge, IrType::Control, vec![pre], Some(3));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k = g.add(Op::Phi, IrType::Int, vec![region, zero], None);
    let next = g.add(Op::Add, IrType::Int, vec![k, one], None);
    g.nodes[k as usize].inputs.push(next);
    let sixteen = g.add(Op::Const(16), IrType::Int, vec![], None);
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![k, sixteen], None);
    let iff = g.add(Op::If, IrType::Control, vec![region, cond], Some(5));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);
    let sum = g.add(Op::Add, IrType::Int, vec![i, k], None);
    let m = g.add(Op::Const(mask), IrType::Int, vec![], None);
    let idx = g.add(Op::And, IrType::Int, vec![sum, m], None);
    let el = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem0, a, idx],
        Some(9),
    );
    let _ka = g.add(Op::KeepAlive, IrType::Void, vec![stay, el], Some(12));
    g.nodes[region as usize].inputs.push(stay);
    let ret = g.add(Op::Return, IrType::Void, vec![exit], None);
    g.exit = ret;
    g.push_safepoint(SafepointSnapshot::new(3, vec![a, i, k], vec![], vec![]));
    (g, region, pre, el)
}

/// LOOPOPT20-3: on the optimizing OSR route the late plant takes a loop an
/// opaque arm enters through its pre-header, and anchors the guard on that
/// merge (which the arm falls into); a loop with no arm gets nothing there.
#[test]
fn yloop_loopopt20_3_the_osr_route_plants_only_behind_an_opaque_arm() {
    let despec = crate::deopt::DespecRegistry::new();
    let (mut g, region, pre, _) = masked_loop_behind_arm(7);
    assert!(super::super::entry_is_opaque_osr_arm(&g, pre));
    assert!(!super::super::entry_is_opaque_osr_arm(&g, region));
    g.optimize_osr_route = true;
    assert_eq!(plant_mask_predicates(&mut g, &despec, "T.m:()V", false), 1);
    assert!(
        mask_guards(&g).iter().any(|&(c, _, k)| c == pre && k == 7),
        "the guard is anchored on the merge the arm falls into"
    );
    let (mut h, _, _, _, _) = masked_loop(7);
    assert!(!super::super::entry_is_opaque_osr_arm(&h, h.entry));
    h.optimize_osr_route = true;
    assert_eq!(
        plant_mask_predicates(&mut h, &despec, "T.m:()V", false),
        0,
        "no arm: an OSR entry at the header would skip the guard"
    );
    let (mut h, _, entry, _, _) = masked_loop(7);
    assert_eq!(plant_mask_predicates(&mut h, &despec, "T.m:()V", false), 1);
    assert!(mask_guards(&h).iter().any(|&(c, _, _)| c == entry));
}

/// LOOPOPT20-6: the pure-body escape stops counting the pcs of the
/// planted predicate (its guard and length name their own loop-entry
/// frame) and of a pure node; a control node and an unnamed guard still
/// count.
#[test]
fn yloop_loopopt20_6_a_named_predicate_and_a_pure_node_read_no_flat_frame() {
    let (mut g, region, entry, _, _) = masked_loop(7);
    let backs = loop_headers(&g)
        .into_iter()
        .find(|(r, _, _)| *r == region)
        .map(|(_, _, b)| b)
        .expect("the loop is recognised");
    for plan in mask_predicate_plans(&mut g, region, entry, &backs) {
        assert_eq!(install_range_predicates(&mut g, plan), 1);
    }
    let guard = g
        .nodes
        .iter()
        .position(|n| matches!(n.op, Op::Guard { .. }))
        .expect("the planted guard") as NodeId;
    let cond = g.nodes[guard as usize].inputs[1];
    let len = g.nodes[cond as usize].inputs[1];
    assert_eq!(g.nodes[len as usize].op, Op::ArrayLength);
    let reads_none =
        |g: &Graph, id: NodeId| super::super::pc_reads_no_flat_frame(g, &g.nodes[id as usize]);
    assert!(
        reads_none(&g, guard),
        "the guard boxes its own loop-entry frame"
    );
    assert!(
        reads_none(&g, len),
        "the length's null check resolves its own frame"
    );
    assert!(reads_none(&g, cond), "a compare cannot deopt");
    assert!(
        !reads_none(&g, region),
        "a control node: an OSR entry stub seeds from the flat frame there"
    );
    let bare = g.add(
        Op::Guard { bci: 3 },
        IrType::Void,
        vec![entry, cond],
        Some(3),
    );
    assert!(
        !reads_none(&g, bare),
        "an unnamed guard boxes the flat frame"
    );
}

/// Build `code` (a static `(int[] t, int i) -> int`) and run the whole
/// optimizing pipeline with a de-spec registry, under `overrides`.
fn yloop_build_and_optimize(
    code: &[u8],
    code_len: usize,
    num_locals: usize,
    overrides: &[(&str, Option<&str>)],
) -> Graph {
    cratonvm_types::flags::with_thread_overrides(overrides, || {
        let mut builder = crate::ir::IrBuilder::new(2, num_locals);
        builder.set_param_types(&[IrType::Ref, IrType::Int]);
        let mut g = builder.build(code, code_len).expect("IR build");
        let despec = crate::deopt::DespecRegistry::new();
        super::super::optimize_with(
            &mut g,
            super::super::OptimizeContext {
                despec: Some(&despec),
                method_key: "R20YLoopPred.f:([II)I",
                osr_route: false,
            },
        );
        g
    })
}

#[test]
fn token_guard_proves_across_dominating_preheader_and_rejects_bypass() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let a = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c63 = g.add(Op::Const(63), IrType::Int, vec![], None);

    // Guard planted on `entry`, dominating a split `if_pre -> main_hdr`.
    let alen = g.add(Op::ArrayLength, IrType::Int, vec![entry, mem0, a], Some(1));
    let guard_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![c63, alen], None);
    let guard = g.add(
        Op::Guard { bci: 1 },
        IrType::Void,
        vec![entry, guard_cmp],
        Some(1),
    );
    let pre_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![c0, n], None);
    let pre_if = g.add(Op::If, IrType::Control, vec![entry, pre_cmp], Some(2));
    let into_main = g.add(Op::Proj(0), IrType::Control, vec![pre_if], None);
    let skip_main = g.add(Op::Proj(1), IrType::Control, vec![pre_if], None);

    let main_hdr = g.add(Op::Region, IrType::Control, vec![into_main, NO_NODE], None);
    let iv = g.add(Op::Phi, IrType::Int, vec![main_hdr, c0, NO_NODE], None);
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], None);
    let iff = g.add(Op::If, IrType::Control, vec![main_hdr, cond], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let main_exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    g.set_input(main_hdr, 1, stay);
    g.set_input(iv, 2, iv_next);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c63], None);
    let main_load = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![stay, mem0, a, idx, guard],
        None,
    );
    let post_join = g.add(
        Op::Merge,
        IrType::Control,
        vec![skip_main, main_exit],
        Some(10),
    );
    let post_idx = g.add(Op::And, IrType::Int, vec![n, c63], None);
    let post_load = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![post_join, mem0, a, post_idx, guard],
        None,
    );
    // Sibling branch from `start_if` bypasses `guard` before joining at `bad_join`.
    let split_if = g.add(Op::If, IrType::Control, vec![entry, pre_cmp], Some(15));
    let arm_true = g.add(Op::Proj(0), IrType::Control, vec![split_if], None);
    let arm_false = g.add(Op::Proj(1), IrType::Control, vec![split_if], None);
    let arm_guard = g.add(
        Op::Guard { bci: 16 },
        IrType::Void,
        vec![arm_true, guard_cmp],
        Some(16),
    );
    let bad_join = g.add(
        Op::Merge,
        IrType::Control,
        vec![arm_true, arm_false],
        Some(17),
    );
    let bad_load = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![bad_join, mem0, a, post_idx, arm_guard],
        None,
    );
    g.exit = g.add(
        Op::Return,
        IrType::Void,
        vec![post_join, post_load],
        Some(20),
    );

    let proofs = MaskGuardProofs::of(&g);
    assert!(
        proofs.proves(&g, &g.nodes[main_load as usize]),
        "preheader mask guard must prove 5-input unrolled load inside dominated loop"
    );
    assert!(
        proofs.proves(&g, &g.nodes[post_load as usize]),
        "preheader mask guard must prove 5-input load past main/skip merge"
    );
    assert!(
        !proofs.proves(&g, &g.nodes[bad_load as usize]),
        "guard on one branch of a diamond must NOT prove a load after an unguarded bypass"
    );
}

/// The live `ArrayLoad`s of `g`.
fn yloop_array_loads(g: &Graph) -> Vec<NodeId> {
    g.nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| matches!(n.op, Op::ArrayLoad(_)))
        .map(|(id, _)| id as NodeId)
        .collect()
}

#[test]
fn outer_entry_mask_guard_proves_main_and_post_split_pcless_loads() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let outer_entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let a = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let sixteen = g.add(Op::Const(16), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);

    // Preheader mask guard pinned on `outer_entry` before main/post split.
    let pre_len = g.add(Op::ArrayLength, IrType::Int, vec![outer_entry, mem0, a], Some(2));
    let pre_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![mask63, pre_len], Some(2));
    let _pre_guard = g.add(
        Op::Guard { bci: 2 },
        IrType::Void,
        vec![outer_entry, pre_cmp],
        Some(2),
    );

    let pre_cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![sixteen, n], None);
    let if_pre = g.add(Op::If, IrType::Control, vec![outer_entry, pre_cond], None);
    let into_main = g.add(Op::Proj(0), IrType::Control, vec![if_pre], None);
    let skip_main = g.add(Op::Proj(1), IrType::Control, vec![if_pre], None);

    // Main loop entered from `into_main`.
    let main_region = g.add(Op::Region, IrType::Control, vec![into_main, NO_NODE], Some(3));
    let i_main = g.add(Op::Phi, IrType::Int, vec![main_region, zero, NO_NODE], None);
    let main_cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_main, n], None);
    let main_if = g.add(Op::If, IrType::Control, vec![main_region, main_cond], Some(5));
    let main_stay = g.add(Op::Proj(0), IrType::Control, vec![main_if], None);
    let main_exit = g.add(Op::Proj(1), IrType::Control, vec![main_if], None);
    let main_idx = g.add(Op::And, IrType::Int, vec![i_main, mask63], None);
    let main_load = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![main_stay, mem0, a, main_idx],
        None,
    );
    let main_next = g.add(Op::Add, IrType::Int, vec![i_main, sixteen], None);
    g.set_input(main_region, 1, main_stay);
    g.set_input(i_main, 2, main_next);

    // Post loop entered from `join = Merge(main_exit, skip_main)`.
    let join = g.add(Op::Merge, IrType::Control, vec![main_exit, skip_main], None);
    let init_post = g.add(Op::Phi, IrType::Int, vec![join, i_main, zero], None);
    let post_region = g.add(Op::Region, IrType::Control, vec![join, NO_NODE], Some(10));
    let i_post = g.add(Op::Phi, IrType::Int, vec![post_region, init_post, NO_NODE], None);
    let post_cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_post, n], None);
    let post_if = g.add(Op::If, IrType::Control, vec![post_region, post_cond], Some(12));
    let post_stay = g.add(Op::Proj(0), IrType::Control, vec![post_if], None);
    let post_exit = g.add(Op::Proj(1), IrType::Control, vec![post_if], None);
    let post_idx = g.add(Op::And, IrType::Int, vec![i_post, mask63], None);
    let post_load = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![post_stay, mem0, a, post_idx],
        None,
    );
    let post_next = g.add(Op::Add, IrType::Int, vec![i_post, one], None);
    g.set_input(post_region, 1, post_stay);
    g.set_input(i_post, 2, post_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![post_exit], None);

    let proofs = MaskGuardProofs::of(&g);
    assert!(
        mask_guard_proves_access(&g, &g.nodes[main_load as usize]),
        "main pc-less ArrayLoad(Byte) must be proven by outer_entry mask guard"
    );
    assert!(
        proofs.proves(&g, &g.nodes[main_load as usize]),
        "MaskGuardProofs::of must agree on main pc-less ArrayLoad(Byte)"
    );
    assert!(
        mask_guard_proves_access(&g, &g.nodes[post_load as usize]),
        "post pc-less ArrayLoad(Byte) must be proven by outer_entry mask guard across join"
    );
    assert!(
        proofs.proves(&g, &g.nodes[post_load as usize]),
        "MaskGuardProofs::of must agree on post pc-less ArrayLoad(Byte)"
    );
}
