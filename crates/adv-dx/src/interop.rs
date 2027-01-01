//! Assembly services for private guest storage and memory DC interoperation.
pub(crate) mod ddi;

use adv_abi::Env;
use adv_device::surface::PixelFormat;
use adv_machine::{ServiceEnv, ServiceOutcome};

/// Private DirectX allocations; memory freed through a Windows API uses that API instead.
#[derive(Clone, Copy)]
pub struct GuestAllocator {
    pub allocate: fn(&mut Env<'_>, u32) -> Option<u32>,
    pub free: fn(&mut Env<'_>, u32),
}

/// Architecture-neutral guest storage allocator over [`ServiceEnv`].
#[derive(Clone, Copy)]
pub struct ServiceAllocator {
    pub allocate: fn(&mut ServiceEnv<'_>, u32) -> Option<u64>,
    pub free: fn(&mut ServiceEnv<'_>, u64),
}

/// Real guest-visible storage, kept alive by the frontend's surface lease.
#[derive(Clone, Copy)]
pub struct DcSurface {
    /// Common software surface identity, when the storage belongs to that store.
    pub surface: Option<u32>,
    pub pixels: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: PixelFormat,
}

pub type DcCreated = Box<dyn FnOnce(&mut ServiceEnv<'_>, Result<u32, String>) -> ServiceOutcome>;
pub type DcFinished = Box<dyn FnOnce(&mut ServiceEnv<'_>, Result<(), String>) -> ServiceOutcome>;

/// Operations may call guest Windows interfaces and complete after calls or waits.
/// The frontend finishes GPU work/readback before create and uploads after flush.
/// Release ends GDI ownership; discard handles abandoned contexts/process teardown
/// without running guest code. Assemblies own any deferred teardown in that case.
#[derive(Clone, Copy)]
pub struct MemoryDc {
    pub create: fn(&mut ServiceEnv<'_>, DcSurface, DcCreated) -> ServiceOutcome,
    pub flush: fn(&mut ServiceEnv<'_>, u32, DcSurface, DcFinished) -> ServiceOutcome,
    pub release: fn(&mut ServiceEnv<'_>, u32, DcFinished) -> ServiceOutcome,
    pub discard: fn(&mut ServiceEnv<'_>, u32),
}
