//! D3D9 interface semantics over common COM identities and neutral GPU commands.
//! Assembly supplies private guest allocation, memory DCs and window/display operations. Native frames
//! use the same store and mailbox as GDI/DirectDraw, without a CPU round trip.
//! Hot COM state setters, getters, scene boundaries, and binding transfers run as direct bodies over
//! shared device and state-block storage (`direct::body_services`), falling back via `Stop::Guest`.
// Typed SDK signatures determine the parameter count, including COM `this`.
#![allow(clippy::too_many_arguments)]
use adv_abi::com::{Com, ComIdentity, Destroyed, Iid, QueryError};
use adv_abi::types::{D3DPRESENT_PARAMETERS, RECT};
use adv_abi::{GuestPtr, Handle, Registry, win32};
use adv_cpu::backend::{Backend, GuestExt, Prot};

trait GuestMemCheck {
    fn check_read(&self, addr: u64, len: u64) -> Result<(), ()>;
    fn check_write(&self, addr: u64, len: u64) -> Result<(), ()>;
    fn read_pod<T: bytemuck::Pod>(&self, addr: u64) -> Result<T, adv_cpu::MemFault64>;
    fn write_pod<T: bytemuck::Pod>(
        &mut self,
        addr: u64,
        value: T,
    ) -> Result<(), adv_cpu::MemFault64>;
}

impl GuestMemCheck for dyn adv_cpu::GuestMem + '_ {
    fn check_read(&self, addr: u64, len: u64) -> Result<(), ()> {
        let len = usize::try_from(len).map_err(|_| ())?;
        if len != 0 && addr == 0 {
            return Err(());
        }
        if self.accessible(addr, len, Prot::READ) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn check_write(&self, addr: u64, len: u64) -> Result<(), ()> {
        let len = usize::try_from(len).map_err(|_| ())?;
        if len != 0 && addr == 0 {
            return Err(());
        }
        if self.accessible(addr, len, Prot::WRITE) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn read_pod<T: bytemuck::Pod>(&self, addr: u64) -> Result<T, adv_cpu::MemFault64> {
        let mut value = T::zeroed();
        self.read(addr, bytemuck::bytes_of_mut(&mut value))?;
        Ok(value)
    }

    fn write_pod<T: bytemuck::Pod>(
        &mut self,
        addr: u64,
        value: T,
    ) -> Result<(), adv_cpu::MemFault64> {
        self.write(addr, bytemuck::bytes_of(&value))
    }
}
use adv_cpu::{GuestMem, GuestMemExt};
use adv_device::gpu::{Error, Gpu, Target};
use adv_device::surface::{Access, CpuReadback, Rect};
use adv_machine::{Env, Ext, Machine, Object, Objects, Outcome, ServiceEnv, ServiceOutcome, Wait};
// Only handlers that can destroy a resource need to drain guest COM releases.
macro_rules! with_private_releases {
    ($api:expr) => {{
        const API: adv_abi::Api = $api;
        fn handler(env: &mut Env<'_>) -> Outcome {
            let outcome = (API.handler)(env);
            resources::finish_private_releases_win32(env, outcome)
        }
        adv_abi::Api { handler, ..API }
    }};
}
#[cfg(test)]
use adv_os::Heaps;
use resources::Resource;
#[cfg(all(test, target_arch = "aarch64"))]
mod call_tests;
mod capabilities;
mod creation;
mod cursor;
mod d3d8;
mod dc;
mod direct;
mod dirty;
mod ex;
mod fixed;
mod format;
mod memory;
mod pacing;
mod presentation;
mod programmable;
mod readback;
mod recording;
mod residency;
mod stretch;
mod targets;
#[cfg(test)]
mod tests;
mod unchanged;
mod update_texture;
mod video;
mod win64;
pub(crate) use direct::win64::lookup as win64_body;
use direct::{HotDevice, SharedD3D9};
use presentation::Regions;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
pub use video::{process as video_process_blt, video_processor_guids, video_processor_targets};
pub(crate) use win64::lookup as win64;

const INVALID: u32 = 0x8876086c;
const UNAVAILABLE: u32 = 0x8876086a;
const DEVICE_LOST: u32 = 0x88760868;
const DEVICE_NOT_RESET: u32 = 0x88760869;
const OUT_OF_MEMORY: u32 = 0x8007000e;
const NO_INTERFACE: u32 = 0x80004002;
const D3DPRESENTFLAG_VIDEO: u32 = 0x10;
// Official SDK d3d9.h DEFINE_GUIDs in guest little-endian memory order.
const IID_FACTORY: Iid = [
    0xca, 0xcb, 0xbd, 0x81, 0xd4, 0x64, 0x6d, 0x42, 0xae, 0x8d, 0xad, 1, 0x47, 0xf4, 0x27, 0x5c,
];
const IID_FACTORY_EX: Iid = [
    0x41, 0x72, 0x17, 0x02, 0xfc, 0x69, 0x0c, 0x40, 0x8f, 0xf1, 0x93, 0xa4, 0x4d, 0xf6, 0x86, 0x1d,
];
const IID_DEVICE_EX: Iid = [
    0xce, 0x10, 0x8b, 0xb1, 0x49, 0x26, 0x5a, 0x40, 0x87, 0x0f, 0x95, 0xf7, 0x77, 0xd4, 0x31, 0x3a,
];
const IID_DEVICE: Iid = [
    0x96, 0x3b, 0x22, 0xd0, 0x7a, 0xbf, 0xfd, 0x43, 0x92, 0xbd, 0xa4, 0x3b, 0x0d, 0x82, 0xb9, 0xeb,
];

type WindowSizeQuery = fn(&Ext, &Objects, u32, Option<u32>) -> Option<(u32, u32)>;
type PresentFn = fn(
    &mut ServiceEnv<'_>,
    u32,
    u32,
    Option<adv_device::surface::Region>,
    &mut Gpu,
) -> Result<u64, Error>;

/// Thin assembly operations; no higher-layer payload is owned by this frontend.
#[derive(Clone, Copy)]
pub struct SurfaceProvider {
    pub allocator: crate::interop::ServiceAllocator,
    pub dc: crate::interop::MemoryDc,
    pub insert: fn(&mut Ext, Target) -> Result<u32, String>,
    pub target: fn(&Ext, u32) -> Option<Target>,
    pub cpu_access: fn(&Ext, u32, Rect) -> Option<CpuReadback>,
    pub gpu_access: fn(&mut ServiceEnv<'_>, u32, Option<Rect>, Access) -> Option<Target>,
    pub remove: fn(&mut Ext, &mut dyn GuestMem, u32) -> Result<(), String>,
    pub replace: fn(&mut Ext, u32, Target) -> Result<(), String>,
    /// Rotates the surface's front; the region is what changed since its previous present.
    pub present: PresentFn,
    /// Snapshot a preserved COPY front without rotating its writable target.
    pub present_copy: PresentFn,
    /// The last submitted image, independent of the surface's writable target.
    pub front_image: fn(&mut Ext, u32) -> Result<adv_device::gpu::Image, String>,
    /// Complete a guest Present without publishing or executing a GPU command.
    pub repeat: fn(&mut Ext, u32) -> Result<u64, Error>,
    /// The shared serial if this window and front still own the output.
    pub presentation_serial: fn(&Ext, u32, u32) -> Option<u64>,
    /// Client size, zero for an empty client area, or the size restored by a
    /// windowed reset of the named device.
    pub window: WindowSizeQuery,
    /// A supplied surface counts as visible for pacing when it feeds the compositor.
    /// With no surface, check only the destination window.
    pub visible: fn(&Ext, &Objects, u32, Option<u32>) -> Option<bool>,
    /// Host input policy: bypass refresh pacing while physical Ctrl is held.
    pub fast_forward: fn(&Ext) -> bool,
    pub display: fn(&Ext) -> (u32, u32, u32),
    /// The display's HMONITOR, as the guest's user32 hands it out.
    pub monitor: u32,
    /// Time since the host display's latest vsync and its period; None keeps
    /// refresh boundaries on the machine clock.
    pub vsync: fn(&Ext) -> Option<(std::time::Duration, std::time::Duration)>,
    /// Consume the guest's own pacing for this frame, if any.
    pub guest_frame_wait: fn(&mut ServiceEnv<'_>) -> bool,
    /// Apply guest display/window state only after device creation/reset succeeds:
    /// the device, its focus window and its parameters.
    pub mode_changed: fn(&mut ServiceEnv<'_>, u32, u32, D3DPRESENT_PARAMETERS) -> ServiceOutcome,
    pub device_released: fn(&mut ServiceEnv<'_>, u32),
    pub completed: fn(&mut ServiceEnv<'_>, u64) -> Option<ServiceOutcome>,
}

/// The SDK generation whose interfaces a factory and its device hand out.
/// Direct3D 8 objects are these host objects behind Direct3D 8 vtables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Dialect {
    #[default]
    D3D9,
    D3D8,
}

type Id = ComIdentity<Payload>;
enum Payload {
    Factory(Dialect),
    Device(Box<Device>),
    Resource(Box<Resource>),
    Buffer(buffers::Buffer),
    Declaration(declaration::Declaration),
    Shader(shaders::Shader),
    StateBlock(Box<shaders::stateblocks::StateBlock>),
    SwapChain(swapchain::SwapChain),
    Query(queries::Query),
}
struct Device {
    extended: bool,
    max_latency: u32,
    dialect: Dialect,
    /// Direct3D 8 shader and state block handles.
    handles: d3d8::Handles,
    pointer: u32,
    factory: Id,
    /// The implicit swap chain.
    chain: swapchain::Chain,
    /// Live additional swap chains.
    additional: Vec<Id>,
    creator: u32,
    preserve_fpu: bool,
    creation: creation::State,
    needs_reset: bool,
    /// The implicit chain's COM object, once the guest asked for it.
    swap_chain: Option<Id>,
    queries: queries::DeviceState,
    depth_stencil: Option<Id>,
    /// Borrowed surface identity; its controlling resource has one internal ref.
    render_target: Option<Id>,
    /// Slot 1 retains its controlling resource just like slot 0.
    secondary_render_target: Option<Id>,
    /// Whether a texture's generated sublevels lag behind its base image or filter.
    stale_mips: rustc_hash::FxHashMap<(u64, u64), bool>,
    /// Declarations GetVertexDeclaration made for FVFs, internally retained.
    implicit_declarations: BTreeMap<u32, Id>,
    hot: Rc<RefCell<HotDevice>>,
    recording: Option<shaders::stateblocks::Snapshot>,
    frame: recording::Recording,
    gpu_lost: bool,
    misc: Misc,
}
#[cfg(test)]
impl Device {
    fn refresh_all(&self) {
        self.hot.borrow_mut().refresh_all();
    }
}

pub struct State {
    com: Com,
    tables: BTreeMap<&'static str, u32>,
    gpu: Option<Gpu>,
    upload_admission: u64,
    upload_scratch: Vec<u8>,
    copy_scratch: Vec<Rect>,
    provider: SurfaceProvider,
    pending: Vec<Pending>,
    private_releases: Vec<u32>,
    private_releases64: Vec<u64>,
    transfers: Vec<readback::PendingTransfer>,
    dcs: Vec<dc::Lease>,
    sender: Option<adv_sync::background::LocalSender>,
    wake: Option<std::sync::Arc<adv_sync::WakeEvent>>,
    /// Whether creation offers COPY presentation. Accepting a swap effect
    /// moves every engine that requests it onto its Direct3D path (SoftPAL
    /// then needs vertex declarations), so a profile can withhold COPY when
    /// that path regresses an engine that has a working fallback.
    copy: bool,
    shader_caps: ShaderCaps,
    shader_stats: ShaderStats,
    shader_translations: shaders::TranslationCache,
    programs: programmable::ProgramCache,
    indices: recording::IndexCache,
    shader_cache: Option<std::path::PathBuf>,
    frames: FrameCounters,
    raster_poll: pacing::RasterPoll,
    fullscreen: Option<u32>,
    verify_frames: bool,
    shared: Rc<RefCell<SharedD3D9>>,
}
/// Shader model capability gates. SM2 passed its differential fixtures and the
/// engine matrix and is reported by default; SM3 stays an explicit opt-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShaderCaps {
    pub sm2: bool,
    pub sm3: bool,
}
impl Default for ShaderCaps {
    fn default() -> Self {
        Self {
            sm2: true,
            sm3: false,
        }
    }
}
pub fn set_shader_caps(ext: &mut Ext, caps: ShaderCaps) {
    ext.get_mut::<State>().shader_caps = caps;
}
/// Host-selected game directory for derived WGSL and pipeline recipes. The frontend bounds and validates its
/// cache; no guest shader token stream is written here.
pub fn set_shader_cache(ext: &mut Ext, directory: Option<std::path::PathBuf>) {
    let state = ext.get_mut::<State>();
    if let Some(gpu) = &mut state.gpu {
        gpu.set_pipeline_cache_directory(directory.as_deref());
    }
    state.shader_cache = directory;
}
/// Counts shader models without retaining or exporting guest shader contents.
/// Array order: 1.1, 1.2, 1.3, 1.4, 2.0, 2.1, 3.0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShaderStats {
    pub vertex: [u64; 7],
    pub pixel: [u64; 7],
    pub malformed: u64,
    pub untranslated: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct Diagnostics {
    pub live_interfaces: usize,
    pub pending_waits: usize,
    pub pending_readbacks: usize,
    pub gpu: Option<adv_device::gpu::Stats>,
    pub shaders: ShaderStats,
    pub frames: FrameCounters,
}
pub use recording::Counters as FrameCounters;
pub use recording::trace::take_or_arm as frame_trace;
/// The frame counters, once a D3D9 device has existed.
pub fn frame_counters(ext: &Ext) -> Option<FrameCounters> {
    ext.try_get::<State>().map(|state| state.frames)
}

#[cfg(feature = "d3d9-counters")]
pub fn traffic(ext: &Ext) -> Option<adv_device::gpu::Traffic> {
    Some(ext.try_get::<State>()?.gpu.as_ref()?.traffic())
}
pub fn diagnostics(ext: &Ext, objects: &Objects) -> Diagnostics {
    let state = ext.get::<State>();
    Diagnostics {
        live_interfaces: objects.alias_count(state.com.namespace()),
        pending_waits: state.pending.len(),
        pending_readbacks: state.transfers.len(),
        gpu: state.gpu.as_ref().map(|g| {
            let mut stats = g.stats();
            let (waits, ns) = state.shader_translations.counters.snapshot();
            let (program_waits, program_ns) = state.programs.counters.snapshot();
            stats.compile_waits += waits + program_waits;
            stats.compile_wait_ns += ns + program_ns;
            stats
        }),
        shaders: ShaderStats {
            untranslated: state.shader_translations.failures(),
            ..state.shader_stats
        },
        frames: state.frames,
    }
}
/// Upload bytes snapshotted when the upload was recorded.
#[derive(Clone)]
enum Pixels {
    Host(Arc<Vec<u8>>, UploadKey),
    Staged(adv_device::gpu::Staged, UploadKey),
    Shared(adv_device::gpu::SharedRows, UploadKey),
}
#[derive(Clone, Copy, Hash)]
enum UploadKey {
    Admission(u64),
    Content(u128),
}
impl Pixels {
    fn len(&self) -> usize {
        match self {
            Self::Host(pixels, _) => pixels.len(),
            Self::Staged(staged, _) => staged.len(),
            Self::Shared(rows, _) => rows.staged().len(),
        }
    }
    fn key(&self) -> UploadKey {
        let (Self::Host(_, key) | Self::Staged(_, key) | Self::Shared(_, key)) = self;
        *key
    }
}
impl std::hash::Hash for Pixels {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl State {
    fn admit_upload(&mut self) -> u64 {
        self.upload_admission += 1;
        self.upload_admission
    }
}

// Keep ordinary hot commands inline. Only a parked command requires allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
enum Operation {
    Clear {
        target: Target,
        outputs: [Option<crate::record::ResourceKey>; 4],
        rectangle: adv_device::surface::Rect,
        color: Option<[f64; 4]>,
        depth: Option<f32>,
        stencil: Option<u32>,
    },
    Present {
        owner: Id,
        target: swapchain::SwapTarget,
        hwnd: u32,
        token: u64,
        surface: u32,
        deadline: Option<u64>,
        repeat_slot: Option<pacing::Slot>,
        copy: Option<presentation::Copy>,
    },
    Upload {
        resource: Id,
        level: Option<u32>,
        target: Target,
        pixels: Pixels,
        pitch: u32,
        rectangle: adv_device::surface::Rect,
        /// The guest pixels the upload read, for text records.
        guest: Option<adv_machine::text_records::Plane>,
    },
    Copy {
        source: adv_device::gpu::Image,
        mapping: adv_device::gpu::BlitMapping,
        destination: Target,
        /// The part of the mapped destination that is written.
        region: adv_device::surface::Rect,
        filter: adv_device::gpu::Filter,
        resources: [Id; 2],
        /// The content level each image holds within its resource.
        levels: [u32; 2],
    },
    Draw(fixed::Draw),
    Flush {
        owner: Id,
        token: u64,
        reason: recording::Reason,
    },
}
struct Pending {
    context: u32,
    event: u32,
    owner: Id,
    /// At most the two controlling surface identities of a pending blit.
    resources: [Option<Id>; 2],
    operation: Option<Box<Operation>>,
    result: Option<Result<Completion, Error>>,
}
enum Completion {
    Command,
    Presented(u64, Option<u64>),
    Repeated {
        serial: u64,
        deadline: Option<u64>,
        extension: pacing::Extension,
    },
}

pub use direct::body_services_ext;
pub use pacing::{interrupt_repeat, interrupt_repeat_services};

pub fn register(registry: &mut Registry) {
    // Wine 11 dlls/d3d9/d3d9.spec: stdcall DebugSetMute(). The retail runtime
    // has no debug output to mute, but proxy DLLs forward this call.
    crate::interop::ddi::register_proc(registry, "d3d9.dll", "DebugSetMute", 0, |_| {
        Outcome::Return(0)
    });
    for api in [
        create_ABI,
        create_ex_ABI,
        factory_query_ABI,
        factory_add_ref_ABI,
        factory_release_ABI,
        adapter_count_ABI,
        create_device_ABI,
        device_query_ABI,
        device_add_ref_ABI,
        device_release_ABI,
        cooperative_ABI,
        get_direct3d_ABI,
        begin_scene_ABI,
        end_scene_ABI,
        clear_ABI,
        present_ABI,
        with_private_releases!(reset_ABI),
        register_software_ABI,
        swapchain_count_ABI,
        raster_status_ABI,
        validate_device_ABI,
        set_gamma_ABI,
        get_gamma_ABI,
        set_clip_status_ABI,
        get_clip_status_ABI,
        set_palette_entries_ABI,
        get_palette_entries_ABI,
        set_current_palette_ABI,
        get_current_palette_ABI,
    ] {
        registry.register(api);
    }
    resources::register(registry);
    fixed::register(registry);
    readback::register(registry);
    residency::register(registry);
    stretch::register(registry);
    capabilities::register(registry);
    targets::register(registry);
    buffers::register(registry);
    declaration::register(registry);
    creation::register(registry);
    depth::register(registry);
    memory::register(registry);
    cursor::register(registry);
    dirty::register(registry);
    dc::register(registry);
    update_texture::register(registry);
    shaders::register(registry);
    programmable::register(registry);
    swapchain::register(registry);
    ex::register(registry);
    queries::register(registry);
    d3d8::register(registry);
    crate::refcounts::install(registry, "d3d9.dll");
}

fn method_owner(signature: &adv_abi::signature::Signature) -> &'static str {
    signature
        .module
        .strip_suffix("Ex")
        .filter(|base| adv_abi::signature::lookup_com(base, signature.name).is_some())
        .unwrap_or(signature.module)
}

/// Install hookable, guest-resident vtables from generated COM slot metadata.
pub fn install<B: Backend>(
    machine: &mut Machine<B>,
    provider: SurfaceProvider,
) -> Result<(), String> {
    let tables = publish_tables(machine)?;
    let com = Com::new(&mut machine.sys.objects).ok_or("D3D9 COM namespace exhausted")?;
    machine.ext.insert(State {
        com,
        tables,
        gpu: None,
        upload_admission: 0,
        upload_scratch: Vec::new(),
        copy_scratch: Vec::new(),
        provider,
        pending: Vec::new(),
        private_releases: Vec::new(),
        private_releases64: Vec::new(),
        transfers: Vec::new(),
        dcs: Vec::new(),
        sender: None,
        wake: None,
        copy: true,
        shader_caps: ShaderCaps::default(),
        shader_stats: ShaderStats::default(),
        shader_translations: shaders::TranslationCache::default(),
        programs: programmable::ProgramCache::default(),
        indices: recording::IndexCache::default(),
        shader_cache: None,
        frames: FrameCounters::default(),
        raster_poll: pacing::RasterPoll::default(),
        fullscreen: None,
        verify_frames: std::env::var("ADV_VERIFY_FRAMES").as_deref() == Ok("1"),
        shared: Rc::new(RefCell::new(SharedD3D9::default())),
    });
    machine.sys.add_body_services(direct::body_services);
    Ok(())
}

/// Install Direct3D 9 host state for a pure 64-bit process without 32-bit vtables.
pub fn install64(
    services: &mut adv_machine::Services,
    ext: &mut Ext,
    provider: SurfaceProvider,
) -> Result<(), String> {
    let com = Com::new(&mut services.objects).ok_or("D3D9 COM namespace exhausted")?;
    ext.insert(State {
        com,
        tables: BTreeMap::new(),
        gpu: None,
        upload_admission: 0,
        upload_scratch: Vec::new(),
        copy_scratch: Vec::new(),
        provider,
        pending: Vec::new(),
        private_releases: Vec::new(),
        private_releases64: Vec::new(),
        transfers: Vec::new(),
        dcs: Vec::new(),
        sender: None,
        wake: None,
        copy: true,
        shader_caps: ShaderCaps::default(),
        shader_stats: ShaderStats::default(),
        shader_translations: shaders::TranslationCache::default(),
        programs: programmable::ProgramCache::default(),
        indices: recording::IndexCache::default(),
        shader_cache: None,
        frames: FrameCounters::default(),
        raster_poll: pacing::RasterPoll::default(),
        fullscreen: None,
        verify_frames: std::env::var("ADV_VERIFY_FRAMES").as_deref() == Ok("1"),
        shared: Rc::new(RefCell::new(SharedD3D9::default())),
    });
    Ok(())
}

/// The vtable of every interface, by its name.
fn publish_tables<B: Backend>(
    machine: &mut Machine<B>,
) -> Result<BTreeMap<&'static str, u32>, String> {
    let mut tables = BTreeMap::new();
    for interface in [
        "IDirect3D9",
        "IDirect3D9Ex",
        "IDirect3DDevice9",
        "IDirect3DDevice9Ex",
        "IDirect3DTexture9",
        "IDirect3DSurface9",
        "IDirect3DVertexBuffer9",
        "IDirect3DIndexBuffer9",
        "IDirect3DVertexDeclaration9",
        "IDirect3DVertexShader9",
        "IDirect3DPixelShader9",
        "IDirect3DStateBlock9",
        "IDirect3DSwapChain9",
        "IDirect3DSwapChain9Ex",
        "IDirect3DQuery9",
    ] {
        let signatures: Vec<_> = adv_abi::signature::com_signatures()
            .iter()
            .filter(|s| s.module == interface)
            .collect();
        if signatures.is_empty() {
            return Err(format!("missing COM metadata: {interface}"));
        }
        let table = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, signatures.len() as u32 * 4, Prot::RW)
            .map_err(|e| e.to_string())?;
        for signature in signatures {
            let method = format!("{}::{}", method_owner(signature), signature.name);
            let thunk = machine
                .sys
                .thunks
                .publish(&mut machine.cpu, "d3d9.dll", &method)
                .map_err(|e| e.to_string())?;
            if let Some(body) = direct::lookup(&method)
                && let Some(index) = machine.sys.thunks.published_index("d3d9.dll", &method)
            {
                machine.sys.bind_thunk_body(index, body);
            }
            let slot = signature.com_slot.unwrap();
            machine
                .cpu
                .write_u32(table + u32::from(slot) * 4, thunk)
                .map_err(|e| e.to_string())?;
        }
        tables.insert(interface, table);
    }
    d3d8::install(machine, &mut tables)?;
    Ok(tables)
}
pub fn set_gpu(ext: &mut Ext, mut gpu: Gpu) -> Result<(), String> {
    let state = ext.get_mut::<State>();
    if state.gpu.is_some() {
        return Err("D3D9 GPU already installed".into());
    }
    state.shader_translations.ieee_f32 = gpu.device().caps().ieee_f32;
    gpu.set_pipeline_cache_directory(state.shader_cache.as_deref());
    gpu.set_wake(state.wake.clone());
    state.gpu = Some(gpu);
    Ok(())
}
pub fn set_background(
    ext: &mut Ext,
    sender: adv_sync::background::LocalSender,
    wake: adv_sync::WakeEvent,
) {
    let state = ext.get_mut::<State>();
    let wake = std::sync::Arc::new(wake);
    if let Some(gpu) = &state.gpu {
        gpu.set_wake(Some(wake.clone()));
    }
    state.sender = Some(sender);
    state.wake = Some(wake);
}
/// Assemble an installed child frontend with the parent's host-device and
/// completion policy. Guest COM objects, vtables and pending work stay local.
pub fn fork_host_state(parent: &Ext, child: &mut Ext) -> Result<(), String> {
    let source = parent.get::<State>();
    let destination = child.get_mut::<State>();
    if destination.gpu.is_some() {
        return Err("D3D9 child GPU already installed".into());
    }
    let gpu = source
        .gpu
        .as_ref()
        .map(Gpu::fork)
        .transpose()
        .map_err(|error| error.to_string())?;
    destination.provider = source.provider;
    destination.sender = source.sender.clone();
    destination.wake = source.wake.clone();
    destination.copy = source.copy;
    destination.shader_caps = source.shader_caps;
    destination.shader_cache = source.shader_cache.clone();
    destination.verify_frames = source.verify_frames;
    if let Some(gpu) = gpu {
        set_gpu(child, gpu)?;
    }
    Ok(())
}
pub fn readback_image(
    ext: &mut Ext,
    image: &adv_device::gpu::Image,
) -> Result<adv_device::gpu::Readback, Error> {
    let state = ext.get_mut::<State>();
    state
        .gpu
        .as_mut()
        .ok_or_else(|| Error::Unavailable("D3D9 GPU absent".into()))?
        .readback(image, state.wake.clone())
}
fn com(env: &ServiceEnv<'_>) -> Com {
    env.ext.get::<State>().com
}
fn alloc(env: &mut ServiceEnv<'_>, len: u32) -> Option<u32> {
    let allocator = env.ext.get::<State>().provider.allocator;
    (allocator.allocate)(env, len).and_then(|addr| u32::try_from(addr).ok())
}
fn alloc_storage(env: &mut ServiceEnv<'_>, len: u32) -> Option<u64> {
    if env.is_64() {
        env.vm.alloc_storage(len, 16).ok()
    } else {
        let allocator = env.ext.get::<State>().provider.allocator;
        (allocator.allocate)(env, len)
    }
}
fn free_storage(env: &mut ServiceEnv<'_>, address: u64) {
    if address == 0 {
        return;
    }
    if env.is_64() {
        env.vm.free_storage(address);
    } else {
        let allocator = env.ext.get::<State>().provider.allocator;
        (allocator.free)(env, address);
    }
}
fn free(env: &mut ServiceEnv<'_>, pointer: u32) {
    if env.is_64() {
        crate::win64::ComArena64::free_interface(env.ext, pointer);
        return;
    }
    let allocator = env.ext.get::<State>().provider.allocator;
    (allocator.free)(env, u64::from(pointer));
}
/// The device whose `children` index lists this object.
fn child_owner(payload: &Payload) -> Option<Id> {
    Some(match payload {
        Payload::Resource(r) => r.device,
        Payload::Buffer(r) => r.device,
        Payload::Declaration(r) => r.device,
        Payload::Shader(r) => r.device,
        Payload::StateBlock(r) => r.device,
        Payload::SwapChain(chain) => chain.device(),
        Payload::Query(q) => q.device,
        _ => return None,
    })
}
/// The dialect an object's guest interfaces follow: its factory's or device's.
fn dialect(env: &ServiceEnv<'_>, payload: &Payload) -> Dialect {
    match payload {
        Payload::Factory(dialect) => *dialect,
        Payload::Device(device) => device.dialect,
        other => child_owner(other)
            .and_then(
                |owner| match com(env).get_identity(&env.services.objects, owner) {
                    Some(Payload::Device(device)) => Some(device.dialect),
                    _ => None,
                },
            )
            .unwrap_or_default(),
    }
}
fn object(
    env: &mut ServiceEnv<'_>,
    interface: &'static str,
    iid: Iid,
    payload: Payload,
) -> Option<(u32, Id)> {
    let (interface, iid) = d3d8::face(dialect(env, &payload), interface, iid);
    let pointer = if env.is_64() {
        crate::win64::ComArena64::alloc_interface_named(env, "d3d9.dll", interface, || {
            let mut signatures: Vec<_> = adv_abi::signature::com_signatures()
                .iter()
                .filter(|s| s.module == interface)
                .collect();
            signatures.sort_by_key(|s| s.com_slot.unwrap_or(u16::MAX));
            signatures
                .into_iter()
                .map(|s| format!("{}::{}", method_owner(s), s.name))
                .collect()
        })?
    } else {
        let table = *env.ext.get::<State>().tables.get(interface)?;
        let pointer = alloc(env, 8)?;
        if env
            .vm
            .mem_mut()
            .write_u32(u64::from(pointer), table)
            .is_err()
        {
            free(env, pointer);
            return None;
        }
        pointer
    };
    let Some(id) = com(env).create(&mut env.services.objects, pointer.into(), iid, payload) else {
        free(env, pointer);
        return None;
    };
    if let Some(owner) = com(env)
        .get_identity(&env.services.objects, id)
        .and_then(child_owner)
        && let Some(Payload::Device(d)) =
            com(env).get_identity_mut(&mut env.services.objects, owner)
    {
        d.hot.borrow_mut().children.insert(pointer, id);
    }
    if !env.is_64() {
        let container = match com(env).get_identity(&env.services.objects, id) {
            Some(Payload::Resource(r)) => r.container,
            _ => None,
        };
        if let Some(parent) = container {
            com(env).alias_guest_in(env.vm.mem_mut(), &env.services.objects, id, parent);
        } else {
            com(env).enable_guest_in(env.vm, env.services, id);
        }
    }
    Some((pointer, id))
}
/// Register a base interface of `id` under its dialect's IID.
fn register_base(env: &mut ServiceEnv<'_>, id: Id, iid: Iid, pointer: u32) -> bool {
    let dialect = com(env)
        .get_identity(&env.services.objects, id)
        .map_or_else(Dialect::default, |payload| dialect(env, payload));
    let (_, iid) = d3d8::face(dialect, "", iid);
    com(env).register_interface(&mut env.services.objects, id, iid, pointer.into())
}
fn destroy(env: &mut ServiceEnv<'_>, destroyed: Destroyed<Payload>) {
    // Interfaces, not the payload's pointer field, name every registration.
    let mut child = None;
    if let Some(owner) = child_owner(&destroyed.value)
        && let Some(Payload::Device(d)) =
            com(env).get_identity_mut(&mut env.services.objects, owner)
    {
        for &pointer in &destroyed.interfaces {
            let id = d.hot.borrow_mut().remove_child(pointer as u32);
            child = child.or(id);
        }
    }

    if let Payload::Device(device) = destroyed.value {
        env.ext.get_mut::<State>().indices = recording::IndexCache::default();
        {
            let mut shared = env.ext.get::<State>().shared.borrow_mut();
            shared.remove_device(device.pointer);
            for &pointer in &destroyed.interfaces {
                shared.remove_device(pointer as u32);
            }
        }
        let provider = env.ext.get::<State>().provider;
        if env.ext.get::<State>().fullscreen == Some(device.pointer) {
            env.ext.get_mut::<State>().fullscreen = None;
        }
        (provider.device_released)(env, device.pointer);
        targets::release_binding(env, device.render_target);
        targets::release_binding(env, device.secondary_render_target);
        targets::release_binding(env, device.depth_stencil);
        let (buffers, shaders, texture) = {
            let mut hot = device.hot.borrow_mut();
            (
                std::mem::take(&mut hot.buffers),
                std::mem::take(&mut hot.shaders),
                hot.texture.take(),
            )
        };
        buffers::release_bindings(env, buffers);
        for id in device.implicit_declarations.into_values() {
            if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id) {
                destroy(env, dead);
            }
        }
        shaders::release_bindings(env, shaders);
        if let Some(recording) = device.recording {
            shaders::stateblocks::release_snapshot(env, recording);
        }
        d3d8::release_handles(env, device.handles);
        for binding in [texture, device.chain.back_buffer, device.swap_chain]
            .into_iter()
            .flatten()
            .chain(device.chain.extra_back_buffers)
        {
            if let Some(Some(resource)) =
                com(env).release_internal(&mut env.services.objects, binding)
            {
                destroy(env, resource);
            }
        }
        let _ = (provider.remove)(env.ext, env.vm.mem_mut(), device.chain.surface);
        presentation::release(env, device.chain.front);
        presentation::release(env, device.chain.flip_front);
        if let Some(released) = com(env).release_identity(&mut env.services.objects, device.factory)
            && let Some(factory) = released.destroyed
        {
            destroy(env, factory);
        }
    } else if let Payload::Resource(resource) = destroyed.value {
        recording::forget(env, resource.device, child, resource.pointer);
        resources::destroy(env, *resource);
    } else if let Payload::Buffer(buffer) = destroyed.value {
        buffers::destroy(env, buffer);
    } else if let Payload::Query(q) = destroyed.value {
        queries::destroy(env, q);
    } else if let Payload::SwapChain(chain) = destroyed.value {
        swapchain::destroy(env, child, chain);
    } else if let Payload::StateBlock(block) = destroyed.value {
        {
            let mut shared = env.ext.get::<State>().shared.borrow_mut();
            for &pointer in &destroyed.interfaces {
                shared.remove_state_block(pointer as u32);
            }
        }
        shaders::stateblocks::destroy(env, *block);
    }
    for pointer in destroyed.interfaces {
        free(env, pointer as u32);
    }
}
fn child_parent(env: &ServiceEnv<'_>, pointer: u32, references: u32) -> Option<Id> {
    let payload = com(env).get::<Payload>(&env.services.objects, pointer.into())?;
    if !matches!(payload, Payload::SwapChain(_) | Payload::Query(_)) {
        return None;
    }
    let id = com(env).identity::<Payload>(&env.services.objects, pointer.into())?;
    (com(env).references(&env.services.objects, id)? == references)
        .then(|| child_owner(payload).unwrap())
}
fn child_device_op(env: &mut ServiceEnv<'_>, owner: Id) -> Result<u32, u32> {
    let Some(pointer) = com(env)
        .canonical(&env.services.objects, owner)
        .map(|p| p as u32)
    else {
        return Err(INVALID);
    };
    if add_ref(env, pointer).is_none() {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
fn child_device(env: &mut ServiceEnv<'_>, owner: Id, output: GuestPtr<u32>) -> u32 {
    if env.vm.mem_mut().write_u32(output.addr().into(), 0).is_err() {
        return INVALID;
    }
    let pointer = match child_device_op(env, owner) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if env
        .vm
        .mem_mut()
        .write_u32(output.addr().into(), pointer)
        .is_err()
    {
        release(env, pointer);
        return INVALID;
    }
    0
}
fn release_parent(env: &ServiceEnv<'_>, pointer: u32) -> Option<Id> {
    let pointer = resources::container_pointer(env, pointer).unwrap_or(pointer);
    resources::parent_on_last_public_release(env, pointer)
        .or_else(|| buffers::parent_on_last_public_release(env, pointer))
        .or_else(|| declaration::parent_on_last_public_release(env, pointer))
        .or_else(|| shaders::parent_on_last_public_release(env, pointer))
        .or_else(|| child_parent(env, pointer, 1))
}
fn release(env: &mut ServiceEnv<'_>, pointer: u32) -> u32 {
    if let Some(parent) = resources::container_pointer(env, pointer) {
        return release(env, parent);
    }
    let parent = release_parent(env, pointer);
    let Some(released) = com(env).release::<Payload>(&mut env.services.objects, pointer.into())
    else {
        return 0;
    };
    if let Some(dead) = released.destroyed {
        destroy(env, dead);
    }
    if let Some(parent) = parent
        && let Some(released) = com(env).release_identity(&mut env.services.objects, parent)
        && let Some(dead) = released.destroyed
    {
        destroy(env, dead);
    }
    released.references
}
fn add_ref(env: &mut ServiceEnv<'_>, pointer: u32) -> Option<u32> {
    if let Some(parent) = resources::container_pointer(env, pointer) {
        return add_ref(env, parent);
    }
    let parent = resources::parent_on_first_public_retain(env, pointer)
        .or_else(|| buffers::parent_on_first_public_retain(env, pointer))
        .or_else(|| declaration::parent_on_first_public_retain(env, pointer))
        .or_else(|| shaders::parent_on_first_public_retain(env, pointer))
        .or_else(|| child_parent(env, pointer, 0));
    if let Some(parent) = parent {
        com(env).add_ref_identity(&mut env.services.objects, parent)?;
    }
    let references = com(env).add_ref::<Payload>(&mut env.services.objects, pointer.into());
    if references.is_none()
        && let Some(parent) = parent
    {
        let _ = com(env).release_identity(&mut env.services.objects, parent);
    }
    references
}
fn query_iid(env: &mut ServiceEnv<'_>, this: u32, iid: Iid) -> Result<u32, u32> {
    if resources::container_pointer(env, this).is_some() {
        let pointer = match com(env).resolve_interface::<Payload>(
            &mut env.services.objects,
            this.into(),
            iid,
        ) {
            Ok(pointer) => pointer as u32,
            Err(QueryError::NoInterface) => return Err(NO_INTERFACE),
            Err(_) => return Err(INVALID),
        };
        if add_ref(env, pointer).is_none() {
            return Err(OUT_OF_MEMORY);
        }
        return Ok(pointer);
    }
    let parent = resources::parent_on_first_public_retain(env, this)
        .or_else(|| buffers::parent_on_first_public_retain(env, this))
        .or_else(|| declaration::parent_on_first_public_retain(env, this))
        .or_else(|| shaders::parent_on_first_public_retain(env, this))
        .or_else(|| child_parent(env, this, 0));
    if let Some(parent) = parent
        && com(env)
            .add_ref_identity(&mut env.services.objects, parent)
            .is_none()
    {
        return Err(OUT_OF_MEMORY);
    }
    let query = com(env).query::<Payload>(&mut env.services.objects, this.into(), iid);
    if query.is_err()
        && let Some(parent) = parent
    {
        let _ = com(env).release_identity(&mut env.services.objects, parent);
    }
    match query {
        Ok(pointer) => Ok(pointer as u32),
        Err(QueryError::NoInterface) => Err(NO_INTERFACE),
        Err(QueryError::ReferenceLimit) => Err(OUT_OF_MEMORY),
        Err(QueryError::InvalidObject) => Err(INVALID),
    }
}
fn query(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    iid: GuestPtr<Iid>,
    output: GuestPtr<u32>,
) -> Outcome {
    if output.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let Ok(iid) = iid.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    let result = env.with_service_env(|env| query_iid(env, this.addr(), iid));
    match result {
        Ok(pointer) => match output.write(env.cpu, pointer) {
            Ok(()) => Outcome::Return(0),
            Err(_) => {
                env.with_service_env(|env| {
                    release(env, pointer);
                });
                Outcome::Return(INVALID)
            }
        },
        Err(code) => Outcome::Return(code),
    }
}
fn release_op(env: &mut ServiceEnv<'_>, this: u32) -> ServiceOutcome {
    let Some(id) = com(env).identity::<Payload>(&env.services.objects, this.into()) else {
        return ServiceOutcome::Return(0);
    };
    let owner = recording::owner(env, id);
    let refs = com(env).references(&env.services.objects, owner);
    let stateblock_last = matches!(
        com(env).get_identity(&env.services.objects, id),
        Some(Payload::StateBlock(_))
    ) && com(env).references(&env.services.objects, id) == Some(1);
    if owner != id
        && refs != Some(0)
        && !(refs == Some(1) && (stateblock_last || release_parent(env, this) == Some(owner)))
    {
        return ServiceOutcome::Return(release(env, this));
    }
    recording::barrier(env, owner, recording::Reason::Release, move |env| {
        ServiceOutcome::Return(release(env, this))
    })
}
macro_rules! unknown {
    ($query:ident, $add:ident, $release:ident, $q:tt, $a:tt, $r:tt) => {
        #[win32(d3d9, name = $q, level = implement)]
        fn $query(
            env: &mut Env<'_>,
            this: GuestPtr<()>,
            iid: GuestPtr<Iid>,
            output: GuestPtr<u32>,
        ) -> Outcome {
            query(env, this, iid, output)
        }
        #[win32(d3d9, name = $a, level = implement)]
        fn $add(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
            env.with_service_env(|env| add_ref(env, this.addr()).unwrap_or(0))
        }
        #[win32(d3d9, name = $r, level = implement)]
        fn $release(env: &mut Env<'_>, this: GuestPtr<()>) -> Outcome {
            let outcome = crate::run_service_with(env, |env| release_op(env, this.addr()));
            resources::finish_private_releases_win32(env, outcome)
        }
    };
}
mod buffers;
mod declaration;
mod depth;
mod queries;
mod resources;
mod shaders;
mod swapchain;
unknown!(
    factory_query,
    factory_add_ref,
    factory_release,
    "IDirect3D9::QueryInterface",
    "IDirect3D9::AddRef",
    "IDirect3D9::Release"
);
unknown!(
    device_query,
    device_add_ref,
    device_release,
    "IDirect3DDevice9::QueryInterface",
    "IDirect3DDevice9::AddRef",
    "IDirect3DDevice9::Release"
);

fn create_factory_ex(env: &mut ServiceEnv<'_>, version: u32) -> Result<u32, u32> {
    if !matches!(version & !0x8000_0000, 31 | 32) {
        return Err(UNAVAILABLE);
    }
    let Some((pointer, id)) = object(
        env,
        "IDirect3D9Ex",
        IID_FACTORY_EX,
        Payload::Factory(Dialect::D3D9),
    ) else {
        return Err(OUT_OF_MEMORY);
    };
    assert!(register_base(env, id, IID_FACTORY, pointer));
    Ok(pointer)
}

#[win32(d3d9, name = "Direct3DCreate9Ex", level = implement)]
fn create_ex(env: &mut Env<'_>, version: u32, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    match env.with_service_env(|env| create_factory_ex(env, version)) {
        Ok(pointer) => capabilities::put(env, output, pointer),
        Err(code) => code,
    }
}

fn create_factory(env: &mut ServiceEnv<'_>, version: u32) -> u32 {
    if !matches!(version & !0x8000_0000, 31 | 32) {
        return 0;
    }
    object(
        env,
        "IDirect3D9",
        IID_FACTORY,
        Payload::Factory(Dialect::D3D9),
    )
    .map_or(0, |v| v.0)
}

#[win32(d3d9, name = "Direct3DCreate9", level = implement)]
fn create(env: &mut Env<'_>, version: u32) -> GuestPtr<()> {
    GuestPtr::new(env.with_service_env(|env| create_factory(env, version)))
}
#[win32(d3d9, name = "IDirect3D9::GetAdapterCount", level = implement)]
fn adapter_count(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| {
        u32::from(matches!(
            com(env).get::<Payload>(&env.services.objects, this.addr().into()),
            Some(Payload::Factory(_))
        ))
    })
}
fn get_direct3d_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(factory) = device(env, this).map(|d| d.factory) else {
        return Err(INVALID);
    };
    if !matches!(
        com(env).get_identity(&env.services.objects, factory),
        Some(Payload::Factory(_))
    ) {
        return Err(INVALID);
    }
    let Some(pointer) = com(env)
        .canonical(&env.services.objects, factory)
        .map(|p| p as u32)
    else {
        return Err(INVALID);
    };
    if com(env)
        .add_ref_identity(&mut env.services.objects, factory)
        .is_none()
    {
        return Err(OUT_OF_MEMORY);
    }
    Ok(pointer)
}
#[win32(d3d9, name = "IDirect3DDevice9::GetDirect3D", level = implement)]
fn get_direct3d(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    if output.write(env.cpu, 0).is_err() {
        return INVALID;
    }
    let pointer = match env.with_service_env(|env| get_direct3d_op(env, this.addr())) {
        Ok(pointer) => pointer,
        Err(code) => return code,
    };
    if output.write(env.cpu, pointer).is_err() {
        env.with_service_env(|env| {
            release(env, pointer);
        });
        return INVALID;
    }
    0
}
fn presentation_unavailable(
    parameters: D3DPRESENT_PARAMETERS,
    copy: bool,
    extended: bool,
) -> Option<String> {
    let mut reasons = Vec::new();
    for (name, value, supported) in [
        (
            "MultiSampleType",
            parameters.MultiSampleType as u32,
            parameters.MultiSampleType == 0,
        ),
        (
            "MultiSampleQuality",
            parameters.MultiSampleQuality,
            parameters.MultiSampleQuality == 0,
        ),
        (
            "SwapEffect",
            parameters.SwapEffect as u32,
            parameters.SwapEffect == 1
                || parameters.SwapEffect == 2
                || copy && parameters.SwapEffect == 3,
        ),
        (
            "BackBufferCount",
            parameters.BackBufferCount,
            extended || parameters.BackBufferCount <= 3,
        ),
        (
            "Flags",
            parameters.Flags,
            parameters.Flags & !(3 | D3DPRESENTFLAG_VIDEO) == 0,
        ),
        (
            "AutoDepthStencilFormat",
            parameters.AutoDepthStencilFormat,
            parameters.EnableAutoDepthStencil == 0
                || depth::format(parameters.AutoDepthStencilFormat).is_some(),
        ),
        (
            "PresentationInterval",
            parameters.PresentationInterval,
            matches!(parameters.PresentationInterval, 0 | 1 | 0x80000000),
        ),
        (
            "BackBufferFormat",
            parameters.BackBufferFormat,
            matches!(parameters.BackBufferFormat, 0 | 21 | 22),
        ),
    ] {
        if !supported {
            reasons.push(format!("{name}={value:#x} ({value})"));
        }
    }
    (!reasons.is_empty()).then(|| {
        format!(
            "unsupported presentation parameters: {}",
            reasons.join(", ")
        )
    })
}
fn warn_create_unavailable(
    env: &mut ServiceEnv<'_>,
    adapter: u32,
    kind: i32,
    focus: u32,
    flags: u32,
    input: Option<D3DPRESENT_PARAMETERS>,
    reason: &str,
) {
    let parameters = input.map_or_else(|| "parameters not read".into(), |p| format!(
        "requested BackBufferWidth={}, BackBufferHeight={}, BackBufferFormat={}, BackBufferCount={}, MultiSampleType={}, MultiSampleQuality={}, SwapEffect={}, hDeviceWindow={:#x}, Windowed={}, EnableAutoDepthStencil={}, AutoDepthStencilFormat={}, Flags={:#x}, FullScreen_RefreshRateInHz={}, PresentationInterval={:#x}",
        p.BackBufferWidth, p.BackBufferHeight, p.BackBufferFormat, p.BackBufferCount,
        p.MultiSampleType, p.MultiSampleQuality, p.SwapEffect, p.hDeviceWindow,
        p.Windowed, p.EnableAutoDepthStencil, p.AutoDepthStencilFormat, p.Flags,
        p.FullScreen_RefreshRateInHz, p.PresentationInterval,
    ));
    adv_abi::warn_unavailable_service(
        env,
        "IDirect3D9::CreateDevice",
        &format!(
            "{reason}; adapter={adapter}, device_type={kind}, focus={focus:#x}, behavior_flags={flags:#x}; {parameters}"
        ),
    );
}
fn normalize(
    env: &ServiceEnv<'_>,
    mut parameters: D3DPRESENT_PARAMETERS,
    focus: u32,
    windowed_reset: Option<u32>,
    extended: bool,
) -> Result<D3DPRESENT_PARAMETERS, u32> {
    if extended && parameters.BackBufferCount > 30 {
        return Err(INVALID);
    }
    // COPY has one preserved back buffer and cannot use multisampling. Zero
    // count is the SDK spelling for one, normalized below for both swap effects.
    if parameters.SwapEffect == 3
        && (parameters.BackBufferCount > 1 || parameters.MultiSampleType != 0)
    {
        return Err(INVALID);
    }
    if presentation_unavailable(parameters, env.ext.get::<State>().copy, extended).is_some() {
        return Err(UNAVAILABLE);
    }
    if parameters.hDeviceWindow == 0 {
        parameters.hDeviceWindow = focus;
    }
    let provider = env.ext.get::<State>().provider;
    let (width, height) = (provider.window)(
        env.ext,
        &env.services.objects,
        parameters.hDeviceWindow,
        windowed_reset,
    )
    .filter(|&(width, height)| width != 0 && height != 0)
    .ok_or(INVALID)?;
    if parameters.BackBufferWidth == 0 {
        parameters.BackBufferWidth = width;
    }
    if parameters.BackBufferHeight == 0 {
        parameters.BackBufferHeight = height;
    }
    if parameters.BackBufferFormat == 0 {
        parameters.BackBufferFormat = 22;
    }
    parameters.BackBufferCount = parameters.BackBufferCount.max(1);
    Ok(parameters)
}
#[win32(d3d9, name = "IDirect3D9::CreateDevice", level = implement)]
fn create_device(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    focus: Handle,
    flags: u32,
    parameters: GuestPtr<D3DPRESENT_PARAMETERS>,
    output: GuestPtr<u32>,
) -> Outcome {
    let parameters = d3d8::Presentation::Nine(parameters);
    create_device_from(env, this, adapter, kind, focus, flags, parameters, output)
}
fn create_device_core(
    env: &mut ServiceEnv<'_>,
    this: u32,
    adapter: u32,
    kind: i32,
    focus: u32,
    flags: u32,
    input: D3DPRESENT_PARAMETERS,
) -> Result<(u32, D3DPRESENT_PARAMETERS), u32> {
    let Some(factory) = com(env).identity::<Payload>(&env.services.objects, this.into()) else {
        return Err(INVALID);
    };
    if !matches!(
        com(env).get_identity(&env.services.objects, factory),
        Some(Payload::Factory(_))
    ) || adapter != 0
        || kind != 1
    {
        return Err(INVALID);
    }
    let creation = match creation::State::new(adapter, kind, focus, flags) {
        Ok(creation) => creation,
        Err(error) => {
            if error == UNAVAILABLE {
                warn_create_unavailable(
                    env,
                    adapter,
                    kind,
                    focus,
                    flags,
                    None,
                    "requested device creation behavior policy is unavailable",
                );
            }
            return Err(error);
        }
    };
    let extended = com(env)
        .resolve_interface::<Payload>(&mut env.services.objects, this.into(), IID_FACTORY_EX)
        .is_ok();
    let normalized = match normalize(env, input, focus, None, extended) {
        Ok(p) => p,
        Err(e) => {
            if e == UNAVAILABLE {
                let copy = env.ext.get::<State>().copy;
                let reason = presentation_unavailable(input, copy, extended).unwrap();
                warn_create_unavailable(env, adapter, kind, focus, flags, Some(input), &reason);
            }
            return Err(e);
        }
    };
    let environment = match env.vm.as_win32_mut() {
        Some((_, cpu)) => match creation_environment(cpu, flags & 2 != 0) {
            Ok(environment) => environment,
            Err(error) => {
                warn_create_unavailable(
                    env,
                    adapter,
                    kind,
                    focus,
                    flags,
                    Some(input),
                    &format!("CPU floating-point creation environment is unavailable: {error}"),
                );
                return Err(UNAVAILABLE);
            }
        },
        None => None,
    };
    let target = match env.ext.get::<State>().gpu.as_ref() {
        Some(gpu) => gpu.presentation_target(
            normalized.BackBufferWidth,
            normalized.BackBufferHeight,
            false,
        ),
        None => {
            warn_create_unavailable(
                env,
                adapter,
                kind,
                focus,
                flags,
                Some(input),
                "GPU backend is not installed",
            );
            return Err(UNAVAILABLE);
        }
    };
    let target = match target {
        Ok(t) => t,
        Err(Error::Invalid(_)) => return Err(INVALID),
        Err(_) => return Err(DEVICE_LOST),
    };
    if com(env)
        .add_ref_identity(&mut env.services.objects, factory)
        .is_none()
    {
        return Err(OUT_OF_MEMORY);
    }
    let provider = env.ext.get::<State>().provider;
    let surface = match (provider.insert)(
        env.ext,
        target.with_alpha_mode(format::alpha_mode(normalized.BackBufferFormat)),
    ) {
        Ok(s) => s,
        Err(_) => {
            let _ = com(env).release_identity(&mut env.services.objects, factory);
            return Err(OUT_OF_MEMORY);
        }
    };
    let dialect = match com(env).get_identity(&env.services.objects, factory) {
        Some(Payload::Factory(dialect)) => *dialect,
        _ => unreachable!("the factory was checked above"),
    };
    let mut fixed = fixed::CachedFixed::new(
        dialect,
        normalized.BackBufferWidth,
        normalized.BackBufferHeight,
    );
    fixed.auto_depth(normalized.EnableAutoDepthStencil != 0);
    let hot = Rc::new(RefCell::new(HotDevice::new(fixed)));
    let device = Device {
        extended,
        max_latency: ex::DEFAULT_LATENCY,
        dialect,
        handles: d3d8::Handles::default(),
        pointer: 0,
        factory,
        chain: swapchain::Chain::new(normalized, surface),
        additional: Vec::new(),
        creator: env.context,
        preserve_fpu: flags & 2 != 0,
        creation,
        needs_reset: false,
        swap_chain: None,
        queries: queries::DeviceState::default(),
        depth_stencil: None,
        render_target: None,
        secondary_render_target: None,
        stale_mips: Default::default(),
        implicit_declarations: BTreeMap::new(),
        hot: Rc::clone(&hot),
        recording: None,
        frame: recording::Recording::default(),
        gpu_lost: false,
        misc: Misc::default(),
    };
    let Some((pointer, id)) = object(
        env,
        if extended {
            "IDirect3DDevice9Ex"
        } else {
            "IDirect3DDevice9"
        },
        IID_DEVICE,
        Payload::Device(Box::new(device)),
    ) else {
        let _ = (provider.remove)(env.ext, env.vm.mem_mut(), surface);
        let _ = com(env).release_identity(&mut env.services.objects, factory);
        return Err(OUT_OF_MEMORY);
    };
    if extended {
        assert!(register_base(env, id, IID_DEVICE_EX, pointer));
    }
    if let Some(Payload::Device(device)) = com(env).get_identity_mut(&mut env.services.objects, id)
    {
        device.pointer = pointer;
        device.hot.borrow_mut().pointer = pointer;
    }
    env.ext
        .get::<State>()
        .shared
        .borrow_mut()
        .register_device(pointer, hot);
    let back_buffer = resources::implicit_back_buffer(env, id, normalized, surface, false);
    let Some(back_buffer) = back_buffer else {
        release(env, pointer);
        return Err(OUT_OF_MEMORY);
    };
    let extra_back_buffers = match resources::extra_back_buffers(env, id, normalized) {
        Ok(buffers) => buffers,
        Err(error) => {
            if let Some(Some(dead)) =
                com(env).release_internal(&mut env.services.objects, back_buffer)
            {
                destroy(env, dead);
            }
            release(env, pointer);
            return Err(error);
        }
    };
    if let Some(Payload::Device(device)) = com(env).get_identity_mut(&mut env.services.objects, id)
    {
        device.chain.back_buffer = Some(back_buffer);
        device.chain.extra_back_buffers = extra_back_buffers;
    }
    targets::refresh_hot_id(env, id);
    let depth = match depth::implicit(env, id, normalized) {
        Ok(value) => value,
        Err(error) => {
            release(env, pointer);
            if error == UNAVAILABLE {
                warn_create_unavailable(
                    env,
                    adapter,
                    kind,
                    focus,
                    flags,
                    Some(input),
                    "automatic depth-stencil backend is unavailable",
                );
            }
            return Err(error);
        }
    };
    if let Some(Payload::Device(device)) = com(env).get_identity_mut(&mut env.services.objects, id)
    {
        device.depth_stencil = depth;
    }
    depth::refresh_zbias(env, id);
    if let Some(environment) = environment
        && let Some((_, cpu)) = env.vm.as_win32_mut()
        && let Err(error) = cpu.set_fpu_environment(environment)
    {
        release(env, pointer);
        warn_create_unavailable(
            env,
            adapter,
            kind,
            focus,
            flags,
            Some(input),
            &format!("CPU floating-point creation environment could not be applied: {error}"),
        );
        return Err(UNAVAILABLE);
    }
    Ok((pointer, normalized))
}
fn create_device_from(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    adapter: u32,
    kind: i32,
    focus: Handle,
    flags: u32,
    parameters: d3d8::Presentation,
    output: GuestPtr<u32>,
) -> Outcome {
    if output.write(env.cpu, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let valid_factory = env.with_service_env(|env| {
        let Some(factory) = com(env).identity::<Payload>(&env.services.objects, this.addr().into())
        else {
            return false;
        };
        matches!(
            com(env).get_identity(&env.services.objects, factory),
            Some(Payload::Factory(_))
        ) && adapter == 0
            && kind == 1
    });
    if !valid_factory {
        return Outcome::Return(INVALID);
    }
    if let Err(error) = creation::State::new(adapter, kind, focus.0, flags) {
        if error == UNAVAILABLE {
            env.with_service_env(|env| {
                warn_create_unavailable(
                    env,
                    adapter,
                    kind,
                    focus.0,
                    flags,
                    None,
                    "requested device creation behavior policy is unavailable",
                );
            });
        }
        return Outcome::Return(error);
    }
    let Ok(input) = parameters.read(env.cpu) else {
        return Outcome::Return(INVALID);
    };
    if !parameters.writable(env.cpu) {
        return Outcome::Return(INVALID);
    }
    crate::run_service_with(env, |env| {
        let (pointer, normalized) =
            match create_device_core(env, this.addr(), adapter, kind, focus.0, flags, input) {
                Ok(created) => created,
                Err(code) => return ServiceOutcome::Return(code),
            };
        let wrote = match env.vm.as_win32_mut() {
            Some((_, cpu)) => parameters.write(cpu, normalized).is_ok(),
            None => false,
        };
        if !wrote
            || env
                .vm
                .mem_mut()
                .write_u32(output.addr().into(), pointer)
                .is_err()
        {
            release(env, pointer);
            return ServiceOutcome::Return(INVALID);
        }
        change_mode(env, pointer, normalized)
    })
}
fn change_mode(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    parameters: D3DPRESENT_PARAMETERS,
) -> ServiceOutcome {
    let state = env.ext.get_mut::<State>();
    if parameters.Windowed == 0 {
        state.fullscreen = Some(pointer);
    } else if state.fullscreen == Some(pointer) {
        state.fullscreen = None;
    }
    let mode_changed = state.provider.mode_changed;
    let focus = device(env, pointer).map_or(0, |device| device.creation.focus());
    mode_changed(env, pointer, focus, parameters)
}
fn device<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<&'a Device> {
    match com(env).get::<Payload>(&env.services.objects, pointer.into())? {
        Payload::Device(d) => Some(d),
        _ => None,
    }
}
fn device_with_id<'a>(env: &'a ServiceEnv<'_>, pointer: u32) -> Option<(Id, &'a Device)> {
    match com(env).resolve_alias::<Payload>(&env.services.objects, pointer.into())? {
        (id, Payload::Device(d)) => Some((id, d)),
        _ => None,
    }
}
fn creation_environment(
    cpu: &mut dyn adv_cpu::backend::Guest,
    preserve: bool,
) -> Result<Option<adv_cpu::backend::FpuEnvironment>, adv_cpu::backend::FpuEnvironmentError> {
    if preserve {
        return Ok(None);
    }
    let mut environment = cpu.fpu_environment()?;
    // Native x86 CreateDevice/Reset: mask exceptions, PC=single, RC=nearest.
    // Infinity/reserved controls and the complete MXCSR state remain intact.
    environment.x87_control = (environment.x87_control & !0x0f3f) | 0x003f;
    Ok(Some(environment))
}
#[win32(d3d9, name = "IDirect3DDevice9::TestCooperativeLevel", level = implement)]
fn cooperative(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| cooperative_op(env, this.addr()))
}
fn cooperative_op(env: &ServiceEnv<'_>, this: u32) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    // D3D9Ex reports loss through CheckDeviceState.
    if d.extended {
        return 0;
    }
    if d.needs_reset {
        return DEVICE_NOT_RESET;
    }
    if d.gpu_lost {
        return DEVICE_LOST;
    }
    env.ext
        .get::<State>()
        .gpu
        .as_ref()
        .map_or(
            UNAVAILABLE,
            |g| if g.check().is_ok() { 0 } else { DEVICE_LOST },
        )
}
#[win32(d3d9, name = "IDirect3DDevice9::Reset", level = implement)]
fn reset(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    parameters: GuestPtr<D3DPRESENT_PARAMETERS>,
) -> Outcome {
    reset_from(env, this, d3d8::Presentation::Nine(parameters))
}
fn reset_preflight(env: &mut ServiceEnv<'_>, this: u32) -> Result<(), u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    if d.creator != env.context || d.hot.borrow().scene {
        return Err(INVALID);
    }
    let extended = d.extended;
    let device_id = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let com = com(env);
    if !extended {
        let outstanding_default = d.hot.borrow().children.values().any(|&id| {
            com.references(&env.services.objects, id)
                .is_some_and(|n| n != 0)
                && match com.get_identity(&env.services.objects, id) {
                    Some(Payload::Resource(r)) => r.desc.Pool == 0,
                    Some(Payload::SwapChain(swapchain::SwapChain::Additional(_))) => true,
                    _ => false,
                }
        });
        let dialect = d.dialect;
        if outstanding_default
            || buffers::has_outstanding_default(env, device_id)
            || dialect == Dialect::D3D9 && shaders::stateblocks::has_outstanding(env, device_id)
        {
            if let Some(Payload::Device(d)) =
                com.get_identity_mut(&mut env.services.objects, device_id)
            {
                d.needs_reset = true;
            }
            return Err(match dialect {
                Dialect::D3D9 => INVALID,
                Dialect::D3D8 => DEVICE_LOST,
            });
        }
    }
    Ok(())
}
fn reset_apply(
    env: &mut ServiceEnv<'_>,
    this: u32,
    input: D3DPRESENT_PARAMETERS,
) -> Result<D3DPRESENT_PARAMETERS, u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    let focus = d.chain.parameters.hDeviceWindow;
    let preserve_fpu = d.preserve_fpu;
    let surface = d.chain.surface;
    let old_buffer = d.chain.back_buffer;
    let old_extra_buffers = d.chain.extra_back_buffers.clone();
    let old_depth = d.depth_stencil;
    let extended = d.extended;
    let old_texture = if extended {
        None
    } else {
        d.hot.borrow().texture
    };
    let old_front = d.chain.front;
    let old_flip_front = d.chain.flip_front;
    let device_id = com(env)
        .identity::<Payload>(&env.services.objects, this.into())
        .unwrap();
    let com = com(env);
    let windowed_reset = (input.Windowed != 0).then_some(this);
    let normalized = normalize(env, input, focus, windowed_reset, extended)?;
    let environment = match env.vm.as_win32_mut() {
        Some((_, cpu)) => creation_environment(cpu, preserve_fpu).map_err(|_| UNAVAILABLE)?,
        None => None,
    };
    let target = match env.ext.get::<State>().gpu.as_ref() {
        Some(g) => {
            g.clear_worker_failure();
            g.presentation_target(
                normalized.BackBufferWidth,
                normalized.BackBufferHeight,
                false,
            )
        }
        None => return Err(UNAVAILABLE),
    };
    let target = match target {
        Ok(t) => t,
        Err(e) => {
            return Err(match gpu_error(e) {
                ServiceOutcome::Return(code) => code,
                _ => DEVICE_LOST,
            });
        }
    };
    let Some(new_buffer) =
        resources::implicit_back_buffer(env, device_id, normalized, surface, false)
    else {
        return Err(OUT_OF_MEMORY);
    };
    let new_extra_buffers = match resources::extra_back_buffers(env, device_id, normalized) {
        Ok(buffers) => buffers,
        Err(error) => {
            if let Some(Some(dead)) = com.release_internal(&mut env.services.objects, new_buffer) {
                destroy(env, dead);
            }
            return Err(error);
        }
    };
    let new_depth = match depth::implicit(env, device_id, normalized) {
        Ok(value) => value,
        Err(error) => {
            resources::release_extra_back_buffers(env, new_extra_buffers);
            if let Some(Some(dead)) = com.release_internal(&mut env.services.objects, new_buffer) {
                destroy(env, dead);
            }
            return Err(error);
        }
    };
    let provider = env.ext.get::<State>().provider;
    if let Some(environment) = environment
        && let Some((_, cpu)) = env.vm.as_win32_mut()
        && cpu.set_fpu_environment(environment).is_err()
    {
        targets::release_binding(env, new_depth);
        resources::release_extra_back_buffers(env, new_extra_buffers);
        if let Some(Some(dead)) = com.release_internal(&mut env.services.objects, new_buffer) {
            destroy(env, dead);
        }
        return Err(UNAVAILABLE);
    }
    let target = target.with_alpha_mode(format::alpha_mode(normalized.BackBufferFormat));
    let retained = old_buffer.filter(|&id| {
        extended
            && (com.references(&env.services.objects, id) != Some(0)
                || com.internal_references(&env.services.objects, id) != Some(1))
    });
    let replacement = if retained.is_some() {
        (provider.insert)(env.ext, target)
    } else {
        (provider.replace)(env.ext, surface, target).map(|()| surface)
    };
    let Ok(replacement) = replacement else {
        targets::release_binding(env, new_depth);
        resources::release_extra_back_buffers(env, new_extra_buffers);
        if let Some(Some(dead)) = com.release_internal(&mut env.services.objects, new_buffer) {
            destroy(env, dead);
        }
        return Err(if retained.is_some() {
            OUT_OF_MEMORY
        } else {
            INVALID
        });
    };
    if let Some(id) = retained {
        if let Some(Payload::Resource(old)) = com.get_identity_mut(&mut env.services.objects, id) {
            old.owns_surface = true;
        }
        if let Some(Payload::Resource(new)) =
            com.get_identity_mut(&mut env.services.objects, new_buffer)
        {
            new.surface = Some(replacement);
        }
    }
    if let Some(Payload::Device(d)) = com.get_identity_mut(&mut env.services.objects, device_id) {
        d.chain = swapchain::Chain {
            back_buffer: Some(new_buffer),
            extra_back_buffers: new_extra_buffers,
            present_count: d.chain.present_count,
            ..swapchain::Chain::new(normalized, replacement)
        };
        d.depth_stencil = new_depth;
        d.needs_reset = false;
        d.gpu_lost = false;
        d.frame = recording::Recording::default();
        env.ext.get_mut::<State>().indices = recording::IndexCache::default();
        if extended {
            let mut hot = d.hot.borrow_mut();
            hot.target_version += 1;
            let rect = Rect {
                x: 0,
                y: 0,
                w: normalized.BackBufferWidth,
                h: normalized.BackBufferHeight,
            };
            let state = hot.fixed.state_mut();
            let mut viewport = state.viewport;
            viewport.rect = rect;
            state.apply(crate::fixed::Setting::Viewport(viewport));
            state.apply(crate::fixed::Setting::Scissor(rect));
            hot.touch(3);
            hot.touch(4);
        } else {
            d.creation.reset();
            let mut hot = d.hot.borrow_mut();
            hot.texture = None;
            *hot.fixed = fixed::state_map::defaults(
                d.dialect,
                normalized.BackBufferWidth,
                normalized.BackBufferHeight,
            );
            hot.fixed.auto_depth(normalized.EnableAutoDepthStencil != 0);
        }
    }
    targets::release_binding(env, old_depth);
    depth::refresh_zbias(env, device_id);
    presentation::release(env, old_front);
    presentation::release(env, old_flip_front);
    if !extended {
        buffers::reset_bindings(env, device_id);
        shaders::reset_bindings(env, device_id);
    }
    targets::reset_binding(env, device_id);
    for binding in [old_texture, old_buffer]
        .into_iter()
        .flatten()
        .chain(old_extra_buffers)
    {
        if let Some(Some(dead)) = com.release_internal(&mut env.services.objects, binding) {
            destroy(env, dead);
        }
    }
    Ok(normalized)
}
fn reset_from(env: &mut Env<'_>, this: GuestPtr<()>, parameters: d3d8::Presentation) -> Outcome {
    crate::run_service_with(env, |env| reset_from_service(env, this, parameters))
}
fn reset_from_service(
    env: &mut ServiceEnv<'_>,
    this: GuestPtr<()>,
    parameters: d3d8::Presentation,
) -> ServiceOutcome {
    if let Some(id) = com(env).identity::<Payload>(&env.services.objects, this.addr().into())
        && recording::has_work(env, id)
    {
        return recording::barrier(env, id, recording::Reason::Reset, move |env| {
            reset_from_service(env, this, parameters)
        });
    }
    if let Err(code) = reset_preflight(env, this.addr()) {
        return ServiceOutcome::Return(code);
    }
    let read_ok = match env.vm.as_win32_mut() {
        Some((_, cpu)) => parameters
            .read(cpu)
            .ok()
            .filter(|_| parameters.writable(cpu)),
        None => None,
    };
    let Some(input) = read_ok else {
        return ServiceOutcome::Return(INVALID);
    };
    let normalized = match reset_apply(env, this.addr(), input) {
        Ok(normalized) => normalized,
        Err(code) => return ServiceOutcome::Return(code),
    };
    let wrote = match env.vm.as_win32_mut() {
        Some((_, cpu)) => parameters.write(cpu, normalized).is_ok(),
        None => false,
    };
    if !wrote {
        return ServiceOutcome::Return(INVALID);
    }
    change_mode(env, this.addr(), normalized)
}
#[win32(d3d9, name = "IDirect3DDevice9::BeginScene", level = state)]
fn begin_scene(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| begin_scene_op(env, this.addr()))
}
fn begin_scene_op(env: &ServiceEnv<'_>, this: u32) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    let mut hot = d.hot.borrow_mut();
    if hot.scene {
        return INVALID;
    }
    hot.scene = true;
    0
}
#[win32(d3d9, name = "IDirect3DDevice9::EndScene", level = state)]
fn end_scene(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| end_scene_op(env, this.addr()))
}
fn end_scene_op(env: &ServiceEnv<'_>, this: u32) -> u32 {
    let Some(d) = device(env, this) else {
        return INVALID;
    };
    let mut hot = d.hot.borrow_mut();
    if !hot.scene {
        return INVALID;
    }
    hot.scene = false;
    0
}
fn execute_gpu(env: &mut ServiceEnv<'_>, operation: &Operation) -> Result<Completion, Error> {
    let provider = env.ext.get::<State>().provider;
    let mut gpu = env
        .ext
        .get_mut::<State>()
        .gpu
        .take()
        .ok_or_else(|| Error::Unavailable("D3D9 GPU is absent".into()))?;
    let result = match operation {
        Operation::Clear {
            target,
            rectangle,
            color,
            depth,
            stencil,
            ..
        } => gpu
            .clear_region(target, *rectangle, *color, *depth, *stencil)
            .map(|()| Completion::Command),
        Operation::Present {
            owner,
            target,
            hwnd,
            surface,
            deadline,
            copy,
            ..
        } => {
            gpu.set_base_video(crate::dshow::presented_video(env, owner.key()));
            let result = if let Some(copy) = copy {
                presentation::execute(env, &mut gpu, *owner, *target, *hwnd, *surface, *copy)
            } else {
                let (rotate, damage) = match com(env).get_identity(&env.services.objects, *owner) {
                    Some(Payload::Device(d)) => (d.frame.rotate, recording::changed(&d.frame)),
                    _ => (false, None),
                };
                if rotate {
                    (provider.present)(env, *hwnd, *surface, damage, &mut gpu)
                } else {
                    (provider.present_copy)(env, *hwnd, *surface, damage, &mut gpu)
                }
            };
            result.map(|serial| Completion::Presented(serial, *deadline))
        }
        Operation::Upload {
            resource: _,
            level: _,
            target,
            pixels,
            pitch,
            rectangle,
            guest: _,
        } => match pixels {
            Pixels::Host(pixels, _) => {
                gpu.upload_arc(&target.image, *rectangle, *pitch, Arc::clone(pixels))
            }
            Pixels::Staged(staged, _) => gpu.upload_staged(&target.image, *rectangle, staged),
            Pixels::Shared(rows, _) => gpu.upload_staged(&target.image, *rectangle, rows.staged()),
        }
        .map(|()| Completion::Command),
        Operation::Draw(draw) => {
            let before = gpu.draw_count();
            let result = if let Some(program) = &draw.programmable {
                gpu.draw_programmable_arc_clips(
                    &draw.target,
                    Arc::clone(program),
                    &draw.state,
                    None,
                )
            } else {
                gpu.draw_arc_clips(
                    &draw.target,
                    Arc::clone(&draw.vertices),
                    draw.image.as_ref(),
                    draw.state,
                    None,
                )
            };
            let draws = gpu.draw_count() - before;
            let frames = &mut env.ext.get_mut::<State>().frames;
            frames.gpu_draws += draws;
            frames.uncoalesced_gpu_draws += draws;
            result.map(|()| Completion::Command)
        }
        Operation::Copy {
            source,
            mapping,
            destination,
            region,
            filter,
            ..
        } => if mapping.fills(*region) {
            gpu.blit(
                source,
                mapping.source_rect(),
                &destination.image,
                *region,
                *filter,
            )
        } else {
            gpu.blit_mapped(source, *mapping, &destination.image, *region, *filter)
        }
        .map(|()| Completion::Command),
        Operation::Flush { .. } => unreachable!("flush is executed by the recording owner"),
    };
    env.ext.get_mut::<State>().gpu = Some(gpu);
    result
}
fn execute_draw_clips(
    env: &mut ServiceEnv<'_>,
    draw: &fixed::Draw,
    clips: &[adv_device::surface::Rect],
) -> Result<Completion, Error> {
    let mut gpu = env
        .ext
        .get_mut::<State>()
        .gpu
        .take()
        .ok_or_else(|| Error::Unavailable("D3D9 GPU is absent".into()))?;
    let before = gpu.draw_count();
    let result = if let Some(program) = &draw.programmable {
        gpu.draw_programmable_arc_clips(&draw.target, Arc::clone(program), &draw.state, Some(clips))
    } else {
        gpu.draw_arc_clips(
            &draw.target,
            Arc::clone(&draw.vertices),
            draw.image.as_ref(),
            draw.state,
            Some(clips),
        )
    };
    let draws = gpu.draw_count() - before;
    let frames = &mut env.ext.get_mut::<State>().frames;
    frames.gpu_draws += draws;
    frames.uncoalesced_gpu_draws += draws;
    env.ext.get_mut::<State>().gpu = Some(gpu);
    result.map(|()| Completion::Command)
}
fn completed(env: &mut ServiceEnv<'_>, result: Completion) -> ServiceOutcome {
    let (serial, deadline, repeat) = match result {
        Completion::Command => return ServiceOutcome::Return(0),
        Completion::Presented(serial, deadline) => (serial, deadline, None),
        Completion::Repeated {
            serial,
            deadline,
            extension,
        } => (serial, deadline, Some(extension)),
    };
    env.ext.get_mut::<State>().raster_poll.reset();
    let provider = env.ext.get::<State>().provider;
    if let Some(outcome) = (provider.completed)(env, serial) {
        return outcome;
    }
    let fast_forward = (provider.fast_forward)(env.ext);
    if let Some(extension) = repeat
        && !fast_forward
        && let Some(wait) = pacing::repeat(env, extension)
    {
        return wait;
    }
    pacing::finish(env, deadline, 0, fast_forward)
}
fn gpu_error(error: Error) -> ServiceOutcome {
    match error {
        Error::Invalid(_) => ServiceOutcome::Return(INVALID),
        Error::Unavailable(_) => ServiceOutcome::Return(UNAVAILABLE),
        Error::Device(_) => ServiceOutcome::Return(DEVICE_LOST),
        Error::Busy => unreachable!("Busy has a machine continuation"),
    }
}
fn dispatch(env: &mut ServiceEnv<'_>, owner: Id, operation: Operation) -> ServiceOutcome {
    recording::record(env, owner, operation)
}
fn execute(env: &mut ServiceEnv<'_>, operation: &Operation) -> Result<Completion, Error> {
    match operation {
        Operation::Present { owner, .. } => {
            let result = recording::present(env, operation);
            if matches!(result, Err(Error::Device(_)))
                && let Some(Payload::Device(d)) =
                    com(env).get_identity_mut(&mut env.services.objects, *owner)
            {
                d.gpu_lost = true;
            }
            result
        }
        Operation::Flush {
            owner,
            token,
            reason,
        } => {
            let result = recording::flush(env, *owner, *token, *reason);
            if !matches!(result, Err(Error::Busy)) {
                recording::unlock(env, *owner, *token);
            }
            result
        }
        _ => execute_gpu(env, operation),
    }
}
fn dispatch_now(env: &mut ServiceEnv<'_>, owner: Id, operation: Operation) -> ServiceOutcome {
    match execute(env, &operation) {
        Ok(value) => completed(env, value),
        Err(Error::Busy) if recording::retry_present(env, owner, &operation) => {
            ServiceOutcome::Return(ex::STILL_DRAWING)
        }
        Err(Error::Busy) => {
            if !com(env).retain_internal(&mut env.services.objects, owner) {
                readback::upload_failed(env, &operation, false);
                return ServiceOutcome::Return(OUT_OF_MEMORY);
            }
            let resources = match &operation {
                Operation::Copy { resources, .. } => resources.map(Some),
                Operation::Present {
                    target: swapchain::SwapTarget::Additional(chain),
                    ..
                } => [Some(*chain), None],
                _ => [None; 2],
            };
            let mut retained = [None; 2];
            for (index, resource) in resources.into_iter().enumerate() {
                if let Some(resource) = resource {
                    if !com(env).retain_internal(&mut env.services.objects, resource) {
                        release_pending_owners(env, owner, retained);
                        return ServiceOutcome::Return(OUT_OF_MEMORY);
                    }
                    retained[index] = Some(resource);
                }
            }
            let event = env.services.objects.insert(Object::Event {
                manual_reset: true,
                signaled: false,
            });
            if event == 0 {
                release_pending_owners(env, owner, retained);
                readback::upload_failed(env, &operation, false);
                return ServiceOutcome::Return(OUT_OF_MEMORY);
            }
            env.ext.get_mut::<State>().pending.push(Pending {
                context: env.context,
                event,
                owner,
                resources: retained,
                operation: Some(Box::new(operation)),
                result: None,
            });
            ServiceOutcome::block(
                Wait::Object {
                    handle: event,
                    deadline: None,
                },
                move |env, _| {
                    let index = env
                        .ext
                        .get::<State>()
                        .pending
                        .iter()
                        .position(|p| p.event == event)
                        .expect("owned GPU wait");
                    let pending = env.ext.get_mut::<State>().pending.swap_remove(index);
                    env.services.objects.close(event);
                    release_pending_owners(env, pending.owner, pending.resources);
                    let outcome = match pending
                        .result
                        .expect("GPU wait only signaled after completion")
                    {
                        Ok(value) => completed(env, value),
                        Err(error) => gpu_error(error),
                    };
                    resources::finish_private_releases(env, outcome)
                },
            )
        }
        Err(error) => {
            readback::upload_failed(env, &operation, false);
            gpu_error(error)
        }
    }
}
fn release_pending_owners(env: &mut ServiceEnv<'_>, owner: Id, resources: [Option<Id>; 2]) {
    for id in resources
        .into_iter()
        .flatten()
        .chain(std::iter::once(owner))
    {
        if let Some(Some(dead)) = com(env).release_internal(&mut env.services.objects, id) {
            destroy(env, dead);
        }
    }
}
fn context_ended(sys: &adv_machine::Sys, id: u32) -> bool {
    sys.contexts.get(id as usize).is_some_and(|c| c.is_done())
}
/// Retry only when the execution owner runs after an actual external wake. No
/// fixed-period poll or guest sleep is inserted; successful work signals Machine.
pub fn pump<B: Backend>(machine: &mut Machine<B>) -> Result<bool, String> {
    let pending = std::mem::take(&mut machine.ext.get_mut::<State>().pending);
    let mut progress = false;
    for mut wait in pending {
        let mut env = Env {
            context: machine.sys.current,
            cpu: &mut machine.cpu,
            sys: &mut machine.sys,
            ext: &mut machine.ext,
            thunk: 0,
        };
        if context_ended(env.sys, wait.context) {
            env.with_service_env(|env| {
                if let Some(operation) = &wait.operation {
                    readback::upload_failed(env, operation, true);
                }
                env.services.objects.close(wait.event);
                release_pending_owners(env, wait.owner, wait.resources);
            });
            continue;
        }
        if let Some(operation) = &wait.operation {
            let result = env.with_service_env(|env| execute(env, operation));
            match result {
                Err(Error::Busy) => {}
                result => {
                    if result.is_err() {
                        env.with_service_env(|env| {
                            readback::upload_failed(env, operation, false);
                        });
                    }
                    wait.operation = None;
                    wait.result = Some(result);
                    env.sys.set_event(wait.event);
                    progress = true;
                }
            }
        }
        env.ext.get_mut::<State>().pending.push(wait);
    }
    let mut env = Env {
        context: machine.sys.current,
        cpu: &mut machine.cpu,
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        thunk: 0,
    };
    let ended: Vec<u32> = env
        .sys
        .contexts
        .iter()
        .enumerate()
        .filter_map(|(id, ctx)| ctx.is_done().then_some(id as u32))
        .collect();
    let is_ended = |id: u32| ended.contains(&id);
    let readback = env.with_service_env(|env| {
        let readback = readback::pump(env, is_ended);
        dc::reap_cancelled(env, is_ended);
        update_texture::reap_cancelled(env, is_ended);
        readback
    });
    Ok(readback || progress)
}
/// Pure 64-bit [`pump`] operating directly on [`adv_machine::amd64::Vm64`],
/// [`adv_machine::Services`], and [`Ext`].
pub fn pump64(
    vm: &mut adv_machine::amd64::Vm64,
    services: &mut adv_machine::Services,
    ext: &mut Ext,
    context: adv_machine::CtxId,
) -> Result<bool, String> {
    let pending = std::mem::take(&mut ext.get_mut::<State>().pending);
    let mut progress = false;
    let mut env = ServiceEnv {
        context,
        vm,
        services,
        ext,
        thunk: 0,
    };
    for mut wait in pending {
        if let Some(operation) = &wait.operation {
            let result = execute(&mut env, operation);
            match result {
                Err(Error::Busy) => {}
                result => {
                    if result.is_err() {
                        readback::upload_failed(&mut env, operation, false);
                    }
                    wait.operation = None;
                    wait.result = Some(result);
                    env.services.set_event(wait.event);
                    progress = true;
                }
            }
        }
        env.ext.get_mut::<State>().pending.push(wait);
    }
    let is_ended = |_: u32| false;
    let readback = readback::pump(&mut env, is_ended);
    dc::reap_cancelled(&mut env, is_ended);
    update_texture::reap_cancelled(&mut env, is_ended);
    Ok(readback || progress)
}

/// A Win64 thread has no machine context for the pump to reap. Retire
/// interrupted calls before its slot is reused. Published DCs belong to
/// their surfaces and can still be released by another thread.
pub fn abandon_thread(env: &mut Env<'_>) {
    env.with_service_env(abandon_thread_service);
}

/// Architecture-neutral [`abandon_thread`] operating directly on [`ServiceEnv`].
pub fn abandon_thread_service(env: &mut ServiceEnv<'_>) {
    let context = env.context;
    readback::abandon_thread(env);
    dc::reap_cancelled(env, |id| id == context);
}
/// Process stop cancels map ownership and closes internal wait handles. Accepted
/// fence tasks still finish on the one service before the host window is destroyed.
pub fn cancel_pending<B: Backend>(machine: &mut Machine<B>) {
    let pending = std::mem::take(&mut machine.ext.get_mut::<State>().pending);
    let mut env = Env {
        context: machine.sys.current,
        cpu: &mut machine.cpu,
        sys: &mut machine.sys,
        ext: &mut machine.ext,
        thunk: 0,
    };
    env.with_service_env(|env| {
        for wait in pending {
            if let Some(operation) = &wait.operation {
                readback::upload_failed(env, operation, true);
            }
            env.services.objects.close(wait.event);
            release_pending_owners(env, wait.owner, wait.resources);
        }
        readback::cancel_pending(env);
        dc::cancel_all(env);
        update_texture::cancel_all(env);
    });
}
fn clear_rects(
    env: &mut ServiceEnv<'_>,
    this: u32,
    rects: Option<&[RECT]>,
    flags: u32,
    color: u32,
    z: f32,
    stencil: u32,
) -> ServiceOutcome {
    if flags == 0 || flags & !7 != 0 {
        return ServiceOutcome::Return(INVALID);
    }
    let target = match targets::draw_target(env, this) {
        Ok(target) => target,
        Err(error) => return ServiceOutcome::Return(error),
    };
    let target = if flags & 6 != 0 {
        if (flags & 2 != 0 && !(0.0..=1.0).contains(&z))
            || device(env, this).is_none_or(|d| d.depth_stencil.is_none())
            || (flags & 4 != 0 && !depth::has_stencil(env, this))
        {
            return ServiceOutcome::Return(INVALID);
        }
        match depth::attach(env, this, target) {
            Ok(target) => target,
            Err(error) => return ServiceOutcome::Return(error),
        }
    } else {
        target
    };
    let color = format::clear_color(&target, color);
    let (id, d) = device_with_id(env, this).unwrap();
    let rectangle = d.hot.borrow().fixed.clear_rect();
    if rects.is_none() && rectangle.empty() {
        return ServiceOutcome::Return(0);
    }
    let outputs = recording::outputs(env, d);
    let clear = move |target, rectangle| Operation::Clear {
        target,
        outputs,
        rectangle,
        color: (flags & 1 != 0).then_some(color),
        depth: (flags & 2 != 0).then_some(z),
        stencil: (flags & 4 != 0).then_some(stencil),
    };
    let Some(rects) = rects else {
        return dispatch(env, id, clear(target, rectangle));
    };
    let mut regions = Vec::new();
    for r in rects {
        let left = r.left.max(0) as u32;
        let top = r.top.max(0) as u32;
        let area = Rect {
            x: left,
            y: top,
            w: (r.right.max(0) as u32).saturating_sub(left),
            h: (r.bottom.max(0) as u32).saturating_sub(top),
        }
        .clipped(rectangle);
        if !area.empty() {
            regions.push(area);
        }
    }
    clear_regions(
        env,
        id,
        regions
            .into_iter()
            .map(move |area| clear(target.clone(), area)),
    )
}
#[win32(d3d9, name = "IDirect3DDevice9::Clear", level = implement)]
fn clear(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    count: u32,
    rectangles: GuestPtr<()>,
    flags: u32,
    color: u32,
    z: f32,
    stencil: u32,
) -> Outcome {
    if (count == 0) != rectangles.is_null() || flags == 0 || flags & !7 != 0 {
        return Outcome::Return(INVALID);
    }
    if count == 0 {
        return crate::run_service_with(env, |env| {
            clear_rects(env, this.addr(), None, flags, color, z, stencil)
        });
    }
    if env.with_service_env(|env| targets::draw_target(env, this.addr()).is_err()) {
        return crate::run_service_with(env, |env| {
            clear_rects(env, this.addr(), None, flags, color, z, stencil)
        });
    }
    let list = GuestPtr::<RECT>::new(rectangles.addr());
    let mut rects = Vec::with_capacity(count.min(4096) as usize);
    for index in 0..count {
        let Ok(r) = list.offset(index).and_then(|p| p.read(env.cpu)) else {
            return Outcome::Return(INVALID);
        };
        rects.push(r);
    }
    crate::run_service_with(env, |env| {
        clear_rects(env, this.addr(), Some(&rects), flags, color, z, stencil)
    })
}

fn clear_regions(
    env: &mut ServiceEnv<'_>,
    owner: Id,
    mut regions: impl Iterator<Item = Operation> + 'static,
) -> ServiceOutcome {
    while let Some(clear) = regions.next() {
        let result = dispatch(env, owner, clear);
        if !matches!(result, ServiceOutcome::Return(0)) {
            return recording::follow(env, result, move |env| clear_regions(env, owner, regions));
        }
    }
    ServiceOutcome::Return(0)
}
#[win32(d3d9, name = "IDirect3DDevice9::Present", level = implement)]
fn present(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    source: GuestPtr<RECT>,
    destination: GuestPtr<RECT>,
    override_window: Handle,
    dirty: GuestPtr<()>,
) -> Outcome {
    let regions = Regions::at(source, destination, dirty);
    crate::run_service_with(env, |env| {
        present_with_flags(env, this, regions, override_window, 0)
    })
}

fn present_with_flags(
    env: &mut ServiceEnv<'_>,
    this: GuestPtr<()>,
    regions: Regions,
    override_window: Handle,
    flags: u32,
) -> ServiceOutcome {
    if device(env, this.addr()).is_none() {
        return ServiceOutcome::Return(INVALID);
    }
    let id = com(env)
        .identity::<Payload>(&env.services.objects, this.addr().into())
        .unwrap();
    present_chain(
        env,
        id,
        swapchain::SwapTarget::Implicit,
        regions,
        override_window,
        flags,
    )
}

fn present_chain(
    env: &mut ServiceEnv<'_>,
    id: Id,
    target: swapchain::SwapTarget,
    regions: Regions,
    override_window: Handle,
    flags: u32,
) -> ServiceOutcome {
    let Some(Payload::Device(d)) = com(env).get_identity(&env.services.objects, id) else {
        return ServiceOutcome::Return(INVALID);
    };
    // An additional chain presents inside a scene as well.
    if target == swapchain::SwapTarget::Implicit && d.hot.borrow().scene {
        return ServiceOutcome::Return(INVALID);
    }
    let device_pointer = d.pointer;
    let extended = d.extended;
    let gpu_lost = d.gpu_lost;
    let needs_reset = d.needs_reset;
    let active = d.frame.active.is_some();
    let max_latency = d.max_latency;
    let Some(chain) = swapchain::chain(env, id, target) else {
        return ServiceOutcome::Return(INVALID);
    };
    let (parameters, surface, previous) = (chain.parameters, chain.surface, chain.boundary);
    let (front, flip_front) = (chain.front, chain.flip_front);
    let locked = chain.all_back_buffers().any(|buffer| {
        matches!(com(env).get_identity(&env.services.objects, buffer),
            Some(Payload::Resource(r)) if resources::locked(env, r))
    });
    let copy = match presentation::validate(
        env,
        parameters,
        regions.source,
        regions.destination,
        override_window.0,
        regions.dirty,
    ) {
        Ok(copy) => copy,
        Err(error) => return ServiceOutcome::Return(error),
    };
    if locked {
        return ServiceOutcome::Return(INVALID);
    }
    let provider = env.ext.get::<State>().provider;
    let no_wait = flags & ex::DONOTWAIT != 0;
    let no_flip = flags & ex::DONOTFLIP != 0;
    if no_flip && parameters.Windowed != 0 {
        return ServiceOutcome::Return(INVALID);
    }
    if gpu_lost || (extended && needs_reset) {
        return ServiceOutcome::Return(DEVICE_LOST);
    }
    let visible_surface = if copy.is_some() || parameters.SwapEffect == 2 {
        front.or(flip_front).unwrap_or(surface)
    } else {
        surface
    };
    if extended
        && env
            .ext
            .get::<State>()
            .fullscreen
            .is_some_and(|owner| owner != device_pointer)
    {
        return ServiceOutcome::Return(ex::OCCLUDED);
    }
    let hidden = (provider.visible)(
        env.ext,
        &env.services.objects,
        parameters.hDeviceWindow,
        Some(visible_surface),
    ) == Some(false);
    let occluded = extended && ex::window_occluded(env, parameters.hDeviceWindow);
    if no_wait {
        if active || (!hidden && previous.is_some_and(|at| at > env.services.clock.now_us())) {
            return ServiceOutcome::Return(ex::STILL_DRAWING);
        }
        if let Some(gpu) = env.ext.get::<State>().gpu.as_ref()
            && let Err(error) = gpu.admit_present_with_limit(max_latency, true)
        {
            return match error {
                Error::Busy => ServiceOutcome::Return(ex::STILL_DRAWING),
                other => gpu_error(other),
            };
        }
    }
    let mut repeat_slot = None;
    let (deadline, next_boundary) = if (provider.guest_frame_wait)(env) {
        (None, None)
    } else {
        let paced = if parameters.PresentationInterval == 0x80000000 {
            !hidden
                && env.services.has_frame_pacer()
                && !env.services.frame_pacer_input_held()
                && !(provider.fast_forward)(env.ext)
        } else if !matches!(parameters.PresentationInterval, 0 | 1) {
            return ServiceOutcome::Return(UNAVAILABLE);
        } else {
            !hidden
        };
        if paced {
            let (_, _, refresh) = capabilities::effective_display(env, parameters);
            match pacing::take_slot(
                env.services.clock.now_us(),
                refresh,
                (provider.vsync)(env.ext),
                previous,
            ) {
                Ok(pair) => {
                    if !no_wait
                        && !occluded
                        && env.services.has_frame_pacer()
                        && !env.services.frame_pacer_input_held()
                        && !(provider.fast_forward)(env.ext)
                    {
                        repeat_slot = pair.1.map(|end| pacing::Slot { end, hz: refresh });
                    }
                    pair
                }
                Err(()) => return ServiceOutcome::Return(UNAVAILABLE),
            }
        } else {
            (None, None)
        }
    };
    let deadline = if no_wait { None } else { deadline };
    let submit = move |env: &mut ServiceEnv<'_>| {
        if no_flip {
            return recording::barrier(env, id, recording::Reason::Wait, move |env| {
                pacing::finish(env, deadline, 0, (provider.fast_forward)(env.ext))
            });
        }
        let target_hwnd = if override_window.0 != 0 {
            override_window.0
        } else {
            parameters.hDeviceWindow
        };
        recording::present_operation(
            env,
            id,
            target,
            target_hwnd,
            surface,
            deadline,
            repeat_slot,
            copy,
        )
    };
    let result = if no_wait {
        recording::try_present(env, id, submit)
    } else {
        submit(env)
    };
    if !matches!(result, ServiceOutcome::Return(hr) if hr != 0)
        && let Some(chain) = swapchain::chain_mut(env, id, target)
    {
        chain.boundary = next_boundary;
    }
    if occluded {
        recording::follow(env, result, |_| ServiceOutcome::Return(ex::OCCLUDED))
    } else {
        result
    }
}

struct Misc {
    gamma: [[u16; 256]; 3],
    clip_status: [u32; 2],
    palettes: BTreeMap<u32, [u32; 256]>,
    palette: u32,
    cursor_visible: bool,
    cursor_position: (i32, i32),
}
impl Default for Misc {
    fn default() -> Self {
        Self {
            gamma: [std::array::from_fn(|i| i as u16 * 257); 3],
            clip_status: [0, u32::MAX],
            palettes: BTreeMap::new(),
            palette: 0,
            cursor_visible: false,
            cursor_position: (0, 0),
        }
    }
}
fn device_mut<'a>(env: &'a mut ServiceEnv<'_>, pointer: u32) -> Option<&'a mut Device> {
    match com(env).get_mut::<Payload>(&mut env.services.objects, pointer.into())? {
        Payload::Device(d) => Some(d),
        _ => None,
    }
}
#[win32(d3d9, name = "IDirect3D9::RegisterSoftwareDevice", level = implement)]
fn register_software(env: &mut Env<'_>, _this: GuestPtr<()>, _initialize: GuestPtr<()>) -> u32 {
    adv_abi::warn_unavailable(
        env,
        "IDirect3D9::RegisterSoftwareDevice",
        "software rasterizer devices are unsupported",
    );
    UNAVAILABLE
}
#[win32(d3d9, name = "IDirect3DDevice9::GetNumberOfSwapChains", level = implement)]
fn swapchain_count(env: &mut Env<'_>, this: GuestPtr<()>) -> u32 {
    env.with_service_env(|env| u32::from(device(env, this.addr()).is_some()))
}
#[win32(d3d9, name = "IDirect3DDevice9::GetRasterStatus", level = implement)]
pub(super) fn raster_status(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    swapchain: u32,
    output: GuestPtr<[u32; 2]>,
) -> Outcome {
    crate::run_service_with(env, |env| {
        if device(env, this.addr()).is_none() {
            return ServiceOutcome::Return(INVALID);
        }
        if swapchain != 0 {
            adv_abi::warn_unavailable_service(
                env,
                "IDirect3DDevice9::GetRasterStatus",
                "only the implicit swap chain is supported",
            );
            return ServiceOutcome::Return(UNAVAILABLE);
        }
        let owner = com(env).identity::<Payload>(&env.services.objects, this.addr().into());
        pacing::raster_status(env, owner, output)
    })
}
fn validate_device_op(env: &mut ServiceEnv<'_>, this: u32) -> Result<u32, u32> {
    let Some(d) = device(env, this) else {
        return Err(INVALID);
    };
    let validation = d.hot.borrow().stages().validate();
    if let Err(error) = validation {
        let error = fixed::Rejected::from(error);
        adv_abi::warn_unavailable_service(env, "IDirect3DDevice9::ValidateDevice", error.reason);
        return Err(error.code);
    }
    Ok(1)
}
#[win32(d3d9, name = "IDirect3DDevice9::ValidateDevice", level = implement)]
fn validate_device(env: &mut Env<'_>, this: GuestPtr<()>, passes: GuestPtr<u32>) -> u32 {
    match env.with_service_env(|env| validate_device_op(env, this.addr())) {
        Ok(value) => passes.write(env.cpu, value).map_or(INVALID, |()| 0),
        Err(code) => code,
    }
}
#[win32(d3d9, name = "IDirect3DDevice9::SetGammaRamp", level = implement)]
pub(super) fn set_gamma(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    swapchain: u32,
    flags: u32,
    ramp: GuestPtr<[[u16; 256]; 3]>,
) {
    if swapchain != 0 || flags & !1 != 0 {
        adv_abi::warn_unavailable(
            env,
            "IDirect3DDevice9::SetGammaRamp",
            "unsupported swap chain or gamma flags",
        );
        return;
    }
    if let Ok(ramp) = ramp.read(env.cpu) {
        env.with_service_env(|env| {
            if let Some(d) = device_mut(env, this.addr()) {
                d.misc.gamma = ramp;
            }
        });
    }
}
#[win32(d3d9, name = "IDirect3DDevice9::GetGammaRamp", level = implement)]
pub(super) fn get_gamma(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    swapchain: u32,
    ramp: GuestPtr<[[u16; 256]; 3]>,
) {
    if swapchain != 0 {
        adv_abi::warn_unavailable(
            env,
            "IDirect3DDevice9::GetGammaRamp",
            "only the implicit swap chain is supported",
        );
        return;
    }
    if let Some(gamma) = env.with_service_env(|env| device(env, this.addr()).map(|d| d.misc.gamma))
    {
        let _ = ramp.write(env.cpu, gamma);
    }
}
#[win32(d3d9, name = "IDirect3DDevice9::SetClipStatus", level = implement)]
fn set_clip_status(env: &mut Env<'_>, this: GuestPtr<()>, status: GuestPtr<[u32; 2]>) -> u32 {
    let Ok(status) = status.read(env.cpu) else {
        return INVALID;
    };
    env.with_service_env(|env| {
        let Some(d) = device_mut(env, this.addr()) else {
            return INVALID;
        };
        d.misc.clip_status = status;
        0
    })
}
#[win32(d3d9, name = "IDirect3DDevice9::GetClipStatus", level = implement)]
fn get_clip_status(env: &mut Env<'_>, this: GuestPtr<()>, status: GuestPtr<[u32; 2]>) -> u32 {
    let Some(value) =
        env.with_service_env(|env| device(env, this.addr()).map(|d| d.misc.clip_status))
    else {
        return INVALID;
    };
    status.write(env.cpu, value).map_or(INVALID, |()| 0)
}
fn palette_supported(env: &mut ServiceEnv<'_>, number: u32, method: &str) -> bool {
    if number < 65536 {
        return true;
    }
    adv_abi::warn_unavailable_service(env, method, "palette numbers must be below 65536");
    false
}
#[win32(d3d9, name = "IDirect3DDevice9::SetPaletteEntries", level = implement)]
fn set_palette_entries(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    number: u32,
    entries: GuestPtr<[u32; 256]>,
) -> u32 {
    if !env.with_service_env(|env| {
        palette_supported(env, number, "IDirect3DDevice9::SetPaletteEntries")
    }) {
        return UNAVAILABLE;
    }
    let Ok(entries) = entries.read(env.cpu) else {
        return INVALID;
    };
    env.with_service_env(|env| {
        let Some(d) = device_mut(env, this.addr()) else {
            return INVALID;
        };
        d.misc.palettes.insert(number, entries);
        0
    })
}
#[win32(d3d9, name = "IDirect3DDevice9::GetPaletteEntries", level = implement)]
fn get_palette_entries(
    env: &mut Env<'_>,
    this: GuestPtr<()>,
    number: u32,
    entries: GuestPtr<[u32; 256]>,
) -> u32 {
    if !env.with_service_env(|env| {
        palette_supported(env, number, "IDirect3DDevice9::GetPaletteEntries")
    }) {
        return UNAVAILABLE;
    }
    let Some(value) = env.with_service_env(|env| {
        device(env, this.addr()).map(|d| {
            d.misc
                .palettes
                .get(&number)
                .copied()
                .unwrap_or([u32::MAX; 256])
        })
    }) else {
        return INVALID;
    };
    entries.write(env.cpu, value).map_or(INVALID, |()| 0)
}
#[win32(d3d9, name = "IDirect3DDevice9::SetCurrentTexturePalette", level = implement)]
fn set_current_palette(env: &mut Env<'_>, this: GuestPtr<()>, number: u32) -> u32 {
    env.with_service_env(|env| {
        if !palette_supported(env, number, "IDirect3DDevice9::SetCurrentTexturePalette") {
            return UNAVAILABLE;
        }
        let Some(d) = device_mut(env, this.addr()) else {
            return INVALID;
        };
        d.misc.palette = number;
        0
    })
}
#[win32(d3d9, name = "IDirect3DDevice9::GetCurrentTexturePalette", level = implement)]
fn get_current_palette(env: &mut Env<'_>, this: GuestPtr<()>, output: GuestPtr<u32>) -> u32 {
    let Some(value) = env.with_service_env(|env| device(env, this.addr()).map(|d| d.misc.palette))
    else {
        return INVALID;
    };
    output.write(env.cpu, value).map_or(INVALID, |()| 0)
}
