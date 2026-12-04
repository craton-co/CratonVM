// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! What reflection tells about classes besides their members: generic
//! signatures, annotations and nesting. [`Texts`] are the records
//! `jdk.internal.reflect.CvmReflect` reads from the reflection directory.
//!
//! An element's annotations are one text, read by
//! `jdk.internal.reflect.CvmAnnotations`: each is `type,defaulted,required;`
//! (an index into the directory's types) and that many members with and
//! without a default, each a name (`length:text`) and a value. A value is
//!
//! - `Z B C S I J F D`, a number (a float's bits) and `;`
//! - `s` and `length:text`, a string
//! - `c` and `length:descriptor`, a class
//! - `e`, `type,` and `length:name`, an enum constant
//! - `@` and an annotation
//! - `[`, `length:descriptor` of the elements, `count;` and the elements

use std::collections::BTreeSet;
use std::fmt::Write;

use cratonvm_reader::attribute::{Annotation, Attribute, ElementValue, LazyAttribute};
use cratonvm_reader::constant_pool::{ConstantPool, ConstantPoolEntry};
use cratonvm_reader::ClassFile;

use crate::world::World;

fn attribute<'a, T>(
    attributes: &'a [LazyAttribute],
    pool: &ConstantPool,
    pick: impl Fn(&Attribute) -> Option<T> + 'a,
) -> Option<T> {
    attributes
        .iter()
        .find_map(|a| pick(a.decoded_or_decode(pool)?.as_ref()))
}

/// The `Signature` among `attributes`.
pub fn signature(attributes: &[LazyAttribute], pool: &ConstantPool) -> Option<String> {
    attribute(attributes, pool, |a| match a {
        Attribute::Signature(s) => Some(s.to_string()),
        _ => None,
    })
}

/// The run-time visible annotations among `attributes`.
pub fn annotations(attributes: &[LazyAttribute], pool: &ConstantPool) -> Vec<Annotation> {
    attribute(attributes, pool, |a| match a {
        Attribute::RuntimeVisibleAnnotations(v) => Some(v.clone()),
        _ => None,
    })
    .unwrap_or_default()
}

/// The class names signature `s` names.
pub fn named_classes(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut open: Vec<String> = Vec::new();
    let mut name: Option<String> = None;
    let mut variable = false;
    for c in s.chars() {
        match (&mut name, c) {
            // A variable ends; a type parameter was named like one.
            (_, ';' | ':') if variable => variable = false,
            _ if variable => {}
            // What was read is a type parameter's name.
            (Some(_), ':') => name = None,
            (Some(n), '<') => {
                out.insert(n.clone());
                open.push(std::mem::take(n));
                name = None;
            }
            (Some(n), ';') => {
                out.insert(n.clone());
                name = None;
            }
            (Some(n), '.') => {
                out.insert(n.clone());
                n.push('$');
            }
            (Some(n), c) => n.push(c),
            (None, 'L') => name = Some(String::new()),
            (None, 'T') => variable = true,
            // Back in the outer type, whose nested class or end comes next.
            (None, '>') => name = open.pop(),
            _ => {}
        }
    }
    out
}

/// Descriptors of the classes a sealed class permits.
pub fn permitted(cf: &ClassFile) -> Vec<String> {
    let pool = &cf.constant_pool;
    let classes = attribute(&cf.attributes, pool, |a| match a {
        Attribute::PermittedSubclasses { classes } => Some(classes.clone()),
        _ => None,
    });
    let names = classes.unwrap_or_default().into_iter();
    names
        .filter_map(|c| Some(format!("L{};", pool.get_class_name(c)?)))
        .collect()
}

/// What a class's nesting is (`CvmReflect.MEMBER`, `LOCAL`, `ANONYMOUS`) and
/// the class it is in.
pub fn nesting(cf: &ClassFile) -> Option<(u8, Option<String>)> {
    let pool = &cf.constant_pool;
    let own = attribute(&cf.attributes, pool, |a| match a {
        Attribute::InnerClasses(entries) => entries
            .iter()
            .find(|e| pool.get_class_name(e.inner_class_info_index) == Some(&*cf.this_class))
            .map(|e| (e.outer_class_info_index, e.inner_name_index)),
        _ => None,
    })?;
    let enclosing = || {
        attribute(&cf.attributes, pool, |a| match a {
            Attribute::EnclosingMethod { class_index, .. } => {
                pool.get_class_name(*class_index).map(|n| n.to_string())
            }
            _ => None,
        })
    };
    Some(match own {
        (0, 0) => (3, enclosing()),
        (0, _) => (2, enclosing()),
        (outer, _) => (1, pool.get_class_name(outer).map(|n| n.to_string())),
    })
}

/// The annotations on the types of a method's parameters (by index), its
/// return value or a field (both `-1`): not those inside the types.
fn on_types(attributes: &[LazyAttribute], pool: &ConstantPool) -> Vec<(i32, Annotation)> {
    let all = attribute(attributes, pool, |a| match a {
        Attribute::RuntimeVisibleTypeAnnotations(v) => Some(v.clone()),
        _ => None,
    });
    all.unwrap_or_default()
        .into_iter()
        .filter(|a| a.type_path.is_empty())
        .filter_map(|a| match a.target_type {
            0x13 | 0x14 => Some((-1, a.annotation)),
            0x16 => Some((i32::from(*a.target_info.first()?), a.annotation)),
            _ => None,
        })
        .collect()
}

fn on_parameters(attributes: &[LazyAttribute], pool: &ConstantPool) -> Vec<Vec<Annotation>> {
    attribute(attributes, pool, |a| match a {
        Attribute::RuntimeVisibleParameterAnnotations(v) => Some(v.clone()),
        _ => None,
    })
    .unwrap_or_default()
}

/// Every annotation a member has, on itself, its parameters and their types,
/// with the default value of an annotation's member among the descriptors.
pub fn member_types(attributes: &[LazyAttribute], pool: &ConstantPool) -> Vec<String> {
    let mut all = annotations(attributes, pool);
    all.extend(on_parameters(attributes, pool).into_iter().flatten());
    all.extend(on_types(attributes, pool).into_iter().map(|a| a.1));
    annotation_types(&all, pool)
}

/// The parameter names and modifiers of a method compiled with them:
/// `name,modifiers` with spaces between.
pub fn parameter_names(attributes: &[LazyAttribute], pool: &ConstantPool) -> Option<String> {
    let all = attribute(attributes, pool, |a| match a {
        Attribute::MethodParameters(v) => Some(v.clone()),
        _ => None,
    })?;
    let texts = all.iter().map(|p| {
        let name = pool.get_utf8(p.name_index).unwrap_or_default();
        format!("{name},{}", p.access_flags)
    });
    Some(texts.collect::<Vec<_>>().join(" "))
}

/// Writes annotation texts. `index` answers a type's directory index.
pub struct Texts<'a> {
    pub world: &'a World,
    pub index: &'a dyn Fn(&str) -> Option<usize>,
}

impl Texts<'_> {
    /// `annotations` of an element of the class with `pool`; an annotation
    /// whose class is not on the classpath is left out, as HotSpot does.
    pub fn annotations(&self, annotations: &[Annotation], pool: &ConstantPool) -> String {
        let mut out = String::new();
        for a in annotations {
            let _ = self.annotation(&mut out, a, pool);
        }
        out
    }

    /// What [`Texts::annotations`] leaves out of a member: its parameters'
    /// annotations (`p`: a text per parameter), its types' (`y`: a slot of
    /// [`on_types`] and a text each) and an annotation member's default (`d`).
    pub fn member(
        &self,
        attributes: &[LazyAttribute],
        returns: Option<&str>,
        pool: &ConstantPool,
    ) -> Vec<(char, String)> {
        let mut out = Vec::new();
        let mut text = String::new();
        for list in on_parameters(attributes, pool) {
            string(&mut text, &self.annotations(&list, pool));
        }
        out.push(('p', std::mem::take(&mut text)));
        for (slot, a) in on_types(attributes, pool) {
            let _ = write!(text, "{slot},");
            string(&mut text, &self.annotations(&[a], pool));
        }
        out.push(('y', std::mem::take(&mut text)));
        let default = attribute(attributes, pool, |a| match a {
            Attribute::AnnotationDefault(v) => Some((**v).clone()),
            _ => None,
        });
        if let (Some(v), Some(returns)) = (default, returns) {
            if self.value(&mut text, &v, returns, pool).is_some() {
                out.push(('d', text));
            }
        }
        out.retain(|t| !t.1.is_empty());
        out
    }

    fn annotation(&self, out: &mut String, a: &Annotation, pool: &ConstantPool) -> Option<()> {
        let desc = pool.get_utf8(a.type_index)?;
        let index = (self.index)(desc)?;
        let cf = self
            .world
            .class(desc.strip_prefix('L')?.strip_suffix(';')?)?;
        // Members with a default first: HotSpot starts from the defaults.
        let mut members = [String::new(), String::new()];
        let mut counts = [0, 0];
        for m in &cf.methods {
            let Some(returns) = m.descriptor.strip_prefix("()") else {
                continue;
            };
            let given = a
                .element_value_pairs
                .iter()
                .find(|p| pool.get_utf8(p.element_name_index) == Some(&*m.name));
            let default = attribute(&m.attributes, &cf.constant_pool, |a| match a {
                Attribute::AnnotationDefault(v) => Some((**v).clone()),
                _ => None,
            });
            let group = usize::from(default.is_none());
            let mut value = String::new();
            let written = match given {
                Some(p) => self.value(&mut value, &p.value, returns, pool),
                None => {
                    default.and_then(|v| self.value(&mut value, &v, returns, &cf.constant_pool))
                }
            };
            if written.is_some() {
                string(&mut members[group], &m.name);
                members[group].push_str(&value);
                counts[group] += 1;
            }
        }
        let [defaulted, required] = counts;
        let _ = write!(out, "{index},{defaulted},{required};{}", members.concat());
        Some(())
    }

    fn value(
        &self,
        out: &mut String,
        v: &ElementValue,
        desc: &str,
        pool: &ConstantPool,
    ) -> Option<()> {
        match v {
            ElementValue::Const {
                tag: b's',
                const_value_index,
            } => {
                out.push('s');
                string(out, pool.get_utf8(*const_value_index)?);
            }
            ElementValue::Const {
                tag,
                const_value_index,
            } => {
                let n = match pool.get(*const_value_index)? {
                    ConstantPoolEntry::Integer(v) => i64::from(*v),
                    ConstantPoolEntry::Float(v) => i64::from(v.to_bits()),
                    ConstantPoolEntry::Long(v) => v.get(),
                    // Cast: the double's bits.
                    ConstantPoolEntry::Double(v) => v.get().to_bits() as i64,
                    _ => return None,
                };
                let _ = write!(out, "{}{n};", char::from(*tag));
            }
            ElementValue::Enum {
                type_name_index,
                const_name_index,
            } => {
                let index = (self.index)(pool.get_utf8(*type_name_index)?)?;
                let _ = write!(out, "e{index},");
                string(out, pool.get_utf8(*const_name_index)?);
            }
            ElementValue::Class { class_info_index } => {
                let desc = pool.get_utf8(*class_info_index)?;
                if desc.len() > 1 {
                    (self.index)(desc)?;
                }
                out.push('c');
                string(out, desc);
            }
            ElementValue::AnnotationValue(a) => {
                out.push('@');
                self.annotation(out, a, pool)?;
            }
            ElementValue::Array(values) => {
                let element = desc.strip_prefix('[')?;
                if element.len() > 1 {
                    (self.index)(element)?;
                }
                out.push('[');
                string(out, element);
                let _ = write!(out, "{};", values.len());
                for v in values {
                    self.value(out, v, element, pool)?;
                }
            }
        }
        Some(())
    }
}

/// `length:text`, the length in UTF-16 units as Java counts.
fn string(out: &mut String, s: &str) {
    let _ = write!(out, "{}:{s}", s.encode_utf16().count());
}

/// `s` on one line of the directory.
pub fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

/// Descriptors of the types `annotations` name, with their annotations' own.
pub fn annotation_types(annotations: &[Annotation], pool: &ConstantPool) -> Vec<String> {
    fn values(out: &mut Vec<String>, v: &ElementValue, pool: &ConstantPool) {
        match v {
            ElementValue::Const { .. } => {}
            ElementValue::Enum {
                type_name_index: i, ..
            }
            | ElementValue::Class {
                class_info_index: i,
            } => out.extend(pool.get_utf8(*i).map(str::to_string)),
            ElementValue::AnnotationValue(a) => {
                out.extend(annotation_types(std::slice::from_ref(a), pool))
            }
            ElementValue::Array(vs) => vs.iter().for_each(|v| values(out, v, pool)),
        }
    }
    let mut out = Vec::new();
    for a in annotations {
        out.extend(pool.get_utf8(a.type_index).map(str::to_string));
        for p in &a.element_value_pairs {
            values(&mut out, &p.value, pool);
        }
    }
    out
}

/// The default values of annotation class `cf`'s members.
pub fn defaults(cf: &ClassFile) -> Vec<ElementValue> {
    cf.methods
        .iter()
        .filter_map(|m| {
            attribute(&m.attributes, &cf.constant_pool, |a| match a {
                Attribute::AnnotationDefault(v) => Some((**v).clone()),
                _ => None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
