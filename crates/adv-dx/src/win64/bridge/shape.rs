//! What the memory a parameter points to looks like in each convention.
//!
//! A record without pointers has one layout, so only its size matters. The
//! others are listed field by field. `narrow` is the Win32 layout a front reads
//! and `wide` the one of the 64-bit caller.
use super::super::wide_handle;

/// Part of a record. All but [`Field::Same`] and [`Field::Stored`] take eight
/// aligned bytes in the caller's layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Field {
    /// Bytes that both layouts share.
    Same(u32),
    /// Storage a method maps, an interface it finds, or an address it only passes
    /// on.
    Pointer,
    /// The pixels a surface description names.
    Pixels,
    /// A union of such a pointer and a DWORD, which leaves the high half unset.
    Union,
    Interface,
    /// An interface the guest implements, by its [proxy](super::Proxies).
    Foreign,
    Handle,
    /// A `SIZE_T`, as large as Win32 can express.
    Size,
    /// A 64-bit integer, which the Win32 layout packs.
    Quad,
    /// The name an input description points to.
    Name,
    /// The size of [stored interface data](super::Parameter::StoredSize).
    Stored,
}

impl Field {
    /// Bytes in the narrow and in the wide layout.
    pub fn sizes(self) -> (u32, u32) {
        match self {
            Self::Same(bytes) => (bytes, bytes),
            Self::Stored => (4, 4),
            Self::Quad => (8, 8),
            _ => (4, 8),
        }
    }

    fn aligned(self) -> bool {
        !matches!(self, Self::Same(_) | Self::Stored)
    }
}

/// One element of what a parameter points to.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Shape {
    Bytes(u32),
    Record(&'static [Field]),
    /// Versions of a record that starts with its own size.
    Sized(&'static [&'static [Field]]),
}

/// Where each field lies in either layout.
pub(in crate::win64) fn places(
    fields: &'static [Field],
) -> impl Iterator<Item = (Field, usize, usize)> {
    let (mut narrow, mut wide) = (0, 0u32);
    fields.iter().map(move |&field| {
        if field.aligned() {
            wide = wide.next_multiple_of(8);
        }
        let place = (field, narrow as usize, wide as usize);
        let (a, b) = field.sizes();
        narrow += a;
        wide += b;
        place
    })
}

/// Bytes `fields` take in the narrow and in the wide layout.
pub(in crate::win64) fn sizes(fields: &'static [Field]) -> (u32, u32) {
    let end = places(fields)
        .last()
        .map_or((0, 0), |(field, narrow, wide)| {
            let (a, b) = field.sizes();
            (narrow as u32 + a, wide as u32 + b)
        });
    let align = if fields.iter().any(|field| field.aligned()) {
        8
    } else {
        4
    };
    (end.0, end.1.next_multiple_of(align))
}

pub(in crate::win64) fn dword(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

/// The wide record a guest callback reads, with zeros between its fields and
/// addresses as `pointer` gives them.
pub(in crate::win64) fn record(
    fields: &'static [Field],
    narrow: &[u8],
    pointer: &impl Fn(u32) -> u64,
) -> Vec<u8> {
    let mut wide = vec![0; sizes(fields).1 as usize];
    for (field, from, to) in places(fields) {
        let bytes = &narrow[from..from + field.sizes().0 as usize];
        let value = match field {
            Field::Same(_) | Field::Quad => {
                wide[to..to + bytes.len()].copy_from_slice(bytes);
                continue;
            }
            Field::Pointer | Field::Pixels => pointer(dword(bytes)),
            Field::Handle => wide_handle(dword(bytes)).0,
            _ => dword(bytes).into(),
        };
        wide[to..to + 8].copy_from_slice(&value.to_le_bytes());
    }
    wide
}

/// A size no smaller than the caller's, unless Win32 cannot express it.
pub(in crate::win64) fn size(wide: u64) -> u32 {
    u32::try_from(wide).unwrap_or(u32::MAX)
}

use Field::{Handle, Interface as Key, Name, Pixels, Pointer, Quad, Same, Size, Union};

/// `DDSURFACEDESC2` and the `DDSURFACEDESC` of the older interfaces.
pub(super) const SURFACE_DESCRIPTIONS: &[&[Field]] =
    &[&[Same(36), Pixels, Same(84)], &[Same(36), Pixels, Same(68)]];
/// `DDBLTFX`, whose Z, alpha and pattern surfaces share space with constants.
const BLIT_EFFECTS: &[&[Field]] = &[&[
    Same(40),
    Union,
    Same(4),
    Union,
    Same(16),
    Union,
    Same(4),
    Union,
    Union,
    Same(16),
]];
const ADAPTER: [Field; 4] = [Same(272), Size, Size, Size];

/// Records whose layouts differ.
const RECORDS: &[(&str, Shape)] = &[
    ("HANDLE", Shape::Record(&[Handle])),
    ("HWND", Shape::Record(&[Handle])),
    ("HDC", Shape::Record(&[Handle])),
    ("usize", Shape::Record(&[Size])),
    (
        "SECURITY_ATTRIBUTES",
        Shape::Sized(&[&[Same(4), Pointer, Same(4)]]),
    ),
    (
        "D3DPRESENT_PARAMETERS",
        Shape::Record(&[Same(28), Handle, Same(24)]),
    ),
    (
        "D3DDEVICE_CREATION_PARAMETERS",
        Shape::Record(&[Same(8), Handle, Same(4)]),
    ),
    ("D3DLOCKED_RECT", Shape::Record(&[Same(4), Pointer])),
    ("D3DPRESENTSTATS", Shape::Record(&[Same(12), Quad, Quad])),
    ("D3D10_INPUT_ELEMENT_DESC", Shape::Record(&[Name, Same(24)])),
    (
        "D3D10_SO_DECLARATION_ENTRY",
        Shape::Record(&[Name, Same(8)]),
    ),
    ("D3D10_MAPPED_TEXTURE2D", Shape::Record(&[Pointer, Same(4)])),
    ("D3D10_MAPPED_TEXTURE3D", Shape::Record(&[Pointer, Same(8)])),
    (
        "D3D11_MAPPED_SUBRESOURCE",
        Shape::Record(&[Pointer, Same(8)]),
    ),
    ("DXGI_MAPPED_RECT", Shape::Record(&[Same(4), Pointer])),
    ("DXGI_SHARED_RESOURCE", Shape::Record(&[Handle])),
    ("DXGI_OUTPUT_DESC", Shape::Record(&[Same(88), Handle])),
    (
        "DXGI_OUTPUT_DESC1",
        Shape::Record(&[Same(88), Handle, Same(52)]),
    ),
    (
        "DXGI_ADAPTER_DESC",
        Shape::Record(&[ADAPTER[0], Size, Size, Size, Same(8)]),
    ),
    (
        "DXGI_ADAPTER_DESC1",
        Shape::Record(&[ADAPTER[0], Size, Size, Size, Same(12)]),
    ),
    (
        "DXGI_ADAPTER_DESC2",
        Shape::Record(&[ADAPTER[0], Size, Size, Size, Same(20)]),
    ),
    (
        "DXGI_ADAPTER_DESC3",
        Shape::Record(&[ADAPTER[0], Size, Size, Size, Same(20)]),
    ),
    ("DDSURFACEDESC2", Shape::Sized(SURFACE_DESCRIPTIONS)),
    ("DDBLTFX", Shape::Sized(BLIT_EFFECTS)),
    ("DSEFFECTDESC", Shape::Sized(&[&[Same(24), Size, Size]])),
];

/// Records and scalars both layouts share, by size.
const SHARED: &[(&str, u32)] = &[
    ("BOOL", 4),
    ("DWORD", 4),
    ("f32", 4),
    ("i32", 4),
    ("i64", 8),
    ("u32", 4),
    ("Guid", 16),
    ("LUID", 8),
    ("POINT", 8),
    ("RECT", 16),
    ("SIZE", 8),
    ("PALETTEENTRY", 4),
    ("D3D_FEATURE_LEVEL", 4),
    ("D3D_PRIMITIVE_TOPOLOGY", 4),
    ("D3DADAPTER_IDENTIFIER9", 1100),
    ("D3DCAPS9", 304),
    ("D3DCLIPSTATUS9", 8),
    ("D3DDISPLAYMODE", 16),
    ("D3DDISPLAYMODEEX", 24),
    ("D3DDISPLAYMODEFILTER", 12),
    ("D3DDISPLAYROTATION", 4),
    ("D3DGAMMARAMP", 1536),
    ("D3DINDEXBUFFER_DESC", 20),
    ("D3DLIGHT9", 104),
    ("D3DMATERIAL9", 68),
    ("D3DMATRIX", 64),
    ("D3DRASTER_STATUS", 8),
    ("D3DRECT", 16),
    ("D3DRECTPATCH_INFO", 28),
    ("D3DSURFACE_DESC", 32),
    ("D3DTRIPATCH_INFO", 16),
    ("D3DVECTOR", 12),
    ("D3DVERTEXBUFFER_DESC", 24),
    ("D3DVERTEXELEMENT9", 8),
    ("D3DVIEWPORT9", 24),
    ("D3D10_BLEND_DESC", 68),
    ("D3D10_BLEND_DESC1", 264),
    ("D3D10_BOX", 24),
    ("D3D10_BUFFER_DESC", 20),
    ("D3D10_COUNTER_DESC", 8),
    ("D3D10_COUNTER_INFO", 12),
    ("D3D10_COUNTER_TYPE", 4),
    ("D3D10_DEPTH_STENCIL_DESC", 52),
    ("D3D10_DEPTH_STENCIL_VIEW_DESC", 20),
    ("D3D10_QUERY_DESC", 8),
    ("D3D10_RASTERIZER_DESC", 40),
    ("D3D10_RENDER_TARGET_VIEW_DESC", 20),
    ("D3D10_RESOURCE_DIMENSION", 4),
    ("D3D10_SAMPLER_DESC", 52),
    ("D3D10_SHADER_RESOURCE_VIEW_DESC", 24),
    ("D3D10_SHADER_RESOURCE_VIEW_DESC1", 24),
    ("D3D10_TEXTURE1D_DESC", 32),
    ("D3D10_TEXTURE2D_DESC", 44),
    ("D3D10_TEXTURE3D_DESC", 36),
    ("D3D10_VIEWPORT", 24),
    ("D3D11_BLEND_DESC", 264),
    ("D3D11_BLEND_DESC1", 328),
    ("D3D11_BOX", 24),
    ("D3D11_BUFFER_DESC", 24),
    ("D3D11_CLASS_INSTANCE_DESC", 32),
    ("D3D11_DEPTH_STENCIL_DESC", 52),
    ("D3D11_DEPTH_STENCIL_VIEW_DESC", 24),
    ("D3D11_PACKED_MIP_DESC", 12),
    ("D3D11_QUERY_DESC", 8),
    ("D3D11_RASTERIZER_DESC", 40),
    ("D3D11_RASTERIZER_DESC1", 44),
    ("D3D11_RENDER_TARGET_VIEW_DESC", 20),
    ("D3D11_RESOURCE_DIMENSION", 4),
    ("D3D11_SAMPLER_DESC", 52),
    ("D3D11_SHADER_RESOURCE_VIEW_DESC", 24),
    ("D3D11_SUBRESOURCE_TILING", 12),
    ("D3D11_TEXTURE1D_DESC", 32),
    ("D3D11_TEXTURE2D_DESC", 44),
    ("D3D11_TEXTURE3D_DESC", 36),
    ("D3D11_TILED_RESOURCE_COORDINATE", 16),
    ("D3D11_TILE_REGION_SIZE", 16),
    ("D3D11_TILE_SHAPE", 12),
    ("D3D11_UNORDERED_ACCESS_VIEW_DESC", 20),
    ("D3D11_VIEWPORT", 24),
    ("DDCOLORKEY", 8),
    ("DDDEVICEIDENTIFIER2", 1068),
    ("DDPIXELFORMAT", 32),
    ("DS3DBUFFER", 64),
    ("DS3DLISTENER", 64),
    ("DSCCAPS", 16),
    ("DXGI_FORMAT", 4),
    ("DXGI_FRAME_STATISTICS", 32),
    ("DXGI_GAMMA_CONTROL", 12324),
    ("DXGI_GAMMA_CONTROL_CAPABILITIES", 4116),
    ("DXGI_MODE_DESC", 28),
    ("DXGI_MODE_DESC1", 32),
    ("DXGI_OUTDUPL_DESC", 36),
    ("DXGI_OUTDUPL_FRAME_INFO", 48),
    ("DXGI_OUTDUPL_MOVE_RECT", 24),
    ("DXGI_OUTDUPL_POINTER_SHAPE_INFO", 24),
    ("DXGI_QUERY_VIDEO_MEMORY_INFO", 32),
    ("DXGI_RESIDENCY", 4),
    ("DXGI_RESOURCE_PRIORITY", 4),
    ("DXGI_SURFACE_DESC", 20),
    ("DXGI_USAGE", 4),
];

/// Records of varying length that both layouts share, by the unit in which a
/// front's rules count them.
const VARYING: &[(&str, u32)] = &[("DDCAPS_DX7", 1), ("DDSCAPS2", 4), ("RGNDATA", 1)];

/// Whether a type without its namespace and pointer stars is an interface.
pub(in crate::win64) fn is_interface(name: &str) -> bool {
    let mut letters = name.bytes();
    letters.next() == Some(b'I')
        && letters
            .next()
            .is_some_and(|letter| letter.is_ascii_uppercase())
}

/// The record a parameter of type `name*` points to.
pub(in crate::win64) fn named(name: &str) -> Option<Shape> {
    if is_interface(name) {
        return Some(Shape::Record(&[Key]));
    }
    if let Some((_, shape)) = RECORDS.iter().find(|(known, _)| *known == name) {
        return Some(*shape);
    }
    let shared = SHARED
        .iter()
        .chain(VARYING)
        .find(|(known, _)| *known == name);
    shared.map(|&(_, bytes)| Shape::Bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The generated Win32 sizes also describe the caller's shared records.
    #[test]
    fn records_have_their_documented_sizes() {
        let layouts = include_str!("../../../../../data/abi/gfx-layout.tsv");
        let documented = |name: &str| {
            layouts.lines().find_map(|line| {
                let mut columns = line.split('\t');
                (columns.next() == Some(name) && columns.next() == Some("size"))
                    .then(|| columns.next().unwrap().parse::<u32>().unwrap())
            })
        };
        let mut checked = 0;
        for &(name, bytes) in SHARED {
            if let Some(size) = documented(name) {
                assert_eq!(bytes, size, "{name}");
                checked += 1;
            }
        }
        for &(name, shape) in RECORDS {
            if let (Shape::Record(fields), Some(size)) = (shape, documented(name)) {
                assert_eq!(sizes(fields).0, size, "{name}");
                checked += 1;
            }
        }
        assert!(checked > 60, "{checked}");
    }

    #[test]
    fn records_with_pointers_grow_as_the_sdk_lays_them_out() {
        let wide = |name| match named(name).unwrap() {
            Shape::Bytes(_) => unreachable!(),
            Shape::Record(fields) => vec![sizes(fields)],
            Shape::Sized(versions) => versions.iter().map(|fields| sizes(fields)).collect(),
        };
        for (name, expected) in [
            ("D3DPRESENT_PARAMETERS", &[(56u32, 64u32)] as &[_]),
            ("D3DDEVICE_CREATION_PARAMETERS", &[(16, 24)]),
            ("D3DLOCKED_RECT", &[(8, 16)]),
            ("D3DPRESENTSTATS", &[(28, 32)]),
            ("D3D11_MAPPED_SUBRESOURCE", &[(12, 16)]),
            ("DXGI_OUTPUT_DESC", &[(92, 96)]),
            ("DXGI_OUTPUT_DESC1", &[(144, 152)]),
            ("DXGI_ADAPTER_DESC", &[(292, 304)]),
            ("DXGI_ADAPTER_DESC1", &[(296, 312)]),
            ("DXGI_ADAPTER_DESC2", &[(304, 320)]),
            ("DDSURFACEDESC2", &[(124, 136), (108, 120)]),
            ("DDBLTFX", &[(100, 128)]),
            ("SECURITY_ATTRIBUTES", &[(12, 24)]),
            ("DSEFFECTDESC", &[(32, 40)]),
        ] {
            assert_eq!(wide(name), expected, "{name}");
        }
    }
}
