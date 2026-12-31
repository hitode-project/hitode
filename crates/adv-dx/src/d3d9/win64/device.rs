//! Microsoft x64 entries for Direct3D 9 exports, factories and remaining device methods.
#![allow(clippy::type_complexity)]
use super::*;
use crate::win64::{Call, Entry, Interface, entries, handle, in_storage, wide_handle};
use adv_abi::Handle;
use adv_abi::guest::{GuestPtr64, Handle64};
use adv_abi::types::{
    D3DADAPTER_IDENTIFIER9, D3DCAPS9, D3DDISPLAYMODE, D3DDISPLAYMODEEX, D3DDISPLAYMODEFILTER,
    POINT, RECT,
};
use adv_cpu::amd64::Access as Reach;

pub(super) fn lookup(name: &str) -> Option<Entry> {
    match name {
        "Direct3DCreate9" => Some(|call| {
            let (version,) = call.arguments::<(u32,)>()?;
            Ok(Outcome::Return64(u64::from(create_factory(
                &mut call.env(),
                version,
            ))))
        }),
        "Direct3DCreate9Ex" => Some(|call| {
            let (version, out) = call.arguments::<(u32, GuestPtr64<u64>)>()?;
            Ok(create_ex(call, version, out))
        }),
        "DebugSetMute" => Some(|_| Ok(Outcome::Return(0))),
        "IDirect3DDevice9Ex::SetConvolutionMonoKernel"
        | "IDirect3DDevice9Ex::ComposeRects"
        | "IDirect3DDevice9Ex::GetGPUThreadPriority"
        | "IDirect3DDevice9Ex::SetGPUThreadPriority"
        | "IDirect3DDevice9Ex::CheckResourceResidency" => {
            Some(|_| Ok(Outcome::Return(UNAVAILABLE)))
        }
        _ => table::lookup(name),
    }
}

#[cfg(test)]
pub(super) const METHODS: &[&str] = table::METHODS;

#[cfg(test)]
pub(super) const EXTRA_METHODS: &[&str] = &[
    "Direct3DCreate9",
    "Direct3DCreate9Ex",
    "DebugSetMute",
    "IDirect3DDevice9Ex::SetConvolutionMonoKernel",
    "IDirect3DDevice9Ex::ComposeRects",
    "IDirect3DDevice9Ex::GetGPUThreadPriority",
    "IDirect3DDevice9Ex::SetGPUThreadPriority",
    "IDirect3DDevice9Ex::CheckResourceResidency",
];

mod table {
    use super::*;
    entries!(pub(super) fn lookup {
        "IDirect3D9" {
            QueryInterface => query_interface,
            AddRef => add_ref_entry,
            Release => release_entry,
            RegisterSoftwareDevice => register_software_device,
            GetAdapterCount => get_adapter_count,
            GetAdapterIdentifier => get_adapter_identifier,
            GetAdapterModeCount => get_adapter_mode_count,
            EnumAdapterModes => enum_adapter_modes,
            GetAdapterDisplayMode => get_adapter_display_mode,
            CheckDeviceType => check_device_type,
            CheckDeviceFormat => check_device_format,
            CheckDeviceMultiSampleType => check_device_multisample,
            CheckDepthStencilMatch => check_depth_stencil_match,
            CheckDeviceFormatConversion => check_device_format_conversion,
            GetDeviceCaps => factory_caps,
            GetAdapterMonitor => get_adapter_monitor,
            CreateDevice => create_device,
        }
        "IDirect3D9Ex" {
            GetAdapterModeCountEx => get_adapter_mode_count_ex,
            EnumAdapterModesEx => enum_adapter_modes_ex,
            GetAdapterDisplayModeEx => get_adapter_display_mode_ex,
            CreateDeviceEx => create_device_ex,
            GetAdapterLUID => get_adapter_luid,
        }
        "IDirect3DDevice9" {
            QueryInterface => query_interface,
            AddRef => add_ref_entry,
            Release => release_entry,
            TestCooperativeLevel => test_cooperative_level,
            GetAvailableTextureMem => get_available_texture_mem,
            EvictManagedResources => evict_managed_resources,
            GetDirect3D => get_direct3d,
            GetDeviceCaps => device_caps,
            GetDisplayMode => device_display_mode,
            GetCreationParameters => get_creation_parameters,
            SetCursorProperties => set_cursor_properties,
            SetCursorPosition => set_cursor_position,
            ShowCursor => show_cursor,
            CreateAdditionalSwapChain => create_additional_swap_chain,
            GetSwapChain => get_swap_chain,
            GetNumberOfSwapChains => get_number_of_swap_chains,
            Reset => reset,
            GetBackBuffer => get_back_buffer,
            GetRasterStatus => get_raster_status,
            SetDialogBoxMode => set_dialog_box_mode,
            SetGammaRamp => set_gamma_ramp,
            GetGammaRamp => get_gamma_ramp,
            CreateTexture => create_texture,
            CreateVolumeTexture => create_volume_texture,
            CreateCubeTexture => create_cube_texture,
            CreateVertexBuffer => create_vertex_buffer,
            CreateIndexBuffer => create_index_buffer,
            CreateRenderTarget => create_render_target,
            CreateDepthStencilSurface => create_depth_stencil_surface,
            UpdateSurface => update_surface,
            UpdateTexture => update_texture,
            GetRenderTargetData => get_render_target_data,
            GetFrontBufferData => get_front_buffer_data,
            StretchRect => stretch_rect,
            ColorFill => color_fill,
            CreateOffscreenPlainSurface => create_offscreen_plain_surface,
            GetRenderTarget => get_render_target,
            GetDepthStencilSurface => get_depth_stencil_surface,
            Clear => clear,
            SetMaterial => set_material,
            GetMaterial => get_material,
            SetLight => set_light,
            GetLight => get_light,
            LightEnable => light_enable,
            GetLightEnable => get_light_enable,
            CreateStateBlock => create_state_block,
            BeginStateBlock => begin_state_block,
            EndStateBlock => end_state_block,
            SetClipStatus => set_clip_status,
            GetClipStatus => get_clip_status,
            GetTexture => get_texture,
            ValidateDevice => validate_device,
            SetPaletteEntries => set_palette_entries,
            GetPaletteEntries => get_palette_entries,
            SetCurrentTexturePalette => set_current_texture_palette,
            GetCurrentTexturePalette => get_current_texture_palette,
            SetSoftwareVertexProcessing => set_software_vp,
            GetSoftwareVertexProcessing => get_software_vp,
            GetNPatchMode => get_npatch_mode,
            DrawPrimitiveUP => draw_primitive_up,
            DrawIndexedPrimitiveUP => draw_indexed_primitive_up,
            ProcessVertices => process_vertices,
            CreateVertexDeclaration => create_vertex_declaration,
            GetVertexDeclaration => get_vertex_declaration,
            CreateVertexShader => create_vertex_shader,
            GetVertexShader => get_vertex_shader,
            GetStreamSource => get_stream_source,
            GetIndices => get_indices,
            CreatePixelShader => create_pixel_shader,
            GetPixelShader => get_pixel_shader,
            DrawRectPatch => draw_rect_patch,
            DrawTriPatch => draw_tri_patch,
            DeletePatch => delete_patch,
            CreateQuery => create_query,
        }
        "IDirect3DDevice9Ex" {
            WaitForVBlank => wait_for_vblank,
            SetMaximumFrameLatency => set_max_frame_latency,
            GetMaximumFrameLatency => get_max_frame_latency,
            CheckDeviceState => check_device_state,
            CreateRenderTargetEx => create_render_target_ex,
            CreateOffscreenPlainSurfaceEx => create_offscreen_plain_surface_ex,
            CreateDepthStencilSurfaceEx => create_depth_stencil_surface_ex,
            ResetEx => reset_ex,
            GetDisplayModeEx => device_display_mode_ex,
        }
    });
}

fn create_ex(call: &mut Call<'_>, version: u32, out: GuestPtr64<u64>) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match create_factory_ex(&mut call.env(), version) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn register_software_device(
    call: &mut Call<'_>,
    (this, _init): (Interface, GuestPtr64<()>),
) -> Outcome {
    Outcome::Return(register_software(
        &mut call.env(),
        key(this),
        GuestPtr::new(0),
    ))
}

fn get_adapter_count(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(adapter_count(&mut call.env(), key(this)))
}

fn get_adapter_identifier(
    call: &mut Call<'_>,
    (this, adapter, flags, out): (Interface, u32, u32, GuestPtr64<D3DADAPTER_IDENTIFIER9>),
) -> Outcome {
    status((|| {
        let value = capabilities::identifier_value(&call.env(), this.0, adapter, flags)?;
        call.write(out, value).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn get_adapter_mode_count(
    call: &mut Call<'_>,
    (this, adapter, format): (Interface, u32, u32),
) -> Outcome {
    Outcome::Return(capabilities::mode_count(
        &mut call.env(),
        key(this),
        adapter,
        format,
    ))
}

fn enum_adapter_modes(
    call: &mut Call<'_>,
    (this, adapter, format, index, out): (Interface, u32, u32, u32, GuestPtr64<D3DDISPLAYMODE>),
) -> Outcome {
    status((|| {
        let mode = {
            let env = call.env();
            if !capabilities::factory(&env, this.0, adapter) || format != 22 {
                return Err(INVALID);
            }
            capabilities::adapter_modes(&env)
                .get(index as usize)
                .copied()
                .ok_or(INVALID)?
        };
        call.write(out, mode).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn get_adapter_display_mode(
    call: &mut Call<'_>,
    (this, adapter, out): (Interface, u32, GuestPtr64<D3DDISPLAYMODE>),
) -> Outcome {
    status((|| {
        let mode = {
            let env = call.env();
            if !capabilities::factory(&env, this.0, adapter) {
                return Err(INVALID);
            }
            capabilities::mode_value(&env)
        };
        call.write(out, mode).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn check_device_type(
    call: &mut Call<'_>,
    (this, adapter, kind, format, back, windowed): (Interface, u32, i32, u32, u32, i32),
) -> Outcome {
    Outcome::Return(capabilities::check_type(
        &mut call.env(),
        key(this),
        adapter,
        kind,
        format,
        back,
        windowed,
    ))
}

fn check_device_format(
    call: &mut Call<'_>,
    (this, adapter, kind, format, usage, resource, check): (
        Interface,
        u32,
        i32,
        u32,
        u32,
        i32,
        u32,
    ),
) -> Outcome {
    Outcome::Return(capabilities::check_format(
        &mut call.env(),
        key(this),
        adapter,
        kind,
        format,
        usage,
        resource,
        check,
    ))
}

fn check_device_multisample(
    call: &mut Call<'_>,
    (this, adapter, kind, format, _windowed, samples, quality): (
        Interface,
        u32,
        i32,
        u32,
        i32,
        i32,
        GuestPtr64<u32>,
    ),
) -> Outcome {
    status((|| {
        let levels = capabilities::check_multisample_op(
            &mut call.env(),
            this.0,
            adapter,
            kind,
            format,
            samples,
        )?;
        if !quality.is_null() {
            call.write(quality, levels).map_err(|_| INVALID)?;
        }
        Ok(0)
    })())
}

fn check_depth_stencil_match(
    call: &mut Call<'_>,
    (this, adapter, kind, format, target, depth): (Interface, u32, i32, u32, u32, u32),
) -> Outcome {
    Outcome::Return(capabilities::check_depth(
        &mut call.env(),
        key(this),
        adapter,
        kind,
        format,
        target,
        depth,
    ))
}

fn check_device_format_conversion(
    call: &mut Call<'_>,
    (this, adapter, kind, source, target): (Interface, u32, i32, u32, u32),
) -> Outcome {
    Outcome::Return(capabilities::check_conversion(
        &mut call.env(),
        key(this),
        adapter,
        kind,
        source,
        target,
    ))
}

fn factory_caps(
    call: &mut Call<'_>,
    (this, adapter, kind, out): (Interface, u32, i32, GuestPtr64<D3DCAPS9>),
) -> Outcome {
    status((|| {
        let c = {
            let env = call.env();
            if !capabilities::factory(&env, this.0, adapter) || kind != 1 {
                return Err(INVALID);
            }
            capabilities::caps(&env)?
        };
        call.write(out, c).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn get_adapter_monitor(call: &mut Call<'_>, (this, adapter): (Interface, u32)) -> Outcome {
    let monitor = capabilities::adapter_monitor(&mut call.env(), key(this), adapter);
    Outcome::Return64(wide_handle(monitor.0).0)
}

fn create_device_impl(
    call: &mut Call<'_>,
    this: Interface,
    adapter: u32,
    kind: i32,
    focus: Handle64,
    flags: u32,
    parameters: GuestPtr64<PresentParameters64>,
    mode: Option<GuestPtr64<D3DDISPLAYMODEEX>>,
    out: GuestPtr64<u64>,
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let focus = handle(focus);
    let Ok(raw) = call.read(parameters) else {
        return Outcome::Return(INVALID);
    };
    let input = raw.into_nine();
    if let Some(mode_ptr) = mode {
        let display = if mode_ptr.is_null() {
            None
        } else {
            match call.read(mode_ptr) {
                Ok(display) => Some(display),
                Err(_) => return Outcome::Return(INVALID),
            }
        };
        if !ex::valid_mode_values(&call.env(), input, display) {
            return Outcome::Return(INVALID);
        }
    }
    if call.check(parameters, Reach::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    in_storage(call, |env| {
        match create_device_core(env, this.0, adapter, kind, focus, flags, input) {
            Ok((pointer, normalized)) => crate::win64::with_call(env, move |call| {
                let wide = PresentParameters64::from_nine(normalized);
                if call.write(parameters, wide).is_err()
                    || call.write(out, u64::from(pointer)).is_err()
                {
                    release(&mut call.env(), pointer);
                    return Outcome::Return(INVALID);
                }
                in_storage(call, |env| change_mode(env, pointer, normalized))
            }),
            Err(code) => Outcome::Return(code),
        }
    })
}

fn create_device(
    call: &mut Call<'_>,
    (this, adapter, kind, focus, flags, parameters, out): (
        Interface,
        u32,
        i32,
        Handle64,
        u32,
        GuestPtr64<PresentParameters64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    create_device_impl(
        call, this, adapter, kind, focus, flags, parameters, None, out,
    )
}

fn create_device_ex(
    call: &mut Call<'_>,
    (this, adapter, kind, focus, flags, parameters, mode, out): (
        Interface,
        u32,
        i32,
        Handle64,
        u32,
        GuestPtr64<PresentParameters64>,
        GuestPtr64<D3DDISPLAYMODEEX>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    create_device_impl(
        call,
        this,
        adapter,
        kind,
        focus,
        flags,
        parameters,
        Some(mode),
        out,
    )
}

fn get_adapter_mode_count_ex(
    call: &mut Call<'_>,
    (this, adapter, filter): (Interface, u32, GuestPtr64<D3DDISPLAYMODEFILTER>),
) -> Outcome {
    let Ok(filter) = call.read(filter) else {
        return Outcome::Return(0);
    };
    let count = ex::modes_for(&call.env(), this.0, adapter, filter).len() as u32;
    Outcome::Return(count)
}

fn enum_adapter_modes_ex(
    call: &mut Call<'_>,
    (this, adapter, filter, index, out): (
        Interface,
        u32,
        GuestPtr64<D3DDISPLAYMODEFILTER>,
        u32,
        GuestPtr64<D3DDISPLAYMODEEX>,
    ),
) -> Outcome {
    let Ok(filter) = call.read(filter) else {
        return Outcome::Return(INVALID);
    };
    let Some(mode) = ex::modes_for(&call.env(), this.0, adapter, filter)
        .get(index as usize)
        .copied()
    else {
        return Outcome::Return(INVALID);
    };
    write_display_mode_ex(call, out, GuestPtr64::default(), mode)
}

fn get_adapter_display_mode_ex(
    call: &mut Call<'_>,
    (this, adapter, out, rotation): (
        Interface,
        u32,
        GuestPtr64<D3DDISPLAYMODEEX>,
        GuestPtr64<u32>,
    ),
) -> Outcome {
    let mode = {
        let env = call.env();
        if !capabilities::factory(&env, this.0, adapter) {
            return Outcome::Return(INVALID);
        }
        capabilities::mode_value(&env)
    };
    write_display_mode_ex(call, out, rotation, mode)
}

fn get_adapter_luid(
    call: &mut Call<'_>,
    (this, adapter, out): (Interface, u32, GuestPtr64<u64>),
) -> Outcome {
    status((|| {
        if !capabilities::factory(&call.env(), this.0, adapter) {
            return Err(INVALID);
        }
        call.write(out, 1u64).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn test_cooperative_level(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(cooperative(&mut call.env(), key(this)))
}

fn get_available_texture_mem(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(memory::available(&mut call.env(), key(this)))
}

fn evict_managed_resources(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    in_storage(call, |env| {
        Outcome::Return(residency::evict(env, key(this)))
    })
}

fn get_direct3d(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match get_direct3d_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn device_caps(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<D3DCAPS9>)) -> Outcome {
    status((|| {
        let c = capabilities::device_caps_value(&call.env(), this.0)?;
        call.write(out, c).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn device_display_mode(
    call: &mut Call<'_>,
    (this, swap, out): (Interface, u32, GuestPtr64<D3DDISPLAYMODE>),
) -> Outcome {
    status((|| {
        let mode = capabilities::device_display_value(&call.env(), this.0, swap)?;
        call.write(out, mode).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn get_creation_parameters(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<CreationParameters64>),
) -> Outcome {
    get(call, out, |env| {
        let p = device(env, this.0)?.creation.parameters();
        Some(CreationParameters64::from_nine(p))
    })
}

fn set_cursor_properties(
    call: &mut Call<'_>,
    (this, x, y, bitmap): (Interface, u32, u32, Interface),
) -> Outcome {
    Outcome::Return(cursor::properties(
        &mut call.env(),
        key(this),
        x,
        y,
        key(bitmap),
    ))
}

fn set_cursor_position(
    call: &mut Call<'_>,
    (this, x, y, flags): (Interface, i32, i32, u32),
) -> Outcome {
    cursor::position(&mut call.env(), key(this), x, y, flags);
    Outcome::Return(0)
}

fn show_cursor(call: &mut Call<'_>, (this, visible): (Interface, i32)) -> Outcome {
    Outcome::Return(cursor::show(&mut call.env(), key(this), visible) as u32)
}

fn create_additional_swap_chain(
    call: &mut Call<'_>,
    (this, parameters, out): (Interface, GuestPtr64<PresentParameters64>, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    if device(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    let Ok(raw) = call.read(parameters) else {
        return Outcome::Return(INVALID);
    };
    if call.check(parameters, Reach::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let input = raw.into_nine();
    let (pointer, normalized) = match swapchain::additional_core(&mut call.env(), this.0, input) {
        Ok(created) => created,
        Err(code) => return Outcome::Return(code),
    };
    let wide = PresentParameters64::from_nine(normalized);
    if call.write(parameters, wide).is_err() || call.write(out, u64::from(pointer)).is_err() {
        release(&mut call.env(), pointer);
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

fn get_swap_chain(
    call: &mut Call<'_>,
    (this, index, out): (Interface, u32, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match swapchain::get_op(&mut call.env(), this.0, index) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn get_number_of_swap_chains(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(swapchain_count(&mut call.env(), key(this)))
}

fn reset_impl(
    call: &mut Call<'_>,
    this: Interface,
    parameters: GuestPtr64<PresentParameters64>,
    mode: Option<GuestPtr64<D3DDISPLAYMODEEX>>,
) -> Outcome {
    let outcome = in_storage(call, |env| {
        if let Some(id) = com(env).identity::<Payload>(&env.sys.objects, this.0.into())
            && recording::has_work(env, id)
        {
            return recording::barrier(env, id, recording::Reason::Reset, move |env| {
                crate::win64::with_call(env, move |call| reset_impl(call, this, parameters, mode))
            });
        }
        crate::win64::with_call(env, move |call| {
            if let Some(mode_ptr) = mode {
                {
                    let env = &mut call.env();
                    let Some(Payload::Device(d)) =
                        com(env).get_mut(&mut env.sys.objects, this.0.into())
                    else {
                        return Outcome::Return(INVALID);
                    };
                    d.needs_reset = true;
                }
                let Ok(raw) = call.read(parameters) else {
                    return Outcome::Return(INVALID);
                };
                let display = if mode_ptr.is_null() {
                    None
                } else {
                    match call.read(mode_ptr) {
                        Ok(display) => Some(display),
                        Err(_) => return Outcome::Return(INVALID),
                    }
                };
                if !ex::valid_mode_values(&call.env(), raw.into_nine(), display) {
                    return Outcome::Return(INVALID);
                }
            }
            if let Err(code) = reset_preflight(&mut call.env(), this.0) {
                return Outcome::Return(code);
            }
            let Ok(raw) = call.read(parameters) else {
                return Outcome::Return(INVALID);
            };
            if call.check(parameters, Reach::Write).is_err() {
                return Outcome::Return(INVALID);
            }
            let input = raw.into_nine();
            in_storage(call, |env| match reset_apply(env, this.0, input) {
                Ok(normalized) => crate::win64::with_call(env, move |call| {
                    let wide = PresentParameters64::from_nine(normalized);
                    if call.write(parameters, wide).is_err() {
                        return Outcome::Return(INVALID);
                    }
                    in_storage(call, |env| change_mode(env, this.0, normalized))
                }),
                Err(code) => Outcome::Return(code),
            })
        })
    });
    finish_private_releases64(call, outcome)
}

fn reset(
    call: &mut Call<'_>,
    (this, parameters): (Interface, GuestPtr64<PresentParameters64>),
) -> Outcome {
    reset_impl(call, this, parameters, None)
}

fn reset_ex(
    call: &mut Call<'_>,
    (this, parameters, mode): (
        Interface,
        GuestPtr64<PresentParameters64>,
        GuestPtr64<D3DDISPLAYMODEEX>,
    ),
) -> Outcome {
    reset_impl(call, this, parameters, Some(mode))
}

fn get_back_buffer(
    call: &mut Call<'_>,
    (this, swap, index, kind, out): (Interface, u32, u32, i32, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = {
        let env = &mut call.env();
        if device(env, this.0).is_none() || swap != 0 {
            return Outcome::Return(INVALID);
        }
        let owner = com(env)
            .identity::<Payload>(&env.sys.objects, this.0.into())
            .unwrap();
        match resources::back_buffer_of_op(env, owner, swapchain::SwapTarget::Implicit, index, kind)
        {
            Ok(pointer) => pointer,
            Err(code) => return Outcome::Return(code),
        }
    };
    write_interface(call, out, pointer)
}

fn get_raster_status(
    call: &mut Call<'_>,
    (this, swapchain, out): (Interface, u32, GuestPtr64<[u32; 2]>),
) -> Outcome {
    in_storage(call, |env| {
        if device(env, this.0).is_none() {
            return Outcome::Return(INVALID);
        }
        if swapchain != 0 {
            adv_abi::warn_unavailable(
                env,
                "IDirect3DDevice9::GetRasterStatus",
                "only the implicit swap chain is supported",
            );
            return Outcome::Return(UNAVAILABLE);
        }
        let owner = com(env).identity::<Payload>(&env.sys.objects, this.0.into());
        pacing::raster_status_op(env, owner, pacing::RasterOutput::Win64(out))
    })
}

fn set_dialog_box_mode(call: &mut Call<'_>, (this, enable): (Interface, i32)) -> Outcome {
    Outcome::Return(creation::set_dialogs(&mut call.env(), key(this), enable))
}

fn set_gamma_ramp(
    call: &mut Call<'_>,
    (this, swapchain, flags, ramp): (Interface, u32, u32, GuestPtr64<[[u16; 256]; 3]>),
) -> Outcome {
    if swapchain != 0 || flags & !1 != 0 {
        adv_abi::warn_unavailable(
            &mut call.env(),
            "IDirect3DDevice9::SetGammaRamp",
            "unsupported swap chain or gamma flags",
        );
        return Outcome::Return(0);
    }
    if let Ok(ramp) = call.read(ramp)
        && let Some(d) = device_mut(&mut call.env(), this.0)
    {
        d.misc.gamma = ramp;
    }
    Outcome::Return(0)
}

fn get_gamma_ramp(
    call: &mut Call<'_>,
    (this, swapchain, ramp): (Interface, u32, GuestPtr64<[[u16; 256]; 3]>),
) -> Outcome {
    if swapchain != 0 {
        adv_abi::warn_unavailable(
            &mut call.env(),
            "IDirect3DDevice9::GetGammaRamp",
            "only the implicit swap chain is supported",
        );
        return Outcome::Return(0);
    }
    if let Some(gamma) = device(&call.env(), this.0).map(|d| d.misc.gamma) {
        let _ = call.write(ramp, gamma);
    }
    Outcome::Return(0)
}

fn create_texture(
    call: &mut Call<'_>,
    (this, width, height, levels, usage, format, pool, out, shared): (
        Interface,
        u32,
        u32,
        u32,
        u32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let (pointer, owner, initial_targets) = match resources::create_texture_op(
        &mut call.env(),
        this.0,
        width,
        height,
        levels,
        usage,
        format,
        pool,
        !shared.is_null(),
    ) {
        Ok(created) => created,
        Err(code) => return Outcome::Return(code),
    };
    if call.write(out, u64::from(pointer)).is_err() {
        release(&mut call.env(), pointer);
        return Outcome::Return(INVALID);
    }
    targets::clear_initial(&mut call.env(), owner, initial_targets)
}

fn unavailable_create(
    call: &mut Call<'_>,
    this: Interface,
    out: GuestPtr64<u64>,
    name: &'static str,
    reason: &'static str,
) -> Outcome {
    if out.is_null() || call.write(out, 0u64).is_err() || device(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    adv_abi::warn_unavailable(&mut call.env(), name, reason);
    Outcome::Return(UNAVAILABLE)
}

fn create_volume_texture(
    call: &mut Call<'_>,
    (this, _w, _h, _d, _levels, _usage, _format, _pool, out, _shared): (
        Interface,
        u32,
        u32,
        u32,
        u32,
        u32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    unavailable_create(
        call,
        this,
        out,
        "IDirect3DDevice9::CreateVolumeTexture",
        "volume textures are unsupported",
    )
}

fn create_cube_texture(
    call: &mut Call<'_>,
    (this, _edge, _levels, _usage, _format, _pool, out, _shared): (
        Interface,
        u32,
        u32,
        u32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    unavailable_create(
        call,
        this,
        out,
        "IDirect3DDevice9::CreateCubeTexture",
        "cube textures are unsupported",
    )
}

fn create_vertex_buffer(
    call: &mut Call<'_>,
    (this, len, usage, fvf, pool, out, shared): (
        Interface,
        u32,
        u32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match buffers::create_op(
        &mut call.env(),
        this.0,
        len,
        usage,
        pool,
        100,
        fvf,
        buffers::Kind::Vertex,
        !shared.is_null(),
    ) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn create_index_buffer(
    call: &mut Call<'_>,
    (this, len, usage, format, pool, out, shared): (
        Interface,
        u32,
        u32,
        i32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match buffers::create_op(
        &mut call.env(),
        this.0,
        len,
        usage,
        pool,
        format,
        0,
        buffers::Kind::Index,
        !shared.is_null(),
    ) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn create_render_target(
    call: &mut Call<'_>,
    (this, width, height, format, samples, quality, lockable, out, shared): (
        Interface,
        u32,
        u32,
        u32,
        i32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let (pointer, owner, target) = match targets::create_op(
        &mut call.env(),
        this.0,
        width,
        height,
        format,
        samples,
        quality,
        lockable,
        !shared.is_null(),
    ) {
        Ok(created) => created,
        Err(code) => return Outcome::Return(code),
    };
    if call.write(out, u64::from(pointer)).is_err() {
        release(&mut call.env(), pointer);
        return Outcome::Return(INVALID);
    }
    targets::clear_initial(&mut call.env(), owner, vec![target])
}

fn create_depth_stencil_surface(
    call: &mut Call<'_>,
    (this, width, height, format, samples, quality, _discard, out, shared): (
        Interface,
        u32,
        u32,
        u32,
        i32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match depth::create_op(
        &mut call.env(),
        this.0,
        width,
        height,
        format,
        samples,
        quality,
        !shared.is_null(),
    ) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn update_surface(
    call: &mut Call<'_>,
    (this, source, source_rect, destination, destination_point): (
        Interface,
        Interface,
        GuestPtr64<RECT>,
        Interface,
        GuestPtr64<POINT>,
    ),
) -> Outcome {
    let from = if source_rect.is_null() {
        None
    } else {
        match call.read(source_rect) {
            Ok(rect) => Some(rect),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    let point = if destination_point.is_null() {
        None
    } else {
        match call.read(destination_point) {
            Ok(point) => Some(point),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    in_storage(call, |env| {
        stretch::update_surface_values(env, key(this), key(source), from, key(destination), point)
    })
}

fn update_texture(
    call: &mut Call<'_>,
    (this, source, destination): (Interface, Interface, Interface),
) -> Outcome {
    in_storage(call, |env| {
        update_texture::update(env, key(this), key(source), key(destination))
    })
}

fn get_render_target_data(
    call: &mut Call<'_>,
    (this, source, destination): (Interface, Interface, Interface),
) -> Outcome {
    in_storage(call, |env| {
        readback::transfer_detached(env, key(this), key(source), key(destination))
    })
}

fn get_front_buffer_data(
    call: &mut Call<'_>,
    (this, chain, destination): (Interface, u32, Interface),
) -> Outcome {
    in_storage(call, |env| {
        readback::front(env, key(this), chain, key(destination))
    })
}

fn stretch_rect(
    call: &mut Call<'_>,
    (this, source, source_rect, destination, destination_rect, filter): (
        Interface,
        Interface,
        GuestPtr64<RECT>,
        Interface,
        GuestPtr64<RECT>,
        i32,
    ),
) -> Outcome {
    let read_opt = |call: &mut Call<'_>, ptr: GuestPtr64<RECT>| {
        if ptr.is_null() {
            Ok(None)
        } else {
            call.read(ptr).map(Some).map_err(|_| INVALID)
        }
    };
    let (Ok(from), Ok(to)) = (
        read_opt(call, source_rect),
        read_opt(call, destination_rect),
    ) else {
        return Outcome::Return(INVALID);
    };
    in_storage(call, |env| {
        stretch::copy(
            env,
            key(this),
            (key(source), from),
            (key(destination), to),
            filter,
            stretch::Scaler::Stretch,
        )
    })
}

fn color_fill(
    call: &mut Call<'_>,
    (this, surface, rect, color): (Interface, Interface, GuestPtr64<RECT>, u32),
) -> Outcome {
    let rect = if rect.is_null() {
        None
    } else {
        match call.read(rect) {
            Ok(rect) => Some(rect),
            Err(_) => return Outcome::Return(INVALID),
        }
    };
    in_storage(call, |env| {
        stretch::fill(env, key(this), key(surface), rect, color)
    })
}

fn create_offscreen_plain_surface(
    call: &mut Call<'_>,
    (this, width, height, format, pool, out, shared): (
        Interface,
        u32,
        u32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
    ),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let (pointer, owner, initial_target) = match readback::create_offscreen_op(
        &mut call.env(),
        this.0,
        width,
        height,
        format,
        pool,
        !shared.is_null(),
    ) {
        Ok(created) => created,
        Err(code) => return Outcome::Return(code),
    };
    if call.write(out, u64::from(pointer)).is_err() {
        release(&mut call.env(), pointer);
        return Outcome::Return(INVALID);
    }
    targets::clear_initial(&mut call.env(), owner, initial_target.into_iter().collect())
}

fn get_render_target(
    call: &mut Call<'_>,
    (this, index, out): (Interface, u32, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match targets::get_op(&mut call.env(), this.0, index) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn get_depth_stencil_surface(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match depth::get_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn clear(
    call: &mut Call<'_>,
    (this, count, rectangles, flags, color, z, stencil): (
        Interface,
        u32,
        GuestPtr64<RECT>,
        u32,
        u32,
        f32,
        u32,
    ),
) -> Outcome {
    if (count == 0) != rectangles.is_null() || flags == 0 || flags & !7 != 0 {
        return Outcome::Return(INVALID);
    }
    if count == 0 {
        return clear_rects(&mut call.env(), this.0, None, flags, color, z, stencil);
    }
    if targets::draw_target(&call.env(), this.0).is_err() {
        return clear_rects(&mut call.env(), this.0, None, flags, color, z, stencil);
    }
    let Ok(rects) = call.array(rectangles, u64::from(count)) else {
        return Outcome::Return(INVALID);
    };
    clear_rects(
        &mut call.env(),
        this.0,
        Some(&rects),
        flags,
        color,
        z,
        stencil,
    )
}

fn set_material(call: &mut Call<'_>, (this, at): (Interface, GuestPtr64<[f32; 17]>)) -> Outcome {
    status((|| {
        admit(call, this)?;
        let value = read(call, at)?;
        Ok(fixed::lighting::set_material_val(
            &mut call.env(),
            this.0,
            value,
        ))
    })())
}

fn get_material(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<[f32; 17]>)) -> Outcome {
    get(call, out, |env| {
        fixed::current(env, this.0).map(|f| fixed::state_map::material_words(f.material))
    })
}

fn set_light(
    call: &mut Call<'_>,
    (this, index, at): (Interface, u32, GuestPtr64<[u32; 26]>),
) -> Outcome {
    status((|| {
        admit(call, this)?;
        let value = read(call, at)?;
        Ok(fixed::lighting::set_light_val(
            &mut call.env(),
            this.0,
            index,
            value,
        ))
    })())
}

fn get_light(
    call: &mut Call<'_>,
    (this, index, out): (Interface, u32, GuestPtr64<[u32; 26]>),
) -> Outcome {
    get(call, out, |env| {
        fixed::current(env, this.0)?
            .lights
            .get(&index)
            .map(|l| l.value.words())
    })
}

fn light_enable(call: &mut Call<'_>, (this, index, enable): (Interface, u32, i32)) -> Outcome {
    Outcome::Return(fixed::lighting::light_enable(
        &mut call.env(),
        key(this),
        index,
        enable,
    ))
}

fn get_light_enable(
    call: &mut Call<'_>,
    (this, index, out): (Interface, u32, GuestPtr64<i32>),
) -> Outcome {
    get(call, out, |env| {
        let enabled = fixed::current(env, this.0)?.lights.get(&index)?.enabled;
        Some(if enabled { 128 } else { 0 })
    })
}

fn create_state_block(
    call: &mut Call<'_>,
    (this, kind, out): (Interface, i32, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match stateblocks::create_op(&mut call.env(), this.0, kind) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn begin_state_block(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(stateblocks::begin(&mut call.env(), key(this)))
}

fn end_state_block(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match stateblocks::end_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return finish_private_releases64(call, Outcome::Return(code)),
    };
    let outcome = write_interface(call, out, pointer);
    finish_private_releases64(call, outcome)
}

fn set_clip_status(call: &mut Call<'_>, (this, at): (Interface, GuestPtr64<[u32; 2]>)) -> Outcome {
    status((|| {
        admit(call, this)?;
        let value = read(call, at)?;
        let env = &mut call.env();
        let Some(d) = device_mut(env, this.0) else {
            return Err(INVALID);
        };
        d.misc.clip_status = value;
        Ok(0)
    })())
}

fn get_clip_status(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<[u32; 2]>)) -> Outcome {
    get(call, out, |env| Some(device(env, this.0)?.misc.clip_status))
}

fn get_texture(
    call: &mut Call<'_>,
    (this, stage, out): (Interface, u32, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match resources::get_texture_op(&mut call.env(), this.0, stage) {
        Ok(0) => return Outcome::Return(0),
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn validate_device(call: &mut Call<'_>, (this, passes): (Interface, GuestPtr64<u32>)) -> Outcome {
    status((|| {
        let value = validate_device_op(&mut call.env(), this.0)?;
        call.write(passes, value).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn set_palette_entries(
    call: &mut Call<'_>,
    (this, number, at): (Interface, u32, GuestPtr64<[u32; 256]>),
) -> Outcome {
    status((|| {
        if !palette_supported(
            &mut call.env(),
            number,
            "IDirect3DDevice9::SetPaletteEntries",
        ) {
            return Err(UNAVAILABLE);
        }
        let entries = read(call, at)?;
        let env = &mut call.env();
        let Some(d) = device_mut(env, this.0) else {
            return Err(INVALID);
        };
        d.misc.palettes.insert(number, entries);
        Ok(0)
    })())
}

fn get_palette_entries(
    call: &mut Call<'_>,
    (this, number, out): (Interface, u32, GuestPtr64<[u32; 256]>),
) -> Outcome {
    status((|| {
        if !palette_supported(
            &mut call.env(),
            number,
            "IDirect3DDevice9::GetPaletteEntries",
        ) {
            return Err(UNAVAILABLE);
        }
        let value = device(&call.env(), this.0)
            .ok_or(INVALID)?
            .misc
            .palettes
            .get(&number)
            .copied()
            .unwrap_or([u32::MAX; 256]);
        call.write(out, value).map_err(|_| INVALID)?;
        Ok(0)
    })())
}

fn set_current_texture_palette(call: &mut Call<'_>, (this, number): (Interface, u32)) -> Outcome {
    Outcome::Return(set_current_palette(&mut call.env(), key(this), number))
}

fn get_current_texture_palette(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> Outcome {
    get(call, out, |env| Some(device(env, this.0)?.misc.palette))
}

fn set_software_vp(call: &mut Call<'_>, (this, software): (Interface, i32)) -> Outcome {
    Outcome::Return(creation::set_software(&mut call.env(), key(this), software))
}

fn get_software_vp(call: &mut Call<'_>, (this,): (Interface,)) -> Outcome {
    Outcome::Return(creation::get_software(&mut call.env(), key(this)) as u32)
}

fn get_npatch_mode(_call: &mut Call<'_>, (_this,): (Interface,)) -> Outcome {
    Outcome::ReturnF32(0.0)
}

fn draw_primitive_up(
    call: &mut Call<'_>,
    (this, kind, count, data, stride): (Interface, i32, u32, GuestPtr64<u8>, u32),
) -> Outcome {
    if count == 0 {
        if let Err(error) = fixed::empty_draw(&call.env(), this.0, kind) {
            return Outcome::Return(error);
        }
        buffers::clear_up_bindings(&mut call.env(), this.0, false);
        return finish_private_releases64(call, Outcome::Return(0));
    }
    let outcome = in_storage(call, |env| {
        dirty::flush_bound(env, this.0, move |env| {
            match programmable::prepare_up64(env, this.0, kind, count, data, stride, None) {
                Ok(draw) => {
                    let owner = com(env)
                        .identity::<Payload>(&env.sys.objects, this.0.into())
                        .unwrap();
                    buffers::clear_up_bindings_of(env, owner, false);
                    recording::record(env, owner, Operation::Draw(draw))
                }
                Err(code) => Outcome::Return(code),
            }
        })
    });
    finish_private_releases64(call, outcome)
}

fn draw_indexed_primitive_up(
    call: &mut Call<'_>,
    (this, kind, minimum, vertices, count, indices, format, data, stride): (
        Interface,
        i32,
        u32,
        u32,
        u32,
        GuestPtr64<u8>,
        i32,
        GuestPtr64<u8>,
        u32,
    ),
) -> Outcome {
    if count == 0 {
        if let Err(error) = fixed::empty_draw(&call.env(), this.0, kind) {
            return Outcome::Return(error);
        }
        buffers::clear_up_bindings(&mut call.env(), this.0, true);
        return finish_private_releases64(call, Outcome::Return(0));
    }
    let outcome = in_storage(call, |env| {
        dirty::flush_bound(env, this.0, move |env| {
            let prepared = (|| {
                if kind == 1 || data.is_null() {
                    return Err(INVALID);
                }
                let length = fixed::primitive_length(kind, count)?;
                let width = match format {
                    101 => 2u32,
                    102 => 4,
                    _ => return Err(INVALID),
                };
                let bytes = length.checked_mul(width).ok_or(INVALID)?;
                if bytes != 0 && indices.is_null() {
                    return Err(INVALID);
                }
                let space = crate::win64::caller_memory(env.ext).ok_or(INVALID)?;
                let mut raw = vec![0u8; bytes as usize];
                space
                    .borrow()
                    .read(indices.addr(), &mut raw)
                    .map_err(|_| INVALID)?;
                let decoded = buffers::decode_indices_slice(
                    env.ext.get_mut::<State>(),
                    &raw,
                    width as usize,
                    minimum,
                    vertices,
                    0,
                )?;
                programmable::prepare_up64(env, this.0, kind, count, data, stride, Some(&decoded))
            })();
            match prepared {
                Ok(draw) => {
                    let owner = com(env)
                        .identity::<Payload>(&env.sys.objects, this.0.into())
                        .unwrap();
                    buffers::clear_up_bindings_of(env, owner, true);
                    recording::record(env, owner, Operation::Draw(draw))
                }
                Err(code) => Outcome::Return(code),
            }
        })
    });
    finish_private_releases64(call, outcome)
}

fn process_vertices(
    call: &mut Call<'_>,
    (this, src_start, dest_index, count, dest_buffer, decl, flags): (
        Interface,
        u32,
        u32,
        u32,
        Interface,
        Interface,
        u32,
    ),
) -> Outcome {
    Outcome::Return(creation::process_vertices(
        &mut call.env(),
        key(this),
        src_start,
        dest_index,
        count,
        key(dest_buffer),
        key(decl),
        flags,
    ))
}

fn create_vertex_declaration(
    call: &mut Call<'_>,
    (this, input, out): (Interface, GuestPtr64<[u8; 8]>, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    if device(&call.env(), this.0).is_none() || input.is_null() {
        return Outcome::Return(INVALID);
    }
    let mut elements = Vec::new();
    loop {
        if elements.len() == declaration::MAX_ELEMENTS {
            return Outcome::Return(INVALID);
        }
        let Some(at) = input.offset(elements.len() as u64) else {
            return Outcome::Return(INVALID);
        };
        let Ok(element) = call.read(at) else {
            return Outcome::Return(INVALID);
        };
        elements.push(element);
        if declaration::end(&element) {
            break;
        }
        if !declaration::valid(&element) {
            return Outcome::Return(INVALID);
        }
    }
    let pointer = match declaration::create_elements(&mut call.env(), this.0, elements) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn get_vertex_declaration(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u64>),
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match declaration::get_op(&mut call.env(), this.0) {
        Ok(0) => return Outcome::Return(0),
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn create_shader(
    call: &mut Call<'_>,
    this: Interface,
    input: GuestPtr64<u32>,
    out: GuestPtr64<u64>,
    stage: Stage,
) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    if device(&call.env(), this.0).is_none() {
        return Outcome::Return(INVALID);
    }
    let tokens = crate::shader::read_bytecode(|offset| {
        let at = input.offset(offset as u64).ok_or("out of range")?;
        call.read(at).map_err(|_| "unreadable")
    });
    let tokens = match tokens {
        Ok(tokens) => tokens,
        Err(_) => {
            call.env().ext.get_mut::<State>().shader_stats.malformed += 1;
            return Outcome::Return(INVALID);
        }
    };
    let pointer = match shaders::create_shader_tokens(&mut call.env(), this.0, &tokens, stage) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn create_vertex_shader(
    call: &mut Call<'_>,
    (this, input, out): (Interface, GuestPtr64<u32>, GuestPtr64<u64>),
) -> Outcome {
    create_shader(call, this, input, out, Stage::Vertex)
}

fn create_pixel_shader(
    call: &mut Call<'_>,
    (this, input, out): (Interface, GuestPtr64<u32>, GuestPtr64<u64>),
) -> Outcome {
    create_shader(call, this, input, out, Stage::Pixel)
}

fn get_shader(call: &mut Call<'_>, this: Interface, out: GuestPtr64<u64>, stage: Stage) -> Outcome {
    if call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match shaders::get_shader_op(&mut call.env(), this.0, stage) {
        Ok(0) => return Outcome::Return(0),
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn get_vertex_shader(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    get_shader(call, this, out, Stage::Vertex)
}

fn get_pixel_shader(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    get_shader(call, this, out, Stage::Pixel)
}

fn get_stream_source(
    call: &mut Call<'_>,
    (this, stream, out, offset, stride): (
        Interface,
        u32,
        GuestPtr64<u64>,
        GuestPtr64<u32>,
        GuestPtr64<u32>,
    ),
) -> Outcome {
    if call.check(out, Reach::Write).is_err()
        || call.check(offset, Reach::Write).is_err()
        || call.check(stride, Reach::Write).is_err()
    {
        return Outcome::Return(INVALID);
    }
    let (pointer, off, strd) = match buffers::get_stream_op(&mut call.env(), this.0, stream) {
        Ok(values) => values,
        Err(code) => return Outcome::Return(code),
    };
    if call.write(out, u64::from(pointer)).is_err()
        || call.write(offset, off).is_err()
        || call.write(stride, strd).is_err()
    {
        if pointer != 0 {
            release(&mut call.env(), pointer);
        }
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

fn get_indices(call: &mut Call<'_>, (this, out): (Interface, GuestPtr64<u64>)) -> Outcome {
    if call.check(out, Reach::Write).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match buffers::get_indices_op(&mut call.env(), this.0) {
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    if call.write(out, u64::from(pointer)).is_err() {
        if pointer != 0 {
            release(&mut call.env(), pointer);
        }
        return Outcome::Return(INVALID);
    }
    Outcome::Return(0)
}

fn draw_rect_patch(
    call: &mut Call<'_>,
    (this, handle, _segments, _info): (Interface, u32, GuestPtr64<()>, GuestPtr64<()>),
) -> Outcome {
    Outcome::Return(creation::draw_rect_patch(
        &mut call.env(),
        key(this),
        handle,
        GuestPtr::new(0),
        GuestPtr::new(0),
    ))
}

fn draw_tri_patch(
    call: &mut Call<'_>,
    (this, handle, _segments, _info): (Interface, u32, GuestPtr64<()>, GuestPtr64<()>),
) -> Outcome {
    Outcome::Return(creation::draw_tri_patch(
        &mut call.env(),
        key(this),
        handle,
        GuestPtr::new(0),
        GuestPtr::new(0),
    ))
}

fn delete_patch(call: &mut Call<'_>, (this, handle): (Interface, u32)) -> Outcome {
    Outcome::Return(creation::delete_patch(&mut call.env(), key(this), handle))
}

fn create_query(
    call: &mut Call<'_>,
    (this, kind, out): (Interface, i32, GuestPtr64<u64>),
) -> Outcome {
    if !out.is_null() && call.write(out, 0u64).is_err() {
        return Outcome::Return(INVALID);
    }
    let pointer = match queries::create_op(&mut call.env(), this.0, kind, !out.is_null()) {
        Ok(0) => return Outcome::Return(0),
        Ok(pointer) => pointer,
        Err(code) => return Outcome::Return(code),
    };
    write_interface(call, out, pointer)
}

fn wait_for_vblank(call: &mut Call<'_>, (this, swap): (Interface, u32)) -> Outcome {
    ex::wait_vblank(&mut call.env(), key(this), swap)
}

fn set_max_frame_latency(call: &mut Call<'_>, (this, latency): (Interface, u32)) -> Outcome {
    Outcome::Return(ex::set_latency(&mut call.env(), key(this), latency))
}

fn get_max_frame_latency(
    call: &mut Call<'_>,
    (this, out): (Interface, GuestPtr64<u32>),
) -> Outcome {
    get(call, out, |env| Some(device(env, this.0)?.max_latency))
}

fn check_device_state(call: &mut Call<'_>, (this, window): (Interface, Handle64)) -> Outcome {
    Outcome::Return(ex::check_state(
        &mut call.env(),
        key(this),
        Handle(handle(window)),
    ))
}

fn create_render_target_ex(
    call: &mut Call<'_>,
    (this, width, height, format, samples, quality, lockable, out, shared, usage): (
        Interface,
        u32,
        u32,
        u32,
        i32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
        u32,
    ),
) -> Outcome {
    if format == 0 || usage != 0 {
        if call.write(out, 0u64).is_err() {
            return Outcome::Return(INVALID);
        }
        return Outcome::Return(ex::surface_error_code(format, usage));
    }
    create_render_target(
        call,
        (
            this, width, height, format, samples, quality, lockable, out, shared,
        ),
    )
}

fn create_offscreen_plain_surface_ex(
    call: &mut Call<'_>,
    (this, width, height, format, pool, out, shared, usage): (
        Interface,
        u32,
        u32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
        u32,
    ),
) -> Outcome {
    if format == 0 || usage != 0 {
        if call.write(out, 0u64).is_err() {
            return Outcome::Return(INVALID);
        }
        return Outcome::Return(ex::surface_error_code(format, usage));
    }
    create_offscreen_plain_surface(call, (this, width, height, format, pool, out, shared))
}

fn create_depth_stencil_surface_ex(
    call: &mut Call<'_>,
    (this, width, height, format, samples, quality, discard, out, shared, usage): (
        Interface,
        u32,
        u32,
        u32,
        i32,
        u32,
        i32,
        GuestPtr64<u64>,
        GuestPtr64<u64>,
        u32,
    ),
) -> Outcome {
    if format == 0 || usage != 0 {
        if call.write(out, 0u64).is_err() {
            return Outcome::Return(INVALID);
        }
        return Outcome::Return(ex::surface_error_code(format, usage));
    }
    create_depth_stencil_surface(
        call,
        (
            this, width, height, format, samples, quality, discard, out, shared,
        ),
    )
}

fn device_display_mode_ex(
    call: &mut Call<'_>,
    (this, swap, out, rotation): (
        Interface,
        u32,
        GuestPtr64<D3DDISPLAYMODEEX>,
        GuestPtr64<u32>,
    ),
) -> Outcome {
    let mode = {
        let env = call.env();
        if swap != 0 || device(&env, this.0).is_none() {
            return Outcome::Return(INVALID);
        }
        capabilities::mode_value(&env)
    };
    write_display_mode_ex(call, out, rotation, mode)
}
