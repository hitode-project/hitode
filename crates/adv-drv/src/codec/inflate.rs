//! Admission of statically linked zlib DEFLATE batches (CODEC-CALL-4).
use adv_abi::{code_signature::ExecutableRange, library_signature::Family};
use adv_machine::Env;
use adv_nt::native::{STATIC_INFLATE_FAST, bind_static};

const FAMILY: &str = include_str!("../../../../data/codec/zlib-masm-x86.txt");
const ROOT: &str = "inflate_fast";

// spec: CODEC-CALL-4
pub(super) fn bind(e: &mut Env<'_>, ranges: &[ExecutableRange]) -> Result<(), String> {
    let family = Family::parse(FAMILY)?;
    let Some(library) = family.scan(ranges, &mut |address, len| {
        let mut bytes = vec![0; len];
        e.cpu.read(address, &mut bytes).ok()?;
        Some(bytes)
    }) else {
        return Ok(());
    };
    let entry = library.symbols[ROOT];
    let size = library
        .snapshots
        .iter()
        .find(|(address, _)| *address == entry)
        .map_or(0, |(_, bytes)| bytes.len() as u32);
    bind_static(e.cpu, e.sys, e.ext, STATIC_INFLATE_FAST, entry, size)
}
