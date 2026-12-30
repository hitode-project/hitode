//! Authored AMD64 ELF64 metadata, not captured module bytes.

use adv_unix::elf64::parse;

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
