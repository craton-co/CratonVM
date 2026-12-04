// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Symbolic relocation seam shared by the JIT and the AOT image builder.
//!
//! Generated code names what it calls or loads as a [`RelocTarget`] instead of
//! a raw address. A [`CodeSink`] decides what that becomes: the in-memory JIT
//! sink resolves it to the live address immediately; the AOT object sink
//! records an ELF/Mach-O/COFF relocation for the linker.
//!
//! [`HelperId`] is an index into [`HELPER_FIELDS`], so the helper vocabulary
//! has exactly one owner: the frozen [`JitRuntimeHelpers`] ABI table.

use cratonvm_types::ClassId;

use crate::{HelperFieldDesc, HelperKind, JitRuntimeHelpers, HELPER_FIELDS};

/// A runtime helper, named by its slot in [`HELPER_FIELDS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HelperId(u16);

impl HelperId {
    /// The helper whose `JitRuntimeHelpers` field is `name`, if it is a
    /// callable slot (offsets and baked addresses are not call targets).
    pub fn by_name(name: &str) -> Option<Self> {
        HELPER_FIELDS
            .iter()
            .position(|d| d.name == name && d.kind == HelperKind::Function)
            // Cast: HELPER_FIELDS has far fewer than u16::MAX entries.
            .map(|i| HelperId(i as u16))
    }

    /// Every callable helper, in table order.
    pub fn all() -> impl Iterator<Item = HelperId> {
        HELPER_FIELDS
            .iter()
            .enumerate()
            .filter(|(_, d)| d.kind == HelperKind::Function)
            .map(|(i, _)| HelperId(i as u16))
    }

    pub fn desc(self) -> &'static HelperFieldDesc {
        &HELPER_FIELDS[usize::from(self.0)]
    }

    /// Link-time symbol of the helper in `cratonvm-substrate`.
    pub fn symbol(self) -> String {
        format!("cvm_rt_{}", self.desc().name)
    }
}

/// A Java method compiled into the image, by its dense image-local index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MethodSymbolId(pub u32);

/// A statically linked native (`Bridge` / `Intrinsic`), by image-local index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NativeMethodId(pub u32);

/// Byte offset of an object inside the image heap sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageObjectOffset(pub u64);

/// What a code word refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RelocTarget {
    RuntimeHelper(HelperId),
    JavaMethod(MethodSymbolId),
    NativeBridge(NativeMethodId),
    ImageHeapObject(ImageObjectOffset),
    ClinitGuard(ClassId),
    VtableBase(ClassId),
    /// The image's `.craton.header` section.
    ImageHeader,
    /// A symbol the substrate defines or reads, by its link name.
    SubstrateSymbol(&'static str),
    /// Byte offset into the image's writable static-field block.
    StaticField(u32),
    /// Byte offset of an object in the writable image heap (objects created
    /// by build-time class initialization).
    ImageWritableObject(ImageObjectOffset),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelocError {
    /// This sink cannot name the target (e.g. an image-heap object in JIT mode).
    Unsupported(RelocTarget),
    /// The helper slot is zero: not wired in this VM.
    Unwired(HelperId),
    /// A PC-relative displacement does not fit in 32 bits.
    OutOfRange(RelocTarget),
}

impl std::fmt::Display for RelocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelocError::Unsupported(t) => {
                write!(f, "relocation target {t:?} unsupported by this sink")
            }
            RelocError::Unwired(h) => write!(f, "runtime helper `{}` is not wired", h.desc().name),
            RelocError::OutOfRange(t) => write!(f, "rel32 displacement to {t:?} out of range"),
        }
    }
}

impl std::error::Error for RelocError {}

/// Where emitted machine code goes.
pub trait CodeSink {
    /// Bytes emitted so far.
    fn position(&self) -> usize;
    fn put_bytes(&mut self, bytes: &[u8]);
    /// An 8-byte absolute address of `target` (`movabs reg, imm64`).
    fn put_abs64(&mut self, target: RelocTarget) -> Result<(), RelocError>;
    /// A 4-byte displacement `target - end_of_field` (`call rel32`,
    /// `lea reg, [rip + disp32]`).
    fn put_pcrel32(&mut self, target: RelocTarget) -> Result<(), RelocError>;
}

impl JitRuntimeHelpers {
    /// The live address a JIT sink bakes for `target`. Only runtime helpers
    /// exist in a dynamic VM; every image-only target is
    /// [`RelocError::Unsupported`].
    pub fn resolve(&self, target: RelocTarget) -> Result<usize, RelocError> {
        match target {
            RelocTarget::RuntimeHelper(h) => match self.word_at(h.desc()) {
                0 => Err(RelocError::Unwired(h)),
                addr => Ok(addr),
            },
            other => Err(RelocError::Unsupported(other)),
        }
    }
}

/// `target - (field_address + 4)` as a rel32, or `OutOfRange`.
pub fn rel32(
    field_address: usize,
    target_address: usize,
    target: RelocTarget,
) -> Result<i32, RelocError> {
    // Cast: wrapping two's-complement difference of two addresses.
    let disp = (target_address as i64).wrapping_sub(field_address as i64 + 4);
    i32::try_from(disp).map_err(|_| RelocError::OutOfRange(target))
}

#[cfg(test)]
mod tests;
