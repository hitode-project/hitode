//! Native bodies of distribution functions.
//!
//! A function of a distribution image whose bytes its code identity table
//! confirms ([`crate::identity`]) can have a host body. Translated calls to
//! the function branch to a thunk instead ([`adv_machine::Sys::redirects`]),
//! whose host call runs the body without leaving translated code. The
//! interpreter runs ordinary bodies as Wine code, and so does a declined call:
//! it resumes at a trampoline preserving the first instruction's effect
//! before continuing at the second. A body therefore has the function's effect
//! whenever it accepts a call, and declines anything else, such as memory
//! the function would fault on. Required text services supply a complete handler
//! and replace the entry in both execution modes, without a trampoline.
//!
//! Direct bodies share their memory implementation between generated and full
//! paths. Service bodies reach shared clock and file storage through BodyContext,
//! without borrowing Sys or Ext. Diagnostics record host memory work; debugger
//! sessions also keep durations and outliers. Immutable file inputs retain derived
//! values by pinned identity, and temporary snapshots reuse execution-owner scratch.

use std::collections::HashMap;

use adv_cpu::backend::{Guest, HostAccess, Prot};
use adv_machine::layout::PAGE;
use adv_machine::{Conv, Env, Ext, HostFn, Outcome, Sys};
use iced_x86::{Decoder, DecoderOptions, FlowControl, OpKind};

use crate::identity::{self, Images};

/// RVAs of the Wine data a family of bodies reads, named after Wine's
/// symbols. The family resolves them from the mapped modules' identity
/// tables when it binds; a process holding another build's layout keeps
/// Wine's code for that family. Expands to `Layout`, the `LAYOUT` it bound,
/// and `layout`, `bind` and `bound`.
#[macro_export]
macro_rules! data_layout {
    ($family:literal; $($module:literal => [$($field:ident),* $(,)?]),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) struct Layout {
            $($(pub $field: u32,)*)*
        }
        impl Layout {
            #[cfg(test)]
            #[allow(dead_code)]
            pub(super) const NAMES: &[&str] = &[$($(stringify!($field),)*)*];

            /// The layout `rva` gives each module's data symbol.
            pub(super) fn resolve(
                rva: impl Fn(&str, &str) -> Option<u32>,
            ) -> std::result::Result<Self, String> {
                Ok(Self {
                    $($($field: rva($module, stringify!($field)).ok_or(concat!(
                        "no ", $module, " data symbol ", stringify!($field)
                    ))?,)*)*
                })
            }
        }
        pub(super) static LAYOUT: std::sync::OnceLock<Layout> = std::sync::OnceLock::new();

        /// The layout the family bound with.
        #[allow(dead_code)]
        pub(super) fn layout() -> &'static Layout {
            LAYOUT.get().expect(concat!($family, " bodies bind with a layout"))
        }

        /// Resolves the layout of the mapped modules.
        pub(super) fn bind(
            images: &$crate::identity::Images,
        ) -> std::result::Result<(), String> {
            let layout = Layout::resolve(|module, name| {
                images.0.values().find(|image| image.name == module)?.table()?.variable(name)
            })?;
            if *LAYOUT.get_or_init(|| layout) != layout {
                return Err(concat!("another build's ", $family, " layout is bound").into());
            }
            Ok(())
        }

        /// The bound layout, resolved from `images` on first use.
        #[allow(dead_code)]
        pub(super) fn bound(
            images: &$crate::identity::Images,
        ) -> std::result::Result<&'static Layout, String> {
            if let Some(layout) = LAYOUT.get() {
                return Ok(layout);
            }
            bind(images)?;
            Ok(layout())
        }
    };
}

mod crt;
mod d3dcompiler;
mod d3dx_frame;
mod d3dx_math;
mod dxva2;
mod media_source;
pub use dxva2::VideoProcessor;
pub use media_source::MediaSources;
mod dib;
mod fonts;
pub use fonts::FontFrontend;
mod imm;
mod imports;
mod input;
#[cfg(any(target_vendor = "apple", target_os = "android"))]
pub use input::queue_key_state;
pub use input::{
    UserServices, WINDOW_SURFACE_ALPHA_MASK, WINDOW_SURFACE_BOUNDS, WINDOW_SURFACE_COLOR_KEY,
    WINDOW_SURFACE_MUTEX, WINDOW_SURFACE_RECT, WINDOW_SURFACE_SHAPE_BITMAP,
    WINDOW_SURFACE_SHAPE_REGION, window_surface_dirty,
};
mod linked;
mod mixer;
mod nls;
mod own_calls;
mod pixels;
mod png;
mod profile;
mod services;
mod zlib;
pub use zlib::{InflateLayout, STATIC_INFLATE_FAST, TooFar, static_inflate_fast};

/// The module the bodies' thunks are registered under.
pub const MODULE: &str = "hitode.native";

/// A host body: the function's return value, or None to decline before
/// any observable effect.
type BodyFn = fn(&mut Env<'_>) -> Option<u64>;

struct Body {
    /// The image and function, which also names the thunk.
    name: std::borrow::Cow<'static, str>,
    conv: Conv,
    body: Option<BodyFn>,
    /// Runs the function itself after the body declined.
    handler: adv_machine::Handler,
    /// The body as generated code calls it directly (A64-CALL-2); `body`
    /// is then unused.
    direct: Option<adv_cpu::body::Body>,
}

#[cfg(any(target_vendor = "apple", target_os = "android"))]
fn resume_input(env: &mut adv_machine::Env<'_>) -> adv_machine::Outcome {
    let tid = crate::server::current_tid(env);
    if let Ok(tid) = tid
        && !adv_wineserver::has_queue(tid)
    {
        // All these Windows entries create a GUI queue on first use. The
        // server request owns that cold allocation, outside the body.
        let mut request = crate::protocol::GetMsgQueueRequest::default();
        match crate::server::request(env, &mut request, &[], &mut []) {
            Ok((reply, _)) if reply.header.error == 0 => {
                let index = env.sys.thunks.get(env.thunk).f.data as usize;
                let body = body_at(index).direct.unwrap();
                return run_full(env, body, resume_original);
            }
            Ok((reply, _)) => return input_queue_error(env, reply.header.error),
            Err(crate::status::Error::Status(status)) => return input_queue_error(env, status),
            Err(error) => return crate::status::finish(Err(error)),
        }
    }
    // Pending driver descriptors must reach the server before Wine reads QS_DRIVER.
    crate::server::run(env);
    resume_original(env)
}

#[cfg(any(target_vendor = "apple", target_os = "android"))]
fn input_queue_error(env: &mut Env<'_>, status: u32) -> Outcome {
    use adv_cpu::backend::GuestExt;
    let convert = match env
        .ext
        .get::<crate::process::Ntdll>()
        .export("RtlNtStatusToDosError")
    {
        Ok(convert) => convert,
        Err(error) => return Outcome::Fail(error.to_string()),
    };
    Outcome::call(convert, [status], |env, error| {
        match env.cpu.write_u32(env.ctx().teb + 0x34, error.value()) {
            Ok(()) => Outcome::Return(0),
            Err(error) => Outcome::Fail(error.to_string()),
        }
    })
}

#[cfg(any(target_vendor = "apple", target_os = "android"))]
fn input_bodies() -> impl Iterator<Item = Body> {
    [
        ("win32u.dll!NtUserGetAsyncKeyState", 1, input::ASYNC_STATE),
        ("win32u.dll!NtUserGetCursorPos", 1, input::CURSOR_POS),
        ("win32u.dll!NtUserGetQueueStatus", 1, input::QUEUE_STATUS),
        ("user32.dll!GetInputState", 0, input::INPUT_STATE),
        ("win32u.dll!NtUserPeekMessage", 5, input::PEEK),
        (
            "win32u.dll!NtUserMsgWaitForMultipleObjectsEx",
            5,
            input::MSG_WAIT,
        ),
    ]
    .into_iter()
    .map(|(name, argc, direct)| Body {
        name: name.into(),
        conv: adv_machine::Conv::Stdcall { argc },
        body: None,
        handler: resume_input,
        direct: Some(direct),
    })
}

/// Calls whose body declined, so that Wine's own code ran.
#[derive(Default)]
struct Declines(u64);

/// The calls whose body declined so far.
pub fn declines(ext: &Ext) -> u64 {
    ext.try_get::<Declines>().map_or(0, |declines| declines.0)
}

thread_local! {
    static OBSERVING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Host-call observation the debugger turned on, on the guest execution
/// thread: bodies are then timed with their arguments.
pub fn observe_host_calls(on: bool) {
    OBSERVING.set(on);
    adv_machine::observe_host_calls(on);
}

#[derive(Clone, Copy, Default)]
pub struct BodyCount {
    pub name: &'static str,
    pub calls: u64,
    pub declines: u64,
    pub timed_calls: u64,
    pub nanos: u64,
    pub access: HostAccess,
}
impl BodyCount {
    pub fn since(self, base: Self) -> Self {
        Self {
            name: self.name,
            calls: self.calls - base.calls,
            declines: self.declines - base.declines,
            timed_calls: self.timed_calls - base.timed_calls,
            nanos: self.nanos - base.nanos,
            access: access_delta(self.access, base.access),
        }
    }
}

#[derive(Clone, Copy)]
pub struct TailCall {
    pub body: usize,
    pub call: u64,
    pub name: &'static str,
    pub arguments: [u32; 6],
    pub duration: std::time::Duration,
    pub access: HostAccess,
}

pub struct Boundary {
    pub bodies: Vec<BodyCount>,
    tails: [Option<TailCall>; 16],
    next: usize,
}
impl Default for Boundary {
    fn default() -> Self {
        Self {
            bodies: bodies()
                .map(|body| BodyCount {
                    name: &body.name,
                    ..BodyCount::default()
                })
                .collect(),
            tails: [None; 16],
            next: 0,
        }
    }
}
impl Boundary {
    pub fn tails(&self) -> impl Iterator<Item = &TailCall> {
        (0..16).filter_map(|i| self.tails[(self.next + i) % 16].as_ref())
    }
    fn record(
        &mut self,
        index: usize,
        declined: bool,
        access: HostAccess,
        elapsed: Option<std::time::Duration>,
        arguments: [u32; 6],
    ) {
        let row = &mut self.bodies[index];
        row.calls += 1;
        row.declines += u64::from(declined);
        row.access.reads += access.reads;
        row.access.read_bytes += access.read_bytes;
        row.access.writes += access.writes;
        row.access.written_bytes += access.written_bytes;
        row.access.shared_copies += access.shared_copies;
        row.access.fallbacks += access.fallbacks;
        row.access.tlb_misses += access.tlb_misses;
        if let Some(duration) = elapsed {
            let nanos = duration.as_nanos() as u64;
            if row.timed_calls != 0 && nanos > 100_000 && nanos > 16 * (row.nanos / row.timed_calls)
            {
                self.tails[self.next] = Some(TailCall {
                    body: index,
                    call: row.calls,
                    name: row.name,
                    arguments,
                    duration,
                    access,
                });
                self.next = (self.next + 1) % 16;
            }
            row.timed_calls += 1;
            row.nanos += nanos;
        }
    }
}
fn access_delta(after: HostAccess, before: HostAccess) -> HostAccess {
    HostAccess {
        reads: after.reads - before.reads,
        read_bytes: after.read_bytes - before.read_bytes,
        writes: after.writes - before.writes,
        written_bytes: after.written_bytes - before.written_bytes,
        shared_copies: after.shared_copies - before.shared_copies,
        fallbacks: after.fallbacks - before.fallbacks,
        tlb_misses: after.tlb_misses - before.tlb_misses,
    }
}

#[derive(Default)]
struct Scratch(Vec<u8>);

/// Reusable temporary bytes, valid until the next scratch request on this Ext.
/// They hold stale data from earlier requests: callers write before reading.
pub fn scratch(ext: &mut Ext, len: usize) -> &mut [u8] {
    let bytes = &mut ext.get_or_default::<Scratch>().0;
    bytes.resize(len, 0);
    bytes
}

struct MemoValue {
    pinned: adv_cpu::backend::Pinned,
    value: Box<dyn std::any::Any>,
}
#[derive(Default)]
struct Memos(HashMap<(u32, usize, std::any::TypeId), MemoValue>);
impl Memos {
    fn get<T: 'static>(
        &mut self,
        cpu: &dyn Guest,
        addr: u32,
        len: usize,
        derive: impl FnOnce(&[u8]) -> T,
    ) -> Option<&T> {
        let key = (addr, len, std::any::TypeId::of::<T>());
        if !self
            .0
            .get(&key)
            .is_some_and(|memo| cpu.still_pinned(&memo.pinned))
        {
            let pinned = cpu.pinned(addr, len)?;
            let mut bytes = vec![0; len];
            cpu.read(addr, &mut bytes).ok()?;
            self.0.insert(
                key,
                MemoValue {
                    pinned,
                    value: Box::new(derive(&bytes)),
                },
            );
        }
        self.0.get(&key)?.value.downcast_ref()
    }
}

/// Derive immutable guest data once per retained file identity.
pub fn memo<'a, T: 'static>(
    env: &'a mut Env<'_>,
    addr: u32,
    len: usize,
    derive: impl FnOnce(&[u8]) -> T,
) -> Option<&'a T> {
    env.ext
        .get_or_default::<Memos>()
        .get(env.cpu, addr, len, derive)
}

static BODIES: std::sync::LazyLock<Vec<Body>> = std::sync::LazyLock::new(|| {
    let mut bodies = vec![
        Body {
            name: "ntdll.dll!memcpy".into(),
            conv: Conv::Cdecl { argc: 3 },
            body: None,
            handler: resume_original,
            direct: Some(crt::MEMMOVE),
        },
        Body {
            name: "dsound.dll!DSOUND_MixToPrimary".into(),
            conv: Conv::Cdecl { argc: 1 },
            body: None,
            handler: mixer::mix,
            direct: None,
        },
        Body {
            name: "ntdll.dll!NtQueryPerformanceCounter".into(),
            conv: Conv::Stdcall { argc: 2 },
            body: None,
            handler: resume_original,
            direct: Some(services::NT_COUNTER),
        },
        Body {
            name: "ntdll.dll!RtlQueryPerformanceCounter".into(),
            conv: Conv::Stdcall { argc: 1 },
            body: None,
            handler: resume_original,
            direct: Some(services::COUNTER),
        },
        Body {
            name: "kernelbase.dll!QueryPerformanceCounter".into(),
            conv: Conv::Stdcall { argc: 1 },
            body: None,
            handler: resume_original,
            direct: Some(services::COUNTER),
        },
        Body {
            name: "kernelbase.dll!create_key".into(),
            conv: Conv::Cdecl { argc: 0 },
            body: Some(create_key_guard),
            handler: resume_original,
            direct: None,
        },
        #[cfg(any(target_vendor = "apple", target_os = "android"))]
        Body {
            name: "win32u.dll!NtUserGetKeyState".into(),
            conv: Conv::Stdcall { argc: 1 },
            body: None,
            handler: resume_original,
            direct: Some(input::KEY_STATE),
        },
        #[cfg(any(target_vendor = "apple", target_os = "android"))]
        Body {
            name: "win32u.dll!NtUserGetKeyboardState".into(),
            conv: Conv::Stdcall { argc: 1 },
            body: None,
            handler: resume_original,
            direct: Some(input::KEYBOARD_STATE),
        },
    ];
    bodies.extend(crt::bodies());
    bodies.extend(nls::bodies());
    bodies.extend(services::bodies());
    #[cfg(any(target_vendor = "apple", target_os = "android"))]
    bodies.extend(input_bodies());
    for version in 24..=43 {
        bodies.push(Body {
            name: format!("d3dx9_{version}.dll!d3dx_load_pixels_from_pixels").into(),
            conv: Conv::Cdecl { argc: 6 },
            body: None,
            handler: resume_original,
            direct: Some(pixels::LOAD),
        });
    }
    bodies.extend(d3dx_math::bodies());
    bodies.extend(png::bodies());
    bodies.extend(zlib::bodies());
    bodies.extend(linked::bodies());
    bodies
});

/// Wine compatibility hooks that call back into guest code or preprocess
/// shader sources rather than acting as zero-allocation fast-path bodies.
static COMPAT_BODIES: std::sync::LazyLock<Vec<Body>> = std::sync::LazyLock::new(|| {
    let mut bodies = d3dx_frame::bodies();
    bodies.extend(d3dcompiler::bodies());
    bodies.extend(imm::bodies());
    bodies.extend(dxva2::bodies());
    bodies.extend(media_source::bodies());
    bodies.push(imports::body());
    bodies.extend(profile::bodies());
    bodies
});

/// The host functions of the bodies. A linked helper's thunk names its
/// body and address, as `body@address`.
pub(crate) fn host_fn(name: &str) -> Option<HostFn> {
    let name = name.split_once('@').map_or(name, |(body, _)| body);
    let (index, body) = bodies().enumerate().find(|(_, body)| body.name == name)?;
    Some(HostFn {
        leaf: None,
        conv: body.conv,
        handler: run,
        data: index as u64,
        trace: false,
        guest: None,
    })
}

fn bodies() -> impl Iterator<Item = &'static Body> {
    BODIES
        .iter()
        .chain(dib::BODIES)
        .chain(fonts::BODIES)
        .chain(COMPAT_BODIES.iter())
}

fn body_at(index: usize) -> &'static Body {
    if let Some(body) = BODIES.get(index) {
        return body;
    }
    let index = index - BODIES.len();
    if let Some(body) = dib::BODIES.get(index) {
        return body;
    }
    let index = index - dib::BODIES.len();
    if let Some(body) = fonts::BODIES.get(index) {
        return body;
    }
    &COMPAT_BODIES[index - fonts::BODIES.len()]
}

/// The handler of a body's thunk: the body, or the function itself when
/// the body declines.
fn run(env: &mut Env<'_>) -> Outcome {
    let index = env.sys.thunks.get(env.thunk).f.data as usize;
    let body = body_at(index);
    run_body(env, index, body)
}

fn run_body(env: &mut Env<'_>, index: usize, body: &'static Body) -> Outcome {
    let diagnostics = env.sys.diagnostics() != 0;
    let timed = OBSERVING.get();
    let arguments = if timed {
        std::array::from_fn(|i| {
            if i < usize::from(body.conv.argc()) {
                env.arg(i as u32)
            } else {
                0
            }
        })
    } else {
        [0; 6]
    };
    let before = diagnostics.then(|| env.cpu.host_access());
    let start = timed.then(std::time::Instant::now);
    let declined_before = diagnostics.then(|| declines(env.ext));
    let result = if let Some(direct) = body.direct {
        Some(run_full(env, direct, body.handler))
    } else {
        match body.body {
            Some(run) => run(env).map(Outcome::Return64),
            None => Some((body.handler)(env)),
        }
    };
    let declined =
        result.is_none() || declined_before.is_some_and(|before| declines(env.ext) != before);
    let elapsed = start.map(|start| start.elapsed());
    let access = before.map(|before| access_delta(env.cpu.host_access(), before));
    #[cfg(any(debug_assertions, test))]
    assert!(
        result.is_some() || access.is_none_or(|access| access.writes == 0),
        "{} declined after guest writes (NAT-BODY-1)",
        body.name
    );
    if let Some(access) = access {
        env.ext
            .get_or_default::<Boundary>()
            .record(index, declined, access, elapsed, arguments);
    }
    match result {
        Some(outcome) => outcome,
        None => {
            env.ext.get_or_default::<Declines>().0 += 1;
            (body.handler)(env)
        }
    }
}

/// What the full path of direct bodies reuses.
#[derive(Default)]
struct FullScratch(adv_cpu::body::Scratch);

/// Each bound direct body's entry and inputs, reached by thunk index.
#[derive(Default)]
struct Entries(Vec<Option<(u32, adv_cpu::body::DirectBody)>>);
impl Entries {
    fn insert(&mut self, thunk: u32, entry: u32, direct: adv_cpu::body::DirectBody) {
        if self.0.len() <= thunk as usize {
            self.0.resize(thunk as usize + 1, None);
        }
        self.0[thunk as usize] = Some((entry, direct));
    }
}

/// A direct body on the full path, which completes every access a guest
/// instruction would and raises the guest's fault where it would fault.
fn run_full(
    env: &mut Env<'_>,
    body: adv_cpu::body::Body,
    handler: adv_machine::Handler,
) -> Outcome {
    use adv_cpu::backend::{Fault, FaultKind, Reg};
    use adv_cpu::body::{EAX, ECX, EDX, GuestMem, Input, Stop};
    let bound = env
        .ext
        .get_or_default::<Entries>()
        .0
        .get(env.thunk as usize)
        .copied()
        .flatten();
    let direct = bound.map_or(body.direct, |(_, direct)| direct);
    if let Some((entry, _)) = bound
        && !env.sys.direct_bodies.contains_key(&entry)
        && pixels::bind_call(env.cpu, env.sys, env.ext, entry, direct).is_none()
    {
        env.sys.redirects.remove(&entry);
        return resume_original(env);
    }
    let inputs = std::array::from_fn(|n| match direct.inputs[n] {
        Some(Input::Stack(k)) => env.arg(u32::from(k)),
        Some(Input::Const(value)) => value,
        Some(Input::Args) => env.cpu.reg(Reg::Esp).wrapping_add(4),
        Some(Input::Teb) => env.ctx().teb,
        Some(Input::Eax) => env.cpu.reg(Reg::Eax),
        Some(Input::Ecx) => env.cpu.reg(Reg::Ecx),
        Some(Input::Edx) => env.cpu.reg(Reg::Edx),
        Some(Input::Mxcsr) => {
            env.cpu
                .fpu_environment()
                .expect("body CPU has SSE controls")
                .mxcsr
        }
        Some(Input::FloatControl) => {
            let control = env
                .cpu
                .fpu_environment()
                .expect("body CPU has floating controls");
            control.mxcsr | u32::from(control.x87_control) << 16
        }
        None => 0,
    });
    let mut scratch = std::mem::take(&mut env.ext.get_or_default::<FullScratch>().0);
    let services = env.sys.services(env.ext);
    let (result, raised_mxcsr) = {
        let mut guest_mem = GuestMem::for_body(env.cpu, &mut scratch, services);
        let result = (body.full)(&mut guest_mem, inputs);
        (result, guest_mem.mxcsr_flags())
    };
    env.ext.get_or_default::<FullScratch>().0 = scratch;
    let outputs = body.direct.outputs;
    match result {
        Ok(ret) => {
            if outputs & adv_cpu::body::MXCSR != 0 && raised_mxcsr != 0 {
                let mut fp = env
                    .cpu
                    .fpu_environment()
                    .expect("body CPU has SSE controls");
                let updated = fp.mxcsr | (raised_mxcsr & 0x3f);
                if updated != fp.mxcsr {
                    fp.mxcsr = updated;
                    match env.cpu.set_fpu_environment(fp) {
                        Ok(()) | Err(adv_cpu::backend::FpuEnvironmentError::Unsupported) => {}
                        Err(error) => panic!("body MXCSR sticky flags are valid: {error}"),
                    }
                }
            }
            if outputs & ECX != 0 {
                env.cpu.set_reg(Reg::Ecx, ret.ecx);
            }
            let outcome = if outputs & EDX != 0 {
                Outcome::Return64(ret.value)
            } else {
                Outcome::Return(if outputs & EAX != 0 {
                    ret.value as u32
                } else {
                    env.cpu.reg(Reg::Eax)
                })
            };
            if ret.yield_now {
                Outcome::block(adv_machine::Wait::Yield, move |_, _| outcome)
            } else {
                outcome
            }
        }
        Err(stop @ (Stop::Fault { .. } | Stop::DivideByZero | Stop::Trap(_))) => {
            let Some((pc, _)) = bound else {
                return Outcome::Fail("direct body without an entry".into());
            };
            let kind = match stop {
                Stop::Fault {
                    address,
                    write: true,
                } => FaultKind::Write(address),
                Stop::Fault {
                    address,
                    write: false,
                } => FaultKind::Read(address),
                Stop::DivideByZero => FaultKind::IntegerDivideByZero,
                Stop::Trap(vector) => FaultKind::Trap(vector),
                _ => unreachable!(),
            };
            Outcome::Raise(Fault { kind, pc })
        }
        Err(Stop::Guest) => {
            env.ext.get_or_default::<Declines>().0 += 1;
            (handler)(env)
        }
        Err(Stop::Slow) => Outcome::Fail("the full path left a direct body".into()),
    }
}

/// The trampolines of this process: their page, its used bytes, and each
/// bound function's trampoline by thunk index.
#[derive(Default)]
struct Trampolines {
    page: u32,
    used: u32,
    by_thunk: HashMap<u32, u32>,
}

/// Binds the bodies of the image `pe`, mapped at `base`.
pub(crate) fn bind(cpu: &mut dyn Guest, sys: &mut Sys, ext: &mut Ext, base: u32, pe: &adv_pe::Pe) {
    if !ext.try_get::<Images>().is_some_and(|images| {
        images
            .0
            .get(&base)
            .is_some_and(|module| module.is_distribution())
    }) {
        // A game image: only helpers it links statically are known.
        for section in &pe.sections {
            if section.characteristics & adv_pe::scn::MEM_EXECUTE != 0 {
                let start = base + section.virtual_address;
                linked::bind(cpu, sys, ext, start, section.mem_size());
            }
        }
        return;
    }
    let mut relocations = pe.relocations().unwrap_or_default();
    relocations.sort_unstable();
    pixels::prepare(cpu, ext, base, pe, &relocations);
    bind_relocated(cpu, sys, ext, base, &relocations);
}

pub(crate) fn bind_relocated(
    cpu: &mut dyn Guest,
    sys: &mut Sys,
    ext: &mut Ext,
    base: u32,
    relocations: &[u32],
) {
    sys.add_body_services(|sys, ext, services| {
        #[cfg(any(target_vendor = "apple", target_os = "android"))]
        if let Some(user) = ext.try_get::<UserServices>() {
            services.user_state = std::rc::Rc::as_ptr(&user.0).cast();
        }

        if let Some(link) = ext.try_get::<crate::server::Link>() {
            services.thread = link.known_tid(sys.current).unwrap_or(0);
            services.state = std::rc::Rc::as_ptr(&link.files).cast();
        } else {
            services.thread = 0;
        }
    });
    let Some(module) = ext
        .try_get::<Images>()
        .and_then(|images| images.0.get(&base))
        .cloned()
    else {
        return;
    };
    identity::note_read_path(cpu, ext, &module);
    let bodies = bodies().any(|body| body.name.starts_with(module.name.as_str()));
    let own = own_calls::covers(&module.name);
    let text = ext.try_get::<FontFrontend>().is_some();
    if !bodies && !own {
        return;
    }
    let Some(table) = module.table() else {
        return;
    };
    let relocated = |address: u32| {
        relocations
            .binary_search(&address.wrapping_sub(base))
            .is_ok()
    };
    if own {
        own_calls::bind(cpu, sys, ext, base, &module.name, &table, relocated);
    }
    if !bodies {
        return;
    }
    // Text bodies need the runtime's frontend; machines assembled without
    // text services keep Wine's code.
    let bodies = BODIES.iter().chain(dib::BODIES).chain(COMPAT_BODIES.iter());
    for body in bodies.chain(fonts::BODIES.iter().filter(|_| text)) {
        #[cfg(any(target_vendor = "apple", target_os = "android"))]
        if input_bodies().any(|candidate| candidate.name == body.name)
            && ext.try_get::<UserServices>().is_none()
        {
            continue;
        }

        let Some(name) = body
            .name
            .strip_prefix(module.name.as_str())
            .and_then(|name| name.strip_prefix('!'))
        else {
            continue;
        };
        // This engine relies on the yield in Wine's empty peek to end a
        // frame and poll for input (PROC-CLOCK-8).
        if sys.paces_frames && body.name == "win32u.dll!NtUserPeekMessage" {
            continue;
        }
        let Some(function) = table.named(name) else {
            continue;
        };
        let entry = base + function.rva;
        if !identity::intact(cpu, entry, function, relocated) {
            log::debug!("{}: bytes differ from the distribution", body.name);
            continue;
        }
        if body.name == imports::NAME {
            let Some(loader) = imports::loader(cpu, base, &table, relocated) else {
                continue;
            };
            ext.insert(loader);
        }
        if let Err(error) = bind_one(cpu, sys, ext, &body.name, entry, function.size) {
            log::warn!("{}: no native body: {error}", body.name);
        }
    }
}

fn bind_one(
    cpu: &mut dyn Guest,
    sys: &mut Sys,
    ext: &mut Ext,
    name: &str,
    entry: u32,
    size: u32,
) -> Result<(), String> {
    let mut original = vec![0; size as usize];
    cpu.read(entry, &mut original).map_err(|e| e.to_string())?;
    if fonts::BODIES.iter().any(|body| body.name == name) || d3dx_frame::is_stub_override(name) {
        let thunk = sys
            .thunks
            .publish(cpu, MODULE, name)
            .map_err(|e| e.to_string())?;
        sys.redirects.insert(entry, (thunk, original.into()));
        sys.required_redirects.insert(entry);
        return Ok(());
    }
    let first = Decoder::with_ip(32, &original, u64::from(entry), DecoderOptions::NONE).decode();
    let call =
        first.flow_control() == FlowControl::Call && first.op0_kind() == OpKind::NearBranch32;
    if first.is_invalid() || (!call && first.flow_control() != FlowControl::Next) {
        return Err("the first instruction cannot move".into());
    }
    let length = first.len();
    // A PIC prologue's call observes its original return address. Pushing
    // that address and jumping preserves both the helper and its return.
    let moved = if call {
        let mut code = vec![0x68];
        code.extend_from_slice(&(entry + length as u32).to_le_bytes());
        code
    } else {
        original[..length].to_vec()
    };
    let resume = if call {
        first.near_branch32()
    } else {
        entry + length as u32
    };
    let thunk_name: std::borrow::Cow<'_, str> = if sys
        .thunks
        .published_index(MODULE, name)
        .is_some_and(|existing| {
            ext.try_get::<Trampolines>()
                .is_some_and(|trampolines| trampolines.by_thunk.contains_key(&existing))
        }) {
        format!("{name}@{entry:08x}").into()
    } else {
        name.into()
    };
    let thunk = sys
        .thunks
        .publish(cpu, MODULE, &thunk_name)
        .map_err(|e| e.to_string())?;
    let index = sys
        .thunks
        .published_index(MODULE, &thunk_name)
        .ok_or("no thunk")?;
    let at = trampoline(cpu, sys, ext, moved, resume)?;
    ext.get_or_default::<Trampolines>()
        .by_thunk
        .insert(index, at);
    let target = if name == "dsound.dll!DSOUND_MixToPrimary" {
        mixer::prepare(cpu, sys, ext, entry)?;
        thunk
    } else {
        thunk
    };
    let body_name = name.split_once('@').map_or(name, |(body, _)| body);
    if let Some(body) = bodies()
        .find(|body| body.name == body_name)
        .and_then(|body| body.direct)
    {
        let mut direct = body.direct;
        if let Some(bind) = body.bind {
            direct.inputs = bind(cpu, entry, &original)?;
        }
        if name.starts_with("kernelbase.dll!CompareString")
            || name.starts_with("kernelbase.dll!lstrcmp")
        {
            nls::bind(ext.get::<Images>())?;
            direct.inputs[2] = Some(adv_cpu::body::Input::Const(
                ext.get::<Images>().containing(entry).unwrap().base,
            ));
            direct.inputs[3] = Some(adv_cpu::body::Input::Const(
                ext.get::<Images>()
                    .0
                    .values()
                    .find(|image| image.name == "ntdll.dll")
                    .unwrap()
                    .base,
            ));
        }
        if name.starts_with("win32u.so!") {
            dib::bind(ext.get::<Images>())?;
            if let Some(image) = ext
                .try_get::<Images>()
                .and_then(|images| images.containing(entry))
                && direct.inputs[6] == Some(adv_cpu::body::Input::Const(0))
            {
                direct.inputs[6] = Some(adv_cpu::body::Input::Const(image.base));
            }
            if name.starts_with("win32u.so!halftone_") {
                direct.inputs[4] = Some(adv_cpu::body::Input::Mxcsr);
            }
        }
        if !name.ends_with("!d3dx_load_pixels_from_pixels") {
            sys.direct_bodies.insert(entry, direct);
        }
        ext.get_or_default::<Entries>().insert(index, entry, direct);
    }
    sys.redirects.insert(entry, (target, original.into()));
    if name == "kernelbase.dll!create_key" {
        sys.required_redirects.insert(entry);
        ext.get_or_default::<CreateKeyGuard>()
            .register(index, entry, entry.saturating_add(size));
    } else if d3dx_frame::is_required_wrap(name)
        || d3dcompiler::is_required_wrap(name)
        || imm::is_required_wrap(name)
        || dxva2::is_required_wrap(name)
        || media_source::required(name)
        || name == imports::NAME
    {
        sys.required_redirects.insert(entry);
    }
    Ok(())
}

/// Binds the body `name` to a library function a game image links statically,
/// after the caller proved the function (CODEC-CALL-4). `inputs` are its.
pub fn bind_static(
    cpu: &mut dyn Guest,
    sys: &mut Sys,
    ext: &mut Ext,
    name: &str,
    entry: u32,
    size: u32,
    inputs: [Option<adv_cpu::body::Input>; 7],
) -> Result<(), String> {
    bind_one(cpu, sys, ext, &format!("{name}@{entry:x}"), entry, size)?;
    let direct = sys
        .direct_bodies
        .get_mut(&entry)
        .ok_or("no direct body to give inputs")?;
    direct.inputs = inputs;
    let direct = *direct;
    for (at, body) in ext.get_or_default::<Entries>().0.iter_mut().flatten() {
        if *at == entry {
            *body = direct;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct CreateKeyFrame {
    ctx: adv_machine::CtxId,
    stack_hi: u32,
    ebp: u32,
    esp: u32,
    hkey: u32,
    len: u16,
    buf: u32,
}

#[derive(Clone, Copy, Default)]
struct CreateKeyRange {
    thunk: u32,
    entry: u32,
    end: u32,
}

struct CreateKeyGuard {
    ranges: [CreateKeyRange; 8],
    range_len: usize,
    frames: [CreateKeyFrame; 64],
    len: usize,
}

impl Default for CreateKeyGuard {
    fn default() -> Self {
        Self {
            ranges: [CreateKeyRange::default(); 8],
            range_len: 0,
            frames: [CreateKeyFrame::default(); 64],
            len: 0,
        }
    }
}

impl CreateKeyGuard {
    fn register(&mut self, thunk: u32, entry: u32, end: u32) {
        for slot in &mut self.ranges[..self.range_len] {
            if slot.thunk == thunk {
                slot.entry = entry;
                slot.end = end;
                return;
            }
        }
        if self.range_len == self.ranges.len() {
            self.ranges.copy_within(1.., 0);
            self.range_len -= 1;
        }
        self.ranges[self.range_len] = CreateKeyRange { thunk, entry, end };
        self.range_len += 1;
    }

    fn range_for(&self, thunk: u32) -> Option<(u32, u32)> {
        self.ranges[..self.range_len]
            .iter()
            .find(|slot| slot.thunk == thunk)
            .map(|slot| (slot.entry, slot.end))
    }
}

/// Guards Wine 11's `kernelbase.dll!create_key` against infinite self-recursion
/// when a hooked `NtCreateKey` returns `STATUS_OBJECT_NAME_NOT_FOUND` for a
/// single-component subkey (NAT-BODY-21).
///
/// Wine's `create_key(eax: retkey, edx: hkey, [esp+4]: name.Length,
/// [esp+8]: name.Buffer, ...)` starts with `push ebp; mov ebp, esp` (so a
/// live caller frame has `ebp == caller.esp - 4`) and uses caller cleanup.
/// When `create_key` calls itself directly with the exact same
/// `(hkey, name.Length, name.Buffer)` as its immediate live caller frame, it
/// made no progress and would recurse until stack overflow. Zero `*retkey` and
/// return `STATUS_OBJECT_NAME_NOT_FOUND`; every other call declines to the
/// trampoline before mutating guest memory.
fn create_key_guard(env: &mut Env<'_>) -> Option<u64> {
    use adv_cpu::backend::{GuestExt, Reg};
    let esp = env.cpu.reg(Reg::Esp);
    let ebp = env.cpu.reg(Reg::Ebp);
    let retkey = env.cpu.reg(Reg::Eax);
    let hkey = env.cpu.reg(Reg::Edx);
    let ret = env.cpu.read_u32(esp).ok()?;
    let name_len = (env.cpu.read_u32(esp.wrapping_add(4)).ok()? & 0xffff) as u16;
    let name_buf = env.cpu.read_u32(esp.wrapping_add(8)).ok()?;
    let ctx = env.context;
    let stack_hi = env.ctx().stack_hi;
    let thunk = env.thunk;
    let guard = env.ext.try_get_mut::<CreateKeyGuard>()?;
    let (entry, end) = guard.range_for(thunk)?;
    let in_self = (entry..end).contains(&ret);
    let mut kept = 0;
    let mut looping = false;
    for index in 0..guard.len {
        let frame = guard.frames[index];
        if frame.ctx == ctx && (frame.stack_hi != stack_hi || frame.esp <= esp) {
            continue;
        }
        if in_self
            && frame.ctx == ctx
            && frame.stack_hi == stack_hi
            && frame.ebp == ebp
            && frame.hkey == hkey
            && frame.len == name_len
            && frame.buf == name_buf
        {
            looping = true;
        }
        guard.frames[kept] = frame;
        kept += 1;
    }
    guard.len = kept;
    if looping {
        env.cpu.write_u32(retkey, 0).ok()?;
        return Some(u64::from(crate::status::OBJECT_NAME_NOT_FOUND));
    }
    if guard.len == guard.frames.len() {
        guard.frames.copy_within(1.., 0);
        guard.len -= 1;
    }
    guard.frames[guard.len] = CreateKeyFrame {
        ctx,
        stack_hi,
        ebp: esp.wrapping_sub(4),
        esp,
        hkey,
        len: name_len,
        buf: name_buf,
    };
    guard.len += 1;
    None
}

/// Places `code` followed by a jump to `resume` in the process's trampoline
/// pages, and returns its address.
fn trampoline(
    cpu: &mut dyn Guest,
    sys: &mut Sys,
    ext: &mut Ext,
    mut code: Vec<u8>,
    resume: u32,
) -> Result<u32, String> {
    code.push(0xe9);
    let trampolines = ext.get_or_default::<Trampolines>();
    if trampolines.page == 0 || trampolines.used + code.len() as u32 + 4 > PAGE {
        trampolines.page = sys
            .vm
            .alloc(cpu, PAGE, Prot::RWX)
            .map_err(|e| e.to_string())?;
        trampolines.used = 0;
    }
    let at = trampolines.page + trampolines.used;
    let next = at + code.len() as u32 + 4;
    code.extend_from_slice(&resume.wrapping_sub(next).to_le_bytes());
    cpu.write(at, &code).map_err(|e| e.to_string())?;
    trampolines.used = next - trampolines.page;
    Ok(at)
}

pub(super) fn trampoline_for(env: &mut Env<'_>) -> Option<u32> {
    env.ext
        .get_or_default::<Trampolines>()
        .by_thunk
        .get(&env.thunk)
        .copied()
}

/// The ordinary handler of a body's thunk, entered when the body declined:
/// the function runs from its trampoline with the caller's frame.
fn resume_original(env: &mut Env<'_>) -> Outcome {
    let Some(&trampoline) = env
        .ext
        .get_or_default::<Trampolines>()
        .by_thunk
        .get(&env.thunk)
    else {
        return Outcome::Fail("native body without a trampoline".into());
    };
    match env.checkpoint() {
        Ok(mut checkpoint) => {
            checkpoint.state.eip = trampoline;
            Outcome::ResumeExecution(checkpoint)
        }
        Err(error) => Outcome::Fail(error.to_string()),
    }
}

#[cfg(test)]
mod tests;
