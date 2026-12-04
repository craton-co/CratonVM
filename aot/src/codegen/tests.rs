// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use cratonvm_jit_api::reloc::{HelperId, ImageObjectOffset};
use cratonvm_substrate::image::ImageHeader;
use cratonvm_types::compat::CompatibilityMode;
use object::{Object as _, ObjectSection as _, ObjectSymbol as _};

fn call_helper_body() -> (RecordingSink, HelperId) {
    let helper = HelperId::all().next().expect("a callable helper");
    let mut sink = RecordingSink::default();
    sink.put_bytes(&[0xE8]); // call rel32
    sink.put_pcrel32(RelocTarget::RuntimeHelper(helper))
        .unwrap();
    sink.put_bytes(&[0x48, 0xB8]); // movabs rax, imm64
    sink.put_abs64(RelocTarget::ImageHeapObject(ImageObjectOffset(32)))
        .unwrap();
    sink.put_bytes(&[0xC3]);
    (sink, helper)
}

#[test]
fn recording_sink_leaves_holes_where_relocations_go() {
    let (sink, helper) = call_helper_body();
    assert_eq!(sink.code.len(), 1 + 4 + 2 + 8 + 1);
    assert_eq!(
        sink.relocs,
        vec![
            RecordedReloc {
                offset: 1,
                target: RelocTarget::RuntimeHelper(helper),
                form: RelocForm::PcRel32,
            },
            RecordedReloc {
                offset: 7,
                target: RelocTarget::ImageHeapObject(ImageObjectOffset(32)),
                form: RelocForm::Abs64,
            },
        ]
    );
}

#[test]
fn written_object_carries_data_code_and_symbolic_relocations() {
    let (mut body, helper) = call_helper_body();
    body.safepoints.push(Safepoint {
        ret: 5,
        bci: 0,
        lines: Vec::new(),
        throwable_init: false,
        refs: vec![-8, -32],
    });
    let header = ImageHeader {
        compatibility_mode: CompatibilityMode::JdkOnly,
    };
    let header_blob = RecordingSink {
        code: header.encode().to_vec(),
        ..RecordingSink::default()
    };
    let mut meta = RecordingSink::default();
    meta.put_abs64(RelocTarget::SubstrateSymbol(gc::TEXT))
        .unwrap();
    for format in [BinaryFormat::Elf, BinaryFormat::Coff, BinaryFormat::MachO] {
        let funcs = [
            Function {
                name: "cvm_m0",
                body: &RecordingSink::default(),
            },
            Function {
                name: "cvm_m1",
                body: &body,
            },
        ];
        let data = [
            Data {
                section: ".craton.header",
                symbol: HEADER_SYMBOL,
                writable: false,
                body: &header_blob,
            },
            Data {
                section: META_SECTION,
                symbol: META_SYMBOL,
                writable: true,
                body: &meta,
            },
        ];
        let image = ImageObject {
            functions: &funcs,
            data: &data,
        };
        let bytes = write_object(format, &image).unwrap();
        let file = object::File::parse(&*bytes).unwrap();

        // Mach-O truncates section names to 16 bytes; match by data instead.
        let header_found = file
            .sections()
            .filter_map(|s| s.data().ok())
            .any(|d| ImageHeader::decode(d) == Ok(header));
        assert!(header_found, "{format:?}: no decodable header section");

        let names: Vec<String> = file
            .symbols()
            .filter_map(|s| s.name().ok().map(str::to_string))
            .collect();
        let has = |n: &str| names.iter().any(|s| s.trim_start_matches('_') == n);
        for n in [
            "cvm_m1",
            &helper.symbol(),
            "cvm_image_heap",
            gc::TEXT,
            gc::STACK_MAPS,
            META_SYMBOL,
        ] {
            assert!(has(n), "{format:?}: {n} missing from {names:?}");
        }

        // Two relocations in the code (the empty first function sits at 0,
        // so cvm_m1 starts at 0 too) and one in the meta block.
        let mut offsets: Vec<u64> = file
            .sections()
            .flat_map(|s| s.relocations().map(|(o, _)| o).collect::<Vec<_>>())
            .collect();
        offsets.sort_unstable();
        assert_eq!(offsets, vec![0, 1, 7], "{format:?}");
    }
}

fn point(ret: usize, bci: u32, refs: Vec<i32>) -> Safepoint {
    Safepoint {
        ret,
        bci,
        lines: vec![Line {
            method: 64,
            line: 1,
        }],
        throwable_init: false,
        refs,
    }
}

#[test]
fn frame_rows_key_call_sites_by_text_offset_and_carry_bci_function_and_refs() {
    let mut a = RecordingSink::default();
    a.safepoints.push(point(5, 3, vec![-8]));
    let mut b = RecordingSink::default();
    b.safepoints.push(point(9, 7, vec![-16, -24]));
    b.safepoints[0].lines.push(Line {
        method: 96,
        line: 2,
    });
    b.handlers.push(Handler {
        start: 0,
        end: 7,
        target: 40,
        class: 16,
        span: u32::MAX,
    });
    b.frame_bytes = 32;
    let funcs = [
        Function {
            name: "a",
            body: &a,
        },
        Function {
            name: "b",
            body: &b,
        },
    ];
    assert_eq!(
        stack_maps(&funcs, &[0, 32]),
        frames::encode(vec![
            Site {
                ret: 5,
                function: 0,
                bci: 3,
                refs: vec![-8],
                lines: vec![Line {
                    method: 64,
                    line: 1
                }],
                throwable_init: false,
            },
            Site {
                ret: 41,
                function: 1,
                bci: 7,
                refs: vec![-16, -24],
                lines: vec![
                    Line {
                        method: 64,
                        line: 1
                    },
                    Line {
                        method: 96,
                        line: 2
                    }
                ],
                throwable_init: false,
            },
        ])
    );
    assert_eq!(
        handler_table(&funcs, &[0, 32]),
        encode_table(&[Row {
            key: 1,
            extra: 32,
            offsets: vec![32, 0, 7, 40, 16, -1]
        }])
    );
}
