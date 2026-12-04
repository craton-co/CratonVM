// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! `cratonvm-aot`: the offline image builder behind `cratonvm build-image`.
//!
//! Lives apart from `vm` and `jit` because incremental compilation is per
//! crate and those are already the largest in the workspace.

pub mod builder;
pub mod classlib;
pub mod clinit;
pub mod codegen;
pub mod compile;
pub mod describe;
pub mod insn;
pub mod lookups;
pub mod metadata;
pub mod proxy;
pub mod world;
