#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {
    /// Inline guarded prefix for `java/lang/StringLatin1.equals([B[B)Z`:
    ///
    /// Both operands must be non-null `[B` arrays; null or unexpected kind tag
    /// declines cleanly to the `Op::Call` (so `StringLatin1.equals(null, null)`
    /// raises NPE in Java, unlike `Arrays.equals`). When both are valid `byte[]`:
    /// - `value == other` -> `1`
    /// - `value.length != other.length` -> `0`
    /// - otherwise `self.emit_str_byte_compare_loop(false)` (16-byte SSE2 ->
    ///   8-byte -> 1-byte) over `value.length` bytes -> `1` if all equal, else `0`.
    ///
    /// Scratch: RAX, RCX, RDX, RSI, R11, XMM0, XMM1 (before any decline: RCX, R11).
    pub(in crate::ir_lower) fn try_emit_ir_latin1_equals_prefix(
        &mut self,
        id: NodeId,
        info: &JitInvokeInfo,
    ) {
        use crate::IrStringSearchKind as K;
        if !K::Latin1Equals.admits_invoke_kind(info.invoke_kind) {
            self.note_string_prefix_declined(
                id,
                info,
                &format!("bad invoke_kind {}", info.invoke_kind),
            );
            return;
        }
        let node = &self.graph.nodes[id as usize];
        if node.inputs.len() != 4 || node.ty != IrType::Int {
            self.note_string_prefix_declined(
                id,
                info,
                &format!("shape inputs={} ty={:?}", node.inputs.len(), node.ty),
            );
            return;
        }
        let value = node.inputs[2];
        let other = node.inputs[3];
        if self.carry_names(value) || self.carry_names(other) {
            self.note_string_prefix_declined(id, info, "carry_names on argument");
            return;
        }
        let Some(slot) = self.prefix_result_slot(id, node.ty) else {
            self.note_string_prefix_declined(id, info, "no prefix_result_slot");
            return;
        };
        let Some(byte_array_tag) = cratonvm_types::primitive_array_kind_tags_byte("[B") else {
            self.note_string_prefix_declined(id, info, "missing [B kind tag");
            return;
        };
        const KIND_TAGS: u8 = cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8;
        const _: () = assert!(cratonvm_types::KIND_TAGS_BYTE_OFFSET <= 127);

        let mut decline: Vec<usize> = Vec::new();
        let mut answer_true: Vec<usize> = Vec::new();
        let mut answer_false: Vec<usize> = Vec::new();

        self.note_rcx_written();
        self.gp_load_value(RCX, value);
        self.gp_load_value(R11, other);

        // Both references must be non-null `[B` arrays; null declines so NPE runs in Java.
        self.emit_str_test_r64(RCX);
        decline.push(self.emit_jcc_rel32(0x84)); // JZ
        self.emit_str_test_r64(R11);
        decline.push(self.emit_jcc_rel32(0x84)); // JZ
        self.buf.emit(&[0x80, 0x79, KIND_TAGS, byte_array_tag]); // CMP BYTE [RCX+KIND_TAGS], [B
        decline.push(self.emit_jcc_rel32(0x85)); // JNE
        self.buf
            .emit(&[0x41, 0x80, 0x7B, KIND_TAGS, byte_array_tag]); // CMP BYTE [R11+KIND_TAGS], [B
        decline.push(self.emit_jcc_rel32(0x85)); // JNE

        // Same reference -> true (safe after non-null check).
        self.buf.emit(&[0x4C, 0x39, 0xD9]); // CMP RCX, R11
        answer_true.push(self.emit_jcc_rel32(0x84)); // JE

        // EAX = value.length; compare with other.length.
        self.emit_load_base_disp32(RAX, RCX, 8, false);
        self.buf.emit(&[0x41, 0x3B, 0x43, 0x08]); // CMP EAX, [R11+8]
        answer_false.push(self.emit_jcc_rel32(0x85)); // JNE

        // Compare EAX bytes via SSE2 / 8-byte / 1-byte loop.
        let (blk_mismatch, tail_done, byte_mismatch) = self.emit_str_byte_compare_loop(false);
        answer_false.extend(blk_mismatch);
        answer_false.push(byte_mismatch);
        answer_true.push(tail_done);

        for p in answer_false {
            self.patch_rel32_to_here(p);
        }
        self.buf.emit(&[0x31, 0xC0]); // XOR EAX, EAX
        let join_done = self.emit_jmp_rel32();

        for p in answer_true {
            self.patch_rel32_to_here(p);
        }
        self.buf.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // MOV EAX, 1

        self.patch_rel32_to_here(join_done);
        self.emit_prefix_result_store(id, slot);
        crate::ir_evidence::note(crate::ir_evidence::Transform::ScalarIntrinsic);
        let hit = self.emit_jmp_rel32();
        self.call_prefix_join = Some(hit);

        for p in decline {
            self.patch_rel32_to_here(p);
        }
    }
}
