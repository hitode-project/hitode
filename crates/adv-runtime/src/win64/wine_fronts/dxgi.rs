//! Win64 DXGI discovery. COM slots, display modes and adapter identities
//! come from the same DXGI front as Win32. Handles and SIZE_T are 64 bit.
use super::*;
use adv_abi::{
    com::{IUNKNOWN, Iid},
    gfx_iids::*,
};
use adv_dx::dxgi::{
    self, Error,
    caps::{ADAPTERS, Adapter, AdapterInfo},
};

const INVALID: u64 = 0x887a0001;
const POINTER: u64 = 0x80004003;
const NO_INTERFACE: u64 = 0x80004002;
const NOT_FOUND: u64 = 0x887a0002;
const UNSUPPORTED: u64 = 0x887a0004;

#[derive(Clone, Copy)]
enum Kind {
    Factory { legacy: bool },
    Adapter(Adapter),
    Output,
}

impl Kind {
    fn interface(self) -> &'static str {
        match self {
            Self::Factory { .. } => "IDXGIFactory7",
            Self::Adapter(_) => "IDXGIAdapter4",
            Self::Output => "IDXGIOutput6",
        }
    }
    fn supports(self, iid: Iid) -> bool {
        matches!(iid, IUNKNOWN | IID_IDXGIOBJECT)
            || match self {
                Self::Factory { legacy } => {
                    matches!(
                        iid,
                        IID_IDXGIFACTORY
                            | IID_IDXGIFACTORY2
                            | IID_IDXGIFACTORY3
                            | IID_IDXGIFACTORY4
                            | IID_IDXGIFACTORY5
                            | IID_IDXGIFACTORY6
                            | IID_IDXGIFACTORY7
                    ) || (!legacy && iid == IID_IDXGIFACTORY1)
                }
                Self::Adapter(_) => matches!(
                    iid,
                    IID_IDXGIADAPTER
                        | IID_IDXGIADAPTER1
                        | IID_IDXGIADAPTER2
                        | IID_IDXGIADAPTER3
                        | IID_IDXGIADAPTER4
                ),
                Self::Output => matches!(
                    iid,
                    IID_IDXGIOUTPUT
                        | IID_IDXGIOUTPUT1
                        | IID_IDXGIOUTPUT2
                        | IID_IDXGIOUTPUT3
                        | IID_IDXGIOUTPUT4
                        | IID_IDXGIOUTPUT5
                        | IID_IDXGIOUTPUT6
                ),
            }
    }
}
pub(super) struct Object {
    kind: Kind,
    refs: u32,
    parent: u64,
    window: u64,
}
pub(in crate::win64) fn dxgi_calls() -> impl Iterator<Item = FrontCall> {
    let mut seen = HashSet::new();
    [
        "CreateDXGIFactory",
        "CreateDXGIFactory1",
        "CreateDXGIFactory2",
        "DXGID3D10CreateDevice",
    ]
    .into_iter()
    .chain(dxgi::enumeration_slots().map(|(_, method)| method))
    .filter(move |&method| seen.insert(method))
    .map(FrontCall::Dxgi)
}

fn put(m: &mut GuestAddressSpace, out: u64, bytes: &[u8]) -> u64 {
    if out == 0 || m.write(out, bytes).is_err() {
        POINTER
    } else {
        0
    }
}
fn iid(m: &GuestAddressSpace, p: u64) -> Option<Iid> {
    let mut id = [0; 16];
    m.read(p, &mut id).ok()?;
    Some(id)
}

impl Fronts {
    fn dxgi_object(
        &mut self,
        m: &mut GuestAddressSpace,
        kind: Kind,
        parent: u64,
        out: u64,
    ) -> Result<u64, String> {
        if put(m, out, &[0; 8]) != 0 {
            return Ok(POINTER);
        }
        let slots: Vec<_> = dxgi::enumeration_slots()
            .filter(|(face, _)| *face == kind.interface())
            .map(|(_, method)| FrontCall::Dxgi(method))
            .collect();
        let ptr = self.create_object(m, 0, &slots)?;
        if let Some(owner) = self.dxgi.get_mut(&parent) {
            owner.refs += 1;
        }
        self.dxgi.insert(
            ptr,
            Object {
                kind,
                refs: 1,
                parent,
                window: 0,
            },
        );
        Ok(put(m, out, &ptr.to_le_bytes()))
    }
    #[cfg(feature = "gpu")]
    pub(super) fn adapter_kind(&self, ptr: u64) -> Option<Adapter> {
        match self.dxgi.get(&ptr)?.kind {
            Kind::Adapter(adapter) => Some(adapter),
            _ => None,
        }
    }
    #[cfg(feature = "gpu")]
    pub(super) fn default_adapter(
        &mut self,
        m: &mut GuestAddressSpace,
        out: u64,
    ) -> Result<u64, String> {
        let hr = self.dxgi_object(m, Kind::Factory { legacy: false }, 0, out)?;
        if hr != 0 {
            return Ok(hr);
        }
        let parent = read_u64(m, out)?;
        let hr = self.dxgi_object(m, Kind::Adapter(Adapter::Hardware), parent, out);
        self.dxgi_release(parent);
        hr
    }
    #[cfg(feature = "gpu")]
    pub(super) fn default_output(
        &mut self,
        m: &mut GuestAddressSpace,
        out: u64,
    ) -> Result<u64, String> {
        let hr = self.default_adapter(m, out)?;
        if hr != 0 {
            return Ok(hr);
        }
        let adapter = read_u64(m, out)?;
        let hr = self.dxgi_object(m, Kind::Output, adapter, out);
        self.dxgi_release(adapter);
        hr
    }
    #[cfg(feature = "gpu")]
    pub(super) fn default_factory(
        &mut self,
        m: &mut GuestAddressSpace,
        iid_ptr: u64,
        out: u64,
    ) -> Result<u64, String> {
        if put(m, out, &[0; 8]) != 0 {
            return Ok(POINTER);
        }
        let Some(id) = iid(m, iid_ptr) else {
            return Ok(POINTER);
        };
        let kind = Kind::Factory { legacy: false };
        if !kind.supports(id) {
            return Ok(NO_INTERFACE);
        }
        self.dxgi_object(m, kind, 0, out)
    }
    pub(super) fn dxgi_release(&mut self, ptr: u64) -> u64 {
        let Some(object) = self.dxgi.get_mut(&ptr) else {
            return 0;
        };
        object.refs -= 1;
        if object.refs != 0 {
            return object.refs.into();
        }
        let parent = object.parent;
        self.dxgi.remove(&ptr);
        if parent != 0 {
            self.dxgi_release(parent);
        }
        0
    }
    pub(super) fn dxgi_call(
        &mut self,
        m: &mut GuestAddressSpace,
        method: &str,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        if method.starts_with("CreateDXGIFactory") {
            let i = usize::from(method == "CreateDXGIFactory2");
            let kind = Kind::Factory {
                legacy: method == "CreateDXGIFactory",
            };
            let out = a[i + 1];
            if put(m, out, &[0; 8]) != 0 {
                return Ok(POINTER);
            }
            let Some(id) = iid(m, a[i]) else {
                return Ok(POINTER);
            };
            if !kind.supports(id) {
                return Ok(NO_INTERFACE);
            }
            return self.dxgi_object(m, kind, 0, out);
        }
        // Wine's internal device creator expects its own private object layout.
        if method == "DXGID3D10CreateDevice" {
            if put(m, a[6], &[0; 8]) != 0 {
                return Ok(POINTER);
            }
            return Ok(UNSUPPORTED);
        }
        let ptr = a[0];
        let Some(object) = self.dxgi.get_mut(&ptr) else {
            return Ok(INVALID);
        };
        let kind = object.kind;
        Ok(match (method, kind) {
            ("AddRef", _) => {
                object.refs += 1;
                object.refs.into()
            }
            ("Release", _) => self.dxgi_release(ptr),
            ("QueryInterface" | "GetParent", _) => {
                let target = if method == "GetParent" {
                    object.parent
                } else {
                    ptr
                };
                let Some(id) = iid(m, a[1]) else {
                    return Ok(POINTER);
                };
                if put(m, a[2], &[0; 8]) != 0 {
                    return Ok(POINTER);
                }
                let Some(target_obj) = self.dxgi.get_mut(&target) else {
                    return Ok(NO_INTERFACE);
                };
                if !target_obj.kind.supports(id) {
                    return Ok(NO_INTERFACE);
                }
                target_obj.refs += 1;
                put(m, a[2], &target.to_le_bytes())
            }
            ("EnumAdapters" | "EnumAdapters1", Kind::Factory { .. }) => {
                if put(m, a[2], &[0; 8]) != 0 {
                    return Ok(POINTER);
                }
                let Some(&adapter) = ADAPTERS.get(a[1] as u32 as usize) else {
                    return Ok(NOT_FOUND);
                };
                return self.dxgi_object(m, Kind::Adapter(adapter), ptr, a[2]);
            }
            ("IsCurrent", _) => 1,
            ("IsWindowedStereoEnabled", _) => 0,
            ("MakeWindowAssociation", _) => {
                if a[2] as u32 & !7 != 0 || (a[1] != 0 && !self.windows.contains_key(&a[1])) {
                    return Ok(INVALID);
                }
                self.dxgi.get_mut(&ptr).unwrap().window = a[1];
                0
            }
            ("GetWindowAssociation", _) => put(m, a[1], &object.window.to_le_bytes()),
            ("EnumOutputs", Kind::Adapter(adapter)) => {
                if put(m, a[2], &[0; 8]) != 0 {
                    return Ok(POINTER);
                }
                if adapter != Adapter::Hardware || a[1] as u32 != 0 {
                    return Ok(NOT_FOUND);
                }
                return self.dxgi_object(m, Kind::Output, ptr, a[2]);
            }
            ("GetDesc" | "GetDesc1" | "GetDesc2", Kind::Adapter(adapter)) => {
                let desc = adapter.description(&AdapterInfo {
                    name: "Hitode".into(),
                    ..Default::default()
                });
                let mut bytes = [0u8; 320];
                for (chunk, unit) in bytes
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(desc.Description)
                {
                    *chunk = unit.to_le_bytes();
                }
                for (chunk, value) in bytes[256..].as_chunks_mut::<4>().0.iter_mut().zip([
                    desc.VendorId,
                    desc.DeviceId,
                    desc.SubSysId,
                    desc.Revision,
                ]) {
                    *chunk = value.to_le_bytes();
                }
                bytes[296..300].copy_from_slice(&desc.AdapterLuid.LowPart.to_le_bytes());
                bytes[304..308].copy_from_slice(&desc.Flags.to_le_bytes());
                let size = match method {
                    "GetDesc" => 304,
                    "GetDesc1" => 312,
                    _ => 320,
                };
                put(m, a[1], &bytes[..size])
            }
            ("GetDesc", Kind::Output) => {
                let display = dxgi::display_for_size(DESKTOP);
                let mut bytes = [0u8; 96];
                for (chunk, unit) in bytes
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(display.name.encode_utf16())
                {
                    *chunk = unit.to_le_bytes();
                }
                for (chunk, n) in bytes[64..]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(display.physical_rect.into_iter().chain([1, 1]))
                {
                    *chunk = n.to_le_bytes();
                }
                bytes[88..].copy_from_slice(&0x10001u64.to_le_bytes());
                put(m, a[1], &bytes)
            }
            ("GetDisplayModeList", Kind::Output) => {
                let display = dxgi::display_for_size(DESKTOP);
                let modes = display.modes;
                let capacity = if a[4] != 0 {
                    Self::raw_read_u32(m, a[3])?
                } else {
                    0
                };
                let count = if matches!(a[1] as u32, 28 | 87) {
                    modes.len() as u32
                } else {
                    0
                };
                if put(m, a[3], &count.to_le_bytes()) != 0 {
                    return Ok(POINTER);
                }
                if a[4] == 0 || count == 0 {
                    return Ok(0);
                }
                if capacity < count {
                    return Ok(Error::MoreData.hresult().into());
                }
                let bytes: Vec<_> = modes
                    .iter()
                    .flat_map(|mode| {
                        [
                            mode.size.0,
                            mode.size.1,
                            mode.refresh.0,
                            mode.refresh.1.get(),
                            a[1] as u32,
                            mode.scanline as u32,
                            mode.scaling as u32,
                        ]
                    })
                    .flat_map(u32::to_le_bytes)
                    .collect();
                put(m, a[4], &bytes)
            }
            #[cfg(feature = "gpu")]
            ("CreateSwapChain" | "CreateSwapChainForHwnd", Kind::Factory { .. }) => {
                return self.modern_create_swap_chain(m, method, a);
            }
            #[cfg(not(feature = "gpu"))]
            ("CreateSwapChain" | "CreateSwapChainForHwnd", Kind::Factory { .. }) => UNSUPPORTED,
            ("CheckInterfaceSupport" | "CreateSoftwareAdapter", _) => UNSUPPORTED,
            _ => Error::NotImplemented.hresult().into(),
        })
    }
}
