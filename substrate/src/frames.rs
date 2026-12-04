// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The frame table (`gc::STACK_MAPS`): what the collector, the unwinder and
//! stack traces know about each call site of the compiled code.
//!
//! `[u32 blocks][u32 pool of reference lists][u32 pool of frame chains]
//! [u32 0]`, the first return address of each block, the place of each
//! block's data, the data, the two pools. A block holds up to [`BLOCK`] call
//! sites of one function as differences, in varints: the count, the function
//! index, then per site its return address, bytecode index, reference list
//! and frame chain. Equal lists and chains are stored once.

/// Call sites per block: a lookup decodes half of them on average.
const BLOCK: usize = 16;
const HEADER: usize = 16;

/// A method and a line of it, as a stack trace names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Line {
    /// Read-only-heap offset of the method's [`METHOD_PARTS`] strings' offsets.
    pub method: u32,
    /// 0 when unknown.
    pub line: u32,
}

/// Class, method name, file and module, as strings, and the `Class`: `u32`
/// read-only-heap offsets, [`NO_PART`] for none.
pub const METHOD_PARTS: usize = 5;
pub const NO_PART: u32 = u32::MAX;

/// One call site, as the builder describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// Return address, from the start of the image's code.
    pub ret: u32,
    /// The function's index.
    pub function: u32,
    pub bci: u32,
    /// `rbp` offsets of the frame's reference slots.
    pub refs: Vec<i32>,
    /// The methods there, innermost first: more than one where some were
    /// compiled into their callers.
    pub lines: Vec<Line>,
    /// The innermost is a `Throwable` constructor or `fillInStackTrace`,
    /// dropped while it is at the top of a captured trace (as HotSpot does).
    pub throwable_init: bool,
}

fn put(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn zigzag(v: i32) -> u32 {
    (v << 1 ^ v >> 31) as u32
}

/// `[u32]` varint reader.
#[derive(Clone, Copy)]
struct Reader(*const u8);

impl Reader {
    /// # Safety
    /// The reader is inside an encoded table.
    unsafe fn next(&mut self) -> u32 {
        let (mut v, mut shift) = (0, 0);
        loop {
            // SAFETY: caller contract.
            let b = unsafe {
                let b = self.0.read();
                self.0 = self.0.add(1);
                b
            };
            v |= u32::from(b & 0x7F) << shift;
            if b < 0x80 {
                return v;
            }
            shift += 7;
        }
    }

    /// # Safety
    /// As [`Reader::next`].
    unsafe fn signed(&mut self) -> i32 {
        // SAFETY: caller contract.
        let v = unsafe { self.next() };
        (v >> 1) as i32 ^ -((v & 1) as i32)
    }
}

/// `[count]`, then the slots as differences in words.
fn refs_bytes(refs: &[i32]) -> Vec<u8> {
    let mut out = Vec::new();
    // Cast: a frame has far fewer than u32::MAX slots.
    put(&mut out, refs.len() as u32);
    let mut last = 0;
    for &r in refs {
        debug_assert_eq!(r % 8, 0, "slots are words");
        put(&mut out, zigzag(r / 8 - last));
        last = r / 8;
    }
    out
}

/// The frame table of `sites`.
pub fn encode(mut sites: Vec<Site>) -> Vec<u8> {
    use std::collections::HashMap;
    sites.sort_by_key(|s| s.ret);
    let mut lists: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut refs_pool = Vec::new();
    // A chain is its innermost frame and where the rest is; 0 ends it.
    let mut chains: HashMap<(Line, u32), u32> = HashMap::new();
    let mut chain_pool = vec![0u8];
    let (mut keys, mut places, mut data) = (Vec::new(), Vec::new(), Vec::new());
    for of_one in sites.chunk_by(|a, b| a.function == b.function) {
        for block in of_one.chunks(BLOCK) {
            keys.push(block[0].ret);
            // Casts: tables are far below 4 GiB.
            places.push(data.len() as u32);
            put(&mut data, block.len() as u32);
            put(&mut data, block[0].function);
            let (mut ret, mut bci) = (block[0].ret, 0);
            for s in block {
                put(&mut data, s.ret - ret);
                put(&mut data, zigzag(s.bci as i32 - bci));
                (ret, bci) = (s.ret, s.bci as i32);
                let list = refs_bytes(&s.refs);
                let at = *lists.entry(list).or_insert_with_key(|l| {
                    refs_pool.extend(l);
                    (refs_pool.len() - l.len()) as u32
                });
                put(&mut data, at);
                let chain = s.lines.iter().rev().fold(0, |rest, &l| {
                    *chains.entry((l, rest)).or_insert_with(|| {
                        let at = chain_pool.len() as u32;
                        put(&mut chain_pool, l.method / 8);
                        put(&mut chain_pool, l.line);
                        put(&mut chain_pool, if rest == 0 { 0 } else { at - rest });
                        at
                    })
                });
                put(&mut data, chain << 1 | u32::from(s.throwable_init));
            }
        }
    }
    let start = HEADER + 8 * keys.len();
    let refs_at = start + data.len();
    let chains_at = refs_at + refs_pool.len();
    let mut out = Vec::with_capacity(chains_at + chain_pool.len());
    for w in [keys.len() as u32, refs_at as u32, chains_at as u32, 0] {
        out.extend(w.to_le_bytes());
    }
    out.extend(keys.iter().flat_map(|k| k.to_le_bytes()));
    out.extend(places.iter().flat_map(|p| (p + start as u32).to_le_bytes()));
    out.extend([data, refs_pool, chain_pool].concat());
    out
}

/// A call site found in a frame table.
#[derive(Clone, Copy)]
pub(crate) struct Found {
    pub function: u32,
    pub bci: i32,
    pub throwable_init: bool,
    refs: Reader,
    chain: u32,
    chains: *const u8,
}

impl Found {
    /// Call `f` with the `rbp` offset of each reference slot.
    pub fn each_ref(&self, mut f: impl FnMut(isize)) {
        let mut r = self.refs;
        // SAFETY: `find` made the reader from a table that outlives `self`.
        unsafe {
            let mut slot = 0;
            for _ in 0..r.next() {
                slot += r.signed();
                f(8 * slot as isize);
            }
        }
    }

    /// The methods at the site, innermost first.
    pub fn lines(&self) -> impl Iterator<Item = Line> {
        let (mut at, chains) = (self.chain, self.chains);
        std::iter::from_fn(move || {
            if at == 0 {
                return None;
            }
            // SAFETY: as in `each_ref`; chains lie before what refers to them.
            unsafe {
                let mut r = Reader(chains.add(at as usize));
                let method = 8 * r.next();
                let line = r.next();
                let back = r.next();
                at = if back == 0 { 0 } else { at - back };
                Some(Line { method, line })
            }
        })
    }
}

/// The site of `table` whose return address is `ret`.
///
/// # Safety
/// `table` is null or written by [`encode`], 4-aligned, and outlives the result.
pub(crate) unsafe fn find(table: *const u8, ret: u32) -> Option<Found> {
    if table.is_null() {
        return None;
    }
    // SAFETY: caller contract; the offsets are the encoder's.
    unsafe {
        let [n, refs_at, chains_at, _] = (table as *const [u32; 4]).read();
        let keys = std::slice::from_raw_parts(table.add(HEADER) as *const u32, n as usize);
        let block = keys.partition_point(|&k| k <= ret).checked_sub(1)?;
        let place = (table.add(HEADER) as *const u32).add(n as usize + block);
        let mut r = Reader(table.add(place.read() as usize));
        let count = r.next();
        let function = r.next();
        let (mut at, mut bci) = (keys[block], 0);
        for _ in 0..count {
            at += r.next();
            bci += r.signed();
            let refs = r.next();
            let chain = r.next();
            if at == ret {
                return Some(Found {
                    function,
                    bci,
                    throwable_init: chain & 1 == 1,
                    refs: Reader(table.add((refs_at + refs) as usize)),
                    chain: chain >> 1,
                    chains: table.add(chains_at as usize),
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
