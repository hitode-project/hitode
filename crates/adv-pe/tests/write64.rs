use adv_pe::{
    Export, ExportTarget, Import, ImportModule, ImportName, Pe64Image, Pe64RuntimeFunction, dir,
    scn, write64::DllWriter64,
};

const PREFERRED: u64 = 0x1_8000_0000;
const CODE: u32 = scn::CNT_CODE | scn::MEM_READ | scn::MEM_EXECUTE;

fn u32_at(image: &Pe64Image<'_>, rva: u32) -> u32 {
    let mut word = [0; 4];
    image.read(rva, &mut word).unwrap();
    u32::from_le_bytes(word)
}

#[test]
fn dll_round_trips_every_directory_through_the_pe64_reader() {
    let mut writer = DllWriter64::new("roundtrip.dll", PREFERRED);
    let text = writer
        .section(".text", vec![0xc3; 64], 0x1000, CODE)
        .unwrap();
    writer.set_entry(text + 1);
    let mut data = vec![0; 0x1008];
    data[..8].copy_from_slice(&(PREFERRED + u64::from(text)).to_le_bytes());
    data[0x1000..].copy_from_slice(&(PREFERRED + u64::from(text) + 1).to_le_bytes());
    let data_rva = writer
        .section(".data", data, 0x2000, scn::MEM_READ | scn::MEM_WRITE | 0x40)
        .unwrap();
    // UNWIND_INFO version 1 without prolog or codes.
    let unwind = writer
        .section(".xdata", vec![1, 0, 0, 0], 4, scn::MEM_READ | 0x40)
        .unwrap();
    let named = |name: &str, ordinal, target| Export {
        name: Some(name.into()),
        ordinal,
        target,
    };
    writer
        .exports(&[
            named("Zed", 9, ExportTarget::Rva(text)),
            named("Alpha", 3, ExportTarget::Rva(text + 1)),
            named("Moved", 4, ExportTarget::Forwarder("other.Target".into())),
            Export {
                name: None,
                ordinal: 5,
                target: ExportTarget::Rva(data_rva),
            },
        ])
        .unwrap();
    let import = |name| Import { name, iat_rva: 0 };
    let assigned = writer
        .imports(&[
            ImportModule {
                dll: "kernel32.dll".into(),
                imports: vec![
                    import(ImportName::Name {
                        hint: 7,
                        name: "GetCurrentProcessId".into(),
                    }),
                    import(ImportName::Name {
                        hint: 0,
                        name: "Sleep".into(),
                    }),
                ],
            },
            ImportModule {
                dll: "other.dll".into(),
                imports: vec![import(ImportName::Ordinal(17))],
            },
        ])
        .unwrap();
    let functions = [
        Pe64RuntimeFunction {
            begin_rva: text + 16,
            end_rva: text + 32,
            unwind_data: unwind,
        },
        Pe64RuntimeFunction {
            begin_rva: text,
            end_rva: text + 16,
            unwind_data: unwind,
        },
    ];
    writer.runtime_functions(&functions).unwrap();
    writer.relocations(&[data_rva + 0x1000, data_rva]).unwrap();
    let bytes = writer.finish().unwrap();

    let image = Pe64Image::parse(&bytes).unwrap();
    let headers = image.headers();
    assert!(image.is_dll());
    assert_eq!(headers.image_base, PREFERRED);
    assert_eq!(headers.entry_rva, text + 1);
    assert_eq!(headers.characteristics, 0x2022);
    assert_eq!(
        (headers.stack_reserve, headers.heap_commit),
        (1 << 20, 4096)
    );
    assert_eq!(headers.sections[1].virtual_size, 0x2000);
    assert_eq!(u32_at(&image, data_rva + 0x1008), 0);
    assert_eq!(
        image
            .exports()
            .unwrap()
            .into_iter()
            .map(|e| (e.ordinal, e.name, e.target))
            .collect::<Vec<_>>(),
        [
            (3, Some("Alpha".into()), ExportTarget::Rva(text + 1)),
            (
                4,
                Some("Moved".into()),
                ExportTarget::Forwarder("other.Target".into())
            ),
            (9, Some("Zed".into()), ExportTarget::Rva(text)),
            (5, None, ExportTarget::Rva(data_rva)),
        ]
    );
    let imports = image.imports().unwrap();
    assert_eq!(imports.len(), 2);
    let iat = headers.dirs[dir::IAT];
    for (actual, expected) in imports.iter().zip(&assigned) {
        assert_eq!(actual.dll, expected.dll);
        assert_eq!(actual.imports.len(), expected.imports.len());
        for (actual, expected) in actual.imports.iter().zip(&expected.imports) {
            assert_eq!(actual.name, expected.name);
            assert_eq!(actual.iat_rva, expected.iat_rva);
            assert!(actual.iat_rva.is_multiple_of(8));
            assert!((iat.rva..iat.rva + iat.size).contains(&actual.iat_rva));
        }
    }
    assert_eq!(
        image.runtime_functions().unwrap(),
        [functions[1], functions[0]]
    );

    // Loading above and below the preferred base moves both pointers and the
    // mapped header's base.
    for base in [0x7ff6_1234_0000, 0x1000_0000] {
        let fixups = image.relocations_for(base).unwrap();
        assert_eq!(
            fixups.iter().map(|f| (f.rva, f.value)).collect::<Vec<_>>(),
            [
                (headers.nt_headers + 48, base),
                (data_rva, base + u64::from(text)),
                (data_rva + 0x1000, base + u64::from(text) + 1),
            ]
        );
    }
}

#[test]
fn position_independent_dll_can_still_move() {
    let mut writer = DllWriter64::new("leaf.dll", PREFERRED);
    writer.section(".text", vec![0xc3], 1, CODE).unwrap();
    let bytes = writer.finish().unwrap();
    let image = Pe64Image::parse(&bytes).unwrap();
    let base = 0x5_0000_0000;
    let fixups = image.relocations_for(base).unwrap();
    assert_eq!(fixups.len(), 1);
    assert_eq!(fixups[0].value, base);
}

#[test]
fn invalid_dll_input_is_an_error() {
    let mut writer = DllWriter64::new("bad.dll", PREFERRED);
    let text = writer.section(".text", vec![0xc3; 8], 8, CODE).unwrap();
    let function = |begin, end| Pe64RuntimeFunction {
        begin_rva: text + begin,
        end_rva: text + end,
        unwind_data: 0,
    };
    for functions in [vec![function(4, 4)], vec![function(0, 5), function(4, 8)]] {
        assert!(writer.runtime_functions(&functions).is_err());
    }
    let export = |ordinal| Export {
        name: None,
        ordinal,
        target: ExportTarget::Rva(text),
    };
    assert!(writer.exports(&[export(2), export(2)]).is_err());
    assert!(
        writer
            .section("much-too-long", Vec::new(), 1, scn::MEM_READ)
            .is_err()
    );
    for base in [PREFERRED + 0x1000, 0xffff_ffff_ffff_0000] {
        let mut writer = DllWriter64::new("bad.dll", base);
        writer.section(".text", vec![0xc3], 0x1_0000, CODE).unwrap();
        assert!(writer.finish().is_err());
    }
}
