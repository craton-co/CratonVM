// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use std::path::PathBuf;

use super::*;

fn snapshot(run_time: &[&str]) -> (World, Snapshot) {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let world = World::analyze(vec![fixtures], None, "Init").unwrap();
    let run_time: Vec<String> = run_time.iter().map(|s| s.to_string()).collect();
    let mut heap = Heap::default();
    let snap = initialize(&world, &mut heap, &run_time);
    (world, snap)
}

fn why<'a>(snap: &'a Snapshot, class: &str) -> &'a str {
    snap.run_time
        .iter()
        .find(|(c, _)| c == class)
        .map(|(_, w)| w.as_str())
        .unwrap_or_else(|| panic!("{class} was initialized at build time"))
}

#[test]
fn only_initializers_that_touch_their_own_state_run_at_build_time() {
    let (_, snap) = snapshot(&[]);
    // The fixture's own classes (the class library is in every image).
    let built: Vec<&str> = snap
        .initialized
        .iter()
        .map(String::as_str)
        .filter(|c| c.starts_with("Init"))
        .collect();
    assert_eq!(built, ["Init", "Init$Chain", "Init$Derived", "Init$Table"]);
    // It prints.
    why(&snap, "Init$Noisy");
    assert!(why(&snap, "Init$Reader").contains("reads Init$Table.counter"));
    assert!(why(&snap, "Init$Sum").contains("another class's initialization"));
}

#[test]
fn the_snapshot_holds_initialized_statics_and_their_objects() {
    let (world, snap) = snapshot(&[]);
    let slot = |class: &str, name: &str| world.static_field(class, name).unwrap().0 as usize;
    let word = |at: usize| i64::from_le_bytes(snap.statics.code[at..at + 8].try_into().unwrap());
    assert_eq!(word(slot("Init$Table", "counter")), 3);
    // Run-time classes keep their zero (or ConstantValue) initial value.
    assert_eq!(word(slot("Init$Noisy", "X")), 0);
    // Reference statics are relocations into the image heaps.
    let reloc_at = |at: usize| {
        snap.statics
            .relocs
            .iter()
            .find(|r| r.offset == at)
            .map(|r| r.target)
    };
    assert!(matches!(
        reloc_at(slot("Init$Table", "SQUARES")),
        Some(RelocTarget::ImageWritableObject(_))
    ));
    assert!(matches!(
        reloc_at(slot("Init$Table", "NAME")),
        Some(RelocTarget::ImageHeapObject(_))
    ));
    assert_eq!(reloc_at(slot("Init$Reader", "SEEN")), None);
    // int[4] primes (32 bytes), int[16] SQUARES (80), five 32-byte nodes;
    // the class library's Unsafe (16).
    assert_eq!(snap.objects.code.len(), 32 + 80 + 5 * 32 + 16);
}

#[test]
fn initialize_at_run_time_keeps_classes_and_their_dependents_lazy() {
    let (_, snap) = snapshot(&["Init$Table"]);
    assert!(why(&snap, "Init$Table").contains("--initialize-at-run-time"));
    // Derived's initialization would trigger Table's.
    assert!(why(&snap, "Init$Derived").contains("--initialize-at-run-time"));
    assert!(snap.initialized.contains("Init$Chain"));
    // A class name is not a package prefix of its nested classes.
    let (_, snap) = snapshot(&["Init"]);
    assert!(!snap.initialized.contains("Init"));
    assert!(snap.initialized.contains("Init$Chain"));
}

#[test]
fn host_dependent_concurrent_state_initializes_at_run_time() {
    let Some(jdk) = crate::world::find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let world = World::analyze(vec![fixtures], Some(&jdk), "Threads").unwrap();
    let snap = initialize(&world, &mut Heap::default(), &[]);
    // NCPU is the running host's, so its Unsafe.objectFieldOffset calls
    // compile to constants (compile.rs) instead of being evaluated here.
    assert!(why(&snap, "java/util/concurrent/ConcurrentHashMap").contains("availableProcessors"));
}
