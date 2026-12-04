// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Relocatable code emission: a [`CodeSink`] that records relocations instead
//! of resolving them, and the writer that turns the result into a `.o`.

use std::collections::HashMap;

use cratonvm_jit_api::reloc::{CodeSink, ImageObjectOffset, RelocError, RelocTarget};
use cratonvm_substrate::frames::{self, Line, Site};
use cratonvm_substrate::gc::{self, encode_table, Row};
use object::write::{Object, Relocation, StandardSection, Symbol, SymbolId, SymbolSection};
use object::{
    Architecture, BinaryFormat, Endianness, RelocationEncoding, RelocationFlags, RelocationKind,
    SectionKind, SymbolFlags, SymbolKind, SymbolScope,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelocForm {
    Abs64,
    PcRel32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedReloc {
    /// Offset of the relocated field within the function body.
    pub offset: usize,
    pub target: RelocTarget,
    pub form: RelocForm,
}

/// A call site: what the collector, the unwinder and stack traces need to
/// know about the frame while the callee runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Safepoint {
    /// Return-address offset within the function.
    pub ret: usize,
    pub bci: u32,
    /// The methods there that stack traces show, innermost first.
    pub lines: Vec<Line>,
    /// See [`Site::throwable_init`].
    pub throwable_init: bool,
    /// `rbp` offsets of the frame's reference slots.
    pub refs: Vec<i32>,
}

/// One exception-table entry, lowered: bytecode range, handler code offset
/// within the function, and catch class id range (`span` `u32::MAX` catches
/// everything).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handler {
    pub start: u32,
    pub end: u32,
    pub target: u32,
    pub class: u32,
    pub span: u32,
}

/// One function's code with its unresolved references.
#[derive(Debug, Default)]
pub struct RecordingSink {
    pub code: Vec<u8>,
    pub relocs: Vec<RecordedReloc>,
    pub safepoints: Vec<Safepoint>,
    /// Exception-table entries in order (first match wins).
    pub handlers: Vec<Handler>,
    /// Bytes of local slots below `rbp`; where a handler resets `rsp`.
    pub frame_bytes: u32,
    /// What the function cannot do: it throws there at run time.
    pub gaps: Vec<String>,
}

impl RecordingSink {
    fn record(&mut self, target: RelocTarget, form: RelocForm, width: usize) {
        self.relocs.push(RecordedReloc {
            offset: self.code.len(),
            target,
            form,
        });
        self.code.resize(self.code.len() + width, 0);
    }
}

impl CodeSink for RecordingSink {
    fn position(&self) -> usize {
        self.code.len()
    }

    fn put_bytes(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn put_abs64(&mut self, target: RelocTarget) -> Result<(), RelocError> {
        self.record(target, RelocForm::Abs64, 8);
        Ok(())
    }

    fn put_pcrel32(&mut self, target: RelocTarget) -> Result<(), RelocError> {
        self.record(target, RelocForm::PcRel32, 4);
        Ok(())
    }
}

/// Link-time symbol and addend for `target`. The one place image symbol names
/// are decided; `cratonvm-substrate` and the section writers define them.
pub fn symbol_of(target: RelocTarget) -> (String, i64) {
    match target {
        RelocTarget::RuntimeHelper(h) => (h.symbol(), 0),
        RelocTarget::JavaMethod(m) => (format!("cvm_m{}", m.0), 0),
        RelocTarget::NativeBridge(n) => {
            // Ids are minted only from `native_id`, so the row exists.
            let row = &cratonvm_substrate::natives::NATIVES[n.0 as usize];
            (row.symbol.to_string(), 0)
        }
        // Cast: section offsets are far below i64::MAX.
        RelocTarget::ImageHeapObject(o) => ("cvm_image_heap".into(), o.0 as i64),
        RelocTarget::ClinitGuard(c) => ("cvm_clinit_state".into(), i64::from(c.as_u32())),
        RelocTarget::VtableBase(c) => (format!("cvm_vt{}", c.as_u32()), 0),
        RelocTarget::ImageHeader => (HEADER_SYMBOL.into(), 0),
        RelocTarget::SubstrateSymbol(name) => (name.into(), 0),
        RelocTarget::StaticField(off) => (STATICS_SYMBOL.into(), i64::from(off)),
        RelocTarget::ImageWritableObject(o) => (gc::OBJECTS.into(), o.0 as i64),
    }
}

pub const HEADER_SYMBOL: &str = "cvm_image_header";
pub const HEAP_RO_SYMBOL: &str = gc::HEAP_RO;
pub const HEAP_RO_SECTION: &str = ".craton.heap.ro";
pub const STATICS_SYMBOL: &str = gc::STATICS;
/// Static fields and build-time objects (`gc::OBJECTS`).
pub const HEAP_RW_SECTION: &str = ".craton.heap.rw";
pub const CLINIT_SYMBOL: &str = "cvm_clinit_state";
pub const CLINIT_SECTION: &str = ".craton.clinit";
/// Collector tables: frame maps, class layouts, reference statics.
pub const GC_SECTION: &str = ".craton.gc";
/// `gc::ImageMeta`, handed to the substrate entry.
pub const META_SYMBOL: &str = "cvm_image_meta";
pub const META_SECTION: &str = ".craton.meta";

/// A compiled function to place in `.text`.
pub struct Function<'a> {
    pub name: &'a str,
    pub body: &'a RecordingSink,
}

/// A data section holding one symbol; its bytes may carry `Abs64`
/// relocations.
pub struct Data<'a> {
    pub section: &'a str,
    pub symbol: &'a str,
    pub writable: bool,
    pub body: &'a RecordingSink,
}

/// Everything one object file holds. Besides `data`, the writer defines
/// `gc::TEXT` at the start of the code and `gc::STACK_MAPS` from the
/// functions' safepoints, since only it knows where each function lands.
pub struct ImageObject<'a> {
    pub functions: &'a [Function<'a>],
    pub data: &'a [Data<'a>],
}

fn defined(
    name: &str,
    value: u64,
    size: u64,
    kind: SymbolKind,
    section: object::write::SectionId,
) -> Symbol {
    Symbol {
        name: name.as_bytes().to_vec(),
        value,
        size,
        kind,
        scope: SymbolScope::Linkage,
        weak: false,
        section: SymbolSection::Section(section),
        flags: SymbolFlags::None,
    }
}

#[derive(Debug)]
pub struct EmitError(pub object::write::Error);

impl std::fmt::Display for EmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "object emission failed: {}", self.0)
    }
}

impl std::error::Error for EmitError {}

fn undefined(name: String, target: RelocTarget) -> Symbol {
    let kind = match target {
        RelocTarget::RuntimeHelper(_)
        | RelocTarget::JavaMethod(_)
        | RelocTarget::NativeBridge(_)
        | RelocTarget::SubstrateSymbol(_) => SymbolKind::Text,
        _ => SymbolKind::Data,
    };
    Symbol {
        name: name.into_bytes(),
        value: 0,
        size: 0,
        kind,
        scope: SymbolScope::Unknown,
        weak: false,
        section: SymbolSection::Undefined,
        flags: SymbolFlags::None,
    }
}

fn add_relocations(
    obj: &mut Object<'_>,
    externs: &mut HashMap<String, SymbolId>,
    section: object::write::SectionId,
    at: u64,
    body: &RecordingSink,
) -> Result<(), EmitError> {
    for r in &body.relocs {
        let (name, addend) = symbol_of(r.target);
        let symbol = match externs.get(&name) {
            Some(&id) => id,
            None => {
                let id = obj.add_symbol(undefined(name.clone(), r.target));
                externs.insert(name, id);
                id
            }
        };
        let (kind, size, addend) = match r.form {
            RelocForm::Abs64 => (RelocationKind::Absolute, 64, addend),
            // RELA convention: the displacement is measured from the field's end.
            RelocForm::PcRel32 => (RelocationKind::Relative, 32, addend - 4),
        };
        let flags = RelocationFlags::Generic {
            kind,
            encoding: RelocationEncoding::Generic,
            size,
        };
        obj.add_relocation(
            section,
            Relocation {
                // Cast: a body offset widened to the section offset type.
                offset: at + r.offset as u64,
                symbol,
                addend,
                flags,
            },
        )
        .map_err(EmitError)?;
    }
    Ok(())
}

/// The frame table (`gc::STACK_MAPS`) for functions placed at `placed`
/// offsets in `.text`; a function's index is its position in `functions`.
pub fn stack_maps(functions: &[Function<'_>], placed: &[u64]) -> Vec<u8> {
    let sites = functions
        .iter()
        .zip(placed)
        .enumerate()
        .flat_map(|(index, (f, &at))| {
            f.body.safepoints.iter().map(move |p| Site {
                // Casts: indices and offsets are far below u32::MAX.
                ret: (at + p.ret as u64) as u32,
                function: index as u32,
                bci: p.bci,
                refs: p.refs.clone(),
                lines: p.lines.clone(),
                throwable_init: p.throwable_init,
            })
        });
    frames::encode(sites.collect())
}

/// The handler table (`gc::HANDLERS`) for the same placement.
pub fn handler_table(functions: &[Function<'_>], placed: &[u64]) -> Vec<u8> {
    let rows: Vec<Row> = functions
        .iter()
        .zip(placed)
        .enumerate()
        .filter(|(_, (f, _))| !f.body.handlers.is_empty())
        .map(|(index, (f, &at))| {
            // Cast: indices and offsets are far below i32::MAX; a span of
            // u32::MAX is stored as -1.
            let mut offsets = vec![at as i32];
            for h in &f.body.handlers {
                offsets.extend([h.start, h.end, h.target, h.class, h.span].map(|w| w as i32));
            }
            Row {
                key: index as u32,
                extra: f.body.frame_bytes,
                offsets,
            }
        })
        .collect();
    encode_table(&rows)
}

/// Write an x86-64 relocatable object: functions in `.text` and each
/// [`Data`] in its own section, all symbols defined before any relocation.
pub fn write_object(format: BinaryFormat, image: &ImageObject<'_>) -> Result<Vec<u8>, EmitError> {
    let mut obj = Object::new(format, Architecture::X86_64, Endianness::Little);
    let mut externs: HashMap<String, SymbolId> = HashMap::new();
    let text = obj.section_id(StandardSection::Text);
    let mut placed = Vec::new();
    for f in image.functions {
        let at = obj.append_section_data(text, &f.body.code, 16);
        placed.push(at);
        let id = obj.add_symbol(defined(
            f.name,
            at,
            f.body.code.len() as u64,
            SymbolKind::Text,
            text,
        ));
        externs.insert(f.name.to_string(), id);
    }
    let id = obj.add_symbol(defined(gc::TEXT, 0, 0, SymbolKind::Text, text));
    externs.insert(gc::TEXT.into(), id);
    let maps = RecordingSink {
        code: stack_maps(image.functions, &placed),
        ..RecordingSink::default()
    };
    let handlers = RecordingSink {
        code: handler_table(image.functions, &placed),
        ..RecordingSink::default()
    };
    let tables = [
        Data {
            section: GC_SECTION,
            symbol: gc::STACK_MAPS,
            writable: false,
            body: &maps,
        },
        Data {
            section: GC_SECTION,
            symbol: gc::HANDLERS,
            writable: false,
            body: &handlers,
        },
    ];
    let mut data_at = Vec::new();
    for d in image.data.iter().chain(&tables) {
        let kind = if d.writable {
            SectionKind::Data
        } else {
            SectionKind::ReadOnlyData
        };
        let section = obj.add_section(Vec::new(), d.section.as_bytes().to_vec(), kind);
        // A zero-length section would put the symbol past its end.
        let bytes: &[u8] = if d.body.code.is_empty() {
            &[0; 8]
        } else {
            &d.body.code
        };
        let at = obj.append_section_data(section, bytes, 16);
        let id = obj.add_symbol(defined(
            d.symbol,
            at,
            bytes.len() as u64,
            SymbolKind::Data,
            section,
        ));
        externs.insert(d.symbol.to_string(), id);
        data_at.push((section, at, d.body));
    }
    if format == BinaryFormat::Elf {
        // Without it GNU ld assumes the object needs an executable stack.
        obj.add_section(
            Vec::new(),
            b".note.GNU-stack".to_vec(),
            SectionKind::Elf(object::elf::SHT_PROGBITS),
        );
    }
    for (f, &at) in image.functions.iter().zip(&placed) {
        add_relocations(&mut obj, &mut externs, text, at, f.body)?;
    }
    for (section, at, body) in data_at {
        add_relocations(&mut obj, &mut externs, section, at, body)?;
    }
    obj.write().map_err(EmitError)
}

#[cfg(test)]
mod tests;
