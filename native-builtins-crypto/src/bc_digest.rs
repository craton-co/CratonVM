// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Block-compression kernel for BouncyCastle's `LongDigest` (SHA-384/512 family).
//!
//! Only the compression function is native. Buffering, padding, length
//! encoding, `reset` and `Memoable` state stay real BouncyCastle bytecode, and
//! the marshalling lives at the `native-builtins` registration site.
//!
//! SHA-256 and MD5 have no kernel here: their JIT-compiled bytecode runs
//! faster than the native crossing did (`bc-java` known-issue retirement).

/// SHA-512/384 block compression over sixteen 64-bit message words.
pub fn sha512_compress(state: &mut [u64; 8], w: &[u64; 16]) {
    let _scrub = crate::scrub::ScrubOnDrop;
    let mut block = [0u8; 128];
    for (dst, &word) in block.chunks_exact_mut(8).zip(w.iter()) {
        dst.copy_from_slice(&word.to_be_bytes());
    }
    sha2::compress512(
        state,
        core::slice::from_ref(sha2::digest::generic_array::GenericArray::from_slice(&block)),
    );
}

#[cfg(test)]
mod tests;
