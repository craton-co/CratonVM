// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! End-to-end test of the Vulkan backend on whatever device is present:
//! kernels written in the same instruction list the VM lowers Java to,
//! rendered to SPIR-V by `jit-vulkan`, then loaded, launched and read back.
//!
//! The three kernels pin the riskiest parts of the lowering on real
//! hardware: buffer/push-constant binding (`vadd`), sub-word stores from
//! neighbouring lanes into one word (`bytes`), and the 64-bit reduction
//! built from two 32-bit atomics with carry (`sum64`).
//!
//! ```text
//! cargo test -p cratonvm-cuda-bridge --features vulkan --test vulkan_module_it -- --nocapture
//! ```
//! `CRATONVM_VK_ALLOW_CPU=1` admits `lavapipe` on a machine without a GPU.

#![cfg(feature = "vulkan")]

use cratonvm_cuda_bridge::{
    BackendKind, DeviceArch, DeviceBuffer, DeviceContext, DeviceModule, KernelArgs, KernelImage,
    LaunchConfig, Stream,
};
use cratonvm_jit_cuda::emitter::{PtxKernel, PtxModule, PtxParam, PtxParamKind, WorkBound};
use cratonvm_jit_cuda::kir::{
    BinOp, Body, Cmp, Imm, Instr, Operand, ParamRef, PredUse, SpecialReg, Ty,
};
use cratonvm_jit_vulkan::{render_module, VulkanTarget};

fn reg(r: &str) -> Operand {
    Operand::Reg(r.into())
}

/// `%r5 = ctaid.x * ntid.x + tid.x + tid_base`; branch to `L_done` when
/// `%r5 >= p0_len`.
fn prologue(c: &mut Body) {
    for (dst, which) in [
        ("%ru0", SpecialReg::BlockIdxX),
        ("%ru1", SpecialReg::BlockDimX),
        ("%ru2", SpecialReg::ThreadIdxX),
    ] {
        c.push(Instr::ReadSpecial {
            dst: dst.into(),
            which,
        });
    }
    c.push(Instr::MadLo {
        ty: Ty::U32,
        dst: "%ru3".into(),
        a: "%ru0".into(),
        b: "%ru1".into(),
        c: "%ru2".into(),
    });
    c.push(Instr::LdParam {
        dst: "%r4".into(),
        ty: Ty::S32,
        param: ParamRef::TidBase,
    });
    c.push(Instr::Bin {
        op: BinOp::Add,
        ty: Ty::S32,
        dst: "%r5".into(),
        a: reg("%ru3"),
        b: reg("%r4"),
    });
    c.push(Instr::LdParam {
        dst: "%r6".into(),
        ty: Ty::S32,
        param: ParamRef::ArrayLen(0),
    });
    c.push(Instr::Setp {
        cmp: Cmp::Ge,
        ty: Ty::U32,
        dst: "%p0".into(),
        a: reg("%r5"),
        b: reg("%r6"),
        and: None,
    });
    c.push(Instr::Bra {
        target: "L_done".into(),
        pred: Some(PredUse {
            reg: "%p0".into(),
            negated: false,
        }),
    });
}

fn epilogue(c: &mut Body) {
    c.push(Instr::Label("L_done".into()));
    c.push(Instr::Ret);
}

fn addr(c: &mut Body, dst: &str, array: u32, base: &str, elem: u32) {
    c.push(Instr::LdParam {
        dst: base.into(),
        ty: Ty::U64,
        param: ParamRef::ArrayPtr(array),
    });
    c.push(Instr::ElementAddr {
        dst: dst.into(),
        base: base.into(),
        index: "%r5".into(),
        elem_size: elem,
        param: Some(array),
    });
}

fn params(arrays: u32, ret: bool) -> Vec<PtxParam> {
    let mut p = Vec::new();
    for i in 0..arrays {
        p.push(PtxParam {
            name: format!("p{i}_ptr"),
            kind: PtxParamKind::U64Ptr,
        });
        p.push(PtxParam {
            name: format!("p{i}_len"),
            kind: PtxParamKind::S32,
        });
    }
    if ret {
        p.push(PtxParam {
            name: "ret_ptr".into(),
            kind: PtxParamKind::U64Ptr,
        });
    }
    p.push(PtxParam {
        name: "failure_flag".into(),
        kind: PtxParamKind::U64Ptr,
    });
    p.push(PtxParam {
        name: "tid_base".into(),
        kind: PtxParamKind::S32,
    });
    p
}

fn kernels() -> PtxModule {
    // out[i] = a[i] + b[i]
    let mut vadd = Body::new();
    prologue(&mut vadd);
    addr(&mut vadd, "%rd3", 0, "%rd0", 4);
    vadd.push(Instr::LdGlobal {
        dst: "%r7".into(),
        ty: Ty::S32,
        addr: "%rd3".into(),
    });
    addr(&mut vadd, "%rd4", 1, "%rd1", 4);
    vadd.push(Instr::LdGlobal {
        dst: "%r8".into(),
        ty: Ty::S32,
        addr: "%rd4".into(),
    });
    vadd.push(Instr::Bin {
        op: BinOp::Add,
        ty: Ty::S32,
        dst: "%r9".into(),
        a: reg("%r7"),
        b: reg("%r8"),
    });
    addr(&mut vadd, "%rd5", 2, "%rd2", 4);
    vadd.push(Instr::StGlobal {
        ty: Ty::S32,
        addr: "%rd5".into(),
        value: reg("%r9"),
    });
    epilogue(&mut vadd);

    // out[i] = (byte)(i * 3): four lanes write each 32-bit word.
    let mut bytes = Body::new();
    prologue(&mut bytes);
    bytes.push(Instr::Bin {
        op: BinOp::Mul,
        ty: Ty::S32,
        dst: "%r7".into(),
        a: reg("%r5"),
        b: Operand::Imm(Imm::Int(3)),
    });
    addr(&mut bytes, "%rd1", 0, "%rd0", 1);
    bytes.push(Instr::StGlobal {
        ty: Ty::S8,
        addr: "%rd1".into(),
        value: reg("%r7"),
    });
    epilogue(&mut bytes);

    // *ret += (long)0xFFFF_FFFF per lane: every lane carries.
    let mut sum = Body::new();
    prologue(&mut sum);
    sum.push(Instr::MovImm {
        dst: "%rl0".into(),
        ty: Ty::S64,
        imm: Imm::Hex("0xffffffff".into()),
    });
    sum.push(Instr::LdParam {
        dst: "%rd0".into(),
        ty: Ty::U64,
        param: ParamRef::RetPtr,
    });
    sum.push(Instr::RedAdd {
        ty: Ty::U64,
        addr: "%rd0".into(),
        value: "%rl0".into(),
    });
    epilogue(&mut sum);

    let k = |name: &str, code, arrays, ret| PtxKernel {
        name: name.into(),
        params: params(arrays, ret),
        code,
        reg_decls: Vec::new(),
    };
    PtxModule {
        sm_major: 7,
        sm_minor: 5,
        kernels: vec![
            k("vadd", vadd, 3, false),
            k("bytes", bytes, 1, false),
            k("sum64", sum, 1, true),
        ],
        writes_param_mask: 0,
        reads_param_mask: 0,
        work_bound: WorkBound::Unknown,
    }
}

#[test]
fn the_compiled_in_backend_is_vulkan() {
    assert_eq!(cratonvm_cuda_bridge::backend_kind(), BackendKind::Vulkan);
}

#[test]
fn vulkan_runs_lowered_kernels() {
    let caps = match cratonvm_cuda_bridge::probe() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("SKIP vulkan_runs_lowered_kernels: no device ({e})");
            return;
        }
    };
    let DeviceArch::Vulkan(vk) = &caps.arch else {
        panic!("expected DeviceArch::Vulkan, got {:?}", caps.arch);
    };
    eprintln!("Vulkan device {}: {} {vk:?}", caps.ordinal, caps.name);
    let target = VulkanTarget {
        device_name: caps.name.clone(),
        float64: vk.float64,
        int64: vk.int64,
        float_controls_f32: vk.float_controls_f32,
        float_controls_f64: vk.float_controls_f64,
        max_push_constants_size: vk.max_push_constants_size,
        approx_math: false,
    };
    let mut module = kernels();
    if !vk.int64 {
        eprintln!("device lacks shaderInt64: skipping sum64");
        module.kernels.pop();
    }
    let rendered = render_module(&module, &target).expect("render");
    let ctx = DeviceContext::new(caps.ordinal).expect("DeviceContext::new");
    let names: Vec<&str> = rendered.kernel_names.iter().map(String::as_str).collect();
    let dm = DeviceModule::from_kernel_image(&ctx, &KernelImage::SpirV(&rendered.words), &names)
        .expect("load SPIR-V");
    let stream = Stream::new(&ctx).expect("stream");
    let flag = DeviceBuffer::<i32>::zeros(&ctx, 1).expect("flag");

    // Larger than one dispatch on devices whose x limit is 65535 would
    // need several; 1M elements at 256 per block is 4096 groups.
    let n = 1 << 20;
    let a: Vec<i32> = (0..n).collect();
    let b: Vec<i32> = (0..n).map(|x| x * 2 - 7).collect();
    let (ba, bb) = (
        DeviceBuffer::from_host(&ctx, &a).unwrap(),
        DeviceBuffer::from_host(&ctx, &b).unwrap(),
    );
    let bo = DeviceBuffer::<i32>::zeros(&ctx, n as usize).unwrap();
    let cfg = dm.elementwise_for_kernel(&ctx, "vadd", n as u32);
    let args = KernelArgs::new()
        .push_device_ptr(&ba)
        .push_i32(n)
        .push_device_ptr(&bb)
        .push_i32(n)
        .push_device_ptr(&bo)
        .push_i32(n)
        .push_device_ptr(&flag)
        .push_i32(0);
    dm.launch_on_stream(&ctx, "vadd", &cfg, args, &stream)
        .expect("launch vadd");
    let mut out = vec![0; n as usize];
    bo.to_host(&mut out).expect("to_host");
    for i in 0..n as usize {
        assert_eq!(out[i], a[i] + b[i], "vadd mismatch at {i}");
    }

    let m = 1001; // not a multiple of 4: the last word is partly someone else's
    let bytes = DeviceBuffer::<i8>::zeros(&ctx, m).unwrap();
    let args = KernelArgs::new()
        .push_device_ptr(&bytes)
        .push_i32(m as i32)
        .push_device_ptr(&flag)
        .push_i32(0);
    let cfg = LaunchConfig::elementwise_with_block(m as u32, 64);
    dm.launch_on_stream(&ctx, "bytes", &cfg, args, &stream)
        .expect("launch bytes");
    let mut got = vec![0i8; m];
    bytes.to_host(&mut got).unwrap();
    for (i, v) in got.iter().enumerate() {
        assert_eq!(*v, (i as i32 * 3) as i8, "byte store lost at {i}");
    }

    if vk.int64 {
        let lanes = 10_000;
        let ret = DeviceBuffer::<i64>::zeros(&ctx, 1).unwrap();
        let dummy = DeviceBuffer::<i32>::zeros(&ctx, 1).unwrap();
        let args = KernelArgs::new()
            .push_device_ptr(&dummy)
            .push_i32(lanes)
            .push_device_ptr(&ret)
            .push_device_ptr(&flag)
            .push_i32(0);
        let cfg = LaunchConfig::elementwise(lanes as u32);
        dm.launch_on_stream(&ctx, "sum64", &cfg, args, &stream)
            .expect("launch sum64");
        let mut total = [0i64];
        ret.to_host(&mut total).unwrap();
        assert_eq!(total[0], lanes as i64 * 0xFFFF_FFFF, "64-bit atomic carry");
    }

    let mut f = [1];
    flag.to_host(&mut f).unwrap();
    assert_eq!(f[0], 0, "no kernel took its failure path");
    stream.synchronize().unwrap();
    ctx.synchronize().unwrap();
}

#[test]
fn ptx_is_refused_as_the_wrong_image_not_as_no_device() {
    let Ok(ctx) = DeviceContext::new(0) else {
        eprintln!("SKIP: no Vulkan device");
        return;
    };
    let err = DeviceModule::from_ptx(&ctx, ".version 7.5", &["k"])
        .err()
        .expect("refused");
    assert!(
        matches!(err, cratonvm_cuda_bridge::DeviceError::UnsupportedImage(_)),
        "{err}"
    );
}
