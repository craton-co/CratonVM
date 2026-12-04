// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{MonitorTable, MONITOR_SHARDS};
use cratonvm_types::{self as types, ObjectHeader};
use std::sync::atomic::Ordering;

/// Is the index entry at `key` provably not the monitor of a live object at
/// `key`? See [`MonitorTable::prune_stale_after_gc`] for `survived`'s contract.
pub(super) fn index_key_is_stale(key: usize, survived: &dyn Fn(usize) -> bool) -> bool {
    if key == 0 || key & 7 != 0 {
        return false;
    }
    if !survived(key) {
        return true;
    }
    // SAFETY: `survived` answered true, so the heap parses an object header at
    // `key` (its contract), and the world is stopped: the load reads a live
    // object's mark word, or a word inside one.
    let mark = unsafe {
        (*(key as *const ObjectHeader))
            .mark_word
            .load(Ordering::Acquire)
    };
    let state = ObjectHeader::mark_state(mark);
    state == types::MARK_NEUTRAL || state == types::MARK_THIN_LOCKED
}

impl std::fmt::Debug for MonitorTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MonitorTable")
            .field("active_monitors", &self.indexed_monitor_count())
            .field("shards", &MONITOR_SHARDS)
            .finish()
    }
}
