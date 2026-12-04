// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! A minimal SPIR-V binary writer: just the opcodes and enumerants the
//! kernel lowering in `lib.rs` emits. Numbers are from the SPIR-V 1.3
//! unified specification and the GLSL.std.450 extended instruction set.

use std::collections::HashMap;

pub(crate) mod op {
    pub const EXTENSION: u16 = 10;
    pub const EXT_INST_IMPORT: u16 = 11;
    pub const EXT_INST: u16 = 12;
    pub const MEMORY_MODEL: u16 = 14;
    pub const ENTRY_POINT: u16 = 15;
    pub const EXECUTION_MODE: u16 = 16;
    pub const CAPABILITY: u16 = 17;
    pub const TYPE_VOID: u16 = 19;
    pub const TYPE_BOOL: u16 = 20;
    pub const TYPE_INT: u16 = 21;
    pub const TYPE_FLOAT: u16 = 22;
    pub const TYPE_VECTOR: u16 = 23;
    pub const TYPE_RUNTIME_ARRAY: u16 = 29;
    pub const TYPE_STRUCT: u16 = 30;
    pub const TYPE_POINTER: u16 = 32;
    pub const TYPE_FUNCTION: u16 = 33;
    pub const CONSTANT_TRUE: u16 = 41;
    pub const CONSTANT_FALSE: u16 = 42;
    pub const CONSTANT: u16 = 43;
    pub const CONSTANT_COMPOSITE: u16 = 44;
    pub const SPEC_CONSTANT: u16 = 50;
    pub const SPEC_CONSTANT_COMPOSITE: u16 = 51;
    pub const FUNCTION: u16 = 54;
    pub const FUNCTION_END: u16 = 56;
    pub const VARIABLE: u16 = 59;
    pub const LOAD: u16 = 61;
    pub const STORE: u16 = 62;
    pub const ACCESS_CHAIN: u16 = 65;
    pub const DECORATE: u16 = 71;
    pub const MEMBER_DECORATE: u16 = 72;
    pub const COMPOSITE_CONSTRUCT: u16 = 80;
    pub const COMPOSITE_EXTRACT: u16 = 81;
    pub const CONVERT_F_TO_S: u16 = 110;
    pub const CONVERT_S_TO_F: u16 = 111;
    pub const CONVERT_U_TO_F: u16 = 112;
    pub const U_CONVERT: u16 = 113;
    pub const S_CONVERT: u16 = 114;
    pub const F_CONVERT: u16 = 115;
    pub const BITCAST: u16 = 124;
    pub const I_ADD: u16 = 128;
    pub const F_ADD: u16 = 129;
    pub const I_SUB: u16 = 130;
    pub const F_SUB: u16 = 131;
    pub const I_MUL: u16 = 132;
    pub const F_MUL: u16 = 133;
    pub const U_DIV: u16 = 134;
    pub const S_DIV: u16 = 135;
    pub const F_DIV: u16 = 136;
    pub const IS_NAN: u16 = 156;
    pub const LOGICAL_OR: u16 = 166;
    pub const LOGICAL_AND: u16 = 167;
    pub const LOGICAL_NOT: u16 = 168;
    pub const SELECT: u16 = 169;
    pub const I_EQUAL: u16 = 170;
    pub const I_NOT_EQUAL: u16 = 171;
    pub const U_GREATER_THAN: u16 = 172;
    pub const S_GREATER_THAN: u16 = 173;
    pub const U_GREATER_THAN_EQUAL: u16 = 174;
    pub const S_GREATER_THAN_EQUAL: u16 = 175;
    pub const U_LESS_THAN: u16 = 176;
    pub const S_LESS_THAN: u16 = 177;
    pub const U_LESS_THAN_EQUAL: u16 = 178;
    pub const S_LESS_THAN_EQUAL: u16 = 179;
    pub const F_ORD_EQUAL: u16 = 180;
    pub const F_ORD_NOT_EQUAL: u16 = 182;
    pub const F_ORD_LESS_THAN: u16 = 184;
    pub const F_ORD_GREATER_THAN: u16 = 186;
    pub const F_ORD_LESS_THAN_EQUAL: u16 = 188;
    pub const F_ORD_GREATER_THAN_EQUAL: u16 = 190;
    pub const SHIFT_RIGHT_LOGICAL: u16 = 194;
    pub const SHIFT_RIGHT_ARITHMETIC: u16 = 195;
    pub const SHIFT_LEFT_LOGICAL: u16 = 196;
    pub const BITWISE_OR: u16 = 197;
    pub const BITWISE_XOR: u16 = 198;
    pub const BITWISE_AND: u16 = 199;
    pub const NOT: u16 = 200;
    pub const BIT_FIELD_S_EXTRACT: u16 = 202;
    pub const BIT_FIELD_U_EXTRACT: u16 = 203;
    pub const ATOMIC_I_ADD: u16 = 234;
    pub const ATOMIC_AND: u16 = 240;
    pub const ATOMIC_OR: u16 = 241;
    pub const LOOP_MERGE: u16 = 246;
    pub const SELECTION_MERGE: u16 = 247;
    pub const LABEL: u16 = 248;
    pub const BRANCH: u16 = 249;
    pub const BRANCH_CONDITIONAL: u16 = 250;
    pub const SWITCH: u16 = 251;
    pub const RETURN: u16 = 253;
}

pub(crate) mod cap {
    pub const SHADER: u32 = 1;
    pub const FLOAT64: u32 = 10;
    pub const INT64: u32 = 11;
    pub const DENORM_PRESERVE: u32 = 4464;
    pub const SIGNED_ZERO_INF_NAN_PRESERVE: u32 = 4466;
}

pub(crate) mod deco {
    pub const SPEC_ID: u32 = 1;
    pub const BLOCK: u32 = 2;
    pub const ARRAY_STRIDE: u32 = 6;
    pub const BUILT_IN: u32 = 11;
    pub const ALIASED: u32 = 20;
    pub const BINDING: u32 = 33;
    pub const DESCRIPTOR_SET: u32 = 34;
    pub const OFFSET: u32 = 35;
    pub const NO_CONTRACTION: u32 = 42;
}

pub(crate) mod builtin {
    pub const WORKGROUP_SIZE: u32 = 25;
    pub const WORKGROUP_ID: u32 = 26;
    pub const LOCAL_INVOCATION_ID: u32 = 27;
}

pub(crate) mod storage {
    pub const INPUT: u32 = 1;
    pub const FUNCTION: u32 = 7;
    pub const PUSH_CONSTANT: u32 = 9;
    pub const STORAGE_BUFFER: u32 = 12;
}

pub(crate) mod mode {
    pub const LOCAL_SIZE: u32 = 17;
    pub const DENORM_PRESERVE: u32 = 4459;
    pub const SIGNED_ZERO_INF_NAN_PRESERVE: u32 = 4461;
}

pub(crate) mod glsl {
    pub const TRUNC: u32 = 3;
    pub const EXP2: u32 = 29;
    pub const SQRT: u32 = 31;
    pub const FMA: u32 = 50;
    pub const UNPACK_HALF_2X16: u32 = 62;
}

/// Scope `Device` and memory semantics `None` (relaxed), as id-operands
/// of the atomics need them.
pub(crate) const SCOPE_DEVICE: u32 = 1;

/// Append one instruction word stream to `buf`.
pub(crate) fn inst(buf: &mut Vec<u32>, opcode: u16, operands: &[u32]) {
    buf.push(((operands.len() as u32 + 1) << 16) | u32::from(opcode));
    buf.extend_from_slice(operands);
}

/// A NUL-terminated, zero-padded literal string.
pub(crate) fn string(s: &str) -> Vec<u32> {
    let mut bytes = s.as_bytes().to_vec();
    bytes.push(0);
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    bytes
        .chunks(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Module-level sections in the order the SPIR-V logical layout requires.
#[derive(Default)]
pub(crate) struct Builder {
    bound: u32,
    caps: Vec<u32>,
    exts: Vec<&'static str>,
    pub glsl: u32,
    pub entries: Vec<u32>,
    pub modes: Vec<u32>,
    pub annotations: Vec<u32>,
    pub globals: Vec<u32>,
    pub functions: Vec<u32>,
    dedup: HashMap<(u16, Vec<u32>), u32>,
}

impl Builder {
    pub fn new() -> Self {
        let mut b = Self {
            bound: 1,
            ..Self::default()
        };
        b.glsl = b.id();
        b.capability(cap::SHADER);
        b
    }

    pub fn id(&mut self) -> u32 {
        let id = self.bound;
        self.bound += 1;
        id
    }

    pub fn capability(&mut self, c: u32) {
        if !self.caps.contains(&c) {
            self.caps.push(c);
        }
    }

    pub fn extension(&mut self, e: &'static str) {
        if !self.exts.contains(&e) {
            self.exts.push(e);
        }
    }

    /// A type or constant declared once per distinct operand list.
    /// `operands` excludes the result id (and, for constants, starts with
    /// the result type).
    pub fn global(&mut self, opcode: u16, operands: &[u32]) -> u32 {
        let key = (opcode, operands.to_vec());
        if let Some(&id) = self.dedup.get(&key) {
            return id;
        }
        let id = self.id();
        self.global_with_id(opcode, id, operands);
        self.dedup.insert(key, id);
        id
    }

    /// A global with a fresh, never-shared id (structs that carry their
    /// own decorations, variables, spec constants).
    pub fn global_unique(&mut self, opcode: u16, operands: &[u32]) -> u32 {
        let id = self.id();
        self.global_with_id(opcode, id, operands);
        id
    }

    fn global_with_id(&mut self, opcode: u16, id: u32, operands: &[u32]) {
        // Types put the result id first; constants and variables put the
        // result type first.
        let mut words = Vec::with_capacity(operands.len() + 1);
        if matches!(
            opcode,
            op::CONSTANT
                | op::CONSTANT_TRUE
                | op::CONSTANT_FALSE
                | op::CONSTANT_COMPOSITE
                | op::SPEC_CONSTANT
                | op::SPEC_CONSTANT_COMPOSITE
                | op::VARIABLE
        ) {
            words.push(operands[0]);
            words.push(id);
            words.extend_from_slice(&operands[1..]);
        } else {
            words.push(id);
            words.extend_from_slice(operands);
        }
        inst(&mut self.globals, opcode, &words);
    }

    pub fn decorate(&mut self, target: u32, decoration: u32, extra: &[u32]) {
        let mut w = vec![target, decoration];
        w.extend_from_slice(extra);
        inst(&mut self.annotations, op::DECORATE, &w);
    }

    pub fn member_decorate(&mut self, ty: u32, member: u32, decoration: u32, extra: &[u32]) {
        let mut w = vec![ty, member, decoration];
        w.extend_from_slice(extra);
        inst(&mut self.annotations, op::MEMBER_DECORATE, &w);
    }

    /// The finished module, SPIR-V 1.3 (Vulkan 1.1).
    pub fn finish(self) -> Vec<u32> {
        let mut out = vec![0x0723_0203, 0x0001_0300, 0, self.bound, 0];
        for c in &self.caps {
            inst(&mut out, op::CAPABILITY, &[*c]);
        }
        for e in &self.exts {
            inst(&mut out, op::EXTENSION, &string(e));
        }
        let mut imp = vec![self.glsl];
        imp.extend(string("GLSL.std.450"));
        inst(&mut out, op::EXT_INST_IMPORT, &imp);
        inst(&mut out, op::MEMORY_MODEL, &[0, 1]); // Logical, GLSL450
        out.extend(self.entries);
        out.extend(self.modes);
        out.extend(self.annotations);
        out.extend(self.globals);
        out.extend(self.functions);
        out
    }
}
