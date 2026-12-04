#![allow(dead_code)]
#![allow(unused_imports)]
#![allow(clippy::all)]
#![allow(deprecated)]
#![deny(duplicate_macro_attributes)]

pub mod g1;
pub mod g1_cards;
pub mod g1_concurrent;

pub use g1::{g1_object_address_census, G1CollectionType, G1Collector, G1CollectorConfig};
pub use g1_concurrent::{ConcurrentMarkController, ConcurrentMarkState};

/// I-17: G1's three mark-cycle entry points require the same witness.
///
/// `start_concurrent_mark`, `remark` and `cleanup` are all STW phases —
/// `cleanup` reclassifies and frees regions — and until 2026-08-13 they were
/// the only such entry points on the collector taking no `StopTheWorldToken`,
/// i.e. the one invariant in the G1 audit's §7 table enforced by nothing but a
/// comment. These doctests keep it a signature: a future refactor that drops
/// the parameter to "simplify" the call sites turns the suite red instead of
/// silently un-enforcing the phase.
///
/// ```compile_fail
/// use cratonvm_gc_g1::{G1Collector, G1CollectorConfig};
///
/// let gc = G1Collector::new(G1CollectorConfig::default());
/// // Missing &StopTheWorldToken — should fail to compile.
/// gc.cleanup();
/// ```
///
/// ```compile_fail
/// use cratonvm_gc_g1::{G1Collector, G1CollectorConfig};
///
/// let gc = G1Collector::new(G1CollectorConfig::default());
/// // Missing &StopTheWorldToken — should fail to compile.
/// gc.start_concurrent_mark();
/// ```
///
/// ```compile_fail
/// use cratonvm_gc_g1::{G1Collector, G1CollectorConfig};
///
/// let gc = G1Collector::new(G1CollectorConfig::default());
/// // Missing &StopTheWorldToken — should fail to compile.
/// gc.remark(&[]);
/// ```
///
/// With the token threaded through, the cycle compiles:
///
/// ```
/// use cratonvm_gc_core::StopTheWorldToken;
/// use cratonvm_gc_g1::{G1Collector, G1CollectorConfig};
///
/// let gc = G1Collector::new(G1CollectorConfig::default());
/// // SAFETY: this doctest has no other mutator threads.
/// let stw = unsafe { StopTheWorldToken::new() };
/// gc.start_concurrent_mark(&stw);
/// gc.remark(&stw, &[]);
/// gc.cleanup(&stw);
/// ```
#[cfg(doctest)]
#[allow(dead_code)]
struct _G1MarkCycleStwCompileFailDocs;
