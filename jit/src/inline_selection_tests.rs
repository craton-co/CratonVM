use super::*;

fn site(code_len: usize, fields: usize, static_fields: usize, needs_heap: bool) -> InlineSite {
    InlineSite {
        callee_original_code: None,
        callee_original_handler_rows: Vec::new(),
        callee_always_taken_pcs: Vec::new(),
        callee_pruned_switch_edges: Vec::new(),
        callee_code: vec![0; code_len.saturating_add(2)],
        callee_code_len: code_len,
        callee_max_locals: 1,
        callee_num_args: 0,
        callee_is_static: true,
        return_type: b'V',
        field_info: (0..fields).map(|pc| (pc, 0, b'I')).collect(),
        field_decl_info: Vec::new(),
        compact_field_info: Vec::new(),
        static_field_info: (0..static_fields)
            .map(|pc| (pc, 1, 0, b'I', false))
            .collect(),
        ldc_info: Vec::new(),
        ldc2w_info: Vec::new(),
        ldc_fp_pcs: Vec::new(),
        needs_heap,
        class_name: "InlineCost".to_string(),
        class_id: 0,
        method_name: "leaf".to_string(),
        descriptor: "()V".to_string(),
        folded_handle_member: None,
        elided_invoke_pcs: Vec::new(),
        invoke_targets: Vec::new(),
        unloaded_static_call_pcs: Vec::new(),
        resolved_invoke_infos: Vec::new(),
        nested_sites: Vec::new().into(),
        ir_new_info: Vec::new(),
        ir_anewarray_info: Vec::new(),
        ir_typecheck_info: Vec::new(),
        ir_typecheck_final: Vec::new(),
        volatile_field_pcs: Vec::new(),
        final_field_pcs: Vec::new(),
        byte_array_field_pcs: Vec::new(),
        referent_load_pcs: Vec::new(),
        ir_ldc_ref_rows: Vec::new(),
        ir_getclass_compares: Vec::new(),
        callee_is_synchronized: false,
        ir_ldc_class_info: Vec::new(),
        ir_handler_rows: Vec::new(),
        ir_indy_rows: Vec::new(),
        ir_indy_capture_rows: Vec::new(),
        ir_indy_record_folds: Vec::new(),
        ir_indy_capture_sites: Vec::new(),
        ir_lambda_impl_rows: Vec::new(),
        callee_receiver_profile: Vec::new(),
        callee_never_taken_pcs: Vec::new(),
        callee_cold_arm_ranges: Vec::new(),
        callee_hot_path_pcs: Vec::new(),
        callee_invocations: 0,
        hidden: None,
        cha_class_set: Vec::new(),
        ir_caller_mirror_slot: 0,
        ir_security_walk_ignored: false,
        bounds_catch_leaf: None,
    }
}

#[test]
fn inline_selection_prices_backend_expansion() {
    assert_eq!(inline_site_expansion_cost(&site(10, 2, 1, true)), Some(34));
}

#[test]
fn inline_selection_rejects_oversized_or_expensive_leaf() {
    assert_eq!(
        inline_site_expansion_cost(&site(MAX_INLINE_BYTECODE_SIZE + 1, 0, 0, false)),
        None
    );
    // 35 + 11 fields * 6 + 4 = 105 > the cold cap of 96.
    assert_eq!(inline_site_expansion_cost(&site(35, 11, 0, true)), None);
}

// ── HotSpot three-tier shape (jit-inlining-and-ir-calls) ────────────

/// A callee between `MaxInlineSize` (35) and `FreqInlineSize` (325) is
/// rejected at a cold site and accepted at a hot one. This is the whole
/// point of the re-shape: before it, the flat 35-byte cap meant a 200-byte
/// method in the middle of a hot loop was treated exactly like one called
/// twice.
#[test]
fn hot_site_gets_freq_inline_size_allowance() {
    let s = site(200, 0, 0, false);
    assert_eq!(
        inline_site_expansion_cost_tiered(&s, false),
        None,
        "200 bytes must exceed MaxInlineSize at a cold site"
    );
    assert_eq!(
        inline_site_expansion_cost_tiered(&s, true),
        Some(200),
        "200 bytes is within FreqInlineSize at a hot site"
    );
    // The hot tier is still bounded — FreqInlineSize is a cap, not a licence.
    assert_eq!(
        inline_site_expansion_cost_tiered(
            &site(MAX_INLINE_BYTECODE_SIZE + 1, 0, 0, false),
            true
        ),
        None
    );
}

/// The cold tier is byte-for-byte the pre-re-shape behaviour, so an
/// unprofiled compile inlines identically. `inline_site_expansion_cost`
/// must agree with the tiered form at `site_is_hot == false`.
#[test]
fn cold_tier_matches_legacy_behaviour() {
    for (len, f, sf, heap) in [
        (10usize, 2usize, 1usize, true),
        (35, 0, 0, false),
        (36, 0, 0, false),
        (35, 5, 0, true),
    ] {
        let s = site(len, f, sf, heap);
        assert_eq!(
            inline_site_expansion_cost(&s),
            inline_site_expansion_cost_tiered(&s, false),
            "legacy entry point must delegate to the cold tier"
        );
    }
    // 36 bytes was rejected by the old flat cap and must still be rejected
    // when cold, even though the admission constant is now 325.
    assert_eq!(inline_site_expansion_cost(&site(36, 0, 0, false)), None);
}

/// A trivial callee (<= `MaxTrivialSize`) bypasses the SIZE cap in either
/// tier — but not the expansion ceiling, so a tiny body doing many field
/// loads is still priced honestly rather than waved through.
#[test]
fn trivial_callee_bypasses_size_cap_but_not_expansion_cap() {
    assert_eq!(
        inline_site_expansion_cost_tiered(&site(MAX_TRIVIAL_INLINE_SIZE, 0, 0, false), false),
        Some(MAX_TRIVIAL_INLINE_SIZE)
    );
    // 6-byte body, 16 field accesses → 6 + 96 = 102 > 96: rejected cold.
    assert_eq!(
        inline_site_expansion_cost_tiered(&site(MAX_TRIVIAL_INLINE_SIZE, 16, 0, false), false),
        None
    );
    // …but within the hot ceiling of 512.
    assert_eq!(
        inline_site_expansion_cost_tiered(&site(MAX_TRIVIAL_INLINE_SIZE, 16, 0, false), true),
        Some(102)
    );
}

/// `hot_loop_ranges` must recover each loop's HEADER by decoding the
/// back-edge branch, because `LoopTripProfile` records only the back-edge
/// pc. A site inside the recovered `[header, back_edge]` span is hot; one
/// outside it is not.
#[test]
fn hot_loop_range_recovers_header_from_backedge_branch() {
    // pc 0..7: loop body (a call site at pc 4)
    // pc 8:    goto -8  → back to pc 0   (0xa7, 0xff, 0xf8)
    // pc 11:   a call site AFTER the loop
    let mut code = vec![0u8; 16];
    code[8] = 0xa7;
    code[9] = 0xff;
    code[10] = 0xf8; // -8
    let mut prof = profile::MethodProfile::default();
    for _ in 0..INLINE_HOT_LOOP_BACKEDGES {
        prof.record_backedge(8);
    }
    let ranges = hot_loop_ranges(&code, code.len(), Some(&prof));
    assert_eq!(
        ranges,
        vec![(0usize, 8usize)],
        "header recovered from goto -8"
    );
    assert!(
        call_site_is_hot(4, &ranges, Some(&prof)),
        "site inside the loop is hot"
    );
    assert!(
        !call_site_is_hot(11, &ranges, Some(&prof)),
        "site after the loop is cold"
    );
}

/// A cold loop (below the back-edge threshold) yields no hot range, and a
/// FORWARD branch keyed in the profile is ignored rather than mistaken for
/// a back-edge — a forward target would otherwise produce an inverted span.
#[test]
fn hot_loop_ranges_ignore_cold_loops_and_forward_branches() {
    let mut code = vec![0u8; 16];
    code[8] = 0xa7;
    code[9] = 0xff;
    code[10] = 0xf8; // -8, a real back-edge
    let mut cold = profile::MethodProfile::default();
    for _ in 0..(INLINE_HOT_LOOP_BACKEDGES - 1) {
        cold.record_backedge(8);
    }
    assert!(hot_loop_ranges(&code, code.len(), Some(&cold)).is_empty());

    let mut forward_code = vec![0u8; 16];
    forward_code[2] = 0xa7;
    forward_code[3] = 0x00;
    forward_code[4] = 0x06; // +6 → forward
    let mut hot = profile::MethodProfile::default();
    for _ in 0..INLINE_HOT_LOOP_BACKEDGES {
        hot.record_backedge(2);
    }
    assert!(hot_loop_ranges(&forward_code, forward_code.len(), Some(&hot)).is_empty());

    // No profile at all ⇒ nothing hot ⇒ every budget is the legacy one.
    assert!(hot_loop_ranges(&code, code.len(), None).is_empty());
    assert!(!call_site_is_hot(4, &[], None));
}

/// Round 14 wave 3 (lane calls): `ifnull` / `ifnonnull` back edges close a
/// hot loop (`do { .. } while (p != null)`), and a backward `jsr` does not.
#[test]
fn hot_loop_ranges_take_null_test_back_edges_and_refuse_jsr() {
    let hot_at = |pc: usize| {
        let mut prof = profile::MethodProfile::default();
        for _ in 0..INLINE_HOT_LOOP_BACKEDGES {
            prof.record_backedge(pc);
        }
        prof
    };
    for op in [0xc6u8, 0xc7] {
        let mut code = vec![0u8; 16];
        code[8] = op;
        code[9] = 0xff;
        code[10] = 0xf8; // -8
        assert_eq!(
            hot_loop_ranges(&code, code.len(), Some(&hot_at(8))),
            vec![(0, 8)],
            "opcode {op:#x}"
        );
    }
    let mut jsr = vec![0u8; 16];
    jsr[8] = 0xa8;
    jsr[9] = 0xff;
    jsr[10] = 0xf8;
    assert!(hot_loop_ranges(&jsr, jsr.len(), Some(&hot_at(8))).is_empty());
}

/// Round 14 wave 5 (lane fixup2, RV4-4): the four loop-range readers share
/// `loop_back_edge_header`, so a `goto_w` loop is the same loop to all of
/// them, a backward `jsr_w` is a loop to none, operands cut off by
/// `code_len` decode to nothing, and a `code_len` past the slice does not
/// index out of bounds.
#[test]
fn loop_range_readers_agree_on_goto_w_and_refuse_jsr_w() {
    let hot_at = |pc: usize| {
        let mut prof = profile::MethodProfile::default();
        for _ in 0..INLINE_HOT_LOOP_BACKEDGES {
            prof.record_backedge(pc);
        }
        prof
    };
    // pc 0..7: loop body; pc 8: goto_w -8 (5 bytes); pc 13: after the loop.
    let mut code = vec![0u8; 16];
    code[8..13].copy_from_slice(&[0xc8, 0xff, 0xff, 0xff, 0xf8]);
    assert_eq!(loop_back_edge_header(&code, code.len(), 8), Some(0));
    assert_eq!(
        hot_loop_ranges(&code, code.len(), Some(&hot_at(8))),
        vec![(0, 8)]
    );
    assert_eq!(bytecode_loop_ranges(&code, code.len()), vec![(0, 8)]);
    assert_eq!(osr_entry_loop_ranges(&code, code.len(), 8), vec![(0, 8)]);
    assert_eq!(osr_entry_loop_ranges(&code, code.len(), 4), vec![(0, 8)]);
    assert!(bytecode_pc_in_loop(&code, code.len(), 4));
    assert!(!bytecode_pc_in_loop(&code, code.len(), 13));
    // Operands past `code_len`: not a branch.
    assert_eq!(loop_back_edge_header(&code, 12, 8), None);
    assert!(hot_loop_ranges(&code, 12, Some(&hot_at(8))).is_empty());
    // A `code_len` beyond the slice is clamped, never indexed.
    assert!(hot_loop_ranges(&code, 64, Some(&hot_at(40))).is_empty());
    assert_eq!(hot_loop_ranges(&code, 64, Some(&hot_at(8))), vec![(0, 8)]);

    let mut jsr_w = vec![0u8; 16];
    jsr_w[8..13].copy_from_slice(&[0xc9, 0xff, 0xff, 0xff, 0xf8]);
    assert_eq!(loop_back_edge_header(&jsr_w, jsr_w.len(), 8), None);
    assert!(hot_loop_ranges(&jsr_w, jsr_w.len(), Some(&hot_at(8))).is_empty());
    assert!(bytecode_loop_ranges(&jsr_w, jsr_w.len()).is_empty());
    assert!(!bytecode_pc_in_loop(&jsr_w, jsr_w.len(), 4));
}

/// The second hotness signal: a call site with a heavily-executed
/// receiver-type profile is hot even with no enclosing loop.
#[test]
fn hot_receiver_profile_marks_a_site_hot() {
    let mut prof = profile::MethodProfile::default();
    for _ in 0..INLINE_HOT_SITE_OBSERVATIONS {
        prof.record_receiver(4, 7);
    }
    assert!(call_site_is_hot(4, &[], Some(&prof)));
    assert!(!call_site_is_hot(5, &[], Some(&prof)));

    let mut lukewarm = profile::MethodProfile::default();
    for _ in 0..(INLINE_HOT_SITE_OBSERVATIONS - 1) {
        lukewarm.record_receiver(4, 7);
    }
    assert!(!call_site_is_hot(4, &[], Some(&lukewarm)));
}


/// A static call the resolver rowed only for an arm its prune feed called dead
/// (`if (x == 0) return; Q.m();` with the fall-through never taken) is a plain
/// call for a builder that declines the prune: it does not make the body
/// unbindable, and the body is still a leaf. Rowed live, the same call does.
#[test]
fn a_prune_dead_call_row_is_neither_unbindable_nor_a_call() {
    // 0 iload_0; 1 ifeq +6 (-> 7); 4 invokestatic #1; 7 return; 2 sentinels.
    let code = vec![0x1a, 0x99, 0x00, 0x06, 0xb8, 0x00, 0x01, 0xb1, 0, 0];
    let mut site = InlineSite {
        callee_code: code,
        callee_code_len: 8,
        callee_is_static: true,
        invoke_targets: vec![(
            4,
            InlineInvokeTarget {
                class_name: "p/Q".into(),
                method_name: "m".into(),
                descriptor: "()V".into(),
                invoke_kind: 3,
                ..Default::default()
            },
        )],
        ..Default::default()
    };
    assert!(ir_splice_body_has_unbindable_call(&site), "live row is unbindable");
    assert!(!ir_nested_hot_body_is_leaf(&site), "live row is a call");
    site.callee_always_taken_pcs = vec![1];
    assert!(!ir_splice_body_has_unbindable_call(&site));
    assert!(ir_nested_hot_body_is_leaf(&site));
}

/// javac's varargs boxing of a reflective call keeps its `valueOf` a call;
/// the same box handed to a proxy's handler, or not stored into an array,
/// keeps its splice.
#[test]
fn a_reflective_varargs_box_stays_a_call_and_nothing_else() {
    // 0: iload_0  1: invokestatic valueOf  4: aastore  5: invokevirtual ...  8
    let code = [0x1a, 0xb8, 0, 1, 0x53, 0xb6, 0, 2, 0xb1];
    let value_of = ("java/lang/Integer", "valueOf", "(I)Ljava/lang/Integer;");
    let invoke = Some(("java/lang/reflect/Method", "invoke"));
    assert!(reflective_varargs_box_site(&code, 9, 1, value_of, invoke));
    assert!(!reflective_varargs_box_site(
        &code,
        9,
        1,
        value_of,
        Some(("java/lang/reflect/InvocationHandler", "invoke"))
    ));
    let not_stored = [0x1a, 0xb8, 0, 1, 0x57, 0xb6, 0, 2, 0xb1];
    assert!(!reflective_varargs_box_site(&not_stored, 9, 1, value_of, invoke));
    assert!(!reflective_varargs_box_site(
        &code,
        9,
        1,
        ("java/lang/Integer", "parseInt", "(Ljava/lang/String;)I"),
        invoke
    ));
}

#[test]
fn nested_hot_cap_uses_the_receiver_rows_share_of_the_interpreter_window() {
    assert!(ir_nested_row_count_hot(160, 216));
    assert!(ir_nested_row_count_hot(64, 80));
    assert!(!ir_nested_row_count_hot(160, 1600));
    assert!(!ir_nested_row_count_hot(4, 4));
    assert!(!ir_nested_row_count_hot(255, 0));
    assert!(ir_nested_row_count_hot(256, 0));
}

#[test]
fn nested_hot_cap_keeps_profiled_path_sites_with_sparse_receiver_rows() {
    let code = [0x03, 0x99, 0x00, 0x04, 0xb1, 0xb1];
    let mut profile = profile::MethodProfile::default();
    profile.branches.insert(1, profile::BranchCounts { taken: 40, not_taken: 0 });
    let mut parent = site(code.len(), 0, 0, false);
    parent.callee_code = code.to_vec();
    parent.callee_invocations = 200;
    parent.callee_hot_path_pcs = splice_hot_path_pcs(&profile, &code, code.len());
    assert_eq!(ir_nested_row_hot_cap(&parent, 4, 1), MAX_INLINE_SIZE_COLD);
    assert_eq!(
        ir_nested_row_hot_cap(&parent, 5, 1),
        ir::GUARDED_SPLICE_HOT_MAX_BODY_BYTES,
    );
}

#[test]
fn standalone_profile_guarded_splice_keeps_string_prefix_sites_as_calls() {
    let mut profile = profile::MethodProfile::default();
    let mut counts = profile::ReceiverCounts::default();
    counts.insert(6, 512);
    profile.receivers.insert(10, counts);

    let mk_target = |method_name: &str, descriptor: &str, return_type: u8| InlineInvokeTarget {
        class_name: "java/lang/String".to_string(),
        method_name: method_name.to_string(),
        descriptor: descriptor.to_string(),
        num_jit_args: 5,
        return_type,
        invoke_kind: 0,
        declaring_class_id: 1,
        target_class_id: 6,
        resolved_class_id: 0,
        owner_class_id: 0,
        direct_entry: None,
    };

    let get_chars = mk_target("getChars", "(II[CI)V", b'V');
    assert_eq!(
        standalone_profile_guarded_splice(&get_chars, 10, Some(&profile), true, Some(6), &|_, _, _, _| {
            Some(site(20, 0, 0, false))
        }),
        None,
        "String.getChars stays a call for its inline prefix in standalone compiles too"
    );
}

#[test]
fn half_bimorphic_splices_single_resolvable_receiver_and_seed_ignores_initial() {
    let inst_site = || {
        let mut s = site(20, 0, 0, false);
        s.callee_is_static = false;
        s
    };
    let resolve_only_42 = |cid: u32, _: &str, _: &str, _: &str| (cid == 42).then(inst_site);
    let picked = ir_profile_half_bimorphic_site_capped(
        0xb6,
        true,
        Some((17, 42)),
        Some(&resolve_only_42),
        "java/io/Reader",
        "read",
        "()I",
        ir::GUARDED_SPLICE_MAX_BODY_BYTES,
    );
    assert_eq!(picked.map(|(_, cid)| cid), Some(42));

    let resolve_both = |_: u32, _: &str, _: &str, _: &str| Some(inst_site());
    assert!(
        ir_profile_half_bimorphic_site_capped(
            0xb6,
            true,
            Some((17, 42)),
            Some(&resolve_both),
            "java/io/Reader",
            "read",
            "()I",
            ir::GUARDED_SPLICE_MAX_BODY_BYTES,
        )
        .is_none(),
        "two resolvable bodies belong to two-body bimorphic planning, not half-bimorphic"
    );

    let seed = IcProfileSeedSite::new(
        7,
        "org/apache/tomcat/util/http/parser/HttpParser".into(),
        "readHostDomainName".into(),
        "(Ljava/io/Reader;)I".into(),
        12,
    )
    .with_initial_receiver(17, 64);
    assert_eq!(seed.seed_count(), 64);
    assert!(!seed.note_receiver(17), "already-profiled uninlinable class is ignored");
    assert!(seed.note_receiver(42), "new receiver class triggers profile seed");
}

#[test]
fn nested_hot_body_admitted_accepts_loop_free_effective_leaf_and_rejects_unspliced() {
    let mut parent = site(40, 0, 0, false);
    parent.callee_code = vec![0x00; 40];
    parent.callee_code[0] = 0xb8; // invokestatic at pc 0
    parent.callee_code[39] = 0xb1; // return
    parent.invoke_targets = vec![(
        0,
        InlineInvokeTarget {
            class_name: "p/Helper".into(),
            method_name: "h".into(),
            descriptor: "()V".into(),
            invoke_kind: 3,
            ..Default::default()
        },
    )];
    // Unspliced live call over cold cap: refused.
    assert!(!ir_nested_hot_body_admitted(&parent, 325));
    // Once that call is spliced with a loop-free leaf: admitted.
    parent.nested_sites = vec![NestedInlineSite {
        callee_pc: 0,
        guard_class_id: 0,
        bimorphic_second: None,
        polymorphic_extras: Vec::new(),
        site: site(8, 0, 0, true),
    }]
    .into();
    assert!(ir_nested_hot_body_admitted(&parent, 325));
    // With a backward branch (loop) in the nested child: refused.
    parent.nested_sites[0].site.callee_code = vec![0xa7, 0x00, 0x00, 0xb1];
    parent.nested_sites[0].site.callee_code_len = 4;
    assert!(!ir_nested_hot_body_admitted(&parent, 325));
}

#[test]
fn prune_cold_nested_caps_repeated_nontrivial_bodies_and_unspliced_loop_helpers() {
    // 1. A >MAX_INLINE_SIZE_COLD helper (`jj_add_error_token`, 80B) whose own loop
    //    contains an unspliced interface call must be pruned outside a caller loop
    //    even if `callee_hot_path_pcs` marks the call pc hot.
    let mut err_helper = site(80, 0, 0, false);
    err_helper.class_name = "org/apache/el/parser/ELParser".into();
    err_helper.class_id = 77;
    err_helper.method_name = "jj_add_error_token".into();
    err_helper.descriptor = "(II)V".into();
    err_helper.callee_code = vec![0x00; 80];
    // Loop header at pc 10: `invokeinterface #1` at pc 10, `goto -5` at pc 15 -> 10, `return` at pc 79.
    err_helper.callee_code[10] = 0xb9;
    err_helper.callee_code[13] = 1;
    err_helper.callee_code[15] = 0xa7;
    err_helper.callee_code[16] = 0xff;
    err_helper.callee_code[17] = 0xfb; // -5 -> 10
    err_helper.callee_code[79] = 0xb1;
    err_helper.invoke_targets = vec![(
        10,
        InlineInvokeTarget {
            class_name: "java/util/Iterator".into(),
            method_name: "hasNext".into(),
            descriptor: "()Z".into(),
            invoke_kind: 2,
            ..Default::default()
        },
    )];

    // 2. A >MAX_INLINE_SIZE_COLD straight-line scanner (`jj_scan_token`, 60B) repeated
    //    8 times across a lookahead root (`!in_loop`) keeps at most 4 copies spliced.
    let mut scan_helper = site(60, 0, 0, false);
    scan_helper.class_name = "org/apache/el/parser/ELParser".into();
    scan_helper.class_id = 77;
    scan_helper.method_name = "jj_scan_token".into();
    scan_helper.descriptor = "(I)Z".into();
    scan_helper.callee_code = vec![0x00; 60];
    scan_helper.callee_code[58] = 0x03;
    scan_helper.callee_code[59] = 0xac;

    let mut root = site(64, 0, 0, false);
    root.callee_code = vec![0x00; 64];
    root.callee_code[62] = 0x03;
    root.callee_code[63] = 0xac;
    let mut targets = Vec::new();
    let mut nested = Vec::new();
    let mut hot_pcs = Vec::new();

    // pc 0: call to `err_helper` on `callee_hot_path_pcs`.
    root.callee_code[0] = 0xb7;
    targets.push((
        0,
        InlineInvokeTarget {
            class_name: "org/apache/el/parser/ELParser".into(),
            method_name: "jj_add_error_token".into(),
            descriptor: "(II)V".into(),
            invoke_kind: 1,
            ..Default::default()
        },
    ));
    nested.push(NestedInlineSite {
        callee_pc: 0,
        guard_class_id: 0,
        site: err_helper,
        bimorphic_second: None,
        polymorphic_extras: Vec::new(),
    });
    hot_pcs.push(0);

    // pcs 4, 8, ..., 32: 8 calls to `scan_helper` on `callee_hot_path_pcs`.
    for i in 0..8usize {
        let pc = 4 + i * 4;
        root.callee_code[pc] = 0xb7;
        targets.push((
            pc,
            InlineInvokeTarget {
                class_name: "org/apache/el/parser/ELParser".into(),
                method_name: "jj_scan_token".into(),
                descriptor: "(I)Z".into(),
                invoke_kind: 1,
                ..Default::default()
            },
        ));
        nested.push(NestedInlineSite {
            callee_pc: pc,
            guard_class_id: 0,
            site: scan_helper.clone(),
            bimorphic_second: None,
            polymorphic_extras: Vec::new(),
        });
        hot_pcs.push(pc);
    }
    root.invoke_targets = targets;
    root.nested_sites = nested.into();
    root.callee_hot_path_pcs = hot_pcs;

    let dropped = ir_splice_prune_cold_nested_in_ctx(&mut root, false, false);
    assert_eq!(dropped, 5, "must drop 1 unspliced-loop helper + 4 excess repeated scan_helper copies");
    assert_eq!(root.nested_sites.len(), 4, "exactly 4 scan_helper copies must remain spliced");
    assert!(
        root.nested_sites.iter().all(|n| n.site.method_name == "jj_scan_token"),
        "jj_add_error_token must be pruned to a call"
    );
}

#[test]
fn deferred_new_hold_prevents_permanent_bail_listing_on_single_pass_refusal() {
    use std::sync::Arc;
    use cratonvm_jit_api::{CachedBytecodeMethod, CachedMethodParts};
    use cratonvm_reader::attribute::ExceptionTableEntry;
    use cratonvm_types::ClassId;

    // `new #5; dup; invokespecial #6 <init>()V; areturn`:
    // `#5` is `Deferred` (`any_deferred_new = true`) and `new_object_cp == 0`, so `IrBuilder::build`
    // returns `None` and arms `DeferredNewRetries::note_bail`, while single-pass fallback also
    // declines (`backend_attempted = true`).
    let bc: [u8; 9] = [
        0xbb, 0x00, 0x05, // 0: new #5 (unloaded StringCache$CharEntry)
        0x59, // 3: dup
        0xb7, 0x00, 0x06, // 4: invokespecial #6 <init>()V
        0xb0, // 7: areturn
        0x00,
    ];
    let cached = CachedBytecodeMethod::from_parts(CachedMethodParts {
        declaring_class_id: ClassId::new(77),
        class_name: Arc::from("org/apache/tomcat/util/buf/StringCache"),
        method_name: Arc::from("toString"),
        method_descriptor: Arc::from("(Lorg/apache/tomcat/util/buf/CharChunk;)Ljava/lang/String;"),
        source_file: None,
        code: Arc::from(bc.as_slice()),
        exception_table: Arc::from([].as_slice()),
        max_stack: 2,
        max_locals: 1,
        num_params: 1,
        is_synchronized: false,
        is_static: true,
    });

    extern "C" fn dummy_dispatch(_vm: i64, _info: i64, _args: i64, _n: i64) -> i64 {
        0
    }
    let mut helpers = crate::JitRuntimeHelpers::default();
    helpers.invoke_dispatch = dummy_dispatch as *const () as usize;
    helpers.new_object = 0x1000;
    helpers.new_object_cp = 0;

    let cp_new_site = |cp_idx: u16| -> Option<crate::JitNewSite> {
        (cp_idx == 5).then_some(crate::JitNewSite::Deferred {
            holder_class_id: 77,
            cp_idx: 5,
        })
    };
    let cp_invoke = |cp_idx: u16| -> Option<(String, String, String)> {
        (cp_idx == 6).then(|| {
            (
                "org/apache/tomcat/util/buf/StringCache$CharEntry".to_string(),
                "<init>".to_string(),
                "()V".to_string(),
            )
        })
    };

    let verdicts = crate::JitVerdictRegistry::default();
    let retries = crate::jfr_compile_decision::DeferredNewRetries::default();
    let mut req = crate::compile_request::CompileRequest::new(
        &cached,
        &helpers,
        crate::compile_request::CompileRealm {
            verdicts: &verdicts,
            deferred_new_retries: &retries,
            jdk_only_sinks: crate::jdk_only_sink::process_jdk_only_sinks(),
        },
    );
    let elidable_init = |_cp_idx: u16| false;
    req.optimize = true;
    req.ir_emit_calls = true;
    req.ir_emit_special_calls = true;
    req.cp_new_resolver = Some(&cp_new_site);
    req.cp_elidable_init_resolver = Some(&elidable_init);
    req.cp_invoke_resolver = Some(&cp_invoke);

    assert!(crate::try_compile_request(&req).is_none());
    assert_eq!(
        retries.held_count(),
        1,
        "unresolved `new` site must arm a held deferred-new retry"
    );
    assert!(
        !verdicts.is_bail_listed(
            cached.declaring_class_id,
            &cached.class_name,
            &cached.method_name,
            &cached.method_descriptor,
        ),
        "method holding a deferred-new retry must NOT be permanently bail-listed when single-pass fallback also declines"
    );
    verdicts.mark_bail_listed(
        cached.declaring_class_id,
        &cached.class_name,
        &cached.method_name,
        &cached.method_descriptor,
    );
    assert!(verdicts.is_bail_listed(
        cached.declaring_class_id,
        &cached.class_name,
        &cached.method_name,
        &cached.method_descriptor,
    ));
    verdicts.clear_bail_listed(
        cached.declaring_class_id,
        &cached.class_name,
        &cached.method_name,
        &cached.method_descriptor,
    );
    assert!(!verdicts.is_bail_listed(
        cached.declaring_class_id,
        &cached.class_name,
        &cached.method_name,
        &cached.method_descriptor,
    ));
}

#[test]
fn guarded_site_is_hot_recognizes_c1_truncated_dominant_path_in_elparser_reinit() {
    // Mirrors `ELParser.ReInit(Reader)`:
    //   0: aload_0; 1: getfield #1; 4: ifnonnull +10 -> 14
    //   7: aload_0; 8: invokevirtual #2 (cold init arm, 0 calls); 11: goto +7 -> 18
    //  14: aload_0; 15: invokevirtual #3 (dominant ReInit arm, 59 calls before C1 took over)
    //  18: return
    let code: [u8; 19] = [
        0x2a, // 0: aload_0
        0xb4, 0x00, 0x01, // 1: getfield #1
        0xc7, 0x00, 0x0a, // 4: ifnonnull +10 -> 14
        0x2a, // 7: aload_0
        0xb6, 0x00, 0x02, // 8: invokevirtual #2 (cold)
        0xa7, 0x00, 0x07, // 11: goto +7 -> 18
        0x2a, // 14: aload_0
        0xb6, 0x00, 0x03, // 15: invokevirtual #3 (dominant straight-line site)
        0xb1, // 18: return
    ];
    let mut prof = profile::MethodProfile::default();
    prof.note_code_len(code.len());
    prof.branches
        .insert(4, profile::BranchCounts { taken: 59, not_taken: 0 });
    prof.call_sites.insert(15, 59);
    let mut rec = profile::ReceiverCounts::default();
    rec.insert(1064, 59);
    prof.receivers.insert(15, rec);

    let ops = vec![(8usize, 2u16, 0xb6u8), (15usize, 3u16, 0xb6u8)];
    let ranked = ir_splice_order::profile_plan_order(&code, code.len(), &ops, Some(&prof));

    assert!(
        !ir_guarded_site_is_hot(Some(&ranked), Some(&prof), 8),
        "unreached cold arm at pc=8 must never be hot"
    );
    assert!(
        ir_guarded_site_is_hot(Some(&ranked), Some(&prof), 15),
        "dominant-path straight-line site at pc=15 (59/59 before C1 entry took over) must be hot"
    );
}



