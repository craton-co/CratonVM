// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Inline AArch64 call-site fast-path prefixes for `a64_ir_lower` (`Op::Call`).
//!
//! Every prefix adheres to a strict zero-clobber decline contract:
//! - Only dedicated scratches (`SCRATCH0..2 = X13..X15`, `IP0..1 = X16..X17`,
//!   `FP_SCRATCH0..1 = D30..D31`) are written before all decline guards pass.
//! - Any unexpected receiver, null, legacy layout, UTF-16 coder, overflow,
//!   or full TLAB branches cleanly to `slow_lbl` (`emit_standard_java_call`)
//!   before mutating any heap or thread state.
//! - Multi-step temporaries stay in `SCRATCH0..2` / `FP_SCRATCH0..1` so
//!   `A64Masm` macro helpers may freely use `IP0` / `IP1`.

use cratonvm_jit_aarch64::{Cond, Reg, XZR};
use cratonvm_types::{
    narrow_oop::narrow_oops_enabled, ArrayElementType, ClassId, ObjectHeader, ObjectKind,
    ARRAY_DATA_OFFSET, ARRAY_LENGTH_OFFSET, FIELD_CELL_PAYLOAD32_OFFSET,
    FIELD_CELL_PAYLOAD64_OFFSET, FIELD_CELL_TAG_OBJECT, FIELD_CELL_TAG_OFFSET,
    GC_FLAGS_BYTE_OFFSET, GC_FLAG_COMPACT, GC_FLAG_HEADER, HEADER_SIZE, IDENTITY_HASH_OFFSET,
    KIND_TAGS_BYTE_OFFSET, KIND_TAG_BYTE_MASK, MARK_WORD_OFFSET, NUM_SLOTS_OFFSET, SLOT_SIZE,
};

#[derive(Clone, Copy)]
enum IntCacheBacking {
    NativeSlots {
        base: u64,
        len: u32,
    },
    JdkStaticField {
        base_cell_addr: usize,
        field_index: u32,
        known_len: u32,
    },
}

impl IntCacheBacking {
    #[inline]
    fn known_cache_len(self) -> Option<u32> {
        match self {
            Self::NativeSlots { len, .. } if len >= 256 => Some(len),
            Self::JdkStaticField { known_len, .. } if known_len >= 256 => Some(known_len),
            _ => None,
        }
    }
}

use crate::a64_masm::{GpMemWidth, MasmLabel, OrderedWidth, TargetRegs};
use crate::deopt::{DeoptAction, DeoptReason};
use crate::ir::{IrType, NodeId};
use crate::JitInvokeInfo;

use super::regalloc::{FP_SCRATCH0, FP_SCRATCH1, SCRATCH0, SCRATCH1, SCRATCH2, THREAD_REG};
use super::A64Lowerer;

impl<'a> A64Lowerer<'a> {
    pub(super) fn try_emit_call_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if narrow_oops_enabled() {
            return false;
        }
        match (info.class_name, info.method_name, info.descriptor) {
            ("java/lang/Integer", "valueOf", "(I)Ljava/lang/Integer;")
                if info.invoke_kind == 3 && arg_nodes.len() == 1 && ty == IrType::Ref =>
            {
                self.try_emit_integer_value_of_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/Long", "valueOf", "(J)Ljava/lang/Long;")
                if info.invoke_kind == 3 && arg_nodes.len() == 1 && ty == IrType::Ref =>
            {
                self.try_emit_long_value_of_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/Long", "longValue", "()J")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Long =>
            {
                self.try_emit_long_unbox_or_hash_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc, false,
                )
            }
            ("java/lang/Long", "hashCode", "()I")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                self.try_emit_long_unbox_or_hash_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc, true,
                )
            }
            ("java/lang/Integer", "intValue", "()I")
            | ("java/lang/Integer", "hashCode", "()I")
            | ("java/lang/Object", "hashCode", "()I")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                self.try_emit_integer_unbox_or_hash_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc,
                )
            }
            ("java/lang/Long", "equals", "(Ljava/lang/Object;)Z")
                if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_long_equals_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/String", "equals", "(Ljava/lang/Object;)Z")
                if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_string_equals_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/StringLatin1", "equals", "([B[B)Z")
                if info.invoke_kind == 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_string_latin1_equals_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc,
                )
            }
            ("java/lang/Integer", "equals", "(Ljava/lang/Object;)Z")
            | ("java/lang/Object", "equals", "(Ljava/lang/Object;)Z")
                if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_integer_equals_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/Integer", "compare", "(II)I")
                if info.invoke_kind == 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_prim_compare_prefix(nid, arg_nodes, true)
            }
            ("java/lang/Math", "min" | "max", "(II)I")
                if info.invoke_kind == 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_math_minmax_prefix(nid, arg_nodes, true, info.method_name == "min")
            }
            ("java/lang/Math", "min" | "max", "(JJ)J")
                if info.invoke_kind == 3 && arg_nodes.len() == 2 && ty == IrType::Long =>
            {
                self.try_emit_math_minmax_prefix(nid, arg_nodes, false, info.method_name == "min")
            }
            ("java/lang/ref/Reference", "reachabilityFence", "(Ljava/lang/Object;)V")
                if info.invoke_kind == 3 && arg_nodes.len() == 1 && ty == IrType::Void =>
            {
                crate::ir_evidence::note_call_prefix();
                true
            }
            (
                "java/lang/ref/Reference"
                | "java/lang/ref/WeakReference"
                | "java/lang/ThreadLocal$ThreadLocalMap$Entry"
                | "java/util/WeakHashMap$Entry",
                "get" | "get0",
                "()Ljava/lang/Object;",
            ) if matches!(info.invoke_kind, 0 | 1)
                && arg_nodes.len() == 1
                && ty == IrType::Ref =>
            {
                self.try_emit_reference_get_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "java/lang/ref/Reference"
                | "java/lang/ref/WeakReference"
                | "java/lang/ref/SoftReference"
                | "java/lang/ref/PhantomReference"
                | "java/lang/ThreadLocal$ThreadLocalMap$Entry"
                | "java/util/WeakHashMap$Entry",
                "refersTo" | "refersToImpl" | "refersTo0",
                "(Ljava/lang/Object;)Z",
            ) if matches!(info.invoke_kind, 0 | 1)
                && arg_nodes.len() == 2
                && ty == IrType::Int =>
            {
                self.try_emit_reference_refers_to_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/Long", "compare", "(JJ)I")
                if info.invoke_kind == 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_prim_compare_prefix(nid, arg_nodes, false)
            }
            ("java/lang/Long", "compareTo", "(Ljava/lang/Long;)I" | "(Ljava/lang/Object;)I")
                if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_long_compare_to_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "java/lang/String",
                "compareTo",
                "(Ljava/lang/String;)I" | "(Ljava/lang/Object;)I",
            ) if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Int => {
                self.try_emit_string_compare_to_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/StringLatin1", "compareTo", "([B[B)I")
                if info.invoke_kind == 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_string_latin1_compare_to_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc,
                )
            }
            (
                "java/lang/Integer" | "java/lang/Comparable",
                "compareTo",
                "(Ljava/lang/Object;)I" | "(Ljava/lang/Integer;)I",
            ) if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Int => {
                self.try_emit_integer_compare_to_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc,
                )
            }
            (_, "getClass", "()Ljava/lang/Class;")
                if matches!(info.invoke_kind, 0 | 1 | 2)
                    && arg_nodes.len() == 1
                    && ty == IrType::Ref =>
            {
                self.try_emit_object_get_class_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "java/util/ArrayList" | "java/util/List" | "java/util/Collection",
                "size" | "isEmpty",
                "()I" | "()Z",
            ) if matches!(info.invoke_kind, 0 | 1 | 2)
                && arg_nodes.len() == 1
                && ty == IrType::Int =>
            {
                self.try_emit_arraylist_size_prefix(
                    nid,
                    ty,
                    info_ptr,
                    info,
                    arg_nodes,
                    node_pc,
                    info.method_name == "isEmpty",
                )
            }
            (
                "java/util/ArrayList" | "java/util/List",
                "get",
                "(I)Ljava/lang/Object;",
            ) if matches!(info.invoke_kind, 0 | 1 | 2)
                && arg_nodes.len() == 2
                && ty == IrType::Ref =>
            {
                self.try_emit_arraylist_get_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "java/util/ArrayList" | "java/util/List" | "java/util/Collection",
                "add",
                "(Ljava/lang/Object;)Z",
            ) if matches!(info.invoke_kind, 0 | 1 | 2)
                && arg_nodes.len() == 2
                && ty == IrType::Int =>
            {
                self.try_emit_arraylist_add_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/util/HashMap" | "java/util/Map", "get", "(Ljava/lang/Object;)Ljava/lang/Object;")
                if matches!(info.invoke_kind, 0 | 1 | 2)
                    && arg_nodes.len() == 2
                    && ty == IrType::Ref =>
            {
                self.try_emit_hashmap_get_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "java/util/HashMap" | "java/util/Map",
                "put",
                "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
            ) if matches!(info.invoke_kind, 0 | 1 | 2)
                && arg_nodes.len() == 3
                && ty == IrType::Ref =>
            {
                self.try_emit_hashmap_put_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/String" | "java/lang/CharSequence", "length", "()I")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                self.try_emit_string_len_or_empty_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc, false,
                )
            }
            ("java/lang/String" | "java/lang/CharSequence", "isEmpty", "()Z")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                self.try_emit_string_len_or_empty_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc, true,
                )
            }
            ("java/lang/String" | "java/lang/CharSequence", "charAt", "(I)C")
                if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Int =>
            {
                self.try_emit_string_char_at_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/String", "hashCode", "()I")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                self.try_emit_string_hash_code_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/StringBuilder", "append", "(C)Ljava/lang/StringBuilder;")
                if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Ref =>
            {
                self.try_emit_sb_append_char_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/StringBuilder", "append", "(I)Ljava/lang/StringBuilder;")
                if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Ref =>
            {
                self.try_emit_sb_append_int_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/StringBuilder", "toString", "()Ljava/lang/String;")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Ref =>
            {
                self.try_emit_sb_to_string_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/String", "substring", "(II)Ljava/lang/String;")
            | ("java/lang/CharSequence", "subSequence", "(II)Ljava/lang/CharSequence;")
                if info.invoke_kind != 3 && arg_nodes.len() == 3 && ty == IrType::Ref =>
            {
                self.try_emit_string_substring_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/Long", "parseLong", "(Ljava/lang/String;)J")
                if info.invoke_kind == 3 && arg_nodes.len() == 1 && ty == IrType::Long =>
            {
                self.try_emit_long_parse_long_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc, None,
                )
            }
            ("java/lang/Long", "parseLong", "(Ljava/lang/String;I)J")
                if info.invoke_kind == 3 && arg_nodes.len() == 2 && ty == IrType::Long =>
            {
                self.try_emit_long_parse_long_prefix(
                    nid,
                    ty,
                    info_ptr,
                    info,
                    arg_nodes,
                    node_pc,
                    Some(arg_nodes[1]),
                )
            }
            ("java/util/regex/Matcher", "find", "()Z")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                self.try_emit_matcher_find_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/util/regex/Matcher", "group", "(I)Ljava/lang/String;")
                if info.invoke_kind != 3 && arg_nodes.len() == 2 && ty == IrType::Ref =>
            {
                self.try_emit_matcher_group_prefix(
                    nid,
                    ty,
                    info_ptr,
                    info,
                    arg_nodes,
                    node_pc,
                    Some(arg_nodes[1]),
                )
            }
            ("java/util/regex/Matcher", "group", "()Ljava/lang/String;")
                if info.invoke_kind != 3 && arg_nodes.len() == 1 && ty == IrType::Ref =>
            {
                self.try_emit_matcher_group_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc, None)
            }
            ("java/lang/System", "arraycopy", "(Ljava/lang/Object;ILjava/lang/Object;II)V")
                if info.invoke_kind == 3 && arg_nodes.len() == 5 && ty == IrType::Void =>
            {
                self.try_emit_prim_arraycopy_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "jdk/internal/misc/ScopedMemoryAccess",
                "copyMemoryInternal",
                "(Ljdk/internal/foreign/MemorySessionImpl;Ljdk/internal/foreign/MemorySessionImpl;Ljava/lang/Object;JLjava/lang/Object;JJ)V",
            ) if info.invoke_kind != 3 && arg_nodes.len() == 8 && ty == IrType::Void => {
                self.try_emit_copy_memory_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc, true,
                )
            }
            (
                "jdk/internal/misc/Unsafe",
                "copyMemory0",
                "(Ljava/lang/Object;JLjava/lang/Object;JJ)V",
            ) if info.invoke_kind != 3 && arg_nodes.len() == 6 && ty == IrType::Void => {
                self.try_emit_copy_memory_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc, false,
                )
            }
            (
                "java/lang/Enum",
                "ordinal" | "name" | "compareTo",
                "()I" | "()Ljava/lang/String;" | "(Ljava/lang/Enum;)I",
            ) if info.invoke_kind != 3 => {
                self.try_emit_enum_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "java/nio/Buffer"
                | "java/nio/ByteBuffer"
                | "java/nio/MappedByteBuffer"
                | "java/nio/DirectByteBuffer"
                | "java/nio/HeapByteBuffer",
                _,
                _,
            ) if matches!(info.invoke_kind, 0 | 1 | 2) => {
                self.try_emit_byte_buffer_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "java/util/concurrent/atomic/AtomicReferenceArray",
                "get" | "getAcquire" | "getOpaque" | "getPlain" | "length",
                _,
            ) if matches!(info.invoke_kind, 0 | 1) => {
                self.try_emit_atomic_ref_array_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "java/lang/Thread",
                "currentThread" | "currentCarrierThread",
                "()Ljava/lang/Thread;",
            ) if info.invoke_kind == 3 && arg_nodes.is_empty() && ty == IrType::Ref => {
                self.try_emit_current_thread_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (cls, "clone", "()Ljava/lang/Object;")
                if info.invoke_kind == 0
                    && arg_nodes.len() == 1
                    && ty == IrType::Ref
                    && cls.starts_with('[') =>
            {
                self.try_emit_array_clone_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (cls, "clone", "()Ljava/lang/Object;")
                if arg_nodes.len() == 1
                    && ty == IrType::Ref
                    && !cls.starts_with('[')
                    && (info.invoke_kind == 0
                        || (info.invoke_kind == 1 && cls == "java/lang/Object")) =>
            {
                self.try_emit_object_clone_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/Class", "isInstance", "(Ljava/lang/Object;)Z")
                if matches!(info.invoke_kind, 0 | 1)
                    && arg_nodes.len() == 2
                    && ty == IrType::Int =>
            {
                self.try_emit_class_is_instance_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            ("java/lang/Class", "isAssignableFrom", "(Ljava/lang/Class;)Z")
                if matches!(info.invoke_kind, 0 | 1)
                    && arg_nodes.len() == 2
                    && ty == IrType::Int =>
            {
                self.try_emit_class_is_assignable_prefix(
                    nid, ty, info_ptr, info, arg_nodes, node_pc,
                )
            }
            ("java/lang/invoke/VarHandle", _, _) => {
                self.try_emit_vh_const_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
                    || self.try_emit_vh_const_array_prefix(
                        nid, ty, info_ptr, info, arg_nodes, node_pc,
                    )
                    || self.try_emit_byte_array_view_prefix(
                        nid, ty, info_ptr, info, arg_nodes, node_pc,
                    )
            }
            (
                "java/util/concurrent/atomic/AtomicLong"
                | "java/util/concurrent/atomic/AtomicInteger"
                | "java/util/concurrent/atomic/AtomicBoolean",
                _,
                _,
            ) if matches!(info.invoke_kind, 0 | 1) => {
                self.try_emit_atomic_scalar_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
            }
            (
                "jdk/internal/util/ByteArray"
                | "jdk/internal/util/ByteArrayLittleEndian"
                | "java/util/zip/ZipUtils",
                _,
                _,
            ) => self.try_emit_byte_array_view_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc),
            ("jdk/internal/misc/Unsafe" | "sun/misc/Unsafe", _, _)
                if matches!(info.invoke_kind, 0 | 1) =>
            {
                self.try_emit_unsafe_fence_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc)
                    || self.try_emit_unsafe_ref_array_prefix(
                        nid, ty, info_ptr, info, arg_nodes, node_pc,
                    )
                    || self.try_emit_unsafe_prim_or_rmw_prefix(
                        nid, ty, info_ptr, info, arg_nodes, node_pc,
                    )
            }
            _ => false,
        }
    }

    /// Decline to `slow_lbl` if ZGC plain read barrier is armed.
    fn emit_zgc_unarmed_guard(&mut self, slow_lbl: MasmLabel) {
        let addr = self.direct_helpers.zgc_read_barrier_armed_addr;
        if addr != 0 {
            self.masm.mov_imm64(TargetRegs::IP0, addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
        }
    }

    /// Decline to `slow_lbl` if any JVMTI object-allocation event listener is armed.
    fn emit_jvmti_alloc_unarmed_guard(&mut self, slow_lbl: MasmLabel) {
        let addr = self.direct_helpers.jvmti_alloc_events_word;
        if addr != 0 {
            self.masm.mov_imm64(TargetRegs::IP0, addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.mov_imm32(
                TargetRegs::IP0,
                crate::direct_helpers::JVMTI_ALLOC_EVENT_BITS as i32,
            );
            self.masm
                .emit_raw(|e| e.and_w(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0));
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
        }
    }

    /// Verify `r_obj` is a non-null compact plain object of exact `class_id` in ONE 64-bit load!
    /// Uses only `IP0` / `IP1`!
    fn emit_check_compact_exact_class(&mut self, r_obj: Reg, class_id: u32, miss_lbl: MasmLabel) {
        const _: () = assert!(GC_FLAGS_BYTE_OFFSET == 7);
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;
        self.masm.cbz(r_obj, miss_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, r_obj, 0);
        self.masm.tbz(TargetRegs::IP1, compact_hdr_bit, miss_lbl);
        self.masm.cmp_imm_w_any(TargetRegs::IP1, class_id as i32);
        self.masm.b_cond(Cond::NE, miss_lbl);
    }

    fn finish_prefix_with_fallback(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
        result_reg: Reg,
        slow_lbl: MasmLabel,
    ) -> bool {
        crate::ir_evidence::note_call_prefix();
        let done_lbl = self.masm.new_label();
        if ty != IrType::Void {
            let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
            if dst != result_reg {
                self.masm.mov_rr(dst, result_reg);
            }
            self.finish_gpr_write(nid, dst);
        }
        self.masm.b(done_lbl);

        self.masm.bind(slow_lbl);
        self.emit_standard_java_call(nid, ty, info_ptr, info, arg_nodes, node_pc);
        self.masm.bind(done_lbl);
        true
    }

    fn resolve_int_cache_backing(&self) -> Option<IntCacheBacking> {
        if let Some((base, len)) = crate::ir_lower::ir_integer_cache_slots(self.direct_helpers) {
            return Some(IntCacheBacking::NativeSlots { base, len });
        }
        let put = crate::ir_hashmap_put_layout_current()?;
        if put.jdk_int_cache_class_id == 0 {
            return None;
        }
        let base_cell_addr = self.direct_helpers.resolve_static_base(
            put.jdk_int_cache_class_id,
            put.jdk_int_cache_field_index as usize,
        )?;
        let known_len = if self
            .direct_helpers
            .class_is_initialized(put.jdk_int_cache_class_id)
        {
            put.jdk_int_cache_len
        } else {
            0
        };
        Some(IntCacheBacking::JdkStaticField {
            base_cell_addr,
            field_index: put.jdk_int_cache_field_index,
            known_len,
        })
    }

    /// Look up `val_reg` (signed 32-bit int) in `backing`:
    /// - If `(val + 128) as u32 < cache_len` and the cached box is non-null, writes the
    ///   box `ObjectRef` into `dst_reg` and jumps to `hit_lbl` (`val_reg` may equal `dst_reg`).
    /// - If `(val + 128) as u32 >= cache_len`, falls through to `oob_lbl` with `val_reg`
    ///   still holding the original 32-bit `val`!
    /// - If the cache table/slot is uninitialized (`null`), branches to `slow_lbl`!
    /// Uses ONLY `IP0` and `IP1` as temporaries (`SCRATCH0..2` other than `dst_reg` untouched)!
    fn emit_lookup_int_cache_box(
        &mut self,
        backing: IntCacheBacking,
        val_reg: Reg,
        dst_reg: Reg,
        oob_lbl: MasmLabel,
        hit_lbl: MasmLabel,
        slow_lbl: MasmLabel,
    ) {
        match backing {
            IntCacheBacking::NativeSlots { base, len } => {
                self.masm
                    .emit_raw(|e| e.add_imm_w(TargetRegs::IP1, val_reg, 128, false));
                self.masm.cmp_imm_w_any(TargetRegs::IP1, len as i32);
                self.masm.b_cond(Cond::HS, oob_lbl);
                self.masm.mov_imm64(TargetRegs::IP0, base);
                self.masm
                    .emit_raw(|e| e.ldr_x_reg_lsl3(dst_reg, TargetRegs::IP0, TargetRegs::IP1));
                self.masm.cbz(dst_reg, slow_lbl);
                self.masm.b(hit_lbl);
            }
            IntCacheBacking::JdkStaticField {
                base_cell_addr,
                field_index,
                known_len,
            } => {
                // Fast ALU range check before chasing `Integer$IntegerCache.cache` pointers
                // when `<clinit>` has already fixed `cache.length` (`256` default, immutable)!
                if known_len >= 256 {
                    self.masm
                        .emit_raw(|e| e.add_imm_w(TargetRegs::IP1, val_reg, 128, false));
                    self.masm.cmp_imm_w_any(TargetRegs::IP1, known_len as i32);
                    self.masm.b_cond(Cond::HS, oob_lbl);
                }
                let cell_off = (field_index as usize * SLOT_SIZE) as i32;
                self.masm.mov_imm64(TargetRegs::IP0, base_cell_addr as u64);
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP0, 0);
                self.masm.cbz(TargetRegs::IP0, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    TargetRegs::IP0,
                    cell_off + FIELD_CELL_TAG_OFFSET as i32,
                );
                self.masm
                    .cmp_imm_w_any(TargetRegs::IP1, FIELD_CELL_TAG_OBJECT as i32);
                self.masm.b_cond(Cond::NE, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP0,
                    TargetRegs::IP0,
                    cell_off + FIELD_CELL_PAYLOAD64_OFFSET as i32,
                );
                self.masm.cbz(TargetRegs::IP0, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    TargetRegs::IP0,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                // Temporarily bias `val_reg` by `+128` (32-bit zero-extended), restoring `-128` on `oob_lbl`!
                let restore_oob = self.masm.new_label();
                self.masm
                    .emit_raw(|e| e.add_imm_w(val_reg, val_reg, 128, false));
                self.masm.cmp_rr(val_reg, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::HS, restore_oob);
                self.masm
                    .add_imm64(TargetRegs::IP0, TargetRegs::IP0, ARRAY_DATA_OFFSET as i64);
                self.masm
                    .emit_raw(|e| e.ldr_x_reg_lsl3(dst_reg, TargetRegs::IP0, val_reg));
                if dst_reg != val_reg {
                    self.masm
                        .emit_raw(|e| e.sub_imm_w(val_reg, val_reg, 128, false));
                    self.masm.sxtw(val_reg, val_reg);
                }
                let ok_lbl = self.masm.new_label();
                self.masm.cbnz(dst_reg, ok_lbl);
                if dst_reg == val_reg {
                    // `dst_reg` is 0; reload not needed because `slow_lbl` reloads from `arg_nodes`!
                }
                self.masm.b(slow_lbl);
                self.masm.bind(ok_lbl);
                self.masm.b(hit_lbl);

                self.masm.bind(restore_oob);
                self.masm
                    .emit_raw(|e| e.sub_imm_w(val_reg, val_reg, 128, false));
                self.masm.sxtw(val_reg, val_reg);
                self.masm.b(oob_lbl);
            }
        }
    }

    // ── 1. `Integer.valueOf(int)` (cache table read + inline TLAB bump) ──
    fn try_emit_integer_value_of_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if self.elided_hashmap_box_nodes.contains(&nid) {
            crate::ir_evidence::note_call_prefix();
            return true;
        }
        let Some(cache_backing) = self.resolve_int_cache_backing() else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        let out_of_cache_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);

        self.emit_lookup_int_cache_box(
            cache_backing,
            SCRATCH0,
            SCRATCH2,
            out_of_cache_lbl,
            commit_lbl,
            slow_lbl,
        );

        // Out-of-cache fast TLAB allocation of compact `java/lang/Integer`!
        self.masm.bind(out_of_cache_lbl);
        let tlab_admitted = !cratonvm_types::jit_tlab_registration_required()
            && self.alloc.uses_thread_reg
            && self.helpers.tlab_cursor_offset_in_thread != self.helpers.tlab_end_offset_in_thread;
        let hm_int = crate::ir_collection_layouts_current()
            .and_then(|l| l.hash_map)
            .filter(|hm| hm.integer_class_id != 0 && hm.integer_value_compact_offset >= 8)
            .map(|hm| (hm.integer_class_id, hm.integer_value_compact_offset));
        let int_tlab_layout = tlab_admitted
            .then(|| {
                if let Some((cid, voff)) = hm_int {
                    Some((cid, Some(voff)))
                } else {
                    self.direct_helpers.integer_class_id().map(|cid| (cid, None))
                }
            })
            .flatten()
            .filter(|&(cid, _)| {
                self.direct_helpers.class_is_initialized(cid)
                    && crate::ir_lower::spliced_new_post_init_is_noop(cid, 1)
            })
            .and_then(|(cid, voff_opt)| {
                let total = cratonvm_types::compact_tlab_total_size(cid, 1)?;
                let val_off = if let Some(vo) = voff_opt {
                    vo
                } else {
                    let (vo, storage) = cratonvm_types::compact_field_disp_storage(cid, 0)?;
                    if storage.size_runtime() != 4 {
                        return None;
                    }
                    vo as i32
                };
                if total < 16 || total % 8 != 0 || total > 64 {
                    return None;
                }
                Some((cid, total, val_off, cratonvm_types::layout_replace_guard(cid)))
            });

        if let Some((int_cid, total, val_off, (guard_addr, expected))) = int_tlab_layout {
            self.emit_jvmti_alloc_unarmed_guard(slow_lbl);
            self.masm.mov_imm64(TargetRegs::IP0, guard_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cmp_imm64(TargetRegs::IP1, i64::from(expected));
            self.masm.b_cond(Cond::NE, slow_lbl);

            let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
            let end_off = self.helpers.tlab_end_offset_in_thread as i32;
            self.masm.cbz(THREAD_REG, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, 7);
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(SCRATCH2, SCRATCH2, !7u64);
            });
            self.masm.add_imm64(SCRATCH1, SCRATCH2, total as i64);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
            self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::HI, slow_lbl);

            const _: () = assert!(MARK_WORD_OFFSET == 4);
            let hdr64 = u64::from(int_cid)
                | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
            self.masm.mov_imm64(TargetRegs::IP0, hdr64);
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
            let mut off = 8usize;
            while off < total {
                self.masm
                    .str_gp(GpMemWidth::X64, XZR, SCRATCH2, off as i32);
                off += 8;
            }
            self.masm
                .str_gp(GpMemWidth::W32U, SCRATCH0, SCRATCH2, val_off);
            // JMM `final int value` freeze + TLAB header fence before publishing cursor!
            self.masm.store_store_fence();
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, cursor_off);
            self.masm.b(commit_lbl);
        } else {
            self.masm.b(slow_lbl);
        }

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 2. `Integer.intValue()` / `Integer.hashCode()` / `Object.hashCode()` ──
    fn try_emit_integer_unbox_or_hash_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let int_opt = self
            .direct_helpers
            .integer_class_id()
            .or_else(|| {
                crate::ir_collection_layouts_current()
                    .and_then(|l| l.hash_map)
                    .map(|hm| hm.integer_class_id)
                    .filter(|&c| c != 0)
            })
            .and_then(|cid| {
                cratonvm_types::compact_field_disp_storage(cid, 0)
                    .filter(|(_, s)| s.size_runtime() == 4)
                    .map(|(off, _)| (cid, off as i32))
            });
        let poly_obj = info.class_name == "java/lang/Object" && info.method_name == "hashCode";
        let long_opt = if poly_obj {
            self.resolve_long_compact_value_off()
        } else {
            None
        };
        let str_opt = if poly_obj {
            crate::ir_lower::CompileStringLayoutScope::current()
                .filter(|l| l.string_class_id != 0 && l.hash_compact_offset >= 8)
        } else {
            None
        };
        if int_opt.is_none() && long_opt.is_none() && str_opt.is_none() {
            return false;
        }
        let slow_lbl = self.masm.new_label();
        let hit_lbl = self.masm.new_label();
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;

        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 0);
        self.masm.tbz(TargetRegs::IP1, compact_hdr_bit, slow_lbl);

        if let Some((int_cid, val_off)) = int_opt {
            let next_arm = self.masm.new_label();
            self.masm.cmp_imm_w_any(TargetRegs::IP1, int_cid as i32);
            self.masm.b_cond(Cond::NE, next_arm);
            self.masm
                .ldr_gp(GpMemWidth::W32S, SCRATCH1, SCRATCH0, val_off);
            self.masm.b(hit_lbl);
            self.masm.bind(next_arm);
        }
        if let Some((long_cid, l_off)) = long_opt {
            let next_arm = self.masm.new_label();
            self.masm.cmp_imm_w_any(TargetRegs::IP1, long_cid as i32);
            self.masm.b_cond(Cond::NE, next_arm);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, l_off);
            self.masm.emit_raw(|e| {
                e.lsr_imm(TargetRegs::IP0, SCRATCH1, 32);
                e.eor_w(SCRATCH1, SCRATCH1, TargetRegs::IP0);
                e.sxtw(SCRATCH1, SCRATCH1);
            });
            self.masm.b(hit_lbl);
            self.masm.bind(next_arm);
        }
        if let Some(sl) = str_opt {
            self.masm
                .cmp_imm_w_any(TargetRegs::IP1, sl.string_class_id as i32);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32S, SCRATCH1, SCRATCH0, sl.hash_compact_offset);
            self.masm.cbz_w(SCRATCH1, slow_lbl);
            self.masm.b(hit_lbl);
        } else {
            self.masm.b(slow_lbl);
        }

        self.masm.bind(hit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH1, slow_lbl,
        )
    }

    // ── 3. `Integer.equals(Object)` / `Object.equals(Object)` ──
    fn try_emit_integer_equals_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let int_opt = self
            .direct_helpers
            .integer_class_id()
            .or_else(|| {
                crate::ir_collection_layouts_current()
                    .and_then(|l| l.hash_map)
                    .map(|hm| hm.integer_class_id)
                    .filter(|&c| c != 0)
            })
            .and_then(|cid| {
                cratonvm_types::compact_field_disp_storage(cid, 0)
                    .filter(|(_, s)| s.size_runtime() == 4)
                    .map(|(off, _)| (cid, off as i32))
            });
        let poly_obj = info.class_name == "java/lang/Object" && info.method_name == "equals";
        let long_opt = if poly_obj {
            self.resolve_long_compact_value_off()
        } else {
            None
        };
        let str_opt = if poly_obj {
            crate::ir_lower::CompileStringLayoutScope::current()
                .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        } else {
            None
        };
        if int_opt.is_none() && long_opt.is_none() && str_opt.is_none() {
            return false;
        }
        let slow_lbl = self.masm.new_label();
        let ret_true_lbl = self.masm.new_label();
        let ret_false_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;

        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm.tbz(TargetRegs::IP0, compact_hdr_bit, slow_lbl);

        if let Some((int_cid, val_off)) = int_opt {
            let next_arm = self.masm.new_label();
            self.masm.cmp_imm_w_any(TargetRegs::IP0, int_cid as i32);
            self.masm.b_cond(Cond::NE, next_arm);
            self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
            self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
            self.masm.b_cond(Cond::EQ, ret_true_lbl);
            self.masm.cbz(SCRATCH1, ret_false_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                SCRATCH1,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            self.masm.emit_raw(|e| {
                let _ =
                    e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
            });
            self.masm.cbnz_w(TargetRegs::IP1, ret_false_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, 0);
            self.masm.cmp_imm_w_any(TargetRegs::IP1, int_cid as i32);
            self.masm.b_cond(Cond::NE, ret_false_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                SCRATCH1,
                GC_FLAGS_BYTE_OFFSET as i32,
            );
            self.masm
                .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH0, val_off);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, val_off);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
            self.masm.emit_raw(|e| e.cset(SCRATCH2, Cond::EQ));
            self.masm.b(commit_lbl);
            self.masm.bind(next_arm);
        }

        if let Some((long_cid, l_off)) = long_opt {
            let next_arm = self.masm.new_label();
            self.masm.cmp_imm_w_any(TargetRegs::IP0, long_cid as i32);
            self.masm.b_cond(Cond::NE, next_arm);
            self.emit_long_equals_body(arg_nodes[1], long_cid, l_off, ret_true_lbl, ret_false_lbl, slow_lbl, commit_lbl);
            self.masm.bind(next_arm);
        }

        if let Some(sl) = str_opt {
            self.masm
                .cmp_imm_w_any(TargetRegs::IP0, sl.string_class_id as i32);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.emit_string_equals_body(arg_nodes[1], &sl, ret_true_lbl, ret_false_lbl, slow_lbl);
        } else {
            self.masm.b(slow_lbl);
        }

        self.masm.bind(ret_true_lbl);
        self.masm.mov_imm32(SCRATCH2, 1);
        self.masm.b(commit_lbl);

        self.masm.bind(ret_false_lbl);
        self.masm.mov_imm32(SCRATCH2, 0);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 4. `HashMap.get(Object)` / `Map.get(Object)` (`Integer` key fast probe + chain walk) ──
    fn try_emit_hashmap_get_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if !crate::ir::ir_hashmap_get_inline_enabled() {
            return false;
        }
        let Some(layout) = crate::ir_collection_layouts_current().and_then(|l| l.hash_map) else {
            return false;
        };
        let next_off = crate::ir_hashmap_put_layout_current().map(|p| p.node_next_compact_offset);
        let elided_box_info: Option<(usize, NodeId)> =
            if self.elided_hashmap_box_nodes.contains(&arg_nodes[1]) {
                let Some(knode) = self.graph.nodes.get(arg_nodes[1] as usize) else {
                    return false;
                };
                match (&knode.op, knode.inputs.get(2).copied()) {
                    (&crate::ir::Op::Call { info_ptr: k_ptr }, Some(int_id)) if k_ptr != 0 => {
                        Some((k_ptr, int_id))
                    }
                    _ => return false,
                }
            } else {
                None
            };

        let slow_lbl = self.masm.new_label();
        let loop_lbl = self.masm.new_label();
        let next_lbl = self.masm.new_label();
        let hit_lbl = self.masm.new_label();
        let empty_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);

        // `SCRATCH0 = map`.
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, layout.hashmap_class_id, slow_lbl);

        // Extract `kv` (`W_SCRATCH2`) and optionally `key` (`FP_SCRATCH1 = D31`).
        if let Some((_, int_id)) = elided_box_info {
            self.load_value_into_gpr(int_id, SCRATCH2);
            self.masm
                .emit_raw(|e| e.add_imm_w(SCRATCH2, SCRATCH2, 0, false));
        } else {
            self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
            self.emit_check_compact_exact_class(SCRATCH1, layout.integer_class_id, slow_lbl);
            self.masm
                .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH1));
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                SCRATCH2,
                SCRATCH1,
                layout.integer_value_compact_offset,
            );
        }

        // `SCRATCH0 = map.table` (`null` on an empty `HashMap` returns `null` directly!).
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH0,
            SCRATCH0,
            layout.table_compact_offset,
        );
        self.masm.cbz(SCRATCH0, empty_lbl);

        // Zero-`FMOV` GPR fast path when `Integer.valueOf` key box is elided:
        // Pack `(u64(h) << 32) | u32(kv)` in `SCRATCH2`, keep collision link budget in `SCRATCH1`!
        if elided_box_info.is_some() {
            self.masm.emit_raw(|e| {
                e.uxtw(SCRATCH2, SCRATCH2);
                e.lsr_imm_w(TargetRegs::IP1, SCRATCH2, 16);
                e.eor_w(TargetRegs::IP1, SCRATCH2, TargetRegs::IP1);
                e.lsl_imm(TargetRegs::IP0, TargetRegs::IP1, 32);
                e.orr(SCRATCH2, SCRATCH2, TargetRegs::IP0);
            });
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                TargetRegs::IP0,
                SCRATCH0,
                ARRAY_LENGTH_OFFSET as i32,
            );
            self.masm.cmp_imm32(TargetRegs::IP0, 0);
            self.masm.b_cond(Cond::LE, empty_lbl);
            self.masm.emit_raw(|e| {
                // Prefetch bucket `idx(kv + 16)` in `64 MB` `Node[]` table across DRAM latency!
                e.add_imm_w(SCRATCH1, SCRATCH2, 16, false);
                e.lsr_imm_w(TargetRegs::IP1, SCRATCH1, 16);
                e.eor_w(SCRATCH1, SCRATCH1, TargetRegs::IP1);
                e.lsr_imm(TargetRegs::IP1, SCRATCH2, 32);
                e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false);
                e.and_w(SCRATCH1, SCRATCH1, TargetRegs::IP0);
                e.and_w(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1);
            });
            self.masm
                .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
            self.masm.emit_raw(|e| {
                e.prfm_pldl1keep_lsl3(SCRATCH0, SCRATCH1);
                e.ldr_x_reg_lsl3(SCRATCH0, SCRATCH0, TargetRegs::IP0);
            });
            self.masm.cbz(SCRATCH0, empty_lbl);
            // Prefetch upcoming TLAB-contiguous `HashMap$Node` + `Integer` boxes (`+576B` / `+608B`)!
            self.masm.emit_raw(|e| {
                e.prfm_pldl1keep_imm(SCRATCH0, 576);
                e.prfm_pldl1keep_imm(SCRATCH0, 608);
            });
            self.masm.mov_imm32(SCRATCH1, 16);

            self.masm.bind(loop_lbl);
            self.emit_check_compact_exact_class(SCRATCH0, layout.node_class_id, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                TargetRegs::IP0,
                SCRATCH0,
                layout.node_hash_compact_offset,
            );
            self.masm
                .emit_raw(|e| e.lsr_imm(TargetRegs::IP1, SCRATCH2, 32));
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
            self.masm.b_cond(Cond::NE, next_lbl);

            self.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP0,
                SCRATCH0,
                layout.node_key_compact_offset,
            );
            self.masm.cbz(TargetRegs::IP0, next_lbl);
            self.emit_check_compact_exact_class(TargetRegs::IP0, layout.integer_class_id, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                TargetRegs::IP0,
                TargetRegs::IP0,
                layout.integer_value_compact_offset,
            );
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, true);
            self.masm.b_cond(Cond::EQ, hit_lbl);

            self.masm.bind(next_lbl);
            if let Some(noff) = next_off {
                self.masm.ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, noff);
                self.masm.cbz(SCRATCH0, empty_lbl);
                self.masm.cbz_w(SCRATCH1, slow_lbl);
                self.masm
                    .emit_raw(|e| e.sub_imm_w(SCRATCH1, SCRATCH1, 1, false));
                self.masm.b(loop_lbl);
            } else {
                self.masm.b(slow_lbl);
            }
        } else {
            // `FP_SCRATCH0` (`D30`) = `h = kv ^ (kv >>> 16)`.
            self.masm.emit_raw(|e| {
                e.lsr_imm_w(TargetRegs::IP1, SCRATCH2, 16);
                e.eor_w(TargetRegs::IP1, SCRATCH2, TargetRegs::IP1);
                e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP1);
            });

            // Pack chain-walk link budget `16` into `SCRATCH2[63:32]` while keeping `kv` in `W15` (`SCRATCH2[31:0]`).
            self.masm.mov_imm64(TargetRegs::IP0, 16u64 << 32);
            self.masm
                .emit_raw(|e| e.orr(SCRATCH2, SCRATCH2, TargetRegs::IP0));

            // `IP0 = table.length`; `len <= 0` -> `empty_lbl`; `idx = (len - 1) & h`.
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                TargetRegs::IP0,
                SCRATCH0,
                ARRAY_LENGTH_OFFSET as i32,
            );
            self.masm.cmp_imm32(TargetRegs::IP0, 0);
            self.masm.b_cond(Cond::LE, empty_lbl);
            self.masm.emit_raw(|e| {
                e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH0);
                e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false);
                e.and_w(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1);
            });
            self.masm
                .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
            self.masm
                .emit_raw(|e| e.ldr_x_reg_lsl3(SCRATCH0, SCRATCH0, TargetRegs::IP0));
            self.masm.cbz(SCRATCH0, empty_lbl);

            // Walk bucket collision chain (`SCRATCH0 = node`).
            self.masm.bind(loop_lbl);
            self.emit_check_compact_exact_class(SCRATCH0, layout.node_class_id, slow_lbl);

            // Load `nk = node.key` into `SCRATCH1`.
            self.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH1,
                SCRATCH0,
                layout.node_key_compact_offset,
            );
            self.masm
                .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH1));
            self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::EQ, hit_lbl);

            // Check `node.hash == h`: on hash mismatch, step directly to `node.next`!
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                TargetRegs::IP0,
                SCRATCH0,
                layout.node_hash_compact_offset,
            );
            self.masm
                .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH0));
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
            self.masm.b_cond(Cond::NE, next_lbl);

            // Hash matched: `nk == null` cannot equal our non-null `Integer` key -> `next_lbl`;
            // non-`Integer` or legacy `nk` declines to `slow_lbl`!
            self.masm.cbz(SCRATCH1, next_lbl);
            self.emit_check_compact_exact_class(SCRATCH1, layout.integer_class_id, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                TargetRegs::IP0,
                SCRATCH1,
                layout.integer_value_compact_offset,
            );
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, true);
            self.masm.b_cond(Cond::EQ, hit_lbl);

            self.masm.bind(next_lbl);
            if let Some(noff) = next_off {
                self.masm.ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, noff);
                self.masm.cbz(SCRATCH0, empty_lbl);
                self.masm
                    .emit_raw(|e| e.lsr_imm(TargetRegs::IP0, SCRATCH2, 32));
                self.masm.cbz_w(TargetRegs::IP0, slow_lbl);
                self.masm.mov_imm64(TargetRegs::IP0, 1u64 << 32);
                self.masm
                    .emit_raw(|e| e.sub(SCRATCH2, SCRATCH2, TargetRegs::IP0));
                self.masm.b(loop_lbl);
            } else {
                self.masm.b(slow_lbl);
            }
        }

        self.masm.bind(hit_lbl);
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH2,
            SCRATCH0,
            layout.node_value_compact_offset,
        );
        self.masm.b(commit_lbl);

        self.masm.bind(empty_lbl);
        self.masm.mov_imm64(SCRATCH2, 0);

        self.masm.bind(commit_lbl);
        if let Some((k_info_ptr, int_id)) = elided_box_info {
            crate::ir_evidence::note_call_prefix();
            let done_lbl = self.masm.new_label();
            let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
            if dst != SCRATCH2 {
                self.masm.mov_rr(dst, SCRATCH2);
            }
            self.finish_gpr_write(nid, dst);
            self.masm.b(done_lbl);

            // Fast fallback when `key` box was elided (e.g. `Map.get(Integer.valueOf(k))` on
            // `MVMap`, `ConcurrentHashMap`, `ConcurrentSkipListMap`, `TreeMap`, etc.):
            // 1. Stage `map` into `[FP - slot0]` (GC-rooted via `staged_ref_call_arg_offs`).
            // 2. Materialize `key_box` inline via `IntegerCache` / TLAB bump (helper only on full TLAB).
            // 3. Stage `key_box` into `[FP - slot1]` and dispatch via inline MIC/PIC (`emit_staged_java_call`).
            self.masm.bind(slow_lbl);
            let slot0 = self.alloc.call_args_base_off;
            let slot1 = slot0 - 8;
            self.staged_ref_call_arg_offs.clear();
            self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -slot0);
            if let Ok(off16) = i16::try_from(slot0) {
                self.staged_ref_call_arg_offs.push(off16);
            }
            self.emit_materialize_elided_int_box(
                nid,
                int_id,
                k_info_ptr,
                slot1,
                node_pc,
                SCRATCH1,
            );
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH1, TargetRegs::FP, -slot1);
            if let Ok(off16) = i16::try_from(slot1) {
                self.staged_ref_call_arg_offs.push(off16);
            }
            self.emit_staged_java_call(nid, ty, info_ptr, 2, node_pc);

            self.masm.bind(done_lbl);
            true
        } else {
            self.finish_prefix_with_fallback(
                nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
            )
        }
    }

    // ── 4b. `HashMap.put(Object, Object)` / `Map.put(Object, Object)` (`Integer` key + fused box TLAB) ──
    fn try_emit_hashmap_put_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        use crate::a64_masm::CopySrc;
        use crate::ir::Op;

        if !crate::ir::ir_hashmap_get_inline_enabled() {
            return false;
        }
        let Some(layout) = crate::ir_collection_layouts_current().and_then(|l| l.hash_map) else {
            return false;
        };
        let Some(put_layout) = crate::ir_hashmap_put_layout_current() else {
            return false;
        };
        let Some(g1_geom) = crate::ir_g1_edge_filter::g1_edge_filter_geom(self.direct_helpers)
        else {
            return false;
        };
        if self.helpers.g1_post_write_barrier == 0
            || self.helpers.ref_store_pre_gate == 0
            || cratonvm_types::jit_tlab_registration_required()
            || !self.alloc.uses_thread_reg
            || self.helpers.tlab_cursor_offset_in_thread == self.helpers.tlab_end_offset_in_thread
            || !self.direct_helpers.class_is_initialized(layout.node_class_id)
            || !crate::ir_lower::spliced_new_post_init_is_noop(layout.node_class_id, 4)
        {
            return false;
        }
        let total = put_layout.node_total_size;
        if total < 24 || total % 8 != 0 || total > 64 {
            return false;
        }

        let extract_elided_box = |aid: NodeId| -> Option<(NodeId, usize)> {
            if !self.elided_hashmap_box_nodes.contains(&aid) {
                return None;
            }
            let n = self.graph.nodes.get(aid as usize)?;
            if let Op::Call { info_ptr: p } = n.op {
                let int_in = *n.inputs.get(2)?;
                Some((int_in, p))
            } else {
                None
            }
        };
        let elided_key = extract_elided_box(arg_nodes[1]);
        let elided_val = extract_elided_box(arg_nodes[2]);
        let has_elided = elided_key.is_some() || elided_val.is_some();

        let int_box_meta = if has_elided {
            let Some(meta) = (|| -> Option<_> {
                let cache_backing = self.resolve_int_cache_backing()?;
                let int_cid = layout.integer_class_id;
                let int_val_off = layout.integer_value_compact_offset;
                if int_cid == 0
                    || int_val_off < 8
                    || !self.direct_helpers.class_is_initialized(int_cid)
                    || !crate::ir_lower::spliced_new_post_init_is_noop(int_cid, 1)
                {
                    return None;
                }
                let int_total = cratonvm_types::compact_tlab_total_size(int_cid, 1)?;
                if int_total < 16 || int_total % 8 != 0 || int_total > 64 {
                    return None;
                }
                Some((
                    cache_backing,
                    int_cid,
                    int_total,
                    int_val_off,
                    cratonvm_types::layout_replace_guard(int_cid),
                ))
            })() else {
                return false;
            };
            Some(meta)
        } else {
            None
        };

        let (node_guard_addr, node_guard_expected) =
            cratonvm_types::layout_replace_guard(layout.node_class_id);

        let slow_lbl = self.masm.new_label();
        let walk_lbl = self.masm.new_label();
        let next_lbl = self.masm.new_label();
        let replace_val_lbl = self.masm.new_label();
        let insert_head_lbl = self.masm.new_label();
        let alloc_node_lbl = self.masm.new_label();
        let link_tail_lbl = self.masm.new_label();
        let link_barrier_lbl = self.masm.new_label();
        let ret_null_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        // 1. Guards before any mutation (layout epoch, ZGC unarmed, `HashMap$Node` + `Integer`
        //    layout guards, SATB/ZGC pre-gate unarmed, non-null `THREAD_REG`).
        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);
        self.emit_jvmti_alloc_unarmed_guard(slow_lbl);
        let epoch_covers_bootstrap = !cratonvm_types::layout_replace_epoch_guard().0.is_null();
        if !epoch_covers_bootstrap || node_guard_expected != 0 {
            self.masm.mov_imm64(TargetRegs::IP0, node_guard_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm
                .cmp_imm64(TargetRegs::IP1, i64::from(node_guard_expected));
            self.masm.b_cond(Cond::NE, slow_lbl);
        }

        if let Some((_, _, _, _, (ig_addr, ig_exp))) = int_box_meta {
            if !epoch_covers_bootstrap || ig_exp != 0 {
                self.masm.mov_imm64(TargetRegs::IP0, ig_addr as u64);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cmp_imm64(TargetRegs::IP1, i64::from(ig_exp));
                self.masm.b_cond(Cond::NE, slow_lbl);
            }
        }

        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
        self.masm.cbz(THREAD_REG, slow_lbl);

        // 2. Verify `map` (`SCRATCH0`) is exact compact `HashMap`, and `key` (`SCRATCH1`, when not
        //    an elided `Integer.valueOf`) is exact compact `Integer`.
        let retry_after_resize_lbl = self.masm.new_label();
        let resize_opt = (has_elided
            && self.helpers.anewarray_object != 0
            && self.helpers.g1_post_write_barrier != 0)
            .then(|| self.masm.new_label());
        self.masm.bind(retry_after_resize_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, layout.hashmap_class_id, slow_lbl);
        if elided_key.is_none() {
            self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
            self.emit_check_compact_exact_class(SCRATCH1, layout.integer_class_id, slow_lbl);
        }

        // 3. Require `0 <= map.size < map.threshold` and `map.table != null` (`len > 0`).
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH0,
            put_layout.size_compact_offset,
        );
        self.masm.cmp_imm32(TargetRegs::IP0, 0);
        self.masm.b_cond(Cond::LT, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP1,
            SCRATCH0,
            put_layout.threshold_compact_offset,
        );
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::GE, resize_opt.unwrap_or(slow_lbl));

        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH2,
            SCRATCH0,
            layout.table_compact_offset,
        );
        self.masm.cbz(SCRATCH2, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH2,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_imm32(TargetRegs::IP0, 0);
        self.masm.b_cond(Cond::LE, slow_lbl);

        // Zero-`FMOV` empty-bucket + out-of-cache fused fast path when both key and value
        // `Integer.valueOf` boxes are elided and `IntegerCache` length is known at compile time!
        let refill_new_node_opt = (elided_key.is_some()
            && elided_val.is_some()
            && int_box_meta.is_some()
            && self.helpers.new_object != 0)
            .then(|| self.masm.new_label());
        if let (
            Some((k_int_id, _)),
            Some((v_int_id, _)),
            Some((cache_backing, int_cid, int_total, int_val_off, _)),
        ) = (elided_key, elided_val, int_box_meta)
        {
            if let Some(clen) = cache_backing.known_cache_len() {
                let general_probe_lbl = self.masm.new_label();
                let tlab_miss_lbl = refill_new_node_opt.unwrap_or(slow_lbl);
                let cursor_off_fast = self.helpers.tlab_cursor_offset_in_thread as i32;
                let end_off_fast = self.helpers.tlab_end_offset_in_thread as i32;
                let max_bytes = total + 2 * int_total;

                // `SCRATCH2 = table`, `IP0 = table.length (> 0)`.
                self.load_value_into_gpr(k_int_id, SCRATCH0);
                self.masm.emit_raw(|e| {
                    e.uxtw(SCRATCH0, SCRATCH0);
                    // Prefetch bucket `idx(kv + 16)` in `Node[]` table!
                    e.add_imm_w(SCRATCH1, SCRATCH0, 16, false);
                    e.lsr_imm_w(TargetRegs::IP1, SCRATCH1, 16);
                    e.eor_w(SCRATCH1, SCRATCH1, TargetRegs::IP1);
                    e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false);
                    e.and_w(SCRATCH1, SCRATCH1, TargetRegs::IP0);
                    e.add_imm(TargetRegs::IP1, SCRATCH2, ARRAY_DATA_OFFSET as u16, false);
                    e.prfm_pldl1keep_lsl3(TargetRegs::IP1, SCRATCH1);
                    // Compute `h` and `idx` for `kv`:
                    e.lsr_imm_w(TargetRegs::IP1, SCRATCH0, 16);
                    e.eor_w(TargetRegs::IP1, SCRATCH0, TargetRegs::IP1); // IP1 = h
                    e.and_w(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1); // IP0 = idx
                    e.lsl_imm(SCRATCH1, TargetRegs::IP0, 3);
                    e.add(SCRATCH1, SCRATCH2, SCRATCH1);
                });
                // Check `table[idx] == null` (`SCRATCH1 = table + idx*8`).
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP0,
                    SCRATCH1,
                    ARRAY_DATA_OFFSET as i32,
                );
                self.masm.cbnz(TargetRegs::IP0, general_probe_lbl);

                // Check `kv` out-of-cache (`(kv + 128) >= clen`).
                self.masm
                    .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, SCRATCH0, 128, false));
                self.masm.cmp_imm_w_any(TargetRegs::IP0, clen as i32);
                self.masm.b_cond(Cond::LO, general_probe_lbl);

                // Pack `(u64(kv) << 32) | u64(h)` in `SCRATCH0`; `SCRATCH1 = &table[idx]`.
                self.masm.emit_raw(|e| {
                    e.lsl_imm(SCRATCH0, SCRATCH0, 32);
                    e.orr(SCRATCH0, SCRATCH0, TargetRegs::IP1);
                });
                self.masm
                    .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);

                // Check `vv` out-of-cache (`(vv + 128) >= clen`).
                self.load_value_into_gpr(v_int_id, TargetRegs::IP1);
                self.masm
                    .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP1, 128, false));
                self.masm.cmp_imm_w_any(TargetRegs::IP0, clen as i32);
                self.masm.b_cond(Cond::LO, general_probe_lbl);

                // Single TLAB check for `max_bytes = total + 2 * int_total`.
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, cursor_off_fast);
                self.masm.add_imm64(TargetRegs::IP0, TargetRegs::IP0, 7);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(TargetRegs::IP0, TargetRegs::IP0, !7u64);
                });
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, THREAD_REG, end_off_fast);
                self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::LO, tlab_miss_lbl);
                self.masm
                    .emit_raw(|e| e.sub(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0));
                self.masm.cmp_imm64(TargetRegs::IP1, max_bytes as i64);
                self.masm.b_cond(Cond::LO, tlab_miss_lbl);

                // Initialize `HashMap$Node` + `key_box` + `val_box` (`[IP0 + 0..max_bytes)`).
                let hdr64 = u64::from(layout.node_class_id)
                    | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
                let ihdr64 =
                    u64::from(int_cid) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
                if total == 40
                    && layout.node_hash_compact_offset == 8
                    && layout.node_key_compact_offset == 16
                    && layout.node_value_compact_offset == 24
                    && put_layout.node_next_compact_offset == 32
                    && int_total == 16
                    && int_val_off == 8
                {
                    // Paired 128-bit `STP` initialization (6 stores total for all 72 bytes!):
                    self.masm.mov_imm64(TargetRegs::IP1, hdr64);
                    self.masm
                        .str_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.emit_raw(|e| {
                        e.uxtw(TargetRegs::IP1, SCRATCH0);
                    });
                    self.masm
                        .str_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, 8);
                    self.masm
                        .emit_raw(|e| e.lsr_imm(SCRATCH0, SCRATCH0, 32));
                    self.masm.mov_imm64(TargetRegs::IP1, ihdr64);
                    self.masm
                        .stp_gp(TargetRegs::IP1, SCRATCH0, TargetRegs::IP0, 40);
                    self.masm.mov_rr(SCRATCH0, TargetRegs::IP0);
                    self.load_value_into_gpr(v_int_id, TargetRegs::IP0);
                    self.masm
                        .emit_raw(|e| e.uxtw(TargetRegs::IP0, TargetRegs::IP0));
                    self.masm
                        .stp_gp(TargetRegs::IP1, TargetRegs::IP0, SCRATCH0, 56);
                    self.masm.add_imm64(TargetRegs::IP0, SCRATCH0, 40);
                    self.masm.add_imm64(TargetRegs::IP1, SCRATCH0, 56);
                    self.masm
                        .stp_gp(TargetRegs::IP0, TargetRegs::IP1, SCRATCH0, 16);
                    self.masm.str_gp(GpMemWidth::X64, XZR, SCRATCH0, 32);
                } else {
                    self.masm.mov_imm64(TargetRegs::IP1, hdr64);
                    self.masm
                        .str_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, 0);
                    let mut zoff = 8usize;
                    while zoff + 16 <= total {
                        self.masm.stp_gp(XZR, XZR, TargetRegs::IP0, zoff as i32);
                        zoff += 16;
                    }
                    while zoff < total {
                        self.masm
                            .str_gp(GpMemWidth::X64, XZR, TargetRegs::IP0, zoff as i32);
                        zoff += 8;
                    }
                    self.masm.str_gp(
                        GpMemWidth::W32U,
                        SCRATCH0,
                        TargetRegs::IP0,
                        layout.node_hash_compact_offset,
                    );
                    self.masm
                        .emit_raw(|e| e.lsr_imm(SCRATCH0, SCRATCH0, 32));

                    self.masm.mov_imm64(TargetRegs::IP1, ihdr64);
                    self.masm.str_gp(
                        GpMemWidth::X64,
                        TargetRegs::IP1,
                        TargetRegs::IP0,
                        total as i32,
                    );
                    let mut k_zoff = total + 8;
                    while k_zoff < total + int_total {
                        self.masm
                            .str_gp(GpMemWidth::X64, XZR, TargetRegs::IP0, k_zoff as i32);
                        k_zoff += 8;
                    }
                    self.masm.str_gp(
                        GpMemWidth::W32U,
                        SCRATCH0,
                        TargetRegs::IP0,
                        total as i32 + int_val_off,
                    );
                    self.masm
                        .add_imm64(SCRATCH0, TargetRegs::IP0, total as i64);
                    self.masm.str_gp(
                        GpMemWidth::X64,
                        SCRATCH0,
                        TargetRegs::IP0,
                        layout.node_key_compact_offset,
                    );

                    self.masm.mov_rr(SCRATCH0, TargetRegs::IP0);
                    let v_base = total + int_total;
                    self.masm.str_gp(
                        GpMemWidth::X64,
                        TargetRegs::IP1,
                        SCRATCH0,
                        v_base as i32,
                    );
                    let mut v_zoff = v_base + 8;
                    while v_zoff < max_bytes {
                        self.masm
                            .str_gp(GpMemWidth::X64, XZR, SCRATCH0, v_zoff as i32);
                        v_zoff += 8;
                    }
                    self.load_value_into_gpr(v_int_id, TargetRegs::IP1);
                    self.masm.str_gp(
                        GpMemWidth::W32U,
                        TargetRegs::IP1,
                        SCRATCH0,
                        v_base as i32 + int_val_off,
                    );
                    self.masm
                        .add_imm64(TargetRegs::IP0, SCRATCH0, v_base as i64);
                    self.masm.str_gp(
                        GpMemWidth::X64,
                        TargetRegs::IP0,
                        SCRATCH0,
                        layout.node_value_compact_offset,
                    );
                }

                // Single `DMB ISHST`, advance TLAB cursor, publish `table[idx] = node_ptr`,
                // bump `map.size` / `map.modCount`, and jump to `link_barrier_lbl`!
                self.masm.store_store_fence();
                self.masm
                    .add_imm64(TargetRegs::IP0, SCRATCH0, max_bytes as i64);
                self.masm
                    .str_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, cursor_off_fast);
                self.masm.str_gp(GpMemWidth::X64, SCRATCH0, SCRATCH1, 0);
                self.masm.mov_rr(SCRATCH1, SCRATCH0);
                self.masm.mov_rr(SCRATCH0, SCRATCH2);

                self.load_value_into_gpr(arg_nodes[0], SCRATCH2);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH2,
                    put_layout.size_compact_offset,
                );
                self.masm
                    .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false));
                self.masm.str_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    SCRATCH2,
                    put_layout.size_compact_offset,
                );
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH2,
                    put_layout.mod_count_compact_offset,
                );
                self.masm
                    .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false));
                self.masm.str_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    SCRATCH2,
                    put_layout.mod_count_compact_offset,
                );
                self.masm.b(link_barrier_lbl);

                // Reload `IP0 = table.length` (`SCRATCH2` still holds `table`) for general probe.
                self.masm.bind(general_probe_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH2,
                    ARRAY_LENGTH_OFFSET as i32,
                );
            }
        }

        // Save `table` in `FP_SCRATCH1` (`D31`); load `kv` into `SCRATCH0` (zero-extended 32-bit),
        // compute `h = kv ^ (kv >>> 16)`, `idx = (len - 1) & h`, and pack `(idx << 32) | h` into `D30`!
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH2));
        if let Some((k_int_id, _)) = elided_key {
            self.load_value_into_gpr(k_int_id, SCRATCH0);
            self.masm.emit_raw(|e| e.uxtw(SCRATCH0, SCRATCH0));
        } else {
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                SCRATCH0,
                SCRATCH1,
                layout.integer_value_compact_offset,
            );
        }
        self.masm.emit_raw(|e| {
            e.lsr_imm_w(TargetRegs::IP1, SCRATCH0, 16);
            e.eor_w(TargetRegs::IP1, SCRATCH0, TargetRegs::IP1);
            e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false);
            e.and_w(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1);
            e.lsl_imm(TargetRegs::IP0, TargetRegs::IP0, 32);
            e.orr(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0);
            e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP1);
            e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, 32);
        });
        self.masm
            .add_imm64(SCRATCH2, SCRATCH2, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(SCRATCH2, SCRATCH2, TargetRegs::IP0));
        self.masm.cbz(SCRATCH2, insert_head_lbl);

        // 4. Non-empty bucket (`SCRATCH2 = head`): pack `(6 << 32) | kv` into `SCRATCH2`,
        //    keep `cur_node` in `SCRATCH0` (and `key_ref` in `SCRATCH1` when `!elided_key`)!
        self.masm.mov_rr(TargetRegs::IP1, SCRATCH0);
        self.masm.mov_rr(SCRATCH0, SCRATCH2);
        self.masm.mov_imm64(TargetRegs::IP0, 6u64 << 32);
        self.masm
            .emit_raw(|e| e.orr(SCRATCH2, TargetRegs::IP1, TargetRegs::IP0));

        self.masm.bind(walk_lbl);
        self.emit_check_compact_exact_class(SCRATCH0, layout.node_class_id, slow_lbl);
        if elided_key.is_none() {
            self.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP0,
                SCRATCH0,
                layout.node_key_compact_offset,
            );
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH1, false);
            self.masm.b_cond(Cond::EQ, replace_val_lbl);
        }

        // Check `node.hash == h` (`D30[31:0]`).
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP1,
            SCRATCH0,
            layout.node_hash_compact_offset,
        );
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH0));
        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, true);
        self.masm.b_cond(Cond::NE, next_lbl);

        self.masm.ldr_gp(
            GpMemWidth::X64,
            TargetRegs::IP0,
            SCRATCH0,
            layout.node_key_compact_offset,
        );
        self.masm.cbz(TargetRegs::IP0, next_lbl);
        self.emit_check_compact_exact_class(TargetRegs::IP0, layout.integer_class_id, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            TargetRegs::IP0,
            layout.integer_value_compact_offset,
        );
        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, true);
        self.masm.b_cond(Cond::EQ, replace_val_lbl);

        self.masm.bind(next_lbl);
        self.masm.ldr_gp(
            GpMemWidth::X64,
            TargetRegs::IP0,
            SCRATCH0,
            put_layout.node_next_compact_offset,
        );
        self.masm.cbz(TargetRegs::IP0, alloc_node_lbl);
        self.masm
            .emit_raw(|e| e.lsr_imm(TargetRegs::IP1, SCRATCH2, 32));
        self.masm.cbz_w(TargetRegs::IP1, slow_lbl);
        self.masm.mov_rr(SCRATCH0, TargetRegs::IP0);
        self.masm.mov_imm64(TargetRegs::IP0, 1u64 << 32);
        self.masm
            .emit_raw(|e| e.sub(SCRATCH2, SCRATCH2, TargetRegs::IP0));
        self.masm.b(walk_lbl);

        // 5. Key matched existing `HashMap$Node` (`SCRATCH0`): box `elided_val` if needed
        //    (key box is 100% elided on overwrite!), replace `node.value`, and return `old_val`!
        let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
        let end_off = self.helpers.tlab_end_offset_in_thread as i32;
        self.masm.bind(replace_val_lbl);
        if let (Some((v_int_id, _)), Some((cache_backing, int_cid, int_total, int_val_off, _))) =
            (elided_val, int_box_meta)
        {
            // Stash `matched_node` (`SCRATCH0`) in `D30` across `elided_val` boxing!
            self.masm
                .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0));
            let v_oob_lbl = self.masm.new_label();
            let v_ready_lbl = self.masm.new_label();
            self.load_value_into_gpr(v_int_id, SCRATCH0);
            self.emit_lookup_int_cache_box(
                cache_backing,
                SCRATCH0,
                SCRATCH1,
                v_oob_lbl,
                v_ready_lbl,
                slow_lbl,
            );

            self.masm.bind(v_oob_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, cursor_off);
            self.masm.add_imm64(SCRATCH1, SCRATCH1, 7);
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(SCRATCH1, SCRATCH1, !7u64);
            });
            self.masm.add_imm64(SCRATCH2, SCRATCH1, int_total as i64);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
            self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::HI, slow_lbl);
            let ihdr64 =
                u64::from(int_cid) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
            self.masm.mov_imm64(TargetRegs::IP0, ihdr64);
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
            let mut ioff = 8usize;
            while ioff < int_total {
                self.masm
                    .str_gp(GpMemWidth::X64, XZR, SCRATCH1, ioff as i32);
                ioff += 8;
            }
            self.masm
                .str_gp(GpMemWidth::W32U, SCRATCH0, SCRATCH1, int_val_off);
            self.masm.store_store_fence();
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);

            self.masm.bind(v_ready_lbl);
            self.masm
                .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
        } else {
            self.load_value_into_gpr(arg_nodes[2], SCRATCH1);
        }
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH2,
            SCRATCH0,
            layout.node_value_compact_offset,
        );
        self.masm.str_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            layout.node_value_compact_offset,
        );
        self.emit_g1_post_barrier_regs(
            nid,
            SCRATCH0,
            SCRATCH1,
            &g1_geom,
            Some(SCRATCH2),
            node_pc,
            commit_lbl,
        );

        // 6. Empty bucket head (`SCRATCH0 = 0`) or collision tail (`SCRATCH0 = tail_node`):
        //    Fused single-TLAB-bump allocation of `HashMap$Node` + any out-of-cache elided
        //    `Integer` key/value boxes under ONE `DMB ISHST` fence!
        self.masm.bind(insert_head_lbl);
        self.masm.mov_imm64(SCRATCH0, 0);

        self.masm.bind(alloc_node_lbl);
        let max_alloc_bytes = total
            + elided_key
                .and(int_box_meta)
                .map_or(0, |(_, _, it, _, _)| it)
            + elided_val
                .and(int_box_meta)
                .map_or(0, |(_, _, it, _, _)| it);

        // `SCRATCH1 = node_ptr = ([X28 + cursor_off] + 7) & !7`; check `SCRATCH1 + max_alloc_bytes <= end`!
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, cursor_off);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 7);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(SCRATCH1, SCRATCH1, !7u64);
        });
        self.masm
            .add_imm64(SCRATCH2, SCRATCH1, max_alloc_bytes as i64);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
        self.masm
            .b_cond(Cond::HI, refill_new_node_opt.unwrap_or(slow_lbl));

        // Initialize `HashMap$Node` header + zero payload + `node.hash = D30[31:0]`.
        let hdr64 =
            u64::from(layout.node_class_id) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
        self.masm.mov_imm64(TargetRegs::IP0, hdr64);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        let mut off = 8usize;
        while off < total {
            self.masm
                .str_gp(GpMemWidth::X64, XZR, SCRATCH1, off as i32);
            off += 8;
        }
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH0));
        self.masm.str_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH1,
            layout.node_hash_compact_offset,
        );

        // Encode link target into `D30` so `SCRATCH0` is completely free for boxing:
        // - If `SCRATCH0 == 0` (head insert): keep `idx << 32` in `D30` (`bit 0 == 0`)!
        // - If `SCRATCH0 != 0` (tail insert, 8-byte aligned): store `tail_ptr | 1` in `D30` (`bit 0 == 1`)!
        let link_enc_done = self.masm.new_label();
        let link_enc_tail = self.masm.new_label();
        self.masm.cbnz(SCRATCH0, link_enc_tail);
        self.masm.emit_raw(|e| {
            e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, 32);
            e.lsl_imm(TargetRegs::IP0, TargetRegs::IP0, 32);
            e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP0);
        });
        self.masm.b(link_enc_done);
        self.masm.bind(link_enc_tail);
        self.masm.emit_raw(|e| {
            let _ = e.orr_imm(TargetRegs::IP0, SCRATCH0, 1);
            e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP0);
        });
        self.masm.bind(link_enc_done);

        // `SCRATCH2 = cur_alloc = SCRATCH1 + total`.
        self.masm.add_imm64(SCRATCH2, SCRATCH1, total as i64);

        // Populate `node.key` (either from `IntegerCache`, inline `cur_alloc` bump, or `arg_nodes[1]`).
        if let (Some((k_int_id, _)), Some((cache_backing, int_cid, int_total, int_val_off, _))) =
            (elided_key, int_box_meta)
        {
            let k_oob_lbl = self.masm.new_label();
            let k_store_lbl = self.masm.new_label();
            self.load_value_into_gpr(k_int_id, SCRATCH0);
            self.emit_lookup_int_cache_box(
                cache_backing,
                SCRATCH0,
                SCRATCH0,
                k_oob_lbl,
                k_store_lbl,
                slow_lbl,
            );

            self.masm.bind(k_oob_lbl);
            let ihdr64 =
                u64::from(int_cid) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
            self.masm.mov_imm64(TargetRegs::IP0, ihdr64);
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
            let mut ioff = 8usize;
            while ioff < int_total {
                self.masm
                    .str_gp(GpMemWidth::X64, XZR, SCRATCH2, ioff as i32);
                ioff += 8;
            }
            self.masm
                .str_gp(GpMemWidth::W32U, SCRATCH0, SCRATCH2, int_val_off);
            self.masm.mov_rr(SCRATCH0, SCRATCH2);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, int_total as i64);

            self.masm.bind(k_store_lbl);
            self.masm.str_gp(
                GpMemWidth::X64,
                SCRATCH0,
                SCRATCH1,
                layout.node_key_compact_offset,
            );
        } else {
            self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
            self.masm.str_gp(
                GpMemWidth::X64,
                SCRATCH0,
                SCRATCH1,
                layout.node_key_compact_offset,
            );
        }

        // Populate `node.value` (either from `IntegerCache`, inline `cur_alloc` bump, or `arg_nodes[2]`).
        if let (Some((v_int_id, _)), Some((cache_backing, int_cid, int_total, int_val_off, _))) =
            (elided_val, int_box_meta)
        {
            let v_oob_lbl = self.masm.new_label();
            let v_store_lbl = self.masm.new_label();
            self.load_value_into_gpr(v_int_id, SCRATCH0);
            self.emit_lookup_int_cache_box(
                cache_backing,
                SCRATCH0,
                SCRATCH0,
                v_oob_lbl,
                v_store_lbl,
                slow_lbl,
            );

            self.masm.bind(v_oob_lbl);
            let ihdr64 =
                u64::from(int_cid) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
            self.masm.mov_imm64(TargetRegs::IP0, ihdr64);
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
            let mut ioff = 8usize;
            while ioff < int_total {
                self.masm
                    .str_gp(GpMemWidth::X64, XZR, SCRATCH2, ioff as i32);
                ioff += 8;
            }
            self.masm
                .str_gp(GpMemWidth::W32U, SCRATCH0, SCRATCH2, int_val_off);
            self.masm.mov_rr(SCRATCH0, SCRATCH2);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, int_total as i64);

            self.masm.bind(v_store_lbl);
            self.masm.str_gp(
                GpMemWidth::X64,
                SCRATCH0,
                SCRATCH1,
                layout.node_value_compact_offset,
            );
        } else {
            self.load_value_into_gpr(arg_nodes[2], SCRATCH0);
            self.masm.str_gp(
                GpMemWidth::X64,
                SCRATCH0,
                SCRATCH1,
                layout.node_value_compact_offset,
            );
        }

        // Single JMM `final` freeze + TLAB header fence (`DMB ISHST`) and single cursor store!
        self.masm.store_store_fence();
        self.masm
            .str_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);

        // Bump `map.size` and `map.modCount`.
        self.load_value_into_gpr(arg_nodes[0], SCRATCH2);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH2,
            put_layout.size_compact_offset,
        );
        self.masm
            .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false));
        self.masm.str_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH2,
            put_layout.size_compact_offset,
        );
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH2,
            put_layout.mod_count_compact_offset,
        );
        self.masm
            .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false));
        self.masm.str_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH2,
            put_layout.mod_count_compact_offset,
        );

        // Unpack `D30` (`bit 0 == 0` -> `table[D30 >> 32] = SCRATCH1`; `bit 0 == 1` -> `(D30 & !1).next = SCRATCH1`)!
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
        self.masm.tbnz(SCRATCH0, 0, link_tail_lbl);

        self.masm.emit_raw(|e| {
            e.lsr_imm(TargetRegs::IP0, SCRATCH0, 32);
            e.lsl_imm(TargetRegs::IP0, TargetRegs::IP0, 3);
            e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH1);
        });
        self.masm
            .add_imm64(TargetRegs::IP1, SCRATCH0, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0));
        self.masm
            .str_gp(GpMemWidth::X64, SCRATCH1, TargetRegs::IP1, 0);
        self.masm.b(link_barrier_lbl);

        self.masm.bind(link_tail_lbl);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(SCRATCH0, SCRATCH0, !1u64);
        });
        self.masm.str_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            put_layout.node_next_compact_offset,
        );

        self.masm.bind(link_barrier_lbl);
        self.emit_g1_post_barrier_regs(
            nid,
            SCRATCH0,
            SCRATCH1,
            &g1_geom,
            None,
            node_pc,
            ret_null_lbl,
        );

        self.masm.bind(ret_null_lbl);
        self.masm.mov_imm64(SCRATCH2, 0);

        self.masm.bind(commit_lbl);
        if has_elided {
            use crate::a64_masm::CopyLoc;
            crate::ir_evidence::note_call_prefix();
            let done_lbl = self.masm.new_label();
            let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
            if dst != SCRATCH2 {
                self.masm.mov_rr(dst, SCRATCH2);
            }
            self.finish_gpr_write(nid, dst);
            self.masm.b(done_lbl);

            // Cold TLAB-exhaustion refill path for new-node `HashMap.put` (both empty-bucket
            // and collision-tail): allocates the `HashMap$Node` via `helpers.new_object`
            // (refilling the thread's TLAB with zero wasted objects!), bumps `key_box`/`val_box`
            // in the refilled TLAB, reloads post-GC `map`/`table`, links `node`, and jumps to
            // `link_barrier_lbl` — avoiding 3x `invoke_dispatch` calls and C1/C2 background compiles!
            if let (
                Some(refill_new_node_lbl),
                Some((k_int_id, _)),
                Some((v_int_id, _)),
                Some((cache_backing, int_cid, int_total, int_val_off, _)),
            ) = (refill_new_node_opt, elided_key, elided_val, int_box_meta)
            {
                self.masm.bind(refill_new_node_lbl);
                let node_num_fields = cratonvm_types::field_layout::with_current_class_layout(
                    layout.node_class_id,
                    |l| l.field_disps.len(),
                )
                .unwrap_or(4);
                self.emit_guarded_helper_call(
                    nid,
                    self.helpers.new_object,
                    &[
                        CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                        CopySrc::Const64(i64::from(layout.node_class_id)),
                        CopySrc::Const64(node_num_fields as i64),
                    ],
                    Some(SCRATCH0),
                    node_pc,
                    IrType::Ref,
                    true,
                );
                self.emit_check_null_ref_exception(SCRATCH0, node_pc);
                self.emit_check_compact_exact_class(SCRATCH0, layout.node_class_id, slow_lbl);

                // Verify refilled TLAB has `2 * int_total` bytes (`SCRATCH2 = cur_alloc`) and
                // resides in the same G1 region as `node_ptr` (`SCRATCH0`) before any heap write!
                let boxes_bytes = 2 * int_total;
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);
                self.masm.add_imm64(SCRATCH2, SCRATCH2, 7);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(SCRATCH2, SCRATCH2, !7u64);
                });
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, THREAD_REG, end_off);
                self.masm.cmp_rr(TargetRegs::IP1, SCRATCH2, false);
                self.masm.b_cond(Cond::LO, slow_lbl);
                self.masm
                    .emit_raw(|e| e.sub(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2));
                self.masm.cmp_imm64(TargetRegs::IP1, boxes_bytes as i64);
                self.masm.b_cond(Cond::LO, slow_lbl);
                self.masm.emit_raw(|e| {
                    e.eor(TargetRegs::IP1, SCRATCH0, SCRATCH2);
                    e.lsr_imm(TargetRegs::IP1, TargetRegs::IP1, g1_geom.region_shift);
                });
                self.masm.cbnz(TargetRegs::IP1, slow_lbl);

                // Stash `node_ptr` in `SCRATCH1`, reload post-GC `map` -> `table`, verify non-null `len > 0`!
                self.masm.mov_rr(SCRATCH1, SCRATCH0);
                self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH0,
                    layout.table_compact_offset,
                );
                self.masm.cbz(SCRATCH0, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH0,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                self.masm.cmp_imm32(TargetRegs::IP0, 0);
                self.masm.b_cond(Cond::LE, slow_lbl);
                self.masm
                    .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH0));

                // Compute `h` and `idx`, save `idx` in `D30`, write `node.hash = h`.
                self.load_value_into_gpr(k_int_id, SCRATCH0);
                self.masm.emit_raw(|e| {
                    e.uxtw(SCRATCH0, SCRATCH0);
                    e.lsr_imm_w(TargetRegs::IP1, SCRATCH0, 16);
                    e.eor_w(TargetRegs::IP1, SCRATCH0, TargetRegs::IP1); // IP1 = h
                    e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false);
                    e.and_w(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1); // IP0 = idx
                    e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP0);
                });
                self.masm.str_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    SCRATCH1,
                    layout.node_hash_compact_offset,
                );

                // Box `key` (`IntegerCache` or `[SCRATCH2]`) -> `node.key` (`[SCRATCH1 + key_off]`).
                let ihdr64 =
                    u64::from(int_cid) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
                let rk_oob = self.masm.new_label();
                let rk_store = self.masm.new_label();
                self.load_value_into_gpr(k_int_id, SCRATCH0);
                self.emit_lookup_int_cache_box(
                    cache_backing,
                    SCRATCH0,
                    SCRATCH0,
                    rk_oob,
                    rk_store,
                    slow_lbl,
                );
                self.masm.bind(rk_oob);
                self.masm.mov_imm64(TargetRegs::IP0, ihdr64);
                self.masm
                    .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
                let mut ioff = 8usize;
                while ioff < int_total {
                    self.masm
                        .str_gp(GpMemWidth::X64, XZR, SCRATCH2, ioff as i32);
                    ioff += 8;
                }
                self.masm
                    .str_gp(GpMemWidth::W32U, SCRATCH0, SCRATCH2, int_val_off);
                self.masm.mov_rr(SCRATCH0, SCRATCH2);
                self.masm.add_imm64(SCRATCH2, SCRATCH2, int_total as i64);
                self.masm.bind(rk_store);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH1,
                    layout.node_key_compact_offset,
                );

                // Box `val` (`IntegerCache` or `[SCRATCH2]`) -> `node.value` (`[SCRATCH1 + val_off]`).
                let rv_oob = self.masm.new_label();
                let rv_store = self.masm.new_label();
                self.load_value_into_gpr(v_int_id, SCRATCH0);
                self.emit_lookup_int_cache_box(
                    cache_backing,
                    SCRATCH0,
                    SCRATCH0,
                    rv_oob,
                    rv_store,
                    slow_lbl,
                );
                self.masm.bind(rv_oob);
                self.masm.mov_imm64(TargetRegs::IP0, ihdr64);
                self.masm
                    .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
                let mut voff = 8usize;
                while voff < int_total {
                    self.masm
                        .str_gp(GpMemWidth::X64, XZR, SCRATCH2, voff as i32);
                    voff += 8;
                }
                self.masm
                    .str_gp(GpMemWidth::W32U, SCRATCH0, SCRATCH2, int_val_off);
                self.masm.mov_rr(SCRATCH0, SCRATCH2);
                self.masm.add_imm64(SCRATCH2, SCRATCH2, int_total as i64);
                self.masm.bind(rv_store);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH1,
                    layout.node_value_compact_offset,
                );

                // Publish boxes + `node` fields, commit TLAB cursor, bump `map.size` / `map.modCount`,
                // and link `node` (`SCRATCH1`) at bucket head (`table[idx]`) or collision tail!
                self.masm.store_store_fence();
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);

                self.load_value_into_gpr(arg_nodes[0], SCRATCH2);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH2,
                    put_layout.size_compact_offset,
                );
                self.masm
                    .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false));
                self.masm.str_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    SCRATCH2,
                    put_layout.size_compact_offset,
                );
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH2,
                    put_layout.mod_count_compact_offset,
                );
                self.masm
                    .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false));
                self.masm.str_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    SCRATCH2,
                    put_layout.mod_count_compact_offset,
                );

                let rf_chain_lbl = self.masm.new_label();
                let rf_walk_lbl = self.masm.new_label();
                self.masm.emit_raw(|e| {
                    e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH0);
                    e.lsl_imm(TargetRegs::IP0, TargetRegs::IP0, 3);
                    e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH1);
                });
                self.masm
                    .add_imm64(TargetRegs::IP1, SCRATCH0, ARRAY_DATA_OFFSET as i64);
                self.masm
                    .emit_raw(|e| e.add(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0));
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::IP1, 0);
                self.masm.cbnz(SCRATCH2, rf_chain_lbl);
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH1, TargetRegs::IP1, 0);
                self.masm.b(link_barrier_lbl);

                self.masm.bind(rf_chain_lbl);
                self.masm.mov_rr(SCRATCH0, SCRATCH2);
                self.masm.bind(rf_walk_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP0,
                    SCRATCH0,
                    put_layout.node_next_compact_offset,
                );
                let rf_store_tail = self.masm.new_label();
                self.masm.cbz(TargetRegs::IP0, rf_store_tail);
                self.masm.mov_rr(SCRATCH0, TargetRegs::IP0);
                self.masm.b(rf_walk_lbl);
                self.masm.bind(rf_store_tail);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    SCRATCH1,
                    SCRATCH0,
                    put_layout.node_next_compact_offset,
                );
                self.masm.b(link_barrier_lbl);
            }

            // Cold inline power-of-2 `HashMap.resize()` table doubler (`size >= threshold`):
            // eliminates interpreter + background-OSR `HashMap.resize()` stalls in `--compatible`
            // while maintaining 100% OpenJDK `HashMap` + G1 GC invariants!
            if let Some(resize_lbl) = resize_opt {
                self.masm.bind(resize_lbl);
                let r_slot0 = self.alloc.call_args_base_off;
                let r_slot1 = r_slot0 - 8;
                let r_slot2 = r_slot0 - 16;
                let r_slot3 = r_slot0 - 24;

                // R1. Validate standard `loadFactor == 0.75f` (`0x3F40_0000`), non-null `oldTab`,
                // power-of-2 `16 <= oldCap <= (1 << 28)`, and `threshold == (oldCap >> 1) + (oldCap >> 2)`.
                if put_layout.load_factor_compact_offset > 0 {
                    self.masm.ldr_gp(
                        GpMemWidth::W32U,
                        SCRATCH2,
                        SCRATCH0,
                        put_layout.load_factor_compact_offset,
                    );
                    self.masm.mov_imm32(TargetRegs::IP0, 0x3F40_0000);
                    self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, true);
                    self.masm.b_cond(Cond::NE, slow_lbl);
                }
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH2,
                    SCRATCH0,
                    layout.table_compact_offset,
                );
                self.masm.cbz(SCRATCH2, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH2,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                self.masm.cmp_imm32(TargetRegs::IP0, 16);
                self.masm.b_cond(Cond::LT, slow_lbl);
                self.masm.mov_imm32(SCRATCH1, 1 << 28);
                self.masm.cmp_rr(TargetRegs::IP0, SCRATCH1, true);
                self.masm.b_cond(Cond::GT, slow_lbl);
                self.masm.emit_raw(|e| {
                    e.sub_imm_w(SCRATCH1, TargetRegs::IP0, 1, false);
                    let _ = e.ands_w(XZR, TargetRegs::IP0, SCRATCH1);
                });
                self.masm.b_cond(Cond::NE, slow_lbl);
                self.masm.emit_raw(|e| {
                    e.lsr_imm_w(SCRATCH1, TargetRegs::IP0, 1);
                    e.lsr_imm_w(SCRATCH0, TargetRegs::IP0, 2);
                    e.add_w(SCRATCH1, SCRATCH1, SCRATCH0);
                });
                self.masm.cmp_rr(TargetRegs::IP1, SCRATCH1, true);
                self.masm.b_cond(Cond::NE, slow_lbl);

                // R2. Read-only pre-scan of `oldTab[0..oldCap)`: ensure every node in every chain
                // is an exact compact `HashMap$Node` (decline to `slow_lbl` if any `TreeNode` exists!).
                let r_scan_loop = self.masm.new_label();
                let r_scan_chain = self.masm.new_label();
                let r_scan_next_j = self.masm.new_label();
                self.masm.mov_imm32(SCRATCH0, 0);
                self.masm.bind(r_scan_loop);
                self.masm
                    .add_imm64(SCRATCH1, SCRATCH2, ARRAY_DATA_OFFSET as i64);
                self.masm
                    .emit_raw(|e| e.ldr_x_reg_lsl3(SCRATCH1, SCRATCH1, SCRATCH0));
                self.masm.cbz(SCRATCH1, r_scan_next_j);
                self.masm.bind(r_scan_chain);
                self.emit_check_compact_exact_class(SCRATCH1, layout.node_class_id, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH1,
                    SCRATCH1,
                    put_layout.node_next_compact_offset,
                );
                self.masm.cbnz(SCRATCH1, r_scan_chain);
                self.masm.bind(r_scan_next_j);
                self.masm
                    .emit_raw(|e| e.add_imm_w(SCRATCH0, SCRATCH0, 1, false));
                self.masm.cmp_rr(SCRATCH0, TargetRegs::IP0, true);
                self.masm.b_cond(Cond::LT, r_scan_loop);

                // R3. Allocate `newTab = Node[oldCap << 1]` via `helpers.anewarray_object`.
                self.masm.emit_raw(|e| {
                    e.lsl_imm_w(SCRATCH1, TargetRegs::IP0, 1);
                    e.uxtw(SCRATCH1, SCRATCH1);
                });
                self.staged_ref_call_arg_offs.clear();
                self.emit_guarded_helper_call(
                    nid,
                    self.helpers.anewarray_object,
                    &[
                        CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                        CopySrc::Const64(i64::from(layout.node_class_id)),
                        CopySrc::Loc(CopyLoc::Gpr(SCRATCH1)),
                    ],
                    Some(SCRATCH0),
                    node_pc,
                    IrType::Ref,
                    true,
                );
                self.emit_check_null_ref_exception(SCRATCH0, node_pc);
                // Re-verify SATB / ZGC gates after potential GC inside `anewarray_object`
                // BEFORE mutating `map` or `oldTab`!
                self.emit_zgc_unarmed_guard(slow_lbl);
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

                // R4. Reload post-GC `map` (`SCRATCH1`) and `oldTab` (`SCRATCH2`), publish `map.table = newTab`
                // and `map.threshold = oldCap + (oldCap >> 1)`, and split buckets `[0..oldCap)`!
                self.load_value_into_gpr(arg_nodes[0], SCRATCH1);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH2,
                    SCRATCH1,
                    layout.table_compact_offset,
                );
                self.masm.cbz(SCRATCH2, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH2,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot0);
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -r_slot1);
                self.masm.emit_raw(|e| {
                    e.lsl_imm(TargetRegs::IP1, TargetRegs::IP0, 32);
                });
                self.masm
                    .str_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::FP, -r_slot2);

                self.masm.emit_raw(|e| {
                    e.lsr_imm_w(TargetRegs::IP1, TargetRegs::IP0, 1);
                    e.add_w(TargetRegs::IP1, TargetRegs::IP0, TargetRegs::IP1);
                });
                self.masm.str_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    SCRATCH1,
                    put_layout.threshold_compact_offset,
                );
                self.masm.str_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH1,
                    layout.table_compact_offset,
                );
                let r_split_loop = self.masm.new_label();
                let r_split_chain = self.masm.new_label();
                let r_split_next_j = self.masm.new_label();
                let r_resize_done = self.masm.new_label();
                self.emit_g1_post_barrier_regs(
                    nid,
                    SCRATCH1,
                    SCRATCH0,
                    &g1_geom,
                    None,
                    node_pc,
                    r_split_loop,
                );

                self.masm.bind(r_split_loop);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot2);
                self.masm.emit_raw(|e| {
                    e.uxtw(TargetRegs::IP0, SCRATCH2); // IP0 = j
                    e.lsr_imm(TargetRegs::IP1, SCRATCH2, 32); // IP1 = oldCap
                });
                self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::GE, r_resize_done);

                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -r_slot0);
                self.masm
                    .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.ldr_x_reg_lsl3(SCRATCH1, SCRATCH0, TargetRegs::IP0);
                });
                self.masm.cbz(SCRATCH1, r_split_next_j);
                self.masm.emit_raw(|e| {
                    e.str_x_reg_lsl3(XZR, SCRATCH0, TargetRegs::IP0);
                });

                // Check single-element bucket (`e.next == null`):
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH2,
                    SCRATCH1,
                    put_layout.node_next_compact_offset,
                );
                self.masm.cbnz(SCRATCH2, r_split_chain);

                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    SCRATCH2,
                    SCRATCH1,
                    layout.node_hash_compact_offset,
                );
                self.masm.emit_raw(|e| {
                    let _ = e.ands_w(XZR, SCRATCH2, TargetRegs::IP1);
                    e.add_w(SCRATCH2, TargetRegs::IP0, TargetRegs::IP1);
                    e.csel_w(TargetRegs::IP0, SCRATCH2, TargetRegs::IP0, Cond::NE);
                });
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -r_slot1);
                self.masm
                    .add_imm64(SCRATCH2, SCRATCH0, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.str_x_reg_lsl3(SCRATCH1, SCRATCH2, TargetRegs::IP0);
                });
                self.emit_g1_post_barrier_regs(
                    nid,
                    SCRATCH0,
                    SCRATCH1,
                    &g1_geom,
                    None,
                    node_pc,
                    r_split_next_j,
                );

                // Multi-node collision chain: split into `loHead/loTail` (`SCRATCH1/SCRATCH2`)
                // and `hiHead/hiTail` (`IP0/IP1`), with `SCRATCH0 = e`!
                self.masm.bind(r_split_chain);
                self.masm.mov_rr(SCRATCH0, SCRATCH1);
                self.masm.mov_imm64(SCRATCH1, 0);
                self.masm.mov_imm64(SCRATCH2, 0);
                self.masm.mov_imm64(TargetRegs::IP0, 0);
                self.masm.mov_imm64(TargetRegs::IP1, 0);

                let r_chain_step = self.masm.new_label();
                let r_is_hi = self.masm.new_label();
                let r_lo_nonempty = self.masm.new_label();
                let r_hi_nonempty = self.masm.new_label();
                let r_step_advance = self.masm.new_label();
                self.masm.bind(r_chain_step);
                // Temporarily stash `loHead` (`SCRATCH1`) in `D30` and `hiHead` (`IP0`) in `D31`
                // while testing `e.hash & oldCap`!
                self.masm.emit_raw(|e| {
                    e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH1);
                    e.fmov_d_from_gp(FP_SCRATCH1, TargetRegs::IP0);
                });
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    SCRATCH1,
                    SCRATCH0,
                    layout.node_hash_compact_offset,
                );
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, TargetRegs::FP, -r_slot2 + 4);
                self.masm.emit_raw(|e| {
                    let _ = e.ands_w(XZR, SCRATCH1, TargetRegs::IP0);
                    e.fmov_gp_from_d(SCRATCH1, FP_SCRATCH0);
                    e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH1);
                });
                self.masm.b_cond(Cond::NE, r_is_hi);

                self.masm.cbnz(SCRATCH2, r_lo_nonempty);
                self.masm.mov_rr(SCRATCH1, SCRATCH0);
                self.masm.mov_rr(SCRATCH2, SCRATCH0);
                self.masm.b(r_step_advance);
                self.masm.bind(r_lo_nonempty);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH2,
                    put_layout.node_next_compact_offset,
                );
                self.masm.mov_rr(SCRATCH2, SCRATCH0);
                self.masm.b(r_step_advance);

                self.masm.bind(r_is_hi);
                self.masm.cbnz(TargetRegs::IP1, r_hi_nonempty);
                self.masm.mov_rr(TargetRegs::IP0, SCRATCH0);
                self.masm.mov_rr(TargetRegs::IP1, SCRATCH0);
                self.masm.b(r_step_advance);
                self.masm.bind(r_hi_nonempty);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    TargetRegs::IP1,
                    put_layout.node_next_compact_offset,
                );
                self.masm.mov_rr(TargetRegs::IP1, SCRATCH0);

                self.masm.bind(r_step_advance);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH0,
                    put_layout.node_next_compact_offset,
                );
                self.masm.cbnz(SCRATCH0, r_chain_step);

                // Terminate `loTail.next = null` / `hiTail.next = null` and write `newTab[j]` / `newTab[j + oldCap]`.
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -r_slot1);
                let r_skip_lo = self.masm.new_label();
                self.masm.cbz(SCRATCH2, r_skip_lo);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    XZR,
                    SCRATCH2,
                    put_layout.node_next_compact_offset,
                );
                self.masm
                    .ldr_gp(GpMemWidth::W32U, SCRATCH2, TargetRegs::FP, -r_slot2);
                self.masm.emit_raw(|e| {
                    e.add_imm(
                        SCRATCH2,
                        SCRATCH2,
                        (ARRAY_DATA_OFFSET >> 3) as u16,
                        false,
                    );
                    e.str_x_reg_lsl3(SCRATCH1, SCRATCH0, SCRATCH2);
                });
                self.masm.bind(r_skip_lo);

                let r_skip_hi = self.masm.new_label();
                self.masm.cbz(TargetRegs::IP1, r_skip_hi);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    XZR,
                    TargetRegs::IP1,
                    put_layout.node_next_compact_offset,
                );
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot2);
                self.masm.emit_raw(|e| {
                    e.lsr_imm(TargetRegs::IP1, SCRATCH2, 32);
                    e.add_w(SCRATCH2, SCRATCH2, TargetRegs::IP1);
                    e.add_imm(
                        SCRATCH2,
                        SCRATCH2,
                        (ARRAY_DATA_OFFSET >> 3) as u16,
                        false,
                    );
                    e.str_x_reg_lsl3(TargetRegs::IP0, SCRATCH0, SCRATCH2);
                });
                self.masm.bind(r_skip_hi);

                // Walk sub-chains `arm = 0` (`newTab[j]`) and `arm = 1` (`newTab[j + oldCap]`) for exact G1 barriers!
                let r_bar_arm = self.masm.new_label();
                let r_bar_node = self.masm.new_label();
                let r_bar_next_arm = self.masm.new_label();
                self.masm.mov_imm64(SCRATCH2, 0); // arm = 0
                self.masm.str_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot3);

                self.masm.bind(r_bar_arm);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot3);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(SCRATCH2, SCRATCH2, 1); // arm in {0, 1}
                });
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::FP, -r_slot2);
                self.masm.emit_raw(|e| {
                    e.lsr_imm(TargetRegs::IP1, TargetRegs::IP0, 32);
                    e.uxtw(TargetRegs::IP0, TargetRegs::IP0);
                    e.cmp_imm_w(SCRATCH2, 0);
                    e.add_w(TargetRegs::IP1, TargetRegs::IP0, TargetRegs::IP1);
                    e.csel_w(TargetRegs::IP0, TargetRegs::IP1, TargetRegs::IP0, Cond::NE);
                    e.add_imm(
                        TargetRegs::IP0,
                        TargetRegs::IP0,
                        (ARRAY_DATA_OFFSET >> 3) as u16,
                        false,
                    );
                });
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -r_slot1);
                self.masm.emit_raw(|e| {
                    e.ldr_x_reg_lsl3(SCRATCH1, SCRATCH0, TargetRegs::IP0);
                });
                self.masm.cbz(SCRATCH1, r_bar_next_arm);
                self.masm.emit_raw(|e| e.orr(SCRATCH2, SCRATCH1, SCRATCH2));
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot3);
                self.emit_g1_post_barrier_regs(
                    nid,
                    SCRATCH0,
                    SCRATCH1,
                    &g1_geom,
                    None,
                    node_pc,
                    r_bar_node,
                );

                self.masm.bind(r_bar_node);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot3);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(SCRATCH0, SCRATCH2, !1u64); // cur
                });
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH1,
                    SCRATCH0,
                    put_layout.node_next_compact_offset,
                );
                self.masm.cbz(SCRATCH1, r_bar_next_arm);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(SCRATCH2, SCRATCH2, 1);
                    e.orr(SCRATCH2, SCRATCH1, SCRATCH2);
                });
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot3);
                self.emit_g1_post_barrier_regs(
                    nid,
                    SCRATCH0,
                    SCRATCH1,
                    &g1_geom,
                    None,
                    node_pc,
                    r_bar_node,
                );

                self.masm.bind(r_bar_next_arm);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot3);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(SCRATCH2, SCRATCH2, 1);
                });
                self.masm.cbnz(SCRATCH2, r_split_next_j);
                self.masm.mov_imm64(SCRATCH2, 1);
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot3);
                self.masm.b(r_bar_arm);

                self.masm.bind(r_split_next_j);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot2);
                self.masm
                    .emit_raw(|e| e.add_imm(SCRATCH2, SCRATCH2, 1, false));
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::FP, -r_slot2);
                self.masm.b(r_split_loop);

                self.masm.bind(r_resize_done);
                self.masm.stp_gp(XZR, XZR, TargetRegs::FP, -r_slot0);
                self.masm.stp_gp(XZR, XZR, TargetRegs::FP, -r_slot2);
                self.masm.b(retry_after_resize_lbl);
            }

            // Fast `slow_lbl` (non-`HashMap` `Map.put` / `TreeNode` fallback): stage any
            // non-elided refs first so they stay GC-rooted, materialize any elided `Integer.valueOf`
            // boxes via inline `IntegerCache` / TLAB bump, and dispatch `Map.put` via inline MIC/PIC!
            self.masm.bind(slow_lbl);
            self.staged_ref_call_arg_offs.clear();
            let slot0 = self.alloc.call_args_base_off;
            let slot1 = slot0 - 8;
            let slot2 = slot0 - 16;
            let slot3 = slot0 - 24;

            self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -slot0);
            if let Ok(off16) = i16::try_from(slot0) {
                self.staged_ref_call_arg_offs.push(off16);
            }
            if elided_key.is_none() {
                self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -slot1);
                if let Ok(off16) = i16::try_from(slot1) {
                    self.staged_ref_call_arg_offs.push(off16);
                }
            }
            if elided_val.is_none() {
                self.load_value_into_gpr(arg_nodes[2], SCRATCH0);
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -slot2);
                if let Ok(off16) = i16::try_from(slot2) {
                    self.staged_ref_call_arg_offs.push(off16);
                }
            }
            if let Some((k_int_id, k_info_ptr)) = elided_key {
                self.emit_materialize_elided_int_box(
                    nid,
                    k_int_id,
                    k_info_ptr,
                    slot3,
                    node_pc,
                    SCRATCH1,
                );
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH1, TargetRegs::FP, -slot1);
                if let Ok(off16) = i16::try_from(slot1) {
                    self.staged_ref_call_arg_offs.push(off16);
                }
            }
            if let Some((v_int_id, v_info_ptr)) = elided_val {
                self.emit_materialize_elided_int_box(
                    nid,
                    v_int_id,
                    v_info_ptr,
                    slot3,
                    node_pc,
                    SCRATCH1,
                );
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH1, TargetRegs::FP, -slot2);
                if let Ok(off16) = i16::try_from(slot2) {
                    self.staged_ref_call_arg_offs.push(off16);
                }
            }
            self.emit_staged_java_call(nid, ty, info_ptr, 3, node_pc);

            self.masm.bind(done_lbl);
            true
        } else {
            self.finish_prefix_with_fallback(
                nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
            )
        }
    }

    // ── 5. `String` / `CharSequence`: `length()`, `isEmpty()`, `charAt(int)`, `hashCode()` ──
    fn try_emit_string_len_or_empty_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
        want_is_empty: bool,
    ) -> bool {
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        if info.class_name == "java/lang/String" {
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                SCRATCH0,
                GC_FLAGS_BYTE_OFFSET as i32,
            );
            self.masm
                .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
        } else {
            self.emit_check_compact_exact_class(SCRATCH0, sl.string_class_id, slow_lbl);
        }

        // `SCRATCH1 = recv.value` (`byte[]`), `SCRATCH2 = coder` (`0` or `1`).
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            sl.value_compact_offset,
        );
        self.masm.cbz(SCRATCH1, slow_lbl);
        let coder_w = if sl.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm
            .ldr_gp(coder_w, SCRATCH2, SCRATCH0, sl.coder_compact_offset);
        self.masm.cmp_imm32(SCRATCH2, 1);
        self.masm.b_cond(Cond::HI, slow_lbl);

        self.masm.ldr_gp(
            GpMemWidth::W32U,
            SCRATCH1,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        let len_ready_lbl = self.masm.new_label();
        self.masm.cbz_w(SCRATCH2, len_ready_lbl);
        self.masm
            .emit_raw(|e| e.lsr_imm_w(SCRATCH1, SCRATCH1, 1));
        self.masm.bind(len_ready_lbl);

        if want_is_empty {
            self.masm.cmp_imm32(SCRATCH1, 0);
            self.masm.emit_raw(|e| e.cset(SCRATCH1, Cond::EQ));
        } else {
            self.masm.sxtw(SCRATCH1, SCRATCH1);
        }
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH1, slow_lbl,
        )
    }

    fn try_emit_string_char_at_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let traps_on_miss = crate::ir_optimize::seq_charat_traps_on_miss(self.graph, nid);
        let slow_lbl = self.masm.new_label();
        let recv_miss_lbl = if traps_on_miss {
            self.push_cold_deopt(
                node_pc.unwrap_or(0),
                DeoptReason::UncommonTrap,
                DeoptAction::Reinterpret,
            )
        } else {
            slow_lbl
        };
        let utf16_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(recv_miss_lbl);
        self.emit_zgc_unarmed_guard(recv_miss_lbl);

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        if info.class_name == "java/lang/String" && !traps_on_miss {
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                SCRATCH0,
                GC_FLAGS_BYTE_OFFSET as i32,
            );
            self.masm
                .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
        } else {
            self.emit_check_compact_exact_class(SCRATCH0, sl.string_class_id, recv_miss_lbl);
        }

        // `SCRATCH1 = recv.value` (`byte[]`), `SCRATCH2 = coder` (`0` or `1`).
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            sl.value_compact_offset,
        );
        self.masm.cbz(SCRATCH1, recv_miss_lbl);
        let coder_w = if sl.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm
            .ldr_gp(coder_w, SCRATCH2, SCRATCH0, sl.coder_compact_offset);
        self.masm.cmp_imm32(SCRATCH2, 1);
        self.masm.b_cond(Cond::HI, recv_miss_lbl);

        // `SCRATCH0 = idx` (zero-extended 32-bit for unsigned bounds check against `arr_len >> coder`).
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        let len_ready_lbl = self.masm.new_label();
        self.masm.cbz_w(SCRATCH2, len_ready_lbl);
        self.masm
            .emit_raw(|e| e.lsr_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1));
        self.masm.bind(len_ready_lbl);
        self.masm.emit_raw(|e| e.uxtw(SCRATCH0, SCRATCH0));
        self.masm.cmp_rr(SCRATCH0, TargetRegs::IP0, true);
        self.masm.b_cond(Cond::HS, slow_lbl);

        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm.cbnz_w(SCRATCH2, utf16_lbl);

        // LATIN1 (`coder == 0`): unsigned byte load!
        self.masm
            .emit_raw(|e| e.add(SCRATCH1, SCRATCH1, SCRATCH0));
        self.masm.ldr_gp(GpMemWidth::B8U, SCRATCH2, SCRATCH1, 0);
        self.masm.b(commit_lbl);

        // UTF16 (`coder == 1`): unsigned 16-bit char load at `idx << 1`!
        self.masm.bind(utf16_lbl);
        self.masm
            .emit_raw(|e| e.add_lsl(SCRATCH1, SCRATCH1, SCRATCH0, 1));
        self.masm.ldr_gp(GpMemWidth::H16U, SCRATCH2, SCRATCH1, 0);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_string_hash_code_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.string_class_id != 0)
        else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH0,
            GC_FLAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32S, SCRATCH1, SCRATCH0, sl.hash_compact_offset);
        self.masm.cbz_w(SCRATCH1, slow_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH1, slow_lbl,
        )
    }

    // ── 6. `StringBuilder.append(char)` & `StringBuilder.append(int)` ──
    fn emit_sb_latin1_header_checks(
        &mut self,
        recv_node: NodeId,
        sb: &crate::StringBuilderFieldLayout,
        slow_lbl: MasmLabel,
    ) {
        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);

        // `SCRATCH0 = sb` (exact compact `StringBuilder`, `coder == 0`, `value` non-null `byte[]`, `count >= 0`).
        self.load_value_into_gpr(recv_node, SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, sb.class_id, slow_lbl);

        let coder_w = if sb.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH0, sb.coder_compact_offset);
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);

        // `SCRATCH1 = sb.value` (`byte[]`), verify `ArrayElementType::Byte` mark!
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, sb.value_compact_offset);
        self.masm.cbz(SCRATCH1, slow_lbl);
        self.cmp_prim_array_tag(SCRATCH1, "[B", TargetRegs::IP0, TargetRegs::IP1);
        self.masm.b_cond(Cond::NE, slow_lbl);

        // `SCRATCH2 = sb.count` (sign-extended, `>= 0`).
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            SCRATCH2,
            SCRATCH0,
            sb.count_compact_offset,
        );
        self.masm.tbnz(SCRATCH2, 63, slow_lbl);
    }

    fn try_emit_sb_append_char_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(sb) = crate::ir_lower::CompileStringLayoutScope::current()
            .and_then(|l| l.builder)
            .filter(|b| !b.value_compact_is_narrow)
        else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        self.emit_sb_latin1_header_checks(arg_nodes[0], &sb, slow_lbl);

        // Save `sb` (`SCRATCH0`) in `D30` so `SCRATCH0` can hold `ch`.
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0));
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        // Require `(ch & 0xFFFF) <= 0xFF` (LATIN1)!
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(SCRATCH0, SCRATCH0, 0xFFFF);
        });
        self.masm.cmp_imm32(SCRATCH0, 0xFF);
        self.masm.b_cond(Cond::HI, slow_lbl);

        // Require `count < value.length`.
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::GE, slow_lbl);

        // Store byte `ch` at `[value + ARRAY_DATA_OFFSET + count]` and bump `sb.count`!
        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.add(SCRATCH1, SCRATCH1, SCRATCH2));
        self.masm.str_gp(GpMemWidth::B8U, SCRATCH0, SCRATCH1, 0);
        self.masm.add_imm64(SCRATCH2, SCRATCH2, 1);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
        self.masm
            .str_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH0, sb.count_compact_offset);

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    fn try_emit_sb_append_int_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(sb) = crate::ir_lower::CompileStringLayoutScope::current()
            .and_then(|l| l.builder)
            .filter(|b| !b.value_compact_is_narrow)
        else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        let non_neg_lbl = self.masm.new_label();
        let cnt_loop_lbl = self.masm.new_label();
        let cnt_done_lbl = self.masm.new_label();
        let write_digits_lbl = self.masm.new_label();

        self.emit_sb_latin1_header_checks(arg_nodes[0], &sb, slow_lbl);

        // Stash `sb` (`SCRATCH0`) in `D30` and `value` (`SCRATCH1`) in `D31`.
        self.masm.emit_raw(|e| {
            e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0);
            e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH1);
        });

        // Load `v` into `SCRATCH0` (`SXTW`). Decline `i32::MIN` (`-2147483648`) to `slow_lbl`!
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        self.masm.sxtw(SCRATCH0, SCRATCH0);
        self.masm.cmp_imm_w_any(SCRATCH0, i32::MIN);
        self.masm.b_cond(Cond::EQ, slow_lbl);

        // `SCRATCH1 = is_neg (0 or 1)`, `SCRATCH0 = u = |v|` (in `0..=2_147_483_647`).
        self.masm.mov_imm32(SCRATCH1, 0);
        self.masm.tbz(SCRATCH0, 63, non_neg_lbl);
        self.masm.mov_imm32(SCRATCH1, 1);
        self.masm.emit_raw(|e| {
            e.sub_w(SCRATCH0, XZR, SCRATCH0);
            let _ = e.orr_imm(SCRATCH2, SCRATCH2, 1u64 << 62);
        });
        self.masm.bind(non_neg_lbl);

        // Count base-10 digits of `u` (`SCRATCH0` in `0..=2_147_483_647`):
        // Fast branchless `CMP + CSINC` cascade for `u < 10_000_000` (zero branches, zero
        // serial multiplies!), falling through to reciprocal multiply only for `>= 10_000_000`.
        self.masm.emit_raw(|e| {
            e.uxtw(SCRATCH0, SCRATCH0);
            e.lsr_imm(TargetRegs::IP1, SCRATCH2, 62);
            let _ = e.and_imm(TargetRegs::IP1, TargetRegs::IP1, 1);
            e.add_imm(TargetRegs::IP1, TargetRegs::IP1, 1, false);
            e.cmp_imm(SCRATCH0, 10);
            e.csinc(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP1, Cond::LO);
            e.cmp_imm(SCRATCH0, 100);
            e.csinc(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP1, Cond::LO);
            e.cmp_imm(SCRATCH0, 1000);
        });
        let large_dig_lbl = self.masm.new_label();
        self.masm.emit_raw(|e| {
            e.csinc(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP1, Cond::LO);
            // `10_000` (`0x2710`), `100_000`, `1_000_000`, `10_000_000`:
            e.movz(TargetRegs::IP0, 10_000, 0);
            e.cmp(SCRATCH0, TargetRegs::IP0);
            e.csinc(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP1, Cond::LO);
        });
        self.masm.mov_imm32(TargetRegs::IP0, 100_000);
        self.masm.emit_raw(|e| {
            e.cmp(SCRATCH0, TargetRegs::IP0);
            e.csinc(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP1, Cond::LO);
        });
        self.masm.mov_imm32(TargetRegs::IP0, 1_000_000);
        self.masm.emit_raw(|e| {
            e.cmp(SCRATCH0, TargetRegs::IP0);
            e.csinc(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP1, Cond::LO);
        });
        self.masm.mov_imm32(TargetRegs::IP0, 10_000_000);
        self.masm.cmp_rr(SCRATCH0, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::LO, cnt_done_lbl);

        self.masm.bind(large_dig_lbl);
        self.masm.mov_imm64(SCRATCH1, 0xCCCC_CCCDu64);
        // Divide `u` by `10_000_000` (`IP1` already holds `is_neg + 7` -> bump to `is_neg + 8` and loop)!
        self.masm.mov_imm32(TargetRegs::IP0, 10_000_000);
        self.masm.emit_raw(|e| {
            e.udiv(TargetRegs::IP0, SCRATCH0, TargetRegs::IP0);
            e.add_imm(TargetRegs::IP1, TargetRegs::IP1, 1, false);
        });
        self.masm.bind(cnt_loop_lbl);
        self.masm
            .emit_raw(|e| e.cmp_imm(TargetRegs::IP0, 10));
        self.masm.b_cond(Cond::LO, cnt_done_lbl);
        self.masm.emit_raw(|e| {
            e.madd(TargetRegs::IP0, TargetRegs::IP0, SCRATCH1, XZR);
            e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, 35);
            e.add_imm(TargetRegs::IP1, TargetRegs::IP1, 1, false);
        });
        self.masm.b(cnt_loop_lbl);
        self.masm.bind(cnt_done_lbl);

        // `IP1` = `end_count = (SCRATCH2 & 0xFFFF_FFFF) + needed`; verify `end_count <= value.length`!
        self.masm.emit_raw(|e| {
            e.uxtw(TargetRegs::IP0, SCRATCH2);
            e.add(TargetRegs::IP1, TargetRegs::IP0, TargetRegs::IP1);
            e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH1);
        });
        // Preserve `end_count` (`IP1`) across `ldr_gp` in `SCRATCH1` (`10` is reloaded below).
        self.masm.mov_rr(SCRATCH1, TargetRegs::IP1);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            TargetRegs::IP0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::GT, slow_lbl);

        // Commit: write optional `'-'` at `data + count`, then backward digits `[data .. data + end_count)`!
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH1));
        self.masm.add_imm64(
            TargetRegs::IP0,
            TargetRegs::IP0,
            ARRAY_DATA_OFFSET as i64,
        );
        self.masm.tbz(SCRATCH2, 62, write_digits_lbl);
        self.masm.emit_raw(|e| {
            e.uxtw(SCRATCH2, SCRATCH2);
            e.add(SCRATCH2, TargetRegs::IP0, SCRATCH2);
        });
        self.masm.mov_imm32(TargetRegs::IP1, i32::from(b'-'));
        self.masm
            .str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH2, 0);

        self.masm.bind(write_digits_lbl);
        // Save `end_count` in `SCRATCH2`, set `IP0 = &data[end_count]`, `SCRATCH1 = 0xCCCC_CCCD`.
        self.masm.mov_rr(SCRATCH2, SCRATCH1);
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP0, TargetRegs::IP0, SCRATCH2));
        self.masm.mov_imm64(SCRATCH1, 0xCCCC_CCCDu64);

        let dig_loop = self.masm.new_label();
        self.masm.bind(dig_loop);
        self.masm.emit_raw(|e| {
            e.sub_imm(TargetRegs::IP0, TargetRegs::IP0, 1, false);
            e.madd(TargetRegs::IP1, SCRATCH0, SCRATCH1, XZR);
            e.lsr_imm(TargetRegs::IP1, TargetRegs::IP1, 35);
            // `rem = u - q * 10 = u - (q * 8 + q * 2)` (`2` single-cycle `SUB`/`ADD` shifts!)
            e.sub_lsl(SCRATCH0, SCRATCH0, TargetRegs::IP1, 3);
            e.sub_lsl(SCRATCH0, SCRATCH0, TargetRegs::IP1, 1);
            e.add_imm_w(SCRATCH0, SCRATCH0, u16::from(b'0'), false);
        });
        self.masm
            .str_gp(GpMemWidth::B8U, SCRATCH0, TargetRegs::IP0, 0);
        self.masm.mov_rr(SCRATCH0, TargetRegs::IP1);
        self.masm.cbnz(SCRATCH0, dig_loop);

        // Update `sb.count = end_count` and return `sb`!
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
        self.masm
            .str_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH0, sb.count_compact_offset);

        let _ = IDENTITY_HASH_OFFSET;
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    // ── 7. `StringBuilder.toString()` & `String.substring(int, int)` / `CharSequence.subSequence` ──
    /// Allocate a fresh compact LATIN1 `String` + `byte[len]` in a single TLAB bump,
    /// copying `[SCRATCH1 .. SCRATCH1 + SCRATCH2)` (`0 <= SCRATCH2 <= 16384`).
    /// Leaves the new `String` reference in `SCRATCH0`!
    fn emit_alloc_latin1_string_from_slice(
        &mut self,
        sl: &crate::StringFieldLayout,
        slow_lbl: MasmLabel,
    ) -> bool {
        let tlab_admitted = !cratonvm_types::jit_tlab_registration_required()
            && self.alloc.uses_thread_reg
            && self.helpers.tlab_cursor_offset_in_thread != self.helpers.tlab_end_offset_in_thread
            && self.direct_helpers.class_is_initialized(sl.string_class_id);
        if !tlab_admitted {
            return false;
        }
        let Some((str_fc, str_bytes)) = (3..=5).find_map(|fc| {
            cratonvm_types::compact_tlab_total_size(sl.string_class_id, fc).map(|sz| (fc, sz))
        }) else {
            return false;
        };
        if str_bytes < 16
            || str_bytes % 8 != 0
            || str_bytes > 64
            || !crate::ir_lower::spliced_new_post_init_is_noop(sl.string_class_id, str_fc)
        {
            return false;
        }
        let (guard_addr, expected) = cratonvm_types::layout_replace_guard(sl.string_class_id);

        // Cap inline byte copy at 16 KiB (`0 <= SCRATCH2 <= 16384`).
        self.masm.cmp_imm32(SCRATCH2, 16384);
        self.masm.b_cond(Cond::HI, slow_lbl);
        self.emit_jvmti_alloc_unarmed_guard(slow_lbl);

        self.masm.mov_imm64(TargetRegs::IP0, guard_addr as u64);
        self.masm
            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
        self.masm.cmp_imm64(TargetRegs::IP1, i64::from(expected));
        self.masm.b_cond(Cond::NE, slow_lbl);

        let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
        let end_off = self.helpers.tlab_end_offset_in_thread as i32;
        self.masm.cbz(THREAD_REG, slow_lbl);

        // `SCRATCH0 = new_arr = ([THREAD_REG + cursor_off] + 7) & !7`.
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH0, THREAD_REG, cursor_off);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 7);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(SCRATCH0, SCRATCH0, !7u64);
        });

        // `IP0 = arr_bytes = ((SCRATCH2 + 7) & !7) + ARRAY_DATA_OFFSET`,
        // `IP0 = new_str = SCRATCH0 + arr_bytes` -> saved in `D30`,
        // `IP1 = new_top = new_str + str_bytes` -> saved in `D31`, checked `<= [THREAD_REG + end_off]`.
        self.masm.emit_raw(|e| {
            e.add_imm(TargetRegs::IP0, SCRATCH2, 7, false);
            let _ = e.and_imm(TargetRegs::IP0, TargetRegs::IP0, !7u64);
            e.add_imm(TargetRegs::IP0, TargetRegs::IP0, ARRAY_DATA_OFFSET as u16, false);
            e.add(TargetRegs::IP0, SCRATCH0, TargetRegs::IP0);
            e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP0);
            e.add_imm(TargetRegs::IP1, TargetRegs::IP0, str_bytes as u16, false);
            e.fmov_d_from_gp(FP_SCRATCH1, TargetRegs::IP1);
        });
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH1));
        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::HI, slow_lbl);

        // Write `byte[len]` 16-byte header at `SCRATCH0`:
        // `[+0..8] = (mark << 32) | 0`, `[+8..16] = (0 << 32) | len`!
        const _: () = assert!(MARK_WORD_OFFSET == 4);
        const _: () = assert!(ARRAY_LENGTH_OFFSET == 8 && IDENTITY_HASH_OFFSET == 12);
        let byte_arr_mark = ObjectHeader::new(
            ClassId::new(0),
            ObjectKind::Array,
            ArrayElementType::Byte,
            0,
            0,
        )
        .mark_word
        .load(std::sync::atomic::Ordering::Relaxed);
        self.masm
            .mov_imm64(TargetRegs::IP0, u64::from(byte_arr_mark) << 32);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm.str_gp(
            GpMemWidth::X64,
            SCRATCH2,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );

        // Zero trailing padding word `[new_str - 8] = 0` when `len > 0`, then copy `len` bytes!
        let copy_done_lbl = self.masm.new_label();
        let copy8_lbl = self.masm.new_label();
        let copy1_check_lbl = self.masm.new_label();
        let copy1_lbl = self.masm.new_label();

        self.masm.cbz(SCRATCH2, copy_done_lbl);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH0));
        self.masm
            .str_gp(GpMemWidth::X64, XZR, TargetRegs::IP0, -8);

        // `IP0 = dst_ptr = SCRATCH0 + ARRAY_DATA_OFFSET`, `SCRATCH1 = src_ptr`, `SCRATCH2 = rem`.
        self.masm.add_imm64(
            TargetRegs::IP0,
            SCRATCH0,
            ARRAY_DATA_OFFSET as i64,
        );
        self.masm
            .emit_raw(|e| e.cmp_imm(SCRATCH2, 8));
        self.masm.b_cond(Cond::LO, copy1_check_lbl);

        self.masm.bind(copy8_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, 0);
        self.masm.emit_raw(|e| {
            e.add_imm(SCRATCH1, SCRATCH1, 8, false);
            e.add_imm(TargetRegs::IP0, TargetRegs::IP0, 8, false);
            e.sub_imm(SCRATCH2, SCRATCH2, 8, false);
            e.cmp_imm(SCRATCH2, 8);
        });
        self.masm.b_cond(Cond::HS, copy8_lbl);

        self.masm.bind(copy1_check_lbl);
        self.masm.cbz(SCRATCH2, copy_done_lbl);

        self.masm.bind(copy1_lbl);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0);
        self.masm
            .str_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
        self.masm.emit_raw(|e| {
            e.add_imm(SCRATCH1, SCRATCH1, 1, false);
            e.add_imm(TargetRegs::IP0, TargetRegs::IP0, 1, false);
            e.sub_imm(SCRATCH2, SCRATCH2, 1, false);
        });
        self.masm.cbnz(SCRATCH2, copy1_lbl);

        self.masm.bind(copy_done_lbl);

        // Initialize compact `String` at `new_str` (`D30`), setting `value = new_arr` (`SCRATCH0`)!
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH1, FP_SCRATCH0));
        let str_hdr64 = u64::from(sl.string_class_id)
            | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
        self.masm.mov_imm64(TargetRegs::IP0, str_hdr64);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        let mut off = 8usize;
        while off < str_bytes {
            self.masm
                .str_gp(GpMemWidth::X64, XZR, SCRATCH1, off as i32);
            off += 8;
        }
        self.masm.str_gp(
            GpMemWidth::X64,
            SCRATCH0,
            SCRATCH1,
            sl.value_compact_offset,
        );

        // JMM `final` fields + TLAB header visibility fence before cursor commit!
        self.masm.store_store_fence();
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH1));
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP1, THREAD_REG, cursor_off);
        self.masm.mov_rr(SCRATCH0, SCRATCH1);
        true
    }

    fn try_emit_sb_to_string_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let Some(sb) = sl.builder.filter(|b| !b.value_compact_is_narrow) else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        self.emit_sb_latin1_header_checks(arg_nodes[0], &sb, slow_lbl);

        // Require `count <= value.length`!
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::GT, slow_lbl);

        // `SCRATCH1 = &sb.value[0]`, `SCRATCH2 = count`.
        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        if !self.emit_alloc_latin1_string_from_slice(&sl, slow_lbl) {
            self.masm.b(slow_lbl);
        }
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    fn try_emit_string_substring_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if self.elided_parse_long_nodes.contains(&nid) {
            crate::ir_evidence::note_call_prefix();
            return true;
        }
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        let alloc_sub_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);

        // `SCRATCH0 = recv` (exact compact LATIN1 `String`).
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        if info.class_name == "java/lang/String" {
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                SCRATCH0,
                GC_FLAGS_BYTE_OFFSET as i32,
            );
            self.masm
                .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
        } else {
            self.emit_check_compact_exact_class(SCRATCH0, sl.string_class_id, slow_lbl);
        }

        let coder_w = if sl.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH0, sl.coder_compact_offset);
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl); // UTF16 -> slow_lbl

        // `SCRATCH1 = recv.value` (`byte[]`).
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            sl.value_compact_offset,
        );
        self.masm.cbz(SCRATCH1, slow_lbl);

        // Stash `recv` in `D30`; load `begin` (`SCRATCH0`) and `end` (`SCRATCH2`).
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0));
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        self.masm.sxtw(SCRATCH0, SCRATCH0);
        self.masm.tbnz(SCRATCH0, 63, slow_lbl); // `begin < 0` -> SIOOBE on slow_lbl

        self.load_value_into_gpr(arg_nodes[2], SCRATCH2);
        self.masm.sxtw(SCRATCH2, SCRATCH2);

        // Check `begin <= end <= value.length`!
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::GT, slow_lbl);
        self.masm.emit_raw(|e| e.sub(SCRATCH2, SCRATCH2, SCRATCH0));
        self.masm.tbnz(SCRATCH2, 63, slow_lbl); // `end < begin` -> SIOOBE on slow_lbl

        // Full-string identity shortcut: if `begin == 0 && sub_len == value.length`, return `recv`!
        self.masm.cbnz(SCRATCH0, alloc_sub_lbl);
        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::NE, alloc_sub_lbl);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
        self.masm.b(commit_lbl);

        // `SCRATCH1 = &recv.value[begin]`, `SCRATCH2 = end - begin`.
        self.masm.bind(alloc_sub_lbl);
        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.add(SCRATCH1, SCRATCH1, SCRATCH0));
        if !self.emit_alloc_latin1_string_from_slice(&sl, slow_lbl) {
            self.masm.b(slow_lbl);
        }

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    // ── 8. `Long.parseLong(String)` & `Long.parseLong(String, int)` (ASCII base-10 + slice fusion) ──
    fn try_emit_long_parse_long_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
        radix_node: Option<NodeId>,
    ) -> bool {
        use crate::a64_masm::{CopyLoc, CopySrc};
        use crate::ir::Op;

        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        let loop_lbl = self.masm.new_label();

        if let Some(rn) = radix_node {
            self.load_value_into_gpr(rn, SCRATCH0);
            self.masm.cmp_imm_w_any(SCRATCH0, 10);
            self.masm.b_cond(Cond::NE, slow_lbl);
        }

        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);

        let coder_w = if sl.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };

        let sub_id = arg_nodes[0];
        let is_elided_slice = self.elided_parse_long_nodes.contains(&sub_id);

        if is_elided_slice {
            let Some(snode) = self.graph.nodes.get(sub_id as usize) else {
                return false;
            };
            let Op::Call { info_ptr: s_ptr } = snode.op else {
                return false;
            };
            // SAFETY: `s_ptr` addresses a valid `JitInvokeInfo` owned by the compile.
            let sinfo = unsafe { &*(s_ptr as *const JitInvokeInfo) };

            if sinfo.class_name == "java/lang/String" && sinfo.method_name == "substring" {
                // `snode.inputs = [ctrl, mem, recv, begin, end]`: resolve `[cur_ptr .. end_ptr)` with 0 allocations!
                let (recv_id, beg_id, end_id) = (snode.inputs[2], snode.inputs[3], snode.inputs[4]);
                self.load_value_into_gpr(recv_id, SCRATCH0);
                self.masm.cbz(SCRATCH0, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::B8U,
                    TargetRegs::IP1,
                    SCRATCH0,
                    GC_FLAGS_BYTE_OFFSET as i32,
                );
                self.masm
                    .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
                self.masm
                    .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH0, sl.coder_compact_offset);
                self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH1,
                    SCRATCH0,
                    sl.value_compact_offset,
                );
                self.masm.cbz(SCRATCH1, slow_lbl);

                self.load_value_into_gpr(beg_id, SCRATCH0);
                self.masm.sxtw(SCRATCH0, SCRATCH0);
                self.masm.tbnz(SCRATCH0, 63, slow_lbl);
                self.load_value_into_gpr(end_id, SCRATCH2);
                self.masm.sxtw(SCRATCH2, SCRATCH2);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH1,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::GT, slow_lbl);
                self.masm.emit_raw(|e| e.sub(TargetRegs::IP1, SCRATCH2, SCRATCH0));
                self.masm.cmp_imm64(TargetRegs::IP1, 1);
                self.masm.b_cond(Cond::LT, slow_lbl);
                self.masm.cmp_imm64(TargetRegs::IP1, 18);
                self.masm.b_cond(Cond::GT, slow_lbl);

                self.masm
                    .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.add(SCRATCH2, SCRATCH1, SCRATCH2);
                    e.add(SCRATCH1, SCRATCH1, SCRATCH0);
                });
            } else {
                // `Matcher.group(g)` or `Matcher.group()` slice -> `[cur_ptr .. end_ptr)` with 0 allocations!
                let Some(mat) = crate::ir_matcher_layout_current() else {
                    return false;
                };
                let mat_id = snode.inputs[2];
                let grp_arg_opt = (snode.inputs.len() == 4).then(|| snode.inputs[3]);

                self.load_value_into_gpr(mat_id, SCRATCH0);
                self.emit_check_compact_exact_class(SCRATCH0, mat.matcher_class_id, slow_lbl);
                // Require active match (`m.first >= 0`).
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH0,
                    mat.first_compact_offset,
                );
                self.masm.tbnz(TargetRegs::IP0, 63, slow_lbl);

                // Resolve `g` (`0` for `group()`, `grp_arg` for `group(int)`), verify `0 <= g <= capturingGroupCount`!
                if let Some(gid) = grp_arg_opt {
                    self.masm
                        .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0));
                    self.load_value_into_gpr(gid, SCRATCH2);
                    self.masm.sxtw(SCRATCH2, SCRATCH2);
                    self.masm.tbnz(SCRATCH2, 63, slow_lbl);
                    self.masm
                        .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
                    self.masm.ldr_gp(
                        GpMemWidth::X64,
                        SCRATCH1,
                        SCRATCH0,
                        mat.parent_pattern_compact_offset,
                    );
                    self.emit_check_compact_exact_class(SCRATCH1, mat.pattern_class_id, slow_lbl);
                    self.masm.ldr_gp(
                        GpMemWidth::W32S,
                        TargetRegs::IP0,
                        SCRATCH1,
                        mat.capturing_group_count_compact_offset,
                    );
                    self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
                    self.masm.b_cond(Cond::GT, slow_lbl);
                } else {
                    self.masm.mov_imm64(SCRATCH2, 0);
                }

                // Load `groups = m.groups`, check `2 * g + 1 < groups.length`, load `start = groups[2*g]`, `end = groups[2*g+1]`!
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH1,
                    SCRATCH0,
                    mat.groups_compact_offset,
                );
                self.masm.cbz(SCRATCH1, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH1,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                self.masm.emit_raw(|e| {
                    e.lsl_imm(SCRATCH2, SCRATCH2, 1);
                    e.add_imm(TargetRegs::IP1, SCRATCH2, 1, false);
                });
                self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::GE, slow_lbl);

                self.masm
                    .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
                self.masm
                    .emit_raw(|e| e.add_lsl(SCRATCH1, SCRATCH1, SCRATCH2, 2));
                self.masm
                    .ldr_gp(GpMemWidth::W32S, TargetRegs::IP0, SCRATCH1, 0); // `start`
                self.masm
                    .ldr_gp(GpMemWidth::W32S, SCRATCH2, SCRATCH1, 4); // `end`
                self.masm.tbnz(TargetRegs::IP0, 63, slow_lbl); // `start < 0` -> group returned `null` -> NFE on `slow_lbl`!

                // Load `text = m.text` (compact LATIN1 `String`) and check `start < end <= text.value.length` & `end - start <= 18`!
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH0,
                    mat.text_compact_offset,
                );
                self.emit_check_compact_exact_class(SCRATCH0, sl.string_class_id, slow_lbl);
                self.masm.mov_rr(SCRATCH1, TargetRegs::IP0); // preserve `start` in `SCRATCH1`!
                self.masm
                    .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH0, sl.coder_compact_offset);
                self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH0,
                    sl.value_compact_offset,
                );
                self.masm.cbz(SCRATCH0, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH0,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::GT, slow_lbl);
                self.masm.emit_raw(|e| e.sub(TargetRegs::IP1, SCRATCH2, SCRATCH1));
                self.masm.cmp_imm64(TargetRegs::IP1, 1);
                self.masm.b_cond(Cond::LT, slow_lbl);
                self.masm.cmp_imm64(TargetRegs::IP1, 18);
                self.masm.b_cond(Cond::GT, slow_lbl);

                self.masm
                    .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.add(SCRATCH2, SCRATCH0, SCRATCH2);
                    e.add(SCRATCH1, SCRATCH0, SCRATCH1);
                });
            }
        } else {
            // `SCRATCH0 = s` (compact LATIN1 `String`, `1 <= len <= 18`).
            self.load_value_into_gpr(sub_id, SCRATCH0);
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                SCRATCH0,
                GC_FLAGS_BYTE_OFFSET as i32,
            );
            self.masm
                .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
            self.masm
                .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH0, sl.coder_compact_offset);
            self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);

            self.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH1,
                SCRATCH0,
                sl.value_compact_offset,
            );
            self.masm.cbz(SCRATCH1, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                SCRATCH2,
                SCRATCH1,
                ARRAY_LENGTH_OFFSET as i32,
            );
            self.masm.cmp_imm32(SCRATCH2, 1);
            self.masm.b_cond(Cond::LT, slow_lbl);
            self.masm.cmp_imm32(SCRATCH2, 18);
            self.masm.b_cond(Cond::GT, slow_lbl);

            self.masm
                .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
            self.masm
                .emit_raw(|e| e.add(SCRATCH2, SCRATCH1, SCRATCH2));
        }

        // `SCRATCH1 = cur_ptr`, `SCRATCH2 = end_ptr`, `SCRATCH0 = acc = 0`, `IP1 = 10`.
        self.masm.mov_imm64(SCRATCH0, 0);
        self.masm.mov_imm32(TargetRegs::IP1, 10);
        let pair_loop_lbl = self.masm.new_label();
        let done_digits_lbl = self.masm.new_label();

        self.masm.bind(pair_loop_lbl);
        self.masm
            .emit_raw(|e| e.add_imm(TargetRegs::IP0, SCRATCH1, 2, false));
        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
        self.masm.b_cond(Cond::HI, loop_lbl);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.emit_raw(|e| {
            e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, u16::from(b'0'), false);
            e.cmp_imm_w(TargetRegs::IP0, 9);
        });
        self.masm.b_cond(Cond::HI, slow_lbl);
        self.masm
            .emit_raw(|e| e.madd(SCRATCH0, SCRATCH0, TargetRegs::IP1, TargetRegs::IP0));
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH1, 1);
        self.masm.emit_raw(|e| {
            e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, u16::from(b'0'), false);
            e.cmp_imm_w(TargetRegs::IP0, 9);
        });
        self.masm.b_cond(Cond::HI, slow_lbl);
        self.masm.emit_raw(|e| {
            e.madd(SCRATCH0, SCRATCH0, TargetRegs::IP1, TargetRegs::IP0);
            e.add_imm(SCRATCH1, SCRATCH1, 2, false);
        });
        self.masm.cmp_rr(SCRATCH1, SCRATCH2, false);
        self.masm.b_cond(Cond::LO, pair_loop_lbl);
        self.masm.b(done_digits_lbl);

        self.masm.bind(loop_lbl);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.emit_raw(|e| {
            e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, u16::from(b'0'), false);
            e.cmp_imm_w(TargetRegs::IP0, 9);
        });
        self.masm.b_cond(Cond::HI, slow_lbl);
        self.masm.emit_raw(|e| {
            e.madd(SCRATCH0, SCRATCH0, TargetRegs::IP1, TargetRegs::IP0);
            e.add_imm(SCRATCH1, SCRATCH1, 1, false);
        });
        self.masm.cmp_rr(SCRATCH1, SCRATCH2, false);
        self.masm.b_cond(Cond::LO, loop_lbl);
        self.masm.bind(done_digits_lbl);

        if is_elided_slice {
            crate::ir_evidence::note_call_prefix();
            let done_lbl = self.masm.new_label();
            let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
            if dst != SCRATCH0 {
                self.masm.mov_rr(dst, SCRATCH0);
            }
            self.finish_gpr_write(nid, dst);
            self.masm.b(done_lbl);

            // Cold `slow_lbl`: invoke `sub_id` first (preserving exact `SIOOBE`/`ISE`/`IOOBE`
            // exception order!), stage resulting `String` ref, then invoke `Long.parseLong`!
            self.masm.bind(slow_lbl);
            let snode = &self.graph.nodes[sub_id as usize];
            let s_ptr = match snode.op {
                Op::Call { info_ptr: p } => p,
                _ => 0,
            };
            let s_args: Vec<NodeId> = snode.inputs[2..].to_vec();
            let s_bci = snode.bytecode_pc;
            let slot0 = self.alloc.call_args_base_off;
            self.stage_call_args_to_frame(&s_args);
            self.masm
                .sub_imm64(SCRATCH1, TargetRegs::FP, i64::from(slot0));
            self.emit_guarded_helper_call(
                nid,
                self.helpers.invoke_dispatch,
                &[
                    CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                    CopySrc::Const64(s_ptr as i64),
                    CopySrc::Loc(CopyLoc::Gpr(SCRATCH1)),
                    CopySrc::Const64(s_args.len() as i64),
                ],
                Some(SCRATCH0),
                s_bci,
                IrType::Ref,
                true,
            );
            self.clear_staged_ref_call_args();
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -slot0);
            if let Ok(off16) = i16::try_from(slot0) {
                self.staged_ref_call_arg_offs.push(off16);
            }
            if let Some(rn) = radix_node {
                let slot1 = slot0 - 8;
                self.load_value_into_gpr(rn, SCRATCH1);
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH1, TargetRegs::FP, -slot1);
            }
            self.masm.ldr_gp(
                GpMemWidth::X64,
                Reg::X0,
                TargetRegs::FP,
                -self.alloc.context_slot_off,
            );
            self.masm.mov_imm64(Reg::X1, info_ptr as u64);
            self.masm
                .sub_imm64(Reg::X2, TargetRegs::FP, i64::from(slot0));
            self.masm.mov_imm64(Reg::X3, arg_nodes.len() as u64);
            self.emit_unconditional_call_with_oop_map(nid, self.helpers.invoke_dispatch, true);
            self.clear_staged_ref_call_args();
            self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);
            self.store_call_return(nid, ty);

            self.masm.bind(done_lbl);
            true
        } else {
            self.finish_prefix_with_fallback(
                nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
            )
        }
    }

    // ── 9. `Matcher.find()` & `Matcher.group(int)` / `Matcher.group()` (LATIN1 `\d+` / `(\d+)`) ──
    fn try_emit_matcher_find_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let Some(mat) = crate::ir_matcher_layout_current() else {
            return false;
        };

        let slow_lbl = self.masm.new_label();
        let chk_grp_pat_lbl = self.masm.new_label();
        let pat_ok_lbl = self.masm.new_label();
        let next_after_eq_lbl = self.masm.new_label();
        let next_after_from_lbl = self.masm.new_label();
        let scan_start_lbl = self.masm.new_label();
        let scan_start_chk_lbl = self.masm.new_label();
        let found_start_lbl = self.masm.new_label();
        let scan_end_lbl = self.masm.new_label();
        let scan_end_done_lbl = self.masm.new_label();
        let clr_miss_lbl = self.masm.new_label();
        let clr_hit_lbl = self.masm.new_label();
        let no_cap1_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);

        // 1. Validate `m` (`SCRATCH0`) is exact compact `Matcher` with default bounds flags.
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, mat.matcher_class_id, slow_lbl);
        let tb_w = if mat.transparent_bounds_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        let ab_w = if mat.anchoring_bounds_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm.ldr_gp(
            tb_w,
            TargetRegs::IP0,
            SCRATCH0,
            mat.transparent_bounds_compact_offset,
        );
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
        self.masm.ldr_gp(
            ab_w,
            TargetRegs::IP0,
            SCRATCH0,
            mat.anchoring_bounds_compact_offset,
        );
        self.masm.cbz_w(TargetRegs::IP0, slow_lbl);

        // 2. Validate `pat = m.parentPattern` (`flags == 0`, LATIN1 `"\\d+"` or `"(\\d+)"`)!
        //    Save `m` in `FP_SCRATCH0` (`D30`) and `cap_cnt` (`1` or `2`) in `FP_SCRATCH1` (`D31`).
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0));
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            mat.parent_pattern_compact_offset,
        );
        self.emit_check_compact_exact_class(SCRATCH1, mat.pattern_class_id, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32S, TargetRegs::IP0, SCRATCH1, mat.flags_compact_offset);
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);

        self.masm.ldr_gp(
            GpMemWidth::W32S,
            SCRATCH2,
            SCRATCH1,
            mat.capturing_group_count_compact_offset,
        );
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH1,
            mat.pattern_str_compact_offset,
        );
        self.emit_check_compact_exact_class(SCRATCH1, sl.string_class_id, slow_lbl);
        let coder_w = if sl.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH1, sl.coder_compact_offset);
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH1, sl.value_compact_offset);
        self.masm.cbz(SCRATCH1, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );

        // Match `"\\d+"` (`len == 3`, `cap_cnt == 1`, bytes `[0x5c, 0x64, 0x2b]`)
        // OR `"(\\d+)"` (`len == 5`, `cap_cnt == 2`, bytes `[0x28, 0x5c, 0x64, 0x2b, 0x29]`)!
        self.masm.cmp_imm32(TargetRegs::IP0, 5);
        self.masm.b_cond(Cond::EQ, chk_grp_pat_lbl);
        self.masm.cmp_imm32(TargetRegs::IP0, 3);
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.cmp_imm32(SCRATCH2, 1);
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::H16U,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_DATA_OFFSET as i32,
        );
        self.masm
            .mov_imm32(TargetRegs::IP1, i32::from(u16::from_le_bytes(*b"\\d")));
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_DATA_OFFSET as i32 + 2,
        );
        self.masm.cmp_imm32(TargetRegs::IP0, i32::from(b'+'));
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.b(pat_ok_lbl);

        self.masm.bind(chk_grp_pat_lbl);
        self.masm.cmp_imm32(SCRATCH2, 2);
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_DATA_OFFSET as i32,
        );
        self.masm
            .mov_imm32(TargetRegs::IP1, u32::from_le_bytes(*b"(\\d+") as i32);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_DATA_OFFSET as i32 + 4,
        );
        self.masm.cmp_imm32(TargetRegs::IP0, i32::from(b')'));
        self.masm.b_cond(Cond::NE, slow_lbl);

        self.masm.bind(pat_ok_lbl);
        // Save `cap_cnt` (`1` or `2`) in `D31` (`FP_SCRATCH1`).
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH2));

        // 3. Validate `m.text` (compact LATIN1 `String`) and `m.groups` (`int[]`, `len >= 4`, even, `<= 32`).
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            mat.text_compact_offset,
        );
        self.emit_check_compact_exact_class(SCRATCH1, sl.string_class_id, slow_lbl);
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH1, sl.coder_compact_offset);
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH1, sl.value_compact_offset);
        self.masm.cbz(SCRATCH1, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            SCRATCH2,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );

        self.masm.ldr_gp(
            GpMemWidth::X64,
            TargetRegs::IP0,
            SCRATCH0,
            mat.groups_compact_offset,
        );
        self.masm.cbz(TargetRegs::IP0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP1,
            TargetRegs::IP0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_imm32(TargetRegs::IP1, 4);
        self.masm.b_cond(Cond::LT, slow_lbl);
        self.masm.cmp_imm32(TargetRegs::IP1, 32);
        self.masm.b_cond(Cond::GT, slow_lbl);
        self.masm.tbnz(TargetRegs::IP1, 0, slow_lbl);

        // 4. Compute `next_search` from `from`, `to`, `first`, `last`; verify `0 <= from <= to <= text_len`
        //    and `next_search <= to`!
        self.masm
            .ldr_gp(GpMemWidth::W32S, TargetRegs::IP0, SCRATCH0, mat.from_compact_offset);
        self.masm.tbnz(TargetRegs::IP0, 63, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32S, TargetRegs::IP1, SCRATCH0, mat.to_compact_offset);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::GT, slow_lbl);
        self.masm.cmp_rr(TargetRegs::IP1, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, slow_lbl);

        // `SCRATCH2 = next_search = last; if (next == first) next++; if (next < from) next = from;`
        self.masm
            .ldr_gp(GpMemWidth::W32S, SCRATCH2, SCRATCH0, mat.last_compact_offset);
        // Save `to` (`IP1`) in upper 32 bits of `D31` (`(to << 32) | cap_cnt`)!
        self.masm.emit_raw(|e| {
            e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH1);
            e.lsl_imm(TargetRegs::IP1, TargetRegs::IP1, 32);
            e.orr(SCRATCH0, SCRATCH0, TargetRegs::IP1);
            e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH0);
            e.lsr_imm(TargetRegs::IP1, TargetRegs::IP1, 32);
            e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0);
        });
        self.masm.ldr_gp(
            GpMemWidth::W32S,
             SCRATCH0,
            SCRATCH0,
            mat.first_compact_offset,
        );
        self.masm.cmp_rr(SCRATCH2, SCRATCH0, false);
        self.masm.b_cond(Cond::NE, next_after_eq_lbl);
        self.masm.add_imm64(SCRATCH2, SCRATCH2, 1);
        self.masm.bind(next_after_eq_lbl);

        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::GE, next_after_from_lbl);
        self.masm.mov_rr(SCRATCH2, TargetRegs::IP0);
        self.masm.bind(next_after_from_lbl);

        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::GT, slow_lbl);

        // 5. Scan `t_arr[next_search .. to)` for ASCII `'0'..'9'`!
        //    `SCRATCH1 = &t_arr[0]`, `SCRATCH2 = cur_idx`, `SCRATCH0 = to`.
        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm.mov_rr(SCRATCH0, TargetRegs::IP1);
        self.masm.b(scan_start_chk_lbl);

        self.masm.bind(scan_start_lbl);
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP0, SCRATCH1, SCRATCH2));
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, TargetRegs::IP0, 0);
        self.masm.emit_raw(|e| {
            e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, u16::from(b'0'), false);
            e.cmp_imm_w(TargetRegs::IP0, 9);
        });
        self.masm.b_cond(Cond::LS, found_start_lbl);
        self.masm.add_imm64(SCRATCH2, SCRATCH2, 1);

        self.masm.bind(scan_start_chk_lbl);
        self.masm.cmp_rr(SCRATCH2, SCRATCH0, false);
        self.masm.b_cond(Cond::LT, scan_start_lbl);

        // ── Miss (`cur_idx == to`): clear `groups[] = -1`, `first = -1`, `oldLast = last`,
        //    `hitEnd = 1`, `requireEnd = 0`, `modCount++`, return `0`! ──
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            mat.groups_compact_offset,
        );
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            SCRATCH2,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm.mov_imm64(TargetRegs::IP0, u64::MAX);
        self.masm.bind(clr_miss_lbl);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 8);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 2);
        self.masm.cbnz(SCRATCH2, clr_miss_lbl);

        self.masm
            .str_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH0, mat.first_compact_offset);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP1,
            SCRATCH0,
            mat.last_compact_offset,
        );
        self.masm.str_gp(
            GpMemWidth::W32U,
            TargetRegs::IP1,
            SCRATCH0,
            mat.old_last_compact_offset,
        );
        let he_w = if mat.hit_end_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        let re_w = if mat.require_end_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm.mov_imm32(TargetRegs::IP1, 1);
        self.masm
            .str_gp(he_w, TargetRegs::IP1, SCRATCH0, mat.hit_end_compact_offset);
        self.masm
            .str_gp(re_w, XZR, SCRATCH0, mat.require_end_compact_offset);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP1,
            SCRATCH0,
            mat.mod_count_compact_offset,
        );
        self.masm
            .emit_raw(|e| e.add_imm_w(TargetRegs::IP1, TargetRegs::IP1, 1, false));
        self.masm.str_gp(
            GpMemWidth::W32U,
            TargetRegs::IP1,
            SCRATCH0,
            mat.mod_count_compact_offset,
        );
        self.masm.mov_imm32(SCRATCH2, 0);
        self.masm.b(commit_lbl);

        // ── Hit at `m_start = SCRATCH2` (`SCRATCH0 = to`, `SCRATCH1 = &t_arr[0]`):
        //    scan `m_end` over consecutive ASCII digits! ──
        self.masm.bind(found_start_lbl);
        // Keep `m_start` in `SCRATCH2`, scan `m_end` in `TargetRegs::IP1` (`IP1` not touched by raw ops below!).
        self.masm.add_imm64(TargetRegs::IP1, SCRATCH2, 1);
        self.masm.bind(scan_end_lbl);
        self.masm.cmp_rr(TargetRegs::IP1, SCRATCH0, false);
        self.masm.b_cond(Cond::GE, scan_end_done_lbl);
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP0, SCRATCH1, TargetRegs::IP1));
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, TargetRegs::IP0, 0);
        self.masm.emit_raw(|e| {
            e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, u16::from(b'0'), false);
            e.cmp_imm_w(TargetRegs::IP0, 9);
        });
        self.masm.b_cond(Cond::HI, scan_end_done_lbl);
        self.masm
            .emit_raw(|e| e.add_imm(TargetRegs::IP1, TargetRegs::IP1, 1, false));
        self.masm.b(scan_end_lbl);

        self.masm.bind(scan_end_done_lbl);
        // Preserve `m_end` (`TargetRegs::IP1`) in `SCRATCH1`!
        self.masm.mov_rr(SCRATCH1, TargetRegs::IP1);
        // `SCRATCH2 = m_start`, `SCRATCH1 = m_end`, `SCRATCH0 = m` (`D30`).
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));

        // Clear `groups[]` to `-1`, then store `groups[0] = m_start`, `groups[1] = m_end`
        // (and `groups[2..3]` when `cap_cnt == 2`)!
        self.masm.ldr_gp(
            GpMemWidth::X64,
            TargetRegs::IP0,
            SCRATCH0,
            mat.groups_compact_offset,
        );
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP1,
            TargetRegs::IP0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            e.add_imm(TargetRegs::IP0, TargetRegs::IP0, ARRAY_DATA_OFFSET as u16, false);
            // Pack `(m_end << 32) | (m_start & 0xFFFF_FFFF)` into `SCRATCH2` so `SCRATCH1` can hold `-1i64`.
            e.uxtw(SCRATCH2, SCRATCH2);
            e.lsl_imm(SCRATCH1, SCRATCH1, 32);
            e.orr(SCRATCH2, SCRATCH2, SCRATCH1);
            e.movn(SCRATCH1, 0, 0);
        });
        let clr_hit_done_lbl = self.masm.new_label();
        self.masm.emit_raw(|e| e.cmp_imm_w(TargetRegs::IP1, 20));
        self.masm.b_cond(Cond::NE, clr_hit_lbl);
        // WAW-free 80-byte update for OpenJDK's standard `groups.length == 20`:
        // write `groups[0..1]` and `groups[2..3]` directly, and clear `[16..80)` to `-1`!
        self.masm
            .str_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::IP0, 0);
        self.masm.emit_raw(|e| {
            e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH1);
            e.cmp_imm_w(TargetRegs::IP1, 2);
            e.csel(TargetRegs::IP1, SCRATCH2, SCRATCH1, Cond::EQ);
        });
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, 8);
        self.masm.stp_gp(SCRATCH1, SCRATCH1, TargetRegs::IP0, 16);
        self.masm.stp_gp(SCRATCH1, SCRATCH1, TargetRegs::IP0, 32);
        self.masm.stp_gp(SCRATCH1, SCRATCH1, TargetRegs::IP0, 48);
        self.masm.stp_gp(SCRATCH1, SCRATCH1, TargetRegs::IP0, 64);
        self.masm.b(no_cap1_lbl);

        self.masm.bind(clr_hit_lbl);
        self.masm
            .str_gp(GpMemWidth::X64, SCRATCH1, TargetRegs::IP0, 0);
        self.masm.emit_raw(|e| {
            e.add_imm(TargetRegs::IP0, TargetRegs::IP0, 8, false);
            e.sub_imm(TargetRegs::IP1, TargetRegs::IP1, 2, false);
        });
        self.masm.cbnz(TargetRegs::IP1, clr_hit_lbl);
        self.masm.bind(clr_hit_done_lbl);

        // Fallback `groups.length != 20`: write `groups[0..1] = SCRATCH2` and `groups[2..3]` if `cap_cnt == 2`!
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            mat.groups_compact_offset,
        );
        self.masm
            .str_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, ARRAY_DATA_OFFSET as i32);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH1));
        self.masm.emit_raw(|e| e.cmp_imm_w(TargetRegs::IP0, 2));
        self.masm.b_cond(Cond::NE, no_cap1_lbl);
        self.masm.str_gp(
            GpMemWidth::X64,
            SCRATCH2,
            SCRATCH1,
            ARRAY_DATA_OFFSET as i32 + 8,
        );
        self.masm.bind(no_cap1_lbl);

        // Extract `m_start` (`W_scratch2`) and `m_end` (`SCRATCH2 >> 32` -> `SCRATCH1`), and `to` (`D31 >> 32` -> `IP0`)!
        self.masm
            .emit_raw(|e| e.lsr_imm(SCRATCH1, SCRATCH2, 32));
        self.masm
            .str_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH0, mat.first_compact_offset);
        self.masm
            .str_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, mat.last_compact_offset);
        self.masm.str_gp(
            GpMemWidth::W32U,
            SCRATCH1,
            SCRATCH0,
            mat.old_last_compact_offset,
        );
        self.masm.emit_raw(|e| {
            e.fmov_gp_from_d(TargetRegs::IP0, FP_SCRATCH1);
            e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, 32);
            e.cmp_w(SCRATCH1, TargetRegs::IP0);
            e.cset(TargetRegs::IP1, Cond::EQ);
        });
        self.masm
            .str_gp(he_w, TargetRegs::IP1, SCRATCH0, mat.hit_end_compact_offset);
        self.masm
            .str_gp(re_w, XZR, SCRATCH0, mat.require_end_compact_offset);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP1,
            SCRATCH0,
            mat.mod_count_compact_offset,
        );
        self.masm
            .emit_raw(|e| e.add_imm_w(TargetRegs::IP1, TargetRegs::IP1, 1, false));
        self.masm.str_gp(
            GpMemWidth::W32U,
            TargetRegs::IP1,
            SCRATCH0,
            mat.mod_count_compact_offset,
        );
        self.masm.mov_imm32(SCRATCH2, 1);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_matcher_group_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
        grp_node: Option<NodeId>,
    ) -> bool {
        if self.elided_parse_long_nodes.contains(&nid) {
            crate::ir_evidence::note_call_prefix();
            return true;
        }
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let Some(mat) = crate::ir_matcher_layout_current() else {
            return false;
        };

        let slow_lbl = self.masm.new_label();
        let ret_null_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, mat.matcher_class_id, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH0,
            mat.first_compact_offset,
        );
        self.masm.tbnz(TargetRegs::IP0, 63, slow_lbl);

        if let Some(gid) = grp_node {
            self.masm
                .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0));
            self.load_value_into_gpr(gid, SCRATCH2);
            self.masm.sxtw(SCRATCH2, SCRATCH2);
            self.masm.tbnz(SCRATCH2, 63, slow_lbl);
            self.masm
                .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
            self.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH1,
                SCRATCH0,
                mat.parent_pattern_compact_offset,
            );
            self.emit_check_compact_exact_class(SCRATCH1, mat.pattern_class_id, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                TargetRegs::IP0,
                SCRATCH1,
                mat.capturing_group_count_compact_offset,
            );
            self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::GT, slow_lbl);
        } else {
            self.masm.mov_imm64(SCRATCH2, 0);
        }

        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH0,
            mat.groups_compact_offset,
        );
        self.masm.cbz(SCRATCH1, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            e.lsl_imm(SCRATCH2, SCRATCH2, 1);
            e.add_imm(TargetRegs::IP1, SCRATCH2, 1, false);
        });
        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::GE, slow_lbl);

        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.add_lsl(SCRATCH1, SCRATCH1, SCRATCH2, 2));
        self.masm
            .ldr_gp(GpMemWidth::W32S, TargetRegs::IP0, SCRATCH1, 0);
        self.masm
            .ldr_gp(GpMemWidth::W32S, SCRATCH2, SCRATCH1, 4);
        // Optional capture group didn't participate (`start == -1 || end == -1`) -> returns `null`!
        let neg_one_chk = self.masm.new_label();
        self.masm.cmp_imm32(TargetRegs::IP0, -1);
        self.masm.b_cond(Cond::EQ, ret_null_lbl);
        self.masm.cmp_imm32(SCRATCH2, -1);
        self.masm.b_cond(Cond::EQ, ret_null_lbl);
        self.masm.tbnz(TargetRegs::IP0, 63, slow_lbl);
        let _ = neg_one_chk;

        // `SCRATCH1 = start`, `SCRATCH2 = end`, `SCRATCH0 = m.text` (compact LATIN1 `String`).
        self.masm.mov_rr(SCRATCH1, TargetRegs::IP0);
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH0,
            SCRATCH0,
            mat.text_compact_offset,
        );
        self.emit_check_compact_exact_class(SCRATCH0, sl.string_class_id, slow_lbl);
        let coder_w = if sl.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH0, sl.coder_compact_offset);
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, sl.value_compact_offset);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::GT, slow_lbl);
        self.masm.emit_raw(|e| e.sub(SCRATCH2, SCRATCH2, SCRATCH1));
        self.masm.tbnz(SCRATCH2, 63, slow_lbl);

        self.masm
            .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.add(SCRATCH1, SCRATCH0, SCRATCH1));
        if !self.emit_alloc_latin1_string_from_slice(&sl, slow_lbl) {
            self.masm.b(slow_lbl);
        }
        self.masm.b(commit_lbl);

        self.masm.bind(ret_null_lbl);
        self.masm.mov_imm64(SCRATCH0, 0);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    /// Emit an overlap-safe NEON + scalar byte copy (`SCRATCH0 = src_ptr`,
    /// `SCRATCH1 = dst_ptr`, `SCRATCH2 = bytes`), touching ONLY `SCRATCH0..2`,
    /// `IP0..1`, and `FP_SCRATCH0..1` (`Q30..Q31`).
    fn emit_overlap_safe_byte_copy(&mut self, done_lbl: MasmLabel) {
        self.masm.cbz(SCRATCH2, done_lbl);
        self.masm
            .emit_raw(|e| e.sub(TargetRegs::IP0, SCRATCH1, SCRATCH0));
        self.masm.cbz(TargetRegs::IP0, done_lbl);
        let bwd_lbl = self.masm.new_label();
        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
        self.masm.b_cond(Cond::LO, bwd_lbl);

        // Forward copy (`dst < src || dst >= src + bytes`): 32B NEON -> 8B -> 1B.
        let fwd8_lbl = self.masm.new_label();
        let fwd1_lbl = self.masm.new_label();
        let fwd32_loop = self.masm.new_label();
        let fwd8_loop = self.masm.new_label();
        let fwd1_loop = self.masm.new_label();

        self.masm.cmp_imm64(SCRATCH2, 32);
        self.masm.b_cond(Cond::LO, fwd8_lbl);
        self.masm.bind(fwd32_loop);
        self.masm.emit_raw(|e| {
            let _ = e.ldp_q(FP_SCRATCH0, FP_SCRATCH1, SCRATCH0, 0);
            let _ = e.stp_q(FP_SCRATCH0, FP_SCRATCH1, SCRATCH1, 0);
        });
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 32);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 32);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 32);
        self.masm.cmp_imm64(SCRATCH2, 32);
        self.masm.b_cond(Cond::HS, fwd32_loop);

        self.masm.bind(fwd8_lbl);
        self.masm.cmp_imm64(SCRATCH2, 8);
        self.masm.b_cond(Cond::LO, fwd1_lbl);
        self.masm.bind(fwd8_loop);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 8);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 8);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 8);
        self.masm.cmp_imm64(SCRATCH2, 8);
        self.masm.b_cond(Cond::HS, fwd8_loop);

        self.masm.bind(fwd1_lbl);
        self.masm.cbz(SCRATCH2, done_lbl);
        self.masm.bind(fwd1_loop);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 1);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 1);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 1);
        self.masm.cbnz(SCRATCH2, fwd1_loop);
        self.masm.b(done_lbl);

        // Backward copy (`0 < dst - src < bytes`): 32B NEON -> 8B -> 1B from end to start.
        let bwd8_lbl = self.masm.new_label();
        let bwd1_lbl = self.masm.new_label();
        let bwd32_loop = self.masm.new_label();
        let bwd8_loop = self.masm.new_label();
        let bwd1_loop = self.masm.new_label();

        self.masm.bind(bwd_lbl);
        self.masm.emit_raw(|e| {
            e.add(SCRATCH0, SCRATCH0, SCRATCH2);
            e.add(SCRATCH1, SCRATCH1, SCRATCH2);
        });
        self.masm.cmp_imm64(SCRATCH2, 32);
        self.masm.b_cond(Cond::LO, bwd8_lbl);
        self.masm.bind(bwd32_loop);
        self.masm.sub_imm64(SCRATCH0, SCRATCH0, 32);
        self.masm.sub_imm64(SCRATCH1, SCRATCH1, 32);
        self.masm.emit_raw(|e| {
            let _ = e.ldp_q(FP_SCRATCH0, FP_SCRATCH1, SCRATCH0, 0);
            let _ = e.stp_q(FP_SCRATCH0, FP_SCRATCH1, SCRATCH1, 0);
        });
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 32);
        self.masm.cmp_imm64(SCRATCH2, 32);
        self.masm.b_cond(Cond::HS, bwd32_loop);

        self.masm.bind(bwd8_lbl);
        self.masm.cmp_imm64(SCRATCH2, 8);
        self.masm.b_cond(Cond::LO, bwd1_lbl);
        self.masm.bind(bwd8_loop);
        self.masm.sub_imm64(SCRATCH0, SCRATCH0, 8);
        self.masm.sub_imm64(SCRATCH1, SCRATCH1, 8);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 8);
        self.masm.cmp_imm64(SCRATCH2, 8);
        self.masm.b_cond(Cond::HS, bwd8_loop);

        self.masm.bind(bwd1_lbl);
        self.masm.cbz(SCRATCH2, done_lbl);
        self.masm.bind(bwd1_loop);
        self.masm.sub_imm64(SCRATCH0, SCRATCH0, 1);
        self.masm.sub_imm64(SCRATCH1, SCRATCH1, 1);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 1);
        self.masm.cbnz(SCRATCH2, bwd1_loop);
    }

    fn try_emit_prim_arraycopy_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if !crate::ir_lower::ir_inline_byte_arraycopy_enabled() {
            return false;
        }
        let (src_id, src_pos_id, dst_id, dst_pos_id, len_id) = (
            arg_nodes[0],
            arg_nodes[1],
            arg_nodes[2],
            arg_nodes[3],
            arg_nodes[4],
        );
        if self.const_i64(len_id).is_some_and(|v| (v as i32) < 0)
            || self.const_i64(src_pos_id).is_some_and(|v| (v as i32) < 0)
            || self.const_i64(dst_pos_id).is_some_and(|v| (v as i32) < 0)
        {
            return false;
        }

        const PRIM_TAG_LO: i32 =
            (ObjectKind::Array as i32) | ((ArrayElementType::Boolean as i32) << 2);
        const REF_ARRAY_TAG: i32 =
            (ObjectKind::Array as i32) | ((ArrayElementType::Reference as i32) << 2);
        let slow_lbl = self.masm.new_label();
        let copy_done_lbl = self.masm.new_label();
        let ref_arr_lbl = self.masm.new_label();
        let have_elem_shift_lbl = self.masm.new_label();
        let is_ref_copy_lbl = self.masm.new_label();

        self.load_value_into_gpr(src_id, SCRATCH0);
        self.load_value_into_gpr(dst_id, SCRATCH1);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.cbz(SCRATCH1, slow_lbl);

        // Both must carry identical 1D array tags (either matching 1D primitive arrays or 1D reference arrays).
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH1,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::NE, slow_lbl);
        let allow_ref_arraycopy = !cratonvm_types::jit_tlab_registration_required()
            && self.helpers.ref_store_pre_gate != 0
            && (self.helpers.ref_store_post_gate != 0
                || self.helpers.ref_store_post_young_floor != 0
                || crate::ir_g1_edge_filter::g1_edge_filter_geom(&self.direct_helpers).is_some());
        if allow_ref_arraycopy {
            self.masm.cmp_imm_w_any(TargetRegs::IP0, REF_ARRAY_TAG);
            self.masm.b_cond(Cond::EQ, ref_arr_lbl);
        }
        self.masm
            .add_imm32_sxt(TargetRegs::IP0, TargetRegs::IP0, -PRIM_TAG_LO);
        self.masm.emit_raw(|e| {
            let _ = e.ands_imm_w(XZR, TargetRegs::IP0, 0xFFFF_FFE3);
        });
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.emit_raw(|e| {
            e.lsr_imm_w(SCRATCH2, TargetRegs::IP0, 2);
            let _ = e.and_imm_w(SCRATCH2, SCRATCH2, 3);
            e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0);
            e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH1);
        });
        self.masm.b(have_elem_shift_lbl);

        if allow_ref_arraycopy {
            self.masm.bind(ref_arr_lbl);
            self.emit_zgc_unarmed_guard(slow_lbl);
            // Type-check free iff `dst` is `Object[]` (`[dst + 0] == 0`) or `[dst + 0] == [src + 0]`.
            let comp_ok_lbl = self.masm.new_label();
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, 0);
            self.masm.cbz_w(TargetRegs::IP1, comp_ok_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH0, 0);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm.bind(comp_ok_lbl);

            // SATB concurrent-mark pre-gate must be unarmed (`0`).
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

            // Post-write barrier free iff post-gate is `0` OR `dst` resides in a young region!
            let post_ok_lbl = self.masm.new_label();
            if self.helpers.ref_store_post_gate != 0 {
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_post_gate as u64);
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cbz_w(TargetRegs::IP1, post_ok_lbl);
            }
            if let Some(g) = crate::ir_g1_edge_filter::g1_edge_filter_geom(&self.direct_helpers) {
                let t = &cratonvm_types::jit_g1_young::JIT_G1_YOUNG.words;
                let shift_idx = cratonvm_types::jit_g1_young::W_SHIFT;
                let mut w = [0usize; 8];
                w[shift_idx] = t[shift_idx].load(std::sync::atomic::Ordering::Acquire);
                for (i, word) in w.iter_mut().enumerate().filter(|&(i, _)| i != shift_idx) {
                    *word = t[i].load(std::sync::atomic::Ordering::Acquire);
                }
                if let Some(y) = crate::ir_g1_edge_filter::G1OwnedYoung::from_table(&g, &w)
                    .filter(|y| y.type_offset >= 0 && y.type_offset <= 4095)
                {
                    let not_g1_young = self.masm.new_label();
                    self.masm.mov_imm64(TargetRegs::IP0, g.arena_base as u64);
                    self.masm
                        .emit_raw(|e| e.sub(SCRATCH2, SCRATCH1, TargetRegs::IP0));
                    self.masm.mov_imm64(TargetRegs::IP0, g.regions_len as u64);
                    self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
                    self.masm.b_cond(Cond::HS, not_g1_young);
                    self.masm
                        .emit_raw(|e| e.lsr_imm(TargetRegs::IP0, SCRATCH2, g.region_shift));
                    if y.stride == 1 {
                        // `IP0 = dst_region`
                    } else if (y.stride as u32).is_power_of_two() {
                        let sh = y.stride.trailing_zeros() as u8;
                        self.masm
                            .emit_raw(|e| e.lsl_imm(TargetRegs::IP0, TargetRegs::IP0, sh));
                    } else {
                        self.masm.mov_imm64(TargetRegs::IP1, y.stride as u64);
                        self.masm.emit_raw(|e| {
                            e.mul(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1);
                        });
                    }
                    self.masm.mov_imm64(TargetRegs::IP1, y.regions as u64);
                    self.masm
                        .emit_raw(|e| e.add(TargetRegs::IP0, TargetRegs::IP1, TargetRegs::IP0));
                    self.masm.ldr_gp(
                        GpMemWidth::B8U,
                        TargetRegs::IP0,
                        TargetRegs::IP0,
                        y.type_offset,
                    );
                    self.masm
                        .emit_raw(|e| e.cmp_imm_w(TargetRegs::IP0, u16::from(y.young_max)));
                    self.masm.b_cond(Cond::LS, post_ok_lbl);
                    self.masm.bind(not_g1_young);
                }
            }
            if self.helpers.ref_store_post_young_floor != 0 {
                let not_floor_lbl = self.masm.new_label();
                self.masm.mov_imm64(
                    TargetRegs::IP0,
                    self.helpers.ref_store_post_young_floor as u64,
                );
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, TargetRegs::IP0, 0);
                self.masm.cmp_imm_w_any(TargetRegs::IP0, 0xFF);
                self.masm.b_cond(Cond::EQ, not_floor_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::B8U,
                    TargetRegs::IP1,
                    SCRATCH1,
                    GC_FLAGS_BYTE_OFFSET as i32,
                );
                self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, true);
                self.masm.b_cond(Cond::HS, post_ok_lbl);
                self.masm.bind(not_floor_lbl);
            }
            self.masm.b(slow_lbl);
            self.masm.bind(post_ok_lbl);
            // Encode `SCRATCH2 = 0x83` (`bit 7` marks reference array -> 8-byte atomic copy; `low 2 bits = 3`).
            self.masm.mov_imm32(SCRATCH2, 0x83);
            self.masm.emit_raw(|e| {
                e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0);
                e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH1);
            });
        }

        self.masm.bind(have_elem_shift_lbl);
        // `SCRATCH0 = len` (`0 <= len <= 65536`).
        self.load_value_into_gpr(len_id, SCRATCH0);
        self.masm.cmp_imm64(SCRATCH0, 65_536);
        self.masm.b_cond(Cond::HI, slow_lbl);

        // Validate `srcPos >= 0 && srcPos + len <= src.length`, then `FP_SCRATCH0 = src_ptr`.
        self.load_value_into_gpr(src_pos_id, SCRATCH1);
        self.masm.tbnz(SCRATCH1, 63, slow_lbl);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH0));
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            TargetRegs::IP1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP1, SCRATCH1, SCRATCH0));
        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::HI, slow_lbl);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH0));
        self.masm
            .add_imm64(TargetRegs::IP1, TargetRegs::IP1, ARRAY_DATA_OFFSET as i64);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(TargetRegs::IP0, SCRATCH2, 3);
            e.lsl(SCRATCH1, SCRATCH1, TargetRegs::IP0);
            e.add(TargetRegs::IP1, TargetRegs::IP1, SCRATCH1);
            e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP1);
        });

        // Validate `dstPos >= 0 && dstPos + len <= dst.length`, then `SCRATCH1 = dst_ptr`.
        self.load_value_into_gpr(dst_pos_id, SCRATCH1);
        self.masm.tbnz(SCRATCH1, 63, slow_lbl);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH1));
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            TargetRegs::IP1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP1, SCRATCH1, SCRATCH0));
        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::HI, slow_lbl);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH1));
        self.masm
            .add_imm64(TargetRegs::IP1, TargetRegs::IP1, ARRAY_DATA_OFFSET as i64);
        if allow_ref_arraycopy {
            self.masm.tbnz(SCRATCH2, 7, is_ref_copy_lbl);
        }
        self.masm.emit_raw(|e| {
            e.lsl(SCRATCH1, SCRATCH1, SCRATCH2);
            e.add(SCRATCH1, TargetRegs::IP1, SCRATCH1);
            e.lsl(SCRATCH2, SCRATCH0, SCRATCH2);
            e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0);
        });

        self.emit_overlap_safe_byte_copy(copy_done_lbl);
        if allow_ref_arraycopy {
            self.masm.bind(is_ref_copy_lbl);
            self.masm.emit_raw(|e| {
                e.lsl_imm(SCRATCH1, SCRATCH1, 3);
                e.add(SCRATCH1, TargetRegs::IP1, SCRATCH1);
                e.lsl_imm(SCRATCH2, SCRATCH0, 3);
                e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0);
            });
            self.emit_overlap_safe_ref_copy(copy_done_lbl);
        }
        self.masm.bind(copy_done_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    /// Overlap-safe 64-bit single-copy atomic reference copy (`SCRATCH0 = src`, `SCRATCH1 = dst`,
    /// `SCRATCH2 = bytes` multiple of 8). Uses 64-bit `LDR X` / `STR X` so concurrent readers
    /// never observe torn references on non-LSE2 ARMv8 CPUs regardless of 16-byte alignment.
    fn emit_overlap_safe_ref_copy(&mut self, done_lbl: MasmLabel) {
        self.masm.cbz(SCRATCH2, done_lbl);
        self.masm
            .emit_raw(|e| e.sub(TargetRegs::IP0, SCRATCH1, SCRATCH0));
        self.masm.cbz(TargetRegs::IP0, done_lbl);
        let bwd_lbl = self.masm.new_label();
        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
        self.masm.b_cond(Cond::LO, bwd_lbl);

        let fwd8_lbl = self.masm.new_label();
        let fwd16_loop = self.masm.new_label();
        let fwd8_loop = self.masm.new_label();
        self.masm.cmp_imm64(SCRATCH2, 16);
        self.masm.b_cond(Cond::LO, fwd8_lbl);
        self.masm.bind(fwd16_loop);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 8);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, 8);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 16);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 16);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 16);
        self.masm.cmp_imm64(SCRATCH2, 16);
        self.masm.b_cond(Cond::HS, fwd16_loop);

        self.masm.bind(fwd8_lbl);
        self.masm.cbz(SCRATCH2, done_lbl);
        self.masm.bind(fwd8_loop);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 8);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 8);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 8);
        self.masm.cbnz(SCRATCH2, fwd8_loop);
        self.masm.b(done_lbl);

        let bwd8_lbl = self.masm.new_label();
        let bwd16_loop = self.masm.new_label();
        let bwd8_loop = self.masm.new_label();
        self.masm.bind(bwd_lbl);
        self.masm.emit_raw(|e| {
            e.add(SCRATCH0, SCRATCH0, SCRATCH2);
            e.add(SCRATCH1, SCRATCH1, SCRATCH2);
        });
        self.masm.cmp_imm64(SCRATCH2, 16);
        self.masm.b_cond(Cond::LO, bwd8_lbl);
        self.masm.bind(bwd16_loop);
        self.masm.sub_imm64(SCRATCH0, SCRATCH0, 16);
        self.masm.sub_imm64(SCRATCH1, SCRATCH1, 16);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 8);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, 8);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 16);
        self.masm.cmp_imm64(SCRATCH2, 16);
        self.masm.b_cond(Cond::HS, bwd16_loop);

        self.masm.bind(bwd8_lbl);
        self.masm.cbz(SCRATCH2, done_lbl);
        self.masm.bind(bwd8_loop);
        self.masm.sub_imm64(SCRATCH0, SCRATCH0, 8);
        self.masm.sub_imm64(SCRATCH1, SCRATCH1, 8);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm.sub_imm64(SCRATCH2, SCRATCH2, 8);
        self.masm.cbnz(SCRATCH2, bwd8_loop);
    }

    /// Resolve a `(base_id, off_id)` `copyMemory` endpoint of length `SCRATCH2 = bytes`
    /// into a validated raw byte pointer in `SCRATCH0` (preserving `SCRATCH2`), or
    /// branch to `slow_lbl`!
    fn emit_resolve_copy_endpoint_a64(
        &mut self,
        base_id: NodeId,
        off_id: NodeId,
        slow_lbl: MasmLabel,
    ) {
        const _: () = assert!(ARRAY_DATA_OFFSET == 16);
        const PRIM_TAG_LO: i32 =
            (ObjectKind::Array as i32) | ((ArrayElementType::Boolean as i32) << 2);

        let offheap_lbl = self.masm.new_label();
        let resolved_lbl = self.masm.new_label();

        self.load_value_into_gpr(off_id, SCRATCH1);
        self.load_value_into_gpr(base_id, SCRATCH0);
        self.masm.cbz(SCRATCH0, offheap_lbl);

        // Heap 1D primitive array endpoint (`[off - 16, off - 16 + bytes) <= payload_bytes`).
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .add_imm32_sxt(TargetRegs::IP0, TargetRegs::IP0, -PRIM_TAG_LO);
        self.masm.emit_raw(|e| {
            let _ = e.ands_imm_w(XZR, TargetRegs::IP0, 0xFFFF_FFE3);
        });
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.emit_raw(|e| {
            e.lsr_imm_w(TargetRegs::IP1, TargetRegs::IP0, 2);
            let _ = e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, 3);
        });
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm
            .emit_raw(|e| e.lsl(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1));
        self.masm.cmp_imm64(SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm.b_cond(Cond::LO, slow_lbl);
        self.masm
            .sub_imm64(TargetRegs::IP1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2));
        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::HI, slow_lbl);
        self.masm.emit_raw(|e| e.add(SCRATCH0, SCRATCH0, SCRATCH1));
        self.masm.b(resolved_lbl);

        // Off-heap endpoint (`base == null`): positive untagged address or slotted arena handle.
        self.masm.bind(offheap_lbl);
        self.masm.cmp_imm64(SCRATCH1, 0);
        self.masm.b_cond(Cond::LE, slow_lbl);
        let untagged_lbl = self.masm.new_label();
        self.masm.tbz(SCRATCH1, 62, untagged_lbl);
        if let Some(table) = crate::ir_lower::scoped_arena_jit_table(self.direct_helpers) {
            let index_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_INDEX_BITS) - 1;
            let offset_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT) - 1;
            self.masm.emit_raw(|e| {
                e.lsr_imm(
                    SCRATCH0,
                    SCRATCH1,
                    crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT as u8,
                );
                let _ = e.and_imm(SCRATCH0, SCRATCH0, index_mask);
                e.lsl_imm(
                    SCRATCH0,
                    SCRATCH0,
                    crate::ir_lower::SCOPED_ARENA_ENTRY_SHIFT as u8,
                );
            });
            self.masm.mov_imm64(TargetRegs::IP0, table);
            self.masm
                .emit_raw(|e| e.add(SCRATCH0, SCRATCH0, TargetRegs::IP0));

            // Key check 1 (ARMv8 acquire load so `len`/`ptr` cannot hoist before `key1`)
            const _: () = assert!(crate::ir_lower::SCOPED_ARENA_KEY_OFFSET == 0);
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(TargetRegs::IP0, SCRATCH1, !offset_mask);
            });
            self.masm
                .acquire_load(OrderedWidth::X64, TargetRegs::IP1, SCRATCH0);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::NE, slow_lbl);

            // `(off & offset_mask) + bytes <= [SCRATCH0 + 8]`
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(TargetRegs::IP0, SCRATCH1, offset_mask);
                e.add(TargetRegs::IP0, TargetRegs::IP0, SCRATCH2);
            });
            self.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                SCRATCH0,
                crate::ir_lower::SCOPED_ARENA_LEN_OFFSET as i32,
            );
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::HI, slow_lbl);

            // Load `ptr = [SCRATCH0 + 16]`, order before `key2` via `DMB ISHLD`, re-verify `[SCRATCH0 + 0]`!
            self.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP0,
                SCRATCH0,
                crate::ir_lower::SCOPED_ARENA_PTR_OFFSET as i32,
            );
            self.masm.load_load_fence();
            self.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH0,
                SCRATCH0,
                crate::ir_lower::SCOPED_ARENA_KEY_OFFSET as i32,
            );
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(TargetRegs::IP1, SCRATCH1, !offset_mask);
            });
            self.masm.cmp_rr(TargetRegs::IP1, SCRATCH0, false);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(TargetRegs::IP1, SCRATCH1, offset_mask);
                e.add(SCRATCH0, TargetRegs::IP0, TargetRegs::IP1);
            });
            self.masm.b(resolved_lbl);
        } else {
            self.masm.b(slow_lbl);
        }

        self.masm.bind(untagged_lbl);
        self.masm.mov_rr(SCRATCH0, SCRATCH1);
        self.masm.bind(resolved_lbl);
    }

    fn emit_copy_session_guard_a64(&mut self, sess_id: NodeId, admitted: &[u32], slow_lbl: MasmLabel) {
        if self
            .graph
            .nodes
            .get(sess_id as usize)
            .is_some_and(crate::ir::is_null_const)
            || self.graph.ffm_never_closing_scopes.contains(&sess_id)
        {
            return;
        }
        let ok_lbl = self.masm.new_label();
        self.load_value_into_gpr(sess_id, SCRATCH0);
        self.masm.cbz(SCRATCH0, ok_lbl);
        if !admitted.is_empty() {
            self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
            for &cid in admitted {
                self.masm.cmp_imm_w_any(SCRATCH1, cid as i32);
                self.masm.b_cond(Cond::EQ, ok_lbl);
            }
        }
        self.masm.b(slow_lbl);
        self.masm.bind(ok_lbl);
    }

    #[allow(clippy::too_many_arguments)]
    fn try_emit_copy_memory_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
        is_scoped: bool,
    ) -> bool {
        let (recv_id, src_sess, dst_sess, src_base, src_off, dst_base, dst_off, bytes_id) =
            if is_scoped {
                (
                    arg_nodes[0],
                    Some(arg_nodes[1]),
                    Some(arg_nodes[2]),
                    arg_nodes[3],
                    arg_nodes[4],
                    arg_nodes[5],
                    arg_nodes[6],
                    arg_nodes[7],
                )
            } else {
                (
                    arg_nodes[0],
                    None,
                    None,
                    arg_nodes[1],
                    arg_nodes[2],
                    arg_nodes[3],
                    arg_nodes[4],
                    arg_nodes[5],
                )
            };
        if self.const_i64(bytes_id).is_some_and(|v| v < 0 || v > 65_536) {
            return false;
        }

        let slow_lbl = self.masm.new_label();
        let copy_done_lbl = self.masm.new_label();

        let r_recv = self.gpr_for_read(recv_id, SCRATCH0);
        self.masm.cbz(r_recv, slow_lbl);
        if let (Some(ss), Some(ds)) = (src_sess, dst_sess) {
            let admitted =
                crate::ir_lower::scoped_session_never_closing_class_ids(self.direct_helpers);
            self.emit_copy_session_guard_a64(ss, &admitted, slow_lbl);
            self.emit_copy_session_guard_a64(ds, &admitted, slow_lbl);
        }

        // `SCRATCH2 = bytes` (`0 <= bytes <= 65536`).
        self.load_value_into_gpr(bytes_id, SCRATCH2);
        self.masm.cmp_imm64(SCRATCH2, 65_536);
        self.masm.b_cond(Cond::HI, slow_lbl);

        // Resolve `src_ptr` -> `FP_SCRATCH0`, then `dst_ptr` -> `SCRATCH1`, restore `src_ptr` -> `SCRATCH0`.
        self.emit_resolve_copy_endpoint_a64(src_base, src_off, slow_lbl);
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0));
        self.emit_resolve_copy_endpoint_a64(dst_base, dst_off, slow_lbl);
        self.masm.mov_rr(SCRATCH1, SCRATCH0);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));

        self.emit_overlap_safe_byte_copy(copy_done_lbl);
        self.masm.bind(copy_done_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    // ── `java.lang.Enum` (`ordinal()I`, `name()Ljava/lang/String;`, `compareTo(Ljava/lang/Enum;)I`) ──
    fn try_emit_enum_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        #[derive(Clone, Copy)]
        enum EnumOp {
            Ordinal,
            Name,
            CompareTo,
        }
        let op = match (info.method_name, info.descriptor, arg_nodes.len(), ty) {
            ("ordinal", "()I", 1, IrType::Int) => EnumOp::Ordinal,
            ("name", "()Ljava/lang/String;", 1, IrType::Ref) => EnumOp::Name,
            ("compareTo", "(Ljava/lang/Enum;)I", 2, IrType::Int) => EnumOp::CompareTo,
            _ => return false,
        };
        let enum_cid = if info.owner_class_id != 0 {
            Some(info.owner_class_id)
        } else {
            self.direct_helpers
                .well_known_class_id_for(crate::direct_helpers::WELL_KNOWN_CLASS_ENUM)
        };
        let slot_idx: usize = match op {
            EnumOp::Name => 0,
            EnumOp::Ordinal | EnumOp::CompareTo => 1,
        };
        let compact_off: Option<i32> = enum_cid.and_then(|cid| {
            let (disp, storage) = cratonvm_types::compact_field_disp_storage(cid, slot_idx)?;
            match op {
                EnumOp::Name if storage.is_reference() && storage.size_runtime() == 8 => {
                    i32::try_from(disp).ok()
                }
                EnumOp::Ordinal | EnumOp::CompareTo
                    if matches!(storage, cratonvm_types::FieldStorageKind::Int) =>
                {
                    i32::try_from(disp).ok()
                }
                _ => None,
            }
        });

        const _: () = assert!(GC_FLAGS_BYTE_OFFSET == 7);
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;
        let slow_lbl = self.masm.new_label();
        let have_res_lbl = self.masm.new_label();

        if matches!(op, EnumOp::Name) {
            self.emit_zgc_unarmed_guard(slow_lbl);
        }
        if compact_off.is_some() {
            self.emit_layout_epoch_guard(slow_lbl);
        }

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(
                TargetRegs::IP1,
                TargetRegs::IP1,
                u32::from(KIND_TAG_BYTE_MASK),
            );
        });
        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

        match op {
            EnumOp::Ordinal | EnumOp::Name => {
                let legacy_lbl = self.masm.new_label();
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 0);
                if let Some(c_off) = compact_off {
                    self.masm.tbz(TargetRegs::IP1, compact_hdr_bit, legacy_lbl);
                    if matches!(op, EnumOp::Name) {
                        self.masm
                            .ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, c_off);
                    } else {
                        self.masm
                            .ldr_gp(GpMemWidth::W32S, SCRATCH0, SCRATCH0, c_off);
                    }
                    self.masm.b(have_res_lbl);
                } else {
                    self.masm.tbnz(TargetRegs::IP1, compact_hdr_bit, slow_lbl);
                }

                // Legacy 16-byte `Value` cell (`--compatible` mode compatibility-stub `Enum` subclasses).
                self.masm.bind(legacy_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    SCRATCH0,
                    NUM_SLOTS_OFFSET as i32,
                );
                self.masm.cmp_imm_w_any(TargetRegs::IP1, slot_idx as i32);
                self.masm.b_cond(Cond::LS, slow_lbl);
                let cell_off = (HEADER_SIZE + slot_idx * SLOT_SIZE) as i32;
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    SCRATCH0,
                    cell_off + FIELD_CELL_TAG_OFFSET as i32,
                );
                if matches!(op, EnumOp::Name) {
                    self.masm
                        .cmp_imm_w_any(TargetRegs::IP1, FIELD_CELL_TAG_OBJECT as i32);
                    self.masm.b_cond(Cond::NE, slow_lbl);
                    self.masm.ldr_gp(
                        GpMemWidth::X64,
                        SCRATCH0,
                        SCRATCH0,
                        cell_off + FIELD_CELL_PAYLOAD64_OFFSET as i32,
                    );
                } else {
                    // `Value::Int` carries discriminant tag `0`.
                    self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
                    self.masm.ldr_gp(
                        GpMemWidth::W32S,
                        SCRATCH0,
                        SCRATCH0,
                        cell_off + FIELD_CELL_PAYLOAD32_OFFSET as i32,
                    );
                }
            }
            EnumOp::CompareTo => {
                self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
                self.masm.cbz(SCRATCH1, slow_lbl);
                // Require identical exact runtime `class_id` & `gc_flags` (`[this + 0] == [other + 0]`,
                // masking out any identity-hash bits: compare low 32-bit `class_id` and `GC_FLAGS` byte).
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH0, 0);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, 0);
                self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::NE, slow_lbl);

                let legacy_lbl = self.masm.new_label();
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 0);
                if let Some(c_off) = compact_off {
                    self.masm.tbz(TargetRegs::IP1, compact_hdr_bit, legacy_lbl);
                    self.masm.ldr_gp(
                        GpMemWidth::B8U,
                        TargetRegs::IP0,
                        SCRATCH1,
                        GC_FLAGS_BYTE_OFFSET as i32,
                    );
                    self.masm
                        .tbz(TargetRegs::IP0, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH0, SCRATCH0, c_off);
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH1, SCRATCH1, c_off);
                    self.masm.emit_raw(|e| e.sub_w(SCRATCH0, SCRATCH0, SCRATCH1));
                    self.masm.sxtw(SCRATCH0, SCRATCH0);
                    self.masm.b(have_res_lbl);
                } else {
                    self.masm.tbnz(TargetRegs::IP1, compact_hdr_bit, slow_lbl);
                }

                self.masm.bind(legacy_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::B8U,
                    TargetRegs::IP0,
                    SCRATCH1,
                    GC_FLAGS_BYTE_OFFSET as i32,
                );
                self.masm
                    .tbnz(TargetRegs::IP0, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    SCRATCH0,
                    NUM_SLOTS_OFFSET as i32,
                );
                self.masm.cmp_imm_w_any(TargetRegs::IP0, 1);
                self.masm.b_cond(Cond::LS, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    SCRATCH1,
                    NUM_SLOTS_OFFSET as i32,
                );
                self.masm.cmp_imm_w_any(TargetRegs::IP1, 1);
                self.masm.b_cond(Cond::LS, slow_lbl);
                let cell_off = (HEADER_SIZE + SLOT_SIZE) as i32;
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    SCRATCH0,
                    cell_off + FIELD_CELL_TAG_OFFSET as i32,
                );
                self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    SCRATCH1,
                    cell_off + FIELD_CELL_TAG_OFFSET as i32,
                );
                self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    SCRATCH0,
                    SCRATCH0,
                    cell_off + FIELD_CELL_PAYLOAD32_OFFSET as i32,
                );
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    SCRATCH1,
                    SCRATCH1,
                    cell_off + FIELD_CELL_PAYLOAD32_OFFSET as i32,
                );
                self.masm.emit_raw(|e| e.sub_w(SCRATCH0, SCRATCH0, SCRATCH1));
                self.masm.sxtw(SCRATCH0, SCRATCH0);
            }
        }

        self.masm.bind(have_res_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    // ── `java.nio.Buffer` / `ByteBuffer` / `DirectByteBuffer` / `HeapByteBuffer` ──
    fn try_emit_byte_buffer_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(layout) = crate::ir_lower::CompileStringLayoutScope::current()
            .or(self.graph.string_layout)
            .and_then(|l| l.direct_byte_buffer)
        else {
            return false;
        };
        let has_direct = layout.dbb_class_id != 0;
        let (allow_direct, allow_heap) = match info.class_name {
            "java/nio/Buffer" | "java/nio/ByteBuffer" => (has_direct, layout.heap.is_some()),
            "java/nio/MappedByteBuffer" | "java/nio/DirectByteBuffer" => (has_direct, false),
            "java/nio/HeapByteBuffer" => (false, layout.heap.is_some()),
            _ => return false,
        };
        if !allow_direct && !allow_heap {
            return false;
        }

        #[derive(Clone, Copy)]
        enum BufStateOp {
            Position,
            Limit,
            Capacity(i32),
            Remaining,
            HasRemaining,
        }
        let state_op = match (info.method_name, info.descriptor) {
            ("position", "()I") => Some(BufStateOp::Position),
            ("limit", "()I") => Some(BufStateOp::Limit),
            ("capacity", "()I") => Some(BufStateOp::Capacity(match layout.capacity_offset {
                Some(off) => off,
                None => return false,
            })),
            ("remaining", "()I") => Some(BufStateOp::Remaining),
            ("hasRemaining", "()Z") => Some(BufStateOp::HasRemaining),
            _ => None,
        };

        const _: () = assert!(GC_FLAGS_BYTE_OFFSET == 7);
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;

        if let Some(op) = state_op {
            if arg_nodes.len() != 1 || ty != IrType::Int {
                return false;
            }
            let slow_lbl = self.masm.new_label();
            let matched_lbl = self.masm.new_label();

            self.emit_layout_epoch_guard(slow_lbl);
            self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                SCRATCH0,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            self.masm.emit_raw(|e| {
                let _ = e.and_imm_w(
                    TargetRegs::IP1,
                    TargetRegs::IP1,
                    u32::from(KIND_TAG_BYTE_MASK),
                );
            });
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, 0);
            self.masm.tbz(SCRATCH1, compact_hdr_bit, slow_lbl);

            if allow_direct {
                self.masm.cmp_imm_w_any(SCRATCH1, layout.dbb_class_id as i32);
                self.masm.b_cond(Cond::EQ, matched_lbl);
                if layout.dbb_r_class_id != 0 {
                    self.masm
                        .cmp_imm_w_any(SCRATCH1, layout.dbb_r_class_id as i32);
                    self.masm.b_cond(Cond::EQ, matched_lbl);
                }
            }
            if allow_heap {
                if let Some(hbb) = layout.heap {
                    self.masm.cmp_imm_w_any(SCRATCH1, hbb.hbb_class_id as i32);
                    self.masm.b_cond(Cond::EQ, matched_lbl);
                    if hbb.hbb_r_class_id != 0 {
                        self.masm
                            .cmp_imm_w_any(SCRATCH1, hbb.hbb_r_class_id as i32);
                        self.masm.b_cond(Cond::EQ, matched_lbl);
                    }
                }
            }
            self.masm.b(slow_lbl);
            self.masm.bind(matched_lbl);

            match op {
                BufStateOp::Position => {
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH0, SCRATCH0, layout.position_offset);
                }
                BufStateOp::Limit => {
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH0, SCRATCH0, layout.limit_offset);
                }
                BufStateOp::Capacity(cap_off) => {
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH0, SCRATCH0, cap_off);
                }
                BufStateOp::Remaining => {
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH1, SCRATCH0, layout.position_offset);
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH0, SCRATCH0, layout.limit_offset);
                    self.masm.emit_raw(|e| e.sub_w(SCRATCH0, SCRATCH0, SCRATCH1));
                    self.masm.sxtw(SCRATCH0, SCRATCH0);
                    self.masm.cmp_imm64(SCRATCH0, 0);
                    self.masm
                        .emit_raw(|e| e.csel(SCRATCH0, XZR, SCRATCH0, Cond::LE));
                }
                BufStateOp::HasRemaining => {
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH1, SCRATCH0, layout.position_offset);
                    self.masm
                        .ldr_gp(GpMemWidth::W32S, SCRATCH2, SCRATCH0, layout.limit_offset);
                    self.masm.cmp_rr(SCRATCH1, SCRATCH2, true);
                    self.masm
                        .emit_raw(|e| e.cset_w(SCRATCH0, Cond::LT));
                }
            }
            return self.finish_prefix_with_fallback(
                nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
            );
        }

        if info.class_name == "java/nio/Buffer" {
            return false;
        }
        let (is_abs, is_put, width, signed): (bool, bool, u8, bool) =
            match (info.method_name, info.descriptor) {
                ("get", "(I)B") => (true, false, 1, true),
                ("get", "()B") => (false, false, 1, true),
                ("put", "(IB)Ljava/nio/ByteBuffer;") => (true, true, 1, false),
                ("put", "(B)Ljava/nio/ByteBuffer;") => (false, true, 1, false),
                ("getShort", "(I)S") => (true, false, 2, true),
                ("getShort", "()S") => (false, false, 2, true),
                ("getChar", "(I)C") => (true, false, 2, false),
                ("getChar", "()C") => (false, false, 2, false),
                ("getInt", "(I)I") => (true, false, 4, true),
                ("getInt", "()I") => (false, false, 4, true),
                ("getLong", "(I)J") => (true, false, 8, true),
                ("getLong", "()J") => (false, false, 8, true),
                ("putShort", "(IS)Ljava/nio/ByteBuffer;")
                | ("putChar", "(IC)Ljava/nio/ByteBuffer;") => (true, true, 2, false),
                ("putShort", "(S)Ljava/nio/ByteBuffer;")
                | ("putChar", "(C)Ljava/nio/ByteBuffer;") => (false, true, 2, false),
                ("putInt", "(II)Ljava/nio/ByteBuffer;") => (true, true, 4, false),
                ("putInt", "(I)Ljava/nio/ByteBuffer;") => (false, true, 4, false),
                ("putLong", "(IJ)Ljava/nio/ByteBuffer;") => (true, true, 8, false),
                ("putLong", "(J)Ljava/nio/ByteBuffer;") => (false, true, 8, false),
                _ => return false,
            };
        if width > 1 && layout.big_endian_offset.is_none() {
            return false;
        }
        let num_extra_args = usize::from(is_abs) + usize::from(is_put);
        let want_ty = if is_put {
            IrType::Ref
        } else if width == 8 {
            IrType::Long
        } else {
            IrType::Int
        };
        if arg_nodes.len() != 1 + num_extra_args || ty != want_ty {
            return false;
        }
        let recv_id = arg_nodes[0];
        let idx_id = is_abs.then(|| arg_nodes[1]);
        let val_id = is_put.then(|| arg_nodes[num_extra_args]);

        let slow_lbl = self.masm.new_label();
        let matched_lbl = self.masm.new_label();
        let access_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(recv_id, SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(
                TargetRegs::IP1,
                TargetRegs::IP1,
                u32::from(KIND_TAG_BYTE_MASK),
            );
        });
        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
        // `SCRATCH2` holds receiver header (`W(SCRATCH2) = class_id`).
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, 0);
        self.masm.tbz(SCRATCH2, compact_hdr_bit, slow_lbl);

        if allow_direct {
            self.masm.cmp_imm_w_any(SCRATCH2, layout.dbb_class_id as i32);
            self.masm.b_cond(Cond::EQ, matched_lbl);
            if !is_put && layout.dbb_r_class_id != 0 {
                self.masm
                    .cmp_imm_w_any(SCRATCH2, layout.dbb_r_class_id as i32);
                self.masm.b_cond(Cond::EQ, matched_lbl);
            }
        }
        if allow_heap {
            if let Some(hbb) = layout.heap {
                self.masm.cmp_imm_w_any(SCRATCH2, hbb.hbb_class_id as i32);
                self.masm.b_cond(Cond::EQ, matched_lbl);
                if !is_put && hbb.hbb_r_class_id != 0 {
                    self.masm
                        .cmp_imm_w_any(SCRATCH2, hbb.hbb_r_class_id as i32);
                    self.masm.b_cond(Cond::EQ, matched_lbl);
                }
            }
        }
        self.masm.b(slow_lbl);
        self.masm.bind(matched_lbl);

        // Decline FFM `MemorySegment`-backed buffers so session liveness checks run in Java.
        if let Some(seg_off) = layout.segment_offset {
            let seg_w = if layout.segment_is_narrow {
                GpMemWidth::W32U
            } else {
                GpMemWidth::X64
            };
            self.masm
                .ldr_gp(seg_w, TargetRegs::IP1, SCRATCH0, seg_off);
            self.masm.cbnz(TargetRegs::IP1, slow_lbl);
        }

        if is_put {
            let ro_w = if layout.is_read_only_is_byte {
                GpMemWidth::B8U
            } else {
                GpMemWidth::W32U
            };
            self.masm
                .ldr_gp(ro_w, TargetRegs::IP1, SCRATCH0, layout.is_read_only_offset);
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
        }

        // `SCRATCH1 = zero-extended index`, checked unsigned `< limit - (width - 1)`.
        if let Some(idx_node) = idx_id {
            self.load_value_into_gpr(idx_node, SCRATCH1);
            // Zero-extend low 32 bits (`uxtw`): negative 32-bit indices become `>= 0x8000_0000`
            // and fail the unsigned `< max_idx` check below!
            self.masm
                .emit_raw(|e| e.add_imm_w(SCRATCH1, SCRATCH1, 0, false));
        } else {
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                SCRATCH1,
                SCRATCH0,
                layout.position_offset,
            );
        }
        self.masm
            .ldr_gp(GpMemWidth::W32S, TargetRegs::IP1, SCRATCH0, layout.limit_offset);
        self.masm
            .cmp_imm_w_any(TargetRegs::IP1, i32::from(width));
        self.masm.b_cond(Cond::LT, slow_lbl);
        if width > 1 {
            self.masm.emit_raw(|e| {
                e.sub_imm_w(TargetRegs::IP1, TargetRegs::IP1, u16::from(width - 1), false);
            });
        }
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::HS, slow_lbl);

        // Preserve `recv` (`SCRATCH0`) in `FP_SCRATCH0` while resolving target byte pointer into `SCRATCH2`!
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH0));

        let heap_lbl = self.masm.new_label();
        if allow_direct && allow_heap {
            let is_direct_lbl = self.masm.new_label();
            self.masm.cmp_imm_w_any(SCRATCH2, layout.dbb_class_id as i32);
            self.masm.b_cond(Cond::EQ, is_direct_lbl);
            if !is_put && layout.dbb_r_class_id != 0 {
                self.masm
                    .cmp_imm_w_any(SCRATCH2, layout.dbb_r_class_id as i32);
                self.masm.b_cond(Cond::EQ, is_direct_lbl);
            }
            self.masm.b(heap_lbl);
            self.masm.bind(is_direct_lbl);
        }

        if allow_direct {
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, layout.address_offset);
            self.masm.cmp_imm64(SCRATCH2, 0);
            self.masm.b_cond(Cond::LE, slow_lbl);

            let untagged_lbl = self.masm.new_label();
            self.masm.tbz(SCRATCH2, 62, untagged_lbl);
            if let Some(table) = crate::ir_lower::scoped_arena_jit_table(self.direct_helpers) {
                let index_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_INDEX_BITS) - 1;
                let offset_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT) - 1;
                // `handle = addr + index` must remain within the same 1 GiB arena slot!
                self.masm.emit_raw(|e| {
                    e.add(TargetRegs::IP1, SCRATCH2, SCRATCH1);
                    e.eor(TargetRegs::IP0, TargetRegs::IP1, SCRATCH2);
                    e.lsr_imm(
                        TargetRegs::IP0,
                        TargetRegs::IP0,
                        crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT as u8,
                    );
                });
                self.masm.cbnz(TargetRegs::IP0, slow_lbl);
                self.masm.mov_rr(SCRATCH2, TargetRegs::IP1);

                // `SCRATCH0 = entry_ptr` (`recv` is safely in `FP_SCRATCH0`!).
                self.masm.emit_raw(|e| {
                    e.lsr_imm(
                        SCRATCH0,
                        SCRATCH2,
                        crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT as u8,
                    );
                    let _ = e.and_imm(SCRATCH0, SCRATCH0, index_mask);
                    e.lsl_imm(
                        SCRATCH0,
                        SCRATCH0,
                        crate::ir_lower::SCOPED_ARENA_ENTRY_SHIFT as u8,
                    );
                });
                self.masm.mov_imm64(TargetRegs::IP0, table);
                self.masm
                    .emit_raw(|e| e.add(SCRATCH0, SCRATCH0, TargetRegs::IP0));

                // Key check 1 (`LDAR` so `len`/`ptr` cannot hoist before `key1`): `(handle & !offset_mask) == [entry + KEY]`
                const _: () = assert!(crate::ir_lower::SCOPED_ARENA_KEY_OFFSET == 0);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(TargetRegs::IP0, SCRATCH2, !offset_mask);
                });
                self.masm
                    .acquire_load(OrderedWidth::X64, TargetRegs::IP1, SCRATCH0);
                self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
                self.masm.b_cond(Cond::NE, slow_lbl);

                // Bounds in block: `(handle & offset_mask) + width <= [entry + LEN]`
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(TargetRegs::IP0, SCRATCH2, offset_mask);
                    e.add_imm(TargetRegs::IP0, TargetRegs::IP0, u16::from(width), false);
                });
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP1,
                    SCRATCH0,
                    crate::ir_lower::SCOPED_ARENA_LEN_OFFSET as i32,
                );
                self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
                self.masm.b_cond(Cond::HI, slow_lbl);

                // Load `base_ptr = [entry + PTR]`, order before `key2` via `DMB ISHLD`, re-verify `[entry + KEY]`!
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP0,
                    SCRATCH0,
                    crate::ir_lower::SCOPED_ARENA_PTR_OFFSET as i32,
                );
                self.masm.load_load_fence();
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    SCRATCH0,
                    crate::ir_lower::SCOPED_ARENA_KEY_OFFSET as i32,
                );
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(TargetRegs::IP1, SCRATCH2, !offset_mask);
                });
                self.masm.cmp_rr(TargetRegs::IP1, SCRATCH0, false);
                self.masm.b_cond(Cond::NE, slow_lbl);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(TargetRegs::IP1, SCRATCH2, offset_mask);
                    e.add(SCRATCH2, TargetRegs::IP0, TargetRegs::IP1);
                    e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0);
                });
                self.masm.b(access_lbl);
            } else {
                self.masm.b(slow_lbl);
            }

            self.masm.bind(untagged_lbl);
            self.masm
                .emit_raw(|e| e.add(SCRATCH2, SCRATCH2, SCRATCH1));
            if allow_heap {
                self.masm.b(access_lbl);
            }
        }

        if allow_heap {
            self.masm.bind(heap_lbl);
            if let Some(hbb) = layout.heap {
                self.emit_zgc_unarmed_guard(slow_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, hbb.hb_offset);
                self.masm.cbz(SCRATCH2, slow_lbl);
                let byte_array_tags =
                    (ObjectKind::Array as i32) | ((ArrayElementType::Byte as i32) << 2);
                self.masm.ldr_gp(
                    GpMemWidth::B8U,
                    TargetRegs::IP1,
                    SCRATCH2,
                    KIND_TAGS_BYTE_OFFSET as i32,
                );
                self.masm.cmp_imm_w_any(TargetRegs::IP1, byte_array_tags);
                self.masm.b_cond(Cond::NE, slow_lbl);

                // `IP1 = array_offset` (`0 <= array_offset <= i32::MAX`).
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    SCRATCH0,
                    hbb.array_offset_offset,
                );
                self.masm.tbnz(TargetRegs::IP1, 31, slow_lbl);
                // 64-bit `eff_idx = array_offset + index` (`0 ..= 0xFFFF_FFFE`).
                self.masm
                    .emit_raw(|e| e.add(TargetRegs::IP1, TargetRegs::IP1, SCRATCH1));
                self.masm.ldr_gp(
                    GpMemWidth::W32S,
                    TargetRegs::IP0,
                    SCRATCH2,
                    hbb.array_length_offset,
                );
                // Save `eff_idx` in `SCRATCH0` (`recv` is in `FP_SCRATCH0`) across `cmp_imm_w_any`.
                self.masm.mov_rr(SCRATCH0, TargetRegs::IP1);
                self.masm
                    .cmp_imm_w_any(TargetRegs::IP0, i32::from(width));
                self.masm.b_cond(Cond::LT, slow_lbl);
                if width > 1 {
                    self.masm.emit_raw(|e| {
                        e.sub_imm_w(TargetRegs::IP0, TargetRegs::IP0, u16::from(width - 1), false);
                    });
                } else {
                    self.masm
                        .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP0, 0, false));
                }
                self.masm.cmp_rr(SCRATCH0, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::HS, slow_lbl);
                self.masm
                    .add_imm64(SCRATCH2, SCRATCH2, i64::from(hbb.array_data_offset));
                self.masm.emit_raw(|e| {
                    e.add(SCRATCH2, SCRATCH2, SCRATCH0);
                    e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0);
                });
            }
        }

        self.masm.bind(access_lbl);
        // All guards passed (`SCRATCH0 = recv`, `SCRATCH1 = index`, `SCRATCH2 = byte_ptr`).
        if !is_abs {
            self.masm.emit_raw(|e| {
                e.add_imm_w(SCRATCH1, SCRATCH1, u16::from(width), false);
            });
            self.masm
                .str_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, layout.position_offset);
        }

        if let Some(val_node) = val_id {
            self.load_value_into_gpr(val_node, SCRATCH1);
            if width > 1 {
                if let Some((be_off, be_is_byte)) = layout.big_endian_offset {
                    let le_lbl = self.masm.new_label();
                    let be_w = if be_is_byte {
                        GpMemWidth::B8U
                    } else {
                        GpMemWidth::W32U
                    };
                    self.masm
                        .ldr_gp(be_w, TargetRegs::IP1, SCRATCH0, be_off);
                    self.masm.cbz_w(TargetRegs::IP1, le_lbl);
                    match width {
                        2 => self.masm.bswap16_w(SCRATCH1, SCRATCH1),
                        4 => self.masm.bswap32_w(SCRATCH1, SCRATCH1),
                        _ => self.masm.bswap64(SCRATCH1, SCRATCH1),
                    }
                    self.masm.bind(le_lbl);
                }
            }
            let st_w = match width {
                1 => GpMemWidth::B8U,
                2 => GpMemWidth::H16U,
                4 => GpMemWidth::W32U,
                _ => GpMemWidth::X64,
            };
            self.masm.str_gp(st_w, SCRATCH1, SCRATCH2, 0);
            // `SCRATCH0` still holds `recv` (`this`), the return value of `put*`.
        } else if width == 1 {
            self.masm
                .ldr_gp(GpMemWidth::B8S, SCRATCH0, SCRATCH2, 0);
        } else if let Some((be_off, be_is_byte)) = layout.big_endian_offset {
            let le_lbl = self.masm.new_label();
            let be_w = if be_is_byte {
                GpMemWidth::B8U
            } else {
                GpMemWidth::W32U
            };
            self.masm
                .ldr_gp(be_w, SCRATCH1, SCRATCH0, be_off);
            let ld_w = match width {
                2 => GpMemWidth::H16U,
                4 => GpMemWidth::W32U,
                _ => GpMemWidth::X64,
            };
            self.masm.ldr_gp(ld_w, SCRATCH0, SCRATCH2, 0);
            self.masm.cbz_w(SCRATCH1, le_lbl);
            match width {
                2 => self.masm.bswap16_w(SCRATCH0, SCRATCH0),
                4 => self.masm.bswap32_w(SCRATCH0, SCRATCH0),
                _ => self.masm.bswap64(SCRATCH0, SCRATCH0),
            }
            self.masm.bind(le_lbl);
            if width == 2 && signed {
                self.masm.emit_raw(|e| e.sxth(SCRATCH0, SCRATCH0));
            } else if width == 4 {
                self.masm.sxtw(SCRATCH0, SCRATCH0);
            }
        }

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    // ── `java.util.concurrent.atomic.AtomicReferenceArray` (`get*` & `length`) ──
    fn try_emit_atomic_ref_array_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(ara) = crate::ir_lower::CompileStringLayoutScope::current()
            .or(self.graph.string_layout)
            .and_then(|l| l.direct_byte_buffer)
            .and_then(|d| d.atomic_ref_array)
        else {
            return false;
        };
        let (is_get, acquire) = match (info.method_name, info.descriptor) {
            ("get" | "getAcquire", "(I)Ljava/lang/Object;") => (true, true),
            ("getOpaque" | "getPlain", "(I)Ljava/lang/Object;") => (true, false),
            ("length", "()I") => (false, false),
            _ => return false,
        };
        let want_ty = if is_get { IrType::Ref } else { IrType::Int };
        if arg_nodes.len() != 1 + usize::from(is_get) || ty != want_ty {
            return false;
        }

        let slow_lbl = self.masm.new_label();
        self.emit_zgc_unarmed_guard(slow_lbl);
        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, ara.ara_class_id, slow_lbl);

        // `SCRATCH1 = backing Object[] array`.
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, ara.array_offset);
        self.masm.cbz(SCRATCH1, slow_lbl);
        let ref_array_tags =
            (ObjectKind::Array as i32) | ((ArrayElementType::Reference as i32) << 2);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH1,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.cmp_imm_w_any(TargetRegs::IP1, ref_array_tags);
        self.masm.b_cond(Cond::NE, slow_lbl);

        self.masm.ldr_gp(
            GpMemWidth::W32S,
            SCRATCH2,
            SCRATCH1,
            ara.array_length_offset,
        );
        self.masm.tbnz(SCRATCH2, 63, slow_lbl);
        if is_get {
            self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
            self.masm
                .emit_raw(|e| e.add_imm_w(SCRATCH0, SCRATCH0, 0, false));
            self.masm.cmp_rr(SCRATCH0, SCRATCH2, true);
            self.masm.b_cond(Cond::HS, slow_lbl);
            self.masm
                .add_imm64(SCRATCH1, SCRATCH1, i64::from(ara.array_data_offset));
            self.masm
                .emit_raw(|e| e.add_lsl(SCRATCH1, SCRATCH1, SCRATCH0, 3));
            if acquire {
                self.masm.emit_raw(|e| e.ldar(SCRATCH0, SCRATCH1));
            } else {
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH1, 0);
            }
        } else {
            self.masm.mov_rr(SCRATCH0, SCRATCH2);
        }
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    // ── `VarHandle.{get,set}` on `byte[]` views & `ByteArray*` / `ZipUtils` ──
    fn try_emit_byte_array_view_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        use crate::ir_lower::{byte_array_view_site_shape_parts, ByteArrayViewOp};

        if !crate::ir_thin_prefix_enabled() {
            return false;
        }
        let (op, vh_guard) = if info.invoke_kind == 3 {
            let Some(op) =
                byte_array_view_site_shape_parts(info.class_name, info.method_name, info.descriptor)
            else {
                return false;
            };
            (op, None)
        } else if info.invoke_kind == 0 && info.class_name == "java/lang/invoke/VarHandle" {
            let Some((wk, op)) = (match (info.method_name, info.descriptor) {
                ("get", "([BI)S") => Some((
                    crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_SHORTS,
                    ByteArrayViewOp {
                        width: 2,
                        is_put: false,
                        signed: true,
                        big_endian: false,
                    },
                )),
                ("get", "([BI)C") => Some((
                    crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_CHARS,
                    ByteArrayViewOp {
                        width: 2,
                        is_put: false,
                        signed: false,
                        big_endian: false,
                    },
                )),
                ("get", "([BI)I") => Some((
                    crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_INTS,
                    ByteArrayViewOp {
                        width: 4,
                        is_put: false,
                        signed: true,
                        big_endian: false,
                    },
                )),
                ("get", "([BI)J") => Some((
                    crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_LONGS,
                    ByteArrayViewOp {
                        width: 8,
                        is_put: false,
                        signed: true,
                        big_endian: false,
                    },
                )),
                ("set", "([BIS)V") => Some((
                    crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_SHORTS,
                    ByteArrayViewOp {
                        width: 2,
                        is_put: true,
                        signed: false,
                        big_endian: false,
                    },
                )),
                ("set", "([BIC)V") => Some((
                    crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_CHARS,
                    ByteArrayViewOp {
                        width: 2,
                        is_put: true,
                        signed: false,
                        big_endian: false,
                    },
                )),
                ("set", "([BII)V") => Some((
                    crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_INTS,
                    ByteArrayViewOp {
                        width: 4,
                        is_put: true,
                        signed: false,
                        big_endian: false,
                    },
                )),
                ("set", "([BIJ)V") => Some((
                    crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_LONGS,
                    ByteArrayViewOp {
                        width: 8,
                        is_put: true,
                        signed: false,
                        big_endian: false,
                    },
                )),
                _ => None,
            }) else {
                return false;
            };
            let Some(vh_cid) = self.direct_helpers.well_known_class_id_for(wk) else {
                return false;
            };
            let Some(be_disp_p1) = self
                .direct_helpers
                .well_known_class_id_for(crate::direct_helpers::WELL_KNOWN_VH_BYTE_ARRAY_BE_DISP)
            else {
                return false;
            };
            let Ok(be_disp) = u8::try_from(be_disp_p1.saturating_sub(1)) else {
                return false;
            };
            if be_disp > 127 {
                return false;
            }
            (op, Some((vh_cid, be_disp)))
        } else {
            return false;
        };

        let arg_base = usize::from(vh_guard.is_some());
        let want_args = arg_base + if op.is_put { 3 } else { 2 };
        let want_ty = if op.is_put {
            IrType::Void
        } else if op.width == 8 || (op.width == 4 && !op.signed) {
            IrType::Long
        } else {
            IrType::Int
        };
        if arg_nodes.len() != want_args || ty != want_ty {
            return false;
        }

        let slow_lbl = self.masm.new_label();
        self.emit_zgc_unarmed_guard(slow_lbl);

        // 1. Optional compact `VarHandleByteArrayAs*s$ArrayHandle` guard + `be` flag in `SCRATCH2`.
        if let Some((vh_cid, be_disp)) = vh_guard {
            self.emit_layout_epoch_branch_only(slow_lbl);
            self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
            self.emit_check_compact_exact_class(SCRATCH0, vh_cid, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::B8U, SCRATCH2, SCRATCH0, i32::from(be_disp));
        }

        // 2. Non-null `byte[]` check + runtime `Array/Byte` tag check!
        //    (Static `ByteArray*`/`ZipUtils` have verifier-typed `[B`; `VarHandle` polymorphic
        //    call sites ALSO pass `[B`, and checking `KIND_TAGS_BYTE_OFFSET` costs 2 instructions
        //    for 100% defense-in-depth!).
        self.load_value_into_gpr(arg_nodes[arg_base], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        let byte_array_tags = (ObjectKind::Array as i32) | ((ArrayElementType::Byte as i32) << 2);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.cmp_imm_w_any(TargetRegs::IP1, byte_array_tags);
        self.masm.b_cond(Cond::NE, slow_lbl);

        // 3. `off >= 0` & `(off as u32) <= (arr.length as u32) - width` (`arr.length >= width`)!
        self.load_value_into_gpr(arg_nodes[arg_base + 1], SCRATCH1);
        self.masm.tbnz(SCRATCH1, 31, slow_lbl);
        self.masm.emit_raw(|e| e.uxtw(SCRATCH1, SCRATCH1));
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            e.subs_imm_w(TargetRegs::IP0, TargetRegs::IP0, u16::from(op.width), false)
        });
        self.masm.b_cond(Cond::LO, slow_lbl);
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, true);
        self.masm.b_cond(Cond::HI, slow_lbl);

        // 4. `SCRATCH0 = &arr.data[off]`.
        self.masm
            .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.add_lsl(SCRATCH0, SCRATCH0, SCRATCH1, 0));

        // 5. Unaligned load or store with static or handle-driven endianness!
        if op.is_put {
            self.load_value_into_gpr(arg_nodes[arg_base + 2], SCRATCH1);
            if vh_guard.is_some() {
                let le_lbl = self.masm.new_label();
                self.masm.cbz_w(SCRATCH2, le_lbl);
                self.masm.emit_raw(|e| match op.width {
                    2 => e.rev16_w(SCRATCH1, SCRATCH1),
                    4 => e.rev_w(SCRATCH1, SCRATCH1),
                    _ => e.rev(SCRATCH1, SCRATCH1),
                });
                self.masm.bind(le_lbl);
            } else if op.big_endian {
                self.masm.emit_raw(|e| match op.width {
                    2 => e.rev16_w(SCRATCH1, SCRATCH1),
                    4 => e.rev_w(SCRATCH1, SCRATCH1),
                    _ => e.rev(SCRATCH1, SCRATCH1),
                });
            }
            let w = match op.width {
                2 => GpMemWidth::H16U,
                4 => GpMemWidth::W32U,
                _ => GpMemWidth::X64,
            };
            self.masm.str_gp(w, SCRATCH1, SCRATCH0, 0);
        } else {
            let w = match op.width {
                2 => GpMemWidth::H16U,
                4 => GpMemWidth::W32U,
                _ => GpMemWidth::X64,
            };
            self.masm.ldr_gp(w, SCRATCH1, SCRATCH0, 0);
            if vh_guard.is_some() {
                let le_lbl = self.masm.new_label();
                self.masm.cbz_w(SCRATCH2, le_lbl);
                self.masm.emit_raw(|e| match op.width {
                    2 => e.rev16_w(SCRATCH1, SCRATCH1),
                    4 => e.rev_w(SCRATCH1, SCRATCH1),
                    _ => e.rev(SCRATCH1, SCRATCH1),
                });
                self.masm.bind(le_lbl);
            } else if op.big_endian {
                self.masm.emit_raw(|e| match op.width {
                    2 => e.rev16_w(SCRATCH1, SCRATCH1),
                    4 => e.rev_w(SCRATCH1, SCRATCH1),
                    _ => e.rev(SCRATCH1, SCRATCH1),
                });
            }
            if op.signed {
                self.masm.emit_raw(|e| match op.width {
                    2 => e.sxth(SCRATCH1, SCRATCH1),
                    4 => e.sxtw(SCRATCH1, SCRATCH1),
                    _ => {}
                });
            }
        }

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH1, slow_lbl,
        )
    }

    fn resolve_int_tlab_layout(&self) -> Option<(u32, usize, i32, (*const u32, u32))> {
        let tlab_admitted = !cratonvm_types::jit_tlab_registration_required()
            && self.alloc.uses_thread_reg
            && self.helpers.tlab_cursor_offset_in_thread != self.helpers.tlab_end_offset_in_thread;
        if !tlab_admitted {
            return None;
        }
        let hm_int = crate::ir_collection_layouts_current()
            .and_then(|l| l.hash_map)
            .filter(|hm| hm.integer_class_id != 0 && hm.integer_value_compact_offset >= 8)
            .map(|hm| (hm.integer_class_id, hm.integer_value_compact_offset));
        let (cid, voff_opt) = if let Some((cid, voff)) = hm_int {
            (cid, Some(voff))
        } else {
            (self.direct_helpers.integer_class_id()?, None)
        };
        if !self.direct_helpers.class_is_initialized(cid)
            || !crate::ir_lower::spliced_new_post_init_is_noop(cid, 1)
        {
            return None;
        }
        let total = cratonvm_types::compact_tlab_total_size(cid, 1)?;
        let val_off = if let Some(vo) = voff_opt {
            vo
        } else {
            let (vo, storage) = cratonvm_types::compact_field_disp_storage(cid, 0)?;
            if storage.size_runtime() != 4 {
                return None;
            }
            vo as i32
        };
        if total < 16 || total % 8 != 0 || total > 64 {
            return None;
        }
        Some((cid, total, val_off, cratonvm_types::layout_replace_guard(cid)))
    }

    /// Materialize an elided `Integer.valueOf(int_id)` into `dst_reg` (`SCRATCH1` or `SCRATCH2`)
    /// using `IntegerCache` + inline TLAB bump, calling C helper only when TLAB is full!
    fn emit_materialize_elided_int_box(
        &mut self,
        nid: NodeId,
        int_id: NodeId,
        k_info_ptr: usize,
        scratch_slot_off: i32,
        node_pc: Option<usize>,
        dst_reg: Reg,
    ) {
        use crate::a64_masm::{CopyLoc, CopySrc};

        let helper_lbl = self.masm.new_label();
        let oob_lbl = self.masm.new_label();
        let box_done_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(helper_lbl);
        self.load_value_into_gpr(int_id, SCRATCH0);

        if let Some(cache_backing) = self.resolve_int_cache_backing() {
            self.emit_lookup_int_cache_box(
                cache_backing,
                SCRATCH0,
                dst_reg,
                oob_lbl,
                box_done_lbl,
                helper_lbl,
            );
        } else {
            self.masm.b(oob_lbl);
        }

        self.masm.bind(oob_lbl);
        if let Some((int_cid, total, val_off, (guard_addr, expected))) = self.resolve_int_tlab_layout()
        {
            self.emit_jvmti_alloc_unarmed_guard(helper_lbl);
            self.masm
                .mov_imm64(TargetRegs::IP0, guard_addr as usize as u64);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cmp_imm64(TargetRegs::IP1, i64::from(expected));
            self.masm.b_cond(Cond::NE, helper_lbl);

            let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
            let end_off = self.helpers.tlab_end_offset_in_thread as i32;
            self.masm.cbz(THREAD_REG, helper_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, 7);
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(SCRATCH2, SCRATCH2, !7u64);
            });
            self.masm.add_imm64(TargetRegs::IP1, SCRATCH2, total as i64);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
            self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::HI, helper_lbl);

            let hdr64 =
                u64::from(int_cid) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
            self.masm.mov_imm64(TargetRegs::IP0, hdr64);
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
            let mut off = 8usize;
            while off < total {
                self.masm
                    .str_gp(GpMemWidth::X64, XZR, SCRATCH2, off as i32);
                off += 8;
            }
            self.masm
                .str_gp(GpMemWidth::W32U, SCRATCH0, SCRATCH2, val_off);
            self.masm.store_store_fence();
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP1, THREAD_REG, cursor_off);
            if dst_reg != SCRATCH2 {
                self.masm.mov_rr(dst_reg, SCRATCH2);
            }
            self.masm.b(box_done_lbl);
        }

        self.masm.bind(helper_lbl);
        self.load_value_into_gpr(int_id, SCRATCH0);
        self.masm.sxtw(SCRATCH0, SCRATCH0);
        if self.direct_helpers.integer_value_of != 0 {
            self.emit_guarded_helper_call(
                nid,
                self.direct_helpers.integer_value_of,
                &[
                    CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                    CopySrc::Loc(CopyLoc::Gpr(SCRATCH0)),
                ],
                Some(dst_reg),
                node_pc,
                IrType::Ref,
                true,
            );
        } else {
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -scratch_slot_off);
            self.masm
                .sub_imm64(SCRATCH2, TargetRegs::FP, i64::from(scratch_slot_off));
            self.emit_guarded_helper_call(
                nid,
                self.helpers.invoke_dispatch,
                &[
                    CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                    CopySrc::Const64(k_info_ptr as i64),
                    CopySrc::Loc(CopyLoc::Gpr(SCRATCH2)),
                    CopySrc::Const64(1),
                ],
                Some(dst_reg),
                node_pc,
                IrType::Ref,
                true,
            );
        }
        self.masm.bind(box_done_lbl);
    }

    /// Dispatch a virtual/interface call whose materialized arguments `[0..num_args)` are
    /// already staged at `[FP - call_args_base_off ..]` and rooted via `staged_ref_call_arg_offs`,
    /// probing the inline MIC + 4-way PIC cache before touching any Rust helper!
    fn emit_staged_java_call(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        num_args: usize,
        node_pc: Option<usize>,
    ) {
        let slot0 = self.alloc.call_args_base_off;
        if let Some(pc) = node_pc {
            if let Some(&(mic_addr, pic_addr)) = self.ic_slots.get(&pc) {
                if mic_addr != 0
                    && num_args >= 1
                    && num_args + 1 <= 8
                    && self.helpers.invoke_virtual_mic != 0
                {
                    let ic_miss_lbl = self.masm.new_label();
                    let hit_entry_lbl = self.masm.new_label();
                    let no_ctx_lbl = self.masm.new_label();
                    let do_blr_lbl = self.masm.new_label();
                    let call_done_lbl = self.masm.new_label();

                    self.masm
                        .ldr_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -slot0);
                    self.emit_ic_probe_to_hit(
                        SCRATCH0,
                        mic_addr,
                        pic_addr,
                        hit_entry_lbl,
                        ic_miss_lbl,
                    );

                    self.masm.bind(hit_entry_lbl);
                    self.masm.tbz(SCRATCH2, 0, no_ctx_lbl);
                    self.masm.emit_raw(|e| {
                        let _ = e.and_imm(SCRATCH2, SCRATCH2, !1u64);
                    });
                    self.masm.ldr_gp(
                        GpMemWidth::X64,
                        Reg::X0,
                        TargetRegs::FP,
                        -self.alloc.context_slot_off,
                    );
                    for i in 0..num_args {
                        if let Some(r) = Reg::from_u8_gp((i + 1) as u8) {
                            self.masm.ldr_gp(
                                GpMemWidth::X64,
                                r,
                                TargetRegs::FP,
                                -(slot0 - (i as i32) * 8),
                            );
                        }
                    }
                    self.masm.b(do_blr_lbl);

                    self.masm.bind(no_ctx_lbl);
                    for i in 0..num_args {
                        if let Some(r) = Reg::from_u8_gp(i as u8) {
                            self.masm.ldr_gp(
                                GpMemWidth::X64,
                                r,
                                TargetRegs::FP,
                                -(slot0 - (i as i32) * 8),
                            );
                        }
                    }

                    self.masm.bind(do_blr_lbl);
                    self.emit_indirect_call_reg_with_oop_map(nid, SCRATCH2, true);
                    self.masm.mov_imm64(TargetRegs::IP0, i64::MIN as u64);
                    self.masm.cmp_rr(Reg::X0, TargetRegs::IP0, false);
                    self.masm.b_cond(Cond::NE, call_done_lbl);
                    if self.helpers.service_callee_deopt != 0 {
                        self.masm.ldr_gp(
                            GpMemWidth::X64,
                            Reg::X0,
                            TargetRegs::FP,
                            -self.alloc.context_slot_off,
                        );
                        self.masm.mov_imm64(Reg::X1, info_ptr as u64);
                        self.masm
                            .sub_imm64(Reg::X2, TargetRegs::FP, i64::from(slot0));
                        self.masm.mov_imm64(Reg::X3, num_args as u64);
                        self.emit_unconditional_call_with_oop_map(
                            nid,
                            self.helpers.service_callee_deopt,
                            true,
                        );
                    }
                    self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);
                    self.masm.b(call_done_lbl);

                    self.masm.bind(ic_miss_lbl);
                    self.masm.ldr_gp(
                        GpMemWidth::X64,
                        Reg::X0,
                        TargetRegs::FP,
                        -self.alloc.context_slot_off,
                    );
                    self.masm.mov_imm64(Reg::X1, info_ptr as u64);
                    self.masm
                        .sub_imm64(Reg::X2, TargetRegs::FP, i64::from(slot0));
                    self.masm.mov_imm64(Reg::X3, num_args as u64);
                    self.masm.mov_imm64(Reg::X4, mic_addr as u64);
                    self.masm.mov_imm64(Reg::X5, pic_addr as u64);
                    self.emit_unconditional_call_with_oop_map(
                        nid,
                        self.helpers.invoke_virtual_mic,
                        true,
                    );
                    self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);

                    self.masm.bind(call_done_lbl);
                    self.clear_staged_ref_call_args();
                    self.store_call_return(nid, ty);
                    return;
                }
            }
        }

        self.masm.ldr_gp(
            GpMemWidth::X64,
            Reg::X0,
            TargetRegs::FP,
            -self.alloc.context_slot_off,
        );
        self.masm.mov_imm64(Reg::X1, info_ptr as u64);
        self.masm
            .sub_imm64(Reg::X2, TargetRegs::FP, i64::from(slot0));
        self.masm.mov_imm64(Reg::X3, num_args as u64);
        self.emit_unconditional_call_with_oop_map(nid, self.helpers.invoke_dispatch, true);
        self.clear_staged_ref_call_args();
        self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);
        self.store_call_return(nid, ty);
    }

    // ── 13. Array `.clone()` (`[Z`..`[D`, `[L...;`, `[[...;`) inline TLAB bump + copy ──
    fn try_emit_array_clone_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if cratonvm_types::jit_tlab_registration_required()
            || !self.alloc.uses_thread_reg
            || self.helpers.tlab_cursor_offset_in_thread == self.helpers.tlab_end_offset_in_thread
        {
            return false;
        }
        let elem = if let Some(tag) = cratonvm_types::primitive_array_kind_tags_byte(info.class_name)
        {
            let Some(e) = cratonvm_types::array_element_type_from_tag(tag >> 2) else {
                return false;
            };
            e
        } else if info.class_name.starts_with("[L") || info.class_name.starts_with("[[") {
            ArrayElementType::Reference
        } else {
            return false;
        };
        let elem_bytes = cratonvm_types::element_byte_size(elem);
        let log2: u8 = match elem_bytes {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => return false,
        };
        let is_ref = elem == ArrayElementType::Reference;
        let g1_geom = if is_ref {
            crate::ir_g1_edge_filter::g1_edge_filter_geom(self.direct_helpers)
        } else {
            None
        };
        if is_ref && g1_geom.is_none() && self.helpers.ref_store_post_gate == 0 {
            return false;
        }

        let kind_tag = (ObjectKind::Array as u8) | ((elem as u8) << 2);
        let max_len = (32_768usize - ARRAY_DATA_OFFSET) >> log2;
        let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
        let end_off = self.helpers.tlab_end_offset_in_thread as i32;

        let slow_lbl = self.masm.new_label();
        let copy_loop_lbl = self.masm.new_label();
        let copy_tail_lbl = self.masm.new_label();
        let copy_done_lbl = self.masm.new_label();

        if is_ref {
            self.emit_zgc_unarmed_guard(slow_lbl);
            if g1_geom.is_none() {
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_post_gate as u64);
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
            }
        }
        self.emit_jvmti_alloc_unarmed_guard(slow_lbl);

        // `SCRATCH0 = src`; screen non-null, exact `KIND_TAGS`, and `0 <= len <= max_len`.
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .cmp_imm_w_any(TargetRegs::IP0, i32::from(kind_tag));
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            SCRATCH1,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_imm_w_any(SCRATCH1, max_len as i32);
        self.masm.b_cond(Cond::HI, slow_lbl);

        // Bump TLAB: `SCRATCH2 = dst`, `IP1 = new_top`.
        self.masm.cbz(THREAD_REG, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);
        self.masm.add_imm64(SCRATCH2, SCRATCH2, 7);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(SCRATCH2, SCRATCH2, !7u64);
        });
        if log2 == 0 {
            self.masm.mov_rr(TargetRegs::IP1, SCRATCH1);
        } else {
            self.masm
                .emit_raw(|e| e.lsl_imm(TargetRegs::IP1, SCRATCH1, log2));
        }
        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 7);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(TargetRegs::IP1, TargetRegs::IP1, !7u64);
        });
        self.masm
            .add_imm64(TargetRegs::IP1, TargetRegs::IP1, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP1, SCRATCH2, TargetRegs::IP1));
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::HI, slow_lbl);

        if let Some(g) = g1_geom {
            // Confirm `dst` resides in the current thread's Eden TLAB region so no Old->Young
            // remembered-set card or SATB pre-barrier can ever be owed on the fresh copy!
            self.masm.emit_raw(|e| {
                e.sub_imm(TargetRegs::IP0, TargetRegs::IP0, 8, false);
                e.eor(TargetRegs::IP0, TargetRegs::IP0, SCRATCH2);
                e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, g.region_shift);
            });
            self.masm.cbnz(TargetRegs::IP0, slow_lbl);
        }

        // Save `new_top` (`IP1`) in `FP_SCRATCH0` (`D30`) while copying header + 8-byte words!
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP1));

        // Copy `class_word` (`[src + 0]`), fresh unlocked `mark_word`, `length`, and `hash = 0`.
        self.masm.ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH0, 0);
        self.masm.str_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, 0);
        let mark = ObjectHeader::new(ClassId::new(0), ObjectKind::Array, elem, 0, 0)
            .mark_word
            .load(std::sync::atomic::Ordering::Relaxed);
        self.masm.mov_imm32(TargetRegs::IP0, mark as i32);
        self.masm.str_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH2,
            MARK_WORD_OFFSET as i32,
        );
        self.masm.str_gp(
            GpMemWidth::W32U,
            SCRATCH1,
            SCRATCH2,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm
            .str_gp(GpMemWidth::W32U, XZR, SCRATCH2, IDENTITY_HASH_OFFSET as i32);

        // Copy rounded 8-byte words `[src + 16 ..)` -> `[dst + 16 .. new_top)`!
        // `SCRATCH0 = src_cur`, `SCRATCH1 = dst_cur`, `IP1 = new_top` (`SCRATCH2 = dst` preserved!).
        self.masm
            .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
        self.masm
            .add_imm64(SCRATCH1, SCRATCH2, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH0));

        self.masm.bind(copy_loop_lbl);
        self.masm.add_imm64(TargetRegs::IP0, SCRATCH1, 16);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::HI, copy_tail_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 8);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 8);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 16);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 16);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(TargetRegs::IP1, FP_SCRATCH0));
        self.masm.b(copy_loop_lbl);

        self.masm.bind(copy_tail_lbl);
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::HS, copy_done_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);

        self.masm.bind(copy_done_lbl);
        self.masm.store_store_fence();
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP1, THREAD_REG, cursor_off);

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 14. Constant-`VarHandle` instance-field access (`Get`, `Set`, `CAS`, `GetAndAdd`) ──
    pub(super) fn emit_vh_subtype_check(
        &mut self,
        cid_reg: Reg,
        target_cid: u32,
        disp: crate::ir_lower::VhSubtypeDisplay,
        tmp_reg: Reg,
        slow_lbl: MasmLabel,
    ) {
        self.masm.mov_imm64(TargetRegs::IP1, disp.cell as u64);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP1, 0);
        self.masm.cbz(TargetRegs::IP1, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, tmp_reg, TargetRegs::IP1, 0);
        self.masm.cmp_rr(cid_reg, tmp_reg, false);
        self.masm.b_cond(Cond::HS, slow_lbl);
        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 8);
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP1, TargetRegs::IP1, cid_reg));
        self.masm.cbz(TargetRegs::IP1, slow_lbl);

        if disp.interface {
            let loop_lbl = self.masm.new_label();
            let found_lbl = self.masm.new_label();
            self.masm
                .ldr_gp(GpMemWidth::W32U, cid_reg, TargetRegs::IP1, 0);
            self.masm
                .emit_raw(|e| e.add_lsl(TargetRegs::IP1, TargetRegs::IP1, cid_reg, 2));
            self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 4);
            self.masm
                .ldr_gp(GpMemWidth::W32U, cid_reg, TargetRegs::IP1, 0);
            self.masm.bind(loop_lbl);
            self.masm.cbz_w(cid_reg, slow_lbl);
            self.masm
                .emit_raw(|e| e.ldr_w_reg_lsl2(tmp_reg, TargetRegs::IP1, cid_reg));
            self.masm.cmp_imm_w_any(tmp_reg, target_cid as i32);
            self.masm.b_cond(Cond::EQ, found_lbl);
            self.masm
                .emit_raw(|e| e.sub_imm_w(cid_reg, cid_reg, 1, false));
            self.masm.b(loop_lbl);
            self.masm.bind(found_lbl);
        } else {
            self.masm
                .ldr_gp(GpMemWidth::W32U, tmp_reg, TargetRegs::IP1, 0);
            self.masm.cmp_imm_w_any(tmp_reg, disp.depth as i32);
            self.masm.b_cond(Cond::LS, slow_lbl);
            let off = (4 + 4 * disp.depth) as i32;
            self.masm
                .ldr_gp(GpMemWidth::W32U, tmp_reg, TargetRegs::IP1, off);
            self.masm.cmp_imm_w_any(tmp_reg, target_cid as i32);
            self.masm.b_cond(Cond::NE, slow_lbl);
        }
    }

    fn emit_vh_ref_value_check(
        &mut self,
        val_reg: Reg,
        check: crate::ir_lower::VhRefValueCheck,
        tmp_reg: Reg,
        slow_lbl: MasmLabel,
    ) {
        use crate::ir_lower::VhRefValueCheck;
        match check {
            VhRefValueCheck::Admitted => {}
            VhRefValueCheck::NullOnly => {
                self.masm.cbnz(val_reg, slow_lbl);
            }
            VhRefValueCheck::ExactClass(cid) => {
                let ok_lbl = self.masm.new_label();
                self.masm.cbz(val_reg, ok_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::B8U,
                    TargetRegs::IP1,
                    val_reg,
                    KIND_TAGS_BYTE_OFFSET as i32,
                );
                self.masm.emit_raw(|e| {
                    let _ =
                        e.ands_imm_w(XZR, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
                });
                self.masm.b_cond(Cond::NE, slow_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, val_reg, 0);
                self.masm.cmp_imm_w_any(TargetRegs::IP0, cid as i32);
                self.masm.b_cond(Cond::NE, slow_lbl);
                self.masm.bind(ok_lbl);
            }
            VhRefValueCheck::Subtype(cid, disp) => {
                let ok_lbl = self.masm.new_label();
                self.masm.cbz(val_reg, ok_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::B8U,
                    TargetRegs::IP1,
                    val_reg,
                    KIND_TAGS_BYTE_OFFSET as i32,
                );
                self.masm.emit_raw(|e| {
                    let _ =
                        e.ands_imm_w(XZR, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
                });
                self.masm.b_cond(Cond::NE, slow_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, val_reg, 0);
                self.masm.cmp_imm_w_any(TargetRegs::IP0, cid as i32);
                self.masm.b_cond(Cond::EQ, ok_lbl);
                self.emit_vh_subtype_check(TargetRegs::IP0, cid, disp, tmp_reg, slow_lbl);
                self.masm.bind(ok_lbl);
            }
        }
    }

    fn try_emit_vh_const_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        use crate::direct_helpers::UnsafeRmwOp;
        use crate::ir_lower::{VhConstOp, VhG1Gates, VhStoreBarriers};

        if !matches!(info.invoke_kind, 0 | 1) || !crate::ir_lower::vh_const_inline_enabled() {
            return false;
        }
        let Some(shape) = crate::ir_lower::vh_const_site_shape(info.method_name, info.descriptor)
        else {
            return false;
        };
        if arg_nodes.len() != 2 + shape.values.len() {
            return false;
        }
        let want_ty = match shape.ret {
            b'V' => IrType::Void,
            b'J' => IrType::Long,
            b'L' | b'[' => IrType::Ref,
            _ => IrType::Int,
        };
        if ty != want_ty {
            return false;
        }
        if !matches!(
            shape.op,
            VhConstOp::Get
                | VhConstOp::Set { .. }
                | VhConstOp::Rmw(UnsafeRmwOp::Cas | UnsafeRmwOp::GetAndAdd)
        ) {
            return false;
        }
        let Some((static_class, static_field)) =
            crate::ir_lower::vh_const_handle_static_field(self.graph, arg_nodes[0])
        else {
            return false;
        };
        let Some(plan) =
            crate::ir_lower::vh_const_plan(self.direct_helpers, static_class, static_field)
        else {
            return false;
        };
        let ref_facts = if plan.kind == b'L' {
            let Some(f) = crate::ir_lower::vh_const_ref_facts(
                self.direct_helpers,
                static_class,
                static_field,
            ) else {
                return false;
            };
            Some(f)
        } else {
            None
        };

        let g1_geom = if plan.kind == b'L'
            && shape.op != VhConstOp::Get
            && self.helpers.ref_store_pre_gate != 0
            && self.helpers.g1_post_write_barrier != 0
        {
            crate::ir_g1_edge_filter::g1_edge_filter_geom(self.direct_helpers)
        } else {
            None
        };
        let store = if g1_geom.is_some() {
            VhStoreBarriers::G1(VhG1Gates {
                pre: self.helpers.ref_store_pre_gate,
                table: self.helpers.g1_barrier_addr,
                post_call: true,
            })
        } else {
            let gates = crate::x64::ref_store_gates_of(self.helpers);
            VhStoreBarriers::Gates(gates, crate::x64::ref_store_post_skip_mask_of(self.helpers))
        };

        let ret_caller = if matches!(shape.ret, b'L' | b'[')
            && shape.ret_desc != "Ljava/lang/Object;"
        {
            crate::ir_lower::vh_const_ret_proof_caller(
                self.direct_helpers,
                info.declaring_class_id,
                plan.receiver_class_id,
            )
        } else {
            info.declaring_class_id
        };
        let Some(core) = crate::ir_lower::vh_const_core_cast_return(
            self.direct_helpers,
            &shape,
            plan,
            ref_facts.as_ref(),
            info.declaring_class_id,
            ret_caller,
            store,
            0,
        ) else {
            return false;
        };
        if core.kind == b'L'
            && shape.op != VhConstOp::Get
            && g1_geom.is_none()
            && core.gates.is_none()
        {
            return false;
        }

        let slow_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        if core.kind == b'L' {
            self.emit_zgc_unarmed_guard(slow_lbl);
        }

        // 1. Null-check `VarHandle` receiver (`arg_nodes[0]`).
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);

        // 2. Screen coordinate receiver (`arg_nodes[1]` -> `SCRATCH0`): non-null, compact, plain object,
        //    and exact `core.class_id` (or subtype via `core.receiver_display`)!
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH0,
            GC_FLAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.ands_imm_w(XZR, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH0, 0);
        self.masm.cmp_imm_w_any(TargetRegs::IP0, core.class_id as i32);
        if let Some(disp) = core.receiver_display {
            let recv_ok = self.masm.new_label();
            self.masm.b_cond(Cond::EQ, recv_ok);
            self.emit_vh_subtype_check(TargetRegs::IP0, core.class_id, disp, SCRATCH2, slow_lbl);
            self.masm.bind(recv_ok);
        } else {
            self.masm.b_cond(Cond::NE, slow_lbl);
        }

        // 3. Screen reference value operands (`expected` / `value`) and write barriers BEFORE mutation!
        if core.kind == b'L' && shape.op != VhConstOp::Get {
            if shape.has_expected() {
                self.load_value_into_gpr(arg_nodes[2], SCRATCH1);
                self.emit_vh_ref_value_check(SCRATCH1, core.expected_check, SCRATCH2, slow_lbl);
                self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                self.emit_vh_ref_value_check(SCRATCH1, core.value_check, SCRATCH2, slow_lbl);
            } else {
                self.load_value_into_gpr(arg_nodes[2], SCRATCH1);
                self.emit_vh_ref_value_check(SCRATCH1, core.value_check, SCRATCH2, slow_lbl);
            }

            let pre_gate = if g1_geom.is_some() {
                self.helpers.ref_store_pre_gate
            } else if let Some(gates) = core.gates {
                gates.pre
            } else {
                return false;
            };
            self.masm.mov_imm64(TargetRegs::IP0, pre_gate as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

            if g1_geom.is_none() {
                if let Some(gates) = core.gates {
                    self.masm.mov_imm64(TargetRegs::IP0, gates.post as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
                }
            }
        }

        // 4. Perform the field access at `[SCRATCH0 + core.disp]`.
        match shape.op {
            VhConstOp::Get => {
                let acquire = matches!(info.method_name, "getAcquire" | "getVolatile");
                if acquire {
                    self.masm
                        .add_imm64(SCRATCH0, SCRATCH0, i64::from(core.disp));
                    match core.kind {
                        b'I' => self.masm.load_acquire(GpMemWidth::W32S, SCRATCH2, SCRATCH0),
                        _ => self.masm.load_acquire(GpMemWidth::X64, SCRATCH2, SCRATCH0),
                    }
                } else {
                    match core.kind {
                        b'I' => self
                            .masm
                            .ldr_gp(GpMemWidth::W32S, SCRATCH2, SCRATCH0, core.disp),
                        _ => self
                            .masm
                            .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, core.disp),
                    }
                }
                if core.kind == b'L' {
                    self.emit_vh_ref_value_check(SCRATCH2, core.result_check, SCRATCH1, slow_lbl);
                }
            }
            VhConstOp::Set { volatile } => {
                self.load_value_into_gpr(arg_nodes[2], SCRATCH1);
                let release = volatile || info.method_name == "setRelease";
                if release {
                    self.masm
                        .add_imm64(SCRATCH2, SCRATCH0, i64::from(core.disp));
                    match core.kind {
                        b'I' => self.masm.store_release(GpMemWidth::W32U, SCRATCH1, SCRATCH2),
                        _ => self.masm.store_release(GpMemWidth::X64, SCRATCH1, SCRATCH2),
                    }
                    if volatile {
                        self.masm.full_fence();
                    }
                } else {
                    match core.kind {
                        b'I' => self
                            .masm
                            .str_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, core.disp),
                        _ => self
                            .masm
                            .str_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, core.disp),
                    }
                }
                if let (b'L', Some(g1)) = (core.kind, g1_geom) {
                    self.emit_g1_post_barrier_regs(
                        nid, SCRATCH0, SCRATCH1, &g1, None, node_pc, commit_lbl,
                    );
                }
            }
            VhConstOp::Rmw(UnsafeRmwOp::Cas) => {
                self.masm
                    .add_imm64(SCRATCH0, SCRATCH0, i64::from(core.disp));
                self.load_value_into_gpr(arg_nodes[2], SCRATCH1);
                self.load_value_into_gpr(arg_nodes[3], SCRATCH2);
                if core.kind == b'I' {
                    self.masm
                        .cas32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                } else {
                    self.masm
                        .cas64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                }
                if let (b'L', Some(g1)) = (core.kind, g1_geom) {
                    self.masm.cbz_w(SCRATCH2, commit_lbl);
                    self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.emit_g1_post_barrier_regs(
                        nid,
                        SCRATCH0,
                        SCRATCH1,
                        &g1,
                        Some(SCRATCH2),
                        node_pc,
                        commit_lbl,
                    );
                }
            }
            VhConstOp::Rmw(UnsafeRmwOp::GetAndAdd) => {
                self.masm
                    .add_imm64(SCRATCH0, SCRATCH0, i64::from(core.disp));
                self.load_value_into_gpr(arg_nodes[2], SCRATCH1);
                if core.kind == b'I' {
                    self.masm.fetch_add32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                } else {
                    self.masm.fetch_add64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                }
            }
            _ => return false,
        }

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 15. `Unsafe` reference-array & compact-field `get` / `put` / `compareAndSetReference` ──
    fn try_emit_unsafe_ref_array_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        use crate::direct_helpers::{
            unsafe_accessor_inline_enabled, unsafe_field_arm_words, unsafe_ref_cas_field_arm_words,
            UNSAFE_REF_FIELD_CELL_BASE, UNSAFE_REF_VOLATILE_GET_GATE_BIT,
            UNSAFE_REF_VOLATILE_PUT_GATE_BIT,
        };
        use crate::unsafe_ref_array_arm::{
            unsafe_ref_array_arm_admitted, REF_ARRAY_KIND_TAGS_BYTE, UNSAFE_REF_ARRAY_CAS_GATE_BIT,
            UNSAFE_REF_ARRAY_GET_GATE_BIT, UNSAFE_REF_ARRAY_OFFSET_LIMIT,
        };

        let is_get = matches!(
            info.method_name,
            "getReference"
                | "getReferenceVolatile"
                | "getReferenceAcquire"
                | "getReferenceOpaque"
                | "getObject"
                | "getObjectVolatile"
        ) && info.descriptor == "(Ljava/lang/Object;J)Ljava/lang/Object;"
            && arg_nodes.len() == 3
            && ty == IrType::Ref;

        let is_put = matches!(
            info.method_name,
            "putReference"
                | "putReferenceVolatile"
                | "putReferenceRelease"
                | "putReferenceOpaque"
                | "putObject"
                | "putObjectVolatile"
        ) && info.descriptor == "(Ljava/lang/Object;JLjava/lang/Object;)V"
            && arg_nodes.len() == 4
            && ty == IrType::Void;

        let is_cas = matches!(
            info.method_name,
            "compareAndSetReference"
                | "weakCompareAndSetReference"
                | "weakCompareAndSetReferencePlain"
                | "weakCompareAndSetReferenceAcquire"
                | "weakCompareAndSetReferenceRelease"
                | "compareAndSwapObject"
        ) && info.descriptor
            == "(Ljava/lang/Object;JLjava/lang/Object;Ljava/lang/Object;)Z"
            && arg_nodes.len() == 5
            && ty == IrType::Int;

        if !is_get && !is_put && !is_cas {
            return false;
        }
        let array_admitted = if is_get {
            unsafe_ref_array_arm_admitted(self.direct_helpers, UNSAFE_REF_ARRAY_GET_GATE_BIT)
        } else if is_cas {
            unsafe_ref_array_arm_admitted(self.direct_helpers, UNSAFE_REF_ARRAY_CAS_GATE_BIT)
        } else {
            !crate::x64::narrow_oops_block_inline_fields()
                && unsafe_accessor_inline_enabled()
                && (self.direct_helpers.unsafe_inline_admitted
                    & (1usize << UNSAFE_REF_VOLATILE_PUT_GATE_BIT))
                    != 0
        };

        let field_arm = if info.class_name != "jdk/internal/misc/Unsafe"
            || crate::x64::narrow_oops_block_inline_fields()
            || !unsafe_accessor_inline_enabled()
        {
            None
        } else if is_cas {
            unsafe_ref_cas_field_arm_words(self.direct_helpers)
        } else if is_get {
            ((self.direct_helpers.unsafe_inline_admitted
                & (1usize << UNSAFE_REF_VOLATILE_GET_GATE_BIT))
                != 0)
                .then(|| unsafe_field_arm_words(self.direct_helpers))
                .flatten()
        } else {
            ((self.direct_helpers.unsafe_inline_admitted
                & (1usize << UNSAFE_REF_VOLATILE_PUT_GATE_BIT))
                != 0)
                .then(|| unsafe_field_arm_words(self.direct_helpers))
                .flatten()
        };

        if !array_admitted && field_arm.is_none() {
            return false;
        }

        let is_write = is_put || is_cas;
        let g1_geom = if is_write
            && self.helpers.ref_store_pre_gate != 0
            && self.helpers.g1_post_write_barrier != 0
        {
            crate::ir_g1_edge_filter::g1_edge_filter_geom(self.direct_helpers)
        } else {
            None
        };
        if is_write
            && g1_geom.is_none()
            && (self.helpers.ref_store_pre_gate == 0 || self.helpers.ref_store_post_gate == 0)
        {
            return false;
        }

        let slow_lbl = self.masm.new_label();
        let field_lbl = self.masm.new_label();
        let addr_ready_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        if is_write {
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
            if g1_geom.is_none() {
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_post_gate as u64);
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
            }
        }

        // Screen `Unsafe` receiver (`arg_nodes[0]`) and `base` (`arg_nodes[1]`), load `offset` (`arg_nodes[2]`).
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.load_value_into_gpr(arg_nodes[2], SCRATCH1);

        if array_admitted {
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP0,
                SCRATCH0,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            self.masm
                .cmp_imm_w_any(TargetRegs::IP0, i32::from(REF_ARRAY_KIND_TAGS_BYTE));
            self.masm
                .b_cond(Cond::NE, if field_arm.is_some() { field_lbl } else { slow_lbl });

            // Array screen: `16 <= offset < 0x2000_0000`, `(offset - 16) % 8 == 0`, `(offset - 16) < len * 8`.
            self.masm.cmp_imm64(SCRATCH1, ARRAY_DATA_OFFSET as i64);
            self.masm.b_cond(Cond::LT, slow_lbl);
            self.masm
                .mov_imm32(TargetRegs::IP0, UNSAFE_REF_ARRAY_OFFSET_LIMIT);
            self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::GE, slow_lbl);
            self.masm
                .sub_imm64(TargetRegs::IP1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
            self.masm.emit_raw(|e| {
                let _ = e.ands_imm(XZR, TargetRegs::IP1, 7);
            });
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                TargetRegs::IP0,
                SCRATCH0,
                ARRAY_LENGTH_OFFSET as i32,
            );
            self.masm
                .emit_raw(|e| e.lsl_imm(TargetRegs::IP0, TargetRegs::IP0, 3));
            self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::HS, slow_lbl);
            if field_arm.is_some() {
                self.masm.b(addr_ready_lbl);
            }
        }

        if let Some((cells, epoch_addr)) = field_arm {
            self.masm.bind(field_lbl);
            self.emit_unsafe_field_cell_screen(
                cells,
                epoch_addr,
                8,
                UNSAFE_REF_FIELD_CELL_BASE,
                slow_lbl,
            );
        }

        // `SCRATCH0 = base + disp`.
        self.masm.bind(addr_ready_lbl);
        self.masm
            .emit_raw(|e| e.add(SCRATCH0, SCRATCH0, SCRATCH1));

        if is_get {
            if matches!(
                info.method_name,
                "getReference" | "getObject" | "getReferenceOpaque"
            ) {
                self.masm.ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, 0);
            } else {
                self.masm.load_acquire(GpMemWidth::X64, SCRATCH2, SCRATCH0);
            }
        } else if is_put {
            self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
            if matches!(
                info.method_name,
                "putReference" | "putObject" | "putReferenceOpaque"
            ) {
                self.masm.str_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, 0);
            } else {
                self.masm
                    .store_release(GpMemWidth::X64, SCRATCH1, SCRATCH0);
                if matches!(info.method_name, "putReferenceVolatile" | "putObjectVolatile") {
                    self.masm.full_fence();
                }
            }
            if let Some(g1) = g1_geom {
                self.masm.cbz(SCRATCH1, commit_lbl);
                self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
                self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                self.emit_g1_post_barrier_regs(
                    nid,
                    SCRATCH0,
                    SCRATCH1,
                    &g1,
                    None,
                    node_pc,
                    commit_lbl,
                );
            }
        } else {
            self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
            self.load_value_into_gpr(arg_nodes[4], SCRATCH2);
            self.masm
                .cas64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
            if let Some(g1) = g1_geom {
                self.masm.cbz_w(SCRATCH2, commit_lbl);
                self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
                self.load_value_into_gpr(arg_nodes[4], SCRATCH1);
                self.emit_g1_post_barrier_regs(
                    nid,
                    SCRATCH0,
                    SCRATCH1,
                    &g1,
                    Some(SCRATCH2),
                    node_pc,
                    commit_lbl,
                );
            }
        }

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 15b. `Unsafe` primitive-array & compact-field accessors and atomic RMW ──
    fn try_emit_unsafe_prim_or_rmw_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        use crate::direct_helpers::{
            unsafe_accessor_inline_enabled, unsafe_field_arm_words, unsafe_inline_access_site,
            unsafe_inline_rmw_site, unsafe_volatile_field_arm_words, UnsafeRmwOp,
        };

        if info.class_name != "jdk/internal/misc/Unsafe"
            || !unsafe_accessor_inline_enabled()
            || !crate::ir_thin_prefix_enabled()
        {
            return false;
        }

        if let Some(rmw) = unsafe_inline_rmw_site(info.class_name, info.method_name, info.descriptor)
        {
            if !matches!(
                rmw.op,
                UnsafeRmwOp::Cas | UnsafeRmwOp::Cae | UnsafeRmwOp::GetAndAdd | UnsafeRmwOp::GetAndSet
            ) || !rmw.admitted(self.direct_helpers.unsafe_inline_admitted)
                || arg_nodes.len() != 1 + rmw.num_params()
            {
                return false;
            }
            let want_ty = if rmw.ret_type() == b'J' {
                IrType::Long
            } else {
                IrType::Int
            };
            if ty != want_ty {
                return false;
            }
            let field_arm = unsafe_field_arm_words(self.direct_helpers);
            let slow_lbl = self.masm.new_label();
            let field_lbl = self.masm.new_label();
            let addr_ready_lbl = self.masm.new_label();

            self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.load_value_into_gpr(arg_nodes[2], SCRATCH1);

            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP0,
                SCRATCH0,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            self.masm.emit_raw(|e| {
                let _ = e.and_imm_w(
                    TargetRegs::IP1,
                    TargetRegs::IP0,
                    u32::from(KIND_TAG_BYTE_MASK),
                );
            });
            self.masm
                .cmp_imm_w_any(TargetRegs::IP1, i32::from(ObjectKind::Array as u8));
            self.masm
                .b_cond(Cond::NE, if field_arm.is_some() { field_lbl } else { slow_lbl });

            self.emit_unsafe_prim_array_screen(rmw.width, true, slow_lbl);
            if field_arm.is_some() {
                self.masm.b(addr_ready_lbl);
            }
            if let Some((cells, epoch_addr)) = field_arm {
                self.masm.bind(field_lbl);
                self.emit_unsafe_field_cell_screen(cells, epoch_addr, rmw.width, 8, slow_lbl);
            }

            self.masm.bind(addr_ready_lbl);
            self.masm
                .emit_raw(|e| e.add(SCRATCH0, SCRATCH0, SCRATCH1));

            match (rmw.op, rmw.width == 8) {
                (UnsafeRmwOp::Cas, false) => {
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.load_value_into_gpr(arg_nodes[4], SCRATCH2);
                    self.masm
                        .cas32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                }
                (UnsafeRmwOp::Cas, true) => {
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.load_value_into_gpr(arg_nodes[4], SCRATCH2);
                    self.masm
                        .cas64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                }
                (UnsafeRmwOp::Cae, false) => {
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.load_value_into_gpr(arg_nodes[4], SCRATCH2);
                    self.masm
                        .cas32_exchange_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                }
                (UnsafeRmwOp::Cae, true) => {
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.load_value_into_gpr(arg_nodes[4], SCRATCH2);
                    self.masm
                        .cas64_exchange_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                }
                (UnsafeRmwOp::GetAndAdd, false) => {
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.masm
                        .fetch_add32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                }
                (UnsafeRmwOp::GetAndAdd, true) => {
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.masm
                        .fetch_add64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                }
                (UnsafeRmwOp::GetAndSet, false) => {
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.masm.swap32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                }
                (UnsafeRmwOp::GetAndSet, true) => {
                    self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                    self.masm.swap64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                }
                _ => return false,
            }
            return self.finish_prefix_with_fallback(
                nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
            );
        }

        let Some(access) =
            unsafe_inline_access_site(info.class_name, info.method_name, info.descriptor)
        else {
            return false;
        };
        if !access.admitted(self.direct_helpers.unsafe_inline_admitted)
            || access.big_endian_operand
            || access.is_fp()
            || arg_nodes.len() != 1 + access.num_params()
            || (access.unaligned
                && node_pc.is_some_and(|pc| {
                    self.spliced_ranges
                        .iter()
                        .any(|&(lo, hi, _)| pc >= lo && pc < hi)
                }))
        {
            return false;
        }
        let want_ty = if access.is_put {
            IrType::Void
        } else if access.width == 8 {
            IrType::Long
        } else {
            IrType::Int
        };
        if ty != want_ty {
            return false;
        }

        let field_arm = unsafe_volatile_field_arm_words(self.direct_helpers, access);
        let slow_lbl = self.masm.new_label();
        let field_lbl = self.masm.new_label();
        let addr_ready_lbl = self.masm.new_label();

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.load_value_into_gpr(arg_nodes[2], SCRATCH1);

        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(
                TargetRegs::IP1,
                TargetRegs::IP0,
                u32::from(KIND_TAG_BYTE_MASK),
            );
        });
        self.masm
            .cmp_imm_w_any(TargetRegs::IP1, i32::from(ObjectKind::Array as u8));
        self.masm
            .b_cond(Cond::NE, if field_arm.is_some() { field_lbl } else { slow_lbl });

        self.emit_unsafe_prim_array_screen(access.width, access.volatile, slow_lbl);
        if field_arm.is_some() {
            self.masm.b(addr_ready_lbl);
        }
        if let Some((cells, epoch_addr)) = field_arm {
            self.masm.bind(field_lbl);
            self.emit_unsafe_field_cell_screen(cells, epoch_addr, access.width, 8, slow_lbl);
        }

        self.masm.bind(addr_ready_lbl);
        self.masm
            .emit_raw(|e| e.add(SCRATCH0, SCRATCH0, SCRATCH1));

        let is_opaque = info.method_name.ends_with("Opaque");
        if access.is_put {
            self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
            if access.value_kind == b'Z' {
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm_w(SCRATCH1, SCRATCH1, 1);
                });
            }
            let mw = match access.width {
                1 => GpMemWidth::B8U,
                2 => GpMemWidth::H16U,
                4 => GpMemWidth::W32U,
                _ => GpMemWidth::X64,
            };
            if access.volatile && !is_opaque {
                self.masm.store_release(mw, SCRATCH1, SCRATCH0);
                if !access.ordered_store {
                    self.masm.full_fence();
                }
            } else {
                self.masm.str_gp(mw, SCRATCH1, SCRATCH0, 0);
            }
        } else {
            let mw = match (access.width, access.signed) {
                (1, true) => GpMemWidth::B8S,
                (1, false) => GpMemWidth::B8U,
                (2, true) => GpMemWidth::H16S,
                (2, false) => GpMemWidth::H16U,
                (4, _) => GpMemWidth::W32S,
                _ => GpMemWidth::X64,
            };
            if access.volatile && !is_opaque {
                self.masm.load_acquire(mw, SCRATCH2, SCRATCH0);
            } else {
                self.masm.ldr_gp(mw, SCRATCH2, SCRATCH0, 0);
            }
            if access.value_kind == b'Z' {
                self.masm.cmp_imm_w_any(SCRATCH2, 0);
                self.masm.emit_raw(|e| e.cset(SCRATCH2, Cond::NE));
            }
        }

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    /// Screen a non-null `base` (`SCRATCH0`) whose `KIND_TAGS` byte is in `IP0` (`Array` kind)
    /// and `offset` (`SCRATCH1`) against primitive-array bounds (`0x11..=0x2D`) and optional
    /// natural alignment, leaving `SCRATCH0 = base` and `SCRATCH1 = offset`.
    fn emit_unsafe_prim_array_screen(
        &mut self,
        width: u8,
        aligned_only: bool,
        slow_lbl: MasmLabel,
    ) {
        self.masm.cmp_imm_w_any(TargetRegs::IP0, 0x11);
        self.masm.b_cond(Cond::LO, slow_lbl);
        self.masm.cmp_imm_w_any(TargetRegs::IP0, 0x2D);
        self.masm.b_cond(Cond::HI, slow_lbl);

        self.masm.emit_raw(|e| {
            e.lsr_imm_w(TargetRegs::IP0, TargetRegs::IP0, 2);
            let _ = e.and_imm_w(TargetRegs::IP0, TargetRegs::IP0, 3);
        });
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP1,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm
            .emit_raw(|e| e.lsl(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0));

        self.masm.cmp_imm64(SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm.b_cond(Cond::LT, slow_lbl);
        if !crate::direct_helpers::unsafe_array_before_synthetic_enabled() {
            self.masm.mov_imm32(TargetRegs::IP0, 0x2000_0000);
            self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::HS, slow_lbl);
        }
        if aligned_only && width > 1 {
            self.masm.emit_raw(|e| {
                let _ = e.ands_imm(XZR, SCRATCH1, u64::from(width - 1));
            });
            self.masm.b_cond(Cond::NE, slow_lbl);
        }
        self.masm
            .sub_imm64(TargetRegs::IP0, SCRATCH1, ARRAY_DATA_OFFSET as i64);
        self.masm
            .add_imm64(TargetRegs::IP0, TargetRegs::IP0, i64::from(width));
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::HI, slow_lbl);
    }

    /// Screen a non-null `base` (`SCRATCH0`) and `offset` (`SCRATCH1`) against this VM's
    /// two-way `Unsafe` compact instance-field cell table (`cells_tagged`, `epoch_addr`),
    /// leaving `SCRATCH0 = base` and `SCRATCH1 = disp` (`1..=65535`) on hit, or branching
    /// to `slow_lbl` on miss.
    fn emit_unsafe_field_cell_screen(
        &mut self,
        cells_tagged: usize,
        epoch_addr: usize,
        width: u8,
        cell_base: i32,
        slow_lbl: MasmLabel,
    ) {
        use crate::direct_helpers::{
            unsafe_field_cell_two_way_enabled, UNSAFE_FIELD_CELLS_BYTE_OFFSETS_TAG,
            UNSAFE_FIELD_CELL_COUNT, UNSAFE_FIELD_CELL_HASH2, UNSAFE_FIELD_CELL_MAX_SLOT,
        };

        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.ands_imm(XZR, TargetRegs::IP0, u64::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            GC_FLAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .tbz(TargetRegs::IP0, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);

        let byte_offsets = (cells_tagged & UNSAFE_FIELD_CELLS_BYTE_OFFSETS_TAG) != 0;
        let cells_addr = cells_tagged & !UNSAFE_FIELD_CELLS_BYTE_OFFSETS_TAG;
        if byte_offsets {
            self.masm.sub_imm64(SCRATCH1, SCRATCH1, 16);
            self.masm.emit_raw(|e| {
                let _ = e.ands_imm(XZR, SCRATCH1, 7);
            });
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm.emit_raw(|e| e.lsr_imm(SCRATCH1, SCRATCH1, 3));
        }

        self.masm
            .mov_imm32(TargetRegs::IP0, UNSAFE_FIELD_CELL_MAX_SLOT as i32);
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::HI, slow_lbl);

        self.masm.mov_imm64(TargetRegs::IP0, cells_addr as u64);
        self.masm.mov_imm64(TargetRegs::IP1, epoch_addr as u64);
        self.masm
            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP1, 0);
        self.masm.read_ic_guard_acquire(SCRATCH2, TargetRegs::IP0);
        self.masm.cmp_rr(TargetRegs::IP1, SCRATCH2, true);
        self.masm.b_cond(Cond::NE, slow_lbl);

        self.masm.emit_raw(|e| {
            e.lsl_imm_w(SCRATCH1, SCRATCH1, 1);
            if width == 8 {
                let _ = e.orr_imm_w(SCRATCH1, SCRATCH1, 1);
            }
        });
        self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH0, 0);

        // Compute `idx1 = (cid ^ key) & (COUNT - 1)` in `IP1` and `expected_hi48 = (cid << 16) | key` in `SCRATCH2`.
        self.masm.emit_raw(|e| {
            e.eor_w(TargetRegs::IP1, SCRATCH2, SCRATCH1);
            let _ = e.and_imm_w(
                TargetRegs::IP1,
                TargetRegs::IP1,
                (UNSAFE_FIELD_CELL_COUNT - 1) as u32,
            );
            e.lsl_imm(SCRATCH2, SCRATCH2, 16);
            e.orr(SCRATCH2, SCRATCH2, SCRATCH1);
        });

        let table_base = (cells_addr as isize).wrapping_add(cell_base as isize) as u64;
        self.masm.mov_imm64(TargetRegs::IP0, table_base);
        self.masm.emit_raw(|e| {
            e.lsl_imm(TargetRegs::IP1, TargetRegs::IP1, 3);
            e.add(TargetRegs::IP1, TargetRegs::IP0, TargetRegs::IP1);
        });
        self.masm
            .load_acquire(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP1);

        let two_way = unsafe_field_cell_two_way_enabled();
        let way2_lbl = if two_way {
            self.masm.new_label()
        } else {
            slow_lbl
        };
        let hit_lbl = self.masm.new_label();

        self.masm
            .emit_raw(|e| e.lsr_imm(SCRATCH1, TargetRegs::IP1, 16));
        self.masm.cmp_rr(SCRATCH1, SCRATCH2, false);
        self.masm.b_cond(Cond::NE, way2_lbl);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(SCRATCH1, TargetRegs::IP1, 0xFFFF);
        });
        self.masm.cbnz(SCRATCH1, hit_lbl);
        if !two_way {
            self.masm.b(slow_lbl);
        } else {
            self.masm.bind(way2_lbl);
            self.masm.emit_raw(|e| e.lsr_imm(TargetRegs::IP1, SCRATCH2, 16));
            self.masm
                .mov_imm32(SCRATCH1, UNSAFE_FIELD_CELL_HASH2 as i32);
            self.masm.emit_raw(|e| {
                e.mul_w(TargetRegs::IP1, TargetRegs::IP1, SCRATCH1);
                e.lsr_imm_w(TargetRegs::IP1, TargetRegs::IP1, 24);
                e.eor_w(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2);
                let _ = e.and_imm_w(
                    TargetRegs::IP1,
                    TargetRegs::IP1,
                    (UNSAFE_FIELD_CELL_COUNT - 1) as u32,
                );
                e.lsl_imm(TargetRegs::IP1, TargetRegs::IP1, 3);
                e.add(TargetRegs::IP1, TargetRegs::IP0, TargetRegs::IP1);
            });
            self.masm
                .load_acquire(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP1);
            self.masm
                .emit_raw(|e| e.lsr_imm(SCRATCH1, TargetRegs::IP1, 16));
            self.masm.cmp_rr(SCRATCH1, SCRATCH2, false);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(SCRATCH1, TargetRegs::IP1, 0xFFFF);
            });
            self.masm.cbz(SCRATCH1, slow_lbl);
        }
        self.masm.bind(hit_lbl);
    }

    // ── 16. `Integer.compare(II)I` & `Long.compare(JJ)I` 3-way signed comparison ──
    fn try_emit_prim_compare_prefix(
        &mut self,
        nid: NodeId,
        arg_nodes: &[NodeId],
        is_int32: bool,
    ) -> bool {
        let ra = self.gpr_for_read(arg_nodes[0], SCRATCH0);
        let rb = self.gpr_for_read(arg_nodes[1], SCRATCH1);
        let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
        self.masm.cmp_rr(ra, rb, is_int32);
        self.masm.emit_raw(|e| {
            e.cset(SCRATCH2, Cond::GT);
            e.csinv(dst, SCRATCH2, XZR, Cond::GE);
        });
        self.finish_gpr_write(nid, dst);
        crate::ir_evidence::note_call_prefix();
        true
    }

    // ── 17. `Integer.compareTo` / `Comparable.compareTo` (`Integer`, `Long`, Latin-1 `String`) ──
    fn try_emit_integer_compare_to_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let int_opt = self
            .direct_helpers
            .integer_class_id()
            .or_else(|| {
                crate::ir_collection_layouts_current()
                    .and_then(|l| l.hash_map)
                    .map(|hm| hm.integer_class_id)
                    .filter(|&c| c != 0)
            })
            .and_then(|cid| {
                cratonvm_types::compact_field_disp_storage(cid, 0)
                    .filter(|(_, s)| s.size_runtime() == 4)
                    .map(|(off, _)| (cid, off as i32))
            });
        let poly_cmp = info.class_name == "java/lang/Comparable";
        let long_opt = if poly_cmp {
            self.resolve_long_compact_value_off()
        } else {
            None
        };
        let str_opt = if poly_cmp {
            crate::ir_lower::CompileStringLayoutScope::current()
                .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        } else {
            None
        };
        if int_opt.is_none() && long_opt.is_none() && str_opt.is_none() {
            return false;
        }
        let slow_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;

        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm.tbz(TargetRegs::IP0, compact_hdr_bit, slow_lbl);

        if let Some((int_cid, val_off)) = int_opt {
            let next_arm = self.masm.new_label();
            self.masm.cmp_imm_w_any(TargetRegs::IP0, int_cid as i32);
            self.masm.b_cond(Cond::NE, next_arm);
            self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
            self.emit_check_compact_exact_class(SCRATCH1, int_cid, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32S, TargetRegs::IP0, SCRATCH0, val_off);
            self.masm
                .ldr_gp(GpMemWidth::W32S, TargetRegs::IP1, SCRATCH1, val_off);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
            self.masm.emit_raw(|e| {
                e.cset(SCRATCH2, Cond::GT);
                e.csinv(SCRATCH2, SCRATCH2, XZR, Cond::GE);
            });
            self.masm.b(commit_lbl);
            self.masm.bind(next_arm);
        }

        if let Some((long_cid, l_off)) = long_opt {
            let next_arm = self.masm.new_label();
            self.masm.cmp_imm_w_any(TargetRegs::IP0, long_cid as i32);
            self.masm.b_cond(Cond::NE, next_arm);
            self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
            self.emit_check_compact_exact_class(SCRATCH1, long_cid, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, l_off);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, l_off);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.emit_raw(|e| {
                e.cset(SCRATCH2, Cond::GT);
                e.csinv(SCRATCH2, SCRATCH2, XZR, Cond::GE);
            });
            self.masm.b(commit_lbl);
            self.masm.bind(next_arm);
        }

        if let Some(sl) = str_opt {
            self.masm
                .cmp_imm_w_any(TargetRegs::IP0, sl.string_class_id as i32);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.emit_string_compare_to_body(arg_nodes[1], &sl, slow_lbl, commit_lbl);
        } else {
            self.masm.b(slow_lbl);
        }

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 17. `Thread.currentThread()` / `Thread.currentCarrierThread()` ──
    fn try_emit_current_thread_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if !self.alloc.uses_thread_reg || !crate::ir_thin_prefix_enabled() {
            return false;
        }
        if info.method_name == "currentCarrierThread"
            && (!crate::direct_helpers::carrier_thread_direct_enabled()
                || self.direct_helpers.thread_current_carrier_thread == 0)
        {
            return false;
        }
        let Ok(off) = i32::try_from(self.direct_helpers.thread_java_obj_offset) else {
            return false;
        };
        if off <= 0 {
            return false;
        }
        let slow_lbl = self.masm.new_label();
        self.emit_zgc_unarmed_guard(slow_lbl);
        self.masm.cbz(THREAD_REG, slow_lbl);
        if info.method_name == "currentCarrierThread"
            && self.direct_helpers.vthread_state_offset >= 4
        {
            let carrier_off = (self.direct_helpers.vthread_state_offset as i32) - 4;
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, THREAD_REG, carrier_off);
            self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
        }
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH0, THREAD_REG, off);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    // ── 18. `Unsafe.fullFence` / `loadFence` / `storeFence` ──
    fn try_emit_unsafe_fence_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if info.descriptor != "()V"
            || arg_nodes.len() != 1
            || ty != IrType::Void
            || !matches!(info.method_name, "fullFence" | "loadFence" | "storeFence")
        {
            return false;
        }
        let slow_lbl = self.masm.new_label();
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        match info.method_name {
            "loadFence" => self.masm.load_load_fence(),
            "storeFence" => self.masm.release_fence(),
            _ => self.masm.full_fence(),
        }
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH0, slow_lbl,
        )
    }

    // ── 19. Plain compact `Object.clone()` (`super.clone()` & inherited virtual `clone()`) ──
    fn try_emit_object_clone_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let query_fn = self.direct_helpers.object_clone_served_class;
        let ctx = self.direct_helpers.static_base_resolver_ctx;
        if query_fn == 0 || ctx == 0 || !self.alloc.uses_thread_reg {
            return false;
        }
        let Ok(cursor_off) = i32::try_from(self.helpers.tlab_cursor_offset_in_thread) else {
            return false;
        };
        let Ok(end_off) = i32::try_from(self.helpers.tlab_end_offset_in_thread) else {
            return false;
        };
        if cursor_off == end_off
            || narrow_oops_enabled()
            || cratonvm_types::jit_tlab_registration_required()
            || self.helpers.ref_store_pre_gate == 0
        {
            return false;
        }
        let g1_geom = crate::ir_g1_edge_filter::g1_edge_filter_geom(self.direct_helpers);
        if g1_geom.is_none() && self.helpers.ref_store_post_gate == 0 {
            return false;
        }
        // SAFETY: `object_clone_served_class` has `extern "C" fn(i64, i64) -> i64` ABI;
        // `class_id == -2` returns the per-VM `ObjectCloneInlineCells` base address (or 0).
        let f: unsafe extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(query_fn) };
        // SAFETY: `f` is the valid `object_clone_served_class` query callback with `ctx` as VM context.
        let cells_base = unsafe { f(ctx as i64, -2) } as usize;
        if cells_base == 0 {
            return false;
        }

        let slow_lbl = self.masm.new_label();
        let copy_loop_lbl = self.masm.new_label();
        let copy_tail_lbl = self.masm.new_label();
        let copy_done_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        self.emit_jvmti_alloc_unarmed_guard(slow_lbl);

        // Concurrent marking / post-barrier screen on non-G1 heaps.
        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
        if g1_geom.is_none() {
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_post_gate as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
        }

        // Verify cell table's layout epoch matches `layout_replace_epoch_guard()`.
        let (epoch_ptr, _) = cratonvm_types::layout_replace_epoch_guard();
        if !epoch_ptr.is_null() {
            self.masm
                .mov_imm64(TargetRegs::IP0, epoch_ptr as usize as u64);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, TargetRegs::IP0, 0);
            self.masm.mov_imm64(TargetRegs::IP1, cells_base as u64);
            self.masm
                .read_ic_guard_acquire(SCRATCH1, TargetRegs::IP1);
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH1, true);
            self.masm.b_cond(Cond::NE, slow_lbl);
        }

        // Verify receiver is a non-null compact `ObjectKind::Object` with non-zero `class_id`.
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.ands_imm(XZR, TargetRegs::IP0, u64::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            GC_FLAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .tbz(TargetRegs::IP0, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
        self.masm.cbz_w(SCRATCH1, slow_lbl);

        // Probe `cells_base + 8 + ((cid & 255) << 3)` with acquire ordering (`LDAR`).
        self.masm
            .mov_imm64(TargetRegs::IP0, (cells_base + 8) as u64);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(TargetRegs::IP1, SCRATCH1, 255);
            e.lsl_imm(TargetRegs::IP1, TargetRegs::IP1, 3);
            e.add(TargetRegs::IP1, TargetRegs::IP0, TargetRegs::IP1);
        });
        self.masm
            .load_acquire(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP1);
        self.masm.cmp_rr(TargetRegs::IP1, SCRATCH1, true);
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.tbz(TargetRegs::IP1, 48, slow_lbl);
        if info.invoke_kind == 0 {
            self.masm.tbz(TargetRegs::IP1, 49, slow_lbl);
        }
        self.masm.emit_raw(|e| {
            e.lsr_imm(TargetRegs::IP1, TargetRegs::IP1, 32);
            let _ = e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, 0xFFFF);
        });
        self.masm.cmp_imm_w_any(TargetRegs::IP1, 8);
        self.masm.b_cond(Cond::LO, slow_lbl);

        // Bump Eden TLAB: `SCRATCH2 = dst`, `IP1 = new_top = dst + total_size`.
        self.masm.cbz(THREAD_REG, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);
        self.masm.add_imm64(SCRATCH2, SCRATCH2, 7);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(SCRATCH2, SCRATCH2, !7u64);
            e.add(TargetRegs::IP1, SCRATCH2, TargetRegs::IP1);
        });
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::HI, slow_lbl);

        if let Some(g) = g1_geom {
            self.masm.emit_raw(|e| {
                e.sub_imm(TargetRegs::IP0, TargetRegs::IP0, 8, false);
                e.eor(TargetRegs::IP0, TargetRegs::IP0, SCRATCH2);
                e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, g.region_shift);
            });
            self.masm.cbnz(TargetRegs::IP0, slow_lbl);
        }

        // Write fresh unlocked compact 64-bit header (`class_id | ((GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56)`).
        let hdr_hi16 = u16::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 8;
        self.masm
            .emit_raw(|e| e.movk(SCRATCH1, hdr_hi16, 48));
        self.masm
            .str_gp(GpMemWidth::X64, SCRATCH1, SCRATCH2, 0);

        // Copy compact payload `[src + 8 ..)` -> `[dst + 8 .. new_top)` in 16B + 8B tail!
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 8);
        self.masm.add_imm64(SCRATCH1, SCRATCH2, 8);

        self.masm.bind(copy_loop_lbl);
        self.masm.add_imm64(TargetRegs::IP0, SCRATCH1, 16);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::HI, copy_tail_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 8);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 8);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 16);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 16);
        self.masm.b(copy_loop_lbl);

        self.masm.bind(copy_tail_lbl);
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::HS, copy_done_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);

        self.masm.bind(copy_done_lbl);
        self.masm.store_store_fence();
        self.masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP1, THREAD_REG, cursor_off);

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn resolve_long_compact_value_off(&self) -> Option<(u32, i32)> {
        let cid = crate::ir_lower::ir_long_class_id(self.direct_helpers).filter(|&id| id != 0)?;
        let (off, _) = cratonvm_types::compact_field_disp_storage(cid, 0)
            .filter(|&(off, s)| off >= 8 && off % 8 == 0 && s.size_runtime() == 8)?;
        i32::try_from(off).ok().map(|o| (cid, o))
    }

    /// Look up `obj_reg`'s `java/lang/Class` mirror from `table` (`getclass_mirror_words`)
    /// into `dst_reg` (covering plain classes, lambda proxies, 1-D/multi-D reference arrays,
    /// and 1-D primitive arrays), or branch to `slow_lbl` if unpublished/unknown.
    /// Requires `obj_reg != dst_reg` and `obj_reg != SCRATCH1` and `dst_reg != SCRATCH1`.
    fn emit_getclass_mirror_lookup(
        &mut self,
        obj_reg: Reg,
        dst_reg: Reg,
        table: usize,
        slow_lbl: MasmLabel,
    ) {
        let array_lbl = self.masm.new_label();
        let prim_arr_lbl = self.masm.new_label();
        let lambda_lbl = self.masm.new_label();
        let loaded_lbl = self.masm.new_label();

        self.masm.cbz(obj_reg, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            SCRATCH1,
            obj_reg,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.ands_imm_w(XZR, SCRATCH1, u32::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.b_cond(Cond::NE, array_lbl);

        // Plain object: class band (`< cap`) or lambda band (`LAMBDA_BASE_ID .. +LAMBDA_CAPACITY`).
        self.masm
            .ldr_gp(GpMemWidth::W32U, SCRATCH1, obj_reg, 0);
        self.masm.mov_imm64(dst_reg, table as u64);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, dst_reg, 0);
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::HS, lambda_lbl);

        self.masm.add_imm64(dst_reg, dst_reg, 8);
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(dst_reg, dst_reg, SCRATCH1));
        self.masm.b(loaded_lbl);

        self.masm.bind(lambda_lbl);
        self.masm.mov_imm32(
            TargetRegs::IP1,
            crate::ir_lower::GETCLASS_WORDS_LAMBDA_BASE_ID as i32,
        );
        self.masm
            .emit_raw(|e| e.sub_w(SCRATCH1, SCRATCH1, TargetRegs::IP1));
        self.masm.cmp_imm_w_any(
            SCRATCH1,
            crate::ir_lower::GETCLASS_WORDS_LAMBDA_CAPACITY as i32,
        );
        self.masm.b_cond(Cond::HS, slow_lbl);
        self.masm.add_imm64(
            dst_reg,
            dst_reg,
            (8 * (1 + crate::ir_lower::GETCLASS_WORDS_CLASS_CAPACITY)) as i64,
        );
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(dst_reg, dst_reg, SCRATCH1));
        self.masm.b(loaded_lbl);

        // Array receiver: reference-array band (`0x01`) or 1-D primitive-array band (`0x11..=0x2D`).
        self.masm.bind(array_lbl);
        if crate::ir_lower::getclass_ref_array_words_enabled() {
            let ref_tag = (ObjectKind::Array as u8) | ((ArrayElementType::Reference as u8) << 2);
            self.masm.cmp_imm_w_any(SCRATCH1, i32::from(ref_tag));
            self.masm.b_cond(Cond::NE, prim_arr_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, SCRATCH1, obj_reg, 0);
            self.masm.cmp_imm_w_any(
                SCRATCH1,
                crate::ir_lower::GETCLASS_WORDS_REF_ARRAY_CAPACITY as i32,
            );
            self.masm.b_cond(Cond::HS, slow_lbl);
            self.masm.mov_imm64(
                dst_reg,
                (table + 8 * crate::ir_lower::GETCLASS_WORDS_REF_ARRAY_BASE) as u64,
            );
            self.masm
                .emit_raw(|e| e.ldr_x_reg_lsl3(dst_reg, dst_reg, SCRATCH1));
            self.masm.b(loaded_lbl);
        }

        self.masm.bind(prim_arr_lbl);
        if crate::ir_lower::getclass_prim_array_words_enabled() {
            const LO: u32 = ((ObjectKind::Array as u8)
                | ((ArrayElementType::Boolean as u8) << 2)) as u32;
            const SPAN: u32 =
                ((ArrayElementType::Long as u32) - (ArrayElementType::Boolean as u32)) << 2;
            self.masm.emit_raw(|e| {
                e.sub_imm_w(SCRATCH1, SCRATCH1, LO as u16, false);
                let _ = e.ands_imm_w(XZR, SCRATCH1, !SPAN);
            });
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm
                .emit_raw(|e| e.lsr_imm_w(SCRATCH1, SCRATCH1, 2));
            self.masm.mov_imm64(
                dst_reg,
                (table + 8 * crate::ir_lower::GETCLASS_WORDS_PRIM_ARRAY_BASE) as u64,
            );
            self.masm
                .emit_raw(|e| e.ldr_x_reg_lsl3(dst_reg, dst_reg, SCRATCH1));
        } else {
            self.masm.b(slow_lbl);
        }

        self.masm.bind(loaded_lbl);
        self.masm.cbz(dst_reg, slow_lbl);
    }

    // ── 20. `Object.getClass()` (`DirectHelperTable::getclass_mirror_words`) ──
    fn try_emit_object_get_class_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let table = self.direct_helpers.getclass_mirror_words;
        if table == 0 || !crate::getclass_inline_enabled() || !crate::ir_thin_prefix_enabled() {
            return false;
        }
        let slow_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_getclass_mirror_lookup(SCRATCH0, SCRATCH2, table, slow_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 21. `Long.valueOf(long)`, `Long.longValue()`, `Long.hashCode()`, `Long.equals`, `Long.compareTo` ──
    fn try_emit_long_value_of_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if crate::box_unbox_intrinsic_disabled() {
            return false;
        }
        let cache_base = crate::ir_lower::ir_long_cache_slots(self.direct_helpers);
        let alloc_plan = (|| -> Option<(u32, usize, i32, (*const u32, u32))> {
            if cratonvm_types::jit_tlab_registration_required()
                || !self.alloc.uses_thread_reg
                || self.helpers.tlab_cursor_offset_in_thread == self.helpers.tlab_end_offset_in_thread
            {
                return None;
            }
            let (cid, val_off) = self.resolve_long_compact_value_off()?;
            if !self.direct_helpers.class_is_initialized(cid)
                || !crate::ir_lower::spliced_new_post_init_is_noop(cid, 1)
            {
                return None;
            }
            let total = cratonvm_types::compact_tlab_total_size(cid, 1)?;
            if !(16..=64).contains(&total)
                || total % 8 != 0
                || (val_off as usize).saturating_add(8) > total
            {
                return None;
            }
            Some((cid, total, val_off, cratonvm_types::layout_replace_guard(cid)))
        })();
        if cache_base.is_none() && alloc_plan.is_none() {
            return false;
        }

        let slow_lbl = self.masm.new_label();
        let oob_lbl = self.masm.new_label();
        let hit_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);

        if let Some(base) = cache_base {
            self.masm.add_imm64(TargetRegs::IP0, SCRATCH0, 128);
            self.masm.cmp_imm64(TargetRegs::IP0, 256);
            self.masm.b_cond(Cond::HS, oob_lbl);
            self.masm.mov_imm64(TargetRegs::IP1, base);
            self.masm
                .emit_raw(|e| e.ldr_x_reg_lsl3(SCRATCH2, TargetRegs::IP1, TargetRegs::IP0));
            self.masm.cbz(SCRATCH2, slow_lbl);
            self.masm.b(hit_lbl);
        }

        self.masm.bind(oob_lbl);
        if let Some((cid, total, val_off, (guard_addr, guard_exp))) = alloc_plan {
            if cache_base.is_none() {
                self.masm.add_imm64(TargetRegs::IP0, SCRATCH0, 128);
                self.masm.cmp_imm64(TargetRegs::IP0, 256);
                self.masm.b_cond(Cond::LO, slow_lbl);
            }
            self.emit_jvmti_alloc_unarmed_guard(slow_lbl);
            self.emit_layout_epoch_guard(slow_lbl);
            let epoch_covers = !cratonvm_types::layout_replace_epoch_guard().0.is_null();
            if (!epoch_covers || guard_exp != 0) && !guard_addr.is_null() {
                self.masm.mov_imm64(TargetRegs::IP0, guard_addr as u64);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cmp_imm_w_any(TargetRegs::IP1, guard_exp as i32);
                self.masm.b_cond(Cond::NE, slow_lbl);
            }

            let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
            let end_off = self.helpers.tlab_end_offset_in_thread as i32;
            self.masm.cbz(THREAD_REG, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, 7);
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(SCRATCH2, SCRATCH2, !7u64);
            });
            self.masm
                .add_imm64(TargetRegs::IP1, SCRATCH2, total as i64);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
            self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::HI, slow_lbl);

            let hdr = u64::from(cid) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
            self.masm.mov_imm64(TargetRegs::IP0, hdr);
            self.masm.str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
            let mut zoff = 8usize;
            while zoff < total {
                if zoff != val_off as usize {
                    self.masm
                        .str_gp(GpMemWidth::X64, XZR, SCRATCH2, zoff as i32);
                }
                zoff += 8;
            }
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH0, SCRATCH2, val_off);
            self.masm.store_store_fence();
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP1, THREAD_REG, cursor_off);
        } else {
            self.masm.b(slow_lbl);
        }

        self.masm.bind(hit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_long_unbox_or_hash_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
        is_hash: bool,
    ) -> bool {
        let Some((long_cid, val_off)) = self.resolve_long_compact_value_off() else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, long_cid, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, val_off);
        if is_hash {
            self.masm.emit_raw(|e| {
                e.lsr_imm(TargetRegs::IP0, SCRATCH2, 32);
                e.eor_w(SCRATCH2, SCRATCH2, TargetRegs::IP0);
                e.sxtw(SCRATCH2, SCRATCH2);
            });
        }
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_long_equals_body(
        &mut self,
        other_id: NodeId,
        long_cid: u32,
        val_off: i32,
        ret_true_lbl: MasmLabel,
        ret_false_lbl: MasmLabel,
        slow_lbl: MasmLabel,
        commit_lbl: MasmLabel,
    ) {
        self.load_value_into_gpr(other_id, SCRATCH1);
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);
        self.masm.cbz(SCRATCH1, ret_false_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH1,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.cbnz_w(TargetRegs::IP1, ret_false_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, 0);
        self.masm.cmp_imm_w_any(TargetRegs::IP1, long_cid as i32);
        self.masm.b_cond(Cond::NE, ret_false_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH1,
            GC_FLAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, val_off);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, val_off);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.emit_raw(|e| e.cset(SCRATCH2, Cond::EQ));
        self.masm.b(commit_lbl);
    }

    fn try_emit_long_equals_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some((long_cid, val_off)) = self.resolve_long_compact_value_off() else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        let ret_true_lbl = self.masm.new_label();
        let ret_false_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, long_cid, slow_lbl);
        self.emit_long_equals_body(
            arg_nodes[1],
            long_cid,
            val_off,
            ret_true_lbl,
            ret_false_lbl,
            slow_lbl,
            commit_lbl,
        );

        self.masm.bind(ret_true_lbl);
        self.masm.mov_imm32(SCRATCH2, 1);
        self.masm.b(commit_lbl);

        self.masm.bind(ret_false_lbl);
        self.masm.mov_imm32(SCRATCH2, 0);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_long_compare_to_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some((long_cid, val_off)) = self.resolve_long_compact_value_off() else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, long_cid, slow_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
        self.emit_check_compact_exact_class(SCRATCH1, long_cid, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, val_off);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, val_off);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.emit_raw(|e| {
            e.cset(SCRATCH2, Cond::GT);
            e.csinv(SCRATCH2, SCRATCH2, XZR, Cond::GE);
        });
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 22. `ArrayList` / `List` `size()`, `isEmpty()`, `get(int)`, `add(Object)` ──
    fn try_emit_arraylist_size_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
        want_is_empty: bool,
    ) -> bool {
        let Some(al) = crate::ir_collection_layouts_current().and_then(|l| l.array_list) else {
            return false;
        };
        if al.class_id == 0 || al.size_compact_offset < 8 {
            return false;
        }
        let slow_lbl = self.masm.new_label();
        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, al.class_id, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            SCRATCH2,
            SCRATCH0,
            al.size_compact_offset as i32,
        );
        if want_is_empty {
            self.masm.cmp_imm_w_any(SCRATCH2, 0);
            self.masm.emit_raw(|e| e.cset(SCRATCH2, Cond::EQ));
        }
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_arraylist_get_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(al) = crate::ir_collection_layouts_current().and_then(|l| l.array_list) else {
            return false;
        };
        if al.class_id == 0
            || al.size_compact_offset < 8
            || al.element_data_compact_offset < 8
        {
            return false;
        }
        let ref_arr_tag = (ObjectKind::Array as u8) | ((ArrayElementType::Reference as u8) << 2);
        let slow_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, al.class_id, slow_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH1);

        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH0,
            al.size_compact_offset as i32,
        );
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, true);
        self.masm.b_cond(Cond::HS, slow_lbl);

        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH0,
            SCRATCH0,
            al.element_data_compact_offset as i32,
        );
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .cmp_imm_w_any(TargetRegs::IP0, i32::from(ref_arr_tag));
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, true);
        self.masm.b_cond(Cond::HS, slow_lbl);

        self.masm.emit_raw(|e| e.uxtw(SCRATCH1, SCRATCH1));
        self.masm
            .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(SCRATCH2, SCRATCH0, SCRATCH1));

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_arraylist_add_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if !crate::ir_arraylist_add_prefix_enabled() {
            return false;
        }
        let Some(col) = crate::ir_collection_layouts_current() else {
            return false;
        };
        let Some(al) = col.array_list else {
            return false;
        };
        if al.class_id == 0
            || al.size_compact_offset < 8
            || al.element_data_compact_offset < 8
            || self.helpers.ref_store_pre_gate == 0
            || self.helpers.g1_post_write_barrier == 0
        {
            return false;
        }
        let Some(g1_geom) = crate::ir_g1_edge_filter::g1_edge_filter_geom(self.direct_helpers)
        else {
            return false;
        };
        let mod_count_off = crate::ir_lower::CompileStringLayoutScope::current()
            .and_then(|sl| sl.array_list)
            .filter(|sal| sal.class_id == al.class_id)
            .and_then(|sal| sal.mod_count_compact_offset)
            .or_else(|| {
                (al.element_data_field_index >= 1 && al.size_field_index >= 1)
                    .then(|| cratonvm_types::compact_field_disp_storage(al.class_id, 0))
                    .flatten()
                    .filter(|&(off, s)| off >= 8 && s.size_runtime() == 4)
                    .and_then(|(off, _)| i32::try_from(off).ok())
            });
        let Some(mc_off) = mod_count_off else {
            return false;
        };

        let slow_lbl = self.masm.new_label();
        let arr_ok_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        self.emit_layout_epoch_guard(slow_lbl);
        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, al.class_id, slow_lbl);

        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH2,
            SCRATCH0,
            al.element_data_compact_offset as i32,
        );
        self.masm.cbz(SCRATCH2, slow_lbl);

        let ref_1d_mark = ObjectHeader::new(
            ClassId::new(0),
            ObjectKind::Array,
            ArrayElementType::Reference,
            0,
            1,
        )
        .mark_word
        .load(std::sync::atomic::Ordering::Relaxed);
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH2,
            MARK_WORD_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(TargetRegs::IP0, TargetRegs::IP0, 0x00FF_FFFF);
        });
        self.masm
            .mov_imm32(TargetRegs::IP1, (ref_1d_mark & 0x00FF_FFFF) as i32);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::NE, slow_lbl);

        // Require exact `Object[]` backing (`[arr + 0]` is `0` or `object_class_id` or `object_array_class_id`).
        self.masm
            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, 0);
        self.masm.cbz_w(TargetRegs::IP0, arr_ok_lbl);
        if let Some(obj_cid) = col.object_class_id.filter(|&id| id != 0) {
            self.masm.cmp_imm_w_any(TargetRegs::IP0, obj_cid as i32);
            self.masm.b_cond(Cond::EQ, arr_ok_lbl);
        }
        if col.object_array_class_id != 0 {
            self.masm
                .cmp_imm_w_any(TargetRegs::IP0, col.object_array_class_id as i32);
            self.masm.b_cond(Cond::EQ, arr_ok_lbl);
        }
        self.masm.b(slow_lbl);

        self.masm.bind(arr_ok_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH0,
            al.size_compact_offset as i32,
        );
        self.masm.cmp_imm_w_any(TargetRegs::IP0, 0);
        self.masm.b_cond(Cond::LT, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP1,
            SCRATCH2,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::HS, slow_lbl);

        // Spare-capacity stale-view marker check (`elementData[len - 1] == null`) & target slot `== null`.
        self.masm
            .add_imm64(SCRATCH1, SCRATCH2, ARRAY_DATA_OFFSET as i64);
        self.masm.emit_raw(|e| {
            e.sub_imm_w(TargetRegs::IP1, TargetRegs::IP1, 1, false);
            e.ldr_x_reg_lsl3(TargetRegs::IP1, SCRATCH1, TargetRegs::IP1);
        });
        self.masm.cbnz(TargetRegs::IP1, slow_lbl);
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP1, SCRATCH1, TargetRegs::IP0));
        self.masm.cbnz(TargetRegs::IP1, slow_lbl);

        // Commit: `modCount++`, `elementData[size] = elem`, `size++`, G1 post-write barrier!
        self.masm
            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH0, mc_off);
        self.masm
            .emit_raw(|e| e.add_imm_w(TargetRegs::IP1, TargetRegs::IP1, 1, false));
        self.masm
            .str_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH0, mc_off);

        self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
        self.masm
            .add_imm64(TargetRegs::IP1, SCRATCH2, ARRAY_DATA_OFFSET as i64);
        self.masm
            .emit_raw(|e| e.str_x_reg_lsl3(SCRATCH1, TargetRegs::IP1, TargetRegs::IP0));
        self.masm
            .emit_raw(|e| e.add_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1, false));
        self.masm.str_gp(
            GpMemWidth::W32U,
            TargetRegs::IP0,
            SCRATCH0,
            al.size_compact_offset as i32,
        );

        self.masm.mov_rr(SCRATCH0, SCRATCH2);
        self.masm.mov_imm32(SCRATCH2, 1);
        self.masm.cbz(SCRATCH1, commit_lbl);
        self.emit_g1_post_barrier_regs(
            nid,
            SCRATCH0,
            SCRATCH1,
            &g1_geom,
            Some(SCRATCH2),
            node_pc,
            commit_lbl,
        );

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 23. Latin-1 `String.equals` / `StringLatin1.equals` & `String.compareTo` / `StringLatin1.compareTo` ──
    /// Compare two non-null `byte[]` arrays in `SCRATCH0` (`b1`) and `SCRATCH1` (`b2`):
    /// screens `KIND_TAGS == [B`, compares lengths (`!=` -> `ret_false_lbl`), and walks
    /// 8-byte words + 1-byte tail, branching to `ret_true_lbl` or `ret_false_lbl` (or `slow_lbl` if not `[B`).
    fn emit_latin1_bytes_equals_core(
        &mut self,
        ret_true_lbl: MasmLabel,
        ret_false_lbl: MasmLabel,
        slow_lbl: MasmLabel,
    ) {
        let Some(byte_tag) = cratonvm_types::primitive_array_kind_tags_byte("[B") else {
            self.masm.b(slow_lbl);
            return;
        };
        let loop8_lbl = self.masm.new_label();
        let tail1_lbl = self.masm.new_label();
        let loop1_lbl = self.masm.new_label();

        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .cmp_imm_w_any(TargetRegs::IP0, i32::from(byte_tag));
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH1,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .cmp_imm_w_any(TargetRegs::IP1, i32::from(byte_tag));
        self.masm.b_cond(Cond::NE, slow_lbl);

        self.masm.ldr_gp(
            GpMemWidth::W32S,
            SCRATCH2,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, true);
        self.masm.b_cond(Cond::NE, ret_false_lbl);
        self.masm.cmp_imm_w_any(SCRATCH2, 0);
        self.masm.b_cond(Cond::LT, slow_lbl);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);

        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);

        self.masm
            .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);

        self.masm.bind(loop8_lbl);
        self.masm.cmp_imm_w_any(SCRATCH2, 8);
        self.masm.b_cond(Cond::LT, tail1_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, 0);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::NE, ret_false_lbl);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 8);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 8);
        self.masm
            .emit_raw(|e| e.sub_imm_w(SCRATCH2, SCRATCH2, 8, false));
        self.masm.b(loop8_lbl);

        self.masm.bind(tail1_lbl);
        self.masm.cbz_w(SCRATCH2, ret_true_lbl);
        self.masm.bind(loop1_lbl);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::NE, ret_false_lbl);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 1);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 1);
        self.masm
            .emit_raw(|e| e.sub_imm_w(SCRATCH2, SCRATCH2, 1, false));
        self.masm.cbnz_w(SCRATCH2, loop1_lbl);
        self.masm.b(ret_true_lbl);
    }

    /// Entry: `SCRATCH0` is already verified non-null exact compact `java/lang/String`.
    fn emit_string_equals_body(
        &mut self,
        other_id: NodeId,
        sl: &crate::StringFieldLayout,
        ret_true_lbl: MasmLabel,
        ret_false_lbl: MasmLabel,
        slow_lbl: MasmLabel,
    ) {
        self.load_value_into_gpr(other_id, SCRATCH1);
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);
        self.masm.cbz(SCRATCH1, ret_false_lbl);

        // `String` is `final`: any array or plain object with `[other + 0] != string_class_id` is `false`!
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH1,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.cbnz_w(TargetRegs::IP1, ret_false_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, 0);
        self.masm
            .cmp_imm_w_any(TargetRegs::IP1, sl.string_class_id as i32);
        self.masm.b_cond(Cond::NE, ret_false_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH1,
            GC_FLAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);

        self.emit_zgc_unarmed_guard(slow_lbl);
        let coder_w = if sl.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH0, sl.coder_compact_offset);
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP1, SCRATCH1, sl.coder_compact_offset);
        self.masm.emit_raw(|e| {
            e.orr_w(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1);
        });
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);

        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, sl.value_compact_offset);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH1, sl.value_compact_offset);
        self.masm.cbz(SCRATCH1, slow_lbl);

        self.emit_latin1_bytes_equals_core(ret_true_lbl, ret_false_lbl, slow_lbl);
    }

    fn try_emit_string_equals_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        let ret_true_lbl = self.masm.new_label();
        let ret_false_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, sl.string_class_id, slow_lbl);
        self.emit_string_equals_body(arg_nodes[1], &sl, ret_true_lbl, ret_false_lbl, slow_lbl);

        self.masm.bind(ret_true_lbl);
        self.masm.mov_imm32(SCRATCH2, 1);
        self.masm.b(commit_lbl);

        self.masm.bind(ret_false_lbl);
        self.masm.mov_imm32(SCRATCH2, 0);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_string_latin1_equals_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let slow_lbl = self.masm.new_label();
        let ret_true_lbl = self.masm.new_label();
        let ret_false_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
        self.masm.cbz(SCRATCH1, slow_lbl);
        self.emit_latin1_bytes_equals_core(ret_true_lbl, ret_false_lbl, slow_lbl);

        self.masm.bind(ret_true_lbl);
        self.masm.mov_imm32(SCRATCH2, 1);
        self.masm.b(commit_lbl);

        self.masm.bind(ret_false_lbl);
        self.masm.mov_imm32(SCRATCH2, 0);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    /// Lexicographically compare two non-null Latin-1 `byte[]` arrays in `SCRATCH0` (`b1`) and
    /// `SCRATCH1` (`b2`), writing the signed `int` result into `SCRATCH2` and branching to `commit_lbl`!
    fn emit_latin1_bytes_compare_to_core(
        &mut self,
        slow_lbl: MasmLabel,
        commit_lbl: MasmLabel,
    ) {
        let Some(byte_tag) = cratonvm_types::primitive_array_kind_tags_byte("[B") else {
            self.masm.b(slow_lbl);
            return;
        };
        let loop8_lbl = self.masm.new_label();
        let byte_loop_lbl = self.masm.new_label();
        let len_diff_lbl = self.masm.new_label();

        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .cmp_imm_w_any(TargetRegs::IP0, i32::from(byte_tag));
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH1,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .cmp_imm_w_any(TargetRegs::IP1, i32::from(byte_tag));
        self.masm.b_cond(Cond::NE, slow_lbl);

        // `IP0 = len1`, `IP1 = len2`; stash `len1 - len2` in `FP_SCRATCH0` (`D30`)!
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP1,
            SCRATCH1,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_imm_w_any(TargetRegs::IP0, 0);
        self.masm.b_cond(Cond::LT, slow_lbl);
        self.masm.cmp_imm_w_any(TargetRegs::IP1, 0);
        self.masm.b_cond(Cond::LT, slow_lbl);

        // `SCRATCH2 = min(len1, len2)`, `D30 = sxtw(len1 - len2)`.
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        self.masm.emit_raw(|e| {
            e.csel_w(SCRATCH2, TargetRegs::IP0, TargetRegs::IP1, Cond::LT);
            e.sub_w(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1);
            e.sxtw(TargetRegs::IP0, TargetRegs::IP0);
            e.fmov_d_from_gp(FP_SCRATCH0, TargetRegs::IP0);
        });
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::EQ, len_diff_lbl);

        self.masm
            .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
        self.masm
            .add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);

        // 8-byte fast skip over matching prefixes; on first 8-byte mismatch, fall straight
        // into `byte_loop_lbl` at the current `(SCRATCH0, SCRATCH1)` cursor!
        self.masm.bind(loop8_lbl);
        self.masm.cmp_imm_w_any(SCRATCH2, 8);
        self.masm.b_cond(Cond::LT, byte_loop_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, 0);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::NE, byte_loop_lbl);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 8);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 8);
        self.masm
            .emit_raw(|e| e.sub_imm_w(SCRATCH2, SCRATCH2, 8, false));
        self.masm.b(loop8_lbl);

        self.masm.bind(byte_loop_lbl);
        self.masm.cbz_w(SCRATCH2, len_diff_lbl);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH0, 0);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
        let next_byte_lbl = self.masm.new_label();
        self.masm.b_cond(Cond::EQ, next_byte_lbl);
        self.masm.emit_raw(|e| {
            e.sub_w(SCRATCH2, TargetRegs::IP0, TargetRegs::IP1);
            e.sxtw(SCRATCH2, SCRATCH2);
        });
        self.masm.b(commit_lbl);

        self.masm.bind(next_byte_lbl);
        self.masm.add_imm64(SCRATCH0, SCRATCH0, 1);
        self.masm.add_imm64(SCRATCH1, SCRATCH1, 1);
        self.masm
            .emit_raw(|e| e.sub_imm_w(SCRATCH2, SCRATCH2, 1, false));
        self.masm.b(byte_loop_lbl);

        self.masm.bind(len_diff_lbl);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH2, FP_SCRATCH0));
        self.masm.b(commit_lbl);
    }

    fn emit_string_compare_to_body(
        &mut self,
        other_id: NodeId,
        sl: &crate::StringFieldLayout,
        slow_lbl: MasmLabel,
        commit_lbl: MasmLabel,
    ) {
        let same_str_lbl = self.masm.new_label();
        self.load_value_into_gpr(other_id, SCRATCH1);
        self.emit_check_compact_exact_class(SCRATCH1, sl.string_class_id, slow_lbl);
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::EQ, same_str_lbl);

        self.emit_zgc_unarmed_guard(slow_lbl);
        let coder_w = if sl.coder_compact_is_byte {
            GpMemWidth::B8U
        } else {
            GpMemWidth::W32U
        };
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP0, SCRATCH0, sl.coder_compact_offset);
        self.masm
            .ldr_gp(coder_w, TargetRegs::IP1, SCRATCH1, sl.coder_compact_offset);
        self.masm.emit_raw(|e| {
            e.orr_w(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1);
        });
        self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);

        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, sl.value_compact_offset);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH1, sl.value_compact_offset);
        self.masm.cbz(SCRATCH1, slow_lbl);
        self.emit_latin1_bytes_compare_to_core(slow_lbl, commit_lbl);

        self.masm.bind(same_str_lbl);
        self.masm.mov_imm32(SCRATCH2, 0);
        self.masm.b(commit_lbl);
    }

    fn try_emit_string_compare_to_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let Some(sl) = crate::ir_lower::CompileStringLayoutScope::current()
            .filter(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0)
        else {
            return false;
        };
        let slow_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, sl.string_class_id, slow_lbl);
        self.emit_string_compare_to_body(arg_nodes[1], &sl, slow_lbl, commit_lbl);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_string_latin1_compare_to_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let slow_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
        self.masm.cbz(SCRATCH1, slow_lbl);
        self.emit_latin1_bytes_compare_to_core(slow_lbl, commit_lbl);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 24. `Class.isInstance(Object)` & `Class.isAssignableFrom(Class)` ──
    /// Resolve `mirror_reg`'s validated class id into `out_cid_reg` (zero-extended 64-bit)
    /// and its full 64-bit mirror-hint word into `out_hint_reg`, or branch to `slow_lbl`.
    /// Preserves `mirror_reg`. Requires `mirror_reg`, `out_cid_reg`, `out_hint_reg` distinct.
    fn emit_resolve_mirror_hint(
        &mut self,
        mirror_reg: Reg,
        out_cid_reg: Reg,
        out_hint_reg: Reg,
        table: usize,
        slow_lbl: MasmLabel,
    ) {
        let shift = crate::ir_lower::MIRROR_HINT_HASH_SHIFT as u8;
        self.masm
            .emit_raw(|e| e.lsr_imm(out_cid_reg, mirror_reg, 3));
        self.masm
            .mov_imm64(TargetRegs::IP1, crate::ir_lower::MIRROR_HINT_HASH_MUL);
        self.masm.emit_raw(|e| {
            e.mul(out_cid_reg, out_cid_reg, TargetRegs::IP1);
            e.lsr_imm(out_cid_reg, out_cid_reg, shift);
        });
        self.masm.mov_imm64(
            TargetRegs::IP1,
            (table + 8 * crate::ir_lower::GETCLASS_WORDS_MIRROR_HINT_BASE) as u64,
        );
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(out_hint_reg, TargetRegs::IP1, out_cid_reg));
        // `MIRROR_HINT_PRESENT == 1 << 32`.
        self.masm.tbz(out_hint_reg, 32, slow_lbl);
        self.masm
            .emit_raw(|e| e.add_imm_w(out_cid_reg, out_hint_reg, 0, false));
        self.masm.mov_imm64(TargetRegs::IP1, table as u64);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP1, 0);
        self.masm.cmp_rr(out_cid_reg, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::HS, slow_lbl);
        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 8);
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP0, TargetRegs::IP1, out_cid_reg));
        self.masm.cmp_rr(mirror_reg, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::NE, slow_lbl);
    }

    /// Answer whether hierarchy class `s_reg` (`SCRATCH1`, zero-extended) is assignable to
    /// `t_hint_reg` (`SCRATCH2`: low 32 bits `t`, bit 33 `MIRROR_HINT_MISS_OK`), branching to
    /// `ret_true_lbl` on hit, `ret_false_lbl` on proven hierarchy-only miss, or `slow_lbl`.
    /// Clobbers `SCRATCH0`, `IP0`, `IP1`.
    fn emit_class_assignable_display_check(
        &mut self,
        s_reg: Reg,
        t_hint_reg: Reg,
        cell: usize,
        latch: usize,
        ret_true_lbl: MasmLabel,
        ret_false_lbl: MasmLabel,
        slow_lbl: MasmLabel,
    ) {
        let chain_loop = self.masm.new_label();
        let chain_done = self.masm.new_label();
        let iface_loop = self.masm.new_label();
        let verdict_lbl = self.masm.new_label();

        self.masm.cmp_rr(s_reg, t_hint_reg, true);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);

        self.masm.mov_imm64(TargetRegs::IP1, cell as u64);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP1, 0);
        self.masm.cbz(TargetRegs::IP1, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::IP1, 0);
        self.masm.cmp_rr(s_reg, SCRATCH0, false);
        self.masm.b_cond(Cond::HS, slow_lbl);
        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 8);
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP1, TargetRegs::IP1, s_reg));
        self.masm.cbz(TargetRegs::IP1, slow_lbl);

        self.masm
            .ldr_gp(GpMemWidth::W32U, SCRATCH0, TargetRegs::IP1, 0);
        self.masm.bind(chain_loop);
        self.masm.cbz_w(SCRATCH0, chain_done);
        self.masm
            .emit_raw(|e| e.ldr_w_reg_lsl2(TargetRegs::IP0, TargetRegs::IP1, SCRATCH0));
        self.masm.cmp_rr(TargetRegs::IP0, t_hint_reg, true);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);
        self.masm
            .emit_raw(|e| e.sub_imm_w(SCRATCH0, SCRATCH0, 1, false));
        self.masm.b(chain_loop);

        self.masm.bind(chain_done);
        self.masm
            .ldr_gp(GpMemWidth::W32U, SCRATCH0, TargetRegs::IP1, 0);
        self.masm
            .emit_raw(|e| e.add_lsl(TargetRegs::IP1, TargetRegs::IP1, SCRATCH0, 2));
        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 4);
        self.masm
            .ldr_gp(GpMemWidth::W32U, SCRATCH0, TargetRegs::IP1, 0);
        self.masm.bind(iface_loop);
        self.masm.cbz_w(SCRATCH0, verdict_lbl);
        self.masm
            .emit_raw(|e| e.ldr_w_reg_lsl2(TargetRegs::IP0, TargetRegs::IP1, SCRATCH0));
        self.masm.cmp_rr(TargetRegs::IP0, t_hint_reg, true);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);
        self.masm
            .emit_raw(|e| e.sub_imm_w(SCRATCH0, SCRATCH0, 1, false));
        self.masm.b(iface_loop);

        self.masm.bind(verdict_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32U, SCRATCH0, TargetRegs::IP1, 0);
        self.masm
            .emit_raw(|e| e.add_lsl(TargetRegs::IP1, TargetRegs::IP1, SCRATCH0, 2));
        self.masm
            .ldr_gp(GpMemWidth::W32U, SCRATCH0, TargetRegs::IP1, 4);
        self.masm.cmp_imm_w_any(SCRATCH0, 1);
        self.masm.b_cond(Cond::NE, slow_lbl);
        // `MIRROR_HINT_MISS_OK == 1 << 33`.
        self.masm.tbz(t_hint_reg, 33, slow_lbl);
        if latch != 0 {
            self.masm.mov_imm64(TargetRegs::IP1, latch as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, SCRATCH0, TargetRegs::IP1, 0);
            self.masm.cbnz_w(SCRATCH0, slow_lbl);
        }
        self.masm.b(ret_false_lbl);
    }

    fn try_emit_class_is_instance_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let table = self.direct_helpers.getclass_mirror_words;
        if table == 0
            || !crate::getclass_inline_enabled()
            || !crate::class_is_instance_inline_enabled()
            || !crate::ir_thin_prefix_enabled()
        {
            return false;
        }
        let subtype_cell = if crate::class_is_instance_subtype_inline_enabled()
            && crate::class_is_assignable_inline_enabled()
        {
            crate::ir_lower::typecheck_display_cell(self.direct_helpers)
        } else {
            None
        };
        let obj_cid = crate::ir_lower::ir_object_class_id(self.direct_helpers);

        let slow_lbl = self.masm.new_label();
        let array_lbl = self.masm.new_label();
        let ret_true_lbl = self.masm.new_label();
        let ret_false_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        // Null `Class` receiver declines to `slow_lbl` (raises NPE).
        self.load_value_into_gpr(arg_nodes[0], SCRATCH2);
        self.masm.cbz(SCRATCH2, slow_lbl);
        // Null `obj` argument -> `false` immediately!
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        self.masm.cbz(SCRATCH0, ret_false_lbl);

        self.masm.ldr_gp(
            GpMemWidth::B8U,
            SCRATCH1,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.ands_imm_w(XZR, SCRATCH1, u32::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.b_cond(Cond::NE, array_lbl);

        // Plain object (`KIND_TAGS == 0`): `SCRATCH1 = s = obj.class_id`.
        self.masm
            .ldr_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
        if let Some(cell) = subtype_cell {
            let subtype_lbl = self.masm.new_label();
            let lambda_lbl = self.masm.new_label();
            self.masm.mov_imm64(TargetRegs::IP1, table as u64);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP1, 0);
            self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::HS, lambda_lbl);

            // Fast exact mirror hit (`table[1 + s] == mirror`), else fall into `subtype_lbl`!
            self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 8);
            self.masm
                .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP0, TargetRegs::IP1, SCRATCH1));
            self.masm.cbz(TargetRegs::IP0, subtype_lbl);
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
            self.masm.b_cond(Cond::EQ, ret_true_lbl);

            self.masm.bind(subtype_lbl);
            // Save `s` in `FP_SCRATCH0` while resolving `mirror` (`SCRATCH2` -> `SCRATCH0`), then check display!
            self.masm
                .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH1));
            self.masm.mov_rr(SCRATCH0, SCRATCH2);
            self.emit_resolve_mirror_hint(SCRATCH0, SCRATCH1, SCRATCH2, table, slow_lbl);
            self.masm
                .emit_raw(|e| e.fmov_gp_from_d(SCRATCH1, FP_SCRATCH0));
            let latch = cratonvm_types::duplicate_class_name_seen_addr();
            self.emit_class_assignable_display_check(
                SCRATCH1,
                SCRATCH2,
                cell,
                latch,
                ret_true_lbl,
                ret_false_lbl,
                slow_lbl,
            );

            self.masm.bind(lambda_lbl);
            self.masm.mov_imm32(
                TargetRegs::IP1,
                crate::ir_lower::GETCLASS_WORDS_LAMBDA_BASE_ID as i32,
            );
            self.masm
                .emit_raw(|e| e.sub_w(SCRATCH1, SCRATCH1, TargetRegs::IP1));
            self.masm.cmp_imm_w_any(
                SCRATCH1,
                crate::ir_lower::GETCLASS_WORDS_LAMBDA_CAPACITY as i32,
            );
            self.masm.b_cond(Cond::HS, slow_lbl);
            self.masm.mov_imm64(
                TargetRegs::IP1,
                (table + 8 * (1 + crate::ir_lower::GETCLASS_WORDS_CLASS_CAPACITY)) as u64,
            );
            self.masm
                .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP0, TargetRegs::IP1, SCRATCH1));
            self.masm.cbz(TargetRegs::IP0, slow_lbl);
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
            self.masm.b_cond(Cond::EQ, ret_true_lbl);
            self.masm.b(slow_lbl);
        } else {
            self.emit_getclass_mirror_lookup(SCRATCH0, TargetRegs::IP0, table, slow_lbl);
            self.load_value_into_gpr(arg_nodes[0], SCRATCH2);
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
            self.masm.b_cond(Cond::EQ, ret_true_lbl);
            self.masm.b(slow_lbl);
        }

        // Array `obj`: exact array mirror (`T[].class.isInstance(T[])`) or `Object.class.isInstance(arr)`!
        self.masm.bind(array_lbl);
        let arr_obj_check_lbl = self.masm.new_label();
        self.emit_getclass_mirror_lookup(SCRATCH0, TargetRegs::IP0, table, arr_obj_check_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH2);
        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);

        self.masm.bind(arr_obj_check_lbl);
        if let Some(ocid) = obj_cid {
            self.load_value_into_gpr(arg_nodes[0], SCRATCH2);
            self.masm.mov_imm64(TargetRegs::IP1, table as u64);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP1, 0);
            self.masm.mov_imm32(SCRATCH1, ocid as i32);
            self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
            self.masm.b_cond(Cond::HS, slow_lbl);
            self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 8);
            self.masm
                .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP0, TargetRegs::IP1, SCRATCH1));
            self.masm.cbz(TargetRegs::IP0, slow_lbl);
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
            self.masm.b_cond(Cond::EQ, ret_true_lbl);
        }
        self.masm.b(slow_lbl);

        self.masm.bind(ret_true_lbl);
        self.masm.mov_imm32(SCRATCH2, 1);
        self.masm.b(commit_lbl);

        self.masm.bind(ret_false_lbl);
        self.masm.mov_imm32(SCRATCH2, 0);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_class_is_assignable_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        let table = self.direct_helpers.getclass_mirror_words;
        if table == 0
            || !crate::getclass_inline_enabled()
            || !crate::class_is_assignable_inline_enabled()
            || !crate::ir_thin_prefix_enabled()
        {
            return false;
        }
        let Some(cell) = crate::ir_lower::typecheck_display_cell(self.direct_helpers) else {
            return false;
        };

        let slow_lbl = self.masm.new_label();
        let ret_true_lbl = self.masm.new_label();
        let ret_false_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_zgc_unarmed_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
        self.masm.cbz(SCRATCH1, slow_lbl);
        // Any non-null `Class` is assignable from itself (`c.isAssignableFrom(c) == true`)!
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::EQ, ret_true_lbl);

        // Save `s` mirror (`SCRATCH1`) in `FP_SCRATCH0`, resolve `t` (`SCRATCH0`) -> `t_hint` (`SCRATCH2`).
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH1));
        self.emit_resolve_mirror_hint(SCRATCH0, SCRATCH1, SCRATCH2, table, slow_lbl);
        // Save `t_hint` (`SCRATCH2`) in `FP_SCRATCH1`, restore `s` mirror into `SCRATCH0`, resolve `s` -> `SCRATCH1`.
        self.masm
            .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH1, SCRATCH2));
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH0, FP_SCRATCH0));
        self.emit_resolve_mirror_hint(SCRATCH0, SCRATCH1, SCRATCH2, table, slow_lbl);
        self.masm
            .emit_raw(|e| e.fmov_gp_from_d(SCRATCH2, FP_SCRATCH1));

        let latch = cratonvm_types::duplicate_class_name_seen_addr();
        self.emit_class_assignable_display_check(
            SCRATCH1,
            SCRATCH2,
            cell,
            latch,
            ret_true_lbl,
            ret_false_lbl,
            slow_lbl,
        );

        self.masm.bind(ret_true_lbl);
        self.masm.mov_imm32(SCRATCH2, 1);
        self.masm.b(commit_lbl);

        self.masm.bind(ret_false_lbl);
        self.masm.mov_imm32(SCRATCH2, 0);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 25. Constant-`VarHandle` array-element access (`int[]`, `long[]`, `Object[]` get) ──
    fn try_emit_vh_const_array_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        use crate::direct_helpers::UnsafeRmwOp;
        use crate::ir_lower::VhConstOp;

        if !matches!(info.invoke_kind, 0 | 1) || !crate::ir_lower::vh_const_inline_enabled() {
            return false;
        }
        let Some(shape) =
            crate::ir_lower::vh_const_array_site_shape(info.method_name, info.descriptor)
        else {
            return false;
        };
        // `[handle, array, index, values...]`
        if arg_nodes.len() != 3 + shape.values.len() {
            return false;
        }
        let Some((static_class, static_field)) =
            crate::ir_lower::vh_const_handle_static_field(self.graph, arg_nodes[0])
        else {
            return false;
        };
        let Some(plan_kind) =
            crate::ir_lower::vh_const_array_plan(self.direct_helpers, static_class, static_field)
        else {
            return false;
        };

        if shape.kind == b'L' {
            if shape.op != VhConstOp::Get || ty != IrType::Ref || !shape.values.is_empty() {
                return false;
            }
            let Some(core) = crate::ir_lower::vh_const_ref_array_core(
                self.direct_helpers,
                &shape,
                plan_kind,
                info.declaring_class_id,
                0,
            ) else {
                return false;
            };
            let slow_lbl = self.masm.new_label();
            let ref_tag = (ObjectKind::Array as u8) | ((ArrayElementType::Reference as u8) << 2);
            self.emit_zgc_unarmed_guard(slow_lbl);
            self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
            self.masm.cbz(SCRATCH0, slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP0,
                SCRATCH0,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            self.masm
                .cmp_imm_w_any(TargetRegs::IP0, i32::from(ref_tag));
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.load_value_into_gpr(arg_nodes[2], SCRATCH1);
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                TargetRegs::IP1,
                SCRATCH0,
                ARRAY_LENGTH_OFFSET as i32,
            );
            self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
            self.masm.b_cond(Cond::HS, slow_lbl);
            self.masm.emit_raw(|e| {
                e.add_imm_w(SCRATCH1, SCRATCH1, 0, false);
                e.add_lsl(SCRATCH0, SCRATCH0, SCRATCH1, 3);
            });
            let acquire = matches!(info.method_name, "getAcquire" | "getVolatile");
            if acquire {
                self.masm
                    .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
                self.masm.load_acquire(GpMemWidth::X64, SCRATCH2, SCRATCH0);
            } else {
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, ARRAY_DATA_OFFSET as i32);
            }
            self.emit_vh_ref_value_check(SCRATCH2, core.result_check, SCRATCH1, slow_lbl);
            return self.finish_prefix_with_fallback(
                nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
            );
        }

        let Some(core) = crate::ir_lower::vh_const_array_core(&shape, plan_kind) else {
            return false;
        };
        let want_ty = match shape.ret {
            b'V' => IrType::Void,
            b'J' => IrType::Long,
            _ => IrType::Int,
        };
        if ty != want_ty {
            return false;
        }
        if !matches!(
            core.op,
            VhConstOp::Get
                | VhConstOp::Set { .. }
                | VhConstOp::Rmw(
                    UnsafeRmwOp::Cas
                        | UnsafeRmwOp::Cae
                        | UnsafeRmwOp::GetAndAdd
                        | UnsafeRmwOp::GetAndSet
                )
        ) {
            return false;
        }
        let is_wide = core.kind == b'J';
        let Some(arr_tag) =
            cratonvm_types::primitive_array_kind_tags_byte(if is_wide { "[J" } else { "[I" })
        else {
            return false;
        };
        let shift: u8 = if is_wide { 3 } else { 2 };

        let slow_lbl = self.masm.new_label();
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP0,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm
            .cmp_imm_w_any(TargetRegs::IP0, i32::from(arr_tag));
        self.masm.b_cond(Cond::NE, slow_lbl);

        self.load_value_into_gpr(arg_nodes[2], SCRATCH1);
        self.masm.ldr_gp(
            GpMemWidth::W32U,
            TargetRegs::IP1,
            SCRATCH0,
            ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
        self.masm.b_cond(Cond::HS, slow_lbl);

        // Compute `SCRATCH0 = &arr[index]`.
        self.masm.emit_raw(|e| {
            e.add_imm_w(SCRATCH1, SCRATCH1, 0, false);
            e.add_lsl(SCRATCH0, SCRATCH0, SCRATCH1, shift);
        });
        self.masm
            .add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);

        match core.op {
            VhConstOp::Get => {
                let acquire = matches!(info.method_name, "getAcquire" | "getVolatile");
                if acquire {
                    if is_wide {
                        self.masm.load_acquire(GpMemWidth::X64, SCRATCH2, SCRATCH0);
                    } else {
                        self.masm.load_acquire(GpMemWidth::W32S, SCRATCH2, SCRATCH0);
                    }
                } else if is_wide {
                    self.masm.ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, 0);
                } else {
                    self.masm.ldr_gp(GpMemWidth::W32S, SCRATCH2, SCRATCH0, 0);
                }
            }
            VhConstOp::Set { volatile } => {
                self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                let release = volatile || info.method_name == "setRelease";
                if release {
                    if is_wide {
                        self.masm.store_release(GpMemWidth::X64, SCRATCH1, SCRATCH0);
                    } else {
                        self.masm
                            .store_release(GpMemWidth::W32U, SCRATCH1, SCRATCH0);
                    }
                    if volatile {
                        self.masm.full_fence();
                    }
                } else if is_wide {
                    self.masm.str_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, 0);
                } else {
                    self.masm.str_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
                }
            }
            VhConstOp::Rmw(UnsafeRmwOp::Cas) => {
                self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                self.load_value_into_gpr(arg_nodes[4], SCRATCH2);
                if is_wide {
                    self.masm
                        .cas64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                } else {
                    self.masm
                        .cas32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                }
            }
            VhConstOp::Rmw(UnsafeRmwOp::Cae) => {
                self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                self.load_value_into_gpr(arg_nodes[4], SCRATCH2);
                if is_wide {
                    self.masm
                        .cas64_exchange_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                } else {
                    self.masm
                        .cas32_exchange_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                }
            }
            VhConstOp::Rmw(UnsafeRmwOp::GetAndAdd) => {
                self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                if is_wide {
                    self.masm.fetch_add64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                } else {
                    self.masm.fetch_add32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                }
            }
            VhConstOp::Rmw(UnsafeRmwOp::GetAndSet) => {
                self.load_value_into_gpr(arg_nodes[3], SCRATCH1);
                if is_wide {
                    self.masm.swap64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                } else {
                    self.masm.swap32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                }
            }
            _ => return false,
        }

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 26. `AtomicLong` / `AtomicInteger` / `AtomicBoolean` inline scalar atomics ──
    fn try_emit_atomic_scalar_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        #[derive(Clone, Copy)]
        enum AtomicScalarOp {
            Get { acquire: bool },
            Set { release: bool, seqcst: bool },
            Cas,
            FetchAddConst { delta: i32, post: bool },
            FetchAddArg { post: bool },
            GetAndSet,
        }

        let (which, is_wide, is_bool) = match info.class_name {
            "java/util/concurrent/atomic/AtomicLong" => {
                (crate::direct_helpers::WELL_KNOWN_CLASS_ATOMIC_LONG, true, false)
            }
            "java/util/concurrent/atomic/AtomicInteger" => {
                (crate::direct_helpers::WELL_KNOWN_CLASS_ATOMIC_INTEGER, false, false)
            }
            "java/util/concurrent/atomic/AtomicBoolean" => {
                (crate::direct_helpers::WELL_KNOWN_CLASS_ATOMIC_BOOLEAN, false, true)
            }
            _ => return false,
        };

        let op = match (is_wide, is_bool, info.method_name, info.descriptor) {
            (true, false, "get" | "getAcquire", "()J") if arg_nodes.len() == 1 && ty == IrType::Long => {
                AtomicScalarOp::Get { acquire: true }
            }
            (true, false, "getOpaque" | "getPlain" | "longValue", "()J")
                if arg_nodes.len() == 1 && ty == IrType::Long =>
            {
                AtomicScalarOp::Get { acquire: false }
            }
            (true, false, "set", "(J)V") if arg_nodes.len() == 2 && ty == IrType::Void => {
                AtomicScalarOp::Set { release: true, seqcst: true }
            }
            (true, false, "lazySet" | "setRelease", "(J)V")
                if arg_nodes.len() == 2 && ty == IrType::Void =>
            {
                AtomicScalarOp::Set { release: true, seqcst: false }
            }
            (true, false, "setOpaque" | "setPlain", "(J)V")
                if arg_nodes.len() == 2 && ty == IrType::Void =>
            {
                AtomicScalarOp::Set { release: false, seqcst: false }
            }
            (
                true,
                false,
                "compareAndSet"
                | "weakCompareAndSet"
                | "weakCompareAndSetInt"
                | "weakCompareAndSetPlain"
                | "weakCompareAndSetAcquire"
                | "weakCompareAndSetRelease",
                "(JJ)Z",
            ) if arg_nodes.len() == 3 && ty == IrType::Int => AtomicScalarOp::Cas,
            (true, false, "getAndIncrement", "()J")
                if arg_nodes.len() == 1 && ty == IrType::Long =>
            {
                AtomicScalarOp::FetchAddConst { delta: 1, post: false }
            }
            (true, false, "incrementAndGet", "()J")
                if arg_nodes.len() == 1 && ty == IrType::Long =>
            {
                AtomicScalarOp::FetchAddConst { delta: 1, post: true }
            }
            (true, false, "getAndDecrement", "()J")
                if arg_nodes.len() == 1 && ty == IrType::Long =>
            {
                AtomicScalarOp::FetchAddConst { delta: -1, post: false }
            }
            (true, false, "decrementAndGet", "()J")
                if arg_nodes.len() == 1 && ty == IrType::Long =>
            {
                AtomicScalarOp::FetchAddConst { delta: -1, post: true }
            }
            (true, false, "getAndAdd", "(J)J") if arg_nodes.len() == 2 && ty == IrType::Long => {
                AtomicScalarOp::FetchAddArg { post: false }
            }
            (true, false, "addAndGet", "(J)J") if arg_nodes.len() == 2 && ty == IrType::Long => {
                AtomicScalarOp::FetchAddArg { post: true }
            }
            (true, false, "getAndSet", "(J)J") if arg_nodes.len() == 2 && ty == IrType::Long => {
                AtomicScalarOp::GetAndSet
            }
            (false, false, "get" | "getAcquire", "()I")
                if arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                AtomicScalarOp::Get { acquire: true }
            }
            (false, false, "getOpaque" | "getPlain" | "intValue", "()I")
                if arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                AtomicScalarOp::Get { acquire: false }
            }
            (false, false, "set", "(I)V") if arg_nodes.len() == 2 && ty == IrType::Void => {
                AtomicScalarOp::Set { release: true, seqcst: true }
            }
            (false, false, "lazySet" | "setRelease", "(I)V")
                if arg_nodes.len() == 2 && ty == IrType::Void =>
            {
                AtomicScalarOp::Set { release: true, seqcst: false }
            }
            (false, false, "setOpaque" | "setPlain", "(I)V")
                if arg_nodes.len() == 2 && ty == IrType::Void =>
            {
                AtomicScalarOp::Set { release: false, seqcst: false }
            }
            (
                false,
                false,
                "compareAndSet"
                | "weakCompareAndSet"
                | "weakCompareAndSetInt"
                | "weakCompareAndSetPlain"
                | "weakCompareAndSetAcquire"
                | "weakCompareAndSetRelease",
                "(II)Z",
            ) if arg_nodes.len() == 3 && ty == IrType::Int => AtomicScalarOp::Cas,
            (false, false, "getAndIncrement", "()I")
                if arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                AtomicScalarOp::FetchAddConst { delta: 1, post: false }
            }
            (false, false, "incrementAndGet", "()I")
                if arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                AtomicScalarOp::FetchAddConst { delta: 1, post: true }
            }
            (false, false, "getAndDecrement", "()I")
                if arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                AtomicScalarOp::FetchAddConst { delta: -1, post: false }
            }
            (false, false, "decrementAndGet", "()I")
                if arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                AtomicScalarOp::FetchAddConst { delta: -1, post: true }
            }
            (false, false, "getAndAdd", "(I)I") if arg_nodes.len() == 2 && ty == IrType::Int => {
                AtomicScalarOp::FetchAddArg { post: false }
            }
            (false, false, "addAndGet", "(I)I") if arg_nodes.len() == 2 && ty == IrType::Int => {
                AtomicScalarOp::FetchAddArg { post: true }
            }
            (false, false, "getAndSet", "(I)I") if arg_nodes.len() == 2 && ty == IrType::Int => {
                AtomicScalarOp::GetAndSet
            }
            (false, true, "get" | "getAcquire", "()Z")
                if arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                AtomicScalarOp::Get { acquire: true }
            }
            (false, true, "getOpaque" | "getPlain", "()Z")
                if arg_nodes.len() == 1 && ty == IrType::Int =>
            {
                AtomicScalarOp::Get { acquire: false }
            }
            (false, true, "set", "(Z)V") if arg_nodes.len() == 2 && ty == IrType::Void => {
                AtomicScalarOp::Set { release: true, seqcst: true }
            }
            (false, true, "lazySet" | "setRelease", "(Z)V")
                if arg_nodes.len() == 2 && ty == IrType::Void =>
            {
                AtomicScalarOp::Set { release: true, seqcst: false }
            }
            (false, true, "setOpaque" | "setPlain", "(Z)V")
                if arg_nodes.len() == 2 && ty == IrType::Void =>
            {
                AtomicScalarOp::Set { release: false, seqcst: false }
            }
            (
                false,
                true,
                "compareAndSet"
                | "weakCompareAndSet"
                | "weakCompareAndSetPlain"
                | "weakCompareAndSetAcquire"
                | "weakCompareAndSetRelease",
                "(ZZ)Z",
            ) if arg_nodes.len() == 3 && ty == IrType::Int => AtomicScalarOp::Cas,
            (false, true, "getAndSet", "(Z)Z") if arg_nodes.len() == 2 && ty == IrType::Int => {
                AtomicScalarOp::GetAndSet
            }
            _ => return false,
        };

        let Some(cid) = self
            .direct_helpers
            .well_known_class_id_for(which)
            .filter(|&c| c != 0)
        else {
            return false;
        };

        let want_bytes: u32 = if is_wide { 8 } else { 4 };
        let compact_off: Option<i32> =
            cratonvm_types::field_layout::with_current_class_layout(cid, |l| {
                let d = *l.field_disps.first()?;
                let k = *l.field_kinds.first()?;
                if l.is_ref.first().copied().unwrap_or(true)
                    || k.size_runtime() != want_bytes
                    || d < 8
                    || d % want_bytes != 0
                {
                    return None;
                }
                i32::try_from(d).ok()
            })
            .flatten();
        let legacy_off = (HEADER_SIZE
            + if is_wide {
                FIELD_CELL_PAYLOAD64_OFFSET
            } else {
                FIELD_CELL_PAYLOAD32_OFFSET
            }) as i32;

        let slow_lbl = self.masm.new_label();
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;

        self.emit_layout_epoch_guard(slow_lbl);
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 0);
        // Exact `Atomic*` class guard (`KIND_TAGS == 0` too so arrays never pass!).
        self.masm.emit_raw(|e| {
            e.lsr_imm(TargetRegs::IP0, TargetRegs::IP1, (KIND_TAGS_BYTE_OFFSET * 8) as u8);
            let _ = e.ands_imm_w(XZR, TargetRegs::IP0, u32::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.b_cond(Cond::NE, slow_lbl);
        self.masm.cmp_imm_w_any(TargetRegs::IP1, cid as i32);
        self.masm.b_cond(Cond::NE, slow_lbl);

        // Compute field address into `SCRATCH0` across both compact and `--compatible` legacy layouts!
        if let Some(c_off) = compact_off {
            let legacy_lbl = self.masm.new_label();
            let have_addr = self.masm.new_label();
            self.masm.tbz(TargetRegs::IP1, compact_hdr_bit, legacy_lbl);
            self.masm.add_imm64(SCRATCH0, SCRATCH0, i64::from(c_off));
            self.masm.b(have_addr);
            self.masm.bind(legacy_lbl);
            self.masm
                .add_imm64(SCRATCH0, SCRATCH0, i64::from(legacy_off));
            self.masm.bind(have_addr);
        } else {
            self.masm.tbnz(TargetRegs::IP1, compact_hdr_bit, slow_lbl);
            self.masm
                .add_imm64(SCRATCH0, SCRATCH0, i64::from(legacy_off));
        }

        match op {
            AtomicScalarOp::Get { acquire } => {
                if acquire {
                    if is_wide {
                        self.masm.load_acquire(GpMemWidth::X64, SCRATCH2, SCRATCH0);
                    } else {
                        self.masm.load_acquire(GpMemWidth::W32S, SCRATCH2, SCRATCH0);
                    }
                } else if is_wide {
                    self.masm.ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, 0);
                } else {
                    self.masm.ldr_gp(GpMemWidth::W32S, SCRATCH2, SCRATCH0, 0);
                }
                if is_bool {
                    self.masm.cmp_imm_w_any(SCRATCH2, 0);
                    self.masm.emit_raw(|e| e.cset(SCRATCH2, Cond::NE));
                }
            }
            AtomicScalarOp::Set { release, seqcst } => {
                self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
                if is_bool {
                    self.masm.cmp_imm_w_any(SCRATCH1, 0);
                    self.masm.emit_raw(|e| e.cset(SCRATCH1, Cond::NE));
                }
                if release {
                    if is_wide {
                        self.masm.store_release(GpMemWidth::X64, SCRATCH1, SCRATCH0);
                    } else {
                        self.masm
                            .store_release(GpMemWidth::W32U, SCRATCH1, SCRATCH0);
                    }
                    if seqcst {
                        self.masm.full_fence();
                    }
                } else if is_wide {
                    self.masm.str_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, 0);
                } else {
                    self.masm.str_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
                }
            }
            AtomicScalarOp::Cas => {
                self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
                self.load_value_into_gpr(arg_nodes[2], SCRATCH2);
                if is_bool {
                    self.masm.cmp_imm_w_any(SCRATCH1, 0);
                    self.masm.emit_raw(|e| e.cset(SCRATCH1, Cond::NE));
                    self.masm.cmp_imm_w_any(SCRATCH2, 0);
                    self.masm.emit_raw(|e| e.cset(SCRATCH2, Cond::NE));
                }
                if is_wide {
                    self.masm
                        .cas64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                } else {
                    self.masm
                        .cas32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1, SCRATCH2);
                }
            }
            AtomicScalarOp::FetchAddConst { delta, post } => {
                if is_wide {
                    self.masm.mov_imm64(SCRATCH1, i64::from(delta) as u64);
                    self.masm.fetch_add64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                    if post {
                        self.masm.add_imm64(SCRATCH2, SCRATCH2, i64::from(delta));
                    }
                } else {
                    self.masm.mov_imm32(SCRATCH1, delta);
                    self.masm.fetch_add32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                    if post {
                        self.masm.add_imm32_sxt(SCRATCH2, SCRATCH2, delta);
                    }
                }
            }
            AtomicScalarOp::FetchAddArg { post } => {
                self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
                if is_wide {
                    self.masm.fetch_add64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                    if post {
                        self.masm
                            .emit_raw(|e| e.add(SCRATCH2, SCRATCH2, SCRATCH1));
                    }
                } else {
                    self.masm.fetch_add32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                    if post {
                        self.masm.emit_raw(|e| {
                            e.add_w(SCRATCH2, SCRATCH2, SCRATCH1);
                            e.sxtw(SCRATCH2, SCRATCH2);
                        });
                    }
                }
            }
            AtomicScalarOp::GetAndSet => {
                self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
                if is_bool {
                    self.masm.cmp_imm_w_any(SCRATCH1, 0);
                    self.masm.emit_raw(|e| e.cset(SCRATCH1, Cond::NE));
                }
                if is_wide {
                    self.masm.swap64_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                } else {
                    self.masm.swap32_seqcst(SCRATCH2, SCRATCH0, SCRATCH1);
                }
                if is_bool {
                    self.masm.cmp_imm_w_any(SCRATCH2, 0);
                    self.masm.emit_raw(|e| e.cset(SCRATCH2, Cond::NE));
                }
            }
        }

        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    // ── 27. `Math.min` / `Math.max` (`(II)I` & `(JJ)J`) & `Reference.get` / `get0` ──
    fn try_emit_math_minmax_prefix(
        &mut self,
        nid: NodeId,
        arg_nodes: &[NodeId],
        is_int: bool,
        is_min: bool,
    ) -> bool {
        crate::ir_evidence::note_call_prefix();
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH1);
        let cond = if is_min { Cond::LE } else { Cond::GE };
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, is_int);
        let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
        if is_int {
            self.masm.emit_raw(|e| {
                e.csel_w(dst, SCRATCH0, SCRATCH1, cond);
                e.sxtw(dst, dst);
            });
        } else {
            self.masm
                .emit_raw(|e| e.csel(dst, SCRATCH0, SCRATCH1, cond));
        }
        self.finish_gpr_write(nid, dst);
        true
    }

    fn try_emit_reference_get_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if self.helpers.ref_store_pre_gate == 0 || !crate::ir_thin_prefix_enabled() {
            return false;
        }
        let Some(ref_layout) = crate::ir::ReferenceGetIrLayout::from_table(self.direct_helpers)
        else {
            return false;
        };
        if ref_layout.weak_class == 0 || ref_layout.weak_referent_row == 0 {
            return false;
        }
        let Ok(referent_off) = i32::try_from(ref_layout.weak_referent_row - 1) else {
            return false;
        };

        let slow_lbl = self.masm.new_label();
        let commit_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);
        if self.direct_helpers.zgc_referent_gate_state_addr != 0 {
            self.masm.mov_imm64(
                TargetRegs::IP0,
                self.direct_helpers.zgc_referent_gate_state_addr as u64,
            );
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cmp_imm_w_any(TargetRegs::IP1, 1);
            self.masm.b_cond(Cond::EQ, slow_lbl);
        }

        // Exact compact `WeakReference` check (`SoftReference` declines to update LRU timestamp).
        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.emit_check_compact_exact_class(SCRATCH0, ref_layout.weak_class, slow_lbl);

        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH0, referent_off);
        self.masm.cbz(SCRATCH2, commit_lbl);

        // When G1 SATB concurrent mark is active (`ref_store_pre_gate != 0`), decline to helper for keep-alive!
        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

        self.masm.bind(commit_lbl);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }

    fn try_emit_reference_refers_to_prefix(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) -> bool {
        if self.helpers.ref_store_pre_gate == 0 || !crate::ir_thin_prefix_enabled() {
            return false;
        }
        let row = crate::ir::refers_to_referent_row_from_table(self.direct_helpers);
        if row == 0 {
            return false;
        }
        let Ok(referent_off) = i32::try_from(row - 1) else {
            return false;
        };

        const _: () = assert!(GC_FLAGS_BYTE_OFFSET == 7);
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;
        let slow_lbl = self.masm.new_label();
        let compare_lbl = self.masm.new_label();

        self.emit_layout_epoch_guard(slow_lbl);
        self.emit_zgc_unarmed_guard(slow_lbl);
        if self.direct_helpers.zgc_referent_gate_state_addr != 0 {
            self.masm.mov_imm64(
                TargetRegs::IP0,
                self.direct_helpers.zgc_referent_gate_state_addr as u64,
            );
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cmp_imm_w_any(TargetRegs::IP1, 1);
            self.masm.b_cond(Cond::EQ, slow_lbl);
        }

        self.load_value_into_gpr(arg_nodes[0], SCRATCH0);
        self.masm.cbz(SCRATCH0, slow_lbl);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            TargetRegs::IP1,
            SCRATCH0,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        if KIND_TAG_BYTE_MASK != 0xFF {
            self.masm.and_imm64_any(
                TargetRegs::IP1,
                TargetRegs::IP1,
                u64::from(KIND_TAG_BYTE_MASK),
            );
        }
        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 0);
        self.masm.tbz(TargetRegs::IP1, compact_hdr_bit, slow_lbl);

        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH0, referent_off);
        self.masm.cbz(SCRATCH1, compare_lbl);

        // During concurrent marking (`ref_store_pre_gate != 0`), decline to the helper
        // so dying-referent visibility matches the VM's `AS_NO_KEEPALIVE` gate!
        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

        self.masm.bind(compare_lbl);
        self.load_value_into_gpr(arg_nodes[1], SCRATCH2);
        self.masm.cmp_rr(SCRATCH1, SCRATCH2, false);
        self.masm.emit_raw(|e| e.cset_w(SCRATCH2, Cond::EQ));
        self.masm.sxtw(SCRATCH2, SCRATCH2);
        self.finish_prefix_with_fallback(
            nid, ty, info_ptr, info, arg_nodes, node_pc, SCRATCH2, slow_lbl,
        )
    }
}
