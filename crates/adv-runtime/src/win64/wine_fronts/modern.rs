//! Marshal Wine64 D3D11 and DXGI swap-chain calls into the established
//! `adv-dx` host bindings. The private 32-bit machine owns the graphics
//! object table; no guest code runs there and no 64-bit guest address is
//! passed as a private pointer.
use super::*;
use adv_abi::{Registry, gfx_iids::*, signature};
use adv_cpu::{
    JitCpu,
    backend::{Guest, GuestExt, Prot},
};
use adv_dx::{
    d3d11::{self, desc::Resource},
    dxgi::{self, formats::format_layout},
};
use adv_machine::{
    Clock, Machine, Outcome, Resume, WakeReason,
    layout::{PARK_ADDR, THUNK_BASE, THUNK_STRIDE},
};

const DEVICE: &str = "ID3D11Device2";
const CONTEXT: &str = "ID3D11DeviceContext2";
const DXGI: &str = "IDXGIDevice3";
const SWAP_CHAIN: &str = "IDXGISwapChain2";
const MAX_UPLOAD: u32 = 16 * 1024 * 1024;
// Keep D3D11 mirrors in the direct guest window between the surface
// arena and thread stacks. Leave the original sparse range as overflow.
const MAP_WINDOW_START: u64 = 0x2_2000_0000;
const MAP_WINDOW_END: u64 = 0x2_a000_0000;
const MAP_VA_START: u64 = 0x20_0000_0000;
const FACES: &[&str] = &[
    DEVICE,
    CONTEXT,
    DXGI,
    SWAP_CHAIN,
    "IDXGISurface2",
    "IDXGIResource1",
    "IDXGIKeyedMutex",
    "ID3D11Multithread",
    "ID3D11Buffer",
    "ID3D11Texture1D",
    "ID3D11Texture2D",
    "ID3D11Texture3D",
    "ID3D11ShaderResourceView",
    "ID3D11RenderTargetView",
    "ID3D11DepthStencilView",
    "ID3D11UnorderedAccessView",
    "ID3D11VertexShader",
    "ID3D11PixelShader",
    "ID3D11GeometryShader",
    "ID3D11HullShader",
    "ID3D11DomainShader",
    "ID3D11ComputeShader",
    "ID3D11InputLayout",
    "ID3D11CommandList",
    "ID3D11Query",
    "ID3D11Predicate",
    "ID3D11SamplerState",
    "ID3D11RasterizerState1",
    "ID3D11DepthStencilState",
    "ID3D11BlendState1",
];

const INVALID: u64 = 0x8007_0057;
const OUT_OF_MEMORY: u64 = 0x8007_000e;
const UNSUPPORTED: u64 = 0x887a_0004;
const NOT_IMPL: u64 = 0x8000_4001;
const NO_INTERFACE: u64 = 0x8000_4002;
const POINTER: u64 = 0x8000_4003;

pub(in crate::win64) fn modern_calls() -> impl Iterator<Item = FrontCall> {
    [
        FrontCall::Modern("", "D3D11CreateDevice"),
        FrontCall::Modern("", "D3D11CreateDeviceAndSwapChain"),
    ]
    .into_iter()
    .chain(
        signature::com_signatures()
            .iter()
            .filter(|s| FACES.contains(&s.module))
            .map(|s| FrontCall::Modern(s.module, s.name)),
    )
}

#[derive(Default)]
struct Win64Windows {
    sizes: HashMap<u32, [u32; 2]>,
}

struct ActiveMap {
    p32: u32,
    size: usize,
    mode: u32,
    staging: bool,
}

struct MappedSlot {
    guest64: u64,
    mapped_len: u64,
    active: Option<ActiveMap>,
    /// Last `(p32, size, shadow_write_seq)` where `guest64` is known to match
    /// the 32-bit Staging shadow verbatim.
    synced: Option<(u32, usize, u64)>,
}

struct StagedBuf {
    addr: u32,
    heap: bool,
}

/// Result of a cooperative modern-graphics dispatch: either the call completed
/// with a Win64 return value or it needs the caller thread to yield until the
/// swap-chain pacing deadline expires and retry.
pub(in crate::win64) enum ModernOutcome {
    Return(u64),
    YieldUntil(std::time::Instant),
}

pub(super) struct Runtime {
    machine: Machine<JitCpu>,
    wake: adv_sync::WakeEvent,
    scratch: u32,
    objects: HashMap<u64, (&'static str, u32)>,
    swap_hwnds: HashMap<u32, u64>,
    hwnd_to_id: HashMap<u64, u32>,
    next_hwnd_id: u32,
    mappings: HashMap<(u32, u32), MappedSlot>,
    next_map_va: u64,
    next_window_va: u64,
    copy_buf: Vec<u8>,
    /// Guest module that issued the current call, when the dispatcher knows it.
    caller: Option<String>,
    wait_deadline: Option<std::time::Instant>,
    host_closed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    allow_yield: bool,
    yield_until: Option<std::time::Instant>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn face_dll(face: &str) -> &'static str {
    if face == SWAP_CHAIN || face == "IDXGIFactory7" {
        "dxgi.dll"
    } else {
        "d3d11.dll"
    }
}

fn mip_count(requested: u32, max_dim: u32) -> u32 {
    if requested != 0 {
        requested
    } else {
        32 - max_dim.max(1).leading_zeros()
    }
}

fn subresource_geometry(
    resource: Resource,
    subresource: u32,
    row_pitch: u32,
    depth_pitch: u32,
) -> Option<usize> {
    match resource {
        Resource::Buffer(buffer) => Some(buffer.size() as usize),
        Resource::Texture(texture) => {
            if subresource >= resource.subresources() {
                return None;
            }
            let mip = subresource % texture.levels();
            let [width, height, depth] = texture.extent(mip);
            let format = texture.format();
            let row_bytes = width.div_ceil(u32::from(format.alignment[0]))
                * u32::from(format.aligned_unit_bytes);
            let rows = height.div_ceil(u32::from(format.alignment[1]));
            let bytes = if depth > 1 {
                depth_pitch.checked_mul(depth)?
            } else if rows > 1 {
                row_pitch.checked_mul(rows)?
            } else {
                row_bytes.max(row_pitch)
            };
            Some(bytes as usize)
        }
    }
}

fn iid_face(
    iid: [u8; 16],
    current: &'static str,
    resource: Option<Resource>,
) -> Option<&'static str> {
    match iid {
        IID_ID3D11DEVICE | IID_ID3D11DEVICE1 | IID_ID3D11DEVICE2 => Some(DEVICE),
        IID_ID3D11DEVICECONTEXT | IID_ID3D11DEVICECONTEXT1 | IID_ID3D11DEVICECONTEXT2 => {
            Some(CONTEXT)
        }
        IID_IDXGIDEVICE | IID_IDXGIDEVICE1 | IID_IDXGIDEVICE2 | IID_IDXGIDEVICE3 => Some(DXGI),
        IID_ID3D11MULTITHREAD => Some("ID3D11Multithread"),
        IID_IDXGISWAPCHAIN | IID_IDXGISWAPCHAIN1 | IID_IDXGISWAPCHAIN2 => Some(SWAP_CHAIN),
        IID_IDXGISURFACE | IID_IDXGISURFACE1 | IID_IDXGISURFACE2 => Some("IDXGISurface2"),
        IID_IDXGIRESOURCE | IID_IDXGIRESOURCE1 => Some("IDXGIResource1"),
        IID_IDXGIKEYEDMUTEX => Some("IDXGIKeyedMutex"),
        IID_ID3D11BUFFER => Some("ID3D11Buffer"),
        IID_ID3D11TEXTURE1D => Some("ID3D11Texture1D"),
        IID_ID3D11TEXTURE2D => Some("ID3D11Texture2D"),
        IID_ID3D11TEXTURE3D => Some("ID3D11Texture3D"),
        IID_ID3D11SHADERRESOURCEVIEW => Some("ID3D11ShaderResourceView"),
        IID_ID3D11RENDERTARGETVIEW => Some("ID3D11RenderTargetView"),
        IID_ID3D11DEPTHSTENCILVIEW => Some("ID3D11DepthStencilView"),
        IID_ID3D11UNORDEREDACCESSVIEW => Some("ID3D11UnorderedAccessView"),
        IID_ID3D11VERTEXSHADER => Some("ID3D11VertexShader"),
        IID_ID3D11PIXELSHADER => Some("ID3D11PixelShader"),
        IID_ID3D11GEOMETRYSHADER => Some("ID3D11GeometryShader"),
        IID_ID3D11HULLSHADER => Some("ID3D11HullShader"),
        IID_ID3D11DOMAINSHADER => Some("ID3D11DomainShader"),
        IID_ID3D11COMPUTESHADER => Some("ID3D11ComputeShader"),
        IID_ID3D11INPUTLAYOUT => Some("ID3D11InputLayout"),
        IID_ID3D11COMMANDLIST => Some("ID3D11CommandList"),
        IID_ID3D11QUERY => Some("ID3D11Query"),
        IID_ID3D11PREDICATE => Some("ID3D11Predicate"),
        IID_ID3D11SAMPLERSTATE => Some("ID3D11SamplerState"),
        IID_ID3D11RASTERIZERSTATE | IID_ID3D11RASTERIZERSTATE1 => Some("ID3D11RasterizerState1"),
        IID_ID3D11DEPTHSTENCILSTATE => Some("ID3D11DepthStencilState"),
        IID_ID3D11BLENDSTATE | IID_ID3D11BLENDSTATE1 => Some("ID3D11BlendState1"),
        IID_ID3D11RESOURCE => Some(match resource {
            Some(Resource::Buffer(_)) => "ID3D11Buffer",
            Some(Resource::Texture(t)) => match t.kind() {
                d3d11::desc::TextureKind::D1 => "ID3D11Texture1D",
                d3d11::desc::TextureKind::D2 => "ID3D11Texture2D",
                d3d11::desc::TextureKind::D3 => "ID3D11Texture3D",
            },
            None => current,
        }),
        IID_ID3D11DEVICECHILD
        | IID_ID3D11VIEW
        | IID_ID3D11ASYNCHRONOUS
        | IID_IDXGIOBJECT
        | IID_IDXGIDEVICESUBOBJECT => Some(current),
        adv_abi::com::IUNKNOWN => Some(if current == DXGI { DEVICE } else { current }),
        _ => None,
    }
}

fn resource_face(resource: Resource) -> &'static str {
    match resource {
        Resource::Buffer(_) => "ID3D11Buffer",
        Resource::Texture(t) => match t.kind() {
            d3d11::desc::TextureKind::D1 => "ID3D11Texture1D",
            d3d11::desc::TextureKind::D2 => "ID3D11Texture2D",
            d3d11::desc::TextureKind::D3 => "ID3D11Texture3D",
        },
    }
}

impl Runtime {
    fn new() -> Result<Self, String> {
        let gpu = adv_device::gpu::Gpu::request(false).map_err(err)?;
        let mut registry = Registry::default();
        d3d11::register_children(&mut registry);
        dxgi::register(&mut registry);
        adv_dx::ddraw::register(&mut registry);
        let mut machine = Machine::new(
            JitCpu::new(PARK_ADDR, false).map_err(err)?,
            registry,
            Clock::real(),
        )
        .map_err(err)?;
        let mut heaps = adv_os::Heaps::default();
        heaps.process_heap = heaps
            .create(&mut machine.cpu, &mut machine.sys.vm)
            .map_err(err)?;
        machine.ext.insert(heaps);
        machine.ext.insert(Win64Windows::default());
        d3d11::install_children(&mut machine)?;
        dxgi::install(
            &mut machine,
            dxgi::Provider {
                adapter: Default::default(),
                display: dxgi::shared_display,
                window_exists: |ext, _, hwnd| {
                    ext.try_get::<Win64Windows>()
                        .is_some_and(|w| w.sizes.contains_key(&hwnd))
                },
                next_vblank: |_| None,
                devices: None,
            },
        )?;
        d3d11::configure_swap_chains(
            &mut machine,
            adv_nt::kuser::BUILD_NUMBER,
            |ext, _, hwnd| {
                let size = ext.try_get::<Win64Windows>()?.sizes.get(&hwnd).copied()?;
                Some(dxgi::swap::Window {
                    client: size,
                    minimized: false,
                })
            },
            |env, hwnd, mode, then| {
                let Some(size) = env.ext.get_mut::<Win64Windows>().sizes.get_mut(&hwnd) else {
                    return then(env, Resume::Returned(0));
                };
                *size = [mode.Width, mode.Height];
                then(env, Resume::Returned(1))
            },
            None,
        );
        let wake = adv_sync::WakeEvent::new().map_err(err)?;
        d3d11::configure_gpu(
            &mut machine,
            gpu,
            d3d11::caps::Coverage::production(),
            wake.clone(),
        );
        let scratch = machine
            .sys
            .vm
            .alloc(&mut machine.cpu, 8192 + MAX_UPLOAD, Prot::RW)
            .map_err(err)?;
        Ok(Self {
            machine,
            wake,
            scratch,
            objects: HashMap::new(),
            swap_hwnds: HashMap::new(),
            hwnd_to_id: HashMap::new(),
            next_hwnd_id: 1,
            mappings: HashMap::new(),
            next_map_va: MAP_VA_START,
            next_window_va: MAP_WINDOW_START,
            copy_buf: Vec::new(),
            caller: None,
            wait_deadline: None,
            host_closed: None,
            allow_yield: false,
            yield_until: None,
        })
    }

    fn sync_window(&mut self, f: &Fronts, hwnd: u64) -> u32 {
        if hwnd == 0 {
            return 0;
        }
        let id = *self.hwnd_to_id.entry(hwnd).or_insert_with(|| {
            let next = self.next_hwnd_id;
            self.next_hwnd_id = self.next_hwnd_id.wrapping_add(1).max(1);
            next
        });
        let size = f.windows.get(&hwnd).map_or([640, 480], |w| {
            let s = &f.store[w.surface];
            [s.width.max(1), s.height.max(1)]
        });
        self.machine
            .ext
            .get_mut::<Win64Windows>()
            .sizes
            .insert(id, size);
        id
    }

    fn stage_alloc(&mut self, bytes: &[u8]) -> Result<StagedBuf, String> {
        if bytes.len() <= MAX_UPLOAD as usize {
            let addr = self.scratch + 8192;
            self.machine.cpu.write(addr, bytes).map_err(err)?;
            return Ok(StagedBuf { addr, heap: false });
        }
        let len = u32::try_from(bytes.len()).map_err(|_| "D3D11 upload too large".to_string())?;
        let machine = &mut self.machine;
        let heaps = machine.ext.get_mut::<adv_os::Heaps>();
        let addr = heaps
            .alloc(
                &mut machine.cpu,
                &mut machine.sys.vm,
                heaps.process_heap,
                len,
                false,
            )
            .ok_or_else(|| "D3D11 private heap exhausted".to_string())?;
        machine.cpu.write(addr, bytes).map_err(err)?;
        Ok(StagedBuf { addr, heap: true })
    }

    fn stage_free(&mut self, buf: StagedBuf) {
        if buf.heap {
            let machine = &mut self.machine;
            let heaps = machine.ext.get_mut::<adv_os::Heaps>();
            heaps.free(
                &mut machine.cpu,
                &mut machine.sys.vm,
                heaps.process_heap,
                buf.addr,
            );
        }
    }

    fn invoke(&mut self, face: &str, method: &str, args: Vec<u32>) -> Result<u64, String> {
        match self.invoke_inner(face, method, args, false)? {
            ModernOutcome::Return(v) => Ok(v),
            ModernOutcome::YieldUntil(_) => unreachable!("non-yielding invoke returned YieldUntil"),
        }
    }

    fn invoke_yielding(
        &mut self,
        face: &str,
        method: &str,
        args: Vec<u32>,
    ) -> Result<ModernOutcome, String> {
        self.invoke_inner(face, method, args, self.allow_yield)
    }

    fn invoke_inner(
        &mut self,
        face: &str,
        method: &str,
        args: Vec<u32>,
        cooperative_wait: bool,
    ) -> Result<ModernOutcome, String> {
        let dll = face_dll(face);
        let name = if face.is_empty() {
            method.to_owned()
        } else {
            format!("{face}::{method}")
        };
        let machine = &mut self.machine;
        if machine.sys.thunks.published_index(dll, &name).is_none() {
            machine.resolve_import(dll, &name).map_err(err)?;
        }
        let binding = machine
            .sys
            .thunks
            .published_index(dll, &name)
            .ok_or_else(|| format!("unregistered modern graphics method {name}"))?;
        let mut outcome = machine.visit_context(None, |env| {
            env.invoke_host_u32(binding, args, |_, value| match value {
                Resume::Returned(n) => Outcome::Return(n),
                _ => Outcome::Fail("unexpected graphics wait".into()),
            })
        })?;
        let mut continuations: Vec<adv_machine::Continuation> = Vec::new();
        let mut non_blocking_steps = 0u32;
        let mut block_waits = 0u32;
        loop {
            match outcome {
                Outcome::Return(n) => {
                    if let Some(then) = continuations.pop() {
                        non_blocking_steps += 1;
                        if non_blocking_steps >= 256 {
                            return Err(format!("graphics call {name} exceeded wait limit"));
                        }
                        outcome = self
                            .machine
                            .visit_context(None, |env| then(env, Resume::Returned(n)))?;
                        continue;
                    }
                    return Ok(ModernOutcome::Return(n.into()));
                }
                Outcome::ReturnF32(v) if continuations.is_empty() => {
                    return Ok(ModernOutcome::Return(v.to_bits().into()));
                }
                Outcome::Fail(e) => return Err(e),
                Outcome::Call {
                    target, args, then, ..
                } => {
                    non_blocking_steps += 1;
                    if non_blocking_steps >= 256 {
                        return Err(format!("graphics call {name} exceeded wait limit"));
                    }
                    let binding = target
                        .checked_sub(THUNK_BASE)
                        .filter(|off| off.is_multiple_of(THUNK_STRIDE))
                        .map(|off| off / THUNK_STRIDE)
                        .filter(|&idx| idx > 0 && idx < self.machine.sys.thunks.len())
                        .ok_or_else(|| format!("unexpected guest call {target:#x} from {name}"))?;
                    continuations.push(then);
                    outcome = self.machine.visit_context(None, |env| {
                        env.invoke_host_u32(binding, args, |_, value| match value {
                            Resume::Returned(n) => Outcome::Return(n),
                            _ => Outcome::Fail("unexpected nested graphics wait".into()),
                        })
                    })?;
                }
                Outcome::Defer { then } => {
                    non_blocking_steps += 1;
                    if non_blocking_steps >= 256 {
                        return Err(format!("graphics call {name} exceeded wait limit"));
                    }
                    outcome = self.machine.visit_context(None, then)?;
                }
                Outcome::Block { wait, then, .. } => {
                    if self
                        .host_closed
                        .as_ref()
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                    {
                        return Ok(ModernOutcome::Return(0));
                    }
                    if self
                        .wait_deadline
                        .is_some_and(|deadline| std::time::Instant::now() >= deadline)
                    {
                        return Err(format!("graphics call {name} exceeded wait limit"));
                    }
                    if self.host_closed.is_none() && self.wait_deadline.is_none() {
                        block_waits += 1;
                        if block_waits >= 256 {
                            return Err(format!("graphics call {name} exceeded wait limit"));
                        }
                    }
                    let reason = match wait {
                        adv_machine::Wait::Until(deadline) => {
                            let now = self.machine.sys.clock.now_us();
                            if deadline > now {
                                let wait_us = deadline - now;
                                if cooperative_wait && continuations.is_empty() {
                                    // Yield only this guest thread until the pacing deadline so
                                    // runnable worker threads, audio periods, and host input keep
                                    // running on the shared host thread instead of sleeping here.
                                    return Ok(ModernOutcome::YieldUntil(
                                        std::time::Instant::now()
                                            + std::time::Duration::from_micros(
                                                wait_us.saturating_add(1),
                                            ),
                                    ));
                                }
                                std::thread::sleep(std::time::Duration::from_micros(
                                    wait_us.min(16_000),
                                ));
                            }
                            WakeReason::Timeout
                        }
                        _ => {
                            let woke = self
                                .wake
                                .wait(Some(std::time::Duration::from_millis(16)))
                                .unwrap_or(false);
                            let _ = d3d11::pump(&mut self.machine);
                            if woke {
                                WakeReason::Signaled
                            } else {
                                WakeReason::Timeout
                            }
                        }
                    };
                    outcome = self
                        .machine
                        .visit_context(None, |env| then(env, Resume::Woke(reason)))?;
                }
                _ => return Err(format!("unexpected asynchronous result from {name}")),
            }
        }
    }

    fn resource_desc(&mut self, id: u32) -> Option<Resource> {
        self.machine
            .visit_context(None, |env| d3d11::inspect_resource(env, id))
            .ok()
            .flatten()
    }

    fn shadow_write_seq(&mut self, id: u32, subresource: u32) -> Option<u64> {
        self.machine
            .visit_context(None, |env| d3d11::shadow_write_seq(env, id, subresource))
            .ok()
            .flatten()
    }

    fn publish_id(
        &mut self,
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        face: &'static str,
        out: u64,
        id: u32,
    ) -> Result<(), String> {
        if out == 0 {
            return Ok(());
        }
        if id == 0 {
            return write_u64(m, out, 0);
        }
        let ptr = if let Some((&ptr, _)) = self
            .objects
            .iter()
            .find(|&(_, &(existing_face, existing_id))| existing_id == id && existing_face == face)
        {
            ptr
        } else {
            let mut slots = Vec::new();
            for s in signature::com_signatures()
                .iter()
                .filter(|s| s.module == face)
            {
                let index = s.com_slot.unwrap() as usize;
                if slots.len() <= index {
                    slots.resize(index + 1, FrontCall::Modern(face, "QueryInterface"));
                }
                slots[index] = FrontCall::Modern(face, s.name);
            }
            let ptr = f.create_object(m, 0, &slots)?;
            self.objects.insert(ptr, (face, id));
            ptr
        };
        write_u64(m, out, ptr)
    }

    fn publish(
        &mut self,
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        face: &'static str,
        out: u64,
        slot: u32,
    ) -> Result<(), String> {
        if out == 0 {
            return Ok(());
        }
        let id = self.machine.cpu.read_u32(slot).map_err(err)?;
        if id == 0 {
            return Err(format!("missing {face} interface"));
        }
        self.publish_id(f, m, face, out, id)
    }

    fn write_swap_chain_desc32(
        &mut self,
        f: &Fronts,
        m: &GuestAddressSpace,
        src64: u64,
        dst32: u32,
    ) -> Result<Option<u64>, String> {
        let mut raw = [0u8; 72];
        if m.read(src64, &mut raw).is_err() {
            return Ok(None);
        }
        let hwnd64 = u64::from_le_bytes(raw[48..56].try_into().unwrap());
        let hwnd32 = self.sync_window(f, hwnd64);
        let mut desc32 = [0u8; 60];
        desc32[0..44].copy_from_slice(&raw[0..44]);
        desc32[44..48].copy_from_slice(&hwnd32.to_le_bytes());
        desc32[48..60].copy_from_slice(&raw[56..68]);
        self.machine.cpu.write(dst32, &desc32).map_err(err)?;
        Ok(Some(hwnd64))
    }

    fn create_swap_chain(
        &mut self,
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        method: &str,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let p = self.scratch;
        let Some(dev_id) = self.handle(a[1]) else {
            return Ok(INVALID);
        };
        if dev_id == 0 {
            return Ok(INVALID);
        }
        let factory32 = self
            .machine
            .visit_context(None, |env| {
                dxgi::create_device_factory(env, IID_IDXGIFACTORY2)
            })?
            .map_err(|hr| format!("DXGI factory failed: {hr:#x}"))?;
        let (hr, out64, hwnd64) = if method == "CreateSwapChain" {
            let out64 = a[3];
            if out64 == 0 || m.write(out64, &[0; 8]).is_err() {
                let _ = self.machine.visit_context(None, |env| {
                    dxgi::release_adapter(env, factory32);
                });
                return Ok(POINTER);
            }
            let Some(hwnd64) = self.write_swap_chain_desc32(f, m, a[2], p + 64)? else {
                let _ = self.machine.visit_context(None, |env| {
                    dxgi::release_adapter(env, factory32);
                });
                return Ok(INVALID);
            };
            let hr = self.invoke(
                "IDXGIFactory7",
                "CreateSwapChain",
                vec![factory32, dev_id, p + 64, p],
            )?;
            (hr, out64, hwnd64)
        } else {
            let out64 = a[6];
            if out64 == 0 || m.write(out64, &[0; 8]).is_err() {
                let _ = self.machine.visit_context(None, |env| {
                    dxgi::release_adapter(env, factory32);
                });
                return Ok(POINTER);
            }
            let hwnd64 = a[2];
            let hwnd32 = self.sync_window(f, hwnd64);
            let mut desc1 = [0u8; 48];
            if a[3] == 0 || m.read(a[3], &mut desc1).is_err() {
                let _ = self.machine.visit_context(None, |env| {
                    dxgi::release_adapter(env, factory32);
                });
                return Ok(INVALID);
            }
            self.machine.cpu.write(p + 64, &desc1).map_err(err)?;
            let fs_ptr = if a[4] != 0 {
                let mut fs = [0u8; 20];
                if m.read(a[4], &mut fs).is_err() {
                    let _ = self.machine.visit_context(None, |env| {
                        dxgi::release_adapter(env, factory32);
                    });
                    return Ok(INVALID);
                }
                self.machine.cpu.write(p + 128, &fs).map_err(err)?;
                p + 128
            } else {
                0
            };
            let hr = self.invoke(
                "IDXGIFactory7",
                "CreateSwapChainForHwnd",
                vec![factory32, dev_id, hwnd32, p + 64, fs_ptr, 0, p],
            )?;
            (hr, out64, hwnd64)
        };
        let _ = self.machine.visit_context(None, |env| {
            dxgi::release_adapter(env, factory32);
        });
        if hr == 0 {
            let chain_id = self.machine.cpu.read_u32(p).map_err(err)?;
            self.swap_hwnds.insert(chain_id, hwnd64);
            self.publish_id(f, m, SWAP_CHAIN, out64, chain_id)?;
        }
        Ok(hr)
    }

    fn stage_initial_data(
        &mut self,
        m: &GuestAddressSpace,
        method: &str,
        desc: &[u8],
        initial64: u64,
    ) -> Result<Result<(u32, StagedBuf), u64>, String> {
        let mut packed = Vec::new();
        let mut records: Vec<(usize, u32, u32)> = Vec::new();
        match method {
            "CreateBuffer" => {
                let size = u32::from_le_bytes(desc[0..4].try_into().unwrap());
                let src = read_u64(m, initial64)?;
                let mut data = vec![0u8; size as usize];
                if m.read(src, &mut data).is_err() {
                    return Ok(Err(INVALID));
                }
                packed.extend_from_slice(&data);
                records.push((0, size, 0));
            }
            "CreateTexture1D" | "CreateTexture2D" | "CreateTexture3D" => {
                let (width, height, depth, mips_req, array_size, format_id) = match method {
                    "CreateTexture1D" => (
                        u32::from_le_bytes(desc[0..4].try_into().unwrap()),
                        1u32,
                        1u32,
                        u32::from_le_bytes(desc[4..8].try_into().unwrap()),
                        u32::from_le_bytes(desc[8..12].try_into().unwrap()),
                        u32::from_le_bytes(desc[12..16].try_into().unwrap()),
                    ),
                    "CreateTexture2D" => (
                        u32::from_le_bytes(desc[0..4].try_into().unwrap()),
                        u32::from_le_bytes(desc[4..8].try_into().unwrap()),
                        1u32,
                        u32::from_le_bytes(desc[8..12].try_into().unwrap()),
                        u32::from_le_bytes(desc[12..16].try_into().unwrap()),
                        u32::from_le_bytes(desc[16..20].try_into().unwrap()),
                    ),
                    _ => (
                        u32::from_le_bytes(desc[0..4].try_into().unwrap()),
                        u32::from_le_bytes(desc[4..8].try_into().unwrap()),
                        u32::from_le_bytes(desc[8..12].try_into().unwrap()),
                        u32::from_le_bytes(desc[12..16].try_into().unwrap()),
                        1u32,
                        u32::from_le_bytes(desc[16..20].try_into().unwrap()),
                    ),
                };
                let Some(fmt) = format_layout(format_id) else {
                    return Ok(Err(INVALID));
                };
                if width == 0 || height == 0 || depth == 0 || array_size == 0 {
                    return Ok(Err(INVALID));
                }
                let mips = mip_count(mips_req, width.max(height).max(depth));
                let Some(subresources) = mips.checked_mul(array_size) else {
                    return Ok(Err(INVALID));
                };
                if subresources > 4096 {
                    return Ok(Err(INVALID));
                }
                let align_x = u32::from(fmt.alignment[0]).max(1);
                let align_y = u32::from(fmt.alignment[1]).max(1);
                let unit_bytes = u32::from(fmt.aligned_unit_bytes);
                for sub in 0..subresources {
                    let mip = sub % mips;
                    let w = (width >> mip).max(1);
                    let h = (height >> mip).max(1);
                    let d = (depth >> mip).max(1);
                    let row_bytes = w.div_ceil(align_x) * unit_bytes;
                    let rows = h.div_ceil(align_y);
                    let entry_addr = match initial64.checked_add(u64::from(sub) * 16) {
                        Some(addr) => addr,
                        None => return Ok(Err(INVALID)),
                    };
                    let mut entry = [0u8; 16];
                    if m.read(entry_addr, &mut entry).is_err() {
                        return Ok(Err(INVALID));
                    }
                    let src_ptr = u64::from_le_bytes(entry[0..8].try_into().unwrap());
                    let src_pitch = u32::from_le_bytes(entry[8..12].try_into().unwrap());
                    let src_slice = u32::from_le_bytes(entry[12..16].try_into().unwrap());
                    let pitch = if rows == 1 { row_bytes } else { src_pitch };
                    let Some(last_row) = pitch
                        .checked_mul(rows - 1)
                        .and_then(|n| n.checked_add(row_bytes))
                    else {
                        return Ok(Err(INVALID));
                    };
                    let slice = if d == 1 { last_row } else { src_slice };
                    if pitch < row_bytes || slice < last_row {
                        return Ok(Err(INVALID));
                    }
                    let offset = packed.len();
                    let Some(packed_slice) = row_bytes.checked_mul(rows) else {
                        return Ok(Err(OUT_OF_MEMORY));
                    };
                    let Some(total) = packed_slice.checked_mul(d) else {
                        return Ok(Err(OUT_OF_MEMORY));
                    };
                    let start = packed.len();
                    packed.resize(start + total as usize, 0);
                    for z in 0..d {
                        for y in 0..rows {
                            let src_off =
                                u64::from(z) * u64::from(slice) + u64::from(y) * u64::from(pitch);
                            let Some(addr) = src_ptr.checked_add(src_off) else {
                                return Ok(Err(INVALID));
                            };
                            let dst_off = start + (z * packed_slice + y * row_bytes) as usize;
                            if m.read(addr, &mut packed[dst_off..dst_off + row_bytes as usize])
                                .is_err()
                            {
                                return Ok(Err(INVALID));
                            }
                        }
                    }
                    records.push((offset, row_bytes, packed_slice));
                }
            }
            _ => return Ok(Err(NOT_IMPL)),
        }
        // Pack the 32-bit D3D11_SUBRESOURCE_DATA array at the front of the staged buffer
        // so both the array and payload share one allocation of arbitrary size.
        let header_bytes = (records.len() * 12).next_multiple_of(16);
        let mut combined = vec![0u8; header_bytes + packed.len()];
        combined[header_bytes..].copy_from_slice(&packed);
        let staged = self.stage_alloc(&combined)?;
        let payload_base = staged.addr + header_bytes as u32;
        for (i, (off, row_pitch, slice_pitch)) in records.into_iter().enumerate() {
            let entry_addr = staged.addr + (i as u32) * 12;
            let mut raw = [0u8; 12];
            raw[0..4].copy_from_slice(&(payload_base + off as u32).to_le_bytes());
            raw[4..8].copy_from_slice(&row_pitch.to_le_bytes());
            raw[8..12].copy_from_slice(&slice_pitch.to_le_bytes());
            self.machine.cpu.write(entry_addr, &raw).map_err(err)?;
        }
        Ok(Ok((staged.addr, staged)))
    }

    fn map_resource(
        &mut self,
        m: &mut GuestAddressSpace,
        ctx_id: u32,
        a: &[u64; 12],
    ) -> Result<u64, String> {
        let p = self.scratch;
        let Some(res_id) = self.handle(a[1]) else {
            return Ok(INVALID);
        };
        if res_id == 0 || a[5] == 0 {
            return Ok(INVALID);
        }
        if m.write(a[5], &[0; 16]).is_err() {
            return Ok(INVALID);
        }
        let subresource = a[2] as u32;
        let mode = a[3] as u32;
        let flags = a[4] as u32;
        let hr = self.invoke(
            CONTEXT,
            "Map",
            vec![ctx_id, res_id, subresource, mode, flags, p],
        )?;
        if hr != 0 {
            return Ok(hr);
        }
        let mut mapped32 = [0u8; 12];
        self.machine.cpu.read(p, &mut mapped32).map_err(err)?;
        let p32 = u32::from_le_bytes(mapped32[0..4].try_into().unwrap());
        let row_pitch = u32::from_le_bytes(mapped32[4..8].try_into().unwrap());
        let depth_pitch = u32::from_le_bytes(mapped32[8..12].try_into().unwrap());
        let Some(desc) = self.resource_desc(res_id) else {
            return Ok(INVALID);
        };
        let Some(size) = subresource_geometry(desc, subresource, row_pitch, depth_pitch) else {
            return Ok(INVALID);
        };
        let is_staging = desc.usage() == d3d11::desc::Usage::Staging;
        let current_seq = is_staging
            .then(|| self.shadow_write_seq(res_id, subresource))
            .flatten();
        let needed_pages = (size.max(1) as u64).next_multiple_of(PAGE);
        let (guest64, skip_copy) = match self.mappings.get_mut(&(res_id, subresource)) {
            Some(slot) if slot.mapped_len >= needed_pages => {
                let skip = is_staging
                    && current_seq.is_some_and(|seq| slot.synced == Some((p32, size, seq)));
                if !is_staging || mode != 1 {
                    slot.synced = None;
                }
                slot.active = Some(ActiveMap {
                    p32,
                    size,
                    mode,
                    staging: is_staging,
                });
                (slot.guest64, skip)
            }
            _ => {
                if let Some(old) = self.mappings.remove(&(res_id, subresource)) {
                    let _ = m.unmap(old.guest64, old.mapped_len);
                }
                let mut mapped_va = None;
                let span = needed_pages + PAGE;
                let window_attempts = if span <= MAP_WINDOW_END - MAP_WINDOW_START {
                    8
                } else {
                    0
                };
                for attempt in 0..window_attempts + 64 {
                    let va = if attempt < window_attempts {
                        if self.next_window_va + span > MAP_WINDOW_END {
                            self.next_window_va = MAP_WINDOW_START;
                        }
                        let va = self.next_window_va;
                        self.next_window_va += span;
                        va
                    } else {
                        let va = self.next_map_va;
                        self.next_map_va = va.saturating_add(span);
                        va
                    };
                    match m.map_zeroed(
                        va,
                        needed_pages,
                        adv_cpu::amd64::Permissions {
                            read: true,
                            write: true,
                            execute: false,
                        },
                    ) {
                        Ok(()) => {
                            mapped_va = Some(va);
                            break;
                        }
                        Err(adv_cpu::amd64::MemoryError::AlreadyMapped(_)) => continue,
                        Err(_) => return Ok(OUT_OF_MEMORY),
                    }
                }
                let Some(va) = mapped_va else {
                    return Ok(OUT_OF_MEMORY);
                };
                self.mappings.insert(
                    (res_id, subresource),
                    MappedSlot {
                        guest64: va,
                        mapped_len: needed_pages,
                        active: Some(ActiveMap {
                            p32,
                            size,
                            mode,
                            staging: is_staging,
                        }),
                        synced: None,
                    },
                );
                (va, false)
            }
        };
        // Copy existing bytes into the 64-bit mirror unless the caller discards
        // previous contents or this Staging mirror already matches `p32`.
        if mode != 4 && size > 0 && !skip_copy {
            if let Some(dst) = m.window_bytes_mut(guest64, size) {
                self.machine.cpu.read(p32, dst).map_err(err)?;
            } else {
                self.copy_buf.resize(size, 0);
                self.machine
                    .cpu
                    .read(p32, &mut self.copy_buf)
                    .map_err(err)?;
                m.write(guest64, &self.copy_buf)
                    .map_err(|e| format!("{e:?}"))?;
            }
        }
        if is_staging
            && mode == 1
            && let Some(seq) = current_seq
            && let Some(slot) = self.mappings.get_mut(&(res_id, subresource))
        {
            slot.synced = Some((p32, size, seq));
        }
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&guest64.to_le_bytes());
        out[8..12].copy_from_slice(&row_pitch.to_le_bytes());
        out[12..16].copy_from_slice(&depth_pitch.to_le_bytes());
        m.write(a[5], &out).map_err(|e| format!("{e:?}"))?;
        Ok(0)
    }

    fn unmap_resource(
        &mut self,
        m: &GuestAddressSpace,
        ctx_id: u32,
        a: &[u64; 12],
    ) -> Result<u64, String> {
        let Some(res_id) = self.handle(a[1]) else {
            return Ok(0);
        };
        if res_id == 0 {
            return Ok(0);
        }
        let subresource = a[2] as u32;
        let mut synced_staging = None;
        if let Some(slot) = self.mappings.get_mut(&(res_id, subresource))
            && let Some(active) = slot.active.take()
            && active.mode != 1
            && active.size > 0
        {
            let wrote = if let Some(src) = m.window_bytes(slot.guest64, active.size) {
                self.machine.cpu.write(active.p32, src).map_err(err)?;
                true
            } else {
                self.copy_buf.resize(active.size, 0);
                if m.read(slot.guest64, &mut self.copy_buf).is_ok() {
                    self.machine
                        .cpu
                        .write(active.p32, &self.copy_buf)
                        .map_err(err)?;
                    true
                } else {
                    false
                }
            };
            if wrote && active.staging {
                synced_staging = Some((active.p32, active.size));
            }
        }
        let hr = self.invoke(CONTEXT, "Unmap", vec![ctx_id, res_id, subresource])?;
        if hr == 0
            && let Some((p32, size)) = synced_staging
            && let Some(seq) = self.shadow_write_seq(res_id, subresource)
            && let Some(slot) = self.mappings.get_mut(&(res_id, subresource))
        {
            slot.synced = Some((p32, size, seq));
        }
        Ok(hr)
    }

    fn release_mappings(&mut self, m: &mut GuestAddressSpace, res_id: u32) {
        let keys: Vec<_> = self
            .mappings
            .keys()
            .copied()
            .filter(|&(id, _)| id == res_id)
            .collect();
        for key in keys {
            if let Some(slot) = self.mappings.remove(&key) {
                let _ = m.unmap(slot.guest64, slot.mapped_len);
            }
        }
    }

    fn update_subresource(
        &mut self,
        m: &GuestAddressSpace,
        ctx_id: u32,
        method: &str,
        a: &[u64; 12],
    ) -> Result<u64, String> {
        let p = self.scratch;
        let Some(res_id) = self.handle(a[1]) else {
            return Ok(0);
        };
        if res_id == 0 || a[4] == 0 {
            return Ok(0);
        }
        let subresource = a[2] as u32;
        let Some(desc) = self.resource_desc(res_id) else {
            return Ok(0);
        };
        let mut box_ptr32 = 0u32;
        let mut box_size: Option<[u32; 3]> = None;
        if a[3] != 0 {
            let mut raw_box = [0u8; 24];
            if m.read(a[3], &mut raw_box).is_err() {
                return Ok(0);
            }
            let left = u32::from_le_bytes(raw_box[0..4].try_into().unwrap());
            let top = u32::from_le_bytes(raw_box[4..8].try_into().unwrap());
            let front = u32::from_le_bytes(raw_box[8..12].try_into().unwrap());
            let right = u32::from_le_bytes(raw_box[12..16].try_into().unwrap());
            let bottom = u32::from_le_bytes(raw_box[16..20].try_into().unwrap());
            let back = u32::from_le_bytes(raw_box[20..24].try_into().unwrap());
            box_size = Some([
                right.saturating_sub(left),
                bottom.saturating_sub(top),
                back.saturating_sub(front),
            ]);
            self.machine.cpu.write(p + 64, &raw_box).map_err(err)?;
            box_ptr32 = p + 64;
        }
        let src_ptr = a[4];
        let src_row_pitch = a[5] as u32;
        let src_depth_pitch = a[6] as u32;
        let (packed, packed_row, packed_slice) = match desc {
            Resource::Buffer(buffer) => {
                let width = box_size.map_or(buffer.size(), |s| s[0]);
                if width == 0 {
                    return Ok(0);
                }
                let mut bytes = vec![0u8; width as usize];
                if m.read(src_ptr, &mut bytes).is_err() {
                    return Ok(0);
                }
                (bytes, width, width)
            }
            Resource::Texture(texture) => {
                if subresource >= desc.subresources() {
                    return Ok(0);
                }
                let mip = subresource % texture.levels();
                let size = box_size.unwrap_or_else(|| texture.extent(mip));
                if size.contains(&0) {
                    return Ok(0);
                }
                let fmt = texture.format();
                let row_bytes = size[0].div_ceil(u32::from(fmt.alignment[0]))
                    * u32::from(fmt.aligned_unit_bytes);
                let rows = size[1].div_ceil(u32::from(fmt.alignment[1]));
                let Some(slice_bytes) = row_bytes.checked_mul(rows) else {
                    return Ok(0);
                };
                let Some(total) = slice_bytes.checked_mul(size[2]) else {
                    return Ok(0);
                };
                let mut bytes = vec![0u8; total as usize];
                for z in 0..size[2] {
                    for y in 0..rows {
                        let src_off = u64::from(z) * u64::from(src_depth_pitch)
                            + u64::from(y) * u64::from(src_row_pitch);
                        let Some(addr) = src_ptr.checked_add(src_off) else {
                            return Ok(0);
                        };
                        let dst_off = (z * slice_bytes + y * row_bytes) as usize;
                        if m.read(addr, &mut bytes[dst_off..dst_off + row_bytes as usize])
                            .is_err()
                        {
                            return Ok(0);
                        }
                    }
                }
                (bytes, row_bytes, slice_bytes)
            }
        };
        let staged = self.stage_alloc(&packed)?;
        let mut args = vec![
            ctx_id,
            res_id,
            subresource,
            box_ptr32,
            staged.addr,
            packed_row,
            packed_slice,
        ];
        if method == "UpdateSubresource1" {
            args.push(a[7] as u32);
        }
        let result = self.invoke(CONTEXT, method, args);
        self.stage_free(staged);
        result
    }

    fn call(
        &mut self,
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        face: &str,
        method: &str,
        a: &[u64; 12],
        xmm: &[u32; 4],
    ) -> Result<u64, String> {
        let p = self.scratch;
        if face.is_empty() {
            let swap = method == "D3D11CreateDeviceAndSwapChain";
            let (dev_i, lvl_i, ctx_i) = if swap { (9, 10, 11) } else { (7, 8, 9) };
            for i in [dev_i, lvl_i, ctx_i] {
                if a[i] != 0
                    && m.write(a[i], &[0; 8][..if i == lvl_i { 4 } else { 8 }])
                        .is_err()
                {
                    return Ok(INVALID);
                }
            }
            if swap && a[8] != 0 && m.write(a[8], &[0; 8]).is_err() {
                return Ok(INVALID);
            }
            let mut args: Vec<u32> = (0..if swap { 12 } else { 10 })
                .map(|i| a[i] as u32)
                .collect();
            args[0] = 0;
            args[2] = u32::from(a[2] != 0);
            args[4] = 0;
            if a[4] != 0 {
                if args[5] > 64 {
                    return Ok(INVALID);
                }
                let mut data = vec![0; args[5] as usize * 4];
                if m.read(a[4], &mut data).is_err() {
                    return Ok(INVALID);
                }
                self.machine.cpu.write(p + 64, &data).map_err(err)?;
                args[4] = p + 64;
            }
            let mut swap_hwnd64 = 0u64;
            if swap {
                if a[7] != 0 {
                    let Some(hwnd64) = self.write_swap_chain_desc32(f, m, a[7], p + 384)? else {
                        return Ok(INVALID);
                    };
                    swap_hwnd64 = hwnd64;
                    args[7] = p + 384;
                } else {
                    args[7] = 0;
                }
                args[8] = if a[8] == 0 { 0 } else { p + 12 };
            }
            args[dev_i] = if a[dev_i] == 0 { 0 } else { p };
            args[lvl_i] = if a[lvl_i] == 0 { 0 } else { p + 4 };
            args[ctx_i] = if a[ctx_i] == 0 { 0 } else { p + 8 };
            if a[0] != 0 {
                let Some(kind) = f.adapter_kind(a[0]) else {
                    return Ok(INVALID);
                };
                args[0] = self
                    .machine
                    .visit_context(None, |env| dxgi::create_device_adapter(env, kind))?
                    .map_err(|e| format!("{e:?}"))?;
            }
            let hr = self.invoke(face, method, args.clone())?;
            if args[0] != 0 {
                self.machine
                    .visit_context(None, |env| dxgi::release_adapter(env, args[0]))?;
            }
            if hr <= 1 && a[lvl_i] != 0 {
                self.copy_out(m, a[lvl_i], p + 4, 4)?;
            }
            if hr == 0 {
                self.publish(f, m, DEVICE, a[dev_i], p)?;
                self.publish(f, m, CONTEXT, a[ctx_i], p + 8)?;
                if swap && a[8] != 0 {
                    let chain_id = self.machine.cpu.read_u32(p + 12).map_err(err)?;
                    self.swap_hwnds.insert(chain_id, swap_hwnd64);
                    self.publish_id(f, m, SWAP_CHAIN, a[8], chain_id)?;
                }
            }
            return Ok(hr);
        }

        let Some(&(actual, id)) = self.objects.get(&a[0]) else {
            return Ok(INVALID);
        };
        if actual != face {
            return Ok(INVALID);
        }

        // Common IUnknown / private-data / device-child methods across all modern faces.
        match method {
            "AddRef" => return self.invoke(face, method, vec![id]),
            "Release" => {
                let result = self.invoke(face, method, vec![id])?;
                if result == 0 {
                    self.objects.remove(&a[0]);
                    self.swap_hwnds.remove(&id);
                    self.release_mappings(m, id);
                }
                return Ok(result);
            }
            "QueryInterface" => {
                let mut iid = [0u8; 16];
                if a[1] == 0
                    || a[2] == 0
                    || m.read(a[1], &mut iid).is_err()
                    || m.write(a[2], &[0; 8]).is_err()
                {
                    return Ok(INVALID);
                }
                let res = self.resource_desc(id);
                let Some(next) = iid_face(iid, actual, res) else {
                    return Ok(NO_INTERFACE);
                };
                self.machine.cpu.write(p, &iid).map_err(err)?;
                let hr = self.invoke(face, method, vec![id, p, p + 32])?;
                if hr == 0 {
                    self.publish(f, m, next, a[2], p + 32)?;
                }
                return Ok(hr);
            }
            "SetPrivateData" => {
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                let mut guid = [0u8; 16];
                if m.read(a[1], &mut guid).is_err() {
                    return Ok(INVALID);
                }
                self.machine.cpu.write(p, &guid).map_err(err)?;
                let len = a[2] as u32;
                let (data32, staged) = if a[3] != 0 && len > 0 {
                    let mut bytes = vec![0u8; len as usize];
                    if m.read(a[3], &mut bytes).is_err() {
                        return Ok(INVALID);
                    }
                    let buf = self.stage_alloc(&bytes)?;
                    (buf.addr, Some(buf))
                } else {
                    (0, None)
                };
                let hr = self.invoke(face, method, vec![id, p, len, data32]);
                if let Some(buf) = staged {
                    self.stage_free(buf);
                }
                return hr;
            }
            "GetPrivateData" => {
                if a[1] == 0 || a[2] == 0 {
                    return Ok(INVALID);
                }
                let mut guid = [0u8; 16];
                let mut len_bytes = [0u8; 4];
                if m.read(a[1], &mut guid).is_err() || m.read(a[2], &mut len_bytes).is_err() {
                    return Ok(INVALID);
                }
                let cap = u32::from_le_bytes(len_bytes);
                if cap > MAX_UPLOAD {
                    return Ok(INVALID);
                }
                self.machine.cpu.write(p, &guid).map_err(err)?;
                self.machine.cpu.write(p + 16, &len_bytes).map_err(err)?;
                let out32 = if a[3] != 0 && cap > 0 { p + 8192 } else { 0 };
                let hr = self.invoke(face, method, vec![id, p, p + 16, out32])?;
                let actual_len = self.machine.cpu.read_u32(p + 16).map_err(err)?;
                let _ = m.write(a[2], &actual_len.to_le_bytes());
                if hr == 0 && a[3] != 0 && actual_len > 0 {
                    self.copy_out(m, a[3], out32, actual_len.min(cap) as usize)?;
                }
                return Ok(hr);
            }
            "SetPrivateDataInterface" => {
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                let mut guid = [0u8; 16];
                if m.read(a[1], &mut guid).is_err() {
                    return Ok(INVALID);
                }
                let Some(val) = self.handle(a[2]) else {
                    return Ok(INVALID);
                };
                self.machine.cpu.write(p, &guid).map_err(err)?;
                return self.invoke(face, method, vec![id, p, val]);
            }
            _ => {}
        }

        // SwapChain methods.
        if actual == SWAP_CHAIN {
            return self.call_swap_chain(f, m, id, method, a);
        }

        // IDXGIDevice3 methods.
        if actual == DXGI {
            return match method {
                "GetAdapter" => f.default_adapter(m, a[1]),
                "GetParent" => {
                    let mut iid = [0u8; 16];
                    if a[1] == 0 || m.read(a[1], &mut iid).is_err() {
                        return Ok(POINTER);
                    }
                    f.default_adapter(m, a[2])
                }
                "SetMaximumFrameLatency" | "SetGPUThreadPriority" => {
                    self.invoke(face, method, vec![id, a[1] as u32])
                }
                "GetMaximumFrameLatency" | "GetGPUThreadPriority" => {
                    if a[1] == 0 {
                        return Ok(POINTER);
                    }
                    let hr = self.invoke(face, method, vec![id, p])?;
                    if hr == 0 {
                        self.copy_out(m, a[1], p, 4)?;
                    }
                    Ok(hr)
                }
                "Trim" => self.invoke(face, method, vec![id]),
                _ => Ok(NOT_IMPL),
            };
        }

        // ID3D11Device2 methods.
        if actual == DEVICE {
            return self.call_device(f, m, id, method, a);
        }

        // ID3D11DeviceContext2 methods.
        if actual == CONTEXT {
            return self.call_context(f, m, id, method, a, xmm);
        }

        // Child object methods (resources, views, states, queries, multithread, etc.).
        match method {
            "GetDevice" => {
                if a[1] == 0 || m.write(a[1], &[0; 8]).is_err() {
                    return Ok(INVALID);
                }
                let hr = self.invoke(face, method, vec![id, p])?;
                if hr == 0 {
                    self.publish(f, m, DEVICE, a[1], p)?;
                }
                Ok(hr)
            }
            "GetResource" => {
                if a[1] == 0 || m.write(a[1], &[0; 8]).is_err() {
                    return Ok(INVALID);
                }
                let hr = self.invoke(face, method, vec![id, p])?;
                if hr == 0 {
                    let res_id = self.machine.cpu.read_u32(p).map_err(err)?;
                    let res_face = self
                        .resource_desc(res_id)
                        .map_or("ID3D11Texture2D", resource_face);
                    self.publish_id(f, m, res_face, a[1], res_id)?;
                }
                Ok(hr)
            }
            "GetType" => {
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                let hr = self.invoke(face, method, vec![id, p])?;
                if hr == 0 {
                    self.copy_out(m, a[1], p, 4)?;
                }
                Ok(hr)
            }
            "GetDesc" | "GetDesc1" => {
                let len = match (actual, method) {
                    ("ID3D11Buffer", _) => 24,
                    ("ID3D11Texture1D", _) => 32,
                    ("ID3D11Texture2D", _) => 44,
                    ("ID3D11Texture3D", _) => 36,
                    ("ID3D11ShaderResourceView", _) => 24,
                    ("ID3D11RenderTargetView", _) => 20,
                    ("ID3D11DepthStencilView", _) => 24,
                    ("ID3D11UnorderedAccessView", _) => 20,
                    ("ID3D11SamplerState", _) => 52,
                    ("ID3D11RasterizerState1", "GetDesc") => 40,
                    ("ID3D11RasterizerState1", "GetDesc1") => 44,
                    ("ID3D11DepthStencilState", _) => 52,
                    ("ID3D11BlendState1", "GetDesc") => 264,
                    ("ID3D11BlendState1", "GetDesc1") => 328,
                    ("ID3D11Query" | "ID3D11Predicate", _) => 8,
                    ("IDXGISurface2", _) => 20,
                    _ => return Ok(NOT_IMPL),
                };
                if a[1] == 0 {
                    return Ok(INVALID);
                }
                let hr = self.invoke(face, method, vec![id, p])?;
                if hr == 0 {
                    self.copy_out(m, a[1], p, len)?;
                }
                Ok(hr)
            }
            "GetSharedHandle" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(face, method, vec![id, p])?;
                if hr == 0 {
                    let h = u64::from(self.machine.cpu.read_u32(p).map_err(err)?);
                    write_u64(m, a[1], h)?;
                }
                Ok(hr)
            }
            "GetUsage" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(face, method, vec![id, p])?;
                if hr == 0 {
                    self.copy_out(m, a[1], p, 4)?;
                }
                Ok(hr)
            }
            "CreateSubresourceSurface" => {
                if a[2] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(face, method, vec![id, a[1] as u32, p])?;
                if hr == 0 {
                    self.publish(f, m, "IDXGISurface2", a[2], p)?;
                }
                Ok(hr)
            }
            "CreateSharedHandle" => {
                if a[4] == 0 {
                    return Ok(POINTER);
                }
                let attr32 = if a[1] != 0 {
                    let mut raw64 = [0u8; 24];
                    if m.read(a[1], &mut raw64).is_err() {
                        return Ok(INVALID);
                    }
                    let inherit = u32::from_le_bytes(raw64[16..20].try_into().unwrap());
                    let mut sa32 = [0u8; 12];
                    sa32[0..4].copy_from_slice(&12u32.to_le_bytes());
                    sa32[8..12].copy_from_slice(&inherit.to_le_bytes());
                    self.machine.cpu.write(p + 16, &sa32).map_err(err)?;
                    p + 16
                } else {
                    0
                };
                let name32 = if a[3] != 0 {
                    let mut units = Vec::new();
                    for i in 0..260u64 {
                        let mut b = [0u8; 2];
                        if m.read(a[3] + i * 2, &mut b).is_err() {
                            return Ok(INVALID);
                        }
                        units.extend_from_slice(&b);
                        if b == [0, 0] {
                            break;
                        }
                    }
                    self.machine.cpu.write(p + 64, &units).map_err(err)?;
                    p + 64
                } else {
                    0
                };
                let hr = self.invoke(face, method, vec![id, attr32, a[2] as u32, name32, p])?;
                if hr == 0 {
                    let handle = u64::from(self.machine.cpu.read_u32(p).map_err(err)?);
                    write_u64(m, a[4], handle)?;
                }
                Ok(hr)
            }
            "AcquireSync" => self.invoke(
                face,
                method,
                vec![id, a[1] as u32, (a[1] >> 32) as u32, a[2] as u32],
            ),
            "ReleaseSync" => self.invoke(face, method, vec![id, a[1] as u32, (a[1] >> 32) as u32]),
            "SetEvictionPriority" => self.invoke(face, method, vec![id, a[1] as u32]),
            "GetEvictionPriority" | "GetDataSize" | "GetContextFlags" => {
                if method == "GetEvictionPriority" && actual == "IDXGIResource1" {
                    if a[1] == 0 {
                        return Ok(POINTER);
                    }
                    let hr = self.invoke(face, method, vec![id, p])?;
                    if hr == 0 {
                        self.copy_out(m, a[1], p, 4)?;
                    }
                    return Ok(hr);
                }
                self.invoke(face, method, vec![id])
            }
            "SetMultithreadProtected" => self.invoke(face, method, vec![id, a[1] as u32]),
            "GetMultithreadProtected" | "Enter" | "Leave" => self.invoke(face, method, vec![id]),
            _ => Ok(NOT_IMPL),
        }
    }

    fn call_device(
        &mut self,
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        id: u32,
        method: &str,
        a: &[u64; 12],
    ) -> Result<u64, String> {
        let p = self.scratch;
        let child = match method {
            "CreateBuffer" => Some(("ID3D11Buffer", 24usize)),
            "CreateTexture1D" => Some(("ID3D11Texture1D", 32)),
            "CreateTexture2D" => Some(("ID3D11Texture2D", 44)),
            "CreateTexture3D" => Some(("ID3D11Texture3D", 36)),
            "CreateQuery" => Some(("ID3D11Query", 8)),
            "CreatePredicate" => Some(("ID3D11Predicate", 8)),
            "CreateSamplerState" => Some(("ID3D11SamplerState", 52)),
            "CreateRasterizerState" => Some(("ID3D11RasterizerState1", 40)),
            "CreateRasterizerState1" => Some(("ID3D11RasterizerState1", 44)),
            "CreateDepthStencilState" => Some(("ID3D11DepthStencilState", 52)),
            "CreateBlendState" => Some(("ID3D11BlendState1", 264)),
            "CreateBlendState1" => Some(("ID3D11BlendState1", 328)),
            _ => None,
        };
        if let Some((child_face, len)) = child {
            let resource = matches!(
                method,
                "CreateBuffer" | "CreateTexture1D" | "CreateTexture2D" | "CreateTexture3D"
            );
            let out = if resource { a[3] } else { a[2] };
            if out != 0 && m.write(out, &[0; 8]).is_err() {
                return Ok(INVALID);
            }
            let mut desc = vec![0u8; len];
            if a[1] == 0 || m.read(a[1], &mut desc).is_err() {
                return Ok(INVALID);
            }
            if method == "CreateTexture2D"
                && self
                    .caller
                    .as_deref()
                    .is_some_and(|caller| caller.to_ascii_lowercase().contains("mfplat"))
            {
                // Media Foundation hands its output surfaces to players that import them
                // onto their own device through IDXGIResource::GetSharedHandle. Wine's
                // mfplat creates those textures without a shared flag, so the handle is
                // null and the frame never reaches the renderer.
                //
                // Only default-usage textures can be shared: D3D11 rejects
                // D3D11_RESOURCE_MISC_SHARED on staging (and other non-default) textures
                // with E_INVALIDARG, and mfplat creates those for CPU-side copies.
                const SHARED: u32 = 0x2;
                const SHARED_KEYEDMUTEX: u32 = 0x100;
                const SHARED_NTHANDLE: u32 = 0x800;
                const USAGE_DEFAULT: u32 = 0;
                let usage = u32::from_le_bytes(desc[28..32].try_into().unwrap());
                let misc = u32::from_le_bytes(desc[40..44].try_into().unwrap());
                if usage == USAGE_DEFAULT
                    && misc & (SHARED | SHARED_KEYEDMUTEX | SHARED_NTHANDLE) == 0
                {
                    desc[40..44].copy_from_slice(&(misc | SHARED).to_le_bytes());
                }
            }
            self.machine.cpu.write(p + 64, &desc).map_err(err)?;
            let mut args = vec![id, p + 64];
            let mut staged = None;
            if resource {
                if a[2] != 0 {
                    match self.stage_initial_data(m, method, &desc, a[2])? {
                        Ok((init_ptr, buf)) => {
                            args.push(init_ptr);
                            staged = Some(buf);
                        }
                        Err(hr) => return Ok(hr),
                    }
                } else {
                    args.push(0);
                }
            }
            args.push(if out == 0 { 0 } else { p });
            let hr = self.invoke(DEVICE, method, args)?;
            if let Some(buf) = staged {
                self.stage_free(buf);
            }
            if hr == 0 {
                self.publish(f, m, child_face, out, p)?;
            }
            return Ok(hr);
        }

        // Views: SRV, RTV, DSV, UAV.
        let view = match method {
            "CreateShaderResourceView" => Some(("ID3D11ShaderResourceView", 24usize)),
            "CreateRenderTargetView" => Some(("ID3D11RenderTargetView", 20)),
            "CreateDepthStencilView" => Some(("ID3D11DepthStencilView", 24)),
            "CreateUnorderedAccessView" => Some(("ID3D11UnorderedAccessView", 20)),
            _ => None,
        };
        if let Some((view_face, desc_len)) = view {
            let out = a[3];
            if out != 0 && m.write(out, &[0; 8]).is_err() {
                return Ok(INVALID);
            }
            let Some(res_id) = self.handle(a[1]) else {
                return Ok(INVALID);
            };
            if res_id == 0 {
                return Ok(INVALID);
            }
            let desc32 = if a[2] != 0 {
                let mut desc = vec![0u8; desc_len];
                if m.read(a[2], &mut desc).is_err() {
                    return Ok(INVALID);
                }
                self.machine.cpu.write(p + 64, &desc).map_err(err)?;
                p + 64
            } else {
                0
            };
            let hr = self.invoke(
                DEVICE,
                method,
                vec![id, res_id, desc32, if out == 0 { 0 } else { p }],
            )?;
            if hr == 0 {
                self.publish(f, m, view_face, out, p)?;
            }
            return Ok(hr);
        }

        // Shaders.
        let shader = match method {
            "CreateVertexShader" => Some("ID3D11VertexShader"),
            "CreatePixelShader" => Some("ID3D11PixelShader"),
            "CreateGeometryShader" => Some("ID3D11GeometryShader"),
            "CreateHullShader" => Some("ID3D11HullShader"),
            "CreateDomainShader" => Some("ID3D11DomainShader"),
            "CreateComputeShader" => Some("ID3D11ComputeShader"),
            _ => None,
        };
        if let Some(shader_face) = shader {
            let out = a[4];
            if out != 0 && m.write(out, &[0; 8]).is_err() {
                return Ok(INVALID);
            }
            let len = a[2] as usize;
            if a[1] == 0 || len == 0 || len > 16 * 1024 * 1024 {
                return Ok(INVALID);
            }
            let Some(linkage) = self.handle(a[3]) else {
                return Ok(INVALID);
            };
            let mut bytecode = vec![0u8; len];
            if m.read(a[1], &mut bytecode).is_err() {
                return Ok(INVALID);
            }
            let staged = self.stage_alloc(&bytecode)?;
            let hr = self.invoke(
                DEVICE,
                method,
                vec![
                    id,
                    staged.addr,
                    len as u32,
                    linkage,
                    if out == 0 { 0 } else { p },
                ],
            )?;
            self.stage_free(staged);
            if hr == 0 {
                self.publish(f, m, shader_face, out, p)?;
            }
            return Ok(hr);
        }

        match method {
            "CreateInputLayout" => {
                let count = a[2] as u32;
                let bytecode_len = a[4] as usize;
                let out = a[5];
                if out != 0 && m.write(out, &[0; 8]).is_err() {
                    return Ok(INVALID);
                }
                if count > 32
                    || a[1] == 0
                    || a[3] == 0
                    || bytecode_len == 0
                    || bytecode_len > 16 * 1024 * 1024
                {
                    return Ok(INVALID);
                }
                let mut elem_buf = vec![0u8; count as usize * 28];
                let mut str_cursor = p + 64 + 32 * 28;
                for i in 0..count as usize {
                    let mut raw64 = [0u8; 32];
                    if m.read(a[1] + (i as u64) * 32, &mut raw64).is_err() {
                        return Ok(INVALID);
                    }
                    let name_ptr64 = u64::from_le_bytes(raw64[0..8].try_into().unwrap());
                    let mut name_bytes = Vec::new();
                    for off in 0..256u64 {
                        let mut b = [0u8; 1];
                        if m.read(name_ptr64 + off, &mut b).is_err() {
                            return Ok(INVALID);
                        }
                        name_bytes.push(b[0]);
                        if b[0] == 0 {
                            break;
                        }
                    }
                    if name_bytes.last() != Some(&0) {
                        return Ok(INVALID);
                    }
                    self.machine
                        .cpu
                        .write(str_cursor, &name_bytes)
                        .map_err(err)?;
                    let dst = &mut elem_buf[i * 28..(i + 1) * 28];
                    dst[0..4].copy_from_slice(&str_cursor.to_le_bytes());
                    dst[4..28].copy_from_slice(&raw64[8..32]);
                    str_cursor += name_bytes.len() as u32;
                }
                self.machine.cpu.write(p + 64, &elem_buf).map_err(err)?;
                let mut bytecode = vec![0u8; bytecode_len];
                if m.read(a[3], &mut bytecode).is_err() {
                    return Ok(INVALID);
                }
                let staged = self.stage_alloc(&bytecode)?;
                let hr = self.invoke(
                    DEVICE,
                    method,
                    vec![
                        id,
                        p + 64,
                        count,
                        staged.addr,
                        bytecode_len as u32,
                        if out == 0 { 0 } else { p },
                    ],
                )?;
                self.stage_free(staged);
                if hr == 0 {
                    self.publish(f, m, "ID3D11InputLayout", out, p)?;
                }
                Ok(hr)
            }
            "GetImmediateContext" | "GetImmediateContext1" | "GetImmediateContext2" => {
                if a[1] == 0 || m.write(a[1], &[0; 8]).is_err() {
                    return Ok(INVALID);
                }
                let hr = self.invoke(DEVICE, method, vec![id, p])?;
                self.publish(f, m, CONTEXT, a[1], p)?;
                Ok(hr)
            }
            "CreateDeferredContext" | "CreateDeferredContext1" | "CreateDeferredContext2" => {
                if a[2] != 0 && m.write(a[2], &[0; 8]).is_err() {
                    return Ok(INVALID);
                }
                let hr = self.invoke(
                    DEVICE,
                    method,
                    vec![id, a[1] as u32, if a[2] == 0 { 0 } else { p }],
                )?;
                if hr == 0 {
                    self.publish(f, m, CONTEXT, a[2], p)?;
                }
                Ok(hr)
            }
            "CheckFormatSupport"
            | "CheckMultisampleQualityLevels"
            | "CheckMultisampleQualityLevels1"
            | "CheckFeatureSupport" => {
                let mut args = vec![id, a[1] as u32];
                let mut len = 4usize;
                let mut out = a[2];
                if method == "CheckMultisampleQualityLevels" {
                    args.push(a[2] as u32);
                    out = a[3];
                } else if method == "CheckMultisampleQualityLevels1" {
                    args.push(a[2] as u32);
                    args.push(a[3] as u32);
                    out = a[4];
                }
                args.push(p);
                if method == "CheckFeatureSupport" {
                    len = a[3] as u32 as usize;
                    if len > 4096 || out == 0 {
                        return Ok(INVALID);
                    }
                    let mut data = vec![0; len];
                    if m.read(out, &mut data).is_err() {
                        return Ok(INVALID);
                    }
                    self.machine.cpu.write(p, &data).map_err(err)?;
                    args.push(len as u32);
                }
                let hr = self.invoke(DEVICE, method, args)?;
                if hr == 0 && out != 0 {
                    self.copy_out(m, out, p, len)?;
                }
                Ok(hr)
            }
            "OpenSharedResource" | "OpenSharedResource1" => {
                if a[3] == 0 || m.write(a[3], &[0; 8]).is_err() {
                    return Ok(INVALID);
                }
                let mut iid = [0u8; 16];
                if a[2] == 0 || m.read(a[2], &mut iid).is_err() {
                    return Ok(INVALID);
                }
                self.machine.cpu.write(p + 16, &iid).map_err(err)?;
                let hr = self.invoke(DEVICE, method, vec![id, a[1] as u32, p + 16, p])?;
                if hr == 0 {
                    let out_id = self.machine.cpu.read_u32(p).map_err(err)?;
                    let res = self.resource_desc(out_id);
                    let out_face = iid_face(iid, "ID3D11Texture2D", res)
                        .unwrap_or_else(|| res.map_or("ID3D11Texture2D", resource_face));
                    self.publish_id(f, m, out_face, a[3], out_id)?;
                }
                Ok(hr)
            }
            "SetExceptionMode" => self.invoke(DEVICE, method, vec![id, a[1] as u32]),
            "GetFeatureLevel"
            | "GetCreationFlags"
            | "GetDeviceRemovedReason"
            | "GetExceptionMode" => self.invoke(DEVICE, method, vec![id]),
            _ => Ok(NOT_IMPL),
        }
    }

    fn call_context(
        &mut self,
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        id: u32,
        method: &str,
        a: &[u64; 12],
        xmm: &[u32; 4],
    ) -> Result<u64, String> {
        let p = self.scratch;

        // Per-stage shader bindings (VS, PS, GS, HS, DS, CS).
        if ["VS", "PS", "GS", "HS", "DS", "CS"]
            .iter()
            .any(|stage| method.starts_with(stage))
        {
            let mut args = vec![id];
            if method.ends_with("SetShader") {
                if a[3] as u32 != 0 {
                    return Ok(NOT_IMPL);
                }
                let Some(shader) = self.handle(a[1]) else {
                    return Ok(INVALID);
                };
                args.extend([shader, 0, 0]);
                return self.invoke(CONTEXT, method, args);
            }
            if method.ends_with("SetShaderResources")
                || method.ends_with("SetSamplers")
                || method.ends_with("SetConstantBuffers")
            {
                let n = a[2] as u32;
                if n > 128 {
                    return Ok(INVALID);
                }
                let arr32 = if a[3] != 0 && n > 0 {
                    for i in 0..n {
                        let Some(ptr) = a[3].checked_add(u64::from(i) * 8) else {
                            return Ok(INVALID);
                        };
                        let Some(value) = self.handle(read_u64(m, ptr)?) else {
                            return Ok(INVALID);
                        };
                        self.machine.cpu.write_u32(p + 4 * i, value).map_err(err)?;
                    }
                    p
                } else {
                    0
                };
                args.extend([a[1] as u32, n, arr32]);
                return self.invoke(CONTEXT, method, args);
            }
            if method.ends_with("SetConstantBuffers1") {
                let n = a[2] as u32;
                if n > 16 {
                    return Ok(INVALID);
                }
                let arr32 = if a[3] != 0 && n > 0 {
                    for i in 0..n {
                        let Some(ptr) = a[3].checked_add(u64::from(i) * 8) else {
                            return Ok(INVALID);
                        };
                        let Some(value) = self.handle(read_u64(m, ptr)?) else {
                            return Ok(INVALID);
                        };
                        self.machine.cpu.write_u32(p + 4 * i, value).map_err(err)?;
                    }
                    p
                } else {
                    0
                };
                let first32 = if a[4] != 0 && n > 0 {
                    let mut buf = vec![0u8; n as usize * 4];
                    if m.read(a[4], &mut buf).is_err() {
                        return Ok(INVALID);
                    }
                    self.machine.cpu.write(p + 64, &buf).map_err(err)?;
                    p + 64
                } else {
                    0
                };
                let count32 = if a[5] != 0 && n > 0 {
                    let mut buf = vec![0u8; n as usize * 4];
                    if m.read(a[5], &mut buf).is_err() {
                        return Ok(INVALID);
                    }
                    self.machine.cpu.write(p + 128, &buf).map_err(err)?;
                    p + 128
                } else {
                    0
                };
                args.extend([a[1] as u32, n, arr32, first32, count32]);
                return self.invoke(CONTEXT, method, args);
            }
            if method == "CSSetUnorderedAccessViews" {
                let n = a[2] as u32;
                if n > 64 {
                    return Ok(INVALID);
                }
                let arr32 = if a[3] != 0 && n > 0 {
                    for i in 0..n {
                        let Some(ptr) = a[3].checked_add(u64::from(i) * 8) else {
                            return Ok(INVALID);
                        };
                        let Some(value) = self.handle(read_u64(m, ptr)?) else {
                            return Ok(INVALID);
                        };
                        self.machine.cpu.write_u32(p + 4 * i, value).map_err(err)?;
                    }
                    p
                } else {
                    0
                };
                let init32 = if a[4] != 0 && n > 0 {
                    let mut buf = vec![0u8; n as usize * 4];
                    if m.read(a[4], &mut buf).is_err() {
                        return Ok(INVALID);
                    }
                    self.machine.cpu.write(p + 256, &buf).map_err(err)?;
                    p + 256
                } else {
                    0
                };
                args.extend([a[1] as u32, n, arr32, init32]);
                return self.invoke(CONTEXT, method, args);
            }
            return Ok(NOT_IMPL);
        }

        match method {
            "Map" => self.map_resource(m, id, a),
            "Unmap" => self.unmap_resource(m, id, a),
            "UpdateSubresource" | "UpdateSubresource1" => self.update_subresource(m, id, method, a),
            "IASetInputLayout" => {
                let Some(layout) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, layout])
            }
            "IASetPrimitiveTopology" => self.invoke(CONTEXT, method, vec![id, a[1] as u32]),
            "IASetIndexBuffer" => {
                let Some(buf) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, buf, a[2] as u32, a[3] as u32])
            }
            "IASetVertexBuffers" => {
                let n = a[2] as u32;
                if n > 32 {
                    return Ok(0);
                }
                let bufs32 = if a[3] != 0 && n > 0 {
                    for i in 0..n {
                        let Some(ptr) = a[3].checked_add(u64::from(i) * 8) else {
                            return Ok(0);
                        };
                        let Some(val) = self.handle(read_u64(m, ptr)?) else {
                            return Ok(0);
                        };
                        self.machine.cpu.write_u32(p + 4 * i, val).map_err(err)?;
                    }
                    p
                } else {
                    0
                };
                let strides32 = if a[4] != 0 && n > 0 {
                    let mut buf = vec![0u8; n as usize * 4];
                    if m.read(a[4], &mut buf).is_err() {
                        return Ok(0);
                    }
                    self.machine.cpu.write(p + 128, &buf).map_err(err)?;
                    p + 128
                } else {
                    0
                };
                let offsets32 = if a[5] != 0 && n > 0 {
                    let mut buf = vec![0u8; n as usize * 4];
                    if m.read(a[5], &mut buf).is_err() {
                        return Ok(0);
                    }
                    self.machine.cpu.write(p + 256, &buf).map_err(err)?;
                    p + 256
                } else {
                    0
                };
                self.invoke(
                    CONTEXT,
                    method,
                    vec![id, a[1] as u32, n, bufs32, strides32, offsets32],
                )
            }
            "RSSetState" => {
                let Some(state) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, state])
            }
            "RSSetViewports" => {
                let n = a[1] as u32;
                if n > 16 {
                    return Ok(0);
                }
                let arr32 = if a[2] != 0 && n > 0 {
                    let mut buf = vec![0u8; n as usize * 24];
                    if m.read(a[2], &mut buf).is_err() {
                        return Ok(0);
                    }
                    self.machine.cpu.write(p, &buf).map_err(err)?;
                    p
                } else {
                    0
                };
                self.invoke(CONTEXT, method, vec![id, n, arr32])
            }
            "RSSetScissorRects" => {
                let n = a[1] as u32;
                if n > 16 {
                    return Ok(0);
                }
                let arr32 = if a[2] != 0 && n > 0 {
                    let mut buf = vec![0u8; n as usize * 16];
                    if m.read(a[2], &mut buf).is_err() {
                        return Ok(0);
                    }
                    self.machine.cpu.write(p, &buf).map_err(err)?;
                    p
                } else {
                    0
                };
                self.invoke(CONTEXT, method, vec![id, n, arr32])
            }
            "OMSetRenderTargets" => {
                let n = a[1] as u32;
                if n > 8 {
                    return Ok(0);
                }
                let rtvs32 = if a[2] != 0 && n > 0 {
                    for i in 0..n {
                        let Some(ptr) = a[2].checked_add(u64::from(i) * 8) else {
                            return Ok(0);
                        };
                        let Some(val) = self.handle(read_u64(m, ptr)?) else {
                            return Ok(0);
                        };
                        self.machine.cpu.write_u32(p + 4 * i, val).map_err(err)?;
                    }
                    p
                } else {
                    0
                };
                let Some(dsv) = self.handle(a[3]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, n, rtvs32, dsv])
            }
            "OMSetRenderTargetsAndUnorderedAccessViews" => {
                let num_rtv = a[1] as u32;
                let rtvs32 = if a[2] != 0 && num_rtv > 0 && num_rtv <= 8 {
                    for i in 0..num_rtv {
                        let Some(ptr) = a[2].checked_add(u64::from(i) * 8) else {
                            return Ok(0);
                        };
                        let Some(val) = self.handle(read_u64(m, ptr)?) else {
                            return Ok(0);
                        };
                        self.machine.cpu.write_u32(p + 4 * i, val).map_err(err)?;
                    }
                    p
                } else {
                    0
                };
                let Some(dsv) = self.handle(a[3]) else {
                    return Ok(0);
                };
                let uav_start = a[4] as u32;
                let num_uav = a[5] as u32;
                let uavs32 = if a[6] != 0 && num_uav > 0 && num_uav <= 8 {
                    for i in 0..num_uav {
                        let Some(ptr) = a[6].checked_add(u64::from(i) * 8) else {
                            return Ok(0);
                        };
                        let Some(val) = self.handle(read_u64(m, ptr)?) else {
                            return Ok(0);
                        };
                        self.machine
                            .cpu
                            .write_u32(p + 64 + 4 * i, val)
                            .map_err(err)?;
                    }
                    p + 64
                } else {
                    0
                };
                let counts32 = if a[7] != 0 && num_uav > 0 && num_uav <= 8 {
                    let mut buf = vec![0u8; num_uav as usize * 4];
                    if m.read(a[7], &mut buf).is_err() {
                        return Ok(0);
                    }
                    self.machine.cpu.write(p + 128, &buf).map_err(err)?;
                    p + 128
                } else {
                    0
                };
                self.invoke(
                    CONTEXT,
                    method,
                    vec![
                        id, num_rtv, rtvs32, dsv, uav_start, num_uav, uavs32, counts32,
                    ],
                )
            }
            "OMSetBlendState" => {
                let Some(state) = self.handle(a[1]) else {
                    return Ok(0);
                };
                let factor32 = if a[2] != 0 {
                    let mut buf = [0u8; 16];
                    if m.read(a[2], &mut buf).is_err() {
                        return Ok(0);
                    }
                    self.machine.cpu.write(p, &buf).map_err(err)?;
                    p
                } else {
                    0
                };
                self.invoke(CONTEXT, method, vec![id, state, factor32, a[3] as u32])
            }
            "OMSetDepthStencilState" => {
                let Some(state) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, state, a[2] as u32])
            }
            "ClearRenderTargetView" => {
                let Some(rtv) = self.handle(a[1]) else {
                    return Ok(0);
                };
                let mut color = [0u8; 16];
                if a[2] == 0 || m.read(a[2], &mut color).is_err() {
                    return Ok(0);
                }
                self.machine.cpu.write(p, &color).map_err(err)?;
                self.invoke(CONTEXT, method, vec![id, rtv, p])
            }
            "ClearDepthStencilView" => {
                let Some(dsv) = self.handle(a[1]) else {
                    return Ok(0);
                };
                // On Microsoft x64 ABI, argument #3 (`Depth: f32`) is passed in XMM3.
                self.invoke(
                    CONTEXT,
                    method,
                    vec![id, dsv, a[2] as u32, xmm[3], a[4] as u32],
                )
            }
            "ClearUnorderedAccessViewUint" | "ClearUnorderedAccessViewFloat" => {
                let Some(uav) = self.handle(a[1]) else {
                    return Ok(0);
                };
                let mut vals = [0u8; 16];
                if a[2] == 0 || m.read(a[2], &mut vals).is_err() {
                    return Ok(0);
                }
                self.machine.cpu.write(p, &vals).map_err(err)?;
                self.invoke(CONTEXT, method, vec![id, uav, p])
            }
            "Draw" => self.invoke(CONTEXT, method, vec![id, a[1] as u32, a[2] as u32]),
            "DrawIndexed" => self.invoke(
                CONTEXT,
                method,
                vec![id, a[1] as u32, a[2] as u32, a[3] as u32],
            ),
            "DrawInstanced" => self.invoke(
                CONTEXT,
                method,
                vec![id, a[1] as u32, a[2] as u32, a[3] as u32, a[4] as u32],
            ),
            "DrawIndexedInstanced" => self.invoke(
                CONTEXT,
                method,
                vec![
                    id,
                    a[1] as u32,
                    a[2] as u32,
                    a[3] as u32,
                    a[4] as u32,
                    a[5] as u32,
                ],
            ),
            "DrawAuto" => self.invoke(CONTEXT, method, vec![id]),
            "DrawInstancedIndirect" | "DrawIndexedInstancedIndirect" | "DispatchIndirect" => {
                let Some(buf) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, buf, a[2] as u32])
            }
            "Dispatch" => self.invoke(
                CONTEXT,
                method,
                vec![id, a[1] as u32, a[2] as u32, a[3] as u32],
            ),
            "CopyResource" => {
                let (Some(dst), Some(src)) = (self.handle(a[1]), self.handle(a[2])) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, dst, src])
            }
            "CopySubresourceRegion" | "CopySubresourceRegion1" => {
                let (Some(dst), Some(src)) = (self.handle(a[1]), self.handle(a[6])) else {
                    return Ok(0);
                };
                let box32 = if a[8] != 0 {
                    let mut raw_box = [0u8; 24];
                    if m.read(a[8], &mut raw_box).is_err() {
                        return Ok(0);
                    }
                    self.machine.cpu.write(p, &raw_box).map_err(err)?;
                    p
                } else {
                    0
                };
                let mut args = vec![
                    id,
                    dst,
                    a[2] as u32,
                    a[3] as u32,
                    a[4] as u32,
                    a[5] as u32,
                    src,
                    a[7] as u32,
                    box32,
                ];
                if method == "CopySubresourceRegion1" {
                    args.push(a[9] as u32);
                }
                self.invoke(CONTEXT, method, args)
            }
            "ResolveSubresource" => {
                let (Some(dst), Some(src)) = (self.handle(a[1]), self.handle(a[3])) else {
                    return Ok(0);
                };
                self.invoke(
                    CONTEXT,
                    method,
                    vec![id, dst, a[2] as u32, src, a[4] as u32, a[5] as u32],
                )
            }
            "GenerateMips" => {
                let Some(srv) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, srv])
            }
            "SetResourceMinLOD" => {
                let Some(res) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, res, xmm[2]])
            }
            "GetResourceMinLOD" => {
                let Some(res) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, res])
            }
            "Begin" | "End" => {
                let Some(q) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, q])
            }
            "GetData" => {
                let Some(q) = self.handle(a[1]) else {
                    return Ok(INVALID);
                };
                let size = a[3] as u32;
                if size > 4096 {
                    return Ok(INVALID);
                }
                let out32 = if a[2] != 0 && size > 0 { p } else { 0 };
                let hr = self.invoke(CONTEXT, method, vec![id, q, out32, size, a[4] as u32])?;
                if hr == 0 && a[2] != 0 && size > 0 {
                    self.copy_out(m, a[2], p, size as usize)?;
                }
                Ok(hr)
            }
            "SetPredication" => {
                let Some(pred) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, pred, a[2] as u32])
            }
            "DiscardResource" | "DiscardView" => {
                let Some(obj) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, obj])
            }
            "FinishCommandList" => {
                if a[2] != 0 && m.write(a[2], &[0; 8]).is_err() {
                    return Ok(INVALID);
                }
                let hr = self.invoke(
                    CONTEXT,
                    method,
                    vec![id, a[1] as u32, if a[2] == 0 { 0 } else { p }],
                )?;
                if hr == 0 {
                    self.publish(f, m, "ID3D11CommandList", a[2], p)?;
                }
                Ok(hr)
            }
            "ExecuteCommandList" => {
                let Some(list) = self.handle(a[1]) else {
                    return Ok(0);
                };
                self.invoke(CONTEXT, method, vec![id, list, a[2] as u32])
            }
            "GetDevice" => {
                if a[1] == 0 || m.write(a[1], &[0; 8]).is_err() {
                    return Ok(INVALID);
                }
                let hr = self.invoke(CONTEXT, method, vec![id, p])?;
                self.publish(f, m, DEVICE, a[1], p)?;
                Ok(hr)
            }
            "ClearState"
            | "Flush"
            | "GetType"
            | "GetContextFlags"
            | "IsAnnotationEnabled"
            | "EndEvent" => self.invoke(CONTEXT, method, vec![id]),
            "SetMarkerInt" | "BeginEventInt" => Ok(0),
            _ => Ok(NOT_IMPL),
        }
    }

    fn call_swap_chain(
        &mut self,
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        id: u32,
        method: &str,
        a: &[u64; 12],
    ) -> Result<u64, String> {
        let p = self.scratch;
        let hwnd64 = self.swap_hwnds.get(&id).copied().unwrap_or(0);
        match method {
            "GetBuffer" => {
                if a[2] == 0 || a[3] == 0 || m.write(a[3], &[0; 8]).is_err() {
                    return Ok(POINTER);
                }
                let mut iid = [0u8; 16];
                if m.read(a[2], &mut iid).is_err() {
                    return Ok(POINTER);
                }
                let Some(face) = iid_face(iid, "ID3D11Texture2D", None) else {
                    return Ok(NO_INTERFACE);
                };
                self.machine.cpu.write(p + 16, &iid).map_err(err)?;
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, a[1] as u32, p + 16, p])?;
                if hr == 0 {
                    self.publish(f, m, face, a[3], p)?;
                }
                Ok(hr)
            }
            "Present" | "Present1" => {
                if hwnd64 != 0 {
                    let _ = self.sync_window(f, hwnd64);
                }
                let outcome = if method == "Present" {
                    self.invoke_yielding(SWAP_CHAIN, method, vec![id, a[1] as u32, a[2] as u32])?
                } else {
                    if a[3] == 0 {
                        return Ok(POINTER);
                    }
                    let mut raw64 = [0u8; 32];
                    if m.read(a[3], &mut raw64).is_err() {
                        return Ok(INVALID);
                    }
                    // Present1 only validates the parameters struct; pass zeroed dirty/scroll pointers.
                    let mut raw32 = [0u8; 16];
                    raw32[0..4].copy_from_slice(&raw64[0..4]);
                    self.machine.cpu.write(p + 64, &raw32).map_err(err)?;
                    self.invoke_yielding(
                        SWAP_CHAIN,
                        method,
                        vec![id, a[1] as u32, a[2] as u32, p + 64],
                    )?
                };
                let hr = match outcome {
                    ModernOutcome::Return(hr) => hr,
                    ModernOutcome::YieldUntil(until) => {
                        self.yield_until = Some(until);
                        return Ok(0);
                    }
                };
                if hr == 0 && (a[2] as u32 & 1) == 0 {
                    if f.native_present {
                        if let Some((width, height)) = d3d11::present_extent(&self.machine.ext) {
                            f.presented += 1;
                            f.presented_native = f.presented;
                            if hwnd64 != 0 {
                                f.presented_window = hwnd64;
                            }
                            f.store.presenter.width = width;
                            f.store.presenter.height = height;
                            f.store.presenter.frames = f.presented;
                            f.store.presenter.bgra.clear();
                        }
                    } else if let Some((width, height, bgra)) =
                        d3d11::readback_present(&mut self.machine.ext)?
                    {
                        f.presented += 1;
                        if hwnd64 != 0 {
                            f.presented_window = hwnd64;
                        }
                        f.store.presenter = Snapshot {
                            width,
                            height,
                            bgra,
                            frames: f.presented,
                            ..Default::default()
                        };
                    }
                }
                Ok(hr)
            }
            "ResizeBuffers" => {
                if hwnd64 != 0 {
                    let _ = self.sync_window(f, hwnd64);
                }
                self.invoke(
                    SWAP_CHAIN,
                    method,
                    vec![
                        id,
                        a[1] as u32,
                        a[2] as u32,
                        a[3] as u32,
                        a[4] as u32,
                        a[5] as u32,
                    ],
                )
            }
            "ResizeTarget" => {
                let mut mode = [0u8; 28];
                if a[1] == 0 || m.read(a[1], &mut mode).is_err() {
                    return Ok(INVALID);
                }
                if !f.windows.contains_key(&hwnd64) {
                    return Ok(INVALID);
                }
                let hwnd32 = self.sync_window(f, hwnd64);
                self.machine.cpu.write(p, &mode).map_err(err)?;
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, p])?;
                if hr == 0 {
                    // The DXGI callback only has access to the bridge's window table.
                    // Apply the accepted client size to USER before the next input event.
                    let [w, h] = self.machine.ext.get::<Win64Windows>().sizes[&hwnd32];
                    f.resize_window_client(m, hwnd64, w, h)?;
                }
                Ok(hr)
            }
            "GetDesc" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, p])?;
                if hr == 0 {
                    let mut desc32 = [0u8; 60];
                    self.machine.cpu.read(p, &mut desc32).map_err(err)?;
                    let mut desc64 = [0u8; 72];
                    desc64[0..44].copy_from_slice(&desc32[0..44]);
                    desc64[48..56].copy_from_slice(&hwnd64.to_le_bytes());
                    desc64[56..68].copy_from_slice(&desc32[48..60]);
                    m.write(a[1], &desc64).map_err(|e| format!("{e:?}"))?;
                }
                Ok(hr)
            }
            "GetDesc1" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, p])?;
                if hr == 0 {
                    self.copy_out(m, a[1], p, 48)?;
                }
                Ok(hr)
            }
            "GetFullscreenDesc" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, p])?;
                if hr == 0 {
                    self.copy_out(m, a[1], p, 20)?;
                }
                Ok(hr)
            }
            "GetHwnd" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                write_u64(m, a[1], hwnd64)?;
                Ok(0)
            }
            "SetFullscreenState" => self.invoke(SWAP_CHAIN, method, vec![id, a[1] as u32, 0]),
            "GetFullscreenState" => {
                let fs_out = if a[1] != 0 { p } else { 0 };
                let out_ptr = if a[2] != 0 { p + 4 } else { 0 };
                if a[2] != 0 && m.write(a[2], &[0; 8]).is_err() {
                    return Ok(POINTER);
                }
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, fs_out, out_ptr])?;
                if hr == 0 && a[1] != 0 {
                    self.copy_out(m, a[1], p, 4)?;
                }
                Ok(hr)
            }
            "GetContainingOutput" => f.default_output(m, a[1]),
            "GetParent" => f.default_factory(m, a[1], a[2]),
            "GetDevice" => {
                if a[1] == 0 || a[2] == 0 || m.write(a[2], &[0; 8]).is_err() {
                    return Ok(POINTER);
                }
                let mut iid = [0u8; 16];
                if m.read(a[1], &mut iid).is_err() {
                    return Ok(POINTER);
                }
                let Some(next) = iid_face(iid, DEVICE, None) else {
                    return Ok(NO_INTERFACE);
                };
                self.machine.cpu.write(p + 16, &iid).map_err(err)?;
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, p + 16, p])?;
                if hr == 0 {
                    self.publish(f, m, next, a[2], p)?;
                }
                Ok(hr)
            }
            "GetFrameStatistics" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, p])?;
                if hr == 0 {
                    self.copy_out(m, a[1], p, 32)?;
                }
                Ok(hr)
            }
            "GetLastPresentCount" | "GetMaximumFrameLatency" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, p])?;
                if hr == 0 {
                    self.copy_out(m, a[1], p, 4)?;
                }
                Ok(hr)
            }
            "SetMaximumFrameLatency" | "SetRotation" => {
                self.invoke(SWAP_CHAIN, method, vec![id, a[1] as u32])
            }
            "SetBackgroundColor" => {
                let mut rgba = [0u8; 16];
                if a[1] == 0 || m.read(a[1], &mut rgba).is_err() {
                    return Ok(INVALID);
                }
                self.machine.cpu.write(p, &rgba).map_err(err)?;
                self.invoke(SWAP_CHAIN, method, vec![id, p])
            }
            "GetBackgroundColor" => {
                if a[1] == 0 {
                    return Ok(POINTER);
                }
                let hr = self.invoke(SWAP_CHAIN, method, vec![id, p])?;
                if hr == 0 {
                    self.copy_out(m, a[1], p, 16)?;
                }
                Ok(hr)
            }
            "IsTemporaryMonoSupported" => Ok(0),
            _ => Ok(NOT_IMPL),
        }
    }

    pub(super) fn readback_present(&mut self) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        d3d11::readback_present(&mut self.machine.ext)
    }

    fn handle(&self, ptr: u64) -> Option<u32> {
        if ptr == 0 {
            Some(0)
        } else {
            self.objects.get(&ptr).map(|x| x.1)
        }
    }

    fn copy_out(
        &self,
        m: &mut GuestAddressSpace,
        out: u64,
        p: u32,
        len: usize,
    ) -> Result<(), String> {
        let mut data = vec![0; len];
        self.machine.cpu.read(p, &mut data).map_err(err)?;
        m.write(out, &data).map_err(|e| format!("{e:?}"))
    }
}

impl Fronts {
    fn take_or_init_modern(&mut self) -> Result<Box<Runtime>, u64> {
        match self.modern.take() {
            Some(runtime) => Ok(runtime),
            None => match Runtime::new() {
                Ok(rt) => Ok(Box::new(rt)),
                Err(_) => Err(UNSUPPORTED),
            },
        }
    }

    pub(in crate::win64) fn set_modern_wait_bounds(
        &mut self,
        deadline: Option<std::time::Instant>,
        closed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) {
        self.modern_wait_deadline = deadline;
        self.modern_host_closed = closed;
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::win64) fn modern_call(
        &mut self,
        m: &mut GuestAddressSpace,
        face: &str,
        method: &str,
        a: &[u64; 12],
        xmm: &[u32; 4],
        caller: Option<&str>,
    ) -> Result<u64, String> {
        let mut runtime = match self.take_or_init_modern() {
            Ok(rt) => rt,
            Err(hr) => return Ok(hr),
        };
        runtime.caller = caller.map(str::to_string);
        runtime.wait_deadline = self.modern_wait_deadline;
        runtime.host_closed = self.modern_host_closed.clone();
        runtime.allow_yield = false;
        runtime.yield_until = None;
        let result = runtime.call(self, m, face, method, a, xmm);
        self.modern = Some(runtime);
        result
    }

    pub(in crate::win64) fn modern_call_cooperative(
        &mut self,
        m: &mut GuestAddressSpace,
        face: &str,
        method: &str,
        a: &[u64; 12],
        xmm: &[u32; 4],
        caller: Option<&str>,
    ) -> Result<ModernOutcome, String> {
        let mut runtime = match self.take_or_init_modern() {
            Ok(rt) => rt,
            Err(hr) => return Ok(ModernOutcome::Return(hr)),
        };
        runtime.caller = caller.map(str::to_string);
        runtime.wait_deadline = self.modern_wait_deadline;
        runtime.host_closed = self.modern_host_closed.clone();
        runtime.allow_yield = true;
        runtime.yield_until = None;
        let result = runtime.call(self, m, face, method, a, xmm);
        let yield_until = runtime.yield_until.take();
        runtime.allow_yield = false;
        self.modern = Some(runtime);
        match (result, yield_until) {
            (Ok(_), Some(until)) => Ok(ModernOutcome::YieldUntil(until)),
            (Ok(hr), None) => Ok(ModernOutcome::Return(hr)),
            (Err(e), _) => Err(e),
        }
    }

    pub(super) fn modern_create_swap_chain(
        &mut self,
        m: &mut GuestAddressSpace,
        method: &str,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let mut runtime = match self.take_or_init_modern() {
            Ok(rt) => rt,
            Err(hr) => return Ok(hr),
        };
        let result = runtime.create_swap_chain(self, m, method, a);
        self.modern = Some(runtime);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win64::wine_fronts::tests::{args, fronts_with_memory};
    use adv_cpu::amd64::Permissions;

    fn call_slot(
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        object: u64,
        slot: u64,
        rest: &[u64],
    ) -> u64 {
        let vtable = read_u64(m, object).unwrap();
        let thunk_va = read_u64(m, vtable + slot * 8).unwrap();
        let call = f
            .thunks
            .iter()
            .find_map(|(&c, &va)| (va == thunk_va).then_some(c))
            .expect("thunk for COM slot");
        match call {
            FrontCall::Modern(face, method) => {
                let mut full = [0u64; 12];
                full[0] = object;
                full[1..1 + rest.len()].copy_from_slice(rest);
                f.modern_call(m, face, method, &full, &[0; 4], None)
                    .unwrap()
            }
            FrontCall::Dxgi(method) => {
                let mut a = [0u64; 8];
                a[0] = object;
                a[1..1 + rest.len()].copy_from_slice(rest);
                f.dxgi_call(m, method, &a).unwrap()
            }
            other => panic!("unexpected call {other:?}"),
        }
    }

    fn slot_index(face: &str, method: &str) -> u64 {
        signature::lookup_com(face, method)
            .unwrap()
            .com_slot
            .unwrap() as u64
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn d3d11_initial_texture_view_map_update_and_swap_chain_present_round_trip() {
        round_trip(GuestAddressSpace::new(8192));
        round_trip(GuestAddressSpace::new_windowed(8192));
    }

    fn round_trip(memory: GuestAddressSpace) {
        let (mut m, mut f) = fronts_with_memory(memory);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        m.map_zeroed(0x2_0000, PAGE * 4, rw).unwrap();
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 16, 12]))
            .unwrap();

        // Create D3D11 device + immediate context.
        let mut dev_args = [0u64; 12];
        dev_args[1] = 1; // D3D_DRIVER_TYPE_HARDWARE
        dev_args[6] = 7; // D3D11_SDK_VERSION
        dev_args[7] = 0x2_0000; // ppDevice
        dev_args[8] = 0x2_0008; // pFeatureLevel
        dev_args[9] = 0x2_0010; // ppImmediateContext
        assert_eq!(
            f.modern_call(&mut m, "", "D3D11CreateDevice", &dev_args, &[0; 4], None)
                .unwrap(),
            0
        );
        let device = read_u64(&m, 0x2_0000).unwrap();
        let context = read_u64(&m, 0x2_0010).unwrap();
        assert_ne!(device, 0);
        assert_ne!(context, 0);

        // CreateTexture2D with pInitialData (2x2 RGBA8 texture, padded row pitch 16).
        let tex_desc = 0x2_0100;
        let tex_words: [u32; 11] = [2, 2, 1, 1, 28, 1, 0, 0, 8, 0, 0]; // Default, SHADER_RESOURCE
        for (i, w) in tex_words.into_iter().enumerate() {
            m.write(tex_desc + i as u64 * 4, &w.to_le_bytes()).unwrap();
        }
        let tex_pixels = 0x2_0200;
        m.write(tex_pixels, &[10, 20, 30, 40, 50, 60, 70, 80])
            .unwrap();
        m.write(tex_pixels + 16, &[90, 100, 110, 120, 130, 140, 150, 160])
            .unwrap();
        let init_data = 0x2_0180;
        write_u64(&mut m, init_data, tex_pixels).unwrap();
        m.write(init_data + 8, &16u32.to_le_bytes()).unwrap();
        m.write(init_data + 12, &32u32.to_le_bytes()).unwrap();
        let tex_out = 0x2_01a0;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                device,
                slot_index(DEVICE, "CreateTexture2D"),
                &[tex_desc, init_data, tex_out],
            ),
            0
        );
        let tex = read_u64(&m, tex_out).unwrap();
        assert_ne!(tex, 0);

        // CreateShaderResourceView (with NULL desc).
        let srv_out = 0x2_01a8;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                device,
                slot_index(DEVICE, "CreateShaderResourceView"),
                &[tex, 0, srv_out],
            ),
            0
        );
        let srv = read_u64(&m, srv_out).unwrap();
        assert_ne!(srv, 0);

        // Create dynamic buffer, Map(WRITE_DISCARD), write bytes, Unmap.
        let buf_desc = 0x2_0300;
        let buf_words: [u32; 6] = [64, 2, 1, 0x10000, 0, 0]; // 64B, Dynamic, VERTEX_BUFFER, CPU_WRITE
        for (i, w) in buf_words.into_iter().enumerate() {
            m.write(buf_desc + i as u64 * 4, &w.to_le_bytes()).unwrap();
        }
        let buf_out = 0x2_0340;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                device,
                slot_index(DEVICE, "CreateBuffer"),
                &[buf_desc, 0, buf_out],
            ),
            0
        );
        let buf = read_u64(&m, buf_out).unwrap();
        let mapped_out = 0x2_0360;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Map"),
                &[buf, 0, 4, 0, mapped_out],
            ),
            0
        );
        let mapped_ptr = read_u64(&m, mapped_out).unwrap();
        assert_ne!(mapped_ptr, 0);
        m.write(mapped_ptr, &[0xabu8; 64]).unwrap();
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Unmap"),
                &[buf, 0],
            ),
            0
        );

        // Poison the inactive mirror. WRITE_NO_OVERWRITE must reload the
        // bytes that Unmap sent to the device, even without a native window.
        m.write(mapped_ptr, &[0; 64]).unwrap();
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Map"),
                &[buf, 0, 5, 0, mapped_out],
            ),
            0
        );
        let ptr = read_u64(&m, mapped_out).unwrap();
        assert_eq!(ptr, mapped_ptr);
        let mut bytes = [0; 64];
        m.read(ptr, &mut bytes).unwrap();
        assert_eq!(bytes, [0xab; 64]);
        let direct = m.native_window().0 != 0;
        assert_eq!(m.window_bytes(ptr, 64).is_some(), direct);
        assert_eq!(f.modern.as_ref().unwrap().copy_buf.is_empty(), direct);
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Unmap"),
                &[buf, 0],
            ),
            0
        );

        // UpdateSubresource on the default texture.
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "UpdateSubresource"),
                &[tex, 0, 0, tex_pixels, 16, 32],
            ),
            0
        );

        // Create DXGI factory -> CreateSwapChain -> GetBuffer -> RTV -> Clear -> Present.
        let iid_factory = 0x2_0400;
        m.write(iid_factory, &IID_IDXGIFACTORY1).unwrap();
        let factory_out = 0x2_0420;
        assert_eq!(
            f.dxgi_call(
                &mut m,
                "CreateDXGIFactory1",
                &args(&[iid_factory, factory_out]),
            )
            .unwrap(),
            0
        );
        let factory = read_u64(&m, factory_out).unwrap();
        let sc_desc = 0x2_0500;
        m.write(sc_desc, &16u32.to_le_bytes()).unwrap(); // Width
        m.write(sc_desc + 4, &12u32.to_le_bytes()).unwrap(); // Height
        m.write(sc_desc + 8, &60u32.to_le_bytes()).unwrap(); // Refresh.Num
        m.write(sc_desc + 12, &1u32.to_le_bytes()).unwrap(); // Refresh.Den
        m.write(sc_desc + 16, &87u32.to_le_bytes()).unwrap(); // DXGI_FORMAT_B8G8R8A8_UNORM
        m.write(sc_desc + 28, &1u32.to_le_bytes()).unwrap(); // SampleDesc.Count
        m.write(sc_desc + 36, &32u32.to_le_bytes()).unwrap(); // DXGI_USAGE_RENDER_TARGET_OUTPUT
        m.write(sc_desc + 40, &1u32.to_le_bytes()).unwrap(); // BufferCount
        write_u64(&mut m, sc_desc + 48, hwnd).unwrap(); // OutputWindow (x64 offset 48)
        m.write(sc_desc + 56, &1u32.to_le_bytes()).unwrap(); // Windowed = TRUE
        let sc_out = 0x2_0580;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                factory,
                slot_index("IDXGIFactory7", "CreateSwapChain"),
                &[device, sc_desc, sc_out],
            ),
            0
        );
        let swap_chain = read_u64(&m, sc_out).unwrap();
        assert_ne!(swap_chain, 0);

        let iid_tex2d = 0x2_0600;
        m.write(iid_tex2d, &IID_ID3D11TEXTURE2D).unwrap();
        let bb_out = 0x2_0620;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                swap_chain,
                slot_index(SWAP_CHAIN, "GetBuffer"),
                &[0, iid_tex2d, bb_out],
            ),
            0
        );
        let backbuffer = read_u64(&m, bb_out).unwrap();
        let rtv_out = 0x2_0628;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                device,
                slot_index(DEVICE, "CreateRenderTargetView"),
                &[backbuffer, 0, rtv_out],
            ),
            0
        );
        let rtv = read_u64(&m, rtv_out).unwrap();
        let color = 0x2_0640;
        for (i, c) in [0.0f32, 1.0, 0.0, 1.0].into_iter().enumerate() {
            m.write(color + i as u64 * 4, &c.to_le_bytes()).unwrap();
        }
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "ClearRenderTargetView"),
                &[rtv, color],
            ),
            0
        );
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                swap_chain,
                slot_index(SWAP_CHAIN, "Present"),
                &[0, 0],
            ),
            0
        );
        assert_eq!(f.presented(), 1);
        let (w, h, pixels) = f.read_primary_bgra(&m).unwrap();
        assert_eq!((w, h), (16, 12));
        // Cleared to solid green (R=0, G=255, B=0, A=255) -> BGRA [0, 255, 0, 255].
        assert_eq!(&pixels[0..4], &[0, 255, 0, 255]);

        // With native GPU presentation enabled, Present skips per-frame readback
        // while keeping extent metadata current and allowing on-demand capture.
        f.set_native_present(true);
        for (i, c) in [1.0f32, 0.0, 0.0, 1.0].into_iter().enumerate() {
            m.write(color + i as u64 * 4, &c.to_le_bytes()).unwrap();
        }
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "ClearRenderTargetView"),
                &[rtv, color],
            ),
            0
        );
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                swap_chain,
                slot_index(SWAP_CHAIN, "Present"),
                &[0, 0],
            ),
            0
        );
        assert_eq!(f.presented(), 2);
        assert_eq!(f.presented_native(), 2);
        assert_eq!(
            (f.store.presenter.width, f.store.presenter.height),
            (16, 12)
        );
        assert!(f.store.presenter.bgra.is_empty());
        let (w, h, pixels) = f.readback_primary_bgra(&m).unwrap();
        assert_eq!((w, h), (16, 12));
        // Cleared to solid red (R=255, G=0, B=0, A=255) -> BGRA [0, 0, 255, 255].
        assert_eq!(&pixels[0..4], &[0, 0, 255, 255]);

        // The target client can differ from the retained 16x12 back buffer.
        let mode = 0x2_3000;
        m.write(mode, &[0; 28]).unwrap();
        m.write(mode, &32u32.to_le_bytes()).unwrap();
        m.write(mode + 4, &24u32.to_le_bytes()).unwrap();
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                swap_chain,
                slot_index(SWAP_CHAIN, "ResizeTarget"),
                &[mode]
            ),
            0
        );
        assert_eq!(f.windows[&hwnd].client_rect_screen(), (0, 0, 32, 24));
        f.inject_host_input(0x201, 1, 8 | (6 << 16));
        assert_eq!(f.user.cursor(), [16, 12]);
    }

    #[test]
    fn staging_map_skips_unchanged_mirror_copy_and_reloads_after_gpu_copy() {
        let (mut m, mut f) = fronts_with_memory(GuestAddressSpace::new_windowed(8192));
        m.map_zeroed(
            0x2_0000,
            16 * PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let mut dev_args = [0u64; 12];
        dev_args[1] = 1; // D3D_DRIVER_TYPE_HARDWARE
        dev_args[6] = 7; // D3D11_SDK_VERSION
        dev_args[7] = 0x2_0000; // ppDevice
        dev_args[8] = 0x2_0008; // pFeatureLevel
        dev_args[9] = 0x2_0010; // ppImmediateContext
        assert_eq!(
            f.modern_call(&mut m, "", "D3D11CreateDevice", &dev_args, &[0; 4], None)
                .unwrap(),
            0
        );
        let device = read_u64(&m, 0x2_0000).unwrap();
        let context = read_u64(&m, 0x2_0010).unwrap();

        // Create a Default render-target texture and a matching Staging texture.
        let make_tex_desc =
            |m: &mut GuestAddressSpace, addr: u64, usage: u32, bind: u32, cpu: u32| {
                let mut raw = [0u8; 44];
                raw[0..4].copy_from_slice(&4u32.to_le_bytes()); // Width
                raw[4..8].copy_from_slice(&4u32.to_le_bytes()); // Height
                raw[8..12].copy_from_slice(&1u32.to_le_bytes()); // MipLevels
                raw[12..16].copy_from_slice(&1u32.to_le_bytes()); // ArraySize
                raw[16..20].copy_from_slice(&87u32.to_le_bytes()); // B8G8R8A8_UNORM
                raw[20..24].copy_from_slice(&1u32.to_le_bytes()); // SampleDesc.Count
                raw[28..32].copy_from_slice(&usage.to_le_bytes());
                raw[32..36].copy_from_slice(&bind.to_le_bytes());
                raw[36..40].copy_from_slice(&cpu.to_le_bytes());
                m.write(addr, &raw).unwrap();
            };
        let def_desc = 0x2_0400;
        let stg_desc = 0x2_0440;
        make_tex_desc(&mut m, def_desc, 0, 0x28, 0); // Usage::Default, SHADER_RESOURCE|RENDER_TARGET
        make_tex_desc(&mut m, stg_desc, 3, 0, 0x30000); // Usage::Staging, READ|WRITE

        let def_out = 0x2_0480;
        let stg_out = 0x2_0488;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                device,
                slot_index(DEVICE, "CreateTexture2D"),
                &[def_desc, 0, def_out],
            ),
            0
        );
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                device,
                slot_index(DEVICE, "CreateTexture2D"),
                &[stg_desc, 0, stg_out],
            ),
            0
        );
        let default_tex = read_u64(&m, def_out).unwrap();
        let staging_tex = read_u64(&m, stg_out).unwrap();
        let mapped_out = 0x2_04a0;

        // 1. First Map(READ_WRITE) -> write pattern -> Unmap populates synced state.
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Map"),
                &[staging_tex, 0, 3, 0, mapped_out],
            ),
            0
        );
        let ptr1 = read_u64(&m, mapped_out).unwrap();
        m.write(ptr1, &[0x11, 0x22, 0x33, 0xff]).unwrap();
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Unmap"),
                &[staging_tex, 0],
            ),
            0
        );
        let stg_id = f.modern.as_ref().unwrap().handle(staging_tex).unwrap();
        assert!(
            f.modern.as_ref().unwrap().mappings[&(stg_id, 0)]
                .synced
                .is_some()
        );

        // 2. Round-trip Staging -> Default -> Staging (unmodified Default hits
        // Fast Path 1), and mutate guest64 while unmapped: if Map skips the
        // redundant p32 -> guest64 copy, our sentinel stays intact.
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "CopyResource"),
                &[default_tex, staging_tex],
            ),
            0
        );
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "CopyResource"),
                &[staging_tex, default_tex],
            ),
            0
        );
        m.write(ptr1, &[0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Map"),
                &[staging_tex, 0, 3, 0, mapped_out],
            ),
            0
        );
        assert_eq!(read_u64(&m, mapped_out).unwrap(), ptr1);
        let mut probe = [0u8; 4];
        m.read(ptr1, &mut probe).unwrap();
        assert_eq!(
            probe,
            [0xaa, 0xbb, 0xcc, 0xdd],
            "unchanged Staging shadow must skip redundant p32 -> guest64 copy"
        );
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Unmap"),
                &[staging_tex, 0],
            ),
            0
        );

        // 3. GPU writes to Default (ClearRenderTargetView), then copies Default ->
        // Staging: shadow_write_seq advances on download, so Map MUST reload.
        let rtv_out = 0x2_04c0;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                device,
                slot_index(DEVICE, "CreateRenderTargetView"),
                &[default_tex, 0, rtv_out],
            ),
            0
        );
        let rtv = read_u64(&m, rtv_out).unwrap();
        let color = 0x2_04e0;
        for (i, c) in [0.0f32, 0.0, 1.0, 1.0].into_iter().enumerate() {
            m.write(color + i as u64 * 4, &c.to_le_bytes()).unwrap();
        }
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "ClearRenderTargetView"),
                &[rtv, color],
            ),
            0
        );
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "CopyResource"),
                &[staging_tex, default_tex],
            ),
            0
        );
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Map"),
                &[staging_tex, 0, 1, 0, mapped_out],
            ),
            0
        );
        m.read(ptr1, &mut probe).unwrap();
        // Solid blue (R=0, G=0, B=255, A=255) in B8G8R8A8 -> [255, 0, 0, 255].
        assert_eq!(
            probe,
            [255, 0, 0, 255],
            "GPU write to Staging must advance shadow_write_seq and reload guest64"
        );
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                context,
                slot_index(CONTEXT, "Unmap"),
                &[staging_tex, 0],
            ),
            0
        );
    }

    // spec: EXEC-AMD64-73
    #[test]
    fn cooperative_present_yields_on_pacing_deadline_and_completes_on_retry() {
        let (mut m, mut f) = fronts_with_memory(GuestAddressSpace::new_windowed(8192));
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        m.map_zeroed(0x2_0000, PAGE * 4, rw).unwrap();
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 16, 12]))
            .unwrap();
        let mut dev_args = [0u64; 12];
        dev_args[1] = 1; // D3D_DRIVER_TYPE_HARDWARE
        dev_args[6] = 7; // D3D11_SDK_VERSION
        dev_args[7] = 0x2_0000;
        dev_args[8] = 0x2_0008;
        dev_args[9] = 0x2_0010;
        assert_eq!(
            f.modern_call(&mut m, "", "D3D11CreateDevice", &dev_args, &[0; 4], None)
                .unwrap(),
            0
        );
        let device = read_u64(&m, 0x2_0000).unwrap();
        let iid_factory = 0x2_0400;
        m.write(iid_factory, &IID_IDXGIFACTORY1).unwrap();
        let factory_out = 0x2_0420;
        assert_eq!(
            f.dxgi_call(
                &mut m,
                "CreateDXGIFactory1",
                &args(&[iid_factory, factory_out]),
            )
            .unwrap(),
            0
        );
        let factory = read_u64(&m, factory_out).unwrap();
        let sc_desc = 0x2_0500;
        m.write(sc_desc, &16u32.to_le_bytes()).unwrap();
        m.write(sc_desc + 4, &12u32.to_le_bytes()).unwrap();
        m.write(sc_desc + 8, &60u32.to_le_bytes()).unwrap();
        m.write(sc_desc + 12, &1u32.to_le_bytes()).unwrap();
        m.write(sc_desc + 16, &87u32.to_le_bytes()).unwrap();
        m.write(sc_desc + 28, &1u32.to_le_bytes()).unwrap();
        m.write(sc_desc + 36, &32u32.to_le_bytes()).unwrap();
        m.write(sc_desc + 40, &1u32.to_le_bytes()).unwrap();
        write_u64(&mut m, sc_desc + 48, hwnd).unwrap();
        m.write(sc_desc + 56, &1u32.to_le_bytes()).unwrap();
        let sc_out = 0x2_0580;
        assert_eq!(
            call_slot(
                &mut f,
                &mut m,
                factory,
                slot_index("IDXGIFactory7", "CreateSwapChain"),
                &[device, sc_desc, sc_out],
            ),
            0
        );
        let swap_chain = read_u64(&m, sc_out).unwrap();
        // Set frame latency to 1 so the second back-to-back vsync Present hits pacing.
        let mut present_args = [0u64; 12];
        present_args[0] = swap_chain;
        present_args[1] = 1; // SyncInterval = 1
        present_args[2] = 0; // Flags = 0

        let mut yielded_until = None;
        for _ in 0..8 {
            match f
                .modern_call_cooperative(
                    &mut m,
                    SWAP_CHAIN,
                    "Present",
                    &present_args,
                    &[0; 4],
                    None,
                )
                .unwrap()
            {
                ModernOutcome::Return(hr) => assert_eq!(hr, 0),
                ModernOutcome::YieldUntil(until) => {
                    yielded_until = Some(until);
                    break;
                }
            }
        }
        let until = yielded_until.expect("back-to-back vsync Present must yield cooperatively");
        let presented_before_retry = f.presented();
        let wait = until.saturating_duration_since(std::time::Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        match f
            .modern_call_cooperative(&mut m, SWAP_CHAIN, "Present", &present_args, &[0; 4], None)
            .unwrap()
        {
            ModernOutcome::Return(hr) => assert_eq!(hr, 0),
            ModernOutcome::YieldUntil(_) => panic!("retry after pacing deadline must complete"),
        }
        assert_eq!(f.presented(), presented_before_retry + 1);
    }
}
