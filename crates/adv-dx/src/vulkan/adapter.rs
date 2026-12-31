//! Vulkan physical device queries in the Win64 wire layout.
use super::*;
use adv_gpu::{Caps, Format, FormatCaps as F};

const VERSION: u32 = (1 << 22) | (3 << 12);
const INSTANCE: &[(&str, u32)] = &[
    ("VK_KHR_surface", 25),
    ("VK_KHR_win32_surface", 6),
    ("VK_KHR_get_physical_device_properties2", 2),
];
const DEVICE: &[(&str, u32)] = &[
    ("VK_KHR_swapchain", 70),
    ("VK_KHR_dynamic_rendering", 1),
    ("VK_KHR_bind_memory2", 1),
    ("VK_KHR_dedicated_allocation", 3),
    ("VK_KHR_get_memory_requirements2", 1),
    ("VK_KHR_maintenance1", 2),
    ("VK_KHR_maintenance2", 1),
    ("VK_KHR_maintenance3", 1),
    ("VK_EXT_host_query_reset", 1),
];
fn extensions(
    m: &mut SparseMemory,
    layer: u64,
    count: u64,
    data: u64,
    list: &[(&str, u32)],
) -> Vk<u64> {
    if layer != 0 {
        return Err(Error::Status(-6));
    }
    let n = if data == 0 {
        list.len()
    } else {
        (word(m, count)? as usize).min(list.len())
    };
    put(m, count, n as u32)?;
    if data != 0 {
        for (i, &(name, version)) in list[..n].iter().enumerate() {
            let p = data + 260 * i as u64;
            m.write(p, &[0; 260])?;
            m.write(p, name.as_bytes())?;
            put(m, p + 256, version)?;
        }
    }
    Ok(if n < list.len() { 5 } else { 0 })
}
pub(super) fn format(n: u32) -> Vk<Format> {
    use Format::*;
    Ok(match n {
        9 => R8Unorm,
        16 => Rg8Unorm,
        37 => Rgba8Unorm,
        43 => Rgba8Srgb,
        44 => Bgra8Unorm,
        50 => Bgra8Srgb,
        76 => R16Float,
        83 => Rg16Float,
        97 => Rgba16Float,
        98 => R32Uint,
        100 => R32Float,
        103 => Rg32Float,
        106 => Rgb32Float,
        109 => Rgba32Float,
        124 => Depth16Unorm,
        126 => Depth32Float,
        129 => Depth24UnormStencil8,
        130 => Depth32FloatStencil8,
        _ => return Err(Error::Status(-11)),
    })
}
fn format_flags(caps: &Caps, n: u32) -> [u32; 3] {
    let Ok(fmt) = format(n) else { return [0; 3] };
    let flags = caps.format(fmt);
    let mut optimal = 0;
    if !flags.is_empty() {
        optimal = 0xc000
    }
    for (cap, bit) in [
        (F::SAMPLED, 1),
        (F::STORAGE, 2),
        (F::COLOR, 128),
        (F::BLEND, 256),
        (F::DEPTH_STENCIL, 512),
        (F::FILTERED, 4096),
    ] {
        if flags.contains(cap) {
            optimal |= bit;
        }
    }
    [
        0,
        optimal,
        if matches!(n, 37 | 100 | 103 | 106 | 109) {
            64
        } else {
            0
        },
    ]
}

fn properties(c: &Caps, m: &mut SparseMemory, p: u64) -> Vk {
    let l = &c.limits;
    m.write(p, &[0; 824])?;
    put(m, p, [VERSION, 1, 0, 0, 1])?;
    m.write(p + 20, b"Hitode GPU")?;
    let q = p + 296;
    let dim = l.max_image_2d;
    put(
        m,
        q,
        [
            dim,
            dim,
            l.max_image_3d,
            dim,
            l.max_image_layers,
            65536,
            l.max_uniform_buffer_bytes,
            l.max_buffer_size.min(u32::MAX as u64) as u32,
            128,
            4096,
            4000,
        ],
    )?;
    put(m, q + 48, 256u64)?;
    let (u, s, t, b) = (
        l.max_uniform_buffers,
        l.max_samplers,
        l.max_sampled_images,
        l.max_storage_bindings,
    );
    put(
        m,
        q + 64,
        [
            8,
            s,
            u,
            b,
            t,
            b,
            0,
            s + u + b + t,
            s,
            u,
            u,
            b,
            b,
            t,
            b,
            0,
            16,
            16,
            2047,
            2048,
            64,
        ],
    )?;
    put(
        m,
        q + 200,
        [
            l.max_fragment_input_components,
            l.max_color_attachments,
            0,
            l.max_color_attachments + b,
            l.max_workgroup_storage,
            65535,
            65535,
            65535,
            l.max_workgroup_invocations,
            256,
            256,
            64,
            4,
            4,
            4,
            u32::MAX,
            1,
        ],
    )?;
    put(m, q + 268, [l.max_sampler_lod_bias, 16.])?;
    put(m, q + 276, [1, dim, dim])?;
    put(m, q + 288, [-(dim as f32), dim as f32])?;
    put(
        m,
        q + 304,
        [
            64u64,
            16,
            l.uniform_offset_alignment.into(),
            l.storage_offset_alignment.into(),
        ],
    )?;
    put(
        m,
        q + 364,
        [
            dim,
            dim,
            1,
            1,
            1,
            1,
            1,
            l.max_color_attachments,
            1,
            1,
            1,
            1,
            1,
            1,
        ],
    )?;
    if c.features.contains(adv_gpu::Features::TIMESTAMPS) {
        put(m, q + 420, 1u32)?;
        put(m, q + 424, 1f32)?;
    }
    put(m, q + 440, 1u32)?;
    put(m, q + 444, [1f32; 4])?;
    put(m, q + 480, [4u64, 4, 1])
}

pub(super) fn query(c: &Caps, api: Api, m: &mut SparseMemory, a: [u64; 10]) -> Vk<u64> {
    use Api::*;
    let [x, y, z, w, ..] = a;
    let dim = c.limits.max_image_2d;
    match api {
        EnumerateInstanceVersion => put(m, x, VERSION)?,
        EnumerateInstanceLayerProperties => put(m, x, 0u32)?,
        EnumerateDeviceLayerProperties => put(m, y, 0u32)?,
        EnumerateInstanceExtensionProperties => return extensions(m, x, y, z, INSTANCE),
        EnumerateDeviceExtensionProperties => return extensions(m, y, z, w, DEVICE),
        EnumeratePhysicalDevices => return enumerate(m, y, z, &[1u64]),
        GetPhysicalDeviceProperties => properties(c, m, y)?,
        GetPhysicalDeviceProperties2 | GetPhysicalDeviceProperties2KHR => {
            properties(c, m, y + 16)?;
            let mut next = wide(m, y + 8)?;
            while next != 0 {
                match word(m, next)? {
                    50 | 1000168000 => {
                        let at = if word(m, next)? == 50 {
                            next + 96
                        } else {
                            next + 16
                        };
                        put(m, at, 1024u32)?;
                        put(m, at + 8, c.limits.max_buffer_size)?;
                    }
                    54 => put(m, next + 208, c.limits.max_buffer_size)?,
                    1000413001 => put(m, next + 16, c.limits.max_buffer_size)?,
                    _ => {}
                }
                next = wide(m, next + 8)?;
            }
        }
        GetPhysicalDeviceFeatures | GetPhysicalDeviceFeatures2 | GetPhysicalDeviceFeatures2KHR => {
            let mut p = y;
            if api != GetPhysicalDeviceFeatures {
                p += 16;
                let mut next = wide(m, y + 8)?;
                while next != 0 {
                    match word(m, next)? {
                        1000044003 | 1000261000 => put(m, next + 16, 1u32)?,
                        53 => {
                            m.write(next + 16, &[0; 60])?;
                            put(m, next + 64, 1u32)?;
                        }
                        _ => {}
                    }
                    next = wide(m, next + 8)?;
                }
            }
            m.write(p, &[0; 220])?;
            put(m, p + 4, 1u32)?;
            put(m, p + 76, 1u32)?;
        }
        GetPhysicalDeviceQueueFamilyProperties
        | GetPhysicalDeviceQueueFamilyProperties2
        | GetPhysicalDeviceQueueFamilyProperties2KHR => {
            let out = if z == 0 || api == GetPhysicalDeviceQueueFamilyProperties {
                z
            } else {
                z + 16
            };
            let bits = if c.features.contains(adv_gpu::Features::TIMESTAMPS) {
                64
            } else {
                0
            };
            enumerate(m, y, out, &[[7u32, 1, bits, 1, 1, 1]])?;
        }
        GetPhysicalDeviceMemoryProperties
        | GetPhysicalDeviceMemoryProperties2
        | GetPhysicalDeviceMemoryProperties2KHR => {
            let p = if api == GetPhysicalDeviceMemoryProperties {
                y
            } else {
                y + 16
            };
            m.write(p, &[0; 520])?;
            put(m, p, [2u32, 1, 0, 7, 0])?;
            put(m, p + 260, 1u32)?;
            put(m, p + 264, 2u64 << 30)?;
            put(m, p + 272, 1u32)?;
        }
        GetPhysicalDeviceFormatProperties => put(m, z, format_flags(c, y as u32))?,
        GetPhysicalDeviceFormatProperties2 | GetPhysicalDeviceFormatProperties2KHR => {
            put(m, z + 16, format_flags(c, y as u32))?
        }
        GetPhysicalDeviceImageFormatProperties
        | GetPhysicalDeviceImageFormatProperties2
        | GetPhysicalDeviceImageFormatProperties2KHR => {
            let (n, p) = if api == GetPhysicalDeviceImageFormatProperties {
                (y as u32, a[6])
            } else {
                (word(m, y + 16)?, z + 16)
            };
            if format_flags(c, n)[1] == 0 {
                return Err(Error::Status(-11));
            }
            put(
                m,
                p,
                [dim, dim, 1, dim.ilog2() + 1, c.limits.max_image_layers, 1],
            )?;
            put(m, p + 24, c.limits.max_buffer_size)?;
        }
        GetPhysicalDeviceWin32PresentationSupportKHR => return Ok(u64::from(y == 0)),
        GetPhysicalDeviceSurfaceSupportKHR => put(m, w, u32::from(y == 0))?,
        GetPhysicalDeviceSurfaceCapabilitiesKHR => put(
            m,
            z,
            [
                2u32,
                4,
                u32::MAX,
                u32::MAX,
                1,
                1,
                dim,
                dim,
                1,
                1,
                1,
                1,
                0x17,
            ],
        )?,
        GetPhysicalDeviceSurfaceFormatsKHR => {
            return enumerate(m, z, w, &[[44u32, 0], [50, 0], [37, 0], [43, 0]]);
        }
        GetPhysicalDeviceSurfacePresentModesKHR => return enumerate(m, z, w, &[2u32, 0]),
        _ => unreachable!(),
    }
    Ok(0)
}
