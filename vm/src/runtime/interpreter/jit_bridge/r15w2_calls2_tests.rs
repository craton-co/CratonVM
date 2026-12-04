use super::fall_through_resolves_more_calls;

fn body(inlined_sites: u32, direct: usize) -> cratonvm_jit::CompiledMethod {
    let mut buf = cratonvm_jit::ExecutableBuffer::new(64).unwrap();
    buf.emit(&[0xC3]); // ret -- metadata-only fixture, never executed
    let mut cm = cratonvm_jit::CompiledMethod::new(buf);
    cm.inline_tally.inlined_sites = inlined_sites;
    cm._direct_callee_entries = (0..direct).map(|i| 0x2000 + i).collect();
    cm
}

fn production_fn(sig: &str) -> String {
    let whole = concat!(
        include_str!("../jit_bridge/mod.rs"),
        "\n",
        include_str!("../jit_bridge/jit_verdicts.rs"),
        "\n",
        include_str!("../jit_bridge/osr_continuation.rs"),
        "\n",
        include_str!("../jit_bridge/compile_osr_body.rs"),
        "\n",
        include_str!("../jit_bridge/osr_exception_exit.rs"),
        "\n",
        include_str!("../jit_bridge/try_osr.rs"),
        "\n",
        include_str!("../jit_bridge/native_shadow_arms.rs"),
        "\n",
        include_str!("../jit_bridge/compile_optimizing_artifact.rs"),
        "\n",
        include_str!("../jit_bridge/never_run_static_exit_pcs.rs"),
        "\n",
        include_str!("../jit_bridge/try_jit_compile_callee_slow.rs"),
        "\n",
        include_str!("../jit_bridge/byte_array_field_declarer_admitted.rs"),
        "\n",
        include_str!("../jit_bridge/folded_handle_member_row.rs"),
        "\n",
        include_str!("../jit_bridge/callee_never_taken_rows.rs"),
        "\n",
        include_str!("../jit_bridge/mint_ldc_slots_at_offer.rs")
    )
    .replace("\r\n", "\n");
    let src = &whole;
    let start = src.find(sig);
    assert!(start.is_some(), "`{sig}` not found");
    let body = &src[start.unwrap_or(0)..];
    // `\u{7d}` is `}`: spelled so this line's braces balance for the
    // panic gates' line-by-line brace count (`scan_production_section`).
    body[..body.find("\n\u{7d}\n").map_or(body.len(), |e| e + 3)].to_string()
}

fn flat(s: &str) -> String {
    s.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}

/// A site spliced in one compile and direct-bound in the next trades one
/// count for the other. Wave 1's either-count rule kept both directions
/// (a replace on every refused supersede); the sum keeps neither, and still
/// keeps a body that resolves strictly more.
#[test]
fn a_splice_bind_trade_is_not_kept_in_either_direction() {
    assert!(!fall_through_resolves_more_calls(&body(1, 0), &body(0, 1)));
    assert!(!fall_through_resolves_more_calls(&body(0, 1), &body(1, 0)));
    assert!(!fall_through_resolves_more_calls(&body(2, 0), &body(0, 2)));
    assert!(fall_through_resolves_more_calls(&body(1, 1), &body(0, 1)));
    assert!(fall_through_resolves_more_calls(&body(0, 3), &body(2, 0)));
}

/// The published-body probe remains lookup-only. The enclosing binder may
/// additionally use the bounded static chain, and both inline resolvers
/// receive that same binder under the switch.
#[test]
fn the_in_place_callee_compile_pins_published_and_bounded_static_binds() {
    let lookup = flat(&production_fn("fn published_direct_callee_bind("));
    for compiles in [
        "try_compile",
        "try_jit_compile_callee",
        "compile_optimizing_artifact",
        "sync_direct_target",
        "eager_callee_chain",
    ] {
        assert!(
            !lookup.contains(compiles),
            "the lookup must not reach `{compiles}`"
        );
    }
    assert!(lookup.contains("jit_cache.get(&declaring_name,"));
    let door = flat(&production_fn("fn compile_optimizing_artifact("));
    assert!(door.contains("published_direct_callee_bind(shared,&c_cp.substituted_owners,"));
    assert!(
        door.contains("compile_unpublished_static_callee_bind(shared,&c_cp.substituted_owners,")
    );
    // `\u{7b}` is `{`, spelled for the panic gates' brace count.
    assert!(door.contains("callee_compiler:ifc_lookup_on\u{7b}Some(&c_direct_lookup)"));
    assert!(door.contains("inline_resolver:ifc_lookup_on\u{7b}Some(&c_inline_resolver)"));
    let spliced_bind = "Some(&c_direct_lookup_inasInlineDirectBind<'_>),";
    assert!(door.contains(&format!("{spliced_bind}Some(&c_cp.substituted_owners),")));
    // The bound bodies stay pinned until the callee's `put`.
    let pins = door.find("c_bind_pins.borrow_mut().push(body);");
    let put = door.find(".filter(|body|body.entry_ptr()asusize==entry)");
    assert!(pins.is_some() && put.is_some() && pins < put);
    // R12-4 on this door: a single-pass in-place body never replaces an
    // optimizing one published while it compiled.
    let keep = door.find(
        "compiled.keep_live_optimizing_body=crate::jit::tiered::keep_live_optimizing_body_enabled();",
    );
    assert!(keep.is_some() && keep < put);
}

/// CR15-4: both compiles on the optimizing door take their own verdict
/// right after the compile, on the declined path too (before the `?`),
/// and hand the enclosing one back after it.
#[test]
fn the_optimizing_door_takes_its_own_verdict_before_the_decline() {
    let door = flat(&production_fn("fn compile_optimizing_artifact("));
    let callee = door.find("letc_outer_verdict=");
    let callee_take = door.find("let_=cratonvm_jit::ir_evidence::take_last_verdict();");
    let callee_back = door.find("drop(c_outer_verdict);letmutcompiled=compiled?;");
    assert!(callee.is_some() && callee < callee_take && callee_take < callee_back);
    let outer = door.find("letouter_verdict=own_verdict_on.then(NestedVerdictHandOff::");
    let outer_take = door.find("letverdict=ifown_verdict_on\u{7b}cratonvm_jit::ir_evidence::");
    let outer_back = door.find("drop(outer_verdict);letcompiled=compiled?;");
    assert!(outer.is_some() && outer < outer_take && outer_take < outer_back);
    let osr = flat(&production_fn("fn build_osr_optimizing_artifact("));
    assert!(osr.contains("own_verdict.or_else(cratonvm_jit::ir_evidence::take_last_verdict)"));
}

#[test]
fn w4_publish_not_entrant_and_supersede_forward_every_door_are_default_on() {
    assert!(super::arm_not_entrant_at_publish_enabled());
    assert!(super::supersede_forward_every_door_enabled());
}

#[test]
fn w4_arm_published_entry_trip_arms_at_outside_drain_bar() {
    if !crate::jit::entry_counter::entry_trip_enabled()
        || !crate::jit::tiered::outside_c1_drain_c2_enabled()
    {
        return;
    }
    let shared = crate::vm::SharedVm::new(crate::config::VmConfig::default());
    let mut buf = cratonvm_jit::ExecutableBuffer::new(64).expect("exec buf");
    buf.emit(&[0xC3]);
    let mut cm = cratonvm_jit::CompiledMethod::new(buf);
    cm.used_ir_backend = false;
    let counter = Box::new(crate::jit::entry_counter::JitEntryCounter::new());
    cm._jit_entry_counter = Some(counter);
    let key = crate::jit::tiered::MethodKey::new("Test", "m", "()V");
    super::arm_published_entry_trip(&shared, &key, &cm);
    let expected = crate::jit::tiered::OUTSIDE_C1_DRAIN_C2_BAR
        .min(shared.jit.tiered_manager.c2_hotness_bar());
    assert_eq!(
        cm._jit_entry_counter
            .as_deref()
            .expect("entry counter")
            .trip_at(),
        expected
    );
}

#[test]
fn w4_baseline_promote_upgrades_loop_hot_c1_callee_to_ir() {
    use cratonvm_reader::attribute::{Attribute, CodeAttribute, LazyAttribute};
    use cratonvm_reader::class_access_flags::MethodAccessFlags;
    use cratonvm_reader::method::ClassFileMethod;
    use std::sync::Arc;

    let shared = crate::vm::SharedVm::new(crate::config::VmConfig::default());
    let owner = "cratonvm/test/W4BaselinePromoteOwner";
    let bytecode = vec![0x1A, 0xAC]; // iload_0; ireturn
    let cid = {
        let mut cm = shared.classes.class_manager.write();
        let cid = cm
            .try_ensure_synthetic_class(owner, 0)
            .expect("Compatible mode fabricates");
        let class = cm.class_store.get_mut(cid).expect("fabricated");
        class.state = crate::classloading::ClassState::Initialized;
        class.init_state.store(
            cratonvm_classloading::CLASS_INIT_INITIALIZED,
            std::sync::atomic::Ordering::Release,
        );
        class.methods.push(ClassFileMethod {
            access_flags: MethodAccessFlags::PUBLIC | MethodAccessFlags::STATIC,
            name: Arc::from("id"),
            descriptor: Arc::from("(I)I"),
            attributes: vec![LazyAttribute::Decoded(Attribute::Code(Box::new(
                CodeAttribute {
                    max_stack: 2,
                    max_locals: 2,
                    code: cratonvm_reader::ByteView::from_vec(bytecode.clone()),
                    exception_table: vec![],
                    attributes: vec![],
                },
            )))],
        });
        cid
    };

    let make_c1 = |back_edges: u64| -> Arc<cratonvm_jit::CompiledMethod> {
        let mut buf = cratonvm_jit::ExecutableBuffer::new(64).expect("exec buf");
        buf.emit(&[0xC3]);
        let mut cm = cratonvm_jit::CompiledMethod::new(buf);
        cm.used_ir_backend = false;
        let counter = Box::new(crate::jit::entry_counter::JitEntryCounter::new());
        if back_edges > 0 {
            // Write directly into back_edges atomic via offset helper.
            let be_ptr = (counter.base_addr()
                + crate::jit::entry_counter::JitEntryCounter::BACK_EDGE_OFFSET as usize)
                as *const std::sync::atomic::AtomicU64;
            unsafe { (*be_ptr).store(back_edges, std::sync::atomic::Ordering::Relaxed) };
        }
        cm._jit_entry_counter = Some(counter);
        Arc::new(cm)
    };

    let cold_c1 = make_c1(0);
    let cold_res = super::maybe_promote_published_baseline_callee(
        &shared,
        owner,
        cid,
        owner,
        cid,
        "id",
        "(I)I",
        &bytecode,
        Arc::clone(&cold_c1),
    );
    assert!(
        !cold_res.used_ir_backend && cold_res.artifact_id == cold_c1.artifact_id,
        "cold C1 callee must not be eagerly promoted to IR"
    );

    let mgr_key = crate::jit::tiered::MethodKey::with_class_id(cid, owner, "id", "(I)I");
    let c2 = crate::jit::tiered::CompilationTier::C2;
    assert_ne!(shared.jit.tiered_manager.current_tier(&mgr_key), c2);
    let bar = u64::from(shared.jit.tiered_manager.policy().c2_min_invocations).max(1);
    let hot_c1 = make_c1(bar);
    let hot_res = super::maybe_promote_published_baseline_callee(
        &shared,
        owner,
        cid,
        owner,
        cid,
        "id",
        "(I)I",
        &bytecode,
        Arc::clone(&hot_c1),
    );
    // A loop-hot C1 callee is offered to the optimizing tier. Its IR body
    // replaces the baseline, unless the IR acceptance gate keeps single-pass
    // for a body with no IR evidence (this `iload; ireturn` fixture): then the
    // baseline stays and the method is settled at C2 so it is not retried.
    let promoted = hot_res.used_ir_backend && hot_res.artifact_id != hot_c1.artifact_id;
    let settled = hot_res.artifact_id == hot_c1.artifact_id
        && shared.jit.tiered_manager.current_tier(&mgr_key) == c2;
    assert!(
        promoted || settled,
        "loop-hot C1 callee must be offered to full/ir (recorded refusal: {:?})",
        super::jit_verdicts::jit_verdicts(&shared).bail_reason_for(cid, owner, "id", "(I)I")
    );

    // Once settled at C2 (or IR-refused), repeated baseline promotion probes
    // from later optimizing callers must short-circuit without recompiling.
    let stale_c1 = make_c1(bar);
    let repeat_res = super::maybe_promote_published_baseline_callee(
        &shared,
        owner,
        cid,
        owner,
        cid,
        "id",
        "(I)I",
        &bytecode,
        Arc::clone(&stale_c1),
    );
    assert_eq!(
        repeat_res.artifact_id, stale_c1.artifact_id,
        "settled C2 callee must not be repeatedly recompiled by baseline promotion"
    );
}
