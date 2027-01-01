//! Codec libraries on Wine's image-mapping path. Admission and the library
//! ABIs follow the built-in stack; decoding belongs to adv-device. Static
//! kernels use redirects; whole-module exports bind through the mapped EAT.
#[cfg(all(test, any(target_vendor = "apple", target_os = "android")))]
use adv_wineserver as _;
use std::collections::BTreeMap;

use adv_abi::code_signature::ExecutableRange;
use adv_cpu::backend::{Guest, Prot, asm::Asm};
use adv_machine::{Env, Ext, HostFn, Outcome, Sys, layout::PAGE};

mod inflate;
mod mdct;
mod ogg;
mod readahead;
mod recognition;
mod rows;
mod run_ahead;
mod sandbox;
pub mod service;
mod theora;
pub mod theora64;
mod theora_proof;
pub mod vorbisfile;

pub use mdct::{BUNDLED_SIGNATURES, Stats};
pub use recognition::pump;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    Guest,
    Verify,
    #[default]
    Native,
}

struct Images {
    mode: Mode,
    mapped: BTreeMap<u32, u32>,
}

/// Start binding before Wine maps the program and its libraries.
pub fn install(ext: &mut Ext, mode: Mode) {
    if mode == Mode::Native {
        ext.insert(adv_machine::NativeAdmission(rows::admit));
    }
    ext.insert(Images {
        mode,
        mapped: BTreeMap::new(),
    });
    mdct::install(ext, mode);
    ogg::install(ext);
    theora::install(ext, mode);
    ext.insert(adv_nt::section::ImageBinding {
        mapped: |env, base, pe, path| {
            match vorbisfile::bind(env, base, &pe, path) {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => {
                    mdct::rejected(env.ext, error);
                    return;
                }
            }
            let ranges: Vec<_> = pe
                .sections
                .iter()
                .filter_map(|s| {
                    if s.characteristics & 0x2000_0000 == 0 {
                        return None;
                    }
                    let start = base.checked_add(s.virtual_address)?;
                    let len = s
                        .virtual_size
                        .max(s.raw_size)
                        .min(pe.size_of_image.checked_sub(s.virtual_address)?);
                    (len != 0).then_some(ExecutableRange { start, len })
                })
                .collect();
            let image = recognition::Image {
                range: base..base.saturating_add(pe.size_of_image),
                code: ranges
                    .iter()
                    .map(|range| range.start..range.start.saturating_add(range.len))
                    .collect(),
                exports: exports(base, &pe),
                library: pe.is_dll(),
                cancelled: false.into(),
                bytes: pe.image,
            };
            note_image(env, &ranges, image)
        },
        unmapped: forget_image,
    });
}

pub fn mode(ext: &Ext) -> Mode {
    ext.try_get::<Images>()
        .map_or(Mode::Native, |images| images.mode)
}

pub fn stats(ext: &Ext) -> Option<Stats> {
    mdct::stats(ext)
}

/// The session's resolver delegates codec thunk names here.
pub fn host_fn(module: &str, name: &str) -> Option<HostFn> {
    vorbisfile::host_fn(module, name)
        .or_else(|| mdct::host_fn(module, name))
        .or_else(|| ogg::host_fn(module, name))
        .or_else(|| theora::host_fn(module, name))
        .or_else(|| recognition::host_fn(module, name))
}

/// The functions an image offers to others. A table too damaged to read only
/// leaves fewer functions to recognize.
fn exports(base: u32, pe: &adv_pe::Pe) -> Vec<u32> {
    let exports = pe.exports().unwrap_or_default().into_iter();
    exports
        .filter_map(|export| match export.target {
            adv_pe::ExportTarget::Rva(rva) => Some(base.wrapping_add(rva)),
            adv_pe::ExportTarget::Forwarder(_) => None,
        })
        .collect()
}

fn note_image(env: &mut Env<'_>, ranges: &[ExecutableRange], image: recognition::Image) {
    let mode = mode(env.ext);
    let base = image.range.start;
    let size = image.range.end - base;
    if mode == Mode::Guest
        || env
            .ext
            .try_get::<adv_nt::identity::Images>()
            .and_then(|images| images.0.get(&base))
            .is_some_and(adv_nt::identity::Module::is_distribution)
        || env.ext.get::<Images>().mapped.contains_key(&base)
    {
        return;
    }
    env.ext.get_mut::<Images>().mapped.insert(base, size);
    // No library depends on another one's admission.
    let results = [mdct::bind(env, base, size, ranges), ogg::bind(env, ranges)];
    if let Some(error) = results.into_iter().find_map(Result::err) {
        mdct::rejected(env.ext, error);
    }
    recognition::start(env, mode, image);
}

fn forget_image(env: &mut Env<'_>, base: u32) {
    if let Some(size) = env.ext.get_mut::<Images>().mapped.remove(&base) {
        let outside =
            |entry: u32| entry < base || u64::from(entry) >= u64::from(base) + u64::from(size);
        env.sys.redirects.retain(|&entry, _| outside(entry));
        env.sys.direct_bodies.retain(|&entry, _| outside(entry));
        recognition::forget(env.ext, base);
        mdct::forget(env.ext, base);
        ogg::forget(env.ext, base, size);
        theora::forget(env.ext, base, size);
    }
}

struct Entry {
    entry: u32,
    original: u32,
    thunk: u32,
    trampoline: Vec<u8>,
}

/// Keep the same reviewed movable prefix without modifying the image.
fn entry(
    cpu: &mut dyn Guest,
    sys: &mut Sys,
    module: &str,
    name: &str,
    address: u32,
    prefix: usize,
    bytes: &[u8],
) -> Result<Entry, String> {
    sys.thunks
        .publish(cpu, module, name)
        .map_err(|e| e.to_string())?;
    let index = sys
        .thunks
        .published_index(module, name)
        .ok_or("no codec thunk")?;
    let original = sys
        .vm
        .alloc(cpu, PAGE, Prot::RX)
        .map_err(|e| e.to_string())?;
    let mut trampoline = Asm::new(original);
    trampoline.bytes.extend_from_slice(&bytes[..prefix]);
    trampoline.jmp(address + prefix as u32);
    cpu.write(original, &trampoline.bytes)
        .map_err(|e| e.to_string())?;
    Ok(Entry {
        entry: address,
        original,
        thunk: index,
        trampoline: trampoline.bytes,
    })
}

fn redirect(sys: &mut Sys, entry: &Entry, bytes: &[u8]) {
    sys.redirects.insert(
        entry.entry,
        (adv_machine::layout::thunk_addr(entry.thunk), bytes.into()),
    );
}

/// Drops translations that start at or run through `entry`, and links to it,
/// after its redirect changed.
fn retranslate(cpu: &mut dyn Guest, entry: u32) -> Result<(), String> {
    let mut byte = [0];
    // Writing watched code drops what was translated from it, even unchanged.
    cpu.read(entry, &mut byte)
        .and_then(|()| cpu.write(entry, &byte))
        .map_err(|error| error.to_string())
}

fn original(env: &mut Env<'_>, target: u32) -> Outcome {
    match env.checkpoint() {
        Ok(mut cp) => {
            cp.state.eip = target;
            Outcome::ResumeExecution(cp)
        }
        Err(error) => Outcome::Fail(error.to_string()),
    }
}

#[cfg(test)]
#[path = "../../tests/codec/images.rs"]
mod tests;
