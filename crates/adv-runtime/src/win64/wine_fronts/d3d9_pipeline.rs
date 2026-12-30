//! Win64 D3D9 3D/textured-quad pipeline on the shared `SurfaceStore`:
//! textures, vertex/index buffers, render/stage/sampler states, transforms,
//! shader/declaration handles, and software triangle rasterization.
use super::*;

pub(super) struct Texture {
    pub(super) device: u64,
    pub(super) surface_id: u32,
    pub(super) format: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) usage: u32,
    pub(super) pool: u32,
    pub(super) refs: u32,
    dirty: Option<Rect>,
    #[cfg(feature = "gpu")]
    pub(super) gpu_image: Option<adv_device::gpu::Image>,
    #[cfg(feature = "gpu")]
    gpu_dirty: Option<Rect>,
    #[cfg(feature = "gpu")]
    gpu_version: u64,
}

pub(super) struct Buffer {
    pub(super) device: u64,
    pub(super) addr: u64,
    pub(super) length: u32,
    pub(super) usage: u32,
    pub(super) fvf: u32,
    pub(super) format: u32,
    pub(super) pool: u32,
    pub(super) is_index: bool,
    pub(super) refs: u32,
}

pub(super) struct DummyObject {
    pub(super) device: u64,
    pub(super) refs: u32,
}

pub(super) const TEX_VTBL: &[FrontCall] = &[
    FrontCall::TexQuery,           // 0 QueryInterface
    FrontCall::TexAddRef,          // 1 AddRef
    FrontCall::TexRelease,         // 2 Release
    FrontCall::TexGetDevice,       // 3 GetDevice
    FrontCall::ReturnZero,         // 4 SetPrivateData
    FrontCall::ReturnZero,         // 5 GetPrivateData
    FrontCall::ReturnZero,         // 6 FreePrivateData
    FrontCall::ReturnZero,         // 7 SetPriority
    FrontCall::ReturnZero,         // 8 GetPriority
    FrontCall::ReturnZero,         // 9 PreLoad
    FrontCall::TexGetType,         // 10 GetType
    FrontCall::ReturnZero,         // 11 SetLOD
    FrontCall::ReturnZero,         // 12 GetLOD
    FrontCall::TexGetLevelCount,   // 13 GetLevelCount
    FrontCall::ReturnZero,         // 14 SetAutoGenFilterType
    FrontCall::ReturnZero,         // 15 GetAutoGenFilterType
    FrontCall::ReturnZero,         // 16 GenerateMipSubLevels
    FrontCall::TexGetLevelDesc,    // 17 GetLevelDesc
    FrontCall::TexGetSurfaceLevel, // 18 GetSurfaceLevel
    FrontCall::TexLockRect,        // 19 LockRect
    FrontCall::TexUnlockRect,      // 20 UnlockRect
    FrontCall::TexAddDirtyRect,    // 21 AddDirtyRect
];

pub(super) const BUF_VTBL: &[FrontCall] = &[
    FrontCall::BufQuery,     // 0 QueryInterface
    FrontCall::BufAddRef,    // 1 AddRef
    FrontCall::BufRelease,   // 2 Release
    FrontCall::BufGetDevice, // 3 GetDevice
    FrontCall::ReturnZero,   // 4 SetPrivateData
    FrontCall::ReturnZero,   // 5 GetPrivateData
    FrontCall::ReturnZero,   // 6 FreePrivateData
    FrontCall::ReturnZero,   // 7 SetPriority
    FrontCall::ReturnZero,   // 8 GetPriority
    FrontCall::ReturnZero,   // 9 PreLoad
    FrontCall::BufGetType,   // 10 GetType
    FrontCall::BufLock,      // 11 Lock
    FrontCall::BufUnlock,    // 12 Unlock
    FrontCall::BufGetDesc,   // 13 GetDesc
];

pub(super) const DUMMY_COM_VTBL: &[FrontCall] = &[
    FrontCall::DummyComQuery,   // 0 QueryInterface
    FrontCall::DummyComAddRef,  // 1 AddRef
    FrontCall::DummyComRelease, // 2 Release
    FrontCall::DummyComDevice,  // 3 GetDevice
    FrontCall::ReturnZero,      // 4 GetDeclaration / GetFunction
];

#[derive(Clone, Copy)]
struct RasterVertex {
    x: f32,
    y: f32,
    z: f32,
    #[cfg(feature = "gpu")]
    rhw: f32,
    #[cfg(feature = "gpu")]
    clip: Option<[f32; 4]>,
    u: f32,
    v: f32,
    color: [u8; 4], // BGRA
}

impl Fronts {
    pub(super) fn d3d_pipeline_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        match call {
            DevUpdateTexture => self.dev_update_texture(m, a),
            DevCreateTexture => self.dev_create_texture(m, a),
            DevCreateVertexBuffer => self.dev_create_buffer(m, a, false),
            DevCreateIndexBuffer => self.dev_create_buffer(m, a, true),
            DevCreateRenderTarget => self.dev_create_render_target(m, a),
            DevSetTransform => self.dev_set_transform(m, a),
            DevGetTransform => self.dev_get_transform(m, a),
            DevSetTexture => self.dev_set_texture(a),
            DevGetTexture => self.dev_get_texture(m, a),
            DevSetTextureStageState => self.dev_set_stage_state(a),
            DevGetTextureStageState => self.dev_get_stage_state(m, a),
            DevSetSamplerState => self.dev_set_sampler_state(a),
            DevGetSamplerState => self.dev_get_sampler_state(m, a),
            DevSetFvf => self.dev_set_fvf(a),
            DevGetFvf => self.dev_get_fvf(m, a),
            DevSetStreamSource => self.dev_set_stream_source(a),
            DevGetStreamSource => self.dev_get_stream_source(m, a),
            DevSetIndices => self.dev_set_indices(a),
            DevGetIndices => self.dev_get_indices(m, a),
            DevCreateVertexDeclaration => self.dev_create_dummy_obj(m, a),
            // Programmable shaders are not executed: caps report no SM support,
            // and creation fails instead of minting a silent dummy object.
            DevCreateVertexShader | DevCreatePixelShader => self.dev_reject_shader(m, a),
            DevSetVertexDeclaration => {
                let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                d.vertex_decl = a[1];
                Ok(0)
            }
            DevGetVertexDeclaration => {
                let Some(d) = self.d3d_devices.get(&a[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                if a[1] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                write_u64(m, a[1], d.vertex_decl)?;
                Ok(0)
            }
            DevSetVertexShader => {
                let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                d.vertex_shader = a[1];
                Ok(0)
            }
            DevGetVertexShader => {
                let Some(d) = self.d3d_devices.get(&a[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                if a[1] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                write_u64(m, a[1], d.vertex_shader)?;
                Ok(0)
            }
            DevSetPixelShader => {
                let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                d.pixel_shader = a[1];
                Ok(0)
            }
            DevGetPixelShader => {
                let Some(d) = self.d3d_devices.get(&a[0]) else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                if a[1] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                write_u64(m, a[1], d.pixel_shader)?;
                Ok(0)
            }
            DevDrawPrimitive => self.dev_draw_primitive(m, a),
            DevDrawIndexedPrimitive => self.dev_draw_indexed_primitive(m, a),
            DevDrawPrimitiveUp => self.dev_draw_primitive_up(m, a),
            DevDrawIndexedPrimitiveUp => self.dev_draw_indexed_primitive_up(m, a),
            TexQuery | TexAddRef | TexRelease | TexGetDevice | TexGetType | TexGetLevelCount
            | TexGetLevelDesc | TexGetSurfaceLevel | TexLockRect | TexUnlockRect
            | TexAddDirtyRect => self.tex_call(call, m, a),
            BufQuery | BufAddRef | BufRelease | BufGetDevice | BufGetType | BufLock | BufUnlock
            | BufGetDesc => self.buf_call(call, m, a),
            DummyComQuery | DummyComAddRef | DummyComRelease | DummyComDevice => {
                self.dummy_com_call(call, m, a)
            }
            _ => unreachable!(),
        }
    }

    fn dev_create_texture(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // CreateTexture(this, Width, Height, Levels, Usage, Format, Pool, ppTexture, pSharedHandle)
        let out_ptr = a[7];
        if out_ptr == 0 || !self.d3d_devices.contains_key(&a[0]) {
            return Ok(D3DERR_INVALIDCALL);
        }
        write_u64(m, out_ptr, 0)?;
        let width = (a[1] as u32).max(1);
        let height = (a[2] as u32).max(1);
        let usage = a[4] as u32;
        let format = a[5] as u32;
        let pool = a[6] as u32;
        let pixel_format = match format {
            21 | 22 => PixelFormat::Bgra32,
            23 => PixelFormat::Rgb565,
            25 => PixelFormat::Rgb555,
            28 => PixelFormat::Indexed8,
            _ => PixelFormat::Bgra32,
        };
        #[cfg(feature = "gpu")]
        let native_rt = if usage & 1 != 0
            && pool == 0
            && matches!(format, 21 | 22)
            && self
                .d3d_devices
                .get(&a[0])
                .and_then(|d| d.backbuffer)
                .is_some_and(|id| self.is_native_surface(id))
            && self.init_d3d9_gpu()
        {
            let target = self
                .d3d9_gpu
                .as_ref()
                .unwrap()
                .borrow()
                .target(width, height, false)
                .ok();
            if let Some(target) = target {
                let target = if format == 22 {
                    target.with_alpha_mode(adv_device::gpu::AlphaMode::Opaque)
                } else {
                    target
                };
                let image = target.image.clone();
                Some((self.store.insert_native(target)?, image))
            } else {
                None
            }
        } else {
            None
        };
        #[cfg(feature = "gpu")]
        let (surface_id, gpu_image) = if let Some((id, img)) = native_rt {
            (id, Some(img))
        } else {
            let id =
                match self
                    .store
                    .create(width, height, false, pixel_format, &mut guest_memory(m))
                {
                    Ok(id) => id,
                    Err(e) if e == "surface arena exhausted" => return Ok(0x8876_017c),
                    Err(e) => return Err(e),
                };
            (id, None)
        };
        #[cfg(not(feature = "gpu"))]
        let surface_id =
            match self
                .store
                .create(width, height, false, pixel_format, &mut guest_memory(m))
            {
                Ok(id) => id,
                Err(e) if e == "surface arena exhausted" => return Ok(0x8876_017c),
                Err(e) => return Err(e),
            };
        let obj = self.create_object(m, 0xd37e, TEX_VTBL)?;
        self.d3d_textures.insert(
            obj,
            Texture {
                device: a[0],
                surface_id,
                format,
                width,
                height,
                usage,
                pool,
                refs: 1,
                dirty: Some(self.store[surface_id].rect()),
                #[cfg(feature = "gpu")]
                gpu_version: if gpu_image.is_some() { 0 } else { u64::MAX },
                #[cfg(feature = "gpu")]
                gpu_image,
                #[cfg(feature = "gpu")]
                gpu_dirty: None,
            },
        );
        if let Some(d) = self.d3d_devices.get_mut(&a[0]) {
            d.refs = d.refs.saturating_add(1);
        }
        write_u64(m, out_ptr, obj)?;
        Ok(0)
    }

    // spec: DEV-FRAME-17 DEV-UPDATE-1
    fn dev_update_texture(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let (Some(src), Some(dst)) = (self.d3d_textures.get(&a[1]), self.d3d_textures.get(&a[2]))
        else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if src.device != a[0]
            || dst.device != a[0]
            || src.pool != 2
            || dst.pool != 0
            || (src.width, src.height, src.format) != (dst.width, dst.height, dst.format)
            || !matches!(src.format, 21 | 22 | 23 | 25 | 28)
            || self.store[src.surface_id].locked.is_some()
            || self.store[dst.surface_id].locked.is_some()
        {
            return Ok(D3DERR_INVALIDCALL);
        }
        // The software frontend exposes one level. The store completes the
        // copy synchronously before we retire the source's dirty region.
        if let Some(rect) = src.dirty {
            let src_sid = src.surface_id;
            let dst_sid = dst.surface_id;
            let dst_format = dst.format;
            let dst_w = dst.width;
            let dst_h = dst.height;
            #[cfg(feature = "gpu")]
            let use_gpu = self
                .d3d_devices
                .get(&a[0])
                .and_then(|d| d.backbuffer)
                .is_some_and(|id| self.is_native_surface(id));
            #[cfg(feature = "gpu")]
            if use_gpu && self.init_d3d9_gpu() {
                let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();
                let dst_tex = self.d3d_textures.get_mut(&a[2]).unwrap();
                let image = match dst_tex.gpu_image.as_ref() {
                    Some(img) => img.clone(),
                    None => {
                        let texel = d3d9_texel_format(dst_format);
                        let img = gpu
                            .texture(dst_w, dst_h, 1, texel)
                            .map_err(|e| e.to_string())?;
                        dst_tex.gpu_image = Some(img.clone());
                        img
                    }
                };
                upload_surface_rect_to_gpu(
                    &self.store,
                    src_sid,
                    dst_format,
                    rect,
                    m,
                    &mut gpu,
                    &image,
                )?;
                dst_tex.gpu_dirty = None;
                dst_tex.gpu_version = self.store[dst_sid].version;
                self.d3d_textures.get_mut(&a[1]).unwrap().dirty = None;
                return Ok(0);
            }
            let _ = (dst_format, dst_w, dst_h);
            self.store
                .copy(src_sid, rect, dst_sid, rect, &mut guest_memory(m))?;
            self.d3d_textures.get_mut(&a[1]).unwrap().dirty = None;
        }
        Ok(0)
    }

    fn dev_create_buffer(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
        is_index: bool,
    ) -> Result<u64, String> {
        // VB: (this, Length, Usage, FVF, Pool, ppVB, pSharedHandle)
        // IB: (this, Length, Usage, Format, Pool, ppIB, pSharedHandle)
        let out_ptr = a[5];
        if out_ptr == 0 || !self.d3d_devices.contains_key(&a[0]) {
            return Ok(D3DERR_INVALIDCALL);
        }
        write_u64(m, out_ptr, 0)?;
        let length = (a[1] as u32).max(16);
        let usage = a[2] as u32;
        let fvf_or_fmt = a[3] as u32;
        let pool = a[4] as u32;
        let pages = u64::from(length).div_ceil(PAGE).max(1) * PAGE;
        let addr = self.d3d_buf_cursor;
        self.d3d_buf_cursor = addr.saturating_add(pages);
        map_write(m, addr, pages)?;
        let obj = self.create_object(m, 0xd3bf, BUF_VTBL)?;
        self.d3d_buffers.insert(
            obj,
            Buffer {
                device: a[0],
                addr,
                length,
                usage,
                fvf: if is_index { 0 } else { fvf_or_fmt },
                format: if is_index { fvf_or_fmt } else { 0 },
                pool,
                is_index,
                refs: 1,
            },
        );
        if let Some(d) = self.d3d_devices.get_mut(&a[0]) {
            d.refs = d.refs.saturating_add(1);
        }
        write_u64(m, out_ptr, obj)?;
        Ok(0)
    }

    fn dev_create_render_target(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // CreateRenderTarget(this, Width, Height, Format, MultiSample, MultisampleQuality, Lockable, ppSurface, pSharedHandle)
        let out_ptr = a[7];
        if out_ptr == 0 || !self.d3d_devices.contains_key(&a[0]) {
            return Ok(D3DERR_INVALIDCALL);
        }
        write_u64(m, out_ptr, 0)?;
        let width = (a[1] as u32).max(1);
        let height = (a[2] as u32).max(1);
        let format = a[3] as u32;
        let lockable = a[6] as u32 != 0;
        #[cfg(feature = "gpu")]
        let native_id = if !lockable
            && matches!(format, 21 | 22)
            && self
                .d3d_devices
                .get(&a[0])
                .and_then(|d| d.backbuffer)
                .is_some_and(|id| self.is_native_surface(id))
            && self.init_d3d9_gpu()
        {
            let target = self
                .d3d9_gpu
                .as_ref()
                .unwrap()
                .borrow()
                .target(width, height, false)
                .ok();
            if let Some(target) = target {
                let target = if format == 22 {
                    target.with_alpha_mode(adv_device::gpu::AlphaMode::Opaque)
                } else {
                    target
                };
                Some(self.store.insert_native(target)?)
            } else {
                None
            }
        } else {
            None
        };
        let _ = lockable;
        #[cfg(feature = "gpu")]
        let surface_id = if let Some(id) = native_id {
            id
        } else {
            match self.store.create(
                width,
                height,
                false,
                PixelFormat::Bgra32,
                &mut guest_memory(m),
            ) {
                Ok(id) => id,
                Err(e) if e == "surface arena exhausted" => return Ok(0x8876_017c),
                Err(e) => return Err(e),
            }
        };
        #[cfg(not(feature = "gpu"))]
        let surface_id = match self.store.create(
            width,
            height,
            false,
            PixelFormat::Bgra32,
            &mut guest_memory(m),
        ) {
            Ok(id) => id,
            Err(e) if e == "surface arena exhausted" => return Ok(0x8876_017c),
            Err(e) => return Err(e),
        };
        let obj = self.create_d3d_surface_wrapper(m, a[0], surface_id, format, false, 0)?;
        write_u64(m, out_ptr, obj)?;
        Ok(0)
    }

    fn dev_create_dummy_obj(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // (this, pDeclOrFunction, ppOut) — vertex declarations only.
        if a[2] == 0 || !self.d3d_devices.contains_key(&a[0]) {
            return Ok(D3DERR_INVALIDCALL);
        }
        let obj = self.create_object(m, 0xd30b, DUMMY_COM_VTBL)?;
        self.d3d_dummies.insert(
            obj,
            DummyObject {
                device: a[0],
                refs: 1,
            },
        );
        if let Some(d) = self.d3d_devices.get_mut(&a[0]) {
            d.refs = d.refs.saturating_add(1);
        }
        write_u64(m, a[2], obj)?;
        Ok(0)
    }

    fn dev_reject_shader(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // (this, pFunction, ppOut)
        if a[2] != 0 {
            let _ = write_u64(m, a[2], 0);
        }
        if !self.d3d_devices.contains_key(&a[0]) || a[1] == 0 || a[2] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        Ok(D3DERR_INVALIDCALL)
    }

    fn dev_set_transform(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if a[2] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let mut raw = [0u8; 64];
        m.read(a[2], &mut raw).map_err(|e| format!("{e:?}"))?;
        let mut mat = [0.0f32; 16];
        for (i, slot) in mat.iter_mut().enumerate() {
            *slot = f32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
        }
        d.transforms.insert(a[1] as u32, mat);
        Ok(0)
    }

    fn dev_get_transform(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if a[2] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let mat = d
            .transforms
            .get(&(a[1] as u32))
            .copied()
            .unwrap_or(IDENTITY_4X4);
        let mut raw = [0u8; 64];
        for (i, val) in mat.iter().enumerate() {
            raw[i * 4..i * 4 + 4].copy_from_slice(&val.to_le_bytes());
        }
        m.write(a[2], &raw).map_err(|e| format!("{e:?}"))?;
        Ok(0)
    }

    fn dev_set_texture(&mut self, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let stage = a[1] as usize;
        if stage < d.textures.len() {
            d.textures[stage] = (a[2] != 0).then_some(a[2]);
        }
        Ok(0)
    }

    fn dev_get_texture(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let stage = a[1] as usize;
        if a[2] == 0 || stage >= d.textures.len() {
            return Ok(D3DERR_INVALIDCALL);
        }
        let tex = d.textures[stage].unwrap_or(0);
        if tex != 0
            && let Some(t) = self.d3d_textures.get_mut(&tex)
        {
            t.refs = t.refs.saturating_add(1);
        }
        write_u64(m, a[2], tex)?;
        Ok(0)
    }

    fn dev_set_stage_state(&mut self, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        d.stage_states
            .insert((a[1] as u32, a[2] as u32), a[3] as u32);
        Ok(0)
    }

    fn dev_get_stage_state(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if a[3] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let val = d
            .stage_states
            .get(&(a[1] as u32, a[2] as u32))
            .copied()
            .unwrap_or(0);
        m.write(a[3], &val.to_le_bytes())
            .map_err(|e| format!("{e:?}"))?;
        Ok(0)
    }

    fn dev_set_sampler_state(&mut self, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        d.sampler_states
            .insert((a[1] as u32, a[2] as u32), a[3] as u32);
        Ok(0)
    }

    fn dev_get_sampler_state(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if a[3] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let val = d
            .sampler_states
            .get(&(a[1] as u32, a[2] as u32))
            .copied()
            .unwrap_or(0);
        m.write(a[3], &val.to_le_bytes())
            .map_err(|e| format!("{e:?}"))?;
        Ok(0)
    }

    fn dev_set_fvf(&mut self, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        d.fvf = a[1] as u32;
        Ok(0)
    }

    fn dev_get_fvf(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if a[1] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        m.write(a[1], &d.fvf.to_le_bytes())
            .map_err(|e| format!("{e:?}"))?;
        Ok(0)
    }

    fn dev_set_stream_source(&mut self, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let stream = a[1] as usize;
        if stream < d.streams.len() {
            d.streams[stream] = (a[2], a[3] as u32, a[4] as u32);
        }
        Ok(0)
    }

    fn dev_get_stream_source(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let stream = a[1] as usize;
        if stream >= d.streams.len() || a[2] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let (vb, offset, stride) = d.streams[stream];
        write_u64(m, a[2], vb)?;
        if a[3] != 0 {
            m.write(a[3], &offset.to_le_bytes())
                .map_err(|e| format!("{e:?}"))?;
        }
        if a[4] != 0 {
            m.write(a[4], &stride.to_le_bytes())
                .map_err(|e| format!("{e:?}"))?;
        }
        Ok(0)
    }

    fn dev_set_indices(&mut self, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        d.indices = a[1];
        Ok(0)
    }

    fn dev_get_indices(&mut self, m: &mut GuestAddressSpace, a: &[u64; 8]) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        if a[1] == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        write_u64(m, a[1], d.indices)?;
        Ok(0)
    }

    fn tex_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        if matches!(call, TexLockRect | TexAddDirtyRect) {
            let Some(tex) = self.d3d_textures.get(&a[0]) else {
                return Ok(D3DERR_INVALIDCALL);
            };
            let id = tex.surface_id;
            let dirty_only = call == TexAddDirtyRect;
            let Some(rect) = self.surface_region(m, id, if dirty_only { a[1] } else { a[3] })
            else {
                return Ok(D3DERR_INVALIDCALL);
            };
            if !dirty_only {
                if a[1] as u32 != 0
                    || a[2] == 0
                    || self.store[id].locked.is_some()
                    || m.check(a[2], 16, adv_cpu::amd64::Access::Write).is_err()
                {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let read = a[4] & 0x10 != 0;
                let access = if read { Access::Read } else { Access::Write };
                let surface = self
                    .store
                    .cpu_access(id, rect, access, &mut guest_memory(m))?;
                let mut out = [0; 16];
                out[..4].copy_from_slice(&surface.pitch.to_le_bytes());
                out[8..].copy_from_slice(&surface.row(rect.x, rect.y).to_le_bytes());
                m.write(a[2], &out).map_err(|e| format!("{e:?}"))?;
                self.store.get_mut(id).unwrap().locked = Some((rect, read));
                if read || a[4] & 0x8000 != 0 {
                    // D3DLOCK_NO_DIRTY_UPDATE
                    return Ok(0);
                }
            }
            let tex = self.d3d_textures.get_mut(&a[0]).unwrap();
            tex.dirty = Some(tex.dirty.map_or(rect, |old| old.union(rect)));
            return Ok(0);
        }
        let Some(tex) = self.d3d_textures.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        match call {
            TexQuery => {
                if a[1] == 0 || a[2] == 0 {
                    return Ok(0x8000_4003);
                }
                write_u64(m, a[2], a[0])?;
                tex.refs = tex.refs.saturating_add(1);
                Ok(0)
            }
            TexAddRef => {
                tex.refs = tex.refs.saturating_add(1);
                Ok(u64::from(tex.refs))
            }
            TexRelease => {
                tex.refs = tex.refs.saturating_sub(1);
                let refs = tex.refs;
                if refs == 0 {
                    let removed = self.d3d_textures.remove(&a[0]).unwrap();
                    self.store.delete(removed.surface_id);
                    self.release_device(removed.device);
                }
                Ok(u64::from(refs))
            }
            TexGetDevice => {
                if a[1] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let dev = tex.device;
                if let Some(d) = self.d3d_devices.get_mut(&dev) {
                    d.refs = d.refs.saturating_add(1);
                }
                write_u64(m, a[1], dev)?;
                Ok(0)
            }
            TexGetType => Ok(3), // D3DRTYPE_TEXTURE
            TexGetLevelCount => Ok(1),
            TexGetLevelDesc => {
                if a[1] as u32 != 0 || a[2] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let fields = [
                    tex.format, 1u32, tex.usage, tex.pool, 0, 0, tex.width, tex.height,
                ];
                let mut raw = [0u8; 32];
                for (i, v) in fields.iter().enumerate() {
                    raw[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                m.write(a[2], &raw).map_err(|e| format!("{e:?}"))?;
                Ok(0)
            }
            TexGetSurfaceLevel => {
                if a[1] as u32 != 0 || a[2] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let (dev, sid, fmt, pool) = (tex.device, tex.surface_id, tex.format, tex.pool);
                let surf = self.create_d3d_surface_wrapper(m, dev, sid, fmt, true, pool)?;
                write_u64(m, a[2], surf)?;
                Ok(0)
            }
            TexUnlockRect => {
                if a[1] as u32 != 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let surface = self.store.get_mut(tex.surface_id).unwrap();
                let Some((rect, read)) = surface.locked.take() else {
                    return Ok(D3DERR_INVALIDCALL);
                };
                if !read {
                    surface.version += 1;
                    #[cfg(feature = "gpu")]
                    {
                        tex.gpu_dirty = Some(tex.gpu_dirty.map_or(rect, |old| old.union(rect)));
                    }
                    let _ = rect;
                }
                Ok(0)
            }
            _ => unreachable!(),
        }
    }

    fn buf_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        let Some(buf) = self.d3d_buffers.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        match call {
            BufQuery => {
                if a[1] == 0 || a[2] == 0 {
                    return Ok(0x8000_4003);
                }
                write_u64(m, a[2], a[0])?;
                buf.refs = buf.refs.saturating_add(1);
                Ok(0)
            }
            BufAddRef => {
                buf.refs = buf.refs.saturating_add(1);
                Ok(u64::from(buf.refs))
            }
            BufRelease => {
                buf.refs = buf.refs.saturating_sub(1);
                let refs = buf.refs;
                if refs == 0 {
                    let removed = self.d3d_buffers.remove(&a[0]).unwrap();
                    self.release_device(removed.device);
                }
                Ok(u64::from(refs))
            }
            BufGetDevice => {
                if a[1] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let dev = buf.device;
                if let Some(d) = self.d3d_devices.get_mut(&dev) {
                    d.refs = d.refs.saturating_add(1);
                }
                write_u64(m, a[1], dev)?;
                Ok(0)
            }
            BufGetType => Ok(if buf.is_index { 7 } else { 6 }),
            BufLock => {
                // Lock(this, OffsetToLock, SizeToLock, ppbData, Flags)
                if a[3] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let offset = a[1] as u32;
                if offset >= buf.length {
                    return Ok(D3DERR_INVALIDCALL);
                }
                write_u64(m, a[3], buf.addr + u64::from(offset))?;
                Ok(0)
            }
            BufUnlock => Ok(0),
            BufGetDesc => {
                if a[1] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let fields = if buf.is_index {
                    [buf.format, 7u32, buf.usage, buf.pool, buf.length, 0]
                } else {
                    [100u32, 6u32, buf.usage, buf.pool, buf.length, buf.fvf]
                };
                let mut raw = [0u8; 24];
                for (i, v) in fields.iter().enumerate() {
                    raw[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                m.write(a[1], &raw).map_err(|e| format!("{e:?}"))?;
                Ok(0)
            }
            _ => unreachable!(),
        }
    }

    fn dummy_com_call(
        &mut self,
        call: FrontCall,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        use FrontCall::*;
        let Some(obj) = self.d3d_dummies.get_mut(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        match call {
            DummyComQuery => {
                if a[1] == 0 || a[2] == 0 {
                    return Ok(0x8000_4003);
                }
                write_u64(m, a[2], a[0])?;
                obj.refs = obj.refs.saturating_add(1);
                Ok(0)
            }
            DummyComAddRef => {
                obj.refs = obj.refs.saturating_add(1);
                Ok(u64::from(obj.refs))
            }
            DummyComRelease => {
                obj.refs = obj.refs.saturating_sub(1);
                let refs = obj.refs;
                if refs == 0 {
                    let removed = self.d3d_dummies.remove(&a[0]).unwrap();
                    self.release_device(removed.device);
                }
                Ok(u64::from(refs))
            }
            DummyComDevice => {
                if a[1] == 0 {
                    return Ok(D3DERR_INVALIDCALL);
                }
                let dev = obj.device;
                if let Some(d) = self.d3d_devices.get_mut(&dev) {
                    d.refs = d.refs.saturating_add(1);
                }
                write_u64(m, a[1], dev)?;
                Ok(0)
            }
            _ => unreachable!(),
        }
    }

    fn dev_draw_primitive(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // DrawPrimitive(this, PrimitiveType, StartVertex, PrimitiveCount)
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let (vb_handle, stream_off, stride) = d.streams[0];
        let Some(vb) = self.d3d_buffers.get(&vb_handle) else {
            return Ok(0);
        };
        let prim_type = a[1] as u32;
        let start = a[2] as u32;
        let prim_count = a[3] as u32;
        let vcount = primitive_vertex_count(prim_type, prim_count);
        if vcount == 0 || stride == 0 {
            return Ok(0);
        }
        let base = vb.addr + u64::from(stream_off) + u64::from(start) * u64::from(stride);
        self.rasterize_primitives(m, a[0], prim_type, prim_count, base, stride, None)
    }

    fn dev_draw_indexed_primitive(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // DrawIndexedPrimitive(this, Type, BaseVertexIndex, MinIndex, NumVertices, StartIndex, PrimitiveCount)
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let (vb_handle, stream_off, stride) = d.streams[0];
        let Some(vb) = self.d3d_buffers.get(&vb_handle) else {
            return Ok(0);
        };
        let Some(ib) = self.d3d_buffers.get(&d.indices) else {
            return Ok(0);
        };
        let prim_type = a[1] as u32;
        let base_vertex = a[2] as i32;
        let start_index = a[5] as u32;
        let prim_count = a[6] as u32;
        let is_u32 = ib.format == 102; // D3DFMT_INDEX32
        let idx_size = if is_u32 { 4u64 } else { 2u64 };
        let ib_base = ib.addr + u64::from(start_index) * idx_size;
        let vb_base = vb.addr + u64::from(stream_off);
        self.rasterize_primitives(
            m,
            a[0],
            prim_type,
            prim_count,
            vb_base,
            stride,
            Some((ib_base, is_u32, base_vertex)),
        )
    }

    fn dev_draw_primitive_up(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // DrawPrimitiveUP(this, PrimitiveType, PrimitiveCount, pVertexStreamZeroData, VertexStreamZeroStride)
        let prim_type = a[1] as u32;
        let prim_count = a[2] as u32;
        let vptr = a[3];
        let stride = a[4] as u32;
        if vptr == 0 || stride == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        self.rasterize_primitives(m, a[0], prim_type, prim_count, vptr, stride, None)
    }

    fn dev_draw_indexed_primitive_up(
        &mut self,
        m: &mut GuestAddressSpace,
        a: &[u64; 8],
    ) -> Result<u64, String> {
        // DrawIndexedPrimitiveUP(this, PrimitiveType, MinVertexIndex, NumVertices, PrimitiveCount,
        //                        pIndexData, IndexDataFormat, pVertexStreamZeroData, VertexStreamZeroStride)
        let prim_type = a[1] as u32;
        let prim_count = a[4] as u32;
        let iptr = a[5];
        let is_u32 = (a[6] as u32) == 102;
        let vptr = a[7];
        if vptr == 0 || iptr == 0 {
            return Ok(D3DERR_INVALIDCALL);
        }
        let Some(d) = self.d3d_devices.get(&a[0]) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let stride = fvf_stride(d.fvf).max(16);
        self.rasterize_primitives(
            m,
            a[0],
            prim_type,
            prim_count,
            vptr,
            stride,
            Some((iptr, is_u32, 0)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn rasterize_primitives(
        &mut self,
        m: &mut GuestAddressSpace,
        dev_handle: u64,
        prim_type: u32,
        prim_count: u32,
        vbase: u64,
        stride: u32,
        indexed: Option<(u64, bool, i32)>,
    ) -> Result<u64, String> {
        let Some(d) = self.d3d_devices.get_mut(&dev_handle) else {
            return Ok(D3DERR_INVALIDCALL);
        };
        let Some(rt_id) = d.current_rt.or(d.backbuffer) else {
            return Ok(D3DERR_DEVICELOST);
        };
        let vcount = primitive_vertex_count(prim_type, prim_count);
        if vcount == 0 || stride == 0 {
            return Ok(0);
        }
        let fvf = if d.fvf != 0 { d.fvf } else { 0x144 }; // default XYZRHW|DIFFUSE|TEX1
        let vp = d.viewport;
        let clip = if d.scissor_enabled {
            intersect_rect(vp, d.scissor)
        } else {
            vp
        };
        if clip.w == 0 || clip.h == 0 {
            return Ok(0);
        }
        let alpha_blend = d.render_states.get(&27).copied().unwrap_or(0) != 0;
        let src_blend = d.render_states.get(&19).copied().unwrap_or(5); // D3DBLEND_SRCALPHA
        let dst_blend = d.render_states.get(&20).copied().unwrap_or(6); // D3DBLEND_INVSRCALPHA
        let sw_sampler = SwSampler::from_states(&d.sampler_states);
        let tex_surface_id = d.textures[0]
            .and_then(|h| self.d3d_textures.get(&h))
            .map(|t| t.surface_id);
        let world = d.transforms.get(&256).copied().unwrap_or(IDENTITY_4X4);
        let view = d.transforms.get(&2).copied().unwrap_or(IDENTITY_4X4);
        let proj = d.transforms.get(&3).copied().unwrap_or(IDENTITY_4X4);
        let wvp = mat_mul(&mat_mul(&world, &view), &proj);

        // Decode needed vertices.
        let mut verts = Vec::with_capacity(vcount.min(4096) as usize);
        let limit = vcount.min(4096);
        for i in 0..limit {
            let vidx = if let Some((ibase, is_u32, base_v)) = indexed {
                let raw_i = if is_u32 {
                    let mut b = [0u8; 4];
                    if m.read(ibase + u64::from(i) * 4, &mut b).is_err() {
                        return Ok(0);
                    }
                    u32::from_le_bytes(b) as i32
                } else {
                    let mut b = [0u8; 2];
                    if m.read(ibase + u64::from(i) * 2, &mut b).is_err() {
                        return Ok(0);
                    }
                    u16::from_le_bytes(b) as i32
                };
                (raw_i + base_v).max(0) as u32
            } else {
                i
            };
            let addr = vbase + u64::from(vidx) * u64::from(stride);
            let Some(v) = decode_vertex(m, addr, fvf, &wvp, vp, d.depth_range.map(f32::from_bits))
            else {
                return Ok(0);
            };
            verts.push(v);
        }

        let Some(rt) = self.store.get(rt_id) else {
            return Ok(0);
        };
        let (rt_w, rt_h) = (rt.width, rt.height);

        #[cfg(feature = "gpu")]
        if let Some(target) = self.store.native_target(rt_id) {
            return self.draw_primitives_gpu(m, dev_handle, rt_id, target, prim_type, &verts);
        }

        let rt_rows: Vec<u64> = (0..rt_h).map(|y| rt.row(0, y)).collect();

        // Build triangle list from primitive topology.
        let mut tris: Vec<[RasterVertex; 3]> = Vec::new();
        match prim_type {
            4 => {
                // D3DPT_TRIANGLELIST
                for tri in verts.as_chunks::<3>().0 {
                    tris.push([tri[0], tri[1], tri[2]]);
                }
            }
            5 => {
                // D3DPT_TRIANGLESTRIP
                for i in 0..verts.len().saturating_sub(2) {
                    if i % 2 == 0 {
                        tris.push([verts[i], verts[i + 1], verts[i + 2]]);
                    } else {
                        tris.push([verts[i + 1], verts[i], verts[i + 2]]);
                    }
                }
            }
            6 => {
                // D3DPT_TRIANGLEFAN
                for i in 1..verts.len().saturating_sub(1) {
                    tris.push([verts[0], verts[i], verts[i + 1]]);
                }
            }
            _ => {}
        }

        let x_min_clip = clip.x.min(rt_w) as i32;
        let y_min_clip = clip.y.min(rt_h) as i32;
        let x_max_clip = (clip.x + clip.w).min(rt_w) as i32;
        let y_max_clip = (clip.y + clip.h).min(rt_h) as i32;

        // Fast path for axis-aligned 2D quads (the dominant D3D9 2D blit workload):
        // single pass over the rectangle without barycentrics or full-texture snapshots.
        let depth_func = d.render_states.get(&23).copied().unwrap_or(4); // LESSEQUAL
        let depth_write = d.render_states.get(&14).copied().unwrap_or(1) != 0;
        let mut depth = d
            .depth
            .as_mut()
            .filter(|_| d.render_states.get(&7).copied().unwrap_or(1) != 0);
        if let Some(quad) = detect_axis_aligned_quad(&tris) {
            if tex_surface_id != Some(rt_id) {
                if depth.is_none() || quad.const_z.is_some() {
                    if depth.is_some() && depth_func == 1 {
                        return Ok(0);
                    }
                    let tex_meta = tex_surface_id.and_then(|tid| {
                        let s = self.store.get(tid)?;
                        if s.width == 0 || s.height == 0 {
                            return None;
                        }
                        let rows: Vec<u64> = (0..s.height).map(|y| s.row(0, y)).collect();
                        Some((s.width, s.height, rows))
                    });
                    if rasterize_axis_aligned_quad(
                        m,
                        &rt_rows,
                        quad,
                        x_min_clip,
                        y_min_clip,
                        x_max_clip,
                        y_max_clip,
                        tex_meta.as_ref(),
                        sw_sampler,
                        alpha_blend,
                        src_blend,
                        dst_blend,
                        depth.as_deref_mut(),
                        depth_func,
                        depth_write,
                    ) {
                        return Ok(0);
                    }
                    if d3d_draw_profile_enabled() {
                        D3D_PROF_MISS_DEPTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                } else if d3d_draw_profile_enabled() {
                    D3D_PROF_MISS_DEPTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            } else if d3d_draw_profile_enabled() {
                D3D_PROF_MISS_SELF_RT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        } else if d3d_draw_profile_enabled() {
            D3D_PROF_MISS_QUAD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if d3d_draw_profile_enabled() {
            D3D_PROF_TRI_FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        // Snapshot texture pixels if bound (for general triangle rasterization).
        let tex_snap = tex_surface_id.and_then(|tid| {
            let s = self.store.get(tid)?;
            let row_bytes = (s.width as usize).checked_mul(4)?;
            let mut buf = vec![0u8; row_bytes.checked_mul(s.height as usize)?];
            for y in 0..s.height {
                let dst = (y as usize) * row_bytes;
                if m.read(s.row(0, y), &mut buf[dst..dst + row_bytes]).is_err() {
                    return None;
                }
            }
            Some((s.width, s.height, buf))
        });

        for [v0, v1, v2] in tris {
            let min_x = (v0.x.min(v1.x).min(v2.x).floor() as i32).max(x_min_clip);
            let max_x = (v0.x.max(v1.x).max(v2.x).ceil() as i32).min(x_max_clip - 1);
            let min_y = (v0.y.min(v1.y).min(v2.y).floor() as i32).max(y_min_clip);
            let max_y = (v0.y.max(v1.y).max(v2.y).ceil() as i32).min(y_max_clip - 1);
            if min_x > max_x || min_y > max_y {
                continue;
            }
            let area = edge(v0.x, v0.y, v1.x, v1.y, v2.x, v2.y);
            if area.abs() < 1e-6 {
                continue;
            }
            let inv_area = 1.0 / area;
            let row_w = (max_x - min_x + 1) as usize;
            let mut row_buf = vec![0u8; row_w * 4];
            for py in min_y..=max_y {
                let row_addr = rt_rows[py as usize] + (min_x as u64) * 4;
                if m.read(row_addr, &mut row_buf).is_err() {
                    continue;
                }
                let fy = py as f32 + 0.5;
                let mut touched = false;
                for px in min_x..=max_x {
                    let fx = px as f32 + 0.5;
                    let w0 = edge(v1.x, v1.y, v2.x, v2.y, fx, fy) * inv_area;
                    let w1 = edge(v2.x, v2.y, v0.x, v0.y, fx, fy) * inv_area;
                    let w2 = 1.0 - w0 - w1;
                    if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                        continue;
                    }
                    if let Some(depth) = depth.as_deref_mut() {
                        if px as u32 >= depth.width || py as u32 >= depth.height {
                            continue;
                        }
                        let z = d3d9_swapchain::depth_value(v0.z * w0 + v1.z * w1 + v2.z * w2);
                        let previous =
                            &mut depth.pixels[(py as u32 * depth.width + px as u32) as usize];
                        let passes = match depth_func {
                            1 => false,
                            2 => z < *previous,
                            3 => z == *previous,
                            4 => z <= *previous,
                            5 => z > *previous,
                            6 => z != *previous,
                            7 => z >= *previous,
                            8 => true,
                            _ => false,
                        };
                        if !passes {
                            continue;
                        }
                        if depth_write {
                            *previous = z;
                        }
                    }
                    let mut src = [
                        (v0.color[0] as f32 * w0
                            + v1.color[0] as f32 * w1
                            + v2.color[0] as f32 * w2)
                            .clamp(0.0, 255.0) as u8,
                        (v0.color[1] as f32 * w0
                            + v1.color[1] as f32 * w1
                            + v2.color[1] as f32 * w2)
                            .clamp(0.0, 255.0) as u8,
                        (v0.color[2] as f32 * w0
                            + v1.color[2] as f32 * w1
                            + v2.color[2] as f32 * w2)
                            .clamp(0.0, 255.0) as u8,
                        (v0.color[3] as f32 * w0
                            + v1.color[3] as f32 * w1
                            + v2.color[3] as f32 * w2)
                            .clamp(0.0, 255.0) as u8,
                    ];
                    if let Some((tw, th, ref tbuf)) = tex_snap {
                        let u = v0.u * w0 + v1.u * w1 + v2.u * w2;
                        let v = v0.v * w0 + v1.v * w1 + v2.v * w2;
                        let texel = if sw_sampler.min_linear || sw_sampler.mag_linear {
                            sample_bilinear_bgra(
                                tbuf,
                                tw,
                                th,
                                u,
                                v,
                                sw_sampler.addr_u,
                                sw_sampler.addr_v,
                            )
                        } else {
                            let tx =
                                wrap_texel((u * tw as f32).floor() as i32, tw, sw_sampler.addr_u);
                            let ty =
                                wrap_texel((v * th as f32).floor() as i32, th, sw_sampler.addr_v);
                            let off = ((ty * tw + tx) * 4) as usize;
                            [tbuf[off], tbuf[off + 1], tbuf[off + 2], tbuf[off + 3]]
                        };
                        for c in 0..4 {
                            src[c] = div255(u16::from(src[c]) * u16::from(texel[c]));
                        }
                    }
                    let idx = ((px - min_x) as usize) * 4;
                    if alpha_blend {
                        let dst = [
                            row_buf[idx],
                            row_buf[idx + 1],
                            row_buf[idx + 2],
                            row_buf[idx + 3],
                        ];
                        let blended = blend_pixel(src, dst, src_blend, dst_blend);
                        row_buf[idx..idx + 4].copy_from_slice(&blended);
                    } else {
                        row_buf[idx..idx + 4].copy_from_slice(&src);
                    }
                    touched = true;
                }
                if touched {
                    let _ = m.write(row_addr, &row_buf);
                }
            }
        }
        Ok(0)
    }

    #[cfg(feature = "gpu")]
    fn draw_primitives_gpu(
        &mut self,
        m: &GuestAddressSpace,
        dev_handle: u64,
        rt_id: u32,
        target: adv_device::gpu::Target,
        prim_type: u32,
        verts: &[RasterVertex],
    ) -> Result<u64, String> {
        use adv_device::gpu::{
            Blend, Compare, Cull, DrawState, Sampler, TextureOp, Topology, Vertex, Viewport,
        };
        let d = &self.d3d_devices[&dev_handle];
        let vp = d.viewport;
        let depth_range = d.depth_range.map(f32::from_bits);
        let scissor = d.scissor_enabled.then_some(d.scissor);
        let rs = |id: u32, default: u32| d.render_states.get(&id).copied().unwrap_or(default);
        let ss =
            |kind: u32, default: u32| d.stage_states.get(&(0, kind)).copied().unwrap_or(default);
        let samp =
            |kind: u32, default: u32| d.sampler_states.get(&(0, kind)).copied().unwrap_or(default);

        let alpha_blend_en = rs(27, 0) != 0;
        let src_blend = d3d9_blend_factor(rs(19, 5));
        let dst_blend = d3d9_blend_factor(rs(20, 6));
        let blend_op = d3d9_blend_op(rs(171, 1));
        let blend = alpha_blend_en.then_some(Blend {
            source: src_blend,
            destination: dst_blend,
            operation: blend_op,
        });
        let separate_alpha = alpha_blend_en && rs(206, 0) != 0;
        let alpha_blend = separate_alpha.then(|| Blend {
            source: d3d9_blend_factor(rs(207, 2)),
            destination: d3d9_blend_factor(rs(208, 1)),
            operation: d3d9_blend_op(rs(209, 1)),
        });
        let blend_constant = d.render_states.get(&193).copied();
        let cull = match rs(22, 1) {
            2 => Cull::Clockwise,
            3 => Cull::CounterClockwise,
            _ => Cull::None,
        };
        let z_enable = rs(7, u32::from(target.depth().is_some())) != 0 && target.depth().is_some();
        let depth = z_enable.then(|| d3d9_compare(rs(23, 4)));
        let depth_write = z_enable && rs(14, 1) != 0;
        let color_write = (rs(168, 15) & 15) as u8;
        let alpha_test_en = rs(15, 0) != 0;
        let alpha_test = if alpha_test_en {
            d3d9_compare(rs(25, 8))
        } else {
            Compare::Always
        };
        let alpha_reference = f32::from((rs(24, 0) & 0xff) as u8) / 255.0;

        let border_argb = samp(4, 0);
        let border_rgba = ((border_argb >> 16) & 0xff)
            | (border_argb & 0xff00)
            | ((border_argb & 0xff) << 16)
            | (border_argb & 0xff00_0000);
        let sampler = Sampler {
            min: d3d9_filter(samp(6, 1)),
            mag: d3d9_filter(samp(5, 1)),
            mip: d3d9_mip_filter(samp(7, 0)),
            first_level: 0,
            u: d3d9_address(samp(1, 3)),
            v: d3d9_address(samp(2, 3)),
            border_color: border_rgba,
        };
        let color_op_raw = ss(1, 4);
        let color_arg1 = ss(2, 2);
        let color_arg2 = ss(3, 0);
        let alpha_op_raw = ss(4, 4);
        let alpha_arg1 = ss(5, 2);
        let alpha_arg2 = ss(6, 0);
        let tex_handle = d.textures[0];

        let (topology, gpu_verts): (Topology, Vec<Vertex>) = {
            let to_gpu_vert = |v: &RasterVertex| -> Vertex {
                let position = if let Some(clip) = v.clip {
                    clip
                } else {
                    let w = if v.rhw != 0.0 && v.rhw.is_finite() {
                        1.0 / v.rhw
                    } else {
                        1.0
                    };
                    let ndc_x = (((v.x + 0.5 - vp.x as f32) / vp.w.max(1) as f32) * 2.0 - 1.0) * w;
                    let ndc_y = (1.0 - ((v.y + 0.5 - vp.y as f32) / vp.h.max(1) as f32) * 2.0) * w;
                    [ndc_x, ndc_y, v.z * w, w]
                };
                Vertex {
                    position,
                    color: [
                        f32::from(v.color[2]) / 255.0,
                        f32::from(v.color[1]) / 255.0,
                        f32::from(v.color[0]) / 255.0,
                        f32::from(v.color[3]) / 255.0,
                    ],
                    uv: [v.u, v.v],
                }
            };
            match prim_type {
                1 => (Topology::Points, verts.iter().map(to_gpu_vert).collect()),
                2 => {
                    let len = verts.len() & !1;
                    (
                        Topology::Lines,
                        verts[..len].iter().map(to_gpu_vert).collect(),
                    )
                }
                3 => {
                    if verts.len() < 2 {
                        return Ok(0);
                    }
                    (Topology::LineStrip, verts.iter().map(to_gpu_vert).collect())
                }
                4 => {
                    let len = (verts.len() / 3) * 3;
                    (
                        Topology::Triangles,
                        verts[..len].iter().map(to_gpu_vert).collect(),
                    )
                }
                5 => {
                    if verts.len() < 3 {
                        return Ok(0);
                    }
                    (
                        Topology::TriangleStrip,
                        verts.iter().map(to_gpu_vert).collect(),
                    )
                }
                6 => {
                    if verts.len() < 3 {
                        return Ok(0);
                    }
                    let mut out = Vec::with_capacity((verts.len() - 2) * 3);
                    let v0 = to_gpu_vert(&verts[0]);
                    for i in 1..verts.len() - 1 {
                        out.push(v0);
                        out.push(to_gpu_vert(&verts[i]));
                        out.push(to_gpu_vert(&verts[i + 1]));
                    }
                    (Topology::Triangles, out)
                }
                _ => return Ok(0),
            }
        };
        if gpu_verts.is_empty() {
            return Ok(0);
        }

        if !self.init_d3d9_gpu() {
            return Err("D3D9 GPU unavailable".into());
        }
        let mut gpu = self.d3d9_gpu.as_ref().unwrap().borrow_mut();

        // Synchronize stage-0 texture to GPU if bound.
        let mut tex_image: Option<adv_device::gpu::Image> = None;
        if let Some(h) = tex_handle
            && let Some(tex) = self.d3d_textures.get_mut(&h)
        {
            let sid = tex.surface_id;
            if self.store.native_target(sid).is_some() {
                let mut img = tex
                    .gpu_image
                    .clone()
                    .or_else(|| self.store.native_target(sid).map(|t| t.image));
                // Avoid sampling the active render target directly.
                if sid == rt_id
                    && let Some(src_img) = img.take()
                {
                    let copy = gpu
                        .texture(src_img.width(), src_img.height(), 1, src_img.texel_format())
                        .map_err(|e| e.to_string())?;
                    let full = Rect {
                        x: 0,
                        y: 0,
                        w: src_img.width(),
                        h: src_img.height(),
                    };
                    gpu.copy(&src_img, full, &copy, 0, 0)
                        .map_err(|e| e.to_string())?;
                    img = Some(copy);
                }
                tex_image = img;
            } else {
                let surface_ver = self.store[sid].version;
                let need_create = tex.gpu_image.is_none();
                let upload_rect = if need_create {
                    Some(Rect {
                        x: 0,
                        y: 0,
                        w: tex.width,
                        h: tex.height,
                    })
                } else if let Some(dirty) = tex.gpu_dirty.take() {
                    Some(dirty)
                } else if tex.gpu_version != surface_ver {
                    Some(Rect {
                        x: 0,
                        y: 0,
                        w: tex.width,
                        h: tex.height,
                    })
                } else {
                    None
                };
                let image = match tex.gpu_image.as_ref() {
                    Some(img) => img.clone(),
                    None => {
                        let texel = d3d9_texel_format(tex.format);
                        let img = gpu
                            .texture(tex.width, tex.height, 1, texel)
                            .map_err(|e| e.to_string())?;
                        tex.gpu_image = Some(img.clone());
                        img
                    }
                };
                if let Some(rect) = upload_rect {
                    upload_surface_rect_to_gpu(
                        &self.store,
                        sid,
                        tex.format,
                        rect,
                        m,
                        &mut gpu,
                        &image,
                    )?;
                }
                tex.gpu_version = surface_ver;
                tex_image = Some(image);
            }
        }

        let (texture_op, alpha_texture_op) = if tex_image.is_some() {
            (
                d3d9_texture_op(color_op_raw, color_arg1, color_arg2),
                d3d9_texture_op(alpha_op_raw, alpha_arg1, alpha_arg2),
            )
        } else {
            (TextureOp::Color, TextureOp::Color)
        };

        let state = DrawState {
            topology,
            last_pixel: true,
            cull,
            blend,
            alpha_blend,
            blend_constant,
            depth,
            depth_write,
            stencil: None,
            stencil_reference: 0,
            viewport: Viewport {
                x: vp.x as f32,
                y: vp.y as f32,
                width: vp.w as f32,
                height: vp.h as f32,
                minimum_depth: depth_range[0],
                maximum_depth: depth_range[1],
            },
            scissor,
            sampler,
            texture_op,
            alpha_texture_op,
            color_write,
            alpha_test,
            alpha_reference,
        };
        gpu.draw(&target, &gpu_verts, tex_image.as_ref(), state)
            .map_err(|e| e.to_string())?;
        if d3d_draw_profile_enabled() {
            D3D_PROF_GPU_DRAW.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(0)
    }
}

#[cfg(feature = "gpu")]
pub(super) fn d3d9_texel_format(d3d_fmt: u32) -> adv_device::gpu::TexelFormat {
    use adv_device::gpu::TexelFormat;
    match d3d_fmt {
        22 => TexelFormat::Bgrx8,
        23 => TexelFormat::B5g6r5,
        28 => TexelFormat::A8,
        // 21 (A8R8G8B8), 25 (A1R5G5B5 expanded on upload), and fallback
        _ => TexelFormat::Bgra8,
    }
}

#[cfg(feature = "gpu")]
pub(super) fn upload_surface_rect_to_gpu(
    store: &SurfaceStore,
    src_sid: u32,
    d3d_fmt: u32,
    rect: Rect,
    m: &GuestAddressSpace,
    gpu: &mut adv_device::gpu::Gpu,
    image: &adv_device::gpu::Image,
) -> Result<(), String> {
    upload_surface_rect_at_to_gpu(store, src_sid, d3d_fmt, rect, rect, m, gpu, image)
}

#[cfg(feature = "gpu")]
#[allow(clippy::too_many_arguments)]
pub(super) fn upload_surface_rect_at_to_gpu(
    store: &SurfaceStore,
    src_sid: u32,
    d3d_fmt: u32,
    src_rect: Rect,
    dst_rect: Rect,
    m: &GuestAddressSpace,
    gpu: &mut adv_device::gpu::Gpu,
    image: &adv_device::gpu::Image,
) -> Result<(), String> {
    if src_rect.empty() || dst_rect.empty() {
        return Ok(());
    }
    let s = &store[src_sid];
    let texel = image.texel_format();
    let dst_bpp = texel.bytes();
    let row_bytes = src_rect.w * dst_bpp;
    let expand_1555 = d3d_fmt == 25 && dst_bpp == 4;
    let mut filled = Ok(());
    let staged = gpu
        .stage_image_bytes(row_bytes, row_bytes, src_rect.h, |buf| {
            filled = fill_texture_rows(s, src_rect, m, buf, expand_1555);
        })
        .map_err(|e| e.to_string())?;
    // The pooled buffer may contain an earlier upload. Never submit it on
    // a guest read failure, so callers can retry with the dirty mark intact.
    filled?;
    gpu.upload_staged(image, dst_rect, &staged)
        .map_err(|e| e.to_string())
}

#[cfg(feature = "gpu")]
fn fill_texture_rows(
    surface: &adv_device::surface::Surface,
    rect: Rect,
    memory: &GuestAddressSpace,
    buf: &mut [u8],
    expand_1555: bool,
) -> Result<(), String> {
    let height = rect.h as usize;
    let row = buf.len() / height;
    let source_row = if expand_1555 { row / 2 } else { row };
    let pitch = surface.pitch as usize;
    let first_y = if surface.bottom_up {
        rect.y + rect.h - 1
    } else {
        rect.y
    };
    let first = surface.row(rect.x, first_y);
    if !expand_1555 && !surface.bottom_up && pitch == row {
        return memory.read(first, buf).map_err(|e| format!("{e:?}"));
    }

    // Check the complete pitched range once. A gap may be unmapped even
    // when every active row is readable, so keep the per-row fallback.
    let span = pitch * (height - 1) + source_row;
    let window = memory.window_bytes(first, span);
    let mut scratch = Vec::new();
    for (y, output) in buf.chunks_exact_mut(row).enumerate() {
        let offset = if surface.bottom_up { height - 1 - y } else { y } * pitch;
        let input = if let Some(bytes) = window {
            &bytes[offset..offset + source_row]
        } else {
            let address = first + offset as u64;
            if !expand_1555 {
                memory.read(address, output).map_err(|e| format!("{e:?}"))?;
                continue;
            }
            scratch.resize(source_row, 0);
            memory
                .read(address, &mut scratch)
                .map_err(|e| format!("{e:?}"))?;
            &scratch
        };
        if !expand_1555 {
            output.copy_from_slice(input);
            continue;
        }
        for (px, dst) in input
            .as_chunks::<2>()
            .0
            .iter()
            .zip(output.as_chunks_mut::<4>().0)
        {
            let v = u16::from_le_bytes(*px);
            let b5 = (v & 0x1f) as u8;
            let g5 = ((v >> 5) & 0x1f) as u8;
            let r5 = ((v >> 10) & 0x1f) as u8;
            let a = if v & 0x8000 != 0 { 0xff } else { 0 };
            *dst = [
                (b5 << 3) | (b5 >> 2),
                (g5 << 3) | (g5 >> 2),
                (r5 << 3) | (r5 >> 2),
                a,
            ];
        }
    }
    Ok(())
}

#[cfg(feature = "gpu")]
fn d3d9_blend_factor(mode: u32) -> adv_device::gpu::Factor {
    use adv_device::gpu::Factor;
    match mode {
        1 => Factor::Zero,
        2 => Factor::One,
        3 => Factor::SourceColor,
        4 => Factor::OneMinusSourceColor,
        5 => Factor::SourceAlpha,
        6 => Factor::OneMinusSourceAlpha,
        7 => Factor::DestinationAlpha,
        8 => Factor::OneMinusDestinationAlpha,
        9 => Factor::DestinationColor,
        10 => Factor::OneMinusDestinationColor,
        11 => Factor::SourceAlphaSaturated,
        14 => Factor::Constant,
        15 => Factor::OneMinusConstant,
        _ => Factor::One,
    }
}

#[cfg(feature = "gpu")]
fn d3d9_blend_op(op: u32) -> adv_device::gpu::BlendOp {
    use adv_device::gpu::BlendOp;
    match op {
        2 => BlendOp::Subtract,
        3 => BlendOp::ReverseSubtract,
        4 => BlendOp::Minimum,
        5 => BlendOp::Maximum,
        _ => BlendOp::Add,
    }
}

#[cfg(feature = "gpu")]
fn d3d9_compare(func: u32) -> adv_device::gpu::Compare {
    use adv_device::gpu::Compare;
    match func {
        1 => Compare::Never,
        2 => Compare::Less,
        3 => Compare::Equal,
        4 => Compare::LessEqual,
        5 => Compare::Greater,
        6 => Compare::NotEqual,
        7 => Compare::GreaterEqual,
        _ => Compare::Always,
    }
}

/// D3DTEXTUREFILTERTYPE values that request smooth (linear/anisotropic/quad)
/// filtering rather than point sampling.
fn d3d9_filter_is_linear(mode: u32) -> bool {
    matches!(mode, 2 | 3 | 6 | 7)
}

#[cfg(feature = "gpu")]
fn d3d9_filter(mode: u32) -> adv_device::gpu::Filter {
    use adv_device::gpu::Filter;
    if d3d9_filter_is_linear(mode) {
        Filter::Linear
    } else {
        Filter::Nearest
    }
}

#[cfg(feature = "gpu")]
fn d3d9_mip_filter(mode: u32) -> Option<adv_device::gpu::Filter> {
    use adv_device::gpu::Filter;
    match mode {
        1 => Some(Filter::Nearest),
        2 | 3 | 6 | 7 => Some(Filter::Linear),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct SwSampler {
    min_linear: bool,
    mag_linear: bool,
    addr_u: u32,
    addr_v: u32,
}

impl SwSampler {
    #[cfg(test)]
    const fn point() -> Self {
        Self {
            min_linear: false,
            mag_linear: false,
            addr_u: 3,
            addr_v: 3,
        }
    }

    fn from_states(states: &HashMap<(u32, u32), u32>) -> Self {
        let samp = |kind: u32, default: u32| states.get(&(0, kind)).copied().unwrap_or(default);
        Self {
            min_linear: d3d9_filter_is_linear(samp(6, 1)),
            mag_linear: d3d9_filter_is_linear(samp(5, 1)),
            addr_u: samp(1, 3),
            addr_v: samp(2, 3),
        }
    }
}

#[inline(always)]
fn wrap_texel(i: i32, size: u32, addr: u32) -> u32 {
    if size <= 1 {
        return 0;
    }
    let s = size as i32;
    match addr {
        1 => i.rem_euclid(s) as u32,
        2 => {
            let period = s * 2;
            let m = i.rem_euclid(period);
            if m < s {
                m as u32
            } else {
                (period - 1 - m) as u32
            }
        }
        _ => i.clamp(0, s - 1) as u32,
    }
}

#[inline(always)]
fn bilinear_axis(coord: f32, size: u32, addr: u32) -> (u32, u32, u32) {
    let f = coord * size as f32 - 0.5;
    let i0 = f.floor() as i32;
    let frac = ((f - i0 as f32).clamp(0.0, 1.0) * 256.0).round() as u32;
    (
        wrap_texel(i0, size, addr),
        wrap_texel(i0 + 1, size, addr),
        frac,
    )
}

#[inline(always)]
pub(super) fn bilinear_blend(
    c00: [u8; 4],
    c10: [u8; 4],
    c01: [u8; 4],
    c11: [u8; 4],
    wx: u32,
    wy: u32,
) -> [u8; 4] {
    let w00 = (256 - wx) * (256 - wy);
    let w10 = wx * (256 - wy);
    let w01 = (256 - wx) * wy;
    let w11 = wx * wy;
    std::array::from_fn(|ch| {
        ((u32::from(c00[ch]) * w00
            + u32::from(c10[ch]) * w10
            + u32::from(c01[ch]) * w01
            + u32::from(c11[ch]) * w11
            + 32_768)
            >> 16) as u8
    })
}

fn sample_bilinear_bgra(
    tex: &[u8],
    tw: u32,
    th: u32,
    u: f32,
    v: f32,
    addr_u: u32,
    addr_v: u32,
) -> [u8; 4] {
    let (x0, x1, wx) = bilinear_axis(u, tw, addr_u);
    let (y0, y1, wy) = bilinear_axis(v, th, addr_v);
    let at = |x: u32, y: u32| -> [u8; 4] {
        let off = ((y * tw + x) * 4) as usize;
        [tex[off], tex[off + 1], tex[off + 2], tex[off + 3]]
    };
    bilinear_blend(at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1), wx, wy)
}

#[cfg(feature = "gpu")]
fn d3d9_address(mode: u32) -> adv_device::gpu::Address {
    use adv_device::gpu::Address;
    match mode {
        1 => Address::Repeat,
        2 => Address::Mirror,
        4 => Address::Border,
        _ => Address::Clamp,
    }
}

#[cfg(feature = "gpu")]
fn d3d9_texture_op(op: u32, arg1: u32, arg2: u32) -> adv_device::gpu::TextureOp {
    use adv_device::gpu::TextureOp;
    match op {
        1 => TextureOp::Color, // D3DTOP_DISABLE
        2 => {
            // D3DTOP_SELECTARG1
            if (arg1 & 0xf) == 0 {
                TextureOp::Color
            } else {
                TextureOp::Texture
            }
        }
        3 => {
            // D3DTOP_SELECTARG2
            if (arg2 & 0xf) == 2 {
                TextureOp::Texture
            } else {
                TextureOp::Color
            }
        }
        5 => TextureOp::Multiply2x,
        6 => TextureOp::Multiply4x,
        7 => TextureOp::Add,
        10 => TextureOp::Subtract,
        _ => TextureOp::Multiply,
    }
}

#[inline(always)]
fn div255(x: u16) -> u8 {
    // Bit-exact equal to (x / 255) for all 0..=65025 (255 * 255).
    ((x + 1 + (x >> 8)) >> 8) as u8
}

static D3D_PROF_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static D3D_PROF_GPU_DRAW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_QUAD_DIRECT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_QUAD_ALPHA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_QUAD_GENERAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_QUAD_DEPTH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_TRI_FALLBACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_MISS_DEPTH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_MISS_QUAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_MISS_SELF_RT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_GEN_NON_WHITE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_GEN_NON_1TO1: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static D3D_PROF_GEN_NON_STD_BLEND: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(crate) fn set_d3d_draw_profile_enabled(enabled: bool) {
    D3D_PROF_ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

#[inline(always)]
pub(super) fn d3d_draw_profile_enabled() -> bool {
    D3D_PROF_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn d3d_draw_profile_summary() -> String {
    use std::sync::atomic::Ordering::Relaxed;
    format!(
        "[win64-d3d-profile] gpu_draw={} quad_direct={} quad_alpha={} quad_general={} quad_depth={} tri_fallback={} (miss_depth={} miss_quad={} miss_self_rt={} | gen_non_white={} gen_non_1to1={} gen_non_std_blend={})",
        D3D_PROF_GPU_DRAW.load(Relaxed),
        D3D_PROF_QUAD_DIRECT.load(Relaxed),
        D3D_PROF_QUAD_ALPHA.load(Relaxed),
        D3D_PROF_QUAD_GENERAL.load(Relaxed),
        D3D_PROF_QUAD_DEPTH.load(Relaxed),
        D3D_PROF_TRI_FALLBACK.load(Relaxed),
        D3D_PROF_MISS_DEPTH.load(Relaxed),
        D3D_PROF_MISS_QUAD.load(Relaxed),
        D3D_PROF_MISS_SELF_RT.load(Relaxed),
        D3D_PROF_GEN_NON_WHITE.load(Relaxed),
        D3D_PROF_GEN_NON_1TO1.load(Relaxed),
        D3D_PROF_GEN_NON_STD_BLEND.load(Relaxed),
    )
}

#[derive(Clone, Copy)]
struct AxisAlignedQuad {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    u0: f32,
    u1: f32,
    v0: f32,
    v1: f32,
    color: [u8; 4],
    const_z: Option<f32>,
}

fn detect_axis_aligned_quad(tris: &[[RasterVertex; 3]]) -> Option<AxisAlignedQuad> {
    if tris.len() != 2 {
        return None;
    }
    let all = [
        tris[0][0], tris[0][1], tris[0][2], tris[1][0], tris[1][1], tris[1][2],
    ];
    let color = all[0].color;
    if all.iter().any(|v| v.color != color) {
        return None;
    }
    let z0 = all[0].z;
    let const_z = (z0.is_finite() && all.iter().all(|v| (v.z - z0).abs() <= 1e-5)).then_some(z0);
    let mut x0 = f32::INFINITY;
    let mut x1 = f32::NEG_INFINITY;
    let mut y0 = f32::INFINITY;
    let mut y1 = f32::NEG_INFINITY;
    for v in &all {
        if !v.x.is_finite() || !v.y.is_finite() || !v.u.is_finite() || !v.v.is_finite() {
            return None;
        }
        x0 = x0.min(v.x);
        x1 = x1.max(v.x);
        y0 = y0.min(v.y);
        y1 = y1.max(v.y);
    }
    let w = x1 - x0;
    let h = y1 - y0;
    if w < 1e-3 || h < 1e-3 {
        return None;
    }
    let eps = 1e-3;
    // Verify the two triangles partition the rectangle without overlap.
    let area0 = edge(
        tris[0][0].x,
        tris[0][0].y,
        tris[0][1].x,
        tris[0][1].y,
        tris[0][2].x,
        tris[0][2].y,
    )
    .abs();
    let area1 = edge(
        tris[1][0].x,
        tris[1][0].y,
        tris[1][1].x,
        tris[1][1].y,
        tris[1][2].x,
        tris[1][2].y,
    )
    .abs();
    let rect_area = w * h;
    if (area0 - rect_area).abs() > rect_area * 1e-3 || (area1 - rect_area).abs() > rect_area * 1e-3
    {
        return None;
    }
    // Check every vertex lies on a corner and u/v are axis-aligned.
    let mut corners: [Option<(f32, f32)>; 4] = [None; 4];
    for v in &all {
        let right = if (v.x - x0).abs() <= eps {
            0usize
        } else if (v.x - x1).abs() <= eps {
            1usize
        } else {
            return None;
        };
        let bottom = if (v.y - y0).abs() <= eps {
            0usize
        } else if (v.y - y1).abs() <= eps {
            2usize
        } else {
            return None;
        };
        let slot = right | bottom;
        if let Some((pu, pv)) = corners[slot] {
            if (pu - v.u).abs() > 1e-4 || (pv - v.v).abs() > 1e-4 {
                return None;
            }
        } else {
            corners[slot] = Some((v.u, v.v));
        }
    }
    let (u_tl, v_tl) = corners[0]?;
    let (u_tr, v_tr) = corners[1]?;
    let (u_bl, v_bl) = corners[2]?;
    let (u_br, v_br) = corners[3]?;
    if (u_tl - u_bl).abs() > 1e-4
        || (u_tr - u_br).abs() > 1e-4
        || (v_tl - v_tr).abs() > 1e-4
        || (v_bl - v_br).abs() > 1e-4
    {
        return None;
    }
    Some(AxisAlignedQuad {
        x0,
        y0,
        x1,
        y1,
        u0: u_tl,
        u1: u_tr,
        v0: v_tl,
        v1: v_bl,
        color,
        const_z,
    })
}

#[inline(always)]
fn depth_passes(depth_func: u32, z: u16, prev: u16) -> bool {
    match depth_func {
        2 => z < prev,
        3 => z == prev,
        4 => z <= prev,
        5 => z > prev,
        6 => z != prev,
        7 => z >= prev,
        8 => true,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn rasterize_axis_aligned_quad(
    m: &mut GuestAddressSpace,
    rt_rows: &[u64],
    q: AxisAlignedQuad,
    x_min_clip: i32,
    y_min_clip: i32,
    x_max_clip: i32,
    y_max_clip: i32,
    tex_meta: Option<&(u32, u32, Vec<u64>)>,
    sampler: SwSampler,
    alpha_blend: bool,
    src_blend: u32,
    dst_blend: u32,
    depth: Option<&mut d3d9_swapchain::Depth16>,
    depth_func: u32,
    depth_write: bool,
) -> bool {
    let w = q.x1 - q.x0;
    let h = q.y1 - q.y0;
    let eps_x = 1e-4 * w;
    let eps_y = 1e-4 * h;
    let px_start = ((q.x0 - 0.5 - eps_x).ceil() as i32).max(x_min_clip);
    let mut px_end = ((q.x1 - 0.5 + eps_x).floor() as i32).min(x_max_clip - 1);
    let py_start = ((q.y0 - 0.5 - eps_y).ceil() as i32).max(y_min_clip);
    let mut py_end = ((q.y1 - 0.5 + eps_y).floor() as i32).min(y_max_clip - 1);
    if let Some(ref db) = depth {
        px_end = px_end.min(db.width as i32 - 1);
        py_end = py_end.min(db.height as i32 - 1);
    }
    if px_start > px_end || py_start > py_end {
        return true;
    }
    let row_w = (px_end - px_start + 1) as usize;
    if let Some(db) = depth {
        let depth_z = q.const_z.map(d3d9_swapchain::depth_value).unwrap_or(0);
        if depth_func == 8 {
            if depth_write {
                for py in py_start..=py_end {
                    let off = (py as usize) * (db.width as usize) + (px_start as usize);
                    db.pixels[off..off + row_w].fill(depth_z);
                }
            }
        } else {
            let mut all_pass = true;
            let mut any_pass = false;
            'check: for py in py_start..=py_end {
                let off = (py as usize) * (db.width as usize) + (px_start as usize);
                for &prev in &db.pixels[off..off + row_w] {
                    if depth_passes(depth_func, depth_z, prev) {
                        any_pass = true;
                    } else {
                        all_pass = false;
                        if any_pass {
                            break 'check;
                        }
                    }
                }
            }
            if !any_pass {
                return true;
            }
            if !all_pass {
                return false;
            }
            if depth_write {
                for py in py_start..=py_end {
                    let off = (py as usize) * (db.width as usize) + (px_start as usize);
                    db.pixels[off..off + row_w].fill(depth_z);
                }
            }
        }
        if d3d_draw_profile_enabled() {
            D3D_PROF_QUAD_DEPTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let white = q.color == [255, 255, 255, 255];
    let inv_w = 1.0 / w;
    let inv_h = 1.0 / h;
    let du = q.u1 - q.u0;
    let dv = q.v1 - q.v0;

    let Some(&(tw, th, ref tex_rows)) = tex_meta else {
        let mut row_buf = vec![0u8; row_w * 4];
        if !alpha_blend {
            for px in row_buf.as_chunks_mut::<4>().0 {
                px.copy_from_slice(&q.color);
            }
            for py in py_start..=py_end {
                let row_addr = rt_rows[py as usize] + (px_start as u64) * 4;
                let _ = m.write(row_addr, &row_buf);
            }
        } else {
            for py in py_start..=py_end {
                let row_addr = rt_rows[py as usize] + (px_start as u64) * 4;
                if m.read(row_addr, &mut row_buf).is_err() {
                    continue;
                }
                for px in row_buf.as_chunks_mut::<4>().0 {
                    *px = blend_pixel(q.color, *px, src_blend, dst_blend);
                }
                let _ = m.write(row_addr, &row_buf);
            }
        }
        return true;
    };

    let tex_span_x = (du * tw as f32).abs();
    let tex_span_y = (dv * th as f32).abs();
    let use_linear = if sampler.min_linear || sampler.mag_linear {
        let mag = w > tex_span_x + 1e-3 || h > tex_span_y + 1e-3;
        let min = w + 1e-3 < tex_span_x || h + 1e-3 < tex_span_y;
        let filter_active = (mag && sampler.mag_linear)
            || (min && sampler.min_linear)
            || (!mag && !min && (sampler.mag_linear || sampler.min_linear));
        if filter_active {
            // Skip bilinear work when every pixel lands squarely on a texel center.
            let x_aligned = (tex_span_x - w).abs() <= 1e-3
                && ((q.u0 + du * ((px_start as f32 + 0.5 - q.x0) * inv_w)) * tw as f32 - 0.5)
                    .fract()
                    .abs()
                    .min(
                        1.0 - ((q.u0 + du * ((px_start as f32 + 0.5 - q.x0) * inv_w)) * tw as f32
                            - 0.5)
                            .fract()
                            .abs(),
                    )
                    <= 1e-3;
            let y_aligned = (tex_span_y - h).abs() <= 1e-3
                && ((q.v0 + dv * ((py_start as f32 + 0.5 - q.y0) * inv_h)) * th as f32 - 0.5)
                    .fract()
                    .abs()
                    .min(
                        1.0 - ((q.v0 + dv * ((py_start as f32 + 0.5 - q.y0) * inv_h)) * th as f32
                            - 0.5)
                            .fract()
                            .abs(),
                    )
                    <= 1e-3;
            !(x_aligned && y_aligned)
        } else {
            false
        }
    } else {
        false
    };

    if use_linear {
        let mut x_lut = Vec::with_capacity(row_w);
        let mut min_x = u32::MAX;
        let mut max_x = 0u32;
        for px in px_start..=px_end {
            let t = (px as f32 + 0.5 - q.x0) * inv_w;
            let u = q.u0 + du * t;
            let (x0, x1, wx) = bilinear_axis(u, tw, sampler.addr_u);
            min_x = min_x.min(x0).min(x1);
            max_x = max_x.max(x0).max(x1);
            x_lut.push((x0, x1, wx));
        }
        let span_px = (max_x - min_x + 1) as usize;
        let span_bytes = span_px * 4;
        let min_x_off = (min_x as u64) * 4;
        let x_lut: Vec<(usize, usize, u32)> = x_lut
            .into_iter()
            .map(|(x0, x1, wx)| ((x0 - min_x) as usize, (x1 - min_x) as usize, wx))
            .collect();
        let mut row0 = vec![0u8; span_bytes];
        let mut row1 = vec![0u8; span_bytes];
        let mut last_y0 = u32::MAX;
        let mut last_y1 = u32::MAX;
        let mut sampled = vec![[0u8; 4]; row_w];
        let mut row_buf = vec![0u8; row_w * 4];
        let effective_alpha = alpha_blend && !(src_blend == 2 && dst_blend == 1);
        let std_alpha = effective_alpha && src_blend == 5 && dst_blend == 6;
        let c = q.color;
        if d3d_draw_profile_enabled() {
            D3D_PROF_QUAD_GENERAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        for py in py_start..=py_end {
            let t = (py as f32 + 0.5 - q.y0) * inv_h;
            let v = q.v0 + dv * t;
            let (y0, y1, wy) = bilinear_axis(v, th, sampler.addr_v);
            if y0 != last_y0 {
                if m.read(tex_rows[y0 as usize] + min_x_off, &mut row0)
                    .is_err()
                {
                    continue;
                }
                last_y0 = y0;
            }
            if y1 != y0 && y1 != last_y1 {
                if m.read(tex_rows[y1 as usize] + min_x_off, &mut row1)
                    .is_err()
                {
                    continue;
                }
                last_y1 = y1;
            }
            let r0 = row0.as_chunks::<4>().0;
            let r1 = if y1 == y0 {
                r0
            } else {
                row1.as_chunks::<4>().0
            };
            for (out, &(ix0, ix1, wx)) in sampled.iter_mut().zip(&x_lut) {
                *out = bilinear_blend(r0[ix0], r0[ix1], r1[ix0], r1[ix1], wx, wy);
            }
            let dst_addr = rt_rows[py as usize] + (px_start as u64) * 4;
            let (output, write_back) = if effective_alpha {
                if let Some(row) = m.window_bytes_mut(dst_addr, row_buf.len()) {
                    (row, false)
                } else {
                    if m.read(dst_addr, &mut row_buf).is_err() {
                        continue;
                    }
                    (row_buf.as_mut_slice(), true)
                }
            } else {
                (row_buf.as_mut_slice(), true)
            };
            let dst = output.as_chunks_mut::<4>().0;
            if !effective_alpha {
                shade_row(dst, &sampled, c, false);
            } else if std_alpha {
                shade_row(dst, &sampled, c, true);
            } else {
                for (d, s) in dst.iter_mut().zip(&sampled) {
                    let tinted = std::array::from_fn(|i| scale_byte(s[i], c[i]));
                    *d = blend_pixel(tinted, *d, src_blend, dst_blend);
                }
            }
            if write_back {
                let _ = m.write(dst_addr, &row_buf);
            }
        }
        return true;
    }

    let tw_max = tw - 1;
    let th_max = th - 1;
    let tw_f = tw_max as f32;
    let th_f = th_max as f32;
    let mut tx_lut = Vec::with_capacity(row_w);
    for px in px_start..=px_end {
        let t = (px as f32 + 0.5 - q.x0) * inv_w;
        let u = (q.u0 + du * t).clamp(0.0, 1.0);
        let tx = ((u * tw_f).round() as u32).min(tw_max) as usize;
        tx_lut.push(tx * 4);
    }

    let first_tx = tx_lut[0] / 4;
    let direct_1to1_x = tx_lut
        .iter()
        .enumerate()
        .all(|(i, &off)| off == (first_tx + i) * 4);

    let mut row_buf = vec![0u8; row_w * 4];
    // SRCBLEND=ONE, DESTBLEND=ZERO is equivalent to opaque copy.
    let effective_alpha = alpha_blend && !(src_blend == 2 && dst_blend == 1);
    let std_alpha = effective_alpha && src_blend == 5 && dst_blend == 6;
    if !effective_alpha && direct_1to1_x {
        if d3d_draw_profile_enabled() {
            D3D_PROF_QUAD_DIRECT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // Direct 1:1 row blit from texture to render target (with optional tint).
        let mut last_ty = u32::MAX;
        let c = q.color;
        for py in py_start..=py_end {
            let t = (py as f32 + 0.5 - q.y0) * inv_h;
            let v = (q.v0 + dv * t).clamp(0.0, 1.0);
            let ty = ((v * th_f).round() as u32).min(th_max);
            if ty != last_ty {
                let src_addr = tex_rows[ty as usize] + (first_tx as u64) * 4;
                if m.read(src_addr, &mut row_buf).is_err() {
                    continue;
                }
                if !white {
                    for px in row_buf.as_chunks_mut::<4>().0 {
                        px[0] = div255(u16::from(c[0]) * u16::from(px[0]));
                        px[1] = div255(u16::from(c[1]) * u16::from(px[1]));
                        px[2] = div255(u16::from(c[2]) * u16::from(px[2]));
                        px[3] = div255(u16::from(c[3]) * u16::from(px[3]));
                    }
                }
                last_ty = ty;
            }
            let dst_addr = rt_rows[py as usize] + (px_start as u64) * 4;
            let _ = m.write(dst_addr, &row_buf);
        }
        return true;
    }
    if d3d_draw_profile_enabled() {
        use std::sync::atomic::Ordering::Relaxed;
        if std_alpha && direct_1to1_x {
            D3D_PROF_QUAD_ALPHA.fetch_add(1, Relaxed);
        } else {
            D3D_PROF_QUAD_GENERAL.fetch_add(1, Relaxed);
            if !white {
                D3D_PROF_GEN_NON_WHITE.fetch_add(1, Relaxed);
            }
            if !direct_1to1_x {
                D3D_PROF_GEN_NON_1TO1.fetch_add(1, Relaxed);
            }
            if effective_alpha && !std_alpha {
                D3D_PROF_GEN_NON_STD_BLEND.fetch_add(1, Relaxed);
            }
        }
    }

    // Only read the horizontal texel span actually referenced by `tx_lut`.
    let min_tx_off = tx_lut.iter().copied().min().unwrap_or(0);
    let max_tx_off = tx_lut.iter().copied().max().unwrap_or(0);
    let tex_span_bytes = (max_tx_off - min_tx_off) + 4;
    // Separate nearest-neighbor gathers from color arithmetic. Uniform
    // contiguous rows let LLVM vectorize tinting and blending together.
    let mut sampled = Vec::new();
    if !direct_1to1_x {
        for off in &mut tx_lut {
            *off = (*off - min_tx_off) / 4;
        }
    }
    // Near 1:1 scaling often duplicates or skips just a few texels. Slice
    // those runs directly instead of gathering an entire temporary row.
    let runs = if !direct_1to1_x && (!effective_alpha || std_alpha) {
        contiguous_runs(&tx_lut)
    } else {
        Vec::new()
    };
    if !direct_1to1_x && runs.is_empty() {
        sampled.resize(row_w, [0u8; 4]);
    }
    let mut tex_row = vec![0u8; tex_span_bytes];
    let mut last_ty = u32::MAX;
    let c = q.color;

    for py in py_start..=py_end {
        let t = (py as f32 + 0.5 - q.y0) * inv_h;
        let v = (q.v0 + dv * t).clamp(0.0, 1.0);
        let ty = ((v * th_f).round() as u32).min(th_max);
        let changed = ty != last_ty;
        if changed {
            if m.read(tex_rows[ty as usize] + min_tx_off as u64, &mut tex_row)
                .is_err()
            {
                continue;
            }
            if !direct_1to1_x && runs.is_empty() {
                let pixels = tex_row.as_chunks::<4>().0;
                for (out, &index) in sampled.iter_mut().zip(&tx_lut) {
                    *out = pixels[index];
                }
            }
            last_ty = ty;
        }
        let dst_addr = rt_rows[py as usize] + (px_start as u64) * 4;
        // Source rows have already been snapshotted. Blend in place when
        // the complete destination is readable, writable and unwatched.
        // Opaque rows keep their cached result for vertical replication.
        let (output, write_back) = if effective_alpha {
            if let Some(row) = m.window_bytes_mut(dst_addr, row_buf.len()) {
                (row, false)
            } else {
                if m.read(dst_addr, &mut row_buf).is_err() {
                    continue;
                }
                (row_buf.as_mut_slice(), true)
            }
        } else {
            (row_buf.as_mut_slice(), true)
        };
        let src = if direct_1to1_x {
            tex_row.as_chunks::<4>().0
        } else {
            &sampled
        };
        let dst = output.as_chunks_mut::<4>().0;
        if !runs.is_empty() {
            if changed || effective_alpha {
                let pixels = tex_row.as_chunks::<4>().0;
                for &(start, from, len) in &runs {
                    shade_row(
                        &mut dst[start..start + len],
                        &pixels[from..from + len],
                        c,
                        effective_alpha,
                    );
                }
            }
        } else if !effective_alpha {
            // Vertical upscaling can reuse the entire previously tinted row.
            if changed {
                shade_row(dst, src, c, false);
            }
        } else if std_alpha {
            shade_row(dst, src, c, true);
        } else {
            for (d, s) in dst.iter_mut().zip(src) {
                let tinted = std::array::from_fn(|i| scale_byte(s[i], c[i]));
                *d = blend_pixel(tinted, *d, src_blend, dst_blend);
            }
        }
        if write_back {
            let _ = m.write(dst_addr, &row_buf);
        }
    }
    true
}

/// (destination, source, length) in pixels. Prefer gathering for short
/// runs, including reversed UVs and large changes in scale.
fn contiguous_runs(indices: &[usize]) -> Vec<(usize, usize, usize)> {
    let mut runs = Vec::new();
    let mut start = 0;
    while start < indices.len() {
        if runs.len() >= indices.len() / 32 {
            return Vec::new();
        }
        let from = indices[start];
        let mut end = start + 1;
        while end < indices.len() && indices[end] == from + (end - start) {
            end += 1;
        }
        runs.push((start, from, end - start));
        start = end;
    }
    runs
}

#[inline(always)]
fn scale_byte(x: u8, y: u8) -> u8 {
    div255(u16::from(x) * u16::from(y))
}

/// Modulate first, then truncate each weighted term separately as in
/// blend_pixel(SRCALPHA, INVSRCALPHA). Their sum cannot exceed 255.
fn shade_row(dst: &mut [[u8; 4]], src: &[[u8; 4]], color: [u8; 4], blend: bool) {
    if color == [255; 4] {
        if blend {
            for (d, s) in dst.iter_mut().zip(src) {
                let a = s[3];
                for c in 0..4 {
                    d[c] = scale_byte(s[c], a) + scale_byte(d[c], 255 - a);
                }
            }
        } else {
            dst.copy_from_slice(src);
        }
        return;
    }
    if blend && color[..3] == [255; 3] {
        // Fades modulate alpha alone. The alpha channel itself also uses
        // the modulated value as the source in the blend equation.
        for (d, s) in dst.iter_mut().zip(src) {
            let a = scale_byte(s[3], color[3]);
            for c in 0..4 {
                let channel = if c == 3 { a } else { s[c] };
                d[c] = scale_byte(channel, a) + scale_byte(d[c], 255 - a);
            }
        }
        return;
    }
    for (d, s) in dst.iter_mut().zip(src) {
        let a = scale_byte(s[3], color[3]);
        for c in 0..4 {
            let channel = scale_byte(s[c], color[c]);
            d[c] = if blend {
                scale_byte(channel, a) + scale_byte(d[c], 255 - a)
            } else {
                channel
            };
        }
    }
}

const IDENTITY_4X4: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];

fn mat_mul(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for r in 0..4 {
        for c in 0..4 {
            out[r * 4 + c] = a[r * 4] * b[c]
                + a[r * 4 + 1] * b[4 + c]
                + a[r * 4 + 2] * b[8 + c]
                + a[r * 4 + 3] * b[12 + c];
        }
    }
    out
}

fn edge(ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> f32 {
    (cx - ax) * (by - ay) - (cy - ay) * (bx - ax)
}

fn intersect_rect(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.x.saturating_add(a.w).min(b.x.saturating_add(b.w));
    let y1 = a.y.saturating_add(a.h).min(b.y.saturating_add(b.h));
    Rect {
        x: x0,
        y: y0,
        w: x1.saturating_sub(x0),
        h: y1.saturating_sub(y0),
    }
}

fn primitive_vertex_count(prim_type: u32, count: u32) -> u32 {
    match prim_type {
        1 => count,                       // POINTLIST
        2 => count.saturating_mul(2),     // LINELIST
        3 => count.saturating_add(1),     // LINESTRIP
        4 => count.saturating_mul(3),     // TRIANGLELIST
        5 | 6 => count.saturating_add(2), // TRIANGLESTRIP / TRIANGLEFAN
        _ => 0,
    }
}

fn fvf_stride(fvf: u32) -> u32 {
    let mut s = match fvf & 0x0e {
        0x04 => 16, // XYZRHW
        0x02 => 12, // XYZ
        _ => 16,
    };
    if fvf & 0x10 != 0 {
        s += 12; // NORMAL
    }
    if fvf & 0x40 != 0 {
        s += 4; // DIFFUSE
    }
    if fvf & 0x80 != 0 {
        s += 4; // SPECULAR
    }
    let tex_count = (fvf >> 8) & 0x0f;
    s + tex_count * 8
}

fn decode_vertex(
    m: &GuestAddressSpace,
    base: u64,
    fvf: u32,
    wvp: &[f32; 16],
    vp: Rect,
    depth_range: [f32; 2],
) -> Option<RasterVertex> {
    let read_f32 = |off: u64| -> Option<f32> {
        let mut b = [0u8; 4];
        m.read(base + off, &mut b).ok()?;
        Some(f32::from_le_bytes(b))
    };
    let (x, y, z, rhw, clip, mut off) = if fvf & 0x0e == 0x02 {
        // D3DFVF_XYZ: transform via WVP + viewport
        let px = read_f32(0)?;
        let py = read_f32(4)?;
        let pz = read_f32(8)?;
        let cx = px * wvp[0] + py * wvp[4] + pz * wvp[8] + wvp[12];
        let cy = px * wvp[1] + py * wvp[5] + pz * wvp[9] + wvp[13];
        let cz = px * wvp[2] + py * wvp[6] + pz * wvp[10] + wvp[14];
        let cw = (px * wvp[3] + py * wvp[7] + pz * wvp[11] + wvp[15]).max(1e-6);
        let nx = cx / cw;
        let ny = cy / cw;
        (
            vp.x as f32 + (nx * 0.5 + 0.5) * vp.w as f32,
            vp.y as f32 + (0.5 - ny * 0.5) * vp.h as f32,
            depth_range[0] + (cz / cw) * (depth_range[1] - depth_range[0]),
            1.0f32,
            Some([
                cx + cw / (vp.w.max(1) as f32),
                cy - cw / (vp.h.max(1) as f32),
                cz,
                cw,
            ]),
            12u64,
        )
    } else {
        // D3DFVF_XYZRHW
        let px = read_f32(0)?;
        let py = read_f32(4)?;
        let pz = read_f32(8)?;
        let rhw = read_f32(12)?;
        (px, py, pz, rhw, None, 16u64)
    };
    let _ = (rhw, clip);
    if fvf & 0x10 != 0 {
        off += 12; // NORMAL
    }
    let color = if fvf & 0x40 != 0 {
        let mut b = [0u8; 4];
        m.read(base + off, &mut b).ok()?;
        off += 4;
        b
    } else {
        [255, 255, 255, 255]
    };
    if fvf & 0x80 != 0 {
        off += 4; // SPECULAR
    }
    let (u, v) = if ((fvf >> 8) & 0x0f) > 0 {
        (read_f32(off)?, read_f32(off + 4)?)
    } else {
        (0.0, 0.0)
    };
    Some(RasterVertex {
        x,
        y,
        z,
        #[cfg(feature = "gpu")]
        rhw,
        #[cfg(feature = "gpu")]
        clip,
        u,
        v,
        color,
    })
}

fn blend_pixel(src: [u8; 4], dst: [u8; 4], src_mode: u32, dst_mode: u32) -> [u8; 4] {
    let factor = |mode: u32, c: usize| -> u16 {
        match mode {
            1 => 0,                        // ZERO
            2 => 255,                      // ONE
            3 => u16::from(src[c]),        // SRCCOLOR
            4 => 255 - u16::from(src[c]),  // INVSRCCOLOR
            5 => u16::from(src[3]),        // SRCALPHA
            6 => 255 - u16::from(src[3]),  // INVSRCALPHA
            7 => u16::from(dst[3]),        // DESTALPHA
            8 => 255 - u16::from(dst[3]),  // INVDESTALPHA
            9 => u16::from(dst[c]),        // DESTCOLOR
            10 => 255 - u16::from(dst[c]), // INVDESTCOLOR
            _ => 255,
        }
    };
    let mut out = [0u8; 4];
    for c in 0..4 {
        let s = u16::from(div255(u16::from(src[c]) * factor(src_mode, c)));
        let d = u16::from(div255(u16::from(dst[c]) * factor(dst_mode, c)));
        out[c] = (s + d).min(255) as u8;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win64::wine_fronts::tests::{args, fronts};
    use crate::win64::wine_fronts::{D3D_VTBL, DEV_VTBL};
    use adv_cpu::amd64::{PAGE_SIZE, Permissions};

    fn small_device() -> (GuestAddressSpace, Fronts, u64) {
        let (mut m, mut f) = fronts();
        m.map_zeroed(
            0x2000,
            PAGE_SIZE as u64,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let pp = 0x2000u64;
        let out = 0x2200u64;
        // Backbuffer 4x4, D3DFMT_X8R8G8B8 (22)
        m.write(pp, &4u32.to_le_bytes()).unwrap();
        m.write(pp + 4, &4u32.to_le_bytes()).unwrap();
        m.write(pp + 8, &22u32.to_le_bytes()).unwrap();
        m.write(pp + 24, &1u32.to_le_bytes()).unwrap();
        m.write(pp + 40, &1u32.to_le_bytes()).unwrap();
        let factory = f
            .dispatch(FrontCall::D3dCreate9, &mut m, &args(&[32]))
            .unwrap();
        assert_eq!(
            f.dispatch(D3D_VTBL[16], &mut m, &args(&[factory, 0, 1, 0, 0, pp, out]))
                .unwrap(),
            0
        );
        let dev = read_u64(&m, out).unwrap();
        (m, f, dev)
    }

    // spec: DEV-FRAME-17 DEV-UPDATE-1
    #[cfg(feature = "gpu")]
    #[test]
    fn staged_subrects_skip_padding_and_reject_unreadable_rows() {
        const BASE: u64 = 0x1_2000_0000;
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let mut surface = adv_device::surface::Surface {
            pixels: BASE,
            width: 3,
            height: 3,
            pitch: 8,
            bottom_up: false,
            locked: None,
            version: 0,
            format: PixelFormat::Rgb555,
            palette: None,
        };
        let rect = Rect {
            x: 1,
            y: 0,
            w: 2,
            h: 2,
        };
        for mut memory in [
            GuestAddressSpace::new_windowed(8),
            GuestAddressSpace::new(8),
        ] {
            memory.map_zeroed(BASE, PAGE_SIZE as u64, rw).unwrap();
            for pitch in [8, 2 * PAGE_SIZE as u32] {
                surface.pitch = pitch;
                if pitch > 8 {
                    memory
                        .map_zeroed(BASE + u64::from(pitch), PAGE_SIZE as u64, rw)
                        .unwrap();
                }
                surface.bottom_up = false;
                memory.write(surface.row(1, 0), &[31, 0, 0, 252]).unwrap();
                memory
                    .write(surface.row(1, 1), &[224, 3, 255, 255])
                    .unwrap();
                let mut raw = [0; 8];
                fill_texture_rows(&surface, rect, &memory, &mut raw, false).unwrap();
                assert_eq!(raw, [31, 0, 0, 252, 224, 3, 255, 255]);
                let mut color = [0; 16];
                let inverted = Rect { y: 1, ..rect };
                surface.bottom_up = true;
                fill_texture_rows(&surface, inverted, &memory, &mut color, true).unwrap();
                assert_eq!(
                    color,
                    [
                        0, 255, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 255, 255
                    ]
                );
            }
            surface.bottom_up = false;
            let rect = Rect { y: 1, ..rect };
            assert!(fill_texture_rows(&surface, rect, &memory, &mut [0; 8], false).is_err());
        }
    }

    // spec: DEV-FRAME-17 DEV-UPDATE-1
    #[test]
    fn update_texture_copies_dirty_pixels_only_and_retains_failed_uploads() {
        let (mut m, mut f, dev) = small_device();
        let (out, locked, rect) = (0x2200, 0x2300, 0x2400);
        let [src, dst, wrong] = [(2, 21), (0, 21), (0, 22)].map(|(pool, fmt)| {
            assert_eq!(
                f.dispatch(
                    DEV_VTBL[23],
                    &mut m,
                    &args(&[dev, 2, 2, 1, 0, fmt, pool, out])
                )
                .unwrap(),
                0
            );
            read_u64(&m, out).unwrap()
        });
        let upload = args(&[dev, src, dst]);
        let lock = args(&[src, 0, locked, 0, 0]);
        assert_eq!(f.dispatch(TEX_VTBL[19], &mut m, &lock).unwrap(), 0);
        let bits = read_u64(&m, locked + 8).unwrap();
        m.write(bits, &[1; 8]).unwrap();
        assert_eq!(
            f.dispatch(DEV_VTBL[31], &mut m, &upload).unwrap(),
            D3DERR_INVALIDCALL
        );
        assert_eq!(
            f.dispatch(TEX_VTBL[20], &mut m, &args(&[src, 0])).unwrap(),
            0
        );
        let read_tex_top_row = |f: &mut Fronts, m: &mut GuestAddressSpace| -> [u8; 8] {
            #[cfg(feature = "gpu")]
            if f.d3d_textures[&dst].gpu_image.is_some() {
                let verts = 0x2500u64;
                assert_eq!(
                    f.dispatch(FrontCall::DevSetTexture, m, &args(&[dev, 0, dst]))
                        .unwrap(),
                    0
                );
                assert_eq!(
                    f.dispatch(FrontCall::DevSetFvf, m, &args(&[dev, 0x144]))
                        .unwrap(),
                    0
                );
                for (idx, (x, y, u, v)) in [
                    (-0.5f32, -0.5f32, 0.0f32, 0.0f32),
                    (1.5, -0.5, 1.0, 0.0),
                    (-0.5, 1.5, 0.0, 1.0),
                    (1.5, 1.5, 1.0, 1.0),
                ]
                .into_iter()
                .enumerate()
                {
                    let base = verts + (idx as u64) * 28;
                    m.write(base, &x.to_le_bytes()).unwrap();
                    m.write(base + 4, &y.to_le_bytes()).unwrap();
                    m.write(base + 8, &0.0f32.to_le_bytes()).unwrap();
                    m.write(base + 12, &1.0f32.to_le_bytes()).unwrap();
                    m.write(base + 16, &0xffff_ffffu32.to_le_bytes()).unwrap();
                    m.write(base + 20, &u.to_le_bytes()).unwrap();
                    m.write(base + 24, &v.to_le_bytes()).unwrap();
                }
                assert_eq!(
                    f.dispatch(
                        FrontCall::DevDrawPrimitiveUp,
                        m,
                        &args(&[dev, 5, 2, verts, 28])
                    )
                    .unwrap(),
                    0
                );
                let bb = f.d3d_devices[&dev].backbuffer.unwrap();
                let mut out_row = [0u8; 8];
                out_row[0..4].copy_from_slice(&f.surface_pixel(m, bb, 0, 0).to_le_bytes());
                out_row[4..8].copy_from_slice(&f.surface_pixel(m, bb, 1, 0).to_le_bytes());
                return out_row;
            }
            let target = f.store[f.d3d_textures[&dst].surface_id].row(0, 0);
            read_u64(m, target).unwrap().to_le_bytes()
        };
        assert_eq!(f.dispatch(DEV_VTBL[31], &mut m, &upload).unwrap(), 0);
        assert_eq!(read_tex_top_row(&mut f, &mut m), [1; 8]);
        assert_eq!(
            f.dispatch(TEX_VTBL[19], &mut m, &args(&[src, 0, locked, 0, 0x8000]))
                .unwrap(),
            0
        );
        m.write(bits, &[2; 8]).unwrap();
        assert_eq!(
            f.dispatch(TEX_VTBL[20], &mut m, &args(&[src, 0])).unwrap(),
            0
        );
        m.write(rect, &[1i32, 0, 2, 1].map(i32::to_le_bytes).concat())
            .unwrap();
        assert_eq!(
            f.dispatch(TEX_VTBL[21], &mut m, &args(&[src, rect]))
                .unwrap(),
            0
        );
        for invalid in [[dev, src, wrong], [dev, dst, src], [dev + 1, src, dst]] {
            assert_eq!(
                f.dispatch(DEV_VTBL[31], &mut m, &args(&invalid)).unwrap(),
                D3DERR_INVALIDCALL
            );
        }
        assert_eq!(f.dispatch(DEV_VTBL[31], &mut m, &upload).unwrap(), 0);
        assert_eq!(read_tex_top_row(&mut f, &mut m), [1, 1, 1, 1, 2, 2, 2, 2]);
    }

    #[test]
    fn textured_quad_draw_primitive_up_rasterizes_into_backbuffer() {
        let (mut m, mut f, dev) = small_device();
        let (out, locked, verts) = (0x2200, 0x2300, 0x2400);
        // CreateTexture(this, 2, 2, 1, 0, A8R8G8B8=21, POOL_MANAGED=1, out, 0)
        assert_eq!(
            f.dispatch(DEV_VTBL[23], &mut m, &args(&[dev, 2, 2, 1, 0, 21, 1, out]))
                .unwrap(),
            0
        );
        let tex = read_u64(&m, out).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::TexLockRect,
                &mut m,
                &args(&[tex, 0, locked, 0, 0])
            )
            .unwrap(),
            0
        );
        let bits = read_u64(&m, locked + 8).unwrap();
        // Fill 2x2 texture with solid BGRA (0x11, 0x22, 0x33, 0xff)
        let pixel = [0x11u8, 0x22, 0x33, 0xff];
        for i in 0..4u64 {
            m.write(bits + i * 4, &pixel).unwrap();
        }
        assert_eq!(
            f.dispatch(FrontCall::TexUnlockRect, &mut m, &args(&[tex, 0]))
                .unwrap(),
            0
        );
        // SetTexture(0, tex) & SetFVF(XYZRHW | DIFFUSE | TEX1 = 0x144)
        assert_eq!(
            f.dispatch(FrontCall::DevSetTexture, &mut m, &args(&[dev, 0, tex]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::DevSetFvf, &mut m, &args(&[dev, 0x144]))
                .unwrap(),
            0
        );
        // Triangle strip covering (0,0)-(4,4), stride = 28 bytes
        let write_vert = |m: &mut GuestAddressSpace, idx: u64, x: f32, y: f32, u: f32, v: f32| {
            let base = verts + idx * 28;
            m.write(base, &x.to_le_bytes()).unwrap();
            m.write(base + 4, &y.to_le_bytes()).unwrap();
            m.write(base + 8, &0.0f32.to_le_bytes()).unwrap();
            m.write(base + 12, &1.0f32.to_le_bytes()).unwrap();
            m.write(base + 16, &0xffff_ffffu32.to_le_bytes()).unwrap();
            m.write(base + 20, &u.to_le_bytes()).unwrap();
            m.write(base + 24, &v.to_le_bytes()).unwrap();
        };
        write_vert(&mut m, 0, 0.0, 0.0, 0.0, 0.0);
        write_vert(&mut m, 1, 4.0, 0.0, 1.0, 0.0);
        write_vert(&mut m, 2, 0.0, 4.0, 0.0, 1.0);
        write_vert(&mut m, 3, 4.0, 4.0, 1.0, 1.0);
        // DrawPrimitiveUP(TRIANGLESTRIP=5, prim_count=2, verts, 28)
        assert_eq!(
            f.dispatch(
                FrontCall::DevDrawPrimitiveUp,
                &mut m,
                &args(&[dev, 5, 2, verts, 28])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[17], &mut m, &args(&[dev, 0, 0, 0, 0]))
                .unwrap(),
            0
        );
        let (w, h, px) = f.read_primary_bgra(&m).unwrap();
        assert_eq!((w, h), (4, 4));
        assert_eq!(&px[0..4], &pixel);
    }

    #[test]
    fn scaled_rows_match_point_sampling_with_reversed_uvs_and_repeated_texels() {
        check_scaled_rows(GuestAddressSpace::new_windowed(4));
        check_scaled_rows(GuestAddressSpace::new(4));
    }

    fn check_scaled_rows(mut m: GuestAddressSpace) {
        let base = 1u64 << 33;
        m.map_zeroed(
            base,
            PAGE_SIZE as u64,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        let src: Vec<_> = (0..128u8).flat_map(|v| [v, !v, v / 2, v * 2]).collect();
        m.write(base, &src).unwrap();
        let rows = [base + 512, base + 1024];
        let tex = (128, 1, vec![base]);
        for (u0, u1) in [(0.0, 1.0), (1.0, 0.0)] {
            for (blend, sf, df) in [(false, 2, 1), (true, 5, 6), (true, 2, 2)] {
                let q = AxisAlignedQuad {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 128.0,
                    y1: 2.0,
                    u0,
                    u1,
                    v0: 0.0,
                    v1: 1.0,
                    color: [127, 213, 255, 93],
                    const_z: None,
                };
                m.write(rows[0], &[31; 1024]).unwrap();
                let color = q.color;
                assert!(rasterize_axis_aligned_quad(
                    &mut m,
                    &rows,
                    q,
                    0,
                    0,
                    128,
                    2,
                    Some(&tex),
                    SwSampler::point(),
                    blend,
                    sf,
                    df,
                    None,
                    8,
                    false
                ));
                for row in rows {
                    let mut out = [0; 512];
                    m.read(row, &mut out).unwrap();
                    for (x, pixel) in out.as_chunks::<4>().0.iter().enumerate() {
                        let u = u0 + (u1 - u0) * ((x as f32 + 0.5) / 128.0);
                        let offset = (u * 127.0).round() as usize * 4;
                        let tinted = std::array::from_fn(|i| scale_byte(color[i], src[offset + i]));
                        assert_eq!(
                            *pixel,
                            if blend {
                                blend_pixel(tinted, [31; 4], sf, df)
                            } else {
                                tinted
                            }
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn contiguous_tint_and_alpha_match_scalar_blending_including_tail() {
        let src: Vec<_> = (0..=256u16)
            .map(|n| {
                let x = n as u8;
                [x, !x, x.wrapping_mul(37), x]
            })
            .collect();
        for alpha in 0..=255 {
            for c in [[255, 255, 255, alpha], [0, 127, 249, alpha]] {
                for blend in [false, true] {
                    let mut dst = vec![[191, 31, 255, 127]; src.len()];
                    let mut want = dst.clone();
                    for (d, s) in want.iter_mut().zip(&src) {
                        let tinted = std::array::from_fn(|i| {
                            (u16::from(s[i]) * u16::from(c[i]) / 255) as u8
                        });
                        *d = if blend {
                            blend_pixel(tinted, *d, 5, 6)
                        } else {
                            tinted
                        };
                    }
                    shade_row(&mut dst, &src, c, blend);
                    assert_eq!(dst, want);
                }
            }
        }
    }

    #[test]
    fn div255_is_exact_and_quad_fast_path_handles_1to1_and_alpha_blend() {
        for x in 0..=65_025u16 {
            assert_eq!(div255(x), (x / 255) as u8, "x={x}");
        }
        let (mut m, mut f, dev) = small_device();
        let (out, locked, verts) = (0x2200, 0x2300, 0x2400);
        // 4x4 A8R8G8B8 texture with distinct pixels and half alpha (0x80)
        assert_eq!(
            f.dispatch(DEV_VTBL[23], &mut m, &args(&[dev, 4, 4, 1, 0, 21, 1, out]))
                .unwrap(),
            0
        );
        let tex = read_u64(&m, out).unwrap();
        assert_eq!(
            f.dispatch(
                FrontCall::TexLockRect,
                &mut m,
                &args(&[tex, 0, locked, 0, 0])
            )
            .unwrap(),
            0
        );
        let bits = read_u64(&m, locked + 8).unwrap();
        for i in 0..16u64 {
            let px = [(i * 10) as u8, (i * 12) as u8, (i * 14) as u8, 0xff];
            m.write(bits + i * 4, &px).unwrap();
        }
        assert_eq!(
            f.dispatch(FrontCall::TexUnlockRect, &mut m, &args(&[tex, 0]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::DevSetTexture, &mut m, &args(&[dev, 0, tex]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::DevSetFvf, &mut m, &args(&[dev, 0x144]))
                .unwrap(),
            0
        );
        let write_vert =
            |m: &mut GuestAddressSpace, idx: u64, x: f32, y: f32, color: u32, u: f32, v: f32| {
                let base = verts + idx * 28;
                m.write(base, &x.to_le_bytes()).unwrap();
                m.write(base + 4, &y.to_le_bytes()).unwrap();
                m.write(base + 8, &0.0f32.to_le_bytes()).unwrap();
                m.write(base + 12, &1.0f32.to_le_bytes()).unwrap();
                m.write(base + 16, &color.to_le_bytes()).unwrap();
                m.write(base + 20, &u.to_le_bytes()).unwrap();
                m.write(base + 24, &v.to_le_bytes()).unwrap();
            };
        // First draw: 1:1 opaque copy
        write_vert(&mut m, 0, 0.0, 0.0, 0xffff_ffff, 0.0, 0.0);
        write_vert(&mut m, 1, 4.0, 0.0, 0xffff_ffff, 1.0, 0.0);
        write_vert(&mut m, 2, 0.0, 4.0, 0xffff_ffff, 0.0, 1.0);
        write_vert(&mut m, 3, 4.0, 4.0, 0xffff_ffff, 1.0, 1.0);
        assert_eq!(
            f.dispatch(
                FrontCall::DevDrawPrimitiveUp,
                &mut m,
                &args(&[dev, 5, 2, verts, 28])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[17], &mut m, &args(&[dev, 0, 0, 0, 0]))
                .unwrap(),
            0
        );
        let (_, _, px) = f.read_primary_bgra(&m).unwrap();
        assert_eq!(&px[0..4], &[0, 0, 0, 0xff]);
        assert_eq!(&px[15 * 4..16 * 4], &[150, 180, 210, 0xff]);

        // Second draw: alpha-blended solid quad (50% white) over the previous result
        assert_eq!(
            f.dispatch(FrontCall::DevSetTexture, &mut m, &args(&[dev, 0, 0]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::DevSetRenderState, &mut m, &args(&[dev, 27, 1]))
                .unwrap(),
            0
        );
        write_vert(&mut m, 0, 0.0, 0.0, 0x80ff_ffff, 0.0, 0.0);
        write_vert(&mut m, 1, 4.0, 0.0, 0x80ff_ffff, 1.0, 0.0);
        write_vert(&mut m, 2, 0.0, 4.0, 0x80ff_ffff, 0.0, 1.0);
        write_vert(&mut m, 3, 4.0, 4.0, 0x80ff_ffff, 1.0, 1.0);
        assert_eq!(
            f.dispatch(
                FrontCall::DevDrawPrimitiveUp,
                &mut m,
                &args(&[dev, 5, 2, verts, 28])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[17], &mut m, &args(&[dev, 0, 0, 0, 0]))
                .unwrap(),
            0
        );
        let (_, _, px2) = f.read_primary_bgra(&m).unwrap();
        assert_eq!(px2[0], 128);
        let expected = (128 + (150u16 * 127) / 255) as u8;
        assert!(
            px2[15 * 4].abs_diff(expected) <= 1,
            "got {}, expected {expected} (±1)",
            px2[15 * 4]
        );
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn native_gpu_d3d9_update_texture_tinted_scaled_draw_and_present() {
        let (mut m, mut f, dev) = small_device();
        let bb = f.d3d_devices[&dev].backbuffer.unwrap();
        assert!(
            f.is_native_surface(bb),
            "non-lockable discard backbuffer must use native GPU"
        );
        let (out, locked, verts) = (0x2200, 0x2300, 0x2400);
        // System-memory source texture + default-pool GPU destination texture (2x2).
        let [src, dst] = [2u64, 0u64].map(|pool| {
            assert_eq!(
                f.dispatch(
                    DEV_VTBL[23],
                    &mut m,
                    &args(&[dev, 2, 2, 1, 0, 21, pool, out])
                )
                .unwrap(),
                0
            );
            read_u64(&m, out).unwrap()
        });
        assert_eq!(
            f.dispatch(TEX_VTBL[19], &mut m, &args(&[src, 0, locked, 0, 0]))
                .unwrap(),
            0
        );
        let bits = read_u64(&m, locked + 8).unwrap();
        // Fill 2x2 texture with pure green BGRA [0, 200, 0, 255].
        for i in 0..4u64 {
            m.write(bits + i * 4, &[0, 200, 0, 255]).unwrap();
        }
        assert_eq!(
            f.dispatch(TEX_VTBL[20], &mut m, &args(&[src, 0])).unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[31], &mut m, &args(&[dev, src, dst]))
                .unwrap(),
            0
        );
        assert!(f.d3d_textures[&dst].gpu_image.is_some());

        // Clear backbuffer to red, then alpha-blend tinted quad across 4x4.
        assert_eq!(
            f.dispatch(DEV_VTBL[43], &mut m, &args(&[dev, 0, 0, 1, 0xffff_0000]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::DevSetTexture, &mut m, &args(&[dev, 0, dst]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::DevSetFvf, &mut m, &args(&[dev, 0x144]))
                .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(FrontCall::DevSetRenderState, &mut m, &args(&[dev, 27, 1]))
                .unwrap(),
            0
        );
        // Diffuse color = 50% alpha white (0x80ffffff).
        for (idx, (x, y, u, v)) in [
            (-0.5f32, -0.5f32, 0.0f32, 0.0f32),
            (3.5, -0.5, 1.0, 0.0),
            (-0.5, 3.5, 0.0, 1.0),
            (3.5, 3.5, 1.0, 1.0),
        ]
        .into_iter()
        .enumerate()
        {
            let base = verts + (idx as u64) * 28;
            m.write(base, &x.to_le_bytes()).unwrap();
            m.write(base + 4, &y.to_le_bytes()).unwrap();
            m.write(base + 8, &0.0f32.to_le_bytes()).unwrap();
            m.write(base + 12, &1.0f32.to_le_bytes()).unwrap();
            m.write(base + 16, &0x80ff_ffffu32.to_le_bytes()).unwrap();
            m.write(base + 20, &u.to_le_bytes()).unwrap();
            m.write(base + 24, &v.to_le_bytes()).unwrap();
        }
        assert_eq!(
            f.dispatch(
                FrontCall::DevDrawPrimitiveUp,
                &mut m,
                &args(&[dev, 5, 2, verts, 28])
            )
            .unwrap(),
            0
        );
        assert_eq!(
            f.dispatch(DEV_VTBL[17], &mut m, &args(&[dev, 0, 0, 0, 0]))
                .unwrap(),
            0
        );
        let (w, h, px) = f.read_primary_bgra(&m).unwrap();
        assert_eq!((w, h), (4, 4));
        // BGRA: B=0, G=~100 (200 * 0.5), R=~127 (255 * 0.5)
        for corner in [0usize, 3, 12, 15] {
            let p = &px[corner * 4..corner * 4 + 4];
            assert_eq!(p[0], 0);
            assert!(p[1].abs_diff(100) <= 1, "corner {corner} G={}", p[1]);
            assert!(p[2].abs_diff(127) <= 1, "corner {corner} R={}", p[2]);
        }
    }

    #[test]
    fn d3d9_sampler_filter_maps_anisotropic_and_quad_filters_to_linear() {
        assert!(!d3d9_filter_is_linear(0)); // NONE
        assert!(!d3d9_filter_is_linear(1)); // POINT
        assert!(d3d9_filter_is_linear(2)); // LINEAR
        assert!(d3d9_filter_is_linear(3)); // ANISOTROPIC
        assert!(d3d9_filter_is_linear(6)); // PYRAMIDALQUAD
        assert!(d3d9_filter_is_linear(7)); // GAUSSIANQUAD
        #[cfg(feature = "gpu")]
        {
            use adv_device::gpu::Filter;
            assert_eq!(d3d9_filter(1), Filter::Nearest);
            assert_eq!(d3d9_filter(2), Filter::Linear);
            assert_eq!(d3d9_filter(3), Filter::Linear);
            assert_eq!(d3d9_mip_filter(0), None);
            assert_eq!(d3d9_mip_filter(1), Some(Filter::Nearest));
            assert_eq!(d3d9_mip_filter(2), Some(Filter::Linear));
            assert_eq!(d3d9_mip_filter(3), Some(Filter::Linear));
        }
    }

    #[test]
    fn software_quad_and_triangle_rasterizers_interpolate_linear_and_anisotropic_textures() {
        let mut m = GuestAddressSpace::new(4);
        let base = 1u64 << 33;
        m.map_zeroed(
            base,
            PAGE_SIZE as u64,
            Permissions {
                read: true,
                write: true,
                execute: false,
            },
        )
        .unwrap();
        // 2x2 texture: top-left black, top-right white, bottom-left red, bottom-right blue.
        let tex_row0: [u8; 8] = [0, 0, 0, 255, 255, 255, 255, 255];
        let tex_row1: [u8; 8] = [0, 0, 255, 255, 255, 0, 0, 255];
        m.write(base, &tex_row0).unwrap();
        m.write(base + 16, &tex_row1).unwrap();
        let tex = (2, 2, vec![base, base + 16]);
        let rt_rows: Vec<u64> = (0..4).map(|y| base + 256 + y * 16).collect();
        let q = AxisAlignedQuad {
            x0: 0.0,
            y0: 0.0,
            x1: 4.0,
            y1: 4.0,
            u0: 0.0,
            u1: 1.0,
            v0: 0.0,
            v1: 1.0,
            color: [255; 4],
            const_z: None,
        };
        let mut states = HashMap::new();
        states.insert((0, 5), 3); // D3DSAMP_MAGFILTER = D3DTEXF_ANISOTROPIC
        states.insert((0, 6), 2); // D3DSAMP_MINFILTER = D3DTEXF_LINEAR
        let linear = SwSampler::from_states(&states);
        assert!(rasterize_axis_aligned_quad(
            &mut m,
            &rt_rows,
            q,
            0,
            0,
            4,
            4,
            Some(&tex),
            linear,
            false,
            2,
            1,
            None,
            8,
            false,
        ));
        let mut row1 = [0u8; 16];
        m.read(rt_rows[1], &mut row1).unwrap();
        // Interior pixel (1, 1) at u=0.375, v=0.375 (fx=0.25, fy=0.25) must blend all four texels.
        let p = &row1[4..8];
        assert!(p[0] > 0 && p[0] < 255, "expected bilinear B, got {:?}", p);
        assert!(p[1] > 0 && p[1] < 255, "expected bilinear G, got {:?}", p);
        assert!(p[2] > 0 && p[2] < 255, "expected bilinear R, got {:?}", p);

        // Compare against direct helper on the same 2x2 image.
        let flat: Vec<u8> = tex_row0.into_iter().chain(tex_row1).collect();
        let tri_sample = sample_bilinear_bgra(&flat, 2, 2, 0.375, 0.375, 3, 3);
        assert_eq!(p, &tri_sample);
    }
}
