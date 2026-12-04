// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use cratonvm_jit::{
    jit_execution_enter, jit_execution_leave, jit_retirement_queue_len, reclaim_retired_jit_code,
    CompiledMethod, ExecutableBuffer, JitCache, RetainedCode,
};
use std::sync::Arc;

fn ret_body() -> CompiledMethod {
    let mut buf = ExecutableBuffer::new(64).expect("executable buffer");
    buf.emit(&[0xC3]); // RET
    CompiledMethod::new(buf)
}

#[test]
fn repeated_reader_handles_on_a_superseded_body_do_not_multiply_queue_entries() {
    let _ = reclaim_retired_jit_code();
    let cache = JitCache::new();
    let class: Arc<str> = Arc::from("r21w7/DedupSuperseded");
    let method: Arc<str> = Arc::from("m");
    let desc: Arc<str> = Arc::from("()V");
    let cid = cratonvm_types::ClassId::new(1);
    cache.put(class.clone(), method.clone(), desc.clone(), cid, ret_body());
    let bare = cache.get(&class, &method, &desc, cid).expect("published");

    let token = jit_execution_enter();
    cache.put(class.clone(), method.clone(), desc.clone(), cid, ret_body());
    let queued_after_supersede = jit_retirement_queue_len();
    assert!(
        queued_after_supersede >= 1,
        "superseded body must be held in the retirement queue while JIT is active"
    );

    for _ in 0..64 {
        let transient = RetainedCode::new(Arc::clone(&bare));
        drop(transient);
    }
    let queued_after_storm = jit_retirement_queue_len();
    jit_execution_leave(token);
    let _ = reclaim_retired_jit_code();

    assert_eq!(
        queued_after_storm, queued_after_supersede,
        "64 transient RetainedCode drops on an already-queued body must not grow the queue"
    );
    cache.clear_all();
    drop(RetainedCode::new(bare));
}
