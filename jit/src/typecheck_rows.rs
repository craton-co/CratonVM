pub const ROW_BYTES: usize = 64;
pub const ROW_SHIFT: u8 = 6;
pub const ROW_WORDS: usize = ROW_BYTES / 4;
pub const ROWS_CAP: u32 = 1 << 16;
pub const ROWS_BYTES: usize = ROW_BYTES * (ROWS_CAP as usize);

pub const STATUS_PUBLISHED: u32 = 1;
pub const STATUS_HIERARCHY_ONLY: u32 = 2;
pub const PRIMARY_MAX_DEPTH: u32 = 7;
pub const STATUS_DEPTH_SHIFT: u32 = 8;
pub const STATUS_MASK: u32 = 0xFF;
pub const BLOOM_WORD: usize = 8;
pub const SEC_ARRAY_WORD: usize = 10;
pub const SLOT_WORD: usize = 12;
pub const SLOTS: u32 = 4;

const _: () = assert!(1usize << ROW_SHIFT == ROW_BYTES);
const _: () = assert!(BLOOM_WORD + 2 == SEC_ARRAY_WORD);
const _: () = assert!(SEC_ARRAY_WORD + 2 == SLOT_WORD);
const _: () = assert!(SLOT_WORD + SLOTS as usize == ROW_WORDS);
const _: () = assert!((PRIMARY_MAX_DEPTH as usize) < BLOOM_WORD);
const _: () = assert!(ROW_BYTES <= 127);
const _: () = assert!((ROWS_CAP as u64) << ROW_SHIFT <= u32::MAX as u64);

pub const fn iface_slot_word(iface: u32) -> usize {
    SLOT_WORD + (iface % SLOTS) as usize // Cast: < SLOTS
}

pub const fn bloom_bit(iface: u32) -> u32 {
    iface % 64
}

/// Build the per-class packed secondary-supers table for `interfaces`.
///
/// Returns `(table, collisions)` where `table` has one `u64` per set bit of the
/// 64-bit bloom bitmap `B` (ordered by `bloom_bit(i)` ascending, so `POPCNT` of
/// `B & ((1 << (h + 1)) - 1)` minus 1 indexes `table` in O(1)):
/// - unique hash `h`: `id as u64` (bit 63 == 0)
/// - colliding hash `h`: `(ptr as u64) | (1u64 << 63)` pointing to a
///   `0`-terminated `u32` slice in `collisions`.
pub fn build_secondary_table(interfaces: &[u32]) -> (Box<[u64]>, Vec<Box<[u32]>>) {
    let mut buckets: [Vec<u32>; 64] = std::array::from_fn(|_| Vec::new());
    for &i in interfaces {
        if i == 0 {
            continue;
        }
        let b = &mut buckets[bloom_bit(i) as usize];
        if !b.contains(&i) {
            b.push(i);
        }
    }
    let mut table = Vec::new();
    let mut collisions = Vec::new();
    for mut bucket in buckets {
        if bucket.is_empty() {
            continue;
        }
        if bucket.len() == 1 {
            table.push(u64::from(bucket[0]));
        } else {
            bucket.push(0);
            let boxed = bucket.into_boxed_slice();
            let ptr = boxed.as_ptr() as u64; // Cast: stable heap address kept for VM lifetime
            table.push(ptr | (1u64 << 63));
            collisions.push(boxed);
        }
    }
    (table.into_boxed_slice(), collisions)
}

pub fn row_words_with_sec(
    chain: &[u32],
    interfaces: &[u32],
    hierarchy_only: bool,
    sec_ptr: u64,
) -> [u32; ROW_WORDS] {
    let mut w = [0u32; ROW_WORDS];
    w[0] = if hierarchy_only {
        STATUS_HIERARCHY_ONLY
    } else {
        STATUS_PUBLISHED
    };
    let own_depth = chain.len().saturating_sub(1) as u32;
    if (1..=PRIMARY_MAX_DEPTH).contains(&own_depth) {
        w[0] |= own_depth << STATUS_DEPTH_SHIFT;
    }
    for d in 1..=PRIMARY_MAX_DEPTH as usize {
        w[d] = chain.get(d).copied().unwrap_or(0);
    }
    let mut bloom = 0u64;
    for &i in interfaces {
        if i == 0 {
            continue;
        }
        bloom |= 1u64 << bloom_bit(i);
        let slot = iface_slot_word(i);
        if w[slot] == 0 {
            w[slot] = i;
        }
    }
    w[BLOOM_WORD] = bloom as u32;
    w[BLOOM_WORD + 1] = (bloom >> 32) as u32;
    w[SEC_ARRAY_WORD] = sec_ptr as u32;
    w[SEC_ARRAY_WORD + 1] = (sec_ptr >> 32) as u32;
    w
}

pub fn row_words(chain: &[u32], interfaces: &[u32], hierarchy_only: bool) -> [u32; ROW_WORDS] {
    row_words_with_sec(chain, interfaces, hierarchy_only, 0)
}

fn emit_miss_with_latch(
    b: &mut Vec<u8>,
    latch: usize,
    fall: &mut Vec<usize>,
    miss: &mut Vec<usize>,
) {
    if latch != 0 {
        b.extend_from_slice(&[0x49, 0xBB]); // MOV R11, imm64
        b.extend_from_slice(&(latch as u64).to_le_bytes()); // Cast: a static's address
        b.extend_from_slice(&[0x41, 0x80, 0x3B, 0x00]); // CMP BYTE [R11], 0
        fall.push({
            b.extend_from_slice(&[0x0F, 0x85]);
            let at = b.len();
            b.extend_from_slice(&[0, 0, 0, 0]);
            at
        }); // JNE fall
    }
    b.push(0xE9); // JMP miss
    let at = b.len();
    b.extend_from_slice(&[0, 0, 0, 0]);
    miss.push(at);
}

/// Emit the O(1) hashed secondary-supers probe behind `STATUS_HIERARCHY_ONLY`
/// (`R11` = rows base, `RCX` = row byte offset). Clobbers `RDX` and `R11`.
fn emit_hashed_iface_probe(
    b: &mut Vec<u8>,
    target: u32,
    miss_latch: Option<usize>,
    fall: &mut Vec<usize>,
    hit: &mut Vec<usize>,
    miss: &mut Vec<usize>,
) {
    let jcc = |b: &mut Vec<u8>, cc: u8| -> usize {
        b.extend_from_slice(&[0x0F, cc]);
        let at = b.len();
        b.extend_from_slice(&[0, 0, 0, 0]);
        at
    };
    let bit = bloom_bit(target);
    #[cfg(target_arch = "x86_64")]
    let has_popcnt = std::arch::is_x86_feature_detected!("popcnt");
    #[cfg(not(target_arch = "x86_64"))]
    let has_popcnt = false;

    if !has_popcnt {
        if let Some(latch) = miss_latch {
            let byte = (BLOOM_WORD * 4) as u8 + (bit / 8) as u8;
            let mask = 1u8 << (bit % 8);
            b.extend_from_slice(&[0x41, 0xF6, 0x44, 0x0B, byte, mask]);
            fall.push(jcc(b, 0x85)); // JNZ fall: listed, not placed
            emit_miss_with_latch(b, latch, fall, miss);
        }
        return;
    }

    let mut to_miss: Vec<usize> = Vec::new();
    let bloom_disp = (BLOOM_WORD * 4) as u8;
    let sec_disp = (SEC_ARRAY_WORD * 4) as u8;
    b.extend_from_slice(&[0x49, 0x8B, 0x54, 0x0B, bloom_disp]); // MOV RDX, [R11+RCX+32]
    b.extend_from_slice(&[0x48, 0x0F, 0xBA, 0xE2, bit as u8]); // BT RDX, bit
    if miss_latch.is_some() {
        to_miss.push(jcc(b, 0x83)); // JNC definite_miss
    } else {
        fall.push(jcc(b, 0x83)); // JNC fall
    }
    let shift = 63 - bit;
    if shift > 0 {
        b.extend_from_slice(&[0x48, 0xC1, 0xE2, shift as u8]); // SHL RDX, 63-bit
    }
    b.extend_from_slice(&[0xF3, 0x48, 0x0F, 0xB8, 0xD2]); // POPCNT RDX, RDX
    b.extend_from_slice(&[0x4D, 0x8B, 0x5C, 0x0B, sec_disp]); // MOV R11, [R11+RCX+40]
    b.extend_from_slice(&[0x49, 0x8B, 0x54, 0xD3, 0xF8]); // MOV RDX, [R11+RDX*8-8]
    b.extend_from_slice(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
    let js_collision = jcc(b, 0x88); // JS collision
                                     // Unique hash entry: bits 0..31 hold the sole interface id.
    b.extend_from_slice(&[0x81, 0xFA]); // CMP EDX, target
    b.extend_from_slice(&target.to_le_bytes());
    hit.push(jcc(b, 0x84)); // JE hit
    if miss_latch.is_some() {
        b.push(0xE9); // JMP definite_miss
        let at = b.len();
        b.extend_from_slice(&[0, 0, 0, 0]);
        to_miss.push(at);
    } else {
        b.push(0xE9); // JMP fall
        let at = b.len();
        b.extend_from_slice(&[0, 0, 0, 0]);
        fall.push(at);
    }
    // Collision list: bit 63 is 1, low 63 bits point to 0-terminated u32 array.
    let coll_at = b.len();
    let rel_coll = (coll_at - (js_collision + 4)) as i32;
    b[js_collision..js_collision + 4].copy_from_slice(&rel_coll.to_le_bytes());
    b.extend_from_slice(&[0x48, 0x0F, 0xBA, 0xF2, 63]); // BTR RDX, 63
    let loop_top = b.len();
    b.extend_from_slice(&[0x44, 0x8B, 0x1A]); // MOV R11D, [RDX]
    b.extend_from_slice(&[0x45, 0x85, 0xDB]); // TEST R11D, R11D
    if miss_latch.is_some() {
        to_miss.push(jcc(b, 0x84)); // JZ definite_miss
    } else {
        fall.push(jcc(b, 0x84)); // JZ fall
    }
    b.extend_from_slice(&[0x41, 0x81, 0xFB]); // CMP R11D, target
    b.extend_from_slice(&target.to_le_bytes());
    hit.push(jcc(b, 0x84)); // JE hit
    b.extend_from_slice(&[0x48, 0x83, 0xC2, 0x04]); // ADD RDX, 4
    let jmp_back = (loop_top as isize - (b.len() as isize + 2)) as i8;
    b.extend_from_slice(&[0xEB, jmp_back as u8]); // JMP short loop_top

    if let Some(latch) = miss_latch {
        let miss_at = b.len();
        for at in to_miss {
            let rel = (miss_at - (at + 4)) as i32;
            b[at..at + 4].copy_from_slice(&rel.to_le_bytes());
        }
        emit_miss_with_latch(b, latch, fall, miss);
    }
}

pub fn typecheck_rows_enabled() -> bool {
    true
}

pub fn typecheck_rows_all_enabled() -> bool {
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowTarget {
    Class { depth: u32 },
    Interface,
}

#[derive(Debug)]
pub(crate) struct RowArm {
    pub(crate) bytes: Vec<u8>,
    pub(crate) hit: Vec<usize>,
    pub(crate) miss: Vec<usize>,
}

pub(crate) fn typecheck_row_bytes(
    rows: usize,
    target: u32,
    kind: RowTarget,
    miss_latch: Option<usize>,
) -> Option<RowArm> {
    if target == 0 || rows == 0 || rows % ROW_BYTES != 0 {
        return None;
    }
    let word = match kind {
        RowTarget::Class { depth } if (1..=PRIMARY_MAX_DEPTH).contains(&depth) => depth as usize,
        RowTarget::Class { .. } => return None,
        RowTarget::Interface => iface_slot_word(target),
    };
    let disp = (word * 4) as u8;
    let mut b: Vec<u8> = Vec::with_capacity(96);
    let mut fall: Vec<usize> = Vec::new();
    let mut hit: Vec<usize> = Vec::new();
    let mut miss: Vec<usize> = Vec::new();
    let jcc = |b: &mut Vec<u8>, cc: u8| -> usize {
        b.extend_from_slice(&[0x0F, cc]);
        let at = b.len();
        b.extend_from_slice(&[0, 0, 0, 0]);
        at
    };
    b.extend_from_slice(&[0x8B, 0x08]); // MOV ECX, [RAX]
    b.extend_from_slice(&[0x81, 0xF9]); // CMP ECX, imm32
    b.extend_from_slice(&ROWS_CAP.to_le_bytes());
    fall.push(jcc(&mut b, 0x83)); // JAE fall
    b.extend_from_slice(&[0xC1, 0xE1, ROW_SHIFT]); // SHL ECX, 6
    b.extend_from_slice(&[0x49, 0xBB]); // MOV R11, imm64
    b.extend_from_slice(&(rows as u64).to_le_bytes()); // Cast: a data address
    let cmp_word = |b: &mut Vec<u8>| {
        b.extend_from_slice(&[0x41, 0x81, 0x7C, 0x0B, disp]);
        b.extend_from_slice(&target.to_le_bytes());
    };
    cmp_word(&mut b);
    hit.push(jcc(&mut b, 0x84)); // JE hit
    if let Some(latch) = miss_latch {
        b.extend_from_slice(&[0x41, 0x80, 0x7C, 0x0B, 0x00, STATUS_HIERARCHY_ONLY as u8]);
        fall.push(jcc(&mut b, 0x85)); // JNE fall
        cmp_word(&mut b); // the deciding word, read after the status
        hit.push(jcc(&mut b, 0x84)); // JE hit
        if kind == RowTarget::Interface {
            emit_hashed_iface_probe(&mut b, target, Some(latch), &mut fall, &mut hit, &mut miss);
        } else {
            emit_miss_with_latch(&mut b, latch, &mut fall, &mut miss);
        }
    }
    let end = b.len();
    for at in fall {
        let rel = (end - (at + 4)) as i32;
        b[at..at + 4].copy_from_slice(&rel.to_le_bytes());
    }
    Some(RowArm {
        bytes: b,
        hit,
        miss,
    })
}

pub fn typecheck_row_first_enabled() -> bool {
    true
}

pub fn typecheck_row_first_iface_enabled() -> bool {
    true
}

pub fn typecheck_branch_fusion_enabled() -> bool {
    true
}

pub fn sp_typecheck_row_first_enabled() -> bool {
    true
}

pub(crate) fn sp_row_first_arm(
    rows: Option<usize>,
    interface: bool,
    depth: u32,
    target: u32,
    miss_latch: Option<usize>,
) -> Option<RowArm> {
    if !sp_typecheck_row_first_enabled() {
        return None;
    }
    let kind = if interface {
        if !typecheck_row_first_iface_enabled() {
            return None;
        }
        RowTarget::Interface
    } else {
        if !typecheck_row_first_enabled() {
            return None;
        }
        RowTarget::Class { depth }
    };
    typecheck_row_first_bytes(rows?, target, kind, miss_latch)
}

pub(crate) fn typecheck_row_first_bytes(
    rows: usize,
    target: u32,
    kind: RowTarget,
    miss_latch: Option<usize>,
) -> Option<RowArm> {
    if target == 0 || rows == 0 || rows % ROW_BYTES != 0 {
        return None;
    }
    let word = match kind {
        RowTarget::Class { depth } if (1..=PRIMARY_MAX_DEPTH).contains(&depth) => depth as usize,
        RowTarget::Class { .. } => return None,
        RowTarget::Interface => iface_slot_word(target),
    };
    let disp = (word * 4) as u8;
    let mut b: Vec<u8> = Vec::with_capacity(80);
    let mut fall: Vec<usize> = Vec::new();
    let mut hit: Vec<usize> = Vec::new();
    let mut miss: Vec<usize> = Vec::new();
    let jcc = |b: &mut Vec<u8>, cc: u8| -> usize {
        b.extend_from_slice(&[0x0F, cc]);
        let at = b.len();
        b.extend_from_slice(&[0, 0, 0, 0]);
        at
    };
    b.extend_from_slice(&[0x8B, 0x08]); // MOV ECX, [RAX]
    b.extend_from_slice(&[0x81, 0xF9]); // CMP ECX, imm32
    b.extend_from_slice(&ROWS_CAP.to_le_bytes());
    fall.push(jcc(&mut b, 0x83)); // JAE fall
    b.extend_from_slice(&[0xC1, 0xE1, ROW_SHIFT]); // SHL ECX, 6
    b.extend_from_slice(&[0x49, 0xBB]); // MOV R11, imm64
    b.extend_from_slice(&(rows as u64).to_le_bytes()); // Cast: a data address

    b.extend_from_slice(&[0x41, 0x80, 0x7C, 0x0B, 0x00, STATUS_HIERARCHY_ONLY as u8]);
    fall.push(jcc(&mut b, 0x85)); // JNE fall

    b.extend_from_slice(&[0x41, 0x81, 0x7C, 0x0B, disp]);
    b.extend_from_slice(&target.to_le_bytes());
    hit.push(jcc(&mut b, 0x84)); // JE hit
    if kind == RowTarget::Interface {
        emit_hashed_iface_probe(&mut b, target, miss_latch, &mut fall, &mut hit, &mut miss);
    } else if let Some(latch) = miss_latch {
        emit_miss_with_latch(&mut b, latch, &mut fall, &mut miss);
    }
    let end = b.len();
    for at in fall {
        let rel = (end - (at + 4)) as i32;
        b[at..at + 4].copy_from_slice(&rel.to_le_bytes());
    }
    Some(RowArm {
        bytes: b,
        hit,
        miss,
    })
}

pub fn typecheck_array_arm_enabled() -> bool {
    true
}

pub fn typecheck_array_memo_enabled() -> bool {
    true
}

pub const REFERENCE_ARRAY_KIND_BYTE: u8 = (cratonvm_types::ObjectKind::Array as u8)
    | ((cratonvm_types::ArrayElementType::Reference as u8) << 2);

#[derive(Debug)]
pub(crate) struct ArrayPrefix {
    pub(crate) bytes: Vec<u8>,
    pub(crate) hit: Vec<usize>,
    pub(crate) not_reference_array: Vec<usize>,
}

pub(crate) fn typecheck_array_prefix_bytes(component: Option<u32>) -> Option<ArrayPrefix> {
    if component == Some(0) {
        return None;
    }
    let mut b: Vec<u8> = Vec::with_capacity(32);
    let mut hit: Vec<usize> = Vec::new();
    let mut other: Vec<usize> = Vec::new();
    let rel32 = |b: &mut Vec<u8>| -> usize {
        let at = b.len();
        b.extend_from_slice(&[0, 0, 0, 0]);
        at
    };
    b.extend_from_slice(&[
        0x80,
        0x78,
        cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
        REFERENCE_ARRAY_KIND_BYTE,
    ]);
    b.extend_from_slice(&[0x0F, 0x85]); // JNE not_reference_array
    other.push(rel32(&mut b));
    match component {
        None => {
            b.push(0xE9); // JMP hit
            hit.push(rel32(&mut b));
        }
        Some(c) => {
            b.extend_from_slice(&[0x81, 0x78, 0x00]);
            b.extend_from_slice(&c.to_le_bytes());
            b.extend_from_slice(&[0x0F, 0x84]); // JE hit
            hit.push(rel32(&mut b));
        }
    }
    Some(ArrayPrefix {
        bytes: b,
        hit,
        not_reference_array: other,
    })
}

pub fn typecheck_array_miss_enabled() -> bool {
    true
}

pub fn typecheck_array_miss_guard_enabled() -> bool {
    typecheck_array_arm_enabled() && typecheck_array_miss_enabled()
}

pub fn aastore_subtype_arm_enabled() -> bool {
    true
}

pub fn typecheck_noncall_enabled() -> bool {
    true
}

const ELEMENT_TYPE_BITS: u8 = 0x0F << 2;

#[derive(Debug)]
pub(crate) struct NotReferenceArrayMiss {
    pub(crate) bytes: Vec<u8>,
    pub(crate) slow: Vec<usize>,
    pub(crate) zero: Vec<usize>,
}

pub(crate) fn typecheck_array_not_reference_miss_bytes(latch: usize) -> NotReferenceArrayMiss {
    let array_kind = cratonvm_types::ObjectKind::Array as u8;
    const KIND_TAGS: u8 = cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8; // Cast: x86-64 disp8
    let mut b: Vec<u8> = Vec::with_capacity(80);
    let mut slow: Vec<usize> = Vec::new();
    let mut zero: Vec<usize> = Vec::new();
    let rel32 = |b: &mut Vec<u8>| -> usize {
        let at = b.len();
        b.extend_from_slice(&[0, 0, 0, 0]);
        at
    };
    b.extend_from_slice(&[0xF6, 0x40, KIND_TAGS, cratonvm_types::KIND_TAG_BYTE_MASK]);
    b.extend_from_slice(&[0x0F, 0x85]);
    let to_array = rel32(&mut b);
    b.extend_from_slice(&[0x83, 0x78, 0x00, 0x00]);
    b.extend_from_slice(&[0x0F, 0x8C]);
    slow.push(rel32(&mut b));
    b.extend_from_slice(&[0x49, 0xBB]); // MOV R11, imm64
    b.extend_from_slice(&(latch as u64).to_le_bytes()); // Cast: a static's address
    b.extend_from_slice(&[0x41, 0x80, 0x3B, 0x00]); // CMP BYTE [R11], 0
    b.extend_from_slice(&[0x0F, 0x85]); // JNE slow
    slow.push(rel32(&mut b));
    b.push(0xE9); // JMP zero
    zero.push(rel32(&mut b));
    let array_at = b.len();
    let rel = (array_at - (to_array + 4)) as i32;
    b[to_array..to_array + 4].copy_from_slice(&rel.to_le_bytes());
    b.extend_from_slice(&[0x0F, 0xB6, 0x48, KIND_TAGS]); // MOVZX ECX, BYTE [RAX+disp8]
    b.extend_from_slice(&[0x83, 0xE1, cratonvm_types::KIND_TAG_BYTE_MASK]); // AND ECX, imm8
    b.extend_from_slice(&[0x83, 0xF9, array_kind]); // CMP ECX, imm8
    b.extend_from_slice(&[0x0F, 0x85]); // JNE slow
    slow.push(rel32(&mut b));
    b.extend_from_slice(&[0xF6, 0x40, KIND_TAGS, ELEMENT_TYPE_BITS]); // TEST BYTE [RAX+disp8], imm8
    b.extend_from_slice(&[0x0F, 0x84]); // JZ slow
    slow.push(rel32(&mut b));
    b.push(0xE9); // JMP zero
    zero.push(rel32(&mut b));
    NotReferenceArrayMiss {
        bytes: b,
        slow,
        zero,
    }
}

pub(crate) fn typecheck_array_miss_guard_bytes(latch: usize) -> NotReferenceArrayMiss {
    let block = typecheck_array_not_reference_miss_bytes(latch);
    let mut b: Vec<u8> = Vec::with_capacity(block.bytes.len() + 10);
    b.extend_from_slice(&[
        0x80,
        0x78,
        cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
        REFERENCE_ARRAY_KIND_BYTE,
    ]);
    b.extend_from_slice(&[0x0F, 0x84]); // JE past (rel32 = the block's length)
                                        // Cast: the fixed miss block above is fewer than 128 bytes.
    let past = block.bytes.len() as i32;
    b.extend_from_slice(&past.to_le_bytes());
    let at = b.len();
    b.extend_from_slice(&block.bytes);
    NotReferenceArrayMiss {
        bytes: b,
        slow: block.slow.into_iter().map(|e| at + e).collect(),
        zero: block.zero.into_iter().map(|e| at + e).collect(),
    }
}

pub(crate) fn aastore_subtype_bytes(rows: usize) -> Option<(Vec<u8>, Vec<usize>)> {
    if rows == 0 || rows % ROW_BYTES != 0 {
        return None;
    }
    let depth_byte = (STATUS_DEPTH_SHIFT / 8) as u8;
    let mut b: Vec<u8> = Vec::with_capacity(64);
    let mut fall: Vec<usize> = Vec::new();
    let jcc = |b: &mut Vec<u8>, cc: u8| -> usize {
        b.extend_from_slice(&[0x0F, cc]);
        let at = b.len();
        b.extend_from_slice(&[0, 0, 0, 0]);
        at
    };
    b.extend_from_slice(&[0x41, 0x8B, 0x03]); // MOV EAX, [R11]
    b.push(0x3D); // CMP EAX, imm32
    b.extend_from_slice(&ROWS_CAP.to_le_bytes());
    fall.push(jcc(&mut b, 0x83)); // JAE fall
    b.extend_from_slice(&[0x81, 0xFA]); // CMP EDX, imm32
    b.extend_from_slice(&ROWS_CAP.to_le_bytes());
    fall.push(jcc(&mut b, 0x83)); // JAE fall
    b.extend_from_slice(&[0x89, 0xC1]); // MOV ECX, EAX
    b.extend_from_slice(&[0xC1, 0xE1, ROW_SHIFT]); // SHL ECX, 6
    b.extend_from_slice(&[0xC1, 0xE2, ROW_SHIFT]); // SHL EDX, 6
    b.extend_from_slice(&[0x49, 0xBB]); // MOV R11, imm64
    b.extend_from_slice(&(rows as u64).to_le_bytes()); // Cast: a data address
    b.extend_from_slice(&[0x41, 0x0F, 0xB6, 0x4C, 0x0B, depth_byte]); // MOVZX ECX, BYTE [R11+RCX+1]
    b.extend_from_slice(&[0x85, 0xC9]); // TEST ECX, ECX
    fall.push(jcc(&mut b, 0x84)); // JZ fall
    b.extend_from_slice(&[0x48, 0x8D, 0x14, 0x8A]); // LEA RDX, [RDX + RCX*4]
    b.extend_from_slice(&[0x41, 0x39, 0x04, 0x13]); // CMP DWORD [R11 + RDX*1], EAX
    let hit = vec![jcc(&mut b, 0x84)]; // JE hit
    let end = b.len();
    for at in fall {
        let rel = (end - (at + 4)) as i32;
        b[at..at + 4].copy_from_slice(&rel.to_le_bytes());
    }
    Some((b, hit))
}

#[cfg(all(test, target_arch = "x86_64"))]
mod jr21_dispatch_typecheck_row_tests;

#[cfg(all(test, target_arch = "x86_64"))]
mod jr21_tcperf_row_first_tests;

#[cfg(all(test, target_arch = "x86_64"))]
mod jr21_tcarray_array_arm_tests;

#[cfg(all(test, target_arch = "x86_64"))]
mod jr21_tcmiss_array_miss_and_aastore_tests;

#[cfg(test)]
mod tcf21_fusion_tripwire_tests;
