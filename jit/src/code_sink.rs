// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The JIT's [`CodeSink`]: symbolic targets resolve to live addresses at emit
//! time, exactly as the hand-written `movabs`/`call rel32` sites do today.

use cratonvm_jit_api::reloc::{rel32, CodeSink, RelocError, RelocTarget};
use cratonvm_jit_api::JitRuntimeHelpers;

use crate::ExecutableBuffer;

pub struct InMemoryJitSink<'a> {
    pub buf: &'a mut ExecutableBuffer,
    pub helpers: &'a JitRuntimeHelpers,
}

impl CodeSink for InMemoryJitSink<'_> {
    fn position(&self) -> usize {
        self.buf.pos()
    }

    fn put_bytes(&mut self, bytes: &[u8]) {
        self.buf.emit(bytes);
    }

    fn put_abs64(&mut self, target: RelocTarget) -> Result<(), RelocError> {
        let addr = self.helpers.resolve(target)?;
        // Cast: an address baked as an imm64.
        self.buf.emit(&(addr as u64).to_le_bytes());
        Ok(())
    }

    fn put_pcrel32(&mut self, target: RelocTarget) -> Result<(), RelocError> {
        let addr = self.helpers.resolve(target)?;
        // The buffer base is stable for its lifetime (see `emit_call_absolute`),
        // so this is the field's final runtime address.
        let field = self.buf.as_ptr() as usize + self.buf.pos();
        self.buf.emit(&rel32(field, addr, target)?.to_le_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests;
