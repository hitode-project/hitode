//! Factory, adapter and output method semantics.
use super::caps::{ADAPTERS, Adapter, Display};
use super::desc::{self, ModeRequest};
use super::object::{Kind, Notification, Object, PrivateData};
use super::state::{DeviceCall, DeviceOperation, Factory, Owner, State};
use super::{Error, abi::*};
use adv_abi::com::{IUNKNOWN, Iid, QueryError};
use adv_cpu::GuestMemExt;
use adv_machine::{CallAbi, ServiceEnv, ServiceOutcome, Wait};

pub(super) mod swap_chain;

#[derive(Clone, Copy)]
pub(super) enum VtableKind {
    Factory,
    Adapter,
    Output,
    SwapChain,
    Duplication,
}

const WIN64_FACTORY: &[&str] = &[
    "IDXGIFactory7::QueryInterface",
    "IDXGIFactory7::AddRef",
    "IDXGIFactory7::Release",
    "IDXGIFactory7::SetPrivateData",
    "IDXGIFactory7::SetPrivateDataInterface",
    "IDXGIFactory7::GetPrivateData",
    "IDXGIFactory7::GetParent",
    "IDXGIFactory7::EnumAdapters",
    "IDXGIFactory7::MakeWindowAssociation",
    "IDXGIFactory7::GetWindowAssociation",
    "IDXGIFactory7::CreateSwapChain",
    "IDXGIFactory7::CreateSoftwareAdapter",
    "IDXGIFactory7::EnumAdapters1",
    "IDXGIFactory7::IsCurrent",
    "IDXGIFactory7::IsWindowedStereoEnabled",
    "IDXGIFactory7::CreateSwapChainForHwnd",
    "IDXGIFactory7::CreateSwapChainForCoreWindow",
    "IDXGIFactory7::GetSharedResourceAdapterLuid",
    "IDXGIFactory7::RegisterStereoStatusWindow",
    "IDXGIFactory7::RegisterStereoStatusEvent",
    "IDXGIFactory7::UnregisterStereoStatus",
    "IDXGIFactory7::RegisterOcclusionStatusWindow",
    "IDXGIFactory7::RegisterOcclusionStatusEvent",
    "IDXGIFactory7::UnregisterOcclusionStatus",
    "IDXGIFactory7::CreateSwapChainForComposition",
    "IDXGIFactory7::GetCreationFlags",
    "IDXGIFactory7::EnumAdapterByLuid",
    "IDXGIFactory7::EnumWarpAdapter",
    "IDXGIFactory7::CheckFeatureSupport",
    "IDXGIFactory7::EnumAdapterByGpuPreference",
    "IDXGIFactory7::RegisterAdaptersChangedEvent",
    "IDXGIFactory7::UnregisterAdaptersChangedEvent",
];

const WIN64_ADAPTER: &[&str] = &[
    "IDXGIAdapter4::QueryInterface",
    "IDXGIAdapter4::AddRef",
    "IDXGIAdapter4::Release",
    "IDXGIAdapter4::SetPrivateData",
    "IDXGIAdapter4::SetPrivateDataInterface",
    "IDXGIAdapter4::GetPrivateData",
    "IDXGIAdapter4::GetParent",
    "IDXGIAdapter4::EnumOutputs",
    "IDXGIAdapter4::GetDesc",
    "IDXGIAdapter4::CheckInterfaceSupport",
    "IDXGIAdapter4::GetDesc1",
    "IDXGIAdapter4::GetDesc2",
    "IDXGIAdapter4::RegisterHardwareContentProtectionTeardownStatusEvent",
    "IDXGIAdapter4::UnregisterHardwareContentProtectionTeardownStatus",
    "IDXGIAdapter4::QueryVideoMemoryInfo",
    "IDXGIAdapter4::SetVideoMemoryReservation",
    "IDXGIAdapter4::RegisterVideoMemoryBudgetChangeNotificationEvent",
    "IDXGIAdapter4::UnregisterVideoMemoryBudgetChangeNotification",
    "IDXGIAdapter4::GetDesc3",
];

const WIN64_OUTPUT: &[&str] = &[
    "IDXGIOutput6::QueryInterface",
    "IDXGIOutput6::AddRef",
    "IDXGIOutput6::Release",
    "IDXGIOutput6::SetPrivateData",
    "IDXGIOutput6::SetPrivateDataInterface",
    "IDXGIOutput6::GetPrivateData",
    "IDXGIOutput6::GetParent",
    "IDXGIOutput6::GetDesc",
    "IDXGIOutput6::GetDisplayModeList",
    "IDXGIOutput6::FindClosestMatchingMode",
    "IDXGIOutput6::WaitForVBlank",
    "IDXGIOutput6::TakeOwnership",
    "IDXGIOutput6::ReleaseOwnership",
    "IDXGIOutput6::GetGammaControlCapabilities",
    "IDXGIOutput6::SetGammaControl",
    "IDXGIOutput6::GetGammaControl",
    "IDXGIOutput6::SetDisplaySurface",
    "IDXGIOutput6::GetDisplaySurfaceData",
    "IDXGIOutput6::GetFrameStatistics",
    "IDXGIOutput6::GetDisplayModeList1",
    "IDXGIOutput6::FindClosestMatchingMode1",
    "IDXGIOutput6::GetDisplaySurfaceData1",
    "IDXGIOutput6::DuplicateOutput",
    "IDXGIOutput6::SupportsOverlays",
    "IDXGIOutput6::CheckOverlaySupport",
    "IDXGIOutput6::CheckOverlayColorSpaceSupport",
    "IDXGIOutput6::DuplicateOutput1",
    "IDXGIOutput6::GetDesc1",
    "IDXGIOutput6::CheckHardwareCompositionSupport",
];

const WIN64_SWAP_CHAIN: &[&str] = &[
    "IDXGISwapChain2::QueryInterface",
    "IDXGISwapChain2::AddRef",
    "IDXGISwapChain2::Release",
    "IDXGISwapChain2::SetPrivateData",
    "IDXGISwapChain2::SetPrivateDataInterface",
    "IDXGISwapChain2::GetPrivateData",
    "IDXGISwapChain2::GetParent",
    "IDXGISwapChain2::GetDevice",
    "IDXGISwapChain2::Present",
    "IDXGISwapChain2::GetBuffer",
    "IDXGISwapChain2::SetFullscreenState",
    "IDXGISwapChain2::GetFullscreenState",
    "IDXGISwapChain2::GetDesc",
    "IDXGISwapChain2::ResizeBuffers",
    "IDXGISwapChain2::ResizeTarget",
    "IDXGISwapChain2::GetContainingOutput",
    "IDXGISwapChain2::GetFrameStatistics",
    "IDXGISwapChain2::GetLastPresentCount",
    "IDXGISwapChain2::GetDesc1",
    "IDXGISwapChain2::GetFullscreenDesc",
    "IDXGISwapChain2::GetHwnd",
    "IDXGISwapChain2::GetCoreWindow",
    "IDXGISwapChain2::Present1",
    "IDXGISwapChain2::IsTemporaryMonoSupported",
    "IDXGISwapChain2::GetRestrictToOutput",
    "IDXGISwapChain2::SetBackgroundColor",
    "IDXGISwapChain2::GetBackgroundColor",
    "IDXGISwapChain2::SetRotation",
    "IDXGISwapChain2::GetRotation",
    "IDXGISwapChain2::SetSourceSize",
    "IDXGISwapChain2::GetSourceSize",
    "IDXGISwapChain2::SetMaximumFrameLatency",
    "IDXGISwapChain2::GetMaximumFrameLatency",
    "IDXGISwapChain2::GetFrameLatencyWaitableObject",
    "IDXGISwapChain2::SetMatrixTransform",
    "IDXGISwapChain2::GetMatrixTransform",
];

const WIN64_DUPLICATION: &[&str] = &[
    "IDXGIOutputDuplication::QueryInterface",
    "IDXGIOutputDuplication::AddRef",
    "IDXGIOutputDuplication::Release",
    "IDXGIOutputDuplication::SetPrivateData",
    "IDXGIOutputDuplication::SetPrivateDataInterface",
    "IDXGIOutputDuplication::GetPrivateData",
    "IDXGIOutputDuplication::GetParent",
    "IDXGIOutputDuplication::GetDesc",
    "IDXGIOutputDuplication::AcquireNextFrame",
    "IDXGIOutputDuplication::GetFrameDirtyRects",
    "IDXGIOutputDuplication::GetFrameMoveRects",
    "IDXGIOutputDuplication::GetFramePointerShape",
    "IDXGIOutputDuplication::MapDesktopSurface",
    "IDXGIOutputDuplication::UnMapDesktopSurface",
    "IDXGIOutputDuplication::ReleaseFrame",
];

impl VtableKind {
    fn win32(self, state: &State) -> u32 {
        match self {
            Self::Factory => state.factory_vtable,
            Self::Adapter => state.adapter_vtable,
            Self::Output => state.output_vtable,
            Self::SwapChain => state.swap_chain_vtable,
            Self::Duplication => state.duplication_vtable,
        }
    }

    fn win64(self) -> &'static [&'static str] {
        match self {
            Self::Factory => WIN64_FACTORY,
            Self::Adapter => WIN64_ADAPTER,
            Self::Output => WIN64_OUTPUT,
            Self::SwapChain => WIN64_SWAP_CHAIN,
            Self::Duplication => WIN64_DUPLICATION,
        }
    }
}

impl From<QueryError> for Error {
    fn from(error: QueryError) -> Self {
        match error {
            QueryError::InvalidObject => Self::InvalidCall,
            QueryError::NoInterface => Self::NoInterface,
            QueryError::ReferenceLimit => Self::OutOfMemory,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FactoryOrigin {
    Legacy,
    Version1,
    Device,
}

impl FactoryOrigin {
    fn interfaces(self) -> impl Iterator<Item = Iid> {
        [
            (IID_IDXGIFACTORY, true),
            (IID_IDXGIFACTORY1, self != Self::Legacy),
            (IID_IDXGIFACTORY2, true),
            (IID_IDXGIFACTORY3, self == Self::Device),
            (IID_IDXGIFACTORY4, self == Self::Device),
            (IID_IDXGIFACTORY5, self == Self::Device),
            (IID_IDXGIFACTORY6, self == Self::Device),
            (IID_IDXGIFACTORY7, self == Self::Device),
        ]
        .into_iter()
        .filter_map(|(iid, enabled)| enabled.then_some(iid))
    }
}

const ADAPTER_INTERFACES: [Iid; 5] = [
    IID_IDXGIADAPTER,
    IID_IDXGIADAPTER1,
    IID_IDXGIADAPTER2,
    IID_IDXGIADAPTER3,
    IID_IDXGIADAPTER4,
];
const OUTPUT_INTERFACES: [Iid; 7] = [
    IID_IDXGIOUTPUT,
    IID_IDXGIOUTPUT1,
    IID_IDXGIOUTPUT2,
    IID_IDXGIOUTPUT3,
    IID_IDXGIOUTPUT4,
    IID_IDXGIOUTPUT5,
    IID_IDXGIOUTPUT6,
];

pub(super) fn create_factory(
    env: &mut ServiceEnv<'_>,
    origin: FactoryOrigin,
    iid: Iid,
) -> Result<u32, Error> {
    // Win64 uses the same interface set for versioned factories and devices.
    let origin = if origin == FactoryOrigin::Version1 && env.is_64() {
        FactoryOrigin::Device
    } else {
        origin
    };
    if !matches!(iid, IUNKNOWN | IID_IDXGIOBJECT)
        && !origin.interfaces().any(|supported| supported == iid)
    {
        return Err(Error::NoInterface);
    }
    create(
        env,
        VtableKind::Factory,
        Kind::Factory(Factory::default()),
        None,
        origin.interfaces(),
    )
}

/// Create an object that holds a reference to `parent`. Nothing is left behind
/// if that, or the object itself, cannot be had.
pub(super) fn create(
    env: &mut ServiceEnv<'_>,
    vtable: VtableKind,
    kind: Kind,
    parent: Option<u32>,
    interfaces: impl IntoIterator<Item = Iid>,
) -> Result<u32, Error> {
    if let Some(parent) = parent {
        retain(env, parent)?;
    }
    let created = publish(env, vtable, kind, parent, interfaces);
    if let (Err(_), Some(parent)) = (&created, parent) {
        release(env, parent);
    }
    created
}

/// [`create`], taking over a reference to `parent` on success.
fn publish(
    env: &mut ServiceEnv<'_>,
    vtable: VtableKind,
    kind: Kind,
    parent: Option<u32>,
    interfaces: impl IntoIterator<Item = Iid>,
) -> Result<u32, Error> {
    let com = env.ext.get::<State>().com;
    let pointer = if env.is_64() {
        crate::win64::ComArena64::alloc_interface(env, "dxgi.dll", vtable.win64())
            .ok_or(Error::OutOfMemory)?
    } else {
        let vtable_addr = vtable.win32(env.ext.get::<State>());
        let pointer = if let Some((vm, cpu)) = env.vm.as_win32_mut() {
            let heaps = env.ext.get_mut::<adv_os::Heaps>();
            heaps.alloc(cpu, vm, heaps.process_heap, 4, false)
        } else {
            env.vm.alloc_low(4).ok()
        }
        .ok_or(Error::OutOfMemory)?;
        if env
            .vm
            .mem_mut()
            .write_u32(u64::from(pointer), vtable_addr)
            .is_err()
        {
            free(env, pointer);
            return Err(Error::OutOfMemory);
        }
        pointer
    };
    let object = Object {
        kind,
        parent,
        private: Default::default(),
        notifications: Default::default(),
        next_cookie: 1,
    };
    let Some(identity) = com.create(
        &mut env.services.objects,
        pointer.into(),
        IID_IDXGIOBJECT,
        object,
    ) else {
        free(env, pointer);
        return Err(Error::OutOfMemory);
    };
    for iid in interfaces {
        assert!(com.register_interface(&mut env.services.objects, identity, iid, pointer.into()));
    }
    Ok(pointer)
}

fn free(env: &mut ServiceEnv<'_>, pointer: u32) {
    if crate::win64::ComArena64::free_interface(env.ext, pointer) {
        return;
    }
    if let Some((vm, cpu)) = env.vm.as_win32_mut() {
        let heaps = env.ext.get_mut::<adv_os::Heaps>();
        heaps.free(cpu, vm, heaps.process_heap, pointer);
        return;
    }
    env.vm.free_storage(u64::from(pointer));
}

pub(super) fn object<'a>(env: &'a ServiceEnv<'_>, this: u32) -> Result<&'a Object, Error> {
    env.ext
        .get::<State>()
        .com
        .get(&env.services.objects, this.into())
        .ok_or(Error::InvalidCall)
}

/// Settle that `this` is a factory, which becomes the parent of what it makes.
pub(super) fn check_factory(env: &ServiceEnv<'_>, this: u32) -> Result<(), Error> {
    match object(env, this)?.kind {
        Kind::Factory(_) => Ok(()),
        Kind::Adapter(_) | Kind::Output | Kind::SwapChain(_) | Kind::Duplication(_) => {
            Err(Error::InvalidCall)
        }
    }
}

pub(super) fn object_mut<'a>(
    env: &'a mut ServiceEnv<'_>,
    this: u32,
) -> Result<&'a mut Object, Error> {
    env.ext
        .get::<State>()
        .com
        .get_mut(&mut env.services.objects, this.into())
        .ok_or(Error::InvalidCall)
}

pub(super) fn query(env: &mut ServiceEnv<'_>, this: u32, iid: Iid) -> Result<u32, Error> {
    Ok(env
        .ext
        .get::<State>()
        .com
        .query::<Object>(&mut env.services.objects, this.into(), iid)? as u32)
}

pub(super) fn parent(env: &mut ServiceEnv<'_>, this: u32, iid: Iid) -> Result<u32, Error> {
    let parent = object(env, this)?.parent.ok_or(Error::NoInterface)?;
    query(env, parent, iid)
}

pub(super) fn add_ref(env: &mut ServiceEnv<'_>, this: u32) -> u32 {
    env.ext
        .get::<State>()
        .com
        .add_ref::<Object>(&mut env.services.objects, this.into())
        .unwrap_or(0)
}

/// Take a reference that something will keep, unless `this` has no more to give.
pub(super) fn retain(env: &mut ServiceEnv<'_>, this: u32) -> Result<(), Error> {
    object(env, this)?;
    match add_ref(env, this) {
        0 => Err(Error::OutOfMemory),
        _ => Ok(()),
    }
}

pub(super) fn release(env: &mut ServiceEnv<'_>, this: u32) -> ServiceOutcome {
    let mut interfaces = Vec::new();
    let mut interfaces64 = Vec::new();
    let refs = destroy(env, this, &mut interfaces, &mut interfaces64);
    debug_assert!(interfaces64.is_empty());
    release_interfaces(env, interfaces, refs)
}

pub(super) fn destroy64(env: &mut ServiceEnv<'_>, this: u32) -> (u32, Vec<u32>, Vec<u64>) {
    let mut interfaces = Vec::new();
    let mut interfaces64 = Vec::new();
    let refs = destroy(env, this, &mut interfaces, &mut interfaces64);
    (refs, interfaces, interfaces64)
}

fn destroy(
    env: &mut ServiceEnv<'_>,
    this: u32,
    interfaces: &mut Vec<u32>,
    interfaces64: &mut Vec<u64>,
) -> u32 {
    let com = env.ext.get::<State>().com;
    let Some(released) = com.release::<Object>(&mut env.services.objects, this.into()) else {
        return 0;
    };
    if let Some(destroyed) = released.destroyed {
        for pointer in destroyed.interfaces {
            free(env, pointer as u32);
        }
        for value in destroyed.value.private.into_values() {
            match value {
                PrivateData::Interface(pointer) => interfaces.push(pointer),
                PrivateData::Interface64(pointer) => interfaces64.push(pointer),
                PrivateData::Bytes(_) => (),
            }
        }
        match destroyed.value.kind {
            Kind::SwapChain(chain) => {
                if chain.fullscreen.Windowed == 0 {
                    release_output(env, this, interfaces);
                }
                chain.destroy(env, this, interfaces, interfaces64);
            }
            Kind::Duplication(duplication) => {
                env.ext.get_mut::<State>().output.duplicating = false;
                interfaces.push(duplication.device);
            }
            Kind::Output => release_output(env, this, interfaces),
            Kind::Factory(_) | Kind::Adapter(_) => (),
        }
        if let Some(parent) = destroyed.value.parent {
            destroy(env, parent, interfaces, interfaces64);
        }
    }
    released.references
}

pub(super) fn release_interfaces_all(
    env: &mut ServiceEnv<'_>,
    mut interfaces64: Vec<u64>,
    interfaces: Vec<u32>,
    result: u32,
) -> ServiceOutcome {
    while let Some(pointer) = interfaces64.pop() {
        if pointer == 0 {
            continue;
        }
        return unknown_call64(env, pointer, 2, move |env| {
            release_interfaces_all(env, interfaces64, interfaces, result)
        });
    }
    release_interfaces(env, interfaces, result)
}

pub(super) fn release_interfaces(
    env: &mut ServiceEnv<'_>,
    mut interfaces: Vec<u32>,
    result: u32,
) -> ServiceOutcome {
    match interfaces.pop() {
        Some(pointer) => unknown_call(env, pointer, 2, move |env| {
            release_interfaces(env, interfaces, result)
        }),
        None => ServiceOutcome::Return(result),
    }
}

fn unknown_call64(
    env: &mut ServiceEnv<'_>,
    pointer: u64,
    slot: u32,
    then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let target = env
        .vm
        .mem()
        .read_u64(pointer)
        .and_then(|vtable| env.vm.mem().read_u64(vtable + u64::from(slot) * 8));
    let Ok(target) = target else {
        return ServiceOutcome::Return(Error::InvalidCall.hresult());
    };
    ServiceOutcome::call(target, CallAbi::Windows, [pointer], move |env, _| then(env))
}

fn unknown_call(
    env: &mut ServiceEnv<'_>,
    pointer: u32,
    slot: u32,
    then: impl FnOnce(&mut ServiceEnv<'_>) -> ServiceOutcome + 'static,
) -> ServiceOutcome {
    let target = if env.is_64() {
        env.vm
            .mem()
            .read_u64(u64::from(pointer))
            .and_then(|vtable| env.vm.mem().read_u64(vtable + u64::from(slot) * 8))
    } else {
        env.vm
            .mem()
            .read_u32(u64::from(pointer))
            .and_then(|vtable| {
                env.vm
                    .mem()
                    .read_u32(u64::from(vtable) + u64::from(slot) * 4)
            })
            .map(u64::from)
    };
    let Ok(target) = target else {
        return ServiceOutcome::Return(Error::InvalidCall.hresult());
    };
    ServiceOutcome::call(
        target,
        CallAbi::Windows,
        [u64::from(pointer)],
        move |env, _| then(env),
    )
}

pub(super) fn store_private(
    env: &mut ServiceEnv<'_>,
    this: u32,
    iid: Iid,
    value: Option<PrivateData>,
) -> ServiceOutcome {
    let Ok(object) = object_mut(env, this) else {
        return match value {
            Some(PrivateData::Interface(pointer)) => unknown_call(env, pointer, 2, |_| {
                ServiceOutcome::Return(Error::InvalidCall.hresult())
            }),
            Some(PrivateData::Bytes(_) | PrivateData::Interface64(_)) | None => {
                ServiceOutcome::Return(Error::InvalidCall.hresult())
            }
        };
    };
    let old = match value {
        Some(value) => object.private.insert(iid, value),
        None => {
            let Some(old) = object.private.remove(&iid) else {
                return ServiceOutcome::Return(1);
            };
            Some(old)
        }
    };
    match old {
        Some(PrivateData::Interface(pointer)) => {
            unknown_call(env, pointer, 2, |_| ServiceOutcome::Return(0))
        }
        Some(PrivateData::Bytes(_) | PrivateData::Interface64(_)) | None => {
            ServiceOutcome::Return(0)
        }
    }
}

/// Store or remove private data on `this` for a 64-bit caller, returning any
/// replaced 64-bit interface to release, or `Ok((1, None))` when removing an
/// absent key.
pub(super) fn swap_private64(
    env: &mut ServiceEnv<'_>,
    this: u32,
    iid: Iid,
    value: Option<PrivateData>,
) -> Result<(u32, Option<u64>), Error> {
    let object = object_mut(env, this)?;
    let old = match value {
        Some(value) => object.private.insert(iid, value),
        None => {
            let Some(old) = object.private.remove(&iid) else {
                return Ok((1, None));
            };
            Some(old)
        }
    };
    let replaced = match old {
        Some(PrivateData::Interface64(pointer)) => Some(pointer),
        Some(PrivateData::Bytes(_) | PrivateData::Interface(_)) | None => None,
    };
    Ok((0, replaced))
}

pub(super) fn store_interface(
    env: &mut ServiceEnv<'_>,
    this: u32,
    iid: Iid,
    pointer: u32,
) -> ServiceOutcome {
    if pointer == 0 {
        return store_private(env, this, iid, None);
    }
    if let Err(error) = object(env, this) {
        return ServiceOutcome::Return(error.hresult());
    }
    unknown_call(env, pointer, 1, move |env| {
        store_private(env, this, iid, Some(PrivateData::Interface(pointer)))
    })
}

pub(super) fn private(env: &ServiceEnv<'_>, this: u32, iid: Iid) -> Result<PrivateData, Error> {
    match object(env, this)?
        .private
        .get(&iid)
        .ok_or(Error::NotFound)?
    {
        PrivateData::Bytes(bytes) => Ok(PrivateData::Bytes(bytes.clone())),
        PrivateData::Interface(pointer) => Ok(PrivateData::Interface(*pointer)),
        PrivateData::Interface64(pointer) => Ok(PrivateData::Interface64(*pointer)),
    }
}

pub(super) fn retain_private(env: &mut ServiceEnv<'_>, pointer: u32) -> ServiceOutcome {
    unknown_call(env, pointer, 1, |_| ServiceOutcome::Return(0))
}

pub(super) fn enum_adapter(
    env: &mut ServiceEnv<'_>,
    factory: u32,
    adapter: Adapter,
) -> Result<u32, Error> {
    check_factory(env, factory)?;
    create(
        env,
        VtableKind::Adapter,
        Kind::Adapter(adapter),
        Some(factory),
        ADAPTER_INTERFACES,
    )
}

/// [`enum_adapter`] for a caller that names the interface it wants, which is
/// refused before a missing adapter.
pub(super) fn enum_adapter_as(
    env: &mut ServiceEnv<'_>,
    factory: u32,
    adapter: Result<Adapter, Error>,
    iid: Iid,
) -> Result<u32, Error> {
    if !ADAPTER_INTERFACES.contains(&iid) && !matches!(iid, IID_IDXGIOBJECT | IUNKNOWN) {
        return Err(Error::NoInterface);
    }
    enum_adapter(env, factory, adapter?)
}

pub(super) fn enum_output(env: &mut ServiceEnv<'_>, this: u32, index: u32) -> Result<u32, Error> {
    if index != 0 || adapter(env, this)? != Adapter::Hardware || display(env).is_none() {
        return Err(Error::NotFound);
    }
    create(
        env,
        VtableKind::Output,
        Kind::Output,
        Some(this),
        OUTPUT_INTERFACES,
    )
}

pub(super) fn adapter(env: &ServiceEnv<'_>, this: u32) -> Result<Adapter, Error> {
    match object(env, this)?.kind {
        Kind::Adapter(adapter) => Ok(adapter),
        Kind::Factory(_) | Kind::Output | Kind::SwapChain(_) | Kind::Duplication(_) => {
            Err(Error::InvalidCall)
        }
    }
}

pub(super) fn adapter_desc(env: &ServiceEnv<'_>, this: u32) -> Result<DXGI_ADAPTER_DESC2, Error> {
    Ok(adapter(env, this)?.description(&env.ext.get::<State>().provider.adapter))
}

pub(super) fn adapter_at(index: u32) -> Result<Adapter, Error> {
    ADAPTERS.get(index as usize).copied().ok_or(Error::NotFound)
}

/// Every preference of `DXGI_GPU_PREFERENCE` keeps the enumeration order.
pub(super) fn adapter_by_preference(index: u32, preference: u32) -> Result<Adapter, Error> {
    match preference {
        0..=2 => adapter_at(index),
        _ => Err(Error::InvalidArgument),
    }
}

pub(super) fn adapter_by_luid(env: &ServiceEnv<'_>, luid: u64) -> Result<Adapter, Error> {
    let adapter_info = &env.ext.get::<State>().provider.adapter;
    ADAPTERS
        .into_iter()
        .find(|adapter| {
            let candidate = adapter.description(adapter_info).AdapterLuid;
            u64::from(candidate.LowPart) | (u64::from(candidate.HighPart as u32) << 32) == luid
        })
        .ok_or(Error::NotFound)
}

pub(super) fn interface_support(env: &ServiceEnv<'_>, this: u32, iid: Iid) -> Result<u64, Error> {
    let adapter = adapter(env, this)?;
    if !matches!(iid, IID_IDXGIDEVICE | IID_ID3D10DEVICE) {
        return Err(Error::Unsupported);
    }
    Ok(match adapter {
        Adapter::Hardware => env.ext.get::<State>().provider.adapter.driver_version,
        Adapter::Software | Adapter::Null => 0,
    })
}

pub(super) fn associate_window(
    env: &mut ServiceEnv<'_>,
    this: u32,
    window: u32,
    flags: u32,
) -> Result<(), Error> {
    if flags & !7 != 0
        || (window != 0
            && !(env.ext.get::<State>().provider.window_exists)(
                env.ext,
                &env.services.objects,
                window,
            ))
    {
        return Err(Error::InvalidCall);
    }
    let Kind::Factory(factory) = &mut object_mut(env, this)?.kind else {
        return Err(Error::InvalidCall);
    };
    factory.window = (window != 0).then_some(window);
    factory.window_flags = if window == 0 { 0 } else { flags };
    Ok(())
}

pub(super) fn window(env: &ServiceEnv<'_>, this: u32) -> Result<u32, Error> {
    let Kind::Factory(factory) = &object(env, this)?.kind else {
        return Err(Error::InvalidCall);
    };
    Ok(factory.window.unwrap_or_default())
}

fn display(env: &ServiceEnv<'_>) -> Option<Display> {
    (env.ext.get::<State>().provider.display)(env.ext, env.context)
}

pub(super) fn output_display(env: &ServiceEnv<'_>, this: u32) -> Result<Display, Error> {
    if !matches!(object(env, this)?.kind, Kind::Output) {
        return Err(Error::InvalidCall);
    }
    display(env).ok_or(Error::NotFound)
}

pub(super) fn mode_list(
    env: &ServiceEnv<'_>,
    this: u32,
    request: ModeRequest,
) -> Result<Vec<DXGI_MODE_DESC1>, Error> {
    Ok(output_display(env, this)?
        .modes
        .into_iter()
        .filter(|mode| request.includes(mode))
        .map(|mode| desc::mode_desc(mode, request.format))
        .collect())
}

pub(super) fn closest(
    env: &ServiceEnv<'_>,
    this: u32,
    request: DXGI_MODE_DESC1,
) -> Result<DXGI_MODE_DESC1, Error> {
    let display = output_display(env, this)?;
    let [left, top, right, bottom] = display.physical_rect;
    let (width, height) = if request.Width == 0 {
        ((right - left) as u32, (bottom - top) as u32)
    } else {
        (request.Width, request.Height)
    };
    let refresh = |r: DXGI_RATIONAL| f64::from(r.Numerator) / f64::from(r.Denominator);
    display
        .modes
        .into_iter()
        .filter(|mode| matches!(request.Format, 28 | 87) && mode.stereo == (request.Stereo != 0))
        .map(|mode| desc::mode_desc(mode, request.Format))
        .min_by_key(|mode| {
            let distance =
                u64::from(mode.Width.abs_diff(width)) + u64::from(mode.Height.abs_diff(height));
            let scanline =
                request.ScanlineOrdering != 0 && mode.ScanlineOrdering != request.ScanlineOrdering;
            let scaling = request.Scaling != 0 && mode.Scaling != request.Scaling;
            let hz = if request.RefreshRate.Denominator == 0 {
                0.0
            } else {
                (refresh(mode.RefreshRate) - refresh(request.RefreshRate)).abs()
            };
            (distance, scanline, scaling, hz.to_bits())
        })
        .ok_or(Error::NotFound)
}

pub(super) fn wait_vblank(env: &mut ServiceEnv<'_>, this: u32) -> ServiceOutcome {
    if let Err(error) = output_display(env, this) {
        return ServiceOutcome::Return(error.hresult());
    }
    match (env.ext.get::<State>().provider.next_vblank)(env.ext) {
        Some(delay) => {
            env.services.mark_exact_deadline();
            ServiceOutcome::block(
                Wait::Until(env.services.clock.now_us() + delay.as_micros() as u64),
                |_, _| ServiceOutcome::Return(0),
            )
        }
        None => ServiceOutcome::Return(0),
    }
}

pub(super) fn video_memory(
    env: &ServiceEnv<'_>,
    this: u32,
    node: u32,
    segment: u32,
) -> Result<DXGI_QUERY_VIDEO_MEMORY_INFO, Error> {
    adapter(env, this)?;
    if node != 0 || segment > 1 {
        return Err(Error::InvalidCall);
    }
    // The adapter's descriptive memory figures are not enforceable budgets.
    Ok(DXGI_QUERY_VIDEO_MEMORY_INFO::default())
}

pub(super) fn reserve_memory(
    env: &ServiceEnv<'_>,
    this: u32,
    node: u32,
    segment: u32,
    amount: u64,
) -> Result<(), Error> {
    let memory = video_memory(env, this, node, segment)?;
    if amount > memory.AvailableForReservation {
        return Err(Error::InvalidArgument);
    }
    Ok(())
}

pub(super) fn register_notification(
    env: &mut ServiceEnv<'_>,
    this: u32,
    notification: Notification,
    handle: u32,
    window: bool,
) -> Result<u32, Error> {
    let valid = if window {
        (env.ext.get::<State>().provider.window_exists)(env.ext, &env.services.objects, handle)
    } else {
        matches!(
            env.services.objects.get(handle),
            Some(adv_machine::Object::Event { .. })
        )
    };
    if !valid {
        return Err(Error::InvalidCall);
    }
    let object = object_mut(env, this)?;
    let cookie = object.next_cookie;
    object.next_cookie += 1;
    object.notifications.insert(cookie, notification);
    // Adapter, memory, stereo and occlusion facts are fixed by the current virtual
    // profile. These subscriptions have no transitions to signal in this front.
    Ok(cookie)
}

pub(super) fn unregister_notification(
    env: &mut ServiceEnv<'_>,
    this: u32,
    notification: Notification,
    cookie: u32,
) -> Result<(), Error> {
    let object = object_mut(env, this)?;
    if object.notifications.get(&cookie) != Some(&notification) {
        return Err(Error::NotFound);
    }
    object.notifications.remove(&cookie);
    Ok(())
}

pub(super) fn claim_output(
    env: &mut ServiceEnv<'_>,
    claimant: u32,
    device: u32,
    direct: bool,
) -> Result<(), Error> {
    if let Some(owner) = &env.ext.get::<State>().output.owner {
        return if owner.claimant == claimant || direct && owner.device == device {
            Ok(())
        } else {
            Err(Error::Unavailable)
        };
    }
    let buffers = env.ext.get::<super::swap::Services>().buffers;
    if direct {
        buffers.retain_device(env, device)?;
    }
    if !crate::ddraw::front::modes::set_modern_exclusive(env.ext, claimant, true) {
        if direct {
            buffers.drop_device_ref(env, device);
        }
        return Err(Error::Unavailable);
    }
    let output = &mut env.ext.get_mut::<State>().output;
    output.owner = Some(Owner {
        claimant,
        device,
        retained: direct,
    });
    output.epoch += 1;
    Ok(())
}

pub(super) fn release_output(env: &mut ServiceEnv<'_>, claimant: u32, interfaces: &mut Vec<u32>) {
    let output = &mut env.ext.get_mut::<State>().output;
    if output
        .owner
        .as_ref()
        .is_some_and(|owner| owner.claimant == claimant)
    {
        let owner = output.owner.take().unwrap();
        output.gamma = None;
        output.epoch += 1;
        crate::ddraw::front::modes::set_modern_exclusive(env.ext, claimant, false);
        if owner.retained {
            interfaces.push(owner.device);
        }
    }
}

pub(super) fn output_mode_changed(ext: &mut adv_machine::Ext) {
    ext.get_mut::<State>().output.epoch += 1;
}

pub(super) fn device(env: &mut ServiceEnv<'_>, call: DeviceCall) -> ServiceOutcome {
    if let Some(devices) = env.ext.get::<State>().provider.devices {
        return devices.invoke(env, call);
    }
    device_unavailable(call.operation)
}

pub(super) fn device_unavailable(operation: DeviceOperation) -> ServiceOutcome {
    let error = match operation {
        DeviceOperation::CreateSwapChain
        | DeviceOperation::CreateSwapChainForHwnd
        | DeviceOperation::CreateSwapChainForCoreWindow
        | DeviceOperation::CreateSwapChainForComposition
        | DeviceOperation::DuplicateOutput
        | DeviceOperation::DuplicateOutput1 => Error::InvalidArgument,
        DeviceOperation::GetSharedResourceAdapterLuid => Error::InvalidSharedHandle,
        DeviceOperation::ReleaseOwnership => return ServiceOutcome::Return(0),
        DeviceOperation::TakeOwnership
        | DeviceOperation::GetGammaControlCapabilities
        | DeviceOperation::SetGammaControl
        | DeviceOperation::GetGammaControl
        | DeviceOperation::SetDisplaySurface
        | DeviceOperation::GetDisplaySurfaceData
        | DeviceOperation::GetDisplaySurfaceData1 => Error::Unavailable,
    };
    ServiceOutcome::Return(error.hresult())
}
