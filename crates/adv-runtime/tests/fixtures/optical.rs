const IMAGE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../adv-os/tests/fixtures/optical.iso"
));

/// Append authored PE files to the fixture's Joliet root without changing its
/// original files. Both endian copies of the volume and record sizes agree.
pub fn with_modules(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    fn both(bytes: &mut [u8], value: u32) {
        bytes[..4].copy_from_slice(&value.to_le_bytes());
        bytes[4..8].copy_from_slice(&value.to_be_bytes());
    }
    let mut image = IMAGE.to_vec();
    let mut at = 21 * 2048;
    while image[at] != 0 {
        at += image[at] as usize;
    }
    let template = image[21 * 2048 + 68..21 * 2048 + 102].to_vec();
    for (name, contents) in files {
        let lba = image.len() / 2048;
        image.extend_from_slice(contents);
        image.resize(image.len().next_multiple_of(2048), 0);
        let name: Vec<_> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let length = 34 + name.len();
        image[at..at + 34].copy_from_slice(&template);
        image[at] = length as u8;
        both(&mut image[at + 2..at + 10], lba as u32);
        both(&mut image[at + 10..at + 18], contents.len() as u32);
        image[at + 32] = name.len() as u8;
        image[at + 33..at + 33 + name.len()].copy_from_slice(&name);
        image[at + length - 1] = 0;
        at += length;
    }
    let sectors = (image.len() / 2048) as u32;
    for sector in [16, 17] {
        both(&mut image[sector * 2048 + 80..sector * 2048 + 88], sectors);
    }
    image
}
