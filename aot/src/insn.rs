// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Bytecode instruction lengths (JVMS 6.5): the one decoder both the
//! closed-world analysis and the compiler walk code with.

/// Fixed lengths by opcode; 0 = variable (switches, `wide`) or undefined.
const FIXED: [u8; 202] = {
    let mut t = [1u8; 202];
    // 2-byte: bipush, ldc, *load/*store with index, newarray.
    let two: [u8; 13] = [
        0x10, 0x12, 0x15, 0x16, 0x17, 0x18, 0x19, 0x36, 0x37, 0x38, 0x39, 0x3A, 0xBC,
    ];
    let mut i = 0;
    while i < two.len() {
        t[two[i] as usize] = 2;
        i += 1;
    }
    // 3-byte: sipush, ldc_w, ldc2_w, iinc, branches, field/method refs, new, anewarray, checkcast, instanceof.
    let mut op = 0x99;
    while op <= 0xA8 {
        t[op] = 3;
        op += 1;
    }
    let three: [u8; 17] = [
        0x11, 0x13, 0x14, 0x84, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xBB, 0xBD, 0xC0, 0xC1,
        0xC6, 0xC7,
    ];
    i = 0;
    while i < three.len() {
        t[three[i] as usize] = 3;
        i += 1;
    }
    t[0xA9] = 2; // ret
    t[0xB9] = 5; // invokeinterface
    t[0xBA] = 5; // invokedynamic
    t[0xC5] = 4; // multianewarray
    t[0xC8] = 5; // goto_w
    t[0xC9] = 5; // jsr_w
    t[0xAA] = 0; // tableswitch
    t[0xAB] = 0; // lookupswitch
    t[0xC4] = 0; // wide
    t
};

fn i32_at(code: &[u8], at: usize) -> Result<i32, String> {
    code.get(at..at + 4)
        .map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| "truncated switch".into())
}

/// First operand byte of a switch at `bci` (after 0–3 alignment pad bytes).
pub fn switch_operands(bci: usize) -> usize {
    (bci + 4) & !3
}

/// Length in bytes of the instruction at `bci`.
pub fn insn_len(code: &[u8], bci: usize) -> Result<usize, String> {
    let op = *code.get(bci).ok_or("truncated code")?;
    let len = match op {
        0xAA => {
            let at = switch_operands(bci);
            let (lo, hi) = (i32_at(code, at + 4)?, i32_at(code, at + 8)?);
            let n = usize::try_from(i64::from(hi) - i64::from(lo) + 1)
                .map_err(|_| "bad tableswitch")?;
            at + 12 + 4 * n - bci
        }
        0xAB => {
            let at = switch_operands(bci);
            let n = usize::try_from(i32_at(code, at + 4)?).map_err(|_| "bad lookupswitch")?;
            at + 8 + 8 * n - bci
        }
        0xC4 => match code.get(bci + 1) {
            Some(0x84) => 6,
            Some(_) => 4,
            None => return Err("truncated wide".into()),
        },
        _ => match FIXED.get(usize::from(op)) {
            Some(&n) if n > 0 => usize::from(n),
            _ => return Err(format!("undefined opcode 0x{op:02x}")),
        },
    };
    if bci + len > code.len() {
        return Err("truncated instruction".into());
    }
    Ok(len)
}

#[cfg(test)]
mod tests;

/// The opcode at `bci` and the local variable its operand names, looking
/// through a `wide` prefix (JVMS 6.5). The index means nothing for opcodes
/// without such an operand.
pub fn local_operand(code: &[u8], bci: usize) -> (u8, Option<usize>) {
    if code[bci] != 0xC4 {
        return (code[bci], code.get(bci + 1).map(|&b| usize::from(b)));
    }
    let index = code
        .get(bci + 2..bci + 4)
        .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])));
    (code.get(bci + 1).copied().unwrap_or(0xC4), index)
}
