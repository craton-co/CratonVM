// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The native-image tracing agent
//! (`-agentlib:native-image-agent=config-output-dir=<dir>`): while an
//! application runs on the VM, it records the reflection, dynamic proxies,
//! method-handle and var-handle lookups and classpath resources the
//! application uses, and keeps `<dir>/reachability-metadata.json` current,
//! in the format `build-image` reads (`aot/src/metadata.rs`;
//! `docs/feature-designs/native-image-mode.md`, Phase 4).
//!
//! It watches interpreted method entries (`jvmti_events`' entry chokepoint)
//! of a fixed set of JDK entry points (`Class.forName`, the `Class` member
//! lookups, `ClassLoader.getResource`, `Proxy.newProxyInstance`,
//! `MethodHandles.Lookup.find*`), and records one only when the code asking
//! is the application's: the first caller outside the entry point's own
//! forwarding classes is not a JDK class. The launcher turns the JIT off
//! while the agent runs, so every call is interpreted. The file is rewritten
//! whenever something new is recorded, so an exit at any point loses
//! nothing.
//!
//! shortcut: no conditions (entries apply unconditionally), no JNI,
//! serialization or `Unsafe` lookups, method-handle lookups register every
//! overload of the name, and the output replaces the file rather than
//! merging with it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::threading::JvmThread;
use crate::types::Value;
use crate::vm::SharedVm;

/// Whether any VM of this process runs the agent: the entry chokepoint's
/// one relaxed load.
pub static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Arm the entry hook (the launcher, for a VM configured with
/// `native_image_agent_dir`).
pub fn enable() {
    ACTIVE.store(true, Ordering::Relaxed);
}

/// The output file's name in the configured directory.
pub const FILE: &str = "reachability-metadata.json";

/// What the application asked for, in the metadata's terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A type by name (`Class.forName`).
    Type(String),
    /// Every member of a kind: `allDeclaredMethods` and the others.
    All(String, &'static str),
    /// A method or constructor (`<init>`), with its parameter types when
    /// known.
    Method(String, String, Option<Vec<String>>),
    Field(String, String),
    /// A proxy class's interfaces, in order.
    Proxy(Vec<String>),
    /// A resource name (no leading `/`).
    Resource(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TypeEntry {
    all: BTreeSet<&'static str>,
    methods: BTreeSet<(String, Option<Vec<String>>)>,
    fields: BTreeSet<String>,
}

/// Everything recorded so far, each entry once.
#[derive(Debug, Default)]
pub struct Recorder {
    types: BTreeMap<String, TypeEntry>,
    /// In first-use order: `build-image` numbers proxy classes in
    /// registration order, as HotSpot numbers them in creation order.
    proxies: Vec<Vec<String>>,
    resources: BTreeSet<String>,
}

impl Recorder {
    /// Record `event`; whether it added anything.
    pub fn record(&mut self, event: Event) -> bool {
        match event {
            Event::Type(t) => {
                if self.types.contains_key(&t) {
                    return false;
                }
                self.types.insert(t, TypeEntry::default());
                true
            }
            Event::All(t, what) => self.types.entry(t).or_default().all.insert(what),
            Event::Method(t, name, params) => self
                .types
                .entry(t)
                .or_default()
                .methods
                .insert((name, params)),
            Event::Field(t, name) => self.types.entry(t).or_default().fields.insert(name),
            Event::Proxy(interfaces) => {
                if self.proxies.contains(&interfaces) {
                    return false;
                }
                self.proxies.push(interfaces);
                true
            }
            Event::Resource(name) => self.resources.insert(name),
        }
    }

    /// The `reachability-metadata.json` text.
    pub fn to_json(&self) -> String {
        use serde_json::{json, Map, Value as J};
        let mut reflection = Vec::new();
        for (t, e) in &self.types {
            let mut o = Map::new();
            o.insert("type".into(), J::from(t.as_str()));
            for what in &e.all {
                o.insert((*what).into(), J::Bool(true));
            }
            if !e.methods.is_empty() {
                let methods: Vec<J> = e
                    .methods
                    .iter()
                    .map(|(name, params)| match params {
                        Some(p) => json!({ "name": name, "parameterTypes": p }),
                        None => json!({ "name": name }),
                    })
                    .collect();
                o.insert("methods".into(), J::Array(methods));
            }
            if !e.fields.is_empty() {
                let fields: Vec<J> = e.fields.iter().map(|f| json!({ "name": f })).collect();
                o.insert("fields".into(), J::Array(fields));
            }
            reflection.push(J::Object(o));
        }
        for p in &self.proxies {
            reflection.push(json!({ "type": { "proxy": p } }));
        }
        let resources: Vec<J> = self
            .resources
            .iter()
            .map(|r| json!({ "glob": r }))
            .collect();
        let doc = json!({ "reflection": reflection, "resources": resources });
        let mut text = serde_json::to_string_pretty(&doc).unwrap_or_default();
        text.push('\n');
        text
    }
}

/// One VM's agent: where it writes and what it recorded.
struct Agent {
    dir: PathBuf,
    recorder: Mutex<Recorder>,
}

impl Agent {
    fn record(&self, event: Event) {
        let mut r = self.recorder.lock().unwrap_or_else(|p| p.into_inner());
        if r.record(event) {
            if let Err(e) = write_atomically(&self.dir, &r.to_json()) {
                tracing::warn!(
                    "native-image agent: cannot write {}: {e}",
                    self.dir.join(FILE).display()
                );
            }
        }
    }
}

fn write_atomically(dir: &Path, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{FILE}.tmp"));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, dir.join(FILE))
}

/// Agents by VM identity (an identity is never reused).
fn agent_for(vm: usize, dir: &Path) -> Arc<Agent> {
    static AGENTS: OnceLock<Mutex<Vec<(usize, Arc<Agent>)>>> = OnceLock::new();
    let mut all = AGENTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some((_, a)) = all.iter().find(|(id, _)| *id == vm) {
        return a.clone();
    }
    let a = Arc::new(Agent {
        dir: dir.to_path_buf(),
        recorder: Mutex::new(Recorder::default()),
    });
    all.push((vm, a.clone()));
    a
}

/// What an entry point's arguments mean: local slots of the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hook {
    /// `Class.forName(name, ...)`.
    ForName,
    /// A `Class` member listing on the receiver.
    All(&'static str),
    /// `Class.get[Declared]Method(name, types)`.
    Method,
    /// `Class.get[Declared]Constructor(types)`.
    Constructor,
    /// `Class.get[Declared]Field(name)`.
    Field,
    /// `ClassLoader.getResource[s](name)`.
    Resource,
    /// `ClassLoader.loadClass(name)`.
    LoadClass,
    /// `Proxy.newProxyInstance(loader, interfaces, h)`, `getProxyClass`.
    Proxy,
    /// `Lookup.find{Virtual,Static,Special}(refc, name, type)`.
    LookupMethod,
    /// `Lookup.findConstructor(refc, type)`.
    LookupConstructor,
    /// `Lookup.find{Getter,Setter,StaticGetter,StaticSetter,VarHandle,
    /// StaticVarHandle}(refc, name, type)`.
    LookupField,
}

/// The hook of entry point `class.name desc`, and the classes whose frames
/// forward to it (skipped when looking for the asking code).
fn hook(class: &str, name: &str, desc: &str) -> Option<(Hook, &'static [&'static str])> {
    const CLASS: &[&str] = &["java/lang/Class"];
    const LOADER: &[&str] = &[
        "java/lang/Class",
        "java/lang/ClassLoader",
        "jdk/internal/loader/",
    ];
    const PROXY: &[&str] = &["java/lang/reflect/Proxy"];
    const LOOKUP: &[&str] = &["java/lang/invoke/MethodHandles$Lookup"];
    Some(match (class, name, desc) {
        ("java/lang/Class", "forName", "(Ljava/lang/String;)Ljava/lang/Class;")
        | ("java/lang/Class", "forName", "(Ljava/lang/String;ZLjava/lang/ClassLoader;)Ljava/lang/Class;") => {
            (Hook::ForName, CLASS)
        }
        ("java/lang/Class", "getDeclaredMethods", "()[Ljava/lang/reflect/Method;") => {
            (Hook::All("allDeclaredMethods"), CLASS)
        }
        ("java/lang/Class", "getMethods", "()[Ljava/lang/reflect/Method;") => {
            (Hook::All("allPublicMethods"), CLASS)
        }
        ("java/lang/Class", "getDeclaredFields", "()[Ljava/lang/reflect/Field;") => {
            (Hook::All("allDeclaredFields"), CLASS)
        }
        ("java/lang/Class", "getFields", "()[Ljava/lang/reflect/Field;") => (Hook::All("allPublicFields"), CLASS),
        ("java/lang/Class", "getDeclaredConstructors", "()[Ljava/lang/reflect/Constructor;") => {
            (Hook::All("allDeclaredConstructors"), CLASS)
        }
        ("java/lang/Class", "getConstructors", "()[Ljava/lang/reflect/Constructor;") => {
            (Hook::All("allPublicConstructors"), CLASS)
        }
        (
            "java/lang/Class",
            "getDeclaredMethod" | "getMethod",
            "(Ljava/lang/String;[Ljava/lang/Class;)Ljava/lang/reflect/Method;",
        ) => (Hook::Method, CLASS),
        (
            "java/lang/Class",
            "getDeclaredConstructor" | "getConstructor",
            "([Ljava/lang/Class;)Ljava/lang/reflect/Constructor;",
        ) => (Hook::Constructor, CLASS),
        ("java/lang/Class", "getDeclaredField" | "getField", "(Ljava/lang/String;)Ljava/lang/reflect/Field;") => {
            (Hook::Field, CLASS)
        }
        ("java/lang/ClassLoader", "loadClass", "(Ljava/lang/String;)Ljava/lang/Class;") => (Hook::LoadClass, LOADER),
        ("java/lang/ClassLoader", "getResource", "(Ljava/lang/String;)Ljava/net/URL;")
        | ("java/lang/ClassLoader", "getResources", "(Ljava/lang/String;)Ljava/util/Enumeration;") => {
            (Hook::Resource, LOADER)
        }
        (
            "java/lang/reflect/Proxy",
            "newProxyInstance",
            "(Ljava/lang/ClassLoader;[Ljava/lang/Class;Ljava/lang/reflect/InvocationHandler;)Ljava/lang/Object;",
        )
        | (
            "java/lang/reflect/Proxy",
            "getProxyClass",
            "(Ljava/lang/ClassLoader;[Ljava/lang/Class;)Ljava/lang/Class;",
        ) => (Hook::Proxy, PROXY),
        (
            "java/lang/invoke/MethodHandles$Lookup",
            "findVirtual" | "findStatic",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;",
        )
        | (
            "java/lang/invoke/MethodHandles$Lookup",
            "findSpecial",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/Class;)Ljava/lang/invoke/MethodHandle;",
        ) => (Hook::LookupMethod, LOOKUP),
        (
            "java/lang/invoke/MethodHandles$Lookup",
            "findConstructor",
            "(Ljava/lang/Class;Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/MethodHandle;",
        ) => (Hook::LookupConstructor, LOOKUP),
        (
            "java/lang/invoke/MethodHandles$Lookup",
            "findGetter" | "findSetter" | "findStaticGetter" | "findStaticSetter",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/MethodHandle;",
        )
        | (
            "java/lang/invoke/MethodHandles$Lookup",
            "findVarHandle" | "findStaticVarHandle",
            "(Ljava/lang/Class;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
        ) => (Hook::LookupField, LOOKUP),
        _ => return None,
    })
}

/// Whether internal class `name` belongs to the JDK.
fn is_jdk(name: &str) -> bool {
    ["java/", "javax/", "jdk/", "sun/", "com/sun/"]
        .iter()
        .any(|p| name.starts_with(p))
}

/// Whether the code asking (the first caller below the entry point whose
/// class is not one of `forwarding`) is the application's.
fn asked_by_application<'a>(callers: impl Iterator<Item = &'a str>, forwarding: &[&str]) -> bool {
    for class in callers {
        if forwarding.iter().any(|f| class.starts_with(f)) {
            continue;
        }
        return !is_jdk(class);
    }
    false
}

/// The entry chokepoint's hook: record the frame just pushed on `thread`
/// if it is a watched entry point the application called.
pub(crate) fn on_entry(vm: usize, thread: &JvmThread) {
    let depth = thread.frames.len();
    if depth == 0 {
        return;
    }
    let frame = &thread.frames[depth - 1];
    let Some((hook, forwarding)) = hook(
        frame.class_name(),
        frame.method_name(),
        frame.method_descriptor(),
    ) else {
        return;
    };
    let callers = (0..depth - 1).rev().map(|i| thread.frames[i].class_name());
    if !asked_by_application(callers, forwarding) {
        return;
    }
    let shared = match crate::native::jni::calling_thread_vm() {
        Some(s) if s.vm_identity == vm => s,
        _ => match crate::native::jni::vm_for_identity(vm) {
            Some(s) => s,
            None => return,
        },
    };
    let Some(dir) = shared.config.native_image_agent_dir.clone() else {
        return;
    };
    let local = |i: u16| match frame.get_local(i) {
        Value::Object(Some(r)) => Some(r),
        _ => None,
    };
    let string = |i: u16| local(i).and_then(|r| crate::vm::read_java_string(&shared.mem.heap, r));
    let class = |i: u16| local(i).and_then(|r| mirror_name(&shared, r));
    let classes = |i: u16| local(i).map(|r| class_array(&shared, r));
    let event = match hook {
        Hook::ForName => string(0).map(|n| Event::Type(n.replace('/', "."))),
        Hook::All(what) => class(0).map(|c| Event::All(c, what)),
        Hook::Method => class(0)
            .zip(string(1))
            .map(|(c, n)| Event::Method(c, n, Some(classes(2).unwrap_or_default()))),
        Hook::Constructor => class(0)
            .map(|c| Event::Method(c, "<init>".into(), Some(classes(1).unwrap_or_default()))),
        Hook::Field => class(0).zip(string(1)).map(|(c, n)| Event::Field(c, n)),
        Hook::LoadClass => string(1).map(|n| Event::Type(n.replace('/', "."))),
        Hook::Resource => string(1).map(|n| Event::Resource(n.trim_start_matches('/').to_string())),
        Hook::Proxy => classes(1).map(Event::Proxy),
        Hook::LookupMethod => class(1)
            .zip(string(2))
            .map(|(c, n)| Event::Method(c, n, None)),
        Hook::LookupConstructor => class(1).map(|c| Event::Method(c, "<init>".into(), None)),
        Hook::LookupField => class(1).zip(string(2)).map(|(c, n)| Event::Field(c, n)),
    };
    if let Some(event) = event {
        agent_for(vm, &dir).record(event);
    }
}

/// The Java name (`a.b.C`, `int`, `java.lang.String[]`) of a `Class` mirror.
fn mirror_name(shared: &SharedVm, mirror: crate::types::ObjectRef) -> Option<String> {
    if let Some(id) = crate::vm::class_id_from_mirror(shared, mirror) {
        let cm = shared.classes.class_manager.read();
        return Some(java_name(&cm.get_class(id)?.name));
    }
    for p in [
        "int", "long", "boolean", "double", "float", "char", "byte", "short", "void",
    ] {
        if crate::vm::try_get_or_create_primitive_mirror(shared, p) == Some(mirror) {
            return Some(p.to_string());
        }
    }
    None
}

/// An internal or descriptor class name in source form: `a/b/C` → `a.b.C`,
/// `[Ljava/lang/String;` → `java.lang.String[]`, `[I` → `int[]`.
fn java_name(internal: &str) -> String {
    let dims = internal.chars().take_while(|&c| c == '[').count();
    if dims == 0 {
        return internal.replace('/', ".");
    }
    let element = &internal[dims..];
    let base = match element {
        "Z" => "boolean".to_string(),
        "B" => "byte".to_string(),
        "C" => "char".to_string(),
        "S" => "short".to_string(),
        "I" => "int".to_string(),
        "J" => "long".to_string(),
        "F" => "float".to_string(),
        "D" => "double".to_string(),
        e => e
            .trim_start_matches('L')
            .trim_end_matches(';')
            .replace('/', "."),
    };
    base + &"[]".repeat(dims)
}

/// The names of a `Class[]`'s elements (an unnamable element ends the list).
fn class_array(shared: &SharedVm, array: crate::types::ObjectRef) -> Vec<String> {
    let heap = &shared.mem.heap;
    let mut out = Vec::new();
    for i in 0..heap.array_length(array) {
        match heap.get_array_element(array, i) {
            Ok(Value::Object(Some(m))) => match mirror_name(shared, m) {
                Some(n) => out.push(n),
                None => break,
            },
            _ => break,
        }
    }
    out
}

#[cfg(test)]
mod tests;
