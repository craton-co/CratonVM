use super::*;

// ── The in-place shape (round 17 wave 1, lane monitor) ───────────────────
//
// Under `CRATONVM_JIT_IR_LOOP_LOCK_COARSEN_IN_PLACE`. The forked shape above
// keeps the ORIGINAL block on the slow arm and builds the fast arm out of
// clones, so every bci of the block exists twice, on two disjoint paths. The
// builder's snapshot at such a bci -- the first one there, which every by-bci
// reader of the lowering and of the VM's resume finds, and which the
// lowering's slot liveness merges into every site at that bci -- then names
// the SLOW arm's nodes while the fast arm's sites run without them. The
// partial unroller, whose per-copy frames this pass borrowed, never builds
// that: its copies follow each other on one path, so the first snapshot at a
// bci names copy 0's values, which dominate every later copy. Round 16 wave 16
// and round 17 (monitor5) measured the forked shape coarsening (`coarsened
// x4`) without one inline enter fewer at run time (1,999,000 in both arms of
// `R16MonitorCrowd uncontended-1t`, 23.93M vs 23.92M on
// `R16Monitor5InstanceBlock`) and slower timings, which reads as the
// coarsened compile not being the body that ran.
//
// This shape is the unroller's: the original body IS copy 0, and copies
// 1..K-1 follow it on the same path, each behind
//
// * the loop test, re-asked for the iteration it is about to run (`i_j < n`
//   on the counter entering it, the header's own `Cmp` with the counter
//   renamed). When it fails: `exit(o)`, then the header, which asks the same
//   question about the same values, gets the same answer and leaves the loop;
// * for a re-read monitor, the identity test of the forked shape.
//
// ```text
// header: i < n ?
// body:   o = getstatic S ; [guard o] ; enter(o) ; copy 0 (the original nodes)
//         i1 < n ?                       else exit(o) -> header
//         o1 = getstatic S ; o1 == o ?   else exit(o) -> header
//         copy 1 ; ... ; copy K-1 ; exit(o) -> header
// ```
//
// No fork: the last `n % K` iterations are a group that leaves early, so they
// are coarsened too, and the block exists K times rather than K + 1. Every
// early exit releases the one hold before the header, stamped with the frame
// of the iteration it ends (copy j-1's frame at the block's `monitorexit`;
// copy 0's is the builder's own), and the group's last exit takes copy K-1's.
// The JMM, frame, GC and inflation arguments of the forked shape hold as they
// stand: each copy's leaving node resumes into its own iteration holding `o`
// once (javac's catch-all releases exactly that hold on a throw); the elided
// `exit(o); enter(o)` between two copies has only the pure loop test and the
// plain re-read between them; the hold is bounded by K iterations with no
// call and no poll inside (the back-edge polls are on the edges INTO the
// header, after every exit).

/// Release copy 0's hold on control edge `ctrl` (memory `tok`) and rejoin the
/// header with `cur`, the values entering the iteration that did not start.
/// `frame`: the frame of the iteration the exit ends.
pub(in crate::ir_optimize) fn loop_block_exit_to_header(
    graph: &mut Graph,
    plan: &LoopBlockPlan,
    ctrl: NodeId,
    tok: NodeId,
    x_pc: Option<usize>,
    frame: Option<u32>,
    cur: &FxHashMap<NodeId, NodeId>,
) {
    let bx = graph.add(
        Op::MonitorExit,
        IrType::Memory,
        vec![ctrl, tok, plan.read],
        x_pc,
    );
    if let Some(snap) = frame {
        loop_block_stamp(graph, bx, snap);
    }
    graph.push_input(plan.header, ctrl);
    for &p in &plan.carried {
        let v = if p == plan.mem_phi {
            bx
        } else {
            cur.get(&p).copied().unwrap_or(p)
        };
        graph.push_input(p, v);
    }
}
