use super::*;

impl IrBuilder {
    /// Expands `java/util/ArrayList` and `java/util/List` `size()` / `get(int)`
    /// into explicit guarded IR nodes (`Guard`, `ExactClassIs`, `Op::Load`,
    /// `Op::ArrayLength`, `Op::ArrayLoad(MemKind::Ref)`) when `self.splice` is
    /// empty. Works across all collectors (Serial, G1, ZGC) and both execution
    /// modes, exposing loop-invariant `ArrayList` metadata to LICM and masked
    /// bounds hoisting.
    pub(in crate::ir) fn try_collection_access_intrinsic(
        &mut self,
        pc: usize,
        info: &JitInvokeInfo,
        num_args: usize,
    ) -> bool {
        let is_al_or_list =
            info.class_name == "java/util/ArrayList" || info.class_name == "java/util/List";
        if !is_al_or_list || !matches!(info.invoke_kind, 0 | 1 | 2) {
            return false;
        }
        let is_size = info.method_name == "size" && info.descriptor == "()I" && num_args == 1;
        let is_get = info.method_name == "get"
            && info.descriptor == "(I)Ljava/lang/Object;"
            && num_args == 2;
        if !is_size && !is_get {
            return false;
        }
        if !self.has_frame_state_at(pc) || self.string_access_withdrawn_pcs.contains(&pc) {
            return false;
        }
        let Some(layout) = crate::ir_collection_layouts_current().and_then(|l| l.array_list) else {
            return false;
        };
        if layout.class_id == 0 {
            return false;
        }

        let ctrl = self.ctrl;
        let idx = if is_get { Some(self.pop()) } else { None };
        let recv = self.pop();

        // 1. Guard receiver non-null and exact `java/util/ArrayList` class.
        let null_ref = self.graph.add(Op::Const(0), IrType::Ref, vec![], None);
        let license_guard = if self.static_final_exact_class_of(recv) == Some(layout.class_id) {
            let recv_ne = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null_ref], pc);
            self.graph.add(
                Op::Guard { bci: pc },
                IrType::Void,
                vec![ctrl, recv_ne],
                Some(pc),
            )
        } else {
            self.guard_receiver_exact(ctrl, recv, layout.class_id, pc)
        };

        // 2. Load `ArrayList.size` (`int`).
        let size_idx_node = self.iconst(i64::from(layout.size_field_index));
        let size = self.graph.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            with_licensing_guard(vec![ctrl, self.mem, recv, size_idx_node], license_guard),
            Some(pc),
        );
        self.mem = size;
        self.graph.field_decl_class.insert(size, layout.class_id);
        if layout.size_compact_offset != u32::MAX && cratonvm_types::compact_ref_fields_enabled() {
            self.graph
                .field_rows
                .insert(size, (layout.size_compact_offset, false, b'I'));
        }
        self.graph.synthetic_field_access_pcs.insert(pc);

        if is_size {
            self.push(size);
            return true;
        }

        // 3. Load `ArrayList.elementData` (`Object[]`), guard non-null and length.
        let ed_idx_node = self.iconst(i64::from(layout.element_data_field_index));
        let element_data = self.graph.add(
            Op::Load(MemKind::Ref),
            IrType::Ref,
            with_licensing_guard(vec![ctrl, self.mem, recv, ed_idx_node], license_guard),
            Some(pc),
        );
        self.mem = element_data;
        self.graph
            .field_decl_class
            .insert(element_data, layout.class_id);
        if layout.element_data_compact_offset != u32::MAX
            && cratonvm_types::compact_ref_fields_enabled()
        {
            self.graph.field_rows.insert(
                element_data,
                (layout.element_data_compact_offset, true, b'L'),
            );
        }

        let ed_ne = self.add_data(
            Op::Cmp(CmpOp::Ne),
            IrType::Int,
            vec![element_data, null_ref],
            pc,
        );
        let ed_guard = self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, ed_ne],
            Some(pc),
        );
        let arr_len = self.graph.add(
            Op::ArrayLength,
            IrType::Int,
            with_licensing_guard(vec![ctrl, self.mem, element_data], ed_guard),
            Some(pc),
        );
        self.mem = arr_len;

        let idx = idx.expect("is_get checked above");
        let zero = self.iconst(0);
        let ge_zero = self.add_data(Op::Cmp(CmpOp::Ge), IrType::Int, vec![idx, zero], pc);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, ge_zero],
            Some(pc),
        );
        let lt_size = self.add_data(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, size], pc);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, lt_size],
            Some(pc),
        );
        let lt_len = self.add_data(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, arr_len], pc);
        let bounds_guard = self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, lt_len],
            Some(pc),
        );

        let elem = self.graph.add(
            Op::ArrayLoad(MemKind::Ref),
            IrType::Ref,
            with_guard_token(vec![ctrl, self.mem, element_data, idx], bounds_guard),
            Some(pc),
        );
        self.mem = elem;
        self.push(elem);
        true
    }

    /// Attempts pre-splice expansion of collection / StringBuilder intrinsics
    /// at `pc` using `self.invoke_info`.
    pub(in crate::ir) fn try_pre_splice_collection_at(&mut self, pc: usize) -> bool {
        self.invoke_info
            .get(&pc)
            .copied()
            .is_some_and(|(info_ptr, num_args, _)| {
                self.try_pre_splice_collection_intrinsic(pc, info_ptr, num_args)
            })
    }

    /// Tries `ArrayList`/`List`, `HashMap`/`Map.get`, `StringBuilder`, and
    /// `String.equals` IR intrinsics ahead of splice admission (plus spliced
    /// constant `String.equals`).
    pub(in crate::ir) fn try_pre_splice_collection_intrinsic(
        &mut self,
        pc: usize,
        info_ptr: usize,
        num_args: usize,
    ) -> bool {
        if info_ptr == 0 {
            return false;
        }
        // SAFETY: `info_ptr` is non-zero and addresses a `JitInvokeInfo` boxed
        // onto the compiled artifact for the life of the compile.
        let info: &JitInvokeInfo = unsafe { &*(info_ptr as *const JitInvokeInfo) };
        let in_splice = !self.splice.is_empty();
        if !in_splice {
            if super::ir_arraylist_ir_intrinsics_enabled()
                && self.try_collection_access_intrinsic(pc, info, num_args)
            {
                return true;
            }
            if self.try_hashmap_get_intrinsic(pc, info, num_args)
                || self.try_hashmap_remove_intrinsic(pc, info, num_args)
            {
                return true;
            }
            if self.try_string_builder_ir_intrinsic(pc, info, num_args) {
                return true;
            }
        }
        self.try_string_equals_intrinsic(pc, info_ptr, info, num_args, in_splice)
            || self.try_string_hashcode_intrinsic(pc, info_ptr, info, num_args, in_splice)
    }

    /// Fast inline hashcode intrinsic for `String.hashCode()I`:
    /// Constant-folds if `const_string_text` is available; otherwise emits `Guard(recv != null)`,
    /// `Op::Load(MemKind::Int)` of hash field, `If(hash_load != 0)`, and cold `Op::Call` fallback.
    fn try_string_hashcode_intrinsic(
        &mut self,
        pc: usize,
        info_ptr: usize,
        info: &JitInvokeInfo,
        num_args: usize,
        in_splice: bool,
    ) -> bool {
        if info.class_name != "java/lang/String"
            || info.method_name != "hashCode"
            || info.descriptor != "()I"
            || num_args != 1
            || !matches!(info.invoke_kind, 0 | 1)
        {
            return false;
        }
        if (!in_splice && !self.has_frame_state_at(pc))
            || self.string_access_withdrawn_pcs.contains(&pc)
            || self.ctrl_opt().is_none()
            || self.stack.is_empty()
            || !self.monitors.is_empty()
            || self.sync_direct_calls.contains_key(&pc)
            || self.call_throw_planned.contains_key(&pc)
            || self.catch_arm_calls.contains_key(&pc)
        {
            return false;
        }
        let at = self.stack.len() - 1;
        if self.graph.node_opt(self.stack[at]).map(|n| n.ty) != Some(IrType::Ref) {
            return false;
        }

        // Constant folding (works both top-level and in_splice)
        if let Some(utf16_units) = self.const_string_text(self.stack[at]) {
            let h = utf16_units
                .into_iter()
                .fold(0i32, |acc, u| acc.wrapping_mul(31).wrapping_add(i32::from(u)));
            let recv = self.pop();
            let placeholder = self.graph.add(Op::Const(0), IrType::Ref, Vec::new(), None);
            self.try_kill_unused_const_string(recv, pc, placeholder);
            let iconst_h = self.iconst(i64::from(h));
            self.push(iconst_h);
            crate::ir_evidence::note_builder_expansion();
            return true;
        }

        if in_splice {
            return false;
        }

        let Some(layout) = self
            .string_layout
            .filter(|l| l.string_class_id != 0 && l.hash_compact_offset >= 0)
        else {
            return false;
        };
        let Ok(hash_fidx) = i64::try_from(layout.hash_field_index) else {
            return false;
        };

        let ctrl0 = self.ctrl;
        let mem0 = self.mem;
        let recv = self.pop();
        let null_ref = self.graph.add(Op::Const(0), IrType::Ref, Vec::new(), None);
        let recv_ne = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null_ref], pc);
        let recv_guard = self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl0, recv_ne],
            Some(pc),
        );
        let hash_fidx_n = self.graph.add(Op::Const(hash_fidx), IrType::Int, Vec::new(), None);
        let hash_load = self.graph.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            with_guard_token(vec![ctrl0, mem0, recv, hash_fidx_n], recv_guard),
            Some(pc),
        );
        self.graph
            .field_decl_class
            .insert(hash_load, layout.string_class_id);
        self.insert_compact_field_row(hash_load, layout.hash_compact_offset, false, b'I');
        self.graph.synthetic_field_access_pcs.insert(pc);

        let zero = self.iconst(0);
        let eq = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![hash_load, zero], pc);
        let iff = self
            .graph
            .add(Op::If, IrType::Control, vec![ctrl0, eq], Some(pc));
        let hit_ctrl = self
            .graph
            .add(Op::Proj(0), IrType::Control, vec![iff], Some(pc));
        let miss_ctrl = self
            .graph
            .add(Op::Proj(1), IrType::Control, vec![iff], Some(pc));
        let call = self.graph.add(
            Op::Call { info_ptr },
            IrType::Int,
            vec![miss_ctrl, hash_load, recv],
            Some(pc),
        );
        let join = self.graph.add(
            Op::Merge,
            IrType::Control,
            vec![hit_ctrl, miss_ctrl],
            Some(pc),
        );
        self.ctrl = join;
        self.mem = self
            .graph
            .add(Op::Phi, IrType::Memory, vec![join, hash_load, call], Some(pc));
        let res = self
            .graph
            .add(Op::Phi, IrType::Int, vec![join, hash_load, call], Some(pc));
        self.push(res);
        crate::ir_evidence::note_builder_expansion();
        true
    }

    /// Fast inline reference-equality diamond for `String.equals(Object)Z`:
    /// `Guard(recv != null)`, `If(recv == arg)` -> `1`, else `Op::Call`.
    fn try_string_equals_intrinsic(
        &mut self,
        pc: usize,
        info_ptr: usize,
        info: &JitInvokeInfo,
        num_args: usize,
        in_splice: bool,
    ) -> bool {
        if info.class_name != "java/lang/String"
            || info.method_name != "equals"
            || info.descriptor != "(Ljava/lang/Object;)Z"
            || num_args != 2
            || !matches!(info.invoke_kind, 0 | 1)
        {
            return false;
        }
        if (!in_splice && !self.has_frame_state_at(pc))
            || self.string_access_withdrawn_pcs.contains(&pc)
            || self.ctrl_opt().is_none()
            || self.stack.len() < 2
            || !self.monitors.is_empty()
            || self.sync_direct_calls.contains_key(&pc)
            || self.call_throw_planned.contains_key(&pc)
            || self.catch_arm_calls.contains_key(&pc)
        {
            return false;
        }
        let at = self.stack.len() - 2;
        if self.graph.node_opt(self.stack[at]).map(|n| n.ty) != Some(IrType::Ref)
            || self.graph.node_opt(self.stack[at + 1]).map(|n| n.ty) != Some(IrType::Ref)
        {
            return false;
        }
        if self.try_string_equals_const_intrinsic(pc, info_ptr) {
            return true;
        }
        if in_splice {
            return false;
        }
        let ctrl0 = self.ctrl;
        let mem0 = self.mem;
        let arg = self.pop();
        let recv = self.pop();
        let null_ref = self.graph.add(Op::Const(0), IrType::Ref, vec![], None);
        let recv_ne = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null_ref], pc);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl0, recv_ne],
            Some(pc),
        );
        let eq = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![recv, arg], pc);
        let iff = self
            .graph
            .add(Op::If, IrType::Control, vec![ctrl0, eq], Some(pc));
        let true_ctrl = self
            .graph
            .add(Op::Proj(0), IrType::Control, vec![iff], Some(pc));
        let false_ctrl = self
            .graph
            .add(Op::Proj(1), IrType::Control, vec![iff], Some(pc));
        let call = self.graph.add(
            Op::Call { info_ptr },
            IrType::Int,
            vec![false_ctrl, mem0, recv, arg],
            Some(pc),
        );
        let join = self.graph.add(
            Op::Merge,
            IrType::Control,
            vec![true_ctrl, false_ctrl],
            Some(pc),
        );
        self.ctrl = join;
        self.mem = self
            .graph
            .add(Op::Phi, IrType::Memory, vec![join, mem0, call], Some(pc));
        let one = self.iconst(1);
        let res = self
            .graph
            .add(Op::Phi, IrType::Int, vec![join, one, call], Some(pc));
        self.push(res);
        crate::ir_evidence::note_builder_expansion();
        true
    }

    fn const_string_text(&self, node: NodeId) -> Option<Vec<u16>> {
        let n = self.graph.node_opt(node)?;
        match n.op {
            Op::ConstString {
                holder_class_id,
                cp_idx,
                ..
            } if n.ty == IrType::Ref => self.ldc_string_texts.get(&(holder_class_id, cp_idx)).cloned(),
            _ => None,
        }
    }

    fn try_kill_unused_const_string(&mut self, id: NodeId, invoke_pc: usize, placeholder: NodeId) {
        let Some(node) = self.graph.nodes.get(id as usize) else {
            return;
        };
        if !matches!(node.op, Op::ConstString { slot_addr, .. } if slot_addr != 0) {
            return;
        }
        let Some(&prev_mem) = node.inputs.get(1) else {
            return;
        };
        if prev_mem == NO_NODE
            || !self
                .graph
                .nodes
                .get(prev_mem as usize)
                .is_some_and(|n| n.op != Op::Dead)
        {
            return;
        }
        if self.locals.contains(&id) || self.stack.contains(&id) || self.monitors.contains(&id) {
            return;
        }
        let mut mem_uses: Vec<(NodeId, usize)> = Vec::new();
        for u in self.graph.users_of(id) {
            let Some(un) = self.graph.nodes.get(u as usize) else {
                continue;
            };
            if un.op == Op::Dead {
                continue;
            }
            for (idx, &inp) in un.inputs.iter().enumerate() {
                if inp == id {
                    if !is_memory_token_slot(un, idx) {
                        return;
                    }
                    mem_uses.push((u, idx));
                }
            }
        }
        for sp_use in self.graph.safepoint_users_of(id) {
            let bci = self
                .graph
                .safepoints
                .get(sp_use.snapshot as usize)
                .map(|sp| sp.bci);
            if bci != Some(invoke_pc) {
                return;
            }
        }
        if self.mem == id {
            self.mem = prev_mem;
        }
        for (u, idx) in mem_uses {
            self.graph.set_input(u, idx, prev_mem);
        }
        self.graph.replace_all_uses(id, placeholder);
        self.graph.kill(id);
    }

    /// Folds `Charset.forName("<standard>")` with a compile-time `Op::ConstString`
    /// into `Op::LoadStatic` on the corresponding `StandardCharsets` field and
    /// kills the unused `ConstString`.
    pub(in crate::ir) fn try_charset_for_name_intrinsic(
        &mut self,
        pc: usize,
        info_ptr: usize,
        num_args: usize,
        ret_type: u8,
        code_len: usize,
    ) -> bool {
        let Some(l) = self.nio_charset_layout else {
            return false;
        };
        if info_ptr == 0
            || num_args != 1
            || ret_type != b'L'
            || l.std_charsets_class == 0
            || self.ldc_string_texts.is_empty()
            || self.splice_handler_mark.is_some()
            || self.ctrl_opt().is_none()
            || self.stack.is_empty()
            || !self.monitors.is_empty()
            || pc >= code_len
            || !self.has_frame_state_at(pc)
            || self.sync_direct_calls.contains_key(&pc)
            || self.call_throw_planned.contains_key(&pc)
            || self.catch_arm_calls.contains_key(&pc)
        {
            return false;
        }
        // SAFETY: `info_ptr` points to a valid `JitInvokeInfo` for this site.
        let info: &JitInvokeInfo = unsafe { &*(info_ptr as *const JitInvokeInfo) };
        if info.class_name != "java/nio/charset/Charset"
            || info.method_name != "forName"
            || info.descriptor != "(Ljava/lang/String;)Ljava/nio/charset/Charset;"
        {
            return false;
        }
        let arg = self.stack[self.stack.len() - 1];
        let Some(units) = self.const_string_text(arg) else {
            return false;
        };
        let mut ascii = [0u8; 16];
        if units.len() > ascii.len() {
            return false;
        }
        for (dst, &u) in ascii.iter_mut().zip(units.iter()) {
            if u > 0x7f {
                return false;
            }
            *dst = (u as u8).to_ascii_lowercase();
        }
        let field_index = match &ascii[..units.len()] {
            b"utf-8" | b"utf8" => l.sc_utf8_static_index,
            b"iso-8859-1" | b"8859_1" | b"iso8859_1" => l.sc_iso8859_1_static_index,
            b"us-ascii" | b"ascii" => l.sc_us_ascii_static_index,
            b"utf-16" => l.sc_utf16_static_index,
            b"utf-16be" => l.sc_utf16be_static_index,
            b"utf-16le" => l.sc_utf16le_static_index,
            _ => return false,
        };
        if field_index == u32::MAX {
            return false;
        }
        let arg = self.pop();
        let placeholder = self.graph.add(Op::Const(0), IrType::Ref, Vec::new(), None);
        self.try_kill_unused_const_string(arg, pc, placeholder);
        let load = self.graph.add(
            Op::LoadStatic {
                class_id: l.std_charsets_class,
                field_index,
                type_tag: b'L',
                is_volatile: false,
            },
            IrType::Ref,
            vec![self.ctrl, self.mem],
            Some(pc),
        );
        if !self
            .graph
            .static_final_non_null
            .contains(&(l.std_charsets_class, field_index))
        {
            self.mem = load;
        }
        self.push(load);
        true
    }

    /// Specializes `String.equals(Object)` when either operand is a compile-time
    /// resolved `Op::ConstString`, folding `const.equals(const)` to a constant
    /// and otherwise lowering `other.equals(const)` / `const.equals(other)`
    /// into pure IR field + fixed-width byte-chunk compares (no `Op::Call`).
    fn try_string_equals_const_intrinsic(&mut self, pc: usize, info_ptr: usize) -> bool {
        const MAX_INLINE_BYTES: usize = 64;
        if self.ldc_string_texts.is_empty() {
            return false;
        }
        let in_splice = !self.splice.is_empty();
        let at = self.stack.len() - 2;
        let recv = self.stack[at];
        let arg = self.stack[at + 1];
        let recv_text = self.const_string_text(recv);
        let arg_text = self.const_string_text(arg);
        if let (Some(rt), Some(at_text)) = (&recv_text, &arg_text) {
            let arg = self.pop();
            let recv = self.pop();
            let placeholder = self.graph.add(Op::Const(0), IrType::Ref, vec![], None);
            self.try_kill_unused_const_string(arg, pc, placeholder);
            self.try_kill_unused_const_string(recv, pc, placeholder);
            let c = self.iconst(i64::from(rt == at_text));
            self.push(c);
            crate::ir_evidence::note_builder_expansion();
            return true;
        }
        let Some(layout) = self
            .string_layout
            .filter(|l| l.has_coder && l.string_class_id != 0)
        else {
            return false;
        };
        let (other_is_arg, text) = match (recv_text, arg_text) {
            (None, Some(t)) => (false, t),
            (Some(t), None) => (true, t),
            _ => return false,
        };
        let is_latin1 = text.iter().all(|&u| u <= 0xFF);
        let expected_coder = i64::from(!is_latin1);
        let expected_bytes: Vec<u8> = if is_latin1 {
            text.iter().map(|&u| u as u8).collect()
        } else {
            text.iter().flat_map(|&u| u.to_le_bytes()).collect()
        };
        if expected_bytes.len() > MAX_INLINE_BYTES {
            return false;
        }

        let arg = self.pop();
        let recv = self.pop();
        let other = if other_is_arg { arg } else { recv };
        let const_id = if other_is_arg { recv } else { arg };
        let null_ref = self.graph.add(Op::Const(0), IrType::Ref, vec![], None);
        if other_is_arg
            || self.exact_receiver_node_proof(other, layout.string_class_id)
            || (!in_splice
                && self.exact_if_nonnull_of(other) == Some(layout.string_class_id))
        {
            self.try_kill_unused_const_string(const_id, pc, null_ref);
        }
        let ctrl0 = self.ctrl;
        let mem0 = self.mem;
        let mut true_branches: Vec<(NodeId, NodeId)> = Vec::new();
        let mut false_branches: Vec<(NodeId, NodeId)> = Vec::new();
        let mut call_branches: Vec<(NodeId, NodeId, NodeId)> = Vec::new();
        self.graph.synthetic_field_access_pcs.insert(pc);

        // When `recv` is variable (`other.equals(const)`), null receiver traps
        // at `pc` (or takes the cold `Op::Call` inside splices to avoid
        // planting `Op::Guard`); when `recv` is `ConstString`, `other == null`
        // or non-String returns `0`.
        let (str_ctrl, str_guard) = if !other_is_arg && !in_splice {
            let guard = self.guard_receiver_exact(ctrl0, other, layout.string_class_id, pc);
            (ctrl0, guard)
        } else if !other_is_arg && self.exact_receiver_node_proof(other, layout.string_class_id) {
            (ctrl0, NO_NODE)
        } else {
            let is_str = self.add_data(
                Op::ExactClassIs {
                    class_id: layout.string_class_id,
                },
                IrType::Int,
                vec![other],
                pc,
            );
            let if_str = self
                .graph
                .add(Op::If, IrType::Control, vec![ctrl0, is_str], Some(pc));
            let s_ctrl = self
                .graph
                .add(Op::Proj(0), IrType::Control, vec![if_str], Some(pc));
            let not_str = self
                .graph
                .add(Op::Proj(1), IrType::Control, vec![if_str], Some(pc));
            if !other_is_arg {
                let call = self.graph.add(
                    Op::Call { info_ptr },
                    IrType::Int,
                    vec![not_str, mem0, recv, arg],
                    Some(pc),
                );
                call_branches.push((not_str, call, call));
                (s_ctrl, NO_NODE)
            } else {
                false_branches.push((not_str, mem0));
                let guard = if in_splice {
                    NO_NODE
                } else {
                    // `ExactClassIs == 1` on `s_ctrl` proves `other != null`; attach a
                    // never-failing guard token so `Load` elides redundant null checks.
                    let other_ne =
                        self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![other, null_ref], pc);
                    self.graph.add(
                        Op::Guard { bci: pc },
                        IrType::Void,
                        vec![s_ctrl, other_ne],
                        Some(pc),
                    )
                };
                (s_ctrl, guard)
            }
        };

        let (coder_kind, coder_tag) = if layout.coder_compact_is_byte {
            (MemKind::Byte, b'B')
        } else {
            (MemKind::Int, b'I')
        };
        let coder_idx = self.iconst(layout.coder_field_index as i64);
        let coder = self.graph.add(
            Op::Load(coder_kind),
            IrType::Int,
            with_guard_token(vec![str_ctrl, mem0, other, coder_idx], str_guard),
            Some(pc),
        );
        self.graph.final_java_field_reads.insert(coder);
        self.insert_compact_field_row(coder, layout.coder_compact_offset, false, coder_tag);
        let coder_exp = self.iconst(expected_coder);
        let coder_eq = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, coder_exp], pc);
        let if_coder = self
            .graph
            .add(Op::If, IrType::Control, vec![str_ctrl, coder_eq], Some(pc));
        let coder_ctrl = self
            .graph
            .add(Op::Proj(0), IrType::Control, vec![if_coder], Some(pc));
        let coder_miss = self
            .graph
            .add(Op::Proj(1), IrType::Control, vec![if_coder], Some(pc));
        false_branches.push((coder_miss, coder));

        let value_idx = self.iconst(layout.value_field_index as i64);
        let value = self.graph.add(
            Op::Load(MemKind::Ref),
            IrType::Ref,
            with_guard_token(vec![coder_ctrl, coder, other, value_idx], str_guard),
            Some(pc),
        );
        self.graph.final_java_field_reads.insert(value);
        self.insert_compact_field_row(value, layout.value_compact_offset, true, b'L');
        let val_ne = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![value, null_ref], pc);
        let if_val = self
            .graph
            .add(Op::If, IrType::Control, vec![coder_ctrl, val_ne], Some(pc));
        let val_ctrl = self
            .graph
            .add(Op::Proj(0), IrType::Control, vec![if_val], Some(pc));
        let val_miss = self
            .graph
            .add(Op::Proj(1), IrType::Control, vec![if_val], Some(pc));
        false_branches.push((val_miss, value));

        let val_guard = if in_splice {
            NO_NODE
        } else {
            let val_ne2 = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![value, null_ref], pc);
            self.graph.add(
                Op::Guard { bci: pc },
                IrType::Void,
                vec![val_ctrl, val_ne2],
                Some(pc),
            )
        };
        let byte_len = self.graph.add(
            Op::ArrayLength,
            IrType::Int,
            with_guard_token(vec![val_ctrl, value, value], val_guard),
            Some(pc),
        );
        let len_exp = self.iconst(expected_bytes.len() as i64);
        let len_eq = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![byte_len, len_exp], pc);
        let if_len = self
            .graph
            .add(Op::If, IrType::Control, vec![val_ctrl, len_eq], Some(pc));
        let mut cur_ctrl = self
            .graph
            .add(Op::Proj(0), IrType::Control, vec![if_len], Some(pc));
        let len_miss = self
            .graph
            .add(Op::Proj(1), IrType::Control, vec![if_len], Some(pc));
        false_branches.push((len_miss, value));

        let mut cur_mem = value;
        let mut off = 0usize;
        while off < expected_bytes.len() {
            let rem = expected_bytes.len() - off;
            let (kind, idx_val, exp_node) = if rem >= 8 && off % 8 == 0 {
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&expected_bytes[off..off + 8]);
                off += 8;
                (MemKind::Long, (off - 8) / 8, self.lconst(i64::from_le_bytes(raw)))
            } else if rem >= 4 && off % 4 == 0 {
                let mut raw = [0u8; 4];
                raw.copy_from_slice(&expected_bytes[off..off + 4]);
                off += 4;
                (MemKind::Int, (off - 4) / 4, self.iconst(i32::from_le_bytes(raw) as i64))
            } else if rem >= 2 && off % 2 == 0 {
                let mut raw = [0u8; 2];
                raw.copy_from_slice(&expected_bytes[off..off + 2]);
                off += 2;
                (MemKind::Short, (off - 2) / 2, self.iconst(i16::from_le_bytes(raw) as i64))
            } else {
                let b = expected_bytes[off] as i8 as i64;
                off += 1;
                (MemKind::Byte, off - 1, self.iconst(b))
            };
            let idx_node = self.iconst(idx_val as i64);
            let elem_ty = if kind == MemKind::Long {
                IrType::Long
            } else {
                IrType::Int
            };
            let loaded = self.graph.add(
                Op::ArrayLoad(kind),
                elem_ty,
                with_guard_token(vec![cur_ctrl, cur_mem, value, idx_node], val_guard),
                Some(pc),
            );
            cur_mem = loaded;
            let chunk_eq = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![loaded, exp_node], pc);
            let if_chunk = self
                .graph
                .add(Op::If, IrType::Control, vec![cur_ctrl, chunk_eq], Some(pc));
            cur_ctrl = self
                .graph
                .add(Op::Proj(0), IrType::Control, vec![if_chunk], Some(pc));
            let chunk_miss = self
                .graph
                .add(Op::Proj(1), IrType::Control, vec![if_chunk], Some(pc));
            false_branches.push((chunk_miss, cur_mem));
        }
        true_branches.push((cur_ctrl, cur_mem));

        let n_true = true_branches.len();
        let n_false = false_branches.len();
        let merge_ctrls: Vec<NodeId> = true_branches
            .iter()
            .chain(false_branches.iter())
            .map(|&(c, _)| c)
            .chain(call_branches.iter().map(|&(c, _, _)| c))
            .collect();
        let join = self.graph.add(Op::Merge, IrType::Control, merge_ctrls, Some(pc));
        let mut mem_phi_inputs = Vec::with_capacity(1 + n_true + n_false + call_branches.len());
        mem_phi_inputs.push(join);
        mem_phi_inputs.extend(true_branches.iter().chain(false_branches.iter()).map(|&(_, m)| m));
        mem_phi_inputs.extend(call_branches.iter().map(|&(_, m, _)| m));
        self.ctrl = join;
        self.mem = self
            .graph
            .add(Op::Phi, IrType::Memory, mem_phi_inputs, Some(pc));
        let one = self.iconst(1);
        let zero = self.iconst(0);
        let mut val_phi_inputs = Vec::with_capacity(1 + n_true + n_false + call_branches.len());
        val_phi_inputs.push(join);
        val_phi_inputs.extend(std::iter::repeat_n(one, n_true));
        val_phi_inputs.extend(std::iter::repeat_n(zero, n_false));
        val_phi_inputs.extend(call_branches.iter().map(|&(_, _, v)| v));
        let res = self
            .graph
            .add(Op::Phi, IrType::Int, val_phi_inputs, Some(pc));
        self.push(res);
        crate::ir_evidence::note_builder_expansion();
        true
    }

    fn guard_receiver_exact(
        &mut self,
        ctrl: NodeId,
        val: NodeId,
        class_id: u32,
        pc: usize,
    ) -> NodeId {
        if self.exact_receiver_node_proof(val, class_id) {
            return NO_NODE;
        }
        // `ExactClassIs` already returns `0` on null and deopts at `pc`, so no
        // separate preceding `Guard(val != null)` is needed.
        let exact = self.add_data(Op::ExactClassIs { class_id }, IrType::Int, vec![val], pc);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, exact],
            Some(pc),
        )
    }

    /// True when `key` is loaded from a live frozen `static final` array whose
    /// every element is non-null with exact class `class_id`, recording CHA
    /// invalidation dependencies at `pc`.
    pub(super) fn key_from_frozen_exact_array(
        &mut self,
        ctrl: NodeId,
        key: NodeId,
        class_id: u32,
        pc: usize,
    ) -> bool {
        let Some(arr) = self
            .graph
            .node_opt(key)
            .filter(|n| n.op == Op::ArrayLoad(MemKind::Ref))
            .and_then(|n| n.input_opt(2))
        else {
            return false;
        };
        let Some(facts) = self.frozen_facts.as_ref().map(std::sync::Arc::clone) else {
            return false;
        };
        let (arr_id, known, root_key) = if let Some(id) = self.frozen_object_of(arr) {
            (id, true, self.static_final_root_key(arr))
        } else {
            let slot_addr = match self.graph.node_opt(arr).map(|n| (&n.op, n.ty)) {
                Some((&Op::IndyRootRef { slot_addr }, _)) => slot_addr,
                Some((&Op::Const(raw), IrType::Ref)) if raw != 0 => raw as usize,
                _ => return false,
            };
            let Some(rk) = self
                .graph
                .const_ref_meta
                .get(&slot_addr)
                .and_then(|m| m.static_field)
            else {
                return false;
            };
            let Some(&id) = facts.roots.get(&rk) else {
                return false;
            };
            let same_slot = facts
                .objects
                .get(id as usize)
                .is_some_and(|o| o.slot_addr != 0 && o.slot_addr == slot_addr);
            (id, same_slot, Some(rk))
        };
        let Some(obj) = facts.live(arr_id) else {
            return false;
        };
        if obj.elements.is_empty()
            || obj.array_len.is_none_or(|len| len as usize != obj.elements.len())
            || !obj.elements.iter().all(|elem| {
                matches!(
                    elem,
                    Some(crate::frozen_facts::FrozenValue::Ref(eid))
                        if facts.objects.get(*eid as usize).is_some_and(|eo| eo.class_id == class_id)
                )
            })
        {
            return false;
        }
        if !known {
            if obj.slot_addr == 0 {
                return false;
            }
            let want = self.graph.add(
                Op::IndyRootRef {
                    slot_addr: obj.slot_addr,
                },
                IrType::Ref,
                vec![ctrl],
                Some(pc),
            );
            let same = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![arr, want], pc);
            self.graph.add(
                Op::Guard { bci: pc },
                IrType::Void,
                vec![ctrl, same],
                Some(pc),
            );
            self.graph.frozen_identity_guards += 1;
        }
        for owner in [
            root_key
                .and_then(|rk| facts.root_owners.get(&rk))
                .map(|s| s.as_ref()),
            obj.elem_cha_owner.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        {
            let dep = format!("{}{owner}", crate::frozen_facts::CHA_FIELD_DEP_PREFIX);
            if !self.graph.frozen_cha_deps.contains(&dep) {
                self.graph.frozen_cha_deps.push(dep);
            }
        }
        true
    }

    /// Returns `true` when `key` is loaded via `ArrayLoad(Ref)` from an array
    /// whose exact type is `[Ljava/lang/Integer;` (component class `Integer` is
    /// `final`, so every non-null element is guaranteed exact `Integer` and
    /// needs only a null check).
    fn key_from_exact_final_array(&self, key: NodeId, int_arr_cid: u32) -> bool {
        if let Some(int_cid) = crate::ir_collection_layouts_current()
            .and_then(|c| c.hash_map)
            .map(|h| h.integer_class_id)
            .filter(|&id| id != 0)
        {
            if self.exact_if_nonnull_of(key) == Some(int_cid) {
                return true;
            }
        }
        let Some(arr) = self
            .graph
            .node_opt(key)
            .filter(|n| n.op == Op::ArrayLoad(MemKind::Ref))
            .and_then(|n| n.input_opt(2))
        else {
            return false;
        };
        if int_arr_cid != 0 && self.static_final_exact_class_of(arr) == Some(int_arr_cid) {
            return true;
        }
        matches!(
            self.graph.node_opt(arr).map(|n| &n.op),
            Some(&Op::CheckCast { name_ptr, name_len })
                if name_ptr != 0
                    && name_len == b"[Ljava/lang/Integer;".len()
                    // SAFETY: `Op::CheckCast` stores a valid static/arena UTF-8 byte slice of length `name_len`.
                    && unsafe { std::slice::from_raw_parts(name_ptr as *const u8, name_len) }
                        == b"[Ljava/lang/Integer;"
        )
    }

    fn insert_compact_field_row(
        &mut self,
        node: NodeId,
        compact_offset: i32,
        is_ref: bool,
        tag: u8,
    ) {
        if cratonvm_types::compact_ref_fields_enabled() {
            if let Ok(off) = u32::try_from(compact_offset) {
                self.graph.field_rows.insert(node, (off, is_ref, tag));
            }
        }
    }

    /// Expands `HashMap.remove(Object)` / `Map.remove(Object)` for exact
    /// `HashMap` with `table == null` and a pure-hashCode key (`null`,
    /// `Integer`, or `String`) into guarded IR returning `null`.
    pub(in crate::ir) fn try_hashmap_remove_intrinsic(
        &mut self,
        pc: usize,
        info: &JitInvokeInfo,
        num_args: usize,
    ) -> bool {
        let is_hm_or_map =
            info.class_name == "java/util/HashMap" || info.class_name == "java/util/Map";
        if !is_hm_or_map
            || info.method_name != "remove"
            || info.descriptor != "(Ljava/lang/Object;)Ljava/lang/Object;"
            || num_args != 2
            || !matches!(info.invoke_kind, 0 | 1 | 2)
        {
            return false;
        }
        if !super::ir_hashmap_get_inline_enabled()
            || cratonvm_types::narrow_oops_enabled()
            || self.string_access_withdrawn_pcs.contains(&pc)
            || !self.has_frame_state_at(pc)
        {
            return false;
        }
        let Some(col) = crate::ir_collection_layouts_current() else {
            return false;
        };
        let Some(layout) = col.hash_map else {
            return false;
        };
        if layout.hashmap_class_id == 0 || layout.table_field_index == u32::MAX {
            return false;
        }

        let ctrl = self.ctrl;
        let key = self.pop();
        let recv = self.pop();
        let null_ref = self.graph.add(Op::Const(0), IrType::Ref, vec![], None);

        let recv_license = self.guard_receiver_exact(ctrl, recv, layout.hashmap_class_id, pc);
        let table_idx = self.iconst(i64::from(layout.table_field_index));
        let table = self.graph.add(
            Op::Load(MemKind::Ref),
            IrType::Ref,
            with_licensing_guard(vec![ctrl, self.mem, recv, table_idx], recv_license),
            Some(pc),
        );
        self.mem = table;
        self.graph
            .field_decl_class
            .insert(table, layout.hashmap_class_id);
        self.insert_compact_field_row(table, layout.table_compact_offset, true, b'L');
        self.graph.synthetic_field_access_pcs.insert(pc);

        let table_eq_null = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![table, null_ref], pc);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, table_eq_null],
            Some(pc),
        );

        let mut key_ok = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![key, null_ref], pc);
        if layout.integer_class_id != 0 {
            let is_int = self.add_data(
                Op::ExactClassIs {
                    class_id: layout.integer_class_id,
                },
                IrType::Int,
                vec![key],
                pc,
            );
            key_ok = self.add_data(Op::Or, IrType::Int, vec![key_ok, is_int], pc);
        }
        let string_class_id = self.string_layout.map_or(0, |l| l.string_class_id);
        if string_class_id != 0 {
            let is_str = self.add_data(
                Op::ExactClassIs {
                    class_id: string_class_id,
                },
                IrType::Int,
                vec![key],
                pc,
            );
            key_ok = self.add_data(Op::Or, IrType::Int, vec![key_ok, is_str], pc);
        }
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, key_ok],
            Some(pc),
        );

        self.push(null_ref);
        true
    }

    /// Expands `HashMap.get(Object)` / `Map.get(Object)` for exact `HashMap` +
    /// exact `Integer` key single-node hit into guarded IR nodes.
    pub(in crate::ir) fn try_hashmap_get_intrinsic(
        &mut self,
        pc: usize,
        info: &JitInvokeInfo,
        num_args: usize,
    ) -> bool {
        // On AArch64, keep `HashMap.get` as `Op::Call` so `a64_ir_lower` fuses
        // `Integer.valueOf` without boxing and walks collision chains without deopt.
        if cfg!(target_arch = "aarch64") {
            return false;
        }
        let is_hm_or_map =
            info.class_name == "java/util/HashMap" || info.class_name == "java/util/Map";
        if !is_hm_or_map
            || info.method_name != "get"
            || info.descriptor != "(Ljava/lang/Object;)Ljava/lang/Object;"
            || num_args != 2
            || !matches!(info.invoke_kind, 0 | 1 | 2)
        {
            return false;
        }
        if !super::ir_hashmap_get_inline_enabled()
            || cratonvm_types::narrow_oops_enabled()
            || self.string_access_withdrawn_pcs.contains(&pc)
            || !self.has_frame_state_at(pc)
        {
            return false;
        }
        let Some(col) = crate::ir_collection_layouts_current() else {
            return false;
        };
        let Some(layout) = col.hash_map else {
            return false;
        };
        let integer_array_class_id = col.integer_array_class_id;
        if layout.hashmap_class_id == 0
            || layout.node_class_id == 0
            || layout.integer_class_id == 0
            || layout.table_field_index == u32::MAX
            || layout.node_hash_field_index == u32::MAX
            || layout.node_key_field_index == u32::MAX
            || layout.node_value_field_index == u32::MAX
            || layout.integer_value_field_index == u32::MAX
        {
            return false;
        }

        let ctrl = self.ctrl;
        let key = self.pop();
        let recv = self.pop();
        let null_ref = self.graph.add(Op::Const(0), IrType::Ref, vec![], None);
        let zero = self.iconst(0);
        let one = self.iconst(1);

        let recv_license = self.guard_receiver_exact(ctrl, recv, layout.hashmap_class_id, pc);
        let table_idx = self.iconst(i64::from(layout.table_field_index));
        let table = self.graph.add(
            Op::Load(MemKind::Ref),
            IrType::Ref,
            with_licensing_guard(vec![ctrl, self.mem, recv, table_idx], recv_license),
            Some(pc),
        );
        self.mem = table;
        self.graph
            .field_decl_class
            .insert(table, layout.hashmap_class_id);
        self.insert_compact_field_row(table, layout.table_compact_offset, true, b'L');
        self.graph.synthetic_field_access_pcs.insert(pc);

        let table_ne = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![table, null_ref], pc);
        let table_guard = self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, table_ne],
            Some(pc),
        );
        let len = self.graph.add(
            Op::ArrayLength,
            IrType::Int,
            with_licensing_guard(vec![ctrl, self.mem, table], table_guard),
            Some(pc),
        );
        self.mem = len;
        let mask = self.add_data(Op::Sub, IrType::Int, vec![len, one], pc);
        let mask_ge_zero = self.add_data(Op::Cmp(CmpOp::Ge), IrType::Int, vec![mask, zero], pc);
        let mask_ge_zero_guard = self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, mask_ge_zero],
            Some(pc),
        );
        let len_and_mask = self.add_data(Op::And, IrType::Int, vec![len, mask], pc);
        let pow2 = self.add_data(
            Op::Cmp(CmpOp::Eq),
            IrType::Int,
            vec![len_and_mask, zero],
            pc,
        );
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, pow2],
            Some(pc),
        );

        let key_license = if self.exact_receiver_node_proof(key, layout.integer_class_id)
            || self.key_from_frozen_exact_array(ctrl, key, layout.integer_class_id, pc)
        {
            NO_NODE
        } else if self.exact_if_nonnull_of(key) == Some(layout.integer_class_id)
            || self.key_from_exact_final_array(key, integer_array_class_id)
        {
            let key_ne = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![key, null_ref], pc);
            self.graph.add(
                Op::Guard { bci: pc },
                IrType::Void,
                vec![ctrl, key_ne],
                Some(pc),
            )
        } else {
            self.guard_receiver_exact(ctrl, key, layout.integer_class_id, pc)
        };
        let kv_idx = self.iconst(i64::from(layout.integer_value_field_index));
        let kv = self.graph.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            with_licensing_guard(vec![ctrl, self.mem, key, kv_idx], key_license),
            Some(pc),
        );
        self.mem = kv;
        self.graph
            .field_decl_class
            .insert(kv, layout.integer_class_id);
        self.insert_compact_field_row(kv, layout.integer_value_compact_offset, false, b'I');

        let sixteen = self.iconst(16);
        let shifted = self
            .graph
            .add(Op::UShr, IrType::Int, vec![kv, sixteen], None);
        let h = self.graph.add(Op::Xor, IrType::Int, vec![shifted, kv], None);
        let idx = self.graph.add(Op::And, IrType::Int, vec![h, mask], None);

        let node = self.graph.add(
            Op::ArrayLoad(MemKind::Ref),
            IrType::Ref,
            with_guard_token(vec![ctrl, self.mem, table, idx], mask_ge_zero_guard),
            Some(pc),
        );
        self.mem = node;

        let node_license = self.guard_receiver_exact(ctrl, node, layout.node_class_id, pc);
        // Check `first.key == key` first: `key` is a proven `Integer` whose
        // hash is consistent with `h`, so an identity hit guarantees
        // `first.hash == h` without loading or comparing `node.hash`.
        let nk_idx = self.iconst(i64::from(layout.node_key_field_index));
        let nk = self.graph.add(
            Op::Load(MemKind::Ref),
            IrType::Ref,
            with_licensing_guard(vec![ctrl, self.mem, node, nk_idx], node_license),
            Some(pc),
        );
        self.mem = nk;
        self.graph.field_decl_class.insert(nk, layout.node_class_id);
        self.insert_compact_field_row(nk, layout.node_key_compact_offset, true, b'L');
        let nk_eq = self
            .graph
            .add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![nk, key], None);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, nk_eq],
            Some(pc),
        );

        let val_idx = self.iconst(i64::from(layout.node_value_field_index));
        let val = self.graph.add(
            Op::Load(MemKind::Ref),
            IrType::Ref,
            with_licensing_guard(vec![ctrl, self.mem, node, val_idx], node_license),
            Some(pc),
        );
        self.mem = val;
        self.graph.field_decl_class.insert(val, layout.node_class_id);
        self.insert_compact_field_row(val, layout.node_value_compact_offset, true, b'L');
        self.push(val);
        true
    }

    /// Expands `java/lang/StringBuilder` `length()I`, `append(C)`, and
    /// `setLength(I)V` into guarded IR loads and stores when `sb_chain_active`
    /// is idle.
    pub(in crate::ir) fn try_string_builder_ir_intrinsic(
        &mut self,
        pc: usize,
        info: &JitInvokeInfo,
        num_args: usize,
    ) -> bool {
        if info.class_name != "java/lang/StringBuilder" || !matches!(info.invoke_kind, 0 | 1 | 2) {
            return false;
        }
        let kind = match (info.method_name, info.descriptor, num_args) {
            ("length", "()I", 1) => 0u8,
            // On AArch64, `try_emit_sb_append_char_prefix` handles Latin1 in-place writes
            // and calls `append(char)` on resize instead of uncommon-trapping on growth.
            ("append", "(C)Ljava/lang/StringBuilder;", 2) if !cfg!(target_arch = "aarch64") => 1u8,
            ("setLength", "(I)V", 2) => 2u8,
            _ => return false,
        };
        if !crate::ir_sb_prefix_enabled()
            || cratonvm_types::narrow_oops_enabled()
            || self.string_access_withdrawn_pcs.contains(&pc)
            || !self.has_frame_state_at(pc)
            || self.sb_chain_active.is_some()
        {
            return false;
        }
        let Some(b) = self.string_layout.and_then(|l| l.builder) else {
            return false;
        };
        if b.class_id == 0
            || b.count_field_index == u32::MAX
            || b.value_field_index == u32::MAX
            || b.coder_field_index == u32::MAX
        {
            return false;
        }

        let ctrl = self.ctrl;
        let arg = if kind != 0 { Some(self.pop()) } else { None };
        let recv = self.pop();
        let license = self.guard_receiver_exact(ctrl, recv, b.class_id, pc);
        self.graph.synthetic_field_access_pcs.insert(pc);

        let count_idx = self.iconst(i64::from(b.count_field_index));
        if kind == 0 {
            let cnt = self.graph.add(
                Op::Load(MemKind::Int),
                IrType::Int,
                with_licensing_guard(vec![ctrl, self.mem, recv, count_idx], license),
                Some(pc),
            );
            self.mem = cnt;
            self.graph.field_decl_class.insert(cnt, b.class_id);
            self.insert_compact_field_row(cnt, b.count_compact_offset, false, b'I');
            self.push(cnt);
            return true;
        }

        let zero = self.iconst(0);
        if kind == 2 {
            let new_len = arg.expect("setLength arg");
            let ge0 = self.add_data(Op::Cmp(CmpOp::Ge), IrType::Int, vec![new_len, zero], pc);
            self.graph.add(
                Op::Guard { bci: pc },
                IrType::Void,
                vec![ctrl, ge0],
                Some(pc),
            );
            let cnt = self.graph.add(
                Op::Load(MemKind::Int),
                IrType::Int,
                with_licensing_guard(vec![ctrl, self.mem, recv, count_idx], license),
                Some(pc),
            );
            self.mem = cnt;
            self.graph.field_decl_class.insert(cnt, b.class_id);
            self.insert_compact_field_row(cnt, b.count_compact_offset, false, b'I');
            let le_cnt = self.add_data(Op::Cmp(CmpOp::Le), IrType::Int, vec![new_len, cnt], pc);
            self.graph.add(
                Op::Guard { bci: pc },
                IrType::Void,
                vec![ctrl, le_cnt],
                Some(pc),
            );
            let st = self.graph.add(
                Op::Store(MemKind::Int),
                IrType::Memory,
                vec![ctrl, self.mem, recv, count_idx, new_len],
                Some(pc),
            );
            self.graph.field_decl_class.insert(st, b.class_id);
            self.insert_compact_field_row(st, b.count_compact_offset, false, b'I');
            self.mem = st;
            return true;
        }

        // append(C)Ljava/lang/StringBuilder;
        let ch = arg.expect("append(C) arg");
        let eight = self.iconst(8);
        let hi = self.add_data(Op::UShr, IrType::Int, vec![ch, eight], pc);
        let hi_eq0 = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![hi, zero], pc);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, hi_eq0],
            Some(pc),
        );

        let (coder_kind, coder_tag) = if b.coder_compact_is_byte {
            (MemKind::Byte, b'B')
        } else {
            (MemKind::Int, b'I')
        };
        let coder_idx = self.iconst(i64::from(b.coder_field_index));
        let coder = self.graph.add(
            Op::Load(coder_kind),
            IrType::Int,
            with_licensing_guard(vec![ctrl, self.mem, recv, coder_idx], license),
            Some(pc),
        );
        self.mem = coder;
        self.graph.field_decl_class.insert(coder, b.class_id);
        self.insert_compact_field_row(coder, b.coder_compact_offset, false, coder_tag);
        let coder_eq0 = self.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, zero], pc);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, coder_eq0],
            Some(pc),
        );

        let value_idx = self.iconst(i64::from(b.value_field_index));
        let val_arr = self.graph.add(
            Op::Load(MemKind::Ref),
            IrType::Ref,
            with_licensing_guard(vec![ctrl, self.mem, recv, value_idx], license),
            Some(pc),
        );
        self.mem = val_arr;
        self.graph.field_decl_class.insert(val_arr, b.class_id);
        self.insert_compact_field_row(val_arr, b.value_compact_offset, true, b'L');
        self.graph.byte_array_nodes.insert(val_arr);
        let null_ref = self.graph.add(Op::Const(0), IrType::Ref, vec![], None);
        let val_ne = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![val_arr, null_ref], pc);
        let val_guard = self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, val_ne],
            Some(pc),
        );

        let cnt = self.graph.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            with_licensing_guard(vec![ctrl, self.mem, recv, count_idx], license),
            Some(pc),
        );
        self.mem = cnt;
        self.graph.field_decl_class.insert(cnt, b.class_id);
        self.insert_compact_field_row(cnt, b.count_compact_offset, false, b'I');

        let cap = self.graph.add(
            Op::ArrayLength,
            IrType::Int,
            with_licensing_guard(vec![ctrl, self.mem, val_arr], val_guard),
            Some(pc),
        );
        self.mem = cap;

        let cnt_ge0 = self.add_data(Op::Cmp(CmpOp::Ge), IrType::Int, vec![cnt, zero], pc);
        self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, cnt_ge0],
            Some(pc),
        );
        let cnt_lt_cap = self.add_data(Op::Cmp(CmpOp::Lt), IrType::Int, vec![cnt, cap], pc);
        let _bounds_g = self.graph.add(
            Op::Guard { bci: pc },
            IrType::Void,
            vec![ctrl, cnt_lt_cap],
            Some(pc),
        );

        let arr_st = self.graph.add(
            Op::ArrayStore(MemKind::Byte),
            IrType::Memory,
            vec![ctrl, self.mem, val_arr, cnt, ch],
            Some(pc),
        );
        self.mem = arr_st;
        let one = self.iconst(1);
        let next_cnt = self.add_data(Op::Add, IrType::Int, vec![cnt, one], pc);
        let cnt_st = self.graph.add(
            Op::Store(MemKind::Int),
            IrType::Memory,
            vec![ctrl, self.mem, recv, count_idx, next_cnt],
            Some(pc),
        );
        self.graph.field_decl_class.insert(cnt_st, b.class_id);
        self.insert_compact_field_row(cnt_st, b.count_compact_offset, false, b'I');
        self.mem = cnt_st;
        self.push(recv);
        true
    }
}

#[cfg(test)]
#[path = "collection_intrinsics_tests.rs"]
mod tests;
