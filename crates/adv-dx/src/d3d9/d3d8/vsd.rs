//! Direct3D 8 vertex shader declarations as Direct3D 9 vertex elements.
//! Fixed-function registers become their FVF usages; programmable ones
//! become TEXCOORD inputs the injected DCL instructions name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Declaration {
    pub elements: Vec<[u8; 8]>,
    pub constants: Vec<(u32, [u32; 4])>,
    /// Input register, D3DDECLUSAGE, and usage index.
    pub inputs: Vec<(u32, u8, u8)>,
}

const TOKEN_TYPE: u32 = 0xe000_0000;
const STREAM_NUMBER: u32 = 0x0000_000f;
const DATA_TYPE: u32 = 0x000f_0000;
const REGISTER: u32 = 0x0000_001f;
const STREAM_TESS: u32 = 0x1000_0000;
const SKIP: u32 = 0x1000_0000;
const SKIP_COUNT: u32 = 0x000f_0000;
const CONST_ADDRESS: u32 = 0x0000_007f;
const CONST_COUNT: u32 = 0x1e00_0000;
const MAX_ELEMENTS: usize = 64;
const MAX_CONSTANTS: usize = 128;

pub(super) fn parse(tokens: &[u32], programmable: bool) -> Result<Declaration, &'static str> {
    let mut declaration = Declaration {
        elements: Vec::new(),
        constants: Vec::new(),
        inputs: Vec::new(),
    };
    let mut stream = 0u16;
    let mut offset = 0u16;
    let mut cursor = 0;
    let mut ended = false;

    while cursor < tokens.len() {
        let token = tokens[cursor];
        cursor += 1;
        if token == u32::MAX {
            ended = true;
            break;
        }
        match (token & TOKEN_TYPE) >> 29 {
            0 => {
                if token != 0 {
                    return Err("malformed NOP token");
                }
            }
            1 => {
                if token & !(TOKEN_TYPE | STREAM_NUMBER | STREAM_TESS) != 0 {
                    return Err("malformed STREAM token");
                }
                if token & STREAM_TESS != 0 {
                    return Err("unsupported tessellator stream");
                }
                stream = (token & STREAM_NUMBER) as u16;
                offset = 0;
            }
            2 => {
                if token & SKIP != 0 {
                    let count = ((token & SKIP_COUNT) >> 16) as u16;
                    if count == 0 || token & !(TOKEN_TYPE | SKIP | SKIP_COUNT) != 0 {
                        return Err("malformed SKIP token");
                    }
                    offset = offset
                        .checked_add(count.checked_mul(4).ok_or("vertex offset overflow")?)
                        .ok_or("vertex offset overflow")?;
                    continue;
                }
                let register = (token & REGISTER) as u8;
                let data_type = ((token & DATA_TYPE) >> 16) as u8;
                if token & !(TOKEN_TYPE | DATA_TYPE | REGISTER) != 0 {
                    return Err("malformed register token");
                }
                let (d3d_type, size) = match data_type {
                    0 => (0, 4),
                    1 => (1, 8),
                    2 => (2, 12),
                    3 => (3, 16),
                    4 => (4, 4),
                    5 => (5, 4),
                    6 => (6, 4),
                    7 => (7, 8),
                    _ => return Err("unsupported vertex data type"),
                };
                if register > 16 || stream >= 16 || programmable && register >= 16 {
                    return Err("vertex register or stream out of range");
                }
                let (usage, usage_index) = if programmable {
                    (5, register)
                } else {
                    fixed_function_usage(register, d3d_type)?
                };
                declaration
                    .elements
                    .push(element(stream, offset, d3d_type, usage, usage_index)?);
                if programmable {
                    declaration
                        .inputs
                        .push((u32::from(register), usage, usage_index));
                }
                offset = offset.checked_add(size).ok_or("vertex offset overflow")?;
            }
            3 => return Err("unsupported tessellator token"),
            4 => {
                if token & !(TOKEN_TYPE | CONST_COUNT | CONST_ADDRESS) != 0 {
                    return Err("malformed CONSTMEM token");
                }
                let count = ((token & CONST_COUNT) >> 25) as usize;
                let first = token & CONST_ADDRESS;
                if count == 0
                    || first + count as u32 > 96
                    || declaration.constants.len() + count > MAX_CONSTANTS
                {
                    return Err("invalid CONSTMEM count");
                }
                let end = cursor
                    .checked_add(count.checked_mul(4).ok_or("truncated CONSTMEM token")?)
                    .filter(|&end| end <= tokens.len())
                    .ok_or("truncated CONSTMEM token")?;
                for row in 0..count {
                    let base = cursor + row * 4;
                    declaration.constants.push((
                        first + row as u32,
                        [
                            tokens[base],
                            tokens[base + 1],
                            tokens[base + 2],
                            tokens[base + 3],
                        ],
                    ));
                }
                cursor = end;
            }
            _ => return Err("unsupported vertex declaration token"),
        }
        if declaration.elements.len() > MAX_ELEMENTS {
            return Err("vertex declaration too long");
        }
    }
    if !ended || cursor != tokens.len() {
        return Err("missing or trailing vertex declaration tokens");
    }
    declaration.elements.push([0xff, 0, 0, 0, 17, 0, 0, 0]);
    Ok(declaration)
}

fn element(
    stream: u16,
    offset: u16,
    kind: u8,
    usage: u8,
    index: u8,
) -> Result<[u8; 8], &'static str> {
    if !offset.is_multiple_of(4) {
        return Err("unaligned vertex element");
    }
    let [stream_lo, stream_hi] = stream.to_le_bytes();
    let [offset_lo, offset_hi] = offset.to_le_bytes();
    Ok([
        stream_lo, stream_hi, offset_lo, offset_hi, kind, 0, usage, index,
    ])
}

/// Fixed-function registers map to D3D9 declaration usages, restricted to the
/// element types the D3D9 fixed-function layout can consume. A FLOAT4 position
/// is pre-transformed (`D3DFVF_XYZRHW`), which D3D9 spells POSITIONT. The retail
/// runtime rejects a fixed-function NORMAL that is not FLOAT3 at creation
/// instead of at draw; the remaining types are held to the same contract so a
/// declaration the front cannot render never creates a shader.
fn fixed_function_usage(register: u8, kind: u8) -> Result<(u8, u8), &'static str> {
    match (register, kind) {
        // D3DFVF_XYZ and D3DFVF_XYZRHW.
        (0, 2) => Ok((0, 0)),
        (0, 3) => Ok((9, 0)),
        // D3DFVF_NORMAL.
        (3, 2) => Ok((3, 0)),
        // D3DFVF_DIFFUSE and D3DFVF_SPECULAR.
        (5, 4) => Ok((10, 0)),
        (6, 4) => Ok((10, 1)),
        // D3DFVF_TEX0..TEX7.
        (7..=14, 0..=3) => Ok((5, register - 7)),
        (0, _) => Err("fixed-function position must be FLOAT3 or FLOAT4"),
        (3, _) => Err("fixed-function normal must be FLOAT3"),
        (5 | 6, _) => Err("fixed-function diffuse and specular must be D3DCOLOR"),
        (7..=14, _) => Err("fixed-function texture coordinate must be FLOAT1..FLOAT4"),
        _ => Err("vertex register has no fixed-function layout"),
    }
}

/// `(first register, first row index, row count)` runs of contiguous `CONSTMEM` rows.
///
/// D3D8 applies declaration constants when the shader becomes current, so
/// adjacent rows travel in one constant write.
pub(super) fn constant_runs(constants: &[(u32, [u32; 4])]) -> Vec<(u32, usize, usize)> {
    let mut runs = Vec::new();
    let mut index = 0;
    while index < constants.len() {
        let start = constants[index].0;
        let mut end = index + 1;
        while end < constants.len() && constants[end].0 == start + (end - index) as u32 {
            end += 1;
        }
        runs.push((start, index, end - index));
        index = end;
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_stream_skip_and_legacy_registers() {
        let parsed = parse(
            &[
                0x2000_0000,
                0x4002_0000,
                0x5002_0000,
                0x4002_0003,
                0x2000_0001,
                0x4002_0003,
                0xffff_ffff,
            ],
            false,
        )
        .unwrap();
        assert_eq!(parsed.elements[0], [0, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(parsed.elements[1], [0, 0, 20, 0, 2, 0, 3, 0]);
        assert_eq!(parsed.elements[2], [1, 0, 0, 0, 2, 0, 3, 0]);
        assert_eq!(parsed.elements.last().unwrap()[0..2], [0xff, 0]);
    }

    #[test]
    fn reads_constants_and_records_shader_inputs() {
        let parsed = parse(
            &[
                0x2000_0000,
                0x4000_0001,
                0x2000_0001,
                0x8200_0002,
                0x8000_0000,
                0x3f80_0000,
                0x4000_0000,
                0x4040_0000,
                0xffff_ffff,
            ],
            true,
        )
        .unwrap();
        assert_eq!(
            parsed.constants[0],
            (2, [0x8000_0000, 0x3f80_0000, 0x4000_0000, 0x4040_0000])
        );
        assert_eq!(parsed.inputs, [(1, 5, 1)]);
    }

    #[test]
    // spec: GFX-D3D8-2
    fn groups_adjacent_declaration_constants() {
        let adjacent = [(2u32, [1, 2, 3, 4]), (3, [5, 6, 7, 8]), (7, [9, 9, 9, 9])];
        assert_eq!(constant_runs(&adjacent), vec![(2, 0, 2), (7, 2, 1)]);
        assert_eq!(constant_runs(&[]), Vec::new());
    }

    #[test]
    // spec: GFX-D3D8-2
    fn transformed_positions_use_position_t() {
        let transformed = parse(&[0x2000_0000, 0x4003_0000, u32::MAX], false).unwrap();
        assert_eq!(transformed.elements[0], [0, 0, 0, 0, 3, 0, 9, 0]);
        let untransformed = parse(&[0x2000_0000, 0x4002_0000, u32::MAX], false).unwrap();
        assert_eq!(untransformed.elements[0], [0, 0, 0, 0, 2, 0, 0, 0]);
    }

    #[test]
    // spec: GFX-D3D8-2
    fn rejects_fixed_function_elements_without_a_layout() {
        // The retail runtime rejects these fixed-function declarations at
        // creation (Wine's decl_normal_float2/float4/d3dcolor cases).
        for normal in [0x4001_0003u32, 0x4003_0003, 0x4004_0003] {
            assert_eq!(
                parse(&[0x2000_0000, 0x4002_0000, normal, u32::MAX], false),
                Err("fixed-function normal must be FLOAT3")
            );
        }
        assert_eq!(
            parse(&[0x2000_0000, 0x4001_0000, u32::MAX], false),
            Err("fixed-function position must be FLOAT3 or FLOAT4")
        );
        assert_eq!(
            parse(&[0x2000_0000, 0x4000_0001, u32::MAX], false),
            Err("vertex register has no fixed-function layout")
        );
        // The same elements are legal inputs for a programmable shader.
        assert!(parse(&[0x2000_0000, 0x4001_0001, u32::MAX], true).is_ok());
    }

    #[test]
    // spec: GFX-D3D8-2
    fn rejects_truncated_constants_and_missing_end() {
        assert_eq!(
            parse(&[0x8800_0000, 1], false),
            Err("truncated CONSTMEM token")
        );
        assert_eq!(
            parse(&[0x2000_0000], false),
            Err("missing or trailing vertex declaration tokens")
        );
    }
}
