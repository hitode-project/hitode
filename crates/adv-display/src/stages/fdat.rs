//! Offline tiled `FDAT` (`IllustrationJaNai V3`, Fast Dual Aggregation Transformer)
//! static cover super-resolution running natively on `adv-gpu` (Metal and Vulkan)
//! with pure-Rust `.safetensors` weight loading.

use super::bindings;
use adv_gpu::encode::{Bind, ComputePassDesc};
use adv_gpu::pipeline::ComputePipelineDesc;
use adv_gpu::queue::DeviceOptions;
use adv_gpu::resource::{BufferDesc, BufferUsage, Memory};
use adv_gpu::shader::{ShaderDesc, Source, Stage};
use adv_gpu::{Buffer, ComputePipeline, Device, Queue};
use std::collections::HashMap;
use std::time::Duration;

/// Metadata for an on-demand `IllustrationJaNai V3` `2x FDAT_M` weight file.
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

const TILE_IN_2X: u32 = 272;
const TILE_IN_4X: u32 = 120;
const BLEND_IN: u32 = 8;
const PAD_IN: u32 = 16;
const MAX_IN_2X: u32 = TILE_IN_2X + PAD_IN * 2; // 304
const MAX_LATENT: u32 = MAX_IN_2X / 2; // 152 (exact multiple of 8; also == TILE_IN_4X + PAD_IN * 2)
const MAX_UP0: u32 = MAX_LATENT * 2; // 304
const MAX_OUT: u32 = MAX_LATENT * 4; // 608

const PARAM_STRIDE: u64 = 256;
const MAX_PASSES: usize = 384;

const FLAG_BIAS: u32 = 1;
const FLAG_GELU: u32 = 2;
const FLAG_RESIDUAL: u32 = 4;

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
    data: Vec<f32>,
    off: ModelOff,
}

#[derive(serde::Deserialize)]
struct TensorHeader {
    dtype: String,
    shape: Vec<usize>,
    data_offsets: [usize; 2],
}

impl PackedWeights {
    fn from_safetensors(bytes: &[u8]) -> Result<Self, String> {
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
        let blob = &bytes[data_start..];

        let read_f32 = |name: &str, expected: &[usize]| -> Result<Vec<f32>, String> {
            let th = tensors
                .get(name)
                .ok_or_else(|| format!("missing tensor {name}"))?;
            if th.shape != expected {
                return Err(format!(
                    "tensor {name} shape {:?} != expected {expected:?}",
                    th.shape
                ));
            }
            let [s, e] = th.data_offsets;
            if e > blob.len() || s > e {
                return Err(format!("tensor {name} data_offsets out of bounds"));
            }
            let slice = &blob[s..e];
            let count: usize = expected.iter().product();
            match th.dtype.as_str() {
                "F32" => {
                    if slice.len() != count * 4 {
                        return Err(format!("tensor {name} F32 byte length mismatch"));
                    }
                    let mut out = Vec::with_capacity(count);
                    for chunk in slice.chunks_exact(4) {
                        out.push(f32::from_le_bytes(chunk.try_into().unwrap()));
                    }
                    Ok(out)
                }
                "F16" => {
                    if slice.len() != count * 2 {
                        return Err(format!("tensor {name} F16 byte length mismatch"));
                    }
                    let mut out = Vec::with_capacity(count);
                    for chunk in slice.chunks_exact(2) {
                        out.push(f16_to_f32(u16::from_le_bytes(chunk.try_into().unwrap())));
                    }
                    Ok(out)
                }
                "BF16" => {
                    if slice.len() != count * 2 {
                        return Err(format!("tensor {name} BF16 byte length mismatch"));
                    }
                    let mut out = Vec::with_capacity(count);
                    for chunk in slice.chunks_exact(2) {
                        let bits = u32::from(u16::from_le_bytes(chunk.try_into().unwrap())) << 16;
                        out.push(f32::from_bits(bits));
                    }
                    Ok(out)
                }
                other => Err(format!("unsupported dtype {other} for {name}")),
            }
        };

        let mut data = Vec::with_capacity(4_200_000);
        let push_raw = |data: &mut Vec<f32>, vals: &[f32]| -> u32 {
            let off = data.len() as u32;
            data.extend_from_slice(vals);
            off
        };

        // Reorder Conv2d [oc, ic, 3, 3] -> [oc, 9, ic] for sequential inner loops.
        let push_conv3x3 =
            |data: &mut Vec<f32>, name: &str, oc: usize, ic: usize| -> Result<u32, String> {
                let raw = read_f32(name, &[oc, ic, 3, 3])?;
                let off = data.len() as u32;
                data.resize(data.len() + oc * 9 * ic, 0.0);
                let dst = &mut data[off as usize..];
                for o in 0..oc {
                    for i in 0..ic {
                        for k in 0..9 {
                            dst[(o * 9 + k) * ic + i] = raw[(o * ic + i) * 9 + k];
                        }
                    }
                }
                Ok(off)
            };

        // Reorder ConvTranspose2d [ic, oc, 4, 4] -> [oc, 16, ic].
        let push_deconv4x4 =
            |data: &mut Vec<f32>, name: &str, ic: usize, oc: usize| -> Result<u32, String> {
                let raw = read_f32(name, &[ic, oc, 4, 4])?;
                let off = data.len() as u32;
                data.resize(data.len() + oc * 16 * ic, 0.0);
                let dst = &mut data[off as usize..];
                for i in 0..ic {
                    for o in 0..oc {
                        for k in 0..16 {
                            dst[(o * 16 + k) * ic + i] = raw[(i * oc + o) * 16 + k];
                        }
                    }
                }
                Ok(off)
            };

        let dim = DIM as usize;
        let ffn_mid = FFN_MID as usize;
        let aim_mid = AIM_MID as usize;
        let nh = NUM_HEADS as usize;
        let ws2 = (WINDOW_SIZE * WINDOW_SIZE) as usize;

        let (scale, conv_first) = if tensors.contains_key("conv_first.1.weight") {
            (
                2u32,
                LayerOff {
                    w: push_conv3x3(&mut data, "conv_first.1.weight", dim, 12)?,
                    b: push_raw(&mut data, &read_f32("conv_first.1.bias", &[dim])?),
                },
            )
        } else {
            (
                4u32,
                LayerOff {
                    w: push_conv3x3(&mut data, "conv_first.weight", dim, 3)?,
                    b: push_raw(&mut data, &read_f32("conv_first.bias", &[dim])?),
                },
            )
        };

        let mut groups_vec = Vec::with_capacity(NUM_GROUPS);
        for g in 0..NUM_GROUPS {
            let mut blocks_vec = Vec::with_capacity(BLOCKS_PER_GROUP);
            for b in 0..BLOCKS_PER_GROUP {
                let pfx = format!("groups.{g}.blocks.{b}");
                let n1 = LayerOff {
                    w: push_raw(&mut data, &read_f32(&format!("{pfx}.n1.weight"), &[dim])?),
                    b: push_raw(&mut data, &read_f32(&format!("{pfx}.n1.bias"), &[dim])?),
                };
                let qkv = push_raw(
                    &mut data,
                    &read_f32(&format!("{pfx}.attn.qkv.weight"), &[dim * 3, dim])?,
                );
                let attn = if b % 2 == 0 {
                    AttnKind::Spatial {
                        bias: push_raw(
                            &mut data,
                            &read_f32(&format!("{pfx}.attn.bias"), &[nh, ws2, ws2])?,
                        ),
                    }
                } else {
                    AttnKind::Channel {
                        temp: push_raw(
                            &mut data,
                            &read_f32(&format!("{pfx}.attn.temp"), &[nh, 1, 1])?,
                        ),
                    }
                };
                let proj = LayerOff {
                    w: push_raw(
                        &mut data,
                        &read_f32(&format!("{pfx}.attn.proj.weight"), &[dim, dim])?,
                    ),
                    b: push_raw(
                        &mut data,
                        &read_f32(&format!("{pfx}.attn.proj.bias"), &[dim])?,
                    ),
                };
                let conv = push_raw(
                    &mut data,
                    &read_f32(&format!("{pfx}.conv.0.weight"), &[dim, 1, 3, 3])?,
                );
                let cg1 = push_raw(
                    &mut data,
                    &read_f32(&format!("{pfx}.inter.cg.1.weight"), &[aim_mid, dim, 1, 1])?,
                );
                let cg3 = push_raw(
                    &mut data,
                    &read_f32(&format!("{pfx}.inter.cg.3.weight"), &[dim, aim_mid, 1, 1])?,
                );
                let sg = push_raw(
                    &mut data,
                    &read_f32(&format!("{pfx}.inter.sg.0.weight"), &[1, dim, 1, 1])?,
                );
                let n2 = LayerOff {
                    w: push_raw(&mut data, &read_f32(&format!("{pfx}.n2.weight"), &[dim])?),
                    b: push_raw(&mut data, &read_f32(&format!("{pfx}.n2.bias"), &[dim])?),
                };
                let fc1 = push_raw(
                    &mut data,
                    &read_f32(&format!("{pfx}.ffn.fc1.weight"), &[ffn_mid, dim])?,
                );
                let smix = push_raw(
                    &mut data,
                    &read_f32(&format!("{pfx}.ffn.smix.weight"), &[ffn_mid, 1, 3, 3])?,
                );
                let fc2 = push_raw(
                    &mut data,
                    &read_f32(&format!("{pfx}.ffn.fc2.weight"), &[dim, ffn_mid])?,
                );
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
            let conv = push_conv3x3(&mut data, &format!("groups.{g}.conv.weight"), dim, dim)?;
            groups_vec.push(GroupOff {
                blocks: blocks_vec.try_into().ok().unwrap(),
                conv,
            });
        }

        let conv_after = push_conv3x3(&mut data, "conv_after.weight", dim, dim)?;
        let up0 = LayerOff {
            w: push_deconv4x4(&mut data, "upsampler.0.weight", dim, dim)?,
            b: push_raw(&mut data, &read_f32("upsampler.0.bias", &[dim])?),
        };
        let up2 = LayerOff {
            w: push_deconv4x4(&mut data, "upsampler.2.weight", dim, 3)?,
            b: push_raw(&mut data, &read_f32("upsampler.2.bias", &[3])?),
        };
        let up3 = LayerOff {
            w: push_conv3x3(&mut data, "upsampler.3.weight", 3, 3)?,
            b: push_raw(&mut data, &read_f32("upsampler.3.bias", &[3])?),
        };

        Ok(Self {
            data,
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

/// Reusable `adv-gpu` tiled 2× `FDAT_M` (`IllustrationJaNai V3`) cover upscaler.
pub struct FdatUpscaler {
    queue: Queue,
    p_unshuffle: ComputePipeline,
    p_conv3x3: ComputePipeline,
    p_linear: ComputePipeline,
    p_dwconv: ComputePipeline,
    p_ln: ComputePipeline,
    p_spatial_attn: ComputePipeline,
    p_ch_norm: ComputePipeline,
    p_ch_qk: ComputePipeline,
    p_ch_softmax: ComputePipeline,
    p_ch_apply: ComputePipeline,
    p_avg_pool: ComputePipeline,
    p_aim_cg_mlp: ComputePipeline,
    p_aim_cg_fuse: ComputePipeline,
    p_aim_sg_fuse: ComputePipeline,
    p_deconv: ComputePipeline,

    weights: Buffer,
    params: Buffer,
    buf_in: Buffer,
    buf_unshuffled: Buffer,
    buf_shallow: Buffer,
    buf_group_in: Buffer,
    buf_x: Buffer,
    buf_norm: Buffer,
    buf_qkv: Buffer,
    buf_attn: Buffer,
    buf_conv: Buffer,
    buf_ffn: Buffer,
    buf_small_a: Buffer,
    buf_small_b: Buffer,
    buf_up0: Buffer,
    buf_up2: Buffer,
    buf_out: Buffer,

    off: ModelOff,
}

impl FdatUpscaler {
    /// Load `2x_IllustrationJaNai_V3*_FDAT_M_unshuffle*.safetensors` bytes and allocate
    /// tiled GPU scratch buffers on `adv-gpu`.
    pub fn from_safetensors(bytes: &[u8]) -> Result<Self, String> {
        let packed = PackedWeights::from_safetensors(bytes)?;
        let (device, queue) = Device::open(&DeviceOptions::default())
            .map_err(|e| format!("failed to open adv-gpu device for FDAT: {e}"))?;

        let shader = device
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

        let make_pipe = |entry: &'static str| -> Result<ComputePipeline, String> {
            let ep = shader
                .entry(entry, Stage::Compute)
                .map_err(|e| format!("missing FDAT entry {entry}: {e}"))?;
            device
                .create_compute_pipeline(
                    &ComputePipelineDesc {
                        label: entry,
                        entry: ep,
                        bindings: bindings::FDAT.to_vec(),
                    },
                    None,
                )
                .map_err(|e| format!("failed to create FDAT pipeline {entry}: {e}"))
        };

        let p_unshuffle = make_pipe("pixel_unshuffle_2x")?;
        let p_conv3x3 = make_pipe("conv2d_3x3")?;
        let p_linear = make_pipe("linear_1x1")?;
        let p_dwconv = make_pipe("dwconv_3x3")?;
        let p_ln = make_pipe("layer_norm")?;
        let p_spatial_attn = make_pipe("spatial_window_attn")?;
        let p_ch_norm = make_pipe("channel_l2_norm")?;
        let p_ch_qk = make_pipe("channel_qk_dot")?;
        let p_ch_softmax = make_pipe("channel_softmax")?;
        let p_ch_apply = make_pipe("channel_apply")?;
        let p_avg_pool = make_pipe("global_avg_pool")?;
        let p_aim_cg_mlp = make_pipe("aim_cg_mlp")?;
        let p_aim_cg_fuse = make_pipe("aim_cg_fuse")?;
        let p_aim_sg_fuse = make_pipe("aim_sg_fuse")?;
        let p_deconv = make_pipe("conv_transpose2d_4x4_s2")?;

        let storage_buf =
            |label: &'static str, elems: usize, memory: Memory| -> Result<Buffer, String> {
                device
                    .create_buffer(&BufferDesc {
                        label,
                        size: (elems * 4).max(256) as u64,
                        usage: BufferUsage::STORAGE,
                        memory,
                    })
                    .map_err(|e| format!("failed to allocate FDAT buffer {label}: {e}"))
            };

        let weights = storage_buf("fdat_weights", packed.data.len(), Memory::Upload)?;
        {
            let mut ptr = weights.mapped().ok_or("fdat weights buffer not mappable")?;
            let slice = unsafe { ptr.as_mut() };
            for (dst, &val) in slice.chunks_exact_mut(4).zip(packed.data.iter()) {
                dst.copy_from_slice(&val.to_le_bytes());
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

        let latent_px = (MAX_LATENT * MAX_LATENT) as usize;
        let in_px = (MAX_IN_2X * MAX_IN_2X) as usize;
        let up0_px = (MAX_UP0 * MAX_UP0) as usize;
        let out_px = (MAX_OUT * MAX_OUT) as usize;
        let dim = DIM as usize;

        let buf_in = storage_buf("fdat_in", in_px * 3, Memory::Upload)?;
        let buf_unshuffled = storage_buf("fdat_unshuffled", latent_px * 12, Memory::Device)?;
        let buf_shallow = storage_buf("fdat_shallow", latent_px * dim, Memory::Device)?;
        let buf_group_in = storage_buf("fdat_group_in", latent_px * dim, Memory::Device)?;
        let buf_x = storage_buf("fdat_x", latent_px * dim, Memory::Device)?;
        let buf_norm = storage_buf("fdat_norm", latent_px * dim, Memory::Device)?;
        let buf_qkv = storage_buf("fdat_qkv", latent_px * dim * 3, Memory::Device)?;
        let buf_attn = storage_buf("fdat_attn", latent_px * dim, Memory::Device)?;
        let buf_conv = storage_buf("fdat_conv", latent_px * dim, Memory::Device)?;
        let buf_ffn = storage_buf("fdat_ffn", latent_px * FFN_MID as usize, Memory::Device)?;
        let buf_small_a = storage_buf("fdat_small_a", 4096, Memory::Device)?;
        let buf_small_b = storage_buf("fdat_small_b", 4096, Memory::Device)?;
        let buf_up0 = storage_buf("fdat_up0", up0_px * dim, Memory::Device)?;
        let buf_up2 = storage_buf("fdat_up2", out_px * 3, Memory::Device)?;
        let buf_out = storage_buf("fdat_out", out_px * 3, Memory::Readback)?;

        Ok(Self {
            queue,
            p_unshuffle,
            p_conv3x3,
            p_linear,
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
            weights,
            params,
            buf_in,
            buf_unshuffled,
            buf_shallow,
            buf_group_in,
            buf_x,
            buf_norm,
            buf_qkv,
            buf_attn,
            buf_conv,
            buf_ffn,
            buf_small_a,
            buf_small_b,
            buf_up0,
            buf_up2,
            buf_out,
            off: packed.off,
        })
    }

    /// Native scale factor of the loaded checkpoint (`2` or `4`).
    pub fn scale(&self) -> u32 {
        self.off.scale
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
        let tile_in = if scale == 2 { TILE_IN_2X } else { TILE_IN_4X };
        let out_w = w * scale;
        let out_h = h * scale;
        let out_pixels = (out_w as usize) * (out_h as usize);
        let mut accum = vec![0.0f32; out_pixels * 3];
        let mut weight_sum = vec![0.0f32; out_pixels];

        let step = tile_in - BLEND_IN;
        let xs = tile_starts(w, tile_in, step);
        let ys = tile_starts(h, tile_in, step);

        for &ty in &ys {
            let tile_h = (h - ty).min(tile_in);
            for &tx in &xs {
                let tile_w = (w - tx).min(tile_in);

                let mut in_w = tile_w + PAD_IN * 2;
                let mut in_h = tile_h + PAD_IN * 2;
                if scale == 2 {
                    in_w += in_w & 1;
                    in_h += in_h & 1;
                }

                // Fill input tile HWC with reflect padding at image borders.
                {
                    let mut ptr = self
                        .buf_in
                        .mapped()
                        .ok_or("fdat input buffer not mappable")?;
                    let slice = unsafe { ptr.as_mut() };
                    let mut idx = 0usize;
                    for iy in 0..in_h {
                        let sy = reflect_coord(ty as i32 + iy as i32 - PAD_IN as i32, h as i32);
                        for ix in 0..in_w {
                            let sx = reflect_coord(tx as i32 + ix as i32 - PAD_IN as i32, w as i32);
                            let src = ((sy as usize) * (w as usize) + (sx as usize)) * 3;
                            for c in 0..3 {
                                let v = f32::from(rgb[src + c]) * (1.0 / 255.0);
                                slice[idx..idx + 4].copy_from_slice(&v.to_le_bytes());
                                idx += 4;
                            }
                        }
                    }
                }

                self.run_tile(in_w, in_h)?;

                let out_ptr = self
                    .buf_out
                    .mapped()
                    .ok_or("fdat output buffer not mappable")?;
                let out_slice = unsafe { out_ptr.as_ref() };
                let tile_out_w = in_w * scale;
                let ox0 = tx * scale;
                let oy0 = ty * scale;
                let valid_w = tile_w * scale;
                let valid_h = tile_h * scale;
                let pad_out = PAD_IN * scale;
                let blend_out = BLEND_IN * scale;
                let has_left = tx > 0;
                let has_right = tx + tile_w < w;
                let has_top = ty > 0;
                let has_bottom = ty + tile_h < h;

                for dy in 0..valid_h {
                    let wy = feather_weight(dy, valid_h, blend_out, has_top, has_bottom);
                    let src_y = pad_out + dy;
                    let dst_y = oy0 + dy;
                    for dx in 0..valid_w {
                        let wx = feather_weight(dx, valid_w, blend_out, has_left, has_right);
                        let wt = wx * wy;
                        let src_px = ((src_y as usize) * (tile_out_w as usize)
                            + (pad_out + dx) as usize)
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
        for px in rgba.chunks_exact(4) {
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

        // Pre-populate uniform buffer indices while recording passes.
        // We record into a command encoder after writing all uniform slots in one flush.
        enum Op {
            Unshuffle(u64, u32, u32),
            Conv3x3 {
                off: u64,
                s0: BufId,
                s2: BufId,
                out: BufId,
                gx: u32,
                gy: u32,
                gz: u32,
            },
            Linear {
                off: u64,
                s0: BufId,
                s2: BufId,
                out: BufId,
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
                x_in: BufId,
                out: BufId,
                gx: u32,
            },
            Deconv {
                off: u64,
                s0: BufId,
                out: BufId,
                gx: u32,
                gy: u32,
                gz: u32,
            },
        }

        #[derive(Clone, Copy)]
        enum BufId {
            In,
            Unshuffled,
            Shallow,
            GroupIn,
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

        let mut ops: Vec<Op> = Vec::with_capacity(300);

        if scale == 2 {
            // 1. PixelUnshuffle(2): buf_in -> buf_unshuffled
            ops.push(Op::Unshuffle(
                push_param(Params {
                    w: lw,
                    h: lh,
                    in_ch: 3,
                    out_ch: 12,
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

            // 2. conv_first.1: buf_unshuffled [12] -> buf_shallow [120]
            ops.push(Op::Conv3x3 {
                off: push_param(Params {
                    w: lw,
                    h: lh,
                    in_ch: 12,
                    out_ch: DIM,
                    p0: 0,
                    p1: 0,
                    w_off: self.off.conv_first.w,
                    b_off: self.off.conv_first.b,
                    c_off: 0,
                    flags: FLAG_BIAS,
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::Unshuffled,
                s2: BufId::Unshuffled,
                out: BufId::Shallow,
                gx: DIM.div_ceil(16),
                gy: l_pixels.div_ceil(16),
                gz: 1,
            });
        } else {
            // Direct 4x: conv_first on RGB input buf_in [3] -> buf_shallow [120]
            ops.push(Op::Conv3x3 {
                off: push_param(Params {
                    w: lw,
                    h: lh,
                    in_ch: 3,
                    out_ch: DIM,
                    p0: 0,
                    p1: 0,
                    w_off: self.off.conv_first.w,
                    b_off: self.off.conv_first.b,
                    c_off: 0,
                    flags: FLAG_BIAS,
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::In,
                s2: BufId::In,
                out: BufId::Shallow,
                gx: DIM.div_ceil(16),
                gy: l_pixels.div_ceil(16),
                gz: 1,
            });
        }

        // Current group input starts at buf_shallow for group 0, then buf_group_in for groups 1..3.
        let mut cur_group_src = BufId::Shallow;

        for g in 0..NUM_GROUPS {
            let grp = &self.off.groups[g];
            let mut cur_x = cur_group_src;

            for b in 0..BLOCKS_PER_GROUP {
                let blk = &grp.blocks[b];
                // n1: LayerNorm(cur_x) -> buf_norm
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
                });

                // qkv: Linear(buf_norm, 120 -> 360) -> buf_qkv
                ops.push(Op::Linear {
                    off: push_param(Params {
                        w: lw,
                        h: lh,
                        in_ch: DIM,
                        out_ch: DIM * 3,
                        p0: 0,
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
                    gx: (DIM * 3).div_ceil(16),
                    gy: l_pixels.div_ceil(16),
                    gz: 1,
                });

                // Attention: buf_qkv -> buf_attn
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
                            gx: DIM * 2,
                        });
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
                            gx: HEAD_DIM / 5,
                            gy: HEAD_DIM / 6,
                            gz: NUM_HEADS,
                        });
                        ops.push(Op::ChSoftmax {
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
                            gx: wg_l.0,
                            gy: wg_l.1,
                            gz: DIM,
                        });
                    }
                }

                // proj: Linear(buf_attn -> buf_qkv[0..dim], bias). Reuse buf_qkv as attn_proj output!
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
                    gx: DIM.div_ceil(16),
                    gy: l_pixels.div_ceil(16),
                    gz: 1,
                });

                // Parallel depthwise conv + GELU on n1 (buf_norm) -> buf_conv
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
                    gx: wg_l.0,
                    gy: wg_l.1,
                    gz: DIM,
                });

                // AIM + residual add into buf_attn (never aliases cur_x!)
                // Wait: cur_x is Shallow/GroupIn/X, so writing fused x1 to buf_attn is always disjoint!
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
                            gx: DIM,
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
                                w_off: 0,
                                b_off: 0,
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            x_in: cur_x,
                            out: BufId::Attn,
                            gx: wg_l.0,
                            gy: wg_l.1,
                            gz: DIM,
                        });
                    }
                    AttnKind::Channel { .. } => {
                        ops.push(Op::AimSgFuse {
                            off: push_param(Params {
                                w: lw,
                                h: lh,
                                in_ch: DIM,
                                out_ch: DIM,
                                p0: 0,
                                p1: 0,
                                w_off: blk.sg,
                                b_off: 0,
                                c_off: 0,
                                flags: 0,
                                _pad0: 0,
                                _pad1: 0,
                            }),
                            x_in: cur_x,
                            out: BufId::Attn,
                            gx: l_pixels.div_ceil(64),
                        });
                    }
                }

                // n2: LayerNorm(buf_attn) -> buf_norm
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
                });

                // fc1 + GELU: buf_norm [120] -> buf_ffn [240]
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
                    s0: BufId::Norm,
                    s2: BufId::Norm,
                    out: BufId::Ffn,
                    gx: FFN_MID.div_ceil(16),
                    gy: l_pixels.div_ceil(16),
                    gz: 1,
                });

                // smix: depthwise 3x3 on buf_ffn [240] -> buf_qkv [240] (buf_qkv holds 360ch!)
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
                    gx: wg_l.0,
                    gy: wg_l.1,
                    gz: FFN_MID,
                });

                // fc2 + residual(buf_attn) -> buf_x
                ops.push(Op::Linear {
                    off: push_param(Params {
                        w: lw,
                        h: lh,
                        in_ch: FFN_MID,
                        out_ch: DIM,
                        p0: 0,
                        p1: 0,
                        w_off: blk.fc2,
                        b_off: 0,
                        c_off: 0,
                        flags: FLAG_RESIDUAL,
                        _pad0: 0,
                        _pad1: 0,
                    }),
                    s0: BufId::Qkv,
                    s2: BufId::Attn,
                    out: BufId::X,
                    gx: DIM.div_ceil(16),
                    gy: l_pixels.div_ceil(16),
                    gz: 1,
                });

                cur_x = BufId::X;
            }

            // Group tail conv + residual(cur_group_src) -> next group input (or buf_attn for last group)
            let grp_out = if g + 1 < NUM_GROUPS {
                // Group 0: cur_group_src=Shallow -> write GroupIn
                // Group 1: cur_group_src=GroupIn -> write Attn (wait: Attn is overwritten in next group!)
                // So ping-pong cleanly between GroupIn and Conv? No, Conv is overwritten!
                // Wait: after group ends, cur_x is in BufId::X, so we can write grp_out to BufId::Attn
                // and for g==1..2 we need a buffer NOT overwritten by blocks:
                // Let's check: only Shallow and GroupIn are preserved across blocks!
                // Wait: Shallow must be preserved until conv_after!
                // So inside group g > 0, cur_group_src == GroupIn, and at end of group g,
                // conv(BufId::X) + GroupIn -> write into BufId::Norm, wait no: can't write GroupIn while reading GroupIn!
                // Solution: write grp_out into BufId::Attn, then at start of group g+1, no wait:
                // Even simpler: in group g, blocks only read cur_group_src on block 0, and NEVER write GroupIn!
                // Wait: at the end of group g, we DO read cur_group_src (`s2 = cur_group_src`)!
                // So if `cur_group_src == GroupIn`, we can't ALSO set `out = GroupIn`!
                // Instead, write `conv(X) + GroupIn` to `BufId::Attn` (when g is odd), and keep `cur_group_src`?
                // NO, `Attn` is written during block 0 of next group!
                // Wait: what if `buf_conv` is NOT used? No, `buf_conv` is written during block 0.
                // Actually: on the VERY LAST step of group g, `buf_up0` (size 240*240*120 = 4× latent!) is 100% UNUSED until the upsampler!!
                // Using `BufId::GroupIn` for even `g` and `BufId::Up0` for odd `g` gives ZERO aliasing AND ZERO extra VRAM!!
                if g % 2 == 0 {
                    BufId::GroupIn
                } else {
                    BufId::Up0
                }
            } else {
                BufId::Attn
            };

            ops.push(Op::Conv3x3 {
                off: push_param(Params {
                    w: lw,
                    h: lh,
                    in_ch: DIM,
                    out_ch: DIM,
                    p0: 0,
                    p1: 0,
                    w_off: grp.conv,
                    b_off: 0,
                    c_off: 0,
                    flags: FLAG_RESIDUAL,
                    _pad0: 0,
                    _pad1: 0,
                }),
                s0: BufId::X,
                s2: cur_group_src,
                out: grp_out,
                gx: DIM.div_ceil(16),
                gy: l_pixels.div_ceil(16),
                gz: 1,
            });
            cur_group_src = grp_out;
        }

        // conv_after(cur_group_src) + buf_shallow -> buf_x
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
            gx: DIM.div_ceil(16),
            gy: l_pixels.div_ceil(16),
            gz: 1,
        });

        // upsampler.0 + GELU: ConvTranspose2d(120 -> 120, k=4, s=2): [lw, lh] -> [up0_w, up0_h] in buf_up0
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
            gx: DIM.div_ceil(16),
            gy: l_pixels.div_ceil(16),
            gz: 4,
        });

        // upsampler.2: ConvTranspose2d(120 -> 3, k=4, s=2): [up0_w, up0_h] -> [out_w, out_h] in buf_up2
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
            gy: up0_pixels.div_ceil(16),
            gz: 4,
        });

        // upsampler.3: Conv2d(3 -> 3, k=3): buf_up2 -> buf_out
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
            gx: 1,
            gy: out_pixels.div_ceil(16),
            gz: 1,
        });

        debug_assert!(pass_params.len() <= MAX_PASSES);

        // Flush all pass uniforms in one batch.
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

        let buf = |id: BufId| -> &Buffer {
            match id {
                BufId::In => &self.buf_in,
                BufId::Unshuffled => &self.buf_unshuffled,
                BufId::Shallow => &self.buf_shallow,
                BufId::GroupIn => &self.buf_group_in,
                BufId::X => &self.buf_x,
                BufId::Norm => &self.buf_norm,
                BufId::Qkv => &self.buf_qkv,
                BufId::Attn => &self.buf_attn,
                BufId::Conv => &self.buf_conv,
                BufId::Ffn => &self.buf_ffn,
                BufId::Up0 => &self.buf_up0,
                BufId::Up2 => &self.buf_up2,
                BufId::Out => &self.buf_out,
            }
        };

        let mut enc = self.queue.encoder("fdat_tile");
        let param_len = std::mem::size_of::<Params>() as u64;
        {
            let mut pass = enc.compute_pass(&ComputePassDesc {
                timestamps: None,
                label: "fdat",
            });
            let mut dispatch = |pipe: &ComputePipeline,
                                uoff: u64,
                                s0: &Buffer,
                                s1: &Buffer,
                                s2: &Buffer,
                                s3: &Buffer,
                                out: &Buffer,
                                gx: u32,
                                gy: u32,
                                gz: u32| {
                pass.set_pipeline(pipe);
                pass.bind(0, Bind::Uniform(self.params.slice(uoff..uoff + param_len)));
                pass.bind(0, Bind::StorageBuffer(s0.slice(0..s0.desc().size)));
                pass.bind(1, Bind::StorageBuffer(s1.slice(0..s1.desc().size)));
                pass.bind(2, Bind::StorageBuffer(s2.slice(0..s2.desc().size)));
                pass.bind(3, Bind::StorageBuffer(s3.slice(0..s3.desc().size)));
                pass.bind(4, Bind::StorageBuffer(out.slice(0..out.desc().size)));
                pass.dispatch(gx, gy, gz);
            };

            let w = &self.weights;
            for op in ops {
                match op {
                    Op::Unshuffle(off, gx, gy) => {
                        dispatch(
                            &self.p_unshuffle,
                            off,
                            &self.buf_in,
                            &self.buf_in,
                            &self.buf_in,
                            w,
                            &self.buf_unshuffled,
                            gx,
                            gy,
                            1,
                        );
                    }
                    Op::Conv3x3 {
                        off,
                        s0,
                        s2,
                        out,
                        gx,
                        gy,
                        gz,
                    } => {
                        let b0 = buf(s0);
                        let b2 = buf(s2);
                        dispatch(&self.p_conv3x3, off, b0, b0, b2, w, buf(out), gx, gy, gz);
                    }
                    Op::Linear {
                        off,
                        s0,
                        s2,
                        out,
                        gx,
                        gy,
                        gz,
                    } => {
                        let b0 = buf(s0);
                        let b2 = buf(s2);
                        dispatch(&self.p_linear, off, b0, b0, b2, w, buf(out), gx, gy, gz);
                    }
                    Op::DwConv {
                        off,
                        s0,
                        out,
                        gx,
                        gy,
                        gz,
                    } => {
                        let b0 = buf(s0);
                        dispatch(&self.p_dwconv, off, b0, b0, b0, w, buf(out), gx, gy, gz);
                    }
                    Op::LayerNorm { off, s0, out, gx } => {
                        let b0 = buf(s0);
                        dispatch(&self.p_ln, off, b0, b0, b0, w, buf(out), gx, 1, 1);
                    }
                    Op::SpatialAttn { off, gx, gy, gz } => {
                        dispatch(
                            &self.p_spatial_attn,
                            off,
                            &self.buf_qkv,
                            &self.buf_qkv,
                            &self.buf_qkv,
                            w,
                            &self.buf_attn,
                            gx,
                            gy,
                            gz,
                        );
                    }
                    Op::ChNorm { off, gx } => {
                        dispatch(
                            &self.p_ch_norm,
                            off,
                            &self.buf_qkv,
                            &self.buf_qkv,
                            &self.buf_qkv,
                            w,
                            &self.buf_small_a,
                            gx,
                            1,
                            1,
                        );
                    }
                    Op::ChQk { off, gx, gy, gz } => {
                        dispatch(
                            &self.p_ch_qk,
                            off,
                            &self.buf_qkv,
                            &self.buf_small_a,
                            &self.buf_qkv,
                            w,
                            &self.buf_small_b,
                            gx,
                            gy,
                            gz,
                        );
                    }
                    Op::ChSoftmax { off, gx } => {
                        dispatch(
                            &self.p_ch_softmax,
                            off,
                            &self.buf_small_b,
                            &self.buf_small_b,
                            &self.buf_small_b,
                            w,
                            &self.buf_small_a,
                            gx,
                            1,
                            1,
                        );
                    }
                    Op::ChApply { off, gx, gy, gz } => {
                        dispatch(
                            &self.p_ch_apply,
                            off,
                            &self.buf_qkv,
                            &self.buf_small_a,
                            &self.buf_qkv,
                            w,
                            &self.buf_attn,
                            gx,
                            gy,
                            gz,
                        );
                    }
                    Op::AvgPool { off, gx } => {
                        dispatch(
                            &self.p_avg_pool,
                            off,
                            &self.buf_conv,
                            &self.buf_conv,
                            &self.buf_conv,
                            w,
                            &self.buf_small_a,
                            gx,
                            1,
                            1,
                        );
                    }
                    Op::AimCgMlp { off } => {
                        dispatch(
                            &self.p_aim_cg_mlp,
                            off,
                            &self.buf_small_a,
                            &self.buf_small_a,
                            &self.buf_small_a,
                            w,
                            &self.buf_small_b,
                            1,
                            1,
                            1,
                        );
                    }
                    Op::AimCgFuse {
                        off,
                        x_in,
                        out,
                        gx,
                        gy,
                        gz,
                    } => {
                        dispatch(
                            &self.p_aim_cg_fuse,
                            off,
                            &self.buf_qkv,
                            &self.buf_conv,
                            buf(x_in),
                            &self.buf_small_b,
                            buf(out),
                            gx,
                            gy,
                            gz,
                        );
                    }
                    Op::AimSgFuse { off, x_in, out, gx } => {
                        dispatch(
                            &self.p_aim_sg_fuse,
                            off,
                            &self.buf_qkv,
                            &self.buf_conv,
                            buf(x_in),
                            w,
                            buf(out),
                            gx,
                            1,
                            1,
                        );
                    }
                    Op::Deconv {
                        off,
                        s0,
                        out,
                        gx,
                        gy,
                        gz,
                    } => {
                        let b0 = buf(s0);
                        dispatch(&self.p_deconv, off, b0, b0, b0, w, buf(out), gx, gy, gz);
                    }
                }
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
        Ok(())
    }
}

fn tile_starts(len: u32, tile: u32, step: u32) -> Vec<u32> {
    if len <= tile {
        return vec![0];
    }
    let mut starts = Vec::new();
    let mut pos = 0;
    while pos + tile < len {
        starts.push(pos);
        pos += step;
    }
    starts.push(len - tile);
    starts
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
        assert_eq!(tile_starts(100, 272, 264), vec![0]);
        assert_eq!(tile_starts(509, 272, 264), vec![0, 237]);
        assert_eq!(reflect_coord(-1, 10), 1);
        assert_eq!(reflect_coord(10, 10), 8);
        assert_eq!(reflect_coord(0, 1), 0);
        assert!((f16_to_f32(0x3c00) - 1.0).abs() < 1e-6);
        assert!((f16_to_f32(0xbc00) + 1.0).abs() < 1e-6);
        assert!(feather_weight(0, 64, 16, false, false) == 1.0);
        assert!(feather_weight(0, 64, 16, true, false) < 0.1);
    }
}
