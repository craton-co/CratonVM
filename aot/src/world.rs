// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The closed world: which classes and methods an image contains.
//!
//! [`World::analyze`] runs rapid type analysis to a fixed point: a method is
//! reachable from `main` through static, special and lambda edges, and a
//! virtual call `owner.name desc` reaches the implementation selected by every
//! *instantiated* class that is a subtype of `owner`. The world is then
//! sealed: every class gets a dense id in depth-first preorder of the class
//! tree, so a class-type `instanceof` is one range compare, and static fields
//! get fixed slots. Code generation only queries a sealed world.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use cratonvm_jit_api::reloc::MethodSymbolId;
use cratonvm_reader::attribute::Attribute;
use cratonvm_reader::class_access_flags::MethodAccessFlags;
use cratonvm_reader::constant_pool::ConstantPoolEntry;
use cratonvm_reader::jimage::JImageReader;
use cratonvm_reader::{force_decode_all, read_class, ClassFile};
use cratonvm_substrate::fp;
use cratonvm_substrate::gc::Row;
use cratonvm_substrate::gc::REFERENT_OFFSET;
use cratonvm_substrate::layout::{
    primitive_array_id, BUILTIN_NAMES, CLASS_ARRAY_TYPE_OFFSET, CLASS_BYTES,
    CLASS_COMPONENT_OFFSET, CLASS_ID_OFFSET, CLASS_INTERFACES_OFFSET, CLASS_KIND_ARRAY,
    CLASS_KIND_CLASS, CLASS_KIND_INTERFACE, CLASS_KIND_MODIFIERS_SHIFT, CLASS_KIND_OFFSET,
    CLASS_NAME_OFFSET, CLASS_SUPER_OFFSET, FIRST_CLASS_ID, HEADER_BYTES, LAST_ARRAY_ID,
    REF_ARRAY_ID, STRING_BYTES, STRING_CODER_OFFSET, STRING_ID, STRING_VALUE_OFFSET,
};
use indexmap::IndexSet;

/// The class whose methods a virtual call on `owner` selects from: an
/// array's methods other than its `clone` intrinsic are `Object`'s.
pub fn virtual_owner(owner: &str, name: &str) -> String {
    if owner.starts_with('[') && name != "clone" {
        OBJECT.into()
    } else {
        owner.into()
    }
}

/// The JDK method that turns a concatenation argument or print argument of
/// kind `kind` into its `String`: `Float.toString`, `Double.toString`, or
/// `String.valueOf(Object)` for objects, so the text is the JDK's own.
pub fn to_string_call(kind: u8) -> Option<(&'static str, &'static str, &'static str)> {
    match kind {
        b'F' => Some(("java/lang/Float", "toString", "(F)Ljava/lang/String;")),
        b'D' => Some(("java/lang/Double", "toString", "(D)Ljava/lang/String;")),
        b'O' => Some((
            "java/lang/String",
            "valueOf",
            "(Ljava/lang/Object;)Ljava/lang/String;",
        )),
        _ => None,
    }
}

/// The JDK static method a record's `hashCode` (`method` `hashCode`) or
/// `equals` applies to a component of type `t`, as
/// `java.lang.runtime.ObjectMethods` does; `None` where the value itself
/// is the hash or `==` compares.
pub fn record_component_call(
    method: &str,
    t: &str,
) -> Option<(&'static str, &'static str, &'static str)> {
    let reference = t.starts_with(['L', '[']);
    match (method, t) {
        ("hashCode", "Z") => Some(("java/lang/Boolean", "hashCode", "(Z)I")),
        ("hashCode", "J") => Some(("java/lang/Long", "hashCode", "(J)I")),
        ("hashCode", "F") => Some(("java/lang/Float", "hashCode", "(F)I")),
        ("hashCode", "D") => Some(("java/lang/Double", "hashCode", "(D)I")),
        ("hashCode", _) if reference => {
            Some(("java/util/Objects", "hashCode", "(Ljava/lang/Object;)I"))
        }
        ("equals", "F") => Some(("java/lang/Float", "compare", "(FF)I")),
        ("equals", "D") => Some(("java/lang/Double", "compare", "(DD)I")),
        ("equals", _) if reference => Some((
            "java/util/Objects",
            "equals",
            "(Ljava/lang/Object;Ljava/lang/Object;)Z",
        )),
        _ => None,
    }
}

/// Class id of primitive array class `desc` (`[I`), `None` otherwise.
fn primitive_array_class_id(desc: &str) -> Option<u32> {
    let atype = match desc.strip_prefix('[')? {
        "Z" => 4,
        "C" => 5,
        "F" => 6,
        "D" => 7,
        "B" => 8,
        "S" => 9,
        "I" => 10,
        "J" => 11,
        _ => return None,
    };
    primitive_array_id(atype)
}

/// `Object[]`'s descriptor, the reference array with the substrate's
/// fixed id (`layout::REF_ARRAY_ID`).
const OBJECT_ARRAY: &str = "[Ljava/lang/Object;";

/// The element type of array descriptor `desc` as a type name: a class's
/// internal name, an array descriptor, or a one-letter primitive.
fn component_type(desc: &str) -> Option<&str> {
    let c = desc.strip_prefix('[')?;
    Some(
        c.strip_prefix('L')
            .and_then(|c| c.strip_suffix(';'))
            .unwrap_or(c),
    )
}

/// The function instance method `class.name desc` runs: its own body, or
/// a class-library substitute (`classlib::METHODS`), a static method taking
/// the receiver first (as `Object`, since the receiver's class may be
/// private), so the call's arguments are already in place.
fn instance_body(class: &str, name: &str, desc: &str) -> MemberKey {
    match classlib::method_substitute(class, name, desc, false) {
        Some((sub, own)) => (sub.to_string(), name.to_string(), own),
        None => (class.to_string(), name.to_string(), desc.to_string()),
    }
}

/// The function a virtual or special call to `class.name desc` reaches:
/// [`Body::Cut`] for a method cut from images, else [`instance_body`].
fn instance_fn(class: &str, name: &str, desc: &str) -> Body {
    if classlib::cut_reason(class, name).is_some() {
        Body::Cut((class.into(), name.into(), desc.into()))
    } else {
        Body::Java(instance_body(class, name, desc))
    }
}

/// [`World::dispatch_table`] receiver standing for every array class.
pub const ARRAYS: &str = "[]";
const ARRAY_SUPERTYPES: [&str; 3] = [OBJECT, "java/lang/Cloneable", "java/io/Serializable"];

use crate::classlib;
use crate::compile::{parse_descriptor, BuildError, Kind};
use crate::describe;
use crate::insn::insn_len;

/// `(class, name, descriptor)`, internal names.
pub type MemberKey = (String, String, String);

/// What reached a body: nothing (a root), the body whose code calls it, or
/// a virtual call site's dispatch.
#[derive(Debug, Clone)]
enum Via {
    Root,
    Body(usize),
    Dispatch(MemberKey),
}

/// The most targets a virtual call site chooses between itself.
pub const INLINE_TARGETS: usize = 3;

/// A function in the image.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Body {
    /// Initializes the main class, then calls `main(String[])`.
    Entry,
    Java(MemberKey),
    /// The single abstract method of `lambdas[i]`.
    Lambda(usize),
    /// Runs a class's static initialization (JVMS 5.5) once.
    ClassInit(String),
    /// `Class.cvmEnumValues`: the `values()` of the enum class whose `Class`
    /// object it is given, null for any other class.
    EnumValues,
    /// `aastore`'s check (`System.cvmStoreCheck`): whether a non-null value
    /// may be stored in a reference array of the given class.
    StoreCheck,
    /// `CvmReflect.cvmReflect`: the operations of [`Reflection::op`] over the
    /// classes and members registered for reflection.
    Reflect,
    /// What a call runs on an object whose class has no such method: throws.
    NoMethod(MemberKey),
    /// A method cut from images (`classlib::CUT`): throws
    /// `UnsupportedOperationException` with the cut's reason.
    Cut(MemberKey),
    /// Jumps to what a virtual call reaches for its receiver's class: shared by
    /// the call sites of a method with more than [`INLINE_TARGETS`] targets.
    Dispatch(MemberKey),
}

/// A `LambdaMetafactory.metafactory` call site, spun into a class at build time.
#[derive(Debug, Clone)]
pub struct Lambda {
    pub class: String,
    pub interface: String,
    pub sam_name: String,
    pub sam_desc: String,
    /// Captured argument kinds (the call site's parameters), stored as fields.
    pub captured: Vec<Kind>,
    /// `REF_*` kind of the implementation method handle.
    pub impl_kind: u8,
    pub impl_ref: MemberKey,
    /// `altMetafactory` marker interfaces the lambda class also implements
    /// (`Serializable` in an intersection cast).
    pub markers: Vec<String>,
    /// `altMetafactory` bridge descriptors of the abstract method, which
    /// run the same method when their argument kinds match.
    pub bridges: Vec<String>,
}

/// A conversion `LambdaMetafactory` applies between a functional
/// interface's method and its implementation: the static `valueOf` that
/// boxes a primitive, or the wrapper's `xxxValue` that unboxes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adapt {
    Box(MemberKey),
    Unbox(MemberKey),
}

/// Boxing call for primitive descriptor `p` (`I`, `J`, ...) to reference
/// `to` (`Ljava/lang/Integer;`, `Ljava/lang/Object;`, ...) or back.
fn adapt(from: &str, to: &str) -> Result<Option<Adapt>, String> {
    let prim = |t: &str| t.len() == 1;
    let wrapper = |p: &str| -> Result<(&str, &str), String> {
        Ok(match p {
            "Z" => ("java/lang/Boolean", "booleanValue"),
            "C" => ("java/lang/Character", "charValue"),
            "B" => ("java/lang/Byte", "byteValue"),
            "S" => ("java/lang/Short", "shortValue"),
            "I" => ("java/lang/Integer", "intValue"),
            "J" => ("java/lang/Long", "longValue"),
            "F" => ("java/lang/Float", "floatValue"),
            "D" => ("java/lang/Double", "doubleValue"),
            _ => return Err(format!("no wrapper for {p}")),
        })
    };
    Ok(match (prim(from), prim(to)) {
        (false, false) => None,
        (true, true) if from == to => None,
        (true, true) => {
            return Err(format!(
                "lambda widening {from} to {to} is not supported yet"
            ))
        }
        (true, false) => {
            let (w, _) = wrapper(from)?;
            Some(Adapt::Box((
                w.into(),
                "valueOf".into(),
                format!("({from})L{w};"),
            )))
        }
        (false, true) => {
            let (w, unbox) = wrapper(to)?;
            Some(Adapt::Unbox((w.into(), unbox.into(), format!("(){to}"))))
        }
    })
}

/// Field descriptors of a method descriptor's parameters, and its return.
fn descriptor_types(desc: &str) -> Result<(Vec<String>, String), String> {
    let bad = || format!("malformed descriptor {desc}");
    let (params, ret) = desc
        .strip_prefix('(')
        .and_then(|d| d.split_once(')'))
        .ok_or_else(bad)?;
    let mut out = Vec::new();
    let mut rest = params;
    while !rest.is_empty() {
        let dims = rest.bytes().take_while(|&b| b == b'[').count();
        let len = match rest.as_bytes().get(dims).ok_or_else(bad)? {
            b'L' => rest.find(';').ok_or_else(bad)? + 1,
            _ => dims + 1,
        };
        out.push(rest[..len].to_string());
        rest = &rest[len..];
    }
    Ok((out, ret.to_string()))
}

impl Lambda {
    /// Per SAM argument the conversion into the implementation's parameter,
    /// then the conversion of the implementation's result into the SAM's.
    pub fn adaptations(&self) -> Result<(Vec<Option<Adapt>>, Option<Adapt>), String> {
        let (sam_params, sam_ret) = descriptor_types(&self.sam_desc)?;
        let (impl_params, impl_ret) = descriptor_types(&self.impl_ref.2)?;
        // The implementation's argument list: its receiver for instance
        // methods, then its parameters; captured values come first.
        let mut targets: Vec<String> = match self.impl_kind {
            5 | 7 | 9 => vec![format!("L{};", self.impl_ref.0)],
            _ => Vec::new(),
        };
        targets.extend(impl_params);
        let skip = self.captured.len();
        let args = sam_params
            .iter()
            .enumerate()
            .map(|(i, from)| match targets.get(skip + i) {
                Some(to) => adapt(from, to),
                None => Err("lambda arity mismatch".into()),
            })
            .collect::<Result<_, _>>()?;
        let produced = if self.impl_kind == 8 {
            format!("L{};", self.impl_ref.0)
        } else {
            impl_ret
        };
        let ret = if sam_ret == "V" || produced == "V" {
            None
        } else {
            adapt(&produced, &sam_ret)?
        };
        Ok((args, ret))
    }
}

/// What the builder writes into one class id's `Class` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassRow {
    pub name: String,
    pub kind: u32,
    pub superclass: Option<u32>,
    /// An array class's element class (none for primitive elements).
    pub component: Option<u32>,
    /// The class of arrays of this class, where the image has one.
    pub array_type: Option<u32>,
    /// The interfaces it names itself.
    pub interfaces: Vec<u32>,
}

/// A resolved `invokedynamic` call site.
pub enum Indy {
    /// `StringConcatFactory`: argument kinds and a recipe with `\u{1}` per
    /// argument and constants inlined.
    Concat {
        kinds: Vec<u8>,
        recipe: Vec<u8>,
    },
    Lambda(Lambda),
    /// `ObjectMethods.bootstrap`: a record's `toString`, `equals` or
    /// `hashCode` over its components `(name, descriptor)`, in order.
    Record {
        method: String,
        class: String,
        fields: Vec<(String, String)>,
    },
    /// `SwitchBootstraps`: a pattern switch's labels, tested by the class
    /// [`switch_class`] names.
    Switch(Vec<crate::proxy::Label>),
}

/// The generated class testing the labels of the pattern switch at
/// `invokedynamic` constant `index` of `class`.
pub fn switch_class(class: &str, index: u16) -> String {
    format!("{class}$$Switch{index}")
}

pub(crate) fn err(reason: impl Into<String>) -> BuildError {
    BuildError {
        at: String::new(),
        reason: reason.into(),
    }
}

struct ClassPath {
    entries: Vec<PathBuf>,
    /// Classes generated at build time (dynamic proxies), by internal name.
    generated: HashMap<String, Vec<u8>>,
    /// The build JDK's runtime image: `java.base` classes come from it.
    jdk: Option<JImageReader>,
    /// The build JDK.
    home: Option<PathBuf>,
    /// The module of each JDK package.
    packages: std::cell::OnceCell<HashMap<String, String>>,
    /// Opened jars, with the Java versions a multi-release one has classes
    /// for, the latest first.
    jars: std::cell::RefCell<HashMap<PathBuf, Jar>>,
}

type Jar = (zip::ZipArchive<std::fs::File>, Vec<u32>);

/// The Java version of the class library, whose multi-release classes count.
const JAVA_VERSION: u32 = 25;

/// Where `jar` keeps the classes for single Java versions, if it does.
fn versions(jar: &mut zip::ZipArchive<std::fs::File>) -> Vec<u32> {
    let mut manifest = String::new();
    let multi_release = jar
        .by_name("META-INF/MANIFEST.MF")
        .is_ok_and(|mut f| f.read_to_string(&mut manifest).is_ok())
        && manifest
            .lines()
            .any(|l| l.to_ascii_lowercase().replace(' ', "") == "multi-release:true");
    if !multi_release {
        return Vec::new();
    }
    let named: BTreeSet<u32> = jar
        .file_names()
        .filter_map(|n| {
            n.ok()?
                .strip_prefix("META-INF/versions/")?
                .split('/')
                .next()?
                .parse()
                .ok()
        })
        .filter(|v| *v <= JAVA_VERSION)
        .collect();
    named.into_iter().rev().collect()
}

const OBJECT: &str = "java/lang/Object";

const STRING: &str = "java/lang/String";
pub const CLASS: &str = "java/lang/Class";
pub const REFERENCE: &str = "java/lang/ref/Reference";

/// Where a class's bytes came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    ClassLib,
    Jdk,
    ClassPath,
    /// A jar on the classpath, or a class the builder made.
    Library,
}

/// The build JDK: `explicit`, else `JAVA_HOME`, else the directory above the
/// `bin` holding the first `java` on `PATH`. `None` when there is none, in
/// which case calls into `java.base` stop the build as unresolved.
pub fn find_jdk(explicit: Option<&std::path::Path>) -> Option<PathBuf> {
    let has_modules = |home: &std::path::Path| home.join("lib/modules").is_file();
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    if let Some(home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) {
        if has_modules(&home) {
            return Some(home);
        }
    }
    let exe = if cfg!(windows) { "java.exe" } else { "java" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(exe))
        .find(|j| j.is_file())
        .and_then(|j| std::fs::canonicalize(j).ok())
        .and_then(|j| Some(j.parent()?.parent()?.to_path_buf()))
        .filter(|h| has_modules(h))
}

impl ClassPath {
    /// Class bytes for `name`: the image class library first (as the boot
    /// loader is searched first), then each classpath entry.
    fn bytes(&self, name: &str) -> Result<Option<(Vec<u8>, Source)>, BuildError> {
        if let Some(b) = classlib::class_bytes(name) {
            return Ok(Some((b.to_vec(), Source::ClassLib)));
        }
        if let Some(jdk) = &self.jdk {
            let found = match self.module_of(name) {
                Some(module) => jdk
                    .find_class_bytes(module, name)
                    .map_err(|e| err(format!("{name}: {e}")))?,
                None => None,
            };
            if let Some(b) = found {
                return Ok(Some((b.to_vec(), Source::Jdk)));
            }
        }
        if let Some(b) = self.generated.get(name) {
            return Ok(Some((b.clone(), Source::Library)));
        }
        self.user_bytes(name)
    }

    /// The JDK module whose package `class` is in.
    fn module_of(&self, class: &str) -> Option<&str> {
        let packages = self.packages.get_or_init(|| {
            let mut packages = HashMap::new();
            if let Some(jdk) = &self.jdk {
                // An unreadable runtime image fails at the first class read.
                let _ = jdk.for_each_entry_parts(|module, parent, _, extension| {
                    if extension == "class" && !packages.contains_key(parent) {
                        packages.insert(parent.to_string(), module.to_string());
                    }
                });
            }
            packages
        });
        let package = class.rsplit_once('/').map_or("", |(p, _)| p);
        packages.get(package).map(String::as_str)
    }

    fn user_bytes(&self, name: &str) -> Result<Option<(Vec<u8>, Source)>, BuildError> {
        let rel = format!("{name}.class");
        let mut jars = self.jars.borrow_mut();
        for entry in &self.entries {
            if entry.is_dir() {
                let p = entry.join(&rel);
                if p.is_file() {
                    return std::fs::read(&p)
                        .map(|b| Some((b, Source::ClassPath)))
                        .map_err(|e| err(format!("{}: {e}", p.display())));
                }
            } else if entry.is_file() {
                if !jars.contains_key(entry) {
                    let file = std::fs::File::open(entry)
                        .map_err(|e| err(format!("{}: {e}", entry.display())))?;
                    let mut jar = zip::ZipArchive::new(file)
                        .map_err(|e| err(format!("{}: {e}", entry.display())))?;
                    let versions = versions(&mut jar);
                    jars.insert(entry.clone(), (jar, versions));
                }
                let Some((jar, versions)) = jars.get_mut(entry) else {
                    continue;
                };
                let versioned = versions
                    .iter()
                    .map(|v| format!("META-INF/versions/{v}/{rel}"));
                for name in versioned.chain([rel.clone()]) {
                    if let Ok(mut f) = jar.by_name(&name) {
                        let mut out = Vec::new();
                        f.read_to_end(&mut out)
                            .map_err(|e| err(format!("{}!{name}: {e}", entry.display())))?;
                        return Ok(Some((out, Source::Library)));
                    }
                }
            }
        }
        Ok(None)
    }
}

/// The field a `VarHandle` or field updater lookup at `bci` names with constants, as
/// `(holder, name)`: `MhUtil.findVarHandle(lookup, "f", type)` (the holder
/// is the caller, `class`), `MhUtil.findVarHandle(lookup, C.class, "f",
/// type)` and `Lookup.findVarHandle(C.class, "f", type)`, the type loaded by
/// `ldc` or a primitive's `getstatic W.TYPE`.
pub fn var_handle_field(
    cf: &ClassFile,
    code: &[u8],
    bci: usize,
    class: &str,
    owner: &str,
    name: &str,
    desc: &str,
) -> Option<(String, String)> {
    let updater = owner.starts_with("java/util/concurrent/atomic/Atomic") && name == "newUpdater";
    let constant = (owner, name) == ("java/lang/invoke/ConstantBootstraps", "fieldVarHandle");
    let with_class = match (owner, name, desc) {
        _ if constant || updater => true,
        (
            "jdk/internal/invoke/MhUtil",
            "findVarHandle",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        ) => false,
        (
            "jdk/internal/invoke/MhUtil",
            "findVarHandle",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        )
        | (
            "java/lang/invoke/MethodHandles$Lookup",
            "findVarHandle" | "findStaticVarHandle",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        ) => true,
        _ => return None,
    };
    // The constant the instruction before `end` loads; whether it is a getstatic.
    let before = |end: usize| -> Option<(Option<&ConstantPoolEntry>, bool, usize)> {
        let (constant, at) = crate::compile::constant_before(code, end)?;
        Some((
            constant.and_then(|i| cf.constant_pool.get(i)),
            constant.is_none(),
            at,
        ))
    };
    if updater {
        // newUpdater(C.class, "f"), with a reference field's type between
        let (Some(ConstantPoolEntry::StringReference { string_index }), false, mut at) =
            before(bci)?
        else {
            return None;
        };
        if owner.ends_with("ReferenceFieldUpdater") {
            at = before(at)?.2;
        }
        let (Some(ConstantPoolEntry::ClassReference { name_index }), false, _) = before(at)? else {
            return None;
        };
        let holder = cf.constant_pool.get_utf8(*name_index)?.to_string();
        let field = cf.constant_pool.get_utf8(*string_index)?.to_string();
        return Some((holder, field));
    }
    let (_, _, at) = before(bci)?;
    if constant {
        // fieldVarHandle(lookup, "f", VarHandle.class, C.class, type)
        let (Some(ConstantPoolEntry::ClassReference { name_index }), false, at) = before(at)?
        else {
            return None;
        };
        let holder = cf.constant_pool.get_utf8(*name_index)?.to_string();
        let (_, _, at) = before(at)?;
        let (Some(ConstantPoolEntry::StringReference { string_index }), false, _) = before(at)?
        else {
            return None;
        };
        let field = cf.constant_pool.get_utf8(*string_index)?.to_string();
        return Some((holder, field));
    }
    let (Some(ConstantPoolEntry::StringReference { string_index }), false, at) = before(at)? else {
        return None;
    };
    let field = cf.constant_pool.get_utf8(*string_index)?.to_string();
    let holder = if with_class {
        let (Some(ConstantPoolEntry::ClassReference { name_index }), false, _) = before(at)? else {
            return None;
        };
        cf.constant_pool.get_utf8(*name_index)?.to_string()
    } else {
        class.to_string()
    };
    Some((holder, field))
}

/// `String.format` outside the JDK is the real one, with `Formatter`; the
/// JDK's own calls, mostly messages of exceptions, go to a small substitute
/// (`CvmFormat`) so that not every image has it.
pub fn full_format<'a>(
    world: &World,
    caller: &str,
    call: (&str, &'a str, &'a str),
) -> Option<(&'a str, &'a str)> {
    let (owner, name, desc) = call;
    let format = owner == "java/lang/String"
        && name == "format"
        && desc == "(Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/String;";
    (format && !world.is_jdk(caller) && !world.is_classlib(caller)).then_some((name, desc))
}

/// The class `Unsafe.ensureClassInitialized(C.class)` at `bci`, or
/// `SharedSecrets`' method of the same name, names: the call compiles to the initialization of `C`.
pub fn ensured_class(
    cf: &ClassFile,
    code: &[u8],
    bci: usize,
    (owner, name): (&str, &str),
) -> Option<String> {
    if name != "ensureClassInitialized"
        || !matches!(
            owner,
            "jdk/internal/misc/Unsafe" | "jdk/internal/access/SharedSecrets"
        )
    {
        return None;
    }
    let index = match (code.get(bci.checked_sub(2)?), code.get(bci.wrapping_sub(3))) {
        (Some(0x12), _) => u16::from(code[bci - 1]),
        (_, Some(0x13)) => u16_at(code, bci - 2),
        _ => return None,
    };
    match cf.constant_pool.get(index)? {
        ConstantPoolEntry::ClassReference { .. } => {
            Some(cf.constant_pool.get_class_name(index)?.to_string())
        }
        _ => None,
    }
}

/// Member reference at constant `index`: `(owner, name, descriptor)`.
pub fn member_ref(cf: &ClassFile, index: u16) -> Result<MemberKey, String> {
    let cp = &cf.constant_pool;
    let (ci, nti) = match cp.get(index) {
        Some(
            ConstantPoolEntry::MethodReference {
                class_index,
                name_and_type_index,
            }
            | ConstantPoolEntry::InterfaceMethodReference {
                class_index,
                name_and_type_index,
            }
            | ConstantPoolEntry::FieldReference {
                class_index,
                name_and_type_index,
            },
        ) => (*class_index, *name_and_type_index),
        other => {
            return Err(format!(
                "constant #{index} is not a member reference: {other:?}"
            ))
        }
    };
    let owner = cp.get_class_name(ci).ok_or("bad class reference")?;
    let (name, desc) = cp.get_name_and_type(nti).ok_or("bad name-and-type")?;
    Ok((owner.to_string(), name.to_string(), desc.to_string()))
}

fn u16_at(code: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([code[at], code[at + 1]])
}

/// Decode the `invokedynamic` whose constant is `index` in `cf`.
pub fn indy(cf: &ClassFile, index: u16, lambda_class: String) -> Result<Indy, String> {
    let cp = &cf.constant_pool;
    let Some(ConstantPoolEntry::InvokeDynamic {
        bootstrap_method_attr_index,
        name_and_type_index,
    }) = cp.get(index)
    else {
        return Err(format!("constant #{index} is not InvokeDynamic"));
    };
    let (name, desc) = cp
        .get_name_and_type(*name_and_type_index)
        .ok_or("bad name-and-type")?;
    let bsm = cf
        .attributes
        .iter()
        .find_map(|a| match a.as_decoded() {
            Some(Attribute::BootstrapMethods(m)) => {
                m.get(usize::from(*bootstrap_method_attr_index)).cloned()
            }
            _ => None,
        })
        .ok_or("missing bootstrap method")?;
    let handle = |i: u16| -> Result<(u8, MemberKey), String> {
        match cp.get(i) {
            Some(ConstantPoolEntry::MethodHandle {
                reference_kind,
                reference_index,
            }) => Ok((*reference_kind, member_ref(cf, *reference_index)?)),
            other => Err(format!("expected a method handle, found {other:?}")),
        }
    };
    let method_type = |i: u16| -> Result<String, String> {
        match cp.get(i) {
            Some(ConstantPoolEntry::MethodType { descriptor_index }) => Ok(cp
                .get_utf8(*descriptor_index)
                .ok_or("bad method type")?
                .to_string()),
            other => Err(format!("expected a method type, found {other:?}")),
        }
    };
    let (_, (bsm_owner, bsm_name, _)) = handle(bsm.bootstrap_method_ref)?;
    let (params, ret) = parse_descriptor(desc)?;
    match (bsm_owner.as_str(), bsm_name.as_str()) {
        ("java/lang/invoke/StringConcatFactory", "makeConcatWithConstants") => {
            let recipe_index = *bsm
                .bootstrap_arguments
                .first()
                .ok_or("concat without recipe")?;
            let recipe = match cp.get(recipe_index) {
                Some(ConstantPoolEntry::StringReference { string_index }) => {
                    cp.get_utf8(*string_index)
                }
                _ => None,
            }
            .ok_or("concat recipe is not a string")?;
            let mut constants = bsm.bootstrap_arguments[1..].iter();
            let mut out = Vec::new();
            for c in recipe.chars() {
                match c {
                    '\u{2}' => {
                        let i = *constants.next().ok_or("missing concat constant")?;
                        match cp.get(i) {
                            Some(ConstantPoolEntry::StringReference { string_index }) => out
                                .extend_from_slice(
                                    cp.get_utf8(*string_index).ok_or("bad constant")?.as_bytes(),
                                ),
                            Some(ConstantPoolEntry::Integer(v)) => {
                                out.extend(v.to_string().bytes())
                            }
                            other => {
                                return Err(format!(
                                    "concat constant {other:?} is not supported yet"
                                ))
                            }
                        }
                    }
                    c => out.extend(c.to_string().bytes()),
                }
            }
            Ok(Indy::Concat {
                kinds: concat_kinds(desc)?,
                recipe: out,
            })
        }
        ("java/lang/invoke/LambdaMetafactory", factory @ ("metafactory" | "altMetafactory")) => {
            let args = &bsm.bootstrap_arguments;
            if args.len() < 3 || (factory == "metafactory" && args.len() != 3) {
                return Err("metafactory with unexpected arguments".into());
            }
            // altMetafactory: flags, then marker interfaces and bridge method
            // types, each list behind its count when its flag is set.
            let (mut markers, mut bridges) = (Vec::new(), Vec::new());
            if factory == "altMetafactory" {
                let int = |i: Option<&u16>| match i.and_then(|&i| cp.get(i)) {
                    Some(ConstantPoolEntry::Integer(v)) => Ok(*v),
                    other => Err(format!("altMetafactory expects an int, found {other:?}")),
                };
                let flags = int(args.get(3))?;
                let mut at = 4;
                if flags & 2 != 0 {
                    // FLAG_MARKERS
                    let n = usize::try_from(int(args.get(at))?).map_err(|_| "bad count")?;
                    for &i in args.iter().skip(at + 1).take(n) {
                        markers.push(cp.get_class_name(i).ok_or("bad marker")?.to_string());
                    }
                    at += 1 + n;
                }
                if flags & 4 != 0 {
                    // FLAG_BRIDGES
                    let n = usize::try_from(int(args.get(at))?).map_err(|_| "bad count")?;
                    for &i in args.iter().skip(at + 1).take(n) {
                        bridges.push(method_type(i)?);
                    }
                }
                // FLAG_SERIALIZABLE: the lambda class implements Serializable
                // (Comparator.comparing's `(Comparator<T> & Serializable)`).
                if flags & 1 != 0 && !markers.iter().any(|m| m == "java/io/Serializable") {
                    markers.push("java/io/Serializable".into());
                }
            }
            let interface = match ret {
                Some(Kind::Ref) => desc
                    .rsplit_once(")L")
                    .map(|(_, r)| r.trim_end_matches(';').to_string()),
                _ => None,
            }
            .ok_or("lambda factory must return an interface")?;
            let sam_desc = method_type(args[0])?;
            let (impl_kind, impl_ref) = handle(args[1])?;
            Ok(Indy::Lambda(Lambda {
                class: lambda_class,
                interface,
                sam_name: name.to_string(),
                sam_desc,
                captured: params,
                impl_kind,
                impl_ref,
                markers,
                bridges,
            }))
        }
        ("java/lang/runtime/ObjectMethods", "bootstrap") => {
            let args = &bsm.bootstrap_arguments;
            let class = args
                .first()
                .and_then(|&i| cp.get_class_name(i))
                .ok_or("record bootstrap without its class")?
                .to_string();
            let fields = args
                .iter()
                .skip(2)
                .map(|&i| handle(i).map(|(_, (_, n, d))| (n, d)))
                .collect::<Result<_, _>>()?;
            if !matches!(name, "toString" | "equals" | "hashCode") {
                return Err(format!("record method {name}"));
            }
            Ok(Indy::Record {
                method: name.to_string(),
                class,
                fields,
            })
        }
        ("java/lang/runtime/SwitchBootstraps", "typeSwitch" | "enumSwitch") => {
            let selector = desc
                .strip_prefix("(L")
                .and_then(|d| d.split(';').next())
                .ok_or("switch without a selector")?;
            let label = |i: &u16| match cp.get(*i) {
                Some(ConstantPoolEntry::ClassReference { .. }) => cp
                    .get_class_name(*i)
                    .map(|c| crate::proxy::Label::Class(c.to_string())),
                Some(ConstantPoolEntry::Integer(v)) => Some(crate::proxy::Label::Number(*v)),
                Some(ConstantPoolEntry::StringReference { string_index }) => {
                    let text = cp.get_utf8(*string_index)?.to_string();
                    Some(match bsm_name.as_str() {
                        "enumSwitch" => crate::proxy::Label::Constant(selector.to_string(), text),
                        _ => crate::proxy::Label::Text(text),
                    })
                }
                _ => None,
            };
            let labels = bsm.bootstrap_arguments.iter().map(label);
            let labels = labels
                .collect::<Option<Vec<_>>>()
                .ok_or("a qualified enum constant in a pattern switch is not supported yet")?;
            Ok(Indy::Switch(labels))
        }
        (o, n) => Err(format!(
            "invokedynamic bootstrap {o}.{n} is not supported yet"
        )),
    }
}

/// The concat plan kind of a value of field type `t`: `I`, `J`, `Z`, `C`,
/// `S` (a `String`) the runtime formats; `F`, `D` and `O` (any other
/// object) the compiler first turns into a `String` ([`to_string_call`]).
pub fn concat_kind(t: &str) -> u8 {
    match t {
        "I" | "B" | "S" => b'I',
        "J" => b'J',
        "Z" => b'Z',
        "C" => b'C',
        "F" => b'F',
        "D" => b'D',
        "Ljava/lang/String;" => b'S',
        _ => b'O',
    }
}

/// Concat argument kinds in the runtime's plan alphabet.
fn concat_kinds(desc: &str) -> Result<Vec<u8>, String> {
    let params = desc
        .strip_prefix('(')
        .and_then(|d| d.split_once(')'))
        .ok_or("bad descriptor")?
        .0;
    let (types, _) = descriptor_types(&format!("({params})V"))?;
    Ok(types.iter().map(|t| concat_kind(t)).collect())
}

/// What a virtual call can reach ([`World::dispatch`]).
pub struct Dispatch {
    /// The functions it can reach; with one, also its body.
    pub targets: Vec<MethodSymbolId>,
    pub only: Option<Body>,
    /// The first class id of each range of receivers and its target, in id
    /// order: no ids but receivers' occur.
    pub ranges: Vec<(u32, usize)>,
}

/// The analyzed, sealed closed world.
pub struct World {
    classpath: ClassPath,
    classes: HashMap<String, Option<Arc<ClassFile>>>,
    /// Classes loaded from the build JDK's `java.base`.
    jdk_classes: BTreeSet<String>,
    /// Classes from directories on the classpath: the application's own.
    own_classes: BTreeSet<String>,
    pub main_class: String,
    pub bodies: Vec<Body>,
    /// Per body, what reached it ([`World::reach_path`]).
    via: Vec<Via>,
    /// Per virtual call, what first made it ([`World::reach_path`]).
    callers: HashMap<MemberKey, Via>,
    /// What the body being scanned or dispatched is reached through.
    reaching: Via,
    ids: HashMap<Body, MethodSymbolId>,
    /// Per class, its superclasses and superinterfaces.
    ancestors: HashMap<String, Arc<BTreeSet<String>>>,
    pub instantiated: BTreeSet<String>,
    /// The instantiated classes below (and including) each class.
    below: HashMap<String, BTreeSet<String>>,
    /// Instantiated classes and virtual calls dispatch has yet to look at.
    new_classes: Vec<String>,
    new_sigs: Vec<MemberKey>,
    virtual_sigs: BTreeSet<MemberKey>,
    /// `(name, descriptor)` of the virtual calls on each class.
    sigs_on: HashMap<String, Vec<(String, String)>>,
    /// [`World::dispatch`]'s results.
    dispatches: std::cell::RefCell<HashMap<MemberKey, std::rc::Rc<Dispatch>>>,
    pub lambdas: Vec<Lambda>,
    lambda_index: HashMap<String, usize>,
    lambda_sites: HashMap<(String, u16), usize>,
    class_ids: HashMap<String, (u32, u32)>,
    /// Reference-array types the image creates or tests (descriptors),
    /// besides `Object[]`; each gets a class id at sealing.
    array_types: BTreeSet<String>,
    array_ids: BTreeMap<String, u32>,
    /// The ids in `array_ids`, `lo..hi` (`gc::ImageMeta::ref_arrays`).
    pub ref_array_ids: (u32, u32),
    /// External name per class id, `""` for unused ids.
    pub class_names: Vec<String>,
    statics: HashMap<(String, String), (u32, Kind)>,
    /// Initial contents of the static-field block.
    pub statics_init: Vec<u8>,
    /// Classes whose initialization already ran at build time.
    initialized: BTreeSet<String>,
    /// Reflection registrations whose condition is not met yet.
    registrations: Vec<crate::metadata::Registration>,
    /// Resource rules whose condition is not met yet, and those met.
    resource_rules: Vec<crate::metadata::ResourceRule>,
    resource_rules_met: Vec<crate::metadata::ResourceRule>,
    /// Proxy classes whose condition is not met yet.
    proxy_rules: Vec<crate::metadata::ProxyRule>,
    /// Classes and the resources they name with constants.
    named_resources: BTreeSet<(String, String)>,
    /// Classes whose `getInstance` the first `asked_up_to` bodies have.
    asked: HashSet<String>,
    asked_up_to: usize,
    /// Engines and providers [`World::register_algorithms`] is done with.
    offered: HashSet<(&'static str, &'static str)>,
    /// The application's classes [`World::register_own`] has registered.
    listed_own: HashSet<String>,
    /// Services not reached yet, once `ServiceLoader` is.
    services: Option<Vec<(String, Vec<String>)>>,
    /// What reflection can see: registered classes and members.
    pub reflection: Reflection,
}

/// The classes and members registered for reflection
/// ([`crate::metadata`]), and the types whose `Class` objects reflection
/// hands out. Indices here are the reflective dispatcher's operations
/// ([`Reflection::op`]).
#[derive(Debug, Default)]
pub struct Reflection {
    /// Registered classes (internal names), in registration order.
    pub classes: IndexSet<String>,
    /// Registered members, each once.
    pub members: IndexSet<Member>,
    /// Descriptors of every type reflection names: the registered classes,
    /// their supertypes and the types in their members' descriptors.
    pub types: IndexSet<String>,
    /// Embedded classpath resources (name, bytes), by name.
    pub resources: Vec<(String, Vec<u8>)>,
    /// Generated proxy classes: name and interfaces, in definition order.
    pub proxies: Vec<(String, Vec<String>)>,
    /// Reached services and their providers.
    pub services: Vec<(String, Vec<String>)>,
    /// Whether the program reads annotations and generic signatures.
    pub annotations: bool,
    pub signatures: bool,
    /// Members registered only to be listed (`queryAll...`), by key.
    queried: HashSet<MemberKey>,
    /// How many types and members [`World::describe`] has seen.
    described: (usize, usize),
}

/// A field, method or constructor (`<init>`) registered for reflection.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Member {
    pub class: String,
    pub name: String,
    pub desc: String,
    /// Class-file access flags.
    pub flags: u16,
    pub field: bool,
}

/// What one index of the reflective dispatcher (`Body::Reflect`) does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflectOp {
    /// The directory text (`compile::reflect_directory`).
    Directory,
    /// The `Class` object of `types[i]`, initializing the class first if asked.
    Class(usize, bool),
    /// The target if it is an instance of `types[i]`, else null.
    InstanceOf(usize),
    /// `members[i]`: a field's value, a method's result (boxed, null for
    /// `void`), a constructor's new object.
    Call(usize),
    /// Store the argument into field `members[i]`.
    Set(usize),
    /// The bytes of `resources[i]` (a `byte[]`).
    Resource(usize),
}

impl Reflection {
    /// Whether `m` can be listed but not called.
    pub fn is_queried(&self, m: &Member) -> bool {
        let key = (m.class.clone(), m.name.clone(), m.desc.clone());
        !m.field && self.queried.contains(&key)
    }

    /// The operation at dispatcher index `i`: 0 the directory, then three per
    /// type (class, initialized class, instance test), then two per member
    /// (call or get, set), then one per resource.
    pub fn op(&self, i: usize) -> Option<ReflectOp> {
        let t = 3 * self.types.len();
        match i {
            0 => Some(ReflectOp::Directory),
            i if i <= t => {
                let (ty, k) = ((i - 1) / 3, (i - 1) % 3);
                Some(match k {
                    0 => ReflectOp::Class(ty, false),
                    1 => ReflectOp::Class(ty, true),
                    _ => ReflectOp::InstanceOf(ty),
                })
            }
            i if i <= t + 2 * self.members.len() => {
                let (m, set) = ((i - t - 1) / 2, (i - t - 1) % 2 == 1);
                Some(if set {
                    ReflectOp::Set(m)
                } else {
                    ReflectOp::Call(m)
                })
            }
            i if i < self.ops() => Some(ReflectOp::Resource(i - t - 1 - 2 * self.members.len())),
            _ => None,
        }
    }

    /// Number of dispatcher indices.
    pub fn ops(&self) -> usize {
        1 + 3 * self.types.len() + 2 * self.members.len() + self.resources.len()
    }
}

fn is_private(m: &cratonvm_reader::method::ClassFileMethod) -> bool {
    m.access_flags.contains(MethodAccessFlags::PRIVATE)
}

impl World {
    /// Analyze everything reachable from `main_class.main(String[])` and seal.
    ///
    /// `jdk` is the build JDK's home ([`find_jdk`]); without one, calls into
    /// `java.base` stay unresolved and stop the build.
    pub fn analyze(
        classpath: Vec<PathBuf>,
        jdk: Option<&std::path::Path>,
        main_class: &str,
    ) -> Result<World, BuildError> {
        let main_class = main_class.replace('.', "/");
        let home = jdk.map(|h| h.to_path_buf());
        let jdk = match jdk {
            Some(home) => Some(
                JImageReader::open(home.join("lib/modules"))
                    .map_err(|e| err(format!("{}: {e}", home.join("lib/modules").display())))?,
            ),
            None => None,
        };
        let mut w = World {
            classpath: ClassPath {
                entries: classpath,
                generated: HashMap::new(),
                jars: std::cell::RefCell::default(),
                packages: std::cell::OnceCell::new(),
                home,
                jdk,
            },
            classes: HashMap::new(),
            jdk_classes: BTreeSet::new(),
            own_classes: BTreeSet::new(),
            main_class: main_class.clone(),
            bodies: Vec::new(),
            via: Vec::new(),
            callers: HashMap::new(),
            reaching: Via::Root,
            ids: HashMap::new(),
            ancestors: HashMap::new(),
            instantiated: BTreeSet::new(),
            below: HashMap::new(),
            new_classes: Vec::new(),
            new_sigs: Vec::new(),
            virtual_sigs: BTreeSet::new(),
            sigs_on: HashMap::new(),
            dispatches: std::cell::RefCell::default(),
            lambdas: Vec::new(),
            lambda_index: HashMap::new(),
            lambda_sites: HashMap::new(),
            class_ids: HashMap::new(),
            array_types: BTreeSet::new(),
            array_ids: BTreeMap::new(),
            ref_array_ids: (0, 0),
            class_names: Vec::new(),
            statics: HashMap::new(),
            statics_init: Vec::new(),
            initialized: BTreeSet::new(),
            registrations: Vec::new(),
            resource_rules: Vec::new(),
            resource_rules_met: Vec::new(),
            proxy_rules: Vec::new(),
            services: None,
            named_resources: BTreeSet::new(),
            asked: HashSet::new(),
            asked_up_to: 0,
            offered: HashSet::new(),
            listed_own: HashSet::new(),
            reflection: Reflection::default(),
        };
        let metadata = crate::metadata::read_classpath(&w.classpath.entries).map_err(err)?;
        w.registrations = metadata.reflection;
        w.resource_rules = metadata.resources;
        w.proxy_rules = metadata.proxies;
        w.registrations.push(crate::metadata::Registration {
            condition: Some(classlib::REFLECT.0.to_string()),
            class: classlib::IMAGE_INFO.to_string(),
            all_declared_methods: true,
            ..Default::default()
        });
        for (condition, class) in classlib::CREATED_BY_NAME {
            w.registrations.push(crate::metadata::Registration {
                condition: Some(condition.to_string()),
                class: class.to_string(),
                all_public_constructors: true,
                ..Default::default()
            });
        }
        if w.load(&main_class)?.is_none() {
            return Err(err(format!(
                "Could not find or load main class {}",
                main_class.replace('/', ".")
            )));
        }
        w.add(Body::Entry);
        let decl = w
            .resolve_static(&main_class, "main", "([Ljava/lang/String;)V")
            .map_err(err)?;
        w.add(Body::Java((
            decl,
            "main".into(),
            "([Ljava/lang/String;)V".into(),
        )));
        w.init(&main_class)?;
        // Every string constant is a `String`, so with a JDK the class is in
        // the world and instantiated from the start (its layout is the
        // substrate's, `layout::STRING_*`, checked at sealing).
        if w.load(STRING)?.is_some() {
            w.instantiate(STRING);
        }
        // `main`'s arguments are a `String[]`.
        w.note_array("[Ljava/lang/String;")?;
        // Every class has a `Class` object (`Object.getClass`, `X.class`).
        w.load(CLASS)?;
        w.instantiate(CLASS);
        for (_, _, _, substitute) in classlib::METHODS {
            w.load(substitute)?;
        }
        for (home, _) in classlib::NATIVES {
            w.load(home)?;
        }
        // What compiled code and the entry call for exceptions.
        for (class, name, desc) in classlib::ENTRY_POINTS {
            w.load(class)?;
            let decl = w.resolve_static(class, name, desc).map_err(err)?;
            w.add(Body::Java((decl, name.into(), desc.into())));
        }
        let mut scanned = 0;
        loop {
            while scanned < w.bodies.len() {
                let body = w.bodies[scanned].clone();
                w.reaching = Via::Body(scanned);
                w.scan(&body)?;
                scanned += 1;
            }
            // Enum classes loaded since need their values() reachable.
            if w.id(&Body::EnumValues).is_some() {
                w.reach_enum_values()?;
            }
            w.apply_registrations()?;
            w.handle_references()?;
            w.register_own()?;
            w.register_algorithms()?;
            w.note_instantiated()?;
            w.register_services()?;
            w.describe()?;
            w.dispatch_new();
            let done = |w: &World| {
                scanned == w.bodies.len() && w.new_classes.is_empty() && w.new_sigs.is_empty()
            };
            if done(&w) && !w.list_overrides()? && done(&w) {
                break;
            }
        }
        let named = w.named_resources.iter().filter(|(c, _)| !w.is_jdk(c));
        let rules: Result<Vec<_>, _> = named
            .map(|(_, name)| crate::metadata::ResourceRule::exactly(name))
            .collect();
        w.resource_rules_met.extend(rules.map_err(err)?);
        w.reflection.resources =
            crate::metadata::classpath_resources(&w.classpath.entries, &w.resource_rules_met)
                .map_err(err)?;
        w.embed_jdk_files()?;
        w.embed_jdk_resources()?;
        w.seal()?;
        w.share_dispatch();
        Ok(w)
    }

    /// Objects of exactly `class` can exist.
    fn instantiate(&mut self, class: &str) {
        // `C::new` may name a class that is on no path.
        if self.class(class).is_none() && !self.lambda_index.contains_key(class) {
            return;
        }
        if !self.instantiated.insert(class.to_string()) {
            return;
        }
        self.new_classes.push(class.to_string());
        for a in self
            .ancestors
            .get(class)
            .cloned()
            .iter()
            .flat_map(|a| a.iter())
        {
            let below = self.below.entry(a.clone()).or_default();
            below.insert(class.to_string());
        }
        for own in [class, OBJECT] {
            let below = self.below.entry(own.to_string()).or_default();
            below.insert(class.to_string());
        }
    }

    /// The program calls `key` virtually.
    fn call_virtual(&mut self, key: MemberKey) {
        if self.virtual_sigs.insert(key.clone()) {
            self.callers.insert(key.clone(), self.reaching.clone());
            let (owner, name, desc) = key.clone();
            self.sigs_on.entry(owner).or_default().push((name, desc));
            self.new_sigs.push(key);
        }
    }

    /// Reach what the new virtual calls can call on every instantiated class,
    /// and what all of them can on the new classes.
    fn dispatch_new(&mut self) {
        let classes = std::mem::take(&mut self.new_classes);
        for (owner, name, desc) in std::mem::take(&mut self.new_sigs) {
            self.reaching = Via::Dispatch((owner.clone(), name.clone(), desc.clone()));
            for body in self.receivers(&owner, &name, &desc).into_iter().flatten() {
                self.add(body.1);
            }
        }
        for class in classes {
            let ancestors = self.ancestors.get(&class).cloned().unwrap_or_default();
            let own = [class.as_str(), OBJECT];
            let owners = own.into_iter().chain(ancestors.iter().map(String::as_str));
            for owner in owners {
                for (name, desc) in self.sigs_on.get(owner).cloned().unwrap_or_default() {
                    let body = self.reach(&class, &name, &desc);
                    self.reaching = Via::Dispatch((owner.to_string(), name, desc));
                    self.add(body);
                }
            }
        }
    }

    /// Record `class`'s direct supertypes `supers` and theirs.
    fn record_ancestors(&mut self, class: &str, supers: Vec<String>) {
        let mut all = BTreeSet::new();
        for s in supers {
            all.extend(
                self.ancestors
                    .get(&s)
                    .iter()
                    .flat_map(|a| a.iter().cloned()),
            );
            all.insert(s);
        }
        self.ancestors.insert(class.to_string(), Arc::new(all));
    }

    fn load(&mut self, name: &str) -> Result<Option<Arc<ClassFile>>, BuildError> {
        if !self.classes.contains_key(name) {
            let parsed = match self.classpath.bytes(name)? {
                None => None,
                Some((bytes, source)) => {
                    if source == Source::Jdk {
                        self.jdk_classes.insert(name.to_string());
                    }
                    let mut cf = read_class(&bytes).map_err(|e| err(format!("{name}: {e}")))?;
                    for m in &mut cf.methods {
                        force_decode_all(&mut m.attributes, &cf.constant_pool)
                            .map_err(|e| err(format!("{name}.{}: {e}", m.name)))?;
                    }
                    for f in &mut cf.fields {
                        force_decode_all(&mut f.attributes, &cf.constant_pool)
                            .map_err(|e| err(format!("{name}.{}: {e}", f.name)))?;
                    }
                    force_decode_all(&mut cf.attributes, &cf.constant_pool)
                        .map_err(|e| err(format!("{name}: {e}")))?;
                    // Proxy classes that a library generated (CGLIB) are its own.
                    if source == Source::ClassPath && cf.source_file() != Some("<generated>") {
                        self.own_classes.insert(name.to_string());
                    }
                    Some(Arc::new(cf))
                }
            };
            self.classes.insert(name.to_string(), parsed.clone());
            // Superclasses and interfaces are part of the world too.
            if let Some(cf) = &parsed {
                let mut missing = false;
                for s in cf.super_class.iter().chain(&cf.interfaces) {
                    missing |= self.load(s)?.is_none();
                }
                // A library class whose supertype is on no path cannot be
                // loaded, on a JVM either: an optional dependency.
                let library = !self.is_own(name) && !self.is_jdk(name) && !self.is_classlib(name);
                if missing && library {
                    self.classes.insert(name.to_string(), None);
                    return Ok(None);
                }
                let supers = cf.super_class.iter().map(|s| s.to_string());
                let interfaces = cf.interfaces.iter().map(|i| i.to_string());
                self.record_ancestors(name, supers.chain(interfaces).collect());
            }
        }
        Ok(self.classes[name].clone())
    }

    /// The JDK module `class` came from, if it did.
    pub fn jdk_module(&self, class: &str) -> Option<&str> {
        self.is_jdk(class)
            .then(|| self.classpath.module_of(class))?
    }

    /// Whether `class` came from the build JDK.
    pub fn is_jdk(&self, class: &str) -> bool {
        self.jdk_classes.contains(class)
    }

    /// Whether `class` is the application's own, not a library's: what it
    /// cannot do stops the build instead of throwing at run time.
    pub fn is_own(&self, class: &str) -> bool {
        self.own_classes.contains(class)
    }

    /// Classes loaded from `java.base`.
    pub fn jdk_classes(&self) -> &BTreeSet<String> {
        &self.jdk_classes
    }

    /// Whether a static method call on `decl` triggers its initialization.
    /// A `java.base` class is initialized on its first static field access
    /// or instantiation instead, including accesses from its own methods
    /// (`compile::Emitter::ensure_init` keeps that check inside the class).
    /// JDK initializers set nothing but their own statics, so only the
    /// moment moves, and pure static methods such as most of `Math` and
    /// `Integer` never pull in their class's initializer.
    pub fn static_call_inits(&self, decl: &str) -> bool {
        !self.is_jdk(decl)
    }

    /// Whether `class` is an image class-library substitute.
    pub fn is_classlib(&self, class: &str) -> bool {
        classlib::class_bytes(class).is_some()
    }

    /// A classpath class (never a JDK class or a lambda).
    pub fn class(&self, name: &str) -> Option<&Arc<ClassFile>> {
        self.classes.get(name).and_then(Option::as_ref)
    }

    pub fn lambda_of(&self, class: &str) -> Option<&Lambda> {
        self.lambda_index.get(class).map(|&i| &self.lambdas[i])
    }

    /// Lambda index for the `invokedynamic` constant `index` of `class`.
    pub fn lambda_site(&self, class: &str, index: u16) -> Option<usize> {
        self.lambda_sites.get(&(class.to_string(), index)).copied()
    }

    fn add(&mut self, body: Body) {
        if !self.ids.contains_key(&body) {
            // Cast: an image has far fewer than u32::MAX functions.
            self.ids
                .insert(body.clone(), MethodSymbolId(self.bodies.len() as u32));
            self.bodies.push(body);
            self.via.push(self.reaching.clone());
        }
    }

    /// How `body` was reached, from it back to a root: why it is in the
    /// image. The first answer to "why is this class here?" when a general
    /// JDK path pulls in more than expected.
    pub fn reach_path(&self, body: &Body) -> Vec<String> {
        let mut out = Vec::new();
        let mut at = self.bodies.iter().position(|b| b == body);
        while let Some(i) = at {
            out.push(format!("{:?}", self.bodies[i]));
            let mut via = &self.via[i];
            if let Via::Dispatch(call) = via {
                let (o, n, d) = call;
                out.push(format!("virtual call {o}.{n}{d}"));
                via = self.callers.get(call).unwrap_or(&Via::Root);
            }
            at = match via {
                Via::Body(parent) if *parent < i => Some(*parent),
                _ => None,
            };
        }
        out
    }

    pub fn id(&self, body: &Body) -> Option<MethodSymbolId> {
        self.ids.get(body).copied()
    }

    fn super_of(&self, class: &str) -> Option<String> {
        if self.lambda_of(class).is_some() {
            return Some("java/lang/Object".into());
        }
        self.class(class)
            .and_then(|c| c.super_class.as_deref().map(str::to_string))
    }

    fn interfaces_of(&self, class: &str) -> Vec<String> {
        if let Some(l) = self.lambda_of(class) {
            let mut out = vec![l.interface.clone()];
            out.extend(l.markers.iter().cloned());
            return out;
        }
        self.class(class)
            .map(|c| c.interfaces.iter().map(|i| i.to_string()).collect())
            .unwrap_or_default()
    }

    /// `class <: target` within what the world knows (JDK supertypes other
    /// than `Object` and directly named interfaces are invisible).
    pub fn is_subtype(&self, class: &str, target: &str) -> bool {
        target == OBJECT
            || class == target
            || self
                .ancestors
                .get(class)
                .is_some_and(|a| a.contains(target))
    }

    /// Whether `class` (or a superclass) has a `<clinit>` still to run at
    /// run time.
    pub fn needs_init(&self, class: &str) -> bool {
        !self.initialized.contains(class) && self.has_init(class)
    }

    /// Whether `class` (or a superclass) declares a `<clinit>`.
    pub fn has_init(&self, class: &str) -> bool {
        self.class(class).is_some_and(|cf| {
            cf.find_method("<clinit>", "()V").is_some()
                || cf.super_class.as_deref().is_some_and(|s| self.has_init(s))
        })
    }

    /// Record classes initialized at build time: their initialization (and,
    /// being complete, their superclasses') no longer runs at run time.
    pub fn mark_initialized(&mut self, classes: BTreeSet<String>) {
        self.initialized = classes;
    }

    pub fn is_initialized(&self, class: &str) -> bool {
        self.initialized.contains(class)
    }

    fn init(&mut self, class: &str) -> Result<(), BuildError> {
        self.load(class)?;
        if self.needs_init(class) {
            self.add(Body::ClassInit(class.to_string()));
        }
        Ok(())
    }

    /// Declaring class of static method `owner.name desc` (JVMS 5.4.3.3).
    pub fn resolve_static(&self, owner: &str, name: &str, desc: &str) -> Result<String, String> {
        let mut at = owner.to_string();
        loop {
            let Some(cf) = self.class(&at) else {
                return Err(format!("call to {owner}.{name}{desc} leaves the image (JDK library code needs java.base in the closed world)"));
            };
            match cf.find_method(name, desc) {
                Some(m) if m.is_static() => {
                    return Ok(classlib::method_substitute(&at, name, desc, true)
                        .map_or(at, |(sub, _)| sub.to_string()))
                }
                Some(_) => return Err(format!("{at}.{name}{desc} is not static")),
                None => match cf.super_class.as_deref() {
                    Some(s) => at = s.to_string(),
                    None => return Err(format!("no method {owner}.{name}{desc}")),
                },
            }
        }
    }

    /// Target of `invokespecial owner.name desc`; `None` for `Object.<init>`.
    pub fn resolve_special(
        &self,
        owner: &str,
        name: &str,
        desc: &str,
    ) -> Result<Option<MemberKey>, String> {
        if owner == "java/lang/Object" && name == "<init>" && desc == "()V" {
            return Ok(None);
        }
        let mut at = owner.to_string();
        loop {
            let Some(cf) = self.class(&at) else {
                return Err(format!(
                    "invokespecial {owner}.{name}{desc} reaches JDK class {at} (needs java.base)"
                ));
            };
            match cf.find_method(name, desc) {
                Some(m) if !m.is_static() && !m.is_abstract() => {
                    return Ok(Some(instance_body(&at, name, desc)))
                }
                _ if name == "<init>" => {
                    return Err(format!("no constructor {owner}.{name}{desc}"))
                }
                _ => match cf.super_class.as_deref() {
                    Some(s) => at = s.to_string(),
                    // Not in the class chain: a superinterface's default
                    // method (JVMS 5.4.3.3), as selection finds it.
                    None => {
                        return match self.select(owner, name, desc)? {
                            Body::Java(key) => Ok(Some(key)),
                            _ => Err(format!("no method {owner}.{name}{desc}")),
                        }
                    }
                },
            }
        }
    }

    /// Implementation `invokevirtual`/`invokeinterface` reaches on an
    /// instance of `class`.
    pub fn select(&self, class: &str, name: &str, desc: &str) -> Result<Body, String> {
        if let Some(&i) = self.lambda_index.get(class) {
            let l = &self.lambdas[i];
            let same_kinds = |d: &str| {
                parse_descriptor(d)
                    .ok()
                    .zip(parse_descriptor(&l.sam_desc).ok())
                    .is_some_and(|(a, b)| a == b)
            };
            if l.sam_name == name
                && (l.sam_desc == desc || l.bridges.iter().any(|b| b == desc && same_kinds(b)))
            {
                return Ok(Body::Lambda(i));
            }
            // A default method of the interface, else `Object`'s.
            return self.select(&l.interface.clone(), name, desc);
        }
        let mut at = class.to_string();
        let mut interfaces = Vec::new();
        loop {
            let Some(cf) = self.class(&at) else {
                break;
            };
            match cf.find_method(name, desc) {
                Some(m) if !m.is_static() && !m.is_abstract() => {
                    return Ok(instance_fn(&at, name, desc))
                }
                // An interface re-declaring an Object method (Comparator's
                // equals) leaves it to the class chain.
                Some(m) if m.is_abstract() && !cf.is_interface() => {
                    return Err(format!("{class} does not implement {at}.{name}{desc}"))
                }
                _ => {}
            }
            interfaces.extend(cf.interfaces.iter().map(|i| i.to_string()));
            match cf.super_class.as_deref() {
                Some(s) => at = s.to_string(),
                None => break,
            }
        }
        // Default methods, nearest interface first.
        while let Some(i) = interfaces.first().cloned() {
            interfaces.remove(0);
            if let Some(cf) = self.class(&i) {
                if let Some(m) = cf.find_method(name, desc) {
                    if !m.is_abstract() && !m.is_static() {
                        return Ok(instance_fn(&i, name, desc));
                    }
                }
                interfaces.extend(cf.interfaces.iter().map(|s| s.to_string()));
            }
        }
        Err(format!(
            "{class}.{name}{desc} resolves into JDK class {at} (needs java.base)"
        ))
    }

    /// Every instantiated receiver class of a virtual call and the function
    /// it dispatches to, or why there is none. A private target is the single
    /// direct callee.
    fn receivers(
        &self,
        owner: &str,
        name: &str,
        desc: &str,
    ) -> Vec<Result<(String, Body), String>> {
        if let Some(m) = self.class(owner).and_then(|c| c.find_method(name, desc)) {
            if is_private(m) {
                return vec![Ok((owner.to_string(), instance_fn(owner, name, desc)))];
            }
        }
        let mut table: Vec<_> = self
            .below
            .get(owner)
            .into_iter()
            .flatten()
            .map(|c| Ok((c.clone(), self.reach(c, name, desc))))
            .collect();
        // Arrays are instances of `Object`, `Cloneable` and `Serializable`.
        if ARRAY_SUPERTYPES.contains(&owner) && self.class(OBJECT).is_some() {
            if let Ok(body) = self.select(OBJECT, name, desc) {
                table.push(Ok((ARRAYS.into(), body)));
            }
        }
        table
    }

    /// What a virtual call runs on an object of `class`.
    fn reach(&self, class: &str, name: &str, desc: &str) -> Body {
        self.select(class, name, desc)
            .unwrap_or_else(|_| Body::NoMethod((class.into(), name.into(), desc.into())))
    }

    /// Add the [`Body::Dispatch`] functions.
    fn share_dispatch(&mut self) {
        self.reaching = Via::Root;
        for key in self.virtual_sigs.clone() {
            let many = self
                .dispatch(&key.0, &key.1, &key.2)
                .is_ok_and(|d| d.targets.len() > INLINE_TARGETS);
            if many {
                self.add(Body::Dispatch(key));
            }
        }
    }

    /// What a virtual call of `owner.name desc` can reach.
    pub fn dispatch(
        &self,
        owner: &str,
        name: &str,
        desc: &str,
    ) -> Result<std::rc::Rc<Dispatch>, String> {
        let key = (owner.to_string(), name.to_string(), desc.to_string());
        if let Some(d) = self.dispatches.borrow().get(&key) {
            return Ok(d.clone());
        }
        let mut targets = Vec::new();
        let mut index = HashMap::new();
        let mut ranges = Vec::new();
        let mut last = None;
        for receiver in self.receivers(owner, name, desc) {
            let (class, body) = receiver?;
            let id = self
                .id(&body)
                .ok_or_else(|| format!("{body:?} is not in the closed world"))?;
            let target = *index.entry(id.0).or_insert_with(|| {
                targets.push(id);
                targets.len() - 1
            });
            let ids = self
                .receiver_ids(&class)
                .ok_or("instantiated class without id")?;
            ranges.extend(ids.into_iter().map(|id| (id, target)));
            last = Some(body);
        }
        ranges.sort_unstable();
        ranges.dedup_by_key(|r| r.1);
        let d = std::rc::Rc::new(Dispatch {
            only: last.filter(|_| targets.len() == 1),
            targets,
            ranges,
        });
        self.dispatches.borrow_mut().insert(key, d.clone());
        Ok(d)
    }

    /// The function a virtual call reaches on an object of exactly `class`.
    pub fn dispatch_exact(
        &self,
        class: &str,
        owner: &str,
        name: &str,
        desc: &str,
    ) -> Result<Body, String> {
        match self.class(owner).and_then(|c| c.find_method(name, desc)) {
            Some(m) if is_private(m) => Ok(instance_fn(owner, name, desc)),
            _ => self.select(class, name, desc),
        }
    }

    fn scan(&mut self, body: &Body) -> Result<(), BuildError> {
        match body {
            Body::Entry => Ok(()),
            Body::EnumValues => self.reach_enum_values(),
            // The registrations reach what the dispatcher runs.
            Body::StoreCheck
            | Body::NoMethod(_)
            | Body::Cut(_)
            | Body::Reflect
            | Body::Dispatch(_) => Ok(()),
            Body::ClassInit(c) => {
                let cf = self
                    .class(c)
                    .cloned()
                    .ok_or_else(|| err(format!("{c} vanished")))?;
                if c == classlib::INIT_FIRST.0 {
                    self.init(classlib::INIT_FIRST.1)?;
                }
                if let Some(s) = cf.super_class.as_deref() {
                    self.init(s)?;
                }
                if cf.find_method("<clinit>", "()V").is_some() {
                    self.add(Body::Java((c.clone(), "<clinit>".into(), "()V".into())));
                }
                Ok(())
            }
            Body::Lambda(i) => {
                let l = self.lambdas[*i].clone();
                let (o, n, d) = &l.impl_ref;
                self.load(o)?;
                match l.impl_kind {
                    6 => {
                        if let Ok(decl) = self.resolve_static(o, n, d) {
                            if self.static_call_inits(&decl) {
                                self.init(o)?;
                            }
                            self.add(Body::Java((decl, n.clone(), d.clone())));
                        }
                    }
                    5 | 9 => {
                        self.call_virtual(l.impl_ref.clone());
                    }
                    7 | 8 => {
                        if l.impl_kind == 8 {
                            self.instantiate(o);
                            self.init(o)?;
                        }
                        if let Ok(Some(k)) = self.resolve_special(o, n, d) {
                            self.add(Body::Java(k));
                        }
                    }
                    _ => {}
                }
                if let Ok((args, ret)) = l.adaptations() {
                    for a in args.into_iter().flatten().chain(ret) {
                        match a {
                            Adapt::Box((c, n, d)) => self.reach_jdk_static(&c, &n, &d)?,
                            Adapt::Unbox(key) => {
                                self.load(&key.0)?;
                                self.call_virtual(key);
                            }
                        }
                    }
                }
                Ok(())
            }
            Body::Java((class, name, desc)) => self.scan_java(class, name, desc),
        }
    }

    fn scan_java(&mut self, class: &str, name: &str, desc: &str) -> Result<(), BuildError> {
        let cf = self
            .class(class)
            .cloned()
            .ok_or_else(|| err(format!("{class} vanished")))?;
        let Some(code) = cf.find_method(name, desc).and_then(|m| m.code()) else {
            return Ok(()); // codegen reports missing code
        };
        for e in &code.exception_table {
            if e.catch_type != 0 {
                if let Some(c) = cf.constant_pool.get_class_name(e.catch_type) {
                    self.load(c)?;
                }
            }
        }
        let code: &[u8] = &code.code;
        let mut bci = 0;
        while bci < code.len() {
            let op = code[bci];
            let len = insn_len(code, bci)
                .map_err(|e| err(format!("{class}.{name}{desc} @{bci}: {e}")))?;
            match op {
                0x53 => self.add(Body::StoreCheck),
                0xC5 => {
                    let name = cf
                        .constant_pool
                        .get_class_name(u16_at(code, bci + 1))
                        .unwrap_or_default()
                        .to_string();
                    self.note_array(&name)?;
                }
                // A class constant names a class the image needs an id for.
                0x12 | 0x13 => {
                    let index = if op == 0x12 {
                        u16::from(code[bci + 1])
                    } else {
                        u16_at(code, bci + 1)
                    };
                    if let Some(ConstantPoolEntry::ClassReference { .. }) =
                        cf.constant_pool.get(index)
                    {
                        let name = cf.constant_pool.get_class_name(index).unwrap_or_default();
                        if name.starts_with('[') {
                            self.note_array(&name.to_string())?;
                        } else {
                            self.load(&name.to_string())?;
                        }
                    }
                }
                0xB2..=0xB9 | 0xBB | 0xBD | 0xC0 | 0xC1 => {
                    let index = u16_at(code, bci + 1);
                    let (owner, n, d) = match op {
                        0xBB | 0xBD | 0xC0 | 0xC1 => {
                            let owner = cf
                                .constant_pool
                                .get_class_name(index)
                                .unwrap_or_default()
                                .to_string();
                            (owner, String::new(), String::new())
                        }
                        _ => member_ref(&cf, index).map_err(err)?,
                    };
                    if owner.starts_with('[') {
                        if matches!(op, 0xC0 | 0xC1) {
                            self.note_array(&owner)?;
                        }
                    } else {
                        self.load(&owner)?;
                    }
                    if op == 0xBD {
                        let desc = if owner.starts_with('[') {
                            format!("[{owner}")
                        } else {
                            format!("[L{owner};")
                        };
                        self.note_array(&desc)?;
                    }
                    match op {
                        0xB8 if (owner.as_str(), n.as_str(), d.as_str())
                            == classlib::ENUM_VALUES =>
                        {
                            self.add(Body::EnumValues);
                        }
                        0xB8 if (owner.as_str(), n.as_str(), d.as_str())
                            == classlib::STORE_CHECK =>
                        {
                            self.add(Body::StoreCheck);
                        }
                        0xB8 if (owner.as_str(), n.as_str(), d.as_str()) == classlib::REFLECT => {
                            self.add(Body::Reflect);
                        }
                        0xB8 if (owner.as_str(), n.as_str(), d.as_str()) == classlib::LOOKUP => {
                            let (o, n, d) = classlib::CALLER_LOOKUP;
                            self.reach_jdk_static(o, n, d)?;
                            self.init(o)?;
                        }
                        0xB8 if cratonvm_substrate::natives::native_id(&owner, &n, &d)
                            .is_some() =>
                        {
                            // What a thread runs is in the image if one can start.
                            if owner == classlib::THREAD_RUN.0 && n.starts_with("cvmStart") {
                                let (o, n, d) = classlib::THREAD_RUN;
                                self.reach_jdk_static(o, n, d)?;
                            }
                        }
                        0xB8 => {
                            if let Some((holder, field)) =
                                var_handle_field(&cf, code, bci, class, &owner, &n, &d)
                            {
                                self.register_var_handle_field(&holder, &field)?;
                            }
                            // A program that adds hooks runs them when it ends.
                            if owner == classlib::SHUTDOWN.0 && n == "add" {
                                for (o, n, d) in [classlib::SHUTDOWN, classlib::SIGNALS] {
                                    self.reach_jdk_static(o, n, d)?;
                                }
                            }
                            if let Some(c) = ensured_class(&cf, code, bci, (&owner, &n)) {
                                self.init(&c)?;
                                bci += len;
                                continue;
                            }
                            let owner = match full_format(self, class, (&owner, &n, &d)) {
                                Some(_) => {
                                    self.load(classlib::FULL_FORMAT)?;
                                    classlib::FULL_FORMAT.to_string()
                                }
                                None => owner,
                            };
                            if let Ok(decl) = self.resolve_static(&owner, &n, &d) {
                                self.add(Body::Java((decl.clone(), n, d)));
                                if self.static_call_inits(&decl) {
                                    self.init(&decl)?;
                                }
                            }
                        }
                        0xB7 if n == "<init>" && classlib::cut_class(&owner).is_some() => {}
                        0xB7 => {
                            if let Ok(Some(k)) = self.resolve_special(&owner, &n, &d) {
                                self.add(Body::Java(k));
                            }
                        }
                        0xB6 | 0xB9
                            if cratonvm_substrate::natives::native_id(&owner, &n, &d).is_some() => {
                        }
                        0xB6 if classlib::polymorphic(&owner, &n).is_some() => {
                            self.reach_polymorphic(&owner, &d)?;
                        }
                        0xB6 | 0xB9 => {
                            if owner == CLASS
                                && matches!(&*n, "getResourceAsStream" | "getResource")
                            {
                                self.note_resource(&cf, code, bci, class);
                            }
                            if owner == "java/lang/ClassLoader" && n.starts_with("getResource") {
                                self.note_named_resource(&cf, code, bci, class);
                            }
                            let named =
                                crate::compile::declared_field(&cf, code, bci, (&owner, &n, &d));
                            if let Some((holder, field)) =
                                var_handle_field(&cf, code, bci, class, &owner, &n, &d).or(named)
                            {
                                self.register_var_handle_field(&holder, &field)?;
                            }
                            match ensured_class(&cf, code, bci, (&owner, &n)) {
                                Some(c) => self.init(&c)?,
                                None => {
                                    self.call_virtual((virtual_owner(&owner, &n), n, d));
                                }
                            }
                        }
                        0xBB if classlib::cut_class(&owner).is_some() => {}
                        0xBB => {
                            if self.class(&owner).is_some() {
                                self.instantiate(&owner);
                                self.init(&owner)?;
                            }
                        }
                        0xB2 | 0xB3 => {
                            if let Ok((decl, _)) = self.static_field_decl(&owner, &n) {
                                self.init(&decl)?;
                            }
                        }
                        _ => {}
                    }
                }
                0xBA => {
                    let index = u16_at(code, bci + 1);
                    if !self.lambda_sites.contains_key(&(class.to_string(), index)) {
                        let synthetic = format!("{class}$$Lambda${}", self.lambdas.len());
                        let site = indy(&cf, index, synthetic);
                        if let Ok(Indy::Concat { kinds, .. }) = &site {
                            self.reach_to_string(kinds.clone().into_iter())?;
                        }
                        if let Ok(Indy::Record { method, fields, .. }) = &site {
                            for (_, t) in fields {
                                let call = if method == "toString" {
                                    to_string_call(concat_kind(t))
                                } else {
                                    record_component_call(method, t)
                                };
                                if let Some((c, n, d)) = call {
                                    self.reach_jdk_static(c, n, d)?;
                                }
                            }
                        }
                        if let Ok(Indy::Switch(labels)) = &site {
                            let made = switch_class(class, index);
                            let bytes = crate::proxy::switch_bytes(&made, labels).map_err(err)?;
                            self.classpath.generated.insert(made.clone(), bytes);
                            self.load(&made)?;
                            let (n, d) = crate::proxy::SELECT;
                            self.add(Body::Java((made, n.into(), d.into())));
                        }
                        if let Ok(Indy::Lambda(l)) = site {
                            let i = self.lambdas.len();
                            let lambda = l.class.clone();
                            if self.load(&l.interface)?.is_none() {
                                // As any class missing: thrown when it gets here.
                                bci += len;
                                continue;
                            }
                            self.lambda_index.insert(lambda.clone(), i);
                            let supers: Vec<String> = std::iter::once(l.interface.clone())
                                .chain(l.markers.iter().cloned())
                                .collect();
                            self.lambdas.push(l);
                            self.record_ancestors(&lambda, supers);
                            self.instantiate(&lambda);
                            self.lambda_sites.insert((class.to_string(), index), i);
                            self.add(Body::Lambda(i));
                        }
                    }
                }
                _ => {}
            }
            bci += len;
        }
        if !self.is_jdk(class) && !self.is_classlib(class) {
            for l in crate::lookups::lookups(&cf, code) {
                self.register_lookup(l)?;
            }
            if class.starts_with(classlib::RECORDED) && name.starts_with("deploy") {
                self.register_recorded(&cf)?;
            }
        }
        Ok(())
    }

    /// Register the classes that `cf`, one of [`classlib::RECORDED`], names.
    fn register_recorded(&mut self, cf: &ClassFile) -> Result<(), BuildError> {
        if !self.listed_own.insert(cf.this_class.to_string()) {
            return Ok(());
        }
        for i in 1..cf.constant_pool.len() {
            // Cast: a constant pool has at most 65535 entries.
            let Some(ConstantPoolEntry::StringReference { string_index }) =
                cf.constant_pool.get(i as u16)
            else {
                continue;
            };
            let name = cf.constant_pool.get_utf8(*string_index).unwrap_or_default();
            let word = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '$');
            if name.contains('.') && name.chars().all(word) {
                let class = name.replace('.', "/");
                if self.load(&class)?.is_some() {
                    self.register(&crate::metadata::Registration {
                        class,
                        all_declared_constructors: true,
                        listed: true,
                        ..Default::default()
                    })?;
                }
            }
        }
        Ok(())
    }

    /// A lookup that finds a listed method on a class finds its override on a
    /// subclass: list those too. Whether there were any.
    fn list_overrides(&mut self) -> Result<bool, BuildError> {
        const STATIC_OR_PRIVATE: u16 = 0x0008 | 0x0002;
        let mut found = Vec::new();
        for m in &self.reflection.members {
            let inherited = !m.field && m.name != "<init>" && m.flags & STATIC_OR_PRIVATE == 0;
            if !inherited || m.class == OBJECT {
                continue;
            }
            for sub in self.below.get(&m.class).into_iter().flatten() {
                let Ok(Body::Java((by, ..))) = self.select(sub, &m.name, &m.desc) else {
                    continue;
                };
                let method = self.class(&by).filter(|_| by != m.class);
                let Some(o) = method.and_then(|c| c.find_method(&m.name, &m.desc)) else {
                    continue;
                };
                let o = Member {
                    class: by.clone(),
                    name: m.name.clone(),
                    desc: m.desc.clone(),
                    flags: o.access_flags.bits(),
                    field: false,
                };
                let usable = !self.reflection.is_queried(m);
                let known = self.reflection.members.contains(&o);
                if !known || (usable && self.reflection.is_queried(&o)) {
                    found.push((o, usable));
                }
            }
        }
        let any = !found.is_empty();
        self.reaching = Via::Root;
        for (o, usable) in found {
            self.reflection.classes.insert(o.class.clone());
            self.note_reflected_type(&format!("L{};", o.class))?;
            if usable {
                self.register_member(o)?;
            } else {
                self.query_member(o)?;
            }
        }
        Ok(any)
    }

    /// What code finds by constant names works without metadata.
    fn register_lookup(&mut self, l: crate::lookups::Lookup) -> Result<(), BuildError> {
        let Some((name, parameters, inherited)) = l.member else {
            let generated = l.class.ends_with("_$logger") || l.class.ends_with("_$bundle");
            return self.register(&crate::metadata::Registration {
                class: l.class,
                all_declared_constructors: generated,
                all_declared_fields: generated,
                listed: true,
                ..Default::default()
            });
        };
        if parameters == ["field"] {
            return self.register_var_handle_field(&l.class, &name);
        }
        let wanted = format!("({})", parameters.concat());
        let mut pending = vec![l.class];
        while let Some(class) = pending.pop() {
            let Some(cf) = self.load(&class)? else {
                continue;
            };
            let here = cf
                .methods
                .iter()
                .any(|m| *m.name == *name && m.descriptor.starts_with(&wanted));
            self.register(&crate::metadata::Registration {
                class,
                methods: here
                    .then(|| (name.clone(), Some(parameters.clone())))
                    .into_iter()
                    .collect(),
                ..Default::default()
            })?;
            if here || !inherited {
                break;
            }
            let supers = cf.interfaces.iter().chain(&cf.super_class);
            pending.extend(supers.map(|s| s.to_string()));
        }
        Ok(())
    }

    /// Loaded enum classes (direct subclasses of `java.lang.Enum`), sorted.
    pub fn enum_classes(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .classes
            .iter()
            .filter(|(_, cf)| {
                cf.as_ref()
                    .is_some_and(|c| c.super_class.as_deref() == Some("java/lang/Enum"))
            })
            .map(|(n, _)| n.clone())
            .collect();
        out.sort();
        out
    }

    /// Apply every registration whose condition class is loaded; a class
    /// that is not on the classpath is skipped, as GraalVM does.
    fn apply_registrations(&mut self) -> Result<(), BuildError> {
        let reached = |w: &World, c: &Option<String>| match c {
            None => true,
            Some(c) => w.classes.get(c).is_some_and(Option::is_some),
        };
        let mut i = 0;
        while i < self.proxy_rules.len() {
            if reached(self, &self.proxy_rules[i].condition) {
                let r = self.proxy_rules.remove(i);
                self.reaching = Via::Root;
                self.define_proxy(&r.interfaces)?;
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < self.resource_rules.len() {
            if reached(self, &self.resource_rules[i].condition) {
                let r = self.resource_rules.remove(i);
                self.resource_rules_met.push(r);
            } else {
                i += 1;
            }
        }
        let mut i = 0;
        while i < self.registrations.len() {
            let met = match &self.registrations[i].condition {
                None => true,
                Some(c) => self.classes.get(c).is_some_and(Option::is_some),
            };
            if met {
                let r = self.registrations.remove(i);
                self.reaching = Via::Root;
                self.register(&r)?;
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    /// A program that makes a reference queue, or cleans up after direct
    /// buffers, has the thread that handles cleared references.
    fn handle_references(&mut self) -> Result<(), BuildError> {
        let waits = ["java/lang/ref/ReferenceQueue", "jdk/internal/ref/Cleaner"];
        if waits.iter().any(|c| self.instantiated.contains(*c)) {
            self.reaching = Via::Root;
            let (o, n, d) = classlib::REFERENCES;
            self.reach_jdk_static(o, n, d)?;
        }
        Ok(())
    }

    /// Reflection knows the supertypes of every object's class
    /// (`getInterfaces`, `isAssignableFrom`).
    fn note_instantiated(&mut self) -> Result<(), BuildError> {
        if self.id(&Body::Reflect).is_none() {
            return Ok(());
        }
        let known = &self.reflection.types;
        let new: Vec<String> = self
            .instantiated
            .iter()
            .filter(|c| !self.lambda_index.contains_key(*c))
            .map(|c| format!("L{c};"))
            .filter(|d| !known.contains(d.as_str()))
            .collect();
        for d in new {
            self.note_reflected_type(&d)?;
        }
        Ok(())
    }

    /// Register the providers of the services the program can look up: those
    /// whose class is in the image, once `ServiceLoader` is.
    fn register_services(&mut self) -> Result<(), BuildError> {
        let loaded = |w: &World, c: &str| w.classes.get(c).is_some_and(Option::is_some);
        if !loaded(self, classlib::SERVICES) {
            return Ok(());
        }
        if self.services.is_none() {
            self.services =
                Some(crate::metadata::classpath_services(&self.classpath.entries).map_err(err)?);
        }
        let services = self.services.take().unwrap_or_default();
        let (reached, rest) = services
            .into_iter()
            .partition(|(service, _)| loaded(self, service));
        self.services = Some(rest);
        self.reaching = Via::Root;
        for (service, providers) in reached {
            self.note_reflected_type(&format!("L{service};"))?;
            let mut present = Vec::new();
            for p in providers {
                if self.load(&p)?.is_some() {
                    self.register(&crate::metadata::Registration {
                        class: p.clone(),
                        methods: vec![("<init>".into(), Some(Vec::new()))],
                        ..Default::default()
                    })?;
                    present.push(p);
                }
            }
            if !present.is_empty() {
                self.reflection.services.push((service, present));
            }
        }
        Ok(())
    }

    /// [`classlib::JDK_FILES`] the image's classes read.
    fn embed_jdk_files(&mut self) -> Result<(), BuildError> {
        let Some(home) = &self.classpath.home else {
            return Ok(());
        };
        for (class, file) in classlib::JDK_FILES {
            let name = format!("java.home/{file}");
            let path = home.join(file);
            if self.classes.get(*class).is_some_and(Option::is_some)
                && path.is_file()
                && !self.reflection.resources.iter().any(|(n, _)| *n == name)
            {
                let bytes =
                    std::fs::read(&path).map_err(|e| err(format!("{}: {e}", path.display())))?;
                self.reflection.resources.push((name, bytes));
            }
        }
        Ok(())
    }

    /// The resources JDK code reads beside its classes, as `jdk:` and the name.
    fn embed_jdk_resources(&mut self) -> Result<(), BuildError> {
        let Some(jdk) = &self.classpath.jdk else {
            return Ok(());
        };
        let read = classlib::JDK_RESOURCES
            .iter()
            .filter(|(c, _)| self.classes.get(*c).is_some_and(Option::is_some))
            .map(|(c, n)| (c.to_string(), n.to_string()));
        for (class, name) in self.named_resources.iter().cloned().chain(read) {
            let Some(module) = self.jdk_module(&class) else {
                continue;
            };
            let found = jdk
                .find_resource(&format!("/{module}/{name}"))
                .map_err(|e| err(format!("{name}: {e}")))?;
            let name = format!("jdk:{name}");
            if let Some(bytes) = found {
                if !self.reflection.resources.iter().any(|(n, _)| *n == name) {
                    self.reflection.resources.push((name, bytes));
                }
            }
        }
        Ok(())
    }

    /// Register the JDK's algorithms of the kinds the program asks for.
    fn register_algorithms(&mut self) -> Result<(), BuildError> {
        // `getInstance`, however it is called; `new SecureRandom()` too.
        for body in &self.bodies[self.asked_up_to..] {
            if let Body::Java((c, n, _)) = body {
                if matches!(n.as_str(), "getInstance" | "getDefaultPRNG") {
                    self.asked.insert(c.clone());
                }
            }
        }
        self.asked_up_to = self.bodies.len();
        for (engine, spi) in classlib::ENGINES {
            for provider in classlib::PROVIDERS {
                let Some(cf) = self.classes.get(*provider).cloned().flatten() else {
                    continue;
                };
                if !self.asked.contains(*engine) || !self.offered.insert((spi, provider)) {
                    continue;
                }
                self.reaching = Via::Root;
                for i in 1..cf.constant_pool.len() {
                    // Cast: a constant pool has at most 65535 entries.
                    let i = i as u16;
                    let name = match cf.constant_pool.get(i) {
                        Some(ConstantPoolEntry::StringReference { string_index }) => {
                            cf.constant_pool.get_utf8(*string_index)
                        }
                        _ => cf.constant_pool.get_class_name(i),
                    };
                    let Some(name) = name else {
                        continue;
                    };
                    let class = name.replace('.', "/");
                    if class.contains('/')
                        && self.load(&class)?.is_some()
                        && self.is_subtype(&class, spi)
                    {
                        self.register(&crate::metadata::Registration {
                            class,
                            all_public_constructors: true,
                            ..Default::default()
                        })?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Reflection lists the members of the application's own classes, and reads
    /// and writes their fields, without metadata; methods and constructors need
    /// it to be called.
    fn register_own(&mut self) -> Result<(), BuildError> {
        if self.id(&Body::Reflect).is_none() {
            return Ok(());
        }
        let new: Vec<String> = self
            .own_classes
            .iter()
            .filter(|c| !self.listed_own.contains(*c))
            .cloned()
            .collect();
        for class in new {
            self.listed_own.insert(class.clone());
            self.reaching = Via::Root;
            self.register(&crate::metadata::Registration {
                class,
                all_declared_fields: true,
                query_declared_methods: true,
                query_constructors: true,
                ..Default::default()
            })?;
        }
        Ok(())
    }

    /// As [`World::note_resource`], for a loader's, which names it in full.
    fn note_named_resource(&mut self, cf: &ClassFile, code: &[u8], bci: usize, class: &str) {
        let constant = crate::compile::constant_before(code, bci).and_then(|c| c.0);
        let Some(ConstantPoolEntry::StringReference { string_index }) =
            constant.and_then(|i| cf.constant_pool.get(i))
        else {
            return;
        };
        if let Some(name) = cf.constant_pool.get_utf8(*string_index) {
            self.named_resources
                .insert((class.to_string(), name.to_string()));
        }
    }

    /// The resource a `getResource` call at `bci` of `class` names with a
    /// constant is in the image.
    fn note_resource(&mut self, cf: &ClassFile, code: &[u8], bci: usize, class: &str) {
        let Some((Some(name), at)) = crate::compile::constant_before(code, bci) else {
            return;
        };
        let Some(ConstantPoolEntry::StringReference { string_index }) = cf.constant_pool.get(name)
        else {
            return;
        };
        let Some(name) = cf.constant_pool.get_utf8(*string_index) else {
            return;
        };
        // `C.class.getResource`, else of an object of, most likely, this class.
        let holder = crate::compile::constant_before(code, at)
            .and_then(|(i, _)| cf.constant_pool.get_class_name(i?))
            .map_or(class.to_string(), |c| c.to_string());
        let resolved = match name.strip_prefix('/') {
            Some(absolute) => absolute.to_string(),
            None => match holder.rsplit_once('/') {
                Some((package, _)) => format!("{package}/{name}"),
                None => name.to_string(),
            },
        };
        self.named_resources.insert((holder, resolved));
    }

    /// Reach what annotations and generic signatures name, once the program
    /// reads either: for the types and members reflection knows, and for the
    /// application's and the libraries' own classes with a generic supertype
    /// (what a type token is) or, in the application, annotations.
    fn describe(&mut self) -> Result<(), BuildError> {
        let loaded = |w: &World, c: &str| w.classes.get(c).is_some_and(Option::is_some);
        let annotations = loaded(self, classlib::ANNOTATIONS);
        let signatures = loaded(self, classlib::GENERICS);
        if (annotations, signatures) != (self.reflection.annotations, self.reflection.signatures) {
            self.reflection.annotations = annotations;
            self.reflection.signatures = signatures;
            self.reflection.described = (0, 0);
        }
        if !annotations && !signatures {
            return Ok(());
        }
        self.reaching = Via::Root;
        let mut wanted: Vec<String> = self
            .classes
            .iter()
            .filter_map(|(name, cf)| {
                let cf = cf.as_ref()?;
                let pool = &cf.constant_pool;
                let own = self.is_own(name);
                if self.is_jdk(name) || self.is_classlib(name) {
                    return None;
                }
                ((signatures
                    && (own || self.instantiated.contains(name))
                    && describe::signature(&cf.attributes, pool).is_some())
                    || (annotations
                        && own
                        && !describe::annotations(&cf.attributes, pool).is_empty()))
                .then(|| name.clone())
            })
            .collect();
        wanted.sort();
        for name in wanted {
            self.note_reflected_type(&format!("L{name};"))?;
        }
        while self.reflection.described.0 < self.reflection.types.len() {
            let desc = self.reflection.types[self.reflection.described.0].clone();
            self.reflection.described.0 += 1;
            let name = desc.strip_prefix('L').and_then(|d| d.strip_suffix(';'));
            if let Some(cf) = name.and_then(|n| self.class(n)).cloned() {
                if let Some((_, Some(outer))) = describe::nesting(&cf) {
                    self.note_reflected_type(&format!("L{outer};"))?;
                }
                for t in describe::permitted(&cf) {
                    self.note_reflected_type(&t)?;
                }
                self.describe_element(&cf, &cf.attributes)?;
            }
        }
        while self.reflection.described.1 < self.reflection.members.len() {
            let m = self.reflection.members[self.reflection.described.1].clone();
            self.reflection.described.1 += 1;
            let Some(cf) = self.class(&m.class).cloned() else {
                continue;
            };
            let attributes = if m.field {
                let f = cf.fields.iter().find(|f| *f.name == *m.name);
                f.map(|f| &f.attributes)
            } else {
                cf.find_method(&m.name, &m.desc).map(|m| &m.attributes)
            };
            if let Some(attributes) = attributes {
                self.describe_element(&cf, attributes)?;
            }
        }
        Ok(())
    }

    fn describe_element(
        &mut self,
        cf: &ClassFile,
        attributes: &[cratonvm_reader::attribute::LazyAttribute],
    ) -> Result<(), BuildError> {
        let pool = &cf.constant_pool;
        if self.reflection.signatures {
            if let Some(s) = describe::signature(attributes, pool) {
                for c in describe::named_classes(&s) {
                    self.note_reflected_type(&format!("L{c};"))?;
                }
            }
        }
        if self.reflection.annotations {
            self.describe_types(describe::member_types(attributes, pool))?;
        }
        Ok(())
    }

    /// Note what annotations name; an annotation class gets its proxy class
    /// and what its members' types and defaults need.
    fn describe_types(&mut self, types: Vec<String>) -> Result<(), BuildError> {
        const ANNOTATION: u16 = 0x2000;
        for t in types {
            self.note_reflected_type(&t)?;
            let Some(name) = t.strip_prefix('L').and_then(|d| d.strip_suffix(';')) else {
                continue;
            };
            let Some(cf) = self.load(name)? else {
                continue;
            };
            if cf.super_class.as_deref() == Some("java/lang/Enum") {
                self.init(name)?;
            }
            let proxied = vec![name.to_string()];
            if cf.access_flags.bits() & ANNOTATION == 0
                || self.reflection.proxies.iter().any(|(_, i)| *i == proxied)
            {
                continue;
            }
            self.reflection.classes.insert(name.to_string());
            self.define_proxy(&proxied)?;
            let mut members = Vec::new();
            for m in &cf.methods {
                let Some(r) = m.descriptor.strip_prefix("()") else {
                    continue;
                };
                members.push(r.to_string());
            }
            for v in describe::defaults(&cf) {
                let holder = cratonvm_reader::attribute::Annotation {
                    type_index: 0,
                    element_value_pairs: vec![cratonvm_reader::attribute::ElementValuePair {
                        element_name_index: 0,
                        value: v,
                    }],
                };
                members.extend(describe::annotation_types(&[holder], &cf.constant_pool));
            }
            self.describe_types(members)?;
        }
        Ok(())
    }

    fn register(&mut self, r: &crate::metadata::Registration) -> Result<(), BuildError> {
        let Some(cf) = self.load(&r.class)? else {
            return Ok(());
        };
        self.reflection.classes.insert(r.class.clone());
        self.note_reflected_type(&format!("L{};", r.class))?;
        // `Class.forName` initializes it.
        if !r.only_queries() {
            self.init(&r.class)?;
        }
        let params_match = |want: &Option<Vec<String>>, desc: &str| match want {
            None => true,
            Some(p) => {
                desc.strip_prefix('(').and_then(|d| d.split(')').next()) == Some(&p.concat())
            }
        };
        for f in &cf.fields {
            let public = f.access_flags.bits() & 1 != 0;
            if r.all_declared_fields
                || (r.all_public_fields && public)
                || r.fields.iter().any(|n| **n == *f.name)
            {
                self.register_member(Member {
                    class: r.class.clone(),
                    name: f.name.to_string(),
                    desc: f.descriptor.to_string(),
                    flags: f.access_flags.bits(),
                    field: true,
                })?;
            }
        }
        for m in &cf.methods {
            let public = m.access_flags.bits() & 1 != 0;
            let named = r
                .methods
                .iter()
                .any(|(n, p)| **n == *m.name && params_match(p, &m.descriptor));
            let wanted = match &*m.name {
                "<clinit>" => false,
                "<init>" => {
                    r.all_declared_constructors || (r.all_public_constructors && public) || named
                }
                _ => r.all_declared_methods || (r.all_public_methods && public) || named,
            };
            let listed = match &*m.name {
                "<clinit>" => false,
                "<init>" => r.listed || r.query_constructors,
                _ => r.listed || r.query_declared_methods || (r.query_public_methods && public),
            };
            let member = Member {
                class: r.class.clone(),
                name: m.name.to_string(),
                desc: m.descriptor.to_string(),
                flags: m.access_flags.bits(),
                field: false,
            };
            if wanted {
                self.register_member(member)?;
            } else if listed {
                self.query_member(member)?;
            }
        }
        // Public methods are inherited ones too.
        if r.all_public_methods || r.query_public_methods {
            let supers = cf.super_class.iter().chain(&cf.interfaces);
            for s in supers.map(|s| s.to_string()).collect::<Vec<_>>() {
                if self.load(&s)?.is_some() && !self.is_jdk(&s) && !self.is_classlib(&s) {
                    self.register(&crate::metadata::Registration {
                        class: s,
                        all_public_methods: r.all_public_methods,
                        query_public_methods: r.query_public_methods,
                        ..Default::default()
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Generate proxy class `jdk/proxy1/$ProxyN` for `interfaces` (named
    /// in definition order, as HotSpot numbers them in creation order) and
    /// register its constructor and the `Method`s its handler receives:
    /// `Object`'s `hashCode`, `equals` and `toString`, then every instance
    /// method of the interfaces and their superinterfaces, each signature
    /// once.
    fn define_proxy(&mut self, interfaces: &[String]) -> Result<(), BuildError> {
        if self.reflection.proxies.iter().any(|(_, i)| i == interfaces) {
            return Ok(());
        }
        let mut wanted: Vec<(String, String, String, u16)> = vec![
            (OBJECT.into(), "hashCode".into(), "()I".into(), 0x0001),
            (
                OBJECT.into(),
                "equals".into(),
                "(Ljava/lang/Object;)Z".into(),
                0x0001,
            ),
            (
                OBJECT.into(),
                "toString".into(),
                "()Ljava/lang/String;".into(),
                0x0001,
            ),
        ];
        let mut pending: Vec<String> = interfaces.to_vec();
        let mut seen_types = Vec::new();
        while !pending.is_empty() {
            let i = pending.remove(0);
            if seen_types.contains(&i) {
                continue;
            }
            seen_types.push(i.clone());
            let cf = self
                .load(&i)?
                .ok_or_else(|| err(format!("proxy interface {i} is not on the classpath")))?;
            if !cf.is_interface() {
                return Err(err(format!(
                    "{i} is not an interface; it cannot be proxied"
                )));
            }
            for m in &cf.methods {
                let (name, desc) = (m.name.to_string(), m.descriptor.to_string());
                let flags = m.access_flags.bits();
                // Static and private interface methods are not proxied.
                if flags & 0x000A != 0 || name == "<clinit>" {
                    continue;
                }
                if !wanted.iter().any(|w| w.1 == name && w.2 == desc) {
                    wanted.push((i.clone(), name, desc, flags));
                }
            }
            pending.extend(cf.interfaces.iter().map(|s| s.to_string()));
        }
        let mut methods = Vec::new();
        for (owner, name, desc, flags) in wanted {
            self.note_reflected_type(&format!("L{owner};"))?;
            let m = Member {
                class: owner.clone(),
                name: name.clone(),
                desc: desc.clone(),
                flags,
                field: false,
            };
            self.register_member(m.clone())?;
            let member = self
                .reflection
                .members
                .iter()
                .position(|x| *x == m)
                .ok_or_else(|| err("proxy member vanished"))?;
            let exceptions = self.exceptions_of(&owner, &name, &desc);
            methods.push(crate::proxy::ProxyMethod {
                name,
                desc,
                member,
                exceptions,
            });
        }
        let name = format!("jdk/proxy1/$Proxy{}", self.reflection.proxies.len());
        let bytes = crate::proxy::class_bytes(&name, interfaces, &methods).map_err(err)?;
        self.classpath.generated.insert(name.clone(), bytes);
        self.register(&crate::metadata::Registration {
            class: name.clone(),
            all_declared_constructors: true,
            ..Default::default()
        })?;
        self.reflection.proxies.push((name, interfaces.to_vec()));
        Ok(())
    }

    /// Record `m` and reach what reflection may run for it.
    fn register_member(&mut self, m: Member) -> Result<(), BuildError> {
        let key = (m.class.clone(), m.name.clone(), m.desc.clone());
        let listed = self.reflection.members.contains(&m);
        if listed && !self.reflection.queried.remove(&key) {
            return Ok(());
        }
        const STATIC: u16 = 0x0008;
        const PRIVATE: u16 = 0x0002;
        let types: Vec<String> = if m.field {
            vec![m.desc.clone()]
        } else {
            let (params, ret) = crate::compile::descriptor_types(&m.desc).map_err(err)?;
            params.into_iter().chain(ret).collect()
        };
        for t in &types {
            self.note_reflected_type(t)?;
            self.reach_boxing(t)?;
        }
        if !m.field {
            for e in self.exceptions_of(&m.class, &m.name, &m.desc) {
                self.note_reflected_type(&format!("L{e};"))?;
            }
        }
        if m.field {
            if m.flags & STATIC != 0 {
                self.init(&m.class)?;
            }
        } else if m.name == "<init>" {
            // An abstract class's constructor runs only for its subclasses.
            const ABSTRACT: u16 = 0x0400;
            let class = self.class(&m.class);
            if class.is_some_and(|c| c.access_flags.bits() & ABSTRACT == 0) {
                self.instantiate(&m.class.clone());
            }
            self.init(&m.class)?;
            if let Ok(Some(k)) = self.resolve_special(&m.class, &m.name, &m.desc) {
                self.add(Body::Java(k));
            }
        } else if m.flags & STATIC != 0 {
            self.add(Body::Java(key));
            self.init(&m.class)?;
        } else if m.flags & PRIVATE != 0 {
            if let Ok(Some(k)) = self.resolve_special(&m.class, &m.name, &m.desc) {
                self.add(Body::Java(k));
            }
        } else {
            self.call_virtual(key);
        }
        if !listed {
            self.reflection.members.insert(m);
        }
        Ok(())
    }

    /// Record `m` to be listed, not called.
    fn query_member(&mut self, m: Member) -> Result<(), BuildError> {
        if self.reflection.members.contains(&m) {
            return Ok(());
        }
        let (params, ret) = crate::compile::descriptor_types(&m.desc).map_err(err)?;
        for t in params.into_iter().chain(ret) {
            self.note_reflected_type(&t)?;
        }
        for e in self.exceptions_of(&m.class, &m.name, &m.desc) {
            self.note_reflected_type(&format!("L{e};"))?;
        }
        let key = (m.class.clone(), m.name.clone(), m.desc.clone());
        self.reflection.queried.insert(key);
        self.reflection.members.insert(m);
        Ok(())
    }

    /// Note a type reflection names (a descriptor) so it has a `Class`
    /// object, with its superclasses and interfaces (`getInterfaces`,
    /// `isAssignableFrom`); primitive types are the class library's.
    fn note_reflected_type(&mut self, desc: &str) -> Result<(), BuildError> {
        if desc.len() == 1 || self.reflection.types.contains(desc) {
            return Ok(());
        }
        if desc.starts_with('[') {
            if primitive_array_class_id(desc).is_none() {
                self.note_array(desc)?;
                self.note_reflected_type(&desc[1..])?;
            }
            self.reflection.types.insert(desc.to_string());
        } else if let Some(c) = desc.strip_prefix('L').and_then(|d| d.strip_suffix(';')) {
            let Some(cf) = self.load(c)? else {
                return Ok(());
            };
            self.reflection.types.insert(desc.to_string());
            for s in cf.super_class.iter().chain(&cf.interfaces) {
                self.note_reflected_type(&format!("L{s};"))?;
            }
        }
        Ok(())
    }

    /// A field a `VarHandle` lookup names with constants
    /// ([`var_handle_field`]): registered for reflection, as GraalVM folds
    /// such lookups, so `Lookup.findVarHandle` finds it at run time.
    fn register_var_handle_field(&mut self, holder: &str, field: &str) -> Result<(), BuildError> {
        // The lookup searches from the holder, so it is registered too.
        if self.load(holder)?.is_some() && self.reflection.classes.insert(holder.to_string()) {
            self.note_reflected_type(&format!("L{holder};"))?;
        }
        let mut at = Some(holder.to_string());
        while let Some(c) = at {
            let Some(cf) = self.load(&c)? else {
                return Ok(());
            };
            if let Some(f) = cf.fields.iter().find(|f| &*f.name == field) {
                self.reflection.classes.insert(c.clone());
                self.note_reflected_type(&format!("L{c};"))?;
                return self.register_member(Member {
                    class: c.clone(),
                    name: field.to_string(),
                    desc: f.descriptor.to_string(),
                    flags: f.access_flags.bits(),
                    field: true,
                });
            }
            at = cf.super_class.as_deref().map(str::to_string);
        }
        Ok(())
    }

    /// A signature-polymorphic call on `owner` (a method or var handle) with
    /// descriptor `desc` boxes its arguments, calls `cvmInvoke` or
    /// `cvmAccess` and unboxes the result; the call site's types get `Class`
    /// objects for the run-time type checks.
    fn reach_polymorphic(&mut self, owner: &str, desc: &str) -> Result<(), BuildError> {
        self.load(owner)?;
        let (o, n, d) = if owner == classlib::VAR_HANDLE {
            classlib::POLYMORPHIC_ACCESS
        } else {
            classlib::POLYMORPHIC_INVOKE
        };
        self.call_virtual((o.into(), n.into(), d.into()));
        let (params, ret) = crate::compile::descriptor_types(desc).map_err(err)?;
        for t in params.iter().chain(&ret) {
            self.note_reflected_type(t)?;
            self.reach_boxing(t)?;
        }
        Ok(())
    }

    /// Reach the boxing and unboxing methods the reflective dispatcher
    /// calls for a value of type `desc`.
    fn reach_boxing(&mut self, desc: &str) -> Result<(), BuildError> {
        if let Some((wrapper, value)) = crate::compile::boxing(desc) {
            let prim = &desc[..1];
            self.reach_jdk_static(wrapper, "valueOf", &format!("({prim})L{wrapper};"))?;
            self.call_virtual((wrapper.into(), value.into(), format!("(){prim}")));
        }
        Ok(())
    }

    /// The checked exceptions method `class.name desc` declares.
    pub fn exceptions_of(&self, class: &str, name: &str, desc: &str) -> Vec<String> {
        let Some(cf) = self.class(class) else {
            return Vec::new();
        };
        let Some(m) = cf
            .methods
            .iter()
            .find(|m| &*m.name == name && &*m.descriptor == desc)
        else {
            return Vec::new();
        };
        m.attributes
            .iter()
            .filter_map(|a| match a.as_decoded() {
                Some(cratonvm_reader::attribute::Attribute::Exceptions { exception_indices }) => {
                    Some(
                        exception_indices
                            .iter()
                            .filter_map(|&i| cf.constant_pool.get_class_name(i).map(str::to_string))
                            .collect::<Vec<_>>(),
                    )
                }
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// The enum dispatcher calls every loaded enum's `values()`.
    fn reach_enum_values(&mut self) -> Result<(), BuildError> {
        for class in self.enum_classes() {
            let desc = format!("()[L{class};");
            if let Ok(decl) = self.resolve_static(&class, "values", &desc) {
                self.add(Body::Java((decl, "values".into(), desc)));
                self.init(&class)?;
            }
        }
        Ok(())
    }

    /// Reach [`to_string_call`] for every kind in `kinds` that has one.
    fn reach_to_string(&mut self, kinds: impl Iterator<Item = u8>) -> Result<(), BuildError> {
        for (class, name, desc) in kinds.filter_map(to_string_call) {
            self.reach_jdk_static(class, name, desc)?;
        }
        Ok(())
    }

    /// Reach static JDK method `class.name desc` that the compiler calls on
    /// its own (no initialization: [`World::static_call_inits`]).
    fn reach_jdk_static(&mut self, class: &str, name: &str, desc: &str) -> Result<(), BuildError> {
        self.load(class)?;
        let decl = self.resolve_static(class, name, desc).map_err(err)?;
        self.add(Body::Java((decl, name.into(), desc.into())));
        Ok(())
    }

    /// Class declaring static field `owner.name`, and that field's descriptor.
    pub fn static_field_decl(&self, owner: &str, name: &str) -> Result<(String, String), String> {
        let mut pending = vec![owner.to_string()];
        while let Some(at) = pending.pop() {
            if let Some(cf) = self.class(&at) {
                if let Some(f) = cf.fields.iter().find(|f| &*f.name == name && f.is_static()) {
                    return Ok((at, f.descriptor.to_string()));
                }
                pending.extend(cf.super_class.as_deref().map(str::to_string));
                pending.extend(cf.interfaces.iter().map(|i| i.to_string()));
            }
        }
        Err(format!(
            "static field {owner}.{name} is outside the image (needs java.base)"
        ))
    }

    /// Slot offset and kind of static field `owner.name`, plus its declaring class.
    pub fn static_field(&self, owner: &str, name: &str) -> Result<(u32, Kind, String), String> {
        let (decl, _) = self.static_field_decl(owner, name)?;
        let (off, kind) = self
            .statics
            .get(&(decl.clone(), name.to_string()))
            .ok_or("unsealed static field")?;
        Ok((*off, *kind, decl))
    }

    /// Instance fields of `class` in layout order (superclass fields first).
    fn instance_fields(&self, class: &str) -> Vec<(String, String, String)> {
        let mut chain = Vec::new();
        let mut at = Some(class.to_string());
        while let Some(c) = at {
            match self.class(&c) {
                Some(cf) => {
                    chain.push(cf.clone());
                    at = cf.super_class.as_deref().map(str::to_string);
                }
                None => break,
            }
        }
        chain
            .iter()
            .rev()
            .flat_map(|cf| {
                cf.fields.iter().filter(|f| !f.is_static()).map(|f| {
                    (
                        cf.this_class.to_string(),
                        f.name.to_string(),
                        f.descriptor.to_string(),
                    )
                })
            })
            .collect()
    }

    /// Object size of `class`, header included.
    pub fn instance_size(&self, class: &str) -> u32 {
        if let Some(l) = self.lambda_of(class) {
            // Cast: a call site has at most a few captured values.
            return HEADER_BYTES + 8 * l.captured.len() as u32;
        }
        // Cast: field counts are u16.
        HEADER_BYTES + 8 * self.instance_fields(class).len() as u32
    }

    /// Offset and kind of instance field `owner.name` (JVMS 5.4.3.2 lookup).
    pub fn field(&self, owner: &str, name: &str) -> Result<(u32, Kind), String> {
        let fields = self.instance_fields(owner);
        let (i, (_, _, desc)) = fields
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (_, n, _))| n == name)
            .ok_or_else(|| {
                format!("instance field {owner}.{name} is outside the image (needs java.base)")
            })?;
        let kind = parse_descriptor(&format!("(){desc}"))?
            .1
            .ok_or("void field")?;
        // Cast: field counts are u16.
        Ok((HEADER_BYTES + 8 * i as u32, kind))
    }

    /// Whether the field `owner.name` resolves to is volatile.
    pub fn is_volatile(&self, owner: &str, name: &str, is_static: bool) -> bool {
        let decl = if is_static {
            self.static_field_decl(owner, name).ok().map(|d| d.0)
        } else {
            let fields = self.instance_fields(owner);
            fields.into_iter().rev().find(|f| f.1 == name).map(|f| f.0)
        };
        decl.and_then(|d| {
            let cf = self.class(&d)?;
            cf.fields
                .iter()
                .find(|f| &*f.name == name && f.is_static() == is_static)
                .map(|f| f.is_volatile())
        })
        .unwrap_or(false)
    }

    /// Kinds of `class`'s instance fields in layout order (captured values
    /// for a lambda class).
    pub fn field_kinds(&self, class: &str) -> Vec<Kind> {
        match self.lambda_of(class) {
            Some(l) => l.captured.clone(),
            None => self
                .instance_fields(class)
                .iter()
                .map(|(_, _, d)| match d.as_bytes()[0] {
                    b'L' | b'[' => Kind::Ref,
                    b'J' | b'D' => Kind::Long,
                    _ => Kind::Int,
                })
                .collect(),
        }
    }

    /// Collector class table rows: per sealed class, its instance size and
    /// the offsets of its reference fields.
    pub fn gc_classes(&self) -> Vec<Row> {
        self.class_ids
            .iter()
            .map(|(class, &(id, _))| {
                let kinds = self.field_kinds(class);
                // Soft references keep their object.
                let weak = self.is_subtype(class, REFERENCE)
                    && !self.is_subtype(class, "java/lang/ref/SoftReference");
                Row {
                    key: id,
                    extra: self.instance_size(class),
                    offsets: kinds
                        .iter()
                        .enumerate()
                        .filter(|(_, k)| **k == Kind::Ref)
                        // Cast: field counts are u16.
                        .map(|(i, _)| (HEADER_BYTES + 8 * i as u32) as i32)
                        .map(|o| {
                            if weak && o as usize == REFERENT_OFFSET {
                                -o
                            } else {
                                o
                            }
                        })
                        .collect(),
                }
            })
            .collect()
    }

    /// Every slot of the static-field block: offset and kind, by offset.
    pub fn static_slots(&self) -> Vec<(u32, Kind)> {
        let mut slots: Vec<(u32, Kind)> = self.statics.values().copied().collect();
        slots.sort_unstable();
        slots
    }

    /// Offsets of the reference slots in the static-field block.
    pub fn static_ref_offsets(&self) -> Vec<i32> {
        self.static_slots()
            .into_iter()
            .filter(|(_, k)| *k == Kind::Ref)
            // Cast: the block is far below 2 GiB.
            .map(|(o, _)| o as i32)
            .collect()
    }

    /// Whether static field `decl.name` is `final`.
    pub fn static_is_final(&self, decl: &str, name: &str) -> bool {
        self.class(decl).is_some_and(|cf| {
            cf.fields
                .iter()
                .any(|f| &*f.name == name && f.is_static() && f.is_final())
        })
    }

    /// `(id, span)`: ids `id..id + span` are `class` and its subclasses.
    pub fn class_id(&self, class: &str) -> Option<(u32, u32)> {
        self.class_ids.get(class).copied()
    }

    /// Ids of instantiated classes that are subtypes of `target`.
    pub fn instantiated_ids(&self, target: &str) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .instantiated
            .iter()
            .filter(|c| self.is_subtype(c, target))
            .filter_map(|c| self.class_id(c).map(|(id, _)| id))
            .collect();
        // Arrays are Cloneable and Serializable.
        if ARRAY_SUPERTYPES.contains(&target) {
            ids.extend(self.array_classes().into_iter().map(|(id, _)| id));
        }
        ids
    }

    /// Whether class id `id` is a reference array.
    pub fn is_ref_array_id(&self, id: u32) -> bool {
        id == REF_ARRAY_ID || (self.ref_array_ids.0..self.ref_array_ids.1).contains(&id)
    }

    /// The class library's `Class` has the layout the builder lays out.
    fn check_class_layout(&self) -> Result<(), BuildError> {
        let at = |f: &str| self.field(CLASS, f).map(|(off, _)| off as usize);
        if at("name") != Ok(CLASS_NAME_OFFSET)
            || at("kind") != Ok(CLASS_KIND_OFFSET)
            || at("superclass") != Ok(CLASS_SUPER_OFFSET)
            || at("componentType") != Ok(CLASS_COMPONENT_OFFSET)
            || at("arrayType") != Ok(CLASS_ARRAY_TYPE_OFFSET)
            || at("id") != Ok(CLASS_ID_OFFSET)
            || at("interfaces") != Ok(CLASS_INTERFACES_OFFSET)
            || self.instance_size(CLASS) as usize != CLASS_BYTES
        {
            return Err(err("java.lang.Class layout does not match layout::CLASS_*"));
        }
        Ok(())
    }

    /// `Class.getModifiers` of type `desc`: a nested class's flags from its
    /// `InnerClasses` entry, else the class flags without `ACC_SUPER`; an array
    /// is `abstract final` with its element's visibility.
    fn modifiers(&self, desc: &str) -> u16 {
        const ABSTRACT_FINAL: u16 = 0x0400 | 0x0010;
        if let Some(element) = desc.strip_prefix('[') {
            let element_mods = if element.len() == 1 {
                0x0001
            } else {
                self.modifiers(element)
            };
            return (element_mods & 0x0007) | ABSTRACT_FINAL;
        }
        let Some(name) = desc.strip_prefix('L').and_then(|d| d.strip_suffix(';')) else {
            return 0x0001 | ABSTRACT_FINAL;
        };
        let Some(cf) = self.class(name) else {
            // A lambda's: final and synthetic.
            return 0x1010;
        };
        let inner = cf.attributes.iter().find_map(|a| match a.as_decoded() {
            Some(cratonvm_reader::attribute::Attribute::InnerClasses(entries)) => entries
                .iter()
                .find(|e| cf.constant_pool.get_class_name(e.inner_class_info_index) == Some(name))
                .map(|e| e.inner_class_access_flags),
            _ => None,
        });
        // ACC_SUPER, and the module/identity bits Class.getModifiers drops.
        inner.unwrap_or(cf.access_flags.bits() & !0x0020) & 0x7FFF & !0x0020
    }

    /// The `Class` object fields of every class id: name, `Class.kind` and
    /// the superclass's id (none for `Object`, interfaces and unused ids).
    pub fn class_rows(&self) -> Vec<ClassRow> {
        let object = self.class_id(OBJECT).map(|(id, _)| id);
        let mut rows: Vec<ClassRow> = self
            .class_names
            .iter()
            .map(|name| ClassRow {
                name: name.clone(),
                kind: CLASS_KIND_CLASS,
                superclass: None,
                component: None,
                array_type: None,
                interfaces: Vec::new(),
            })
            .collect();
        for (class, &(id, _)) in &self.class_ids {
            let row = &mut rows[id as usize];
            let interfaces: Vec<String> = match (self.class(class), self.lambda_index.get(class)) {
                (Some(c), _) => c.interfaces.iter().map(|i| i.to_string()).collect(),
                (None, Some(&l)) => std::iter::once(self.lambdas[l].interface.clone())
                    .chain(self.lambdas[l].markers.iter().cloned())
                    .collect(),
                _ => Vec::new(),
            };
            let ids = interfaces.iter().filter_map(|i| self.class_id(i));
            row.interfaces = ids.map(|(id, _)| id).collect();
            row.kind |=
                u32::from(self.modifiers(&format!("L{class};"))) << CLASS_KIND_MODIFIERS_SHIFT;
            if self.class(class).is_some() && !self.is_jdk(class) && !self.is_classlib(class) {
                row.kind |= cratonvm_substrate::layout::CLASS_KIND_APP;
            }
            if self.class(class).is_some_and(|c| c.is_interface()) {
                row.kind |= CLASS_KIND_INTERFACE;
            } else {
                row.superclass = self
                    .super_of(class)
                    .and_then(|s| self.class_id(&s))
                    .map(|(s, _)| s);
            }
        }
        for (id, desc) in self.array_classes() {
            let row = &mut rows[id as usize];
            row.kind =
                CLASS_KIND_ARRAY | u32::from(self.modifiers(&desc)) << CLASS_KIND_MODIFIERS_SHIFT;
            row.superclass = object;
            row.component = component_type(&desc).and_then(|c| self.type_id(c));
        }
        rows[STRING_ID as usize].superclass = object;
        // Each type's array class, where the image has one.
        for (id, _) in self.array_classes() {
            if let Some(component) = rows[id as usize].component {
                rows[component as usize].array_type = Some(id);
            }
        }
        rows
    }

    /// Every array class id with its descriptor: primitive arrays,
    /// `Object[]` and the image's other reference arrays.
    pub fn array_classes(&self) -> Vec<(u32, String)> {
        let mut out: Vec<(u32, String)> = ["[Z", "[C", "[F", "[D", "[B", "[S", "[I", "[J"]
            .into_iter()
            .filter_map(|d| primitive_array_class_id(d).map(|id| (id, d.to_string())))
            .collect();
        out.push((REF_ARRAY_ID, OBJECT_ARRAY.into()));
        out.extend(self.array_ids.iter().map(|(d, &id)| (id, d.clone())));
        out
    }

    /// Class id of type `t`: a class's internal name or an array
    /// descriptor; `None` for primitives and types outside the image.
    pub fn type_id(&self, t: &str) -> Option<u32> {
        if t.starts_with('[') {
            self.array_id(t)
        } else {
            self.class_id(t).map(|(id, _)| id)
        }
    }

    /// Class id of array type `desc`.
    pub fn array_id(&self, desc: &str) -> Option<u32> {
        if desc == OBJECT_ARRAY {
            return Some(REF_ARRAY_ID);
        }
        primitive_array_class_id(desc).or_else(|| self.array_ids.get(desc).copied())
    }

    /// Record reference-array type `desc` and its component array types,
    /// loading the element class.
    fn note_array(&mut self, desc: &str) -> Result<(), BuildError> {
        let mut at = desc;
        while let Some(c) = component_type(at) {
            if at != OBJECT_ARRAY && primitive_array_class_id(at).is_none() {
                self.array_types.insert(at.to_string());
            }
            if c.starts_with('[') {
                at = c;
            } else {
                if c.len() > 1 {
                    self.load(c)?;
                }
                break;
            }
        }
        Ok(())
    }

    /// Whether a value of type `s` may be assigned to type `t` (JLS 5.2
    /// over class names and array descriptors): arrays are covariant in
    /// their reference element type and are `Object`, `Cloneable` and
    /// `Serializable`.
    pub fn type_assignable(&self, s: &str, t: &str) -> bool {
        if s == t || t == OBJECT {
            return true;
        }
        match (component_type(s), component_type(t)) {
            (Some(sc), Some(tc)) => sc.len() > 1 && tc.len() > 1 && self.type_assignable(sc, tc),
            (Some(_), None) => ARRAY_SUPERTYPES.contains(&t),
            (None, Some(_)) => false,
            (None, None) => self.is_subtype(s, t),
        }
    }

    /// Ids of the array classes assignable to `t`.
    pub fn array_ids_assignable_to(&self, t: &str) -> Vec<u32> {
        self.array_classes()
            .into_iter()
            .filter(|(_, d)| self.type_assignable(d, t))
            .map(|(id, _)| id)
            .collect()
    }

    /// The descriptor of array class id `id`.
    pub fn array_desc(&self, id: u32) -> Option<String> {
        self.array_classes()
            .into_iter()
            .find(|&(i, _)| i == id)
            .map(|(_, d)| d)
    }

    /// Class id of the class constant `name` (internal name or array
    /// descriptor).
    pub fn constant_class_id(&self, name: &str) -> Option<u32> {
        self.type_id(name)
    }

    /// The loaded `String`'s fields sit where the substrate expects them.
    fn check_string_layout(&self) -> Result<(), BuildError> {
        let at = |f: &str| self.field(STRING, f).map(|(off, _)| off as usize);
        if at("value") != Ok(STRING_VALUE_OFFSET)
            || at("coder") != Ok(STRING_CODER_OFFSET)
            || self.instance_size(STRING) as usize != STRING_BYTES
        {
            return Err(err(
                "this JDK's java.lang.String layout is not the one the image runtime expects",
            ));
        }
        Ok(())
    }

    /// The class ids a [`World::dispatch_table`] row's receiver stands
    /// for: [`ARRAYS`] is every array class, any other class itself.
    pub fn receiver_ids(&self, class: &str) -> Option<Vec<u32>> {
        if class == ARRAYS {
            return Some(self.array_classes().into_iter().map(|(id, _)| id).collect());
        }
        self.class_id(class).map(|(id, _)| vec![id])
    }

    /// Dense ids in preorder of the class tree; static-field slots.
    fn seal(&mut self) -> Result<(), BuildError> {
        let mut names: Vec<String> = self
            .classes
            .iter()
            .filter(|(_, c)| c.is_some())
            .map(|(n, _)| n.clone())
            .collect();
        names.extend(self.lambdas.iter().map(|l| l.class.clone()));
        names.sort();
        let known: BTreeSet<&String> = names.iter().collect();
        let parent = |n: &String| self.super_of(n).filter(|s| known.contains(s));
        let mut children: HashMap<Option<String>, Vec<String>> = HashMap::new();
        // `String` (final) has the substrate's fixed id instead.
        for n in names.iter().filter(|n| *n != STRING) {
            children.entry(parent(n)).or_default().push(n.clone());
        }
        let mut next = FIRST_CLASS_ID;
        let mut order = Vec::new();
        // Iterative preorder; a class's span is fixed once its subtree is numbered.
        fn visit(
            n: &String,
            children: &HashMap<Option<String>, Vec<String>>,
            next: &mut u32,
            out: &mut Vec<(String, u32, u32)>,
        ) {
            let id = *next;
            *next += 1;
            let slot = out.len();
            out.push((n.clone(), id, 0));
            for c in children.get(&Some(n.clone())).into_iter().flatten() {
                visit(c, children, next, out);
            }
            out[slot].2 = *next - id;
        }
        for root in children.get(&None).cloned().unwrap_or_default() {
            visit(&root, &children, &mut next, &mut order);
        }
        // Reference-array types follow the class tree.
        let first_array = next;
        for desc in &self.array_types {
            self.array_ids.insert(desc.clone(), next);
            next += 1;
        }
        self.ref_array_ids = (first_array, next);
        self.class_names = vec![String::new(); next as usize];
        for (desc, &id) in &self.array_ids {
            self.class_names[id as usize] = desc.replace('/', ".");
        }
        // Built-in ids (`layout`): strings and arrays.
        for (id, name) in BUILTIN_NAMES {
            self.class_names[id as usize] = name.into();
        }
        self.check_class_layout()?;
        if self.class(STRING).is_some() {
            self.check_string_layout()?;
            let referent = self
                .field(REFERENCE, "referent")
                .map(|(off, _)| off as usize);
            if referent.is_ok_and(|off| off != REFERENT_OFFSET) {
                return Err(err("this JDK's Reference.referent is not its first field"));
            }
            order.push((STRING.into(), STRING_ID, 1));
        }
        for (n, id, span) in order {
            self.class_names[id as usize] = n.replace('/', ".");
            self.class_ids.insert(n, (id, span));
        }
        for n in &names {
            let Some(cf) = self.class(n).cloned() else {
                continue;
            };
            for f in cf.fields.iter().filter(|f| f.is_static()) {
                // A float is its bits in an int slot, a double in a long one.
                let kind = match f.descriptor.as_bytes()[0] {
                    b'L' | b'[' => Kind::Ref,
                    b'J' | b'D' => Kind::Long,
                    _ => Kind::Int,
                };
                // Cast: a static block far below 4 GiB.
                let off = self.statics_init.len() as u32;
                let mut init = 0i64;
                for a in &f.attributes {
                    if let Some(Attribute::ConstantValue {
                        constant_value_index,
                    }) = a.as_decoded()
                    {
                        init = match cf.constant_pool.get(*constant_value_index) {
                            Some(ConstantPoolEntry::Integer(v)) => i64::from(*v),
                            Some(ConstantPoolEntry::Long(v)) => v.get(),
                            Some(ConstantPoolEntry::Float(v)) => fp::f_slot(*v),
                            Some(ConstantPoolEntry::Double(v)) => fp::d_slot(v.get()),
                            _ => 0,
                        };
                    }
                }
                self.statics_init.extend_from_slice(&init.to_le_bytes());
                self.statics
                    .insert((n.clone(), f.name.to_string()), (off, kind));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
