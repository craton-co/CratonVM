// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! `cratonvm-substrate`: the runtime a native image links instead of the VM.
//!
//! It must never depend on the class-file reader, the interpreter or a JIT
//! (`ExecutionModel::NativeImageSubstrate`). This crate owns the on-disk image
//! formats and the native table so the builder (`cratonvm-aot`) and the
//! runtime read one definition.

pub mod fp;
pub mod frames;
pub mod gc;
pub mod image;
pub mod layout;
mod monitors;
pub mod natives;
mod process;
pub mod runtime;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod stacks;
pub mod threads;
pub mod unwind;
pub mod zip;
