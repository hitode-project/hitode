//! Authored PE32+ headers and section metadata; no third-party executable bytes.

use adv_pe::{
    DataDir, Pe, Pe64Headers, Pe64Image, Pe64RuntimeFunction, Pe64Tls, PeError, dir, scn,
};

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
    assert_eq!(image.preferred_image_base(), 0x1_4000_0000);
    assert_eq!(image.image_base(), 0x1_4000_0000);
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
fn adjacent_region_reads_span_contiguous_regions_and_reject_gaps() {
    let mut file = headers();
    file.resize(0x600, 0);
    // Headers cover 0x0000..0x1000 (0x200 initialized, 0xe00 zero tail).
    // .text covers 0x1000..0x2000 (0x200 initialized, 0xe00 zero tail).
    // .rdata covers 0x2000..0x3000 (0x200 initialized, 0xe00 zero tail).
    // .bss2 covers 0x4000..0x5000 (gap at 0x3000..0x4000).
    field(&mut file, NT + 6, 3u16.to_le_bytes());
    field(&mut file, OH + 56, 0x5000u32.to_le_bytes());
    field(&mut file, 0x200, [0x11, 0x22, 0x33, 0x44]);
    let rdata = SECTION + 40;
    field(&mut file, rdata, *b".rdata\0\0");
    field(&mut file, rdata + 8, 0x100u32.to_le_bytes());
    field(&mut file, rdata + 12, 0x2000u32.to_le_bytes());
    field(&mut file, rdata + 16, 0x200u32.to_le_bytes());
    field(&mut file, rdata + 20, 0x400u32.to_le_bytes());
    field(&mut file, rdata + 36, scn::MEM_READ.to_le_bytes());
    field(&mut file, 0x400, [0xaa, 0xbb, 0xcc, 0xdd]);
    let bss2 = SECTION + 80;
    field(&mut file, bss2, *b".bss2\0\0\0");
    field(&mut file, bss2 + 8, 0x100u32.to_le_bytes());
    field(&mut file, bss2 + 12, 0x4000u32.to_le_bytes());
    field(
        &mut file,
        bss2 + 36,
        (scn::MEM_READ | scn::MEM_WRITE).to_le_bytes(),
    );

    let image = Pe64Image::parse(&file).unwrap();

    // Crossing from header zero-fill tail into .text initialized bytes.
    let mut across_hdr_text = [0xff; 8];
    image.read(0x0ffc, &mut across_hdr_text).unwrap();
    assert_eq!(across_hdr_text, [0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44]);

    // Crossing from .text zero-fill tail into .rdata initialized bytes.
    let mut across_text_rdata = [0xff; 8];
    image.read(0x1ffc, &mut across_text_rdata).unwrap();
    assert_eq!(across_text_rdata, [0, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd]);

    // Crossing across three contiguous regions (headers -> .text -> .rdata).
    let mut across_three = vec![0xee; 0x1008];
    image.read(0x0ffc, &mut across_three).unwrap();
    assert_eq!(&across_three[..8], &[0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44]);
    assert_eq!(
        &across_three[0x1000..],
        &[0, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd]
    );

    // Crossing from .rdata into the unmapped gap at 0x3000 fails without touching `out`.
    let mut untouched = [0x77; 8];
    assert!(image.read(0x2ffc, &mut untouched).is_err());
    assert_eq!(untouched, [0x77; 8]);

    // Fully initialized region (no zero tail) crossing directly into an adjacent region.
    let mut full_file = headers();
    full_file.resize(0x1400, 0);
    field(&mut full_file, NT + 6, 2u16.to_le_bytes());
    field(&mut full_file, OH + 56, 0x3000u32.to_le_bytes());
    field(&mut full_file, SECTION + 8, 0x1000u32.to_le_bytes());
    field(&mut full_file, SECTION + 16, 0x1000u32.to_le_bytes());
    field(&mut full_file, 0x11fc, [0xde, 0xad, 0xbe, 0xef]);
    let second = SECTION + 40;
    field(&mut full_file, second, *b".text2\0\0");
    field(&mut full_file, second + 8, 0x100u32.to_le_bytes());
    field(&mut full_file, second + 12, 0x2000u32.to_le_bytes());
    field(&mut full_file, second + 16, 0x200u32.to_le_bytes());
    field(&mut full_file, second + 20, 0x1200u32.to_le_bytes());
    field(
        &mut full_file,
        second + 36,
        (scn::CNT_CODE | scn::MEM_EXECUTE | scn::MEM_READ).to_le_bytes(),
    );
    field(&mut full_file, 0x1200, [0xfe, 0xed, 0xfa, 0xce]);
    let full_image = Pe64Image::parse(&full_file).unwrap();
    let mut boundary = [0; 8];
    full_image.read(0x1ffc, &mut boundary).unwrap();
    assert_eq!(boundary, [0xde, 0xad, 0xbe, 0xef, 0xfe, 0xed, 0xfa, 0xce]);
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
    let mut image = Pe64Image::parse(&file).unwrap();
    assert!(image.relocations_for(0x1_4000_0000).unwrap().is_empty());
    for base in [0x2_4000_0000, 0x0000_4000_0000] {
        let plan = image.rebase(base).unwrap();
        assert_eq!(image.preferred_image_base(), 0x1_4000_0000);
        assert_eq!(image.headers().image_base, 0x1_4000_0000);
        assert_eq!(image.image_base(), base);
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
        // Planning fixups again after rebasing still uses preferred_image_base.
        assert_eq!(image.relocations_for(base).unwrap(), plan);
    }
    let mut unchanged = [0; 8];
    image.read(0x1020, &mut unchanged).unwrap();
    assert_eq!(u64::from_le_bytes(unchanged), 0x1_4000_0530);
}

#[test]
fn dir64_rebase_requires_valid_bounded_disjoint_metadata() {
    let image_base = 0x2_4000_0000;
    let plain = headers();
    let mut no_reloc = Pe64Image::parse(&plain).unwrap();
    assert!(no_reloc.rebase(image_base).is_err());
    assert_eq!(no_reloc.image_base(), no_reloc.preferred_image_base());
    for (offset, bytes) in [
        (NT + 22, 0x23u16.to_le_bytes()), // RELOCS_STRIPPED
        (0x284, 7u16.to_le_bytes()),      // undersized block
        (0x284, 11u16.to_le_bytes()),     // incomplete entry
        (0x284, 14u16.to_le_bytes()),     // block exceeds declared directory
        (0x288, 0x3020u16.to_le_bytes()), // HIGHLOW is not supported on AMD64
        (0x288, 0xafffu16.to_le_bytes()), // 8-byte target crosses unmapped gap
        (0x28a, 0xa024u16.to_le_bytes()), // overlaps the first fixup
    ] {
        let mut file = reloc_headers();
        field(&mut file, offset, bytes);
        let mut image = Pe64Image::parse(&file).unwrap();
        assert!(image.rebase(image_base).is_err(), "field {offset:#x}");
        assert_eq!(image.image_base(), image.preferred_image_base());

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

fn tls_reloc_headers() -> Vec<u8> {
    let mut file = tls_headers();
    let dir = OH + 112 + 8 * dir::BASERELOC;
    field(&mut file, dir, 0x1080u32.to_le_bytes());
    field(&mut file, dir + 4, 20u32.to_le_bytes());
    field(&mut file, 0x280, 0x1000u32.to_le_bytes());
    field(&mut file, 0x284, 20u32.to_le_bytes());
    for (slot, entry) in [0xa180u16, 0xa188, 0xa190, 0xa198, 0xa160, 0xa168]
        .into_iter()
        .enumerate()
    {
        field(&mut file, 0x288 + slot * 2, entry.to_le_bytes());
    }
    file
}

#[test]
fn tls_keeps_wide_addresses_and_callback_order() {
    let file = tls_headers();
    let image = Pe64Image::parse(&file).unwrap();
    let tls = image.tls().unwrap().unwrap();
    assert_eq!(
        tls,
        Pe64Tls {
            raw_start_va: TLS_BASE + 0x1120,
            raw_end_va: TLS_BASE + 0x1124,
            index_va: TLS_BASE + 0x1150,
            callbacks_va: TLS_BASE + 0x1160,
            zero_fill: 32,
            characteristics: 0x0050_0000,
        }
    );
    assert_eq!(tls.raw_rva_range(TLS_BASE).unwrap(), Some(0x1120..0x1124));
    assert_eq!(tls.index_rva(TLS_BASE).unwrap(), Some(0x1150));
    assert_eq!(tls.callbacks_rva(TLS_BASE).unwrap(), Some(0x1160));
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
fn tls_relocates_addresses_and_callbacks_after_rebase_or_explicit_load_base() {
    let file = tls_reloc_headers();
    let mut image = Pe64Image::parse(&file).unwrap();

    // Rebase both above and below the preferred image base.
    for load_base in [0x7ff7_1234_0000u64, 0x0000_2000_0000u64] {
        // Explicit base query works without mutating the image.
        let tls_explicit = image.tls_at(load_base).unwrap().unwrap();
        assert_eq!(
            tls_explicit,
            Pe64Tls {
                raw_start_va: load_base + 0x1120,
                raw_end_va: load_base + 0x1124,
                index_va: load_base + 0x1150,
                callbacks_va: load_base + 0x1160,
                zero_fill: 32,
                characteristics: 0x0050_0000,
            }
        );
        assert_eq!(
            image.tls_callbacks_at(&tls_explicit, load_base).unwrap(),
            [load_base + 0x1010, load_base + 0x1030]
        );
        assert_eq!(
            tls_explicit.raw_rva_range(load_base).unwrap(),
            Some(0x1120..0x1124)
        );
        assert_eq!(tls_explicit.index_rva(load_base).unwrap(), Some(0x1150));
        assert_eq!(tls_explicit.callbacks_rva(load_base).unwrap(), Some(0x1160));

        // Rebasing the image updates default tls()/tls_callbacks() while keeping preferred_image_base().
        let fixups = image.rebase(load_base).unwrap();
        assert!(!fixups.is_empty());
        assert_eq!(image.preferred_image_base(), TLS_BASE);
        assert_eq!(image.image_base(), load_base);
        let tls = image.tls().unwrap().unwrap();
        assert_eq!(tls, tls_explicit);
        assert_eq!(
            image.tls_callbacks(&tls).unwrap(),
            [load_base + 0x1010, load_base + 0x1030]
        );

        // Helper on Pe64Tls also rebases cleanly and preserves zero optional fields.
        let roundtrip = tls.rebased(load_base, TLS_BASE).unwrap();
        assert_eq!(roundtrip.raw_start_va, TLS_BASE + 0x1120);
        assert_eq!(roundtrip.callbacks_va, TLS_BASE + 0x1160);
    }

    // Optional zero fields stay zero when rebased.
    let zero_optional = Pe64Tls {
        raw_start_va: 0,
        raw_end_va: 0,
        index_va: TLS_BASE + 0x1150,
        callbacks_va: 0,
        zero_fill: 16,
        characteristics: 0,
    };
    let shifted = zero_optional.rebased(TLS_BASE, 0x2_0000_0000).unwrap();
    assert_eq!(shifted.raw_start_va, 0);
    assert_eq!(shifted.raw_end_va, 0);
    assert_eq!(shifted.index_va, 0x2_0000_1150);
    assert_eq!(shifted.callbacks_va, 0);
    assert_eq!(shifted.raw_rva_range(0x2_0000_0000).unwrap(), None);
    assert_eq!(shifted.callbacks_rva(0x2_0000_0000).unwrap(), None);
    assert!(image.tls_at(u64::MAX - 0x1000).is_err());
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
    assert!(
        Pe64Image::parse(&headers())
            .unwrap()
            .runtime_functions()
            .unwrap()
            .is_empty()
    );
    let mut file = pdata_headers();
    // Add a valid relocation directory so we can verify .pdata RVAs stay
    // base-independent across rebasing while VA helpers track image_base().
    let reloc_dir = OH + 112 + 8 * dir::BASERELOC;
    field(&mut file, reloc_dir, 0x1080u32.to_le_bytes());
    field(&mut file, reloc_dir + 4, 12u32.to_le_bytes());
    field(&mut file, 0x280, 0x1000u32.to_le_bytes());
    field(&mut file, 0x284, 12u32.to_le_bytes());
    field(&mut file, 0x288, 0xa020u16.to_le_bytes());
    field(&mut file, 0x220, 0x1_4000_1010u64.to_le_bytes());

    let mut image = Pe64Image::parse(&file).unwrap();
    let expected = [
        Pe64RuntimeFunction {
            begin_rva: 0x1010,
            end_rva: 0x1018,
            unwind_data: 0x11c0,
        },
        Pe64RuntimeFunction {
            begin_rva: 0x1020,
            end_rva: 0x102c,
            unwind_data: 0x11e0,
        },
    ];
    let functions = image.runtime_functions().unwrap();
    assert_eq!(functions, expected);
    assert!(functions[0].contains_rva(0x1010));
    assert!(functions[0].contains_rva(0x1017));
    assert!(!functions[0].contains_rva(0x1018));

    let load_base = 0x7ff6_0000_0000u64;
    image.rebase(load_base).unwrap();
    let rebased_functions = image.runtime_functions().unwrap();
    assert_eq!(rebased_functions, expected);
    assert_eq!(
        rebased_functions[1].begin_va(image.image_base()),
        Some(load_base + 0x1020)
    );
    assert_eq!(
        rebased_functions[1].end_va(image.image_base()),
        Some(load_base + 0x102c)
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

#[test]
fn directory_readers_span_contiguous_initialized_regions_and_reject_zero_fill_or_gaps() {
    // Two fully file-backed adjacent sections:
    // .text  at RVA 0x1000..0x2000, file offset 0x0200..0x1200 (0x1000 raw bytes)
    // .pdata at RVA 0x2000..0x3000, file offset 0x1200..0x1400 (0x0200 raw bytes)
    let mut file = headers();
    file.resize(0x1400, 0);
    field(&mut file, NT + 6, 2u16.to_le_bytes());
    field(&mut file, OH + 56, 0x3000u32.to_le_bytes());
    field(&mut file, SECTION + 8, 0x1000u32.to_le_bytes());
    field(&mut file, SECTION + 16, 0x1000u32.to_le_bytes());
    let pdata = SECTION + 40;
    field(&mut file, pdata, *b".pdata\0\0");
    field(&mut file, pdata + 8, 0x200u32.to_le_bytes());
    field(&mut file, pdata + 12, 0x2000u32.to_le_bytes());
    field(&mut file, pdata + 16, 0x200u32.to_le_bytes());
    field(&mut file, pdata + 20, 0x1200u32.to_le_bytes());
    field(&mut file, pdata + 36, scn::MEM_READ.to_le_bytes());

    // Place a 24-byte .pdata table at RVA 0x1ff4..0x200c so record 0 ends at 0x2000
    // and record 1 starts at 0x2000 across the section boundary.
    let exc_dir = OH + 112 + 8 * dir::EXCEPTION;
    field(&mut file, exc_dir, 0x1ff4u32.to_le_bytes());
    field(&mut file, exc_dir + 4, 24u32.to_le_bytes());
    field(&mut file, 0x11f4, 0x1010u32.to_le_bytes());
    field(&mut file, 0x11f8, 0x1020u32.to_le_bytes());
    field(&mut file, 0x11fc, 0x2080u32.to_le_bytes());
    field(&mut file, 0x1200, 0x1030u32.to_le_bytes());
    field(&mut file, 0x1204, 0x1040u32.to_le_bytes());
    field(&mut file, 0x1208, 0x20a0u32.to_le_bytes());

    let image = Pe64Image::parse(&file).unwrap();
    assert_eq!(
        image.runtime_functions().unwrap(),
        [
            Pe64RuntimeFunction {
                begin_rva: 0x1010,
                end_rva: 0x1020,
                unwind_data: 0x2080,
            },
            Pe64RuntimeFunction {
                begin_rva: 0x1030,
                end_rva: 0x1040,
                unwind_data: 0x20a0,
            },
        ]
    );

    // Also verify a 12-byte .reloc block at RVA 0x1ff8..0x2004 spanning the same boundary.
    let mut reloc_file = file.clone();
    let reloc_dir = OH + 112 + 8 * dir::BASERELOC;
    field(&mut reloc_file, reloc_dir, 0x1ff8u32.to_le_bytes());
    field(&mut reloc_file, reloc_dir + 4, 12u32.to_le_bytes());
    field(&mut reloc_file, 0x11f8, 0x1000u32.to_le_bytes());
    field(&mut reloc_file, 0x11fc, 12u32.to_le_bytes());
    field(&mut reloc_file, 0x1200, 0xa020u16.to_le_bytes());
    field(&mut reloc_file, 0x1202, 0u16.to_le_bytes());
    field(&mut reloc_file, 0x220, 0x1_4000_0500u64.to_le_bytes());
    let span_reloc = Pe64Image::parse(&reloc_file).unwrap();
    let fixups = span_reloc.relocations_for(0x2_4000_0000).unwrap();
    assert!(fixups.contains(&adv_pe::Pe64Fixup {
        rva: 0x1020,
        value: 0x2_4000_0500,
    }));

    // Shrinking .text raw_size introduces a zero-filled tail before 0x2000: MUST fail!
    let mut zero_tailed = file.clone();
    field(&mut zero_tailed, SECTION + 16, 0x0e00u32.to_le_bytes());
    assert!(
        Pe64Image::parse(&zero_tailed)
            .unwrap()
            .runtime_functions()
            .is_err()
    );
    let mut zero_tailed_reloc = reloc_file;
    field(
        &mut zero_tailed_reloc,
        SECTION + 16,
        0x0e00u32.to_le_bytes(),
    );
    assert!(
        Pe64Image::parse(&zero_tailed_reloc)
            .unwrap()
            .relocations_for(0x2_4000_0000)
            .is_err()
    );

    // Moving .pdata to 0x3000 introduces an unmapped gap at 0x2000: MUST fail!
    let mut gapped = file;
    field(&mut gapped, OH + 56, 0x4000u32.to_le_bytes());
    field(&mut gapped, pdata + 12, 0x3000u32.to_le_bytes());
    assert!(
        Pe64Image::parse(&gapped)
            .unwrap()
            .runtime_functions()
            .is_err()
    );
}

#[test]
fn exception_table_and_relocation_blocks_enforce_dword_alignment() {
    // Misaligned .pdata directory RVA (not a multiple of 4) must be rejected.
    let mut pdata_misaligned = pdata_headers();
    let exc_dir = OH + 112 + 8 * dir::EXCEPTION;
    field(&mut pdata_misaligned, exc_dir, 0x1182u32.to_le_bytes());
    assert!(
        Pe64Image::parse(&pdata_misaligned)
            .unwrap()
            .runtime_functions()
            .is_err()
    );

    // Misaligned .reloc directory RVA (not a multiple of 4) must be rejected.
    let mut reloc_dir_misaligned = reloc_headers();
    let reloc_dir = OH + 112 + 8 * dir::BASERELOC;
    field(
        &mut reloc_dir_misaligned,
        reloc_dir,
        0x1082u32.to_le_bytes(),
    );
    field(&mut reloc_dir_misaligned, 0x282, 0x1000u32.to_le_bytes());
    field(&mut reloc_dir_misaligned, 0x286, 12u32.to_le_bytes());
    field(&mut reloc_dir_misaligned, 0x28a, 0xa020u16.to_le_bytes());
    assert!(
        Pe64Image::parse(&reloc_dir_misaligned)
            .unwrap()
            .relocations_for(0x2_4000_0000)
            .is_err()
    );

    // Non-DWORD-aligned relocation SizeOfBlock (10 bytes: 8 header + 1 entry, no pad)
    // must be rejected both as a standalone block and when followed by a second block.
    let mut reloc_block_size_10 = reloc_headers();
    field(&mut reloc_block_size_10, reloc_dir + 4, 10u32.to_le_bytes());
    field(&mut reloc_block_size_10, 0x284, 10u32.to_le_bytes());
    assert!(
        Pe64Image::parse(&reloc_block_size_10)
            .unwrap()
            .relocations_for(0x2_4000_0000)
            .is_err()
    );

    let mut two_blocks_second_misaligned = reloc_headers();
    field(
        &mut two_blocks_second_misaligned,
        reloc_dir + 4,
        22u32.to_le_bytes(),
    );
    field(
        &mut two_blocks_second_misaligned,
        0x284,
        10u32.to_le_bytes(),
    );
    field(
        &mut two_blocks_second_misaligned,
        0x28a,
        0x1000u32.to_le_bytes(),
    );
    field(
        &mut two_blocks_second_misaligned,
        0x28e,
        12u32.to_le_bytes(),
    );
    field(
        &mut two_blocks_second_misaligned,
        0x292,
        0xa030u16.to_le_bytes(),
    );
    assert!(
        Pe64Image::parse(&two_blocks_second_misaligned)
            .unwrap()
            .relocations_for(0x2_4000_0000)
            .is_err()
    );
}

#[test]
fn import_and_tls_directories_reject_virtual_zero_fill_tails() {
    // .text has virtual_size 0x1000 (0x1000..0x2000) with only 0x200 initialized bytes
    // (0x1000..0x1200); RVA 0x1400 lies entirely in the zero-filled tail.
    let mut import_zero_tail = headers();
    let import_dir = OH + 112 + 8 * dir::IMPORT;
    field(&mut import_zero_tail, import_dir, 0x1400u32.to_le_bytes());
    field(&mut import_zero_tail, import_dir + 4, 40u32.to_le_bytes());
    assert!(
        Pe64Image::parse(&import_zero_tail)
            .unwrap()
            .imports()
            .is_err()
    );

    // Import descriptor inside initialized bytes whose INT points into zero-fill tail must also fail.
    let mut int_zero_tail = import_headers();
    field(&mut int_zero_tail, 0x280, 0x1400u32.to_le_bytes());
    assert!(Pe64Image::parse(&int_zero_tail).unwrap().imports().is_err());

    // TLS directory pointing into zero-fill tail must be rejected rather than reading all zeros.
    let mut tls_zero_tail = headers();
    let tls_dir = OH + 112 + 8 * dir::TLS;
    field(&mut tls_zero_tail, tls_dir, 0x1400u32.to_le_bytes());
    field(&mut tls_zero_tail, tls_dir + 4, 40u32.to_le_bytes());
    assert!(Pe64Image::parse(&tls_zero_tail).unwrap().tls().is_err());

    // TLS callback array pointing into zero-fill tail must be rejected.
    let mut tls_cb_zero_tail = tls_headers();
    field(
        &mut tls_cb_zero_tail,
        0x398,
        (TLS_BASE + 0x1400).to_le_bytes(),
    );
    let image = Pe64Image::parse(&tls_cb_zero_tail).unwrap();
    let tls = image.tls().unwrap().unwrap();
    assert!(image.tls_callbacks(&tls).is_err());

    // Valid TLS whose index_va lives in zero-filled BSS still succeeds.
    let mut tls_bss_index = tls_headers();
    field(&mut tls_bss_index, 0x390, (TLS_BASE + 0x1400).to_le_bytes());
    let bss_tls = Pe64Image::parse(&tls_bss_index)
        .unwrap()
        .tls()
        .unwrap()
        .unwrap();
    assert_eq!(bss_tls.index_rva(TLS_BASE).unwrap(), Some(0x1400));
}
