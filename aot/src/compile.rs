// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Closed-world method compiler: JVM bytecode to x86-64 SysV code through a
//! [`RecordingSink`], against a sealed [`World`], with no interpreter or
//! uncommon trap to fall back to (`ExecutionModel::NativeImageSubstrate`).
//!
//! Frame: `push rbp; mov rbp, rsp; sub rsp, 8 * slots` (16-rounded). Every
//! `(local index, kind)` pair the method uses gets its own 8-byte slot,
//! reference slots first (zeroed in the prologue), so a slot's kind never
//! changes and the collector's frame map is exact without liveness or
//! verifier merges. The operand stack is the machine stack below the slots,
//! one 8-byte slot per value (a `long` is one slot). `int` values are kept
//! sign-extended to 64 bits. Values at its top are pushed only when needed
//! there ([`Val`]): by a call or by code that does not say it leaves the stack
//! alone ([`Emitter::r`]). At a branch target the top value is in `rax` and
//! the others on the machine stack ([`Emitter::settle`]); at an exception
//! handler the exception is on the machine stack.
//!
//! Up to four `int`, `long` or floating-point locals a method's loops use
//! most live in `rbx` and `r12`-`r14`, which calls preserve. Methods with
//! exception handlers keep their locals in the frame, as a throw that lands
//! there skips the frames that saved those registers, and save and restore
//! all four for their callers.
//!
//! Every call records a safepoint: its return address and the `rbp`
//! offsets of the frame's reference slots and reference operand-stack
//! values at that point (`cratonvm_substrate::gc`). Arguments (receiver first) arrive in `rdi,
//! rsi, rdx, rcx, r8, r9`; results return in `rax`. Objects use the
//! [`cratonvm_substrate::layout`] format.
//!
//! Calls with one target whose body is small and simple are compiled in
//! place ([`Emitter::inline`]); a safepoint there lists every Java frame it
//! stands for, so stack traces do not change.
//!
//! Virtual and interface calls are devirtualized from the world's dispatch
//! table: one target is a direct call, several are a class-id cascade.
//! Failing checks (null, bounds, cast, divide by zero, negative size) jump
//! to cold blocks that call an image class-library factory, which throws the
//! exception with HotSpot's message (built at build time where it can be).
//! `athrow` calls the substrate's unwinder, which resumes the nearest frame
//! whose exception table covers the call site's bytecode index.
//!
//! Anything outside the supported subset is a [`BuildError`] naming the
//! construct, never a silent substitution.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use cratonvm_jit_api::reloc::{
    CodeSink, ImageObjectOffset, MethodSymbolId, NativeMethodId, RelocTarget,
};
use cratonvm_reader::attribute::Attribute;
use cratonvm_reader::constant_pool::ConstantPoolEntry;
use cratonvm_reader::method::ClassFileMethod;
use cratonvm_reader::ClassFile;
use cratonvm_substrate::frames::{self, Line};
use cratonvm_substrate::layout::{
    byte_array_object, primitive_array_id, string_object, string_value, ARRAY_DATA_OFFSET,
    ARRAY_LEN_OFFSET, CLASS_ARRAY_TYPE_OFFSET, CLASS_BYTES, CLASS_COMPONENT_OFFSET,
    CLASS_ID_OFFSET, CLASS_INTERFACES_OFFSET, CLASS_KIND_OFFSET, CLASS_NAME_OFFSET,
    CLASS_SUPER_OFFSET, HEADER_BYTES, REF_ARRAY_ID, STRING_ID, STRING_VALUE_OFFSET,
};
use cratonvm_substrate::{fp, gc, natives, runtime, threads};
use cratonvm_types::ClassId;

mod descriptor;
pub use descriptor::{boxing, descriptor_types, method_text, parse_descriptor, Kind};

use crate::classlib;
use crate::codegen::{Handler, RecordingSink, Safepoint};
use crate::describe;
use crate::insn::{insn_len, local_operand, switch_operands};
use crate::world::{
    concat_kind, ensured_class, indy, member_ref, record_component_call, to_string_call,
    virtual_owner, Adapt, Body, ClassRow, Indy, MemberKey, ReflectOp, World, INLINE_TARGETS,
};

/// Why an image cannot be built, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildError {
    /// `Class.method(desc)` and bytecode index, or empty for whole-image errors.
    pub at: String,
    pub reason: String,
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.at.is_empty() {
            f.write_str(&self.reason)
        } else {
            write!(f, "{}: {}", self.at, self.reason)
        }
    }
}

impl std::error::Error for BuildError {}

/// The image's string heap: string objects (each a `byte[]` then its
/// `String`) and the class-name table.
///
/// shortcut: the section is writable because `String.hash` is cached on
/// first use; a read-only split (values apart from strings) comes with
/// precomputed hashes.
#[derive(Default)]
pub struct Heap {
    pub ro: Vec<u8>,
    /// Offsets in `ro` holding the address of another `ro` object.
    pub refs: Vec<(usize, ImageObjectOffset)>,
    strings: HashMap<Vec<u8>, ImageObjectOffset>,
    /// Per class and method name ([`Heap::method`]).
    methods: HashMap<(String, String), u32>,
    /// `[u64 count][u64 offset per class id]`: the `Class` objects,
    /// offsets from the table start (`gc::ImageMeta::class_table`).
    pub class_table: Option<ImageObjectOffset>,
    /// `[u64 count][u64 address]` of the shared string constants
    /// (`gc::ImageMeta::literals`), laid out once compilation is done.
    pub literal_table: Option<ImageObjectOffset>,
    class_objects: Vec<ImageObjectOffset>,
    /// Per tested type with many instantiated classes ([`Heap::type_bits`]).
    type_bits: HashMap<String, ImageObjectOffset>,
}

impl Heap {
    fn align(&mut self) -> u64 {
        self.ro.resize(self.ro.len().next_multiple_of(8), 0);
        self.ro.len() as u64
    }

    /// A string holding UTF-8 `bytes`, shared by equal texts.
    pub fn string(&mut self, bytes: &[u8]) -> ImageObjectOffset {
        if let Some(&off) = self.strings.get(bytes) {
            return off;
        }
        let off = self.fresh_string(bytes);
        self.strings.insert(bytes.to_vec(), off);
        off
    }

    /// A string holding UTF-8 `bytes` with an identity of its own (a
    /// string computed at build time, not a literal).
    pub fn fresh_string(&mut self, bytes: &[u8]) -> ImageObjectOffset {
        let (coder, value) = string_value(bytes);
        let value_at = ImageObjectOffset(self.align());
        self.ro.extend_from_slice(&byte_array_object(&value));
        let off = self.align();
        // The value pointer is relocated; the placeholder is 0.
        self.ro.extend_from_slice(&string_object(0, coder));
        // Cast: the heap is far below usize::MAX.
        self.refs
            .push((off as usize + STRING_VALUE_OFFSET, value_at));
        ImageObjectOffset(off)
    }

    /// What stack traces name a method by (`frames::Line::method`).
    fn method(
        &mut self,
        class: &str,
        name: &str,
        file: Option<&str>,
        module: Option<&str>,
        object: Option<ImageObjectOffset>,
    ) -> u32 {
        let class = class.replace('/', ".");
        let key = (class, name.to_string());
        if let Some(&at) = self.methods.get(&key) {
            return at;
        }
        let parts = [Some(&*key.0), Some(name), file, module].map(|p| {
            // Casts: the heap is far below 4 GiB.
            p.map_or(frames::NO_PART, |p| self.string(p.as_bytes()).0 as u32)
        });
        let at = self.align() as u32;
        let object = object.map_or(frames::NO_PART, |o| o.0 as u32);
        let parts: [u32; frames::METHOD_PARTS] = [parts[0], parts[1], parts[2], parts[3], object];
        self.ro.extend(parts.iter().flat_map(|p| p.to_le_bytes()));
        self.methods.insert(key, at);
        at
    }

    /// A `byte[]` holding `bytes` (an embedded resource).
    pub fn byte_array(&mut self, bytes: &[u8]) -> ImageObjectOffset {
        let at = ImageObjectOffset(self.align());
        self.ro.extend_from_slice(&byte_array_object(bytes));
        at
    }

    /// A `byte[]` with the bits of the class ids `ids` set, which are those of
    /// type `target`'s instances; long enough for every class id.
    fn type_bits(&mut self, target: &str, ids: &[u32]) -> ImageObjectOffset {
        if let Some(&at) = self.type_bits.get(target) {
            return at;
        }
        let mut bits = vec![0u8; self.class_objects.len().div_ceil(8)];
        for &id in ids {
            bits[id as usize / 8] |= 1 << (id % 8);
        }
        let at = self.byte_array(&bits);
        self.type_bits.insert(target.to_string(), at);
        at
    }

    /// Lay out one `Class` object (class id `class_id`) per row of `rows`
    /// (indexed by class id) and the class table over them.
    pub fn class_objects(&mut self, rows: &[ClassRow], class_id: u32) {
        // The table comes first so its offsets are positive.
        let table = self.align();
        self.ro.resize(self.ro.len() + 8 * (rows.len() + 1), 0);
        for row in rows {
            let name = self.string(row.name.as_bytes());
            let at = self.align();
            let mut obj = [0u8; CLASS_BYTES];
            obj[..4].copy_from_slice(&class_id.to_le_bytes());
            obj[CLASS_KIND_OFFSET..CLASS_KIND_OFFSET + 4].copy_from_slice(&row.kind.to_le_bytes());
            // Cast: a class id is the row's index, far below u32::MAX.
            let id = self.class_objects.len() as u32;
            obj[CLASS_ID_OFFSET..CLASS_ID_OFFSET + 4].copy_from_slice(&id.to_le_bytes());
            self.ro.extend_from_slice(&obj);
            // Cast: the heap is far below usize::MAX.
            self.refs.push((at as usize + CLASS_NAME_OFFSET, name));
            self.class_objects.push(ImageObjectOffset(at));
        }
        // Superclasses, element and array classes refer to Class objects
        // laid out above.
        for (row, object) in rows.iter().zip(self.class_objects.clone()) {
            for (field, class) in [
                (CLASS_SUPER_OFFSET, row.superclass),
                (CLASS_COMPONENT_OFFSET, row.component),
                (CLASS_ARRAY_TYPE_OFFSET, row.array_type),
            ] {
                if let Some(target) = class.and_then(|c| self.class_object(c)) {
                    // Cast: as above.
                    self.refs.push((object.0 as usize + field, target));
                }
            }
            if !row.interfaces.is_empty() {
                let array = ImageObjectOffset(self.align());
                let mut obj = vec![0; ARRAY_DATA_OFFSET as usize + 8 * row.interfaces.len()];
                obj[..4].copy_from_slice(&REF_ARRAY_ID.to_le_bytes());
                let length = row.interfaces.len() as u32;
                obj[ARRAY_LEN_OFFSET as usize..ARRAY_LEN_OFFSET as usize + 4]
                    .copy_from_slice(&length.to_le_bytes());
                self.ro.extend_from_slice(&obj);
                for (i, &id) in row.interfaces.iter().enumerate() {
                    let at = array.0 as usize + ARRAY_DATA_OFFSET as usize + 8 * i;
                    self.refs
                        .extend(self.class_object(id).map(|class| (at, class)));
                }
                self.refs
                    .push((object.0 as usize + CLASS_INTERFACES_OFFSET, array));
            }
        }
        // Cast: class counts are far below u64::MAX.
        let mut words = vec![rows.len() as u64];
        words.extend(self.class_objects.iter().map(|o| o.0 - table));
        for (i, w) in words.iter().enumerate() {
            let at = table as usize + 8 * i;
            self.ro[at..at + 8].copy_from_slice(&w.to_le_bytes());
        }
        self.class_table = Some(ImageObjectOffset(table));
    }

    /// Lay out the table of every shared string constant, sorted by
    /// `(coder, value)` so `cvm_rt_intern` finds one by binary search.
    pub fn literal_table(&mut self) {
        let mut keyed: Vec<((u8, Vec<u8>), ImageObjectOffset)> = self
            .strings
            .iter()
            .map(|(text, &o)| (string_value(text), o))
            .collect();
        // The offset breaks ties so the lowest one stays when texts collide.
        keyed.sort_unstable_by(|a, b| (&a.0, a.1 .0).cmp(&(&b.0, b.1 .0)));
        keyed.dedup_by(|b, a| a.0 == b.0);
        let literals: Vec<ImageObjectOffset> = keyed.into_iter().map(|(_, o)| o).collect();
        let table = self.align();
        // Cast: string counts are far below u64::MAX.
        self.ro
            .extend_from_slice(&(literals.len() as u64).to_le_bytes());
        for (i, lit) in literals.into_iter().enumerate() {
            // Cast: the heap is far below usize::MAX.
            self.refs.push((table as usize + 8 * (i + 1), lit));
            self.ro.extend_from_slice(&[0; 8]);
        }
        self.literal_table = Some(ImageObjectOffset(table));
    }

    /// `values` as raw `u32`s in the image heap, for compiled code to read.
    pub fn u32_table(&mut self, values: &[u32]) -> ImageObjectOffset {
        let at = self.align();
        for v in values {
            self.ro.extend_from_slice(&v.to_le_bytes());
        }
        ImageObjectOffset(at)
    }

    /// The `Class` object of class id `id`.
    pub fn class_object(&self, id: u32) -> Option<ImageObjectOffset> {
        self.class_objects.get(id as usize).copied()
    }
}

/// What produced an operand-stack value, for JEP 358 "because" clauses.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Prov {
    None,
    /// Printed quoted: a local, field path or array element.
    Quoted(String),
    /// The receiver of the method being compiled: never null.
    This,
    /// A new object of exactly this class, and the local it came from.
    New(String, Option<String>),
    /// `the return value of "<method>"`.
    Return(String),
    Const(i64),
}

impl Prov {
    fn non_null(&self) -> bool {
        matches!(self, Prov::This | Prov::New(..))
    }

    fn because(&self) -> String {
        match self {
            Prov::Quoted(s) => format!(" because \"{s}\" is null"),
            Prov::Return(m) => format!(" because the return value of \"{m}\" is null"),
            _ => String::new(),
        }
    }

    fn field(&self, name: &str) -> Prov {
        match self {
            Prov::Quoted(b) | Prov::Return(b) => Prov::Quoted(format!("{b}.{name}")),
            Prov::This => Prov::Quoted(format!("this.{name}")),
            Prov::New(_, Some(b)) => Prov::Quoted(format!("{b}.{name}")),
            _ => Prov::None,
        }
    }

    fn element(&self, index: &Prov) -> Prov {
        match (self, index) {
            (Prov::Quoted(b), Prov::Quoted(i)) => Prov::Quoted(format!("{b}[{i}]")),
            (Prov::Quoted(b), Prov::Const(i)) => Prov::Quoted(format!("{b}[{i}]")),
            (Prov::Quoted(b), _) => Prov::Quoted(format!("{b}[...]")),
            _ => Prov::None,
        }
    }
}

// Argument registers in SysV order: pop encodings and register numbers.
const ARG_POP: [&[u8]; 6] = [
    &[0x5F],
    &[0x5E],
    &[0x5A],
    &[0x59],
    &[0x41, 0x58],
    &[0x41, 0x59],
];
const ARG_REG: [u8; 6] = [7, 6, 2, 1, 8, 9];

/// Kind of a float (int slot) or double (long slot) arithmetic opcode:
/// the double forms are the odd ones.
fn fp_kind(op: u8) -> Kind {
    if op & 1 == 1 {
        Kind::Long
    } else {
        Kind::Int
    }
}

fn local_disp(slot: usize) -> i32 {
    // Cast: at most 3 * 65536 slots, so this fits.
    -8 * (slot as i32 + 1)
}

/// Every branch and switch target, with the index of the jump to it:
/// `(target, jump)`.
fn jumps(code: &[u8]) -> Result<Vec<(usize, usize)>, String> {
    let mut jumps = Vec::new();
    let mut bci = 0;
    while bci < code.len() {
        // Where the offsets of the instruction's targets are.
        let offsets: Vec<usize> = match code[bci] {
            0x99..=0xA7 | 0xC6 | 0xC7 => {
                let target = branch_target(bci, i64::from(i16_at(code, bci + 1)?))?;
                jumps.push((target, bci));
                Vec::new()
            }
            0xC8 => vec![bci + 1],
            0xAA => {
                let at = switch_operands(bci);
                let n = i32_at(code, at + 8)? - i32_at(code, at + 4)? + 1;
                let n = usize::try_from(n).map_err(|_| "bad tableswitch")?;
                let cases = (0..n).map(|i| at + 12 + 4 * i);
                std::iter::once(at).chain(cases).collect()
            }
            0xAB => {
                let at = switch_operands(bci);
                let n = usize::try_from(i32_at(code, at + 4)?).map_err(|_| "bad lookupswitch")?;
                let cases = (0..n).map(|i| at + 12 + 8 * i);
                std::iter::once(at).chain(cases).collect()
            }
            _ => Vec::new(),
        };
        for at in offsets {
            jumps.push((branch_target(bci, i64::from(i32_at(code, at)?))?, bci));
        }
        bci += insn_len(code, bci)?;
    }
    Ok(jumps)
}

/// Every bytecode index some branch or switch jumps to.
fn branch_targets(code: &[u8]) -> Result<HashSet<usize>, String> {
    Ok(jumps(code)?.into_iter().map(|j| j.0).collect())
}

/// Every `(local index, kind)` the bytecode loads, stores or increments.
fn local_uses(code: &[u8]) -> Result<BTreeSet<(usize, Kind)>, String> {
    let mut uses = BTreeSet::new();
    let mut bci = 0;
    while bci < code.len() {
        uses.extend(local_use(code, bci));
        bci += insn_len(code, bci)?;
    }
    Ok(uses)
}

/// The local variable the instruction at `bci` reads or writes.
fn local_use(code: &[u8], bci: usize) -> Option<(usize, Kind)> {
    use Kind::{Int, Long, Ref};
    let (op, arg) = local_operand(code, bci);
    match op {
        0x15 | 0x17 | 0x36 | 0x38 | 0x84 => arg.map(|i| (i, Int)),
        0x16 | 0x18 | 0x37 | 0x39 => arg.map(|i| (i, Long)),
        0x19 | 0x3A => arg.map(|i| (i, Ref)),
        0x1A..=0x1D => Some((usize::from(op - 0x1A), Int)),
        0x1E..=0x21 => Some((usize::from(op - 0x1E), Long)),
        0x22..=0x25 => Some((usize::from(op - 0x22), Int)),
        0x26..=0x29 => Some((usize::from(op - 0x26), Long)),
        0x2A..=0x2D => Some((usize::from(op - 0x2A), Ref)),
        0x3B..=0x3E => Some((usize::from(op - 0x3B), Int)),
        0x3F..=0x42 => Some((usize::from(op - 0x3F), Long)),
        0x43..=0x46 => Some((usize::from(op - 0x43), Int)),
        0x47..=0x4A => Some((usize::from(op - 0x47), Long)),
        0x4B..=0x4E => Some((usize::from(op - 0x4B), Ref)),
        _ => None,
    }
}

enum ColdKind {
    DivZero,
    Npe(ImageObjectOffset),
    /// Index in `ecx`, length in `edx`.
    Aioobe,
    /// Object in `rax`; target class name.
    Cce(ImageObjectOffset),
    /// Count in `rdi`.
    NegSize,
    /// The value being stored in `rsi`.
    ArrayStore,
    StackOverflow,
}

/// Why compiled code throws by itself. Each reason has one routine in the
/// image ([`Failure::routine`]), which the failure paths call; it aligns the
/// stack and enters the class library's method that throws, as if called from
/// the failure path.
#[derive(Debug, Clone, Copy)]
pub enum Failure {
    DivZero,
    Npe,
    Aioobe,
    Cce,
    NegSize,
    ArrayStore,
    StackOverflow,
}

impl Failure {
    pub const ALL: [Failure; 7] = [
        Failure::DivZero,
        Failure::Npe,
        Failure::Aioobe,
        Failure::Cce,
        Failure::NegSize,
        Failure::ArrayStore,
        Failure::StackOverflow,
    ];

    pub fn symbol(self) -> &'static str {
        match self {
            Failure::DivZero => "cvm_fail_div",
            Failure::Npe => "cvm_fail_null",
            Failure::Aioobe => "cvm_fail_index",
            Failure::Cce => "cvm_fail_cast",
            Failure::NegSize => "cvm_fail_size",
            Failure::ArrayStore => "cvm_fail_store",
            Failure::StackOverflow => "cvm_fail_stack",
        }
    }

    /// The routine; none when the image has no method to throw with.
    pub fn routine(self, world: &World) -> Option<RecordingSink> {
        // What the failure path left in registers, as arguments. With
        // `text`, its string's read-only-heap offset follows the call.
        let (method, arguments, text): (_, &[u8], Option<&[u8]>) = match self {
            Failure::DivZero => (classlib::ARITHMETIC, &[], None),
            // mov edi, [r11]; add rdi, r10
            Failure::Npe => (
                classlib::NPE,
                &[],
                Some(&[0x41, 0x8B, 0x3B, 0x4C, 0x01, 0xD7]),
            ),
            // movsxd rdi, ecx; movsxd rsi, edx
            Failure::Aioobe => (
                classlib::AIOOBE,
                &[0x48, 0x63, 0xF9, 0x48, 0x63, 0xF2],
                None,
            ),
            // mov rdi, rax; mov esi, [r11]; add rsi, r10
            Failure::Cce => (
                classlib::CCE,
                &[0x48, 0x89, 0xC7],
                Some(&[0x41, 0x8B, 0x33, 0x4C, 0x01, 0xD6]),
            ),
            Failure::NegSize => (classlib::NEGATIVE_SIZE, &[], None),
            // mov rdi, rsi
            Failure::ArrayStore => (classlib::ARRAY_STORE, &[0x48, 0x89, 0xF7], None),
            // Disarm the check so the throw itself can run; the unwinder
            // re-arms it when it resumes a handler.
            // xor eax, eax; mov [r15 + limit], rax
            Failure::StackOverflow => (
                classlib::STACK_OVERFLOW,
                &[0x31, 0xC0, 0x49, 0x89, 0x47, threads::CONTEXT_LIMIT],
                None,
            ),
        };
        let (class, name, desc) = method;
        let id = world.id(&Body::Java((class.into(), name.into(), desc.into())))?;
        let mut s = RecordingSink::default();
        // pop r11; and rsp, -16; push r11
        s.put_bytes(&[0x41, 0x5B, 0x48, 0x83, 0xE4, 0xF0, 0x41, 0x53]);
        s.put_bytes(arguments);
        // RecordingSink never fails.
        if let Some(code) = text {
            s.put_bytes(&[0x4C, 0x8D, 0x15]); // lea r10, [rip + heap]
            let _ = s.put_pcrel32(RelocTarget::ImageHeapObject(ImageObjectOffset(0)));
            s.put_bytes(code);
        }
        s.put_bytes(&[0xE9]); // jmp method
        let _ = s.put_pcrel32(RelocTarget::JavaMethod(id));
        Some(s)
    }
}

/// A rarely taken failure path: the rel32 at `pos` jumps to it. `at` is
/// the frame's state at the failing instruction (its `ret` is set when the
/// block's call is emitted).
struct Cold {
    pos: usize,
    kind: ColdKind,
    at: Safepoint,
}

/// Where code is being generated from, for frames and local names.
#[derive(Clone, Copy)]
pub struct Site<'a> {
    pub class: &'a ClassFile,
    pub method: &'a ClassFileMethod,
}

/// Array element access width by `*aload`/`*astore` family.
#[derive(Clone, Copy)]
enum Elem {
    Int,
    Long,
    Ref,
    Byte,
    Char,
    Short,
}

impl Elem {
    fn kind(self) -> Kind {
        match self {
            Elem::Long => Kind::Long,
            Elem::Ref => Kind::Ref,
            _ => Kind::Int,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Elem::Int => "int",
            Elem::Long => "long",
            Elem::Ref => "object",
            Elem::Byte => "byte/boolean",
            Elem::Char => "char",
            Elem::Short => "short",
        }
    }
}

/// The monitor a synchronized method holds: its receiver, or its class's
/// `Class` object.
#[derive(Clone, Copy)]
enum Lock {
    This,
    Class(ImageObjectOffset),
}

/// An operand not yet on the machine stack.
#[derive(Clone, Copy, PartialEq)]
enum Val {
    Imm(i64),
    /// The frame slot at this `rbp` offset.
    Slot(i32),
    Reg(u8),
    /// A local that lives in this callee-saved register.
    Local(u8),
}

/// Registers for operands that have to leave `rax`.
const TEMPS: [u8; 6] = [10, 11, 8, 9, 7, 6];
/// Callee-saved registers for locals (`r15` is the thread's context).
const LOCAL_REGS: [u8; 4] = [3, 12, 13, 14];

/// How returns leave a method compiled in place.
#[derive(Clone)]
struct Inlined {
    /// What is known of its result.
    result: Prov,
    /// Operand-stack height below its result.
    base: usize,
    /// It returns only by falling off its end.
    falls: bool,
    /// Jumps to its end (to patch).
    ends: Vec<usize>,
}

/// [`Emitter::mark`].
struct Mark {
    depth: usize,
    code: usize,
    relocs: usize,
    safepoints: usize,
    cold: usize,
    fixups: usize,
    stack: Vec<Kind>,
    prov: Vec<Prov>,
    lazy: Vec<Val>,
}

/// What is per method while one is compiled inside another.
#[derive(Default)]
struct Scope {
    handlers: HashSet<usize>,
    news: HashMap<usize, String>,
    target_news: HashMap<usize, HashMap<usize, String>>,
    fixups: Vec<(usize, usize)>,
    offsets: HashMap<usize, usize>,
    target_state: HashMap<usize, Vec<Kind>>,
    slots: HashMap<(usize, Kind), usize>,
    places: HashMap<(usize, Kind), Val>,
    has_this: bool,
    inlined: Option<Inlined>,
    lock: Option<Lock>,
}

/// Most bytecode a method compiled in place may have, and all of them
/// together in one function.
const MAX_INLINE: usize = 70;
const MAX_INLINED: usize = 2000;
const MAX_INLINE_DEPTH: usize = 6;
/// In [`Safepoint::refs`] until [`finish`]: operand-stack value `j` is
/// `OPERAND + j`, as the frame's size is not known yet.
const OPERAND: i32 = i32::MIN;

struct Emitter<'a> {
    /// The methods around the one being compiled in place, outermost first,
    /// and the calls in them.
    outer: Vec<(Site<'a>, usize)>,
    /// Reference slots of methods being compiled in place.
    inline_refs: Vec<i32>,
    /// Bytecode compiled in place so far.
    inlined_bytes: usize,
    inlined: Option<Inlined>,
    /// Frame slots in use, and the most there were.
    next_slot: usize,
    max_slot: usize,
    /// Where the prologue's frame size is (to patch).
    frame_at: usize,
    /// Operands above the machine stack, in order: the top of `stack`.
    lazy: Vec<Val>,
    /// Registers (bit set) holding operands the current instruction took.
    held: u16,
    /// Locals that are not in a frame slot of their own: in registers, or
    /// arguments of a method compiled in place.
    places: HashMap<(usize, Kind), Val>,
    /// Callee-saved registers to restore on return, and their `rbp` offsets.
    saved: Vec<(u8, i32)>,
    /// The method's monitor, when it is synchronized.
    lock: Option<Lock>,
    sink: RecordingSink,
    /// Where each jump inside the function goes, by the position of its
    /// displacement ([`Emitter::relax`]).
    jumps: BTreeMap<usize, usize>,
    /// Ways to one place disagree about the operand stack.
    unlike: bool,
    stack: Vec<Kind>,
    prov: Vec<Prov>,
    fixups: Vec<(usize, usize)>,
    /// Code offset of each compiled bytecode index.
    offsets: HashMap<usize, usize>,
    /// Operand-stack shape on entry to each branch target.
    target_state: HashMap<usize, Vec<Kind>>,
    cold: Vec<Cold>,
    world: &'a World,
    heap: &'a mut Heap,
    /// `None` for synthetic code (thunks), whose frames traces omit.
    site: Option<Site<'a>>,
    bci: usize,
    /// Frame slot of each `(local index, kind)`; reference slots come first.
    slots: HashMap<(usize, Kind), usize>,
    ref_slots: usize,
    /// Machine-stack slots above the operand stack that the call being
    /// emitted owns (stack arguments, their padding, the consumed operand
    /// slots); [`Emitter::finish_call`] drops them.
    pending: usize,
    /// Bytecode indices of exception handlers.
    handlers: HashSet<usize>,
    /// Locals that hold a new object, and its class; the same on all ways to
    /// each branch target seen so far.
    news: HashMap<usize, String>,
    target_news: HashMap<usize, HashMap<usize, String>>,
    /// Local 0 is always the receiver.
    has_this: bool,
    /// The bytecode index of a conditional branch that directly follows the
    /// current instruction, which may take it over ([`Emitter::fuse`]).
    next_if: Option<usize>,
    /// Classes whose initialization check already ran earlier in the
    /// current basic block: initialization never reverts, so a later check
    /// there is redundant. Cleared at every branch target.
    known_init: HashSet<String>,
}

impl<'a> Emitter<'a> {
    fn new(world: &'a World, heap: &'a mut Heap, site: Option<Site<'a>>) -> Self {
        Emitter {
            lazy: Vec::new(),
            held: 0,
            outer: Vec::new(),
            inline_refs: Vec::new(),
            inlined_bytes: 0,
            inlined: None,
            next_slot: 0,
            max_slot: 0,
            frame_at: 0,
            places: HashMap::new(),
            saved: Vec::new(),
            sink: RecordingSink::default(),
            stack: Vec::new(),
            prov: Vec::new(),
            fixups: Vec::new(),
            jumps: BTreeMap::new(),
            unlike: false,
            offsets: HashMap::new(),
            target_state: HashMap::new(),
            cold: Vec::new(),
            world,
            heap,
            site,
            bci: 0,
            slots: HashMap::new(),
            ref_slots: 0,
            pending: 0,
            known_init: HashSet::new(),
            handlers: HashSet::new(),
            target_news: HashMap::new(),
            news: HashMap::new(),
            has_this: false,
            next_if: None,
            lock: None,
        }
    }

    fn disp(&self, index: usize, kind: Kind) -> Result<i32, String> {
        self.slots
            .get(&(index, kind))
            .map(|&s| local_disp(s))
            .ok_or_else(|| format!("local {index} used as {kind:?} without a slot"))
    }

    /// The frame's state at the current instruction for a call returning
    /// to `ret`: bytecode index, stack-trace text and flags, and the `rbp`
    /// offsets of reference local slots and reference operand-stack values.
    fn point(&mut self, ret: usize) -> Safepoint {
        let mut refs: Vec<i32> = (0..self.ref_slots).map(local_disp).collect();
        refs.extend(&self.inline_refs);
        for (j, k) in self.stack.iter().enumerate() {
            if *k == Kind::Ref {
                // Cast: an operand stack has at most 65535 values.
                refs.push(OPERAND + j as i32);
            }
        }
        let here = self.site.and_then(|s| self.line_at(s, self.bci));
        let throwable_init = here.is_some() && self.in_throwable_init();
        let outer = self.outer.clone();
        let callers = outer.iter().rev();
        let lines = here
            .into_iter()
            .chain(callers.filter_map(|&(site, bci)| self.line_at(site, bci)))
            .collect();
        Safepoint {
            ret,
            // Cast: code arrays are below 64 KiB. Exception tables are the
            // outermost method's.
            bci: outer.first().map_or(self.bci, |o| o.1) as u32,
            lines,
            throwable_init,
            refs,
        }
    }

    /// Whether the code is a `Throwable` constructor's or `fillInStackTrace`'s.
    fn in_throwable_init(&self) -> bool {
        self.site.is_some_and(|s| {
            matches!(&*s.method.name, "<init>" | "fillInStackTrace")
                && self
                    .world
                    .is_subtype(&s.class.this_class, classlib::THROWABLE)
        })
    }

    /// What stack traces say of `site` at `bci`; they omit class-library
    /// methods and `cvm*` entry points.
    fn line_at(&mut self, site: Site<'a>, bci: usize) -> Option<Line> {
        let class = &site.class.this_class;
        if self.world.is_classlib(class) || site.method.name.starts_with("cvm") {
            return None;
        }
        let id = self.world.class_id(class);
        let object = id.and_then(|(id, _)| self.heap.class_object(id));
        Some(Line {
            method: self.heap.method(
                class,
                &site.method.name,
                site.class.source_file(),
                self.world.jdk_module(class),
                object,
            ),
            line: line_number(site.method, bci),
        })
    }

    /// Record the call just emitted as a safepoint.
    fn safepoint(&mut self) {
        let at = self.sink.position();
        let p = self.point(at);
        self.sink.safepoints.push(p);
    }

    /// Method symbol of class-library entry point `ep`.
    fn entry_point(&self, ep: (&str, &str, &str)) -> Result<MethodSymbolId, String> {
        self.method_id(&Body::Java((ep.0.into(), ep.1.into(), ep.2.into())))
    }

    /// Emit `bytes`, which may use the machine stack and any register.
    fn b(&mut self, bytes: &[u8]) {
        self.flush();
        self.raw(bytes);
    }

    /// Emit `bytes`, which leave the machine stack alone and change no
    /// registers but `rax`, `rcx`, `rdx`, `xmm0` and `xmm1`.
    fn r(&mut self, bytes: &[u8]) {
        for reg in 0..3 {
            self.vacate(reg);
        }
        self.raw(bytes);
    }

    /// Emit the rest of an instruction, or one that changes no operand.
    fn raw(&mut self, bytes: &[u8]) {
        self.sink.put_bytes(bytes);
    }

    /// Put every operand on the machine stack. Keeps flags and registers.
    fn flush(&mut self) {
        for v in std::mem::take(&mut self.lazy) {
            self.push_val(v);
        }
    }

    fn push_val(&mut self, v: Val) {
        match v {
            Val::Imm(v) => match i32::try_from(v) {
                Ok(v) => match i8::try_from(v) {
                    Ok(v) => self.raw(&[0x6A, v as u8]), // push imm8 (sign-extended)
                    Err(_) => {
                        self.raw(&[0x68]); // push imm32 (sign-extended)
                        self.raw(&v.to_le_bytes());
                    }
                },
                Err(_) => {
                    // Casts: the two halves.
                    self.raw(&[0x68]);
                    self.raw(&(v as i32).to_le_bytes());
                    self.raw(&[0xC7, 0x44, 0x24, 0x04]); // mov dword [rsp + 4], high
                    self.raw(&((v >> 32) as i32).to_le_bytes());
                }
            },
            Val::Slot(d) => {
                self.raw(&[0xFF]); // push [rbp + d]
                self.slot(6, d);
            }
            Val::Reg(r) | Val::Local(r) if r < 8 => self.raw(&[0x50 | r]),
            Val::Reg(r) | Val::Local(r) => self.raw(&[0x41, 0x50 | (r & 7)]),
        }
    }

    /// `mov to, from` between registers.
    fn mov(&mut self, to: u8, from: u8) {
        if to != from {
            let rex = 0x48 | ((from >> 3) << 2) | (to >> 3);
            self.raw(&[rex, 0x89, 0xC0 | ((from & 7) << 3) | (to & 7)]);
        }
    }

    /// Put the operands where a branch target expects them.
    fn settle(&mut self) {
        if self.stack.is_empty() {
            return;
        }
        let top = self.lazy.pop();
        self.flush();
        match top {
            Some(v) => self.load(0, v),
            None => self.raw(&[0x58]), // pop rax
        }
        self.lazy.push(Val::Reg(0));
    }

    /// The ModRM byte (with register field `reg`) and displacement of
    /// `[rbp + d]`.
    fn slot(&mut self, reg: u8, d: i32) {
        match i8::try_from(d) {
            // Cast: the byte's bits.
            Ok(d) => self.raw(&[0x45 | ((reg & 7) << 3), d as u8]),
            Err(_) => {
                self.raw(&[0x85 | ((reg & 7) << 3)]);
                self.raw(&d.to_le_bytes());
            }
        }
    }

    /// `mov [rbp + d], reg`.
    fn save(&mut self, d: i32, reg: u8) {
        self.raw(&[0x48 | ((reg >> 3) << 2), 0x89]);
        self.slot(reg, d);
    }

    /// Load operand `v` into register `to`. Keeps flags.
    fn load(&mut self, to: u8, v: Val) {
        let (b, r) = (to >> 3, to & 7);
        match v {
            Val::Imm(v) => match i32::try_from(v) {
                Ok(v) if v >= 0 => {
                    if b != 0 {
                        self.raw(&[0x41]);
                    }
                    self.raw(&[0xB8 | r]); // mov r32, imm32 (keeps flags)
                    self.raw(&v.to_le_bytes());
                }
                Ok(v) => {
                    self.raw(&[0x48 | b, 0xC7, 0xC0 | r]); // mov r64, imm32 (sign-extended)
                    self.raw(&v.to_le_bytes());
                }
                Err(_) => {
                    self.raw(&[0x48 | b, 0xB8 | r]); // mov r64, imm64
                    self.raw(&v.to_le_bytes());
                }
            },
            Val::Slot(d) => {
                self.raw(&[0x48 | (b << 2), 0x8B]); // mov r64, [rbp + d]
                self.slot(r, d);
            }
            Val::Reg(from) | Val::Local(from) => self.mov(to, from),
        }
    }

    /// Move operands `is` picks to a free register of their own; with none
    /// free, all operands go to the machine stack.
    fn relocate(&mut self, is: impl Fn(Val) -> bool) {
        let Some(&v) = self.lazy.iter().find(|&&v| is(v)) else {
            return;
        };
        let free = TEMPS.iter().copied().find(|&t| {
            self.held & (1 << t) == 0 && !self.lazy.contains(&Val::Reg(t)) && v != Val::Reg(t)
        });
        match free {
            Some(t) => {
                self.load(t, v);
                for l in &mut self.lazy {
                    if is(*l) {
                        *l = Val::Reg(t);
                    }
                }
            }
            None => self.flush(),
        }
    }

    /// Make register `reg` free of operands.
    fn vacate(&mut self, reg: u8) {
        self.relocate(|v| v == Val::Reg(reg));
    }

    fn rel(&mut self, target: RelocTarget) {
        // RecordingSink never fails.
        let _ = self.sink.put_pcrel32(target);
    }

    fn rel32_placeholder(&mut self) -> usize {
        let pos = self.sink.position();
        self.b(&[0; 4]);
        pos
    }

    fn patch(&mut self, pos: usize, to: usize) {
        self.jumps.insert(pos, to);
    }

    /// Let the short jump whose displacement is before `from` go here.
    fn short_to_here(&mut self, from: usize) {
        self.patch(from - 1, self.sink.position());
    }

    /// Fill in the jumps, the near ones in their short form.
    fn relax(&mut self) {
        let code = std::mem::take(&mut self.sink.code);
        // Displacement position, target, opcode bytes and displacement bytes
        // of each jump; shortening one brings the others closer.
        struct Jump {
            pos: usize,
            to: usize,
            op: usize,
            len: usize,
        }
        let jumps: Vec<Jump> = std::mem::take(&mut self.jumps)
            .into_iter()
            .map(|(pos, to)| {
                let (op, len) = match code[pos - 1] {
                    0xE9 => (1, 4),
                    0x80..=0x8F if code[pos - 2] == 0x0F => (2, 4),
                    _ => (1, 1),
                };
                Jump { pos, to, op, len }
            })
            .collect();
        // How many bytes are gone before each jump.
        let mut gone: Vec<usize> = vec![0; jumps.len() + 1];
        let mut short = vec![false; jumps.len()];
        loop {
            for (i, j) in jumps.iter().enumerate() {
                let cut = if short[i] { j.op + j.len - 2 } else { 0 };
                gone[i + 1] = gone[i] + cut;
            }
            let place = |at: usize| at - gone[jumps.partition_point(|j| j.pos + j.len <= at)];
            let more: Vec<usize> = (0..jumps.len())
                .filter(|&i| {
                    let j = &jumps[i];
                    let end = place(j.pos + j.len);
                    j.len == 4 && !short[i] && i8::try_from(place(j.to) as i64 - end as i64).is_ok()
                })
                .collect();
            if more.is_empty() {
                break;
            }
            for i in more {
                short[i] = true;
            }
        }
        let place = |at: usize| at - gone[jumps.partition_point(|j| j.pos + j.len <= at)];
        let mut out = Vec::with_capacity(code.len());
        let mut from = 0;
        for (j, &short) in jumps.iter().zip(&short) {
            let disp = place(j.to) as i64 - place(j.pos + j.len) as i64;
            // Casts: function bodies are far below 2 GiB, and short jumps fit.
            if short {
                out.extend(&code[from..j.pos - j.op]);
                out.push(if j.op == 2 {
                    code[j.pos - 1] - 0x10
                } else {
                    0xEB
                });
                out.push(disp as i8 as u8);
            } else {
                out.extend(&code[from..j.pos]);
                out.extend(&(disp as i32).to_le_bytes()[..j.len]);
            }
            from = j.pos + j.len;
        }
        out.extend(&code[from..]);
        for r in &mut self.sink.relocs {
            r.offset = place(r.offset);
        }
        for p in &mut self.sink.safepoints {
            p.ret = place(p.ret);
        }
        for h in &mut self.sink.handlers {
            h.target = place(h.target as usize) as u32;
        }
        self.sink.code = out;
    }

    fn here_to(&mut self, pos: usize) {
        assert!(
            self.lazy.is_empty(),
            "a label inside an instruction with operands in registers"
        );
        let here = self.sink.position();
        self.patch(pos, here);
    }

    fn string(&mut self, text: &str) -> ImageObjectOffset {
        self.heap.string(text.as_bytes())
    }

    fn push(&mut self, kind: Kind) {
        self.push_with(kind, Prov::None);
    }

    fn push_with(&mut self, kind: Kind, prov: Prov) {
        self.push_lazy(kind, prov, Val::Reg(0));
    }

    fn push_lazy(&mut self, kind: Kind, prov: Prov, v: Val) {
        self.lazy.push(v);
        self.stack.push(kind);
        self.prov.push(prov);
    }

    /// Take the top operand into the register `enc` (a `pop`) names.
    fn pop(&mut self, want: Option<Kind>, enc: &[u8]) -> Result<(Kind, Prov), String> {
        let k = self.stack.pop().ok_or("operand stack underflow")?;
        let p = self.prov.pop().unwrap_or(Prov::None);
        if want.is_some_and(|w| w != k) {
            return Err(format!("operand kind {k:?}, expected {want:?}"));
        }
        let reg = match enc {
            [0x41, pop] => 8 | (pop & 7),
            _ => enc[0] & 7,
        };
        match self.lazy.pop() {
            Some(v) => {
                if let Val::Reg(from) = v {
                    // Not free for what has to leave `reg`.
                    self.held |= 1 << from;
                }
                self.vacate(reg);
                self.load(reg, v);
            }
            None => self.raw(enc),
        }
        self.held |= 1 << reg;
        Ok((k, p))
    }

    fn pop_rax(&mut self, want: Kind) -> Result<Prov, String> {
        self.pop(Some(want), &[0x58]).map(|(_, p)| p)
    }

    fn pop_rcx(&mut self, want: Kind) -> Result<Prov, String> {
        self.pop(Some(want), &[0x59]).map(|(_, p)| p)
    }

    fn push_imm(&mut self, v: i64, kind: Kind) {
        self.push_lazy(kind, Prov::Const(v), Val::Imm(v));
    }

    fn sext_eax(&mut self) {
        self.r(&[0x48, 0x63, 0xC0]); // movsxd rax, eax
    }

    fn local_name(&self, slot: usize) -> String {
        let Some(site) = &self.site else {
            return format!("<local{slot}>");
        };
        let code = site.method.code();
        let table = code.and_then(|c| {
            c.attributes.iter().find_map(|a| match a {
                Attribute::LocalVariableTable(rows) => Some(rows),
                _ => None,
            })
        });
        if let Some(rows) = table {
            let found = rows.iter().find(|r| {
                usize::from(r.index) == slot
                    && usize::from(r.start_pc) <= self.bci
                    && self.bci < usize::from(r.start_pc) + usize::from(r.length)
            });
            if let Some(name) = found.and_then(|r| site.class.constant_pool.get_utf8(r.name_index))
            {
                return name.to_string();
            }
            return format!("<local{slot}>");
        }
        let receiver = usize::from(!site.method.is_static());
        if receiver == 1 && slot == 0 {
            return "this".into();
        }
        let params = parse_descriptor(&site.method.descriptor)
            .map(|p| p.0)
            .unwrap_or_default();
        let mut at = receiver;
        for (i, k) in params.iter().enumerate() {
            if at == slot {
                return format!("<parameter{}>", i + 1);
            }
            at += if *k == Kind::Long { 2 } else { 1 };
        }
        format!("<local{slot}>")
    }

    /// Where a local lives.
    fn place(&self, index: usize, kind: Kind) -> Result<Val, String> {
        match self.places.get(&(index, kind)) {
            Some(&v) => Ok(v),
            None => self.disp(index, kind).map(Val::Slot),
        }
    }

    fn load_local(&mut self, index: usize, kind: Kind) -> Result<(), String> {
        let v = self.place(index, kind)?;
        let new = self.news.get(&index).filter(|_| kind == Kind::Ref).cloned();
        let prov = if let Some(class) = new {
            Prov::New(class, Some(self.local_name(index)))
        } else if self.has_this && index == 0 {
            Prov::This
        } else {
            Prov::Quoted(self.local_name(index))
        };
        self.push_lazy(kind, prov, v);
        Ok(())
    }

    fn store_local(&mut self, index: usize, kind: Kind) -> Result<(), String> {
        let place = self.place(index, kind)?;
        let value = self.pop_rax(kind)?;
        match value {
            Prov::New(class, _) if kind == Kind::Ref => self.news.insert(index, class),
            _ => self.news.remove(&index),
        };
        // Operands loaded from the local keep its old value.
        self.relocate(|v| v == place);
        match place {
            Val::Slot(d) => self.save(d, 0),
            Val::Local(r) | Val::Reg(r) => self.mov(r, 0),
            Val::Imm(_) => {}
        }
        Ok(())
    }

    /// `iinc`.
    fn increment(&mut self, index: usize, by: i32) -> Result<(), String> {
        let place = self.place(index, Kind::Int)?;
        self.relocate(|v| v == place);
        if let Val::Local(r) = place {
            let (b, n) = (r >> 3, r & 7);
            self.raw(&[0x40 | b, 0x81, 0xC0 | n]); // add r32, imm32
            self.raw(&by.to_le_bytes());
            self.raw(&[0x48 | (b << 2) | b, 0x63, 0xC0 | (n << 3) | n]); // movsxd r64, r32
            return Ok(());
        }
        self.load_local(index, Kind::Int)?;
        self.pop_rax(Kind::Int)?;
        self.r(&[0x05]); // add eax, imm32
        self.raw(&by.to_le_bytes());
        self.sext_eax();
        self.push(Kind::Int);
        self.store_local(index, Kind::Int)
    }

    /// Return from the method, its result in `rax`.
    fn leave(&mut self) {
        for (r, d) in self.saved.clone() {
            self.load(r, Val::Slot(d));
        }
        self.raw(&[0xC9, 0xC3]); // leave; ret
        self.lazy.clear();
    }

    /// Binary op on rax (left) and rcx (right); `body` leaves the result in rax.
    fn binop(&mut self, kind: Kind, right: Kind, body: &[u8]) -> Result<(), String> {
        if self.binop_direct(kind, right, body)? {
            return Ok(());
        }
        self.pop_rcx(right)?;
        self.pop_rax(kind)?;
        self.r(body);
        if kind == Kind::Int {
            self.sext_eax();
        }
        self.push(kind);
        Ok(())
    }

    /// [`Emitter::binop`] for a right operand the instruction can name itself.
    fn binop_direct(&mut self, kind: Kind, right: Kind, body: &[u8]) -> Result<bool, String> {
        let Some(&v) = self.lazy.last() else {
            return Ok(false);
        };
        let (rex, op) = match body {
            [0x48, op @ ..] => (0x48, op),
            op => (0x40, op),
        };
        let code: Vec<u8> = match (v, op) {
            (Val::Imm(v), _) if i32::try_from(v).is_ok() => {
                // Cast: just checked.
                let imm = (v as i32).to_le_bytes();
                match op {
                    // add, or, and, sub, xor rax, imm32
                    [alu, 0xC8] => [&[rex, alu | 5][..], &imm].concat(),
                    [0x0F, 0xAF, 0xC1] => [&[rex, 0x69, 0xC0][..], &imm].concat(),
                    // Shifts mask their count themselves.
                    [0xD3, by] => vec![rex, 0xC1, *by, imm[0]],
                    _ => return Ok(false),
                }
            }
            (Val::Local(r), [alu, 0xC8]) => {
                vec![rex | ((r >> 3) << 2), *alu, 0xC0 | ((r & 7) << 3)]
            }
            (Val::Local(r), [0x0F, 0xAF, 0xC1]) => vec![rex | (r >> 3), 0x0F, 0xAF, 0xC0 | (r & 7)],
            _ => return Ok(false),
        };
        self.drop_operand(right)?;
        self.pop_rax(kind)?;
        self.r(&code);
        if kind == Kind::Int {
            self.sext_eax();
        }
        self.push(kind);
        Ok(true)
    }

    /// Compare the top two operands.
    fn compare(&mut self, kind: Kind) -> Result<(), String> {
        let rex = if kind == Kind::Int { 0x40 } else { 0x48 };
        match self.lazy.last() {
            Some(&Val::Imm(v)) if i32::try_from(v).is_ok() => {
                self.drop_operand(kind)?;
                self.pop_rax(kind)?;
                self.r(&[rex, 0x3D]); // cmp rax, imm32
                                      // Cast: just checked.
                self.raw(&(v as i32).to_le_bytes());
            }
            Some(&Val::Local(r)) => {
                self.drop_operand(kind)?;
                self.pop_rax(kind)?;
                self.r(&[rex | ((r >> 3) << 2), 0x39, 0xC0 | ((r & 7) << 3)]); // cmp rax, reg
            }
            _ => {
                self.pop_rcx(kind)?;
                self.pop_rax(kind)?;
                self.r(&[rex, 0x39, 0xC8]); // cmp rax, rcx
            }
        }
        Ok(())
    }

    fn jcc_cold(&mut self, cc: u8, kind: ColdKind) {
        self.raw(&[0x0F, cc]);
        let pos = self.sink.position();
        self.raw(&[0; 4]);
        let at = self.point(0);
        self.cold.push(Cold { pos, kind, at });
    }

    /// `test reg, reg; jz` NPE with `message`. `reg` is a ModRM register number.
    fn null_check(&mut self, reg: u8, message: String) {
        let rex = 0x48 | ((reg >> 3) << 2) | (reg >> 3);
        let r = reg & 7;
        self.r(&[rex, 0x85, 0xC0 | (r << 3) | r]); // test reg, reg
        let msg = self.string(&message);
        self.jcc_cold(0x84, ColdKind::Npe(msg));
    }

    fn div(&mut self, kind: Kind, rem: bool) -> Result<(), String> {
        self.pop_rcx(kind)?;
        self.pop_rax(kind)?;
        let w: &[u8] = if kind == Kind::Long { &[0x48] } else { &[] };
        self.b(w);
        self.b(&[0x85, 0xC9]); // test ecx/rcx
        self.jcc_cold(0x84, ColdKind::DivZero);
        // x86 faults on MIN / -1; Java wraps (quotient MIN, remainder 0).
        self.b(w);
        self.b(&[0x83, 0xF9, 0xFF]); // cmp ecx/rcx, -1
        self.b(&[0x75, 0x00]); // jne general
        let jne = self.sink.position();
        if rem {
            self.b(&[0x31, 0xC0]); // xor eax, eax
        } else {
            self.b(w);
            self.b(&[0xF7, 0xD8]); // neg
        }
        self.b(&[0xEB, 0x00]); // jmp done
        let jmp = self.sink.position();
        self.short_to_here(jne);
        self.b(w);
        self.b(&[0x99]); // cdq / cqo
        self.b(w);
        self.b(&[0xF7, 0xF9]); // idiv ecx/rcx
        if rem {
            self.b(w);
            self.b(&[0x89, 0xD0]); // mov eax/rax, edx/rdx
        }
        self.short_to_here(jmp);
        if kind == Kind::Int {
            self.sext_eax();
        }
        self.push(kind);
        Ok(())
    }

    /// Take over the conditional branch that follows the current comparison:
    /// its condition (0 `eq`, 1 `ne`, 2 `lt`, 3 `ge`, 4 `gt`, 5 `le`) and
    /// target.
    fn fuse(&mut self, code: &[u8]) -> Result<Option<(usize, usize)>, String> {
        let Some(at) = self.next_if.take() else {
            return Ok(None);
        };
        let target = branch_target(at, i64::from(i16_at(code, at + 1)?))?;
        Ok(Some((usize::from(code[at] - 0x99), target)))
    }

    /// `fcmpl`..`dcmpg` and the branch on its result: the operands are in
    /// `rax` and `rcx`.
    fn fp_branch(&mut self, op: u8, cond: usize, target: usize) {
        let wide = op >= 0x97;
        if wide {
            self.r(&[0x66, 0x48, 0x0F, 0x6E, 0xC0]); // movq xmm0, rax
            self.r(&[0x66, 0x48, 0x0F, 0x6E, 0xC9]); // movq xmm1, rcx
        } else {
            self.r(&[0x66, 0x0F, 0x6E, 0xC0]); // movd xmm0, eax
            self.r(&[0x66, 0x0F, 0x6E, 0xC9]); // movd xmm1, ecx
        }
        self.settle_for(target);
        // NaN counts as less (`l` forms) or greater (`g` forms). Comparing
        // the other way round gives the ordered conditions of the latter.
        let swapped = (op == 0x96 || op == 0x98) && cond >= 2;
        if wide {
            self.raw(&[0x66]);
        }
        self.raw(&[0x0F, 0x2E, if swapped { 0xC8 } else { 0xC1 }]); // ucomis
        match cond {
            0 => {
                self.raw(&[0x7A, 0x00]); // jp over the branch
                let jp = self.sink.position();
                self.branch_to(Some(0x84), target);
                self.short_to_here(jp);
            }
            1 => {
                self.branch_to(Some(0x8A), target); // jp
                self.branch_to(Some(0x85), target);
            }
            _ if swapped => {
                self.branch_to(Some([0x87, 0x86, 0x82, 0x83][cond - 2]), target);
            }
            _ => self.branch_to(Some([0x82, 0x83, 0x87, 0x86][cond - 2]), target),
        }
    }

    /// `i2f`..`d2f`: conversions between numbers of kind `from` and `to`.
    fn fp_convert(&mut self, op: u8, from: Kind, to: Kind) -> Result<(), String> {
        self.pop_rax(from)?;
        match op {
            0x86 | 0x87 | 0x89 | 0x8A => {
                self.r(&[0x66, 0x0F, 0xEF, 0xC0]); // pxor xmm0, xmm0
                let sse = if to == Kind::Long { 0xF2 } else { 0xF3 };
                if from == Kind::Long {
                    self.r(&[sse, 0x48, 0x0F, 0x2A, 0xC0]); // cvtsi2s[sd] xmm0, rax
                } else {
                    self.r(&[sse, 0x0F, 0x2A, 0xC0]); // cvtsi2s[sd] xmm0, eax
                }
            }
            0x8D => {
                self.r(&[0x66, 0x0F, 0x6E, 0xC0]); // movd xmm0, eax
                self.r(&[0xF3, 0x0F, 0x5A, 0xC0]); // cvtss2sd xmm0, xmm0
            }
            0x90 => {
                self.r(&[0x66, 0x48, 0x0F, 0x6E, 0xC0]); // movq xmm0, rax
                self.r(&[0xF2, 0x0F, 0x5A, 0xC0]); // cvtsd2ss xmm0, xmm0
            }
            _ => return self.fp_to_int(op, from, to),
        }
        if to == Kind::Long {
            self.r(&[0x66, 0x48, 0x0F, 0x7E, 0xC0]); // movq rax, xmm0
        } else {
            self.r(&[0x66, 0x0F, 0x7E, 0xC0]); // movd eax, xmm0
            self.sext_eax();
        }
        self.push(to);
        Ok(())
    }

    /// `f2i`, `f2l`, `d2i`, `d2l` of `rax`: the processor's conversion, and
    /// the substrate's for what that cannot represent.
    fn fp_to_int(&mut self, op: u8, from: Kind, to: Kind) -> Result<(), String> {
        self.flush();
        let sse = if from == Kind::Long {
            self.raw(&[0x66, 0x48, 0x0F, 0x6E, 0xC0]); // movq xmm0, rax
            0xF2
        } else {
            self.raw(&[0x66, 0x0F, 0x6E, 0xC0]); // movd xmm0, eax
            0xF3
        };
        self.raw(&[sse, 0x48, 0x0F, 0x2C, 0xC8]); // cvtts[sd]2si rcx, xmm0
        if to == Kind::Int {
            self.raw(&[0x48, 0x63, 0xD1, 0x48, 0x39, 0xCA]); // movsxd rdx, ecx; cmp rdx, rcx
            self.raw(&[0x0F, 0x84]); // je done
        } else {
            self.raw(&[0x48, 0x89, 0xCA, 0x48, 0xF7, 0xDA]); // mov rdx, rcx; neg rdx
            self.raw(&[0x0F, 0x81]); // jno done: not the "cannot" value
        }
        let done = self.rel32_placeholder();
        self.raw(&[0x48, 0x89, 0xC6, 0xBF]); // mov rsi, rax; mov edi, op
        self.raw(&u32::from(op).to_le_bytes());
        self.call(RelocTarget::SubstrateSymbol(fp::CONVERT));
        self.raw(&[0x48, 0x89, 0xC1]); // mov rcx, rax
        self.here_to(done);
        self.raw(&[0x48, 0x89, 0xC8]); // mov rax, rcx
        self.push(to);
        Ok(())
    }

    /// Put the operands where the code at `target` expects them.
    fn settle_for(&mut self, target: usize) {
        if self.handlers.contains(&target) {
            self.flush();
        } else {
            self.settle();
        }
    }

    fn branch_to(&mut self, jcc: Option<u8>, target: usize) {
        self.settle_for(target);
        match jcc {
            Some(cc) => self.raw(&[0x0F, cc]),
            None => self.raw(&[0xE9]),
        }
        let pos = self.sink.position();
        self.raw(&[0; 4]);
        self.fixups.push((pos, target));
        let news = &self.news;
        self.target_news
            .entry(target)
            .and_modify(|t| t.retain(|l, c| news.get(l) == Some(c)))
            .or_insert_with(|| news.clone());
        let state = self
            .target_state
            .entry(target)
            .or_insert_with(|| self.stack.clone());
        self.unlike |= state.len() != self.stack.len();
    }

    fn call_raw(&mut self, target: RelocTarget) {
        self.b(&[0xE8]);
        self.rel(target);
    }

    /// Call `target` (arguments already in registers), keeping rsp
    /// 16-aligned at the call.
    fn call(&mut self, target: RelocTarget) {
        let odd = self.call_depth_odd();
        if odd {
            self.b(&[0x48, 0x83, 0xEC, 0x08]); // sub rsp, 8
        }
        self.call_raw(target);
        self.safepoint();
        if odd {
            self.b(&[0x48, 0x83, 0xC4, 0x08]); // add rsp, 8
        }
    }

    /// Whether rsp is 8 mod 16 here, so a call needs 8 bytes of padding.
    fn call_depth_odd(&self) -> bool {
        (self.stack.len() + self.pending) % 2 == 1
    }

    /// Move the arguments of a call off the operand stack: the first six
    /// into the SysV argument registers, the rest (the SysV way, so natives
    /// take them too) copied below, the seventh at `[rsp]` at the call.
    fn pop_args(&mut self, params: &[Kind]) -> Result<Vec<Prov>, String> {
        let n = params.len();
        if n > ARG_POP.len() {
            let mut provs = vec![Prov::None; n];
            for (i, &k) in params.iter().enumerate().rev() {
                let got = self.stack.pop().ok_or("operand stack underflow")?;
                provs[i] = self.prov.pop().unwrap_or(Prov::None);
                if got != k {
                    return Err(format!("operand kind {got:?}, expected {k:?}"));
                }
            }
            for (i, &r) in ARG_REG.iter().enumerate() {
                // mov reg, [rsp + d32]
                self.b(&[0x48 | ((r >> 3) << 2), 0x8B, 0x84 | ((r & 7) << 3), 0x24]);
                // Cast: a method has at most 255 argument slots.
                self.b(&(8 * (n - 1 - i) as i32).to_le_bytes());
            }
            let extra = n - ARG_REG.len();
            let pad = (self.stack.len() + n + extra) % 2;
            if pad == 1 {
                self.b(&[0x48, 0x83, 0xEC, 0x08]); // sub rsp, 8
            }
            for (pushed, j) in (ARG_REG.len()..n).rev().enumerate() {
                self.b(&[0xFF, 0xB4, 0x24]); // push qword [rsp + d32]
                                             // Cast: as above.
                self.b(&(8 * (n - 1 - j + pad + pushed) as i32).to_le_bytes());
            }
            self.pending = n + pad + extra;
            return Ok(provs);
        }
        let mut provs = vec![Prov::None; params.len()];
        for (i, &k) in params.iter().enumerate().rev() {
            provs[i] = self.pop(Some(k), ARG_POP[i])?.1;
        }
        Ok(provs)
    }

    fn method_id(&self, body: &Body) -> Result<MethodSymbolId, String> {
        self.world
            .id(body)
            .ok_or_else(|| format!("{body:?} is not in the closed world"))
    }

    /// `JVMS 5.5` initialization of `class` before a static access, unless the
    /// code running is already inside `class` or a subclass of it.
    fn ensure_init(&mut self, class: &str) -> Result<(), String> {
        if !self.world.needs_init(class) || self.known_init.contains(class) {
            return Ok(());
        }
        let is_interface = self.world.class(class).is_some_and(|c| c.is_interface());
        // Code inside a class (or a subclass) runs only once it is
        // initialized, unless static calls do not initialize it (JDK
        // classes: World::static_call_inits).
        if let Some(site) = &self.site {
            if !is_interface
                && self.world.static_call_inits(class)
                && self.world.is_subtype(&site.class.this_class, class)
            {
                return Ok(());
            }
        }
        let (id, _) = self
            .world
            .class_id(class)
            .ok_or("class needing init has no id")?;
        let init = self.method_id(&Body::ClassInit(class.to_string()))?;
        self.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + state]
        self.rel(RelocTarget::ClinitGuard(ClassId::new(id)));
        self.b(&[0x80, 0x38, 0x02, 0x74, 0x00]); // cmp byte [rax], 2; je skip
        let skip = self.sink.position();
        self.call(RelocTarget::JavaMethod(init));
        self.short_to_here(skip);
        self.known_init.insert(class.to_string());
        Ok(())
    }

    fn finish_call(&mut self, ret: Option<Kind>, prov: Prov) {
        if self.pending > 0 {
            self.b(&[0x48, 0x81, 0xC4]); // add rsp, imm32
                                         // Cast: a method has at most 255 argument slots.
            self.b(&(8 * self.pending as u32).to_le_bytes());
            self.pending = 0;
        }
        if let Some(k) = ret {
            self.push_with(k, prov);
        }
    }

    fn invoke_static(&mut self, owner: &str, name: &str, desc: &str) -> Result<(), String> {
        if (owner, name, desc) == classlib::LOOKUP {
            if let Some(site) = &self.site {
                // The caller's Class object, as HotSpot's caller-sensitive lookup.
                let class = site.class.this_class.to_string();
                let object = self
                    .world
                    .class_id(&class)
                    .and_then(|(id, _)| self.heap.class_object(id))
                    .ok_or_else(|| format!("{class} has no Class object"))?;
                self.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + Class object]
                self.rel(RelocTarget::ImageHeapObject(object));
                self.push(Kind::Ref);
                let (o, n, d) = classlib::CALLER_LOOKUP;
                return self.invoke_static(o, n, d);
            }
        }
        if (owner, name, desc) == classlib::STORE_CHECK {
            self.pop_args(&[Kind::Ref, Kind::Ref])?;
            self.call(RelocTarget::JavaMethod(self.method_id(&Body::StoreCheck)?));
            self.finish_call(Some(Kind::Int), Prov::None);
            return Ok(());
        }
        if (owner, name, desc) == classlib::REFLECT {
            self.pop_args(&[Kind::Int, Kind::Ref, Kind::Ref])?;
            self.call(RelocTarget::JavaMethod(self.method_id(&Body::Reflect)?));
            self.finish_call(Some(Kind::Ref), Prov::None);
            return Ok(());
        }
        if (owner, name, desc) == classlib::ENUM_VALUES {
            self.pop_args(&[Kind::Ref])?;
            self.call(RelocTarget::JavaMethod(self.method_id(&Body::EnumValues)?));
            self.finish_call(Some(Kind::Ref), Prov::None);
            return Ok(());
        }
        if matches!(owner, "java/lang/Math" | "java/lang/StrictMath") && name == "sqrt" {
            self.pop_rax(Kind::Long)?;
            self.r(&[0x66, 0x48, 0x0F, 0x6E, 0xC0]); // movq xmm0, rax
            self.r(&[0xF2, 0x0F, 0x51, 0xC0]); // sqrtsd xmm0, xmm0
            self.r(&[0x66, 0x48, 0x0F, 0x7E, 0xC0]); // movq rax, xmm0
            self.push(Kind::Long);
            return Ok(());
        }
        if let Some(id) = natives::native_id(owner, name, desc) {
            let (params, ret) = parse_descriptor(desc)?;
            self.pop_args(&params)?;
            self.call(RelocTarget::NativeBridge(NativeMethodId(id)));
            self.finish_call(ret, Prov::Return(method_text(owner, name, desc)));
            return Ok(());
        }
        let decl = self.world.resolve_static(owner, name, desc)?;
        if self.world.static_call_inits(&decl) {
            self.ensure_init(&decl)?;
        }
        let key = (decl, name.to_string(), desc.to_string());
        let (params, ret) = parse_descriptor(desc)?;
        let prov = Prov::Return(method_text(owner, name, desc));
        if self.inline(&key, &params, None, ret, &prov)? {
            return Ok(());
        }
        let id = self.method_id(&Body::Java(key))?;
        self.pop_args(&params)?;
        self.call(RelocTarget::JavaMethod(id));
        self.finish_call(ret, prov);
        Ok(())
    }

    /// The state to go back to when an instruction cannot be compiled.
    fn mark(&self) -> Mark {
        Mark {
            depth: self.outer.len(),
            code: self.sink.code.len(),
            relocs: self.sink.relocs.len(),
            safepoints: self.sink.safepoints.len(),
            cold: self.cold.len(),
            fixups: self.fixups.len(),
            stack: self.stack.clone(),
            prov: self.prov.clone(),
            lazy: self.lazy.clone(),
        }
    }

    fn reset(&mut self, m: Mark) {
        self.sink.code.truncate(m.code);
        self.jumps.split_off(&m.code);
        self.sink.relocs.truncate(m.relocs);
        self.sink.safepoints.truncate(m.safepoints);
        self.cold.truncate(m.cold);
        self.fixups.truncate(m.fixups);
        self.stack = m.stack;
        self.prov = m.prov;
        self.lazy = m.lazy;
        self.held = 0;
        self.known_init.clear();
    }

    /// Call exception factory `factory` with `text`.
    fn throw_gap(&mut self, factory: (&str, &str, &str), text: &str) -> Result<(), String> {
        let message = self.string(text);
        self.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + message]
        self.rel(RelocTarget::ImageHeapObject(message));
        self.push(Kind::Ref);
        let (o, n, d) = factory;
        self.invoke_static(o, n, d)?;
        self.b(&[0x0F, 0x0B]); // ud2: the factory always throws
        self.sink.gaps.push(text.to_string());
        Ok(())
    }

    /// The instruction at `bci` cannot be compiled for `reason`: throw when
    /// it is reached, and go on with the operand stack it would leave.
    fn gap(
        &mut self,
        class: &ClassFile,
        code: &[u8],
        bci: usize,
        reason: &str,
    ) -> Result<(), String> {
        let (pops, push, needs) = stack_effect(class, code, bci)?;
        let missing = needs.filter(|c| !c.starts_with('[') && self.world.class(c).is_none());
        match missing {
            Some(c) => self.throw_gap(classlib::MISSING_CLASS, &c)?,
            _ => self.throw_gap(classlib::UNSUPPORTED, reason)?,
        }
        for _ in 0..pops {
            self.pop(None, &[0x58])?;
        }
        if let Some(k) = push {
            self.push_imm(0, k);
        }
        Ok(())
    }

    /// Compile the call of `key` in place if its body is simple and small:
    /// the arguments, of kinds `params`, are on the operand stack. `null` is
    /// the message when the receiver is null.
    fn inline(
        &mut self,
        key: &MemberKey,
        params: &[Kind],
        null: Option<String>,
        ret: Option<Kind>,
        prov: &Prov,
    ) -> Result<bool, String> {
        let world = self.world;
        let Some(class) = world.class(&key.0) else {
            return Ok(false);
        };
        let class: &'a ClassFile = class;
        let Some(method) = class.find_method(&key.1, &key.2) else {
            return Ok(false);
        };
        let site = Site { class, method };
        let Some(code) = self.simple_body(site)? else {
            return Ok(false);
        };
        self.inlined_bytes += code.len();

        // Locals the method writes need slots of their own.
        let written = stores(code, 0)?;
        let mut returns = 0;
        let mut falls = false;
        let mut bci = 0;
        while bci < code.len() {
            falls = matches!(code[bci], 0xAC..=0xB1);
            returns += usize::from(falls);
            bci += insn_len(code, bci)?;
        }
        let mut scope = Scope {
            has_this: !method.is_static() && !written.contains(&0),
            ..Scope::default()
        };
        let first_slot = self.next_slot;
        let mut at = Vec::new();
        let mut index = 0;
        for &k in params {
            at.push(index);
            index += if k == Kind::Long { 2 } else { 1 };
        }
        let mut refs = Vec::new();
        let mut null = null;
        for (i, &k) in params.iter().enumerate().rev() {
            if let Some(Prov::New(class, _)) = self.prov.last() {
                scope.news.insert(at[i], class.clone());
            }
            let top = self.lazy.last().copied();
            let in_place = top.filter(|v| !matches!(v, Val::Reg(_)) && !written.contains(&at[i]));
            let check = if i == 0 { null.take() } else { None };
            if check.is_some() || in_place.is_none() {
                self.pop_rax(k)?;
                if let Some(message) = check {
                    self.null_check(0, message);
                }
            } else {
                self.drop_operand(k)?;
            }
            match in_place {
                Some(v) => {
                    scope.places.insert((at[i], k), v);
                }
                None => {
                    let d = self.take_slot(&mut scope, at[i], k);
                    self.save(d, 0);
                    refs.extend((k == Kind::Ref).then_some(d));
                }
            }
        }
        for (index, k) in local_uses(code)? {
            if scope.places.contains_key(&(index, k)) || scope.slots.contains_key(&(index, k)) {
                continue;
            }
            let d = self.take_slot(&mut scope, index, k);
            if k == Kind::Ref {
                self.raw(&[0x48, 0xC7, 0x85]); // mov qword [rbp + d32], 0
                self.raw(&d.to_le_bytes());
                self.raw(&[0; 4]);
                refs.push(d);
            }
        }
        let base = self.stack.len();
        let caller_prov = self.prov.clone();
        scope.inlined = Some(Inlined {
            result: Prov::None,
            base,
            falls: falls && returns == 1,
            ends: Vec::new(),
        });

        // Compile it in its own scope.
        let caller = self.site.ok_or("a thunk does not inline")?;
        let caller_bci = self.bci;
        let caller_branch = self.next_if.take();
        let active = self.inline_refs.len();
        self.outer.push((caller, caller_bci));
        self.inline_refs.extend(refs);
        self.site = Some(site);
        self.swap_scope(&mut scope);
        compile_code(self, class, code, ret)
            .map_err(|(at, r)| format!("{}.{} @{at}: {r}", key.0, key.1))?;
        self.resolve_branches()?;
        self.swap_scope(&mut scope);
        self.site = Some(caller);
        self.bci = caller_bci;
        self.next_if = caller_branch;
        self.outer.pop();
        self.inline_refs.truncate(active);
        self.next_slot = first_slot;

        let done = scope.inlined.take().ok_or("lost the inlined method")?;
        if !done.falls {
            self.lazy.clear();
            self.stack.truncate(base);
            self.prov.truncate(base);
            self.known_init.clear();
            for &pos in &done.ends {
                self.here_to(pos);
            }
            if let Some(k) = ret {
                self.push(k);
            }
        }
        // Branches in the method dropped what is known of the operands.
        self.prov = caller_prov;
        if ret.is_some() {
            self.prov.push(match done.result {
                Prov::New(class, _) if done.falls => Prov::New(class, None),
                _ => prov.clone(),
            });
        }
        Ok(true)
    }

    /// The code of `site` if it can be compiled in place here: short, with
    /// no loop, exception handler or monitor, and not a caller's own.
    fn simple_body(&self, site: Site<'a>) -> Result<Option<&'a [u8]>, String> {
        use cratonvm_reader::class_access_flags::MethodAccessFlags;
        let (Some(caller), Some(code)) = (self.site, site.method.code()) else {
            return Ok(None);
        };
        let same = |s: &Site<'_>| std::ptr::eq(s.method, site.method);
        // Throwables count the frames of their constructors (`gc::FRAME_*`).
        let throwable = |s: &Site<'_>| {
            self.world
                .is_subtype(&s.class.this_class, classlib::THROWABLE)
        };
        if code.code.len() > MAX_INLINE
            || self.inlined_bytes + code.code.len() > MAX_INLINED
            || self.outer.len() >= MAX_INLINE_DEPTH
            || !code.exception_table.is_empty()
            || site
                .method
                .access_flags
                .contains(MethodAccessFlags::SYNCHRONIZED)
            || &*site.method.name == "<clinit>"
            || &*caller.method.name == "<clinit>"
            || same(&caller)
            || self.outer.iter().any(|o| same(&o.0))
            || throwable(&site)
            || throwable(&caller)
            || !loop_headers(&code.code)?.is_empty()
        {
            return Ok(None);
        }
        Ok(Some(&code.code))
    }

    /// Exchange the per-method state with `scope`'s.
    fn swap_scope(&mut self, scope: &mut Scope) {
        std::mem::swap(&mut self.fixups, &mut scope.fixups);
        std::mem::swap(&mut self.offsets, &mut scope.offsets);
        std::mem::swap(&mut self.target_state, &mut scope.target_state);
        std::mem::swap(&mut self.slots, &mut scope.slots);
        std::mem::swap(&mut self.places, &mut scope.places);
        std::mem::swap(&mut self.handlers, &mut scope.handlers);
        std::mem::swap(&mut self.target_news, &mut scope.target_news);
        std::mem::swap(&mut self.news, &mut scope.news);
        std::mem::swap(&mut self.has_this, &mut scope.has_this);
        std::mem::swap(&mut self.inlined, &mut scope.inlined);
        std::mem::swap(&mut self.lock, &mut scope.lock);
    }

    /// A new frame slot for a local of a method compiled in place.
    fn take_slot(&mut self, scope: &mut Scope, index: usize, kind: Kind) -> i32 {
        let slot = self.next_slot;
        self.next_slot += 1;
        self.max_slot = self.max_slot.max(self.next_slot);
        scope.slots.insert((index, kind), slot);
        local_disp(slot)
    }

    /// Forget the top operand, which is not on the machine stack.
    fn drop_operand(&mut self, want: Kind) -> Result<(), String> {
        let k = self.stack.pop().ok_or("operand stack underflow")?;
        self.prov.pop();
        self.lazy.pop();
        if k == want {
            Ok(())
        } else {
            Err(format!("operand kind {k:?}, expected {want:?}"))
        }
    }

    /// Return `ret` from a method compiled in place: the result, if any,
    /// replaces everything the method left on the operand stack.
    fn inline_return(&mut self, ret: Option<Kind>) -> Result<(), String> {
        if let Some(k) = ret {
            let result = self.pop_rax(k)?;
            if let Some(i) = &mut self.inlined {
                i.result = result;
            }
        }
        let (base, falls) = self
            .inlined
            .as_ref()
            .map(|i| (i.base, i.falls))
            .ok_or("not inlined")?;
        while self.stack.len() > base {
            self.pop(None, &[0x59])?; // pop rcx
        }
        if falls {
            if let Some(k) = ret {
                self.push(k);
            }
            return Ok(());
        }
        self.flush();
        self.raw(&[0xE9]); // jmp end
        let pos = self.rel32_placeholder();
        if let Some(i) = &mut self.inlined {
            i.ends.push(pos);
        }
        Ok(())
    }

    /// Point the current method's branches at their targets.
    fn resolve_branches(&mut self) -> Result<(), String> {
        for (pos, target) in std::mem::take(&mut self.fixups) {
            let to = *self
                .offsets
                .get(&target)
                .ok_or("branch into the middle of an instruction")?;
            self.patch(pos, to);
        }
        Ok(())
    }

    fn receiver_prov(&self, params: usize) -> Prov {
        self.prov
            .get(self.prov.len().wrapping_sub(params + 1))
            .cloned()
            .unwrap_or(Prov::None)
    }

    fn invoke_special(&mut self, owner: &str, name: &str, desc: &str) -> Result<(), String> {
        let (params, ret) = parse_descriptor(desc)?;
        if name == "<init>" && classlib::cut_class(owner).is_some() {
            // `new` has thrown.
            for _ in 0..=params.len() {
                self.pop(None, &[0x58])?;
            }
            return Ok(());
        }
        match self.world.resolve_special(owner, name, desc)? {
            None => {
                self.pop(Some(Kind::Ref), &[0x58])?; // Object.<init>: nothing to run
            }
            Some(key) => {
                let recv = self.receiver_prov(params.len());
                let mut all = vec![Kind::Ref];
                all.extend(params);
                let null = (name != "<init>" && !recv.non_null()).then(|| {
                    format!(
                        "Cannot invoke \"{}\"{}",
                        method_text(owner, name, desc),
                        recv.because()
                    )
                });
                let prov = Prov::Return(method_text(owner, name, desc));
                if self.inline(&key, &all, null.clone(), ret, &prov)? {
                    return Ok(());
                }
                let id = self.method_id(&Body::Java(key))?;
                self.pop_args(&all)?;
                if let Some(message) = null {
                    self.null_check(7, message);
                }
                self.call(RelocTarget::JavaMethod(id));
                self.finish_call(ret, prov);
            }
        }
        Ok(())
    }

    fn shared_dispatch(&self, owner: &str, name: &str, desc: &str) -> Option<MethodSymbolId> {
        let key = (owner.to_string(), name.to_string(), desc.to_string());
        self.world.id(&Body::Dispatch(key))
    }

    fn invoke_virtual(&mut self, owner: &str, name: &str, desc: &str) -> Result<(), String> {
        if owner.starts_with('[') && name == "clone" && desc == "()Ljava/lang/Object;" {
            return self.clone_array();
        }
        if let Some(kind) = classlib::polymorphic(owner, name) {
            return self.polymorphic(kind, desc);
        }
        let owner = &virtual_owner(owner, name);
        let (params, ret) = parse_descriptor(desc)?;
        if let Some(id) = natives::native_id(owner, name, desc) {
            let mut all = vec![Kind::Ref];
            all.extend(params);
            self.pop_args(&all)?;
            self.call(RelocTarget::NativeBridge(NativeMethodId(id)));
            self.finish_call(ret, Prov::Return(method_text(owner, name, desc)));
            return Ok(());
        }
        let exact = match self.receiver_prov(params.len()) {
            Prov::New(class, _) => Some(self.world.dispatch_exact(&class, owner, name, desc)?),
            _ => None,
        };
        let (targets, only, ranges) = match exact {
            Some(body) => (vec![self.method_id(&body)?], Some(body), Vec::new()),
            None => {
                let d = self.world.dispatch(owner, name, desc)?;
                (d.targets.clone(), d.only.clone(), d.ranges.clone())
            }
        };
        let recv = self.receiver_prov(params.len());
        let mut all = vec![Kind::Ref];
        all.extend(params);
        let null = (!recv.non_null()).then(|| {
            format!(
                "Cannot invoke \"{}\"{}",
                method_text(owner, name, desc),
                recv.because()
            )
        });
        if let Some(Body::Java(key)) = &only {
            let prov = Prov::Return(method_text(owner, name, desc));
            if self.inline(key, &all, null.clone(), ret, &prov)? {
                return Ok(());
            }
        }
        self.pop_args(&all)?;
        if let Some(message) = null {
            self.null_check(7, message);
        }
        let odd = self.call_depth_odd();
        if odd {
            self.b(&[0x48, 0x83, 0xEC, 0x08]);
        }
        match targets.len() {
            0 => self.b(&[0x0F, 0x0B]), // ud2: no instance can reach here non-null
            1 => {
                self.call_raw(RelocTarget::JavaMethod(targets[0]));
                self.safepoint();
            }
            n if n > INLINE_TARGETS && self.shared_dispatch(owner, name, desc).is_some() => {
                let id = self
                    .shared_dispatch(owner, name, desc)
                    .ok_or("dispatch vanished")?;
                self.call_raw(RelocTarget::JavaMethod(id));
                self.safepoint();
            }
            _ => {
                self.b(&[0x8B, 0x07]); // mov eax, [rdi]  (class id)
                let mut arms = vec![Vec::new(); targets.len()];
                self.decide(&ranges, &mut arms);
                let mut done = Vec::new();
                for (jumps, id) in arms.into_iter().zip(&targets) {
                    for j in jumps {
                        self.here_to(j);
                    }
                    self.call_raw(RelocTarget::JavaMethod(*id));
                    self.safepoint();
                    self.b(&[0xE9]);
                    done.push(self.rel32_placeholder());
                }
                for d in done {
                    self.here_to(d);
                }
            }
        }
        if odd {
            self.b(&[0x48, 0x83, 0xC4, 0x08]);
        }
        self.finish_call(ret, Prov::Return(method_text(owner, name, desc)));
        Ok(())
    }

    /// Jump to the arm of the class id in `eax`: `runs` are the first ids of
    /// ranges and their arms. The jumps to patch go to `arms`.
    fn decide(&mut self, runs: &[(u32, usize)], arms: &mut [Vec<usize>]) {
        if let [(_, arm)] = runs {
            self.b(&[0xE9]);
            let jump = self.rel32_placeholder();
            arms[*arm].push(jump);
            return;
        }
        let (low, high) = runs.split_at(runs.len() / 2);
        self.b(&[0x3D]); // cmp eax, imm32
        self.b(&high[0].0.to_le_bytes());
        self.b(&[0x0F, 0x83]); // jae
        let above = self.rel32_placeholder();
        self.decide(low, arms);
        self.here_to(above);
        self.decide(high, arms);
    }

    /// `MethodHandle.invokeExact` or `invoke` with call-site descriptor
    /// `desc`: box the arguments into an `Object[]`, call
    /// `MethodHandle.cvmInvoke(args, desc, exact)`, which checks or adapts
    /// the type, and unbox its result to the call site's return type.
    fn polymorphic(&mut self, kind: classlib::Polymorphic, desc: &str) -> Result<(), String> {
        let (params, ret) = descriptor_types(desc)?;
        // Cast: a method has at most 255 parameters.
        self.push_imm(params.len() as i64, Kind::Int);
        let objects = self
            .world
            .array_id("[Ljava/lang/Object;")
            .ok_or("no Object[] class")?;
        self.new_array(objects)?;
        for (i, p) in params.iter().enumerate().rev() {
            // [.., arg, array] -> [.., array, array, boxed arg, i] -> store.
            self.shuffle(2, &[0, 0, 1])?;
            if let Some((wrapper, _)) = boxing(p) {
                self.invoke_static(wrapper, "valueOf", &format!("({p})L{wrapper};"))?;
            }
            // Cast: as above.
            self.push_imm(i as i64, Kind::Int);
            self.shuffle(2, &[0, 1])?;
            self.array_store(Elem::Ref)?;
        }
        let (o, n, d) = match kind {
            classlib::Polymorphic::Invoke { exact } => {
                let site = self.string(desc);
                self.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + descriptor]
                self.rel(RelocTarget::ImageHeapObject(site));
                self.push(Kind::Ref);
                self.push_imm(i64::from(exact), Kind::Int);
                classlib::POLYMORPHIC_INVOKE
            }
            classlib::Polymorphic::Access(op) => {
                self.push_imm(i64::from(op), Kind::Int);
                classlib::POLYMORPHIC_ACCESS
            }
        };
        self.invoke_virtual(o, n, d)?;
        match ret.as_deref() {
            None => {
                self.pop(Some(Kind::Ref), &[0x58])?;
            }
            Some(r) => {
                if let Some((wrapper, value)) = boxing(r) {
                    self.invoke_virtual(wrapper, value, &format!("(){r}"))?;
                }
            }
        }
        Ok(())
    }

    fn alloc_object(&mut self, class: &str) -> Result<(), String> {
        let (id, _) = self
            .world
            .class_id(class)
            .ok_or_else(|| format!("new {class}: not in the image"))?;
        let size = self.world.instance_size(class);
        if self.world.is_subtype(class, classlib::THROWABLE) {
            return self.alloc_call(size, id);
        }
        // Inline bump allocation; the helper (which may collect) runs only
        // when the thread's buffer is used up. Sizes are 8-multiples.
        self.b(&[0x49, 0x8B, 0x47, threads::CONTEXT_TOP]); // mov rax, [r15 + top]
        self.b(&[0x48, 0x8D]); // lea rcx, [rax + size]
        self.off_rax(1, size);
        self.b(&[0x49, 0x3B, 0x4F, threads::CONTEXT_END]); // cmp rcx, [r15 + end]
        self.b(&[0x77, 0x00]); // ja slow
        let ja = self.sink.position();
        self.b(&[0x49, 0x89, 0x4F, threads::CONTEXT_TOP]); // mov [r15 + top], rcx
        self.b(&[0xC7, 0x00]); // mov dword [rax], id
        self.b(&id.to_le_bytes());
        self.b(&[0xEB, 0x00]); // jmp done
        let jmp = self.sink.position();
        self.short_to_here(ja);
        self.alloc_call(size, id)?;
        self.short_to_here(jmp);
        Ok(())
    }

    fn alloc_call(&mut self, size: u32, id: u32) -> Result<(), String> {
        self.b(&[0xBF]); // mov edi, size
        self.b(&size.to_le_bytes());
        self.b(&[0xBE]); // mov esi, id
        self.b(&id.to_le_bytes());
        self.call(RelocTarget::SubstrateSymbol(runtime::ALLOC_OBJECT));
        Ok(())
    }

    fn new_object(&mut self, class: &str) -> Result<(), String> {
        if let Some(reason) = classlib::cut_class(class) {
            let text = self.string(reason);
            self.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + reason]
            self.rel(RelocTarget::ImageHeapObject(text));
            self.push(Kind::Ref);
            let (o, n, d) = classlib::UNSUPPORTED;
            self.invoke_static(o, n, d)?;
            self.push_imm(0, Kind::Ref);
            return Ok(());
        }
        if self.world.class(class).is_none_or(|c| c.is_interface()) {
            return Err(format!("new {class} needs java.base (JDK class)"));
        }
        self.ensure_init(class)?;
        self.alloc_object(class)?;
        self.push_with(Kind::Ref, Prov::New(class.to_string(), None));
        Ok(())
    }

    fn new_array(&mut self, class_id: u32) -> Result<(), String> {
        self.pop(Some(Kind::Int), ARG_POP[0])?; // count -> rdi
        self.b(&[0x85, 0xFF]); // test edi, edi
        self.jcc_cold(0x88, ColdKind::NegSize); // js
        self.b(&[0xBE]); // mov esi, class id
        self.b(&class_id.to_le_bytes());
        self.call(RelocTarget::SubstrateSymbol(runtime::ALLOC_ARRAY));
        self.push(Kind::Ref);
        Ok(())
    }

    /// `multianewarray` of `desc` with `dims` counts on the stack.
    fn new_multi_array(&mut self, desc: &str, dims: usize) -> Result<(), String> {
        if dims == 0 || self.top_kinds(dims) != vec![Kind::Int; dims] {
            return Err("multianewarray counts are not ints".into());
        }
        for i in 0..dims {
            self.b(&[0x48, 0x8B, 0xBC, 0x24]); // mov rdi, [rsp + d32]
                                               // Cast: at most 255 dimensions.
            self.b(&(8 * i as i32).to_le_bytes());
            self.b(&[0x85, 0xFF]); // test edi, edi
            self.jcc_cold(0x88, ColdKind::NegSize); // js
        }
        // Each level's array class, outermost first.
        let ids = (0..dims)
            .map(|k| {
                desc.get(k..)
                    .and_then(|d| self.world.array_id(d))
                    .ok_or_else(|| format!("array class {} is not in the image", &desc[k..]))
            })
            .collect::<Result<Vec<u32>, String>>()?;
        let table = self.heap.u32_table(&ids);
        self.b(&[0x48, 0x8D, 0x3C, 0x24]); // lea rdi, [rsp]
        self.b(&[0xBE]); // mov esi, dims
                         // Cast: at most 255 dimensions.
        self.b(&(dims as u32).to_le_bytes());
        self.b(&[0x48, 0x8D, 0x15]); // lea rdx, [rip + level ids]
        self.rel(RelocTarget::ImageHeapObject(table));
        self.call(RelocTarget::SubstrateSymbol(runtime::MULTI_ARRAY));
        self.b(&[0x48, 0x81, 0xC4]); // add rsp, 8 * dims
                                     // Cast: as above.
        self.b(&(8 * dims as u32).to_le_bytes());
        self.stack.truncate(self.stack.len() - dims);
        self.prov.truncate(self.prov.len() - dims);
        self.push(Kind::Ref);
        Ok(())
    }

    /// Bounds-checked element address setup: array in rax, index in rcx.
    fn array_check(&mut self, array: &Prov, what: String) {
        self.null_check(0, format!("{what}{}", array.because()));
        self.r(&[0x8B, 0x50, ARRAY_LEN_OFFSET as u8]); // mov edx, [rax + len]
        self.r(&[0x39, 0xD1]); // cmp ecx, edx
        self.jcc_cold(0x83, ColdKind::Aioobe); // jae
    }

    fn array_load(&mut self, elem: Elem) -> Result<(), String> {
        let index = self.pop_rcx(Kind::Int)?;
        let array = self.pop_rax(Kind::Ref)?;
        self.array_check(&array, format!("Cannot load from {} array", elem.noun()));
        let d = ARRAY_DATA_OFFSET as u8;
        match elem {
            Elem::Int => self.r(&[0x48, 0x63, 0x44, 0x88, d]), // movsxd rax, [rax+rcx*4+d]
            Elem::Long | Elem::Ref => self.r(&[0x48, 0x8B, 0x44, 0xC8, d]), // mov rax, [rax+rcx*8+d]
            Elem::Byte => self.r(&[0x48, 0x0F, 0xBE, 0x44, 0x08, d]),       // movsx rax, byte
            Elem::Char => self.r(&[0x0F, 0xB7, 0x44, 0x48, d]),             // movzx eax, word
            Elem::Short => self.r(&[0x48, 0x0F, 0xBF, 0x44, 0x48, d]),      // movsx rax, word
        }
        let prov = array.element(&index);
        self.push_with(elem.kind(), prov);
        Ok(())
    }

    /// `aastore`'s element check, before the store pops anything (stack:
    /// array, index, value): a non-null value going into a valid slot of an
    /// array other than `Object[]` must pass the store check. A null array
    /// or a bad index is left to the store's own checks, so the JVM's order
    /// of exceptions holds.
    fn store_check(&mut self) -> Result<(), String> {
        let mut ok = Vec::new();
        let mut skip_if = |e: &mut Self, cc: u8| {
            e.b(&[0x0F, cc]);
            ok.push(e.rel32_placeholder());
        };
        self.b(&[0x48, 0x8B, 0x34, 0x24]); // mov rsi, [rsp] (value)
        self.b(&[0x48, 0x85, 0xF6]); // test rsi, rsi
        skip_if(self, 0x84); // jz
        self.b(&[0x48, 0x8B, 0x7C, 0x24, 0x10]); // mov rdi, [rsp + 16] (array)
        self.b(&[0x48, 0x85, 0xFF]); // test rdi, rdi
        skip_if(self, 0x84); // jz
        self.b(&[0x8B, 0x4C, 0x24, 0x08]); // mov ecx, [rsp + 8] (index)
        self.b(&[0x3B, 0x4F, ARRAY_LEN_OFFSET as u8]); // cmp ecx, [rdi + len]
        skip_if(self, 0x83); // jae
        self.b(&[0x81, 0x3F]); // cmp dword [rdi], Object[]
        self.b(&REF_ARRAY_ID.to_le_bytes());
        skip_if(self, 0x84); // je
        self.call(RelocTarget::JavaMethod(self.method_id(&Body::StoreCheck)?));
        self.b(&[0x48, 0x8B, 0x34, 0x24]); // mov rsi, [rsp] (value, for the throw)
        self.b(&[0x85, 0xC0]); // test eax, eax
        self.jcc_cold(0x84, ColdKind::ArrayStore); // jz
        for j in ok {
            self.here_to(j);
        }
        Ok(())
    }

    fn array_store(&mut self, elem: Elem) -> Result<(), String> {
        if matches!(elem, Elem::Ref) {
            self.store_check()?;
        }
        self.pop(Some(elem.kind()), &[0x5E])?; // value -> rsi
        self.pop_rcx(Kind::Int)?;
        let array = self.pop_rax(Kind::Ref)?;
        self.array_check(&array, format!("Cannot store to {} array", elem.noun()));
        let d = ARRAY_DATA_OFFSET as u8;
        match elem {
            Elem::Int => self.r(&[0x89, 0x74, 0x88, d]),
            Elem::Long | Elem::Ref => self.r(&[0x48, 0x89, 0x74, 0xC8, d]),
            Elem::Byte => self.r(&[0x40, 0x88, 0x74, 0x08, d]),
            Elem::Char | Elem::Short => self.r(&[0x66, 0x89, 0x74, 0x48, d]),
        }
        Ok(())
    }

    /// Jumps (to patch) taken when the non-null object in rax is a `target`;
    /// falls through otherwise. Clobbers ecx.
    fn type_test(&mut self, target: &str) -> Result<Option<Vec<usize>>, String> {
        if target == "java/lang/Object" {
            return Ok(None); // always
        }
        self.b(&[0x8B, 0x08]); // mov ecx, [rax]
        let ids = if target == "java/lang/String" {
            vec![STRING_ID]
        } else if target.starts_with('[') {
            self.world.array_ids_assignable_to(target)
        } else {
            match (self.world.class(target), self.world.class_id(target)) {
                (Some(cf), Some((lo, span))) if !cf.is_interface() => {
                    self.b(&[0x81, 0xE9]); // sub ecx, lo
                    self.b(&lo.to_le_bytes());
                    self.b(&[0x81, 0xF9]); // cmp ecx, span
                    self.b(&span.to_le_bytes());
                    self.b(&[0x0F, 0x82]); // jb yes
                    return Ok(Some(vec![self.rel32_placeholder()]));
                }
                (Some(_), _) => self.world.instantiated_ids(target),
                (None, _) if self.world.lambdas.iter().any(|l| l.interface == target) => {
                    self.world.instantiated_ids(target)
                }
                _ => {
                    return Err(format!(
                        "type test against JDK type {target} needs java.base"
                    ))
                }
            }
        };
        let mut yes = Vec::new();
        const COMPARES: usize = 4;
        if ids.len() > COMPARES {
            let bits = self.heap.type_bits(target, &ids);
            // The bits follow the array's header.
            self.b(&[0x81, 0xC1]); // add ecx, 8 * ARRAY_DATA_OFFSET
            self.b(&(8 * ARRAY_DATA_OFFSET as u32).to_le_bytes());
            self.b(&[0x0F, 0xA3, 0x0D]); // bt [rip + bits], ecx
            self.rel(RelocTarget::ImageHeapObject(bits));
            self.b(&[0x0F, 0x82]); // jc yes
            return Ok(Some(vec![self.rel32_placeholder()]));
        }
        for id in ids {
            self.b(&[0x81, 0xF9]); // cmp ecx, id
            self.b(&id.to_le_bytes());
            self.b(&[0x0F, 0x84]);
            yes.push(self.rel32_placeholder());
        }
        Ok(Some(yes))
    }

    fn instance_of(&mut self, target: &str) -> Result<(), String> {
        self.pop_rax(Kind::Ref)?;
        self.b(&[0x31, 0xD2, 0x48, 0x85, 0xC0, 0x0F, 0x84]); // xor edx, edx; test rax, rax; jz done
        let jz = self.rel32_placeholder();
        let mut ends = Vec::new();
        match self.type_test(target)? {
            None => self.b(&[0xBA, 1, 0, 0, 0]), // mov edx, 1
            Some(yes) => {
                self.b(&[0xE9]);
                ends.push(self.rel32_placeholder());
                for y in yes {
                    self.here_to(y);
                }
                self.b(&[0xBA, 1, 0, 0, 0]);
            }
        }
        for e in ends {
            self.here_to(e);
        }
        self.here_to(jz);
        self.b(&[0x48, 0x89, 0xD0]); // mov rax, rdx
        self.push(Kind::Int);
        Ok(())
    }

    fn check_cast(&mut self, target: &str) -> Result<(), String> {
        let prov = self.pop_rax(Kind::Ref)?;
        self.b(&[0x48, 0x85, 0xC0]); // test rax, rax
        self.b(&[0x0F, 0x84]); // jz ok
        let null_ok = self.rel32_placeholder();
        if let Some(yes) = self.type_test(target)? {
            let name = self.string(&target.replace('/', "."));
            self.b(&[0xE9]);
            let pos = self.rel32_placeholder();
            let at = self.point(0);
            self.cold.push(Cold {
                pos,
                kind: ColdKind::Cce(name),
                at,
            });
            for y in yes {
                self.here_to(y);
            }
        }
        self.here_to(null_ok);
        self.push_with(Kind::Ref, prov);
        Ok(())
    }

    /// The operand `[rax + off]` with register `reg`.
    fn off_rax(&mut self, reg: u8, off: u32) {
        match i8::try_from(off) {
            Ok(off) => self.raw(&[0x40 | reg << 3, off as u8]),
            Err(_) => {
                self.raw(&[0x80 | reg << 3]);
                self.raw(&off.to_le_bytes());
            }
        }
    }

    fn get_field(&mut self, owner: &str, name: &str) -> Result<(), String> {
        let (off, kind) = self.world.field(owner, name)?;
        let base = self.pop_rax(Kind::Ref)?;
        if !base.non_null() {
            self.null_check(0, format!("Cannot read field \"{name}\"{}", base.because()));
        }
        self.r(&[0x48, 0x8B]); // mov rax, [rax + off]
        self.off_rax(0, off);
        self.push_with(kind, base.field(name));
        Ok(())
    }

    fn put_field(&mut self, owner: &str, name: &str) -> Result<(), String> {
        let (off, kind) = self.world.field(owner, name)?;
        self.pop_rcx(kind)?;
        let base = self.pop_rax(Kind::Ref)?;
        if !base.non_null() {
            self.null_check(
                0,
                format!("Cannot assign field \"{name}\"{}", base.because()),
            );
        }
        // A volatile store is an exchange, which later loads cannot pass.
        let op = if self.world.is_volatile(owner, name, false) {
            0x87
        } else {
            0x89
        };
        self.r(&[0x48, op]); // mov (xchg) [rax + off], rcx
        self.off_rax(1, off);
        Ok(())
    }

    fn static_access(&mut self, owner: &str, name: &str, put: bool) -> Result<(), String> {
        let (off, kind, decl) = self.world.static_field(owner, name)?;
        self.ensure_init(&decl)?;
        if put {
            self.pop_rax(kind)?;
            let op = if self.world.is_volatile(owner, name, true) {
                0x87
            } else {
                0x89
            };
            self.r(&[0x48, op, 0x05]); // mov (xchg) [rip + static], rax
            self.rel(RelocTarget::StaticField(off));
        } else {
            self.r(&[0x48, 0x8B, 0x05]); // mov rax, [rip + static]
            self.rel(RelocTarget::StaticField(off));
            self.push_with(
                kind,
                Prov::Quoted(format!("{}.{name}", owner.replace('/', "."))),
            );
        }
        Ok(())
    }

    /// Reorder the top `n` slots: pop them (top first) into rax, rcx, rdx,
    /// rsi, then push `order` (indices into that popped list).
    fn shuffle(&mut self, n: usize, order: &[usize]) -> Result<(), String> {
        if self.lazy.len() >= n {
            let mut taken = Vec::new();
            for _ in 0..n {
                let k = self.stack.pop().ok_or("operand stack underflow")?;
                let p = self.prov.pop().unwrap_or(Prov::None);
                taken.extend(self.lazy.pop().map(|v| (k, p, v)));
            }
            for &i in order {
                let (k, p, v) = taken[i].clone();
                self.push_lazy(k, p, v);
            }
            return Ok(());
        }
        self.flush();
        const POPS: [u8; 4] = [0x58, 0x59, 0x5A, 0x5E];
        const PUSHES: [u8; 4] = [0x50, 0x51, 0x52, 0x56];
        let mut taken = Vec::new();
        for pop in POPS.iter().take(n) {
            taken.push(self.pop(None, &[*pop])?);
        }
        for &i in order {
            self.b(&[PUSHES[i]]);
            self.stack.push(taken[i].0);
            self.prov.push(taken[i].1.clone());
        }
        Ok(())
    }

    fn top_kinds(&self, n: usize) -> Vec<Kind> {
        self.stack.iter().rev().take(n).copied().collect()
    }

    /// `array.clone()`: the array stays on the operand stack (a root) and
    /// the helper gets its slot, so a collection during the copy's
    /// allocation is safe.
    fn clone_array(&mut self) -> Result<(), String> {
        let recv = self.receiver_prov(0);
        self.b(&[0x48, 0x8B, 0x04, 0x24]); // mov rax, [rsp]
        self.null_check(
            0,
            format!("Cannot invoke \"Object.clone()\"{}", recv.because()),
        );
        self.b(&[0x48, 0x8D, 0x3C, 0x24]); // lea rdi, [rsp]
        self.call(RelocTarget::SubstrateSymbol(runtime::CLONE_ARRAY));
        self.pop(Some(Kind::Ref), &[0x59])?; // pop rcx (the original)
        self.push(Kind::Ref);
        Ok(())
    }

    /// `fadd`..`ddiv`: SSE scalar arithmetic on the slots' bits.
    fn fp_arith(&mut self, op: u8) -> Result<(), String> {
        let k = fp_kind(op);
        self.pop_rcx(k)?;
        self.pop_rax(k)?;
        let sse = match op {
            0x62 | 0x63 => 0x58, // add
            0x66 | 0x67 => 0x5C, // sub
            0x6A | 0x6B => 0x59, // mul
            _ => 0x5E,           // div
        };
        if k == Kind::Long {
            self.r(&[0x66, 0x48, 0x0F, 0x6E, 0xC0]); // movq xmm0, rax
            self.r(&[0x66, 0x48, 0x0F, 0x6E, 0xC9]); // movq xmm1, rcx
            self.r(&[0xF2, 0x0F, sse, 0xC1]); // <op>sd xmm0, xmm1
            self.r(&[0x66, 0x48, 0x0F, 0x7E, 0xC0]); // movq rax, xmm0
        } else {
            self.r(&[0x66, 0x0F, 0x6E, 0xC0]); // movd xmm0, eax
            self.r(&[0x66, 0x0F, 0x6E, 0xC9]); // movd xmm1, ecx
            self.r(&[0xF3, 0x0F, sse, 0xC1]); // <op>ss xmm0, xmm1
            self.r(&[0x66, 0x0F, 0x7E, 0xC0]); // movd eax, xmm0
            self.sext_eax();
        }
        self.push(k);
        Ok(())
    }

    /// Call substrate helper `symbol(op, args...)` ([`fp`]) and push its
    /// `ret`-kind result.
    fn fp_helper(
        &mut self,
        symbol: &'static str,
        op: u8,
        args: &[Kind],
        ret: Kind,
    ) -> Result<(), String> {
        for (i, &k) in args.iter().enumerate().rev() {
            self.pop(Some(k), ARG_POP[i + 1])?;
        }
        self.b(&[0xBF]); // mov edi, imm32
        self.b(&u32::from(op).to_le_bytes());
        self.call(RelocTarget::SubstrateSymbol(symbol));
        self.push(ret);
        Ok(())
    }

    /// Push a copy of the reference `depth` slots below the top.
    fn load_from_depth(&mut self, depth: usize) -> Result<(), String> {
        let at = self
            .stack
            .len()
            .checked_sub(depth + 1)
            .ok_or("operand stack underflow")?;
        if self.stack[at] != Kind::Ref {
            return Err("expected a reference".into());
        }
        self.b(&[0x48, 0x8B, 0x84, 0x24]); // mov rax, [rsp + d32]
                                           // Cast: operand stacks are far below 2^28 slots.
        self.b(&(8 * depth as i32).to_le_bytes());
        self.push(Kind::Ref);
        Ok(())
    }

    /// A record's `toString`, `hashCode` or `equals`, as
    /// `java.lang.runtime.ObjectMethods` defines them over its components.
    fn record_method(
        &mut self,
        method: &str,
        class: &str,
        fields: &[(String, String)],
    ) -> Result<(), String> {
        match method {
            "toString" => {
                // `Name[a=1, b=x]`, the simple name of the record class.
                // shortcut: the simple name is the binary name after its
                // last `/` and `$`.
                let simple = class.rsplit(['/', '$']).next().unwrap_or(class);
                let mut recipe = format!("{simple}[").into_bytes();
                let mut kinds = Vec::new();
                for (i, (name, t)) in fields.iter().enumerate() {
                    self.load_from_depth(i)?;
                    self.get_field(class, name)?;
                    kinds.push(concat_kind(t));
                    if i > 0 {
                        recipe.extend_from_slice(b", ");
                    }
                    recipe.extend_from_slice(name.as_bytes());
                    recipe.extend_from_slice(b"=\x01");
                }
                recipe.push(b']');
                self.concat(&kinds, &recipe)?;
                self.shuffle(2, &[0]) // drop the record below the result
            }
            "hashCode" => {
                // 31 * h + hash(component), from 0.
                self.push_imm(0, Kind::Int);
                for (name, t) in fields {
                    self.push_imm(31, Kind::Int);
                    self.binop(Kind::Int, Kind::Int, &[0x0F, 0xAF, 0xC1])?; // imul
                    self.load_from_depth(1)?;
                    self.get_field(class, name)?;
                    if let Some((c, n, d)) = record_component_call(method, t) {
                        self.invoke_static(c, n, d)?;
                    }
                    self.binop(Kind::Int, Kind::Int, &[0x01, 0xC8])?; // add
                }
                self.shuffle(2, &[0])
            }
            _ => self.record_equals(class, fields),
        }
    }

    /// `equals`: the other object is a `class` and every component is equal
    /// (`==` for integral values, `compare == 0` for floating point,
    /// `Objects.equals` for references).
    fn record_equals(&mut self, class: &str, fields: &[(String, String)]) -> Result<(), String> {
        let base = self
            .stack
            .len()
            .checked_sub(2)
            .ok_or("operand stack underflow")?;
        let mut unequal = Vec::new();
        let mut jump_if = |e: &mut Self, cc: u8| {
            e.b(&[0x0F, cc]);
            unequal.push(e.rel32_placeholder());
        };
        self.load_from_depth(0)?;
        self.instance_of(class)?;
        self.pop_rax(Kind::Int)?;
        self.b(&[0x85, 0xC0]); // test eax, eax
        jump_if(self, 0x84); // jz
        for (name, t) in fields {
            self.load_from_depth(1)?;
            self.get_field(class, name)?;
            self.load_from_depth(1)?;
            self.get_field(class, name)?;
            match record_component_call("equals", t) {
                Some((c, n, d)) => {
                    self.invoke_static(c, n, d)?;
                    self.pop_rax(Kind::Int)?;
                    self.b(&[0x85, 0xC0]); // test eax, eax
                                           // compare(...) != 0, or equals(...) == false.
                    jump_if(self, if n == "compare" { 0x85 } else { 0x84 });
                }
                None => {
                    let k = *self.stack.last().ok_or("operand stack underflow")?;
                    self.pop_rcx(k)?;
                    self.pop_rax(k)?;
                    self.b(if k == Kind::Long {
                        &[0x48, 0x39, 0xC8]
                    } else {
                        &[0x39, 0xC8]
                    }); // cmp
                    jump_if(self, 0x85); // jne
                }
            }
        }
        // Equal: drop both, push true; unequal: drop both, push false.
        self.b(&[0x48, 0x83, 0xC4, 0x10, 0x6A, 0x01, 0xE9]); // add rsp, 16; push 1; jmp
        let done = self.rel32_placeholder();
        for j in unequal {
            self.here_to(j);
        }
        self.b(&[0x48, 0x83, 0xC4, 0x10, 0x6A, 0x00]); // add rsp, 16; push 0
        self.here_to(done);
        self.stack.truncate(base);
        self.prov.truncate(base);
        self.stack.push(Kind::Int);
        self.prov.push(Prov::None);
        Ok(())
    }

    /// The safepoint poll: stand still when a collection asks to
    /// (`threads::STOP_FLAG`).
    fn poll(&mut self) {
        self.b(&[0x8A, 0x05]); // mov al, [rip + flag]
        self.rel(RelocTarget::SubstrateSymbol(threads::STOP_FLAG));
        self.b(&[0x84, 0xC0, 0x0F, 0x84]); // test al, al; jz skip
        let skip = self.rel32_placeholder();
        self.call(RelocTarget::SubstrateSymbol(threads::POLL));
        self.here_to(skip);
    }

    /// Push the synchronized method's monitor object.
    fn push_lock(&mut self, lock: Lock) -> Result<(), String> {
        match lock {
            Lock::This => self.load_local(0, Kind::Ref),
            Lock::Class(object) => {
                self.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + Class object]
                self.rel(RelocTarget::ImageHeapObject(object));
                self.push(Kind::Ref);
                Ok(())
            }
        }
    }

    /// Release the synchronized method's monitor (before a return or a
    /// rethrow).
    fn exit_lock(&mut self) -> Result<(), String> {
        if let Some(lock) = self.lock {
            self.push_lock(lock)?;
            let (o, n, d) = classlib::MONITOR_EXIT;
            self.invoke_static(o, n, d)?;
        }
        Ok(())
    }

    /// A lambda's boxing or unboxing of the value on top of the stack.
    fn adapt(&mut self, a: &Adapt) -> Result<(), String> {
        match a {
            Adapt::Box((c, n, d)) => self.invoke_static(c, n, d),
            Adapt::Unbox((c, n, d)) => self.invoke_virtual(c, n, d),
        }
    }

    /// Call `class.name desc`, a static JDK method, on the arguments already
    /// in registers (no initialization: [`World::static_call_inits`]).
    fn call_jdk_static(&mut self, (class, name, desc): (&str, &str, &str)) -> Result<(), String> {
        let decl = self.world.resolve_static(class, name, desc)?;
        let id = self.method_id(&Body::Java((decl, name.into(), desc.into())))?;
        self.call(RelocTarget::JavaMethod(id));
        Ok(())
    }

    fn concat(&mut self, kinds: &[u8], recipe: &[u8]) -> Result<(), String> {
        let n = kinds.len();
        if self.stack.len() < n {
            return Err("operand stack underflow".into());
        }
        // Floating-point and object arguments become their JDK string in
        // place, so the runtime formats only integers, chars and strings.
        let mut kinds = kinds.to_vec();
        for (i, k) in kinds.iter_mut().enumerate() {
            let Some(to_string) = to_string_call(*k) else {
                continue;
            };
            // Cast: a call site has at most 200 arguments.
            let disp = (8 * (n - 1 - i) as i32).to_le_bytes();
            self.b(&[0x48, 0x8B, 0xBC, 0x24]); // mov rdi, [rsp + d32]
            self.b(&disp);
            self.call_jdk_static(to_string)?;
            self.b(&[0x48, 0x89, 0x84, 0x24]); // mov [rsp + d32], rax
            self.b(&disp);
            let at = self.stack.len() - n + i;
            self.stack[at] = Kind::Ref;
            self.prov[at] = Prov::None;
            *k = b'S';
        }
        let mut plan = kinds.clone();
        plan.push(0);
        plan.extend_from_slice(recipe);
        let plan = self.heap.string(&plan);
        self.b(&[0x48, 0x8D, 0x34, 0x24]); // lea rsi, [rsp]
        self.b(&[0x48, 0x8D, 0x3D]); // lea rdi, [rip + plan]
        self.rel(RelocTarget::ImageHeapObject(plan));
        self.call(RelocTarget::SubstrateSymbol(runtime::CONCAT));
        self.b(&[0x48, 0x81, 0xC4]); // add rsp, 8n
                                     // Cast: a call site has at most 200 arguments.
        self.b(&(8 * n as u32).to_le_bytes());
        self.stack.truncate(self.stack.len() - n);
        self.prov.truncate(self.prov.len() - n);
        self.push(Kind::Ref);
        Ok(())
    }

    fn new_lambda(&mut self, index: usize) -> Result<(), String> {
        let world = self.world;
        let l = &world.lambdas[index];
        let (class, n) = (l.class.clone(), l.captured.len());
        if self
            .top_kinds(n)
            .into_iter()
            .rev()
            .ne(l.captured.iter().copied())
        {
            return Err("lambda captures do not match the operand stack".into());
        }
        self.alloc_object(&class)?;
        for i in (0..n).rev() {
            self.pop(None, &[0x59])?; // pop rcx
            self.b(&[0x48, 0x89, 0x88]); // mov [rax + d32], rcx
                                         // Cast: captured counts are small.
            self.b(&(HEADER_BYTES + 8 * i as u32).to_le_bytes());
        }
        self.push_with(Kind::Ref, Prov::New(class, None));
        Ok(())
    }
}

fn u16_at(code: &[u8], at: usize) -> Result<u16, String> {
    code.get(at..at + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(|| "truncated instruction".into())
}

fn i16_at(code: &[u8], at: usize) -> Result<i16, String> {
    u16_at(code, at).map(|v| v as i16)
}

fn i32_at(code: &[u8], at: usize) -> Result<i32, String> {
    code.get(at..at + 4)
        .map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| "truncated instruction".into())
}

fn branch_target(bci: usize, offset: i64) -> Result<usize, String> {
    usize::try_from(bci as i64 + offset).map_err(|_| "branch before method start".into())
}

/// The source line of `method` at `bci`, 0 when unknown.
pub fn line_number(method: &ClassFileMethod, bci: usize) -> u32 {
    let rows = method.code().and_then(|code| {
        code.attributes.iter().find_map(|a| match a {
            Attribute::LineNumberTable(rows) => Some(rows),
            _ => None,
        })
    });
    rows.into_iter()
        .flatten()
        .filter(|r| usize::from(r.start_pc) <= bci)
        .max_by_key(|r| r.start_pc)
        .map_or(0, |r| r.line_number.into())
}

/// Lay out one slot per `(index, kind)` in `uses` plus the parameters
/// (reference slots first), set up the frame, zero the reference slots and
/// spill the parameters.
fn prologue(
    e: &mut Emitter<'_>,
    mut uses: BTreeSet<(usize, Kind)>,
    params: &[Kind],
    places: HashMap<(usize, Kind), Val>,
    saved: &[u8],
) -> Result<(), String> {
    let mut index = 0;
    let mut param_slots = Vec::new();
    for &k in params {
        uses.insert((index, k));
        param_slots.push((index, k));
        index += if k == Kind::Long { 2 } else { 1 };
    }
    let (refs, others): (Vec<_>, Vec<_>) = uses.into_iter().partition(|u| u.1 == Kind::Ref);
    e.ref_slots = refs.len();
    e.slots = refs.into_iter().chain(others).zip(0..).collect();
    e.places = places;
    let first = e.slots.len();
    e.next_slot = first + saved.len();
    e.max_slot = e.next_slot;
    e.b(&[0x55, 0x48, 0x89, 0xE5]); // push rbp; mov rbp, rsp
    e.b(&[0x48, 0x81, 0xEC]); // sub rsp, frame size
    e.frame_at = e.rel32_placeholder();
    for (i, &r) in saved.iter().enumerate() {
        let d = local_disp(first + i);
        e.save(d, r);
        e.saved.push((r, d));
    }
    // Parameters fill their slots below.
    let mut filled: HashSet<usize> = HashSet::new();
    for &(index, k) in &param_slots {
        filled.extend(e.slots.get(&(index, k)));
    }
    let empty: Vec<usize> = (0..e.ref_slots).filter(|s| !filled.contains(s)).collect();
    if !empty.is_empty() {
        e.b(&[0x31, 0xC0]); // xor eax, eax
        for s in empty {
            e.save(local_disp(s), 0);
        }
    }
    for (i, (index, k)) in param_slots.into_iter().enumerate() {
        let place = e.place(index, k)?;
        let r = match ARG_REG.get(i) {
            Some(&r) => r,
            None => {
                // Stack argument i, above the return address and saved rbp.
                e.b(&[0x48, 0x8B, 0x85]); // mov rax, [rbp + d32]
                                          // Cast: a method has at most 255 parameters.
                e.b(&(16 + 8 * (i - ARG_REG.len()) as i32).to_le_bytes());
                0
            }
        };
        match place {
            Val::Slot(d) => e.save(d, r),
            Val::Local(to) | Val::Reg(to) => e.mov(to, r),
            Val::Imm(_) => {}
        }
    }
    // Below the limit the substrate keeps enough stack to throw.
    e.b(&[0x49, 0x3B, 0x67, threads::CONTEXT_LIMIT]); // cmp rsp, [r15 + limit]
    e.jcc_cold(0x82, ColdKind::StackOverflow); // jb
    e.poll();
    Ok(())
}

/// The backward ones of [`jumps`].
fn loops(code: &[u8]) -> Result<Vec<(usize, usize)>, String> {
    Ok(jumps(code)?.into_iter().filter(|j| j.0 <= j.1).collect())
}

/// The locals `code` stores to from `bci` on.
fn stores(code: &[u8], mut bci: usize) -> Result<HashSet<usize>, String> {
    let mut stored = HashSet::new();
    while bci < code.len() {
        let (op, local) = local_operand(code, bci);
        match op {
            0x36..=0x3A | 0x84 => stored.extend(local),
            0x3B..=0x4E => {
                stored.insert(usize::from((op - 0x3B) & 3));
            }
            _ => {}
        }
        bci += insn_len(code, bci)?;
    }
    Ok(stored)
}

/// The non-reference locals `code`'s loops use most, with a callee-saved
/// register each: a use counts eightfold per loop around it.
fn register_locals(code: &[u8]) -> Result<HashMap<(usize, Kind), Val>, String> {
    let loops = loops(code)?;
    if loops.is_empty() {
        return Ok(HashMap::new());
    }
    let mut weights: BTreeMap<(usize, Kind), u64> = BTreeMap::new();
    let mut bci = 0;
    while bci < code.len() {
        let len = insn_len(code, bci)?;
        if let Some((local, kind)) = local_use(code, bci).filter(|u| u.1 != Kind::Ref) {
            let depth = loops
                .iter()
                .filter(|l| l.0 <= bci && bci <= l.1)
                .map(|l| l.0)
                .collect::<BTreeSet<_>>()
                .len();
            // Cast: capped, so the shift fits.
            *weights.entry((local, kind)).or_default() += 1 << (3 * depth.min(8) as u32);
        }
        bci += len;
    }
    let mut hot: Vec<_> = weights.into_iter().filter(|w| w.1 >= 16).collect();
    hot.sort_by_key(|&(local, w)| (std::cmp::Reverse(w), local));
    let locals = hot.into_iter().map(|w| w.0);
    Ok(locals.zip(LOCAL_REGS.map(Val::Local)).collect())
}

/// Loop headers: targets of backward branches, where compiled code polls.
fn loop_headers(code: &[u8]) -> Result<HashSet<usize>, String> {
    Ok(loops(code)?.into_iter().map(|l| l.0).collect())
}

/// Emit cold blocks and resolve branch fixups.
fn finish(mut e: Emitter<'_>) -> Result<RecordingSink, String> {
    for mut c in std::mem::take(&mut e.cold) {
        e.here_to(c.pos);
        let (failure, text) = match c.kind {
            ColdKind::DivZero => (Failure::DivZero, None),
            ColdKind::Npe(text) => (Failure::Npe, Some(text)),
            ColdKind::Aioobe => (Failure::Aioobe, None),
            ColdKind::Cce(text) => (Failure::Cce, Some(text)),
            ColdKind::NegSize => (Failure::NegSize, None),
            ColdKind::ArrayStore => (Failure::ArrayStore, None),
            ColdKind::StackOverflow => (Failure::StackOverflow, None),
        };
        e.call_raw(RelocTarget::SubstrateSymbol(failure.symbol()));
        c.at.ret = e.sink.position();
        // Cast: the heap is far below 4 GiB.
        e.raw(&text.map_or(Vec::new(), |t| (t.0 as u32).to_le_bytes().to_vec()));
        // Nothing uses the operands again.
        c.at.refs.retain(|&r| r >= OPERAND / 2);
        e.sink.safepoints.push(c.at);
    }
    e.resolve_branches()?;
    if e.unlike {
        return Err("a jump back with operands on the stack".into());
    }
    // Cast: a few thousand slots.
    let frame = ((8 * e.max_slot + 15) & !15) as i32;
    e.sink.code[e.frame_at..e.frame_at + 4].copy_from_slice(&frame.to_le_bytes());
    for r in e.sink.safepoints.iter_mut().flat_map(|p| &mut p.refs) {
        if *r < OPERAND / 2 {
            *r = -frame - 8 * (*r - OPERAND + 1);
        }
    }
    e.sink.frame_bytes = frame as u32;
    e.relax();
    Ok(e.sink)
}

/// Compile one image function.
pub fn compile_body(
    world: &World,
    heap: &mut Heap,
    body: &Body,
) -> Result<RecordingSink, BuildError> {
    match body {
        Body::Java((class, name, desc)) => {
            let cf = world.class(class).ok_or_else(|| BuildError {
                at: format!("{class}.{name}{desc}"),
                reason: "class vanished".into(),
            })?;
            let method = cf.find_method(name, desc).ok_or_else(|| BuildError {
                at: format!("{class}.{name}{desc}"),
                reason: "method vanished".into(),
            })?;
            let compiled = match method.code() {
                Some(_) => compile_method(world, heap, cf, method),
                None => missing_native(world, heap, cf, method).map_err(|reason| BuildError {
                    at: format!("{class}.{name}{desc}"),
                    reason,
                }),
            };
            compiled.or_else(|e| {
                if world.is_own(class) {
                    return Err(e);
                }
                // A library method that cannot be compiled throws when called.
                unsupported(world, heap, cf, method, &e.to_string()).map_err(|_| e)
            })
        }
        Body::Entry => entry(world, heap).map_err(|reason| BuildError {
            at: "<entry>".into(),
            reason,
        }),
        Body::ClassInit(c) => class_init(world, heap, c).map_err(|reason| BuildError {
            at: format!("{c}.<init-thunk>"),
            reason,
        }),
        Body::Cut(key) => cut(world, heap, key).map_err(|reason| BuildError {
            at: format!("{}.{}{}", key.0, key.1, key.2),
            reason,
        }),
        Body::NoMethod(key) => no_method(world, heap, key).map_err(|reason| BuildError {
            at: "<no method>".into(),
            reason,
        }),
        Body::StoreCheck => store_check(world, heap).map_err(|reason| BuildError {
            at: "<store check>".into(),
            reason,
        }),
        Body::Reflect => reflect(world, heap).map_err(|reason| BuildError {
            at: "<reflection>".into(),
            reason,
        }),
        Body::Dispatch(key) => dispatch(world, heap, key).map_err(|reason| BuildError {
            at: format!("{}.{}{}", key.0, key.1, key.2),
            reason,
        }),
        Body::EnumValues => enum_values(world, heap).map_err(|reason| BuildError {
            at: "<enum values>".into(),
            reason,
        }),
        Body::Lambda(i) => {
            let l = &world.lambdas[*i];
            let host = l.class.split("$$Lambda$").next().unwrap_or_default();
            lambda_thunk(world, heap, *i)
                .or_else(|reason| {
                    if world.is_own(host) {
                        return Err(reason);
                    }
                    // A library's, as its methods: thrown when called.
                    let mut e = Emitter::new(world, heap, None);
                    prologue(&mut e, BTreeSet::new(), &[], HashMap::new(), &[])?;
                    match world.class(&l.impl_ref.0) {
                        None => e.throw_gap(classlib::MISSING_CLASS, &l.impl_ref.0)?,
                        Some(_) => e.throw_gap(classlib::UNSUPPORTED, &reason)?,
                    }
                    finish(e)
                })
                .map_err(|reason| BuildError {
                    at: l.class.clone(),
                    reason,
                })
        }
    }
}

/// `entry(String[] args)`: initialize the main class, call `main(args)`,
/// return 0; an exception escaping either is reported by
/// `Throwable.cvmUncaught` and the entry returns 1. A regular frame, so the
/// collector sees `args` in it during the initialization.
fn entry(world: &World, heap: &mut Heap) -> Result<RecordingSink, String> {
    let mut e = Emitter::new(world, heap, None);
    prologue(&mut e, BTreeSet::new(), &[Kind::Ref], HashMap::new(), &[])?;
    // Pseudo bytecode indices: 0 is the guarded region, 1 the handler.
    let (o, n, d) = classlib::OPTIONS;
    e.load_local(0, Kind::Ref)?;
    e.invoke_static(o, n, d)?;
    e.store_local(0, Kind::Ref)?;
    if world.needs_init(&world.main_class) {
        let init = e.method_id(&Body::ClassInit(world.main_class.clone()))?;
        e.call(RelocTarget::JavaMethod(init));
    }
    let main_desc = "([Ljava/lang/String;)V";
    let decl = world.resolve_static(&world.main_class, "main", main_desc)?;
    let main = e.method_id(&Body::Java((decl, "main".into(), main_desc.into())))?;
    e.load_local(0, Kind::Ref)?;
    e.pop_args(&[Kind::Ref])?;
    e.call(RelocTarget::JavaMethod(main));
    e.b(&[0x31, 0xC0, 0xC9, 0xC3]); // xor eax, eax; leave; ret
    catch_all(&mut e, 0, 1);
    let (o, n, d) = classlib::UNCAUGHT;
    e.invoke_static(o, n, d)?;
    e.b(&[0xB8, 1, 0, 0, 0, 0xC9, 0xC3]); // mov eax, 1; leave; ret
    finish(e)
}

/// Start a handler at the current position for pseudo bytecode range
/// `[start, handler)` that catches everything; the handler is at pseudo
/// index `handler` with the exception on the operand stack.
fn catch_all(e: &mut Emitter<'_>, start: u32, handler: u32) {
    // Cast: function bodies are far below 4 GiB.
    let target = e.sink.position() as u32;
    e.sink.handlers.push(Handler {
        start,
        end: handler,
        target,
        class: 0,
        span: u32::MAX,
    });
    e.bci = handler as usize;
    e.lazy.clear();
    e.stack = vec![Kind::Ref];
    e.prov = vec![Prov::None];
}

/// Run `class`'s initialization once: superclass first, then `<clinit>`.
/// State byte: 0 uninitialized, 1 in progress, 2 done, 3 failed
/// (`threads::clinit_begin`, which waits for another thread's). A failure is rethrown wrapped in `ExceptionInInitializerError`
/// (an `Error` unwrapped); later attempts throw `NoClassDefFoundError`.
fn class_init(world: &World, heap: &mut Heap, class: &str) -> Result<RecordingSink, String> {
    let (id, _) = world.class_id(class).ok_or("class without id")?;
    let state = RelocTarget::ClinitGuard(ClassId::new(id));
    let cf = world.class(class).ok_or("class vanished")?;
    let mut e = Emitter::new(world, heap, None);
    prologue(&mut e, BTreeSet::new(), &[], HashMap::new(), &[])?;
    let end = |e: &mut Emitter<'_>, outcome: i32| {
        e.b(&[0x48, 0x8D, 0x3D]); // lea rdi, [rip + state]
        e.rel(state);
        e.b(&[0xBE]); // mov esi, outcome
        e.b(&outcome.to_le_bytes());
        e.call(RelocTarget::SubstrateSymbol(threads::CLINIT_END));
    };
    if class == classlib::INIT_FIRST.0 {
        let first = e.method_id(&Body::ClassInit(classlib::INIT_FIRST.1.into()))?;
        e.call(RelocTarget::JavaMethod(first));
    }
    e.b(&[0x48, 0x8D, 0x3D]); // lea rdi, [rip + state]
    e.rel(state);
    e.call(RelocTarget::SubstrateSymbol(threads::CLINIT_BEGIN));
    e.b(&[0x83, 0xF8, 0x03, 0x0F, 0x84]); // cmp eax, 3; je failed
    let failed = e.rel32_placeholder();
    e.b(&[0x85, 0xC0, 0x0F, 0x85]); // test eax, eax; jne out
    let out = e.rel32_placeholder();
    if let Some(sup) = cf.super_class.as_deref().filter(|s| world.needs_init(s)) {
        let id = e.method_id(&Body::ClassInit(sup.to_string()))?;
        e.call(RelocTarget::JavaMethod(id));
    }
    if cf.find_method("<clinit>", "()V").is_some() {
        let id = e.method_id(&Body::Java((class.into(), "<clinit>".into(), "()V".into())))?;
        e.call(RelocTarget::JavaMethod(id));
    }
    end(&mut e, 2);
    e.here_to(out);
    e.b(&[0xC9, 0xC3]); // leave; ret
    catch_all(&mut e, 0, 1);
    let (o, n, d) = classlib::WRAP_INIT;
    e.invoke_static(o, n, d)?;
    end(&mut e, 3);
    e.pop_args(&[Kind::Ref])?;
    e.call(RelocTarget::SubstrateSymbol(runtime::THROW));
    e.b(&[0x0F, 0x0B]); // ud2
    e.here_to(failed);
    e.bci = 2;
    e.lazy.clear();
    e.stack.clear();
    e.prov.clear();
    let name = e.string(&class.replace('/', "."));
    e.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + name]
    e.rel(RelocTarget::ImageHeapObject(name));
    e.push(Kind::Ref);
    let (o, n, d) = classlib::NO_CLASS_DEF;
    e.invoke_static(o, n, d)?;
    e.b(&[0x0F, 0x0B]); // ud2
    finish(e)
}

/// A native method the substrate does not have: registering natives does
/// nothing, others throw when called.
fn missing_native(
    world: &World,
    heap: &mut Heap,
    class: &ClassFile,
    method: &ClassFileMethod,
) -> Result<RecordingSink, String> {
    if world.is_own(&class.this_class) {
        return Err("no Code attribute (native or abstract)".into());
    }
    let (mut params, _) = parse_descriptor(&method.descriptor)?;
    if !method.is_static() {
        params.insert(0, Kind::Ref);
    }
    let registers = ["registerNatives", "initIDs", "initNative", "init", "init0"];
    if &*method.descriptor == "()V" && method.is_static() && registers.contains(&&*method.name) {
        let mut e = Emitter::new(world, heap, Some(Site { class, method }));
        prologue(&mut e, BTreeSet::new(), &params, HashMap::new(), &[])?;
        e.leave();
        return finish(e);
    }
    let reason = format!(
        "native method {}.{} is not supported in a native image",
        class.this_class.replace('/', "."),
        method.name
    );
    unsupported(world, heap, class, method, &reason)
}

/// `method` as a throw of `UnsupportedOperationException(reason)`.
fn unsupported(
    world: &World,
    heap: &mut Heap,
    class: &ClassFile,
    method: &ClassFileMethod,
    reason: &str,
) -> Result<RecordingSink, String> {
    let (mut params, _) = parse_descriptor(&method.descriptor)?;
    if !method.is_static() {
        params.insert(0, Kind::Ref);
    }
    let mut e = Emitter::new(world, heap, Some(Site { class, method }));
    prologue(&mut e, BTreeSet::new(), &params, HashMap::new(), &[])?;
    e.throw_gap(classlib::UNSUPPORTED, reason)?;
    finish(e)
}

/// [`Body::NoMethod`].
fn no_method(
    world: &World,
    heap: &mut Heap,
    (class, name, desc): &MemberKey,
) -> Result<RecordingSink, String> {
    let mut e = Emitter::new(world, heap, None);
    prologue(&mut e, BTreeSet::new(), &[], HashMap::new(), &[])?;
    let text = e.string(&format!(
        "{} does not implement {}",
        class.replace('/', "."),
        method_text("", name, desc).trim_start_matches('.')
    ));
    e.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + text]
    e.rel(RelocTarget::ImageHeapObject(text));
    e.push(Kind::Ref);
    let (o, n, d) = classlib::NO_METHOD;
    e.invoke_static(o, n, d)?;
    e.b(&[0x0F, 0x0B]); // ud2: the factory always throws
    finish(e)
}

/// A method cut from images: throw `UnsupportedOperationException` with the
/// cut's reason.
fn cut(
    world: &World,
    heap: &mut Heap,
    (class, name, desc): &(String, String, String),
) -> Result<RecordingSink, String> {
    let reason = classlib::cut_reason(class, name).ok_or("not a cut method")?;
    let (mut params, _) = parse_descriptor(desc)?;
    params.insert(0, Kind::Ref);
    let mut e = Emitter::new(world, heap, None);
    prologue(&mut e, BTreeSet::new(), &params, HashMap::new(), &[])?;
    let text = e.string(reason);
    e.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + reason]
    e.rel(RelocTarget::ImageHeapObject(text));
    e.push(Kind::Ref);
    let (o, n, d) = classlib::UNSUPPORTED;
    e.invoke_static(o, n, d)?;
    e.b(&[0x0F, 0x0B]); // ud2: the factory always throws
    finish(e)
}

/// [`Body::Dispatch`]: a jump, so the callee returns to the call site and no
/// frame is in between.
fn dispatch(world: &World, heap: &mut Heap, key: &MemberKey) -> Result<RecordingSink, String> {
    let d = world.dispatch(&key.0, &key.1, &key.2)?;
    let mut e = Emitter::new(world, heap, None);
    e.b(&[0x8B, 0x07]); // mov eax, [rdi]  (class id)
    let mut arms = vec![Vec::new(); d.targets.len()];
    e.decide(&d.ranges, &mut arms);
    for (jumps, id) in arms.into_iter().zip(&d.targets) {
        for j in jumps {
            e.here_to(j);
        }
        e.b(&[0xE9]); // jmp
        e.rel(RelocTarget::JavaMethod(*id));
    }
    // No frame for `finish` to size.
    e.relax();
    Ok(e.sink)
}

/// The store check: `(array, value)` to 1 when `value` (non-null) may be
/// stored in `array`, a reference array, else 0: a type test of the value
/// against the element type of the array's class.
fn store_check(world: &World, heap: &mut Heap) -> Result<RecordingSink, String> {
    let mut e = Emitter::new(world, heap, None);
    prologue(
        &mut e,
        BTreeSet::new(),
        &[Kind::Ref, Kind::Ref],
        HashMap::new(),
        &[],
    )?;
    let (array, value) = (e.disp(0, Kind::Ref)?, e.disp(1, Kind::Ref)?);
    let yes = |e: &mut Emitter<'_>| e.b(&[0xB8, 1, 0, 0, 0, 0xC9, 0xC3]); // mov eax, 1; leave; ret
    let element = |desc: &str| {
        let e = desc.strip_prefix('[')?;
        let e = e.strip_prefix('L').and_then(|c| c.strip_suffix(';'));
        Some(e.or(desc.strip_prefix('['))?.to_string())
    };
    // An element type missing from the classpath has no instances.
    let present = |c: &String| c.starts_with('[') || world.class(c).is_some();
    let mut checked: Vec<(u32, String)> = world
        .array_classes()
        .into_iter()
        .filter(|(id, _)| world.is_ref_array_id(*id))
        .filter_map(|(id, desc)| Some((id, element(&desc)?)))
        .filter(|(_, e)| present(e))
        .collect();
    checked.sort();
    // Arm 0 is for an array the image does not know, which takes anything.
    let mut runs = vec![(0, 0)];
    runs.extend(checked.iter().enumerate().map(|(i, (id, _))| (*id, i + 1)));
    e.b(&[0x48, 0x8B, 0x85]); // mov rax, [rbp + array]
    e.b(&array.to_le_bytes());
    e.b(&[0x8B, 0x00]); // mov eax, [rax]
    let mut arms = vec![Vec::new(); checked.len() + 1];
    e.decide(&runs, &mut arms);
    let mut arms = arms.into_iter();
    let any = arms.next().unwrap_or_default();
    for (jumps, (_, element)) in arms.zip(&checked) {
        for j in jumps {
            e.here_to(j);
        }
        e.b(&[0x48, 0x8B, 0x85]); // mov rax, [rbp + value]
        e.b(&value.to_le_bytes());
        match e.type_test(element)? {
            None => yes(&mut e),
            Some(hits) => {
                e.b(&[0x31, 0xC0, 0xC9, 0xC3]); // xor eax, eax; leave; ret
                for h in hits {
                    e.here_to(h);
                }
                yes(&mut e);
            }
        }
    }
    for j in any {
        e.here_to(j);
    }
    yes(&mut e);
    finish(e)
}

/// `Class.cvmEnumValues(Class)`: compare the argument with each enum's
/// `Class` object and return that enum's `values()`; null otherwise.
fn enum_values(world: &World, heap: &mut Heap) -> Result<RecordingSink, String> {
    let mut e = Emitter::new(world, heap, None);
    prologue(&mut e, BTreeSet::new(), &[Kind::Ref], HashMap::new(), &[])?;
    let arg = e.disp(0, Kind::Ref)?;
    for class in world.enum_classes() {
        let object = world
            .class_id(&class)
            .and_then(|(id, _)| e.heap.class_object(id))
            .ok_or_else(|| format!("enum {class} has no Class object"))?;
        e.b(&[0x48, 0x8B, 0x85]); // mov rax, [rbp + arg]
        e.b(&arg.to_le_bytes());
        e.b(&[0x48, 0x8D, 0x0D]); // lea rcx, [rip + Class object]
        e.rel(RelocTarget::ImageHeapObject(object));
        e.b(&[0x48, 0x39, 0xC8, 0x0F, 0x85]); // cmp rax, rcx; jne next
        let next = e.rel32_placeholder();
        e.invoke_static(&class, "values", &format!("()[L{class};"))?;
        e.pop_rax(Kind::Ref)?;
        e.b(&[0xC9, 0xC3]); // leave; ret
        e.here_to(next);
    }
    e.b(&[0x31, 0xC0, 0xC9, 0xC3]); // xor eax, eax; leave; ret
    finish(e)
}

/// `CvmReflect.cvmReflect(int op, Object target, Object[] args)`: one case
/// per [`Reflection::op`] index, compared in turn. Arguments arrive boxed
/// and already checked and widened by the class library
/// (`jdk.internal.reflect.CvmReflect`), so each case only unboxes, runs the
/// access or call as the bytecode would, and boxes the result.
fn reflect(world: &World, heap: &mut Heap) -> Result<RecordingSink, String> {
    let r = &world.reflection;
    let directory = reflect_directory(world)?;
    let mut e = Emitter::new(world, heap, None);
    prologue(
        &mut e,
        BTreeSet::new(),
        &[Kind::Int, Kind::Ref, Kind::Ref],
        HashMap::new(),
        &[],
    )?;
    let op = e.disp(0, Kind::Int)?;
    let target = e.disp(1, Kind::Ref)?;
    let args = e.disp(2, Kind::Ref)?;
    let load = |e: &mut Emitter<'_>, at: i32| {
        e.b(&[0x48, 0x8B, 0x85]); // mov rax, [rbp + at]
        e.b(&at.to_le_bytes());
        e.push(Kind::Ref);
    };
    // Push args[i] unboxed to `desc`'s kind.
    let arg = |e: &mut Emitter<'_>, i: usize, desc: &str| -> Result<(), String> {
        load(e, args);
        // Cast: a method has at most 255 parameters.
        e.push_imm(i as i64, Kind::Int);
        e.array_load(Elem::Ref)?;
        if let Some((wrapper, value)) = boxing(desc) {
            e.invoke_virtual(wrapper, value, &format!("(){desc}"))?;
        }
        Ok(())
    };
    let boxed = |e: &mut Emitter<'_>, desc: Option<&str>| -> Result<(), String> {
        match desc.and_then(|d| boxing(d).map(|b| (d, b))) {
            Some((d, (wrapper, _))) => {
                e.invoke_static(wrapper, "valueOf", &format!("({d})L{wrapper};"))
            }
            None if desc.is_none() => {
                e.push_imm(0, Kind::Ref);
                Ok(())
            }
            None => Ok(()),
        }
    };
    let emit = |e: &mut Emitter<'_>, op: ReflectOp| -> Result<(), String> {
        match op {
            ReflectOp::Directory => {
                let s = e.string(&directory);
                e.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + directory]
                e.rel(RelocTarget::ImageHeapObject(s));
                e.push(Kind::Ref);
            }
            ReflectOp::Class(t, init) => {
                let desc = &r.types[t];
                let class = desc.strip_prefix('L').and_then(|d| d.strip_suffix(';'));
                // A type nothing initializes is only named, not used.
                if let (true, Some(c)) = (init, class) {
                    if world.id(&Body::ClassInit(c.to_string())).is_some() {
                        e.ensure_init(c)?;
                    }
                }
                let name = class.unwrap_or(desc);
                let object = world
                    .type_id(name)
                    .and_then(|id| e.heap.class_object(id))
                    .ok_or_else(|| format!("{desc} has no Class object"))?;
                e.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + Class object]
                e.rel(RelocTarget::ImageHeapObject(object));
                e.push(Kind::Ref);
            }
            ReflectOp::InstanceOf(t) => {
                let desc = &r.types[t];
                let name = desc
                    .strip_prefix('L')
                    .and_then(|d| d.strip_suffix(';'))
                    .unwrap_or(desc);
                load(e, target);
                e.instance_of(name)?;
                e.pop_rax(Kind::Int)?;
                e.b(&[0x85, 0xC0, 0x75, 0x04]); // test eax, eax; jnz +4
                e.b(&[0x31, 0xC0, 0xC9, 0xC3]); // xor eax, eax; leave; ret
                load(e, target);
            }
            ReflectOp::Call(m) => {
                let m = &r.members[m];
                let (c, n, d) = (m.class.as_str(), m.name.as_str(), m.desc.as_str());
                let of_abstract = world
                    .class(c)
                    .is_some_and(|c| c.access_flags.bits() & 0x0400 != 0);
                if n == "<init>" && of_abstract {
                    let text = format!("{} is abstract", c.replace('/', "."));
                    e.throw_gap(classlib::UNSUPPORTED, &text)?;
                    e.push_imm(0, Kind::Ref);
                    return Ok(());
                }
                if r.is_queried(m) {
                    let text = format!(
                        "{}.{n} cannot be called by reflection in the native image: register it in META-INF/native-image/reachability-metadata.json",
                        c.replace('/', ".")
                    );
                    e.throw_gap(classlib::UNSUPPORTED, &text)?;
                    e.push_imm(0, Kind::Ref);
                    return Ok(());
                }
                let is_static = m.flags & 0x0008 != 0;
                if m.field {
                    if is_static {
                        e.static_access(c, n, false)?;
                    } else {
                        load(e, target);
                        e.get_field(c, n)?;
                    }
                    boxed(e, Some(d))?;
                } else {
                    let (params, ret) = descriptor_types(d)?;
                    if n == "<init>" {
                        e.ensure_init(c)?;
                        e.alloc_object(c)?;
                        e.push(Kind::Ref);
                        e.shuffle(1, &[0, 0])?;
                    } else if is_static {
                        e.ensure_init(c)?;
                    } else {
                        load(e, target);
                    }
                    for (i, p) in params.iter().enumerate() {
                        arg(e, i, p)?;
                    }
                    if n == "<init>" || m.flags & 0x0002 != 0 && !is_static {
                        e.invoke_special(c, n, d)?;
                    } else if is_static {
                        e.invoke_static(c, n, d)?;
                    } else {
                        e.invoke_virtual(c, n, d)?;
                    }
                    if n != "<init>" {
                        boxed(e, ret.as_deref())?;
                    }
                }
            }
            ReflectOp::Set(m) => {
                let m = &r.members[m];
                if m.field {
                    let is_static = m.flags & 0x0008 != 0;
                    if !is_static {
                        load(e, target);
                    }
                    arg(e, 0, &m.desc)?;
                    if is_static {
                        e.static_access(&m.class, &m.name, true)?;
                    } else {
                        e.put_field(&m.class, &m.name)?;
                    }
                }
                e.push_imm(0, Kind::Ref);
            }
            ReflectOp::Resource(i) => {
                let bytes = e.heap.byte_array(&r.resources[i].1);
                e.b(&[0x48, 0x8D, 0x05]); // lea rax, [rip + byte[]]
                e.rel(RelocTarget::ImageHeapObject(bytes));
                e.push(Kind::Ref);
            }
        }
        Ok(())
    };
    // Cases are compared one by one, in blocks skipped at once.
    const BLOCK: usize = 64;
    let mut skip = None;
    for i in 0..r.ops() {
        if i % BLOCK == 0 {
            if let Some(s) = skip.take() {
                e.here_to(s);
            }
            e.b(&[0x8B, 0x85]); // mov eax, [rbp + op]
            e.b(&op.to_le_bytes());
            e.b(&[0x3D]); // cmp eax, imm32
                          // Cast: far fewer than u32::MAX operations.
            e.b(&((i + BLOCK) as u32).to_le_bytes());
            e.b(&[0x0F, 0x83]); // jae the next block
            skip = Some(e.rel32_placeholder());
        }
        e.b(&[0x8B, 0x85]); // mov eax, [rbp + op]
        e.b(&op.to_le_bytes());
        e.b(&[0x3D]); // cmp eax, imm32
                      // Cast: far fewer than u32::MAX operations.
        e.b(&(i as u32).to_le_bytes());
        e.b(&[0x0F, 0x85]); // jne next
        let next = e.rel32_placeholder();
        // Each case is its own path: an initialization another case checked
        // has not necessarily happened on this one.
        e.known_init.clear();
        let what = r.op(i).ok_or("reflection operation out of range")?;
        let before = e.mark();
        if let Err(reason) = emit(&mut e, what) {
            // A library's member that cannot be compiled throws when used.
            match what {
                ReflectOp::Call(m) | ReflectOp::Set(m) if !world.is_own(&r.members[m].class) => {
                    e.reset(before);
                    e.throw_gap(classlib::UNSUPPORTED, &reason)?;
                    e.push_imm(0, Kind::Ref);
                }
                _ => return Err(reason),
            }
        }
        e.pop_rax(Kind::Ref)?;
        e.b(&[0xC9, 0xC3]); // leave; ret
        e.here_to(next);
    }
    if let Some(s) = skip {
        e.here_to(s);
    }
    e.b(&[0x31, 0xC0, 0xC9, 0xC3]); // xor eax, eax; leave; ret
    finish(e)
}

/// What the class library reads about the registered classes, one record
/// per line (`jdk.internal.reflect.CvmReflect` parses it):
///
/// - `T desc modifiers interfaces`: `types[i]` (the line order is `i`), its
///   direct interfaces as comma-separated type indices or `-`.
/// - `R t`: type `t` is registered.
/// - `F m t flags name desc offset`: field `members[m]` of type `t`, its
///   offset in an instance or, for a static field, among the statics.
/// - `M m t flags name desc exceptions`: method or constructor (`<init>`),
///   exceptions as comma-separated type indices or `-`.
/// - `N t outer kind`: type `t` is nested in type `outer` (-1 when unknown),
///   `kind` as in `CvmReflect`.
/// - `st<i> text`, `at<i> text`: the signature and the
///   annotations of type `i`; `sm<i>` and `am<i>`: of member `i` ([`describe`]).
/// - `V t providers`: what `META-INF/services` provides for type `t`, as
///   comma-separated type indices.
/// - `S i name`: embedded resource `i` (the rest of the line is its name).
/// - `P t constructor interfaces`: proxy class `t`, its constructor member
///   and its interfaces as comma-separated type indices.
pub fn reflect_directory(world: &World) -> Result<String, String> {
    let r = &world.reflection;
    let index = |desc: &str| -> Result<usize, String> {
        r.types
            .get_index_of(desc)
            .ok_or_else(|| format!("{desc} is not a reflected type"))
    };
    let mut out = String::new();
    for t in &r.types {
        out.push_str(&format!("T {t}\n"));
    }
    let texts = describe::Texts {
        world,
        index: &|desc| r.types.get_index_of(desc),
    };
    let mut describe =
        |element: String,
         cf: &ClassFile,
         attributes: &[cratonvm_reader::attribute::LazyAttribute]| {
            let pool = &cf.constant_pool;
            if r.signatures {
                if let Some(s) = describe::signature(attributes, pool) {
                    out.push_str(&format!("s{element} {}\n", describe::escape(&s)));
                }
            }
            if r.annotations {
                let a = texts.annotations(&describe::annotations(attributes, pool), pool);
                if !a.is_empty() {
                    out.push_str(&format!("a{element} {}\n", describe::escape(&a)));
                }
            }
        };
    let mut nested = String::new();
    for (i, t) in r.types.iter().enumerate() {
        let name = t.strip_prefix('L').and_then(|d| d.strip_suffix(';'));
        let Some(cf) = name.and_then(|n| world.class(n)) else {
            continue;
        };
        describe(format!("t{i}"), cf, &cf.attributes);
        let permitted = describe::permitted(cf);
        if !permitted.is_empty() {
            nested.push_str(&format!(
                "bt{i} {}
",
                permitted.join(" ")
            ));
        }
        if let Some((kind, outer)) = describe::nesting(cf) {
            let outer = outer.and_then(|o| (texts.index)(&format!("L{o};")));
            let outer = outer.map_or("-1".to_string(), |o| o.to_string());
            nested.push_str(&format!("N {i} {outer} {kind}\n"));
        }
    }
    for (i, m) in r.members.iter().enumerate() {
        let Some(cf) = world.class(&m.class) else {
            continue;
        };
        if m.field {
            if let Some(f) = cf.fields.iter().find(|f| *f.name == *m.name) {
                describe(format!("m{i}"), cf, &f.attributes);
            }
        } else if let Some(x) = cf.find_method(&m.name, &m.desc) {
            describe(format!("m{i}"), cf, &x.attributes);
        }
    }
    let names = world.class("java/lang/reflect/Parameter").is_some();
    for (i, m) in r.members.iter().enumerate() {
        let Some(cf) = world.class(&m.class) else {
            continue;
        };
        let attributes = if m.field {
            let f = cf.fields.iter().find(|f| *f.name == *m.name);
            f.map(|f| &f.attributes)
        } else {
            cf.find_method(&m.name, &m.desc).map(|m| &m.attributes)
        };
        let Some(attributes) = attributes else {
            continue;
        };
        let pool = &cf.constant_pool;
        if r.annotations {
            for (what, text) in texts.member(attributes, m.desc.strip_prefix("()"), pool) {
                out.push_str(&format!("{what}m{i} {}\n", describe::escape(&text)));
            }
        }
        if let Some(n) = describe::parameter_names(attributes, pool).filter(|_| names) {
            out.push_str(&format!("nm{i} {n}\n"));
        }
    }
    out.push_str(&nested);
    for (service, providers) in &r.services {
        let providers = providers
            .iter()
            .map(|p| index(&format!("L{p};")).map(|i| i.to_string()))
            .collect::<Result<Vec<_>, _>>()?
            .join(",");
        out.push_str(&format!(
            "V {} {providers}\n",
            index(&format!("L{service};"))?
        ));
    }
    for c in &r.classes {
        out.push_str(&format!("R {}\n", index(&format!("L{c};"))?));
    }
    for (i, m) in r.members.iter().enumerate() {
        let t = index(&format!("L{};", m.class))?;
        if m.field {
            let offset = if m.flags & 0x0008 != 0 {
                i64::from(world.static_field(&m.class, &m.name)?.0)
            } else {
                i64::from(world.field(&m.class, &m.name)?.0)
            };
            out.push_str(&format!(
                "F {i} {t} {} {} {} {offset}\n",
                m.flags, m.name, m.desc
            ));
        } else {
            let exceptions = world
                .exceptions_of(&m.class, &m.name, &m.desc)
                .iter()
                .map(|x| index(&format!("L{x};")).map(|i| i.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            let exceptions = if exceptions.is_empty() {
                "-".to_string()
            } else {
                exceptions.join(",")
            };
            let what = if r.is_queried(m) { 'Q' } else { 'M' };
            out.push_str(&format!(
                "{what} {i} {t} {} {} {} {exceptions}\n",
                m.flags, m.name, m.desc
            ));
        }
    }
    for (i, (name, _)) in r.resources.iter().enumerate() {
        out.push_str(&format!("S {i} {name}\n"));
    }
    for (name, interfaces) in &r.proxies {
        let constructor = r
            .members
            .iter()
            .position(|m| m.class == *name && m.name == "<init>")
            .ok_or_else(|| format!("proxy {name} has no constructor"))?;
        let interfaces = interfaces
            .iter()
            .map(|i| index(&format!("L{i};")).map(|i| i.to_string()))
            .collect::<Result<Vec<_>, _>>()?
            .join(",");
        out.push_str(&format!(
            "P {} {constructor} {interfaces}\n",
            index(&format!("L{name};"))?
        ));
    }
    Ok(out)
}

/// The lambda class's single abstract method: load captured fields and SAM
/// arguments, call the implementation method handle, return its result.
fn lambda_thunk(world: &World, heap: &mut Heap, index: usize) -> Result<RecordingSink, String> {
    let l = world.lambdas[index].clone();
    let (sam_params, sam_ret) = parse_descriptor(&l.sam_desc)?;
    let mut params = vec![Kind::Ref];
    params.extend(&sam_params);
    let mut e = Emitter::new(world, heap, None);
    prologue(&mut e, BTreeSet::new(), &params, HashMap::new(), &[])?;
    let (o, n, d) = &l.impl_ref;
    if l.impl_kind == 8 {
        // Constructor reference: `new; dup; <arguments>; invokespecial <init>`.
        e.ensure_init(o)?;
        e.alloc_object(o)?;
        e.push(Kind::Ref);
        e.shuffle(1, &[0, 0])?;
    }
    let this = e.disp(0, Kind::Ref)?;
    for (i, &k) in l.captured.iter().enumerate() {
        e.b(&[0x48, 0x8B, 0x85]); // mov rax, [rbp + this]
        e.b(&this.to_le_bytes());
        e.b(&[0x48, 0x8B, 0x80]); // mov rax, [rax + d32]
                                  // Cast: captured counts are small.
        e.b(&(HEADER_BYTES + 8 * i as u32).to_le_bytes());
        e.push(k);
    }
    let (arg_adapts, ret_adapt) = l.adaptations()?;
    let mut slot = 1;
    for (&k, a) in sam_params.iter().zip(&arg_adapts) {
        e.load_local(slot, k)?;
        slot += if k == Kind::Long { 2 } else { 1 };
        if let Some(a) = a {
            e.adapt(a)?;
        }
    }
    let (impl_params, impl_ret) = parse_descriptor(d)?;
    let mut expect = match l.impl_kind {
        5 | 7 | 9 => vec![Kind::Ref],
        8 => vec![Kind::Ref, Kind::Ref],
        _ => Vec::new(),
    };
    expect.extend(&impl_params);
    if e.stack != expect {
        return Err("lambda needs boxing/unboxing (java.base)".into());
    }
    match l.impl_kind {
        6 => e.invoke_static(o, n, d)?,
        5 | 9 => e.invoke_virtual(o, n, d)?,
        7 | 8 => e.invoke_special(o, n, d)?,
        k => return Err(format!("method handle kind {k} is not supported yet")),
    }
    if let (Some(a), Some(_)) = (&ret_adapt, sam_ret) {
        e.adapt(a)?;
    }
    let produced = if l.impl_kind == 8 {
        Some(Kind::Ref)
    } else if ret_adapt.is_some() {
        sam_ret
    } else {
        impl_ret
    };
    match (sam_ret, produced) {
        (None, Some(_)) => {
            e.pop(None, &[0x58])?;
        }
        (None, None) => {}
        (Some(want), Some(got)) if want == got => {
            e.pop(None, &[0x58])?;
        }
        _ => return Err("lambda needs boxing/unboxing (java.base)".into()),
    }
    e.b(&[0xC9, 0xC3]); // leave; ret
    finish(e)
}

/// Compile one bytecode method. Its attributes must already be decoded.
pub fn compile_method(
    world: &World,
    heap: &mut Heap,
    class: &ClassFile,
    method: &ClassFileMethod,
) -> Result<RecordingSink, BuildError> {
    let at = |bci: Option<usize>| {
        let mut s = format!("{}.{}{}", class.this_class, method.name, method.descriptor);
        if let Some(b) = bci {
            s.push_str(&format!(" @{b}"));
        }
        s
    };
    let fail = |bci: Option<usize>, reason: String| BuildError {
        at: at(bci),
        reason,
    };
    let code = method
        .code()
        .ok_or_else(|| fail(None, "no Code attribute (native or abstract)".into()))?;
    let (mut params, ret) = parse_descriptor(&method.descriptor).map_err(|r| fail(None, r))?;
    if !method.is_static() {
        params.insert(0, Kind::Ref);
    }
    let mut e = Emitter::new(world, heap, Some(Site { class, method }));
    let uses = local_uses(&code.code).map_err(|r| fail(None, r))?;
    let (regs, saved) = if code.exception_table.is_empty() {
        let regs = register_locals(&code.code).map_err(|r| fail(None, r))?;
        let saved = LOCAL_REGS[..regs.len()].to_vec();
        (regs, saved)
    } else {
        (HashMap::new(), LOCAL_REGS.to_vec())
    };
    e.has_this = !method.is_static()
        && !stores(&code.code, 0)
            .map_err(|r| fail(None, r))?
            .contains(&0);
    prologue(&mut e, uses, &params, regs, &saved).map_err(|r| fail(None, r))?;
    let bytes: &[u8] = &code.code;
    // A synchronized method holds its monitor around the whole body.
    if method
        .access_flags
        .contains(cratonvm_reader::class_access_flags::MethodAccessFlags::SYNCHRONIZED)
    {
        let lock = if method.is_static() {
            let object = world
                .class_id(&class.this_class)
                .and_then(|(id, _)| e.heap.class_object(id))
                .ok_or_else(|| fail(None, "synchronized class without a Class object".into()))?;
            Lock::Class(object)
        } else {
            Lock::This
        };
        e.push_lock(lock).map_err(|r| fail(None, r))?;
        let (o, n, d) = classlib::MONITOR_ENTER;
        e.invoke_static(o, n, d).map_err(|r| fail(None, r))?;
        e.lock = Some(lock);
    }
    // A handler starts with just the exception on the operand stack.
    let mut handlers = HashSet::new();
    for x in &code.exception_table {
        let h = usize::from(x.handler_pc);
        handlers.insert(h);
        e.target_state.insert(h, vec![Kind::Ref]);
    }
    e.handlers = handlers;
    compile_code(&mut e, class, bytes, ret).map_err(|(at, r)| fail(Some(at), r))?;
    for x in &code.exception_table {
        let (class_id, span) = match x.catch_type {
            0 => (0, u32::MAX),
            index => {
                let c = class_ref(class, index).map_err(|r| fail(None, r))?;
                world.class_id(&c).ok_or_else(|| {
                    fail(
                        None,
                        format!("catch of {c}, a class outside the image (needs java.base)"),
                    )
                })?
            }
        };
        let target = *e
            .offsets
            .get(&usize::from(x.handler_pc))
            .ok_or_else(|| fail(None, "handler outside the code".into()))?;
        e.sink.handlers.push(Handler {
            start: u32::from(x.start_pc),
            end: u32::from(x.end_pc),
            // Cast: function bodies are far below 4 GiB.
            target: target as u32,
            class: class_id,
            span,
        });
    }
    // A synchronized method's exceptions release its monitor on the way
    // out: a catch-all handler, tried last, outside every bytecode range.
    if e.lock.is_some() {
        e.bci = bytes.len();
        e.lazy.clear();
        e.stack = vec![Kind::Ref];
        e.prov = vec![Prov::None];
        let target = e.sink.position();
        e.exit_lock().map_err(|r| fail(None, r))?;
        e.pop_rax(Kind::Ref).map_err(|r| fail(None, r))?;
        e.b(&[0x48, 0x89, 0xC7]); // mov rdi, rax
        e.call(RelocTarget::SubstrateSymbol(runtime::THROW));
        e.b(&[0x0F, 0x0B]); // ud2
        e.sink.handlers.push(Handler {
            start: 0,
            // Cast: bytecode is at most 65535 bytes.
            end: bytes.len() as u32,
            // Cast: function bodies are far below 4 GiB.
            target: target as u32,
            class: 0,
            span: u32::MAX,
        });
    }
    finish(e).map_err(|r| fail(None, r))
}

/// Compile bytecode `bytes` of a method of `class`; an error names its
/// bytecode index.
fn compile_code(
    e: &mut Emitter<'_>,
    class: &ClassFile,
    bytes: &[u8],
    ret: Option<Kind>,
) -> Result<(), (usize, String)> {
    let headers = loop_headers(bytes).map_err(|r| (0, r))?;
    let mut labels = branch_targets(bytes).map_err(|r| (0, r))?;
    labels.extend(&e.handlers);
    let loops = loops(bytes).map_err(|r| (0, r))?;
    let mut bci = 0;
    let mut reachable = true;
    while bci < bytes.len() {
        if !reachable {
            e.lazy.clear();
        }
        if labels.contains(&bci) {
            e.known_init.clear();
            if reachable {
                e.settle_for(bci);
            }
            // What holds on the forward ways here, less what a loop back to
            // here may change. A handler can be reached from anywhere.
            match e.target_news.remove(&bci) {
                Some(t) if reachable => e.news.retain(|l, c| t.get(l) == Some(c)),
                Some(t) => e.news = t,
                None if reachable => {}
                None => e.news.clear(),
            }
            if e.handlers.contains(&bci) {
                e.news.clear();
            }
            for &(_, end) in loops.iter().filter(|l| l.0 == bci) {
                for l in stores(&bytes[..end], bci).map_err(|r| (bci, r))? {
                    e.news.remove(&l);
                }
            }
        }
        e.held = 0;
        if let Some(state) = e.target_state.get(&bci) {
            if !reachable {
                e.stack = state.clone();
                e.prov = vec![Prov::None; state.len()];
                if !e.stack.is_empty() && !e.handlers.contains(&bci) {
                    e.lazy.push(Val::Reg(0));
                }
                reachable = true;
            } else {
                // Values merged from several paths lose their provenance.
                e.prov = vec![Prov::None; e.stack.len()];
            }
        } else if !reachable {
            if !labels.contains(&bci) {
                // No way leads here.
                bci += insn_len(bytes, bci).map_err(|r| (bci, r))?;
                continue;
            }
            // Only a later jump does (a loop that starts with its test):
            // compilers keep nothing on the operand stack across those.
            e.target_state.insert(bci, Vec::new());
            e.stack.clear();
            e.prov.clear();
            reachable = true;
        }
        e.offsets.insert(bci, e.sink.position());
        e.bci = bci;
        if headers.contains(&bci) {
            e.poll();
        }
        let next = bci + insn_len(bytes, bci).map_err(|r| (bci, r))?;
        let branch = matches!(bytes.get(next), Some(0x99..=0x9E)) && !labels.contains(&next);
        e.next_if = branch.then_some(next);
        let before = e.mark();
        let terminal = match instruction(e, class, bytes, bci, ret) {
            Ok(terminal) => terminal,
            Err(reason) => {
                // A library's gap is a throw when it gets there. An error in
                // the application's own code, also compiled in place here,
                // stops the build.
                if e.world.is_own(&class.this_class) || e.outer.len() != before.depth {
                    return Err((bci, reason));
                }
                e.reset(before);
                e.gap(class, bytes, bci, &reason)
                    .map_err(|_| (bci, reason))?;
                false
            }
        };
        // A taken-over branch is done: go on after it.
        let fused = branch && e.next_if.is_none();
        bci = if fused { next + 3 } else { next };
        reachable = !terminal;
    }
    Ok(())
}

/// For an instruction that names a class, field or method: how many operands
/// it takes, the kind of its result, and the class it needs.
fn stack_effect(
    class: &ClassFile,
    code: &[u8],
    bci: usize,
) -> Result<(usize, Option<Kind>, Option<String>), String> {
    let cp = &class.constant_pool;
    let index = || u16_at(code, bci + 1);
    let of_type = |desc: &str| parse_descriptor(&format!("(){desc}")).map(|d| d.1);
    Ok(match code[bci] {
        0x12..=0x14 => {
            let i = if code[bci] == 0x12 {
                u16::from(code[bci + 1])
            } else {
                index()?
            };
            let kind = match cp.get(i) {
                Some(ConstantPoolEntry::Integer(_) | ConstantPoolEntry::Float(_)) => Kind::Int,
                Some(ConstantPoolEntry::Long(_) | ConstantPoolEntry::Double(_)) => Kind::Long,
                _ => Kind::Ref,
            };
            (0, Some(kind), cp.get_class_name(i).map(str::to_string))
        }
        op @ 0xB2..=0xB5 => {
            let (owner, _, desc) = member_ref(class, index()?)?;
            let kind = of_type(&desc)?;
            match op {
                0xB2 => (0, kind, Some(owner)),
                0xB3 => (1, None, Some(owner)),
                0xB4 => (1, kind, Some(owner)),
                _ => (2, None, Some(owner)),
            }
        }
        op @ 0xB6..=0xB9 => {
            let (owner, _, desc) = member_ref(class, index()?)?;
            let (params, ret) = parse_descriptor(&desc)?;
            (params.len() + usize::from(op != 0xB8), ret, Some(owner))
        }
        0xBA => {
            let Some(ConstantPoolEntry::InvokeDynamic {
                name_and_type_index,
                ..
            }) = cp.get(index()?)
            else {
                return Err("not an invokedynamic".into());
            };
            let (_, desc) = cp
                .get_name_and_type(*name_and_type_index)
                .ok_or("bad name-and-type")?;
            let (params, ret) = parse_descriptor(&desc.to_string())?;
            (params.len(), ret, None)
        }
        0xBB => (0, Some(Kind::Ref), Some(class_ref(class, index()?)?)),
        0xBD | 0xC0 => (1, Some(Kind::Ref), Some(class_ref(class, index()?)?)),
        0xC1 => (1, Some(Kind::Int), Some(class_ref(class, index()?)?)),
        0xC5 => (usize::from(code[bci + 3]), Some(Kind::Ref), None),
        op => return Err(format!("opcode 0x{op:02x} has no fallback")),
    })
}

fn ldc(e: &mut Emitter<'_>, class: &ClassFile, index: u16) -> Result<(), String> {
    match class.constant_pool.get(index) {
        Some(ConstantPoolEntry::Integer(v)) => e.push_imm(i64::from(*v), Kind::Int),
        Some(ConstantPoolEntry::StringReference { string_index }) => {
            let s = class
                .constant_pool
                .get_utf8(*string_index)
                .ok_or("bad string constant")?;
            let off = e.heap.string(s.as_bytes());
            e.r(&[0x48, 0x8D, 0x05]); // lea rax, [rip + string]
            e.rel(RelocTarget::ImageHeapObject(off));
            e.push(Kind::Ref);
        }
        Some(ConstantPoolEntry::Long(v)) => e.push_imm(v.get(), Kind::Long),
        Some(ConstantPoolEntry::Float(v)) => e.push_imm(fp::f_slot(*v), Kind::Int),
        Some(ConstantPoolEntry::ClassReference { .. }) => {
            let name = class_ref(class, index)?;
            let object = e
                .world
                .constant_class_id(&name)
                .and_then(|id| e.heap.class_object(id))
                .ok_or_else(|| format!("class constant {name} is not in the image"))?;
            e.r(&[0x48, 0x8D, 0x05]); // lea rax, [rip + Class object]
            e.rel(RelocTarget::ImageHeapObject(object));
            e.push(Kind::Ref);
        }
        Some(ConstantPoolEntry::Double(v)) => e.push_imm(fp::d_slot(v.get()), Kind::Long),
        Some(other) => return Err(format!("ldc of {other:?} is not supported yet")),
        None => return Err(format!("bad constant #{index}")),
    }
    Ok(())
}

/// A compile-time field offset: images keep no field metadata to answer
/// `Unsafe.objectFieldOffset` at run time, so the forms java.base spells
/// with constants, `objectFieldOffset(C.class, "f")` and
/// `objectFieldOffset(C.class.getDeclaredField("f"))`, compile to the
/// offset.
enum Fold {
    /// This call yields the offset of `holder.field`.
    Offset(String, String),
    /// `objectFieldOffset(Field)` of a folded `getDeclaredField`: the
    /// offset is already on the stack.
    Pass,
}

const OFFSET_BY_NAME: (&str, &str, &str) = (
    "jdk/internal/misc/Unsafe",
    "objectFieldOffset",
    "(Ljava/lang/Class;Ljava/lang/String;)J",
);
const OFFSET_BY_FIELD: (&str, &str, &str) = (
    "jdk/internal/misc/Unsafe",
    "objectFieldOffset",
    "(Ljava/lang/reflect/Field;)J",
);
const DECLARED_FIELD: (&str, &str, &str) = (
    "java/lang/Class",
    "getDeclaredField",
    "(Ljava/lang/String;)Ljava/lang/reflect/Field;",
);

/// The class may also be in a local variable the method sets once, to that
/// constant (`Class<?> k = C.class; ... objectFieldOffset(k, "f")`).
///
/// shortcut: assumes no branch lands between the `ldc`s and the calls, as
/// javac emits them; a computed class or name still throws at run time.
fn fold_field_offset(
    class: &ClassFile,
    code: &[u8],
    bci: usize,
    owner: &str,
    name: &str,
    desc: &str,
) -> Option<Fold> {
    let call = (owner, name, desc);
    let invoke_at = |at: usize| -> Option<(String, String, String)> {
        (*code.get(at)? == 0xB6)
            .then(|| member_ref(class, u16_at(code, at + 1).ok()?).ok())
            .flatten()
    };
    let is = |m: Option<(String, String, String)>, want: (&str, &str, &str)| {
        m.is_some_and(|(o, n, d)| (o.as_str(), n.as_str(), d.as_str()) == want)
    };
    if call == OFFSET_BY_NAME {
        let (holder, field) = constants_before(class, code, bci)?;
        return Some(Fold::Offset(holder, field));
    }
    if call == DECLARED_FIELD && is(invoke_at(bci + 3), OFFSET_BY_FIELD) {
        let (holder, field) = constants_before(class, code, bci)?;
        return Some(Fold::Offset(holder, field));
    }
    if call == OFFSET_BY_FIELD && bci >= 3 && is(invoke_at(bci - 3), DECLARED_FIELD) {
        constants_before(class, code, bci - 3)?;
        return Some(Fold::Pass);
    }
    None
}

/// The field a `getDeclaredField` call names with constants, unless the call
/// folds away ([`fold_field_offset`]).
pub fn declared_field(
    class: &ClassFile,
    code: &[u8],
    bci: usize,
    call: (&str, &str, &str),
) -> Option<(String, String)> {
    let (owner, name, desc) = call;
    if call != DECLARED_FIELD || fold_field_offset(class, code, bci, owner, name, desc).is_some() {
        return None;
    }
    constants_before(class, code, bci)
}

/// The class and string an `ldc` pair ending at `end` loads.
fn constants_before(class: &ClassFile, code: &[u8], end: usize) -> Option<(String, String)> {
    let (name, at) = constant_before(code, end)?;
    let (holder, _) = constant_before(code, at)?;
    let Some(ConstantPoolEntry::StringReference { string_index }) = class.constant_pool.get(name?)
    else {
        return None;
    };
    let field = class.constant_pool.get_utf8(*string_index)?.to_string();
    let holder = class.constant_pool.get_class_name(holder?)?.to_string();
    Some((holder, field))
}

/// The constant the instruction before `end` loads, and where it starts: by
/// `ldc`, by `getstatic` (no constant: a primitive type's class), or from a
/// local variable set to one.
pub(crate) fn constant_before(code: &[u8], end: usize) -> Option<(Option<u16>, usize)> {
    let at = instruction_before(code, end)?;
    let local = match code[at] {
        0x12 => return Some((Some(u16::from(code[at + 1])), at)),
        0x13 => return Some((Some(u16_at(code, at + 1).ok()?), at)),
        0xB2 => return Some((None, at)),
        0x19 => code[at + 1],
        op @ 0x2A..=0x2D => op - 0x2A,
        _ => return None,
    };
    let (constant, _) = constant_before(code, store_before(code, local, at)?)?;
    Some((Some(constant?), at))
}

/// Where the instruction before the one at `end` starts.
fn instruction_before(code: &[u8], end: usize) -> Option<usize> {
    let mut at = 0;
    while at < end {
        let next = at + insn_len(code, at).ok()?;
        if next == end {
            return Some(at);
        }
        at = next;
    }
    None
}

/// Where the code before `end` sets `local`, if it does once.
fn store_before(code: &[u8], local: u8, end: usize) -> Option<usize> {
    let mut at = 0;
    let mut found = None;
    while at < end {
        let stores = match code[at] {
            op @ 0x4B..=0x4E => op - 0x4B == local,
            0x3A => code.get(at + 1) == Some(&local),
            0xC4 => return None,
            _ => false,
        };
        if stores && found.replace(at).is_some() {
            return None;
        }
        at += insn_len(code, at).ok()?;
    }
    found
}

fn class_ref(class: &ClassFile, index: u16) -> Result<String, String> {
    class
        .constant_pool
        .get_class_name(index)
        .map(str::to_string)
        .ok_or_else(|| format!("constant #{index} is not a class"))
}

fn switch(e: &mut Emitter<'_>, code: &[u8], bci: usize, table: bool) -> Result<(), String> {
    let at = switch_operands(bci);
    e.pop_rcx(Kind::Int)?;
    e.settle(); // the branches below keep ecx
    let default = branch_target(bci, i64::from(i32_at(code, at)?))?;
    let mut cases = Vec::new();
    if table {
        let (lo, hi) = (i32_at(code, at + 4)?, i32_at(code, at + 8)?);
        for (i, k) in (lo..=hi).enumerate() {
            cases.push((k, i32_at(code, at + 12 + 4 * i)?));
        }
    } else {
        let n = usize::try_from(i32_at(code, at + 4)?).map_err(|_| "bad lookupswitch")?;
        for i in 0..n {
            cases.push((
                i32_at(code, at + 8 + 8 * i)?,
                i32_at(code, at + 12 + 8 * i)?,
            ));
        }
    }
    for (k, off) in cases {
        e.raw(&[0x81, 0xF9]); // cmp ecx, imm32
        e.raw(&k.to_le_bytes());
        e.branch_to(Some(0x84), branch_target(bci, i64::from(off))?);
    }
    e.branch_to(None, default);
    Ok(())
}

/// Compile the instruction at `bci`; `true` when control does not fall through.
fn instruction(
    e: &mut Emitter<'_>,
    class: &ClassFile,
    code: &[u8],
    bci: usize,
    ret: Option<Kind>,
) -> Result<bool, String> {
    use Kind::{Int, Long, Ref};
    let (op, local) = local_operand(code, bci);
    let local = local.ok_or("truncated instruction");
    let u8_arg = || {
        code.get(bci + 1)
            .copied()
            .ok_or_else(|| "truncated instruction".to_string())
    };
    let cp_arg = || u16_at(code, bci + 1);
    match op {
        0x00 => {}
        0x01 => e.push_imm(0, Ref),
        0x02..=0x08 => e.push_imm(i64::from(op) - 3, Int),
        0x09 | 0x0A => e.push_imm(i64::from(op) - 9, Long),
        0x0B..=0x0D => e.push_imm(fp::f_slot(f32::from(op - 0x0B)), Int),
        0x0E | 0x0F => e.push_imm(fp::d_slot(f64::from(op - 0x0E)), Long),
        0x10 => e.push_imm(i64::from(u8_arg()? as i8), Int),
        0x11 => e.push_imm(i64::from(i16_at(code, bci + 1)?), Int),
        0x12 => ldc(e, class, u16::from(u8_arg()?))?,
        0x13 | 0x14 => ldc(e, class, cp_arg()?)?,
        0x15..=0x19 => {
            let k = match op {
                0x15 | 0x17 => Int,
                0x16 | 0x18 => Long,
                _ => Ref,
            };
            e.load_local(local?, k)?;
        }
        0x1A..=0x1D => e.load_local(usize::from(op - 0x1A), Int)?,
        0x1E..=0x21 => e.load_local(usize::from(op - 0x1E), Long)?,
        0x22..=0x25 => e.load_local(usize::from(op - 0x22), Int)?,
        0x26..=0x29 => e.load_local(usize::from(op - 0x26), Long)?,
        0x2A..=0x2D => e.load_local(usize::from(op - 0x2A), Ref)?,
        0x2E | 0x30 => e.array_load(Elem::Int)?,
        0x2F | 0x31 => e.array_load(Elem::Long)?,
        0x32 => e.array_load(Elem::Ref)?,
        0x33 => e.array_load(Elem::Byte)?,
        0x34 => e.array_load(Elem::Char)?,
        0x35 => e.array_load(Elem::Short)?,
        0x36..=0x3A => {
            let k = match op {
                0x36 | 0x38 => Int,
                0x37 | 0x39 => Long,
                _ => Ref,
            };
            e.store_local(local?, k)?;
        }
        0x3B..=0x3E => e.store_local(usize::from(op - 0x3B), Int)?,
        0x3F..=0x42 => e.store_local(usize::from(op - 0x3F), Long)?,
        0x43..=0x46 => e.store_local(usize::from(op - 0x43), Int)?,
        0x47..=0x4A => e.store_local(usize::from(op - 0x47), Long)?,
        0x4B..=0x4E => e.store_local(usize::from(op - 0x4B), Ref)?,
        0x4F | 0x51 => e.array_store(Elem::Int)?,
        0x50 | 0x52 => e.array_store(Elem::Long)?,
        // shortcut: no ArrayStoreException check (component types are not
        // recorded in array headers yet); covariant stores of the wrong type go through.
        0x53 => e.array_store(Elem::Ref)?,
        0x54 => e.array_store(Elem::Byte)?,
        0x55 => e.array_store(Elem::Char)?,
        0x56 => e.array_store(Elem::Short)?,
        0x57 => {
            e.pop(None, &[0x58])?;
        }
        0x58 => {
            // pop2: one long, or two category-1 values.
            if e.pop(None, &[0x58])?.0 != Long {
                e.pop(None, &[0x58])?;
            }
        }
        0x59 => {
            if e.top_kinds(1) == [Long] {
                return Err("dup of a long".into());
            }
            e.shuffle(1, &[0, 0])?;
        }
        0x5A => {
            if e.top_kinds(2).contains(&Long) {
                return Err("dup_x1 of a long".into());
            }
            e.shuffle(2, &[0, 1, 0])?;
        }
        0x5B => match e.top_kinds(3).as_slice() {
            [a, Long, ..] if *a != Long => e.shuffle(2, &[0, 1, 0])?,
            [a, b, c] if ![a, b, c].contains(&&Long) => e.shuffle(3, &[0, 2, 1, 0])?,
            _ => return Err("unsupported dup_x2 shape".into()),
        },
        0x5C => match e.top_kinds(2).as_slice() {
            [Long, ..] => e.shuffle(1, &[0, 0])?,
            [a, b] if *a != Long && *b != Long => e.shuffle(2, &[1, 0, 1, 0])?,
            _ => return Err("unsupported dup2 shape".into()),
        },
        0x5D => match e.top_kinds(3).as_slice() {
            [Long, b, ..] if *b != Long => e.shuffle(2, &[0, 1, 0])?,
            [a, b, c] if ![a, b, c].contains(&&Long) => e.shuffle(3, &[1, 0, 2, 1, 0])?,
            _ => return Err("unsupported dup2_x1 shape".into()),
        },
        // A long or two other values, below a long or two others.
        0x5E => match e.top_kinds(4).as_slice() {
            [Long, Long, ..] => e.shuffle(2, &[0, 1, 0])?,
            [Long, _, _, ..] => e.shuffle(3, &[0, 2, 1, 0])?,
            [_, _, Long, ..] => e.shuffle(3, &[1, 0, 2, 1, 0])?,
            [_, _, _, _] => e.shuffle(4, &[1, 0, 3, 2, 1, 0])?,
            _ => return Err("unsupported dup2_x2 shape".into()),
        },
        0x5F => {
            if e.top_kinds(2).contains(&Long) {
                return Err("swap of a long".into());
            }
            e.shuffle(2, &[0, 1])?;
        }
        0x60 => e.binop(Int, Int, &[0x01, 0xC8])?,
        0x61 => e.binop(Long, Long, &[0x48, 0x01, 0xC8])?,
        0x64 => e.binop(Int, Int, &[0x29, 0xC8])?,
        0x65 => e.binop(Long, Long, &[0x48, 0x29, 0xC8])?,
        0x68 => e.binop(Int, Int, &[0x0F, 0xAF, 0xC1])?,
        0x69 => e.binop(Long, Long, &[0x48, 0x0F, 0xAF, 0xC1])?,
        0x6C | 0x6D | 0x70 | 0x71 => e.div(if op & 1 == 0 { Int } else { Long }, op >= 0x70)?,
        0x62 | 0x63 | 0x66 | 0x67 | 0x6A | 0x6B | 0x6E | 0x6F => e.fp_arith(op)?,
        0x72 | 0x73 => {
            let k = fp_kind(op);
            e.fp_helper(fp::REM, op, &[k, k], k)?;
        }
        0x76 => {
            e.pop_rax(Int)?;
            e.r(&[0x35, 0x00, 0x00, 0x00, 0x80]); // xor eax, sign bit
            e.sext_eax();
            e.push(Int);
        }
        0x77 => {
            e.pop_rax(Long)?;
            e.r(&[0x48, 0x0F, 0xBA, 0xF8, 0x3F]); // btc rax, 63
            e.push(Long);
        }
        0x86 | 0x87 | 0x89..=0x90 => {
            // i2f i2d take an int, l2f l2d a long, f2i f2l f2d a float (int
            // slot), d2i d2l d2f a double (long slot).
            let from = if matches!(op, 0x89 | 0x8A | 0x8E..=0x90) {
                Long
            } else {
                Int
            };
            let to = if matches!(op, 0x87 | 0x8A | 0x8C | 0x8D | 0x8F) {
                Long
            } else {
                Int
            };
            e.fp_convert(op, from, to)?;
        }
        0x95..=0x98 => {
            let k = if op >= 0x97 { Long } else { Int };
            if let Some((cond, target)) = e.fuse(code)? {
                e.pop_rcx(k)?;
                e.pop_rax(k)?;
                e.fp_branch(op, cond, target);
                return Ok(false);
            }
            e.fp_helper(fp::COMPARE, op, &[k, k], Int)?;
        }
        0x74 | 0x75 => {
            let kind = if op == 0x74 { Int } else { Long };
            e.pop_rax(kind)?;
            e.r(if kind == Long {
                &[0x48, 0xF7, 0xD8]
            } else {
                &[0xF7, 0xD8]
            });
            if kind == Int {
                e.sext_eax();
            }
            e.push(kind);
        }
        // Shifts: count in cl; x86 masks it to 5 / 6 bits exactly as Java does.
        0x78 => e.binop(Int, Int, &[0xD3, 0xE0])?,
        0x79 => e.binop(Long, Int, &[0x48, 0xD3, 0xE0])?,
        0x7A => e.binop(Int, Int, &[0xD3, 0xF8])?,
        0x7B => e.binop(Long, Int, &[0x48, 0xD3, 0xF8])?,
        0x7C => e.binop(Int, Int, &[0xD3, 0xE8])?,
        0x7D => e.binop(Long, Int, &[0x48, 0xD3, 0xE8])?,
        0x7E => e.binop(Int, Int, &[0x21, 0xC8])?,
        0x7F => e.binop(Long, Long, &[0x48, 0x21, 0xC8])?,
        0x80 => e.binop(Int, Int, &[0x09, 0xC8])?,
        0x81 => e.binop(Long, Long, &[0x48, 0x09, 0xC8])?,
        0x82 => e.binop(Int, Int, &[0x31, 0xC8])?,
        0x83 => e.binop(Long, Long, &[0x48, 0x31, 0xC8])?,
        0x84 => {
            let inc = if code[bci] == 0xC4 {
                i32::from(i16_at(code, bci + 4)?)
            } else {
                i32::from(code.get(bci + 2).copied().ok_or("truncated instruction")? as i8)
            };
            e.increment(local?, inc)?;
        }
        0x85 => {
            e.pop_rax(Int)?;
            e.push(Long);
        }
        0x88 | 0x91 | 0x92 | 0x93 => {
            e.pop_rax(if op == 0x88 { Long } else { Int })?;
            match op {
                0x91 => e.r(&[0x0F, 0xBE, 0xC0]), // movsx eax, al
                0x92 => e.r(&[0x0F, 0xB7, 0xC0]), // movzx eax, ax
                0x93 => e.r(&[0x0F, 0xBF, 0xC0]), // movsx eax, ax
                _ => {}
            }
            e.sext_eax();
            e.push(Int);
        }
        0x94 => {
            e.compare(Long)?;
            if let Some((cond, target)) = e.fuse(code)? {
                let cc = [0x84, 0x85, 0x8C, 0x8D, 0x8F, 0x8E][cond];
                e.branch_to(Some(cc), target);
                return Ok(false);
            }
            e.r(&[0x0F, 0x9F, 0xC0, 0x0F, 0x9C, 0xC1]); // setg al; setl cl
            e.r(&[0x0F, 0xB6, 0xC0, 0x0F, 0xB6, 0xC9, 0x29, 0xC8]); // movzx; movzx; sub eax, ecx
            e.sext_eax();
            e.push(Int);
        }
        0x99..=0x9E | 0xC6 | 0xC7 => {
            let kind = if op >= 0xC6 { Ref } else { Int };
            e.pop_rax(kind)?;
            e.r(if kind == Ref {
                &[0x48, 0x85, 0xC0]
            } else {
                &[0x85, 0xC0]
            }); // test
            let cc = match op {
                0xC6 => 0x84,
                0xC7 => 0x85,
                _ => [0x84, 0x85, 0x8C, 0x8D, 0x8F, 0x8E][usize::from(op - 0x99)],
            };
            e.branch_to(
                Some(cc),
                branch_target(bci, i64::from(i16_at(code, bci + 1)?))?,
            );
        }
        0x9F..=0xA6 => {
            e.compare(if op >= 0xA5 { Ref } else { Int })?;
            let cc = [0x84, 0x85, 0x8C, 0x8D, 0x8F, 0x8E, 0x84, 0x85][usize::from(op - 0x9F)];
            e.branch_to(
                Some(cc),
                branch_target(bci, i64::from(i16_at(code, bci + 1)?))?,
            );
        }
        0xA7 => {
            e.branch_to(None, branch_target(bci, i64::from(i16_at(code, bci + 1)?))?);
            return Ok(true);
        }
        0xC8 => {
            e.branch_to(None, branch_target(bci, i64::from(i32_at(code, bci + 1)?))?);
            return Ok(true);
        }
        0xAA | 0xAB => {
            switch(e, code, bci, op == 0xAA)?;
            return Ok(true);
        }
        0xAC..=0xB0 => {
            let k = match op {
                0xAC | 0xAE => Int,
                0xAD | 0xAF => Long,
                _ => Ref,
            };
            if ret != Some(k) {
                return Err(format!("return kind {k:?} in a method returning {ret:?}"));
            }
            if e.inlined.is_some() {
                return e.inline_return(Some(k)).map(|()| true);
            }
            e.exit_lock()?;
            e.pop_rax(k)?;
            e.leave();
            return Ok(true);
        }
        0xB1 => {
            if e.inlined.is_some() {
                return e.inline_return(None).map(|()| true);
            }
            e.exit_lock()?;
            e.leave();
            return Ok(true);
        }
        0xB2 | 0xB3 => {
            let (owner, name, _) = member_ref(class, cp_arg()?)?;
            e.static_access(&owner, &name, op == 0xB3)?;
        }
        0xB4 | 0xB5 => {
            let (owner, name, _) = member_ref(class, cp_arg()?)?;
            if op == 0xB4 {
                e.get_field(&owner, &name)?;
            } else {
                e.put_field(&owner, &name)?;
            }
        }
        0xB6 | 0xB9 => {
            let (owner, name, desc) = member_ref(class, cp_arg()?)?;
            if let Some(c) = ensured_class(class, code, bci, (&owner, &name)) {
                // Drop the Class and the Unsafe receiver.
                e.pop(None, &[0x58])?;
                e.pop(None, &[0x58])?;
                return e.ensure_init(&c).map(|()| false);
            }
            match fold_field_offset(class, code, bci, &owner, &name, &desc) {
                Some(Fold::Offset(holder, field)) => {
                    // The receiver and both constants are dropped unused.
                    let dropped = if name == "getDeclaredField" { 2 } else { 3 };
                    for _ in 0..dropped {
                        e.pop(None, &[0x58])?;
                    }
                    let (off, _) = e.world.field(&holder, &field)?;
                    e.push_imm(i64::from(off), Long);
                }
                Some(Fold::Pass) => {
                    // The folded getDeclaredField left the offset; drop the
                    // Unsafe receiver under it.
                    e.pop(Some(Long), &[0x58])?; // pop rax: the offset
                    e.pop(None, &[0x59])?; // pop rcx: the receiver
                    e.push(Long);
                }
                None => e.invoke_virtual(&owner, &name, &desc)?,
            }
        }
        0xB7 => {
            let (owner, name, desc) = member_ref(class, cp_arg()?)?;
            e.invoke_special(&owner, &name, &desc)?;
        }
        0xB8 => {
            let (owner, name, desc) = member_ref(class, cp_arg()?)?;
            if let Some(c) = ensured_class(class, code, bci, (&owner, &name)) {
                e.pop(None, &[0x58])?; // the Class
                return e.ensure_init(&c).map(|()| false);
            }
            match crate::world::full_format(e.world, &class.this_class, (&owner, &name, &desc)) {
                Some((name, desc)) => e.invoke_static(classlib::FULL_FORMAT, name, desc)?,
                None => e.invoke_static(&owner, &name, &desc)?,
            }
        }
        0xBA => {
            let index = cp_arg()?;
            match e.world.lambda_site(&class.this_class, index) {
                Some(i) => e.new_lambda(i)?,
                None => match indy(class, index, String::new())? {
                    Indy::Concat { kinds, recipe } => e.concat(&kinds, &recipe)?,
                    Indy::Record {
                        method,
                        class,
                        fields,
                    } => e.record_method(&method, &class, &fields)?,
                    Indy::Switch(_) => {
                        let (name, desc) = crate::proxy::SELECT;
                        let made = crate::world::switch_class(&class.this_class, index);
                        e.invoke_static(&made, name, desc)?;
                    }
                    Indy::Lambda(_) => {
                        return Err("lambda site missing from the closed world".into())
                    }
                },
            }
        }
        0xBB => e.new_object(&class_ref(class, cp_arg()?)?)?,
        0xBC => e.new_array(primitive_array_id(u8_arg()?).ok_or("bad newarray type")?)?,
        0xBD => {
            let c = class_ref(class, cp_arg()?)?;
            let desc = if c.starts_with('[') {
                format!("[{c}")
            } else {
                format!("[L{c};")
            };
            let id = e
                .world
                .array_id(&desc)
                .ok_or_else(|| format!("array class {desc} is not in the image"))?;
            e.new_array(id)?;
        }
        0xC5 => {
            let dims = usize::from(*code.get(bci + 3).ok_or("truncated instruction")?);
            e.new_multi_array(&class_ref(class, cp_arg()?)?, dims)?;
        }
        0xBE => {
            let array = e.pop_rax(Ref)?;
            e.null_check(
                0,
                format!("Cannot read the array length{}", array.because()),
            );
            e.r(&[0x8B, 0x40, ARRAY_LEN_OFFSET as u8]); // mov eax, [rax + len]
            e.push(Int);
        }
        0xC0 => e.check_cast(&class_ref(class, cp_arg()?)?)?,
        0xC1 => e.instance_of(&class_ref(class, cp_arg()?)?)?,
        0xC2 | 0xC3 => {
            let p = e.pop_rax(Ref)?;
            let verb = if op == 0xC2 { "enter" } else { "exit" };
            e.null_check(
                0,
                format!("Cannot {verb} synchronized block{}", p.because()),
            );
            e.push(Ref);
            let (o, n, d) = if op == 0xC2 {
                classlib::MONITOR_ENTER
            } else {
                classlib::MONITOR_EXIT
            };
            e.invoke_static(o, n, d)?;
        }
        0xBF => {
            let p = e.pop_rax(Ref)?;
            e.null_check(0, format!("Cannot throw exception{}", p.because()));
            e.b(&[0x48, 0x89, 0xC7]); // mov rdi, rax
            e.call(RelocTarget::SubstrateSymbol(runtime::THROW));
            e.b(&[0x0F, 0x0B]); // ud2
            return Ok(true);
        }
        _ => return Err(format!("opcode 0x{op:02x} is not supported yet")),
    }
    Ok(false)
}

#[cfg(test)]
mod tests;
