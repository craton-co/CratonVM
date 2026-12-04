// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

/// OSR4-4 / OSR6-2 (lane osr7): add `n` to promotion census cell `cell`
/// (a `PROMOTE_CENSUS_*` index). Counted at COMPILE time, so a compile later
/// discarded still counts: the cells say how often a shape was met, not how
/// much installed code it produced. Out-of-range cells are ignored.
pub fn note_promote_census(cell: usize, n: u64) {
    if cell < PROMOTE_CENSUS_CELLS {
        ELIDED[3 + cell].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The promotion census, in `PROMOTE_CENSUS_*` order.
pub fn promote_census() -> [u64; PROMOTE_CENSUS_CELLS] {
    std::array::from_fn(|i| ELIDED[3 + i].load(std::sync::atomic::Ordering::Relaxed))
}

/// Count one range-pass refusal, by reason. Called from the emitter so a
/// discarded compile contributes nothing.
pub fn note_range_refusal(code: u8) {
    if let Some(c) = REFUSALS.get(code as usize) {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// `(reason, count)` for every non-zero refusal reason, worst first.
pub fn refusal_census() -> Vec<(&'static str, u64)> {
    let mut v: Vec<(&'static str, u64)> = (1u8..6)
        .map(|c| {
            (
                refusal_name(c),
                REFUSALS[c as usize].load(std::sync::atomic::Ordering::Relaxed),
            )
        })
        .filter(|(_, n)| *n > 0)
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

/// Count one range-proved elision. Called from the emitter, alongside
/// [`note_check`], so a discarded compile contributes nothing.
pub fn note_range_proved() {
    RANGE_PROVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// How many elided bounds checks the range pass proved, of `census().2`.
pub fn range_census() -> u64 {
    RANGE_PROVED.load(std::sync::atomic::Ordering::Relaxed)
}

/// IROPS3-2 (lane osr5): count one clamp-proved elision (also counted by
/// [`note_range_proved`]). Called from the emitter.
pub fn note_clamp_proved() {
    ELIDED[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// IROPS3-2: how many of [`range_census`]'s elisions the clamp arm proved.
pub fn clamp_census() -> u64 {
    ELIDED[2].load(std::sync::atomic::Ordering::Relaxed)
}

/// Record one guard-pair decision. `which` is 0 for the null check, 1 for the
/// bounds check.
pub fn note_check(which: usize, elided: bool) {
    let table: &[std::sync::atomic::AtomicU64] = if elided { &ELIDED[..2] } else { &EMITTED };
    table[which].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if elided {
        crate::ir_evidence::note(crate::ir_evidence::Transform::GuardElided);
    }
}

/// `(null_elided, null_emitted, bounds_elided, bounds_emitted)`.
pub fn census() -> (u64, u64, u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (
        ELIDED[0].load(Relaxed),
        EMITTED[0].load(Relaxed),
        ELIDED[1].load(Relaxed),
        EMITTED[1].load(Relaxed),
    )
}
