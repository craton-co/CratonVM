use super::*;

fn test_cpu(lse: bool) -> Aarch64CpuFeatures {
    Aarch64CpuFeatures {
        has_asimd: true,
        has_lse: lse,
        has_crc32: true,
        dczva_64: true,
    }
}

#[test]
fn target_regs_never_exposes_x18_or_ip_as_allocatable() {
    for &r in &TargetRegs::CALLER_SAVED_GPRS {
        assert!(TargetRegs::is_allocatable_gpr(r));
        assert_ne!(r.enc(), 16);
        assert_ne!(r.enc(), 17);
        assert_ne!(r.enc(), 18);
        assert!(r.enc() < 27);
    }
    for &r in &TargetRegs::CALLEE_SAVED_GPRS {
        assert!(TargetRegs::is_allocatable_gpr(r));
        assert!(TargetRegs::is_callee_saved_gpr(r));
        assert_ne!(r.enc(), 18);
    }
    assert!(!TargetRegs::is_allocatable_gpr(Reg::X16));
    assert!(!TargetRegs::is_allocatable_gpr(Reg::X17));
    assert!(!TargetRegs::is_allocatable_gpr(Reg::X18));
    assert!(!TargetRegs::is_allocatable_gpr(Reg::X27));
    assert!(!TargetRegs::is_allocatable_gpr(Reg::X28));
    assert!(!TargetRegs::is_allocatable_gpr(Reg::X29));
    assert!(!TargetRegs::is_allocatable_gpr(Reg::X30));
}

#[test]
fn verifier_rejects_x18_and_brk_and_allows_v18_and_literal_data() {
    let mut m = A64Masm::new(test_cpu(true));
    // V18 (NEON/FP register 18) is completely legal, while X18 is forbidden!
    m.emit_raw(|e| e.fadd_d(FpReg::D18, FpReg::D18, FpReg::D0));
    // A literal-pool constant whose bytes happen to look like an X18 instruction or BRK is data, not code!
    m.mov_imm64(Reg::X0, 0xD420_0000_9100_0252);
    m.ret();
    let ok = m.finish(0, &[]);
    assert!(ok.is_some(), "V18 and literal-pool data must pass verification");

    // Direct use of X18 via A64Masm fails immediately:
    let mut bad = A64Masm::new(test_cpu(true));
    bad.mov_rr(Reg::X18, Reg::X0);
    bad.ret();
    assert!(bad.finish(0, &[]).is_none());

    // Sneaking X18 or BRK through raw emission is caught by `verify_assembled_code`!
    let mut raw_x18 = A64Masm::new(test_cpu(true));
    raw_x18.emit_raw(|e| e.add(Reg::X0, Reg::X1, Reg::X18));
    raw_x18.ret();
    assert!(raw_x18.finish(0, &[]).is_none());

    let mut raw_brk = A64Masm::new(test_cpu(true));
    raw_brk.emit_raw(|e| e.brk(1));
    raw_brk.ret();
    assert!(raw_brk.finish(0, &[]).is_none());
}

#[test]
fn branch_relaxation_widens_tbz_over_32kb_and_bcond_over_1mb() {
    // 1. TBZ has ±32 KiB short range (8192 instructions). Put 9000 NOPs (36 KiB)
    //    between TBZ and its target and verify automatic relaxation succeeds!
    let mut m = A64Masm::new(test_cpu(true));
    let far = m.new_label();
    m.tbz(Reg::X0, 3, far);
    for _ in 0..9_000 {
        m.emit_raw(|e| e.nop());
    }
    m.bind(far);
    m.ret();
    let assembled = m.finish(0, &[]).expect("TBZ over 36 KiB must auto-relax");
    // Relaxed TBZ emits TBNZ +8 (word 0) followed by B far (word 1):
    let w0 = u32::from_le_bytes(assembled.bytes[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(assembled.bytes[4..8].try_into().unwrap());
    assert_eq!(w0 & 0x7F00_0000, 0x3700_0000, "first word must be inverted TBNZ");
    assert_eq!(w1 >> 26, 0b000101, "second word must be unconditional B");

    // 2. B.cond has ±1 MiB short range (262,144 instructions). Put 270,000 NOPs
    //    between B.EQ and its target and verify automatic relaxation + inline literal fallback!
    let mut m2 = A64Masm::new(test_cpu(true));
    let very_far = m2.new_label();
    m2.mov_imm64(Reg::X1, 0x1234_5678_9ABC_DEF0);
    m2.b_cond(Cond::EQ, very_far);
    m2.cur_words.resize(m2.cur_words.len() + 270_000, 0xD503_201F); // NOPs
    m2.bind(very_far);
    m2.ret();
    let assembled2 = m2.finish(0, &[]).expect("B.EQ over >1 MiB must auto-relax");
    assert!(assembled2.bytes.len() > 1_080_000);
}

#[test]
fn addressing_selector_handles_scaled_unscaled_negative_far_and_sp() {
    let mut m = A64Masm::new(test_cpu(true));
    // Positive scaled
    m.ldr_gp(GpMemWidth::X64, Reg::X0, Reg::X1, 64);
    // Signed unscaled negative (frame slot)
    m.ldr_gp(GpMemWidth::W32S, Reg::X2, TargetRegs::FP, -40);
    // Far negative frame slot (< -256)
    m.str_gp(GpMemWidth::X64, Reg::X3, TargetRegs::FP, -1024);
    // SP-based far load
    m.ldr_gp(GpMemWidth::X64, Reg::X4, SP, 8196);
    // Q128 vector load/store (positive scaled, negative unscaled, far)
    m.ldr_fp(FpMemWidth::Q128, FpReg::D16, Reg::X5, 32);
    m.str_fp(FpMemWidth::Q128, FpReg::D16, TargetRegs::FP, -64);
    m.str_fp(FpMemWidth::Q128, FpReg::D16, TargetRegs::FP, -640);
    m.ret();
    assert!(m.finish(1024, &[]).is_some());
}

#[test]
fn parallel_moves_resolve_3_way_gpr_and_fpr_cycles_and_chains() {
    let mut m = A64Masm::new(test_cpu(true));
    // 3-way GPR cycle X0 <- X1, X1 <- X2, X2 <- X0 plus fan-out X3 <- X1 and 2-way FPR swap D0 <-> D1
    let moves = [
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X0),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X1)),
        },
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X1),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X2)),
        },
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X2),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X0)),
        },
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X3),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X1)),
        },
        ParallelMove {
            dst: CopyLoc::Fpr64(FpReg::D0),
            src: CopySrc::Loc(CopyLoc::Fpr64(FpReg::D1)),
        },
        ParallelMove {
            dst: CopyLoc::Fpr64(FpReg::D1),
            src: CopySrc::Loc(CopyLoc::Fpr64(FpReg::D0)),
        },
    ];
    m.emit_parallel_moves(&moves);
    m.ret();
    let assembled = m.finish(0, &[]).expect("parallel moves must assemble cleanly");
    assert!(!assembled.bytes.is_empty());
}

#[test]
fn jmm_barriers_and_cas_both_lse_and_llsc_assemble_and_verify() {
    for lse in [true, false] {
        let mut m = A64Masm::new(test_cpu(lse));
        m.acquire_load(OrderedWidth::X64, Reg::X0, Reg::X1);
        m.release_store(OrderedWidth::W32, Reg::X2, Reg::X1);
        m.store_store_fence();
        m.load_load_fence();
        m.full_fence();
        m.on_spin_wait();
        m.cas64_seqcst(Reg::X3, Reg::X1, Reg::X4, Reg::X5);
        m.cas32_seqcst(Reg::X6, Reg::X1, Reg::X4, Reg::X5);
        m.ret();
        assert!(
            m.finish(0, &[]).is_some(),
            "JMM barriers + CAS (lse={lse}) must verify cleanly"
        );
    }
}

#[test]
fn parallel_moves_handle_slot64_slot32_swap_and_tbz_preserves_bit() {
    let mut m = A64Masm::new(test_cpu(true));
    let lbl = m.new_label();
    m.tbz(Reg::X0, 6, lbl);
    m.tbnz(Reg::X1, 31, lbl);
    let moves = [
        ParallelMove {
            dst: CopyLoc::Slot64(-32),
            src: CopySrc::Loc(CopyLoc::Slot32(-40)),
        },
        ParallelMove {
            dst: CopyLoc::Slot64(-40),
            src: CopySrc::Loc(CopyLoc::Slot32(-32)),
        },
    ];
    m.emit_parallel_moves(&moves);
    m.bind(lbl);
    m.ret();
    let assembled = m.finish(64, &[]).expect("Slot64<->Slot32 swap and TBZ/TBNZ must verify");
    let w0 = u32::from_le_bytes(assembled.bytes[0..4].try_into().unwrap());
    let w1 = u32::from_le_bytes(assembled.bytes[4..8].try_into().unwrap());
    assert_eq!((w0 >> 19) & 0x1F, 6, "TBZ bit 6 must be preserved after patching");
    assert_eq!((w1 >> 19) & 0x1F, 31, "TBNZ bit 31 must be preserved after patching");
}

/// Minimal ARM64 data-movement interpreter for verifying `emit_parallel_moves`
/// semantics bit-exactly on registers (`X0..X30`), `D31`, and frame memory `[FP + off]`.
fn simulate_a64_moves(
    bytes: &[u8],
    regs: &mut [u64; 32],
    fp_d31: &mut u64,
    stack: &mut std::collections::HashMap<i64, u64>,
) {
    for chunk in bytes.chunks_exact(4) {
        let w = u32::from_le_bytes(chunk.try_into().unwrap());
        if w == 0xD65F_03C0 {
            break; // RET
        }
        let rd = (w & 0x1F) as usize;
        let rn = ((w >> 5) & 0x1F) as usize;
        let rm = ((w >> 16) & 0x1F) as usize;
        let read_x = |r: usize, regs: &[u64; 32]| if r == 31 { 0 } else { regs[r] };
        let write_x = |r: usize, val: u64, regs: &mut [u64; 32]| {
            if r < 31 {
                regs[r] = val;
            }
        };

        // ORR Xd, XZR, Xm (MOV Xd, Xm): 0xAA00_03E0 | (rm << 16) | rd
        if (w & 0xFFE0_FFE0) == 0xAA00_03E0 && rn == 31 {
            let v = read_x(rm, regs);
            write_x(rd, v, regs);
        } else if (w & 0xFF80_0000) == 0xD100_0000 {
            // SUB Xd, Xn, #imm12{, LSL #12}
            let sh = ((w >> 22) & 1) * 12;
            let imm = u64::from((w >> 10) & 0xFFF) << sh;
            let base = if rn == 31 { regs[31] } else { regs[rn] };
            write_x(rd, base.wrapping_sub(imm), regs);
        } else if (w & 0xFF80_0000) == 0x9100_0000 {
            // ADD Xd, Xn, #imm12{, LSL #12}
            let sh = ((w >> 22) & 1) * 12;
            let imm = u64::from((w >> 10) & 0xFFF) << sh;
            let base = if rn == 31 { regs[31] } else { regs[rn] };
            write_x(rd, base.wrapping_add(imm), regs);
        } else if (w & 0xFFC0_0000) == 0xF940_0000 {
            // LDR Xt, [Xn, #uimm12*8]
            let off = u64::from((w >> 10) & 0xFFF) * 8;
            let addr = regs[rn].wrapping_add(off) as i64;
            let v = *stack.get(&addr).unwrap_or(&0);
            write_x(rd, v, regs);
        } else if (w & 0xFFC0_0000) == 0xF900_0000 {
            // STR Xt, [Xn, #uimm12*8]
            let off = u64::from((w >> 10) & 0xFFF) * 8;
            let addr = regs[rn].wrapping_add(off) as i64;
            let v = read_x(rd, regs);
            stack.insert(addr, v);
        } else if (w & 0xFFE0_0C00) == 0xF840_0000 {
            // LDUR Xt, [Xn, #simm9]
            let simm9 = (((w >> 12) as i32) << 23) >> 23;
            let addr = (regs[rn] as i64).wrapping_add(i64::from(simm9));
            let v = *stack.get(&addr).unwrap_or(&0);
            write_x(rd, v, regs);
        } else if (w & 0xFFE0_0C00) == 0xF800_0000 {
            // STUR Xt, [Xn, #simm9]
            let simm9 = (((w >> 12) as i32) << 23) >> 23;
            let addr = (regs[rn] as i64).wrapping_add(i64::from(simm9));
            let v = read_x(rd, regs);
            stack.insert(addr, v);
        } else if (w & 0xFFC0_0000) == 0xFD40_0000 && rd == 31 {
            // LDR D31, [Xn, #uimm12*8]
            let off = u64::from((w >> 10) & 0xFFF) * 8;
            let addr = regs[rn].wrapping_add(off) as i64;
            *fp_d31 = *stack.get(&addr).unwrap_or(&0);
        } else if (w & 0xFFC0_0000) == 0xFD00_0000 && rd == 31 {
            // STR D31, [Xn, #uimm12*8]
            let off = u64::from((w >> 10) & 0xFFF) * 8;
            let addr = regs[rn].wrapping_add(off) as i64;
            stack.insert(addr, *fp_d31);
        } else if (w & 0xFFE0_0C00) == 0xFC40_0000 && rd == 31 {
            // LDUR D31, [Xn, #simm9]
            let simm9 = (((w >> 12) as i32) << 23) >> 23;
            let addr = (regs[rn] as i64).wrapping_add(i64::from(simm9));
            *fp_d31 = *stack.get(&addr).unwrap_or(&0);
        } else if (w & 0xFFE0_0C00) == 0xFC00_0000 && rd == 31 {
            // STUR D31, [Xn, #simm9]
            let simm9 = (((w >> 12) as i32) << 23) >> 23;
            let addr = (regs[rn] as i64).wrapping_add(i64::from(simm9));
            stack.insert(addr, *fp_d31);
        } else if w & 0xFFFF_FC1F == 0x9E67_001F {
            // FMOV D31, Xn
            *fp_d31 = read_x(rn, regs);
        } else if w & 0xFFFF_FFE0 == 0x9E66_03E0 {
            // FMOV Xd, D31
            write_x(rd, *fp_d31, regs);
        } else {
            panic!("unexpected instruction word 0x{w:08x} in parallel move simulation");
        }
    }
}

#[test]
fn parallel_moves_preserve_shared_reader_across_multiple_cycles() {
    let mut m = A64Masm::new(test_cpu(true));
    let moves = [
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X0),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X1)),
        },
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X3),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X4)),
        },
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X4),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X3)),
        },
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X1),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X0)),
        },
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X2),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X1)),
        },
    ];
    m.emit_parallel_moves(&moves);
    m.ret();
    let assembled = m.finish(0, &[]).expect("parallel moves must assemble");

    let mut regs = [0u64; 32];
    regs[0] = 100;
    regs[1] = 200;
    regs[2] = 999;
    regs[3] = 300;
    regs[4] = 400;
    let mut d31 = 0u64;
    let mut stack = std::collections::HashMap::new();
    simulate_a64_moves(&assembled.bytes, &mut regs, &mut d31, &mut stack);

    assert_eq!(regs[0], 200, "X0 must receive old X1");
    assert_eq!(regs[1], 100, "X1 must receive old X0");
    assert_eq!(regs[2], 200, "shared reader X2 must receive old X1 (not clobbered IP1 from cycle 2)");
    assert_eq!(regs[3], 400, "X3 must receive old X4");
    assert_eq!(regs[4], 300, "X4 must receive old X3");
}

#[test]
fn parallel_moves_far_spill_slot_cycle_does_not_clobber_ip1() {
    let mut m = A64Masm::new(test_cpu(true));
    let moves = [
        ParallelMove {
            dst: CopyLoc::Gpr(Reg::X1),
            src: CopySrc::Loc(CopyLoc::Slot64(-272)),
        },
        ParallelMove {
            dst: CopyLoc::Slot64(-272),
            src: CopySrc::Loc(CopyLoc::Slot64(-280)),
        },
        ParallelMove {
            dst: CopyLoc::Slot64(-280),
            src: CopySrc::Loc(CopyLoc::Gpr(Reg::X1)),
        },
    ];
    m.emit_parallel_moves(&moves);
    m.ret();
    let assembled = m.finish(320, &[]).expect("far spill cycle must assemble");

    let fp: i64 = 0x1000_0000;
    let mut regs = [0u64; 32];
    regs[1] = 0xAAAA_1111;
    regs[29] = fp as u64;
    let mut d31 = 0u64;
    let mut stack = std::collections::HashMap::new();
    stack.insert(fp - 272, 0xBBBB_2222);
    stack.insert(fp - 280, 0xCCCC_3333);
    simulate_a64_moves(&assembled.bytes, &mut regs, &mut d31, &mut stack);

    assert_eq!(
        regs[1], 0xBBBB_2222,
        "X1 must receive old [FP-272], not address FP-272 from clobbered IP1"
    );
    assert_eq!(stack.get(&(fp - 272)), Some(&0xCCCC_3333));
    assert_eq!(stack.get(&(fp - 280)), Some(&0xAAAA_1111));
}

