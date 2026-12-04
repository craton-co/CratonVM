// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Per-VM interpreter switch target profiling (`tableswitch` / `lookupswitch`)
//! and edge pruning feeds for C2 and spliced inline sites.

use crate::classloading::resolution::CachedBytecodeMethod;
use crate::classloading::ClassId;
use crate::jit::deopt::DespecRegistry;
use crate::jit::profile::MethodKey;
use crate::runtime::frame::Frame;
use crate::vm::SharedVm;
use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

const INLINE_TARGETS: usize = 16;
const SATURATE_TOTAL: u32 = 4096;
const SWITCH_MEMO_WAYS: usize = 8;

/// Lock-free observation record for a single `tableswitch` / `lookupswitch` site.
#[derive(Debug)]
pub struct SwitchSite {
    total: AtomicU32,
    /// Stores `target_pc + 1` (`0` = empty slot).
    targets: [AtomicUsize; INLINE_TARGETS],
    overflow: Mutex<Option<FxHashSet<usize>>>,
}

impl Default for SwitchSite {
    fn default() -> Self {
        Self {
            total: AtomicU32::new(0),
            targets: [const { AtomicUsize::new(0) }; INLINE_TARGETS],
            overflow: Mutex::new(None),
        }
    }
}

impl SwitchSite {
    /// Record an observed jump target bytecode PC.
    ///
    /// Once saturated (`>= SATURATE_TOTAL`), already-seen inline targets pay two
    /// relaxed loads and zero atomic writes. Unseen targets are still recorded
    /// past saturation so interpreter executions after uncommon-trap deopts are
    /// always reflected on recompile.
    #[inline]
    pub fn record(&self, target_pc: usize) {
        let encoded = target_pc.saturating_add(1);
        for slot in &self.targets {
            let v = slot.load(Ordering::Relaxed);
            if v == encoded {
                if self.total.load(Ordering::Relaxed) < SATURATE_TOTAL {
                    self.total.fetch_add(1, Ordering::Release);
                }
                return;
            }
            if v == 0 {
                match slot.compare_exchange(0, encoded, Ordering::Release, Ordering::Relaxed) {
                    Ok(_) => {
                        self.total.fetch_add(1, Ordering::Release);
                        return;
                    }
                    Err(actual) if actual == encoded => {
                        if self.total.load(Ordering::Relaxed) < SATURATE_TOTAL {
                            self.total.fetch_add(1, Ordering::Release);
                        }
                        return;
                    }
                    Err(_) => continue,
                }
            }
        }
        {
            let mut guard = self.overflow.lock();
            guard
                .get_or_insert_with(FxHashSet::default)
                .insert(target_pc);
        }
        self.total.fetch_add(1, Ordering::Release);
    }

    pub fn snapshot(&self) -> (u32, FxHashSet<usize>) {
        let total = self.total.load(Ordering::Acquire);
        let mut observed = FxHashSet::default();
        for slot in &self.targets {
            let v = slot.load(Ordering::Acquire);
            if v == 0 {
                continue;
            }
            observed.insert(v - 1);
        }
        if let Some(extra) = self.overflow.lock().as_ref() {
            observed.extend(extra.iter().copied());
        }
        (total, observed)
    }
}

#[derive(Debug)]
struct SwitchMethodCounters {
    code_len: usize,
    sites: RwLock<Vec<(usize, Arc<SwitchSite>)>>,
}

impl SwitchMethodCounters {
    fn new(code_len: usize) -> Self {
        Self {
            code_len,
            sites: RwLock::new(Vec::new()),
        }
    }

    fn site_for_pc(&self, pc: usize) -> Arc<SwitchSite> {
        {
            let guard = self.sites.read();
            if let Some((_, site)) = guard.iter().find(|&&(p, _)| p == pc) {
                return Arc::clone(site);
            }
        }
        let mut guard = self.sites.write();
        if let Some((_, site)) = guard.iter().find(|&&(p, _)| p == pc) {
            return Arc::clone(site);
        }
        let site = Arc::new(SwitchSite::default());
        guard.push((pc, Arc::clone(&site)));
        site
    }
}

/// Per-VM switch target profile store, invalidated alongside `ProfileStore`
/// on class unload and redefinition.
#[derive(Debug)]
pub struct SwitchProfileStore {
    methods: RwLock<FxHashMap<MethodKey, Arc<SwitchMethodCounters>>>,
    epoch: AtomicU64,
}

impl Default for SwitchProfileStore {
    fn default() -> Self {
        Self {
            methods: RwLock::new(FxHashMap::default()),
            epoch: AtomicU64::new(1),
        }
    }
}

impl SwitchProfileStore {
    fn get_or_create_site(
        &self,
        key: MethodKey,
        code_len: usize,
        pc: usize,
    ) -> (u64, Arc<SwitchSite>) {
        let epoch = self.epoch.load(Ordering::Relaxed);
        {
            let guard = self.methods.read();
            if let Some(counters) = guard.get(&key) {
                if counters.code_len == code_len {
                    return (epoch, counters.site_for_pc(pc));
                }
            }
        }
        let counters = {
            let mut guard = self.methods.write();
            match guard.get(&key) {
                Some(existing) if existing.code_len == code_len => Arc::clone(existing),
                _ => {
                    let c = Arc::new(SwitchMethodCounters::new(code_len));
                    guard.insert(key, Arc::clone(&c));
                    c
                }
            }
        };
        (
            self.epoch.load(Ordering::Relaxed),
            counters.site_for_pc(pc),
        )
    }

    pub fn record(&self, key: MethodKey, code_len: usize, pc: usize, target_pc: usize) {
        let (_, site) = self.get_or_create_site(key, code_len, pc);
        site.record(target_pc);
    }

    pub fn invalidate_class(&self, class_id: u32) {
        self.methods.write().retain(|k, _| k.class_id != class_id);
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub fn invalidate_classes(&self, class_ids: &FxHashSet<u32>) {
        if class_ids.is_empty() {
            return;
        }
        self.methods
            .write()
            .retain(|k, _| !class_ids.contains(&k.class_id));
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Append `(switch_pc, target_pc)` pairs for forward arms/defaults of
    /// `code[..code_len]` that were never observed across at least
    /// `min_observations` executions.
    pub fn extend_pruned_edges_for_method(
        &self,
        class_id: u32,
        method_name: &str,
        descriptor: &str,
        code: &[u8],
        code_len: usize,
        min_observations: u32,
        despec: Option<(&DespecRegistry, &str)>,
        out: &mut Vec<(usize, usize)>,
    ) {
        if class_id == 0 || code_len == 0 {
            return;
        }
        let counters = {
            let key = MethodKey {
                class_id,
                method_name: Arc::from(method_name),
                descriptor: Arc::from(descriptor),
            };
            self.methods.read().get(&key).map(Arc::clone)
        };
        let Some(counters) = counters else {
            return;
        };
        if counters.code_len != code_len {
            return;
        }
        let snapshot_sites: Vec<(usize, Arc<SwitchSite>)> = counters.sites.read().clone();
        for (sw_pc, site) in snapshot_sites {
            if sw_pc >= code_len {
                continue;
            }
            if let Some((reg, method_key)) = despec {
                if u32::try_from(sw_pc).is_ok_and(|b| reg.contains(method_key, b)) {
                    continue;
                }
            }
            let (total, observed) = site.snapshot();
            if total < min_observations || observed.is_empty() {
                continue;
            }
            let Some((len, default_target, case_targets)) =
                cratonvm_jit::ir::decode_switch_summary(code, code_len, sw_pc)
            else {
                continue;
            };
            let end_pc = sw_pc.saturating_add(len);
            let valid_targets = observed
                .iter()
                .all(|&t| t == default_target || case_targets.contains(&t));
            if !valid_targets {
                continue;
            }
            let mut seen_unpruned_targets = FxHashSet::default();
            for target in case_targets {
                if target > end_pc
                    && !observed.contains(&target)
                    && seen_unpruned_targets.insert(target)
                    && !out.contains(&(sw_pc, target))
                {
                    out.push((sw_pc, target));
                }
            }
            if default_target > end_pc
                && !observed.contains(&default_target)
                && seen_unpruned_targets.insert(default_target)
                && !out.contains(&(sw_pc, default_target))
            {
                out.push((sw_pc, default_target));
            }
        }
    }
}

type MemoEntry = (
    usize,
    u64,
    Arc<CachedBytecodeMethod>,
    usize,
    Arc<SwitchSite>,
);

thread_local! {
    static SWITCH_SITE_MEMO: RefCell<[Option<MemoEntry>; SWITCH_MEMO_WAYS]> =
        const { RefCell::new([const { None }; SWITCH_MEMO_WAYS]) };
}

/// Record one `tableswitch` / `lookupswitch` target transition for `frame`.
#[inline(never)]
pub(in crate::runtime::interpreter) fn record_switch_for_frame(
    shared: &SharedVm,
    frame: &Frame,
    pc: usize,
    target_pc: usize,
) {
    if frame.runs_obsolete_method() {
        return;
    }
    let store = &shared.jit.switch_profile_store;
    let Some(cm) = frame.cached_method() else {
        let key = MethodKey {
            class_id: frame.class_id.as_u32(),
            method_name: Arc::from(frame.method_name()),
            descriptor: Arc::from(frame.method_descriptor()),
        };
        store.record(key, frame.code.len(), pc, target_pc);
        return;
    };
    let store_ptr = (store as *const SwitchProfileStore) as usize;
    let epoch = store.epoch.load(Ordering::Relaxed);
    let way = ((Arc::as_ptr(cm) as usize >> 4) ^ pc) % SWITCH_MEMO_WAYS;
    let hit = SWITCH_SITE_MEMO
        .try_with(|memo| {
            let guard = memo.borrow();
            if let Some((sp, ep, cached_cm, cached_pc, site)) = &guard[way] {
                if *sp == store_ptr
                    && *ep == epoch
                    && *cached_pc == pc
                    && Arc::ptr_eq(cached_cm, cm)
                {
                    site.record(target_pc);
                    return true;
                }
            }
            false
        })
        .unwrap_or(false);
    if hit {
        return;
    }
    let key = MethodKey {
        class_id: cm.declaring_class_id.as_u32(),
        method_name: Arc::clone(&cm.method_name),
        descriptor: Arc::clone(&cm.method_descriptor),
    };
    let code_len = super::jit_bridge::cached_method_code_len(cm);
    let (new_epoch, site) = store.get_or_create_site(key, code_len, pc);
    site.record(target_pc);
    let _ = SWITCH_SITE_MEMO.try_with(|memo| {
        if let Ok(mut guard) = memo.try_borrow_mut() {
            guard[way] = Some((store_ptr, new_epoch, Arc::clone(cm), pc, site));
        }
    });
}

/// Top-level untaken switch edges for a compiling method, respecting `despec`.
pub(crate) fn top_level_pruned_switch_edges(
    shared: &SharedVm,
    class_id: ClassId,
    class_name: &str,
    method_name: &str,
    descriptor: &str,
    code: &[u8],
    code_len: usize,
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let method_key = format!("{class_name}.{method_name}:{descriptor}");
    shared
        .jit
        .switch_profile_store
        .extend_pruned_edges_for_method(
            class_id.as_u32(),
            method_name,
            descriptor,
            code,
            code_len,
            cratonvm_jit::ir::MIN_OBSERVATIONS_TO_PRUNE,
            Some((&shared.jit.despec_registry, &method_key)),
            &mut out,
        );
    out
}

/// Complete a decoded `tableswitch` / `lookupswitch` jump and record its target.
#[inline]
pub(in crate::runtime::interpreter) fn finish_decoded_switch(
    shared: &SharedVm,
    thread: &mut crate::threading::jvm_thread::JvmThread,
    frame_idx: usize,
    saved_pc: usize,
    offset: i32,
) {
    let target_pc = (saved_pc as i64 + offset as i64) as usize;
    record_switch_for_frame(shared, &thread.frames[frame_idx], saved_pc, target_pc);
    thread.frames[frame_idx].pc = target_pc;
}

/// Scope profile-pruned top-level switch edges for `cached` around `f`.
pub(crate) fn with_method_pruned_switches<R>(
    shared: &SharedVm,
    cached: &CachedBytecodeMethod,
    optimize: bool,
    f: impl FnOnce() -> R,
) -> R {
    if !optimize {
        return cratonvm_jit::ir::with_top_level_pruned_switch_edges(&[], Vec::new(), f);
    }
    let code_len = super::jit_bridge::cached_method_code_len(cached);
    let code = cached.code.get(..code_len).unwrap_or(&cached.code);
    let edges = top_level_pruned_switch_edges(
        shared,
        cached.declaring_class_id,
        &cached.class_name,
        &cached.method_name,
        &cached.method_descriptor,
        code,
        code.len(),
    );
    cratonvm_jit::ir::with_top_level_pruned_switch_edges(code, edges, f)
}

/// Combined callee switch edges for inline/splice admission and IR building.
pub(crate) fn merged_callee_pruned_switch_edges(
    shared: &SharedVm,
    declaring_class_id: u32,
    callee_method: &str,
    callee_desc: &str,
    code: &[u8],
    code_len: usize,
    frozen: bool,
) -> Vec<(usize, usize)> {
    if declaring_class_id == 0 {
        return Vec::new();
    }
    let mut out = if let Some(profile) = shared
        .jit
        .profile_store
        .get_profile(&MethodKey {
            class_id: declaring_class_id,
            method_name: callee_method.into(),
            descriptor: callee_desc.into(),
        }) {
        cratonvm_jit::splice_pruned_switch_edges_frozen(&profile, code, code_len, frozen)
    } else {
        Vec::new()
    };
    if cratonvm_jit::ir_splice_prune_feed_enabled() {
        let min_obs = if frozen && cratonvm_jit::ir_splice_prune_frozen_floor_enabled() {
            cratonvm_jit::SPLICE_PRUNE_FROZEN_FLOOR
        } else {
            cratonvm_jit::ir::MIN_OBSERVATIONS_TO_PRUNE
        };
        shared
            .jit
            .switch_profile_store
            .extend_pruned_edges_for_method(
                declaring_class_id,
                callee_method,
                callee_desc,
                code,
                code_len,
                min_obs,
                None,
                &mut out,
            );
    }
    out
}
