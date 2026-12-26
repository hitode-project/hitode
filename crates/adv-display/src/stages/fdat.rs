//! Offline tiled `FDAT` (`IllustrationJaNai V3`, Fast Dual Aggregation Transformer)
//! static cover super-resolution running natively on `adv-gpu` (Metal and Vulkan)
//! with pure-Rust `.safetensors` weight loading.
//!
//! Uses FP16 packed storage + 8×8 hardware cooperative matrices (`simdgroup_half8x8`
//! on Apple Silicon / `VK_KHR_cooperative_matrix` on Vulkan) whenever supported,
//! with an automatic FP32 compute fallback on older GPUs.

use super::bindings;
use adv_gpu::encode::{Bind, ComputePassDesc};
use adv_gpu::pipeline::{ComputePipelineDesc, PipelineCache};
use adv_gpu::queue::DeviceOptions;
use adv_gpu::resource::{BufferDesc, BufferUsage, Memory};
use adv_gpu::shader::{ShaderDesc, Source, Stage};
use adv_gpu::{Buffer, ComputePipeline, Device, Features, Queue};
use std::collections::HashMap;
use std::time::Duration;

/// Metadata for an on-demand `IllustrationJaNai V3` `FDAT_M` weight file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FdatModelSpec {
    /// Stable filename stored inside the launcher's `models/` cache directory.
    pub filename: &'static str,
    /// Official GitHub release archive URL containing the `.safetensors` entry.
    pub zip_url: &'static str,
    /// Inclusive start byte of the raw deflate payload inside `zip_url`.
    pub deflate_start: u64,
    /// Inclusive end byte of the raw deflate payload inside `zip_url`.
    pub deflate_end: u64,
    /// Expected byte length of the decompressed `.safetensors` file.
    pub uncompressed_bytes: u64,
    /// Expected SHA-256 hex digest of the decompressed `.safetensors` file.
    pub sha256: &'static str,
}

/// `IllustrationJaNai V3denoise` (`2x FDAT_M unshuffle`): cleans JPEG/WebP compression
/// and halftone artifacts while reconstructing crisp visual novel line art.
pub const ILLUSTRATION_JANAI_V3_DENOISE: FdatModelSpec = FdatModelSpec {
    filename: "2x_IllustrationJaNai_V3denoise_FDAT_M_unshuffle_30k_fp16.safetensors",
    zip_url: "https://github.com/the-database/MangaJaNai/releases/download/3.0.0/IllustrationJaNai_V3denoise.zip",
    deflate_start: 98,
    deflate_end: 15_052_272,
    uncompressed_bytes: 16_198_963,
    sha256: "960c9555f62fb19113e8d808bde5a54b64181b1db417bca1bbda26516e48f108",
};

/// `IllustrationJaNai V3detail` (`2x FDAT_M unshuffle`): preserves fine painterly
/// texture and grain on cleaner digital illustrations without aggressive smoothing.
pub const ILLUSTRATION_JANAI_V3_DETAIL: FdatModelSpec = FdatModelSpec {
    filename: "2x_IllustrationJaNai_V3detail_FDAT_M_unshuffle_40k_fp16.safetensors",
    zip_url: "https://github.com/the-database/MangaJaNai/releases/download/3.0.0/IllustrationJaNai_V3detail.zip",
    deflate_start: 97,
    deflate_end: 15_053_076,
    uncompressed_bytes: 16_198_963,
    sha256: "8ff2ba0b970e6939f3711077f5260fcded16b8388a939a27f153c687ff5da3e0",
};

/// `IllustrationJaNai V3denoise` (`4x FDAT_M`): native 4× upscale for smaller covers
/// where 2× would still fall short of 1080p/1440p.
pub const ILLUSTRATION_JANAI_V3_DENOISE_4X: FdatModelSpec = FdatModelSpec {
    filename: "4x_IllustrationJaNai_V3denoise_FDAT_M_47k_fp16.safetensors",
    zip_url: "https://github.com/the-database/MangaJaNai/releases/download/3.0.0/IllustrationJaNai_V3denoise.zip",
    deflate_start: 65_806_331,
    deflate_end: 80_808_895,
    uncompressed_bytes: 16_160_075,
    sha256: "a15dfc813b1f1138ca3da06c6cbf530dd1acbff0ba0d4eb97b5c021f3facbf6c",
};

/// `IllustrationJaNai V3detail` (`4x FDAT_M`): native 4× detail-preserving upscale
/// for smaller covers where 2× would still fall short of 1080p/1440p.
pub const ILLUSTRATION_JANAI_V3_DETAIL_4X: FdatModelSpec = FdatModelSpec {
    filename: "4x_IllustrationJaNai_V3detail_FDAT_M_40k_fp16.safetensors",
    zip_url: "https://github.com/the-database/MangaJaNai/releases/download/3.0.0/IllustrationJaNai_V3detail.zip",
    deflate_start: 65_805_349,
    deflate_end: 80_808_063,
    uncompressed_bytes: 16_160_075,
    sha256: "87badd2462ec4fe9a4d6a1e971d27cabb17540961ac588a534a7f6e0b9e135cd",
};

const NUM_GROUPS: usize = 4;
const BLOCKS_PER_GROUP: usize = 6;
const DIM: u32 = 120;
const FFN_MID: u32 = 240;
const AIM_MID: u32 = 15;
const NUM_HEADS: u32 = 4;
const HEAD_DIM: u32 = DIM / NUM_HEADS; // 30
const WINDOW_SIZE: u32 = 8;

const BLEND_IN_F32: u32 = 8;
const PAD_IN_F32: u32 = 16;
// A 720p input fits in four reflected tiles with an eight-pixel blend.
// 248² × 4 × 120 FP32 values keeps the largest allocation under 128 MiB.
const LARGE_FP32_PIXELS: u32 = 248 * 248;
const LARGE_FP32_PAD: u32 = 4;

// FP32 fallback scratch budget, measured in latent pixels, not input pixels.
const MAX_LATENT_F32: u32 = 152;
const MAX_LATENT_PX_F32: u32 = MAX_LATENT_F32 * MAX_LATENT_F32;

// FP16 cooperative-matrix adaptive rectangular tile pixel budget.
// Fits up to ~1000x520 (2x) in 1 single tile and 801x560 (4x) in 4 tiles.
const MAX_LATENT_PX_MAT_DESKTOP: u32 = 135_168;
const MAX_LATENT_PX_MAT_COMPACT: u32 = 43_264;
const SPLIT_N: u32 = 32;
const MIN_MATRIX_WORKGROUP_STORAGE: u32 = 16_384;
const DESKTOP_UP0_BUFFER_BYTES: u64 = (MAX_LATENT_PX_MAT_DESKTOP as u64) * 4 * (DIM as u64 / 2) * 4;

fn matrix_shader_desc() -> ShaderDesc<'static> {
    ShaderDesc {
        label: "fdat_matrix",
        identity: include!(concat!(env!("OUT_DIR"), "/fdat_matrix.identity.rs")),
        source: Source::Precompiled {
            spirv: &include!(concat!(env!("OUT_DIR"), "/fdat_matrix.spv.rs")),
            metal: include_bytes!(concat!(env!("OUT_DIR"), "/fdat_matrix.msl")),
            entries: &include!(concat!(env!("OUT_DIR"), "/fdat_matrix.entries.rs")),
        },
    }
}

/// Hardware eligibility before the launcher's per-cover resource checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fdat4x {
    Disabled,
    Measure2x,
    Ready,
}

// Apple GPU families overlap between iPhone and iPad. Only enable the
// iPad path for an identifiable M-series Metal device, not an A-series peer.
fn ipad_4x(adapter: &str) -> Fdat4x {
    let Some(model) = adapter.strip_prefix("Apple M") else {
        return Fdat4x::Disabled;
    };
    match model
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<u32>().ok())
    {
        Some(1 | 2) => Fdat4x::Measure2x,
        Some(3..) => Fdat4x::Ready,
        _ => Fdat4x::Disabled,
    }
}

fn platform_4x(adapter: &str) -> Fdat4x {
    if cfg!(target_os = "android") {
        Fdat4x::Disabled
    } else if cfg!(target_os = "ios") {
        ipad_4x(adapter)
    } else {
        Fdat4x::Ready
    }
}

/// Validate the same FP16 operations and largest scratch buffer used at runtime.
pub fn caps_support_fast_4x(caps: &adv_gpu::Caps) -> bool {
    let req = Features::MATRIX_F16_8X8 | Features::SHADER_F16 | Features::SUBGROUP;
    platform_4x(&caps.adapter) != Fdat4x::Disabled
        && caps.features.contains(req)
        && caps.limits.max_workgroup_storage >= MIN_MATRIX_WORKGROUP_STORAGE
        && caps.limits.max_buffer_size
            >= if cfg!(target_os = "ios") {
                u64::from(MAX_LATENT_PX_MAT_COMPACT) * 4 * u64::from(DIM / 2) * 4
            } else {
                DESKTOP_UP0_BUFFER_BYTES
            }
}

/// Check hardware support and shader compilation before downloading a 4× model.
pub fn probe_4x() -> Fdat4x {
    if cfg!(target_os = "android") {
        return Fdat4x::Disabled;
    }
    let Ok((device, _queue)) = Device::open(&DeviceOptions::default()) else {
        return Fdat4x::Disabled;
    };
    if !caps_support_fast_4x(device.caps()) || device.create_shader(matrix_shader_desc()).is_err() {
        return Fdat4x::Disabled;
    }
    platform_4x(&device.caps().adapter)
}

const PARAM_STRIDE: u64 = 256;
const MAX_PASSES: usize = 384;

const FLAG_BIAS: u32 = 1;
const FLAG_GELU: u32 = 2;
const FLAG_RESIDUAL: u32 = 4;
const FLAG_OUT_LN: u32 = 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    w: u32,
    h: u32,
    in_ch: u32,
    out_ch: u32,
    p0: u32,
    p1: u32,
    w_off: u32,
    b_off: u32,
    c_off: u32,
    flags: u32,
    _pad0: u32,
    _pad1: u32,
}

#[derive(Clone, Copy)]
struct LayerOff {
    w: u32,
    b: u32,
}

#[derive(Clone, Copy)]
enum AttnKind {
    Spatial { bias: u32 },
    Channel { temp: u32 },
}

#[derive(Clone, Copy)]
struct BlockOff {
    n1: LayerOff,
    qkv: u32,
    attn: AttnKind,
    proj: LayerOff,
    conv: u32,
    cg1: u32,
    cg3: u32,
    sg: u32,
    n2: LayerOff,
    fc1: u32,
    smix: u32,
    fc2: u32,
}

struct GroupOff {
    blocks: [BlockOff; BLOCKS_PER_GROUP],
    conv: u32,
}

struct ModelOff {
    scale: u32,
    conv_first: LayerOff,
    groups: [GroupOff; NUM_GROUPS],
    conv_after: u32,
    up0: LayerOff,
    up2: LayerOff,
    up3: LayerOff,
}

struct PackedWeights {
    words: Vec<u32>,
    off: ModelOff,
}

#[derive(serde::Deserialize)]
struct TensorHeader {
    dtype: String,
    shape: Vec<usize>,
    data_offsets: [usize; 2],
}

struct SafetensorsReader<'a> {
    tensors: HashMap<String, TensorHeader>,
    blob: &'a [u8],
}

impl<'a> SafetensorsReader<'a> {
    fn parse(bytes: &'a [u8]) -> Result<Self, String> {
        if bytes.len() < 8 {
            return Err("safetensors file too short".into());
        }
        let hdr_len = u64::from_le_bytes(bytes[0..8].try_into().unwrap()) as usize;
        let data_start = 8usize
            .checked_add(hdr_len)
            .ok_or("safetensors header length overflow")?;
        if data_start > bytes.len() {
            return Err("safetensors header exceeds file length".into());
        }
        let raw_hdr: HashMap<String, serde_json::Value> =
            serde_json::from_slice(&bytes[8..data_start])
                .map_err(|e| format!("invalid safetensors header JSON: {e}"))?;
        let mut tensors: HashMap<String, TensorHeader> = HashMap::with_capacity(raw_hdr.len());
        for (name, val) in raw_hdr {
            if name == "__metadata__" {
                continue;
            }
            let th: TensorHeader = serde_json::from_value(val)
                .map_err(|e| format!("invalid tensor header for {name}: {e}"))?;
            tensors.insert(name, th);
        }
        Ok(Self {
            tensors,
            blob: &bytes[data_start..],
        })
    }

    fn contains(&self, name: &str) -> bool {
        self.tensors.contains_key(name)
    }

    fn read_f32(&self, name: &str, expected: &[usize]) -> Result<Vec<f32>, String> {
        let th = self
            .tensors
            .get(name)
            .ok_or_else(|| format!("missing tensor {name}"))?;
        if th.shape != expected {
            return Err(format!(
                "tensor {name} shape {:?} != expected {expected:?}",
                th.shape
            ));
        }
        let [s, e] = th.data_offsets;
        if e > self.blob.len() || s > e {
            return Err(format!("tensor {name} data_offsets out of bounds"));
        }
        let slice = &self.blob[s..e];
        let count: usize = expected.iter().product();
        match th.dtype.as_str() {
            "F32" => {
                if slice.len() != count * 4 {
                    return Err(format!("tensor {name} F32 byte length mismatch"));
                }
                let mut out = Vec::with_capacity(count);
                for &chunk in slice.as_chunks::<4>().0 {
                    out.push(f32::from_le_bytes(chunk));
                }
                Ok(out)
            }
            "F16" => {
                if slice.len() != count * 2 {
                    return Err(format!("tensor {name} F16 byte length mismatch"));
                }
                let mut out = Vec::with_capacity(count);
                for &chunk in slice.as_chunks::<2>().0 {
                    out.push(f16_to_f32(u16::from_le_bytes(chunk)));
                }
                Ok(out)
            }
            "BF16" => {
                if slice.len() != count * 2 {
                    return Err(format!("tensor {name} BF16 byte length mismatch"));
                }
                let mut out = Vec::with_capacity(count);
                for &chunk in slice.as_chunks::<2>().0 {
                    let bits = u32::from(u16::from_le_bytes(chunk)) << 16;
                    out.push(f32::from_bits(bits));
                }
                Ok(out)
            }
            other => Err(format!("unsupported dtype {other} for {name}")),
        }
    }
}

// The FP32 kernels accumulate four adjacent output channels per invocation.
// Transpose the checkpoint once on upload. RGB heads have a zero fourth lane.
fn push_dense_f32(
    words: &mut Vec<u32>,
    taps: usize,
    ic: usize,
    oc: usize,
    weight: impl Fn(usize, usize, usize) -> f32,
) -> u32 {
    let offset = words.len().next_multiple_of(4);
    let stride = oc.next_multiple_of(4);
    words.resize(offset + taps * ic * stride, 0);
    for tap in 0..taps {
        for i in 0..ic {
            let row = offset + (tap * ic + i) * stride;
            for o in 0..oc {
                words[row + o] = weight(tap, i, o).to_bits();
            }
        }
    }
    offset as u32
}

impl PackedWeights {
    fn from_safetensors_f32(reader: &SafetensorsReader<'_>) -> Result<Self, String> {
        let mut words: Vec<u32> = Vec::with_capacity(4_200_000);
        let push_raw = |words: &mut Vec<u32>, vals: &[f32]| -> u32 {
            let off = words.len() as u32;
            words.extend(vals.iter().map(|v| v.to_bits()));
            off
        };
        let push_depthwise = |words: &mut Vec<u32>, name: &str, ch: usize| -> Result<u32, String> {
            let raw = reader.read_f32(name, &[ch, 1, 3, 3])?;
            Ok(push_dense_f32(words, 9, 1, ch, |k, _, o| raw[o * 9 + k]))
        };
        let push_linear =
            |words: &mut Vec<u32>, name: &str, oc: usize, ic: usize| -> Result<u32, String> {
                let raw = reader.read_f32(name, &[oc, ic])?;
                Ok(push_dense_f32(words, 1, ic, oc, |_, i, o| raw[o * ic + i]))
            };
        let push_conv3x3 =
            |words: &mut Vec<u32>, name: &str, oc: usize, ic: usize| -> Result<u32, String> {
                let raw = reader.read_f32(name, &[oc, ic, 3, 3])?;
                Ok(push_dense_f32(words, 9, ic, oc, |k, i, o| {
                    raw[(o * ic + i) * 9 + k]
                }))
            };
        let push_deconv4x4 =
            |words: &mut Vec<u32>, name: &str, ic: usize, oc: usize| -> Result<u32, String> {
                let raw = reader.read_f32(name, &[ic, oc, 4, 4])?;
                Ok(push_dense_f32(words, 16, ic, oc, |k, i, o| {
                    raw[(i * oc + o) * 16 + k]
                }))
            };

        let dim = DIM as usize;
        let ffn_mid = FFN_MID as usize;
        let aim_mid = AIM_MID as usize;
        let nh = NUM_HEADS as usize;
        let ws2 = (WINDOW_SIZE * WINDOW_SIZE) as usize;

        let (scale, conv_first) = if reader.contains("conv_first.1.weight") {
            (
                2u32,
                LayerOff {
                    w: push_conv3x3(&mut words, "conv_first.1.weight", dim, 12)?,
                    b: push_raw(&mut words, &reader.read_f32("conv_first.1.bias", &[dim])?),
                },
            )
        } else {
            (
                4u32,
                LayerOff {
                    w: push_conv3x3(&mut words, "conv_first.weight", dim, 3)?,
                    b: push_raw(&mut words, &reader.read_f32("conv_first.bias", &[dim])?),
                },
            )
        };

        let mut groups_vec = Vec::with_capacity(NUM_GROUPS);
        for g in 0..NUM_GROUPS {
            let mut blocks_vec = Vec::with_capacity(BLOCKS_PER_GROUP);
            for b in 0..BLOCKS_PER_GROUP {
                let pfx = format!("groups.{g}.blocks.{b}");
                let n1 = LayerOff {
                    w: push_raw(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.n1.weight"), &[dim])?,
                    ),
                    b: push_raw(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.n1.bias"), &[dim])?,
                    ),
                };
                let qkv = push_linear(&mut words, &format!("{pfx}.attn.qkv.weight"), dim * 3, dim)?;
                let attn = if b % 2 == 0 {
                    AttnKind::Spatial {
                        bias: push_raw(
                            &mut words,
                            &reader.read_f32(&format!("{pfx}.attn.bias"), &[nh, ws2, ws2])?,
                        ),
                    }
                } else {
                    AttnKind::Channel {
                        temp: push_raw(
                            &mut words,
                            &reader.read_f32(&format!("{pfx}.attn.temp"), &[nh, 1, 1])?,
                        ),
                    }
                };
                let proj = LayerOff {
                    w: push_linear(&mut words, &format!("{pfx}.attn.proj.weight"), dim, dim)?,
                    b: push_raw(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.attn.proj.bias"), &[dim])?,
                    ),
                };
                let conv = push_depthwise(&mut words, &format!("{pfx}.conv.0.weight"), dim)?;
                let cg1 = push_raw(
                    &mut words,
                    &reader.read_f32(&format!("{pfx}.inter.cg.1.weight"), &[aim_mid, dim, 1, 1])?,
                );
                let cg3 = push_raw(
                    &mut words,
                    &reader.read_f32(&format!("{pfx}.inter.cg.3.weight"), &[dim, aim_mid, 1, 1])?,
                );
                let sg = push_raw(
                    &mut words,
                    &reader.read_f32(&format!("{pfx}.inter.sg.0.weight"), &[1, dim, 1, 1])?,
                );
                let n2 = LayerOff {
                    w: push_raw(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.n2.weight"), &[dim])?,
                    ),
                    b: push_raw(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.n2.bias"), &[dim])?,
                    ),
                };
                let fc1 = push_linear(&mut words, &format!("{pfx}.ffn.fc1.weight"), ffn_mid, dim)?;
                let smix = push_depthwise(&mut words, &format!("{pfx}.ffn.smix.weight"), ffn_mid)?;
                let fc2 = push_linear(&mut words, &format!("{pfx}.ffn.fc2.weight"), dim, ffn_mid)?;
                blocks_vec.push(BlockOff {
                    n1,
                    qkv,
                    attn,
                    proj,
                    conv,
                    cg1,
                    cg3,
                    sg,
                    n2,
                    fc1,
                    smix,
                    fc2,
                });
            }
            let conv = push_conv3x3(&mut words, &format!("groups.{g}.conv.weight"), dim, dim)?;
            groups_vec.push(GroupOff {
                blocks: blocks_vec.try_into().ok().unwrap(),
                conv,
            });
        }

        let conv_after = push_conv3x3(&mut words, "conv_after.weight", dim, dim)?;
        let up0 = LayerOff {
            w: push_deconv4x4(&mut words, "upsampler.0.weight", dim, dim)?,
            b: push_raw(&mut words, &reader.read_f32("upsampler.0.bias", &[dim])?),
        };
        let up2 = LayerOff {
            w: push_deconv4x4(&mut words, "upsampler.2.weight", dim, 3)?,
            b: push_raw(&mut words, &reader.read_f32("upsampler.2.bias", &[3])?),
        };
        let up3 = LayerOff {
            w: push_conv3x3(&mut words, "upsampler.3.weight", 3, 3)?,
            b: push_raw(&mut words, &reader.read_f32("upsampler.3.bias", &[3])?),
        };

        words.resize(words.len().next_multiple_of(4), 0);
        Ok(Self {
            words,
            off: ModelOff {
                scale,
                conv_first,
                groups: groups_vec.try_into().ok().unwrap(),
                conv_after,
                up0,
                up2,
                up3,
            },
        })
    }

    fn from_safetensors_matrix(reader: &SafetensorsReader<'_>) -> Result<Self, String> {
        let mut words: Vec<u32> = Vec::with_capacity(2_400_000);

        let align4 = |words: &mut Vec<u32>| -> u32 {
            while !words.len().is_multiple_of(4) {
                words.push(0);
            }
            (words.len() / 4) as u32
        };
        let push_f32_bits = |words: &mut Vec<u32>, vals: &[f32]| -> u32 {
            let off = align4(words);
            words.extend(vals.iter().map(|v| v.to_bits()));
            align4(words);
            off
        };
        let push_f16_padded = |words: &mut Vec<u32>, vals: &[f32], pad_len: usize| -> u32 {
            debug_assert!(pad_len.is_multiple_of(8));
            let off = align4(words);
            for i in (0..pad_len).step_by(2) {
                let a = vals.get(i).copied().unwrap_or(0.0);
                let b = vals.get(i + 1).copied().unwrap_or(0.0);
                words.push(pack_f16_pair(a, b));
            }
            align4(words);
            off
        };
        // Linear [N, K] -> [K, N] packed f16 pairs (N multiple of 8).
        let push_linear =
            |words: &mut Vec<u32>, name: &str, oc: usize, ic: usize| -> Result<u32, String> {
                debug_assert!(oc.is_multiple_of(8));
                let raw = reader.read_f32(name, &[oc, ic])?;
                let off = align4(words);
                let n2 = oc / 2;
                words.reserve(ic * n2);
                for k in 0..ic {
                    for o2 in 0..n2 {
                        let a = raw[(o2 * 2) * ic + k];
                        let b = raw[(o2 * 2 + 1) * ic + k];
                        words.push(pack_f16_pair(a, b));
                    }
                }
                Ok(off)
            };
        // QKV [3*4*30, 120] -> [120, 3*4*32 = 384] padding each head 30->32 for 16B alignment.
        let push_qkv = |words: &mut Vec<u32>, name: &str| -> Result<u32, String> {
            let ic = DIM as usize;
            let raw = reader.read_f32(name, &[ic * 3, ic])?;
            let off = align4(words);
            words.reserve(ic * 192);
            for k in 0..ic {
                for qkv_i in 0..3usize {
                    for h in 0..4usize {
                        for d2 in 0..16usize {
                            let d0 = d2 * 2;
                            let d1 = d0 + 1;
                            let base_row = (qkv_i * 4 + h) * 30;
                            let a = if d0 < 30 {
                                raw[(base_row + d0) * ic + k]
                            } else {
                                0.0
                            };
                            let b = if d1 < 30 {
                                raw[(base_row + d1) * ic + k]
                            } else {
                                0.0
                            };
                            words.push(pack_f16_pair(a, b));
                        }
                    }
                }
            }
            Ok(off)
        };
        // Proj [120, 4*30] -> [4*32 = 128, 120] padding each head 30->32.
        let push_proj = |words: &mut Vec<u32>, name: &str| -> Result<u32, String> {
            let dim = DIM as usize;
            let raw = reader.read_f32(name, &[dim, dim])?;
            let off = align4(words);
            let n2 = dim / 2;
            words.reserve(128 * n2);
            for h in 0..4usize {
                for d in 0..32usize {
                    for o2 in 0..n2 {
                        let (a, b) = if d < 30 {
                            let k_src = h * 30 + d;
                            (raw[(o2 * 2) * dim + k_src], raw[(o2 * 2 + 1) * dim + k_src])
                        } else {
                            (0.0, 0.0)
                        };
                        words.push(pack_f16_pair(a, b));
                    }
                }
            }
            Ok(off)
        };
        // Conv3x3 [oc, ic, 3, 3] -> [9, ic_pad, oc_pad] packed f16 pairs (oc_pad multiple of 8).
        let push_conv3x3 = |words: &mut Vec<u32>,
                            name: &str,
                            oc: usize,
                            ic: usize,
                            oc_pad: usize,
                            ic_pad: usize|
         -> Result<u32, String> {
            debug_assert!(oc_pad.is_multiple_of(8));
            let raw = reader.read_f32(name, &[oc, ic, 3, 3])?;
            let off = align4(words);
            let n2 = oc_pad / 2;
            words.reserve(9 * ic_pad * n2);
            for tap in 0..9 {
                for i in 0..ic_pad {
                    for o2 in 0..n2 {
                        let o0 = o2 * 2;
                        let o1 = o0 + 1;
                        let a = if i < ic && o0 < oc {
                            raw[(o0 * ic + i) * 9 + tap]
                        } else {
                            0.0
                        };
                        let b = if i < ic && o1 < oc {
                            raw[(o1 * ic + i) * 9 + tap]
                        } else {
                            0.0
                        };
                        words.push(pack_f16_pair(a, b));
                    }
                }
            }
            Ok(off)
        };
        // Deconv4x4 [ic, oc, 4, 4] -> [16, ic, oc_pad] packed f16 pairs (oc_pad multiple of 8).
        let push_deconv4x4 = |words: &mut Vec<u32>,
                              name: &str,
                              ic: usize,
                              oc: usize,
                              oc_pad: usize|
         -> Result<u32, String> {
            debug_assert!(oc_pad.is_multiple_of(8));
            let raw = reader.read_f32(name, &[ic, oc, 4, 4])?;
            let off = align4(words);
            let n2 = oc_pad / 2;
            words.reserve(16 * ic * n2);
            for tap in 0..16 {
                for i in 0..ic {
                    for o2 in 0..n2 {
                        let o0 = o2 * 2;
                        let o1 = o0 + 1;
                        let a = if o0 < oc {
                            raw[(i * oc + o0) * 16 + tap]
                        } else {
                            0.0
                        };
                        let b = if o1 < oc {
                            raw[(i * oc + o1) * 16 + tap]
                        } else {
                            0.0
                        };
                        words.push(pack_f16_pair(a, b));
                    }
                }
            }
            Ok(off)
        };
        // Depthwise 3x3 [ch, 1, 3, 3] -> [9, ch] packed f16 pairs (ch multiple of 8).
        let push_dwconv = |words: &mut Vec<u32>, name: &str, ch: usize| -> Result<u32, String> {
            debug_assert!(ch.is_multiple_of(8));
            let raw = reader.read_f32(name, &[ch, 1, 3, 3])?;
            let off = align4(words);
            let c2_len = ch / 2;
            words.reserve(9 * c2_len);
            for tap in 0..9 {
                for c2 in 0..c2_len {
                    let a = raw[(c2 * 2) * 9 + tap];
                    let b = raw[(c2 * 2 + 1) * 9 + tap];
                    words.push(pack_f16_pair(a, b));
                }
            }
            Ok(off)
        };

        let dim = DIM as usize;
        let ffn_mid = FFN_MID as usize;
        let aim_mid = AIM_MID as usize;
        let nh = NUM_HEADS as usize;
        let ws2 = (WINDOW_SIZE * WINDOW_SIZE) as usize;

        let (scale, conv_first) = if reader.contains("conv_first.1.weight") {
            (
                2u32,
                LayerOff {
                    w: push_conv3x3(&mut words, "conv_first.1.weight", dim, 12, dim, 16)?,
                    b: push_f16_padded(
                        &mut words,
                        &reader.read_f32("conv_first.1.bias", &[dim])?,
                        dim,
                    ),
                },
            )
        } else {
            (
                4u32,
                LayerOff {
                    w: push_conv3x3(&mut words, "conv_first.weight", dim, 3, dim, 8)?,
                    b: push_f16_padded(
                        &mut words,
                        &reader.read_f32("conv_first.bias", &[dim])?,
                        dim,
                    ),
                },
            )
        };

        let mut groups_vec = Vec::with_capacity(NUM_GROUPS);
        for g in 0..NUM_GROUPS {
            let mut blocks_vec = Vec::with_capacity(BLOCKS_PER_GROUP);
            for b in 0..BLOCKS_PER_GROUP {
                let pfx = format!("groups.{g}.blocks.{b}");
                let n1 = LayerOff {
                    w: push_f32_bits(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.n1.weight"), &[dim])?,
                    ),
                    b: push_f32_bits(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.n1.bias"), &[dim])?,
                    ),
                };
                let qkv = push_qkv(&mut words, &format!("{pfx}.attn.qkv.weight"))?;
                let attn = if b % 2 == 0 {
                    let raw = reader.read_f32(&format!("{pfx}.attn.bias"), &[nh, ws2, ws2])?;
                    AttnKind::Spatial {
                        bias: push_f16_padded(&mut words, &raw, nh * ws2 * ws2),
                    }
                } else {
                    AttnKind::Channel {
                        temp: push_f32_bits(
                            &mut words,
                            &reader.read_f32(&format!("{pfx}.attn.temp"), &[nh, 1, 1])?,
                        ),
                    }
                };
                let proj = LayerOff {
                    w: push_proj(&mut words, &format!("{pfx}.attn.proj.weight"))?,
                    b: push_f16_padded(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.attn.proj.bias"), &[dim])?,
                        dim,
                    ),
                };
                let conv = push_dwconv(&mut words, &format!("{pfx}.conv.0.weight"), dim)?;
                let cg1_raw =
                    reader.read_f32(&format!("{pfx}.inter.cg.1.weight"), &[aim_mid, dim, 1, 1])?;
                let cg1 = push_f16_padded(&mut words, &cg1_raw, aim_mid * dim);
                // cg3 [120, 15] -> pad each row to 16 (2 vec4s/row)
                let cg3_raw =
                    reader.read_f32(&format!("{pfx}.inter.cg.3.weight"), &[dim, aim_mid, 1, 1])?;
                let cg3 = align4(&mut words);
                for c in 0..dim {
                    let row = &cg3_raw[c * aim_mid..(c + 1) * aim_mid];
                    push_f16_padded(&mut words, row, 16);
                }
                let sg_raw =
                    reader.read_f32(&format!("{pfx}.inter.sg.0.weight"), &[1, dim, 1, 1])?;
                let sg = push_f16_padded(&mut words, &sg_raw, dim);
                let n2 = LayerOff {
                    w: push_f32_bits(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.n2.weight"), &[dim])?,
                    ),
                    b: push_f32_bits(
                        &mut words,
                        &reader.read_f32(&format!("{pfx}.n2.bias"), &[dim])?,
                    ),
                };
                let fc1 = push_linear(&mut words, &format!("{pfx}.ffn.fc1.weight"), ffn_mid, dim)?;
                let smix = push_dwconv(&mut words, &format!("{pfx}.ffn.smix.weight"), ffn_mid)?;
                let fc2 = push_linear(&mut words, &format!("{pfx}.ffn.fc2.weight"), dim, ffn_mid)?;
                blocks_vec.push(BlockOff {
                    n1,
                    qkv,
                    attn,
                    proj,
                    conv,
                    cg1,
                    cg3,
                    sg,
                    n2,
                    fc1,
                    smix,
                    fc2,
                });
            }
            let conv = push_conv3x3(
                &mut words,
                &format!("groups.{g}.conv.weight"),
                dim,
                dim,
                dim,
                dim,
            )?;
            groups_vec.push(GroupOff {
                blocks: blocks_vec.try_into().ok().unwrap(),
                conv,
            });
        }

        let conv_after = push_conv3x3(&mut words, "conv_after.weight", dim, dim, dim, dim)?;
        let up0 = LayerOff {
            w: push_deconv4x4(&mut words, "upsampler.0.weight", dim, dim, dim)?,
            b: push_f16_padded(
                &mut words,
                &reader.read_f32("upsampler.0.bias", &[dim])?,
                dim,
            ),
        };
        let up2 = LayerOff {
            w: push_deconv4x4(&mut words, "upsampler.2.weight", dim, 3, 8)?,
            b: push_f16_padded(&mut words, &reader.read_f32("upsampler.2.bias", &[3])?, 8),
        };
        let up3 = LayerOff {
            w: push_conv3x3(&mut words, "upsampler.3.weight", 3, 3, 8, 4)?,
            b: push_f16_padded(&mut words, &reader.read_f32("upsampler.3.bias", &[3])?, 8),
        };
        align4(&mut words);

        Ok(Self {
            words,
            off: ModelOff {
                scale,
                conv_first,
                groups: groups_vec.try_into().ok().unwrap(),
                conv_after,
                up0,
                up2,
                up3,
            },
        })
    }
}

fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1f);
    let frac = u32::from(bits & 0x3ff);
    let out = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut e = 127 - 14;
            let mut m = frac;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x3ff) << 13)
        }
    } else if exp == 31 {
        sign | (0xff << 23) | (frac << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (frac << 13)
    };
    f32::from_bits(out)
}

fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x7f_ffff;
    if exp == 255 {
        return sign | 0x7c00 | if frac != 0 { 0x0200 } else { 0 };
    }
    let unb = exp - 127 + 15;
    if unb >= 31 {
        return sign | 0x7bff; // clamp to finite max f16 (65504) to avoid inf
    }
    if unb <= 0 {
        if unb < -10 {
            return sign;
        }
        let m = frac | 0x80_0000;
        let shift = 14 - unb;
        let half = 1u32 << (shift - 1);
        let rounded = (m + half - 1 + ((m >> shift) & 1)) >> shift;
        return sign | (rounded as u16);
    }
    let rounded = frac + 0x0fff + ((frac >> 13) & 1);
    if (rounded & 0x80_0000) != 0 {
        let e = (unb + 1) as u16;
        if e >= 31 {
            return sign | 0x7bff;
        }
        return sign | (e << 10);
    }
    sign | ((unb as u16) << 10) | ((rounded >> 13) as u16)
}

fn pack_f16_pair(a: f32, b: f32) -> u32 {
    u32::from(f32_to_f16(a)) | (u32::from(f32_to_f16(b)) << 16)
}

struct FdatScratch {
    capacity: u32,
    buf_in: Buffer,
    buf_shallow: Buffer,
    buf_group_a: Buffer,
    buf_group_b: Buffer,
    buf_x: Buffer,
    buf_norm: Buffer,
    buf_attn: Buffer,
    buf_ffn: Buffer, // aliases Conv, Ffn, Up2 (disjoint lifetimes)
    buf_small_a: Buffer,
    buf_small_b: Buffer,
    buf_up0: Buffer, // aliases Unshuffled, Qkv, Up0 (disjoint lifetimes)
    buf_out: Buffer,
}

fn storage_buffer(
    device: &Device,
    label: &'static str,
    words: usize,
    memory: Memory,
) -> Result<Buffer, String> {
    device
        .create_buffer(&BufferDesc {
            label,
            size: (words * 4).max(256) as u64,
            usage: BufferUsage::STORAGE,
            memory,
        })
        .map_err(|e| format!("failed to allocate FDAT buffer {label}: {e}"))
}

impl FdatScratch {
    fn new(device: &Device, matrix: bool, max_latent_px: u32) -> Result<Self, String> {
        let storage_buf = |name, words, memory| storage_buffer(device, name, words, memory);
        let latent_px = max_latent_px as usize;
        let up0_px = latent_px * 4;
        let out_px = latent_px * 16;
        let dim = DIM as usize;

        // Element counts in u32 words (FP16 matrix uses 16-byte vec4<u32> alignment;
        // attn pads 4 heads x 30 -> 4 x 32 = 128 channels = 64 words/px).
        let (in_w, dim_w, attn_w, ffn_w, out_w) = if matrix {
            (4usize, dim / 2, 64usize, FFN_MID as usize / 2, 4usize)
        } else {
            (3usize, dim, dim, FFN_MID as usize, 3usize)
        };

        let buf_in = storage_buf("fdat_in", up0_px * in_w, Memory::Upload)?;
        let buf_shallow = storage_buf("fdat_shallow", latent_px * dim_w, Memory::Device)?;
        let buf_group_a = storage_buf("fdat_group_a", latent_px * dim_w, Memory::Device)?;
        let buf_group_b = storage_buf("fdat_group_b", latent_px * dim_w, Memory::Device)?;
        let buf_x = storage_buf("fdat_x", latent_px * dim_w, Memory::Device)?;
        let buf_norm = storage_buf("fdat_norm", latent_px * dim_w, Memory::Device)?;
        let buf_attn = storage_buf("fdat_attn", latent_px * attn_w, Memory::Device)?;
        let buf_ffn = storage_buf("fdat_ffn", latent_px * ffn_w, Memory::Device)?;
        let buf_small_a = storage_buf("fdat_small_a", 16_384, Memory::Device)?;
        let buf_small_b = storage_buf("fdat_small_b", 147_456, Memory::Device)?;
        let buf_up0 = storage_buf("fdat_up0", up0_px * dim_w, Memory::Device)?;
        let buf_out = storage_buf("fdat_out", out_px * out_w, Memory::Readback)?;

        Ok(Self {
            capacity: max_latent_px,
            buf_in,
            buf_shallow,
            buf_group_a,
            buf_group_b,
            buf_x,
            buf_norm,
            buf_attn,
            buf_ffn,
            buf_small_a,
            buf_small_b,
            buf_up0,
            buf_out,
        })
    }
}

/// Reusable `adv-gpu` tiled `FDAT_M` (`IllustrationJaNai V3`, 2× or 4×) cover upscaler.
pub struct FdatUpscaler {
    queue: Queue,
    matrix: bool,
    max_latent_px: u32,
    p_unshuffle: ComputePipeline,
    p_conv3x3: ComputePipeline,
    p_conv_first: Option<ComputePipeline>,
    p_conv3x3_rgb: Option<ComputePipeline>,
    p_linear: Option<ComputePipeline>,
    p_lin_qkv: Option<ComputePipeline>,
    p_lin_proj: Option<ComputePipeline>,
    p_lin_fc1: Option<ComputePipeline>,
    p_lin_fc2: Option<ComputePipeline>,
    p_dwconv: ComputePipeline,
    p_ln: Option<ComputePipeline>,
    p_spatial_attn: ComputePipeline,
    p_ch_norm: Option<ComputePipeline>,
    p_ch_qk: ComputePipeline,
    p_ch_softmax: ComputePipeline,
    p_ch_apply: ComputePipeline,
    p_avg_pool: ComputePipeline,
    p_aim_cg_mlp: ComputePipeline,
    p_aim_cg_fuse: ComputePipeline,
    p_aim_sg_fuse: ComputePipeline,
    p_deconv: ComputePipeline,
    p_deconv_up2: Option<ComputePipeline>,

    weights: Buffer,
    params: Buffer,
    device: Device,
    scratch: Option<FdatScratch>,
    large_tiles: bool,
    large_allocation_failed: bool,
    off: ModelOff,
}

impl FdatUpscaler {
    /// Load `IllustrationJaNai V3` `2x` or `4x` `FDAT_M` `.safetensors` bytes and
    /// prepare compute pipelines. Scratch is allocated on the first run.
    pub fn from_safetensors(bytes: &[u8]) -> Result<Self, String> {
        Self::from_safetensors_with_cache(bytes, None)
    }

    /// Build the same model with an optional driver pipeline cache. Each
    /// instance opens its own GPU device, so supply a freshly loaded cache.
    pub fn from_safetensors_with_cache(
        bytes: &[u8],
        cache: Option<&PipelineCache>,
    ) -> Result<Self, String> {
        let reader = SafetensorsReader::parse(bytes)?;
        let (device, queue) = Device::open(&DeviceOptions::default())
            .map_err(|e| format!("failed to open adv-gpu device for FDAT: {e}"))?;

        let matrix_req = Features::MATRIX_F16_8X8 | Features::SHADER_F16 | Features::SUBGROUP;
        let want_matrix = device.caps().features.contains(matrix_req)
            && device.caps().limits.max_workgroup_storage >= MIN_MATRIX_WORKGROUP_STORAGE;

        // Compile cooperative-matrix shader when supported; fall back cleanly to FP32
        // if a Vulkan driver lacks subgroup shuffle support alongside coop matrices.
        let (matrix, shader) = if want_matrix {
            match device.create_shader(matrix_shader_desc()) {
                Ok(s) => (true, s),
                Err(_) => {
                    let s = device
                        .create_shader(ShaderDesc {
                            label: "fdat",
                            identity: include!(concat!(env!("OUT_DIR"), "/fdat.identity.rs")),
                            source: Source::Precompiled {
                                spirv: &include!(concat!(env!("OUT_DIR"), "/fdat.spv.rs")),
                                metal: include_bytes!(concat!(env!("OUT_DIR"), "/fdat.msl")),
                                entries: &include!(concat!(env!("OUT_DIR"), "/fdat.entries.rs")),
                            },
                        })
                        .map_err(|e| format!("failed to compile FDAT shader: {e}"))?;
                    (false, s)
                }
            }
        } else {
            let s = device
                .create_shader(ShaderDesc {
                    label: "fdat",
                    identity: include!(concat!(env!("OUT_DIR"), "/fdat.identity.rs")),
                    source: Source::Precompiled {
                        spirv: &include!(concat!(env!("OUT_DIR"), "/fdat.spv.rs")),
                        metal: include_bytes!(concat!(env!("OUT_DIR"), "/fdat.msl")),
                        entries: &include!(concat!(env!("OUT_DIR"), "/fdat.entries.rs")),
                    },
                })
                .map_err(|e| format!("failed to compile FDAT shader: {e}"))?;
            (false, s)
        };

        let packed = if matrix {
            PackedWeights::from_safetensors_matrix(&reader)?
        } else {
            PackedWeights::from_safetensors_f32(&reader)?
        };

        let pipe_bindings = if matrix {
            bindings::FDAT_MATRIX.as_slice()
        } else {
            bindings::FDAT.as_slice()
        };
        let make_pipe = |entry: &'static str| -> Result<ComputePipeline, String> {
            let ep = shader
                .entry(entry, Stage::Compute)
                .map_err(|e| format!("missing FDAT entry {entry}: {e}"))?;
            device
                .create_compute_pipeline(
                    &ComputePipelineDesc {
                        label: entry,
                        entry: ep,
                        bindings: pipe_bindings.to_vec(),
                    },
                    cache,
                )
                .map_err(|e| format!("failed to create FDAT pipeline {entry}: {e}"))
        };

        // Android's Vulkan driver compiles each entry separately. Run at most
        // two helpers alongside the worker, only during FP32 initialization.
        // PipelineCache handles synchronization and driver compatibility.
        let conv = || -> Result<_, String> {
            let p_unshuffle = make_pipe("pixel_unshuffle_2x")?;
            let p_conv3x3 = make_pipe("conv2d_3x3")?;
            let p_dwconv = make_pipe("dwconv_3x3")?;
            let p_deconv = make_pipe(if matrix {
                "deconv_up0_4x4"
            } else {
                "conv_transpose2d_4x4_s2"
            })?;
            Ok((p_unshuffle, p_conv3x3, p_dwconv, p_deconv))
        };
        let attention = || -> Result<_, String> {
            let p_spatial_attn = make_pipe("spatial_window_attn")?;
            let p_ch_norm = if matrix {
                None
            } else {
                Some(make_pipe("channel_l2_norm")?)
            };
            let p_ch_qk = make_pipe(if matrix {
                "channel_qk_part"
            } else {
                "channel_qk_dot"
            })?;
            let p_ch_softmax = make_pipe("channel_softmax")?;
            let p_ch_apply = make_pipe("channel_apply")?;
            Ok((p_spatial_attn, p_ch_norm, p_ch_qk, p_ch_softmax, p_ch_apply))
        };
        let body = || -> Result<_, String> {
            let p_avg_pool = make_pipe("global_avg_pool")?;
            let p_aim_cg_mlp = make_pipe("aim_cg_mlp")?;
            let p_aim_cg_fuse = make_pipe(if matrix {
                "aim_cg_fuse_ln"
            } else {
                "aim_cg_fuse"
            })?;
            let p_aim_sg_fuse = make_pipe(if matrix {
                "aim_sg_fuse_ln"
            } else {
                "aim_sg_fuse"
            })?;
            let p_linear = (!matrix).then(|| make_pipe("linear_1x1")).transpose()?;
            let p_ln = (!matrix).then(|| make_pipe("layer_norm")).transpose()?;
            Ok((
                p_linear,
                p_ln,
                p_avg_pool,
                p_aim_cg_mlp,
                p_aim_cg_fuse,
                p_aim_sg_fuse,
            ))
        };
        let (
            (p_unshuffle, p_conv3x3, p_dwconv, p_deconv),
            (p_spatial_attn, p_ch_norm, p_ch_qk, p_ch_softmax, p_ch_apply),
            (p_linear, p_ln, p_avg_pool, p_aim_cg_mlp, p_aim_cg_fuse, p_aim_sg_fuse),
        ) = if cfg!(target_os = "android") && !matrix {
            std::thread::scope(|scope| -> Result<_, String> {
                let a = std::thread::Builder::new().spawn_scoped(scope, conv);
                let b = std::thread::Builder::new().spawn_scoped(scope, attention);
                let other = body();
                // Thread creation may fail on a busy device. Compile any
                // unstarted group inline, and always join both helpers.
                let conv_result = match a {
                    Ok(worker) => worker
                        .join()
                        .map_err(|_| "FDAT convolution compiler failed")?,
                    Err(_) => conv(),
                };
                let attention_result = match b {
                    Ok(worker) => worker
                        .join()
                        .map_err(|_| "FDAT attention compiler failed")?,
                    Err(_) => attention(),
                };
                Ok((conv_result?, attention_result?, other?))
            })?
        } else {
            (conv()?, attention()?, body()?)
        };

        let matrix_pipe = |entry| matrix.then(|| make_pipe(entry)).transpose();
        let p_conv_first = matrix_pipe("conv_first_3x3")?;
        let p_conv3x3_rgb = matrix_pipe("conv3x3_rgb")?;
        let p_lin_qkv = matrix_pipe("linear_qkv")?;
        let p_lin_proj = matrix_pipe("linear_proj")?;
        let p_lin_fc1 = matrix_pipe("linear_fc1")?;
        let p_lin_fc2 = matrix_pipe("linear_fc2_smix")?;
        let p_deconv_up2 = matrix_pipe("deconv_up2_4x4")?;

        let weights = storage_buffer(&device, "fdat_weights", packed.words.len(), Memory::Upload)?;
        {
            let mut ptr = weights.mapped().ok_or("fdat weights buffer not mappable")?;
            let slice = unsafe { ptr.as_mut() };
            for (dst, &val) in slice.as_chunks_mut::<4>().0.iter_mut().zip(&packed.words) {
                *dst = val.to_le_bytes();
            }
        }

        let params = device
            .create_buffer(&BufferDesc {
                label: "fdat_params",
                size: PARAM_STRIDE * MAX_PASSES as u64,
                usage: BufferUsage::UNIFORM,
                memory: Memory::Upload,
            })
            .map_err(|e| format!("failed to allocate FDAT uniform buffer: {e}"))?;

        let max_latent_px = if matrix {
            let need_up0_bytes = (MAX_LATENT_PX_MAT_DESKTOP as u64) * 4 * (DIM as u64 / 2) * 4;
            if cfg!(not(any(target_os = "ios", target_os = "android")))
                && device.caps().limits.max_buffer_size >= need_up0_bytes
            {
                MAX_LATENT_PX_MAT_DESKTOP
            } else {
                MAX_LATENT_PX_MAT_COMPACT
            }
        } else {
            MAX_LATENT_PX_F32
        };

        Ok(Self {
            queue,
            matrix,
            max_latent_px,
            p_unshuffle,
            p_conv3x3,
            p_conv_first,
            p_conv3x3_rgb,
            p_linear,
            p_lin_qkv,
            p_lin_proj,
            p_lin_fc1,
            p_lin_fc2,
            p_dwconv,
            p_ln,
            p_spatial_attn,
            p_ch_norm,
            p_ch_qk,
            p_ch_softmax,
            p_ch_apply,
            p_avg_pool,
            p_aim_cg_mlp,
            p_aim_cg_fuse,
            p_aim_sg_fuse,
            p_deconv,
            p_deconv_up2,
            weights,
            params,
            device,
            scratch: None,
            large_tiles: false,
            large_allocation_failed: false,
            off: packed.off,
        })
    }

    /// Native scale factor of the loaded checkpoint (`2` or `4`).
    pub fn scale(&self) -> u32 {
        self.off.scale
    }

    /// Whether this upscaler is running on the FP16 cooperative-matrix shader
    /// rather than the FP32 fallback.
    pub fn is_accelerated(&self) -> bool {
        self.matrix
    }

    /// Permit a larger working set when the host has checked current
    /// memory headroom. Small covers and matrix devices stay on their
    /// regular allocation. A failed upgrade falls back for this runner.
    pub fn set_large_tiles(&mut self, allowed: bool) {
        self.large_tiles = allowed;
    }

    fn prepare_scratch(&mut self, w: u32, h: u32) -> Result<u32, String> {
        let large = self.large_tiles
            && !self.matrix
            && self.scale() == 2
            && !self.large_allocation_failed
            && u64::from(w) * u64::from(h) >= 720 * 720
            && self.device.caps().limits.max_buffer_size
                >= u64::from(LARGE_FP32_PIXELS) * 4 * u64::from(DIM) * 4;
        let capacity = if large {
            LARGE_FP32_PIXELS
        } else {
            self.max_latent_px
        };
        if self
            .scratch
            .as_ref()
            .is_some_and(|s| s.capacity == capacity)
        {
            return Ok(capacity);
        }
        // Each completed tile has been waited on. Drop the old buffers
        // before allocating the other size to bound peak device memory.
        self.scratch = None;
        let scratch = match FdatScratch::new(&self.device, self.matrix, capacity) {
            Ok(buffers) => buffers,
            Err(_) if large => {
                self.large_allocation_failed = true;
                FdatScratch::new(&self.device, false, self.max_latent_px)?
            }
            Err(e) => return Err(e),
        };
        let actual = scratch.capacity;
        self.scratch = Some(scratch);
        Ok(actual)
    }

    /// Upscale an RGB8 image (`w * h * 3` bytes) by `self.scale()` (`2×` or `4×`).
    pub fn upscale_rgb8(&mut self, rgb: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
        if w == 0 || h == 0 {
            return Err("empty input image".into());
        }
        if rgb.len() != (w as usize) * (h as usize) * 3 {
            return Err("input RGB buffer length does not match dimensions".into());
        }
        let scale = self.off.scale;
        let out_w = w * scale;
        let out_h = h * scale;
        let out_pixels = (out_w as usize) * (out_h as usize);

        let capacity = self.prepare_scratch(w, h)?;
        let (x_tiles, y_tiles, blend_in) = if self.matrix {
            let pad_in = if scale == 2 { 16 } else { 8 };
            let blend_in = if scale == 2 { 8 } else { 4 };
            let (xs, ys) =
                compute_adaptive_tiles(w, h, scale, pad_in, blend_in, self.max_latent_px);
            (xs, ys, blend_in)
        } else {
            let (xs, ys) = reflected_tiles(w, h, scale, capacity);
            (xs, ys, BLEND_IN_F32)
        };

        let single_tile = x_tiles.len() == 1 && y_tiles.len() == 1;

        // Precompute u8 -> f16 LUT (512 B) and f16 -> u8 LUT (64 KB) for fast CPU
        // tile upload/readback without allocating a 114 MB f32 buffer on non-overlap pixels.
        let mut u8_f16 = [0u16; 256];
        let mut f16_u8 = Vec::new();
        if self.matrix {
            for (i, slot) in u8_f16.iter_mut().enumerate() {
                *slot = f32_to_f16(i as f32 * (1.0 / 255.0));
            }
            f16_u8.resize(65_536, 0u8);
            for (bits, slot) in f16_u8.iter_mut().enumerate() {
                *slot = f16_bits_to_u8(bits as u16);
            }
        }

        let mut accum = if self.matrix {
            Vec::new()
        } else {
            vec![0.0f32; out_pixels * 3]
        };
        let mut weight_sum = if self.matrix {
            Vec::new()
        } else {
            vec![0.0f32; out_pixels]
        };
        let mut direct_out = if self.matrix {
            vec![0u8; out_pixels * 3]
        } else {
            Vec::new()
        };
        // Exact per-axis overlap masks so non-overlapping pixels (>96% of image) write
        // directly to u8 via LUT without allocating a 114 MB f32 accumulator.
        let mut x_cov = vec![0u8; out_w as usize];
        let mut y_cov = vec![0u8; out_h as usize];
        if !single_tile {
            for xt in &x_tiles {
                for ox in (xt.start * scale)..((xt.start + xt.len) * scale) {
                    x_cov[ox as usize] = x_cov[ox as usize].saturating_add(1);
                }
            }
            for yt in &y_tiles {
                for oy in (yt.start * scale)..((yt.start + yt.len) * scale) {
                    y_cov[oy as usize] = y_cov[oy as usize].saturating_add(1);
                }
            }
        }
        // Sparse seam accumulators only for multi-tile overlap strips (< 4% of pixels).
        let mut seam_acc: HashMap<usize, [f32; 4]> = HashMap::new();

        for yt in &y_tiles {
            for xt in &x_tiles {
                let mut in_w = xt.len + xt.pad_lo + xt.pad_hi;
                let mut in_h = yt.len + yt.pad_lo + yt.pad_hi;
                if scale == 2 {
                    in_w += in_w & 1;
                    in_h += in_h & 1;
                }

                // Fill input tile with reflect padding at borders.
                {
                    let mut ptr = self
                        .scratch
                        .as_ref()
                        .expect("prepared scratch")
                        .buf_in
                        .mapped()
                        .ok_or("fdat input buffer not mappable")?;
                    let slice = unsafe { ptr.as_mut() };
                    let mut idx = 0usize;
                    if self.matrix {
                        for iy in 0..in_h {
                            let sy = reflect_coord(
                                yt.start as i32 + iy as i32 - yt.pad_lo as i32,
                                h as i32,
                            ) as usize;
                            let row_off = sy * (w as usize);
                            for ix in 0..in_w {
                                let sx = reflect_coord(
                                    xt.start as i32 + ix as i32 - xt.pad_lo as i32,
                                    w as i32,
                                ) as usize;
                                let src = (row_off + sx) * 3;
                                let rg = u32::from(u8_f16[rgb[src] as usize])
                                    | (u32::from(u8_f16[rgb[src + 1] as usize]) << 16);
                                let b0 = u32::from(u8_f16[rgb[src + 2] as usize]);
                                slice[idx..idx + 4].copy_from_slice(&rg.to_le_bytes());
                                slice[idx + 4..idx + 8].copy_from_slice(&b0.to_le_bytes());
                                slice[idx + 8..idx + 16].fill(0);
                                idx += 16;
                            }
                        }
                    } else {
                        for iy in 0..in_h {
                            let sy = reflect_coord(
                                yt.start as i32 + iy as i32 - yt.pad_lo as i32,
                                h as i32,
                            );
                            for ix in 0..in_w {
                                let sx = reflect_coord(
                                    xt.start as i32 + ix as i32 - xt.pad_lo as i32,
                                    w as i32,
                                );
                                let src = ((sy as usize) * (w as usize) + (sx as usize)) * 3;
                                for c in 0..3 {
                                    let v = f32::from(rgb[src + c]) * (1.0 / 255.0);
                                    slice[idx..idx + 4].copy_from_slice(&v.to_le_bytes());
                                    idx += 4;
                                }
                            }
                        }
                    }
                }

                self.run_tile(in_w, in_h)?;

                let out_ptr = self
                    .scratch
                    .as_ref()
                    .expect("prepared scratch")
                    .buf_out
                    .mapped()
                    .ok_or("fdat output buffer not mappable")?;
                let out_slice = unsafe { out_ptr.as_ref() };
                let tile_out_w = in_w * scale;
                let ox0 = xt.start * scale;
                let oy0 = yt.start * scale;
                let valid_w = xt.len * scale;
                let valid_h = yt.len * scale;
                let pad_l_out = xt.pad_lo * scale;
                let pad_t_out = yt.pad_lo * scale;
                let blend_out = blend_in * scale;
                let has_left = xt.start > 0;
                let has_right = xt.start + xt.len < w;
                let has_top = yt.start > 0;
                let has_bottom = yt.start + yt.len < h;

                if single_tile && self.matrix {
                    for dy in 0..valid_h {
                        let src_row = ((pad_t_out + dy) as usize) * (tile_out_w as usize)
                            + pad_l_out as usize;
                        let dst_row = ((oy0 + dy) as usize) * (out_w as usize) + ox0 as usize;
                        for dx in 0..valid_w as usize {
                            let sb = (src_row + dx) * 16;
                            let dp = (dst_row + dx) * 3;
                            direct_out[dp] = f16_u8
                                [u16::from_le_bytes([out_slice[sb], out_slice[sb + 1]]) as usize];
                            direct_out[dp + 1] =
                                f16_u8[u16::from_le_bytes([out_slice[sb + 2], out_slice[sb + 3]])
                                    as usize];
                            direct_out[dp + 2] =
                                f16_u8[u16::from_le_bytes([out_slice[sb + 4], out_slice[sb + 5]])
                                    as usize];
                        }
                    }
                } else if self.matrix {
                    let wx_row: Vec<f32> = (0..valid_w)
                        .map(|dx| feather_weight(dx, valid_w, blend_out, has_left, has_right))
                        .collect();
                    for dy in 0..valid_h {
                        let wy = feather_weight(dy, valid_h, blend_out, has_top, has_bottom);
                        let oy = (oy0 + dy) as usize;
                        let row_overlap = y_cov[oy] > 1;
                        let src_row = ((pad_t_out + dy) as usize) * (tile_out_w as usize)
                            + pad_l_out as usize;
                        let dst_row = oy * (out_w as usize) + ox0 as usize;
                        for (dx, &wx) in wx_row.iter().enumerate() {
                            let sb = (src_row + dx) * 16;
                            let dst_px = dst_row + dx;
                            let rb = u16::from_le_bytes([out_slice[sb], out_slice[sb + 1]]);
                            let gb = u16::from_le_bytes([out_slice[sb + 2], out_slice[sb + 3]]);
                            let bb = u16::from_le_bytes([out_slice[sb + 4], out_slice[sb + 5]]);
                            if !row_overlap && x_cov[ox0 as usize + dx] <= 1 {
                                let dp = dst_px * 3;
                                direct_out[dp] = f16_u8[rb as usize];
                                direct_out[dp + 1] = f16_u8[gb as usize];
                                direct_out[dp + 2] = f16_u8[bb as usize];
                            } else {
                                let wt = wx * wy;
                                let e = seam_acc.entry(dst_px).or_insert([0.0; 4]);
                                e[0] += f16_to_f32(rb) * wt;
                                e[1] += f16_to_f32(gb) * wt;
                                e[2] += f16_to_f32(bb) * wt;
                                e[3] += wt;
                            }
                        }
                    }
                } else {
                    for dy in 0..valid_h {
                        let wy = feather_weight(dy, valid_h, blend_out, has_top, has_bottom);
                        let src_y = pad_t_out + dy;
                        let dst_y = oy0 + dy;
                        for dx in 0..valid_w {
                            let wx = feather_weight(dx, valid_w, blend_out, has_left, has_right);
                            let wt = wx * wy;
                            let src_px = ((src_y as usize) * (tile_out_w as usize)
                                + (pad_l_out + dx) as usize)
                                * 3;
                            let dst_px = (dst_y as usize) * (out_w as usize) + (ox0 + dx) as usize;
                            weight_sum[dst_px] += wt;
                            for c in 0..3 {
                                let b = (src_px + c) * 4;
                                let v = f32::from_le_bytes(out_slice[b..b + 4].try_into().unwrap());
                                accum[dst_px * 3 + c] += v * wt;
                            }
                        }
                    }
                }
            }
        }

        if self.matrix {
            for (dst_px, [r, g, b, wsum]) in seam_acc {
                let inv = if wsum > 0.0 { 1.0 / wsum } else { 1.0 };
                let dp = dst_px * 3;
                direct_out[dp] = ((r * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                direct_out[dp + 1] = ((g * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                direct_out[dp + 2] = ((b * inv).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
            return Ok(direct_out);
        }

        let mut out = vec![0u8; out_pixels * 3];
        for px in 0..out_pixels {
            let inv = if weight_sum[px] > 0.0 {
                1.0 / weight_sum[px]
            } else {
                1.0
            };
            for c in 0..3 {
                let v = (accum[px * 3 + c] * inv).clamp(0.0, 1.0);
                out[px * 3 + c] = (v * 255.0 + 0.5) as u8;
            }
        }
        Ok(out)
    }

    /// Upscale an RGBA8 image (`w * h * 4` bytes) by `self.scale()`, preserving opaque
    /// alpha or bilinearly upscaling transparency.
    pub fn upscale_rgba8(&mut self, rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
        if rgba.len() != (w as usize) * (h as usize) * 4 {
            return Err("input RGBA buffer length does not match dimensions".into());
        }
        let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
        let mut has_alpha = false;
        for px in rgba.as_chunks::<4>().0 {
            rgb.extend_from_slice(&px[..3]);
            if px[3] != 255 {
                has_alpha = true;
            }
        }
        let scale = self.off.scale;
        let up_rgb = self.upscale_rgb8(&rgb, w, h)?;
        let out_w = (w * scale) as usize;
        let out_h = (h * scale) as usize;
        let mut out = vec![255u8; out_w * out_h * 4];
        for i in 0..(out_w * out_h) {
            out[i * 4] = up_rgb[i * 3];
            out[i * 4 + 1] = up_rgb[i * 3 + 1];
            out[i * 4 + 2] = up_rgb[i * 3 + 2];
        }
        if has_alpha {
            let w_us = w as usize;
            let h_us = h as usize;
            let inv_scale = 1.0 / scale as f32;
            for oy in 0..out_h {
                let fy = ((oy as f32 + 0.5) * inv_scale - 0.5).clamp(0.0, (h_us - 1) as f32);
                let y0 = fy.floor() as usize;
                let y1 = (y0 + 1).min(h_us - 1);
                let ty = fy - y0 as f32;
                for ox in 0..out_w {
                    let fx = ((ox as f32 + 0.5) * inv_scale - 0.5).clamp(0.0, (w_us - 1) as f32);
                    let x0 = fx.floor() as usize;
                    let x1 = (x0 + 1).min(w_us - 1);
                    let tx = fx - x0 as f32;
                    let a00 = f32::from(rgba[(y0 * w_us + x0) * 4 + 3]);
                    let a10 = f32::from(rgba[(y0 * w_us + x1) * 4 + 3]);
                    let a01 = f32::from(rgba[(y1 * w_us + x0) * 4 + 3]);
                    let a11 = f32::from(rgba[(y1 * w_us + x1) * 4 + 3]);
                    let top = a00 + (a10 - a00) * tx;
                    let bot = a01 + (a11 - a01) * tx;
                    out[(oy * out_w + ox) * 4 + 3] = (top + (bot - top) * ty + 0.5) as u8;
                }
            }
        }
        Ok(out)
    }

    fn run_tile(&mut self, in_w: u32, in_h: u32) -> Result<(), String> {
        let mat = self.matrix;
        let scale = self.off.scale;
        let lw = if scale == 2 { in_w / 2 } else { in_w };
        let lh = if scale == 2 { in_h / 2 } else { in_h };
        let up0_w = lw * 2;
        let up0_h = lh * 2;
        let out_w = lw * 4;
        let out_h = lh * 4;
        let l_pixels = lw * lh;
        let up0_pixels = up0_w * up0_h;
        let out_pixels = out_w * out_h;
        let wg_l = (lw.div_ceil(8), lh.div_ceil(8));

        let mut pass_params: Vec<Params> = Vec::with_capacity(300);
        let mut push_param = |p: Params| -> u64 {
            let idx = pass_params.len() as u64;
            pass_params.push(p);
            idx * PARAM_STRIDE
        };

        #[derive(Clone, Copy)]
        enum BufId {
            In,
            Unshuffled,
            Shallow,
            GroupA,
            GroupB,
            X,
            Norm,
            Qkv,
            Attn,
            Conv,
            Ffn,
            Up0,
            Up2,
            Out,
        }

        enum Op {
            Unshuffle(u64, u32, u32),
            Conv3x3 {
                off: u64,
                s0: BufId,
                s2: BufId,
                out: BufId,
                out2: BufId,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            Conv3x3Rgb {
                off: u64,
                s0: BufId,
                out: BufId,
                gx: u32,
                gy: u32,
            },
            Linear {
                off: u64,
                s0: BufId,
                s2: BufId,
                out: BufId,
                out2: BufId,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            DwConv {
                off: u64,
                s0: BufId,
                out: BufId,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            LayerNorm {
                off: u64,
                s0: BufId,
                out: BufId,
                gx: u32,
                gy: u32,
            },
            SpatialAttn {
                off: u64,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            ChNorm {
                off: u64,
                gx: u32,
            },
            ChQk {
                off: u64,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            ChSoftmax {
                off: u64,
                gx: u32,
            },
            ChApply {
                off: u64,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            AvgPool {
                off: u64,
                gx: u32,
            },
            AimCgMlp {
                off: u64,
            },
            AimCgFuse {
                off: u64,
                x_in: BufId,
                out: BufId,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            AimSgFuse {
                off: u64,
                s1: BufId,
                x_in: BufId,
                out: BufId,
                out2: BufId,
                gx: u32,
                gy: u32,
            },
            Deconv {
                off: u64,
                s0: BufId,
                out: BufId,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            DeconvUp2 {
                off: u64,
                s0: BufId,
                out: BufId,
                gx: u32,
                gy: u32,
            },
        }

        // FP32 workgroups cover 32 output channels. An 8x8 group processes
        // eight pixels per lane for linear projections and four for spatial
        // convolutions. The input layers use one pixel per lane.
        let tile_n = if mat { 128 } else { 32 };
        let tile_m = 64;
        let conv_grid = |out_ch: u32| -> (u32, u32, u32) {
            if mat {
                (lw.div_ceil(8), lh.div_ceil(8), 1)
            } else {
                (out_ch.div_ceil(tile_n), l_pixels.div_ceil(32), 1)
            }
        };

        let mut ops: Vec<Op> = Vec::with_capacity(300);

        let first_n1 = self.off.groups[0].blocks[0].n1;
        let (cgx, cgy, cgz) = conv_grid(DIM);
        if scale == 2 {
            ops.push(Op::Unshuffle(
                push_param(Params {
                    w: lw,
                    h: lh,
                    in_ch: if mat { 8 } else { 3 },
                    out_ch: if mat { 16 } else { 12 },
                    p0: 0,
                    p1: 0,
                    w_off: 0,
                    b_off: 0,
                    c_off: 0,
                    flags: 0,
                    _pad0: 0,
                    _pad1: 0,
                }),
                wg_l.0,
                wg_l.1,
            ));
            ops.push(Op::Conv3x3 {
                off: push_param(Params {
                    w: lw,
                    h: lh,
                    in_ch: if mat { 16 } else { 12 },
                    out_ch: DIM,
                    p0: if mat { first_n1.w } else { 0 },
                    p1: if mat { first_n1.b } else { 0 },
                    w_off: self.off.conv_first.w,
                    b_off: self.off.conv_first.b,
                    c_off: 0,
                    flags: if mat {
                        FLAG_BIAS | FLAG_OUT_LN
                    } else {
                        FLAG_BIAS
                    },
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::Unshuffled,
                s2: BufId::Unshuffled,
                out: BufId::Shallow,
                out2: BufId::Norm,
                gx: cgx,
                gy: if mat { cgy } else { l_pixels.div_ceil(8) },
                gz: cgz,
            });
        } else {
            ops.push(Op::Conv3x3 {
                off: push_param(Params {
                    w: lw,
                    h: lh,
                    in_ch: if mat { 8 } else { 3 },
                    out_ch: DIM,
                    p0: if mat { first_n1.w } else { 0 },
                    p1: if mat { first_n1.b } else { 0 },
                    w_off: self.off.conv_first.w,
                    b_off: self.off.conv_first.b,
                    c_off: 0,
                    flags: if mat {
                        FLAG_BIAS | FLAG_OUT_LN
                    } else {
                        FLAG_BIAS
                    },
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::In,
                s2: BufId::In,
                out: BufId::Shallow,
                out2: BufId::Norm,
                gx: cgx,
                gy: if mat { cgy } else { l_pixels.div_ceil(8) },
                gz: cgz,
            });
        }

        let mut cur_group_src = BufId::Shallow;

        for g in 0..NUM_GROUPS {
            let grp = &self.off.groups[g];
            let mut cur_x = cur_group_src;

            for b in 0..BLOCKS_PER_GROUP {
                let blk = &grp.blocks[b];
                if !mat {
                    ops.push(Op::LayerNorm {
                        off: push_param(Params {
                            w: lw,
                            h: lh,
                            in_ch: DIM,
                            out_ch: DIM,
                            p0: 0,
                            p1: 0,
                            w_off: blk.n1.w,
                            b_off: blk.n1.b,
                            c_off: 0,
                            flags: 0,
                            _pad0: 0,
                            _pad1: 0,
                        }),
                        s0: cur_x,
                        out: BufId::Norm,
                        gx: l_pixels.div_ceil(64),
                        gy: 1,
                    });
                }

                ops.push(Op::Linear {
                    off: push_param(Params {
                        w: lw,
                        h: lh,
                        in_ch: DIM,
                        out_ch: DIM * 3,
                        p0: u32::from(!mat && matches!(blk.attn, AttnKind::Channel { .. })),
                        p1: 0,
                        w_off: blk.qkv,
                        b_off: 0,
                        c_off: 0,
                        flags: 0,
                        _pad0: 0,
                        _pad1: 0,
                    }),
                    s0: BufId::Norm,
                    s2: BufId::Norm,
                    out: BufId::Qkv,
                    out2: BufId::Norm,
                    gx: (DIM * 3).div_ceil(tile_n),
                    gy: l_pixels.div_ceil(tile_m),
                    gz: 1,
                });

                match blk.attn {
                    AttnKind::Spatial { bias } => {
                        ops.push(Op::SpatialAttn {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: HEAD_DIM,
                                p1: WINDOW_SIZE,
                                w_off: bias,
                                b_off: 0,
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            gx: lw.div_ceil(WINDOW_SIZE),
                            gy: lh.div_ceil(WINDOW_SIZE),
                            gz: NUM_HEADS,
                        });
                    }
                    AttnKind::Channel { temp } => {
                        if !mat {
                            ops.push(Op::ChNorm {
                                off: push_param(Params {
                                    w: lw,
                                    h: lh,
                                    in_ch: DIM,
                                    out_ch: DIM,
                                    p0: HEAD_DIM,
                                    p1: 0,
                                    w_off: 0,
                                    b_off: 0,
                                    c_off: 0,
                                    flags: 0,
                                    _pad0: 0,
                                    _pad1: 0,
                                }),
                                gx: DIM / 2,
                            });
                        }
                        ops.push(Op::ChQk {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: HEAD_DIM,
                                p1: 0,
                                w_off: temp,
                                b_off: 0,
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            gx: if mat { SPLIT_N } else { HEAD_DIM / 5 },
                            gy: if mat { NUM_HEADS } else { HEAD_DIM / 6 },
                            gz: if mat { 1 } else { NUM_HEADS },
                        });
                        ops.push(Op::ChSoftmax {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: HEAD_DIM,
                                p1: 0,
                                w_off: temp,
                                b_off: 0,
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            gx: NUM_HEADS,
                        });
                        ops.push(Op::ChApply {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: HEAD_DIM,
                                p1: 0,
                                w_off: 0,
                                b_off: 0,
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            gx: if mat {
                                l_pixels.div_ceil(64)
                            } else {
                                NUM_HEADS
                            },
                            gy: if mat {
                                NUM_HEADS
                            } else {
                                l_pixels.div_ceil(24)
                            },
                            gz: 1,
                        });
                    }
                }

                ops.push(Op::Linear {
                    off: push_param(Params {
                        w: lw,
                        h: lh,
                        in_ch: DIM,
                        out_ch: DIM,
                        p0: 0,
                        p1: 0,
                        w_off: blk.proj.w,
                        b_off: blk.proj.b,
                        c_off: 0,
                        flags: FLAG_BIAS,
                        _pad0: 0,
                        _pad1: 0,
                    }),
                    s0: BufId::Attn,
                    s2: BufId::Attn,
                    out: BufId::Qkv,
                    out2: BufId::Norm,
                    gx: DIM.div_ceil(tile_n),
                    gy: l_pixels.div_ceil(tile_m),
                    gz: 1,
                });

                // For Channel blocks in matrix mode, dwconv (block.conv) is fused
                // directly into aim_sg_fuse_ln, writing n2 into the idle group buffer.
                let fuse_sg_dw = mat && matches!(blk.attn, AttnKind::Channel { .. });
                let free_norm = if g == 2 { BufId::GroupA } else { BufId::GroupB };

                if !fuse_sg_dw {
                    ops.push(Op::DwConv {
                        off: push_param(Params {
                            w: lw,
                            h: lh,
                            in_ch: DIM,
                            out_ch: DIM,
                            p0: 0,
                            p1: 0,
                            w_off: blk.conv,
                            b_off: 0,
                            c_off: 0,
                            flags: FLAG_GELU,
                            _pad0: 0,
                            _pad1: 0,
                        }),
                        s0: BufId::Norm,
                        out: BufId::Conv,
                        gx: if mat {
                            lw.div_ceil(8)
                        } else {
                            DIM.div_ceil(120)
                        },
                        gy: if mat {
                            lh.div_ceil(4)
                        } else {
                            l_pixels.div_ceil(2)
                        },
                        gz: 1,
                    });
                }

                match blk.attn {
                    AttnKind::Spatial { .. } => {
                        ops.push(Op::AvgPool {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: 0,
                                p1: 0,
                                w_off: 0,
                                b_off: 0,
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            gx: if mat { SPLIT_N } else { DIM / 4 },
                        });
                        ops.push(Op::AimCgMlp {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: AIM_MID,
                                p1: 0,
                                w_off: blk.cg1,
                                b_off: blk.cg3,
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                        });
                        ops.push(Op::AimCgFuse {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: 0,
                                p1: 0,
                                w_off: if mat { blk.n2.w } else { 0 },
                                b_off: if mat { blk.n2.b } else { 0 },
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            x_in: cur_x,
                            out: BufId::Attn,
                            gx: if mat {
                                l_pixels.div_ceil(8)
                            } else {
                                DIM.div_ceil(32)
                            },
                            gy: if mat { 1 } else { l_pixels.div_ceil(8) },
                            gz: 1,
                        });
                    }
                    AttnKind::Channel { .. } => {
                        ops.push(Op::AimSgFuse {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: if mat { blk.conv } else { 0 },
                                p1: 0,
                                w_off: blk.sg,
                                b_off: if mat { blk.n2.w } else { 0 },
                                c_off: if mat { blk.n2.b } else { 0 },
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            s1: if mat { BufId::Norm } else { BufId::Conv },
                            x_in: cur_x,
                            out: BufId::Attn,
                            out2: if mat { free_norm } else { BufId::Norm },
                            gx: if mat {
                                lw.div_ceil(8)
                            } else {
                                l_pixels.div_ceil(64)
                            },
                            gy: if mat { lh.div_ceil(4) } else { 1 },
                        });
                    }
                }

                if !mat {
                    ops.push(Op::LayerNorm {
                        off: push_param(Params {
                            w: lw,
                            h: lh,
                            in_ch: DIM,
                            out_ch: DIM,
                            p0: 0,
                            p1: 0,
                            w_off: blk.n2.w,
                            b_off: blk.n2.b,
                            c_off: 0,
                            flags: 0,
                            _pad0: 0,
                            _pad1: 0,
                        }),
                        s0: BufId::Attn,
                        out: BufId::Norm,
                        gx: l_pixels.div_ceil(64),
                        gy: 1,
                    });
                }

                ops.push(Op::Linear {
                    off: push_param(Params {
                        w: lw,
                        h: lh,
                        in_ch: DIM,
                        out_ch: FFN_MID,
                        p0: 0,
                        p1: 0,
                        w_off: blk.fc1,
                        b_off: 0,
                        c_off: 0,
                        flags: FLAG_GELU,
                        _pad0: 0,
                        _pad1: 0,
                    }),
                    s0: if fuse_sg_dw { free_norm } else { BufId::Norm },
                    s2: BufId::Norm,
                    out: BufId::Ffn,
                    out2: BufId::Norm,
                    gx: if mat { 2 } else { FFN_MID.div_ceil(tile_n) },
                    gy: l_pixels.div_ceil(tile_m),
                    gz: 1,
                });

                if !mat {
                    ops.push(Op::DwConv {
                        off: push_param(Params {
                            w: lw,
                            h: lh,
                            in_ch: FFN_MID,
                            out_ch: FFN_MID,
                            p0: 0,
                            p1: 0,
                            w_off: blk.smix,
                            b_off: 0,
                            c_off: 0,
                            flags: 0,
                            _pad0: 0,
                            _pad1: 0,
                        }),
                        s0: BufId::Ffn,
                        out: BufId::Qkv,
                        gx: FFN_MID.div_ceil(120),
                        gy: l_pixels.div_ceil(2),
                        gz: 1,
                    });
                }

                let fuse_next_n1 = mat && (b + 1 < BLOCKS_PER_GROUP);
                let (n1_w, n1_b) = if fuse_next_n1 {
                    let nxt = grp.blocks[b + 1].n1;
                    (nxt.w, nxt.b)
                } else {
                    (0, 0)
                };

                ops.push(Op::Linear {
                    off: push_param(Params {
                        w: lw,
                        h: lh,
                        in_ch: FFN_MID,
                        out_ch: DIM,
                        p0: if mat { blk.smix } else { 0 },
                        p1: 0,
                        w_off: blk.fc2,
                        b_off: n1_w,
                        c_off: n1_b,
                        flags: if fuse_next_n1 {
                            FLAG_RESIDUAL | FLAG_OUT_LN
                        } else {
                            FLAG_RESIDUAL
                        },
                        _pad0: 0,
                        _pad1: 0,
                    }),
                    s0: if mat { BufId::Ffn } else { BufId::Qkv },
                    s2: BufId::Attn,
                    out: BufId::X,
                    out2: BufId::Norm,
                    gx: if mat {
                        lw.div_ceil(8)
                    } else {
                        DIM.div_ceil(tile_n)
                    },
                    gy: if mat {
                        lh.div_ceil(8)
                    } else {
                        l_pixels.div_ceil(tile_m)
                    },
                    gz: 1,
                });

                cur_x = BufId::X;
            }

            let grp_out = if g + 1 < NUM_GROUPS {
                if g % 2 == 0 {
                    BufId::GroupA
                } else {
                    BufId::GroupB
                }
            } else {
                BufId::Attn
            };

            let fuse_grp_n1 = mat && (g + 1 < NUM_GROUPS);
            let (gn1_w, gn1_b) = if fuse_grp_n1 {
                let nxt = self.off.groups[g + 1].blocks[0].n1;
                (nxt.w, nxt.b)
            } else {
                (0, 0)
            };

            ops.push(Op::Conv3x3 {
                off: push_param(Params {
                    w: lw,
                    h: lh,
                    in_ch: DIM,
                    out_ch: DIM,
                    p0: gn1_w,
                    p1: gn1_b,
                    w_off: grp.conv,
                    b_off: 0,
                    c_off: 0,
                    flags: if fuse_grp_n1 {
                        FLAG_RESIDUAL | FLAG_OUT_LN
                    } else {
                        FLAG_RESIDUAL
                    },
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::X,
                s2: cur_group_src,
                out: grp_out,
                out2: BufId::Norm,
                gx: cgx,
                gy: cgy,
                gz: cgz,
            });
            cur_group_src = grp_out;
        }

        ops.push(Op::Conv3x3 {
            off: push_param(Params {
                w: lw,
                h: lh,
                in_ch: DIM,
                out_ch: DIM,
                p0: 0,
                p1: 0,
                w_off: self.off.conv_after,
                b_off: 0,
                c_off: 0,
                flags: FLAG_RESIDUAL,
                _pad0: 0,
                _pad1: 0,
            }),
            s0: cur_group_src,
            s2: BufId::Shallow,
            out: BufId::X,
            out2: BufId::Norm,
            gx: cgx,
            gy: cgy,
            gz: cgz,
        });

        ops.push(Op::Deconv {
            off: push_param(Params {
                w: up0_w,
                h: up0_h,
                in_ch: DIM,
                out_ch: DIM,
                p0: 0,
                p1: 0,
                w_off: self.off.up0.w,
                b_off: self.off.up0.b,
                c_off: 0,
                flags: FLAG_BIAS | FLAG_GELU,
                _pad0: 0,
                _pad1: 0,
            }),
            s0: BufId::X,
            out: BufId::Up0,
            gx: if mat {
                lw.div_ceil(8)
            } else {
                DIM.div_ceil(tile_n)
            },
            gy: if mat {
                lh.div_ceil(8)
            } else {
                l_pixels.div_ceil(32)
            },
            gz: 4,
        });

        if mat {
            ops.push(Op::DeconvUp2 {
                off: push_param(Params {
                    w: out_w,
                    h: out_h,
                    in_ch: DIM,
                    out_ch: 8,
                    p0: 0,
                    p1: 0,
                    w_off: self.off.up2.w,
                    b_off: self.off.up2.b,
                    c_off: 0,
                    flags: FLAG_BIAS,
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::Up0,
                out: BufId::Up2,
                gx: up0_w.div_ceil(8),
                gy: up0_h.div_ceil(8),
            });

            ops.push(Op::Conv3x3Rgb {
                off: push_param(Params {
                    w: out_w,
                    h: out_h,
                    in_ch: 4,
                    out_ch: 4,
                    p0: 0,
                    p1: 0,
                    w_off: self.off.up3.w,
                    b_off: self.off.up3.b,
                    c_off: 0,
                    flags: FLAG_BIAS,
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::Up2,
                out: BufId::Out,
                gx: out_w.div_ceil(16),
                gy: out_h.div_ceil(16),
            });
        } else {
            ops.push(Op::Deconv {
                off: push_param(Params {
                    w: out_w,
                    h: out_h,
                    in_ch: DIM,
                    out_ch: 3,
                    p0: 0,
                    p1: 0,
                    w_off: self.off.up2.w,
                    b_off: self.off.up2.b,
                    c_off: 0,
                    flags: FLAG_BIAS,
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::Up0,
                out: BufId::Up2,
                gx: 1,
                gy: up0_pixels.div_ceil(64),
                gz: 4,
            });

            ops.push(Op::Conv3x3 {
                off: push_param(Params {
                    w: out_w,
                    h: out_h,
                    in_ch: 3,
                    out_ch: 3,
                    p0: 0,
                    p1: 0,
                    w_off: self.off.up3.w,
                    b_off: self.off.up3.b,
                    c_off: 0,
                    flags: FLAG_BIAS,
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::Up2,
                s2: BufId::Up2,
                out: BufId::Out,
                out2: BufId::Norm,
                gx: 1,
                gy: out_pixels.div_ceil(64),
                gz: 1,
            });
        }

        debug_assert!(pass_params.len() <= MAX_PASSES);

        {
            let mut ptr = self
                .params
                .mapped()
                .ok_or("fdat uniform buffer not mappable")?;
            let slice = unsafe { ptr.as_mut() };
            let size = std::mem::size_of::<Params>();
            for (i, prm) in pass_params.iter().enumerate() {
                let dst = &mut slice[i * PARAM_STRIDE as usize..i * PARAM_STRIDE as usize + size];
                let bytes = unsafe {
                    std::slice::from_raw_parts((prm as *const Params).cast::<u8>(), size)
                };
                dst.copy_from_slice(bytes);
            }
        }

        let scratch = self.scratch.as_ref().expect("prepared scratch");
        let buf = |id: BufId| -> &Buffer {
            match id {
                BufId::In => &scratch.buf_in,
                BufId::Unshuffled | BufId::Qkv | BufId::Up0 => &scratch.buf_up0,
                BufId::Shallow => &scratch.buf_shallow,
                BufId::GroupA => &scratch.buf_group_a,
                BufId::GroupB => &scratch.buf_group_b,
                BufId::X => &scratch.buf_x,
                BufId::Norm => &scratch.buf_norm,
                BufId::Attn => &scratch.buf_attn,
                BufId::Conv | BufId::Ffn | BufId::Up2 => &scratch.buf_ffn,
                BufId::Out => &scratch.buf_out,
            }
        };

        struct Dispatch<'a> {
            pipe: &'a ComputePipeline,
            uoff: u64,
            s0: &'a Buffer,
            s1: &'a Buffer,
            s2: &'a Buffer,
            s3: &'a Buffer,
            out: &'a Buffer,
            s4: &'a Buffer,
            out2: &'a Buffer,
            gx: u32,
            gy: u32,
            gz: u32,
        }

        let resolve_op = |op: &Op| -> Dispatch<'_> {
            let w = &self.weights;
            let n = &scratch.buf_norm;
            match *op {
                Op::Unshuffle(uoff, gx, gy) => Dispatch {
                    pipe: &self.p_unshuffle,
                    uoff,
                    s0: &scratch.buf_in,
                    s1: &scratch.buf_in,
                    s2: &scratch.buf_in,
                    s3: w,
                    out: buf(BufId::Unshuffled),
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz: 1,
                },
                Op::Conv3x3 {
                    off: uoff,
                    s0,
                    s2,
                    out,
                    out2,
                    gx,
                    gy,
                    gz,
                } => {
                    let pipe = match out {
                        BufId::Shallow => self.p_conv_first.as_ref().unwrap_or(&self.p_conv3x3),
                        _ => &self.p_conv3x3,
                    };
                    Dispatch {
                        pipe,
                        uoff,
                        s0: buf(s0),
                        s1: buf(s0),
                        s2: buf(s2),
                        s3: w,
                        out: buf(out),
                        s4: w,
                        out2: buf(out2),
                        gx,
                        gy,
                        gz,
                    }
                }
                Op::Conv3x3Rgb {
                    off: uoff,
                    s0,
                    out,
                    gx,
                    gy,
                } => Dispatch {
                    pipe: self.p_conv3x3_rgb.as_ref().unwrap(),
                    uoff,
                    s0: buf(s0),
                    s1: buf(s0),
                    s2: buf(s0),
                    s3: w,
                    out: buf(out),
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz: 1,
                },
                Op::Linear {
                    off: uoff,
                    s0,
                    s2,
                    out,
                    out2,
                    gx,
                    gy,
                    gz,
                } => {
                    let pipe = if mat {
                        match (s0, out) {
                            (BufId::Norm, BufId::Qkv) => self.p_lin_qkv.as_ref().unwrap(),
                            (BufId::Attn, BufId::Qkv) => self.p_lin_proj.as_ref().unwrap(),
                            (_, BufId::Ffn) => self.p_lin_fc1.as_ref().unwrap(),
                            _ => self.p_lin_fc2.as_ref().unwrap(),
                        }
                    } else {
                        self.p_linear.as_ref().unwrap()
                    };
                    Dispatch {
                        pipe,
                        uoff,
                        s0: buf(s0),
                        s1: buf(s0),
                        s2: buf(s2),
                        s3: w,
                        out: buf(out),
                        s4: w,
                        out2: buf(out2),
                        gx,
                        gy,
                        gz,
                    }
                }
                Op::DwConv {
                    off: uoff,
                    s0,
                    out,
                    gx,
                    gy,
                    gz,
                } => Dispatch {
                    pipe: &self.p_dwconv,
                    uoff,
                    s0: buf(s0),
                    s1: buf(s0),
                    s2: buf(s0),
                    s3: w,
                    out: buf(out),
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz,
                },
                Op::LayerNorm {
                    off: uoff,
                    s0,
                    out,
                    gx,
                    gy,
                } => Dispatch {
                    pipe: self.p_ln.as_ref().unwrap(),
                    uoff,
                    s0: buf(s0),
                    s1: buf(s0),
                    s2: buf(s0),
                    s3: w,
                    out: buf(out),
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz: 1,
                },
                Op::SpatialAttn {
                    off: uoff,
                    gx,
                    gy,
                    gz,
                } => Dispatch {
                    pipe: &self.p_spatial_attn,
                    uoff,
                    s0: buf(BufId::Qkv),
                    s1: buf(BufId::Qkv),
                    s2: buf(BufId::Qkv),
                    s3: w,
                    out: &scratch.buf_attn,
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz,
                },
                Op::ChNorm { off: uoff, gx } => Dispatch {
                    pipe: self.p_ch_norm.as_ref().unwrap(),
                    uoff,
                    s0: buf(BufId::Qkv),
                    s1: buf(BufId::Qkv),
                    s2: buf(BufId::Qkv),
                    s3: w,
                    out: &scratch.buf_small_a,
                    s4: w,
                    out2: n,
                    gx,
                    gy: 1,
                    gz: 1,
                },
                Op::ChQk {
                    off: uoff,
                    gx,
                    gy,
                    gz,
                } => Dispatch {
                    pipe: &self.p_ch_qk,
                    uoff,
                    s0: buf(BufId::Qkv),
                    s1: &scratch.buf_small_a,
                    s2: buf(BufId::Qkv),
                    s3: w,
                    out: &scratch.buf_small_b,
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz,
                },
                Op::ChSoftmax { off: uoff, gx } => Dispatch {
                    pipe: &self.p_ch_softmax,
                    uoff,
                    s0: &scratch.buf_small_b,
                    s1: &scratch.buf_small_b,
                    s2: &scratch.buf_small_b,
                    s3: w,
                    out: &scratch.buf_small_a,
                    s4: w,
                    out2: n,
                    gx,
                    gy: 1,
                    gz: 1,
                },
                Op::ChApply {
                    off: uoff,
                    gx,
                    gy,
                    gz,
                } => Dispatch {
                    pipe: &self.p_ch_apply,
                    uoff,
                    s0: buf(BufId::Qkv),
                    s1: &scratch.buf_small_a,
                    s2: buf(BufId::Qkv),
                    s3: w,
                    out: &scratch.buf_attn,
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz,
                },
                Op::AvgPool { off: uoff, gx } => Dispatch {
                    pipe: &self.p_avg_pool,
                    uoff,
                    s0: buf(BufId::Conv),
                    s1: buf(BufId::Conv),
                    s2: buf(BufId::Conv),
                    s3: w,
                    out: &scratch.buf_small_a,
                    s4: w,
                    out2: n,
                    gx,
                    gy: 1,
                    gz: 1,
                },
                Op::AimCgMlp { off: uoff } => Dispatch {
                    pipe: &self.p_aim_cg_mlp,
                    uoff,
                    s0: &scratch.buf_small_a,
                    s1: &scratch.buf_small_a,
                    s2: &scratch.buf_small_a,
                    s3: w,
                    out: &scratch.buf_small_b,
                    s4: w,
                    out2: n,
                    gx: 1,
                    gy: 1,
                    gz: 1,
                },
                Op::AimCgFuse {
                    off: uoff,
                    x_in,
                    out,
                    gx,
                    gy,
                    gz,
                } => Dispatch {
                    pipe: &self.p_aim_cg_fuse,
                    uoff,
                    s0: buf(BufId::Qkv),
                    s1: buf(BufId::Conv),
                    s2: buf(x_in),
                    s3: if mat { w } else { &scratch.buf_small_b },
                    out: buf(out),
                    s4: &scratch.buf_small_b,
                    out2: n,
                    gx,
                    gy,
                    gz,
                },
                Op::AimSgFuse {
                    off: uoff,
                    s1,
                    x_in,
                    out,
                    out2,
                    gx,
                    gy,
                } => Dispatch {
                    pipe: &self.p_aim_sg_fuse,
                    uoff,
                    s0: buf(BufId::Qkv),
                    s1: buf(s1),
                    s2: buf(x_in),
                    s3: w,
                    out: buf(out),
                    s4: w,
                    out2: buf(out2),
                    gx,
                    gy,
                    gz: 1,
                },
                Op::Deconv {
                    off: uoff,
                    s0,
                    out,
                    gx,
                    gy,
                    gz,
                } => Dispatch {
                    pipe: &self.p_deconv,
                    uoff,
                    s0: buf(s0),
                    s1: buf(s0),
                    s2: buf(s0),
                    s3: w,
                    out: buf(out),
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz,
                },
                Op::DeconvUp2 {
                    off: uoff,
                    s0,
                    out,
                    gx,
                    gy,
                } => Dispatch {
                    pipe: self.p_deconv_up2.as_ref().unwrap(),
                    uoff,
                    s0: buf(s0),
                    s1: buf(s0),
                    s2: buf(s0),
                    s3: w,
                    out: buf(out),
                    s4: w,
                    out2: n,
                    gx,
                    gy,
                    gz: 1,
                },
            }
        };

        let param_len = std::mem::size_of::<Params>() as u64;
        // Long FP32 command buffers can time out on mobile Vulkan drivers.
        // Bound individual submissions without changing the attention windows.
        let batch = if cfg!(target_os = "android") && !mat {
            if scratch.capacity == LARGE_FP32_PIXELS {
                64
            } else {
                32
            }
        } else {
            ops.len()
        };
        for group in ops.chunks(batch) {
            let mut enc = self.queue.encoder("fdat_tile");
            {
                let mut pass = enc.compute_pass(&ComputePassDesc {
                    timestamps: None,
                    label: "fdat",
                });
                for op in group {
                    let d = resolve_op(op);
                    pass.set_pipeline(d.pipe);
                    pass.bind(
                        0,
                        Bind::Uniform(self.params.slice(d.uoff..d.uoff + param_len)),
                    );
                    pass.bind(0, Bind::StorageBuffer(d.s0.slice(0..d.s0.desc().size)));
                    pass.bind(1, Bind::StorageBuffer(d.s1.slice(0..d.s1.desc().size)));
                    pass.bind(2, Bind::StorageBuffer(d.s2.slice(0..d.s2.desc().size)));
                    pass.bind(3, Bind::StorageBuffer(d.s3.slice(0..d.s3.desc().size)));
                    pass.bind(4, Bind::StorageBuffer(d.out.slice(0..d.out.desc().size)));
                    if mat {
                        pass.bind(5, Bind::StorageBuffer(d.s4.slice(0..d.s4.desc().size)));
                        pass.bind(6, Bind::StorageBuffer(d.out2.slice(0..d.out2.desc().size)));
                    }
                    pass.dispatch(d.gx, d.gy, d.gz);
                }
            }

            let ticket = self
                .queue
                .submit(enc)
                .map_err(|e| format!("FDAT GPU submit failed: {e}"))?;
            let done = self
                .queue
                .wait(ticket, Duration::from_secs(60))
                .map_err(|e| format!("FDAT GPU wait failed: {e}"))?;
            if !done {
                return Err("FDAT GPU tile timed out".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TileSpan {
    start: u32,
    len: u32,
    pad_lo: u32,
    pad_hi: u32,
}

fn axis_spans(total: u32, count: u32, pad_in: u32, blend_in: u32) -> Vec<TileSpan> {
    if count <= 1 {
        return vec![TileSpan {
            start: 0,
            len: total,
            pad_lo: 0,
            pad_hi: 0,
        }];
    }
    let tile_len = (total + (count - 1) * blend_in).div_ceil(count).min(total);
    let step = tile_len.saturating_sub(blend_in).max(1);
    (0..count)
        .map(|i| {
            let start = if i + 1 == count {
                total.saturating_sub(tile_len)
            } else {
                i * step
            };
            let len = tile_len.min(total - start);
            TileSpan {
                start,
                len,
                pad_lo: if i == 0 { 0 } else { pad_in },
                pad_hi: if i + 1 == count { 0 } else { pad_in },
            }
        })
        .collect()
}

fn compute_adaptive_tiles(
    w: u32,
    h: u32,
    scale: u32,
    pad_in: u32,
    blend_in: u32,
    max_latent_px: u32,
) -> (Vec<TileSpan>, Vec<TileSpan>) {
    let mut nx = 1u32;
    let mut ny = 1u32;
    let worst_in = |total: u32, count: u32| -> u32 {
        let len = if count <= 1 {
            total
        } else {
            (total + (count - 1) * blend_in).div_ceil(count).min(total)
        };
        let pads = match count {
            0 | 1 => 0,
            2 => pad_in,
            _ => pad_in * 2,
        };
        let mut raw = len + pads;
        if scale == 2 {
            raw += raw & 1;
        }
        raw
    };
    loop {
        let iw = worst_in(w, nx);
        let ih = worst_in(h, ny);
        let lw = if scale == 2 { iw / 2 } else { iw };
        let lh = if scale == 2 { ih / 2 } else { ih };
        if lw.saturating_mul(lh) <= max_latent_px {
            break;
        }
        if iw >= ih {
            nx += 1;
        } else {
            ny += 1;
        }
    }
    (
        axis_spans(w, nx, pad_in, blend_in),
        axis_spans(h, ny, pad_in, blend_in),
    )
}

#[inline]
fn f16_bits_to_u8(bits: u16) -> u8 {
    let v = f16_to_f32(bits).clamp(0.0, 1.0);
    (v * 255.0 + 0.5) as u8
}

// Account for the reflected border even on the outside of the image. A
// square tile forced the final row/column back over already computed pixels.
// Choose the least total work that fits the same scratch buffers instead.
fn reflected_tiles(w: u32, h: u32, scale: u32, capacity: u32) -> (Vec<TileSpan>, Vec<TileSpan>) {
    let pad = if capacity == LARGE_FP32_PIXELS {
        LARGE_FP32_PAD
    } else {
        PAD_IN_F32
    };
    let unit = if scale == 2 { 2 } else { 1 };
    let blend = BLEND_IN_F32 / unit;
    let border = 2 * pad / unit;
    let extra = border + blend;
    let width = w.div_ceil(unit);
    let height = h.div_ceil(unit);
    let count = |n: u32, capacity: u32| n.saturating_sub(blend).div_ceil(capacity - extra).max(1);
    let cost =
        |n: u32, tiles: u32| u64::from(n) + u64::from(tiles) * u64::from(extra) - u64::from(blend);
    let (nx, ny) = (extra + 1..=capacity / (extra + 1))
        .map(|x| (count(width, x), count(height, capacity / x)))
        .min_by_key(|&(nx, ny)| {
            (
                cost(width, nx) * cost(height, ny),
                u64::from(nx) * u64::from(ny),
            )
        })
        .expect("FP32 scratch fits at least one padded pixel");

    // Place seams on the unshuffle grid and divide remainders evenly.
    // Only the very last tile may need an extra reflected column or row.
    let spans = |total: u32, tiles: u32| {
        let length = total.div_ceil(unit).saturating_sub(blend);
        let start = |i: u32| ((u64::from(length) * u64::from(i)) / u64::from(tiles)) as u32 * unit;
        (0..tiles)
            .map(|i| {
                let end = if i + 1 == tiles {
                    total
                } else {
                    start(i + 1) + BLEND_IN_F32
                };
                TileSpan {
                    start: start(i),
                    len: end - start(i),
                    pad_lo: pad,
                    pad_hi: pad,
                }
            })
            .collect()
    };
    (spans(w, nx), spans(h, ny))
}

fn reflect_coord(c: i32, len: i32) -> u32 {
    if len <= 1 {
        return 0;
    }
    let mut v = c;
    loop {
        if v < 0 {
            v = -v;
        } else if v >= len {
            v = 2 * len - 2 - v;
        } else {
            return v as u32;
        }
    }
}

fn feather_weight(i: u32, len: u32, blend: u32, has_start: bool, has_end: bool) -> f32 {
    let mut w = 1.0f32;
    if has_start && i < blend {
        w = w.min((i as f32 + 0.5) / blend as f32);
    }
    if has_end && i + blend >= len {
        let d = (len - 1 - i) as f32 + 0.5;
        w = w.min(d / blend as f32);
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_helpers_cover_edges_and_reflect() {
        assert_eq!(reflect_coord(-1, 10), 1);
        assert_eq!(reflect_coord(10, 10), 8);
        assert_eq!(reflect_coord(0, 1), 0);
        assert!((f16_to_f32(0x3c00) - 1.0).abs() < 1e-6);
        assert!((f16_to_f32(0xbc00) + 1.0).abs() < 1e-6);
        assert_eq!(f32_to_f16(1.0), 0x3c00);
        assert_eq!(f32_to_f16(-1.0), 0xbc00);
        assert!((f16_to_f32(f32_to_f16(0.12345)) - 0.12345).abs() < 2e-4);
        assert_eq!(f16_bits_to_u8(f32_to_f16(0.0)), 0);
        assert_eq!(f16_bits_to_u8(f32_to_f16(1.0)), 255);
        assert_eq!(f16_bits_to_u8(f32_to_f16(-0.5)), 0);
        assert_eq!(f16_bits_to_u8(f32_to_f16(1.5)), 255);
        assert_eq!(f16_bits_to_u8(f32_to_f16(0.5)), 128);
        assert!(feather_weight(0, 64, 16, false, false) == 1.0);
        assert!(feather_weight(0, 64, 16, true, false) < 0.1);
    }

    #[test]
    fn reflected_tiles_preserve_edges_grid_and_budget() {
        for (scale, capacity, pad) in [
            (2, MAX_LATENT_PX_F32, PAD_IN_F32),
            (4, MAX_LATENT_PX_F32, PAD_IN_F32),
            (2, LARGE_FP32_PIXELS, LARGE_FP32_PAD),
        ] {
            let unit = if scale == 2 { 2 } else { 1 };
            for (w, h) in [
                (1, 1),
                (1, 513),
                (275, 275),
                (1280, 720),
                (723, 1281),
                (387, 548),
                (256, 384),
                (4096, 17),
                (2160, 3840),
            ] {
                let (xs, ys) = reflected_tiles(w, h, scale, capacity);
                let verify = |spans: &[TileSpan], total: u32| {
                    assert_eq!(spans[0].start, 0);
                    let last = spans.last().unwrap();
                    assert_eq!(last.start + last.len, total);
                    for pair in spans.windows(2) {
                        assert_eq!(pair[0].start + pair[0].len, pair[1].start + BLEND_IN_F32);
                    }
                    spans
                        .iter()
                        .map(|s| {
                            assert!(s.len > 0);
                            assert_eq!(s.start % unit, 0);
                            assert_eq!((s.pad_lo, s.pad_hi), (pad, pad));
                            (s.len + s.pad_lo + s.pad_hi).div_ceil(unit)
                        })
                        .max()
                        .unwrap()
                };
                let area = verify(&xs, w) * verify(&ys, h);
                assert!(area <= capacity);
                // Q and K planes align to eight pixels, V follows unpadded.
                assert!(area.next_multiple_of(8) * 2 + area <= 4 * capacity);
                if w == 1280 && capacity == LARGE_FP32_PIXELS {
                    assert_eq!((xs.len(), ys.len()), (2, 2));
                    assert_eq!(area, 326 * 186);
                }
                if scale == 2 && w == 1280 {
                    let sum = |spans: &[TileSpan]| {
                        spans
                            .iter()
                            .map(|s| (s.len + s.pad_lo + s.pad_hi).div_ceil(unit))
                            .sum::<u32>()
                    };
                    assert!(sum(&xs) * sum(&ys) < 15 * MAX_LATENT_PX_F32);
                }
            }
        }
    }

    #[test]
    fn adaptive_tiles_cover_full_image_within_latent_budget() {
        for &(w, h, scale, pad, blend, budget) in &[
            (801u32, 560u32, 2u32, 16u32, 8u32, MAX_LATENT_PX_MAT_DESKTOP),
            (801, 560, 4, 8, 4, MAX_LATENT_PX_MAT_DESKTOP),
            (411, 560, 4, 8, 4, MAX_LATENT_PX_MAT_COMPACT),
            (1920, 1080, 2, 16, 8, MAX_LATENT_PX_MAT_DESKTOP),
            (127, 93, 2, 16, 8, MAX_LATENT_PX_MAT_COMPACT),
        ] {
            let (xs, ys) = compute_adaptive_tiles(w, h, scale, pad, blend, budget);
            assert_eq!(xs[0].start, 0);
            assert_eq!(xs[0].pad_lo, 0);
            assert_eq!(xs.last().unwrap().pad_hi, 0);
            assert_eq!(xs.last().unwrap().start + xs.last().unwrap().len, w);
            assert_eq!(ys[0].start, 0);
            assert_eq!(ys[0].pad_lo, 0);
            assert_eq!(ys.last().unwrap().pad_hi, 0);
            assert_eq!(ys.last().unwrap().start + ys.last().unwrap().len, h);
            for pair in xs.windows(2) {
                assert!(pair[0].start + pair[0].len >= pair[1].start + blend);
            }
            for pair in ys.windows(2) {
                assert!(pair[0].start + pair[0].len >= pair[1].start + blend);
            }
            for yt in &ys {
                for xt in &xs {
                    let mut iw = xt.len + xt.pad_lo + xt.pad_hi;
                    let mut ih = yt.len + yt.pad_lo + yt.pad_hi;
                    if scale == 2 {
                        iw += iw & 1;
                        ih += ih & 1;
                    }
                    let lw = if scale == 2 { iw / 2 } else { iw };
                    let lh = if scale == 2 { ih / 2 } else { ih };
                    assert!(
                        lw * lh <= budget,
                        "{lw}x{lh} > {budget} for {w}x{h} {scale}x"
                    );
                }
            }
        }
        // 801x560 2x fits in a single tile on desktop.
        let (xs, ys) = compute_adaptive_tiles(801, 560, 2, 16, 8, MAX_LATENT_PX_MAT_DESKTOP);
        assert_eq!((xs.len(), ys.len()), (1, 1));
    }

    #[test]
    fn dense_channels_are_aligned_and_rgb_tails_are_zero() {
        let mut words = vec![99];
        let start = push_dense_f32(&mut words, 2, 2, 3, |k, i, o| (k * 100 + i * 10 + o) as f32);
        assert_eq!(start, 4);
        assert_eq!(&words[..4], &[99, 0, 0, 0]);
        assert_eq!(
            &words[4..],
            &[
                0.0f32, 1., 2., 0., 10., 11., 12., 0., 100., 101., 102., 0., 110., 111., 112., 0.
            ]
            .map(f32::to_bits),
        );
    }

    #[test]
    fn ipad_4x_requires_an_m_series_gpu() {
        for name in [
            "",
            "Apple GPU",
            "Apple A17 Pro GPU",
            "Apple Metal",
            "Apple M0",
            "Apple M3x",
        ] {
            assert_eq!(ipad_4x(name), Fdat4x::Disabled);
        }
        for name in ["Apple M1", "Apple M2 GPU"] {
            assert_eq!(ipad_4x(name), Fdat4x::Measure2x);
        }
        for name in ["Apple M3", "Apple M4 GPU", "Apple M10"] {
            assert_eq!(ipad_4x(name), Fdat4x::Ready);
        }
    }

    #[test]
    fn caps_support_fast_4x_gates_features_and_limits() {
        let base_limits = adv_gpu::Limits {
            max_image_2d: 16384,
            max_image_3d: 2048,
            max_image_layers: 2048,
            max_color_attachments: 8,
            max_color_bytes_per_sample: 128,
            max_fragment_input_components: 128,
            max_framebuffer_layers: 2048,
            max_uniform_buffer_bytes: 65536,
            max_viewports: 16,
            max_buffer_size: DESKTOP_UP0_BUFFER_BYTES,
            max_uniform_buffers: 31,
            max_sampled_images: 128,
            max_samplers: 32,
            max_storage_bindings: 31,
            max_workgroup_storage: 32_768,
            max_workgroup_invocations: 1024,
            uniform_offset_alignment: 16,
            storage_offset_alignment: 16,
            sample_counts: 0b111,
            tile: (32, 32),
            render_area_granularity: (1, 1),
            push_constant_bytes: 0,
            max_sampler_lod_bias: 0.0,
        };
        let full = Features::MATRIX_F16_8X8 | Features::SHADER_F16 | Features::SUBGROUP;

        let ok_caps = adv_gpu::Caps::from_reported_formats(base_limits, full, vec![]);
        assert_eq!(
            caps_support_fast_4x(&ok_caps),
            cfg!(not(any(target_os = "ios", target_os = "android")))
        );

        let no_matrix = adv_gpu::Caps::from_reported_formats(
            base_limits,
            Features::SHADER_F16 | Features::SUBGROUP,
            vec![],
        );
        assert!(!caps_support_fast_4x(&no_matrix));

        let no_subgroup = adv_gpu::Caps::from_reported_formats(
            base_limits,
            Features::MATRIX_F16_8X8 | Features::SHADER_F16,
            vec![],
        );
        assert!(!caps_support_fast_4x(&no_subgroup));

        let small_buf = adv_gpu::Caps::from_reported_formats(
            adv_gpu::Limits {
                max_buffer_size: DESKTOP_UP0_BUFFER_BYTES - 1,
                ..base_limits
            },
            full,
            vec![],
        );
        assert!(!caps_support_fast_4x(&small_buf));

        let small_tg = adv_gpu::Caps::from_reported_formats(
            adv_gpu::Limits {
                max_workgroup_storage: MIN_MATRIX_WORKGROUP_STORAGE - 1,
                ..base_limits
            },
            full,
            vec![],
        );
        assert!(!caps_support_fast_4x(&small_tg));
    }
}
