// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Reflection that code does with constants: `C.class.getMethod("m",
//! int.class)`, `Class.forName("C")`. What it names needs no metadata.

use std::collections::HashMap;

use cratonvm_reader::constant_pool::ConstantPoolEntry;
use cratonvm_reader::ClassFile;

use crate::insn::{insn_len, local_operand};

/// A class that code looks up by name, or a method or constructor of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lookup {
    pub class: String,
    /// Name, parameter descriptors, and whether inherited ones count; with
    /// none, a class is created and its fields read. `["field"]` for a field.
    pub member: Option<(String, Vec<String>, bool)>,
}

#[derive(Debug, Clone)]
enum V {
    Other,
    Null,
    Int(i32),
    Text(String),
    /// A descriptor.
    Class(String),
    /// An array of classes.
    Classes(usize),
}

fn primitive(wrapper: &str) -> Option<&'static str> {
    Some(match wrapper.strip_prefix("java/lang/")? {
        "Boolean" => "Z",
        "Byte" => "B",
        "Character" => "C",
        "Short" => "S",
        "Integer" => "I",
        "Long" => "J",
        "Float" => "F",
        "Double" => "D",
        "Void" => "V",
        _ => return None,
    })
}

fn descriptor(class: &str) -> String {
    if class.starts_with('[') {
        class.to_string()
    } else {
        format!("L{class};")
    }
}

/// The method or constructor (not `named`) that the operands of a lookup say.
fn method(
    pop: &mut impl FnMut() -> V,
    arrays: &[Vec<Option<String>>],
    named: bool,
    inherited: bool,
) -> Option<Lookup> {
    let parameters = match pop() {
        V::Null => Some(Vec::new()),
        V::Classes(a) => arrays[a].iter().cloned().collect(),
        _ => None,
    };
    let name = match named.then(&mut *pop) {
        Some(V::Text(t)) => Some(t),
        Some(_) => None,
        None => Some("<init>".to_string()),
    };
    let class = match pop() {
        V::Class(c) => c.strip_prefix('L').map(|c| c.trim_end_matches(';').into()),
        _ => None,
    };
    Some(Lookup {
        class: class?,
        member: Some((name?, parameters?, inherited)),
    })
}

/// The constant lookups in `code`, which is followed in a straight line.
pub fn lookups(cf: &ClassFile, code: &[u8]) -> Vec<Lookup> {
    let pool = &cf.constant_pool;
    let mut out = Vec::new();
    let mut arrays: Vec<Vec<Option<String>>> = Vec::new();
    let mut locals: HashMap<usize, V> = HashMap::new();
    let mut stack: Vec<V> = Vec::new();
    let mut at = 0;
    while at < code.len() {
        let Ok(len) = insn_len(code, at) else {
            break;
        };
        let wide = || u16::from_be_bytes([code[at + 1], code[at + 2]]);
        let mut pop = || stack.pop().unwrap_or(V::Other);
        let (op, operand) = local_operand(code, at);
        let local = match op {
            0x2A..=0x2D => Some(usize::from(op - 0x2A)),
            0x4B..=0x4E => Some(usize::from(op - 0x4B)),
            _ => operand,
        };
        match op {
            0x01 => stack.push(V::Null),
            0x02..=0x08 => stack.push(V::Int(i32::from(op) - 3)),
            0x10 => stack.push(V::Int(i32::from(code[at + 1] as i8))),
            0x12 | 0x13 => {
                let i = if op == 0x12 {
                    u16::from(code[at + 1])
                } else {
                    wide()
                };
                let text = match pool.get(i) {
                    Some(ConstantPoolEntry::StringReference { string_index }) => {
                        pool.get_utf8(*string_index)
                    }
                    _ => None,
                };
                stack.push(match (text, pool.get_class_name(i)) {
                    (Some(t), _) => V::Text(t.to_string()),
                    (None, Some(c)) => V::Class(descriptor(c)),
                    _ => V::Other,
                });
            }
            0x19 | 0x2A..=0x2D => {
                let v = local.and_then(|l| locals.get(&l).cloned());
                stack.push(v.unwrap_or(V::Other));
            }
            0x3A | 0x4B..=0x4E => {
                let v = pop();
                locals.extend(local.map(|l| (l, v)));
            }
            0x53 => {
                let (value, index, array) = (pop(), pop(), pop());
                if let (V::Classes(a), V::Int(i)) = (array, index) {
                    let slot = usize::try_from(i).ok().and_then(|i| arrays[a].get_mut(i));
                    if let (Some(slot), V::Class(c)) = (slot, value) {
                        *slot = Some(c);
                    }
                }
            }
            0x59 => {
                let v = pop();
                stack.extend([v.clone(), v]);
            }
            0xB2 => {
                let field = crate::world::member_ref(cf, wide()).ok();
                let class = field
                    .filter(|f| f.1 == "TYPE")
                    .and_then(|f| primitive(&f.0));
                stack.push(class.map_or(V::Other, |c| V::Class(c.to_string())));
            }
            0xB6..=0xB9 => {
                let Ok((owner, name, desc)) = crate::world::member_ref(cf, wide()) else {
                    break;
                };
                // `C.class.getMethod(name, parameters)`, or a library's method
                // that does it with the class as an argument.
                let helper = op == 0xB8
                    && desc
                        == "(Ljava/lang/Class;Ljava/lang/String;[Ljava/lang/Class;)Ljava/lang/reflect/Method;";
                // A library's `fieldOffset(C.class, "f")`.
                let mut taken = 0;
                if op == 0xB8 && desc == "(Ljava/lang/Class;Ljava/lang/String;)J" {
                    taken = 2;
                    if let (V::Text(field), V::Class(c)) = (pop(), pop()) {
                        out.extend(c.strip_prefix('L').map(|c| Lookup {
                            class: c.trim_end_matches(';').into(),
                            member: Some((field, vec!["field".into()], false)),
                        }));
                    }
                }
                let found = match (&*owner, &*name) {
                    // Finds the methods it is given the names of.
                    ("io/netty/util/ResourceLeakDetector", "addExclusions") => {
                        out.extend(stack.iter().filter_map(|v| match v {
                            V::Class(c) => Some(Lookup {
                                class: c.strip_prefix('L')?.trim_end_matches(';').into(),
                                member: None,
                            }),
                            _ => None,
                        }));
                        stack.clear();
                        V::Other
                    }
                    // JBoss Logging names the implementation after the interface.
                    ("org/jboss/logging/Logger", "getMessageLogger")
                    | ("org/jboss/logging/Messages", "getBundle") => {
                        let suffix = if name == "getBundle" {
                            "_$bundle"
                        } else {
                            "_$logger"
                        };
                        out.extend(stack.iter().filter_map(|v| match v {
                            V::Class(c) => Some(Lookup {
                                class: format!(
                                    "{}{suffix}",
                                    c.strip_prefix('L')?.trim_end_matches(';')
                                ),
                                member: None,
                            }),
                            _ => None,
                        }));
                        stack.clear();
                        V::Other
                    }
                    (_, _) if helper => {
                        out.extend(method(&mut pop, &arrays, true, true));
                        V::Other
                    }
                    ("java/lang/Class", "forName") => {
                        for _ in 0..desc.matches(';').count().saturating_sub(2) {
                            pop();
                        }
                        if desc.contains('Z') {
                            pop();
                        }
                        match pop() {
                            V::Text(t) => {
                                let class = t.replace('.', "/");
                                out.push(Lookup {
                                    class: class.clone(),
                                    member: None,
                                });
                                V::Class(descriptor(&class))
                            }
                            _ => V::Other,
                        }
                    }
                    (
                        "java/lang/Class",
                        "getMethod"
                        | "getDeclaredMethod"
                        | "getConstructor"
                        | "getDeclaredConstructor",
                    ) => {
                        let named = name.ends_with("Method");
                        out.extend(method(&mut pop, &arrays, named, name == "getMethod"));
                        V::Other
                    }
                    _ => {
                        let Ok((params, ret)) = crate::compile::descriptor_types(&desc) else {
                            break;
                        };
                        let operands = params.len() + usize::from(op != 0xB8) - taken;
                        for _ in 0..operands {
                            pop();
                        }
                        stack.extend(ret.map(|_| V::Other));
                        at += len;
                        continue;
                    }
                };
                stack.push(found);
            }
            0xBD => {
                let count = pop();
                stack.push(match (count, pool.get_class_name(wide())) {
                    (V::Int(n), Some("java/lang/Class")) if n >= 0 => {
                        // Cast: a small count.
                        arrays.push(vec![None; n as usize]);
                        V::Classes(arrays.len() - 1)
                    }
                    _ => V::Other,
                });
            }
            0xC0 => {}
            _ => stack.clear(),
        }
        at += len;
    }
    out
}

#[cfg(test)]
mod tests;
