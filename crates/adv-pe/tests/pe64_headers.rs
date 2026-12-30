//! Authored PE32+ headers and section metadata; no third-party executable bytes.

use adv_pe::{DataDir, Pe, Pe64Headers, Pe64Image, PeError, dir, scn};

const NT: usize = 0x80;
const OH: usize = NT + 24;
const OPTIONAL_SIZE: usize = 112 + 16 * 8;
const SECTION: usize = OH + OPTIONAL_SIZE;

fn field<const N: usize>(file: &mut [u8], offset: usize, bytes: [u8; N]) {
    file[offset..offset + N].copy_from_slice(&bytes);
}

fn headers() -> Vec<u8> {
    let mut file = vec![0; 0x400];
    field(&mut file, 0, *b"MZ");
    field(&mut file, 0x3c, (NT as u32).to_le_bytes());
    field(&mut file, NT, *b"PE\0\0");
    field(&mut file, NT + 4, 0x8664u16.to_le_bytes());
    field(&mut file, NT + 6, 1u16.to_le_bytes());
    field(&mut file, NT + 8, 0x1234_5678u32.to_le_bytes());
    field(&mut file, NT + 20, (OPTIONAL_SIZE as u16).to_le_bytes());
    field(&mut file, NT + 22, 0x22u16.to_le_bytes());

    field(&mut file, OH, 0x20bu16.to_le_bytes());
    field(&mut file, OH + 16, 0x1000u32.to_le_bytes());
    field(&mut file, OH + 24, 0x1_4000_0000u64.to_le_bytes());
    field(&mut file, OH + 32, 0x1000u32.to_le_bytes());
    field(&mut file, OH + 36, 0x200u32.to_le_bytes());
    field(&mut file, OH + 56, 0x3000u32.to_le_bytes());
    field(&mut file, OH + 60, 0x200u32.to_le_bytes());
    field(&mut file, OH + 68, 3u16.to_le_bytes());
    field(&mut file, OH + 70, 0x8160u16.to_le_bytes());
    field(&mut file, OH + 72, 0x2_0000_1000u64.to_le_bytes());
    field(&mut file, OH + 80, 0x1_0000_2000u64.to_le_bytes());
    field(&mut file, OH + 88, 0x4_0000_3000u64.to_le_bytes());
    field(&mut file, OH + 96, 0x3_0000_4000u64.to_le_bytes());
    field(&mut file, OH + 108, 16u32.to_le_bytes());
    field(
        &mut file,
        OH + 112 + 8 * dir::IMPORT,
        0x2000u32.to_le_bytes(),
    );
    field(&mut file, OH + 116 + 8 * dir::IMPORT, 40u32.to_le_bytes());
    field(&mut file, OH + 112 + 8 * 15, 0x2200u32.to_le_bytes());
    field(&mut file, OH + 116 + 8 * 15, 16u32.to_le_bytes());

    field(&mut file, SECTION, *b".text\0\0\0");
    field(&mut file, SECTION + 8, 0x20u32.to_le_bytes());
    field(&mut file, SECTION + 12, 0x1000u32.to_le_bytes());
    field(&mut file, SECTION + 16, 0x200u32.to_le_bytes());
    field(&mut file, SECTION + 20, 0x200u32.to_le_bytes());
    field(
        &mut file,
        SECTION + 36,
        (scn::CNT_CODE | scn::MEM_EXECUTE | scn::MEM_READ).to_le_bytes(),
    );
    file
}

#[test]
fn decodes_wide_fields_and_preserves_32_bit_relative_metadata() {
    let pe = Pe64Headers::parse(&headers()).unwrap();
    assert_eq!(pe.nt_headers, NT as u32);
    assert_eq!((pe.timestamp, pe.characteristics), (0x1234_5678, 0x22));
    assert_eq!((pe.image_base, pe.entry_rva), (0x1_4000_0000, 0x1000));
    assert_eq!((pe.size_of_image, pe.size_of_headers), (0x3000, 0x200));
    assert_eq!((pe.section_alignment, pe.file_alignment), (0x1000, 0x200));
    assert_eq!((pe.subsystem, pe.dll_characteristics), (3, 0x8160));
    assert_eq!(
        (
            pe.stack_reserve,
            pe.stack_commit,
            pe.heap_reserve,
            pe.heap_commit
        ),
        (0x2_0000_1000, 0x1_0000_2000, 0x4_0000_3000, 0x3_0000_4000)
    );
    assert_eq!(
        pe.dirs[dir::IMPORT],
        DataDir {
            rva: 0x2000,
            size: 40
        }
    );
    assert!(pe.dirs[15].is_present());
    assert_eq!(pe.sections.len(), 1);
    let section = &pe.sections[0];
    assert_eq!(section.name, ".text");
    assert_eq!(
        (section.virtual_address, section.mem_size()),
        (0x1000, 0x20)
    );
    assert_eq!((section.raw_offset, section.raw_size), (0x200, 0x200));
    assert!(section.is_executable());
}

#[test]
fn architecture_and_format_are_checked_without_widening_the_legacy_loader() {
    let mut file = headers();
    assert!(matches!(Pe::parse(&file), Err(PeError::NotI386(0x8664))));
    field(&mut file, OH, 0x10bu16.to_le_bytes());
    assert!(matches!(
        Pe64Headers::parse(&file),
        Err(PeError::Malformed(_))
    ));
    field(&mut file, OH, 0x20bu16.to_le_bytes());
    for machine in [0x14cu16, 0xaa64] {
        field(&mut file, NT + 4, machine.to_le_bytes());
        assert!(matches!(Pe64Headers::parse(&file), Err(PeError::NotAmd64(m)) if m == machine));
    }
}

#[test]
fn optional_header_and_section_table_require_complete_bytes() {
    let mut file = headers();
    for end in 0..SECTION + 40 {
        assert!(Pe64Headers::parse(&file[..end]).is_err(), "prefix {end:#x}");
    }
    assert!(Pe64Headers::parse(&file[..SECTION + 40]).is_ok());
    for size in [0u16, 2, 111] {
        field(&mut file, NT + 20, size.to_le_bytes());
        assert!(Pe64Headers::parse(&file).is_err(), "declared size {size}");
    }
}

#[test]
fn only_complete_declared_directory_entries_are_decoded() {
    let mut file = headers();
    field(&mut file, NT + 6, 0u16.to_le_bytes());
    field(&mut file, OH + 108, u32::MAX.to_le_bytes());
    for size in [
        112u16,
        127,
        128,
        OPTIONAL_SIZE as u16 - 1,
        OPTIONAL_SIZE as u16,
    ] {
        field(&mut file, NT + 20, size.to_le_bytes());
        let pe = Pe64Headers::parse(&file).unwrap();
        assert_eq!(pe.dirs[dir::IMPORT].is_present(), size >= 128);
        assert_eq!(pe.dirs[15].is_present(), size == OPTIONAL_SIZE as u16);
    }
}

#[test]
fn rejects_empty_or_wrapping_image_ranges() {
    let mut file = headers();
    field(&mut file, OH + 24, 0xffff_ffff_ffff_f000u64.to_le_bytes());
    assert!(Pe64Headers::parse(&file).is_err());
    field(&mut file, OH + 24, 0x1_4000_0000u64.to_le_bytes());
    field(&mut file, OH + 56, 0u32.to_le_bytes());
    assert!(Pe64Headers::parse(&file).is_err());
}

#[test]
fn preferred_layout_borrows_data_and_does_not_allocate_virtual_tails() {
    let mut file = headers();
    file[0x230] = 0x5a; // Raw padding in the final text page is preserved.
    let bss = SECTION + 40;
    field(&mut file, NT + 6, 2u16.to_le_bytes());
    field(&mut file, OH + 56, 0x4010_1000u32.to_le_bytes());
    field(&mut file, bss, *b".bss\0\0\0\0");
    field(&mut file, bss + 8, 0x4000_0010u32.to_le_bytes());
    field(&mut file, bss + 12, 0x10_0000u32.to_le_bytes());
    field(
        &mut file,
        bss + 36,
        (scn::MEM_READ | scn::MEM_WRITE).to_le_bytes(),
    );

    let image = Pe64Image::parse(&file).unwrap();
    assert_eq!(image.headers().image_base, 0x1_4000_0000);
    assert_eq!(image.mapped_size(), 0x4010_1000);
    assert!(!image.is_dll());
    let [head, text, zero] = image.regions() else {
        panic!("expected headers, text, and BSS");
    };
    assert_eq!((head.rva, head.characteristics), (0, scn::MEM_READ));
    assert_eq!(text.data.as_ptr(), file[0x200..].as_ptr());
    assert_eq!(
        (text.rva, text.virtual_size, text.data[0x30]),
        (0x1000, 0x1000, 0x5a)
    );
    assert_eq!(zero.rva, 0x10_0000);
    assert_eq!(zero.virtual_size, 0x4000_1000);
    assert!(zero.data.is_empty());
    let mut read = [0xff; 4];
    image.read(0x1030, &mut read).unwrap();
    assert_eq!(read, [0x5a, 0, 0, 0]);
    image.read(0x4010_0ffc, &mut read).unwrap();
    assert_eq!(read, [0; 4]);
    assert!(image.read(0x2000, &mut read).is_err()); // Unmapped gap.
    assert_eq!(read, [0; 4]);
}

#[test]
fn preferred_layout_rejects_missing_raw_bytes_and_invalid_virtual_extents() {
    let mut file = headers();
    assert!(Pe64Image::parse(&file[..0x3ff]).is_err());
    assert!(Pe64Image::parse(&file[..SECTION + 40]).is_err());
    for rva in [0u32, 0x1100, 0x3000, 0xffff_f000] {
        field(&mut file, SECTION + 12, rva.to_le_bytes());
        assert!(Pe64Image::parse(&file).is_err(), "RVA {rva:#x}");
    }
}

fn reloc_headers() -> Vec<u8> {
    let mut file = headers();
    let dir = OH + 112 + 8 * dir::BASERELOC;
    field(&mut file, dir, 0x1080u32.to_le_bytes());
    field(&mut file, dir + 4, 12u32.to_le_bytes());
    field(&mut file, 0x280, 0x1000u32.to_le_bytes());
    field(&mut file, 0x284, 12u32.to_le_bytes());
    field(&mut file, 0x288, 0xa020u16.to_le_bytes());
    field(&mut file, 0x220, 0x1_4000_0530u64.to_le_bytes());
    file
}

#[test]
fn dir64_rebase_plans_both_preferred_base_and_wide_pointer_updates() {
    let file = reloc_headers();
    let image = Pe64Image::parse(&file).unwrap();
    assert!(image.relocations_for(0x1_4000_0000).unwrap().is_empty());
    for base in [0x2_4000_0000, 0x0000_4000_0000] {
        let plan = image.relocations_for(base).unwrap();
        assert_eq!(
            plan,
            [
                adv_pe::Pe64Fixup {
                    rva: (OH + 24) as u32,
                    value: base
                },
                adv_pe::Pe64Fixup {
                    rva: 0x1020,
                    value: base + 0x530
                },
            ]
        );
    }
    let mut unchanged = [0; 8];
    image.read(0x1020, &mut unchanged).unwrap();
    assert_eq!(u64::from_le_bytes(unchanged), 0x1_4000_0530);
}

#[test]
fn dir64_rebase_requires_valid_bounded_disjoint_metadata() {
    let image_base = 0x2_4000_0000;
    assert!(
        Pe64Image::parse(&headers())
            .unwrap()
            .relocations_for(image_base)
            .is_err()
    );
    for (offset, bytes) in [
        (NT + 22, 0x23u16.to_le_bytes()), // RELOCS_STRIPPED
        (0x284, 7u16.to_le_bytes()),      // undersized block
        (0x284, 11u16.to_le_bytes()),     // incomplete entry
        (0x284, 14u16.to_le_bytes()),     // block exceeds declared directory
        (0x288, 0x3020u16.to_le_bytes()), // HIGHLOW is not supported on AMD64
        (0x288, 0xafffu16.to_le_bytes()), // 8-byte target crosses image region
        (0x28a, 0xa024u16.to_le_bytes()), // overlaps the first fixup
    ] {
        let mut file = reloc_headers();
        field(&mut file, offset, bytes);
        let image = Pe64Image::parse(&file).unwrap();
        assert!(
            image.relocations_for(image_base).is_err(),
            "field {offset:#x}"
        );

        let mut unchanged = [0; 8];
        image.read(0x1020, &mut unchanged).unwrap();
        assert_eq!(u64::from_le_bytes(unchanged), 0x1_4000_0530);
    }
}

fn import_headers() -> Vec<u8> {
    let mut file = headers();
    let dir = OH + 112 + 8 * dir::IMPORT;
    field(&mut file, dir, 0x1080u32.to_le_bytes());
    field(&mut file, dir + 4, 20u32.to_le_bytes());
    field(&mut file, 0x280, 0x10e0u32.to_le_bytes());
    field(&mut file, 0x28c, 0x1060u32.to_le_bytes());
    field(&mut file, 0x290, 0x1100u32.to_le_bytes());
    field(&mut file, 0x260, *b"fixture.dll\0");
    field(&mut file, 0x240, 27u16.to_le_bytes());
    field(&mut file, 0x242, *b"ReadThing\0");
    for at in [0x2e0, 0x300] {
        field(&mut file, at, 0x1040u64.to_le_bytes());
        field(&mut file, at + 8, 0x8000_0000_0000_0056u64.to_le_bytes());
    }
    file
}

#[test]
fn imports_decode_eight_byte_int_or_iat_entries() {
    let mut file = import_headers();
    for lookup in [0x10e0u32, 0] {
        field(&mut file, 0x280, lookup.to_le_bytes());
        let modules = Pe64Image::parse(&file).unwrap().imports().unwrap();
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].dll, "fixture.dll");
        let [name, ordinal] = modules[0].imports.as_slice() else {
            panic!("expected named and ordinal imports");
        };
        assert_eq!(
            name.name,
            adv_pe::ImportName::Name {
                hint: 27,
                name: "ReadThing".into()
            }
        );
        assert_eq!(ordinal.name, adv_pe::ImportName::Ordinal(0x56));
        assert_eq!((name.iat_rva, ordinal.iat_rva), (0x1100, 0x1108));
    }
}

#[test]
fn imports_accept_a_declared_empty_gnu_style_table() {
    let mut file = import_headers();
    file[0x280..0x298].fill(0);
    field(&mut file, OH + 116 + 8 * dir::IMPORT, 24u32.to_le_bytes());
    assert!(
        Pe64Image::parse(&file)
            .unwrap()
            .imports()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn imports_reject_wide_named_rvas_reserved_ordinal_bits_and_unmapped_slots() {
    let mut file = import_headers();
    for value in [0x1_0000_1040u64, 0x8000_0000_0001_0056] {
        field(&mut file, 0x2e0, value.to_le_bytes());
        assert!(Pe64Image::parse(&file).unwrap().imports().is_err());
    }
    field(&mut file, 0x2e0, 0x1040u64.to_le_bytes());
    for iat in [0x2000u32, 0x1ffc] {
        field(&mut file, 0x290, iat.to_le_bytes());
        assert!(Pe64Image::parse(&file).unwrap().imports().is_err());
    }
}

const TLS_BASE: u64 = 0x1_4000_0000;

fn tls_headers() -> Vec<u8> {
    let mut file = headers();
    let dir = OH + 112 + 8 * dir::TLS;
    field(&mut file, dir, 0x1180u32.to_le_bytes());
    field(&mut file, dir + 4, 40u32.to_le_bytes());
    field(&mut file, 0x380, (TLS_BASE + 0x1120).to_le_bytes());
    field(&mut file, 0x388, (TLS_BASE + 0x1124).to_le_bytes());
    field(&mut file, 0x390, (TLS_BASE + 0x1150).to_le_bytes());
    field(&mut file, 0x398, (TLS_BASE + 0x1160).to_le_bytes());
    field(&mut file, 0x3a0, 32u32.to_le_bytes());
    field(&mut file, 0x3a4, 0x0050_0000u32.to_le_bytes());
    field(&mut file, 0x360, (TLS_BASE + 0x1010).to_le_bytes());
    field(&mut file, 0x368, (TLS_BASE + 0x1030).to_le_bytes());
    file
}

#[test]
fn tls_keeps_wide_addresses_and_callback_order() {
    let file = tls_headers();
    let image = Pe64Image::parse(&file).unwrap();
    let tls = image.tls().unwrap().unwrap();
    assert_eq!(
        tls,
        adv_pe::Pe64Tls {
            raw_start_va: TLS_BASE + 0x1120,
            raw_end_va: TLS_BASE + 0x1124,
            index_va: TLS_BASE + 0x1150,
            callbacks_va: TLS_BASE + 0x1160,
            zero_fill: 32,
            characteristics: 0x0050_0000,
        }
    );
    assert_eq!(
        image.tls_callbacks(&tls).unwrap(),
        [TLS_BASE + 0x1010, TLS_BASE + 0x1030]
    );

    let mut empty = file;
    field(&mut empty, 0x398, 0u64.to_le_bytes());
    let image = Pe64Image::parse(&empty).unwrap();
    assert!(
        image
            .tls_callbacks(&image.tls().unwrap().unwrap())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn tls_checks_template_index_and_callback_list_boundaries() {
    let mut file = tls_headers();
    field(&mut file, 0x388, (TLS_BASE + 0x1110).to_le_bytes());
    assert!(Pe64Image::parse(&file).unwrap().tls().is_err());
    field(&mut file, 0x388, (TLS_BASE + 0x1124).to_le_bytes());
    field(&mut file, 0x390, 0x4000_1150u64.to_le_bytes());
    assert!(Pe64Image::parse(&file).unwrap().tls().is_err());
    field(&mut file, 0x390, (TLS_BASE + 0x1150).to_le_bytes());

    // A final non-null callback occupying the last eight bytes cannot read
    // its terminator in the following unmapped gap.
    file.resize(0x1200, 0);
    field(&mut file, SECTION + 16, 0x1000u32.to_le_bytes());
    field(&mut file, 0x398, (TLS_BASE + 0x1ff8).to_le_bytes());
    field(&mut file, 0x11f8, (TLS_BASE + 0x1010).to_le_bytes());
    let image = Pe64Image::parse(&file).unwrap();
    assert!(image.tls_callbacks(&image.tls().unwrap().unwrap()).is_err());
}

fn pdata_headers() -> Vec<u8> {
    let mut file = headers();
    let dir = OH + 112 + 8 * dir::EXCEPTION;
    field(&mut file, dir, 0x1180u32.to_le_bytes());
    field(&mut file, dir + 4, 24u32.to_le_bytes());
    for (offset, rva) in [
        (0x380, 0x1010u32),
        (0x384, 0x1018),
        (0x388, 0x11c0),
        (0x38c, 0x1020),
        (0x390, 0x102c),
        (0x394, 0x11e0),
    ] {
        field(&mut file, offset, rva.to_le_bytes());
    }
    file
}

#[test]
fn runtime_function_records_are_rvas_not_host_addresses() {
    let file = pdata_headers();
    let image = Pe64Image::parse(&file).unwrap();
    assert_eq!(
        image.runtime_functions().unwrap(),
        [
            adv_pe::Pe64RuntimeFunction {
                begin_rva: 0x1010,
                end_rva: 0x1018,
                unwind_data: 0x11c0
            },
            adv_pe::Pe64RuntimeFunction {
                begin_rva: 0x1020,
                end_rva: 0x102c,
                unwind_data: 0x11e0
            },
        ]
    );
}

#[test]
fn runtime_function_records_require_sorted_complete_mapped_extents() {
    let dir = OH + 112 + 8 * dir::EXCEPTION;
    for (offset, value) in [
        (dir + 4, 23u32), // Incomplete record.
        (dir, 0x1ff0),    // Directory extends into unmapped memory.
        (0x384, 0x1010),  // Empty function.
        (0x390, 0x2010),  // Function extends outside the section.
        (0x38c, 0x1000),  // Unsorted beginning.
    ] {
        let mut file = pdata_headers();
        field(&mut file, offset, value.to_le_bytes());
        assert!(
            Pe64Image::parse(&file)
                .unwrap()
                .runtime_functions()
                .is_err()
        );
    }
}

fn export_headers() -> Vec<u8> {
    let mut file = headers();
    let dir = OH + 112 + 8 * dir::EXPORT;
    field(&mut file, dir, 0x1100u32.to_le_bytes());
    field(&mut file, dir + 4, 0x100u32.to_le_bytes());
    for (off, value) in [
        (0x310, 7u32),
        (0x314, 4),
        (0x318, 3),
        (0x31c, 0x1130),
        (0x320, 0x1150),
        (0x324, 0x1160),
        (0x330, 0x1010),
        (0x334, 0x1020),
        (0x338, 0x1180),
        (0x350, 0x11a0),
        (0x354, 0x11b0),
        (0x358, 0x11c0),
    ] {
        field(&mut file, off, value.to_le_bytes());
    }
    field(&mut file, 0x364, 2u16.to_le_bytes());
    field(&mut file, 0x380, *b"other.func\0");
    field(&mut file, 0x3a0, *b"Alias\0");
    field(&mut file, 0x3b0, *b"Entry\0");
    field(&mut file, 0x3c0, *b"Forwarded\0");
    file
}

#[test]
fn exports_preserve_aliases_holes_ordinal_only_and_forwarders() {
    use adv_pe::ExportTarget::{Forwarder, Rva};

    let file = export_headers();
    let exports = Pe64Image::parse(&file).unwrap().exports().unwrap();
    let labels: Vec<_> = exports
        .iter()
        .map(|e| (e.ordinal, e.name.as_deref()))
        .collect();
    assert_eq!(
        labels,
        [
            (7, Some("Alias")),
            (7, Some("Entry")),
            (9, Some("Forwarded")),
            (8, None)
        ]
    );
    assert_eq!(exports[0].target, Rva(0x1010));
    assert_eq!(exports[1].target, Rva(0x1010));
    assert_eq!(exports[2].target, Forwarder("other.func".into()));
    assert_eq!(exports[3].target, Rva(0x1020));
}

#[test]
fn exports_validate_bounds_and_do_not_confuse_forwarders_with_code() {
    let mut file = export_headers();
    field(&mut file, 0x364, 4u16.to_le_bytes());
    assert!(Pe64Image::parse(&file).unwrap().exports().is_err());
    field(&mut file, 0x364, 2u16.to_le_bytes());
    field(&mut file, 0x330, 0x2000u32.to_le_bytes());
    assert!(Pe64Image::parse(&file).unwrap().exports().is_err());
    field(&mut file, 0x330, 0x1010u32.to_le_bytes());
    field(&mut file, OH + 116 + 8 * dir::EXPORT, 0x88u32.to_le_bytes());
    assert!(Pe64Image::parse(&file).unwrap().exports().is_err());
}
