// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

/// Static (profile-free) probabilities for the two successors of `blocks[b]`.
///
/// Returns `(P(successors[0]), P(successors[1]))`.
pub(super) fn static_branch_probs(
    blocks: &[Block],
    dom: &Dominators,
    loop_body: &[Option<Vec<bool>>],
    innermost: &[Option<usize>],
    freq: &BlockFrequencies,
    b: usize,
) -> (f64, f64) {
    let n = blocks.len();
    let s0 = blocks[b].successors[0];
    let s1 = blocks[b].successors[1];

    // Back-edge heuristic: an edge to a header that dominates this block closes
    // a loop, and a loop is entered to be repeated.
    let back0 = s0 < n && dom.dominates(s0, b);
    let back1 = s1 < n && dom.dominates(s1, b);
    if back0 != back1 {
        let header = if back0 { s0 } else { s1 };
        let trip = freq.trip.get(header).copied().unwrap_or(DEFAULT_TRIP_COUNT);
        let p_back = clamp_prob(1.0 - 1.0 / trip.max(1.0));
        return if back0 {
            (p_back, 1.0 - p_back)
        } else {
            (1.0 - p_back, p_back)
        };
    }

    // Loop-exit heuristic: leaving the innermost enclosing loop is the
    // improbable direction, by exactly the trip count that defines the loop.
    if let Some(h) = innermost.get(b).copied().flatten() {
        if let Some(body) = loop_body.get(h).and_then(|x| x.as_ref()) {
            let in0 = s0 < n && body[s0];
            let in1 = s1 < n && body[s1];
            if in0 != in1 {
                let trip = freq.trip.get(h).copied().unwrap_or(DEFAULT_TRIP_COUNT);
                let p_stay = clamp_prob(1.0 - 1.0 / trip.max(1.0));
                return if in0 {
                    (p_stay, 1.0 - p_stay)
                } else {
                    (1.0 - p_stay, p_stay)
                };
            }
        }
    }

    // Nothing to go on. An even split is deliberate: inventing a bias for a
    // branch nobody measured is how a static profile earns a worse layout than
    // no layout at all.
    (0.5, 0.5)
}

// ── Block layout ─────────────────────────────────────────────────────

/// The depth-first walk both the frequency propagation and the layout share.
pub(super) struct DfsResult {
    /// Blocks in reverse postorder — the entry block's tree first, then any
    /// block unreachable from the entry, each in its own reverse postorder.
    pub(super) order: Vec<usize>,
    /// `pos[b]` is `b`'s index in `order` (`usize::MAX` if absent).
    pub(super) pos: Vec<usize>,
    /// Reachable from block 0.
    pub(super) reachable: Vec<bool>,
    /// Edges whose target was on the DFS stack — the retreating edges. Every
    /// cycle contains at least one, and a natural loop's back edge (target
    /// dominates source) is retreating in *every* DFS.
    pub(super) retreating: Vec<(usize, usize)>,
}

/// Depth-first reverse postorder over the block CFG.
///
/// With `priority`, each block's successors are visited in **ascending**
/// priority. Reverse postorder emits a block immediately before the subtree of
/// its *last-visited* successor, so visiting cold-first puts the hottest
/// successor physically next — the fall-through — and sinks the cold subtree
/// behind it.
///
/// Iterative, with an explicit work stack: a recursive walk overflows the native
/// stack on a long chain of blocks, which is the same reason `topo_sort_block`
/// is iterative.
pub(super) fn dfs_layout(blocks: &[Block], priority: Option<&[f64]>) -> DfsResult {
    let n = blocks.len();
    let mut result = DfsResult {
        order: Vec::with_capacity(n),
        pos: vec![usize::MAX; n],
        reachable: vec![false; n],
        retreating: Vec::new(),
    };
    if n == 0 {
        return result;
    }

    let mut succ_order: Vec<Vec<usize>> = Vec::with_capacity(n);
    for blk in blocks {
        let mut ss: Vec<usize> = blk.successors.iter().copied().filter(|&s| s < n).collect();
        if let Some(pri) = priority {
            ss.sort_by(|&a, &b| {
                let fa = pri.get(a).copied().unwrap_or(0.0);
                let fb = pri.get(b).copied().unwrap_or(0.0);
                fa.partial_cmp(&fb)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.cmp(&b))
            });
        }
        succ_order.push(ss);
    }

    pub(super) const UNVISITED: u8 = 0;
    pub(super) const ON_STACK: u8 = 1;
    pub(super) const DONE: u8 = 2;
    let mut state = vec![UNVISITED; n];
    let mut stack: Vec<(usize, usize)> = Vec::new();

    // Block 0 is the entry and must stay at position 0, so it roots the first
    // walk; anything it cannot reach is walked afterwards and appended, never
    // prepended.
    let mut next_root = Some(0usize);
    // Blocks below `scan` are all visited, so the search for the next
    // unvisited root resumes there instead of restarting at 0 — the restart
    // made a method with many unreachable blocks quadratic in the block count.
    let mut scan = 0usize;
    while let Some(root) = next_root {
        let mut post: Vec<usize> = Vec::new();
        state[root] = ON_STACK;
        stack.push((root, 0));
        while let Some(&(b, edge)) = stack.last() {
            let frame = stack.len() - 1;
            if edge < succ_order[b].len() {
                stack[frame].1 = edge + 1;
                let s = succ_order[b][edge];
                if state[s] == UNVISITED {
                    state[s] = ON_STACK;
                    stack.push((s, 0));
                } else if state[s] == ON_STACK {
                    result.retreating.push((b, s));
                }
            } else {
                state[b] = DONE;
                post.push(b);
                stack.pop();
            }
        }
        let entry_tree = result.order.is_empty();
        for &b in post.iter().rev() {
            result.pos[b] = result.order.len();
            result.order.push(b);
            if entry_tree {
                result.reachable[b] = true;
            }
        }
        while scan < n && state[scan] != UNVISITED {
            scan += 1;
        }
        next_root = (scan < n).then_some(scan);
    }
    result
}

/// Compute a frequency-driven block order: `order[position] = block index`.
///
/// The result is a reverse postorder of the block CFG in which each block's
/// hottest successor is visited last, so it lands immediately after — the
/// fall-through — while cold subtrees sink behind it. Reverse postorder is not
/// an aesthetic choice: `ir_lower` reads `succ <= block_idx` as "this is a back
/// edge, emit a safepoint poll", and reverse postorder is exactly the property
/// that makes that test mean what it says.
///
/// Cold sinking is therefore bounded by that constraint. A cold block is moved
/// *behind the hot subtree that shares its predecessor*, not to the physical end
/// of the method: relocating it past its own successors would turn forward edges
/// into apparent back edges, and a layout pass may not manufacture safepoint
/// semantics.
///
/// Returns a structured [`Bailout`] rather than panicking or silently emitting a
/// broken order when the result fails its own validation; the caller keeps the
/// order it already had, which is always correct.
/// Is the reverse-postorder block layout on? Default yes; `=0` restores the
/// historical creation order, which is the arm every build before 2026-09-04
/// shipped.
pub(crate) fn rpo_layout_enabled() -> bool {
    true
}

/// Layouts applied, and layouts whose validation refused (leaving creation
/// order). A reordering that never fires and one that always refuses look the
/// same from outside.
pub(super) static RPO_LAYOUTS_APPLIED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub(super) static RPO_LAYOUTS_REJECTED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// `(applied, rejected)` counts for the reverse-postorder block layout.
pub fn rpo_layout_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        RPO_LAYOUTS_APPLIED.load(Relaxed),
        RPO_LAYOUTS_REJECTED.load(Relaxed),
    )
}

/// [`layout_blocks`] without the frequency priority: a plain DFS, so the result
/// is a reverse postorder and nothing else.
///
/// Kept separate from `layout_blocks` rather than folded in behind an
/// `Option<&freq>` so the hot-path arm's behaviour is byte-identical to what it
/// was; this one is reached only when that arm is off.
pub fn layout_blocks_rpo(
    blocks: &[Block],
    protected_regions: &[Vec<usize>],
) -> Result<Vec<usize>, Bailout> {
    let n = blocks.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let dfs = dfs_layout(blocks, None);
    if dfs.order.len() != n {
        return Err(Bailout::with_context(
            BailoutReason::Internal("rpo layout did not enumerate every block"),
            format!("laid out {} of {} blocks", dfs.order.len(), n),
        ));
    }
    let mut order = dfs.order.clone();
    repair_regions(&mut order, protected_regions, n)?;
    validate_order(blocks, &order, &dfs, protected_regions)?;
    Ok(order)
}

pub fn layout_blocks(
    blocks: &[Block],
    freq: &BlockFrequencies,
    protected_regions: &[Vec<usize>],
) -> Result<Vec<usize>, Bailout> {
    let n = blocks.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let dfs = dfs_layout(blocks, Some(&freq.freq));
    if dfs.order.len() != n {
        return Err(Bailout::with_context(
            BailoutReason::Internal("block layout did not enumerate every block"),
            format!("laid out {} of {} blocks", dfs.order.len(), n),
        ));
    }
    let mut order = dfs.order.clone();
    repair_regions(&mut order, protected_regions, n)?;
    validate_order(blocks, &order, &dfs, protected_regions)?;
    Ok(order)
}

/// Pull each protected region's members back together, contiguously, at the
/// position of its earliest member — keeping their laid-out relative order.
///
/// This is what stops cold-block sinking from lifting a block out of an
/// exception handler's protected range: a cold block inside the range is still
/// ordered after the hot ones *within* the range, but it cannot leave it.
pub(super) fn repair_regions(order: &mut Vec<usize>, regions: &[Vec<usize>], n: usize) -> Result<(), Bailout> {
    for region in regions {
        let mut members: Vec<usize> = region.iter().copied().filter(|&b| b < n).collect();
        members.sort_unstable();
        members.dedup();
        if members.len() < 2 {
            continue; // a region of one block is contiguous by definition
        }
        let pos = positions_of(order, n);
        if members.iter().any(|&b| pos[b] == usize::MAX) {
            return Err(Bailout::with_context(
                BailoutReason::Internal("protected region names a block outside the layout"),
                format!("region {members:?}"),
            ));
        }
        let mut by_pos = members.clone();
        by_pos.sort_by_key(|&b| pos[b]);
        let anchor = pos[by_pos[0]];
        let mut rebuilt: Vec<usize> = Vec::with_capacity(order.len());
        for (p, &b) in order.iter().enumerate() {
            if p == anchor {
                rebuilt.extend(by_pos.iter().copied());
            }
            if !members.contains(&b) {
                rebuilt.push(b);
            }
        }
        *order = rebuilt;
    }
    Ok(())
}

/// Check every property `ir_lower` and this module's own callers rely on:
/// the order is a permutation of the blocks, the entry stays first, no edge
/// that is not retreating runs backwards, and every protected region is
/// contiguous.
pub(super) fn validate_order(
    blocks: &[Block],
    order: &[usize],
    dfs: &DfsResult,
    regions: &[Vec<usize>],
) -> Result<(), Bailout> {
    let n = blocks.len();
    if order.len() != n {
        return Err(Bailout::with_context(
            BailoutReason::Internal("block layout changed the block count"),
            format!("{} positions for {} blocks", order.len(), n),
        ));
    }
    let mut pos = vec![usize::MAX; n];
    for (p, &b) in order.iter().enumerate() {
        if b >= n {
            return Err(Bailout::with_context(
                BailoutReason::Internal("block layout names a block that does not exist"),
                format!("position {p} holds b{b}"),
            ));
        }
        if pos[b] != usize::MAX {
            return Err(Bailout::with_context(
                BailoutReason::Internal("block layout repeats a block"),
                format!("b{b} at positions {} and {p}", pos[b]),
            ));
        }
        pos[b] = p;
    }
    if order.first() != Some(&0) {
        return Err(Bailout::new(BailoutReason::Internal(
            "block layout moved the entry block off position 0",
        )));
    }

    // Reverse-postorder property. Every backwards edge out of *reachable* code
    // must be one the DFS classified as retreating; that is what keeps
    // `ir_lower`'s `succ <= block_idx` safepoint-poll test meaning "back edge",
    // and it guarantees every loop still polls at least once per iteration.
    let retreating: std::collections::HashSet<(usize, usize)> =
        dfs.retreating.iter().copied().collect();
    for (b, blk) in blocks.iter().enumerate() {
        if !dfs.reachable[b] {
            continue; // dead code: an extra poll there is harmless
        }
        for &s in &blk.successors {
            if s >= n || pos[s] > pos[b] {
                continue;
            }
            if !retreating.contains(&(b, s)) {
                return Err(Bailout::with_context(
                    BailoutReason::Internal("block layout put a forward edge backwards"),
                    format!("edge b{b} -> b{s} at positions {} -> {}", pos[b], pos[s]),
                ));
            }
        }
    }

    for region in regions {
        let mut members: Vec<usize> = region.iter().copied().filter(|&b| b < n).collect();
        members.sort_unstable();
        members.dedup();
        if members.len() < 2 {
            continue;
        }
        let mut ps: Vec<usize> = members.iter().map(|&b| pos[b]).collect();
        ps.sort_unstable();
        let span = ps[ps.len() - 1] - ps[0] + 1;
        if span != ps.len() {
            return Err(Bailout::with_context(
                BailoutReason::Internal("block layout split a protected region"),
                format!("region {members:?} spans {span} positions"),
            ));
        }
    }
    Ok(())
}

/// Rewrite the block list, the node→block map and the frequency report into the
/// order's numbering.
///
/// Only called with an order that [`validate_order`] has accepted, so the
/// permutation is total; the recovery path exists because a scheduler that can
/// leave the block list half-moved is worse than one that gives up.
pub(super) fn apply_order(
    blocks: &mut Vec<Block>,
    node_to_block: &mut [usize],
    freq: &mut BlockFrequencies,
    order: &[usize],
) {
    let n = blocks.len();
    if order.len() != n || n == 0 {
        return;
    }
    let new_index = positions_of(order, n);
    if new_index.iter().any(|&p| p == usize::MAX) {
        return;
    }

    let mut slots: Vec<Option<Block>> = std::mem::take(blocks).into_iter().map(Some).collect();
    let mut reordered: Vec<Block> = Vec::with_capacity(n);
    for &b in order {
        match slots.get_mut(b).and_then(|slot| slot.take()) {
            Some(blk) => reordered.push(blk),
            None => break,
        }
    }
    if reordered.len() != n {
        // Unreachable after validation. Put every block back, in its original
        // order (each still carries its original `id`), and change nothing else
        // — the schedule stays exactly as it was.
        for slot in slots.iter_mut() {
            if let Some(blk) = slot.take() {
                reordered.push(blk);
            }
        }
        reordered.sort_by_key(|blk| blk.id);
        *blocks = reordered;
        return;
    }

    for (p, blk) in reordered.iter_mut().enumerate() {
        blk.id = p;
        for s in blk.successors.iter_mut() {
            if *s < n {
                *s = new_index[*s];
            }
        }
        for pred in blk.predecessors.iter_mut() {
            if *pred < n {
                *pred = new_index[*pred];
            }
        }
    }
    *blocks = reordered;

    for slot in node_to_block.iter_mut() {
        if *slot < n {
            *slot = new_index[*slot];
        }
    }

    // The frequency report is indexed by block, so it permutes with them.
    // `edge_prob` rows stay aligned with `successors` because the layout never
    // reorders a block's successor list — only the indices it names.
    let new_freq: Vec<f64> = order
        .iter()
        .map(|&b| freq.freq.get(b).copied().unwrap_or(0.0))
        .collect();
    let new_depth: Vec<u32> = order
        .iter()
        .map(|&b| freq.depth.get(b).copied().unwrap_or(0))
        .collect();
    let new_header: Vec<bool> = order
        .iter()
        .map(|&b| freq.is_loop_header.get(b).copied().unwrap_or(false))
        .collect();
    let new_trip: Vec<f64> = order
        .iter()
        .map(|&b| freq.trip.get(b).copied().unwrap_or(1.0))
        .collect();
    let new_probs: Vec<Vec<f64>> = order
        .iter()
        .map(|&b| freq.edge_prob.get(b).cloned().unwrap_or_default())
        .collect();
    freq.freq = new_freq;
    freq.depth = new_depth;
    freq.is_loop_header = new_header;
    freq.trip = new_trip;
    freq.edge_prob = new_probs;
}

// ── Layout measurement ───────────────────────────────────────────────

/// Invert an order into `pos[block] = position`.
pub(super) fn positions_of(order: &[usize], n: usize) -> Vec<usize> {
    let mut pos = vec![usize::MAX; n];
    for (p, &b) in order.iter().enumerate() {
        if b < n {
            pos[b] = p;
        }
    }
    pos
}

/// Estimated executions of `blocks[b]`'s `i`-th outgoing edge.
pub(super) fn edge_weight(freq: &BlockFrequencies, b: usize, i: usize) -> f64 {
    let f = freq.freq.get(b).copied().unwrap_or(0.0);
    let p = freq
        .edge_prob
        .get(b)
        .and_then(|row| row.get(i))
        .copied()
        .unwrap_or(0.0);
    f * p
}

/// Total estimated executions over every CFG edge — the denominator for the
/// fall-through fractions in [`LayoutReport`].
pub(super) fn total_edge_weight(blocks: &[Block], freq: &BlockFrequencies) -> f64 {
    let mut total = 0.0f64;
    for (b, blk) in blocks.iter().enumerate() {
        for i in 0..blk.successors.len() {
            total += edge_weight(freq, b, i);
        }
    }
    total
}

/// Edges whose target is the physically next block under `order`.
pub(super) fn count_fallthrough_edges(blocks: &[Block], order: &[usize]) -> usize {
    let n = blocks.len();
    let pos = positions_of(order, n);
    let mut count = 0usize;
    for (b, blk) in blocks.iter().enumerate() {
        if pos[b] == usize::MAX {
            continue;
        }
        for &s in &blk.successors {
            if s < n && pos[s] != usize::MAX && pos[s] == pos[b] + 1 {
                count += 1;
            }
        }
    }
    count
}

/// The same edges, weighted by how often they are estimated to execute.
pub(super) fn fallthrough_weight(blocks: &[Block], freq: &BlockFrequencies, order: &[usize]) -> f64 {
    let n = blocks.len();
    let pos = positions_of(order, n);
    let mut weight = 0.0f64;
    for (b, blk) in blocks.iter().enumerate() {
        if pos[b] == usize::MAX {
            continue;
        }
        for (i, &s) in blk.successors.iter().enumerate() {
            if s < n && pos[s] != usize::MAX && pos[s] == pos[b] + 1 {
                weight += edge_weight(freq, b, i);
            }
        }
    }
    weight
}

/// Cold blocks that ended up strictly later than they started.
pub(super) fn count_cold_sunk(freq: &BlockFrequencies, order: &[usize]) -> usize {
    let n = order.len();
    let pos = positions_of(order, n);
    (0..n)
        .filter(|&b| freq.is_cold(b) && pos[b] != usize::MAX && pos[b] > b)
        .count()
}
