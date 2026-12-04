//! A direct-callee bind must hold the body it binds until its wrapper pins it.
//!
//! Both method-entry doors return a raw entry from their `*_bound` closure and
//! the wrapper then re-pins it BY ADDRESS (`pin_jit_entry`). A body dropped in
//! between can be retired, its buffer recycled for another method, and the
//! re-pin then succeeds on that other method: the caller publishes a direct
//! CALL into unrelated code (Hibernate ORM: `Class.createAnnotationData`
//! calling `Class.forName` / `CodeBuilder.newBoundLabel` instead of
//! `AnnotationParser.parseAnnotations`, and JIT-code access violations).

const OPTIMIZING: &str = include_str!("compile_optimizing_artifact.rs");
const SINGLE_PASS: &str = include_str!("try_jit_compile_callee_slow.rs");

#[test]
fn the_optimizing_door_pins_a_body_it_compiled_in_place() {
    assert!(
        !OPTIMIZING.contains("drop(published_here);"),
        "the compiled-in-place callee must not be dropped before the wrapper pins it"
    );
    assert!(OPTIMIZING.contains(
        "if let Some(body) = published_here {\n            bind_pins.borrow_mut().push(body);"
    ));
}

#[test]
fn the_single_pass_door_pins_the_body_it_returns() {
    let ret = "        Some((compiled.entry_ptr() as usize, compiled.needs_context()))\n    };";
    let at = SINGLE_PASS.find(ret).expect("the bound closure's final return");
    let before = &SINGLE_PASS[..at];
    let pin = before
        .rfind("bind_pins.borrow_mut().push(std::sync::Arc::clone(&compiled));")
        .expect("the returned body is pinned");
    assert!(
        !before[pin..].contains("};"),
        "the pin sits in the same closure, right before the return"
    );
}
