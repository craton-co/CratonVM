// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn cast_messages_name_both_modules_as_hotspot_does() {
    assert_eq!(
        cast_text(b"Cast$B", b"Cast$C"),
        "class Cast$B cannot be cast to class Cast$C (Cast$B and Cast$C are in unnamed module of loader 'app')"
    );
    assert_eq!(
        cast_text(b"java.lang.String", b"Shape"),
        "class java.lang.String cannot be cast to class Shape (java.lang.String is in module java.base of loader 'bootstrap'; Shape is in unnamed module of loader 'app')"
    );
}

#[test]
fn array_casts_name_the_element_class_module() {
    assert_eq!(
        cast_text(b"[Ljava.lang.Object;", b"[Ljava.lang.String;"),
        concat!(
            "class [Ljava.lang.Object; cannot be cast to class [Ljava.lang.String; ",
            "([Ljava.lang.Object; and [Ljava.lang.String; are in module java.base of loader 'bootstrap')"
        )
    );
    assert_eq!(
        cast_text(b"[LShapes;", b"[I"),
        concat!(
            "class [LShapes; cannot be cast to class [I ",
            "([LShapes; is in unnamed module of loader 'app'; [I is in module java.base of loader 'bootstrap')"
        )
    );
}

// What a method that caught an exception leaves behind.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
std::arch::global_asm!(
    "cvm_test_clobber:",
    "xor ebx, ebx",
    "xor r12d, r12d",
    "xor r13d, r13d",
    "xor r14d, r14d",
    "xor r15d, r15d",
    "lea eax, [rdi + 1]",
    "ret",
);

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn calls_into_java_keep_the_callee_saved_registers() {
    let (mut a, mut b, mut c, mut d) = (1u64, 2u64, 3u64, 4u64);
    let status: i32;
    // SAFETY: a call by the C convention, declared as such.
    unsafe {
        std::arch::asm!(
            "lea rdi, [rip + cvm_test_clobber]",
            "call {call}",
            call = sym cvm_call_java,
            in("rsi") 41u64,
            in("rdx") 0u64,
            inout("r12") a,
            inout("r13") b,
            inout("r14") c,
            inout("r15") d,
            lateout("eax") status,
            clobber_abi("C"),
        );
    }
    assert_eq!((status, a, b, c, d), (42, 1, 2, 3, 4));
}
