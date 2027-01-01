//! Whole-module vorbisfile provider. Datasources stay opaque guest values:
//! every read, seek, tell and close goes through the supplied guest callbacks.
//! The Ogg parser accepts complete pages, avoiding synchronous CPU re-entry
//! from a host Read implementation. PCM decoding is deferred until ov_read.
use std::collections::BTreeSet;

use super::Mode;
use super::service::{self, arg};
use crate::ServiceHandler;
use adv_cpu::backend::{Backend, GuestExt};
use adv_cpu::{GuestMemExt, GuestVa};
use adv_device::vorbis::{ByteOrder, DecodeError, Next, Packet, PcmFormat, Stream as CodecStream};
use adv_machine::amd64::{Placement, RX, Vm64};
use adv_machine::layout::PAGE;
use adv_machine::{
    CallAbi, Conv, Env, Ext, HostFn, Identity, Machine, Outcome, ServiceEnv, ServiceOutcome,
};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

mod image;
mod store;
use store::{Provider, StreamSlot};

const READ_SIZE: u32 = 65_536;
const ARENA_SIZE: u32 = 131_072;
const OV_EREAD: i32 = -128;
const OV_EFAULT: i32 = -129;
const OV_EINVAL: i32 = -131;
const OV_ENOTVORBIS: i32 = -132;
const OV_EBADHEADER: i32 = -133;
const OV_EBADLINK: i32 = -137;
const OV_ENOSEEK: i32 = -138;

#[derive(Clone, Debug)]
pub struct Selection {
    pub mode: Mode,
    pub reason: Option<String>,
}
impl Selection {
    fn guest(reason: impl Into<String>) -> Self {
        Self {
            mode: Mode::Guest,
            reason: Some(reason.into()),
        }
    }
}

macro_rules! exports {
    ($($name:literal $argc:literal $ordinal:literal,)*) => {
        const EXPORTS: &[(&str, u8, u16)] = &[$(($name, $argc, $ordinal)),*];
        /// The host function of each export, for either pointer width.
        const HANDLERS: &[ServiceHandler] = &[$(|e| call(e, $name)),*];
    };
}

// i386 export ordinals follow the standard older vorbisfile DLL ABI.
// Unsupported functions are deliberately absent: preflight selects the
// complete guest DLL.
exports! {
    "ov_clear" 1 3,
    "ov_comment" 2 4,
    "ov_info" 2 5,
    "ov_open_callbacks" 8 7,
    "ov_pcm_seek" 3 8,
    "ov_pcm_tell" 1 10,
    "ov_pcm_total" 2 11,
    "ov_raw_tell" 1 13,
    "ov_raw_total" 2 14,
    "ov_read" 7 15,
    "ov_seekable" 1 16,
    "ov_serialnumber" 2 17,
    "ov_streams" 1 18,
    "ov_test_callbacks" 8 20,
    "ov_test_open" 1 21,
    "ov_time_seek" 3 22,
    "ov_time_tell" 1 24,
    "ov_time_total" 2 25,
}

/// Where the public structures of the guest's width have their fields.
struct Layout {
    width: usize,
    /// `OggVorbis_File`: the source offset, `links` and the first of the six
    /// pointers from `offsets` to `vc`.
    offset: usize,
    links: usize,
    pointers: usize,
    /// In the arena after the scratch buffer, which begins with
    /// `vorbis_info`: `vorbis_comment` and the arrays of the only link.
    comment: usize,
    arrays: usize,
}

const I386: Layout = Layout {
    width: 4,
    offset: 8,
    links: 0x34,
    pointers: 0x38,
    comment: 32,
    arrays: 64,
};
const AMD64: Layout = Layout {
    width: 8,
    offset: 16,
    links: 64,
    pointers: 72,
    comment: 48,
    arrays: 96,
};

impl Layout {
    fn of(e: &ServiceEnv<'_>) -> &'static Self {
        if e.is_64() { &AMD64 } else { &I386 }
    }

    /// `pcm_offset`, which `ready_state`, `current_serialno` and
    /// `current_link` follow.
    fn pcm(&self) -> usize {
        self.pointers + 6 * self.width
    }

    /// The size of the fields that programs read.
    fn prefix(&self) -> usize {
        self.pcm() + 20
    }

    fn pointer<'a>(&self, value: &'a [u8; 8]) -> &'a [u8] {
        &value[..self.width]
    }
}

/// Select one provider before creating any decoder. Direct libvorbis/libogg
/// imports or an unsupported vorbisfile export keep the entire guest codec.
fn select_policy_with_reason(
    files: &mut dyn FnMut(&str) -> Option<Vec<u8>>,
    executable: &str,
    requested: Mode,
    wide: bool,
) -> Selection {
    if requested == Mode::Guest {
        return Selection::guest("explicit Guest policy");
    }
    let lower_symbols = lower_symbols(files, wide);
    let mut layout = None;
    if let Some((path, bytes)) = module_file(files, "vorbisfile.dll", None) {
        match image::layout(&bytes, wide) {
            Ok(found) => layout = Some(found),
            Err(reason) => return Selection::guest(format!("{path}: {reason}")),
        }
    }
    let mut pending = vec![executable.to_owned()];
    let mut visited = BTreeSet::new();
    while let Some(path) = pending.pop() {
        if !visited.insert(path.to_ascii_lowercase()) {
            continue;
        }
        let Some(bytes) = files(&path) else {
            continue;
        };
        // GetProcAddress names are often not in the PE import table. A
        // conservative literal-name check prevents unsupported dynamic calls
        // from meeting host-created vf state later in the same process.
        if let Some(symbol) = unsupported_dynamic_symbol(&bytes, &lower_symbols) {
            return Selection::guest(format!(
                "{path}: unsupported dynamic codec symbol literal {symbol}"
            ));
        }
        // This is a capability proof for replacing the complete codec, not the
        // process loader. Packed or otherwise uninspectable dependencies cannot
        // prove the Native ABI safe. Leave them and all codec state to Guest;
        // the loader still reports errors in required image/import data itself.
        let imports = match image::imports(&bytes, wide) {
            Ok(imports) => imports,
            Err(e) => return Selection::guest(format!("codec preflight {path}: {e}")),
        };
        for (dll, symbols) in imports {
            let key = dll
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&dll)
                .to_ascii_lowercase();
            if matches!(key.as_str(), "vorbis.dll" | "ogg.dll") {
                return Selection::guest(format!("{path}: direct lower codec import {dll}"));
            }
            if key == "vorbisfile.dll" {
                if layout.is_none() {
                    let dir = path.rfind(['/', '\\']).map(|i| &path[..i]);
                    if let Some((codec_path, bytes)) = module_file(files, &dll, dir) {
                        match image::layout(&bytes, wide) {
                            Ok(found) => layout = Some(found),
                            Err(reason) => {
                                return Selection::guest(format!("{codec_path}: {reason}"));
                            }
                        }
                    }
                }
                for import in symbols {
                    let supported = match &import {
                        adv_pe::ImportName::Name { name, .. } => match &layout {
                            Some(layout) if wide => layout.values().any(|n| n == name),
                            _ => EXPORTS.iter().any(|(n, _, _)| n == name),
                        },
                        adv_pe::ImportName::Ordinal(ordinal) => layout
                            .as_ref()
                            .is_some_and(|layout| layout.contains_key(ordinal)),
                    };
                    if !supported {
                        return Selection::guest(format!(
                            "{path}: unsupported or unverified import {dll}!{import}"
                        ));
                    }
                }
            } else {
                let dir = path.rfind(['/', '\\']).map(|i| &path[..i]);
                if let Some((dependency_path, _)) = module_file(files, &dll, dir) {
                    pending.push(dependency_path);
                }
            }
        }
    }
    Selection {
        mode: Mode::Native,
        reason: None,
    }
}

// Public function names from Xiph's ogg.h and codec.h. A resource key or
// configuration field beginning with ogg_/vorbis_ is not evidence of a call.
const LOWER_APIS:&str="ogg_stream_packetin ogg_stream_iovecin ogg_stream_pageout ogg_stream_pageout_fill
ogg_stream_flush ogg_stream_flush_fill ogg_sync_init ogg_sync_clear ogg_sync_reset ogg_sync_destroy
ogg_sync_check ogg_sync_buffer ogg_sync_wrote ogg_sync_pageseek ogg_sync_pageout ogg_stream_pagein
ogg_stream_packetout ogg_stream_packetpeek ogg_stream_init ogg_stream_clear ogg_stream_reset
ogg_stream_reset_serialno ogg_stream_destroy ogg_stream_check ogg_stream_eos ogg_page_checksum_set
ogg_page_version ogg_page_continued ogg_page_bos ogg_page_eos ogg_page_granulepos ogg_page_serialno
ogg_page_pageno ogg_page_packets ogg_packet_clear vorbis_info_init vorbis_info_clear
vorbis_comment_init vorbis_comment_add vorbis_comment_add_tag vorbis_comment_query
vorbis_comment_query_count vorbis_comment_clear vorbis_block_init vorbis_block_clear vorbis_dsp_clear
vorbis_granule_time vorbis_version_string vorbis_analysis_init vorbis_commentheader_out
vorbis_analysis_headerout vorbis_analysis_buffer vorbis_analysis_wrote vorbis_analysis_blockout
vorbis_analysis vorbis_bitrate_addblock vorbis_bitrate_flushpacket vorbis_synthesis_idheader
vorbis_synthesis_headerin vorbis_synthesis_init vorbis_synthesis_restart vorbis_synthesis
vorbis_synthesis_trackonly vorbis_synthesis_blockin vorbis_synthesis_pcmout vorbis_synthesis_lapout
vorbis_synthesis_read vorbis_synthesis_halfrate vorbis_synthesis_halfrate_p vorbis_packet_blocksize
vorbis_info_blocksize";
fn lower_symbols(files: &mut dyn FnMut(&str) -> Option<Vec<u8>>, wide: bool) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = LOWER_APIS
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect();
    for prefix in ["oggpack_", "oggpackB_"] {
        for suffix in [
            "writeinit",
            "writecheck",
            "writetrunc",
            "writealign",
            "writecopy",
            "reset",
            "writeclear",
            "readinit",
            "write",
            "look",
            "look1",
            "adv",
            "adv1",
            "read",
            "read1",
            "bytes",
            "bits",
            "get_buffer",
        ] {
            names.insert(format!("{prefix}{suffix}"));
        }
    }
    for dll in ["vorbis.dll", "ogg.dll"] {
        if let Some((_, bytes)) = module_file(files, dll, None)
            && let Ok(exports) = image::exports(&bytes, wide)
        {
            names.extend(exports.into_iter().filter_map(|e| e.name));
        }
    }
    names
}
fn unsupported_dynamic_symbol<'a>(bytes: &'a [u8], lower: &BTreeSet<String>) -> Option<&'a str> {
    bytes
        .split(|&byte| byte == 0)
        .filter_map(|literal| std::str::from_utf8(literal).ok())
        .find(|&name| {
            matches!(name, "vorbis.dll" | "ogg.dll")
                || lower.contains(name)
                || name.starts_with("ov_")
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !EXPORTS.iter().any(|&(export, _, _)| export == name)
        })
}

const MODULE: &str = "adv-vorbisfile";

pub(super) fn host_fn(module: &str, name: &str) -> Option<HostFn> {
    if module != MODULE {
        return None;
    }
    let index = EXPORTS.iter().position(|&(export, _, _)| export == name)?;
    Some(HostFn {
        conv: Conv::Cdecl {
            argc: EXPORTS[index].1,
        },
        handler: call32,
        data: index as u64,
        trace: false,
        guest: None,
        leaf: None,
    })
}

struct Images {
    dlls: BTreeSet<PathBuf>,
}

/// Inspect through the same drive links, redirects and volumes as Wine. The
/// program and its libraries are AMD64 images when `wide`.
pub fn prepare(ext: &mut Ext, devices: &Path, image: &str, wide: bool) {
    let mode = super::mode(ext);
    let directory = image.rsplit_once('\\').map_or("", |(dir, _)| dir);
    let mounts = ext
        .try_get::<adv_nt::file::volume::Mounts>()
        .cloned()
        .unwrap_or_default();
    let mut dlls = BTreeSet::new();
    let mut read = |path: &str| {
        let path = path.replace('/', "\\");
        let absolute = if path.starts_with(r"\??\") {
            path
        } else if path.as_bytes().get(1) == Some(&b':') {
            format!(r"\??\{path}")
        } else {
            format!(r"\??\{directory}\{path}")
        };
        let name: Vec<_> = absolute.encode_utf16().collect();
        let found = mounts
            .lookup(devices, &name)
            .unwrap_or_else(|| adv_nt::path::lookup(devices, &name))
            .ok()?;
        let adv_nt::path::Lookup::Found(host) = found else {
            return None;
        };
        let file = std::fs::File::open(&host).ok()?;
        let bytes = adv_nt::file::volume::read_all(&mounts, file.as_raw_fd()).ok()?;
        if host
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("vorbisfile.dll"))
        {
            dlls.insert(host.canonicalize().ok()?);
        }
        Some(bytes)
    };
    let selection = select_policy_with_reason(&mut read, image, mode, wide);
    if selection.mode != Mode::Guest {
        ext.insert(Provider::default());
    }
    ext.insert(Images { dlls });
    ext.insert(selection);
}

/// Whether the host serves the library mapped from `path`.
fn admitted(ext: &Ext, path: &Path) -> bool {
    ext.try_get::<Provider>().is_some()
        && ext.try_get::<Images>().is_some_and(|images| {
            path.canonicalize()
                .is_ok_and(|path| images.dlls.contains(&path))
        })
}

/// Bind the mapped EAT before Wine resolves imports or runs DllMain. The file,
/// code, imports and loader lifetime stay with the original image.
pub(super) fn bind(
    env: &mut Env<'_>,
    base: u32,
    pe: &adv_pe::Pe,
    path: Option<&Path>,
) -> Result<bool, String> {
    if !path.is_some_and(|path| admitted(env.ext, path)) {
        return Ok(false);
    }
    let exports = pe.exports().map_err(|error| error.to_string())?;
    let directory = pe.dir(adv_pe::dir::EXPORT).rva;
    let first = pe
        .u32_at(directory + 16)
        .map_err(|error| error.to_string())?;
    let table = pe
        .u32_at(directory + 28)
        .map_err(|error| error.to_string())?;
    for &(name, _, ordinal) in EXPORTS {
        if !exports.iter().any(|export| {
            export.ordinal == ordinal
                && export.name.as_deref() == Some(name)
                && matches!(export.target, adv_pe::ExportTarget::Rva(_))
        }) {
            return Err("vorbisfile ordinal layout changed before mapping".into());
        }
    }
    for &(name, _, ordinal) in EXPORTS {
        let thunk = env
            .sys
            .thunks
            .publish(env.cpu, MODULE, name)
            .map_err(|error| error.to_string())?;
        // Export RVAs are added to the image base by Wine. The machine's
        // thunks live outside the export directory, so these are not forwarders.
        env.cpu
            .write_u32(
                base + table + (u32::from(ordinal) - first) * 4,
                thunk.wrapping_sub(base),
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(true)
}

/// The entry of each AMD64 export, in the order of [`EXPORTS`].
struct Entries(Vec<GuestVa>);

/// The export slots of the AMD64 library mapped from `path`, as RVAs, and what
/// to bind them to. Empty for a library whose code the guest runs. As with
/// [`bind`], everything else stays with the original image.
pub fn bind64(
    vm: &mut Vm64,
    ext: &mut Ext,
    path: &Path,
    bytes: &[u8],
) -> Result<Vec<(u32, GuestVa)>, String> {
    if !admitted(ext, path) {
        return Ok(Vec::new());
    }
    if ext.try_get::<Entries>().is_none() {
        let entries = entries64(vm, ext)?;
        ext.insert(Entries(entries));
    }
    let slots = image::slots64(bytes, &image::layout(bytes, true)?).map_err(|e| e.to_string())?;
    let entries = &ext.get::<Entries>().0;
    Ok(slots
        .into_iter()
        .map(|(name, slot)| {
            let index = EXPORTS.iter().position(|export| export.0 == name).unwrap();
            (slot, entries[index])
        })
        .collect())
}

/// Traps for the exports. A trap has the integer registers only, so those
/// that take or return a `double` are entered through guest code that moves it.
fn entries64(vm: &mut Vm64, ext: &mut Ext) -> Result<Vec<GuestVa>, String> {
    const STUB: u64 = 32;
    let mut entries = service::publish(vm, ext, HANDLERS)?;
    let mut code = Vec::new();
    let mut stubs = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let name = EXPORTS[index].0;
        let target = entry.0.to_le_bytes();
        code.resize(stubs.len() * STUB as usize, 0xcc);
        match name {
            "ov_time_seek" => {
                code.extend([0x66, 0x48, 0x0f, 0x7e, 0xca]); // movq rdx, xmm1
                code.extend([0x48, 0xb8]); // mov rax, target
                code.extend(target);
                code.extend([0xff, 0xe0]); // jmp rax
            }
            _ if is_real(name) => {
                code.extend([0x48, 0xb8]); // mov rax, target
                code.extend(target);
                code.extend([0xff, 0xd0]); // call rax
                code.extend([0x66, 0x48, 0x0f, 0x6e, 0xc0]); // movq xmm0, rax
                code.push(0xc3); // ret
            }
            _ => continue,
        }
        stubs.push(index);
    }
    let failed = |e| format!("vorbisfile entries: {e:?}");
    let base = vm
        .allocate(Placement::ApertureTopDown, code.len() as u64)
        .map_err(failed)?;
    vm.memory.write(base.0, &code).map_err(failed)?;
    vm.protect(base, code.len() as u64, RX).map_err(failed)?;
    for (stub, index) in stubs.into_iter().enumerate() {
        entries[index] = GuestVa(base.0 + stub as u64 * STUB);
    }
    Ok(entries)
}

fn module_file(
    files: &mut dyn FnMut(&str) -> Option<Vec<u8>>,
    path: &str,
    importer_dir: Option<&str>,
) -> Option<(String, Vec<u8>)> {
    if let Some(bytes) = files(path) {
        return Some((path.to_owned(), bytes));
    }
    if !path.contains(['\\', '/']) {
        if let Some(dir) = importer_dir.filter(|dir| !dir.is_empty()) {
            let near = format!("{dir}\\{path}");
            if let Some(bytes) = files(&near) {
                return Some((near, bytes));
            }
        }
        let bundled = format!("dll\\{path}");
        if let Some(bytes) = files(&bundled) {
            return Some((bundled, bytes));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub opens: u64,
    pub failed_opens: u64,
    pub clears: u64,
    pub active_streams: u64,
    pub decoded_packets: u64,
    pub decoded_frames: u64,
    pub guest_callbacks: u64,
    pub read_callbacks: u64,
    pub seek_callbacks: u64,
    pub tell_callbacks: u64,
    pub close_callbacks: u64,
    pub callback_bytes: u64,
    pub metadata_scans: u64,
}

pub fn stats<B: Backend>(machine: &Machine<B>) -> Option<Stats> {
    machine.ext.try_get::<Provider>().map(|p| Stats {
        active_streams: p.count(&machine.sys.objects) as u64,
        ..p.stats
    })
}

#[derive(Clone, Copy)]
enum Callback {
    Read,
    Seek,
    Tell,
    Close,
}
fn callback(
    e: &mut ServiceEnv<'_>,
    kind: Callback,
    target: u64,
    args: impl Into<Vec<u64>>,
    then: impl FnOnce(&mut ServiceEnv<'_>, u32) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let stats = &mut e.ext.get_mut::<Provider>().stats;
    stats.guest_callbacks += 1;
    match kind {
        Callback::Read => stats.read_callbacks += 1,
        Callback::Seek => stats.seek_callbacks += 1,
        Callback::Tell => stats.tell_callbacks += 1,
        Callback::Close => stats.close_callbacks += 1,
    }
    ServiceOutcome::call(target, CallAbi::Windows, args, move |e, resume| {
        let result = service::returned(e, resume);
        // `size_t` has the guest's width; `int` and `long` have 32 bits.
        let result = match kind {
            Callback::Read => u32::try_from(result).unwrap_or(u32::MAX),
            _ => result as u32,
        };
        then(e, result)
    })
}

/// Arguments of the seek callback, whose offset has 64 bits in either width.
fn seek_args(e: &ServiceEnv<'_>, source: u64, offset: u64, whence: u64) -> Vec<u64> {
    if e.is_64() {
        vec![source, offset, whence]
    } else {
        vec![source, offset & 0xffff_ffff, offset >> 32, whence]
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ReadMode {
    Observe,
    SingleByte,
    Probe,
    Bytes,
    Block,
}

// Some fread callbacks use size alone as the byte count. Try one larger
// item only after two single-byte reads from a seekable source. Streaming
// sources and ordinary fread callbacks keep their byte-sized items.
fn read_callback(
    e: &mut ServiceEnv<'_>,
    id: Identity<StreamSlot>,
    request: u32,
    then: impl FnOnce(&mut ServiceEnv<'_>, u32) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let Some(s) = Provider::at(&e.services.objects, id) else {
        return then(e, u32::MAX);
    };
    let (source, scratch, [read, _, _, tell]) = (s.datasource, s.arena, s.callbacks);
    let args = [scratch, 1, request.into(), source];
    if !s.seekable || request == 1 || s.read_mode == ReadMode::Bytes {
        return callback(e, Callback::Read, read, args, then);
    }
    if matches!(s.read_mode, ReadMode::Observe | ReadMode::SingleByte) {
        return callback(e, Callback::Read, read, args, move |e, r| {
            if let Some(s) = Provider::at_mut(&mut e.services.objects, id) {
                s.read_mode = match (s.read_mode, r) {
                    (ReadMode::Observe, 1) => ReadMode::SingleByte,
                    (ReadMode::SingleByte, 1) => ReadMode::Probe,
                    _ => ReadMode::Observe,
                };
            }
            then(e, r)
        });
    }
    callback(e, Callback::Tell, tell, [source], move |e, r| {
        let start = r;
        let Some(s) = Provider::at_mut(&mut e.services.objects, id) else {
            return then(e, u32::MAX);
        };
        if (start as i32) < 0 {
            s.read_mode = ReadMode::Bytes;
            return read_callback(e, id, request, then);
        }
        let probing = s.read_mode == ReadMode::Probe;
        // A callback using size alone can copy the full item even at the
        // last byte. Bound the probe itself as well as subsequent blocks.
        let Some(end) = s.codec.source_length() else {
            return measure_block_source(e, id, start, request, then);
        };
        let size = if probing { 2 } else { request.min(4096) };
        let size = size.min(end.saturating_sub(u64::from(start)) as u32);
        if size == 0 {
            return then(e, 0);
        }
        let args = [scratch, size.into(), 1, source];
        callback(e, Callback::Read, read, args, move |e, r| {
            let n = r;
            if n > size || Provider::at(&e.services.objects, id).is_none() {
                return then(e, u32::MAX);
            }
            callback(e, Callback::Tell, tell, [source], move |e, r| {
                let Some(s) = Provider::at_mut(&mut e.services.objects, id) else {
                    return then(e, u32::MAX);
                };
                let advanced = r.checked_sub(start);
                // One complete item and a byte count are both unambiguous
                // when the source confirms how far it moved.
                if n == 1 && advanced == Some(size) {
                    s.read_mode = ReadMode::Block;
                    return then(e, size);
                }
                if advanced == Some(n) {
                    if n == 0 {
                        // A source that only returns complete items may still
                        // have a short tail. Confirm EOF with byte-sized items.
                        let args = [scratch, 1, request.into(), source];
                        return callback(e, Callback::Read, read, args, move |e, r| {
                            if r != 0
                                && let Some(s) = Provider::at_mut(&mut e.services.objects, id)
                            {
                                s.read_mode = ReadMode::Bytes;
                            }
                            then(e, r)
                        });
                    }
                    s.read_mode = if n == 1 {
                        ReadMode::Bytes
                    } else {
                        ReadMode::Block
                    };
                    return then(e, n);
                }
                // fread may consume an incomplete item without returning it.
                // Seek back and request just the part the source could supply.
                let retry = match advanced {
                    Some(len) if n == 0 && len > 1 && len < size => len,
                    _ => {
                        s.read_mode = ReadMode::Bytes;
                        request
                    }
                };
                seek_absolute(e, id, u64::from(start), move |e, ok| {
                    if !ok {
                        return then(e, u32::MAX);
                    }
                    read_callback(e, id, retry, then)
                })
            })
        })
    })
}

fn measure_block_source(
    e: &mut ServiceEnv<'_>,
    id: Identity<StreamSlot>,
    position: u32,
    request: u32,
    then: impl FnOnce(&mut ServiceEnv<'_>, u32) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let s = Provider::at(&e.services.objects, id).unwrap();
    let (source, [_, seek, _, tell]) = (s.datasource, s.callbacks);
    let args = seek_args(e, source, 0, 2);
    callback(e, Callback::Seek, seek, args, move |e, r| {
        let Some(s) = Provider::at_mut(&mut e.services.objects, id) else {
            return then(e, u32::MAX);
        };
        if r != 0 {
            s.read_mode = ReadMode::Bytes;
            return read_callback(e, id, request, then);
        }
        callback(e, Callback::Tell, tell, [source], move |e, r| {
            let end = r as i32;
            seek_absolute(e, id, u64::from(position), move |e, ok| {
                let Some(s) = Provider::at_mut(&mut e.services.objects, id) else {
                    return then(e, u32::MAX);
                };
                if !ok {
                    return then(e, u32::MAX);
                }
                if end > position as i32 {
                    s.codec.set_source_length(end as u64);
                } else {
                    s.read_mode = ReadMode::Bytes;
                }
                read_callback(e, id, request, then)
            })
        })
    })
}

// Only commit decoder state or resume a read at a confirmed position.
fn seek_absolute(
    e: &mut ServiceEnv<'_>,
    id: Identity<StreamSlot>,
    position: u64,
    then: impl FnOnce(&mut ServiceEnv<'_>, bool) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let Some(s) = Provider::at(&e.services.objects, id) else {
        return then(e, false);
    };
    let (source, [_, seek, _, tell]) = (s.datasource, s.callbacks);
    let args = seek_args(e, source, position, 0);
    callback(e, Callback::Seek, seek, args, move |e, r| {
        if r != 0 || Provider::at(&e.services.objects, id).is_none() {
            return then(e, false);
        }
        callback(e, Callback::Tell, tell, [source], move |e, r| {
            then(e, u64::from(r) == position)
        })
    })
}

struct Stream {
    datasource: u64,
    callbacks: [u64; 4],
    arena: u64,
    read_mode: ReadMode,
    seekable: bool,
    partial: bool,
    busy: bool,
    codec: CodecStream,
    comment_memory: Vec<u8>,
}

#[derive(Clone)]
enum Operation {
    Open,
    Read {
        output: u64,
        length: u32,
        endian: bool,
        word: u32,
        signed: bool,
        section: u64,
    },
    Seek {
        target: u64,
    },
}

fn error(code: i32) -> ServiceOutcome {
    ServiceOutcome::Return(code as u32)
}
/// Whether the function returns a `double`.
fn is_real(name: &str) -> bool {
    matches!(name, "ov_time_total" | "ov_time_tell")
}
/// A `double` result, whose bits the entry of either width moves to its place.
fn real(value: f64) -> ServiceOutcome {
    ServiceOutcome::Return64(value.to_bits())
}
fn pointer(e: &ServiceEnv<'_>, at: u64) -> ServiceOutcome {
    if e.is_64() {
        ServiceOutcome::Return64(at)
    } else {
        ServiceOutcome::Return(at as u32)
    }
}
fn total_error(name: &str, code: i32) -> ServiceOutcome {
    if is_real(name) {
        real(f64::from(code))
    } else {
        ServiceOutcome::Return64(code as i64 as u64)
    }
}

/// An i386 export. The bits of a `double` go to the x87 stack.
fn call32(e: &mut Env<'_>) -> Outcome {
    fn x87(outcome: Outcome) -> Outcome {
        match outcome {
            Outcome::Return64(bits) => Outcome::ReturnF64(f64::from_bits(bits)),
            Outcome::Call {
                target,
                args,
                then,
                stack,
                unwindable,
            } => Outcome::Call {
                target,
                args,
                then: Box::new(move |e, resume| x87(then(e, resume))),
                stack,
                unwindable,
            },
            other => other,
        }
    }
    let index = e.sys.thunks.get(e.thunk).f.data as usize;
    let (name, argc, _) = EXPORTS[index];
    let outcome = crate::run_service(e, argc.into(), HANDLERS[index]);
    if is_real(name) { x87(outcome) } else { outcome }
}

fn call(e: &mut ServiceEnv<'_>, name: &'static str) -> ServiceOutcome {
    let vf = arg(e, 0);
    if matches!(
        name,
        "ov_read" | "ov_clear" | "ov_pcm_seek" | "ov_time_seek" | "ov_test_open"
    ) && e
        .ext
        .get::<Provider>()
        .get(&e.services.objects, vf)
        .is_some_and(|s| s.busy)
    {
        return error(OV_EINVAL);
    }
    match name {
        "ov_open_callbacks" | "ov_test_callbacks" => open(e, name == "ov_test_callbacks"),
        "ov_clear" => clear(e, vf),
        "ov_read" => {
            let word = arg(e, 4) as u32;
            let length = arg(e, 2) as u32;
            if !matches!(word, 1 | 2) || length > i32::MAX as u32 {
                return error(OV_EINVAL);
            }
            advance(
                e,
                vf,
                Operation::Read {
                    output: arg(e, 1),
                    length,
                    endian: arg(e, 3) as u32 != 0,
                    word,
                    signed: arg(e, 5) as u32 != 0,
                    section: arg(e, 6),
                },
            )
        }
        "ov_pcm_seek" | "ov_time_seek" => {
            let bits = if e.is_64() {
                arg(e, 1)
            } else {
                arg(e, 1) | (arg(e, 2) << 32)
            };
            let Some(s) = e.ext.get::<Provider>().get(&e.services.objects, vf) else {
                return error(OV_EINVAL);
            };
            if s.partial {
                return error(OV_EINVAL);
            }
            let target = if name == "ov_time_seek" {
                let seconds = f64::from_bits(bits);
                if !seconds.is_finite() || seconds < 0.0 {
                    return error(OV_EINVAL);
                }
                (seconds * f64::from(s.codec.format().sample_rate)).floor() as u64
            } else {
                bits
            };
            seek(e, vf, target)
        }
        "ov_time_total" | "ov_pcm_total" | "ov_raw_total" => totals(e, vf, arg(e, 1) as i32, name),
        _ => {
            let link = arg(e, 1) as i32;
            let Some(s) = e.ext.get::<Provider>().get_mut(&mut e.services.objects, vf) else {
                return if matches!(name, "ov_time_tell" | "ov_pcm_tell" | "ov_raw_tell") {
                    total_error(name, OV_EINVAL)
                } else {
                    if matches!(
                        name,
                        "ov_info" | "ov_comment" | "ov_streams" | "ov_seekable"
                    ) {
                        ServiceOutcome::Return(0)
                    } else {
                        error(OV_EINVAL)
                    }
                };
            };
            if s.partial && matches!(name, "ov_pcm_tell" | "ov_raw_tell" | "ov_time_tell") {
                return total_error(name, OV_EINVAL);
            }
            match name {
                "ov_test_open" => {
                    if !s.partial {
                        return error(OV_EINVAL);
                    }
                    s.partial = false;
                    publish(e, vf);
                    ServiceOutcome::Return(0)
                }
                "ov_info" | "ov_comment" if s.seekable && link > 0 => pointer(e, 0),
                "ov_info" => {
                    let at = s.arena + u64::from(READ_SIZE);
                    pointer(e, at)
                }
                "ov_comment" => {
                    let at = s.arena + u64::from(READ_SIZE);
                    pointer(e, at + Layout::of(e).comment as u64)
                }
                "ov_pcm_tell" => ServiceOutcome::Return64(s.codec.pcm_position()),
                "ov_raw_tell" => ServiceOutcome::Return64(s.codec.raw_position()),
                "ov_time_tell" => {
                    real(s.codec.pcm_position() as f64 / f64::from(s.codec.format().sample_rate))
                }
                "ov_seekable" => ServiceOutcome::Return(u32::from(s.seekable)),
                "ov_streams" => ServiceOutcome::Return(1),
                "ov_serialnumber" => ServiceOutcome::Return(s.codec.format().serial),
                _ => error(OV_EINVAL),
            }
        }
    }
}

fn open(e: &mut ServiceEnv<'_>, partial: bool) -> ServiceOutcome {
    let vf = arg(e, 1);
    let initial = arg(e, 2);
    let initial_len = arg(e, 3) as u32;
    let mut callbacks = [4, 5, 6, 7].map(|index| arg(e, index));
    let datasource = arg(e, 0);
    if e.is_64() {
        // A structure of this size is passed as a pointer to a copy.
        let at = callbacks[0];
        for (index, callback) in callbacks.iter_mut().enumerate() {
            let Ok(target) = e.mem().read_ptr(at + 8 * index as u64) else {
                return error(OV_EINVAL);
            };
            *callback = target;
        }
    }
    if vf == 0
        || callbacks[0] == 0
        || initial_len > i32::MAX as u32
        || e.ext
            .get::<Provider>()
            .identity(&e.services.objects, vf)
            .is_some()
    {
        return error(OV_EINVAL);
    }
    let mut raw = vec![0; initial_len as usize];
    if initial_len != 0 && e.mem().read(initial, &mut raw).is_err() {
        return error(OV_EINVAL);
    }
    if erase(e, vf).is_err() {
        return error(OV_EFAULT);
    }
    let Ok(arena) = e.vm.alloc_storage(ARENA_SIZE, PAGE) else {
        return error(OV_EFAULT);
    };
    let inserted = e.ext.get_mut::<Provider>().insert(
        &mut e.services.objects,
        vf,
        Stream {
            datasource,
            callbacks,
            arena,
            read_mode: ReadMode::Observe,
            seekable: false,
            partial,
            busy: true,
            codec: CodecStream::new(raw),
            comment_memory: Vec::new(),
        },
    );
    if !inserted {
        e.vm.free_storage(arena);
        return error(OV_EFAULT);
    }
    e.ext.get_mut::<Provider>().stats.opens += 1;
    let identity = e
        .ext
        .get::<Provider>()
        .identity(&e.services.objects, vf)
        .unwrap();
    if callbacks[1] == 0 || callbacks[3] == 0 {
        return advance(e, vf, Operation::Open);
    }
    let args = seek_args(e, datasource, 0, 1);
    callback(e, Callback::Seek, callbacks[1], args, move |e, r| {
        if Provider::at(&e.services.objects, identity).is_none() {
            return error(OV_EINVAL);
        }
        if r as i32 != 0 {
            return advance(e, vf, Operation::Open);
        }
        callback(
            e,
            Callback::Tell,
            callbacks[3],
            [datasource],
            move |e, r| {
                let Some(s) = Provider::at_mut(&mut e.services.objects, identity) else {
                    return error(OV_EINVAL);
                };
                if r as i32 >= 0 {
                    s.seekable = true;
                    s.codec.set_source_position(u64::from(r));
                }
                advance(e, vf, Operation::Open)
            },
        )
    })
}

/// Clear the fields that programs read.
fn erase(e: &mut ServiceEnv<'_>, vf: u64) -> Result<(), adv_cpu::MemFault64> {
    let size = Layout::of(e).prefix();
    e.mem_mut().fill(vf, 0, size)
}

fn clear(e: &mut ServiceEnv<'_>, vf: u64) -> ServiceOutcome {
    let Some(s) = e.ext.get::<Provider>().remove(&mut e.services.objects, vf) else {
        return ServiceOutcome::Return(0);
    };
    e.ext.get_mut::<Provider>().stats.clears += 1;
    let _ = erase(e, vf);
    e.vm.free_storage(s.arena);
    if s.callbacks[2] == 0 {
        ServiceOutcome::Return(0)
    } else {
        callback(
            e,
            Callback::Close,
            s.callbacks[2],
            [s.datasource],
            |_, _| ServiceOutcome::Return(0),
        )
    }
}

fn abandon(e: &mut ServiceEnv<'_>, vf: u64, code: i32, opening: bool) -> ServiceOutcome {
    if opening && let Some(s) = e.ext.get::<Provider>().remove(&mut e.services.objects, vf) {
        e.ext.get_mut::<Provider>().stats.failed_opens += 1;
        e.vm.free_storage(s.arena);
        let _ = erase(e, vf);
        // Failed open never takes ownership and must not invoke close_func.
    }
    if !opening && let Some(s) = e.ext.get::<Provider>().get_mut(&mut e.services.objects, vf) {
        s.busy = false;
    }
    error(code)
}

fn codec_error(error: DecodeError) -> i32 {
    match error {
        DecodeError::NotVorbis => OV_ENOTVORBIS,
        DecodeError::BadHeader => OV_EBADHEADER,
        DecodeError::BadLink => OV_EBADLINK,
        DecodeError::UnexpectedSampleFormat => OV_EFAULT,
    }
}
fn header(s: &mut Stream, packet: Packet, layout: &Layout) -> Result<(), i32> {
    // Keep guest layout bounds validation before committing the comment header.
    if s.codec.header_count() == 1 {
        s.codec.validate_header(&packet).map_err(codec_error)?;
        s.comment_memory = parse_comments(&packet.data, s.arena + u64::from(READ_SIZE), layout)?;
    }
    s.codec.accept_header(packet).map_err(codec_error)
}

/// `vorbis_comment` and what it points to, for `layout.comment` past `info`.
fn parse_comments(data: &[u8], info: u64, layout: &Layout) -> Result<Vec<u8>, i32> {
    let parsed = adv_device::vorbis::parse_comments(data).map_err(codec_error)?;
    let vendor = parsed.vendor;
    let comments = parsed.values;
    let count = comments.len();
    let base = info + layout.comment as u64;
    let width = layout.width;
    let pointer_offset = 112usize; // Reserve fixed vi/offset/length public arrays.
    let length_offset = pointer_offset + (count + 1) * width;
    let strings_offset = length_offset + count * 4;
    let required =
        strings_offset + vendor.len() + 1 + comments.iter().map(|c| c.len() + 1).sum::<usize>();
    if required > READ_SIZE as usize - layout.comment {
        return Err(OV_EFAULT);
    }
    let mut memory = vec![0u8; required];
    let mut put = |at: usize, bytes: &[u8]| memory[at..at + bytes.len()].copy_from_slice(bytes);
    let pointer = |offset: usize| (base + offset as u64).to_le_bytes();
    put(0, layout.pointer(&pointer(pointer_offset)));
    put(width, layout.pointer(&pointer(length_offset)));
    put(2 * width, &(count as u32).to_le_bytes());
    put(3 * width, layout.pointer(&pointer(strings_offset)));
    put(strings_offset, &vendor);
    let mut cursor = strings_offset + vendor.len() + 1;
    for (i, comment) in comments.iter().enumerate() {
        put(pointer_offset + i * width, layout.pointer(&pointer(cursor)));
        put(length_offset + i * 4, &(comment.len() as u32).to_le_bytes());
        put(cursor, comment);
        cursor += comment.len() + 1;
    }
    Ok(memory)
}

fn advance(e: &mut ServiceEnv<'_>, vf: u64, op: Operation) -> ServiceOutcome {
    let Some((identity, mut s)) = e.ext.get::<Provider>().take(&mut e.services.objects, vf) else {
        return error(OV_EINVAL);
    };
    let opening = matches!(op, Operation::Open);
    s.busy = true;
    if !opening
        && (s.partial || (s.codec.header_count() != 3 && !matches!(op, Operation::Seek { .. })))
    {
        s.busy = false;
        Provider::put(&mut e.services.objects, identity, s);
        return error(OV_EINVAL);
    }
    if let Operation::Read { length, word, .. } = &op
        && (*length as usize) < s.codec.format().channels * (*word as usize)
    {
        s.busy = false;
        Provider::put(&mut e.services.objects, identity, s);
        return error(OV_EINVAL);
    }
    loop {
        if opening && s.codec.header_count() == 3 {
            s.busy = false;
            Provider::put(&mut e.services.objects, identity, s);
            publish(e, vf);
            return ServiceOutcome::Return(0);
        }
        match &op {
            Operation::Read {
                output,
                length,
                endian,
                word,
                signed,
                section,
            } if s.codec.has_pcm() || *length == 0 => {
                let bytes = s.codec.prepare_pcm(
                    *length as usize,
                    PcmFormat {
                        bytes_per_sample: *word as u8,
                        byte_order: if *endian {
                            ByteOrder::Big
                        } else {
                            ByteOrder::Little
                        },
                        signed: *signed,
                    },
                );
                let count = bytes.len();
                let result = if e.mem_mut().write(*output, bytes).is_err()
                    || (*section != 0 && e.mem_mut().write_u32(*section, 0).is_err())
                {
                    error(OV_EFAULT)
                } else {
                    s.codec.consume_samples(count / *word as usize);
                    ServiceOutcome::Return(count as u32)
                };
                s.busy = false;
                Provider::put(&mut e.services.objects, identity, s);
                publish(e, vf);
                return result;
            }
            Operation::Seek { target } if s.codec.has_pcm() => {
                if s.codec.skip_to(*target) {
                    s.busy = false;
                    Provider::put(&mut e.services.objects, identity, s);
                    publish(e, vf);
                    return ServiceOutcome::Return(0);
                }
            }
            Operation::Seek { target }
                if s.codec.header_count() == 3 && s.codec.pcm_position() == *target =>
            {
                s.busy = false;
                Provider::put(&mut e.services.objects, identity, s);
                publish(e, vf);
                return ServiceOutcome::Return(0);
            }
            _ => {}
        }
        match s.codec.next_packet() {
            Next::Packet(p) => {
                let result = if s.codec.header_count() < 3 {
                    header(&mut s, p, Layout::of(e))
                } else {
                    let before = s.codec.decoded_frames();
                    let result = s.codec.decode_packet(p).map_err(codec_error);
                    let stats = &mut e.ext.get_mut::<Provider>().stats;
                    stats.decoded_packets += 1;
                    stats.decoded_frames += s.codec.decoded_frames() - before;
                    result
                };
                if let Err(code) = result {
                    Provider::put(&mut e.services.objects, identity, s);
                    return abandon(e, vf, code, opening);
                }
            }
            Next::More => {
                s.codec.compact_input();
                let scratch = s.arena;
                Provider::put(&mut e.services.objects, identity, s);
                return read_callback(e, identity, READ_SIZE, move |e, length| {
                    if Provider::at(&e.services.objects, identity).is_none() {
                        return error(OV_EINVAL);
                    }
                    if length > READ_SIZE {
                        return abandon(e, vf, OV_EREAD, opening);
                    }
                    e.ext.get_mut::<Provider>().stats.callback_bytes += u64::from(length);
                    let mut bytes = vec![0; length as usize];
                    if e.mem().read(scratch, &mut bytes).is_err() {
                        return abandon(e, vf, OV_EREAD, opening);
                    }
                    let Some(s) = Provider::at_mut(&mut e.services.objects, identity) else {
                        return error(OV_EINVAL);
                    };
                    s.codec.feed(bytes);
                    advance(e, vf, op)
                });
            }
            Next::Eof => {
                Provider::put(&mut e.services.objects, identity, s);
                return abandon(
                    e,
                    vf,
                    if opening {
                        OV_EBADHEADER
                    } else if matches!(op, Operation::Seek { .. }) {
                        OV_EINVAL
                    } else {
                        0
                    },
                    opening,
                );
            }
            Next::Error(code) => {
                Provider::put(&mut e.services.objects, identity, s);
                return abandon(e, vf, codec_error(code), opening);
            }
        }
    }
}

fn publish(e: &mut ServiceEnv<'_>, vf: u64) {
    let layout = Layout::of(e);
    let s = e
        .ext
        .get::<Provider>()
        .get(&e.services.objects, vf)
        .unwrap();
    let info = s.arena + u64::from(READ_SIZE);
    let comment = info + layout.comment as u64;
    let arrays = info + layout.arrays as u64;
    // offsets[2], dataoffsets[1], serialnos[1] and pcmlengths[2].
    let [offsets, data_offsets, serials, lengths] = [0, 16, 24, 32].map(|at| arrays + at);
    let mut prefix = vec![0u8; layout.prefix()];
    let mut put = |at: usize, bytes: &[u8]| prefix[at..at + bytes.len()].copy_from_slice(bytes);
    let serial = s.codec.format().serial.to_le_bytes();
    let source_length = s.codec.source_length().unwrap_or(0).to_le_bytes();
    put(0, layout.pointer(&s.datasource.to_le_bytes()));
    put(layout.width, &u32::from(s.seekable).to_le_bytes());
    put(layout.offset, &s.codec.raw_position().to_le_bytes());
    put(layout.offset + 8, &source_length);
    put(layout.links, &1u32.to_le_bytes());
    for (i, at) in [offsets, data_offsets, serials, lengths, info, comment]
        .into_iter()
        .enumerate()
    {
        let at = at.to_le_bytes();
        put(layout.pointers + i * layout.width, layout.pointer(&at));
    }
    put(layout.pcm(), &s.codec.pcm_position().to_le_bytes());
    let ready: u32 = if s.partial { 1 } else { 2 };
    put(layout.pcm() + 8, &ready.to_le_bytes());
    put(layout.pcm() + 12, &serial);
    // `codec_setup` follows seven 32-bit fields.
    let mut vi = [0u8; 28];
    if let Some(header) = s.codec.identification_header() {
        vi[4..8].copy_from_slice(&(s.codec.format().channels as u32).to_le_bytes());
        vi[8..12].copy_from_slice(&s.codec.format().sample_rate.to_le_bytes());
        vi[12..24].copy_from_slice(&header[16..28]);
    }
    let frames = s.codec.total_frames().unwrap_or(0).to_le_bytes();
    let memory = e.vm.mem_mut();
    for (at, bytes) in [
        (vf, prefix.as_slice()),
        (info, &vi),
        (comment, &s.comment_memory),
        (offsets, &0u64.to_le_bytes()),
        (offsets + 8, &source_length),
        (data_offsets, &s.codec.data_position().to_le_bytes()),
        (serials, &serial),
        (lengths, &0u64.to_le_bytes()),
        (lengths + 8, &frames),
    ] {
        let _ = memory.write(at, bytes);
    }
}

struct BisectBest {
    offset: u64,
    granule: u64,
    bytes: Vec<u8>,
}

struct Bisect {
    vf: u64,
    identity: Identity<StreamSlot>,
    scratch: u64,
    serial: u32,
    target: u64,
    lo: u64,
    hi: u64,
    iterations: u8,
    probe_at: u64,
    probe: Vec<u8>,
    best: Option<BisectBest>,
}

const BISECT_MAX_ITERS: u8 = 24;
const BISECT_CONVERGE_BYTES: u64 = 8 * 1024;
const BISECT_MAX_PROBE: usize = 2 * 65_307;

fn seek(e: &mut ServiceEnv<'_>, vf: u64, target: u64) -> ServiceOutcome {
    let Some(s) = e.ext.get::<Provider>().get(&e.services.objects, vf) else {
        return error(OV_EINVAL);
    };
    if !s.seekable {
        return error(OV_ENOSEEK);
    }
    if target > i64::MAX as u64 || s.codec.total_frames().is_some_and(|total| target > total) {
        return error(OV_EINVAL);
    }
    let identity = e
        .ext
        .get::<Provider>()
        .identity(&e.services.objects, vf)
        .unwrap();
    let callbacks = s.callbacks;
    let datasource = s.datasource;
    let scratch = s.arena;
    let serial = s.codec.format().serial;
    let data_offset = s.codec.data_position();
    let source_length = s.codec.source_length();
    let ready_for_bisect = target > 0 && s.codec.header_count() == 3 && callbacks[3] != 0;
    e.ext
        .get::<Provider>()
        .get_mut(&mut e.services.objects, vf)
        .unwrap()
        .busy = true;
    if !ready_for_bisect {
        return seek_linear(e, vf, identity, target);
    }
    let bisect = Bisect {
        vf,
        identity,
        scratch,
        serial,
        target,
        lo: data_offset,
        hi: source_length.unwrap_or(0),
        iterations: 0,
        probe_at: 0,
        probe: Vec::new(),
        best: None,
    };
    if let Some(end) = source_length {
        if data_offset >= end {
            return seek_linear(e, vf, identity, target);
        }
        return bisect_step(e, bisect);
    }
    // Discover total byte length via SEEK_END + Tell once, then bisect.
    let args = seek_args(e, datasource, 0, 2);
    callback(e, Callback::Seek, callbacks[1], args, move |e, r| {
        if Provider::at(&e.services.objects, bisect.identity).is_none() {
            return error(OV_EINVAL);
        }
        if r as i32 != 0 {
            return seek_linear(e, bisect.vf, bisect.identity, bisect.target);
        }
        callback(
            e,
            Callback::Tell,
            callbacks[3],
            [datasource],
            move |e, r| {
                let mut bisect = bisect;
                let Some(s) = Provider::at_mut(&mut e.services.objects, bisect.identity) else {
                    return error(OV_EINVAL);
                };
                if (r as i32) < 0 {
                    return seek_linear(e, bisect.vf, bisect.identity, bisect.target);
                }
                let end = u64::from(r);
                s.codec.set_source_length(end);
                bisect.hi = end;
                if bisect.lo >= bisect.hi {
                    return seek_linear(e, bisect.vf, bisect.identity, bisect.target);
                }
                bisect_step(e, bisect)
            },
        )
    })
}

fn bisect_step(e: &mut ServiceEnv<'_>, mut bisect: Bisect) -> ServiceOutcome {
    if bisect.hi.saturating_sub(bisect.lo) <= BISECT_CONVERGE_BYTES
        || bisect.iterations >= BISECT_MAX_ITERS
    {
        return bisect_finish(e, bisect);
    }
    bisect.iterations += 1;
    let mid = bisect.lo + (bisect.hi - bisect.lo) / 2;
    bisect.probe_at = mid;
    bisect.probe.clear();
    seek_absolute(e, bisect.identity, mid, move |e, ok| {
        if Provider::at(&e.services.objects, bisect.identity).is_none() {
            return error(OV_EINVAL);
        }
        if !ok {
            return seek_linear(e, bisect.vf, bisect.identity, bisect.target);
        }
        bisect_read(e, bisect)
    })
}

fn bisect_read(e: &mut ServiceEnv<'_>, bisect: Bisect) -> ServiceOutcome {
    let max_bytes = bisect
        .hi
        .saturating_sub(bisect.probe_at)
        .min(BISECT_MAX_PROBE as u64) as usize;
    let remaining = max_bytes.saturating_sub(bisect.probe.len());
    if remaining == 0 {
        let mut bisect = bisect;
        bisect.hi = bisect.probe_at;
        return bisect_step(e, bisect);
    }
    let request = remaining.min(READ_SIZE as usize) as u32;
    read_callback(e, bisect.identity, request, move |e, length| {
        let mut bisect = bisect;
        if Provider::at(&e.services.objects, bisect.identity).is_none() {
            return error(OV_EINVAL);
        }
        if length > request {
            return seek_linear(e, bisect.vf, bisect.identity, bisect.target);
        }
        if length == 0 {
            bisect.hi = bisect.probe_at;
            return bisect_step(e, bisect);
        }
        e.ext.get_mut::<Provider>().stats.callback_bytes += u64::from(length);
        let old_len = bisect.probe.len();
        bisect.probe.resize(old_len + length as usize, 0);
        if e.mem()
            .read(bisect.scratch, &mut bisect.probe[old_len..])
            .is_err()
        {
            return seek_linear(e, bisect.vf, bisect.identity, bisect.target);
        }
        // Inspect any CRC-verified Ogg pages already in the probe buffer.
        let mut scan_pos = 0usize;
        while let Some(page) = adv_device::vorbis::scan_page(&bisect.probe[scan_pos..]) {
            let page_rel = scan_pos + page.offset;
            let page_abs = bisect.probe_at + page_rel as u64;
            if page.serial != bisect.serial || (page.flags & 2 != 0) {
                // Chained Ogg stream after our bitstream: search earlier.
                bisect.hi = bisect.probe_at;
                return bisect_step(e, bisect);
            }
            if page.granule == u64::MAX {
                scan_pos = page_rel + page.len;
                continue;
            }
            if page.granule <= bisect.target {
                if page.granule > 0
                    && page.has_local_packet
                    && bisect
                        .best
                        .as_ref()
                        .is_none_or(|b| page.granule > b.granule)
                {
                    bisect.best = Some(BisectBest {
                        offset: page_abs,
                        granule: page.granule,
                        bytes: bisect.probe[page_rel..page_rel + page.len].to_vec(),
                    });
                }
                let next_lo = (page_abs + page.len as u64).min(bisect.hi);
                if next_lo <= bisect.lo {
                    return bisect_finish(e, bisect);
                }
                bisect.lo = next_lo;
                return bisect_step(e, bisect);
            }
            let next_hi = if page_abs < bisect.hi {
                page_abs
            } else {
                bisect.probe_at
            };
            if next_hi >= bisect.hi {
                return bisect_finish(e, bisect);
            }
            bisect.hi = next_hi;
            return bisect_step(e, bisect);
        }
        bisect_read(e, bisect)
    })
}

fn bisect_finish(e: &mut ServiceEnv<'_>, bisect: Bisect) -> ServiceOutcome {
    let Some(best) = bisect.best else {
        return seek_linear(e, bisect.vf, bisect.identity, bisect.target);
    };
    let next_pos = best.offset + best.bytes.len() as u64;
    let vf = bisect.vf;
    let identity = bisect.identity;
    let target = bisect.target;
    seek_absolute(e, identity, next_pos, move |e, ok| {
        let Some(s) = Provider::at_mut(&mut e.services.objects, identity) else {
            return error(OV_EINVAL);
        };
        if !ok || s.codec.seek_to_page(best.offset, &best.bytes).is_err() {
            return seek_linear(e, vf, identity, target);
        }
        advance(e, vf, Operation::Seek { target })
    })
}

fn seek_linear(
    e: &mut ServiceEnv<'_>,
    vf: u64,
    identity: Identity<StreamSlot>,
    target: u64,
) -> ServiceOutcome {
    seek_absolute(e, identity, 0, move |e, ok| {
        let Some(s) = Provider::at_mut(&mut e.services.objects, identity) else {
            return error(OV_EINVAL);
        };
        if !ok {
            s.busy = false;
            return error(OV_EREAD);
        }
        // Re-read the three headers from the datasource; no eager PCM decode.
        s.codec.reset();
        advance(e, vf, Operation::Seek { target })
    })
}

fn totals(e: &mut ServiceEnv<'_>, vf: u64, link: i32, name: &'static str) -> ServiceOutcome {
    let Some(s) = e.ext.get::<Provider>().get(&e.services.objects, vf) else {
        return total_error(name, OV_EINVAL);
    };
    if link > 0 || !s.seekable || s.partial {
        return if name == "ov_time_total" {
            real(f64::from(OV_EINVAL))
        } else {
            ServiceOutcome::Return64(OV_EINVAL as i64 as u64)
        };
    }
    if let Some(total) = s
        .codec
        .total_frames()
        .filter(|_| name != "ov_raw_total" || s.codec.source_length().is_some())
    {
        return if name == "ov_time_total" {
            real(total as f64 / f64::from(s.codec.format().sample_rate))
        } else if name == "ov_pcm_total" {
            ServiceOutcome::Return64(total)
        } else if let Some(end) = s.codec.source_length() {
            ServiceOutcome::Return64(end)
        } else {
            error(OV_EINVAL)
        };
    }
    // Metadata scanning is implemented as callback continuations, preserving
    // the active packet/decoder state; it never synthesizes audio.
    scan_total(e, vf, name)
}

struct Scan {
    vf: u64,
    identity: Identity<StreamSlot>,
    name: &'static str,
    datasource: u64,
    callbacks: [u64; 4],
    scratch: u64,
    saved: u64,
    end: u64,
    start: u64,
    bytes: Vec<u8>,
}

fn scan_total(e: &mut ServiceEnv<'_>, vf: u64, name: &'static str) -> ServiceOutcome {
    let s = e
        .ext
        .get::<Provider>()
        .get(&e.services.objects, vf)
        .unwrap();
    if s.busy {
        return total_error(name, OV_EINVAL);
    }
    let mut scan = Scan {
        vf,
        identity: e
            .ext
            .get::<Provider>()
            .identity(&e.services.objects, vf)
            .unwrap(),
        name,
        datasource: s.datasource,
        callbacks: s.callbacks,
        scratch: s.arena,
        saved: 0,
        end: 0,
        start: 0,
        bytes: Vec::new(),
    };
    e.ext
        .get::<Provider>()
        .get_mut(&mut e.services.objects, vf)
        .unwrap()
        .busy = true;
    e.ext.get_mut::<Provider>().stats.metadata_scans += 1;
    callback(
        e,
        Callback::Tell,
        scan.callbacks[3],
        [scan.datasource],
        move |e, r| {
            let Some(s) = Provider::at_mut(&mut e.services.objects, scan.identity) else {
                return total_error(scan.name, OV_EINVAL);
            };
            if (r as i32) < 0 {
                s.busy = false;
                return total_error(scan.name, OV_EREAD);
            }
            scan.saved = u64::from(r);
            let args = seek_args(e, scan.datasource, 0, 2);
            callback(e, Callback::Seek, scan.callbacks[1], args, move |e, r| {
                if Provider::at(&e.services.objects, scan.identity).is_none() {
                    return total_error(scan.name, OV_EINVAL);
                }
                if r as i32 != 0 {
                    return restore_scan(e, scan, Err(OV_EREAD));
                }
                callback(
                    e,
                    Callback::Tell,
                    scan.callbacks[3],
                    [scan.datasource],
                    move |e, r| {
                        if Provider::at(&e.services.objects, scan.identity).is_none() {
                            return total_error(scan.name, OV_EINVAL);
                        }
                        if (r as i32) < 0 {
                            return restore_scan(e, scan, Err(OV_EREAD));
                        }
                        scan.end = u64::from(r);
                        // Two maximum Ogg pages cover an EOS page starting before the
                        // final 64KiB. No PCM is decoded while measuring duration.
                        scan.start = scan.end.saturating_sub(2 * 65_307);
                        seek_absolute(e, scan.identity, scan.start, move |e, ok| {
                            if Provider::at(&e.services.objects, scan.identity).is_none() {
                                return total_error(scan.name, OV_EINVAL);
                            }
                            if !ok {
                                return restore_scan(e, scan, Err(OV_EREAD));
                            }
                            scan_read(e, scan)
                        })
                    },
                )
            })
        },
    )
}

fn scan_read(e: &mut ServiceEnv<'_>, scan: Scan) -> ServiceOutcome {
    if Provider::at(&e.services.objects, scan.identity).is_none() {
        return total_error(scan.name, OV_EINVAL);
    }
    let remaining = scan
        .end
        .saturating_sub(scan.start + scan.bytes.len() as u64);
    if remaining == 0 {
        let Some(s) = Provider::at(&e.services.objects, scan.identity) else {
            return total_error(scan.name, OV_EINVAL);
        };
        let serial = s.codec.format().serial;
        let total = adv_device::vorbis::tail_total(&scan.bytes, serial);
        return restore_scan(e, scan, total.filter(|&n| n != u64::MAX).ok_or(OV_EBADLINK));
    }
    let request = remaining.min(u64::from(READ_SIZE)) as u32;
    read_callback(e, scan.identity, request, move |e, length| {
        let mut scan = scan;
        if Provider::at(&e.services.objects, scan.identity).is_none() {
            return total_error(scan.name, OV_EINVAL);
        }
        if length == 0 || length > request {
            return restore_scan(e, scan, Err(OV_EREAD));
        }
        e.ext.get_mut::<Provider>().stats.callback_bytes += u64::from(length);
        let mut bytes = vec![0; length as usize];
        if e.mem().read(scan.scratch, &mut bytes).is_err() {
            return restore_scan(e, scan, Err(OV_EREAD));
        }
        scan.bytes.extend(bytes);
        scan_read(e, scan)
    })
}

fn restore_scan(e: &mut ServiceEnv<'_>, scan: Scan, result: Result<u64, i32>) -> ServiceOutcome {
    if Provider::at(&e.services.objects, scan.identity).is_none() {
        return total_error(scan.name, OV_EINVAL);
    }
    seek_absolute(e, scan.identity, scan.saved, move |e, ok| {
        let Some(s) = Provider::at_mut(&mut e.services.objects, scan.identity) else {
            return total_error(scan.name, OV_EINVAL);
        };
        s.busy = false;
        if !ok {
            return total_error(scan.name, OV_EREAD);
        }
        let total = match result {
            Ok(total) => total,
            Err(code) => return total_error(scan.name, code),
        };
        s.codec.set_totals(total, scan.end);
        let outcome = if scan.name == "ov_time_total" {
            real(total as f64 / f64::from(s.codec.format().sample_rate))
        } else if scan.name == "ov_pcm_total" {
            ServiceOutcome::Return64(total)
        } else {
            ServiceOutcome::Return64(scan.end)
        };
        publish(e, scan.vf);
        outcome
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn compatible_ordinals(bytes: &[u8]) -> bool {
        image::layout(bytes, false).is_ok()
    }
    fn unsupported_dynamic_names(bytes: &[u8]) -> bool {
        unsupported_dynamic_symbol(bytes, &lower_symbols(&mut |_| None, false)).is_some()
    }

    fn export_fixture() -> Vec<u8> {
        // A small sectionless PE32 with the headers mapped as its whole image.
        let mut bytes = vec![0u8; 4096];
        fn u16_at(bytes: &mut [u8], at: usize, value: u16) {
            bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        fn u32_at(bytes: &mut [u8], at: usize, value: u32) {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[..2].copy_from_slice(b"MZ");
        u32_at(&mut bytes, 0x3c, 0x80);
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        u16_at(&mut bytes, 0x84, 0x14c);
        u16_at(&mut bytes, 0x94, 224);
        u16_at(&mut bytes, 0x98, 0x10b);
        u32_at(&mut bytes, 0x98 + 56, 4096);
        u32_at(&mut bytes, 0x98 + 60, 4096);
        u32_at(&mut bytes, 0x98 + 92, 16);
        u32_at(&mut bytes, 0x98 + 96, 0x200);
        u32_at(&mut bytes, 0x98 + 100, 0x600);
        u32_at(&mut bytes, 0x210, 1);
        u32_at(&mut bytes, 0x214, 25);
        u32_at(&mut bytes, 0x218, EXPORTS.len() as u32);
        u32_at(&mut bytes, 0x21c, 0x240);
        u32_at(&mut bytes, 0x220, 0x2c0);
        u32_at(&mut bytes, 0x224, 0x310);
        let mut string = 0x360;
        for (i, &(name, _, ordinal)) in EXPORTS.iter().enumerate() {
            u32_at(&mut bytes, 0x240 + (ordinal as usize - 1) * 4, 0x900);
            u32_at(&mut bytes, 0x2c0 + i * 4, string as u32);
            u16_at(&mut bytes, 0x310 + i * 2, ordinal - 1);
            bytes[string..string + name.len()].copy_from_slice(name.as_bytes());
            string += name.len() + 1;
        }
        bytes
    }

    // spec: CODEC-MODULE-1
    #[test]
    fn actual_dll_ordinal_names_must_match_before_host_selection() {
        let mut bytes = export_fixture();
        assert!(compatible_ordinals(&bytes));
        assert_eq!(
            select_policy_with_reason(
                &mut |path| matches!(path, "app.exe" | "vorbisfile.dll").then(|| bytes.clone()),
                "app.exe",
                Mode::Native,
                false
            )
            .mode,
            Mode::Native
        );
        // Identical names with a different export ordinal base are not the
        // same ABI for static ordinal imports or GetProcAddress ordinals.
        bytes[0x210..0x214].copy_from_slice(&2u32.to_le_bytes());
        assert!(!compatible_ordinals(&bytes));
        assert_eq!(
            select_policy_with_reason(
                &mut |path| matches!(path, "app.exe" | "vorbisfile.dll").then(|| bytes.clone()),
                "app.exe",
                Mode::Native,
                false
            )
            .mode,
            Mode::Guest
        );
    }

    // spec: CODEC-MODULE-1
    #[test]
    fn uninspectable_pe_or_imports_choose_whole_guest_codec_with_path_and_stage() {
        let put = |bytes: &mut [u8], at: usize, value: u32| {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        };
        for stage in ["PE headers/image", "imports", "delay imports"] {
            let mut bytes = export_fixture();
            match stage {
                "PE headers/image" => bytes[..2].copy_from_slice(b"xx"),
                "imports" => {
                    put(&mut bytes, 0x98 + 96 + 8, 0x800);
                    put(&mut bytes, 0x98 + 100 + 8, 40);
                    put(&mut bytes, 0x800, 0xffff_fffc);
                    put(&mut bytes, 0x80c, 0x950);
                    put(&mut bytes, 0x810, 0x920);
                    bytes[0x950..0x95d].copy_from_slice(b"kernel32.dll\0");
                }
                _ => {
                    put(&mut bytes, 0x98 + 96 + 13 * 8, 0x800);
                    put(&mut bytes, 0x98 + 100 + 13 * 8, 64);
                    put(&mut bytes, 0x800, 1);
                    put(&mut bytes, 0x804, 0x950);
                    put(&mut bytes, 0x810, 0xffff_fffc);
                    bytes[0x950..0x95d].copy_from_slice(b"kernel32.dll\0");
                }
            }
            let selected = select_policy_with_reason(
                &mut |path| (path == "packed.exe").then(|| bytes.clone()),
                "packed.exe",
                Mode::Native,
                false,
            );
            assert_eq!(selected.mode, Mode::Guest);
            let reason = selected.reason.unwrap();
            assert!(
                reason.contains("packed.exe") && reason.contains(stage),
                "{reason}"
            );
        }
    }

    // spec: CODEC-MODULE-1
    #[test]
    fn capability_scan_covers_dynamic_names_without_rejecting_supported_exports() {
        assert!(!unsupported_dynamic_names(
            b"\0ov_read\0ov_open_callbacks\0ov_info\0"
        ));
        for bytes in [
            b"\0ov_raw_seek\0".as_slice(),
            b"\0ov_read_float\0",
            b"\0vorbis_synthesis\0",
            b"\0ogg_stream_init\0",
            b"\0vorbis.dll\0",
        ] {
            assert!(unsupported_dynamic_names(bytes));
        }
        assert!(!unsupported_dynamic_names(
            b"\0ov_not_a_symbol has spaces\0"
        ));
        assert!(!unsupported_dynamic_names(
            b"\0ogg_intro_src\0ogg_loop_src\0vorbis_info\0"
        ));
    }

    // spec: DEV-AUDIO-3
    #[test]
    fn comments_have_guest_pointers_lengths_and_terminated_strings() {
        let mut packet = b"\x03vorbis".to_vec();
        packet.extend_from_slice(&3u32.to_le_bytes());
        packet.extend_from_slice(b"abc");
        packet.extend_from_slice(&2u32.to_le_bytes());
        for value in [b"TITLE=tone".as_slice(), b"ARTIST=fixture"] {
            packet.extend_from_slice(&(value.len() as u32).to_le_bytes());
            packet.extend_from_slice(value);
        }
        packet.push(1);
        let info = 0x1000;
        for layout in [&I386, &AMD64] {
            let base = info + layout.comment as u64;
            let bytes = parse_comments(&packet, info, layout).unwrap();
            let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            let pointer = |at: usize| {
                let mut value = [0; 8];
                value[..layout.width].copy_from_slice(&bytes[at..at + layout.width]);
                u64::from_le_bytes(value)
            };
            assert_eq!(word(2 * layout.width), 2);
            let pointers = (pointer(0) - base) as usize;
            let lengths = (pointer(layout.width) - base) as usize;
            let vendor = (pointer(3 * layout.width) - base) as usize;
            assert!(pointers >= layout.arrays - layout.comment + 48);
            assert_eq!(&bytes[vendor..vendor + 4], b"abc\0");
            for (i, value) in [b"TITLE=tone".as_slice(), b"ARTIST=fixture"]
                .iter()
                .enumerate()
            {
                let string = (pointer(pointers + i * layout.width) - base) as usize;
                assert_eq!(word(lengths + i * 4), value.len() as u32);
                assert_eq!(&bytes[string..string + value.len()], *value);
                assert_eq!(bytes[string + value.len()], 0);
            }
            assert_eq!(pointer(pointers + 2 * layout.width), 0);
        }
        packet.pop();
        assert_eq!(parse_comments(&packet, info, &I386), Err(OV_EBADHEADER));
    }
}
