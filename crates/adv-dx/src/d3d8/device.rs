//! D3D8 factory, device parameters and state translation.
use super::*;

pub(super) struct Device {
    pub handles: shaders::Handles,
    pub base_vertex: u32,
    /// Depth bits of the bound depth surface, used by `D3DRS_ZBIAS`.
    pub depth_bits: u32,
    /// D3D8 format of the implicit depth surface, or zero when the device was
    /// created without `EnableAutoDepthStencil`.
    pub auto_depth_format: u32,
}
impl Default for Device {
    fn default() -> Self {
        let mut handles = shaders::Handles::default();
        handles.init_live();
        Self {
            handles,
            base_vertex: 0,
            depth_bits: 24,
            auto_depth_format: 0,
        }
    }
}
impl Device {
    /// Restore the state a fresh D3D8 device starts with.
    pub(super) fn reset_state(&mut self) {
        self.base_vertex = 0;
        self.depth_bits = 24;
        self.auto_depth_format = 0;
    }
    /// Adopt the depth settings of the present parameters a device was created
    /// or reset with. `D3DRS_ZBIAS` scales with the bound depth buffer.
    pub(super) fn set_auto_depth(&mut self, enabled: bool, format: u32) {
        self.auto_depth_format = if enabled { format } else { 0 };
        self.depth_bits = if enabled {
            format_depth_bits(format)
        } else {
            24
        };
    }
}
impl Device {
    pub fn backing_objects(self) -> Vec<(u32, &'static str)> {
        self.handles.backing_objects()
    }
}
/// Depth bits a D3D8 depth format exposes; anything else keeps the 24-bit
/// default the runtime uses for ZBIAS scaling. D3DFMT_L16 (81) is not a depth
/// format, and D3DFMT_D15S1 (73) must not fall into the 24-bit default.
fn format_depth_bits(format: u32) -> u32 {
    match format {
        // D3DFMT_D16_LOCKABLE and D3DFMT_D16.
        70 | 80 => 16,
        // D3DFMT_D15S1.
        73 => 15,
        // D3DFMT_D32. ZBIAS scaling clamps its shifter to 24 bits.
        71 => 32,
        _ => 24,
    }
}
fn put(env: &mut Env<'_>, output: u32, value: u32) -> Outcome {
    Outcome::Return(env.cpu.write_u32(output, value).map_or(INVALID, |()| 0))
}

/// Whether the D3D9 front accepts a render-target texture of this format. It
/// matches `IDirect3D9::CheckDeviceFormat` (formats 21..=23 with
/// `D3DUSAGE_RENDERTARGET`), which the reference implementation probes.
fn render_target_format(format: u32) -> bool {
    matches!(format, 21..=23)
}

/// D3D8 lets applications lock or render to a DEFAULT-pool texture; D3D9 only
/// accepts those uses with an explicit usage. A render-target format gains
/// `D3DUSAGE_RENDERTARGET`, anything else gains `D3DUSAGE_DYNAMIC`, as the
/// reference implementation does.
fn default_pool_usage(arguments: &mut [u32], usage: usize, pool: usize, format: usize) {
    if arguments[pool] != 0 {
        return;
    }
    let target = render_target_format(arguments[format]);
    let value = &mut arguments[usage];
    if *value & 0x200 == 0 && target {
        *value |= 1;
    } else if *value != 2 {
        *value |= 0x200;
    }
}

/// Apply the D3D8 defaults that differ from a fresh D3D9 device: point size
/// minimum 0, depth bias -0.0 and the default `D3DFVF_XYZ` vertex layout. A
/// refused default is logged and the rest still apply: the device exists by
/// now, so failing `CreateDevice` or `Reset` over a stored-only state would
/// misreport the outcome.
pub(super) fn device_defaults(
    env: &mut Env<'_>,
    inner: u32,
    wrapper: u32,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "SetRenderState",
        // D3D8 default 0.0; D3D9 leaves 1.0. 155 is D3DRS_POINTSIZE_MIN
        // (154 is D3DRS_POINTSIZE, whose 0.0 is not a valid size).
        vec![155, 0f32.to_bits()],
        move |env, hr| {
            if hr & 0x8000_0000 != 0 {
                log::warn!("D3D8 default D3DRS_POINTSIZE_MIN was refused ({hr:#x})");
            }
            call(
                env,
                inner,
                "IDirect3DDevice9",
                "SetRenderState",
                // -0.0 is not 0.0 for the depth bias.
                vec![195, (-0.0f32).to_bits()],
                move |env, hr| {
                    if hr & 0x8000_0000 != 0 {
                        log::warn!("D3D8 default D3DRS_DEPTHBIAS was refused ({hr:#x})");
                    }
                    call(
                        env,
                        inner,
                        "IDirect3DDevice9",
                        "SetFVF",
                        // D3DFVF_XYZ, the D3D8 default declaration.
                        vec![0x002],
                        move |env, hr| {
                            if hr & 0x8000_0000 == 0 {
                                if let Some(device) =
                                    env.ext.get_mut::<State>().devices.get_mut(&wrapper)
                                {
                                    device.handles.set_default_fvf();
                                }
                            } else {
                                log::warn!("D3D8 default D3DFVF_XYZ was refused ({hr:#x})");
                            }
                            then(env)
                        },
                    )
                },
            )
        },
    )
}
fn words(env: &Env<'_>, pointer: u32, count: usize) -> Option<Vec<u32>> {
    (0..count)
        .map(|i| env.cpu.read_u32(pointer.checked_add(i as u32 * 4)?).ok())
        .collect()
}
fn write_words(env: &mut Env<'_>, pointer: u32, values: &[u32]) -> bool {
    let bytes: Vec<_> = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    env.cpu.write(pointer, &bytes).is_ok()
}
#[allow(clippy::too_many_arguments)]
fn converted_query(
    env: &mut Env<'_>,
    inner: u32,
    interface: &'static str,
    method: &'static str,
    mut args: Vec<u32>,
    output: u32,
    size: u32,
    convert: fn(&mut Env<'_>, u32, u32) -> bool,
) -> Outcome {
    if output == 0 {
        return Outcome::Return(INVALID);
    }
    let Some(temp) = scratch(env, size) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    args.push(temp);
    call(env, inner, interface, method, args, move |env, result| {
        let result = if result & 0x80000000 == 0 && !convert(env, temp, output) {
            INVALID
        } else {
            result
        };
        free(env, temp);
        Outcome::Return(result)
    })
}
fn caps(env: &mut Env<'_>, input: u32, output: u32) -> bool {
    let Some(mut values) = words(env, input, 53) else {
        return false;
    };
    // D3DCAPS8 is the 212-byte D3DCAPS9 prefix. Its final float describes
    // pixel shader range rather than D3D9's SM1 maximum value spelling.
    values[49] = values[49].min(0xfffe0101);
    values[50] = values[50].min(96);
    values[51] = values[51].min(0xffff0104);
    // The front implements D3DRS_ZBIAS through D3DRS_DEPTHBIAS, so advertise
    // the D3DPRASTERCAPS_ZBIAS bit that D3D9 no longer reports. RasterCaps is
    // the tenth DWORD of the D3DCAPS9 layout (offset 36).
    values[9] |= 0x0000_4000;
    // Windowed rendering and managed resources are supported even though the
    // D3D9 caps2 only reports dynamic textures. Caps2 is the fourth DWORD.
    values[3] |= 0x0008_0000 | 0x1000_0000;
    write_words(env, output, &values)
}
fn identifier(env: &mut Env<'_>, input: u32, output: u32) -> bool {
    let mut bytes = vec![0; 1100];
    if env.cpu.read(input, &mut bytes).is_err() {
        return false;
    }
    bytes.drain(1024..1056);
    env.cpu.write(output, &bytes).is_ok()
}
pub(super) fn factory(
    env: &mut Env<'_>,
    inner: u32,
    method: &'static str,
    args: Vec<u32>,
) -> Outcome {
    match method {
        "GetAdapterModeCount" => forward(env, inner, "IDirect3D9", method, vec![args[1], 22]),
        "EnumAdapterModes" => forward(
            env,
            inner,
            "IDirect3D9",
            method,
            vec![args[1], 22, args[2], args[3]],
        ),
        "CheckDeviceMultiSampleType" => forward(
            env,
            inner,
            "IDirect3D9",
            method,
            vec![args[1], args[2], args[3], args[4], args[5], 0],
        ),
        "GetAdapterIdentifier" => converted_query(
            env,
            inner,
            "IDirect3D9",
            method,
            vec![args[1], args[2]],
            args[3],
            1100,
            identifier,
        ),
        "GetDeviceCaps" => converted_query(
            env,
            inner,
            "IDirect3D9",
            method,
            vec![args[1], args[2]],
            args[3],
            304,
            caps,
        ),
        "CreateDevice" => presentation(env, inner, method, args),
        _ => forward(env, inner, "IDirect3D9", method, args[1..].to_vec()),
    }
}
fn parameters9(values: &[u32]) -> Vec<u32> {
    let mut result = values.to_vec();
    result.insert(5, 0); // MultiSampleQuality is new in D3D9.
    result
}
/// A converted D3D9 presentation-parameter block in scratch memory, plus the
/// arguments the backing call needs.
struct Prepared {
    temp: u32,
    parameter: u32,
    converted: Vec<u32>,
    output: Option<u32>,
}

/// Convert the D3D8 present parameters. This runs before a reset detaches its
/// state blocks, so a refused conversion leaves the D3D8 side untouched.
fn prepare(
    env: &mut Env<'_>,
    creation: bool,
    parameter: u32,
    output: Option<u32>,
    prefix: &[u32],
) -> Result<Prepared, u32> {
    let Some(values) = words(env, parameter, 13) else {
        return Err(INVALID);
    };
    let Some(temp) = scratch(env, 60) else {
        return Err(OUT_OF_MEMORY);
    };
    if !write_words(env, temp, &parameters9(&values)) {
        free(env, temp);
        return Err(INVALID);
    }
    let mut converted = if creation {
        prefix.to_vec()
    } else {
        Vec::new()
    };
    converted.push(temp);
    if let Some(output) = output {
        if env.cpu.write_u32(output, 0).is_err() {
            free(env, temp);
            return Err(INVALID);
        }
        converted.push(temp + 56);
    }
    Ok(Prepared {
        temp,
        parameter,
        converted,
        output,
    })
}

/// Create or reset the backing device. A refused reset keeps the D3D8
/// lost-device protocol: outstanding DEFAULT resources report
/// `D3DERR_DEVICELOST`, and only a reset that can proceed detaches the
/// state-block backings.
fn presentation(env: &mut Env<'_>, inner: u32, method: &'static str, args: Vec<u32>) -> Outcome {
    let creation = method == "CreateDevice";
    let parameter = if creation { args[5] } else { args[1] };
    let output = if creation {
        Some(args[6])
    } else if method == "Reset" {
        None
    } else {
        Some(args[2])
    };
    if method == "Reset" {
        match crate::d3d9::reset_precheck(env, inner) {
            Some(Err(crate::d3d9::ResetRefusal::DeviceLost)) => {
                // The retail runtime reports outstanding DEFAULT resources as
                // a lost device, and TestCooperativeLevel as DEVICENOTRESET.
                crate::d3d9::mark_device_lost(env, inner);
                return Outcome::Return(DEVICE_LOST);
            }
            Some(Err(crate::d3d9::ResetRefusal::InvalidCall)) => {
                return Outcome::Return(INVALID);
            }
            _ => {}
        }
    }
    let prefix: &[u32] = if creation { &args[1..5] } else { &[] };
    let prepared = match prepare(env, creation, parameter, output, prefix) {
        Ok(prepared) => prepared,
        Err(code) => return Outcome::Return(code),
    };
    let wrapper = args[0];
    if method == "Reset" {
        shaders::detach_state_blocks(env, inner, wrapper, move |env| {
            invoke(env, inner, method, creation, wrapper, prepared)
        })
    } else {
        invoke(env, inner, method, creation, wrapper, prepared)
    }
}

fn invoke(
    env: &mut Env<'_>,
    inner: u32,
    method: &'static str,
    creation: bool,
    wrapper: u32,
    prepared: Prepared,
) -> Outcome {
    let Prepared {
        temp,
        parameter,
        converted,
        output,
    } = prepared;
    let interface = if creation {
        "IDirect3D9"
    } else {
        "IDirect3DDevice9"
    };
    call(
        env,
        inner,
        interface,
        method,
        converted,
        move |env, result| {
            let returned_pointer = env.cpu.read_u32(temp + 56).unwrap_or(0);
            let backing_succeeded = result & 0x80000000 == 0;
            let mut result = result;
            let mut auto_depth = None;
            if backing_succeeded {
                if let Some(mut normalized) = words(env, temp, 14) {
                    // EnableAutoDepthStencil and AutoDepthStencilFormat keep
                    // their D3D8 meaning after the inserted quality word.
                    auto_depth = Some((normalized[9] != 0, normalized[10]));
                    normalized.remove(5);
                    if !write_words(env, parameter, &normalized) {
                        result = INVALID;
                    }
                } else {
                    result = INVALID;
                }
            }
            free(env, temp);
            if result & 0x80000000 != 0 {
                if backing_succeeded && output.is_some() && returned_pointer != 0 {
                    let returned_interface = if creation {
                        "IDirect3DDevice9"
                    } else {
                        "IDirect3DSwapChain9"
                    };
                    return call(
                        env,
                        returned_pointer,
                        returned_interface,
                        "Release",
                        vec![],
                        move |_, _| Outcome::Return(result),
                    );
                }
                return Outcome::Return(result);
            }
            if let Some(output) = output {
                if creation {
                    finish_device(
                        env,
                        returned_pointer,
                        output,
                        wrapper,
                        auto_depth.unwrap_or((false, 0)),
                    )
                } else {
                    finish_wrap(env, Kind::SwapChain, returned_pointer, wrapper, 0, output)
                }
            } else {
                let auto_depth = auto_depth.unwrap_or((false, 0));
                // A guest hook reached by the backing call may have released
                // the device wrapper; a stale reset must not panic.
                let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&wrapper) else {
                    return Outcome::Return(INVALID);
                };
                device.reset_state();
                device.handles.reset_live();
                device.set_auto_depth(auto_depth.0, auto_depth.1);
                device_defaults(env, inner, wrapper, |_| Outcome::Return(0))
            }
        },
    )
}

/// Finish a successfully created D3D8 device: wrap it, seed its depth state
/// from the present parameters, then apply the D3D8 defaults.
fn finish_device(
    env: &mut Env<'_>,
    inner: u32,
    output: u32,
    parent: u32,
    auto_depth: (bool, u32),
) -> Outcome {
    match wrap(env, Kind::Device, inner, 0, parent) {
        Ok(pointer) => {
            if let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&pointer) {
                device.set_auto_depth(auto_depth.0, auto_depth.1);
            }
            if env.cpu.write_u32(output, pointer).is_err() {
                return release(env, pointer, INVALID);
            }
            device_defaults(env, inner, pointer, |_| Outcome::Return(0))
        }
        Err(error) => call(
            env,
            inner,
            "IDirect3DDevice9",
            "Release",
            vec![],
            move |_, _| Outcome::Return(error),
        ),
    }
}
const SURFACES: &[Kind] = &[Kind::Surface];
const TEXTURES: &[Kind] = &[Kind::Texture, Kind::CubeTexture, Kind::VolumeTexture];
const VERTEX_BUFFERS: &[Kind] = &[Kind::VertexBuffer];
const INDEX_BUFFERS: &[Kind] = &[Kind::IndexBuffer];
fn inner_resource(env: &Env<'_>, pointer: u32, owner: u32, accepted: &[Kind]) -> Option<u32> {
    if pointer == 0 {
        return Some(0);
    }
    object(env, pointer)
        .filter(|o| o.device == owner && accepted.contains(&o.kind))
        .map(|o| o.inner)
}
fn created(
    env: &mut Env<'_>,
    inner: u32,
    method: &'static str,
    args: Vec<u32>,
    kind: Kind,
    mut converted: Vec<u32>,
    format: u32,
) -> Outcome {
    let output = *args.last().unwrap();
    // The output is cleared before any allocation so a failure leaves no stale
    // handle behind.
    if env.cpu.write_u32(output, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    // All D3D9 creation methods append a shared-handle pointer after output.
    let Some(temp) = scratch(env, 4) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    if env.cpu.write_u32(temp, 0).is_err() {
        free(env, temp);
        return Outcome::Return(INVALID);
    }
    converted.extend([temp, 0]);
    let wrapper = args[0];
    call(
        env,
        inner,
        "IDirect3DDevice9",
        method,
        converted,
        move |env, result| {
            let pointer = env.cpu.read_u32(temp).unwrap_or(0);
            free(env, temp);
            if result & 0x80000000 != 0 {
                Outcome::Return(result)
            } else {
                if format != 0 {
                    env.ext
                        .get_mut::<State>()
                        .surface_formats
                        .insert(pointer, format);
                }
                finish_wrap(env, kind, pointer, wrapper, 0, output)
            }
        },
    )
}
fn sampler_state(state: u32) -> Option<u32> {
    match state {
        13 => Some(1),
        14 => Some(2),
        15 => Some(4),
        16 => Some(5),
        17 => Some(6),
        18 => Some(7),
        19 => Some(8),
        20 => Some(9),
        21 => Some(10),
        25 => Some(3),
        _ => None,
    }
}
pub(super) fn dispatch(
    env: &mut Env<'_>,
    inner: u32,
    method: &'static str,
    args: Vec<u32>,
) -> Outcome {
    let wrapper = args[0];
    match method {
        "CreateVertexShader"
        | "SetVertexShader"
        | "GetVertexShader"
        | "DeleteVertexShader"
        | "GetVertexShaderDeclaration"
        | "GetVertexShaderFunction"
        | "CreatePixelShader"
        | "SetPixelShader"
        | "GetPixelShader"
        | "DeletePixelShader"
        | "GetPixelShaderFunction"
        | "SetVertexShaderConstant"
        | "GetVertexShaderConstant"
        | "SetPixelShaderConstant"
        | "GetPixelShaderConstant"
        | "BeginStateBlock"
        | "EndStateBlock"
        | "CreateStateBlock"
        | "ApplyStateBlock"
        | "CaptureStateBlock"
        | "DeleteStateBlock" => shaders::dispatch(env, inner, method, args),
        "Reset" | "CreateAdditionalSwapChain" => presentation(env, inner, method, args),
        "GetDeviceCaps" => converted_query(
            env,
            inner,
            "IDirect3DDevice9",
            method,
            vec![],
            args[1],
            304,
            caps,
        ),
        "GetDisplayMode" | "GetRasterStatus" => {
            forward(env, inner, "IDirect3DDevice9", method, vec![0, args[1]])
        }
        "GetAvailableTextureMem" => forward(
            env,
            inner,
            "IDirect3DDevice9",
            "GetAvailableTextureMem",
            vec![],
        ),
        "ResourceManagerDiscardBytes" => forward(
            env,
            inner,
            "IDirect3DDevice9",
            "EvictManagedResources",
            vec![],
        ),
        "SetGammaRamp" | "GetGammaRamp" => {
            let mut a = vec![0];
            a.extend_from_slice(&args[1..]);
            forward(env, inner, "IDirect3DDevice9", method, a)
        }
        "CreateTexture" => {
            let mut a = args[1..7].to_vec();
            default_pool_usage(&mut a, 3, 5, 4);
            created(env, inner, method, args, Kind::Texture, a, 0)
        }
        "CreateVolumeTexture" => {
            let mut a = args[1..8].to_vec();
            default_pool_usage(&mut a, 4, 6, 5);
            created(env, inner, method, args, Kind::VolumeTexture, a, 0)
        }
        "CreateCubeTexture" => {
            let mut a = args[1..6].to_vec();
            default_pool_usage(&mut a, 2, 4, 3);
            created(env, inner, method, args, Kind::CubeTexture, a, 0)
        }
        "CreateVertexBuffer" => {
            let a = args[1..5].to_vec();
            created(env, inner, method, args, Kind::VertexBuffer, a, 0)
        }
        "CreateIndexBuffer" => {
            let a = args[1..5].to_vec();
            created(env, inner, method, args, Kind::IndexBuffer, a, 0)
        }
        "CreateRenderTarget" => {
            let format = args[3];
            let a = vec![args[1], args[2], format, args[4], 0, args[5]];
            created(env, inner, method, args, Kind::Surface, a, format)
        }
        "CreateDepthStencilSurface" => {
            let format = args[3];
            let a = vec![args[1], args[2], format, args[4], 0, 0];
            created(env, inner, method, args, Kind::Surface, a, format)
        }
        "CreateImageSurface" => {
            let format = args[3];
            let a = vec![args[1], args[2], format, 2];
            created(
                env,
                inner,
                "CreateOffscreenPlainSurface",
                args,
                Kind::Surface,
                a,
                format,
            )
        }
        "GetBackBuffer" => returned(
            env,
            inner,
            "IDirect3DDevice9",
            method,
            vec![0, args[1], args[2]],
            args[3],
            Kind::Surface,
            wrapper,
            0,
        ),
        "GetRenderTarget" => returned(
            env,
            inner,
            "IDirect3DDevice9",
            method,
            vec![0],
            args[1],
            Kind::Surface,
            wrapper,
            0,
        ),
        "GetDepthStencilSurface" => {
            let auto_format = env
                .ext
                .get::<State>()
                .devices
                .get(&wrapper)
                .map_or(0, |device| device.auto_depth_format);
            get_depth_stencil(env, inner, args, wrapper, auto_format)
        }
        "GetTexture" => get_texture(env, inner, args),
        "SetTexture"
        | "SetCursorProperties"
        | "UpdateTexture"
        | "GetFrontBuffer"
        | "ProcessVertices" => resource_call(env, inner, method, args),
        "SetRenderTarget" => {
            let Some(color) = inner_resource(env, args[1], wrapper, SURFACES) else {
                return Outcome::Return(INVALID);
            };
            let Some(depth) = inner_resource(env, args[2], wrapper, SURFACES) else {
                return Outcome::Return(INVALID);
            };
            // The bound depth surface's precision scales D3DRS_ZBIAS. A NULL
            // depth unbinds the surface, so fall back to the automatic depth
            // format the device was created or reset with.
            let auto = env
                .ext
                .get::<State>()
                .devices
                .get(&wrapper)
                .map_or(0, |device| device.auto_depth_format);
            let bits = if depth != 0 {
                env.ext
                    .get::<State>()
                    .surface_formats
                    .get(&depth)
                    .copied()
                    .map_or(24, format_depth_bits)
            } else if auto != 0 {
                format_depth_bits(auto)
            } else {
                24
            };
            if let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&wrapper) {
                device.depth_bits = bits;
            }
            if color == 0 {
                // A NULL colour target keeps the current one; only the depth
                // binding changes. The D3D9 front refuses a NULL render target.
                return forward(
                    env,
                    inner,
                    "IDirect3DDevice9",
                    "SetDepthStencilSurface",
                    vec![depth],
                );
            }
            // D3D9 may also move the viewport, which the D3D8 call has no way
            // to undo; a rejected depth target therefore leaves the colour
            // change in place.
            call(
                env,
                inner,
                "IDirect3DDevice9",
                "SetRenderTarget",
                vec![0, color],
                move |env, result| {
                    if result & 0x80000000 != 0 {
                        return Outcome::Return(result);
                    }
                    forward(
                        env,
                        inner,
                        "IDirect3DDevice9",
                        "SetDepthStencilSurface",
                        vec![depth],
                    )
                },
            )
        }
        "SetStreamSource" => {
            let Some(buffer) = inner_resource(env, args[2], wrapper, VERTEX_BUFFERS) else {
                return Outcome::Return(INVALID);
            };
            forward(
                env,
                inner,
                "IDirect3DDevice9",
                method,
                vec![args[1], buffer, 0, args[3]],
            )
        }
        "GetStreamSource" => get_stream(env, inner, args),
        "SetIndices" => {
            let Some(buffer) = inner_resource(env, args[1], wrapper, INDEX_BUFFERS) else {
                return Outcome::Return(INVALID);
            };
            let base = args[2];
            call(
                env,
                inner,
                "IDirect3DDevice9",
                method,
                vec![buffer],
                move |env, result| {
                    if result & 0x80000000 == 0 {
                        let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&wrapper)
                        else {
                            return Outcome::Return(INVALID);
                        };
                        if !device.handles.record_base_vertex(base) {
                            device.base_vertex = base;
                        }
                    }
                    Outcome::Return(result)
                },
            )
        }
        "GetIndices" => {
            let Some(device) = env.ext.get::<State>().devices.get(&wrapper) else {
                return Outcome::Return(INVALID);
            };
            let base = device.base_vertex;
            if env.cpu.write_u32(args[2], base).is_err() {
                return Outcome::Return(INVALID);
            }
            returned(
                env,
                inner,
                "IDirect3DDevice9",
                method,
                vec![],
                args[1],
                Kind::IndexBuffer,
                wrapper,
                0,
            )
        }
        "DrawIndexedPrimitive" => {
            let Some(device) = env.ext.get::<State>().devices.get(&wrapper) else {
                return Outcome::Return(INVALID);
            };
            let mut a = args[1..].to_vec();
            a.insert(1, device.base_vertex);
            forward(env, inner, "IDirect3DDevice9", method, a)
        }
        "SetTextureStageState" | "GetTextureStageState" => {
            if let Some(state) = sampler_state(args[2]) {
                let target = if method.starts_with("Set") {
                    "SetSamplerState"
                } else {
                    "GetSamplerState"
                };
                forward(
                    env,
                    inner,
                    "IDirect3DDevice9",
                    target,
                    vec![args[1], state, args[3]],
                )
            } else {
                forward(env, inner, "IDirect3DDevice9", method, args[1..].to_vec())
            }
        }
        "SetRenderState" | "GetRenderState" => render_state(env, inner, method, args),
        "CopyRects" => copy_rects(env, inner, args),
        "GetInfo" => Outcome::Return(1), // S_FALSE, as the retail D3D8 runtime.
        _ => forward(env, inner, "IDirect3DDevice9", method, args[1..].to_vec()),
    }
}
fn resource_call(env: &mut Env<'_>, inner: u32, method: &'static str, args: Vec<u32>) -> Outcome {
    let mut a = args[1..].to_vec();
    let resources: &[(usize, &[Kind])] = match method {
        "SetTexture" => &[(1, TEXTURES)],
        "SetCursorProperties" => &[(2, SURFACES)],
        "UpdateTexture" => &[(0, TEXTURES), (1, TEXTURES)],
        "GetFrontBuffer" => &[(0, SURFACES)],
        "ProcessVertices" => &[(3, VERTEX_BUFFERS)],
        _ => &[],
    };
    for &(index, accepted) in resources {
        let Some(value) = inner_resource(env, a[index], args[0], accepted) else {
            return Outcome::Return(INVALID);
        };
        a[index] = value;
    }
    let target = if method == "GetFrontBuffer" {
        a.insert(0, 0);
        "GetFrontBufferData"
    } else {
        method
    };
    if method == "ProcessVertices" {
        a.insert(4, 0);
    }
    forward(env, inner, "IDirect3DDevice9", target, a)
}
fn get_texture(env: &mut Env<'_>, inner: u32, args: Vec<u32>) -> Outcome {
    if env.cpu.write_u32(args[2], 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let Some(temp) = scratch(env, 4) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "GetTexture",
        vec![args[1], temp],
        move |env, result| {
            let pointer = env.cpu.read_u32(temp).unwrap_or(0);
            free(env, temp);
            if result & 0x80000000 != 0 {
                return Outcome::Return(result);
            }
            if pointer == 0 {
                return Outcome::Return(0);
            }
            call(
                env,
                pointer,
                "IDirect3DTexture9",
                "GetType",
                vec![],
                move |env, kind| {
                    let kind = match kind {
                        3 => Kind::Texture,
                        4 => Kind::VolumeTexture,
                        5 => Kind::CubeTexture,
                        _ => {
                            return call(
                                env,
                                pointer,
                                "IDirect3DTexture9",
                                "Release",
                                vec![],
                                |_, _| Outcome::Return(INVALID),
                            );
                        }
                    };
                    finish_wrap(env, kind, pointer, args[0], 0, args[2])
                },
            )
        },
    )
}
fn get_stream(env: &mut Env<'_>, inner: u32, args: Vec<u32>) -> Outcome {
    if env.cpu.write_u32(args[2], 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let Some(temp) = scratch(env, 12) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "GetStreamSource",
        vec![args[1], temp, temp + 4, temp + 8],
        move |env, result| {
            let buffer = env.cpu.read_u32(temp).unwrap_or(0);
            let stride = env.cpu.read_u32(temp + 8).unwrap_or(0);
            free(env, temp);
            if result & 0x80000000 != 0 {
                return Outcome::Return(result);
            }
            if env.cpu.write_u32(args[3], stride).is_err() {
                if buffer != 0 {
                    return call(
                        env,
                        buffer,
                        "IDirect3DVertexBuffer9",
                        "Release",
                        vec![],
                        |_, _| Outcome::Return(INVALID),
                    );
                }
                return Outcome::Return(INVALID);
            }
            finish_wrap(env, Kind::VertexBuffer, buffer, args[0], 0, args[2])
        },
    )
}
/// `GetDepthStencilSurface` also hands out the implicit depth surface, which
/// the present parameters created rather than a device creation method. Its
/// format is remembered here so `D3DRS_ZBIAS` scales with its precision.
fn get_depth_stencil(
    env: &mut Env<'_>,
    inner: u32,
    args: Vec<u32>,
    wrapper: u32,
    auto_format: u32,
) -> Outcome {
    let output = args[1];
    if output == 0 || env.cpu.write_u32(output, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let Some(temp) = scratch(env, 4) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    let _ = env.cpu.write_u32(temp, 0);
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "GetDepthStencilSurface",
        vec![temp],
        move |env, result| {
            let pointer = env.cpu.read_u32(temp).unwrap_or(0);
            free(env, temp);
            if result & 0x80000000 != 0 {
                return Outcome::Return(result);
            }
            if pointer != 0 && auto_format != 0 {
                env.ext
                    .get_mut::<State>()
                    .surface_formats
                    .entry(pointer)
                    .or_insert(auto_format);
            }
            finish_wrap(env, Kind::Surface, pointer, wrapper, 0, output)
        },
    )
}
fn render_state(env: &mut Env<'_>, inner: u32, method: &'static str, args: Vec<u32>) -> Outcome {
    if (128..=135).contains(&args[1]) {
        return wrap_state(env, inner, method, args);
    }
    if args[1] == 40 {
        return edge_antialias(env, inner, method, args);
    }
    if matches!(args[1], 10 | 30 | 164) {
        return legacy_render_state(env, method, args);
    }
    if args[1] == 153 {
        if method == "SetRenderState" {
            return forward(
                env,
                inner,
                "IDirect3DDevice9",
                "SetSoftwareVertexProcessing",
                vec![args[2]],
            );
        }
        return call(
            env,
            inner,
            "IDirect3DDevice9",
            "GetSoftwareVertexProcessing",
            vec![],
            move |env, value| put(env, args[2], value),
        );
    }
    if args[1] == 47 {
        // D3D8's integer ZBIAS scales with the depth buffer's precision.
        let scale = zbias_scale(env, args[0]);
        if method == "SetRenderState" {
            let steps = args[2].min(16) as f32;
            let bias = (-steps / scale).to_bits();
            return forward(
                env,
                inner,
                "IDirect3DDevice9",
                "SetRenderState",
                vec![195, bias],
            );
        }
        let Some(temp) = scratch(env, 4) else {
            return Outcome::Return(OUT_OF_MEMORY);
        };
        return call(
            env,
            inner,
            "IDirect3DDevice9",
            "GetRenderState",
            vec![195, temp],
            move |env, result| {
                let value = f32::from_bits(env.cpu.read_u32(temp).unwrap_or(0));
                free(env, temp);
                if result & 0x80000000 != 0 {
                    Outcome::Return(result)
                } else {
                    put(env, args[2], (-value * scale).round() as u32)
                }
            },
        );
    }
    forward(env, inner, "IDirect3DDevice9", method, args[1..].to_vec())
}
/// `D3DRS_DEPTHBIAS` units per ZBIAS step for the bound depth buffer.
fn zbias_scale(env: &Env<'_>, wrapper: u32) -> f32 {
    let bits = env
        .ext
        .get::<State>()
        .devices
        .get(&wrapper)
        .map_or(24, |device| device.depth_bits.clamp(15, 24));
    ((1u32 << bits) - 1) as f32
}
/// D3D8 texture wrapping maps to the D3D9 sampler address modes of one stage.
fn wrap_state(env: &mut Env<'_>, inner: u32, method: &'static str, args: Vec<u32>) -> Outcome {
    let stage = args[1] - 128;
    if method == "GetRenderState" {
        let Some(device) = env.ext.get::<State>().devices.get(&args[0]) else {
            return Outcome::Return(INVALID);
        };
        let value = device.handles.wrap_value(stage as usize);
        return put(env, args[2], value);
    }
    let value = args[2];
    if value & !7 != 0 {
        return Outcome::Return(INVALID);
    }
    {
        let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&args[0]) else {
            return Outcome::Return(INVALID);
        };
        device.handles.set_wrap(stage as usize, value);
    }
    // D3DTADDRESS_WRAP for a set bit, D3DTADDRESS_CLAMP for a clear one.
    let modes = [1u32, 2, 4].map(|bit| if value & bit != 0 { 1 } else { 3 });
    set_sampler_modes(env, inner, stage, modes, 0)
}
fn set_sampler_modes(
    env: &mut Env<'_>,
    inner: u32,
    stage: u32,
    modes: [u32; 3],
    at: usize,
) -> Outcome {
    let Some(&mode) = modes.get(at) else {
        return Outcome::Return(0);
    };
    // D3DSAMP_ADDRESSU, ADDRESSV and ADDRESSW.
    let state = 1 + at as u32;
    call(
        env,
        inner,
        "IDirect3DDevice9",
        "SetSamplerState",
        vec![stage, state, mode],
        move |env, result| {
            if result & 0x80000000 != 0 {
                Outcome::Return(result)
            } else {
                set_sampler_modes(env, inner, stage, modes, at + 1)
            }
        },
    )
}
/// D3D8 edge antialiasing maps to D3D9's anti-aliased line state.
fn edge_antialias(env: &mut Env<'_>, inner: u32, method: &'static str, args: Vec<u32>) -> Outcome {
    if method == "GetRenderState" {
        return forward(
            env,
            inner,
            "IDirect3DDevice9",
            "GetRenderState",
            vec![176, args[2]],
        );
    }
    let value = args[2];
    if value > 1 {
        return Outcome::Return(INVALID);
    }
    forward(
        env,
        inner,
        "IDirect3DDevice9",
        "SetRenderState",
        vec![176, value],
    )
}

/// D3D8 render states with no D3D9 meaning keep their own values. The retail
/// D3D8 defaults are line pattern 0, z-visible 0 and one patch segment. The
/// values live in the shader/state-block store so `D3DSBT_ALL` covers them.
fn legacy_render_state(env: &mut Env<'_>, method: &'static str, args: Vec<u32>) -> Outcome {
    let index = match args[1] {
        10 => 0,
        30 => 1,
        _ => 2,
    };
    if method == "GetRenderState" {
        let Some(device) = env.ext.get::<State>().devices.get(&args[0]) else {
            return Outcome::Return(INVALID);
        };
        let value = device.handles.legacy_value(index);
        return put(env, args[2], value);
    }
    let Some(device) = env.ext.get_mut::<State>().devices.get_mut(&args[0]) else {
        return Outcome::Return(INVALID);
    };
    device.handles.set_legacy(index, args[2]);
    Outcome::Return(0)
}
#[derive(Clone, Copy)]
struct Copy {
    device: u32,
    source: u32,
    destination: u32,
    rectangles: u32,
    points: u32,
    count: u32,
    source_size: [u32; 2],
    destination_size: [u32; 2],
    upload: bool,
    readback: bool,
}
fn copy_rects(env: &mut Env<'_>, inner: u32, args: Vec<u32>) -> Outcome {
    let Some(source) = inner_resource(env, args[1], args[0], SURFACES) else {
        return Outcome::Return(INVALID);
    };
    let Some(destination) = inner_resource(env, args[4], args[0], SURFACES) else {
        return Outcome::Return(INVALID);
    };
    if source == 0 || destination == 0 || args[3] > 65536 || (args[2] == 0 && args[3] > 1) {
        return Outcome::Return(INVALID);
    }
    if args[3] == 0 && args[2] != 0 {
        return Outcome::Return(0);
    }
    let Some(temp) = scratch(env, 64) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    call(
        env,
        source,
        "IDirect3DSurface9",
        "GetDesc",
        vec![temp],
        move |env, result| {
            if result & 0x80000000 != 0 {
                free(env, temp);
                return Outcome::Return(result);
            }
            call(
                env,
                destination,
                "IDirect3DSurface9",
                "GetDesc",
                vec![temp + 32],
                move |env, result| {
                    let source_desc = words(env, temp, 8);
                    let destination_desc = words(env, temp + 32, 8);
                    free(env, temp);
                    if result & 0x80000000 != 0 {
                        return Outcome::Return(result);
                    }
                    let (Some(source_desc), Some(destination_desc)) =
                        (source_desc, destination_desc)
                    else {
                        return Outcome::Return(INVALID);
                    };
                    if source_desc[0] != destination_desc[0] {
                        return Outcome::Return(INVALID);
                    }
                    // D3D8 reads a render target back into a system-memory
                    // image surface through CopyRects; D3D9 spells that
                    // GetRenderTargetData and only for whole equal-size surfaces.
                    let (upload, readback) = match (source_desc[3], destination_desc[3]) {
                        (2, 0) => (true, false),
                        (0, 0) => (false, false),
                        (0, 2) => {
                            if args[2] != 0
                                || source_desc[6] != destination_desc[6]
                                || source_desc[7] != destination_desc[7]
                            {
                                return Outcome::Return(UNAVAILABLE);
                            }
                            (false, true)
                        }
                        _ => return Outcome::Return(UNAVAILABLE),
                    };
                    let copy = Copy {
                        device: inner,
                        source,
                        destination,
                        rectangles: args[2],
                        points: args[5],
                        count: if args[2] == 0 { 1 } else { args[3] },
                        source_size: [source_desc[6], source_desc[7]],
                        destination_size: [destination_desc[6], destination_desc[7]],
                        upload,
                        readback,
                    };
                    copy_region(env, copy, 0)
                },
            )
        },
    )
}
fn copy_region(env: &mut Env<'_>, copy: Copy, index: u32) -> Outcome {
    if index == copy.count {
        return Outcome::Return(0);
    }
    if copy.readback {
        return call(
            env,
            copy.device,
            "IDirect3DDevice9",
            "GetRenderTargetData",
            vec![copy.source, copy.destination],
            move |env, result| {
                if result & 0x80000000 != 0 {
                    Outcome::Return(result)
                } else {
                    copy_region(env, copy, index + 1)
                }
            },
        );
    }
    let (source_rect, destination_point) = if copy.rectangles == 0 {
        ([0, 0, copy.source_size[0], copy.source_size[1]], [0, 0])
    } else {
        let Some(offset) = index.checked_mul(16) else {
            return Outcome::Return(INVALID);
        };
        let Some(rect_ptr) = copy.rectangles.checked_add(offset) else {
            return Outcome::Return(INVALID);
        };
        let Some(rect) = words(env, rect_ptr, 4) else {
            return Outcome::Return(INVALID);
        };
        let rect = [
            rect[0] as i32,
            rect[1] as i32,
            rect[2] as i32,
            rect[3] as i32,
        ];
        if rect[0] < 0
            || rect[1] < 0
            || rect[2] <= rect[0]
            || rect[3] <= rect[1]
            || rect[2] as u32 > copy.source_size[0]
            || rect[3] as u32 > copy.source_size[1]
        {
            return Outcome::Return(INVALID);
        }
        let point = if copy.points == 0 {
            [rect[0], rect[1]]
        } else {
            let Some(offset) = index.checked_mul(8) else {
                return Outcome::Return(INVALID);
            };
            let Some(point_ptr) = copy.points.checked_add(offset) else {
                return Outcome::Return(INVALID);
            };
            let Some(point) = words(env, point_ptr, 2) else {
                return Outcome::Return(INVALID);
            };
            [point[0] as i32, point[1] as i32]
        };
        (
            [
                rect[0] as u32,
                rect[1] as u32,
                rect[2] as u32,
                rect[3] as u32,
            ],
            point,
        )
    };
    let width = source_rect[2] - source_rect[0];
    let height = source_rect[3] - source_rect[1];
    if destination_point[0] < 0
        || destination_point[1] < 0
        || (destination_point[0] as u32)
            .checked_add(width)
            .is_none_or(|v| v > copy.destination_size[0])
        || (destination_point[1] as u32)
            .checked_add(height)
            .is_none_or(|v| v > copy.destination_size[1])
    {
        return Outcome::Return(INVALID);
    }
    // UpdateSurface reads a source rectangle and a destination point; the
    // destination rectangle belongs to StretchRect alone.
    let Some(temp) = scratch(env, if copy.upload { 24 } else { 32 }) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    let destination_rect = [
        destination_point[0] as u32,
        destination_point[1] as u32,
        destination_point[0] as u32 + width,
        destination_point[1] as u32 + height,
    ];
    let source_rect_bytes = source_rect.map(|value| value.to_le_bytes()).concat();
    let destination_rect_bytes = destination_rect.map(|value| value.to_le_bytes()).concat();
    let destination_point_bytes = [destination_point[0] as u32, destination_point[1] as u32]
        .map(|value| value.to_le_bytes())
        .concat();
    let written = if copy.upload {
        env.cpu.write(temp, &source_rect_bytes).is_err()
            || env.cpu.write(temp + 16, &destination_point_bytes).is_err()
    } else {
        env.cpu.write(temp, &source_rect_bytes).is_err()
            || env.cpu.write(temp + 16, &destination_rect_bytes).is_err()
    };
    if written {
        free(env, temp);
        return Outcome::Return(INVALID);
    }
    let args = if copy.upload {
        vec![copy.source, temp, copy.destination, temp + 16]
    } else {
        vec![copy.source, temp, copy.destination, temp + 16, 0]
    };
    let method = if copy.upload {
        "UpdateSurface"
    } else {
        "StretchRect"
    };
    call(
        env,
        copy.device,
        "IDirect3DDevice9",
        method,
        args,
        move |env, result| {
            free(env, temp);
            if result & 0x80000000 != 0 {
                Outcome::Return(result)
            } else {
                copy_region(env, copy, index + 1)
            }
        },
    )
}
