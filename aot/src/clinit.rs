// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Build-time class initialization (`InitPolicy::BuildTime`) and the
//! writable image heap it produces.
//!
//! Every class with a `<clinit>` is tried once, as a transaction: its
//! initialization (superclass first, then `<clinit>`, plus every class that
//! initialization triggers) is evaluated against the sealed world. A class's
//! initialization is kept only if running it at build time is
//! indistinguishable from running it at its run-time trigger point, however
//! late that comes, which holds when it:
//!
//! - performs no I/O or other native call, throws nothing, and finishes
//!   within a step and depth budget;
//! - reads and writes only its own state: its own statics and the objects
//!   its own `<clinit>` allocated. Nothing else can touch that state before
//!   the trigger. It may also read `final` statics of classes already
//!   initialized and anything immutable (strings, array lengths, class
//!   identity). Everything else (another class's mutable statics, another
//!   class's objects) may have changed by the time the trigger comes.
//!
//! Anything else rolls the whole transaction back and its classes keep their
//! lazy, compiled initialization (`InitPolicy::RunTime`); a class rolled
//! back only because of another still gets its own transaction. Classes
//! named by `--initialize-at-run-time` are never initialized here.
//!
//! The snapshot is the static block (references relocated) plus every
//! object reachable from it: strings go to the read-only heap (literals
//! shared with compiled `ldc`), other objects to `.craton.heap.rw`, where
//! they never move and the collector scans them as roots.

use std::collections::{BTreeSet, HashMap};

use cratonvm_jit_api::reloc::{CodeSink, ImageObjectOffset, RelocTarget};
use cratonvm_reader::constant_pool::ConstantPoolEntry;
use cratonvm_reader::ClassFile;
use cratonvm_substrate::layout::{
    array_shift, primitive_array_id, HEADER_BYTES, REF_ARRAY_ID, STRING_ID,
};
use cratonvm_substrate::{fp, natives, runtime};

use crate::codegen::RecordingSink;
use crate::compile::{parse_descriptor, Heap, Kind};
use crate::insn::{insn_len, switch_operands};
use crate::world::{indy, member_ref, Body, Indy, World, CLASS};

/// `Object.cvmClassOf`, the native behind `getClass`.
const OBJECT_CLASS_OF: (&str, &str) = ("java/lang/Object", "cvmClassOf");

/// The native behind `Float.floatToRawIntBits` and friends.
const SAME_BITS: &str = "cvm_rt_same_bits";

/// Instructions one class's initialization may execute at build time.
const STEP_BUDGET: u64 = 5_000_000;
/// Nested calls one initialization may make at build time.
const DEPTH_BUDGET: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum V {
    Int(i32),
    Long(i64),
    Null,
    Ref(usize),
}

impl V {
    fn zero(kind: Kind) -> V {
        match kind {
            Kind::Int => V::Int(0),
            Kind::Long => V::Long(0),
            Kind::Ref => V::Null,
        }
    }
}

#[derive(Debug, Clone)]
enum Obj {
    Instance {
        class: String,
        id: u32,
        fields: Vec<V>,
    },
    Array {
        id: u32,
        elems: Vec<V>,
    },
    Str {
        bytes: Vec<u8>,
        literal: bool,
    },
    /// The image's `Class` object of class id `id` (one per id).
    Class {
        id: u32,
    },
}

#[derive(Debug, Clone)]
struct Cell {
    obj: Obj,
    /// The class whose initialization allocated it; `None` for literals.
    owner: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    InProgress,
    Done,
}

/// Why a class stays run-time initialized.
type Abort = String;

#[derive(Clone, Default)]
struct Machine {
    objs: Vec<Cell>,
    /// Static slot values by block offset.
    statics: HashMap<u32, V>,
    state: HashMap<String, State>,
    literals: HashMap<Vec<u8>, usize>,
    class_objects: HashMap<u32, usize>,
}

struct Eval<'w> {
    world: &'w World,
    run_time: &'w [String],
    m: Machine,
    /// Classes whose `<clinit>` is running, innermost last.
    context: Vec<String>,
    steps: u64,
    depth: usize,
}

/// Outcome of build-time initialization.
pub struct Snapshot {
    /// Classes initialized at build time.
    pub initialized: BTreeSet<String>,
    /// Why each other class with a `<clinit>` stays run-time initialized.
    pub run_time: Vec<(String, String)>,
    /// The static-field block, `RelocTarget::StaticField` addressed.
    pub statics: RecordingSink,
    /// Writable image objects, `RelocTarget::ImageWritableObject` addressed.
    pub objects: RecordingSink,
}

/// Whether `class` matches a `--initialize-at-run-time` entry: a class
/// name or a package prefix, dotted or internal.
fn forced_run_time(run_time: &[String], class: &str) -> bool {
    let dotted = class.replace('/', ".");
    run_time.iter().any(|r| {
        let r = r.replace('/', ".");
        dotted == r || dotted.starts_with(&format!("{r}."))
    })
}

/// Try every class with a `<clinit>`, keep the ones whose initialization is
/// unobservable, and lay out the resulting heap.
pub fn initialize(world: &World, heap: &mut Heap, run_time: &[String]) -> Snapshot {
    let mut statics = HashMap::new();
    for (off, kind) in world.static_slots() {
        let at = off as usize;
        let mut raw = [0u8; 8];
        raw.copy_from_slice(&world.statics_init[at..at + 8]);
        let v = i64::from_le_bytes(raw);
        statics.insert(
            off,
            match kind {
                // Cast: an int constant was stored sign-extended.
                Kind::Int => V::Int(v as i32),
                Kind::Long => V::Long(v),
                Kind::Ref => V::Null,
            },
        );
    }
    let mut e = Eval {
        world,
        run_time,
        m: Machine {
            statics,
            ..Machine::default()
        },
        context: Vec::new(),
        steps: 0,
        depth: 0,
    };
    let mut skipped = Vec::new();
    for body in &world.bodies {
        let Body::ClassInit(class) = body else {
            continue;
        };
        if e.m.state.contains_key(class) {
            continue;
        }
        let saved = e.m.clone();
        e.context.clear();
        e.steps = 0;
        e.depth = 0;
        if let Err(why) = e.init(class) {
            e.m = saved;
            skipped.push((class.clone(), why));
        }
    }
    let initialized =
        e.m.state
            .iter()
            .filter(|(_, s)| **s == State::Done)
            .map(|(c, _)| c.clone())
            .collect();
    let (statics, objects) = e.m.lay_out(world, heap);
    Snapshot {
        initialized,
        run_time: skipped,
        statics,
        objects,
    }
}

fn i16_at(code: &[u8], at: usize) -> Result<i64, Abort> {
    code.get(at..at + 2)
        .map(|b| i64::from(i16::from_be_bytes([b[0], b[1]])))
        .ok_or_else(|| "truncated instruction".into())
}

fn i32_at(code: &[u8], at: usize) -> Result<i32, Abort> {
    code.get(at..at + 4)
        .map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| "truncated instruction".into())
}

fn u16_at(code: &[u8], at: usize) -> Result<u16, Abort> {
    code.get(at..at + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(|| "truncated instruction".into())
}

fn target(bci: usize, off: i64) -> Result<usize, Abort> {
    usize::try_from(bci as i64 + off).map_err(|_| "branch before method start".into())
}

/// One interpreted activation.
struct Frame {
    locals: Vec<V>,
    stack: Vec<V>,
}

impl Frame {
    fn pop(&mut self) -> Result<V, Abort> {
        self.stack
            .pop()
            .ok_or_else(|| "operand stack underflow".into())
    }

    fn int(&mut self) -> Result<i32, Abort> {
        match self.pop()? {
            V::Int(v) => Ok(v),
            v => Err(format!("expected int, found {v:?}")),
        }
    }

    fn long(&mut self) -> Result<i64, Abort> {
        match self.pop()? {
            V::Long(v) => Ok(v),
            v => Err(format!("expected long, found {v:?}")),
        }
    }

    fn is_wide(&self, depth: usize) -> bool {
        matches!(
            self.stack.get(self.stack.len().wrapping_sub(depth + 1)),
            Some(V::Long(_))
        )
    }
}

impl Eval<'_> {
    fn obj(&self, v: V, what: &str) -> Result<usize, Abort> {
        match v {
            V::Ref(i) => Ok(i),
            V::Null => Err(format!("{what} on null")),
            v => Err(format!("{what} on {v:?}")),
        }
    }

    /// An object the running initialization may read or write the
    /// contents of: one its own `<clinit>` allocated.
    fn own(&self, i: usize, what: &str) -> Result<usize, Abort> {
        let owner = self.m.objs[i].owner.as_ref();
        if owner.is_some() && owner == self.context.last() {
            Ok(i)
        } else {
            Err(format!(
                "{what} of an object another class's initialization created"
            ))
        }
    }

    fn alloc(&mut self, obj: Obj) -> V {
        let owner = self.context.last().cloned();
        self.m.objs.push(Cell { obj, owner });
        V::Ref(self.m.objs.len() - 1)
    }

    /// The `Class` object of class id `id`, shared like a literal.
    fn class_object(&mut self, id: u32) -> V {
        if let Some(&i) = self.m.class_objects.get(&id) {
            return V::Ref(i);
        }
        let v = self.alloc(Obj::Class { id });
        if let V::Ref(i) = v {
            self.m.objs[i].owner = None;
            self.m.class_objects.insert(id, i);
        }
        v
    }

    /// Class id of the object `v` refers to.
    fn class_id_of(&self, v: usize) -> Result<u32, Abort> {
        Ok(match &self.m.objs[v].obj {
            Obj::Instance { id, .. } | Obj::Array { id, .. } => *id,
            Obj::Str { .. } => STRING_ID,
            Obj::Class { .. } => self.world.class_id(CLASS).ok_or("no Class id")?.0,
        })
    }

    fn literal(&mut self, bytes: &[u8]) -> V {
        if let Some(&i) = self.m.literals.get(bytes) {
            return V::Ref(i);
        }
        let v = self.alloc(Obj::Str {
            bytes: bytes.to_vec(),
            literal: true,
        });
        if let V::Ref(i) = v {
            // Literals are immutable and shared by every class.
            self.m.objs[i].owner = None;
            self.m.literals.insert(bytes.to_vec(), i);
        }
        v
    }

    /// JVMS 5.5 initialization of `class` inside the current transaction.
    fn init(&mut self, class: &str) -> Result<(), Abort> {
        if !self.world.has_init(class) || self.m.state.contains_key(class) {
            return Ok(());
        }
        if forced_run_time(self.run_time, class) {
            return Err(format!(
                "{} is initialized at run time (--initialize-at-run-time)",
                class.replace('/', ".")
            ));
        }
        self.m.state.insert(class.to_string(), State::InProgress);
        let cf = self
            .world
            .class(class)
            .ok_or_else(|| format!("{class} vanished"))?
            .clone();
        if let Some(sup) = cf.super_class.as_deref() {
            self.init(sup)?;
        }
        if cf.find_method("<clinit>", "()V").is_some() {
            self.context.push(class.to_string());
            let ran = self.invoke(class, "<clinit>", "()V", Vec::new());
            self.context.pop();
            ran?;
        }
        self.m.state.insert(class.to_string(), State::Done);
        Ok(())
    }

    fn invoke(
        &mut self,
        class: &str,
        name: &str,
        desc: &str,
        args: Vec<V>,
    ) -> Result<Option<V>, Abort> {
        if self.depth >= DEPTH_BUDGET {
            return Err("call depth budget exceeded".into());
        }
        let cf = self
            .world
            .class(class)
            .ok_or_else(|| format!("{class} is outside the image"))?
            .clone();
        let method = cf
            .find_method(name, desc)
            .ok_or_else(|| format!("no method {class}.{name}{desc}"))?;
        let code = method
            .code()
            .ok_or_else(|| format!("{class}.{name}{desc} has no code"))?;
        if !code.exception_table.is_empty() {
            return Err("exception handlers".into());
        }
        let mut locals = vec![V::Null; usize::from(code.max_locals)];
        let mut at = 0;
        for a in args {
            *locals.get_mut(at).ok_or("too many arguments")? = a;
            at += if matches!(a, V::Long(_)) { 2 } else { 1 };
        }
        let mut f = Frame {
            locals,
            stack: Vec::new(),
        };
        self.depth += 1;
        let result = self.run(&cf, &code.code, &mut f);
        self.depth -= 1;
        result
    }

    fn pop_args(f: &mut Frame, n: usize) -> Result<Vec<V>, Abort> {
        if f.stack.len() < n {
            return Err("operand stack underflow".into());
        }
        Ok(f.stack.split_off(f.stack.len() - n))
    }

    fn call_static(
        &mut self,
        f: &mut Frame,
        owner: &str,
        name: &str,
        desc: &str,
    ) -> Result<(), Abort> {
        if natives::native_id(owner, name, desc)
            .is_some_and(|i| natives::NATIVES[i as usize].symbol == SAME_BITS)
        {
            // Float and double values are already their bits.
            return Ok(());
        }
        if (owner, name) == (OBJECT_CLASS_OF.0, OBJECT_CLASS_OF.1) {
            let o = f.pop()?;
            let o = self.obj(o, "getClass()")?;
            let id = self.class_id_of(o)?;
            let class = self.class_object(id);
            f.stack.push(class);
            return Ok(());
        }
        let decl = self.world.resolve_static(owner, name, desc)?;
        if self.world.static_call_inits(&decl) {
            self.init(&decl)?;
        }
        let n = parse_descriptor(desc)?.0.len();
        let args = Self::pop_args(f, n)?;
        f.stack.extend(self.invoke(&decl, name, desc, args)?);
        Ok(())
    }

    fn call_special(
        &mut self,
        f: &mut Frame,
        owner: &str,
        name: &str,
        desc: &str,
    ) -> Result<(), Abort> {
        let n = parse_descriptor(desc)?.0.len();
        let args = Self::pop_args(f, n + 1)?;
        self.obj(args[0], "invokespecial")?;
        if let Some((decl, name, desc)) = self.world.resolve_special(owner, name, desc)? {
            f.stack.extend(self.invoke(&decl, &name, &desc, args)?);
        }
        Ok(())
    }

    fn call_virtual(
        &mut self,
        f: &mut Frame,
        owner: &str,
        name: &str,
        desc: &str,
    ) -> Result<(), Abort> {
        match (owner, name, desc) {
            ("jdk/internal/misc/Unsafe", "objectFieldOffset", "(Ljava/lang/reflect/Field;)J") => {
                let args = Self::pop_args(f, 2)?;
                f.stack.push(args[1]);
                return Ok(());
            }
            ("jdk/internal/misc/Unsafe", "objectFieldOffset", _) => return self.field_offset(f),
            // shortcut: the Field of `getDeclaredField` is its offset, which
            // only `objectFieldOffset(Field)` above consumes (Random's
            // seed); model Field objects if other build-time uses appear.
            ("java/lang/Class", "getDeclaredField", _) => {
                let at = f.stack.len().checked_sub(2).ok_or("stack underflow")?;
                f.stack.insert(at, V::Null);
                return self.field_offset(f);
            }
            _ => {}
        }
        if natives::native_id(owner, name, desc).is_some() {
            return Err(format!("native call {owner}.{name}"));
        }
        let n = parse_descriptor(desc)?.0.len();
        let args = Self::pop_args(f, n + 1)?;
        let recv = self.obj(args[0], &format!("{name}()"))?;
        let class = match &self.m.objs[recv].obj {
            Obj::Instance { class, .. } => class.clone(),
            Obj::Class { .. } => CLASS.to_string(),
            _ => return Err(format!("{owner}.{name} on a JDK object")),
        };
        let private = self
            .world
            .class(owner)
            .and_then(|c| c.find_method(name, desc))
            .is_some_and(|m| {
                m.access_flags
                    .contains(cratonvm_reader::class_access_flags::MethodAccessFlags::PRIVATE)
            });
        let body = if private {
            Body::Java((owner.into(), name.into(), desc.into()))
        } else {
            self.world.select(&class, name, desc)?
        };
        match body {
            Body::Java((decl, name, desc)) => {
                f.stack.extend(self.invoke(&decl, &name, &desc, args)?);
                Ok(())
            }
            _ => Err("lambda call".into()),
        }
    }

    fn static_field(&mut self, owner: &str, name: &str, put: bool) -> Result<u32, Abort> {
        let (off, _, decl) = self.world.static_field(owner, name)?;
        self.init(&decl)?;
        let ours = self.context.last() == Some(&decl);
        // A final static is fixed once its class is initialized (or, with no
        // `<clinit>`, from the start).
        let fixed = self.world.static_is_final(&decl, name)
            && self.m.state.get(&decl) != Some(&State::InProgress);
        if !ours && (put || !fixed) {
            return Err(format!(
                "{} {}.{name}, state another class owns",
                if put { "writes" } else { "reads" },
                decl.replace('/', ".")
            ));
        }
        Ok(off)
    }

    fn field_slot(&self, owner: &str, name: &str) -> Result<usize, Abort> {
        let (off, _) = self.world.field(owner, name)?;
        Ok(((off - HEADER_BYTES) / 8) as usize)
    }

    fn new_array(&mut self, f: &mut Frame, id: u32) -> Result<(), Abort> {
        let n = f.int()?;
        let n = usize::try_from(n).map_err(|_| "negative array size".to_string())?;
        let zero = self.zero_element(id);
        if n > 1 << 24 {
            return Err("array too large for the image".into());
        }
        let v = self.alloc(Obj::Array {
            id,
            elems: vec![zero; n],
        });
        f.stack.push(v);
        Ok(())
    }

    /// Nested arrays for `counts` and their class ids `ids` (outermost
    /// first).
    fn multi_array(&mut self, counts: &[usize], ids: &[u32]) -> Result<V, Abort> {
        let (&n, rest) = counts
            .split_first()
            .ok_or("multianewarray of no dimensions")?;
        if n > 1 << 24 {
            return Err("array too large for the image".into());
        }
        let id = ids[0];
        let elems = if rest.is_empty() {
            vec![self.zero_element(id); n]
        } else {
            let mut elems = Vec::with_capacity(n);
            for _ in 0..n {
                elems.push(self.multi_array(rest, &ids[1..])?);
            }
            elems
        };
        Ok(self.alloc(Obj::Array { id, elems }))
    }

    /// `Unsafe.objectFieldOffset(Class, String)` at build time: the
    /// field's slot in the image layout.
    fn field_offset(&mut self, f: &mut Frame) -> Result<(), Abort> {
        let args = Self::pop_args(f, 3)?;
        let class = match args[1] {
            V::Ref(i) => match &self.m.objs[i].obj {
                Obj::Class { id } => self
                    .world
                    .class_names
                    .get(*id as usize)
                    .ok_or("unknown class id")?
                    .replace('.', "/"),
                _ => return Err("objectFieldOffset of a non-class".into()),
            },
            _ => return Err("objectFieldOffset of null".into()),
        };
        let name = match args[2] {
            V::Ref(i) => match &self.m.objs[i].obj {
                Obj::Str { bytes, .. } => String::from_utf8_lossy(bytes).into_owned(),
                _ => return Err("objectFieldOffset by a non-literal name".into()),
            },
            _ => return Err("objectFieldOffset of a null name".into()),
        };
        let (off, _) = self.world.field(&class, &name)?;
        f.stack.push(V::Long(i64::from(off)));
        Ok(())
    }

    /// The default element of an array of class id `id`.
    fn zero_element(&self, id: u32) -> V {
        if self.world.is_ref_array_id(id) {
            V::Null
        } else if array_shift(id) == Some(3) {
            V::Long(0)
        } else {
            V::Int(0)
        }
    }

    /// `(array, index)` for an element access, bounds-checked.
    fn element(&self, f: &mut Frame) -> Result<(usize, usize), Abort> {
        let index = f.int()?;
        let a = f.pop()?;
        let a = self.own(self.obj(a, "array access")?, "elements")?;
        let Obj::Array { elems, .. } = &self.m.objs[a].obj else {
            return Err("element access on a non-array".into());
        };
        let i = usize::try_from(index)
            .ok()
            .filter(|&i| i < elems.len())
            .ok_or("index out of bounds")?;
        Ok((a, i))
    }

    fn array_store(&mut self, f: &mut Frame, narrow: fn(i32) -> i32) -> Result<(), Abort> {
        let v = f.pop()?;
        let (a, i) = self.element(f)?;
        let v = match v {
            V::Int(x) => V::Int(narrow(x)),
            v => v,
        };
        if let Obj::Array { elems, .. } = &mut self.m.objs[a].obj {
            elems[i] = v;
        }
        Ok(())
    }

    fn array_load(&mut self, f: &mut Frame, widen: fn(i32) -> i32) -> Result<(), Abort> {
        let (a, i) = self.element(f)?;
        let Obj::Array { elems, .. } = &self.m.objs[a].obj else {
            unreachable!("element() checked the array");
        };
        f.stack.push(match elems[i] {
            V::Int(x) => V::Int(widen(x)),
            v => v,
        });
        Ok(())
    }

    /// Whether non-null `v` is an instance of `target`.
    fn is_instance(&self, v: usize, target: &str) -> Result<bool, Abort> {
        if target == "java/lang/Object" {
            return Ok(true);
        }
        match &self.m.objs[v].obj {
            Obj::Str { .. } => Ok(target == "java/lang/String"),
            Obj::Class { .. } => Ok(target == CLASS),
            Obj::Array { id, .. } => {
                let desc = self
                    .world
                    .array_desc(*id)
                    .ok_or("array of an unknown class")?;
                Ok(self.world.type_assignable(&desc, target))
            }
            Obj::Instance { class, .. } => {
                if target.starts_with('[') || target == "java/lang/String" {
                    return Ok(false);
                }
                if self.world.class(target).is_none() {
                    return Err(format!("type test against JDK type {target}"));
                }
                Ok(self.world.is_subtype(class, target))
            }
        }
    }

    fn concat(&mut self, f: &mut Frame, kinds: &[u8], recipe: &[u8]) -> Result<(), Abort> {
        let args = Self::pop_args(f, kinds.len())?;
        let mut texts = Vec::new();
        for (&k, v) in kinds.iter().zip(args) {
            texts.push(match (k, v) {
                (b'S', V::Null) => b"null".to_vec(),
                (b'S', V::Ref(i)) => match &self.m.objs[i].obj {
                    Obj::Str { bytes, .. } => bytes.clone(),
                    _ => return Err("concatenation of a non-string".into()),
                },
                // Cast: the slot bits compiled code would hold.
                // The JDK formats these; leave such classes to run time.
                (b'F' | b'D' | b'O', _) => return Err("concatenation the JDK formats".into()),
                (k, V::Int(x)) => runtime::primitive_text(k, i64::from(x) as u64),
                (k, V::Long(x)) => runtime::primitive_text(k, x as u64),
                _ => return Err("bad concatenation argument".into()),
            });
        }
        let v = self.alloc(Obj::Str {
            bytes: runtime::splice(recipe, &texts),
            literal: false,
        });
        f.stack.push(v);
        Ok(())
    }

    /// A floating-point arithmetic, conversion or comparison opcode, on
    /// the same bit-level semantics compiled code calls ([`fp`]).
    fn fp_op(&mut self, f: &mut Frame, op: u8) -> Result<(), Abort> {
        // Float operands and results are int slots, doubles long slots.
        let double_in = matches!(op, 0x63 | 0x67 | 0x6B | 0x6F | 0x73 | 0x77 | 0x89 | 0x8A)
            || matches!(op, 0x8E..=0x90 | 0x97 | 0x98);
        let operand = |f: &mut Frame| -> Result<i64, Abort> {
            Ok(if double_in {
                f.long()?
            } else {
                i64::from(f.int()?)
            })
        };
        let (r, long_out) = match op {
            0x62..=0x73 => {
                let (b, a) = (operand(f)?, operand(f)?);
                (fp::arith(op, a, b), double_in)
            }
            0x76 | 0x77 => (Some(fp::neg(op, operand(f)?)), double_in),
            0x95..=0x98 => {
                let (b, a) = (operand(f)?, operand(f)?);
                (fp::compare(op, a, b), false)
            }
            _ => (
                fp::convert(op, operand(f)?),
                matches!(op, 0x87 | 0x8A | 0x8C | 0x8D | 0x8F),
            ),
        };
        let r = r.ok_or("bad floating-point opcode")?;
        // Cast: an int slot's low 32 bits are the int.
        f.stack.push(if long_out {
            V::Long(r)
        } else {
            V::Int(r as i32)
        });
        Ok(())
    }

    fn run(&mut self, cf: &ClassFile, code: &[u8], f: &mut Frame) -> Result<Option<V>, Abort> {
        let mut bci = 0;
        loop {
            self.steps += 1;
            if self.steps > STEP_BUDGET {
                return Err("step budget exceeded".into());
            }
            let op = *code.get(bci).ok_or("fell off the end of the code")?;
            let len = insn_len(code, bci)?;
            let u8_arg = || {
                code.get(bci + 1)
                    .map(|&b| usize::from(b))
                    .ok_or("truncated")
            };
            let cp = || u16_at(code, bci + 1);
            let mut next = bci + len;
            match op {
                0x00 => {}
                0x01 => f.stack.push(V::Null),
                0x02..=0x08 => f.stack.push(V::Int(i32::from(op) - 3)),
                0x09 | 0x0A => f.stack.push(V::Long(i64::from(op) - 9)),
                // Cast: a float slot's bits fit an int.
                0x0B..=0x0D => f
                    .stack
                    .push(V::Int(fp::f_slot(f32::from(op - 0x0B)) as i32)),
                0x0E | 0x0F => f.stack.push(V::Long(fp::d_slot(f64::from(op - 0x0E)))),
                0x10 => f.stack.push(V::Int(i32::from(code[bci + 1] as i8))),
                0x11 => f.stack.push(V::Int(i16_at(code, bci + 1)? as i32)),
                0x12..=0x14 => {
                    let index = if op == 0x12 { u8_arg()? as u16 } else { cp()? };
                    let v = match cf.constant_pool.get(index) {
                        Some(ConstantPoolEntry::Integer(v)) => V::Int(*v),
                        Some(ConstantPoolEntry::Long(v)) => V::Long(v.get()),
                        Some(ConstantPoolEntry::ClassReference { .. }) => {
                            let name = cf.constant_pool.get_class_name(index).unwrap_or_default();
                            let id = self
                                .world
                                .constant_class_id(name)
                                .ok_or_else(|| format!("class constant {name}"))?;
                            self.class_object(id)
                        }
                        // Cast: as above.
                        Some(ConstantPoolEntry::Float(v)) => V::Int(fp::f_slot(*v) as i32),
                        Some(ConstantPoolEntry::Double(v)) => V::Long(fp::d_slot(v.get())),
                        Some(ConstantPoolEntry::StringReference { string_index }) => {
                            let s = cf
                                .constant_pool
                                .get_utf8(*string_index)
                                .ok_or("bad string constant")?;
                            self.literal(s.as_bytes())
                        }
                        other => return Err(format!("ldc of {other:?}")),
                    };
                    f.stack.push(v);
                }
                0x15..=0x19 => f.stack.push(f.locals[u8_arg()?]),
                0x1A..=0x29 => f.stack.push(f.locals[usize::from((op - 0x1A) % 4)]),
                0x2A..=0x2D => f.stack.push(f.locals[usize::from(op - 0x2A)]),
                0x36..=0x3A => {
                    let v = f.pop()?;
                    f.locals[u8_arg()?] = v;
                }
                0x3B..=0x4A => f.locals[usize::from((op - 0x3B) % 4)] = f.pop()?,
                0x4B..=0x4E => f.locals[usize::from(op - 0x4B)] = f.pop()?,
                0x2E..=0x32 => self.array_load(f, |x| x)?,
                0x33 => self.array_load(f, |x| i32::from(x as i8))?,
                0x34 => self.array_load(f, |x| i32::from(x as u16))?,
                0x35 => self.array_load(f, |x| i32::from(x as i16))?,
                0x4F..=0x53 => self.array_store(f, |x| x)?,
                0x54 => self.array_store(f, |x| i32::from(x as i8))?,
                0x55 => self.array_store(f, |x| i32::from(x as u16))?,
                0x56 => self.array_store(f, |x| i32::from(x as i16))?,
                0x57 => {
                    f.pop()?;
                }
                0x58 => {
                    if !matches!(f.pop()?, V::Long(_)) {
                        f.pop()?;
                    }
                }
                0x59..=0x5F => self.stack_op(f, op)?,
                0x60 => {
                    let (b, a) = (f.int()?, f.int()?);
                    f.stack.push(V::Int(a.wrapping_add(b)));
                }
                0x61 => {
                    let (b, a) = (f.long()?, f.long()?);
                    f.stack.push(V::Long(a.wrapping_add(b)));
                }
                0x64 => {
                    let (b, a) = (f.int()?, f.int()?);
                    f.stack.push(V::Int(a.wrapping_sub(b)));
                }
                0x65 => {
                    let (b, a) = (f.long()?, f.long()?);
                    f.stack.push(V::Long(a.wrapping_sub(b)));
                }
                0x68 => {
                    let (b, a) = (f.int()?, f.int()?);
                    f.stack.push(V::Int(a.wrapping_mul(b)));
                }
                0x69 => {
                    let (b, a) = (f.long()?, f.long()?);
                    f.stack.push(V::Long(a.wrapping_mul(b)));
                }
                0x6C | 0x70 => {
                    let (b, a) = (f.int()?, f.int()?);
                    if b == 0 {
                        return Err("/ by zero".into());
                    }
                    f.stack.push(V::Int(if op == 0x6C {
                        a.wrapping_div(b)
                    } else {
                        a.wrapping_rem(b)
                    }));
                }
                0x6D | 0x71 => {
                    let (b, a) = (f.long()?, f.long()?);
                    if b == 0 {
                        return Err("/ by zero".into());
                    }
                    f.stack.push(V::Long(if op == 0x6D {
                        a.wrapping_div(b)
                    } else {
                        a.wrapping_rem(b)
                    }));
                }
                0x62..=0x73 if op & 3 >= 2 => {
                    self.fp_op(f, op)?;
                }
                0x76 | 0x77 | 0x86 | 0x87 | 0x89..=0x90 | 0x95..=0x98 => self.fp_op(f, op)?,
                0x74 => {
                    let a = f.int()?;
                    f.stack.push(V::Int(a.wrapping_neg()));
                }
                0x75 => {
                    let a = f.long()?;
                    f.stack.push(V::Long(a.wrapping_neg()));
                }
                0x78 | 0x7A | 0x7C | 0x7E | 0x80 | 0x82 => {
                    let (b, a) = (f.int()?, f.int()?);
                    let s = (b & 31) as u32;
                    f.stack.push(V::Int(match op {
                        0x78 => a.wrapping_shl(s),
                        0x7A => a >> s,
                        0x7C => ((a as u32) >> s) as i32,
                        0x7E => a & b,
                        0x80 => a | b,
                        _ => a ^ b,
                    }));
                }
                0x79 | 0x7B | 0x7D => {
                    let s = (f.int()? & 63) as u32;
                    let a = f.long()?;
                    f.stack.push(V::Long(match op {
                        0x79 => a.wrapping_shl(s),
                        0x7B => a >> s,
                        _ => ((a as u64) >> s) as i64,
                    }));
                }
                0x7F | 0x81 | 0x83 => {
                    let (b, a) = (f.long()?, f.long()?);
                    f.stack.push(V::Long(match op {
                        0x7F => a & b,
                        0x81 => a | b,
                        _ => a ^ b,
                    }));
                }
                0x84 => {
                    let i = u8_arg()?;
                    let inc = i32::from(code[bci + 2] as i8);
                    let V::Int(x) = f.locals[i] else {
                        return Err("iinc of a non-int".into());
                    };
                    f.locals[i] = V::Int(x.wrapping_add(inc));
                }
                0x85 => {
                    let a = f.int()?;
                    f.stack.push(V::Long(i64::from(a)));
                }
                0x88 => {
                    let a = f.long()?;
                    f.stack.push(V::Int(a as i32));
                }
                0x91 => {
                    let a = f.int()?;
                    f.stack.push(V::Int(i32::from(a as i8)));
                }
                0x92 => {
                    let a = f.int()?;
                    f.stack.push(V::Int(i32::from(a as u16)));
                }
                0x93 => {
                    let a = f.int()?;
                    f.stack.push(V::Int(i32::from(a as i16)));
                }
                0x94 => {
                    let (b, a) = (f.long()?, f.long()?);
                    f.stack.push(V::Int(a.cmp(&b) as i32));
                }
                0x99..=0x9E => {
                    let a = f.int()?;
                    let taken =
                        [a == 0, a != 0, a < 0, a >= 0, a > 0, a <= 0][usize::from(op - 0x99)];
                    if taken {
                        next = target(bci, i16_at(code, bci + 1)?)?;
                    }
                }
                0x9F..=0xA4 => {
                    let (b, a) = (f.int()?, f.int()?);
                    let taken =
                        [a == b, a != b, a < b, a >= b, a > b, a <= b][usize::from(op - 0x9F)];
                    if taken {
                        next = target(bci, i16_at(code, bci + 1)?)?;
                    }
                }
                0xA5 | 0xA6 => {
                    let (b, a) = (f.pop()?, f.pop()?);
                    if (a == b) == (op == 0xA5) {
                        next = target(bci, i16_at(code, bci + 1)?)?;
                    }
                }
                0xC6 | 0xC7 => {
                    let a = f.pop()?;
                    if (a == V::Null) == (op == 0xC6) {
                        next = target(bci, i16_at(code, bci + 1)?)?;
                    }
                }
                0xA7 => next = target(bci, i16_at(code, bci + 1)?)?,
                0xC8 => next = target(bci, i64::from(i32_at(code, bci + 1)?))?,
                0xAA | 0xAB => {
                    let key = f.int()?;
                    let at = switch_operands(bci);
                    let mut to = i32_at(code, at)?;
                    if op == 0xAA {
                        let (lo, hi) = (i32_at(code, at + 4)?, i32_at(code, at + 8)?);
                        if (lo..=hi).contains(&key) {
                            // Cast: key - lo is within the table.
                            to = i32_at(code, at + 12 + 4 * (key - lo) as usize)?;
                        }
                    } else {
                        let n = usize::try_from(i32_at(code, at + 4)?)
                            .map_err(|_| "bad lookupswitch")?;
                        for i in 0..n {
                            if i32_at(code, at + 8 + 8 * i)? == key {
                                to = i32_at(code, at + 12 + 8 * i)?;
                                break;
                            }
                        }
                    }
                    next = target(bci, i64::from(to))?;
                }
                0xAC..=0xB0 => return Ok(Some(f.pop()?)),
                0xB1 => return Ok(None),
                0xB2 | 0xB3 => {
                    let (owner, name, _) = member_ref(cf, cp()?)?;
                    let off = self.static_field(&owner, &name, op == 0xB3)?;
                    if op == 0xB3 {
                        let v = f.pop()?;
                        self.m.statics.insert(off, v);
                    } else {
                        f.stack.push(self.m.statics[&off]);
                    }
                }
                0xB4 => {
                    let (owner, name, _) = member_ref(cf, cp()?)?;
                    let slot = self.field_slot(&owner, &name)?;
                    let o = f.pop()?;
                    let o = self.own(self.obj(o, "getfield")?, "fields")?;
                    let Obj::Instance { fields, .. } = &self.m.objs[o].obj else {
                        return Err("getfield on a non-instance".into());
                    };
                    f.stack.push(fields[slot]);
                }
                0xB5 => {
                    let (owner, name, _) = member_ref(cf, cp()?)?;
                    let slot = self.field_slot(&owner, &name)?;
                    let v = f.pop()?;
                    let o = f.pop()?;
                    let o = self.own(self.obj(o, "putfield")?, "fields")?;
                    let Obj::Instance { fields, .. } = &mut self.m.objs[o].obj else {
                        return Err("putfield on a non-instance".into());
                    };
                    fields[slot] = v;
                }
                0xB6 | 0xB9 => {
                    let (owner, name, desc) = member_ref(cf, cp()?)?;
                    self.call_virtual(f, &owner, &name, &desc)?;
                }
                0xB7 => {
                    let (owner, name, desc) = member_ref(cf, cp()?)?;
                    self.call_special(f, &owner, &name, &desc)?;
                }
                0xB8 => {
                    let (owner, name, desc) = member_ref(cf, cp()?)?;
                    self.call_static(f, &owner, &name, &desc)?;
                }
                0xBA => {
                    let index = cp()?;
                    if self.world.lambda_site(&cf.this_class, index).is_some() {
                        return Err("lambda creation".into());
                    }
                    match indy(cf, index, String::new())? {
                        Indy::Concat { kinds, recipe } => self.concat(f, &kinds, &recipe)?,
                        Indy::Lambda(_) => return Err("lambda creation".into()),
                        Indy::Record { .. } => return Err("record method".into()),
                        Indy::Switch(_) => return Err("pattern switch".into()),
                    }
                }
                0xBB => {
                    let class = cf
                        .constant_pool
                        .get_class_name(cp()?)
                        .ok_or("bad class constant")?
                        .to_string();
                    if self.world.class(&class).is_none_or(|c| c.is_interface()) {
                        return Err(format!("new {class} (JDK class)"));
                    }
                    self.init(&class)?;
                    let (id, _) = self.world.class_id(&class).ok_or("class without id")?;
                    let fields = self
                        .world
                        .field_kinds(&class)
                        .into_iter()
                        .map(V::zero)
                        .collect();
                    let v = self.alloc(Obj::Instance { class, id, fields });
                    f.stack.push(v);
                }
                0xBC => {
                    let id = primitive_array_id(u8_arg()? as u8).ok_or("bad newarray type")?;
                    self.new_array(f, id)?;
                }
                0xBD => {
                    let c = cf.constant_pool.get_class_name(cp()?).unwrap_or_default();
                    let desc = if c.starts_with('[') {
                        format!("[{c}")
                    } else {
                        format!("[L{c};")
                    };
                    let id = self
                        .world
                        .array_id(&desc)
                        .ok_or_else(|| format!("array class {desc}"))?;
                    self.new_array(f, id)?;
                }
                0xC5 => {
                    let desc = cf.constant_pool.get_class_name(cp()?).unwrap_or_default();
                    let dims = usize::from(code[bci + 3]);
                    let ids = (0..dims)
                        .map(|k| desc.get(k..).and_then(|d| self.world.array_id(d)))
                        .collect::<Option<Vec<u32>>>()
                        .ok_or("multianewarray type outside the image")?;
                    let mut counts = Vec::new();
                    for _ in 0..dims {
                        let n = f.int()?;
                        counts.push(
                            usize::try_from(n).map_err(|_| "negative array size".to_string())?,
                        );
                    }
                    counts.reverse();
                    let v = self.multi_array(&counts, &ids)?;
                    f.stack.push(v);
                }
                0xBE => {
                    let a = f.pop()?;
                    let a = self.obj(a, "arraylength")?;
                    let Obj::Array { elems, .. } = &self.m.objs[a].obj else {
                        return Err("arraylength of a non-array".into());
                    };
                    // Cast: build-time arrays are capped far below i32::MAX.
                    f.stack.push(V::Int(elems.len() as i32));
                }
                0xC0 | 0xC1 => {
                    let t = cf
                        .constant_pool
                        .get_class_name(cp()?)
                        .ok_or("bad class constant")?
                        .to_string();
                    let v = f.pop()?;
                    let yes = match v {
                        V::Null => op == 0xC0,
                        V::Ref(i) => self.is_instance(i, &t)?,
                        _ => return Err("type test of a primitive".into()),
                    };
                    if op == 0xC0 {
                        if !yes {
                            return Err("ClassCastException".into());
                        }
                        f.stack.push(v);
                    } else {
                        f.stack.push(V::Int(i32::from(yes)));
                    }
                }
                0xC2 | 0xC3 => {
                    let v = f.pop()?;
                    self.obj(v, "monitor")?;
                }
                0xBF => return Err("throw".into()),
                op => return Err(format!("opcode 0x{op:02x}")),
            }
            bci = next;
        }
    }

    /// `dup` family and `swap`, by computational category.
    fn stack_op(&mut self, f: &mut Frame, op: u8) -> Result<(), Abort> {
        let n = f.stack.len();
        let top = |k: usize| {
            f.stack
                .get(n.wrapping_sub(k))
                .copied()
                .ok_or("operand stack underflow")
        };
        let (insert, copy): (usize, usize) = match op {
            0x59 => (1, 1),
            0x5A => (2, 1),
            0x5B if f.is_wide(1) => (2, 1),
            0x5B => (3, 1),
            0x5C if f.is_wide(0) => (1, 1),
            0x5C => (2, 2),
            0x5D if f.is_wide(0) => (2, 1),
            0x5D => (3, 2),
            0x5E => {
                let copy = if f.is_wide(0) { 1 } else { 2 };
                (copy + if f.is_wide(copy) { 1 } else { 2 }, copy)
            }
            _ => {
                let (a, b) = (top(1)?, top(2)?);
                f.stack[n - 1] = b;
                f.stack[n - 2] = a;
                return Ok(());
            }
        };
        if n < insert {
            return Err("operand stack underflow".into());
        }
        let copied: Vec<V> = f.stack[n - copy..].to_vec();
        let at = n - insert;
        for (i, v) in copied.into_iter().enumerate() {
            f.stack.insert(at + i, v);
        }
        Ok(())
    }
}

impl Machine {
    /// Lay out the statics and everything they reach.
    fn lay_out(&self, world: &World, heap: &mut Heap) -> (RecordingSink, RecordingSink) {
        // Pass 1: assign an address to every reachable object.
        let mut addr: HashMap<usize, RelocTarget> = HashMap::new();
        let mut order = Vec::new();
        let mut pending: Vec<usize> = self
            .statics
            .values()
            .filter_map(|v| match v {
                V::Ref(i) => Some(*i),
                _ => None,
            })
            .collect();
        pending.sort_unstable();
        let mut rw_size = 0u64;
        while let Some(i) = pending.pop() {
            if addr.contains_key(&i) {
                continue;
            }
            let target = match &self.objs[i].obj {
                Obj::Str { bytes, literal } => RelocTarget::ImageHeapObject(if *literal {
                    heap.string(bytes)
                } else {
                    heap.fresh_string(bytes)
                }),
                Obj::Class { id } => RelocTarget::ImageHeapObject(
                    heap.class_object(*id)
                        .unwrap_or_else(|| unreachable!("every class id has a Class object")),
                ),
                obj => {
                    let at = rw_size;
                    rw_size += object_bytes(obj) as u64;
                    order.push(i);
                    let children = match obj {
                        Obj::Instance { fields, .. } => fields,
                        Obj::Array { elems, .. } => elems,
                        Obj::Str { .. } | Obj::Class { .. } => {
                            unreachable!("handled above")
                        }
                    };
                    pending.extend(children.iter().rev().filter_map(|v| match v {
                        V::Ref(c) => Some(*c),
                        _ => None,
                    }));
                    RelocTarget::ImageWritableObject(ImageObjectOffset(at))
                }
            };
            addr.insert(i, target);
        }
        // Pass 2: emit, references as absolute relocations.
        let word = |sink: &mut RecordingSink, v: &V| match v {
            V::Ref(i) => {
                let _ = sink.put_abs64(addr[i]);
            }
            V::Int(x) => sink.put_bytes(&i64::from(*x).to_le_bytes()),
            V::Long(x) => sink.put_bytes(&x.to_le_bytes()),
            V::Null => sink.put_bytes(&[0; 8]),
        };
        let mut objects = RecordingSink::default();
        for &i in &order {
            let start = objects.code.len();
            match &self.objs[i].obj {
                Obj::Instance { id, fields, .. } => {
                    objects.put_bytes(&id.to_le_bytes());
                    objects.put_bytes(&[0; 12]);
                    for v in fields {
                        word(&mut objects, v);
                    }
                }
                Obj::Array { id, elems } => {
                    objects.put_bytes(&id.to_le_bytes());
                    // Cast: build-time arrays are capped far below u32::MAX.
                    objects.put_bytes(&(elems.len() as u32).to_le_bytes());
                    objects.put_bytes(&[0; 8]);
                    let width = 1usize << array_shift(*id).unwrap_or(3);
                    for v in elems {
                        match v {
                            V::Int(x) => objects.put_bytes(&x.to_le_bytes()[..width]),
                            v => word(&mut objects, v),
                        }
                    }
                }
                Obj::Str { .. } | Obj::Class { .. } => {
                    unreachable!("these live in the read-only heap")
                }
            }
            let end = start + object_bytes(&self.objs[i].obj);
            objects.code.resize(end, 0);
        }
        let mut statics = RecordingSink::default();
        for (off, _) in world.static_slots() {
            // Slots are 8 bytes and contiguous from 0.
            debug_assert_eq!(statics.code.len(), off as usize);
            word(&mut statics, &self.statics[&off]);
        }
        (statics, objects)
    }
}

/// Image size of a non-string object, 8-rounded.
fn object_bytes(obj: &Obj) -> usize {
    match obj {
        Obj::Instance { fields, .. } => HEADER_BYTES as usize + 8 * fields.len(),
        Obj::Array { id, elems } => (HEADER_BYTES as usize
            + (elems.len() << array_shift(*id).unwrap_or(3)))
        .next_multiple_of(8),
        Obj::Str { .. } | Obj::Class { .. } => 0,
    }
}

#[cfg(test)]
mod tests;
