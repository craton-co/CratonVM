// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

/// What [`find`] says about `ret`, as the [`Site`] that was encoded.
fn look_up(words: &[u32], ret: u32) -> Option<Site> {
    // SAFETY: an encoded table, aligned as `u32`s.
    let f = unsafe { find(words.as_ptr() as *const u8, ret) }?;
    let mut refs = Vec::new();
    f.each_ref(|o| refs.push(o as i32));
    Some(Site {
        ret,
        function: f.function,
        bci: f.bci as u32,
        refs,
        lines: f.lines().collect(),
        throwable_init: f.throwable_init,
    })
}

#[test]
fn every_call_site_is_found_with_all_it_was_given() {
    let line = |method, line| Line { method, line };
    let sites: Vec<Site> = (0..200u32)
        .map(|i| Site {
            ret: 7 + i * 300,
            function: i / 40,
            // Backwards too, as code is laid out.
            bci: (i * 37) % 101,
            refs: (0..i as i32 % 5).map(|k| -8 * (k * k + 1)).collect(),
            lines: match i % 4 {
                0 => vec![],
                1 => vec![line(16, i)],
                2 => vec![line(32, 0), line(16, 70000)],
                _ => vec![line(1 << 20, 3), line(32, 0), line(16, 70000)],
            },
            throwable_init: i % 7 == 0,
        })
        .collect();
    let mut shuffled = sites.clone();
    shuffled.reverse();
    let bytes = encode(shuffled);
    let words: Vec<u32> = bytes
        .chunks(4)
        .map(|c| {
            let mut w = [0; 4];
            w[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(w)
        })
        .collect();
    for s in &sites {
        assert_eq!(look_up(&words, s.ret).as_ref(), Some(s));
        assert_eq!(look_up(&words, s.ret + 1), None);
    }
    assert_eq!(look_up(&words, 0), None);
    // SAFETY: a null table has no sites.
    assert!(unsafe { find(std::ptr::null(), 7) }.is_none());
}
