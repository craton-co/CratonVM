// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Dynamic proxy classes, generated at build time as class files the
//! closed world then loads like any classpath class. The bytecode is what
//! the JDK's `ProxyGenerator` emits: each method boxes its arguments, calls
//! `InvocationHandler.invoke(proxy, m, args)` with the `Method` held in a
//! static field, and checks and unboxes the result; `RuntimeException`,
//! `Error` and the declared exceptions pass through, anything else is
//! wrapped in `UndeclaredThrowableException`. The `Method` fields come from
//! the reflective dispatcher (`CvmReflect.proxyMethod`).

use std::collections::HashMap;

use crate::compile::{boxing, descriptor_types};

/// One method a proxy class implements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyMethod {
    pub name: String,
    pub desc: String,
    /// The reflective member whose `Method` the handler receives.
    pub member: usize,
    /// Internal names of the checked exceptions the method declares.
    pub exceptions: Vec<String>,
}

const PROXY: &str = "java/lang/reflect/Proxy";
const HANDLER: &str = "java/lang/reflect/InvocationHandler";
const METHOD: &str = "Ljava/lang/reflect/Method;";

/// The class file of proxy class `name` implementing `interfaces`.
pub fn class_bytes(
    name: &str,
    interfaces: &[String],
    methods: &[ProxyMethod],
) -> Result<Vec<u8>, String> {
    let mut cp = Pool::default();
    let this = cp.class(name);
    let sup = cp.class(PROXY);
    let ifaces: Vec<u16> = interfaces.iter().map(|i| cp.class(i)).collect();
    let mut fields = Vec::new();
    for i in 0..methods.len() {
        fields.push(member_info(
            0x000A,
            cp.utf8(&format!("m{i}")),
            cp.utf8(METHOD),
            vec![0, 0],
        ));
    }
    let mut out_methods = Vec::new();
    // <init>(InvocationHandler): super(h).
    let mut c = Code::default();
    c.op(0x2A).op(0x2B);
    c.op(0xB7)
        .u2(cp.method_ref(PROXY, "<init>", "(Ljava/lang/reflect/InvocationHandler;)V"));
    c.op(0xB1);
    out_methods.push(c.method(
        &mut cp,
        0x0001,
        "<init>",
        "(Ljava/lang/reflect/InvocationHandler;)V",
        2,
        2,
    ));
    // <clinit>: mK = CvmReflect.proxyMethod(member).
    let mut c = Code::default();
    for (i, m) in methods.iter().enumerate() {
        let member =
            i16::try_from(m.member).map_err(|_| "too many reflective members for a proxy")?;
        c.op(0x11).u2(member as u16);
        c.op(0xB8).u2(cp.method_ref(
            "jdk/internal/reflect/CvmReflect",
            "proxyMethod",
            "(I)Ljava/lang/reflect/Method;",
        ));
        c.op(0xB3).u2(cp.field_ref(name, &format!("m{i}"), METHOD));
    }
    c.op(0xB1);
    out_methods.push(c.method(&mut cp, 0x0008, "<clinit>", "()V", 1, 0));
    for (i, m) in methods.iter().enumerate() {
        out_methods.push(proxy_method(&mut cp, name, i, m)?);
    }
    let ifaces = ifaces.iter().map(|i| i.to_be_bytes().to_vec()).collect();
    Ok(class_file(&cp, this, sup, [ifaces, fields, out_methods]))
}

/// A public final class of interfaces, fields and methods.
fn class_file(cp: &Pool, this: u16, sup: u16, members: [Vec<Vec<u8>>; 3]) -> Vec<u8> {
    let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 49];
    // Cast: a proxy class has far fewer than 65535 constants.
    out.extend(((cp.entries.len() + 1) as u16).to_be_bytes());
    for e in &cp.entries {
        out.extend(e);
    }
    out.extend(0x0031u16.to_be_bytes()); // public final super
    out.extend(this.to_be_bytes());
    out.extend(sup.to_be_bytes());
    for list in members {
        // Cast: as above.
        out.extend((list.len() as u16).to_be_bytes());
        for item in list {
            out.extend(item);
        }
    }
    out.extend(0u16.to_be_bytes());
    out
}

/// A label of a pattern `switch` (`SwitchBootstraps`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Label {
    Class(String),
    Text(String),
    /// An `int` or `char` constant, boxed in the selector.
    Number(i32),
    /// An enum constant, by its class and name.
    Constant(String, String),
}

/// The method of [`switch_bytes`]'s class: the index of the first label from
/// the second argument on that the first one matches, the number of labels
/// when none does, -1 for null.
pub const SELECT: (&str, &str) = ("select", "(Ljava/lang/Object;I)I");

/// Class `name` with the method [`SELECT`] over `labels`.
pub fn switch_bytes(name: &str, labels: &[Label]) -> Result<Vec<u8>, String> {
    let mut cp = Pool::default();
    let mut c = Code::default();
    let number = |i: usize| i16::try_from(i).map_err(|_| "too many switch labels");
    let jump = |c: &mut Code, op: u8| {
        c.op(op).u2(0);
        c.code.len() - 3
    };
    let land = |c: &mut Code, at: usize| -> Result<(), String> {
        let d = i16::try_from(c.code.len() - at).map_err(|_| "switch too long")?;
        c.code[at + 1..at + 3].copy_from_slice(&d.to_be_bytes());
        Ok(())
    };
    c.op(0x2A); // aload_0
    let not_null = jump(&mut c, 0xC7);
    c.op(0x02).op(0xAC); // iconst_m1, ireturn
    land(&mut c, not_null)?;
    for (i, label) in labels.iter().enumerate() {
        let i = number(i)? as u16;
        c.op(0x1B).op(0x11).u2(i); // iload_1, sipush i
        let mut misses = vec![jump(&mut c, 0xA3)]; // if_icmpgt
        c.op(0x2A);
        match label {
            Label::Class(class) => {
                c.op(0xC1).u2(cp.class(class));
                misses.push(jump(&mut c, 0x99)); // ifeq
            }
            Label::Text(text) => {
                c.op(0x13).u2(cp.string(text)); // ldc_w
                c.op(0x5F); // swap
                c.op(0xB6)
                    .u2(cp.method_ref("java/lang/Object", "equals", "(Ljava/lang/Object;)Z"));
                misses.push(jump(&mut c, 0x99));
            }
            Label::Number(n) => {
                c.op(0x13).u2(cp.int(*n));
                c.op(0xB8).u2(cp.method_ref(
                    "jdk/internal/reflect/CvmSwitch",
                    "is",
                    "(Ljava/lang/Object;I)Z",
                ));
                misses.push(jump(&mut c, 0x99));
            }
            Label::Constant(class, constant) => {
                c.op(0xB2)
                    .u2(cp.field_ref(class, constant, &format!("L{class};")));
                misses.push(jump(&mut c, 0xA6)); // if_acmpne
            }
        }
        c.op(0x11).u2(i).op(0xAC);
        for m in misses {
            land(&mut c, m)?;
        }
    }
    c.op(0x11).u2(number(labels.len())? as u16).op(0xAC);
    let method = c.method(&mut cp, 0x0009, SELECT.0, SELECT.1, 2, 2);
    let this = cp.class(name);
    let sup = cp.class("java/lang/Object");
    Ok(class_file(&cp, this, sup, [vec![], vec![], vec![method]]))
}

/// `public final R name(params)`: call the handler and convert its result.
fn proxy_method(cp: &mut Pool, class: &str, i: usize, m: &ProxyMethod) -> Result<Vec<u8>, String> {
    let (params, ret) = descriptor_types(&m.desc)?;
    let mut c = Code::default();
    c.op(0x2A);
    c.op(0xB4)
        .u2(cp.field_ref(PROXY, "h", "Ljava/lang/reflect/InvocationHandler;"));
    c.op(0x2A);
    c.op(0xB2).u2(cp.field_ref(class, &format!("m{i}"), METHOD));
    let mut slot = 1u16;
    if params.is_empty() {
        c.op(0x01); // aconst_null, as the JDK passes for no arguments
    } else {
        // Cast: a method has at most 255 parameters.
        c.op(0x11).u2(params.len() as u16);
        c.op(0xBD).u2(cp.class("java/lang/Object"));
        for (k, p) in params.iter().enumerate() {
            c.op(0x59);
            // Cast: as above.
            c.op(0x11).u2(k as u16);
            let load = match p.as_bytes()[0] {
                b'J' => 0x16,
                b'F' => 0x17,
                b'D' => 0x18,
                b'L' | b'[' => 0x19,
                _ => 0x15,
            };
            let index =
                u8::try_from(slot).map_err(|_| "proxy method has too many parameter slots")?;
            c.op(load).op(index);
            slot += if p == "J" || p == "D" { 2 } else { 1 };
            if let Some((wrapper, _)) = boxing(p) {
                c.op(0xB8)
                    .u2(cp.method_ref(wrapper, "valueOf", &format!("({p})L{wrapper};")));
            }
            c.op(0x53);
        }
    }
    c.op(0xB9).u2(cp.imethod_ref(
        HANDLER,
        "invoke",
        "(Ljava/lang/Object;Ljava/lang/reflect/Method;[Ljava/lang/Object;)Ljava/lang/Object;",
    ));
    c.op(4).op(0);
    match ret.as_deref() {
        None => {
            c.op(0x57).op(0xB1);
        }
        Some(r) => match boxing(r) {
            Some((wrapper, value)) => {
                c.op(0xC0).u2(cp.class(wrapper));
                c.op(0xB6)
                    .u2(cp.method_ref(wrapper, value, &format!("(){r}")));
                c.op(match r {
                    "J" => 0xAD,
                    "F" => 0xAE,
                    "D" => 0xAF,
                    _ => 0xAC,
                });
            }
            None => {
                let target = r
                    .strip_prefix('L')
                    .and_then(|t| t.strip_suffix(';'))
                    .unwrap_or(r);
                c.op(0xC0).u2(cp.class(target));
                c.op(0xB0);
            }
        },
    }
    // Cast: a proxy method's code is a few hundred bytes.
    let end = c.code.len() as u16;
    c.op(0xBF); // rethrow handler
    let wrap = c.code.len() as u16;
    let local = u8::try_from(slot).map_err(|_| "proxy method has too many parameter slots")?;
    c.op(0x3A).op(local);
    c.op(0xBB)
        .u2(cp.class("java/lang/reflect/UndeclaredThrowableException"));
    c.op(0x59).op(0x19).op(local);
    c.op(0xB7).u2(cp.method_ref(
        "java/lang/reflect/UndeclaredThrowableException",
        "<init>",
        "(Ljava/lang/Throwable;)V",
    ));
    c.op(0xBF);
    for passes in ["java/lang/RuntimeException", "java/lang/Error"]
        .into_iter()
        .chain(m.exceptions.iter().map(String::as_str))
    {
        c.handlers.push((0, end, end, cp.class(passes)));
    }
    c.handlers
        .push((0, end, wrap, cp.class("java/lang/Throwable")));
    Ok(c.method(cp, 0x0011, &m.name, &m.desc, 12, slot + 1))
}

fn member_info(access: u16, name: u16, desc: u16, attributes: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(access.to_be_bytes());
    out.extend(name.to_be_bytes());
    out.extend(desc.to_be_bytes());
    out.extend(attributes);
    out
}

#[derive(Default)]
struct Code {
    code: Vec<u8>,
    /// start, end, handler, catch class.
    handlers: Vec<(u16, u16, u16, u16)>,
}

impl Code {
    fn op(&mut self, b: u8) -> &mut Self {
        self.code.push(b);
        self
    }

    fn u2(&mut self, v: u16) -> &mut Self {
        self.code.extend(v.to_be_bytes());
        self
    }

    fn method(
        &self,
        cp: &mut Pool,
        access: u16,
        name: &str,
        desc: &str,
        stack: u16,
        locals: u16,
    ) -> Vec<u8> {
        let mut attr = Vec::new();
        attr.extend(stack.to_be_bytes());
        attr.extend(locals.to_be_bytes());
        // Cast: as above.
        attr.extend((self.code.len() as u32).to_be_bytes());
        attr.extend(&self.code);
        attr.extend((self.handlers.len() as u16).to_be_bytes());
        for (s, e, h, c) in &self.handlers {
            for v in [s, e, h, c] {
                attr.extend(v.to_be_bytes());
            }
        }
        attr.extend(0u16.to_be_bytes());
        let mut attributes = Vec::new();
        attributes.extend(1u16.to_be_bytes());
        attributes.extend(cp.utf8("Code").to_be_bytes());
        attributes.extend((attr.len() as u32).to_be_bytes());
        attributes.extend(attr);
        member_info(access, cp.utf8(name), cp.utf8(desc), attributes)
    }
}

/// A constant pool, each entry once.
#[derive(Default)]
struct Pool {
    entries: Vec<Vec<u8>>,
    index: HashMap<Vec<u8>, u16>,
}

impl Pool {
    fn add(&mut self, entry: Vec<u8>) -> u16 {
        if let Some(&i) = self.index.get(&entry) {
            return i;
        }
        // Cast: as above.
        let i = (self.entries.len() + 1) as u16;
        self.index.insert(entry.clone(), i);
        self.entries.push(entry);
        i
    }

    /// shortcut: names are written as UTF-8, which equals modified UTF-8
    /// except for NUL and supplementary characters.
    fn utf8(&mut self, s: &str) -> u16 {
        let mut e = vec![1];
        // Cast: names are far shorter than 65535 bytes.
        e.extend((s.len() as u16).to_be_bytes());
        e.extend(s.as_bytes());
        self.add(e)
    }

    fn class(&mut self, name: &str) -> u16 {
        let n = self.utf8(name);
        let mut e = vec![7];
        e.extend(n.to_be_bytes());
        self.add(e)
    }

    fn string(&mut self, s: &str) -> u16 {
        let n = self.utf8(s);
        let mut e = vec![8];
        e.extend(n.to_be_bytes());
        self.add(e)
    }

    fn int(&mut self, v: i32) -> u16 {
        let mut e = vec![3];
        e.extend(v.to_be_bytes());
        self.add(e)
    }

    fn reference(&mut self, tag: u8, class: &str, name: &str, desc: &str) -> u16 {
        let c = self.class(class);
        let (n, d) = (self.utf8(name), self.utf8(desc));
        let mut nat = vec![12];
        nat.extend(n.to_be_bytes());
        nat.extend(d.to_be_bytes());
        let nat = self.add(nat);
        let mut e = vec![tag];
        e.extend(c.to_be_bytes());
        e.extend(nat.to_be_bytes());
        self.add(e)
    }

    fn field_ref(&mut self, class: &str, name: &str, desc: &str) -> u16 {
        self.reference(9, class, name, desc)
    }

    fn method_ref(&mut self, class: &str, name: &str, desc: &str) -> u16 {
        self.reference(10, class, name, desc)
    }

    fn imethod_ref(&mut self, class: &str, name: &str, desc: &str) -> u16 {
        self.reference(11, class, name, desc)
    }
}

#[cfg(test)]
mod tests;
