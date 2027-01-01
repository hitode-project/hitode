//! Synthetic AMD64 ELF64 metadata and relocation targets.

use adv_unix::elf64::parse;
use adv_unix::elf64_image::*;

const BASE: u64 = 0x1_4000_0000;
const LOAD: usize = 64;
const DYNAMIC: usize = LOAD + 56;
const TAGS: usize = 0x160;
const STRINGS: usize = 0x240;
const NAMES: &[u8] = b"\0libc.so.6\0libgcc_s.so.1\0ntdll.so\0";

fn field<const N: usize>(file: &mut [u8], offset: usize, bytes: [u8; N]) {
    file[offset..offset + N].copy_from_slice(&bytes);
}

fn tag(file: &mut [u8], idx: usize, kind: u64, value: u64) {
    let at = TAGS + idx * 16;
    field(file, at, kind.to_le_bytes());
    field(file, at + 8, value.to_le_bytes());
}

fn fixture() -> Vec<u8> {
    let mut file = vec![0; 0x300];
    field(&mut file, 0, *b"\x7fELF\x02\x01\x01");
    field(&mut file, 16, 3u16.to_le_bytes());
    field(&mut file, 18, 62u16.to_le_bytes());
    field(&mut file, 20, 1u32.to_le_bytes());
    field(&mut file, 32, 64u64.to_le_bytes());
    field(&mut file, 52, 64u16.to_le_bytes());
    field(&mut file, 54, 56u16.to_le_bytes());
    field(&mut file, 56, 2u16.to_le_bytes());
    field(&mut file, LOAD, 1u32.to_le_bytes());
    field(&mut file, LOAD + 4, 5u32.to_le_bytes());
    field(&mut file, LOAD + 16, BASE.to_le_bytes());
    field(&mut file, LOAD + 32, 0x300u64.to_le_bytes());
    field(&mut file, LOAD + 40, 0x2_0000_0000u64.to_le_bytes());
    field(&mut file, LOAD + 48, 0x1000u64.to_le_bytes());
    field(&mut file, DYNAMIC, 2u32.to_le_bytes());
    field(&mut file, DYNAMIC + 4, 6u32.to_le_bytes());
    field(&mut file, DYNAMIC + 8, (TAGS as u64).to_le_bytes());
    field(&mut file, DYNAMIC + 16, (BASE + TAGS as u64).to_le_bytes());
    field(&mut file, DYNAMIC + 32, 96u64.to_le_bytes());
    field(&mut file, DYNAMIC + 40, 96u64.to_le_bytes());
    field(&mut file, DYNAMIC + 48, 8u64.to_le_bytes());

    tag(&mut file, 0, 1, 1);
    tag(&mut file, 1, 1, 11);
    tag(&mut file, 2, 14, 25);
    tag(&mut file, 3, 5, BASE + STRINGS as u64);
    tag(&mut file, 4, 10, NAMES.len() as u64);
    tag(&mut file, 5, 0, 0);
    file[STRINGS..STRINGS + NAMES.len()].copy_from_slice(NAMES);
    file
}

#[test]
fn borrows_sparse_wide_segments_and_reads_dynamic_dependency_names() {
    let file = fixture();
    let obj = parse(&file).unwrap();
    let [load] = obj.segments.as_slice() else {
        panic!("expected one sparse load segment");
    };
    assert_eq!(load.virtual_address, BASE);
    assert_eq!(load.memory_size, 0x2_0000_0000);
    assert_eq!(
        (load.file_offset, load.flags, load.alignment),
        (0, 5, 0x1000)
    );
    assert_eq!(load.data.as_ptr(), file.as_ptr());
    assert_eq!(load.data.len(), 0x300);
    assert_eq!(
        obj.dynamic().find(|entry| entry.tag == 5).unwrap().value,
        BASE + STRINGS as u64
    );
    let needed = obj.needed().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(needed, [b"libc.so.6".as_slice(), b"libgcc_s.so.1"]);
    assert_eq!(obj.soname().unwrap(), Some(b"ntdll.so".as_slice()));
}

#[test]
fn rejects_incompatible_or_out_of_bounds_layouts() {
    let mut file = fixture();
    file[4] = 1;
    assert!(parse(&file).is_err());
    file[4] = 2;
    field(&mut file, 18, 3u16.to_le_bytes());
    assert!(parse(&file).is_err());
    field(&mut file, 18, 62u16.to_le_bytes());
    assert!(parse(&file[..0x2ff]).is_err());
    field(&mut file, LOAD + 40, 0x100u64.to_le_bytes());
    assert!(parse(&file).is_err());
}

#[test]
fn dynamic_metadata_must_use_checked_file_mappings_and_terminate() {
    let mut file = fixture();
    field(&mut file, DYNAMIC + 8, (TAGS as u64 + 8).to_le_bytes());
    assert!(parse(&file).is_err());
    field(&mut file, DYNAMIC + 8, (TAGS as u64).to_le_bytes());
    tag(&mut file, 5, 1, 1);
    assert!(parse(&file).is_err());
    tag(&mut file, 5, 0, 0);
    tag(&mut file, 3, 5, BASE + 0x300);
    assert!(parse(&file).is_err());
    tag(&mut file, 3, 5, BASE + STRINGS as u64);
    tag(&mut file, 4, 10, 6);
    assert!(parse(&file).unwrap().needed().next().unwrap().is_err());
}

const SYMBOLS: usize = 0x300;
const HASH: usize = 0x400;
const RELA: usize = 0x480;
const TARGET: u64 = 0x4000_0000_0000;
const BIAS: u64 = 0x3_0000_0000;

fn image_fixture() -> Vec<u8> {
    let mut file = fixture();
    file.resize(0x600, 0);
    field(&mut file, 56, 4u16.to_le_bytes());
    field(&mut file, LOAD + 32, 0x600u64.to_le_bytes());
    let bss = DYNAMIC + 56;
    field(&mut file, bss, 1u32.to_le_bytes());
    field(&mut file, bss + 16, TARGET.to_le_bytes());
    field(&mut file, bss + 40, 0x1000u64.to_le_bytes());
    let tls = bss + 56;
    field(&mut file, tls, 7u32.to_le_bytes());
    field(&mut file, tls + 8, 0x580u64.to_le_bytes());
    field(&mut file, tls + 16, (BASE + 0x580).to_le_bytes());
    field(&mut file, tls + 32, 8u64.to_le_bytes());
    field(&mut file, tls + 40, 64u64.to_le_bytes());
    field(&mut file, tls + 48, 16u64.to_le_bytes());
    field(&mut file, DYNAMIC + 32, 224u64.to_le_bytes());
    field(&mut file, DYNAMIC + 40, 224u64.to_le_bytes());
    tag(&mut file, 5, 6, BASE + SYMBOLS as u64);
    tag(&mut file, 6, 11, 24);
    tag(&mut file, 7, 4, BASE + HASH as u64);
    tag(&mut file, 8, 7, BASE + RELA as u64);
    tag(&mut file, 9, 8, 24);
    tag(&mut file, 10, 9, 24);
    field(&mut file, HASH, 1u32.to_le_bytes());
    field(&mut file, HASH + 4, 3u32.to_le_bytes());
    field(&mut file, SYMBOLS + 24, 1u32.to_le_bytes());
    file[SYMBOLS + 28] = 0x12; // global undefined FUNC
    field(&mut file, SYMBOLS + 48, 11u32.to_le_bytes());
    file[SYMBOLS + 52] = 0x16; // global TLS
    field(&mut file, SYMBOLS + 54, 1u16.to_le_bytes());
    field(&mut file, SYMBOLS + 56, 12u64.to_le_bytes());
    relocation(&mut file, 0, R_X86_64_PC32, 1, -4);
    file
}

fn relocation(file: &mut [u8], i: usize, kind: u32, symbol: u32, addend: i64) {
    let at = RELA + i * 24;
    field(file, at, (TARGET + 8 * i as u64).to_le_bytes());
    field(file, at + 8, kind.to_le_bytes());
    field(file, at + 12, symbol.to_le_bytes());
    field(file, at + 16, addend.to_le_bytes());
}

// spec: WINE-UNIX-1
#[test]
fn pc32_checks_the_signed_result_and_writes_only_four_bytes_in_sparse_bss() {
    let file = image_fixture();
    let image = load(&file).unwrap();
    assert_eq!(image.object.segments[0].data.as_ptr(), file.as_ptr());
    assert!(image.object.segments[1].data.is_empty());
    let place = BIAS + TARGET;
    for delta in [
        i32::MIN as i64 - 1,
        i32::MIN as i64,
        i32::MAX as i64,
        i32::MAX as i64 + 1,
    ] {
        let mut writes = vec![];
        let result = image.relocate(
            BIAS,
            None,
            |_| {
                Some(Definition::Address(
                    (place + 4).checked_add_signed(delta).unwrap(),
                ))
            },
            |address, bytes| {
                writes.push((address, bytes.to_vec()));
                Ok(())
            },
        );
        if let Ok(expected) = i32::try_from(delta) {
            result.unwrap();
            assert_eq!(writes, [(place, expected.to_le_bytes().to_vec())]);
        } else {
            assert!(result.is_err());
            assert!(writes.is_empty());
        }
    }
}

// spec: WINE-UNIX-1, WINE-UNIX-2
#[test]
fn tls_relocations_use_the_defining_module_and_fs_displacement() {
    let mut file = image_fixture();
    tag(&mut file, 9, 8, 96);
    relocation(&mut file, 0, R_X86_64_DTPMOD64, 0, 0);
    relocation(&mut file, 1, R_X86_64_DTPMOD64, 2, 0);
    relocation(&mut file, 2, R_X86_64_DTPOFF64, 2, 4);
    relocation(&mut file, 3, R_X86_64_TPOFF64, 2, -4);
    let image = load(&file).unwrap();
    let template = image.object.tls.unwrap();
    assert_eq!(template.data.as_ptr(), file[0x580..].as_ptr());
    assert_eq!((template.memory_size, template.alignment), (64, 16));
    let local = TlsLayout {
        module_id: 3,
        tp_offset: Some(-64),
    };
    let imported = Definition::Tls {
        layout: TlsLayout {
            module_id: 7,
            tp_offset: Some(-128),
        },
        offset: 20,
    };
    for (definition, expected) in [(None, [3, 3, 16, -56]), (Some(imported), [3, 7, 24, -112])] {
        let mut values = Vec::new();
        image
            .relocate(
                BIAS,
                Some(local),
                |_| definition,
                |address, data| {
                    assert_eq!(address, BIAS + TARGET + 8 * values.len() as u64);
                    values.push(i64::from_le_bytes(data.try_into().unwrap()));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(values, expected);
    }
}

// spec: WINE-UNIX-2
#[test]
fn symbol_scope_controls_exports_and_interposition() {
    let mut file = image_fixture();
    relocation(&mut file, 0, R_X86_64_GLOB_DAT, 1, 0);
    file[SYMBOLS + 28] = 0x22; // weak undefined
    let image = load(&file).unwrap();
    image
        .relocate(
            BIAS,
            None,
            |_| None,
            |_, data| {
                assert_eq!(data, &[0; 8]);
                Ok(())
            },
        )
        .unwrap();
    field(&mut file, SYMBOLS + 30, 1u16.to_le_bytes());
    field(&mut file, SYMBOLS + 32, (BASE + 16).to_le_bytes());
    for (info, visibility, exported, preemptible) in [
        (0x02, 0, false, false),
        (0x13, 0, false, false),
        (0x12, 2, false, false),
        (0x11, 3, true, false),
        (0x22, 0, true, true),
    ] {
        file[SYMBOLS + 28] = info;
        file[SYMBOLS + 29] = visibility;
        let image = load(&file).unwrap();
        assert_eq!(image.exports().any(|s| s.name == b"libc.so.6"), exported);
        image
            .relocate(
                BIAS,
                None,
                |_| Some(Definition::Address(99)),
                |_, data| {
                    assert_eq!(
                        u64::from_le_bytes(data.try_into().unwrap()),
                        if preemptible { 99 } else { BIAS + BASE + 16 }
                    );
                    Ok(())
                },
            )
            .unwrap();
    }
}

// spec: WINE-UNIX-1
#[test]
fn rejects_incomplete_rela_tables_overflows_and_non_file_metadata() {
    for (index, kind, value) in [
        (8, 7, TARGET),
        (8, 7, BASE + 0x5f0),
        (9, 8, 25),
        (9, 8, u64::MAX),
        (10, 9, 16),
        (10, 0, 0),
        (9, 0, 0),
        (6, 11, 32),
        (11, 23, BASE + RELA as u64),
    ] {
        let mut file = image_fixture();
        tag(&mut file, index, kind, value);
        assert!(load(&file).is_err());
    }
    for (at, value) in [
        (HASH + 4, u32::MAX),
        (RELA + 12, u32::MAX),
        (SYMBOLS + 24, u32::MAX),
    ] {
        let mut file = image_fixture();
        field(&mut file, at, value.to_le_bytes());
        assert!(load(&file).is_err());
    }
    let mut file = image_fixture();
    field(&mut file, RELA, (TARGET + 0xffd).to_le_bytes());
    assert!(load(&file).is_err());
    field(&mut file, RELA, (TARGET - 1).to_le_bytes());
    assert!(load(&file).is_err());
}

// spec: WINE-UNIX-1
#[test]
fn gnu_hash_counts_the_last_chain_within_its_load_segment() {
    let mut file = image_fixture();
    tag(&mut file, 7, 0x6fff_fef5, BASE + HASH as u64);
    for (offset, value) in [(4, 2u32), (8, 1), (24, 2), (28, 1)] {
        field(&mut file, HASH + offset, value.to_le_bytes());
    }
    assert_eq!(load(&file).unwrap().symbols.len(), 3);
    for index in [1u32, u32::MAX] {
        field(&mut file, HASH + 24, index.to_le_bytes());
        assert!(load(&file).is_err());
    }
    field(&mut file, HASH + 8, 0x8000_0000u32.to_le_bytes());
    assert!(load(&file).is_err());
}

// spec: WINE-UNIX-1
#[test]
fn rejects_each_packed_relocation_tag_even_without_a_complete_table() {
    for kind in [35, 36, 37] {
        let mut file = image_fixture();
        tag(&mut file, 11, kind, 8);
        assert_eq!(
            load(&file).unwrap_err(),
            adv_unix::elf64::Error::Invalid("unsupported RELR table")
        );
    }
}

// spec: WINE-UNIX-2
#[test]
fn missing_weak_tls_has_no_defining_module_and_leaves_the_slots_untouched() {
    let mut file = image_fixture();
    file[SYMBOLS + 52] = 0x26; // STB_WEAK | STT_TLS
    field(&mut file, SYMBOLS + 54, 0u16.to_le_bytes());
    field(&mut file, SYMBOLS + 56, 0u64.to_le_bytes());
    tag(&mut file, 9, 8, 72);
    relocation(&mut file, 0, R_X86_64_DTPMOD64, 2, 0);
    relocation(&mut file, 1, R_X86_64_DTPOFF64, 2, 4);
    relocation(&mut file, 2, R_X86_64_TPOFF64, 2, -4);
    let image = load(&file).unwrap();
    image
        .relocate(BIAS, None, |_| None, |_, _| panic!("unexpected TLS write"))
        .unwrap();
    let layout = TlsLayout {
        module_id: 4,
        tp_offset: Some(-64),
    };
    let mut writes = Vec::new();
    image
        .relocate(
            BIAS,
            None,
            |_| Some(Definition::Tls { layout, offset: 12 }),
            |_, bytes| {
                writes.push(i64::from_le_bytes(bytes.try_into().unwrap()));
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(writes, [4, 16, -56]);
}

// spec: WINE-UNIX-2
#[test]
fn never_binds_an_ifunc_resolver_as_a_function_address() {
    let mut file = image_fixture();
    field(&mut file, SYMBOLS + 30, 1u16.to_le_bytes());
    file[SYMBOLS + 28] = 0x1a;
    assert_eq!(
        load(&file).unwrap_err(),
        adv_unix::elf64::Error::Invalid("unsupported GNU IFUNC relocation")
    );
}

// spec: WINE-UNIX-1
#[test]
fn relocation_indices_cannot_extend_the_dynamic_symbol_table() {
    let mut file = image_fixture();
    tag(&mut file, 7, 39, 72); // DT_SYMTABSZ, without either hash
    assert_eq!(load(&file).unwrap().symbols.len(), 3);
    for size in [24, 71, 73] {
        tag(&mut file, 7, 39, size);
        assert!(load(&file).is_err());
    }
    tag(&mut file, 7, 12, BASE); // no source of symbol count
    assert!(load(&file).is_err());
    tag(&mut file, 7, 4, BASE + HASH as u64);
    tag(&mut file, 11, 39, 48);
    assert!(load(&file).is_err()); // DT_HASH disagrees with DT_SYMTABSZ
    tag(&mut file, 11, 0, 0);
    relocation(&mut file, 0, R_X86_64_PC32, 3, 0);
    assert!(load(&file).is_err()); // index 3 points at plausible zero bytes
    tag(&mut file, 7, 0x6fff_fef5, BASE + HASH as u64);
    field(&mut file, HASH + 8, 1u32.to_le_bytes());
    assert!(load(&file).is_err()); // empty GNU hash, first = 3
    relocation(&mut file, 0, R_X86_64_PC32, 1, 0);
    assert_eq!(load(&file).unwrap().symbols.len(), 3);
}

const SECTIONS: usize = 0x600;
const DYNSYM: usize = SECTIONS + 64;

fn empty_gnu_hash_with_dynsym() -> Vec<u8> {
    let mut file = image_fixture();
    tag(&mut file, 7, 0x6fff_fef5, BASE + HASH as u64);
    field(&mut file, HASH + 4, 1u32.to_le_bytes()); // symoffset
    field(&mut file, HASH + 8, 1u32.to_le_bytes()); // bloom size

    // A null section and SHT_DYNSYM outside the mapped segment.
    file.resize(DYNSYM + 64, 0);
    field(&mut file, 40, (SECTIONS as u64).to_le_bytes());
    field(&mut file, 58, 64u16.to_le_bytes());
    field(&mut file, 60, 2u16.to_le_bytes());
    field(&mut file, DYNSYM + 4, 11u32.to_le_bytes());
    field(
        &mut file,
        DYNSYM + 16,
        (BASE + SYMBOLS as u64).to_le_bytes(),
    );
    field(&mut file, DYNSYM + 24, (SYMBOLS as u64).to_le_bytes());
    field(&mut file, DYNSYM + 32, 48u64.to_le_bytes());
    field(&mut file, DYNSYM + 56, 24u64.to_le_bytes());
    file
}

// spec: WINE-UNIX-1, WINE-UNIX-2
#[test]
fn empty_gnu_hash_uses_only_a_matching_file_backed_dynamic_symbol_section() {
    let mut file = empty_gnu_hash_with_dynsym();
    let mut stripped = file.clone();
    field(&mut stripped, 40, 0u64.to_le_bytes());
    field(&mut stripped, 60, 0u16.to_le_bytes());
    assert!(load(&stripped).is_err()); // no independent bound for import 1

    let image = load(&file).unwrap();
    assert_eq!(image.symbols.len(), 2);
    assert_eq!(image.symbols[1].section, 0);
    assert_eq!(image.relocations[0].symbol, 1);
    for (offset, value) in [
        (40, u64::MAX),
        (DYNSYM + 16, BASE + SYMBOLS as u64 + 24),
        (DYNSYM + 24, SYMBOLS as u64 + 24),
        (DYNSYM + 32, 49),
        (DYNSYM + 32, 0x318), // beyond the file-backed part of PT_LOAD
        (DYNSYM + 56, 16),
    ] {
        let mut bad = file.clone();
        field(&mut bad, offset, value.to_le_bytes());
        assert!(load(&bad).is_err());
    }
    relocation(&mut file, 0, R_X86_64_PC32, 2, 0);
    assert_eq!(
        load(&file).unwrap_err(),
        adv_unix::elf64::Error::Invalid("relocation symbol index")
    );
}

// spec: WINE-UNIX-1, WINE-UNIX-2
#[test]
fn empty_gnu_hash_uses_the_extended_section_count() {
    let mut file = empty_gnu_hash_with_dynsym();
    field(&mut file, 60, 0u16.to_le_bytes());
    field(&mut file, SECTIONS + 32, 2u64.to_le_bytes());
    let image = load(&file).unwrap();
    assert_eq!(image.symbols.len(), 2);
    assert_eq!(image.relocations[0].symbol, 1);

    assert!(load(&file[..SECTIONS + 63]).is_err());
    for count in [0, 1, 3, u64::MAX / 64, u64::MAX] {
        field(&mut file, SECTIONS + 32, count.to_le_bytes());
        assert!(load(&file).is_err());
    }
}

// spec: WINE-UNIX-1, WINE-UNIX-2
#[test]
fn empty_gnu_hash_rejects_dynsym_in_reserved_section_zero() {
    let mut file = empty_gnu_hash_with_dynsym();
    file.copy_within(DYNSYM..DYNSYM + 64, SECTIONS);
    field(&mut file, 60, 1u16.to_le_bytes());
    assert!(load(&file).is_err());
}

// spec: WINE-UNIX-1, WINE-UNIX-2, WINE-SYS-9
#[test]
fn live_export_receives_ms_arguments_and_private_elf_tls() {
    use adv_cpu::{GuestAbi, GuestVa};
    use adv_machine::amd64::{Machine64, Placement, RSP, RX, Stack64, Stop64};
    use adv_unix::{
        Elf64Session,
        sysv64::{Call, Class, Eightbyte},
    };

    let mut file = image_fixture();
    field(&mut file, LOAD + 40, 4096u64.to_le_bytes());
    field(&mut file, DYNAMIC + 56 + 4, 6u32.to_le_bytes());
    field(&mut file, STRINGS + 1, *b"sum\0");
    field(&mut file, SYMBOLS + 30, 1u16.to_le_bytes());
    field(&mut file, SYMBOLS + 32, (BASE + 0x5a0).to_le_bytes());
    field(&mut file, 0x580, 23u64.to_le_bytes());
    relocation(&mut file, 0, R_X86_64_TPOFF64, 2, -12);
    relocation(&mut file, 1, R_X86_64_JUMP_SLOT, 1, 0);
    tag(&mut file, 9, 8, 48);
    // Return AL + RDI + RSI + FS:[-64], spilling to the red zone.
    field(
        &mut file,
        0x5a0,
        [
            0x0f, 0xb6, 0xc0, 0x48, 0x01, 0xf8, 0x48, 0x01, 0xf0, 0x64, 0x48, 0x03, 0x04, 0x25,
            0xc0, 0xff, 0xff, 0xff, 0x48, 0x89, 0x44, 0x24, 0x80, 0xc3,
        ],
    );
    let mut m = Machine64::new(16);
    let mut session = Elf64Session::default();
    session
        .load(
            &mut m,
            "sum.so",
            &file,
            Placement::Fixed(GuestVa(BIAS)),
            |_| None,
        )
        .unwrap();
    let target = session.export(b"sum").unwrap();
    assert_eq!(m.vm.memory.page_permissions(target.0), Some(RX));
    assert!(m.vm.memory.page_permissions(target.0 + 4096).is_none());
    let mut relocated = [0; 16];
    m.vm.memory.read(BIAS + TARGET, &mut relocated).unwrap();
    assert_eq!(
        relocated,
        [(-64i64 as u64), target.0]
            .map(u64::to_le_bytes)
            .as_flattened()
    );
    let first = session.init_thread(&mut m).unwrap();
    m.vm.memory.write(first.fs.0 - 64, &[99]).unwrap();
    let second = session.init_thread(&mut m).unwrap();
    assert_ne!(first.fs, second.fs);
    let original = first.fs;
    first.retire(&mut m).unwrap();
    assert_eq!(m.state.fs_base, second.fs.0);
    assert!(m.vm.memory.page_permissions(original.0).is_none());
    let gate = m.vm.install_thunks(&[1, 2]).unwrap();
    let stack = Stack64::new(&mut m.vm, 0x10000, 4096).unwrap();
    let rsp = stack.top.0 - 88;
    m.state.regs[RSP] = rsp;
    m.vm.memory.write(rsp, &(gate.0 + 2).to_le_bytes()).unwrap();
    m.state.regs[1] = rsp + 40;
    m.vm.memory.write(rsp + 48, &12u64.to_le_bytes()).unwrap();
    m.state.regs[2] = 6;
    m.state.regs[7] = 77;
    m.state.xmm[2][0] = 42;
    let sig = [
        Class::Aggregate {
            size: 16,
            alignment: 8,
            eightbytes: &[Eightbyte::NoClass, Eightbyte::Integer],
        },
        Class::Integer,
        Class::Sse,
    ];
    let call = Call::enter(&mut m, target, gate, &sig, true).unwrap();
    assert_eq!(m.abi, GuestAbi::SysV64);
    assert_eq!(m.state.regs[RSP] % 16, 8);
    assert_eq!(m.state.xmm[0][0], 42);
    assert_eq!(m.run(10), Stop64::HostCall(1));
    call.finish(&mut m).unwrap();
    assert_eq!(m.abi, GuestAbi::MsX64);
    assert_eq!(
        (m.state.regs[0], m.state.regs[7], m.state.regs[RSP]),
        (42, 77, rsp + 8)
    );
    assert_eq!(m.run(1), Stop64::HostCall(2));
    let reuse = second.fs;
    second.retire(&mut m).unwrap();
    assert_eq!(m.state.fs_base, 0);
    for _ in 0..20 {
        let thread = session.init_thread(&mut m).unwrap();
        assert_eq!(thread.fs, reuse);
        thread.retire(&mut m).unwrap();
    }
}

// spec: WINE-UNIX-1
#[test]
fn failed_init_is_retryable_and_bottom_up_loads_run_constructors_once() {
    const FIRST_BIAS: u64 = 0x10000;
    use adv_machine::amd64::{Machine64, Placement, RSP, Stop64};
    use adv_unix::Elf64Session;
    let mut file = image_fixture();
    field(&mut file, LOAD + 40, 4096u64.to_le_bytes());
    field(&mut file, DYNAMIC + 56 + 4, 6u32.to_le_bytes());
    field(&mut file, STRINGS + 1, *b"read\0");
    field(&mut file, SYMBOLS + 30, 1u16.to_le_bytes());
    field(&mut file, SYMBOLS + 32, (BASE + 0x5e0).to_le_bytes());
    tag(&mut file, 0, 12, BASE + 0x580);
    tag(&mut file, 1, 25, TARGET);
    tag(&mut file, 2, 27, 16);
    tag(&mut file, 9, 8, 48);
    relocation(&mut file, 0, R_X86_64_RELATIVE, 0, (BASE + 0x5a0) as i64);
    relocation(&mut file, 1, R_X86_64_RELATIVE, 0, (BASE + 0x5c0) as i64);
    // DT_INIT counts calls in the next word and assigns 20. Array entries increment, then double the global.
    for (at, op) in [
        (0x580, &[0xff, 0x40, 4, 0xc7, 0, 20, 0, 0, 0, 0xc3][..]),
        (0x5a0, &[0xff, 0, 0xc3]),
        (0x5c0, &[0xd1, 0x20, 0xc3]),
        (0x5e0, &[0x8b, 0, 0xc3]),
    ] {
        field(&mut file, at, [0x48, 0xb8]);
        field(&mut file, at + 2, (FIRST_BIAS + TARGET + 16).to_le_bytes());
        file[at + 10..at + 10 + op.len()].copy_from_slice(op);
    }
    let mut m = Machine64::new(8);
    let mut session = Elf64Session::default();
    let placement = Placement::BottomUp;
    m.abi = adv_cpu::GuestAbi::MsX64;
    m.set_execution_budget(Some(std::time::Duration::ZERO));
    let saved = m.state.clone();
    let mut broken = file.clone();
    broken[0x5a0] = 0xcc;
    assert!(
        session
            .load(&mut m, "read.so", &broken, placement, |_| None)
            .is_err()
    );
    assert!(session.export(b"read").is_none());
    assert_eq!(m.state, saved);
    assert_eq!(m.abi, adv_cpu::GuestAbi::MsX64);
    assert_eq!(m.execution_budget(), Some(std::time::Duration::ZERO));
    for _ in 0..2 {
        let bias = session
            .load(&mut m, "read.so", &file, placement, |_| None)
            .unwrap();
        assert_eq!(bias.0, FIRST_BIAS);
    }
    assert_eq!(m.abi, adv_cpu::GuestAbi::MsX64);
    assert_eq!(m.execution_budget(), Some(std::time::Duration::ZERO));
    m.set_execution_budget(None);
    let mut calls = [0; 4];
    m.vm.memory
        .read(FIRST_BIAS + TARGET + 20, &mut calls)
        .unwrap();
    assert_eq!(u32::from_le_bytes(calls), 1);
    assert_eq!(m.state, saved);
    let gate = m.vm.install_thunks(&[3]).unwrap();
    m.state.regs[RSP] = FIRST_BIAS + TARGET + 0x808;
    m.vm.memory
        .write(m.state.regs[RSP], &gate.0.to_le_bytes())
        .unwrap();
    m.state.rip = session.export(b"read").unwrap().0;
    assert_eq!(m.run(8), Stop64::HostCall(3));
    assert_eq!(m.state.regs[0], 42);
}

// spec: WINE-UNIX-2
#[test]
fn current_teb_import_stays_in_guest_code_and_follows_the_running_thread() {
    use adv_cpu::GuestVa;
    use adv_machine::amd64::{Machine64, PAGE, Placement, RSP, RW, RX, Stop64};
    use adv_unix::Elf64Session;

    const CALLS: u32 = 1000;
    // Near the code, so that several libraries fit the address space.
    const SLOT: u64 = BASE + 0x10000;
    let mut file = image_fixture();
    field(&mut file, LOAD + 40, 4096u64.to_le_bytes());
    field(&mut file, DYNAMIC + 56 + 4, 6u32.to_le_bytes());
    field(&mut file, DYNAMIC + 56 + 16, SLOT.to_le_bytes());
    // The longer name needs the bytes of the TLS symbol's name.
    field(&mut file, STRINGS + 1, *b"NtCurrentTeb\0");
    field(&mut file, SYMBOLS + 48, 0u32.to_le_bytes());
    file[SYMBOLS + 52] = 0;
    field(&mut file, SYMBOLS + 54, 0u16.to_le_bytes());
    relocation(&mut file, 0, R_X86_64_JUMP_SLOT, 1, 0);
    field(&mut file, RELA, SLOT.to_le_bytes());

    let mut m = Machine64::new(64);
    let mut session = Elf64Session::default();
    let mut thunks = std::collections::HashMap::<u64, String>::new();
    let mut entry = None;
    for (name, info) in [("first.so", 0x12), ("second.so", 0x22)] {
        file[SYMBOLS + 28] = info; // strong and weak imports share the getter
        let base = session
            .load_unixlib(&mut m, name, &file, &mut thunks)
            .unwrap();
        let mut slot = [0; 8];
        m.vm.memory.read(base.0 + SLOT, &mut slot).unwrap();
        let bound = u64::from_le_bytes(slot);
        assert_eq!(*entry.get_or_insert(bound), bound);
    }
    let entry = entry.unwrap();
    assert!(thunks.is_empty());
    assert_eq!(m.vm.memory.page_permissions(entry), Some(RX));

    // mov ebx,CALLS; L: call r12; add r13,rax; dec ebx; jnz L; ret
    let mut body = vec![0xbb];
    body.extend(CALLS.to_le_bytes());
    body.extend([
        0x41, 0xff, 0xd4, 0x49, 0x01, 0xc5, 0xff, 0xcb, 0x75, 0xf6, 0xc3,
    ]);
    let code = m.vm.install_code(&body).unwrap();
    let gate = m.vm.install_thunks(&[7]).unwrap();
    let stack = m.vm.allocate(Placement::TopDown, PAGE).unwrap();
    m.vm.protect(stack, PAGE, RW).unwrap();
    // TEB.Self stays zero. The Unix thread key must not depend on it.
    let threads = [0; 2].map(|_| {
        let teb = m.vm.allocate(Placement::TopDown, PAGE).unwrap().0;
        m.state.gs_base = teb;
        let tls = session.init_thread(&mut m).unwrap();
        (teb, tls)
    });
    m.vm.unmap(GuestVa(threads[1].0)).unwrap();
    for &(teb, ref tls) in [&threads[0], &threads[1], &threads[0]] {
        m.state.fs_base = tls.fs.0;
        let rsp = stack.0 + PAGE - 8;
        m.vm.memory.write(rsp, &gate.0.to_le_bytes()).unwrap();
        m.state.regs[RSP] = rsp;
        m.state.regs[12] = entry;
        m.state.regs[13] = 0;
        m.state.gs_base = teb;
        m.state.rip = code.0;
        // No call stops, and each costs exactly its two instructions of fuel.
        assert_eq!(m.run(1 + 3 * 6), Stop64::Budget);
        assert_eq!(m.state.rip, code.0 + 5);
        assert_eq!(m.state.regs[13], teb.wrapping_mul(3));
        assert_eq!(m.run(2), Stop64::Budget);
        assert_eq!(m.state.rip, entry + 9);
        assert_eq!(m.run_until_exit(), Stop64::HostCall(7));
        assert_eq!(m.state.regs[0], teb);
        assert_eq!(m.state.regs[13], teb.wrapping_mul(u64::from(CALLS)));
    }

    // A loaded object's own definition still comes first.
    let own = GuestVa(code.0);
    session.define(b"NtCurrentTeb", own);
    let base = session
        .load_unixlib(&mut m, "third.so", &file, &mut thunks)
        .unwrap();
    let mut slot = [0; 8];
    m.vm.memory.read(base.0 + SLOT, &mut slot).unwrap();
    assert_eq!(u64::from_le_bytes(slot), own.0);
}

// spec: WINE-SYS-9
#[test]
fn guest_aggregate_returns_cross_both_abis() {
    use adv_cpu::GuestAbi::{MsX64, SysV64};
    use adv_machine::amd64::{Machine64, Placement, RSP, RX, Stop64};
    use adv_unix::sysv64::{
        Call, Class,
        Eightbyte::{Integer, Sse},
    };

    let pairs: &[&[_]] = &[&[Integer, Integer], &[Sse, Integer], &[Sse, Sse], &[]];
    for &parts in pairs {
        for abi in [MsX64, SysV64] {
            let large = parts.is_empty();
            let size = if large { 24 } else { 16 };
            let mut m = Machine64::new(3);
            let stack = m.vm.allocate(Placement::TopDown, 4096).unwrap();
            let out = stack.0 + 32;
            let rsp = stack.0 + 0x808;
            m.abi = abi;
            m.state.regs[RSP] = rsp;
            m.state.regs[1] = out;
            m.state.regs[7] = out;
            let code = m.vm.allocate(Placement::TopDown, 4096).unwrap();
            let gate = m.vm.install_thunks(&[8]).unwrap();
            let mut bytes = vec![];
            if abi == SysV64 || large {
                // A Windows callee writes through RCX, a SysV callee through RDI.
                let base = if abi == SysV64 { 0x41 } else { 0x47 };
                for n in 0..size / 8 {
                    bytes.extend([0x48, 0xc7, base, (n * 8) as u8, 11 + n as u8, 0, 0, 0]);
                }
                bytes.extend([0x48, 0x89, if abi == SysV64 { 0xc8 } else { 0xf8 }]);
            } else {
                // MOV EAX,11; MOV EDX,12, with MOVQ to SSE return slots.
                bytes.extend([0xb8, 11, 0, 0, 0, 0xba, 12, 0, 0, 0]);
                if parts[0] == Sse {
                    bytes.extend([0x66, 0x48, 0x0f, 0x6e, 0xc0]);
                    if parts[1] == Sse {
                        bytes.extend([0x66, 0x48, 0x0f, 0x6e, 0xca]);
                    } else {
                        bytes.extend([0x48, 0x89, 0xd0]);
                    }
                }
            }
            bytes.push(0xc3);
            m.vm.memory.write(code.0, &bytes).unwrap();
            m.vm.protect(code, 4096, RX).unwrap();
            let result = Class::Aggregate {
                size,
                alignment: 8,
                eightbytes: parts,
            };
            let call = Call::enter_with_result(&mut m, code, gate, &[], false, result).unwrap();
            assert_eq!(m.run(10), Stop64::HostCall(8));
            call.finish(&mut m).unwrap();
            if abi == MsX64 || large {
                assert_eq!(m.state.regs[0], out);
                let mut actual = vec![0; size as usize];
                m.vm.memory.read(out, &mut actual).unwrap();
                assert_eq!(
                    actual,
                    &[11u64, 12, 13].map(u64::to_le_bytes).as_flattened()[..size as usize]
                );
            } else {
                let xmm = |i: usize| u64::from_le_bytes(m.state.xmm[i][..8].try_into().unwrap());
                let pair = match parts {
                    [Integer, Integer] => [m.state.regs[0], m.state.regs[2]],
                    [Sse, Integer] => [xmm(0), m.state.regs[0]],
                    [Sse, Sse] => [xmm(0), xmm(1)],
                    _ => unreachable!(),
                };
                assert_eq!(pair, [11, 12]);
            }
        }
    }
}
