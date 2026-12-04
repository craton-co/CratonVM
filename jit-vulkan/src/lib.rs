// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Kernel IR → SPIR-V (Vulkan compute) lowering for CratonVM GPU offload.
//!
//! Pure Rust, no SDK: the module is written as binary SPIR-V 1.3 words
//! (Vulkan 1.1), so it runs on Mesa `turnip`/`panvk`/`v3dv`/`lavapipe`,
//! the Android vendor drivers and desktop drivers alike.
//!
//! # The shapes this lowering commits to
//!
//! * **Memory.** Logical addressing: no pointers. Every pointer parameter
//!   (`p<N>_ptr`, `ret_ptr`, `failure_flag`) is a storage buffer at
//!   `set = 0, binding = <its position among the pointer parameters>`,
//!   viewed as `uint data[]`. A `%rd` register holds a byte offset into
//!   the one buffer it was derived from; a register whose buffer cannot
//!   be decided statically is refused. Sub-word stores use atomic
//!   and/or so neighbouring lanes never lose each other's bytes.
//! * **Scalars.** Every non-pointer parameter, in order, in one
//!   push-constant block; each member at the next offset aligned to its
//!   own size (4 or 8). `cuda-bridge`'s Vulkan backend packs the
//!   `KernelArgs` by the same rule.
//! * **Control flow.** The instruction list is goto-shaped and SPIR-V
//!   requires structure, so each basic block becomes one case of a
//!   `switch` inside a loop, steered by a state variable. Any CFG
//!   lowers; drivers turn it back into branches.
//! * **Workgroup size** is specialization constant 0, so the bridge picks
//!   the block size per launch.
//! * **Exactness.** `+ - *` are correctly rounded in Vulkan and carry
//!   `NoContraction`; `/`, `sqrt` and `fma` are not and are refused
//!   unless `approx_math`. Float kernels also need denormal and
//!   NaN/Inf/-0 preservation (`VK_KHR_shader_float_controls`), or
//!   `approx_math`. A refusal runs the method on the CPU.
//! * **Reductions** do one atomic add per lane: the warp-shuffle fold is
//!   an optimisation whose result integer addition does not depend on,
//!   so it is dropped rather than tied to a subgroup size. 64-bit adds
//!   are two 32-bit atomics with carry, which is exact once the kernel
//!   completes. Float reductions are refused (no portable float atomic).

use std::collections::HashMap;

use cratonvm_jit_cuda::emitter::{PtxKernel, PtxModule, PtxParamKind};
use cratonvm_jit_cuda::kir::{
    BinOp, Cmp, CvtMode, FOp, Imm, Instr, Operand, ParamRef, PredOp, PredUse, SpecialReg, Ty, UnOp,
};
use thiserror::Error;

mod spirv;
pub mod target;

use spirv::{builtin, cap, deco, glsl, inst, mode, op, storage, string, Builder, SCOPE_DEVICE};
pub use target::VulkanTarget;

#[derive(Debug, Error)]
pub enum VulkanRenderError {
    /// An instruction that has no structured form yet.
    #[error("kernel `{kernel}` contains unlifted instruction with no SPIR-V form yet: {text}")]
    Unstructured { kernel: String, text: String },

    /// An instruction or kernel this device cannot run exactly.
    #[error("kernel `{kernel}` cannot be lowered for Vulkan device {target}: {why}")]
    Unsupported {
        kernel: String,
        target: String,
        why: String,
    },
}

type Result<T> = std::result::Result<T, VulkanRenderError>;

/// Device features a rendered module relies on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequiredVulkanCaps {
    pub float64: bool,
    pub int64: bool,
    /// `VK_KHR_shader_float_controls` execution modes are declared.
    pub float_controls: bool,
}

/// A module rendered as SPIR-V.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VulkanModule {
    /// The SPIR-V binary, one entry point per kernel.
    pub words: Vec<u32>,
    /// Entry-point names, in module order.
    pub kernel_names: Vec<String>,
    pub caps: RequiredVulkanCaps,
}

/// Render `module` as SPIR-V for `target`.
pub fn render_module(
    module: &PtxModule,
    target: &VulkanTarget,
) -> std::result::Result<VulkanModule, VulkanRenderError> {
    let mut b = Builder::new();
    let shared = Shared::new(&mut b);
    let mut caps = RequiredVulkanCaps::default();
    let mut kernel_names = Vec::with_capacity(module.kernels.len());
    for k in &module.kernels {
        let used = Lower::new(&mut b, &shared, k, target).kernel()?;
        caps.float64 |= used.float64;
        caps.int64 |= used.int64;
        caps.float_controls |= used.float_controls;
        kernel_names.push(k.name.clone());
    }
    Ok(VulkanModule {
        words: b.finish(),
        kernel_names,
        caps,
    })
}

/// The value class a register holds. `Addr` is a byte offset (`uint`)
/// into the storage buffer named by the register's provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cls {
    Bool,
    U32,
    U64,
    F32,
    F64,
    Addr,
}

fn reg_cls(name: &str) -> Option<Cls> {
    let n = name.trim_start_matches('%');
    [
        ("rd", Cls::Addr),
        ("rl", Cls::U64),
        ("rs", Cls::U32),
        ("ru", Cls::U32),
        ("fd", Cls::F64),
        ("r", Cls::U32),
        ("f", Cls::F32),
        ("p", Cls::Bool),
    ]
    .into_iter()
    .find(|(p, _)| n.starts_with(p))
    .map(|(_, c)| c)
}

fn ty_cls(ty: Ty) -> Cls {
    match ty {
        Ty::S64 | Ty::U64 | Ty::B64 => Cls::U64,
        Ty::F32 => Cls::F32,
        Ty::F64 => Cls::F64,
        _ => Cls::U32,
    }
}

fn signed(ty: Ty) -> bool {
    matches!(ty, Ty::S8 | Ty::S16 | Ty::S32 | Ty::S64)
}

/// Bit width of an 8/16-bit type, which lives in the low bits of a `uint`.
fn sub_word(ty: Ty) -> Option<u32> {
    match ty {
        Ty::S8 | Ty::U8 => Some(8),
        Ty::S16 | Ty::U16 | Ty::B16 | Ty::F16 => Some(16),
        _ => None,
    }
}

/// Module-wide ids every kernel shares.
struct Shared {
    lid: u32,
    wgid: u32,
    wg_x: u32,
    sb_ptr: u32,
}

impl Shared {
    fn new(b: &mut Builder) -> Self {
        let u32t = b.global(op::TYPE_INT, &[32, 0]);
        let v3 = b.global(op::TYPE_VECTOR, &[u32t, 3]);
        let in_ptr = b.global(op::TYPE_POINTER, &[storage::INPUT, v3]);
        let lid = b.global_unique(op::VARIABLE, &[in_ptr, storage::INPUT]);
        b.decorate(lid, deco::BUILT_IN, &[builtin::LOCAL_INVOCATION_ID]);
        let wgid = b.global_unique(op::VARIABLE, &[in_ptr, storage::INPUT]);
        b.decorate(wgid, deco::BUILT_IN, &[builtin::WORKGROUP_ID]);
        let wg_x = b.global_unique(op::SPEC_CONSTANT, &[u32t, 64]);
        b.decorate(wg_x, deco::SPEC_ID, &[0]);
        let one = b.global(op::CONSTANT, &[u32t, 1]);
        let wg = b.global_unique(op::SPEC_CONSTANT_COMPOSITE, &[v3, wg_x, one, one]);
        b.decorate(wg, deco::BUILT_IN, &[builtin::WORKGROUP_SIZE]);
        // `struct { uint data[]; }`, shared by every storage buffer.
        let rta = b.global_unique(op::TYPE_RUNTIME_ARRAY, &[u32t]);
        b.decorate(rta, deco::ARRAY_STRIDE, &[4]);
        let sb_struct = b.global_unique(op::TYPE_STRUCT, &[rta]);
        b.decorate(sb_struct, deco::BLOCK, &[]);
        b.member_decorate(sb_struct, 0, deco::OFFSET, &[0]);
        let sb_ptr = b.global(op::TYPE_POINTER, &[storage::STORAGE_BUFFER, sb_struct]);
        Self {
            lid,
            wgid,
            wg_x,
            sb_ptr,
        }
    }
}

/// One basic block: its instructions and how it ends.
struct Block<'k> {
    instrs: Vec<&'k Instr>,
    term: Term<'k>,
}

enum Term<'k> {
    Fall,
    Ret,
    Bra(&'k str),
    CondBra(&'k str, &'k PredUse),
}

/// Split a goto-shaped body at labels, branches and returns.
fn basic_blocks(code: &[Instr]) -> (Vec<Block<'_>>, HashMap<&str, u32>) {
    let mut blocks = vec![Block {
        instrs: Vec::new(),
        term: Term::Fall,
    }];
    let mut labels = HashMap::new();
    let new_block = |blocks: &mut Vec<Block<'_>>| {
        blocks.push(Block {
            instrs: Vec::new(),
            term: Term::Fall,
        })
    };
    for ins in code {
        match ins {
            Instr::Label(name) => {
                new_block(&mut blocks);
                labels.insert(name.as_str(), blocks.len() as u32 - 1);
            }
            Instr::Bra { target, pred } => {
                blocks.last_mut().unwrap().term = match pred {
                    None => Term::Bra(target),
                    Some(p) => Term::CondBra(target, p),
                };
                new_block(&mut blocks);
            }
            Instr::Ret => {
                blocks.last_mut().unwrap().term = Term::Ret;
                new_block(&mut blocks);
            }
            other => blocks.last_mut().unwrap().instrs.push(other),
        }
    }
    (blocks, labels)
}

/// Every register an instruction names, in no particular order.
fn regs_of(ins: &Instr, out: &mut Vec<String>) {
    let mut op = |o: &Operand, out: &mut Vec<String>| {
        if let Operand::Reg(r) = o {
            out.push(r.clone());
        }
    };
    match ins {
        Instr::ReadSpecial { dst, .. } | Instr::LdParam { dst, .. } | Instr::MovImm { dst, .. } => {
            out.push(dst.clone())
        }
        Instr::Bitcast { dst, src, .. }
        | Instr::Mov { dst, src, .. }
        | Instr::Cvt { dst, src, .. } => out.extend([dst.clone(), src.clone()]),
        Instr::Bin { dst, a, b, .. }
        | Instr::FArith { dst, a, b, .. }
        | Instr::IDivRem { dst, a, b, .. } => {
            out.push(dst.clone());
            op(a, out);
            op(b, out);
        }
        Instr::Setp { dst, a, b, and, .. } => {
            out.push(dst.clone());
            op(a, out);
            op(b, out);
            if let Some(p) = and {
                out.push(p.reg.clone());
            }
        }
        Instr::MadLo { dst, a, b, c, .. } => {
            out.extend([dst.clone(), a.clone(), b.clone(), c.clone()])
        }
        Instr::Fma { dst, a, b, c, .. } => {
            out.push(dst.clone());
            op(a, out);
            op(b, out);
            op(c, out);
        }
        Instr::ElementAddr {
            dst, base, index, ..
        } => out.extend([dst.clone(), base.clone(), index.clone()]),
        Instr::LdGlobal { dst, addr, .. } => out.extend([dst.clone(), addr.clone()]),
        Instr::StGlobal { addr, value, .. } => {
            out.push(addr.clone());
            op(value, out);
        }
        Instr::Unary { dst, src, .. } => {
            out.push(dst.clone());
            op(src, out);
        }
        Instr::Selp {
            dst, a, b, pred, ..
        } => {
            out.extend([dst.clone(), pred.clone()]);
            op(a, out);
            op(b, out);
        }
        Instr::PredBin { dst, a, b, .. } => out.extend([dst.clone(), a.clone(), b.clone()]),
        Instr::RedAdd { addr, value, .. } => out.extend([addr.clone(), value.clone()]),
        Instr::Guarded { pred, inner } => {
            out.push(pred.reg.clone());
            regs_of(inner, out);
        }
        Instr::WarpFold { acc, .. } => out.push(acc.clone()),
        Instr::Bra { pred: Some(p), .. } => out.push(p.reg.clone()),
        Instr::Raw(_) | Instr::Label(_) | Instr::Bra { pred: None, .. } | Instr::Ret => {}
    }
}

/// Per-kernel state.
struct Lower<'a> {
    b: &'a mut Builder,
    sh: &'a Shared,
    k: &'a PtxKernel,
    target: &'a VulkanTarget,
    /// Function-scope variable and class per register.
    vars: HashMap<String, (u32, Cls)>,
    /// Which storage-buffer binding each `%rd` register points into.
    prov: HashMap<String, u32>,
    /// Binding of each pointer parameter, by name.
    binding_of: HashMap<String, u32>,
    /// Storage-buffer variable per binding, created on first use.
    sb_vars: HashMap<u32, u32>,
    /// Push-constant member index and class per scalar parameter.
    pc_member: HashMap<String, (u32, Cls, u32)>,
    pc_var: u32,
    used: RequiredVulkanCaps,
    uses_f32: bool,
    code: Vec<u32>,
}

impl<'a> Lower<'a> {
    fn new(b: &'a mut Builder, sh: &'a Shared, k: &'a PtxKernel, target: &'a VulkanTarget) -> Self {
        Self {
            b,
            sh,
            k,
            target,
            vars: HashMap::new(),
            prov: HashMap::new(),
            binding_of: HashMap::new(),
            sb_vars: HashMap::new(),
            pc_member: HashMap::new(),
            pc_var: 0,
            used: RequiredVulkanCaps::default(),
            uses_f32: false,
            code: Vec::new(),
        }
    }

    fn unsupported(&self, why: impl Into<String>) -> VulkanRenderError {
        VulkanRenderError::Unsupported {
            kernel: self.k.name.clone(),
            target: self.target.device_name.clone(),
            why: why.into(),
        }
    }

    // ── Types and constants ────────────────────────────────────────

    fn t_void(&mut self) -> u32 {
        self.b.global(op::TYPE_VOID, &[])
    }
    fn t_bool(&mut self) -> u32 {
        self.b.global(op::TYPE_BOOL, &[])
    }
    fn t_u32(&mut self) -> u32 {
        self.b.global(op::TYPE_INT, &[32, 0])
    }
    fn t_u64(&mut self) -> u32 {
        self.used.int64 = true;
        self.b.capability(cap::INT64);
        self.b.global(op::TYPE_INT, &[64, 0])
    }
    fn t_f32(&mut self) -> u32 {
        self.uses_f32 = true;
        self.b.global(op::TYPE_FLOAT, &[32])
    }
    fn t_f64(&mut self) -> u32 {
        self.used.float64 = true;
        self.b.capability(cap::FLOAT64);
        self.b.global(op::TYPE_FLOAT, &[64])
    }
    fn t_vec(&mut self, elem: u32, n: u32) -> u32 {
        self.b.global(op::TYPE_VECTOR, &[elem, n])
    }
    fn t_ptr(&mut self, sc: u32, ty: u32) -> u32 {
        self.b.global(op::TYPE_POINTER, &[sc, ty])
    }
    fn t_cls(&mut self, c: Cls) -> u32 {
        match c {
            Cls::Bool => self.t_bool(),
            Cls::U32 | Cls::Addr => self.t_u32(),
            Cls::U64 => self.t_u64(),
            Cls::F32 => self.t_f32(),
            Cls::F64 => self.t_f64(),
        }
    }
    fn c_u32(&mut self, v: u32) -> u32 {
        let t = self.t_u32();
        self.b.global(op::CONSTANT, &[t, v])
    }
    fn c_u64(&mut self, v: u64) -> u32 {
        let t = self.t_u64();
        self.b
            .global(op::CONSTANT, &[t, v as u32, (v >> 32) as u32])
    }
    fn c_f32(&mut self, bits: u32) -> u32 {
        let t = self.t_f32();
        self.b.global(op::CONSTANT, &[t, bits])
    }
    fn c_f64(&mut self, bits: u64) -> u32 {
        let t = self.t_f64();
        self.b
            .global(op::CONSTANT, &[t, bits as u32, (bits >> 32) as u32])
    }
    /// An integer constant of class `c` (`U32` or `U64`).
    fn c_int(&mut self, c: Cls, v: u64) -> u32 {
        if c == Cls::U64 {
            self.c_u64(v)
        } else {
            self.c_u32(v as u32)
        }
    }

    // ── Code emission ──────────────────────────────────────────────

    fn op(&mut self, opcode: u16, ty: u32, operands: &[u32]) -> u32 {
        let id = self.b.id();
        let mut w = vec![ty, id];
        w.extend_from_slice(operands);
        inst(&mut self.code, opcode, &w);
        id
    }
    fn op_void(&mut self, opcode: u16, operands: &[u32]) {
        inst(&mut self.code, opcode, operands);
    }
    fn label(&mut self, id: u32) {
        inst(&mut self.code, op::LABEL, &[id]);
    }
    fn ext(&mut self, ty: u32, which: u32, args: &[u32]) -> u32 {
        let mut w = vec![self.b.glsl, which];
        w.extend_from_slice(args);
        self.op(op::EXT_INST, ty, &w)
    }
    /// A float operation Java requires to round once: never fused.
    fn fop(&mut self, opcode: u16, ty: u32, a: u32, b: u32) -> u32 {
        let r = self.op(opcode, ty, &[a, b]);
        self.b.decorate(r, deco::NO_CONTRACTION, &[]);
        r
    }
    fn select(&mut self, c: Cls, cond: u32, t: u32, f: u32) -> u32 {
        let ty = self.t_cls(c);
        self.op(op::SELECT, ty, &[cond, t, f])
    }
    fn cmp(&mut self, opcode: u16, a: u32, b: u32) -> u32 {
        let tb = self.t_bool();
        self.op(opcode, tb, &[a, b])
    }

    // ── Registers ──────────────────────────────────────────────────

    fn var(&self, name: &str) -> Result<(u32, Cls)> {
        self.vars
            .get(name)
            .copied()
            .ok_or_else(|| self.unsupported(format!("register `{name}` has no declaration")))
    }

    fn ld(&mut self, name: &str) -> Result<(u32, Cls)> {
        let (var, c) = self.var(name)?;
        let t = self.t_cls(c);
        Ok((self.op(op::LOAD, t, &[var]), c))
    }

    fn st(&mut self, name: &str, v: u32, from: Cls, signed: bool) -> Result<()> {
        let (var, to) = self.var(name)?;
        let v = self.coerce(v, from, to, signed)?;
        self.op_void(op::STORE, &[var, v]);
        Ok(())
    }

    /// Re-width an integer; everything else must already match.
    fn coerce(&mut self, v: u32, from: Cls, to: Cls, signed: bool) -> Result<u32> {
        Ok(match (from, to) {
            (a, b) if a == b => v,
            (Cls::U32, Cls::U64) => {
                let t = self.t_u64();
                let opc = if signed { op::S_CONVERT } else { op::U_CONVERT };
                self.op(opc, t, &[v])
            }
            (Cls::U64, Cls::U32) => {
                let t = self.t_u32();
                self.op(op::U_CONVERT, t, &[v])
            }
            _ => {
                return Err(self.unsupported(format!(
                    "a {from:?} value cannot be used as {to:?} without pointer arithmetic or a conversion"
                )))
            }
        })
    }

    fn imm(&mut self, i: &Imm, want: Cls) -> Result<u32> {
        let bits = i.bits();
        Ok(match (want, i) {
            (Cls::U32, _) if !matches!(i, Imm::F64(_)) => self.c_u32(bits as u32),
            (Cls::U64, _) if !matches!(i, Imm::F32(_)) => self.c_u64(bits as u64),
            (Cls::F32, Imm::F32(_)) => self.c_f32(bits as u32),
            (Cls::F64, Imm::F64(_)) => self.c_f64(bits as u64),
            _ => return Err(self.unsupported(format!("immediate {i:?} used as {want:?}"))),
        })
    }

    fn operand(&mut self, o: &Operand, want: Cls, signed: bool) -> Result<u32> {
        match o {
            Operand::Reg(r) => {
                let (v, c) = self.ld(r)?;
                self.coerce(v, c, want, signed)
            }
            Operand::Imm(i) => self.imm(i, want),
        }
    }

    fn pred(&mut self, p: &PredUse) -> Result<u32> {
        let (v, c) = self.ld(&p.reg)?;
        if c != Cls::Bool {
            return Err(self.unsupported(format!("`{}` is not a predicate", p.reg)));
        }
        Ok(if p.negated {
            let tb = self.t_bool();
            self.op(op::LOGICAL_NOT, tb, &[v])
        } else {
            v
        })
    }

    // ── Storage buffers ────────────────────────────────────────────

    fn sb_var(&mut self, binding: u32) -> u32 {
        if let Some(&v) = self.sb_vars.get(&binding) {
            return v;
        }
        let v = self
            .b
            .global_unique(op::VARIABLE, &[self.sh.sb_ptr, storage::STORAGE_BUFFER]);
        self.b.decorate(v, deco::DESCRIPTOR_SET, &[0]);
        self.b.decorate(v, deco::BINDING, &[binding]);
        // The VM may bind one Java array to two parameters.
        self.b.decorate(v, deco::ALIASED, &[]);
        self.sb_vars.insert(binding, v);
        v
    }

    /// The binding and byte offset an address register names.
    fn addr(&mut self, reg: &str) -> Result<(u32, u32)> {
        let binding = *self.prov.get(reg).ok_or_else(|| {
            self.unsupported(format!(
                "address `{reg}` is not derived from a pointer parameter"
            ))
        })?;
        let (off, _) = self.ld(reg)?;
        Ok((binding, off))
    }

    /// Pointer to the 32-bit word at word index `idx` of `binding`.
    fn word_ptr(&mut self, binding: u32, idx: u32) -> u32 {
        let var = self.sb_var(binding);
        let u = self.t_u32();
        let p = self.t_ptr(storage::STORAGE_BUFFER, u);
        let zero = self.c_u32(0);
        self.op(op::ACCESS_CHAIN, p, &[var, zero, idx])
    }

    fn word_index(&mut self, off: u32, plus: u32) -> u32 {
        let u = self.t_u32();
        let two = self.c_u32(2);
        let idx = self.op(op::SHIFT_RIGHT_LOGICAL, u, &[off, two]);
        if plus == 0 {
            idx
        } else {
            let k = self.c_u32(plus);
            self.op(op::I_ADD, u, &[idx, k])
        }
    }

    /// Bit position of the byte at `off` within its word.
    fn byte_shift(&mut self, off: u32) -> u32 {
        let u = self.t_u32();
        let three = self.c_u32(3);
        let lo = self.op(op::BITWISE_AND, u, &[off, three]);
        self.op(op::SHIFT_LEFT_LOGICAL, u, &[lo, three])
    }

    fn atomic(&mut self, opcode: u16, ptr: u32, v: u32) -> u32 {
        let u = self.t_u32();
        let scope = self.c_u32(SCOPE_DEVICE);
        let relaxed = self.c_u32(0);
        self.op(opcode, u, &[ptr, scope, relaxed, v])
    }

    /// A 64-bit value's two 32-bit halves.
    fn halves(&mut self, v: u32) -> (u32, u32) {
        let u = self.t_u32();
        let v2 = self.t_vec(u, 2);
        let vec = self.op(op::BITCAST, v2, &[v]);
        let lo = self.op(op::COMPOSITE_EXTRACT, u, &[vec, 0]);
        let hi = self.op(op::COMPOSITE_EXTRACT, u, &[vec, 1]);
        (lo, hi)
    }

    fn join(&mut self, lo: u32, hi: u32, to: Cls) -> u32 {
        let u = self.t_u32();
        let v2 = self.t_vec(u, 2);
        let vec = self.op(op::COMPOSITE_CONSTRUCT, v2, &[lo, hi]);
        let t = self.t_cls(to);
        self.op(op::BITCAST, t, &[vec])
    }

    // ── The kernel ─────────────────────────────────────────────────

    fn kernel(mut self) -> Result<RequiredVulkanCaps> {
        self.params()?;
        let code = self.k.code.code();
        self.provenance(code)?;
        let has_fold = code.iter().any(|i| matches!(i, Instr::WarpFold { .. }));

        let mut names = Vec::new();
        for ins in code {
            regs_of(ins, &mut names);
        }
        names.sort();
        names.dedup();
        let mut var_decls = Vec::new();
        for n in names {
            let c = match reg_cls(&n) {
                // A `%rd` that no pointer parameter flows into holds 64 bits
                // of data (a double's bit pattern for Math.min/max).
                Some(Cls::Addr) if !self.prov.contains_key(&n) => Cls::U64,
                Some(c) => c,
                None => return Err(self.unsupported(format!("register `{n}`"))),
            };
            let t = self.t_cls(c);
            let p = self.t_ptr(storage::FUNCTION, t);
            let id = self.b.id();
            inst(&mut var_decls, op::VARIABLE, &[p, id, storage::FUNCTION]);
            self.vars.insert(n, (id, c));
        }

        let (blocks, labels) = basic_blocks(code);
        let exit = blocks.len() as u32;
        let u = self.t_u32();
        let up = self.t_ptr(storage::FUNCTION, u);
        let state = self.b.id();
        inst(
            &mut var_decls,
            op::VARIABLE,
            &[up, state, storage::FUNCTION],
        );

        let [header, body, swmerge, cont, done] = [(); 5].map(|_| self.b.id());
        let case_labels: Vec<u32> = blocks.iter().map(|_| self.b.id()).collect();

        self.label(header);
        self.op_void(op::LOOP_MERGE, &[done, cont, 0]);
        self.op_void(op::BRANCH, &[body]);
        self.label(body);
        let s = self.op(op::LOAD, u, &[state]);
        self.op_void(op::SELECTION_MERGE, &[swmerge, 0]);
        let mut sw = vec![s, swmerge];
        for (i, l) in case_labels.iter().enumerate() {
            sw.extend([i as u32, *l]);
        }
        self.op_void(op::SWITCH, &sw);

        for (i, blk) in blocks.iter().enumerate() {
            self.label(case_labels[i]);
            for ins in &blk.instrs {
                self.instr(ins, has_fold)?;
            }
            let fall = if i as u32 + 1 < exit {
                i as u32 + 1
            } else {
                exit
            };
            let target_of = |l: &str, me: &Self| {
                labels
                    .get(l)
                    .copied()
                    .ok_or_else(|| me.unsupported(format!("branch to unknown label `{l}`")))
            };
            let next = match blk.term {
                Term::Fall => self.c_u32(fall),
                Term::Ret => self.c_u32(exit),
                Term::Bra(l) => {
                    let t = target_of(l, &self)?;
                    self.c_u32(t)
                }
                Term::CondBra(l, p) => {
                    let t = target_of(l, &self)?;
                    let p = self.pred(p)?;
                    let (ct, cf) = (self.c_u32(t), self.c_u32(fall));
                    self.select(Cls::U32, p, ct, cf)
                }
            };
            self.op_void(op::STORE, &[state, next]);
            self.op_void(op::BRANCH, &[swmerge]);
        }
        self.label(swmerge);
        self.op_void(op::BRANCH, &[cont]);
        self.label(cont);
        let s2 = self.op(op::LOAD, u, &[state]);
        let cexit = self.c_u32(exit);
        let more = self.cmp(op::I_NOT_EQUAL, s2, cexit);
        self.op_void(op::BRANCH_CONDITIONAL, &[more, header, done]);
        self.label(done);
        self.op_void(op::RETURN, &[]);

        self.check_device()?;
        self.finish_function(var_decls, state, header);
        Ok(self.used)
    }

    /// Refuse what the device cannot run exactly.
    fn check_device(&mut self) -> Result<()> {
        let t = self.target;
        if self.used.float64 && !t.float64 {
            return Err(self.unsupported("uses double, device lacks shaderFloat64"));
        }
        if self.used.int64 && !t.int64 {
            return Err(self.unsupported("uses long, device lacks shaderInt64"));
        }
        let strict = |uses: bool, ok: bool| uses && !ok && !t.approx_math;
        if strict(self.uses_f32, t.float_controls_f32)
            || strict(self.used.float64, t.float_controls_f64)
        {
            return Err(self.unsupported(
                "float kernel needs denormal and NaN/Inf/-0 preservation \
                 (VK_KHR_shader_float_controls); --gpu-approx-math accepts flushing",
            ));
        }
        Ok(())
    }

    fn finish_function(&mut self, var_decls: Vec<u32>, state: u32, header: u32) {
        let void = self.t_void();
        let fnty = self.b.global(op::TYPE_FUNCTION, &[void]);
        let f = self.b.id();
        let entry = self.b.id();
        let c0 = self.c_u32(0);
        let mut words = Vec::new();
        inst(&mut words, op::FUNCTION, &[void, f, 0, fnty]);
        inst(&mut words, op::LABEL, &[entry]);
        words.extend(var_decls);
        inst(&mut words, op::STORE, &[state, c0]);
        inst(&mut words, op::BRANCH, &[header]);
        words.extend(std::mem::take(&mut self.code));
        inst(&mut words, op::FUNCTION_END, &[]);
        self.b.functions.extend(words);

        let mut ep = vec![5, f]; // GLCompute
        ep.extend(string(&self.k.name));
        ep.extend([self.sh.lid, self.sh.wgid]);
        inst(&mut self.b.entries, op::ENTRY_POINT, &ep);
        inst(
            &mut self.b.modes,
            op::EXECUTION_MODE,
            &[f, mode::LOCAL_SIZE, 1, 1, 1],
        );
        for (uses, ok, width) in [
            (self.uses_f32, self.target.float_controls_f32, 32),
            (self.used.float64, self.target.float_controls_f64, 64),
        ] {
            if uses && ok {
                self.used.float_controls = true;
                self.b.extension("SPV_KHR_float_controls");
                self.b.capability(cap::DENORM_PRESERVE);
                self.b.capability(cap::SIGNED_ZERO_INF_NAN_PRESERVE);
                inst(
                    &mut self.b.modes,
                    op::EXECUTION_MODE,
                    &[f, mode::DENORM_PRESERVE, width],
                );
                inst(
                    &mut self.b.modes,
                    op::EXECUTION_MODE,
                    &[f, mode::SIGNED_ZERO_INF_NAN_PRESERVE, width],
                );
            }
        }
    }

    /// Bindings for pointer parameters, push-constant layout for the rest.
    fn params(&mut self) -> Result<()> {
        let mut members = Vec::new();
        let mut offsets = Vec::new();
        let mut offset = 0u32;
        let mut binding = 0u32;
        for p in &self.k.params {
            let (cls, size) = match p.kind {
                PtxParamKind::U64Ptr => {
                    self.binding_of.insert(p.name.clone(), binding);
                    binding += 1;
                    continue;
                }
                PtxParamKind::S32 => (Cls::U32, 4),
                PtxParamKind::F32 => (Cls::F32, 4),
                PtxParamKind::S64 => (Cls::U64, 8),
                PtxParamKind::F64 => (Cls::F64, 8),
            };
            offset = offset.div_ceil(size) * size;
            let t = self.t_cls(cls);
            self.pc_member
                .insert(p.name.clone(), (members.len() as u32, cls, t));
            members.push(t);
            offsets.push(offset);
            offset += size;
        }
        if offset > self.target.max_push_constants_size {
            return Err(self.unsupported(format!(
                "{offset} bytes of scalar arguments exceed maxPushConstantsSize {}",
                self.target.max_push_constants_size
            )));
        }
        if !members.is_empty() {
            let st = self.b.global_unique(op::TYPE_STRUCT, &members);
            self.b.decorate(st, deco::BLOCK, &[]);
            for (i, off) in offsets.iter().enumerate() {
                self.b.member_decorate(st, i as u32, deco::OFFSET, &[*off]);
            }
            let p = self.t_ptr(storage::PUSH_CONSTANT, st);
            self.pc_var = self
                .b
                .global_unique(op::VARIABLE, &[p, storage::PUSH_CONSTANT]);
        }
        Ok(())
    }

    /// Decide which buffer every address register points into.
    fn provenance(&mut self, code: &[Instr]) -> Result<()> {
        fn walk<'i>(ins: &'i Instr, out: &mut Vec<&'i Instr>) {
            match ins {
                Instr::Guarded { inner, .. } => walk(inner, out),
                other => out.push(other),
            }
        }
        let mut flat = Vec::new();
        for i in code {
            walk(i, &mut flat);
        }
        // Loops can define a register textually after a use, so iterate.
        for _ in 0..4 {
            let mut changed = false;
            for ins in &flat {
                let (dst, src) = match ins {
                    Instr::LdParam { dst, param, .. }
                        if matches!(
                            param,
                            ParamRef::ArrayPtr(_) | ParamRef::FailureFlag | ParamRef::RetPtr
                        ) =>
                    {
                        let b = *self.binding_of.get(&param.name()).ok_or_else(|| {
                            self.unsupported(format!("pointer parameter `{}`", param.name()))
                        })?;
                        (dst, Some(b))
                    }
                    Instr::ElementAddr { dst, base, .. } => (dst, self.prov.get(base).copied()),
                    Instr::Mov { dst, src, .. } if reg_cls(dst) == Some(Cls::Addr) => {
                        (dst, self.prov.get(src).copied())
                    }
                    _ => continue,
                };
                if let Some(b) = src {
                    match self.prov.insert(dst.clone(), b) {
                        Some(old) if old != b => {
                            return Err(self.unsupported(format!(
                                "address `{dst}` points into two different arrays"
                            )));
                        }
                        Some(_) => {}
                        None => changed = true,
                    }
                }
            }
            if !changed {
                break;
            }
        }
        Ok(())
    }

    // ── Instructions ───────────────────────────────────────────────

    fn instr(&mut self, ins: &Instr, has_fold: bool) -> Result<()> {
        match ins {
            Instr::Raw(text) => {
                return Err(VulkanRenderError::Unstructured {
                    kernel: self.k.name.clone(),
                    text: text.trim().to_string(),
                });
            }
            Instr::Label(_) | Instr::Bra { .. } | Instr::Ret => {
                return Err(self.unsupported("control flow inside a guarded instruction"));
            }
            Instr::ReadSpecial { dst, which } => {
                let u = self.t_u32();
                let v = match which {
                    SpecialReg::ThreadIdxX | SpecialReg::BlockIdxX => {
                        let var = if *which == SpecialReg::ThreadIdxX {
                            self.sh.lid
                        } else {
                            self.sh.wgid
                        };
                        let v3 = self.t_vec(u, 3);
                        let vec = self.op(op::LOAD, v3, &[var]);
                        self.op(op::COMPOSITE_EXTRACT, u, &[vec, 0])
                    }
                    SpecialReg::BlockDimX => self.sh.wg_x,
                    // Only the reduction epilogue reads the lane, to elect one
                    // atomic per warp; with the fold dropped every lane adds.
                    SpecialReg::LaneId if has_fold => self.c_u32(0),
                    SpecialReg::LaneId => {
                        return Err(self.unsupported("%laneid outside a reduction epilogue"));
                    }
                };
                self.st(dst, v, Cls::U32, false)?;
            }
            Instr::LdParam { dst, param, .. } => {
                if self.binding_of.contains_key(&param.name()) {
                    let zero = self.c_u32(0);
                    self.st(dst, zero, Cls::Addr, false)?;
                } else {
                    let (idx, cls, t) = *self.pc_member.get(&param.name()).ok_or_else(|| {
                        self.unsupported(format!("unknown parameter `{}`", param.name()))
                    })?;
                    let p = self.t_ptr(storage::PUSH_CONSTANT, t);
                    let ci = self.c_u32(idx);
                    let ptr = self.op(op::ACCESS_CHAIN, p, &[self.pc_var, ci]);
                    let v = self.op(op::LOAD, t, &[ptr]);
                    self.st(dst, v, cls, true)?;
                }
            }
            Instr::MovImm { dst, imm, .. } => {
                let (_, c) = self.var(dst)?;
                let v = self.imm(imm, c)?;
                self.st(dst, v, c, false)?;
            }
            Instr::Bitcast { dst, src, .. } => {
                let (v, from) = self.ld(src)?;
                let (_, to) = self.var(dst)?;
                let v = match (from, to) {
                    (a, b) if a == b => v,
                    (Cls::U32, Cls::F32)
                    | (Cls::F32, Cls::U32)
                    | (Cls::U64, Cls::F64)
                    | (Cls::F64, Cls::U64) => {
                        let t = self.t_cls(to);
                        self.op(op::BITCAST, t, &[v])
                    }
                    _ => return Err(self.unsupported(format!("bitcast {from:?} -> {to:?}"))),
                };
                self.st(dst, v, to, false)?;
            }
            Instr::Mov { dst, ty, src } => {
                let (v, c) = self.ld(src)?;
                self.st(dst, v, c, signed(*ty))?;
            }
            Instr::Bin {
                op: bop,
                ty,
                dst,
                a,
                b,
            } => self.bin(*bop, *ty, dst, a, b)?,
            Instr::MadLo { ty, dst, a, b, c } => {
                let cls = self.int_cls(*ty)?;
                let s = signed(*ty);
                let t = self.t_cls(cls);
                let va = self.operand(&Operand::Reg(a.clone()), cls, s)?;
                let vb = self.operand(&Operand::Reg(b.clone()), cls, s)?;
                let vc = self.operand(&Operand::Reg(c.clone()), cls, s)?;
                let m = self.op(op::I_MUL, t, &[va, vb]);
                let r = self.op(op::I_ADD, t, &[m, vc]);
                self.st(dst, r, cls, s)?;
            }
            Instr::ElementAddr {
                dst,
                base,
                index,
                elem_size,
                ..
            } => {
                let (_, off) = self.addr(base)?;
                let idx = self.operand(&Operand::Reg(index.clone()), Cls::U32, true)?;
                let u = self.t_u32();
                let sz = self.c_u32(*elem_size);
                let scaled = self.op(op::I_MUL, u, &[idx, sz]);
                let r = self.op(op::I_ADD, u, &[off, scaled]);
                self.st(dst, r, Cls::Addr, false)?;
            }
            Instr::LdGlobal { dst, ty, addr } => self.load_global(dst, *ty, addr)?,
            Instr::StGlobal { ty, addr, value } => self.store_global(*ty, addr, value)?,
            Instr::Setp {
                cmp,
                ty,
                dst,
                a,
                b,
                and,
            } => {
                let cls = ty_cls(*ty);
                let s = signed(*ty);
                let va = self.operand(a, cls, s)?;
                let vb = self.operand(b, cls, s)?;
                let float = matches!(cls, Cls::F32 | Cls::F64);
                let r = if *cmp == Cmp::Nan {
                    if !float {
                        return Err(self.unsupported("setp.nan on integers"));
                    }
                    let tb = self.t_bool();
                    let na = self.op(op::IS_NAN, tb, &[va]);
                    let nb = self.op(op::IS_NAN, tb, &[vb]);
                    self.op(op::LOGICAL_OR, tb, &[na, nb])
                } else {
                    let opc = match (cmp, float, s) {
                        (Cmp::Eq, true, _) => op::F_ORD_EQUAL,
                        (Cmp::Ne, true, _) => op::F_ORD_NOT_EQUAL,
                        (Cmp::Lt, true, _) => op::F_ORD_LESS_THAN,
                        (Cmp::Le, true, _) => op::F_ORD_LESS_THAN_EQUAL,
                        (Cmp::Gt, true, _) => op::F_ORD_GREATER_THAN,
                        (Cmp::Ge, true, _) => op::F_ORD_GREATER_THAN_EQUAL,
                        (Cmp::Eq, false, _) => op::I_EQUAL,
                        (Cmp::Ne, false, _) => op::I_NOT_EQUAL,
                        (Cmp::Lt, false, true) => op::S_LESS_THAN,
                        (Cmp::Lt, false, false) => op::U_LESS_THAN,
                        (Cmp::Le, false, true) => op::S_LESS_THAN_EQUAL,
                        (Cmp::Le, false, false) => op::U_LESS_THAN_EQUAL,
                        (Cmp::Gt, false, true) => op::S_GREATER_THAN,
                        (Cmp::Gt, false, false) => op::U_GREATER_THAN,
                        (Cmp::Ge, false, true) => op::S_GREATER_THAN_EQUAL,
                        (Cmp::Ge, false, false) => op::U_GREATER_THAN_EQUAL,
                        (Cmp::Nan, ..) => unreachable!(),
                    };
                    self.cmp(opc, va, vb)
                };
                let r = match and {
                    Some(p) => {
                        let pv = self.pred(p)?;
                        let tb = self.t_bool();
                        self.op(op::LOGICAL_AND, tb, &[r, pv])
                    }
                    None => r,
                };
                self.st(dst, r, Cls::Bool, false)?;
            }
            Instr::FArith {
                op: fop,
                ty,
                dst,
                a,
                b,
            } => {
                let cls = self.float_cls(*ty)?;
                if *fop == FOp::Div && !self.target.approx_math {
                    return Err(self.unsupported(
                        "float division is not correctly rounded in Vulkan (2.5 ULP)",
                    ));
                }
                let t = self.t_cls(cls);
                let va = self.operand(a, cls, false)?;
                let vb = self.operand(b, cls, false)?;
                let opc = match fop {
                    FOp::Add => op::F_ADD,
                    FOp::Sub => op::F_SUB,
                    FOp::Mul => op::F_MUL,
                    FOp::Div => op::F_DIV,
                };
                let r = self.fop(opc, t, va, vb);
                self.st(dst, r, cls, false)?;
            }
            Instr::IDivRem { rem, ty, dst, a, b } => self.div_rem(*rem, *ty, dst, a, b)?,
            Instr::Unary {
                op: uop,
                ty,
                dst,
                src,
            } => self.unary(*uop, *ty, dst, src)?,
            Instr::Fma { ty, dst, a, b, c } => {
                if !self.target.approx_math {
                    return Err(self.unsupported("Vulkan does not guarantee a fused fma"));
                }
                let cls = self.float_cls(*ty)?;
                let t = self.t_cls(cls);
                let va = self.operand(a, cls, false)?;
                let vb = self.operand(b, cls, false)?;
                let vc = self.operand(c, cls, false)?;
                let r = self.ext(t, glsl::FMA, &[va, vb, vc]);
                self.st(dst, r, cls, false)?;
            }
            Instr::Cvt {
                mode,
                dst_ty,
                src_ty,
                dst,
                src,
            } => self.cvt(*mode, *dst_ty, *src_ty, dst, src)?,
            Instr::Selp {
                ty,
                dst,
                a,
                b,
                pred,
            } => {
                let cls = ty_cls(*ty);
                let s = signed(*ty);
                let va = self.operand(a, cls, s)?;
                let vb = self.operand(b, cls, s)?;
                let p = self.pred(&PredUse {
                    reg: pred.clone(),
                    negated: false,
                })?;
                let r = self.select(cls, p, va, vb);
                self.st(dst, r, cls, s)?;
            }
            Instr::PredBin { op: pop, dst, a, b } => {
                let pa = self.pred(&PredUse {
                    reg: a.clone(),
                    negated: false,
                })?;
                let pb = self.pred(&PredUse {
                    reg: b.clone(),
                    negated: false,
                })?;
                let tb = self.t_bool();
                let opc = match pop {
                    PredOp::And => op::LOGICAL_AND,
                    PredOp::Or => op::LOGICAL_OR,
                };
                let r = self.op(opc, tb, &[pa, pb]);
                self.st(dst, r, Cls::Bool, false)?;
            }
            Instr::RedAdd { ty, addr, value } => self.red_add(*ty, addr, value)?,
            Instr::Guarded { pred, inner } => {
                let p = self.pred(pred)?;
                let (then, merge) = (self.b.id(), self.b.id());
                self.op_void(op::SELECTION_MERGE, &[merge, 0]);
                self.op_void(op::BRANCH_CONDITIONAL, &[p, then, merge]);
                self.label(then);
                self.instr(inner, has_fold)?;
                self.op_void(op::BRANCH, &[merge]);
                self.label(merge);
            }
            Instr::WarpFold { ty, .. } => {
                if matches!(ty, Ty::F32 | Ty::F64) {
                    return Err(self.unsupported("float reduction needs float atomics"));
                }
            }
        }
        Ok(())
    }

    fn int_cls(&self, ty: Ty) -> Result<Cls> {
        match ty_cls(ty) {
            c @ (Cls::U32 | Cls::U64) if ty != Ty::F16 => Ok(c),
            _ => Err(self.unsupported(format!("integer operation on {ty:?}"))),
        }
    }

    fn float_cls(&self, ty: Ty) -> Result<Cls> {
        match ty {
            Ty::F32 => Ok(Cls::F32),
            Ty::F64 => Ok(Cls::F64),
            _ => Err(self.unsupported(format!("float operation on {ty:?}"))),
        }
    }

    fn bin(&mut self, bop: BinOp, ty: Ty, dst: &str, a: &Operand, b: &Operand) -> Result<()> {
        let cls = self.int_cls(ty)?;
        let s = signed(ty);
        let t = self.t_cls(cls);
        let va = self.operand(a, cls, s)?;
        let r = if matches!(bop, BinOp::Shl | BinOp::Shr) {
            // PTX clamps a shift of >= width bits; SPIR-V leaves it undefined.
            let n = match b {
                Operand::Reg(r) => {
                    let (v, c) = self.ld(r)?;
                    self.coerce(v, c, Cls::U32, false)?
                }
                Operand::Imm(i) => self.imm(i, Cls::U32)?,
            };
            let bits = if cls == Cls::U64 { 64 } else { 32 };
            let cb = self.c_u32(bits);
            let wide = self.cmp(op::U_GREATER_THAN_EQUAL, n, cb);
            let zero = self.c_int(cls, 0);
            match (bop, s) {
                (BinOp::Shl, _) => {
                    let sh = self.op(op::SHIFT_LEFT_LOGICAL, t, &[va, n]);
                    self.select(cls, wide, zero, sh)
                }
                (_, true) => {
                    let max = self.c_u32(bits - 1);
                    let nn = self.select(Cls::U32, wide, max, n);
                    self.op(op::SHIFT_RIGHT_ARITHMETIC, t, &[va, nn])
                }
                _ => {
                    let sh = self.op(op::SHIFT_RIGHT_LOGICAL, t, &[va, n]);
                    self.select(cls, wide, zero, sh)
                }
            }
        } else {
            let vb = self.operand(b, cls, s)?;
            let opc = match bop {
                BinOp::Add => op::I_ADD,
                BinOp::Sub => op::I_SUB,
                BinOp::Mul => op::I_MUL,
                BinOp::And => op::BITWISE_AND,
                BinOp::Or => op::BITWISE_OR,
                BinOp::Xor => op::BITWISE_XOR,
                BinOp::Shl | BinOp::Shr => unreachable!(),
            };
            self.op(opc, t, &[va, vb])
        };
        self.st(dst, r, cls, s)
    }

    /// Java `/` and `%`: `MIN / -1 == MIN`, `MIN % -1 == 0`. A zero
    /// divisor is replaced by 1 so the (guarded, discarded) result is
    /// merely meaningless, never undefined behaviour.
    fn div_rem(&mut self, rem: bool, ty: Ty, dst: &str, a: &Operand, b: &Operand) -> Result<()> {
        let cls = self.int_cls(ty)?;
        let s = signed(ty);
        let t = self.t_cls(cls);
        let va = self.operand(a, cls, s)?;
        let vb = self.operand(b, cls, s)?;
        let zero = self.c_int(cls, 0);
        let one = self.c_int(cls, 1);
        let is_zero = self.cmp(op::I_EQUAL, vb, zero);
        // `%` is `a - (a / d) * d` rather than OpSRem: the RTX 2060 driver
        // answers `MIN_VALUE % -6` as `MIN_VALUE` through OpSRem, while its
        // OpSDiv is exact.
        let r = if s {
            let m1 = self.c_int(cls, u64::MAX);
            let is_m1 = self.cmp(op::I_EQUAL, vb, m1);
            let tb = self.t_bool();
            let bad = self.op(op::LOGICAL_OR, tb, &[is_zero, is_m1]);
            let d = self.select(cls, bad, one, vb);
            let q = self.op(op::S_DIV, t, &[va, d]);
            if rem {
                let qd = self.op(op::I_MUL, t, &[q, d]);
                let r = self.op(op::I_SUB, t, &[va, qd]);
                self.select(cls, is_m1, zero, r)
            } else {
                let neg = self.op(op::I_SUB, t, &[zero, va]);
                self.select(cls, is_m1, neg, q)
            }
        } else {
            let d = self.select(cls, is_zero, one, vb);
            let q = self.op(op::U_DIV, t, &[va, d]);
            if rem {
                let qd = self.op(op::I_MUL, t, &[q, d]);
                self.op(op::I_SUB, t, &[va, qd])
            } else {
                q
            }
        };
        self.st(dst, r, cls, s)
    }

    fn unary(&mut self, uop: UnOp, ty: Ty, dst: &str, src: &Operand) -> Result<()> {
        let cls = ty_cls(ty);
        let s = signed(ty);
        let t = self.t_cls(cls);
        let v = self.operand(src, cls, s)?;
        let float = matches!(cls, Cls::F32 | Cls::F64);
        let r = match (uop, float) {
            (UnOp::Neg, false) => {
                let zero = self.c_int(cls, 0);
                self.op(op::I_SUB, t, &[zero, v])
            }
            (UnOp::Abs, false) => {
                let zero = self.c_int(cls, 0);
                let neg = self.op(op::I_SUB, t, &[zero, v]);
                let lt = self.cmp(op::S_LESS_THAN, v, zero);
                self.select(cls, lt, neg, v)
            }
            // Java flips / clears the sign bit, NaN included.
            (UnOp::Neg | UnOp::Abs, true) => {
                let xor = uop == UnOp::Neg;
                let u = self.t_u32();
                let sign = self.c_u32(0x8000_0000);
                let mask = self.c_u32(0x7fff_ffff);
                if cls == Cls::F32 {
                    let bits = self.op(op::BITCAST, u, &[v]);
                    let nb = if xor {
                        self.op(op::BITWISE_XOR, u, &[bits, sign])
                    } else {
                        self.op(op::BITWISE_AND, u, &[bits, mask])
                    };
                    self.op(op::BITCAST, t, &[nb])
                } else {
                    let (lo, hi) = self.halves(v);
                    let nh = if xor {
                        self.op(op::BITWISE_XOR, u, &[hi, sign])
                    } else {
                        self.op(op::BITWISE_AND, u, &[hi, mask])
                    };
                    self.join(lo, nh, Cls::F64)
                }
            }
            (UnOp::Sqrt, true) if self.target.approx_math => self.ext(t, glsl::SQRT, &[v]),
            (UnOp::Sqrt, _) => {
                return Err(self.unsupported("sqrt is not correctly rounded in Vulkan"));
            }
            (UnOp::Ex2Approx, true) => self.ext(t, glsl::EXP2, &[v]),
            (UnOp::Ex2Approx, false) => return Err(self.unsupported("ex2 on integers")),
        };
        self.st(dst, r, cls, s)
    }

    /// An integer source normalised to its declared width (sub-word
    /// values re-extended), in its type's class.
    fn int_source(&mut self, src: &str, ty: Ty) -> Result<u32> {
        let cls = ty_cls(ty);
        let v = self.operand(&Operand::Reg(src.to_string()), cls, signed(ty))?;
        Ok(match sub_word(ty) {
            Some(w) => self.extract(v, None, w, signed(ty)),
            None => v,
        })
    }

    /// Bits `[shift, shift + width)` of a `uint`, sign- or zero-extended.
    fn extract(&mut self, v: u32, shift: Option<u32>, width: u32, signed: bool) -> u32 {
        let u = self.t_u32();
        let sh = match shift {
            Some(s) => s,
            None => self.c_u32(0),
        };
        let w = self.c_u32(width);
        let opc = if signed {
            op::BIT_FIELD_S_EXTRACT
        } else {
            op::BIT_FIELD_U_EXTRACT
        };
        self.op(opc, u, &[v, sh, w])
    }

    fn cvt(&mut self, mode: CvtMode, dst_ty: Ty, src_ty: Ty, dst: &str, src: &str) -> Result<()> {
        let is_f = |t: Ty| matches!(t, Ty::F16 | Ty::F32 | Ty::F64);
        match (is_f(dst_ty), is_f(src_ty)) {
            (false, false) => {
                let v = self.int_source(src, src_ty)?;
                let (sc, dc) = (ty_cls(src_ty), ty_cls(dst_ty));
                let v = self.coerce(v, sc, dc, signed(src_ty))?;
                let v = match sub_word(dst_ty) {
                    Some(w) => self.extract(v, None, w, signed(dst_ty)),
                    None => v,
                };
                self.st(dst, v, dc, signed(dst_ty))
            }
            (true, false) => {
                let dc = self.float_cls(dst_ty)?;
                let v = self.int_source(src, src_ty)?;
                let t = self.t_cls(dc);
                let opc = if signed(src_ty) {
                    op::CONVERT_S_TO_F
                } else {
                    op::CONVERT_U_TO_F
                };
                let r = self.op(opc, t, &[v]);
                self.st(dst, r, dc, false)
            }
            (false, true) => self.f2i(dst_ty, src_ty, dst, src),
            (true, true) => {
                let (v, c) = self.ld(src)?;
                let r = match (src_ty, dst_ty) {
                    (Ty::F16, Ty::F32) => {
                        let bits = self.coerce(v, c, Cls::U32, false)?;
                        let f = self.t_f32();
                        let v2 = self.t_vec(f, 2);
                        let pair = self.ext(v2, glsl::UNPACK_HALF_2X16, &[bits]);
                        (self.op(op::COMPOSITE_EXTRACT, f, &[pair, 0]), Cls::F32)
                    }
                    (Ty::F32, Ty::F64) | (Ty::F64, Ty::F32) => {
                        let dc = self.float_cls(dst_ty)?;
                        let sv = self.coerce(v, c, self.float_cls(src_ty)?, false)?;
                        let t = self.t_cls(dc);
                        (self.op(op::F_CONVERT, t, &[sv]), dc)
                    }
                    (a, b) if a == b && a != Ty::F16 => {
                        let dc = self.float_cls(a)?;
                        let sv = self.coerce(v, c, dc, false)?;
                        if mode == CvtMode::Rzi {
                            let t = self.t_cls(dc);
                            (self.ext(t, glsl::TRUNC, &[sv]), dc)
                        } else {
                            (sv, dc)
                        }
                    }
                    _ => {
                        return Err(self.unsupported(format!(
                            "{src_ty:?} -> {dst_ty:?} has no exactly-rounded SPIR-V form"
                        )));
                    }
                };
                self.st(dst, r.0, r.1, false)
            }
        }
    }

    /// Java's saturating float-to-int: NaN is 0, out of range clamps.
    fn f2i(&mut self, dst_ty: Ty, src_ty: Ty, dst: &str, src: &str) -> Result<()> {
        let sc = self.float_cls(src_ty)?;
        let (dc, max, min, hi, lo): (Cls, u64, u64, u64, u64) = match (dst_ty, sc) {
            (Ty::S32, Cls::F32) => (Cls::U32, 0x7fff_ffff, 0x8000_0000, 0x4F00_0000, 0xCF00_0000),
            (Ty::S64, Cls::F32) => (
                Cls::U64,
                i64::MAX as u64,
                i64::MIN as u64,
                0x5F00_0000,
                0xDF00_0000,
            ),
            (Ty::S32, Cls::F64) => (
                Cls::U32,
                0x7fff_ffff,
                0x8000_0000,
                0x41E0_0000_0000_0000,
                0xC1E0_0000_0000_0000,
            ),
            (Ty::S64, Cls::F64) => (
                Cls::U64,
                i64::MAX as u64,
                i64::MIN as u64,
                0x43E0_0000_0000_0000,
                0xC3E0_0000_0000_0000,
            ),
            _ => return Err(self.unsupported(format!("{src_ty:?} -> {dst_ty:?} conversion"))),
        };
        let v = self.operand(&Operand::Reg(src.to_string()), sc, false)?;
        let (chi, clo) = if sc == Cls::F32 {
            (self.c_f32(hi as u32), self.c_f32(lo as u32))
        } else {
            (self.c_f64(hi), self.c_f64(lo))
        };
        let t = self.t_cls(dc);
        let conv = self.op(op::CONVERT_F_TO_S, t, &[v]);
        let ge = self.cmp(op::F_ORD_GREATER_THAN_EQUAL, v, chi);
        let le = self.cmp(op::F_ORD_LESS_THAN_EQUAL, v, clo);
        let tb = self.t_bool();
        let nan = self.op(op::IS_NAN, tb, &[v]);
        let (cmax, cmin, zero) = (self.c_int(dc, max), self.c_int(dc, min), self.c_int(dc, 0));
        let r = self.select(dc, ge, cmax, conv);
        let r = self.select(dc, le, cmin, r);
        let r = self.select(dc, nan, zero, r);
        self.st(dst, r, dc, true)
    }

    fn load_global(&mut self, dst: &str, ty: Ty, addr: &str) -> Result<()> {
        let (binding, off) = self.addr(addr)?;
        let (_, dc) = self.var(dst)?;
        let u = self.t_u32();
        let idx = self.word_index(off, 0);
        let p = self.word_ptr(binding, idx);
        let word = self.op(op::LOAD, u, &[p]);
        if let Some(w) = sub_word(ty) {
            let sh = self.byte_shift(off);
            let v = self.extract(word, Some(sh), w, signed(ty));
            return self.st(dst, v, Cls::U32, signed(ty));
        }
        match ty_cls(ty) {
            Cls::U64 | Cls::F64 => {
                let idx1 = self.word_index(off, 1);
                let p1 = self.word_ptr(binding, idx1);
                let hi = self.op(op::LOAD, u, &[p1]);
                let to = if dc == Cls::F64 { Cls::F64 } else { Cls::U64 };
                let v = self.join(word, hi, to);
                self.st(dst, v, to, signed(ty))
            }
            _ if dc == Cls::F32 => {
                let f = self.t_f32();
                let v = self.op(op::BITCAST, f, &[word]);
                self.st(dst, v, Cls::F32, false)
            }
            _ => self.st(dst, word, Cls::U32, signed(ty)),
        }
    }

    /// A store value as raw bits of `cls` (`U32` or `U64`): floats are
    /// reinterpreted, never converted.
    fn store_bits(&mut self, value: &Operand, cls: Cls, signed: bool) -> Result<u32> {
        match value {
            Operand::Reg(r) => {
                let (v, c) = self.ld(r)?;
                match (c, cls) {
                    (Cls::F32, Cls::U32) | (Cls::F64, Cls::U64) => {
                        let t = self.t_cls(cls);
                        Ok(self.op(op::BITCAST, t, &[v]))
                    }
                    _ => self.coerce(v, c, cls, signed),
                }
            }
            Operand::Imm(i) => self.imm(i, cls),
        }
    }

    fn store_global(&mut self, ty: Ty, addr: &str, value: &Operand) -> Result<()> {
        let (binding, off) = self.addr(addr)?;
        let u = self.t_u32();
        let idx = self.word_index(off, 0);
        let p = self.word_ptr(binding, idx);
        if let Some(w) = sub_word(ty) {
            // Two atomics, each touching only this lane's bits, so a
            // neighbour writing the other bytes of the word is never lost.
            let v = self.store_bits(value, Cls::U32, false)?;
            let sh = self.byte_shift(off);
            let ones = self.c_u32((1u32 << w) - 1);
            let mask = self.op(op::SHIFT_LEFT_LOGICAL, u, &[ones, sh]);
            let keep = self.op(op::NOT, u, &[mask]);
            let shifted = self.op(op::SHIFT_LEFT_LOGICAL, u, &[v, sh]);
            let bits = self.op(op::BITWISE_AND, u, &[shifted, mask]);
            self.atomic(op::ATOMIC_AND, p, keep);
            self.atomic(op::ATOMIC_OR, p, bits);
            return Ok(());
        }
        if ty_cls(ty) == Cls::U64 || ty == Ty::F64 {
            let v = self.store_bits(value, Cls::U64, signed(ty))?;
            let (lo, hi) = self.halves(v);
            let idx1 = self.word_index(off, 1);
            let p1 = self.word_ptr(binding, idx1);
            self.op_void(op::STORE, &[p, lo]);
            self.op_void(op::STORE, &[p1, hi]);
        } else {
            let v = self.store_bits(value, Cls::U32, signed(ty))?;
            self.op_void(op::STORE, &[p, v]);
        }
        Ok(())
    }

    fn red_add(&mut self, ty: Ty, addr: &str, value: &str) -> Result<()> {
        let cls = self.int_cls(ty)?;
        let (binding, off) = self.addr(addr)?;
        let v = self.operand(&Operand::Reg(value.to_string()), cls, signed(ty))?;
        let idx = self.word_index(off, 0);
        let p = self.word_ptr(binding, idx);
        if cls == Cls::U32 {
            self.atomic(op::ATOMIC_I_ADD, p, v);
            return Ok(());
        }
        // 64-bit add as low-word add plus carry into the high word: exact
        // once every lane has finished, which is when the host reads it.
        let (lo, hi) = self.halves(v);
        let u = self.t_u32();
        let old = self.atomic(op::ATOMIC_I_ADD, p, lo);
        let sum = self.op(op::I_ADD, u, &[old, lo]);
        let wrapped = self.cmp(op::U_LESS_THAN, sum, old);
        let (one, zero) = (self.c_u32(1), self.c_u32(0));
        let carry = self.select(Cls::U32, wrapped, one, zero);
        let hi2 = self.op(op::I_ADD, u, &[hi, carry]);
        let idx1 = self.word_index(off, 1);
        let p1 = self.word_ptr(binding, idx1);
        self.atomic(op::ATOMIC_I_ADD, p1, hi2);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
