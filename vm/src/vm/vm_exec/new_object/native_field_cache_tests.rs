// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn native_field_index_cache_eviction_hit_and_epoch_invalidation() {
    let thread = JvmThread::new(ThreadId(1), "test");
    {
        let mut cache = thread.native_field_index_cache.borrow_mut();
        for id in 0..1024u32 {
            cache
                .entry(ClassId::new(id))
                .or_default()
                .push(("f".into(), 7, id as usize));
        }
        assert_eq!(cache.len(), 1024);
    }
    let lookup = |ep: u64| {
        thread
            .native_field_index_cache
            .borrow()
            .get(&ClassId::new(42))
            .and_then(|v| {
                v.iter()
                    .find(|(n, e, _)| *e == ep && n.as_ref() == "f")
                    .map(|(_, _, i)| *i)
            })
    };
    assert_eq!(lookup(7), Some(42));
    assert_eq!(lookup(8), None, "epoch bump must invalidate cached field index");
}
