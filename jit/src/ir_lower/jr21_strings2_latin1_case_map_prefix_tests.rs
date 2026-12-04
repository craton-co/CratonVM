use super::*;
use crate::ir::IrBuilder;
use crate::ir_schedule;

fn no_helpers() -> JitRuntimeHelpers {
    // SAFETY: `JitRuntimeHelpers` is `#[repr(C)]` and every field is a `usize`, so all-zero is a valid value; the test wires only the slots it exercises.
    unsafe { std::mem::zeroed() }
}

const DESC: &str = "(Ljava/lang/String;[BLjava/util/Locale;)Ljava/lang/String;";


/// A compiled body held to the layout replacement epoch it baked: see the
/// comment in the test below.
struct EpochPinned<'a> {
    compile: Box<dyn Fn() -> CompiledMethod + 'a>,
    body: std::cell::RefCell<(CompiledMethod, u32)>,
}

impl<'a> EpochPinned<'a> {
    const TRIES: usize = 64;

    fn new(compile: impl Fn() -> CompiledMethod + 'a) -> Self {
        let compile: Box<dyn Fn() -> CompiledMethod + 'a> = Box::new(compile);
        let body = std::cell::RefCell::new(Self::compile_at_one_epoch(&*compile));
        Self { compile, body }
    }

    fn compile_at_one_epoch(compile: &dyn Fn() -> CompiledMethod) -> (CompiledMethod, u32) {
        for _ in 0..Self::TRIES {
            let epoch = cratonvm_types::layout_replace_epoch();
            let cm = compile();
            if cratonvm_types::layout_replace_epoch() == epoch {
                return (cm, epoch);
            }
        }
        panic!("the layout epoch kept moving under the compile");
    }

    /// # Safety
    ///
    /// `CompiledMethod::try_call_with_context`'s, with a null context, for
    /// every recompilation of the body.
    unsafe fn call(&self, args: &[i64]) -> i64 {
        let mut body = self.body.borrow_mut();
        for _ in 0..Self::TRIES {
            if cratonvm_types::layout_replace_epoch() != body.1 {
                *body = Self::compile_at_one_epoch(&*self.compile);
            }
            // SAFETY: this function's own contract.
            let r = unsafe { body.0.try_call_with_context(0, args) }.expect("call");
            if cratonvm_types::layout_replace_epoch() == body.1 {
                return r;
            }
        }
        panic!("the layout epoch kept moving under the test");
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
fn string_to_lower_case_locale_emits_language_screen_when_locale_layout_present() {
    extern "C" fn stub_dispatch(_ctx: i64, _method: usize, _args: *const i64) -> i64 {
        0
    }
    extern "C" fn stub_well_known(_ctx: i64, kind: i64) -> i64 {
        const COMPACT_STRINGS: &u8 = &1;
        if kind == crate::direct_helpers::WELL_KNOWN_COMPACT_STRINGS_FLAG {
            COMPACT_STRINGS as *const u8 as usize as i64
        } else {
            0
        }
    }

    const STR_CID: u32 = 0x0007_2001;
    const LOCALE_CID: u32 = 0x0007_2002;
    const BASE_CID: u32 = 0x0007_2003;

    if cratonvm_types::compact_field_count(STR_CID).is_none() {
        use cratonvm_types::FieldStorageKind as K;
        let hs = cratonvm_types::HEADER_SIZE as u32;
        cratonvm_types::register_class_layout(
            cratonvm_types::FIRST_LAYOUT_DOMAIN,
            STR_CID,
            std::sync::Arc::new(cratonvm_types::CompactLayout {
                field_disps: vec![hs, hs + 8, hs + 12],
                is_ref: vec![true, false, false],
                field_kinds: vec![K::Reference, K::Int, K::Byte],
                ref_disps: vec![hs],
                total_size: hs + 16,
            }),
        );
    }

    // aload_0; aload_1; invokevirtual #2; astore_2; aload_2; aload_1; invokevirtual #2; areturn
    let code = [0x2a, 0x2b, 0xb6, 0x00, 0x02, 0x4d, 0x2c, 0x2b, 0xb6, 0x00, 0x02, 0xb0];
    let info: &'static JitInvokeInfo = Box::leak(Box::new(JitInvokeInfo {
        class_name: "java/lang/String",
        method_name: "toLowerCase",
        descriptor: "(Ljava/util/Locale;)Ljava/lang/String;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    }));
    let mut invoke_info = HashMap::new();
    invoke_info.insert(2usize, (info as *const JitInvokeInfo as usize, 2usize, b'L'));
    invoke_info.insert(8usize, (info as *const JitInvokeInfo as usize, 2usize, b'L'));

    let base_layout = crate::tests::synthetic_string_layout(STR_CID);
    let loc_layout = crate::LocaleLanguageLayout {
        locale_class_id: LOCALE_CID,
        base_locale_offset: 16,
        base_locale_class_id: BASE_CID,
        language_offset: 24,
        plain_locale_fields: None,
    };

    const DUMMY_BOUNDS: &[usize; 6] = &[0x1000, 0x2000, 0, 0, 0, 0];
    let mut helpers = no_helpers();
    helpers.invoke_dispatch = stub_dispatch as *const () as usize;
    helpers.invoke_virtual_mic = stub_dispatch as *const () as usize;
    helpers.dispatch_threw = stub_dispatch as *const () as usize;
    helpers.frame_record = stub_dispatch as *const () as usize;
    helpers.tlab_cursor_offset_in_thread = 0x40;
    helpers.tlab_end_offset_in_thread = 0x48;
    helpers.g1_barrier_addr = 0;
    helpers.region_bounds_addr = DUMMY_BOUNDS.as_ptr() as usize;

    let mut direct = crate::DirectHelperTable::EMPTY;
    direct.well_known_class_id = stub_well_known as *const () as usize;
    direct.static_base_resolver_ctx = 1;

    let compile = |string_layout: crate::StringFieldLayout| {
        let mut builder = IrBuilder::new(2, 3);
        builder.set_param_types(&[IrType::Ref, IrType::Ref]);
        builder.set_invoke_info(invoke_info.clone());
        let _scope = CompileStringLayoutScope::enter(Some(string_layout));
        let mut graph = builder.build(&code, code.len()).expect("IR build");
        graph.string_layout = Some(string_layout);
        let schedule = ir_schedule::schedule(&graph);
        lower_inner_with_array_list(
            &direct,
            &graph,
            &schedule,
            2,
            3,
            &helpers,
            &HashMap::new(),
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &crate::ir::IrInlineFrameSites::default(),
            &HashMap::new(),
            &std::collections::HashSet::new(),
            None,
        )
        .expect("lowers")
    };

    let without_loc = compile(base_layout);
    let with_loc = compile(base_layout.with_locale_language(Some(loc_layout)));

    let has_cid = |m: &CompiledMethod, cid: u32| {
        let bytes = cid.to_le_bytes();
        m.code_bytes().windows(bytes.len()).any(|w| w == bytes)
    };
    assert!(!has_cid(&without_loc, LOCALE_CID));
    assert!(has_cid(&with_loc, LOCALE_CID));
    assert!(has_cid(&with_loc, BASE_CID));
}

