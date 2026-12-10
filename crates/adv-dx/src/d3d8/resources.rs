//! D3D8 resource interfaces over the published D3D9 guest COM methods.
use super::*;

pub(super) fn dispatch(
    env: &mut Env<'_>,
    kind: Kind,
    method: &'static str,
    args: Vec<u32>,
) -> Outcome {
    let Some(value) = object(env, args[0]).filter(|value| value.kind == kind) else {
        return Outcome::Return(INVALID);
    };
    let (inner, device, parent) = (value.inner, value.device, value.parent);
    let mut parameters = args[1..].to_vec();
    match method {
        "GetDesc" if kind == Kind::Surface || kind == Kind::Volume => {
            descriptor(env, inner, kind, method, vec![], parameters[0])
        }
        "GetLevelDesc" => {
            let level = parameters[0];
            descriptor(env, inner, kind, method, vec![level], parameters[1])
        }
        "GetSurfaceLevel" | "GetCubeMapSurface" | "GetVolumeLevel" => {
            let output = parameters.pop().unwrap();
            let child = if kind == Kind::VolumeTexture {
                Kind::Volume
            } else {
                Kind::Surface
            };
            returned(
                env,
                inner,
                kind.interface9(),
                method,
                parameters,
                output,
                child,
                device,
                args[0],
            )
        }
        "GetContainer" => {
            let container_pointer = if parent == 0 { device } else { parent };
            container(env, container_pointer, parameters[0], parameters[1])
        }
        "GetBackBuffer" if kind == Kind::SwapChain => {
            let output = parameters.pop().unwrap();
            returned(
                env,
                inner,
                kind.interface9(),
                method,
                parameters,
                output,
                Kind::Surface,
                device,
                args[0],
            )
        }
        "Present" if kind == Kind::SwapChain => {
            parameters.push(0);
            forward(env, inner, kind.interface9(), method, parameters)
        }
        _ => forward(env, inner, kind.interface9(), method, parameters),
    }
}

fn container(env: &mut Env<'_>, parent: u32, iid: u32, output: u32) -> Outcome {
    if output == 0 || env.cpu.write_u32(output, 0).is_err() {
        return Outcome::Return(INVALID);
    }
    let mut requested = [0; 16];
    if env.cpu.read(iid, &mut requested).is_err() {
        return Outcome::Return(INVALID);
    }
    let Some(value) = object(env, parent) else {
        return Outcome::Return(NO_INTERFACE);
    };
    let kind = value.kind;
    let own_iid = metadata::INTERFACES
        .iter()
        .find(|i| i.kind == kind)
        .unwrap()
        .iid;
    let resource = matches!(
        kind,
        Kind::Texture
            | Kind::CubeTexture
            | Kind::VolumeTexture
            | Kind::VertexBuffer
            | Kind::IndexBuffer
    );
    let texture = matches!(
        kind,
        Kind::Texture | Kind::CubeTexture | Kind::VolumeTexture
    );
    let resource_iid = adv_abi::com::parse_guid("{1b36bb7b-09b7-410a-b445-7d1430d7b33f}").unwrap();
    let base_iid = adv_abi::com::parse_guid("{b4211cfa-51b9-4a9f-ab78-db99b2bb678e}").unwrap();
    if requested != own_iid
        && requested != adv_abi::com::IUNKNOWN
        && !(resource && requested == resource_iid)
        && !(texture && requested == base_iid)
    {
        return Outcome::Return(NO_INTERFACE);
    }
    if retain(env, parent).is_none() {
        return Outcome::Return(OUT_OF_MEMORY);
    }
    if env.cpu.write_u32(output, parent).is_err() {
        return release(env, parent, INVALID);
    }
    Outcome::Return(0)
}

fn descriptor(
    env: &mut Env<'_>,
    inner: u32,
    kind: Kind,
    method: &'static str,
    mut parameters: Vec<u32>,
    output: u32,
) -> Outcome {
    if output == 0 {
        return Outcome::Return(INVALID);
    }
    let Some(temporary) = scratch(env, 32) else {
        return Outcome::Return(OUT_OF_MEMORY);
    };
    parameters.push(temporary);
    call(
        env,
        inner,
        kind.interface9(),
        method,
        parameters,
        move |env, result| {
            if result & 0x8000_0000 != 0 {
                free(env, temporary);
                return Outcome::Return(result);
            }
            let volume = matches!(kind, Kind::Volume | Kind::VolumeTexture);
            let words = if volume { 7 } else { 8 };
            let mut descriptor = [0u32; 8];
            for (index, word) in descriptor.iter_mut().take(words).enumerate() {
                let Ok(value) = env.cpu.read_u32(temporary + index as u32 * 4) else {
                    free(env, temporary);
                    return Outcome::Return(INVALID);
                };
                *word = value;
            }
            free(env, temporary);
            let (width, height, depth) = if volume {
                (descriptor[4], descriptor[5], descriptor[6])
            } else {
                (descriptor[6], descriptor[7], 1)
            };
            let Some(size) = resource_size(descriptor[0], width, height, depth) else {
                return Outcome::Return(UNAVAILABLE);
            };
            let converted = if volume {
                [
                    descriptor[0],
                    descriptor[1],
                    descriptor[2],
                    descriptor[3],
                    size,
                    width,
                    height,
                    depth,
                ]
            } else {
                [
                    descriptor[0],
                    descriptor[1],
                    descriptor[2],
                    descriptor[3],
                    size,
                    descriptor[4],
                    width,
                    height,
                ]
            };
            let mut bytes = [0; 32];
            for (index, word) in converted.iter().enumerate() {
                bytes[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            Outcome::Return(if env.cpu.write(output, &bytes).is_ok() {
                0
            } else {
                INVALID
            })
        },
    )
}

fn resource_size(format: u32, width: u32, height: u32, depth: u32) -> Option<u32> {
    let (row_width, rows, bytes) = match format {
        0x3154_5844 => (width.div_ceil(4), height.div_ceil(4), 8),
        0x3254_5844 | 0x3354_5844 | 0x3454_5844 | 0x3554_5844 => {
            (width.div_ceil(4), height.div_ceil(4), 16)
        }
        21 | 22 | 75 | 77 => (width, height, 4),
        23 | 26 | 80 => (width, height, 2),
        28 | 50 => (width, height, 1),
        _ => return None,
    };
    row_width
        .checked_mul(rows)?
        .checked_mul(bytes)?
        .checked_mul(depth)
}

#[cfg(test)]
mod tests {
    use super::resource_size;

    // spec: GFX-CAP-1
    #[test]
    fn descriptor_size_covers_backing_color_and_depth_formats() {
        for format in [21, 22, 75, 77] {
            assert_eq!(resource_size(format, 7, 5, 1), Some(140));
        }
        for format in [23, 26, 80] {
            assert_eq!(resource_size(format, 7, 5, 1), Some(70));
        }
        for format in [28, 50] {
            assert_eq!(resource_size(format, 7, 5, 1), Some(35));
        }
        assert_eq!(resource_size(21, 7, 5, 3), Some(420));
    }

    // spec: GFX-CAP-1
    #[test]
    fn compressed_descriptor_size_rounds_both_dimensions_to_blocks() {
        assert_eq!(resource_size(0x3154_5844, 1, 1, 1), Some(8));
        assert_eq!(resource_size(0x3154_5844, 7, 5, 1), Some(32));
        for format in [0x3254_5844, 0x3354_5844, 0x3454_5844, 0x3554_5844] {
            assert_eq!(resource_size(format, 1, 1, 1), Some(16));
            assert_eq!(resource_size(format, 7, 5, 3), Some(192));
        }
    }

    // spec: GFX-CAP-1
    #[test]
    fn descriptor_size_rejects_unknown_formats_and_arithmetic_overflow() {
        assert_eq!(resource_size(0, 16, 16, 1), None);
        assert_eq!(resource_size(21, u32::MAX, 2, 1), None);
        assert_eq!(resource_size(21, 1, 1, u32::MAX), None);
        assert_eq!(resource_size(0x3154_5844, u32::MAX, u32::MAX, 1), None);
        assert_eq!(resource_size(50, u32::MAX, 1, 1), Some(u32::MAX));
    }
}
