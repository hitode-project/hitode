//! Ordinary D3D9 system-memory uploads and color-buffer readback. Pixel storage
//! and copies belong to the shared device store, not to the COM wrapper.
use super::*;

pub(super) struct Resource {
    device: u64,
    id: u32,
    format: u32,
    implicit: bool,
    render_target: bool,
    dc: Option<u64>,
    pool: u32,
    refs: u32,
}

pub(super) const VTABLE: &[FrontCall] = &[
    FrontCall::SurfQuery,
    FrontCall::SurfAddRef,
    FrontCall::SurfRelease,
    FrontCall::SurfGetDevice,
    FrontCall::NotImplemented,
    FrontCall::NotImplemented,
    FrontCall::NotImplemented,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::ReturnZero,
    FrontCall::SurfGetType,
    FrontCall::NotImplemented,
    FrontCall::SurfGetDesc,
    FrontCall::SurfLockRect,
    FrontCall::SurfUnlockRect,
    FrontCall::SurfGetDc,
    FrontCall::SurfReleaseDc,
];

impl Fronts {
    pub(super) fn has_default_surface(&self, device: u64) -> bool {
        self.d3d_surfaces
            .values()
            .any(|r| r.device == device && r.pool == 0)
    }
    pub(super) fn d3d_surface_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        match call {
            SurfGetDc | SurfReleaseDc => self.surface_dc(call, m, a),
            DevCreateUnsupportedTarget
            | DevSetRenderTarget
            | DevGetRenderTarget
            | DevSetDepthStencil
            | DevGetDepthStencil => self.target_call(call, m, a),
            DevGetBackBuffer | DevCreateOffscreen => self.surface_object(call, m, a),
            DevUpdateSurface | DevReadback => self.copy_d3d_surface(call, m, a),
            DevStretchRect | DevColorFill => self.draw_d3d_surface(call, m, a),
            _ => {
                let Some(resource) = self.d3d_surfaces.get_mut(&a[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                let id = resource.id;
                let dev = resource.device;
                match call {
                    SurfQuery => {
                        if a[1] == 0 || a[2] == 0 {
                            return Ok(0x8000_4003);
                        }
                        let mut guid = [0; 16];
                        m.read(a[1], &mut guid).map_err(|e| format!("{e:?}"))?;
                        let known = matches!(
                            guid,
                            [0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0x46]
                                | [
                                    0x3a, 0xaf, 0xfb, 0x0c, 0xf6, 0x9f, 0x9a, 0x42, 0x99, 0xb3,
                                    0xa2, 0x79, 0x6a, 0xf8, 0xb8, 0x9b
                                ]
                                | [
                                    0x5d, 0xc0, 0xee, 0x05, 0x7d, 0x8f, 0x62, 0x43, 0xb9, 0x99,
                                    0xd1, 0xba, 0xf3, 0x57, 0xc7, 0x04
                                ]
                        );
                        write_u64(m, a[2], if known { a[0] } else { 0 })?;
                        if !known {
                            return Ok(0x8000_4002);
                        }
                        resource.refs = resource.refs.saturating_add(1);
                        Ok(0)
                    }
                    SurfAddRef => {
                        resource.refs = resource.refs.saturating_add(1);
                        Ok(u64::from(resource.refs))
                    }
                    SurfRelease => {
                        resource.refs = resource.refs.saturating_sub(1);
                        let refs = resource.refs;
                        if refs == 0 && resource.dc.is_none() {
                            self.retire_surface(a[0]);
                        }
                        Ok(u64::from(refs))
                    }
                    SurfGetDevice => {
                        if a[1] == 0 {
                            return Ok(D3DERR_INVALIDCALL);
                        }
                        write_u64(m, a[1], dev)?;
                        let d = self.d3d_devices.get_mut(&dev).unwrap();
                        d.refs = d.refs.saturating_add(1);
                        Ok(0)
                    }
                    SurfGetType => Ok(1), // D3DRTYPE_SURFACE
                    SurfGetDesc => {
                        if a[1] == 0 {
                            return Ok(D3DERR_INVALIDCALL);
                        }
                        let s = &self.store[id];
                        let fields = [
                            resource.format,
                            1,
                            u32::from(resource.implicit),
                            resource.pool,
                            0,
                            0,
                            s.width,
                            s.height,
                        ];
                        let mut out = [0; 32];
                        for (slot, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
                            slot.copy_from_slice(&v.to_le_bytes());
                        }
                        m.write(a[1], &out).map_err(|e| format!("{e:?}"))?;
                        Ok(0)
                    }
                    SurfLockRect => {
                        if (resource.implicit
                            && !self.d3d_devices[&dev]
                                .present_parameters
                                .as_ref()
                                .is_some_and(d3d9_swapchain::lockable))
                            || {
                                #[cfg(feature = "gpu")]
                                {
                                    self.is_native_surface(id)
                                }
                                #[cfg(not(feature = "gpu"))]
                                {
                                    false
                                }
                            }
                            || a[1] == 0
                            || m.check(a[1], 16, adv_cpu::amd64::Access::Write).is_err()
                            || (a[3] as u32) & !(0x10 | 0x800 | 0x4000) != 0
                            || self.store[id].locked.is_some()
                        {
                            return Ok(D3DERR_INVALIDCALL);
                        }
                        let Some(rect) = self.surface_region(m, id, a[2]) else {
                            return Ok(D3DERR_INVALIDCALL);
                        };
                        let read = a[3] & 0x10 != 0;
                        let access = if read { Access::Read } else { Access::Write };
                        let surface =
                            self.store
                                .cpu_access(id, rect, access, &mut guest_memory(m))?;
                        let mut out = [0; 16];
                        out[0..4].copy_from_slice(&surface.pitch.to_le_bytes());
                        out[8..16].copy_from_slice(&surface.row(rect.x, rect.y).to_le_bytes());
                        m.write(a[1], &out).map_err(|e| format!("{e:?}"))?;
                        self.store.get_mut(id).unwrap().locked = Some((rect, read));
                        Ok(0)
                    }
                    SurfUnlockRect => {
                        if resource.dc.is_some() {
                            return Ok(D3DERR_INVALIDCALL);
                        }
                        let s = self.store.get_mut(id).unwrap();
                        let Some((_, readonly)) = s.locked.take() else {
                            return Ok(D3DERR_INVALIDCALL);
                        };
                        if !readonly {
                            s.version += 1;
                        }
                        Ok(0)
                    }
                    _ => Ok(0x8000_4001),
                }
            }
        }
    }

    fn retire_surface(&mut self, object: u64) {
        let r = self.d3d_surfaces.remove(&object).unwrap();
        debug_assert!(r.dc.is_none() && r.refs == 0);
        if r.implicit {
            self.d3d_devices
                .get_mut(&r.device)
                .unwrap()
                .backbuffer_object = None;
            let surface = self.store.get_mut(r.id).unwrap();
            if let Some((_, false)) = surface.locked.take() {
                surface.version += 1;
            }
        } else {
            self.store.delete(r.id);
        }
        self.release_device(r.device);
    }

    // Match the shared Win32 front's non-alpha X8R8G8B8 subset. The HDC
    // borrows the real surface backing and keeps its controlling wrapper alive.
    fn surface_dc(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(r) = self.d3d_surfaces.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let id = r.id;
        if call == FrontCall::SurfReleaseDc {
            if r.dc != Some(a[1]) {
                return Ok(D3DERR_INVALIDCALL);
            }
            self.dcs.remove(&a[1]);
            let s = self.store.get_mut(id).unwrap();
            s.locked = None;
            s.version += 1;
            let r = self.d3d_surfaces.get_mut(&a[0]).unwrap();
            r.dc = None;
            if r.refs == 0 {
                self.retire_surface(a[0]);
            }
            return Ok(0);
        }
        if a[1] == 0
            || m.check(a[1], 8, adv_cpu::amd64::Access::Write).is_err()
            || r.format != D3DFMT_X8R8G8B8
            || r.dc.is_some()
            || self.store[id].locked.is_some()
            || (r.implicit
                && !self.d3d_devices[&r.device]
                    .present_parameters
                    .as_ref()
                    .is_some_and(d3d9_swapchain::lockable))
        {
            return Ok(D3DERR_INVALIDCALL);
        }
        let bounds = self.store[id].rect();
        self.store
            .cpu_access(id, bounds, Access::Write, &mut guest_memory(m))?;
        let dc = self.register_dc(id, None, None);
        write_u64(m, a[1], dc)?;
        self.store.get_mut(id).unwrap().locked = Some((bounds, false));
        self.d3d_surfaces.get_mut(&a[0]).unwrap().dc = Some(dc);
        Ok(0)
    }

    pub(super) fn create_d3d_surface_wrapper(
        &mut self,
        m: &mut GuestAddressSpace,
        device: u64,
        id: u32,
        format: u32,
        implicit: bool,
        pool: u32,
    ) -> Result<u64, String> {
        let obj = self.create_object(m, 0xd35f, VTABLE)?;
        self.d3d_surfaces.insert(
            obj,
            Resource {
                device,
                id,
                format,
                implicit,
                render_target: true,
                dc: None,
                pool,
                refs: 1,
            },
        );
        if let Some(d) = self.d3d_devices.get_mut(&device) {
            d.refs = d.refs.saturating_add(1);
        }
        Ok(obj)
    }

    // The device owns a single implicit color buffer, plus any explicit render targets.
    fn target_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        let out = match call {
            DevCreateUnsupportedTarget => Some(a[7]),
            DevGetRenderTarget => Some(a[2]),
            DevGetDepthStencil => Some(a[1]),
            _ => None,
        };
        if let Some(out) = out
            && (out == 0 || m.write(out, &0u64.to_le_bytes()).is_err())
        {
            return Ok(D3DERR_INVALIDCALL);
        }
        if !self.d3d_devices.contains_key(&a[0]) {
            return Ok(D3DERR_INVALIDCALL);
        }
        match call {
            DevCreateUnsupportedTarget => Ok(D3DERR_NOTAVAILABLE),
            DevGetDepthStencil => Ok(0x8876_0866), // D3DERR_NOTFOUND, no depth bound
            DevSetDepthStencil => Ok(if a[1] == 0 { 0 } else { D3DERR_INVALIDCALL }),
            DevGetRenderTarget if a[1] as u32 == 0 => {
                self.surface_object(DevGetBackBuffer, m, &[a[0], 0, 0, 0, a[2], 0, 0, 0])
            }
            DevSetRenderTarget if a[1] as u32 == 0 => {
                let target_id = if self.d3d_devices[&a[0]].backbuffer_object == Some(a[2]) {
                    let Some(id) = self.d3d_devices[&a[0]].backbuffer else {
                        return Ok(D3DERR_DEVICELOST);
                    };
                    self.d3d_devices.get_mut(&a[0]).unwrap().current_rt = None;
                    id
                } else if let Some(surf) = self.d3d_surfaces.get(&a[2]) {
                    if surf.device != a[0] || !surf.render_target {
                        return Ok(D3DERR_INVALIDCALL);
                    }
                    let id = surf.id;
                    self.d3d_devices.get_mut(&a[0]).unwrap().current_rt = Some(id);
                    id
                } else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                let rect = self.store[target_id].rect();
                let d = self.d3d_devices.get_mut(&a[0]).unwrap();
                d.viewport = rect;
                d.scissor = rect;
                d.depth_range = [0f32.to_bits(), 1f32.to_bits()];
                Ok(0)
            }
            _ => Ok(D3DERR_INVALIDCALL),
        }
    }

    fn surface_object(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let implicit = call == FrontCall::DevGetBackBuffer;
        let out = if implicit { a[4] } else { a[5] };
        if out == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        write_u64(m, out, 0)?;
        let (id, format) = if implicit {
            if a[1..4] != [0, 0, 0] {
                return Ok(D3DERR_INVALIDCALL);
            }
            let Some(id) = d.backbuffer else {
                return Ok(D3DERR_DEVICELOST);
            };
            if let Some(obj) = d.backbuffer_object {
                write_u64(m, out, obj)?;
                let r = self.d3d_surfaces.get_mut(&obj).unwrap();
                r.refs = r.refs.saturating_add(1);
                return Ok(0);
            }
            (id, d.color_format)
        } else {
            let (w, h, format) = (a[1] as u32, a[2] as u32, a[3] as u32);
            let Some(pixel_format) = d3d_offscreen_format(format) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            if !matches!(a[4] as u32, 0 | 2)
                || a[6] != 0
                || adv_device::surface::size(w, h).is_err()
            {
                return Ok(D3DERR_INVALIDCALL);
            }
            let id = match self
                .store
                .create(w, h, false, pixel_format, &mut guest_memory(m))
            {
                Ok(id) => id,
                Err(e) if e == "surface arena exhausted" => return Ok(0x8876_017c),
                Err(e) => return Err(e),
            };
            (id, format)
        };
        let result = self.create_object(m, 0xd350, VTABLE).and_then(|obj| {
            write_u64(m, out, obj)?;
            Ok(obj)
        });
        let obj = match result {
            Ok(obj) => obj,
            Err(e) => {
                if !implicit {
                    self.store.delete(id);
                }
                return Err(e);
            }
        };
        self.d3d_surfaces.insert(
            obj,
            Resource {
                device: a[0],
                id,
                format,
                implicit,
                render_target: implicit,
                dc: None,
                pool: if implicit { 0 } else { a[4] as u32 },
                refs: 1,
            },
        );
        let d = self.d3d_devices.get_mut(&a[0]).unwrap();
        if implicit {
            d.backbuffer_object = Some(obj);
        }
        d.refs = d.refs.saturating_add(1);
        Ok(0)
    }

    fn draw_d3d_surface(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let fill = call == FrontCall::DevColorFill;
        let dest = if fill { a[1] } else { a[3] };
        let Some(dst) = self.d3d_surfaces.get(&dest) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if dst.device != a[0] || dst.pool != 0 || self.store[dst.id].locked.is_some() {
            return Ok(D3DERR_INVALIDCALL);
        }
        let Some(dr) = self.surface_region(m, dst.id, if fill { a[2] } else { a[4] }) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if fill {
            let argb = a[3] as u32;
            #[cfg(feature = "gpu")]
            if let Some(target) = self.store.native_target(dst.id) {
                if !self.init_d3d9_gpu() {
                    return Err("D3D9 GPU unavailable".into());
                }
                self.d3d9_gpu
                    .as_ref()
                    .unwrap()
                    .borrow_mut()
                    .clear_region(&target, dr, Some(Self::argb_to_f64_rgba(argb)), None, None)
                    .map_err(|e| e.to_string())?;
                return Ok(0);
            }
            let raw = if dst.format == D3DFMT_R5G6B5 {
                u32::from(adv_device::surface::d3d_rgb565(argb.to_le_bytes()))
            } else {
                u32::from_le_bytes(self.store[dst.id].format.encode(argb.to_le_bytes()))
            };
            self.store.fill_raw(dst.id, dr, raw, &mut guest_memory(m))?;
        } else {
            let Some(src) = self.d3d_surfaces.get(&a[1]) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            // Filter is a 32-bit enum in the x64 ABI. Cross-format transfers
            // use only the shared color decoder and nearest sampler.
            let filter = a[5] as u32;
            if src.device != a[0]
                || src.pool != 0
                || !d3d_stretch_formats(src.format, dst.format)
                || (src.format != dst.format && filter > 1)
                || src.id == dst.id
                || (src.implicit && !dst.implicit)
                || filter > 2
                || self.store[src.id].locked.is_some()
            {
                return Ok(D3DERR_INVALIDCALL);
            }
            let Some(sr) = self.surface_region(m, src.id, a[2]) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let scaled = (sr.w, sr.h) != (dr.w, dr.h);
            if scaled && !dst.implicit {
                return Ok(D3DERR_INVALIDCALL);
            }
            #[cfg(feature = "gpu")]
            if self.is_native_surface(src.id) || self.is_native_surface(dst.id) {
                let src_id = src.id;
                let dst_id = dst.id;
                let src_fmt = src.format;
                let gpu_filter = if filter == 2 {
                    adv_device::gpu::Filter::Linear
                } else {
                    adv_device::gpu::Filter::Nearest
                };
                if !self.init_d3d9_gpu() {
                    return Err("D3D9 GPU unavailable".into());
                }
                if let (Some(src_t), Some(dst_t)) = (
                    self.store.native_target(src_id),
                    self.store.native_target(dst_id),
                ) {
                    self.d3d9_gpu
                        .as_ref()
                        .unwrap()
                        .borrow_mut()
                        .blit(&src_t.image, sr, &dst_t.image, dr, gpu_filter)
                        .map_err(|e| e.to_string())?;
                    return Ok(0);
                }
                if let Some(dst_t) = self.store.native_target(dst_id) {
                    let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
                    let texel = d3d9_pipeline::d3d9_texel_format(src_fmt);
                    let s = &self.store[src_id];
                    let temp = gpu
                        .texture(s.width, s.height, 1, texel)
                        .map_err(|e| e.to_string())?;
                    d3d9_pipeline::upload_surface_rect_to_gpu(
                        &self.store,
                        src_id,
                        src_fmt,
                        sr,
                        m,
                        &mut gpu,
                        &temp,
                    )?;
                    gpu.blit(&temp, sr, &dst_t.image, dr, gpu_filter)
                        .map_err(|e| e.to_string())?;
                    return Ok(0);
                }
                // src is native, dst is CPU
                let bytes = {
                    let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
                    Self::readback_native_surface(&self.store, src_id, &mut gpu)?
                };
                let sw = self.store[src_id].width;
                let sh = self.store[src_id].height;
                let dst_s = self.store[dst_id].clone();
                let x_max = sr.x.saturating_add(sr.w).saturating_sub(1).min(sw - 1);
                let y_max = sr.y.saturating_add(sr.h).saturating_sub(1).min(sh - 1);
                let linear = filter == 2 && scaled;
                for dy in 0..dr.h {
                    let mut row_out = vec![0u8; (dr.w as usize) * 4];
                    if linear {
                        let fy =
                            sr.y as f32 + (dy as f32 + 0.5) * (sr.h as f32) / (dr.h as f32) - 0.5;
                        let iy0 = fy.floor() as i32;
                        let wy = ((fy - iy0 as f32).clamp(0.0, 1.0) * 256.0).round() as u32;
                        let y0 = (iy0.clamp(sr.y as i32, y_max as i32)) as u32;
                        let y1 = ((iy0 + 1).clamp(sr.y as i32, y_max as i32)) as u32;
                        let at = |x: u32, y: u32| -> [u8; 4] {
                            let off = ((y * sw + x) * 4) as usize;
                            [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]
                        };
                        for dx in 0..dr.w {
                            let fx = sr.x as f32
                                + (dx as f32 + 0.5) * (sr.w as f32) / (dr.w as f32)
                                - 0.5;
                            let ix0 = fx.floor() as i32;
                            let wx = ((fx - ix0 as f32).clamp(0.0, 1.0) * 256.0).round() as u32;
                            let x0 = (ix0.clamp(sr.x as i32, x_max as i32)) as u32;
                            let x1 = ((ix0 + 1).clamp(sr.x as i32, x_max as i32)) as u32;
                            let px = d3d9_pipeline::bilinear_blend(
                                at(x0, y0),
                                at(x1, y0),
                                at(x0, y1),
                                at(x1, y1),
                                wx,
                                wy,
                            );
                            row_out[dx as usize * 4..dx as usize * 4 + 4].copy_from_slice(&px);
                        }
                    } else {
                        let sy = (sr.y
                            + ((u64::from(dy) * u64::from(sr.h)) / u64::from(dr.h)) as u32)
                            .min(y_max);
                        for dx in 0..dr.w {
                            let sx = (sr.x
                                + ((u64::from(dx) * u64::from(sr.w)) / u64::from(dr.w)) as u32)
                                .min(x_max);
                            let off = ((sy * sw + sx) * 4) as usize;
                            row_out[dx as usize * 4..dx as usize * 4 + 4]
                                .copy_from_slice(&bytes[off..off + 4]);
                        }
                    }
                    m.write(dst_s.row(dr.x, dr.y + dy), &row_out)
                        .map_err(|e| format!("{e:?}"))?;
                }
                self.store.get_mut(dst_id).unwrap().version += 1;
                return Ok(0);
            }
            if src.format == D3DFMT_X8R8G8B8 && dst.format == D3DFMT_R5G6B5 {
                // RGB565 is offscreen-only here, so a valid destination cannot scale.
                self.store
                    .copy_bgrx_to_d3d565(src.id, sr, dst.id, dr, &mut guest_memory(m))?;
                return Ok(0);
            }
            if scaled && filter == 2 {
                #[cfg(feature = "gpu")]
                {
                    self.store
                        .linear_blit_to_cpu(src.id, sr, dst.id, dr, &mut guest_memory(m))?;
                    return Ok(0);
                }
                // Without a linear sampler, never silently substitute point.
                #[cfg(not(feature = "gpu"))]
                return Ok(D3DERR_INVALIDCALL);
            }
            self.store.blit(
                src.id,
                sr,
                dst.id,
                adv_device::surface::BlitRect {
                    x: i64::from(dr.x),
                    y: i64::from(dr.y),
                    w: dr.w,
                    h: dr.h,
                },
                adv_device::surface::BlitOptions {
                    sampling: adv_device::surface::Sampling::PixelCentre,
                    ..Default::default()
                },
                &mut guest_memory(m),
            )?;
        }
        Ok(0)
    }

    fn copy_d3d_surface(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let readback = call == FrontCall::DevReadback;
        let dest = if readback { a[2] } else { a[3] };
        let (Some(src), Some(dst)) = (self.d3d_surfaces.get(&a[1]), self.d3d_surfaces.get(&dest))
        else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if src.device != a[0]
            || dst.device != a[0]
            || (readback && (!src.implicit || dst.pool != 2))
            || (!readback && (src.pool != 2 || dst.pool != 0))
            || src.format != dst.format
            || self.store[src.id].locked.is_some()
            || self.store[dst.id].locked.is_some()
        {
            return Ok(D3DERR_INVALIDCALL);
        }
        let bounds = self.store[dst.id].rect();
        let (sr, dr) = if readback {
            let r = self.store[src.id].rect();
            if r != bounds {
                return Ok(D3DERR_INVALIDCALL);
            }
            (r, r)
        } else {
            let Some(r) = self.surface_region(m, src.id, a[2]) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let (x, y) = if a[4] == 0 {
                (0, 0)
            } else {
                let mut pt = [0; 8];
                m.read(a[4], &mut pt).map_err(|e| format!("{e:?}"))?;
                (
                    u32::from_le_bytes(pt[..4].try_into().unwrap()),
                    u32::from_le_bytes(pt[4..].try_into().unwrap()),
                )
            };
            if x.checked_add(r.w).is_none_or(|n| n > bounds.w)
                || y.checked_add(r.h).is_none_or(|n| n > bounds.h)
            {
                return Ok(D3DERR_INVALIDCALL);
            }
            (
                r,
                Rect {
                    x,
                    y,
                    w: r.w,
                    h: r.h,
                },
            )
        };
        let (src_id, dst_id, src_fmt) = (src.id, dst.id, src.format);
        #[cfg(feature = "gpu")]
        if self.is_native_surface(src_id) || self.is_native_surface(dst_id) {
            if !self.init_d3d9_gpu() {
                return Err("D3D9 GPU unavailable".into());
            }
            if readback {
                let bytes = {
                    let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
                    Self::readback_native_surface(&self.store, src_id, &mut gpu)?
                };
                let dst_s = self.store[dst_id].clone();
                let row_bytes = (dr.w as usize) * 4;
                for y in 0..dr.h {
                    let src_off = (y as usize) * row_bytes;
                    m.write(
                        dst_s.row(dr.x, dr.y + y),
                        &bytes[src_off..src_off + row_bytes],
                    )
                    .map_err(|e| format!("{e:?}"))?;
                }
                self.store.get_mut(dst_id).unwrap().version += 1;
                return Ok(0);
            } else if let Some(dst_t) = self.store.native_target(dst_id) {
                let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
                d3d9_pipeline::upload_surface_rect_at_to_gpu(
                    &self.store,
                    src_id,
                    src_fmt,
                    sr,
                    dr,
                    m,
                    &mut gpu,
                    &dst_t.image,
                )?;
                return Ok(0);
            }
        }
        let _ = src_fmt;
        self.store
            .copy(src_id, sr, dst_id, dr, &mut guest_memory(m))?;
        Ok(0)
    }
}

#[cfg(test)]
mod target_tests {
    use super::super::tests::{args, fronts};
    use super::*;
    use adv_cpu::amd64::Permissions;

    // spec: EXEC-AMD64-61
    #[test]
    fn gdi_lease_draws_into_the_real_surface_and_preserves_ownership() {
        let (mut m, mut f) = fronts();
        let (pp, out, locked) = (0x2100, 0x2180, 0x2200);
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
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, c, a: &[u64]| {
            f.dispatch(c, m, &args(a)).unwrap()
        };
        let factory = call(&mut f, &mut m, FrontCall::D3dCreate9, &[32]);
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 4, 3]))
            .unwrap();
        for (i, w) in [(0, 4u32), (4, 3), (8, 22), (24, 3), (40, 1), (52, 1)] {
            m.write(pp + i, &w.to_le_bytes()).unwrap();
        }
        assert_eq!(
            call(
                &mut f,
                &mut m,
                D3D_VTBL[16],
                &[factory, 0, 1, hwnd, 0, pp, out]
            ),
            0
        );
        let dev = read_u64(&m, out).unwrap();
        let surface = |f: &mut Fronts, m: &mut GuestAddressSpace, fmt: u64| {
            assert_eq!(call(f, m, DEV_VTBL[36], &[dev, 4, 3, fmt, 2, out, 0]), 0);
            read_u64(m, out).unwrap()
        };
        for fmt in [21, 23] {
            let invalid = surface(&mut f, &mut m, fmt);
            assert_eq!(
                call(&mut f, &mut m, VTABLE[15], &[invalid, out]),
                D3DERR_INVALIDCALL
            );
            assert_eq!(call(&mut f, &mut m, VTABLE[2], &[invalid]), 0);
        }
        let plain = surface(&mut f, &mut m, 22);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[18], &[dev, 0, 0, 0, out]), 0);
        let back = read_u64(&m, out).unwrap();
        for (slot, entry) in [(15, FrontCall::SurfGetDc), (16, FrontCall::SurfReleaseDc)] {
            assert_eq!(
                read_u64(&m, read_u64(&m, back).unwrap() + slot * 8).unwrap(),
                f.thunks[&entry]
            );
        }
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[43], &[dev, 0, 0, 1, 0xff123456]),
            0
        );
        assert_eq!(
            call(&mut f, &mut m, VTABLE[13], &[back, locked, 0, 0x10]),
            0
        );
        assert_eq!(
            call(&mut f, &mut m, VTABLE[15], &[back, out]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, VTABLE[14], &[back]), 0);
        m.write(0x2ffc, &[0xa5; 4]).unwrap();
        assert_eq!(
            call(&mut f, &mut m, VTABLE[15], &[back, 0x2ffc]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_i32(&m, 0x2ffc).unwrap() as u32, 0xa5a5a5a5);
        assert_eq!(call(&mut f, &mut m, VTABLE[15], &[back, out]), 0);
        let dc = read_u64(&m, out).unwrap();
        assert_eq!(
            call(&mut f, &mut m, VTABLE[15], &[back, out]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(&mut f, &mut m, VTABLE[13], &[back, locked, 0, 0]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(&mut f, &mut m, VTABLE[14], &[back]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, FrontCall::GdiDeleteObject, &[dc]), 0);
        assert_eq!(
            call(&mut f, &mut m, FrontCall::UserReleaseDc, &[hwnd, dc]),
            0
        );
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[17], &[dev]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(&mut f, &mut m, VTABLE[16], &[plain, dc]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(&mut f, &mut m, VTABLE[16], &[back, dc + 1]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::GdiPatBlt,
                &[dc, 1, 1, 2, 1, WHITENESS as u64]
            ),
            1
        );
        assert_eq!(call(&mut f, &mut m, VTABLE[2], &[back]), 0); // lease still holds its controlling wrapper
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[16], &[dev, pp]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, VTABLE[16], &[back, dc]), 0);
        assert!(!f.dcs.contains_key(&dc));
        assert!(!f.d3d_surfaces.contains_key(&back));
        assert_eq!(
            call(&mut f, &mut m, VTABLE[16], &[back, dc]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::GdiPatBlt,
                &[dc, 0, 0, 4, 3, WHITENESS as u64]
            ),
            0
        );
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[17], &[dev]), 0);
        let image = &f.store[f.windows[&hwnd].surface];
        for y in 0..3 {
            for x in 0..4 {
                let expected = if y == 1 && (1..3).contains(&x) {
                    0xffffffff
                } else {
                    0xff123456
                };
                assert_eq!(read_i32(&m, image.row(x, y)).unwrap() as u32, expected);
            }
        }
        // A system-memory DC shares the same pixels later exposed by LockRect.
        assert_eq!(call(&mut f, &mut m, VTABLE[15], &[plain, out]), 0);
        let off_dc = read_u64(&m, out).unwrap();
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::GdiPatBlt,
                &[off_dc, 0, 0, 1, 1, WHITENESS as u64]
            ),
            1
        );
        assert_eq!(call(&mut f, &mut m, VTABLE[16], &[plain, off_dc]), 0);
        assert_eq!(
            call(&mut f, &mut m, VTABLE[13], &[plain, locked, 0, 0x10]),
            0
        );
        let bits = read_u64(&m, locked + 8).unwrap();
        assert_eq!(read_i32(&m, bits).unwrap() as u32, 0xffffffff);
        assert_eq!(read_i32(&m, bits + 4).unwrap(), 0);
        assert_eq!(call(&mut f, &mut m, VTABLE[14], &[plain]), 0);
        assert_eq!(call(&mut f, &mut m, VTABLE[2], &[plain]), 0);
        m.write(pp + 52, &0u32.to_le_bytes()).unwrap();
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[16], &[dev, pp]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[18], &[dev, 0, 0, 0, out]), 0);
        let nonlock = read_u64(&m, out).unwrap();
        assert_eq!(
            call(&mut f, &mut m, VTABLE[15], &[nonlock, out]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, VTABLE[2], &[nonlock]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[2], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, D3D_VTBL[2], &[factory]), 0);
    }

    // spec: GFX-SWAP-1 EXEC-AMD64-61
    #[test]
    fn lockable_backbuffer_writes_present_actual_pixels_and_reset_toggles_locking() {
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
        let (pp, out, lock, rect, params) = (0x2100, 0x2180, 0x2200, 0x2300, 0x2400);
        let put = |m: &mut GuestAddressSpace, at: u64, words: &[u32]| {
            for (i, w) in words.iter().enumerate() {
                m.write(at + 4 * i as u64, &w.to_le_bytes()).unwrap();
            }
        };
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, c, a: &[u64]| {
            f.dispatch(c, m, &args(a)).unwrap()
        };
        let factory = call(&mut f, &mut m, FrontCall::D3dCreate9, &[32]);
        let hwnd = f
            .create_window(&mut m, &args(&[0, 0, 0, 0, 0, 0, 4, 3]))
            .unwrap();
        let dest = f.windows[&hwnd].surface;
        put(&mut m, pp, &[4, 3, 22, 1, 0, 0, 3]);
        put(&mut m, pp + 40, &[1, 0, 0, 0x21]);
        assert_eq!(
            call(
                &mut f,
                &mut m,
                D3D_VTBL[16],
                &[factory, 0, 1, hwnd, 0, pp, out]
            ),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        put(&mut m, pp + 52, &[1]);
        assert_eq!(
            call(
                &mut f,
                &mut m,
                D3D_VTBL[16],
                &[factory, 0, 1, hwnd, 0, pp, out]
            ),
            0
        );
        let dev = read_u64(&m, out).unwrap();
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[14], &[dev, 0, out]), 0);
        let chain = read_u64(&m, out).unwrap();
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::ChainGetPresentParameters,
                &[chain, params]
            ),
            0
        );
        assert_eq!(read_i32(&m, params + 52).unwrap(), 1);
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::ChainGetBackBuffer,
                &[chain, 0, 0, out]
            ),
            0
        );
        let back = read_u64(&m, out).unwrap();
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[36], &[dev, 4, 3, 22, 2, out, 0]),
            0
        );
        let system = read_u64(&m, out).unwrap();
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[43], &[dev, 0, 0, 1, 0xff112233]),
            0
        );
        put(&mut m, rect, &[1, 1, 3, 3]);
        put(&mut m, 0x2ffc, &[0xaaaa_5555]);
        assert_eq!(
            call(&mut f, &mut m, VTABLE[13], &[back, 0x2ffc, rect, 0]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_i32(&m, 0x2ffc).unwrap() as u32, 0xaaaa_5555);
        assert_eq!(call(&mut f, &mut m, VTABLE[13], &[back, lock, rect, 0]), 0);
        let stride = read_i32(&m, lock).unwrap() as u64;
        let start = read_u64(&m, lock + 8).unwrap();
        assert!(stride >= 16);
        put(&mut m, start, &[0xff87_6543, 0xff00_abcd]);
        put(&mut m, start + stride, &[0xffba_dcfe, 0xffb1_22c3]);
        assert_eq!(
            call(&mut f, &mut m, VTABLE[13], &[back, lock, rect, 0]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[43], &[dev, 0, 0, 1, 1]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(&mut f, &mut m, FrontCall::ChainPresent, &[chain]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(f.presented(), 0);
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[32], &[dev, back, system]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            call(&mut f, &mut m, DEV_VTBL[16], &[dev, pp]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, VTABLE[14], &[back]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[17], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[32], &[dev, back, system]), 0);
        assert_eq!(
            call(&mut f, &mut m, VTABLE[13], &[system, lock, rect, 0x10]),
            0
        );
        assert_eq!(
            read_i32(&m, read_u64(&m, lock + 8).unwrap()).unwrap() as u32,
            0xff876543
        );
        assert_eq!(call(&mut f, &mut m, VTABLE[14], &[system]), 0);
        assert_eq!(call(&mut f, &mut m, VTABLE[2], &[system]), 0);
        let expected = [
            [0xff112233; 4],
            [0xff112233, 0xff876543, 0xff00abcd, 0xff112233],
            [0xff112233, 0xffbadcfe, 0xffb122c3, 0xff112233],
        ];
        for (y, row) in expected.iter().enumerate() {
            for (x, v) in row.iter().enumerate() {
                assert_eq!(
                    read_i32(&m, f.store[dest].row(x as u32, y as u32)).unwrap() as u32,
                    *v
                );
            }
        }
        assert_eq!(
            call(&mut f, &mut m, VTABLE[13], &[back, lock, rect, 0x10]),
            0
        );
        assert_eq!(
            read_i32(&m, read_u64(&m, lock + 8).unwrap()).unwrap() as u32,
            0xff876543
        );
        // Releasing the last surface wrapper retires its outstanding lock.
        assert_eq!(call(&mut f, &mut m, VTABLE[2], &[back]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[17], &[dev]), 0);
        put(&mut m, pp + 52, &[0]);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[16], &[dev, pp]), 0);
        assert_eq!(
            call(
                &mut f,
                &mut m,
                FrontCall::ChainGetPresentParameters,
                &[chain, params]
            ),
            0
        );
        assert_eq!(read_i32(&m, params + 52).unwrap(), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[18], &[dev, 0, 0, 0, out]), 0);
        let plain = read_u64(&m, out).unwrap();
        assert_eq!(
            call(&mut f, &mut m, VTABLE[13], &[plain, lock, 0, 0]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(call(&mut f, &mut m, VTABLE[2], &[plain]), 0);
        put(&mut m, pp + 52, &[1]);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[16], &[dev, pp]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[18], &[dev, 0, 0, 0, out]), 0);
        let again = read_u64(&m, out).unwrap();
        assert_eq!(call(&mut f, &mut m, VTABLE[13], &[again, lock, 0, 0]), 0);
        assert_eq!(call(&mut f, &mut m, VTABLE[14], &[again]), 0);
        assert_eq!(call(&mut f, &mut m, VTABLE[2], &[again]), 0);
        assert_eq!(call(&mut f, &mut m, FrontCall::ChainRelease, &[chain]), 0);
        assert_eq!(call(&mut f, &mut m, DEV_VTBL[2], &[dev]), 0);
        assert_eq!(call(&mut f, &mut m, D3D_VTBL[2], &[factory]), 0);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn implicit_target_uses_device_pixels_and_rebind_restores_full_viewport() {
        let (mut m, mut f) = fronts();
        let (pp, out, vp) = (0x2100, 0x2200, 0x2300);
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
        for (i, value) in [(0, 4u32), (4, 3), (24, 1), (40, 1)] {
            m.write(pp + i, &value.to_le_bytes()).unwrap();
        }
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        let create = |f: &mut Fronts, m: &mut GuestAddressSpace| {
            assert_eq!(
                f.dispatch(D3D_VTBL[16], m, &args(&[factory, 0, 1, 0, 0, pp, out]))
                    .unwrap(),
                0
            );
            read_u64(m, out).unwrap()
        };
        let dev = create(&mut f, &mut m);
        let other = create(&mut f, &mut m);
        let call = |f: &mut Fronts, m: &mut GuestAddressSpace, slot: usize, values: &[u64]| {
            f.dispatch(DEV_VTBL[slot], m, &args(values)).unwrap()
        };
        for (slot, entry) in [
            (28, FrontCall::DevCreateRenderTarget),
            (29, FrontCall::DevCreateUnsupportedTarget),
            (37, FrontCall::DevSetRenderTarget),
            (38, FrontCall::DevGetRenderTarget),
            (39, FrontCall::DevSetDepthStencil),
            (40, FrontCall::DevGetDepthStencil),
        ] {
            assert_eq!(
                read_u64(&m, read_u64(&m, dev).unwrap() + slot * 8).unwrap(),
                f.thunks[&entry]
            );
        }
        m.write(out, &u64::MAX.to_le_bytes()).unwrap();
        assert_eq!(
            call(&mut f, &mut m, 29, &[dev, 4, 3, 22, 0, 0, 0, out]),
            D3DERR_NOTAVAILABLE
        );
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        assert_eq!(
            call(&mut f, &mut m, 38, &[dev, 0xaaaa_0000_0000_0000, out]),
            0
        );
        let back = read_u64(&m, out).unwrap();
        assert_eq!(call(&mut f, &mut m, 18, &[dev, 0, 0, 0, out]), 0);
        assert_eq!(read_u64(&m, out).unwrap(), back);
        assert_eq!(
            f.dispatch(FrontCall::SurfRelease, &mut m, &args(&[back]))
                .unwrap(),
            1
        );
        assert_eq!(call(&mut f, &mut m, 38, &[dev, 1, out]), D3DERR_INVALIDCALL);
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        m.write(0x2ffc, &[0xa5; 4]).unwrap();
        assert_eq!(
            call(&mut f, &mut m, 38, &[dev, 0, 0x2ffc]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(read_i32(&m, 0x2ffc).unwrap() as u32, 0xa5a5_a5a5);

        assert_eq!(call(&mut f, &mut m, 36, &[dev, 4, 3, 22, 0, out, 0]), 0);
        let plain = read_u64(&m, out).unwrap();
        assert_eq!(call(&mut f, &mut m, 38, &[other, 0, out]), 0);
        let foreign = read_u64(&m, out).unwrap();
        for (i, v) in [1, 1, 1, 1, 0.25f32.to_bits(), 0.75f32.to_bits()]
            .into_iter()
            .enumerate()
        {
            m.write(vp + (i * 4) as u64, &v.to_le_bytes()).unwrap();
        }
        assert_eq!(call(&mut f, &mut m, 47, &[dev, vp]), 0);
        for rejected in [
            [dev, 0, plain],
            [dev, 0, foreign],
            [dev, 0, 0],
            [dev, 1, back],
        ] {
            assert_eq!(call(&mut f, &mut m, 37, &rejected), D3DERR_INVALIDCALL);
        }
        assert_eq!(call(&mut f, &mut m, 39, &[dev, back]), D3DERR_INVALIDCALL);
        assert_eq!(call(&mut f, &mut m, 39, &[dev, 0]), 0);
        assert_eq!(call(&mut f, &mut m, 40, &[dev, out]), 0x8876_0866);
        assert_eq!(read_u64(&m, out).unwrap(), 0);
        assert_eq!(call(&mut f, &mut m, 43, &[dev, 0, 0, 1, 0xff102030]), 0);
        let id = f.d3d_devices[&dev].backbuffer.unwrap();
        assert_eq!(f.surface_pixel(&m, id, 1, 1), 0xff102030);
        assert_eq!(f.surface_pixel(&m, id, 3, 2), 0);

        assert_eq!(call(&mut f, &mut m, 37, &[dev, 0, back]), 0);
        assert_eq!(call(&mut f, &mut m, 48, &[dev, vp]), 0);
        for (i, want) in [0, 0, 4, 3, 0, 1f32.to_bits()].into_iter().enumerate() {
            assert_eq!(read_i32(&m, vp + (i * 4) as u64).unwrap() as u32, want);
        }
        assert_eq!(call(&mut f, &mut m, 43, &[dev, 0, 0, 1, 0xff345678]), 0);
        assert_eq!(f.surface_pixel(&m, id, 3, 2), 0xff345678);
        assert_eq!(
            f.dispatch(FrontCall::SurfRelease, &mut m, &args(&[plain]))
                .unwrap(),
            0
        );
        assert_eq!(call(&mut f, &mut m, 16, &[dev, pp]), D3DERR_INVALIDCALL);
        assert_eq!(
            f.dispatch(FrontCall::SurfRelease, &mut m, &args(&[back]))
                .unwrap(),
            0
        );
        assert_eq!(call(&mut f, &mut m, 16, &[dev, pp]), 0);
        assert_eq!(call(&mut f, &mut m, 38, &[dev, 0, out]), 0);
        let new_back = read_u64(&m, out).unwrap();
        assert_ne!(new_back, back);
        assert_eq!(
            call(&mut f, &mut m, 37, &[dev, 0, back]),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(FrontCall::SurfRelease, &mut m, &args(&[new_back]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::SurfRelease, &mut m, &args(&[foreign]))
                .unwrap(),
            0
        );
        assert_eq!(call(&mut f, &mut m, 2, &[other]), 0);
        assert_eq!(call(&mut f, &mut m, 2, &[dev]), 0);
        assert_eq!(
            f.dispatch(D3D_VTBL[2], &mut m, &args(&[factory])).unwrap(),
            0
        );
    }
}
