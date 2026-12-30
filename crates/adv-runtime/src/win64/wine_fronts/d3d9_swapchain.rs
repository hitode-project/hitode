//! One implicit software chain per device. Like the Win32 front, calls are
//! forwarded to the device; the chain never allocates a second backbuffer.
use super::*;

pub(super) struct Chain {
    device: u64,
    refs: u32,
}

const IID_SWAPCHAIN: [u8; 16] = [
    0xf2, 0x50, 0x49, 0x79, 0xfc, 0xad, 0x8a, 0x45, 0x90, 0x5e, 0x10, 0xa1, 0x0b, 0x0b, 0x50, 0x3b,
];

const VTABLE: &[FrontCall] = &[
    FrontCall::ChainQuery,
    FrontCall::ChainAddRef,
    FrontCall::ChainRelease,
    FrontCall::ChainPresent,
    FrontCall::NotImplemented, // GetFrontBufferData is not a backbuffer readback
    FrontCall::ChainGetBackBuffer,
    FrontCall::NotImplemented, // raster scan timing is not modeled
    FrontCall::ChainGetDisplayMode,
    FrontCall::ChainGetDevice,
    FrontCall::ChainGetPresentParameters,
];

pub(super) const LOCKABLE_BACKBUFFER: u32 = 1;
pub(super) const D3DFMT_D16: u32 = 80;

pub(super) struct Depth16 {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u16>,
}

impl Depth16 {
    pub fn allocate(parameters: &[u8; 64], width: u32, height: u32) -> Result<Option<Self>, u64> {
        let enabled = u32::from_le_bytes(parameters[44..48].try_into().unwrap()) != 0;
        if !enabled {
            return Ok(None);
        }
        if u32::from_le_bytes(parameters[48..52].try_into().unwrap()) != D3DFMT_D16 {
            return Err(D3DERR_NOTAVAILABLE);
        }
        let count = (u64::from(width) * u64::from(height)) as usize;
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(count)
            .map_err(|_| 0x8876_017cu64)?;
        pixels.resize(count, u16::MAX);
        Ok(Some(Self {
            width,
            height,
            pixels,
        }))
    }

    pub fn clear(&mut self, rect: Rect, z: f32) {
        let rect = rect.clipped(Rect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        });
        for y in rect.y..rect.y + rect.h {
            let start = (y * self.width + rect.x) as usize;
            self.pixels[start..start + rect.w as usize].fill(depth_value(z));
        }
    }
}

pub(super) fn depth_value(z: f32) -> u16 {
    (z.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
}
pub(super) fn lockable(parameters: &[u8; 64]) -> bool {
    u32::from_le_bytes(parameters[52..56].try_into().unwrap()) & LOCKABLE_BACKBUFFER != 0
}

pub(super) fn effective_parameters(
    input: &[u8; 64],
    width: u32,
    height: u32,
    format: u32,
    hwnd: u64,
) -> Option<[u8; 64]> {
    let word = |i: usize| u32::from_le_bytes(input[i..i + 4].try_into().unwrap());
    if word(40) == 0
        || word(12) > 1
        || word(16) != 0
        || word(20) != 0
        || !matches!(word(24), 1 | 3)
        || (word(44) != 0 && word(48) != D3DFMT_D16)
        || word(52) & !LOCKABLE_BACKBUFFER != 0
        || word(56) != 0
        || !matches!(word(60), 0 | 0x8000_0000)
    {
        return None;
    }
    let mut out = [0; 64];
    for (i, v) in [
        (0, width),
        (4, height),
        (8, format),
        (12, 1),
        (24, word(24)),
        (40, 1),
        (44, u32::from(word(44) != 0)),
        (48, if word(44) != 0 { word(48) } else { 0 }),
        (52, word(52)),
        (60, word(60)),
    ] {
        out[i..i + 4].copy_from_slice(&v.to_le_bytes());
    }
    out[32..40].copy_from_slice(&hwnd.to_le_bytes());
    Some(out)
}

impl Fronts {
    pub(super) fn swap_chain_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        if call == DevCountSwapChains {
            return Ok(u64::from(self.d3d_devices.contains_key(&a[0])));
        }
        if matches!(call, DevGetSwapChain | DevCreateAdditionalChain) {
            if a[2] == 0 || m.write(a[2], &0u64.to_le_bytes()).is_err() {
                return Ok(D3DERR_INVALIDCALL);
            }
            let Some(d) = self.d3d_devices.get(&a[0]) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            if call == DevCreateAdditionalChain {
                return Ok(D3DERR_NOTAVAILABLE);
            }
            if a[1] as u32 != 0 {
                return Ok(D3DERR_INVALIDCALL);
            }
            let object = match d.swap_chain {
                Some(object) => object,
                None => {
                    let object = self.create_object(m, 0xd3c9, VTABLE)?;
                    self.d3d_devices.get_mut(&a[0]).unwrap().swap_chain = Some(object);
                    self.d3d_chains.insert(
                        object,
                        Chain {
                            device: a[0],
                            refs: 0,
                        },
                    );
                    object
                }
            };
            write_u64(m, a[2], object)?;
            let chain = self.d3d_chains.get_mut(&object).unwrap();
            if chain.refs == 0 {
                let d = self.d3d_devices.get_mut(&a[0]).unwrap();
                d.refs = d.refs.saturating_add(1);
            }
            chain.refs = chain.refs.saturating_add(1);
            return Ok(0);
        }
        let Some(c) = self.d3d_chains.get_mut(&a[0]).filter(|c| c.refs > 0) else {
            return Ok(if matches!(call, ChainRelease | ChainAddRef) {
                0
            } else {
                D3DERR_INVALIDCALL
            });
        };
        let device = c.device;
        match call {
            ChainQuery => {
                let mut iid = [0; 16];
                if a[1] == 0 || a[2] == 0 || m.read(a[1], &mut iid).is_err() {
                    return Ok(0x8000_4003);
                }
                let known = iid == adv_abi::com::IUNKNOWN || iid == IID_SWAPCHAIN;
                let pointer = if known { a[0] } else { 0 };
                if m.write(a[2], &pointer.to_le_bytes()).is_err() {
                    return Ok(0x8000_4003);
                }
                if !known {
                    return Ok(0x8000_4002);
                }
                c.refs = c.refs.saturating_add(1);
                Ok(0)
            }
            ChainAddRef => {
                c.refs = c.refs.saturating_add(1);
                Ok(u64::from(c.refs))
            }
            ChainRelease => {
                c.refs -= 1;
                let remaining = c.refs;
                if remaining == 0 {
                    self.release_device(device);
                }
                Ok(u64::from(remaining))
            }
            ChainGetDevice => {
                if a[1] == 0 || m.write(a[1], &device.to_le_bytes()).is_err() {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let d = self.d3d_devices.get_mut(&device).unwrap();
                d.refs = d.refs.saturating_add(1);
                Ok(0)
            }
            ChainGetDisplayMode => {
                self.dev_metadata(DevGetDisplayMode, m, &[device, 0, a[1], 0, 0, 0, 0, 0])
            }
            ChainGetBackBuffer => {
                if a[3] == 0 || m.check(a[3], 8, adv_cpu::amd64::Access::Write).is_err() {
                    return Ok(D3DERR_INVALIDCALL);
                }
                self.d3d_surface_call(
                    DevGetBackBuffer,
                    m,
                    &[
                        device,
                        0,
                        u64::from(a[1] as u32),
                        u64::from(a[2] as u32),
                        a[3],
                        0,
                        0,
                        0,
                    ],
                )
            }
            ChainPresent => {
                if a[5] as u32 != 0 {
                    return Ok(D3DERR_NOTAVAILABLE);
                }
                if a[1..=2].iter().copied().any(|rect| {
                    rect != 0 && m.check(rect, 16, adv_cpu::amd64::Access::Read).is_err()
                }) {
                    return Ok(D3DERR_INVALIDCALL);
                }
                self.dev_present(m, &[device, a[1], a[2], a[3], a[4], 0, 0, 0])
            }
            ChainGetPresentParameters => {
                let d = &self.d3d_devices[&device];
                if d.backbuffer.is_none() {
                    return Ok(D3DERR_DEVICELOST);
                }
                let Some(parameters) = &d.present_parameters else {
                    return Ok(D3DERR_NOTAVAILABLE);
                };
                if a[1] == 0 || m.write(a[1], parameters).is_err() {
                    return Ok(D3DERR_INVALIDCALL);
                }
                Ok(0)
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{args, fronts};
    use super::*;
    use adv_cpu::amd64::Permissions;

    // Resolve the slot in the actual COM wrapper installed for this object,
    // instead of instantiating a separate test-only dispatch table.
    fn slot(
        f: &mut Fronts,
        m: &mut GuestAddressSpace,
        object: u64,
        index: u64,
        rest: &[u64],
    ) -> u64 {
        let vtable = read_u64(m, object).unwrap();
        let address = read_u64(m, vtable + index * 8).unwrap();
        let call = f
            .thunks
            .iter()
            .find_map(|(call, addr)| (*addr == address).then_some(*call))
            .unwrap();
        let mut a = [0; 8];
        a[0] = object;
        a[1..rest.len() + 1].copy_from_slice(rest);
        f.dispatch(call, m, &a).unwrap()
    }

    // spec: GFX-SWAP-1 EXEC-AMD64-61
    #[test]
    fn implicit_chain_shares_backbuffer_and_follows_reset_and_device_lifetime() {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let (pp, out, query, iid) = (0x2100, 0x2200, 0x2300, 0x2400);
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 7, 3]))
            .unwrap();
        for (off, n) in [(24, 3u32), (40, 1), (60, 0x8000_0000)] {
            m.write(pp + off, &n.to_le_bytes()).unwrap();
        }
        assert_eq!(
            slot(&mut f, &mut m, factory, 16, &[0, 1, hwnd, 0, pp, out]),
            0
        );
        let dev = read_u64(&m, out).unwrap();
        assert_eq!(slot(&mut f, &mut m, dev, 15, &[]), 1);
        assert_eq!(
            slot(&mut f, &mut m, dev, 13, &[pp, out]),
            D3DERR_NOTAVAILABLE
        );
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        assert_eq!(slot(&mut f, &mut m, dev, 14, &[1, out]), D3DERR_INVALIDCALL);
        assert_eq!(slot(&mut f, &mut m, dev, 14, &[0, 0]), D3DERR_INVALIDCALL);
        assert_eq!(
            slot(&mut f, &mut m, dev, 14, &[0xaaaa_0000_0000_0000, out]),
            0
        );
        let chain = read_u64(&m, out).unwrap();
        assert_eq!(slot(&mut f, &mut m, dev, 14, &[0, out]), 0);
        assert_eq!(read_u64(&m, out).unwrap(), chain);
        assert_eq!(slot(&mut f, &mut m, chain, 2, &[]), 1);

        for known in [IID_SWAPCHAIN, adv_abi::com::IUNKNOWN] {
            m.write(iid, &known).unwrap();
            assert_eq!(slot(&mut f, &mut m, chain, 0, &[iid, out]), 0);
            assert_eq!(read_u64(&m, out).unwrap(), chain);
            assert_eq!(slot(&mut f, &mut m, chain, 2, &[]), 1);
        }
        m.write(iid, &[0x55; 16]).unwrap();
        assert_eq!(slot(&mut f, &mut m, chain, 0, &[iid, out]), 0x8000_4002);
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        assert_eq!(slot(&mut f, &mut m, chain, 2, &[]), 0);
        assert_eq!(slot(&mut f, &mut m, chain, 8, &[out]), D3DERR_INVALIDCALL);
        assert_eq!(slot(&mut f, &mut m, dev, 14, &[0, out]), 0);
        assert_eq!(read_u64(&m, out).unwrap(), chain);

        m.write(query, &[0xa5; 68]).unwrap();
        assert_eq!(slot(&mut f, &mut m, chain, 9, &[query]), 0);
        assert_eq!(read_i32(&m, query).unwrap(), 7);
        assert_eq!(read_i32(&m, query + 4).unwrap(), 3);
        assert_eq!(read_i32(&m, query + 8).unwrap(), 22);
        assert_eq!(read_i32(&m, query + 12).unwrap(), 1);
        assert_eq!(read_i32(&m, query + 24).unwrap(), 3);
        assert_eq!(read_u64(&m, query + 32).unwrap(), hwnd);
        assert_eq!(read_i32(&m, query + 40).unwrap(), 1);
        assert_eq!(read_i32(&m, query + 60).unwrap() as u32, 0x8000_0000);
        assert_eq!(read_i32(&m, query + 64).unwrap() as u32, 0xa5a5_a5a5);
        assert_eq!(slot(&mut f, &mut m, chain, 9, &[0]), D3DERR_INVALIDCALL);
        m.write(0x2ffc, &[0xab; 4]).unwrap();
        assert_eq!(
            slot(&mut f, &mut m, chain, 9, &[0x2ffc]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_i32(&m, 0x2ffc).unwrap() as u32, 0xabab_abab);
        assert_eq!(
            slot(&mut f, &mut m, chain, 8, &[0x2ffc]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(slot(&mut f, &mut m, chain, 7, &[query]), 0);
        assert_eq!(read_i32(&m, query).unwrap(), 640); // display, not backbuffer
        assert_eq!(slot(&mut f, &mut m, chain, 5, &[0, 0, out]), 0);
        let back = read_u64(&m, out).unwrap();
        assert_eq!(slot(&mut f, &mut m, dev, 18, &[0, 0, 0, out]), 0);
        assert_eq!(read_u64(&m, out).unwrap(), back);
        assert_eq!(slot(&mut f, &mut m, back, 2, &[]), 1);
        assert_eq!(
            slot(&mut f, &mut m, chain, 5, &[1, 0, out]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        assert_eq!(slot(&mut f, &mut m, dev, 16, &[pp]), D3DERR_INVALIDCALL);
        assert_eq!(slot(&mut f, &mut m, back, 2, &[]), 0);

        assert_eq!(slot(&mut f, &mut m, dev, 43, &[0, 0, 1, 0xff98_ba76]), 0);
        assert_eq!(slot(&mut f, &mut m, chain, 3, &[0, 0, 0, 0, 0]), 0);
        assert_eq!(f.presented(), 1);
        let presented_id = f.store.base_source().unwrap();
        assert_eq!(f.surface_pixel(&m, presented_id, 6, 2), 0xff98_ba76);
        assert_eq!(
            slot(&mut f, &mut m, chain, 3, &[0, 0, 0, 0, 1]),
            D3DERR_NOTAVAILABLE
        );
        for (source, dest) in [(0x2ffc, 0), (0, 0x2ffc)] {
            assert_eq!(
                slot(&mut f, &mut m, chain, 3, &[source, dest, 0, 0, 0]),
                D3DERR_INVALIDCALL
            );
        }
        assert_eq!(f.presented(), 1);
        assert_ne!(slot(&mut f, &mut m, chain, 4, &[0]), 0);
        assert_ne!(slot(&mut f, &mut m, chain, 6, &[0]), 0);

        m.write(pp, &4u32.to_le_bytes()).unwrap();
        assert_eq!(slot(&mut f, &mut m, dev, 16, &[pp]), 0);
        assert_eq!(slot(&mut f, &mut m, chain, 9, &[query]), 0);
        assert_eq!(read_i32(&m, query).unwrap(), 4);
        assert_eq!(slot(&mut f, &mut m, chain, 5, &[0, 0, out]), 0);
        let resized = read_u64(&m, out).unwrap();
        assert_ne!(resized, back);
        assert_eq!(slot(&mut f, &mut m, resized, 12, &[query]), 0);
        assert_eq!(read_i32(&m, query + 24).unwrap(), 4);
        assert_eq!(slot(&mut f, &mut m, resized, 2, &[]), 0);
        assert_eq!(slot(&mut f, &mut m, dev, 2, &[]), 1);
        assert_eq!(slot(&mut f, &mut m, chain, 8, &[out]), 0);
        assert_eq!(read_u64(&m, out).unwrap(), dev);
        assert_eq!(slot(&mut f, &mut m, dev, 2, &[]), 1);
        assert_eq!(slot(&mut f, &mut m, chain, 2, &[]), 0);
        assert!(!f.d3d_chains.contains_key(&chain));
        assert!(!f.d3d_devices.contains_key(&dev));
        assert_eq!(slot(&mut f, &mut m, factory, 2, &[]), 0);
    }
}
