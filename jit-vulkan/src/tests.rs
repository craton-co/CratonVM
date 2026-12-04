use super::*;
use cratonvm_jit_cuda::emitter::{
    PtxKernel, PtxModule, PtxParam, PtxParamKind, RegDecl, RegKind, WorkBound,
};
use cratonvm_jit_cuda::kir::Body;

fn module(code: Body, params: Vec<(&str, PtxParamKind)>) -> PtxModule {
    PtxModule {
        sm_major: 7,
        sm_minor: 5,
        kernels: vec![PtxKernel {
            name: "k".into(),
            params: params
                .into_iter()
                .map(|(n, kind)| PtxParam {
                    name: n.into(),
                    kind,
                })
                .collect(),
            code,
            reg_decls: vec![RegDecl {
                kind: RegKind::S32,
                count: 1,
            }],
        }],
        writes_param_mask: 0,
        reads_param_mask: 0,
        work_bound: WorkBound::Unknown,
    }
}

fn reg(r: &str) -> Operand {
    Operand::Reg(r.into())
}

/// `out[tid] = a[tid] * s` over floats.
fn scale_kernel(op: FOp) -> PtxModule {
    let mut c = Body::new();
    c.push(Instr::ReadSpecial {
        dst: "%r0".into(),
        which: SpecialReg::ThreadIdxX,
    });
    c.push(Instr::LdParam {
        dst: "%f0".into(),
        ty: Ty::F32,
        param: ParamRef::Scalar(0),
    });
    c.push(Instr::LdParam {
        dst: "%rd0".into(),
        ty: Ty::U64,
        param: ParamRef::ArrayPtr(1),
    });
    c.push(Instr::ElementAddr {
        dst: "%rd1".into(),
        base: "%rd0".into(),
        index: "%r0".into(),
        elem_size: 4,
        param: Some(1),
    });
    c.push(Instr::LdGlobal {
        dst: "%f1".into(),
        ty: Ty::F32,
        addr: "%rd1".into(),
    });
    c.push(Instr::FArith {
        op,
        ty: Ty::F32,
        dst: "%f2".into(),
        a: reg("%f1"),
        b: reg("%f0"),
    });
    c.push(Instr::StGlobal {
        ty: Ty::F32,
        addr: "%rd1".into(),
        value: reg("%f2"),
    });
    c.push(Instr::Ret);
    module(
        c,
        vec![
            ("p0", PtxParamKind::F32),
            ("p1_ptr", PtxParamKind::U64Ptr),
            ("p1_len", PtxParamKind::S32),
            ("failure_flag", PtxParamKind::U64Ptr),
            ("tid_base", PtxParamKind::S32),
        ],
    )
}

#[test]
fn renders_a_spirv_1_3_module_with_the_entry_point() {
    let m = render_module(&scale_kernel(FOp::Mul), &VulkanTarget::default()).unwrap();
    assert_eq!(&m.words[..2], &[0x0723_0203, 0x0001_0300]);
    assert_eq!(m.kernel_names, vec!["k".to_string()]);
    assert!(
        m.caps.float_controls,
        "float kernel must pin denormal/NaN handling"
    );
    assert!(!m.caps.float64 && !m.caps.int64);
    // The entry-point name is in the binary.
    let bytes: Vec<u8> = m.words.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(bytes.windows(2).any(|w| w == b"k\0"));
}

#[test]
fn inexact_float_ops_are_refused_unless_approx() {
    let strict = VulkanTarget::default();
    let err = render_module(&scale_kernel(FOp::Div), &strict).unwrap_err();
    assert!(err.to_string().contains("division"), "{err}");
    let approx = VulkanTarget {
        approx_math: true,
        ..strict
    };
    render_module(&scale_kernel(FOp::Div), &approx).unwrap();
}

#[test]
fn float_kernels_need_float_controls_or_approx() {
    let no_fc = VulkanTarget {
        float_controls_f32: false,
        ..VulkanTarget::default()
    };
    let err = render_module(&scale_kernel(FOp::Mul), &no_fc).unwrap_err();
    assert!(err.to_string().contains("float_controls"), "{err}");
    let m = render_module(
        &scale_kernel(FOp::Mul),
        &VulkanTarget {
            approx_math: true,
            ..no_fc
        },
    )
    .unwrap();
    assert!(!m.caps.float_controls);
}

#[test]
fn unlifted_ptx_is_refused_by_name() {
    let mut c = Body::new();
    c.push(Instr::Raw(
        "    vote.sync.any.pred %p0, %p1, 0xffffffff;\n".into(),
    ));
    let err = render_module(&module(c, vec![]), &VulkanTarget::default()).unwrap_err();
    assert!(
        matches!(err, VulkanRenderError::Unstructured { .. }),
        "{err}"
    );
}

#[test]
fn long_kernels_need_shader_int64() {
    let mut c = Body::new();
    c.push(Instr::MovImm {
        dst: "%rl0".into(),
        ty: Ty::S64,
        imm: Imm::Int(7),
    });
    c.push(Instr::Ret);
    let no64 = VulkanTarget {
        int64: false,
        ..VulkanTarget::default()
    };
    let err = render_module(&module(c, vec![]), &no64).unwrap_err();
    assert!(err.to_string().contains("shaderInt64"), "{err}");
}

#[test]
fn scalar_args_overflowing_push_constants_are_refused() {
    let params = (0..20)
        .map(|i| {
            (
                Box::leak(format!("p{i}").into_boxed_str()) as &str,
                PtxParamKind::F64,
            )
        })
        .collect();
    let err = render_module(&module(Body::new(), params), &VulkanTarget::default()).unwrap_err();
    assert!(err.to_string().contains("maxPushConstantsSize"), "{err}");
}
