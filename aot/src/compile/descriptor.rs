// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Type and method descriptors: their kinds, and as HotSpot's messages print them.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Int,
    Long,
    Ref,
}

/// Parameter kinds and return kind (`None` = void) of a method descriptor.
pub fn parse_descriptor(desc: &str) -> Result<(Vec<Kind>, Option<Kind>), String> {
    let bad = || format!("malformed descriptor {desc}");
    let inner = desc.strip_prefix('(').ok_or_else(bad)?;
    let (params, ret) = inner.split_once(')').ok_or_else(bad)?;
    let mut kinds = Vec::new();
    let mut rest = params;
    while !rest.is_empty() {
        let (kind, len) = field_kind(rest).ok_or_else(bad)??;
        kinds.push(kind);
        rest = &rest[len..];
    }
    let ret = match ret {
        "V" => None,
        r => match field_kind(r).ok_or_else(bad)?? {
            (k, len) if len == r.len() => Some(k),
            _ => return Err(bad()),
        },
    };
    Ok((kinds, ret))
}

/// A method descriptor split into its parameter descriptors and its return
/// descriptor (`None` for `void`).
pub fn descriptor_types(desc: &str) -> Result<(Vec<String>, Option<String>), String> {
    let bad = || format!("malformed descriptor {desc}");
    let inner = desc.strip_prefix('(').ok_or_else(bad)?;
    let (params, ret) = inner.split_once(')').ok_or_else(bad)?;
    let mut out = Vec::new();
    let mut rest = params;
    while !rest.is_empty() {
        let (_, len) = field_kind(rest).ok_or_else(bad)??;
        out.push(rest[..len].to_string());
        rest = &rest[len..];
    }
    Ok((out, (ret != "V").then(|| ret.to_string())))
}

/// The wrapper class of primitive type `desc` and its unboxing method
/// (`I` → `java/lang/Integer`, `intValue`); `None` for reference types.
pub fn boxing(desc: &str) -> Option<(&'static str, &'static str)> {
    Some(match desc {
        "Z" => ("java/lang/Boolean", "booleanValue"),
        "B" => ("java/lang/Byte", "byteValue"),
        "C" => ("java/lang/Character", "charValue"),
        "S" => ("java/lang/Short", "shortValue"),
        "I" => ("java/lang/Integer", "intValue"),
        "J" => ("java/lang/Long", "longValue"),
        "F" => ("java/lang/Float", "floatValue"),
        "D" => ("java/lang/Double", "doubleValue"),
        _ => return None,
    })
}

/// Kind and byte length of the field descriptor at the start of `s`.
fn field_kind(s: &str) -> Option<Result<(Kind, usize), String>> {
    let b = s.as_bytes();
    Some(Ok(match *b.first()? {
        b'I' | b'Z' | b'B' | b'C' | b'S' => (Kind::Int, 1),
        // A float is its bits in an int slot, a double in a long one.
        b'J' | b'D' => (Kind::Long, 1),
        b'F' => (Kind::Int, 1),
        b'L' => (Kind::Ref, s.find(';')? + 1),
        b'[' => {
            let dims = b.iter().take_while(|&&c| c == b'[').count();
            let elem = match field_kind(&s[dims..])? {
                Ok((_, len)) => len,
                // An array of doubles is still just a reference.
                Err(_) => 1,
            };
            (Kind::Ref, dims + elem)
        }
        _ => return None,
    }))
}

/// HotSpot's name for a type in a JEP 358 message: `java.lang.String` and
/// `java.lang.Object` are shortened, other classes are fully qualified.
fn type_text(desc: &str) -> (String, usize) {
    let b = desc.as_bytes();
    match b.first() {
        Some(b'[') => {
            let (t, len) = type_text(&desc[1..]);
            (format!("{t}[]"), len + 1)
        }
        Some(b'L') => {
            let end = desc.find(';').unwrap_or(desc.len());
            (external_short(&desc[1..end]), end + 1)
        }
        Some(c) => {
            let t = match c {
                b'I' => "int",
                b'J' => "long",
                b'Z' => "boolean",
                b'B' => "byte",
                b'C' => "char",
                b'S' => "short",
                b'F' => "float",
                b'D' => "double",
                _ => "void",
            };
            (t.to_string(), 1)
        }
        None => (String::new(), 0),
    }
}

fn external_short(internal: &str) -> String {
    match internal {
        "java/lang/String" => "String".into(),
        "java/lang/Object" => "Object".into(),
        n => n.replace('/', "."),
    }
}

/// `a.R.m(int, String)` as JEP 358 messages print a method.
pub fn method_text(owner: &str, name: &str, desc: &str) -> String {
    let params = desc
        .strip_prefix('(')
        .and_then(|d| d.split_once(')'))
        .map(|p| p.0)
        .unwrap_or("");
    let mut parts = Vec::new();
    let mut rest = params;
    while !rest.is_empty() {
        let (t, len) = type_text(rest);
        parts.push(t);
        rest = &rest[len.max(1)..];
    }
    format!("{}.{name}({})", external_short(owner), parts.join(", "))
}
