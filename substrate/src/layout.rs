// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Object layout shared by compiled code (`cratonvm-aot`) and this runtime.
//!
//! Every object starts with a 16-byte header: `class_id: u32`, a `u32`
//! (array length for arrays, else 0) and a `u64` mark word.
//!
//! A `java.lang.String` is the JDK's own: fields `value` (`byte[]`),
//! `coder`, `hash` and `hashIsZero`, with `COMPACT_STRINGS` on, so the
//! value holds Latin-1 bytes when every char fits and UTF-16 otherwise.
//!
//! shortcut: instance fields are one 8-byte slot each, not `CompactLayout`;
//! packed fields come with the VM's own object layout.

use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};

pub const HEADER_BYTES: u32 = 16;
/// Class id of every string object.
pub const STRING_ID: u32 = 1;
/// Class id of every reference array.
pub const REF_ARRAY_ID: u32 = 2;
/// Primitive arrays have one id per element type: `newarray` type code
/// `atype` (4 = boolean … 11 = long) has id `atype - 1`, so 3..=10.
const FIRST_PRIM_ARRAY_ID: u32 = 3;
const LAST_PRIM_ARRAY_ID: u32 = 10;
/// Array ids are `REF_ARRAY_ID..=LAST_ARRAY_ID`.
pub const LAST_ARRAY_ID: u32 = LAST_PRIM_ARRAY_ID;
/// Element type name and byte-width shift per primitive array id, in
/// `newarray` type-code order.
const PRIM_ARRAYS: [(&str, u32); 8] = [
    ("boolean", 0),
    ("char", 1),
    ("float", 2),
    ("double", 3),
    ("byte", 0),
    ("short", 1),
    ("int", 2),
    ("long", 3),
];
/// First id handed to a sealed image class.
pub const FIRST_CLASS_ID: u32 = 16;
/// `u32` array length.
pub const ARRAY_LEN_OFFSET: u32 = 4;
pub const ARRAY_DATA_OFFSET: u32 = 16;
/// `String.value`, `String.coder`: one slot each, in the JDK's declaration
/// order `value, coder, hash, hashIsZero` (the builder checks it).
pub const STRING_VALUE_OFFSET: usize = 16;
pub const STRING_CODER_OFFSET: usize = 24;
/// Size of a string object.
pub const STRING_BYTES: usize = 48;
/// `String.LATIN1`, `String.UTF16`.
pub const LATIN1: u8 = 0;
pub const UTF16: u8 = 1;
/// A `java.lang.Class` object (`aot/classlib/java/lang/Class.java`):
/// fields `name` (a string), `kind`, `superclass`, `componentType` and
/// `arrayType` (`Class`es or null), `id` (the class id) and `interfaces` (an
/// array of `Class`es, or null), one slot each.
pub const CLASS_NAME_OFFSET: usize = 16;
pub const CLASS_KIND_OFFSET: usize = 24;
pub const CLASS_SUPER_OFFSET: usize = 32;
pub const CLASS_COMPONENT_OFFSET: usize = 40;
pub const CLASS_ARRAY_TYPE_OFFSET: usize = 48;
pub const CLASS_ID_OFFSET: usize = 56;
pub const CLASS_INTERFACES_OFFSET: usize = 64;
pub const CLASS_BYTES: usize = 72;
/// `Class.kind` values.
pub const CLASS_KIND_CLASS: u32 = 0;
pub const CLASS_KIND_INTERFACE: u32 = 1;
pub const CLASS_KIND_ARRAY: u32 = 3;
/// `Class.getModifiers` in `Class.kind`.
pub const CLASS_KIND_MODIFIERS_SHIFT: u32 = 16;
/// Flag on `Class.kind`: a classpath (application) class, whose loader is
/// the application class loader rather than the boot loader.
pub const CLASS_KIND_APP: u32 = 0x100;
/// Class id of `byte[]`.
pub const BYTE_ARRAY_ID: u32 = 7;
/// `int[]`.
pub const INT_ARRAY_ID: u32 = 9;

/// Class id of the primitive array `newarray atype` creates.
pub fn primitive_array_id(atype: u8) -> Option<u32> {
    (4..=11).contains(&atype).then(|| u32::from(atype) - 1)
}

/// The image's reference-array class ids besides [`REF_ARRAY_ID`]
/// (`Object[]`): `lo..hi` packed as `lo | hi << 32`, from the image tables
/// ([`set_ref_array_ids`]). Every reference-array type the image creates or
/// tests (`String[]`, `int[][]`) has its own id there.
static REF_ARRAYS: AtomicU64 = AtomicU64::new(0);

/// Record the image's reference-array ids `lo..hi` (the image entry does,
/// before any Java code runs).
pub fn set_ref_array_ids(lo: u32, hi: u32) {
    REF_ARRAYS.store(u64::from(lo) | u64::from(hi) << 32, Ordering::Relaxed);
}

/// Whether class id `id` is a reference array (`Object[]` or any other).
pub fn is_ref_array(id: u32) -> bool {
    let range = REF_ARRAYS.load(Ordering::Relaxed);
    // Cast: the halves of the packed range.
    id == REF_ARRAY_ID || (range as u32..(range >> 32) as u32).contains(&id)
}

/// Element byte-width shift of array class id `id`, `None` for non-arrays.
pub fn array_shift(id: u32) -> Option<u32> {
    match id {
        id if is_ref_array(id) => Some(3),
        FIRST_PRIM_ARRAY_ID..=LAST_PRIM_ARRAY_ID => {
            Some(PRIM_ARRAYS[(id - FIRST_PRIM_ARRAY_ID) as usize].1)
        }
        _ => None,
    }
}

/// HotSpot's element-type name of array class id `id` (`object array` for
/// reference arrays), `None` for non-arrays.
pub fn array_element_name(id: u32) -> Option<&'static str> {
    match id {
        id if is_ref_array(id) => Some("object array"),
        FIRST_PRIM_ARRAY_ID..=LAST_PRIM_ARRAY_ID => {
            Some(PRIM_ARRAYS[(id - FIRST_PRIM_ARRAY_ID) as usize].0)
        }
        _ => None,
    }
}

/// `Class.getName()` of each built-in id: strings, then arrays.
pub const BUILTIN_NAMES: [(u32, &str); 10] = [
    (STRING_ID, "java.lang.String"),
    (REF_ARRAY_ID, "[Ljava.lang.Object;"),
    (3, "[Z"),
    (4, "[C"),
    (5, "[F"),
    (6, "[D"),
    (7, "[B"),
    (8, "[S"),
    (9, "[I"),
    (10, "[J"),
];

/// `String.coder` and `String.value` bytes for UTF-8 `text`: Latin-1 when
/// every char fits, else UTF-16 in this (little-endian) machine's order.
pub fn string_value(text: &[u8]) -> (u8, Vec<u8>) {
    let text = String::from_utf8_lossy(text);
    if text.chars().all(|c| u32::from(c) < 0x100) {
        // Cast: checked to fit just above.
        (LATIN1, text.chars().map(|c| c as u8).collect())
    } else {
        (
            UTF16,
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
        )
    }
}

/// A `byte[]` object holding `bytes`, 8-rounded.
pub fn byte_array_object(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ARRAY_DATA_OFFSET as usize + bytes.len());
    out.extend_from_slice(&BYTE_ARRAY_ID.to_le_bytes());
    // Cast: string payloads are far below 2 GiB.
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(bytes);
    out.resize(out.len().next_multiple_of(8), 0);
    out
}

/// A string object whose `value` is the array at address `value`.
pub fn string_object(value: u64, coder: u8) -> [u8; STRING_BYTES] {
    let mut out = [0; STRING_BYTES];
    out[..4].copy_from_slice(&STRING_ID.to_le_bytes());
    out[STRING_VALUE_OFFSET..STRING_VALUE_OFFSET + 8].copy_from_slice(&value.to_le_bytes());
    out[STRING_CODER_OFFSET] = coder;
    out
}

/// `String.coder` and the `value` bytes of string object `s`.
///
/// # Safety
/// `s` is a string object whose `value` is a `byte[]`.
pub unsafe fn string_parts<'a>(s: *const u8) -> (u8, &'a [u8]) {
    // SAFETY: caller contract; objects are 8-aligned.
    unsafe {
        let v = (s.add(STRING_VALUE_OFFSET) as *const *const u8).read();
        let len = (v.add(ARRAY_LEN_OFFSET as usize) as *const u32).read();
        // Cast: array lengths fit usize.
        (
            s.add(STRING_CODER_OFFSET).read(),
            std::slice::from_raw_parts(v.add(ARRAY_DATA_OFFSET as usize), len as usize),
        )
    }
}

/// The text of a string object as UTF-8, `b"null"` for null.
///
/// # Safety
/// `s` is null or a string object whose `value` is a `byte[]`.
pub unsafe fn string_bytes<'a>(s: *const u8) -> Cow<'a, [u8]> {
    if s.is_null() {
        return Cow::Borrowed(b"null");
    }
    // SAFETY: caller contract.
    let (coder, value) = unsafe { string_parts(s) };
    if coder == LATIN1 {
        if value.is_ascii() {
            return Cow::Borrowed(value);
        }
        return Cow::Owned(
            value
                .iter()
                .map(|&b| char::from(b))
                .collect::<String>()
                .into_bytes(),
        );
    }
    let units = value
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]));
    Cow::Owned(
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect::<String>()
            .into_bytes(),
    )
}

#[cfg(test)]
mod tests;
