// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

/// Levenshtein distance, for [`closest_knob_name`].
pub(super) fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = Vec::with_capacity(b.len() + 1);
        cur.push(i + 1);
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The knob-read name closest to `name`, when one is close enough to be a
/// plausible misspelling (at most a fifth of the name's length, and at least
/// 2, edits away) and no other name is equally close. `None` rather than a
/// coin toss: a wrong hint invites a second inert run (the same rule
/// [`suggest`] follows for tokens).
pub fn closest_knob_name(name: &str) -> Option<&'static str> {
    let limit = (name.len() / 5).max(2);
    let mut best: Option<(usize, &'static str)> = None;
    let mut tied = false;
    let candidates = INVENTORY
        .iter()
        .flat_map(|e| [e.on_key, e.off_key].into_iter().flatten())
        .chain(SCALARS.iter().copied())
        .chain(Group::ALL.iter().map(|g| g.var()));
    for cand in candidates {
        let d = edit_distance(name, cand);
        if d == 0 || d > limit {
            continue;
        }
        match best {
            Some((bd, bn)) if d == bd && bn != cand => tied = true,
            Some((bd, _)) if d >= bd => {}
            _ => {
                best = Some((d, cand));
                tied = false;
            }
        }
    }
    if tied {
        None
    } else {
        best.map(|(_, n)| n)
    }
}

/// The one advisory line for `unclaimed` names, or `None` when there are none.
/// Names each variable and, where one is close, the knob it probably meant.
pub fn unclaimed_env_advisory(unclaimed: &[String]) -> Option<String> {
    if unclaimed.is_empty() {
        return None;
    }
    let shown: Vec<String> = unclaimed
        .iter()
        .map(|n| match closest_knob_name(n) {
            Some(k) => format!("{n} (did you mean {k}?)"),
            None => n.clone(),
        })
        .collect();
    Some(format!(
        "[cratonvm] {} CRATONVM_* variable(s) set but claimed by no knob, so IGNORED \
         (this run is NOT configured by them): {}. Silence with \
         CRATONVM_DBG=-deprecations.",
        unclaimed.len(),
        shown.join(", ")
    ))
}
