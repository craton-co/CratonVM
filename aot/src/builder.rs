// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! `cratonvm build-image`: classpath in, linked native executable out.
//!
//! Two passes: [`World::analyze`] computes and seals the closed world, then
//! every reachable function is compiled against it. Calls into the JDK
//! resolve only to the substrate's linked natives; anything else stops the
//! build with the construct named.

use std::path::{Path, PathBuf};
use std::process::Command;

use cratonvm_jit_api::reloc::{CodeSink, MethodSymbolId, RelocTarget};
use cratonvm_substrate::gc::{self, encode_table, Row};
use cratonvm_substrate::image::{ImageHeader, HEADER_SECTION};
use cratonvm_substrate::runtime;
use cratonvm_types::compat::CompatibilityMode;
use object::BinaryFormat;

use crate::classlib;
use crate::clinit::{self, Snapshot};
use crate::codegen::{
    symbol_of, write_object, Data, Function, ImageObject, RecordedReloc, RecordingSink, RelocForm,
    CLINIT_SECTION, CLINIT_SYMBOL, GC_SECTION, HEADER_SYMBOL, HEAP_RO_SECTION, HEAP_RO_SYMBOL,
    HEAP_RW_SECTION, META_SECTION, META_SYMBOL, STATICS_SYMBOL,
};
use crate::compile::{compile_body, BuildError, Failure, Heap};
use crate::world::{err, find_jdk, Body, World};

#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub classpath: Vec<PathBuf>,
    /// Internal or dotted name of the class declaring `main`.
    pub main_class: String,
    pub output: PathBuf,
    pub compatibility_mode: CompatibilityMode,
    /// `libcratonvm_substrate.a`; searched next to the running binary when unset.
    pub substrate: Option<PathBuf>,
    /// Classes or packages never initialized at build time
    /// (`--initialize-at-run-time`).
    pub initialize_at_run_time: Vec<String>,
    /// The JDK whose `java.base` the image compiles; [`find_jdk`] when unset.
    pub jdk: Option<PathBuf>,
}

/// Compiled closed world: one function per `world.bodies` entry, plus heap.
pub struct Compiled {
    pub world: World,
    pub heap: Heap,
    pub bodies: Vec<RecordingSink>,
    pub snapshot: Snapshot,
}

/// Analyze and seal everything reachable from `main_class.main`, run the
/// class initializations that can run at build time, compile the rest.
pub fn compile_world(
    classpath: Vec<PathBuf>,
    main_class: &str,
    initialize_at_run_time: &[String],
) -> Result<Compiled, BuildError> {
    compile_world_with(
        classpath,
        find_jdk(None).as_deref(),
        main_class,
        initialize_at_run_time,
    )
}

/// [`compile_world`] against the JDK at `jdk` (none: no `java.base`).
pub fn compile_world_with(
    classpath: Vec<PathBuf>,
    jdk: Option<&Path>,
    main_class: &str,
    initialize_at_run_time: &[String],
) -> Result<Compiled, BuildError> {
    let mut world = World::analyze(classpath, jdk, main_class)?;
    let mut heap = Heap::default();
    let class_id = world
        .class_id(crate::world::CLASS)
        .ok_or_else(|| err("java.lang.Class missing from the image"))?
        .0;
    heap.class_objects(&world.class_rows(), class_id);
    let snapshot = clinit::initialize(&world, &mut heap, initialize_at_run_time);
    world.mark_initialized(snapshot.initialized.clone());
    let bodies = world
        .bodies
        .iter()
        .map(|b| {
            if ran_at_build_time(&world, b) {
                // Nothing references it any more.
                Ok(RecordingSink {
                    code: vec![0xC3],
                    ..RecordingSink::default()
                })
            } else {
                compile_body(&world, &mut heap, b)
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    heap.literal_table();
    Ok(Compiled {
        world,
        heap,
        bodies,
        snapshot,
    })
}

/// A class-initialization thunk or `<clinit>` already run by the builder.
fn ran_at_build_time(world: &World, body: &Body) -> bool {
    match body {
        Body::ClassInit(c) => world.is_initialized(c),
        Body::Java((c, n, _)) => n == "<clinit>" && world.is_initialized(c),
        _ => false,
    }
}

/// C `main(argc, argv)`: `cvm_substrate_main(argc, argv, &header, entry,
/// &meta)`.
fn entry_stub() -> RecordingSink {
    let mut s = RecordingSink::default();
    // RecordingSink never fails.
    s.put_bytes(&[0x48, 0x83, 0xEC, 0x08]); // sub rsp, 8 (realign)
    s.put_bytes(&[0x48, 0x8D, 0x15]); // lea rdx, [rip + header]
    let _ = s.put_pcrel32(RelocTarget::ImageHeader);
    s.put_bytes(&[0x48, 0x8D, 0x0D]); // lea rcx, [rip + entry]
    let _ = s.put_pcrel32(RelocTarget::JavaMethod(MethodSymbolId(0)));
    s.put_bytes(&[0x4C, 0x8D, 0x05]); // lea r8, [rip + meta]
    let _ = s.put_pcrel32(RelocTarget::SubstrateSymbol(META_SYMBOL));
    s.put_bytes(&[0xE8]);
    let _ = s.put_pcrel32(RelocTarget::SubstrateSymbol(runtime::ENTRY));
    s.put_bytes(&[0x48, 0x83, 0xC4, 0x08, 0xC3]); // add rsp, 8; ret
    s
}

/// The relocatable object for a compiled world.
pub fn image_object(compiled: &Compiled, mode: CompatibilityMode) -> Result<Vec<u8>, BuildError> {
    let names: Vec<String> = (0..compiled.bodies.len())
        // Cast: index below u32::MAX by construction.
        .map(|i| symbol_of(RelocTarget::JavaMethod(MethodSymbolId(i as u32))).0)
        .collect();
    let entry = entry_stub();
    let failures: Vec<_> = Failure::ALL
        .iter()
        .filter_map(|f| Some((f.symbol(), f.routine(&compiled.world)?)))
        .collect();
    let mut functions: Vec<Function<'_>> = names
        .iter()
        .zip(&compiled.bodies)
        .map(|(name, body)| Function { name, body })
        .collect();
    functions.push(Function {
        name: "main",
        body: &entry,
    });
    functions.extend(failures.iter().map(|(name, body)| Function { name, body }));
    let blob = |code: Vec<u8>| RecordingSink {
        code,
        ..RecordingSink::default()
    };
    let header = blob(
        ImageHeader {
            compatibility_mode: mode,
        }
        .encode()
        .to_vec(),
    );
    let heap_ro = RecordingSink {
        code: compiled.heap.ro.clone(),
        relocs: compiled
            .heap
            .refs
            .iter()
            .map(|&(offset, o)| RecordedReloc {
                offset,
                target: RelocTarget::ImageHeapObject(o),
                form: RelocForm::Abs64,
            })
            .collect(),
        ..RecordingSink::default()
    };
    let statics = &compiled.snapshot.statics;
    let objects = &compiled.snapshot.objects;
    // Build-time initialized classes start in state 2 (done).
    let mut states = vec![0u8; compiled.world.class_names.len()];
    for c in &compiled.snapshot.initialized {
        if let Some((id, _)) = compiled.world.class_id(c) {
            states[id as usize] = 2;
        }
    }
    let clinit = blob(states);
    let classes = blob(encode_table(&compiled.world.gc_classes()));
    let static_refs = blob(encode_table(&[Row {
        key: 0,
        extra: 0,
        offsets: compiled.world.static_ref_offsets(),
    }]));
    let mut meta = RecordingSink::default();
    for symbol in gc::META_POINTERS {
        let _ = meta.put_abs64(RelocTarget::SubstrateSymbol(symbol));
    }
    let class_table = compiled
        .heap
        .class_table
        .ok_or_else(|| err("class table missing"))?;
    let _ = meta.put_abs64(RelocTarget::ImageHeapObject(class_table));
    // Cast: the writable image heap is far below u64::MAX.
    meta.put_bytes(&(objects.code.len() as u64).to_le_bytes());
    let literals = compiled
        .heap
        .literal_table
        .ok_or_else(|| err("literal table missing"))?;
    let _ = meta.put_abs64(RelocTarget::ImageHeapObject(literals));
    let (lo, hi) = compiled.world.ref_array_ids;
    meta.put_bytes(&(u64::from(lo) | u64::from(hi) << 32).to_le_bytes());
    let string_array = compiled
        .world
        .array_id("[Ljava/lang/String;")
        .ok_or_else(|| err("String[] missing from the image"))?;
    meta.put_bytes(&u64::from(string_array).to_le_bytes());
    let (c, n, d) = classlib::THREAD_RUN;
    match compiled
        .world
        .id(&Body::Java((c.into(), n.into(), d.into())))
    {
        Some(run) => {
            let _ = meta.put_abs64(RelocTarget::JavaMethod(run));
        }
        // The program starts no threads.
        None => meta.put_bytes(&0u64.to_le_bytes()),
    }
    // Where the substrate keeps a started thread's id (`threads::stamp`).
    let thread_id = compiled
        .world
        .field("java/lang/Thread", "cvmId")
        .map_or(0, |(off, _)| u64::from(off));
    meta.put_bytes(&thread_id.to_le_bytes());
    let entry = |meta: &mut RecordingSink, (c, n, d): (&str, &str, &str)| match compiled
        .world
        .id(&Body::Java((c.into(), n.into(), d.into())))
    {
        Some(entry) => {
            let _ = meta.put_abs64(RelocTarget::JavaMethod(entry));
        }
        None => meta.put_bytes(&0u64.to_le_bytes()),
    };
    entry(&mut meta, classlib::REFERENCES);
    let discovered = compiled.world.field(crate::world::REFERENCE, "discovered");
    let discovered = discovered.map_or(0, |(off, _)| u64::from(off));
    meta.put_bytes(&discovered.to_le_bytes());
    entry(&mut meta, classlib::SHUTDOWN);
    entry(&mut meta, classlib::SIGNALS);
    entry(&mut meta, classlib::OUT_OF_MEMORY);
    let data = [
        (HEADER_SECTION, HEADER_SYMBOL, false, &header),
        // Writable: `String.hash` is cached in place (`compile::Heap`).
        (HEAP_RO_SECTION, HEAP_RO_SYMBOL, true, &heap_ro),
        (HEAP_RW_SECTION, STATICS_SYMBOL, true, statics),
        (HEAP_RW_SECTION, gc::OBJECTS, true, objects),
        (CLINIT_SECTION, CLINIT_SYMBOL, true, &clinit),
        (GC_SECTION, gc::CLASSES, false, &classes),
        (GC_SECTION, gc::STATIC_REFS, false, &static_refs),
        (META_SECTION, META_SYMBOL, true, &meta),
    ]
    .map(|(section, symbol, writable, body)| Data {
        section,
        symbol,
        writable,
        body,
    });
    let image = ImageObject {
        functions: &functions,
        data: &data,
    };
    write_object(BinaryFormat::Elf, &image).map_err(|e| err(e.to_string()))
}

/// `libcratonvm_substrate.a`: `explicit`, else next to the running binary
/// (where a release ships it beside `cratonvm`).
pub fn find_substrate(explicit: Option<&Path>) -> Result<PathBuf, BuildError> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let exe = std::env::current_exe().map_err(|e| err(e.to_string()))?;
    let dir = exe.parent().ok_or_else(|| err("binary has no directory"))?;
    let lib = dir.join("libcratonvm_substrate.a");
    if lib.is_file() {
        return Ok(lib);
    }
    Err(err(format!(
        "{} not found (build it with `cargo build -p cratonvm-substrate`, or pass --substrate)",
        lib.display()
    )))
}

/// Compile, write `<output>.o`, link `<output>`, remove the object.
pub fn build(opts: &BuildOptions) -> Result<(), BuildError> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err(err(
            "build-image links Linux x86-64 executables only (Phase 6 adds other targets)",
        ));
    }
    let substrate = find_substrate(opts.substrate.as_deref())?;
    let compiled = compile_world_with(
        opts.classpath.clone(),
        find_jdk(opts.jdk.as_deref()).as_deref(),
        &opts.main_class,
        &opts.initialize_at_run_time,
    )?;
    let obj = image_object(&compiled, opts.compatibility_mode)?;
    let mut obj_path = opts.output.clone().into_os_string();
    obj_path.push(".o");
    let obj_path = PathBuf::from(obj_path);
    std::fs::write(&obj_path, obj).map_err(|e| err(format!("{}: {e}", obj_path.display())))?;
    let status = Command::new("cc")
        .arg("-o")
        .arg(&opts.output)
        .arg(&obj_path)
        .arg(&substrate)
        .args([
            // Function names stay, for debuggers.
            "-Wl,--gc-sections,--strip-debug",
            "-lgcc_s",
            "-lutil",
            "-lrt",
            "-lpthread",
            "-lm",
            "-ldl",
            "-lc",
        ])
        .status()
        .map_err(|e| err(format!("running cc: {e}")))?;
    let _ = std::fs::remove_file(&obj_path);
    if !status.success() {
        return Err(err(format!("linker failed: {status}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
