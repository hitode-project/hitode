// Extreme-performance tiled FDAT (IllustrationJaNai V3) super-resolution kernels
// using 128-bit vec4<u32> (8x f16 / 4x f32) aligned storage buffers, head_dim padded
// 30->32, zero-tail BK=40/32/24 & BN=128/120 cooperative-matrix GEMMs, fused
// smix+fc2+residual+LayerNorm, fused AIM+LayerNorm, 2D spatial halo conv/deconv,
// and 16-lane butterfly subgroup reductions.

enable f16;
enable wgpu_cooperative_matrix;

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

@group(0) @binding(0) var<uniform> p: Params;
@group(3) @binding(0) var<storage, read> s0: array<vec4<u32>>;
@group(3) @binding(1) var<storage, read> s1: array<vec4<u32>>;
@group(3) @binding(2) var<storage, read> s2: array<vec4<u32>>;
@group(3) @binding(3) var<storage, read> s3: array<vec4<u32>>;
@group(3) @binding(4) var<storage, read_write> out_buf: array<vec4<u32>>;
@group(3) @binding(5) var<storage, read> s4: array<vec4<u32>>;
@group(3) @binding(6) var<storage, read_write> out2_buf: array<vec4<u32>>;

const FLAG_BIAS: u32 = 1u;
const FLAG_GELU: u32 = 2u;
const FLAG_RESIDUAL: u32 = 4u;
const FLAG_OUT_LN: u32 = 8u;

const SPLIT_N: u32 = 32u;

fn load2h(u: u32) -> vec2<f16> {
    return vec2<f16>(unpack2x16float(u));
}

fn store2h(v: vec2<f16>) -> u32 {
    return pack2x16float(vec2<f32>(v));
}

fn erf_approx(x: f32) -> f32 {
    let s = select(-1.0, 1.0, x >= 0.0);
    let a = abs(x);
    let t = 1.0 / (1.0 + 0.3275911 * a);
    let poly = ((((1.061405429 * t - 1.453152027) * t + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t;
    return s * (1.0 - poly * exp(-a * a));
}

fn gelu(x: f32) -> f32 {
    return 0.5 * x * (1.0 + erf_approx(x * 0.7071067811865475));
}

fn gelu2(v: vec2<f32>) -> vec2<f32> {
    return vec2<f32>(gelu(v.x), gelu(v.y));
}

fn sigmoid(x: f32) -> f32 {
    return 1.0 / (1.0 + exp(-x));
}

// 16-lane butterfly sum (works identically on subgroup_size 16, 32, and 64!).
fn warp_sum16(val: f32) -> f32 {
    var x = val;
    x = x + subgroupShuffleXor(x, 8u);
    x = x + subgroupShuffleXor(x, 4u);
    x = x + subgroupShuffleXor(x, 2u);
    x = x + subgroupShuffleXor(x, 1u);
    return x;
}

// ============================================================================
// PixelUnshuffle(2): [2*h, 2*w, 8] (1 vec4/px: RG, B0, 0, 0) -> [h, w, 16] (2 vec4/px)
// ============================================================================
@compute @workgroup_size(8, 8, 1)
fn pixel_unshuffle_2x(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    if x >= p.w || y >= p.h {
        return;
    }
    let in_w = p.w * 2u;
    let v00 = s0[(y * 2u) * in_w + (x * 2u)];
    let v01 = s0[(y * 2u) * in_w + (x * 2u + 1u)];
    let v10 = s0[(y * 2u + 1u) * in_w + (x * 2u)];
    let v11 = s0[(y * 2u + 1u) * in_w + (x * 2u + 1u)];

    let rg00 = load2h(v00.x); let b00 = load2h(v00.y).x;
    let rg01 = load2h(v01.x); let b01 = load2h(v01.y).x;
    let rg10 = load2h(v10.x); let b10 = load2h(v10.y).x;
    let rg11 = load2h(v11.x); let b11 = load2h(v11.y).x;

    let dst = (y * p.w + x) * 2u;
    out_buf[dst] = vec4<u32>(
        store2h(vec2<f16>(rg00.x, rg01.x)),
        store2h(vec2<f16>(rg10.x, rg11.x)),
        store2h(vec2<f16>(rg00.y, rg01.y)),
        store2h(vec2<f16>(rg10.y, rg11.y)),
    );
    out_buf[dst + 1u] = vec4<u32>(
        store2h(vec2<f16>(b00, b01)),
        store2h(vec2<f16>(b10, b11)),
        0u,
        0u,
    );
}

// ============================================================================
// Specialized Lean GEMM #1: linear_qkv (K=120, N=384)
// BM=64, BN=128, BK=40 (exact divisor of 120 -> 3 iters, zero K/N tail waste!)
// Total TG SRAM = 5.0 + 10.6 = 15.6 KB <= 16 KB (zero bank conflicts!).
// Dispatch: (3, ceil(w * h / 64), 1).
// ============================================================================
var<workgroup> qkv_a: array<f16, 2560>; // 64 x 40 (stride 40 = 80B = 20 banks -> 0 conflicts!)
var<workgroup> qkv_b: array<f16, 5440>; // 40 x 136 (128 + 8 bank pad)

@compute @workgroup_size(256, 1, 1)
fn linear_qkv(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let m_len = p.w * p.h;
    let m_base = wid.y * 64u;
    let n8_base = wid.x * 16u; // 128 / 8 = 16 vec4s per N-tile
    let sg_m = (subgroup >> 2u) * 32u;
    let sg_n = (subgroup & 3u) * 32u;

    // Loop-invariant indices for qkv_a (320 vec4s across 256 threads) -> 0 divs in K-loop!
    let a_rm0 = lane / 5u;
    let a_ck0 = lane - a_rm0 * 5u;
    let a_row0 = m_base + a_rm0;
    let a_dst0 = a_rm0 * 40u + (a_ck0 << 3u);
    let a_idx1 = lane + 256u;
    let a_rm1 = a_idx1 / 5u;
    let a_ck1 = a_idx1 - a_rm1 * 5u;
    let a_row1 = m_base + a_rm1;
    let a_dst1 = a_rm1 * 40u + (a_ck1 << 3u);

    // Loop-invariant indices for qkv_b (640 vec4s = 40 x 16 across 256 threads)
    let b_rk0 = lane >> 4u;
    let b_cn0 = lane & 15u;
    let b_dst0 = b_rk0 * 136u + (b_cn0 << 3u);
    let b_rk1 = b_rk0 + 16u;
    let b_dst1 = b_rk1 * 136u + (b_cn0 << 3u);
    let b_rk2 = b_rk0 + 32u;
    let b_dst2 = b_rk2 * 136u + (b_cn0 << 3u);

    var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
    var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
    var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
    var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;
    var c20: coop_mat8x8<f16, C>; var c21: coop_mat8x8<f16, C>;
    var c22: coop_mat8x8<f16, C>; var c23: coop_mat8x8<f16, C>;
    var c30: coop_mat8x8<f16, C>; var c31: coop_mat8x8<f16, C>;
    var c32: coop_mat8x8<f16, C>; var c33: coop_mat8x8<f16, C>;

    for (var k0 = 0u; k0 < 120u; k0 = k0 + 40u) {
        let k0_8 = k0 >> 3u;
        {
            var v = vec4<u32>(0u);
            if a_row0 < m_len {
                v = s0[a_row0 * 15u + k0_8 + a_ck0];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_a[a_dst0 + 0u] = p0.x; qkv_a[a_dst0 + 1u] = p0.y;
            qkv_a[a_dst0 + 2u] = p1.x; qkv_a[a_dst0 + 3u] = p1.y;
            qkv_a[a_dst0 + 4u] = p2.x; qkv_a[a_dst0 + 5u] = p2.y;
            qkv_a[a_dst0 + 6u] = p3.x; qkv_a[a_dst0 + 7u] = p3.y;
        }
        if lane < 64u {
            var v = vec4<u32>(0u);
            if a_row1 < m_len {
                v = s0[a_row1 * 15u + k0_8 + a_ck1];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_a[a_dst1 + 0u] = p0.x; qkv_a[a_dst1 + 1u] = p0.y;
            qkv_a[a_dst1 + 2u] = p1.x; qkv_a[a_dst1 + 3u] = p1.y;
            qkv_a[a_dst1 + 4u] = p2.x; qkv_a[a_dst1 + 5u] = p2.y;
            qkv_a[a_dst1 + 6u] = p3.x; qkv_a[a_dst1 + 7u] = p3.y;
        }
        {
            let v = s3[p.w_off + (k0 + b_rk0) * 48u + n8_base + b_cn0];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_b[b_dst0 + 0u] = p0.x; qkv_b[b_dst0 + 1u] = p0.y;
            qkv_b[b_dst0 + 2u] = p1.x; qkv_b[b_dst0 + 3u] = p1.y;
            qkv_b[b_dst0 + 4u] = p2.x; qkv_b[b_dst0 + 5u] = p2.y;
            qkv_b[b_dst0 + 6u] = p3.x; qkv_b[b_dst0 + 7u] = p3.y;
        }
        {
            let v = s3[p.w_off + (k0 + b_rk1) * 48u + n8_base + b_cn0];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_b[b_dst1 + 0u] = p0.x; qkv_b[b_dst1 + 1u] = p0.y;
            qkv_b[b_dst1 + 2u] = p1.x; qkv_b[b_dst1 + 3u] = p1.y;
            qkv_b[b_dst1 + 4u] = p2.x; qkv_b[b_dst1 + 5u] = p2.y;
            qkv_b[b_dst1 + 6u] = p3.x; qkv_b[b_dst1 + 7u] = p3.y;
        }
        if lane < 128u {
            let v = s3[p.w_off + (k0 + b_rk2) * 48u + n8_base + b_cn0];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_b[b_dst2 + 0u] = p0.x; qkv_b[b_dst2 + 1u] = p0.y;
            qkv_b[b_dst2 + 2u] = p1.x; qkv_b[b_dst2 + 3u] = p1.y;
            qkv_b[b_dst2 + 4u] = p2.x; qkv_b[b_dst2 + 5u] = p2.y;
            qkv_b[b_dst2 + 6u] = p3.x; qkv_b[b_dst2 + 7u] = p3.y;
        }
        workgroupBarrier();

        for (var ks = 0u; ks < 40u; ks = ks + 8u) {
            let a0 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 0u) * 40u + ks], 40u);
            let a1 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 8u) * 40u + ks], 40u);
            let a2 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 16u) * 40u + ks], 40u);
            let a3 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 24u) * 40u + ks], 40u);
            let b0 = coopLoadT<coop_mat8x8<f16, B>>(&qkv_b[ks * 136u + sg_n + 0u], 136u);
            let b1 = coopLoadT<coop_mat8x8<f16, B>>(&qkv_b[ks * 136u + sg_n + 8u], 136u);
            let b2 = coopLoadT<coop_mat8x8<f16, B>>(&qkv_b[ks * 136u + sg_n + 16u], 136u);
            let b3 = coopLoadT<coop_mat8x8<f16, B>>(&qkv_b[ks * 136u + sg_n + 24u], 136u);

            c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
            c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
            c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
            c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
            c20 = coopMultiplyAdd(a2, b0, c20); c21 = coopMultiplyAdd(a2, b1, c21);
            c22 = coopMultiplyAdd(a2, b2, c22); c23 = coopMultiplyAdd(a2, b3, c23);
            c30 = coopMultiplyAdd(a3, b0, c30); c31 = coopMultiplyAdd(a3, b1, c31);
            c32 = coopMultiplyAdd(a3, b2, c32); c33 = coopMultiplyAdd(a3, b3, c33);
        }
        workgroupBarrier();
    }

    for (var phase = 0u; phase < 2u; phase = phase + 1u) {
        if (subgroup >> 2u) == phase {
            coopStoreT(c00, &qkv_b[0u * 136u + sg_n + 0u], 136u);
            coopStoreT(c01, &qkv_b[0u * 136u + sg_n + 8u], 136u);
            coopStoreT(c02, &qkv_b[0u * 136u + sg_n + 16u], 136u);
            coopStoreT(c03, &qkv_b[0u * 136u + sg_n + 24u], 136u);
            coopStoreT(c10, &qkv_b[8u * 136u + sg_n + 0u], 136u);
            coopStoreT(c11, &qkv_b[8u * 136u + sg_n + 8u], 136u);
            coopStoreT(c12, &qkv_b[8u * 136u + sg_n + 16u], 136u);
            coopStoreT(c13, &qkv_b[8u * 136u + sg_n + 24u], 136u);
            coopStoreT(c20, &qkv_b[16u * 136u + sg_n + 0u], 136u);
            coopStoreT(c21, &qkv_b[16u * 136u + sg_n + 8u], 136u);
            coopStoreT(c22, &qkv_b[16u * 136u + sg_n + 16u], 136u);
            coopStoreT(c23, &qkv_b[16u * 136u + sg_n + 24u], 136u);
            coopStoreT(c30, &qkv_b[24u * 136u + sg_n + 0u], 136u);
            coopStoreT(c31, &qkv_b[24u * 136u + sg_n + 8u], 136u);
            coopStoreT(c32, &qkv_b[24u * 136u + sg_n + 16u], 136u);
            coopStoreT(c33, &qkv_b[24u * 136u + sg_n + 24u], 136u);
        }
        workgroupBarrier();

        let row_phase = m_base + phase * 32u;
        for (var i = 0u; i < 2u; i = i + 1u) {
            let idx = lane + i * 256u;
            let rm = idx >> 4u;
            let cn8 = idx & 15u;
            let row = row_phase + rm;
            if row < m_len {
                let s = rm * 136u + (cn8 << 3u);
                out_buf[row * 48u + n8_base + cn8] = vec4<u32>(
                    store2h(vec2<f16>(qkv_b[s + 0u], qkv_b[s + 1u])),
                    store2h(vec2<f16>(qkv_b[s + 2u], qkv_b[s + 3u])),
                    store2h(vec2<f16>(qkv_b[s + 4u], qkv_b[s + 5u])),
                    store2h(vec2<f16>(qkv_b[s + 6u], qkv_b[s + 7u])),
                );
            }
        }
        if phase == 0u {
            workgroupBarrier();
        }
    }
}

// ============================================================================
// Specialized Lean GEMM #2: linear_proj (K=128 padded heads, N=120, + bias)
// BM=64, BN=120 (15 vec4s, 1 single N-tile!), BK=32 (4 exact iters, ZERO K-tail!).
// Dispatch: (1, ceil(w * h / 64), 1).
// ============================================================================
var<workgroup> proj_b: array<f16, 4096>; // 32 x 128 (120 + 8 pad) = 8.0 KB

@compute @workgroup_size(256, 1, 1)
fn linear_proj(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let m_len = p.w * p.h;
    let m_base = wid.y * 64u;
    let sg_m = (subgroup >> 2u) * 32u;
    let sg_n = (subgroup & 3u) * 32u;

    let a_rm = lane >> 2u;
    let a_ck = lane & 3u;
    let a_row = m_base + a_rm;
    let a_dst = a_rm * 40u + (a_ck << 3u);

    let b_rk0 = lane / 15u;
    let b_cn0 = lane - b_rk0 * 15u;
    let b_dst0 = b_rk0 * 128u + (b_cn0 << 3u);
    let b_idx1 = lane + 256u;
    let b_rk1 = b_idx1 / 15u;
    let b_cn1 = b_idx1 - b_rk1 * 15u;
    let b_dst1 = b_rk1 * 128u + (b_cn1 << 3u);

    var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
    var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
    var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
    var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;
    var c20: coop_mat8x8<f16, C>; var c21: coop_mat8x8<f16, C>;
    var c22: coop_mat8x8<f16, C>; var c23: coop_mat8x8<f16, C>;
    var c30: coop_mat8x8<f16, C>; var c31: coop_mat8x8<f16, C>;
    var c32: coop_mat8x8<f16, C>; var c33: coop_mat8x8<f16, C>;

    for (var k0 = 0u; k0 < 128u; k0 = k0 + 32u) {
        let k0_8 = k0 >> 3u;
        {
            var v = vec4<u32>(0u);
            if a_row < m_len {
                v = s0[a_row * 16u + k0_8 + a_ck];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_a[a_dst + 0u] = p0.x; qkv_a[a_dst + 1u] = p0.y;
            qkv_a[a_dst + 2u] = p1.x; qkv_a[a_dst + 3u] = p1.y;
            qkv_a[a_dst + 4u] = p2.x; qkv_a[a_dst + 5u] = p2.y;
            qkv_a[a_dst + 6u] = p3.x; qkv_a[a_dst + 7u] = p3.y;
        }
        {
            let v = s3[p.w_off + (k0 + b_rk0) * 15u + b_cn0];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            proj_b[b_dst0 + 0u] = p0.x; proj_b[b_dst0 + 1u] = p0.y;
            proj_b[b_dst0 + 2u] = p1.x; proj_b[b_dst0 + 3u] = p1.y;
            proj_b[b_dst0 + 4u] = p2.x; proj_b[b_dst0 + 5u] = p2.y;
            proj_b[b_dst0 + 6u] = p3.x; proj_b[b_dst0 + 7u] = p3.y;
        }
        if lane < 224u {
            let v = s3[p.w_off + (k0 + b_rk1) * 15u + b_cn1];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            proj_b[b_dst1 + 0u] = p0.x; proj_b[b_dst1 + 1u] = p0.y;
            proj_b[b_dst1 + 2u] = p1.x; proj_b[b_dst1 + 3u] = p1.y;
            proj_b[b_dst1 + 4u] = p2.x; proj_b[b_dst1 + 5u] = p2.y;
            proj_b[b_dst1 + 6u] = p3.x; proj_b[b_dst1 + 7u] = p3.y;
        }
        workgroupBarrier();

        for (var ks = 0u; ks < 32u; ks = ks + 8u) {
            let a0 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 0u) * 40u + ks], 40u);
            let a1 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 8u) * 40u + ks], 40u);
            let a2 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 16u) * 40u + ks], 40u);
            let a3 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 24u) * 40u + ks], 40u);
            let b0 = coopLoadT<coop_mat8x8<f16, B>>(&proj_b[ks * 128u + sg_n + 0u], 128u);
            let b1 = coopLoadT<coop_mat8x8<f16, B>>(&proj_b[ks * 128u + sg_n + 8u], 128u);
            let b2 = coopLoadT<coop_mat8x8<f16, B>>(&proj_b[ks * 128u + sg_n + 16u], 128u);
            let b3 = coopLoadT<coop_mat8x8<f16, B>>(&proj_b[ks * 128u + sg_n + 24u], 128u);

            c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
            c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
            c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
            c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
            c20 = coopMultiplyAdd(a2, b0, c20); c21 = coopMultiplyAdd(a2, b1, c21);
            c22 = coopMultiplyAdd(a2, b2, c22); c23 = coopMultiplyAdd(a2, b3, c23);
            c30 = coopMultiplyAdd(a3, b0, c30); c31 = coopMultiplyAdd(a3, b1, c31);
            c32 = coopMultiplyAdd(a3, b2, c32); c33 = coopMultiplyAdd(a3, b3, c33);
        }
        workgroupBarrier();
    }

    for (var phase = 0u; phase < 2u; phase = phase + 1u) {
        if (subgroup >> 2u) == phase {
            coopStoreT(c00, &proj_b[0u * 128u + sg_n + 0u], 128u);
            coopStoreT(c01, &proj_b[0u * 128u + sg_n + 8u], 128u);
            coopStoreT(c02, &proj_b[0u * 128u + sg_n + 16u], 128u);
            coopStoreT(c03, &proj_b[0u * 128u + sg_n + 24u], 128u);
            coopStoreT(c10, &proj_b[8u * 128u + sg_n + 0u], 128u);
            coopStoreT(c11, &proj_b[8u * 128u + sg_n + 8u], 128u);
            coopStoreT(c12, &proj_b[8u * 128u + sg_n + 16u], 128u);
            coopStoreT(c13, &proj_b[8u * 128u + sg_n + 24u], 128u);
            coopStoreT(c20, &proj_b[16u * 128u + sg_n + 0u], 128u);
            coopStoreT(c21, &proj_b[16u * 128u + sg_n + 8u], 128u);
            coopStoreT(c22, &proj_b[16u * 128u + sg_n + 16u], 128u);
            coopStoreT(c23, &proj_b[16u * 128u + sg_n + 24u], 128u);
            coopStoreT(c30, &proj_b[24u * 128u + sg_n + 0u], 128u);
            coopStoreT(c31, &proj_b[24u * 128u + sg_n + 8u], 128u);
            coopStoreT(c32, &proj_b[24u * 128u + sg_n + 16u], 128u);
            coopStoreT(c33, &proj_b[24u * 128u + sg_n + 24u], 128u);
        }
        workgroupBarrier();

        let row_phase = m_base + phase * 32u;
        {
            let row = row_phase + b_rk0;
            if row < m_len {
                let bv = s3[p.b_off + b_cn0];
                let v0 = vec2<f32>(f32(proj_b[b_dst0 + 0u]), f32(proj_b[b_dst0 + 1u])) + unpack2x16float(bv.x);
                let v1 = vec2<f32>(f32(proj_b[b_dst0 + 2u]), f32(proj_b[b_dst0 + 3u])) + unpack2x16float(bv.y);
                let v2 = vec2<f32>(f32(proj_b[b_dst0 + 4u]), f32(proj_b[b_dst0 + 5u])) + unpack2x16float(bv.z);
                let v3 = vec2<f32>(f32(proj_b[b_dst0 + 6u]), f32(proj_b[b_dst0 + 7u])) + unpack2x16float(bv.w);
                out_buf[row * 15u + b_cn0] = vec4<u32>(
                    pack2x16float(v0), pack2x16float(v1),
                    pack2x16float(v2), pack2x16float(v3),
                );
            }
        }
        if lane < 224u {
            let row = row_phase + b_rk1;
            if row < m_len {
                let bv = s3[p.b_off + b_cn1];
                let v0 = vec2<f32>(f32(proj_b[b_dst1 + 0u]), f32(proj_b[b_dst1 + 1u])) + unpack2x16float(bv.x);
                let v1 = vec2<f32>(f32(proj_b[b_dst1 + 2u]), f32(proj_b[b_dst1 + 3u])) + unpack2x16float(bv.y);
                let v2 = vec2<f32>(f32(proj_b[b_dst1 + 4u]), f32(proj_b[b_dst1 + 5u])) + unpack2x16float(bv.z);
                let v3 = vec2<f32>(f32(proj_b[b_dst1 + 6u]), f32(proj_b[b_dst1 + 7u])) + unpack2x16float(bv.w);
                out_buf[row * 15u + b_cn1] = vec4<u32>(
                    pack2x16float(v0), pack2x16float(v1),
                    pack2x16float(v2), pack2x16float(v3),
                );
            }
        }
        if phase == 0u {
            workgroupBarrier();
        }
    }
}

// ============================================================================
// Specialized Lean GEMM #3: linear_fc1 (K=120, N=240, + GELU)
// BM=64, BN=120 (15 vec4s -> 2 exact N-tiles for 240!), BK=40 (3 exact iters!).
// Dispatch: (2, ceil(w * h / 64), 1).
// ============================================================================
@compute @workgroup_size(256, 1, 1)
fn linear_fc1(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let m_len = p.w * p.h;
    let m_base = wid.y * 64u;
    let n8_base = wid.x * 15u;
    let sg_m = (subgroup >> 2u) * 32u;
    let sg_n = (subgroup & 3u) * 32u;

    let a_rm0 = lane / 5u;
    let a_ck0 = lane - a_rm0 * 5u;
    let a_row0 = m_base + a_rm0;
    let a_dst0 = a_rm0 * 40u + (a_ck0 << 3u);
    let a_idx1 = lane + 256u;
    let a_rm1 = a_idx1 / 5u;
    let a_ck1 = a_idx1 - a_rm1 * 5u;
    let a_row1 = m_base + a_rm1;
    let a_dst1 = a_rm1 * 40u + (a_ck1 << 3u);

    let b_rk0 = lane / 15u;
    let b_cn0 = lane - b_rk0 * 15u;
    let b_dst0 = b_rk0 * 136u + (b_cn0 << 3u);
    let b_idx1 = lane + 256u;
    let b_rk1 = b_idx1 / 15u;
    let b_cn1 = b_idx1 - b_rk1 * 15u;
    let b_dst1 = b_rk1 * 136u + (b_cn1 << 3u);
    let b_idx2 = lane + 512u;
    let b_rk2 = b_idx2 / 15u;
    let b_cn2 = b_idx2 - b_rk2 * 15u;
    let b_dst2 = b_rk2 * 136u + (b_cn2 << 3u);

    var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
    var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
    var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
    var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;
    var c20: coop_mat8x8<f16, C>; var c21: coop_mat8x8<f16, C>;
    var c22: coop_mat8x8<f16, C>; var c23: coop_mat8x8<f16, C>;
    var c30: coop_mat8x8<f16, C>; var c31: coop_mat8x8<f16, C>;
    var c32: coop_mat8x8<f16, C>; var c33: coop_mat8x8<f16, C>;

    for (var k0 = 0u; k0 < 120u; k0 = k0 + 40u) {
        let k0_8 = k0 >> 3u;
        {
            var v = vec4<u32>(0u);
            if a_row0 < m_len {
                v = s0[a_row0 * 15u + k0_8 + a_ck0];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_a[a_dst0 + 0u] = p0.x; qkv_a[a_dst0 + 1u] = p0.y;
            qkv_a[a_dst0 + 2u] = p1.x; qkv_a[a_dst0 + 3u] = p1.y;
            qkv_a[a_dst0 + 4u] = p2.x; qkv_a[a_dst0 + 5u] = p2.y;
            qkv_a[a_dst0 + 6u] = p3.x; qkv_a[a_dst0 + 7u] = p3.y;
        }
        if lane < 64u {
            var v = vec4<u32>(0u);
            if a_row1 < m_len {
                v = s0[a_row1 * 15u + k0_8 + a_ck1];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_a[a_dst1 + 0u] = p0.x; qkv_a[a_dst1 + 1u] = p0.y;
            qkv_a[a_dst1 + 2u] = p1.x; qkv_a[a_dst1 + 3u] = p1.y;
            qkv_a[a_dst1 + 4u] = p2.x; qkv_a[a_dst1 + 5u] = p2.y;
            qkv_a[a_dst1 + 6u] = p3.x; qkv_a[a_dst1 + 7u] = p3.y;
        }
        {
            let v = s3[p.w_off + (k0 + b_rk0) * 30u + n8_base + b_cn0];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_b[b_dst0 + 0u] = p0.x; qkv_b[b_dst0 + 1u] = p0.y;
            qkv_b[b_dst0 + 2u] = p1.x; qkv_b[b_dst0 + 3u] = p1.y;
            qkv_b[b_dst0 + 4u] = p2.x; qkv_b[b_dst0 + 5u] = p2.y;
            qkv_b[b_dst0 + 6u] = p3.x; qkv_b[b_dst0 + 7u] = p3.y;
        }
        {
            let v = s3[p.w_off + (k0 + b_rk1) * 30u + n8_base + b_cn1];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_b[b_dst1 + 0u] = p0.x; qkv_b[b_dst1 + 1u] = p0.y;
            qkv_b[b_dst1 + 2u] = p1.x; qkv_b[b_dst1 + 3u] = p1.y;
            qkv_b[b_dst1 + 4u] = p2.x; qkv_b[b_dst1 + 5u] = p2.y;
            qkv_b[b_dst1 + 6u] = p3.x; qkv_b[b_dst1 + 7u] = p3.y;
        }
        if lane < 88u {
            let v = s3[p.w_off + (k0 + b_rk2) * 30u + n8_base + b_cn2];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            qkv_b[b_dst2 + 0u] = p0.x; qkv_b[b_dst2 + 1u] = p0.y;
            qkv_b[b_dst2 + 2u] = p1.x; qkv_b[b_dst2 + 3u] = p1.y;
            qkv_b[b_dst2 + 4u] = p2.x; qkv_b[b_dst2 + 5u] = p2.y;
            qkv_b[b_dst2 + 6u] = p3.x; qkv_b[b_dst2 + 7u] = p3.y;
        }
        workgroupBarrier();

        for (var ks = 0u; ks < 40u; ks = ks + 8u) {
            let a0 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 0u) * 40u + ks], 40u);
            let a1 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 8u) * 40u + ks], 40u);
            let a2 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 16u) * 40u + ks], 40u);
            let a3 = coopLoadT<coop_mat8x8<f16, A>>(&qkv_a[(sg_m + 24u) * 40u + ks], 40u);
            let b0 = coopLoadT<coop_mat8x8<f16, B>>(&qkv_b[ks * 136u + sg_n + 0u], 136u);
            let b1 = coopLoadT<coop_mat8x8<f16, B>>(&qkv_b[ks * 136u + sg_n + 8u], 136u);
            let b2 = coopLoadT<coop_mat8x8<f16, B>>(&qkv_b[ks * 136u + sg_n + 16u], 136u);
            let b3 = coopLoadT<coop_mat8x8<f16, B>>(&qkv_b[ks * 136u + sg_n + 24u], 136u);

            c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
            c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
            c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
            c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
            c20 = coopMultiplyAdd(a2, b0, c20); c21 = coopMultiplyAdd(a2, b1, c21);
            c22 = coopMultiplyAdd(a2, b2, c22); c23 = coopMultiplyAdd(a2, b3, c23);
            c30 = coopMultiplyAdd(a3, b0, c30); c31 = coopMultiplyAdd(a3, b1, c31);
            c32 = coopMultiplyAdd(a3, b2, c32); c33 = coopMultiplyAdd(a3, b3, c33);
        }
        workgroupBarrier();
    }

    for (var phase = 0u; phase < 2u; phase = phase + 1u) {
        if (subgroup >> 2u) == phase {
            coopStoreT(c00, &qkv_b[0u * 136u + sg_n + 0u], 136u);
            coopStoreT(c01, &qkv_b[0u * 136u + sg_n + 8u], 136u);
            coopStoreT(c02, &qkv_b[0u * 136u + sg_n + 16u], 136u);
            coopStoreT(c03, &qkv_b[0u * 136u + sg_n + 24u], 136u);
            coopStoreT(c10, &qkv_b[8u * 136u + sg_n + 0u], 136u);
            coopStoreT(c11, &qkv_b[8u * 136u + sg_n + 8u], 136u);
            coopStoreT(c12, &qkv_b[8u * 136u + sg_n + 16u], 136u);
            coopStoreT(c13, &qkv_b[8u * 136u + sg_n + 24u], 136u);
            coopStoreT(c20, &qkv_b[16u * 136u + sg_n + 0u], 136u);
            coopStoreT(c21, &qkv_b[16u * 136u + sg_n + 8u], 136u);
            coopStoreT(c22, &qkv_b[16u * 136u + sg_n + 16u], 136u);
            coopStoreT(c23, &qkv_b[16u * 136u + sg_n + 24u], 136u);
            coopStoreT(c30, &qkv_b[24u * 136u + sg_n + 0u], 136u);
            coopStoreT(c31, &qkv_b[24u * 136u + sg_n + 8u], 136u);
            coopStoreT(c32, &qkv_b[24u * 136u + sg_n + 16u], 136u);
            coopStoreT(c33, &qkv_b[24u * 136u + sg_n + 24u], 136u);
        }
        workgroupBarrier();

        let row_phase = m_base + phase * 32u;
        {
            let row = row_phase + b_rk0;
            if row < m_len {
                let v0 = gelu2(vec2<f32>(f32(qkv_b[b_dst0 + 0u]), f32(qkv_b[b_dst0 + 1u])));
                let v1 = gelu2(vec2<f32>(f32(qkv_b[b_dst0 + 2u]), f32(qkv_b[b_dst0 + 3u])));
                let v2 = gelu2(vec2<f32>(f32(qkv_b[b_dst0 + 4u]), f32(qkv_b[b_dst0 + 5u])));
                let v3 = gelu2(vec2<f32>(f32(qkv_b[b_dst0 + 6u]), f32(qkv_b[b_dst0 + 7u])));
                out_buf[row * 30u + n8_base + b_cn0] = vec4<u32>(
                    pack2x16float(v0), pack2x16float(v1),
                    pack2x16float(v2), pack2x16float(v3),
                );
            }
        }
        if lane < 224u {
            let row = row_phase + b_rk1;
            if row < m_len {
                let v0 = gelu2(vec2<f32>(f32(qkv_b[b_dst1 + 0u]), f32(qkv_b[b_dst1 + 1u])));
                let v1 = gelu2(vec2<f32>(f32(qkv_b[b_dst1 + 2u]), f32(qkv_b[b_dst1 + 3u])));
                let v2 = gelu2(vec2<f32>(f32(qkv_b[b_dst1 + 4u]), f32(qkv_b[b_dst1 + 5u])));
                let v3 = gelu2(vec2<f32>(f32(qkv_b[b_dst1 + 6u]), f32(qkv_b[b_dst1 + 7u])));
                out_buf[row * 30u + n8_base + b_cn1] = vec4<u32>(
                    pack2x16float(v0), pack2x16float(v1),
                    pack2x16float(v2), pack2x16float(v3),
                );
            }
        }
        if phase == 0u {
            workgroupBarrier();
        }
    }
}

fn pick_u32(v: vec4<u32>, comp: u32) -> u32 {
    let lo = select(v.x, v.y, (comp & 1u) != 0u);
    let hi = select(v.z, v.w, (comp & 1u) != 0u);
    return select(lo, hi, (comp & 2u) != 0u);
}

// ============================================================================
// FUSED smix(dwconv3x3, C=240) + fc2(240->120) + residual + optional LN(120)!
// Eliminates ALL 24 smix dispatches and 1.00 GB/tile of global memory traffic!
// 8x8 spatial tile, BK=24 (10 exact iters), overlapped halo + weight loads,
// 96-thread (3 full warps) half2 sliding-row smix, 2-phase epilogue, 0 divs!
// Total TG SRAM: fc2_halo(4.69K) + fc2_a(3.00K) + fc2_b(7.52K) = 15.21 KB <= 16 KB!
// s0=buf_ffn, s2=buf_attn(residual), s3=weights(w_off=fc2, p0=smix, b_off=n1.w, c_off=n1.b).
// Dispatch: (ceil(w / 8), ceil(h / 8), 1).
// ============================================================================
var<workgroup> fc2_halo: array<f16, 2400>; // 10 x 10 x 24 = 4.69 KB
var<workgroup> fc2_a: array<f16, 1536>;    // 64 x 24 = 3.00 KB
var<workgroup> fc2_b: array<f16, 3848>;    // max(24, 32) x 120 + 8 tail pad = 7.52 KB

@compute @workgroup_size(256, 1, 1)
fn linear_fc2_smix(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let bx = wid.x * 8u;
    let by = wid.y * 8u;
    let sg_m = (subgroup >> 2u) * 32u;
    let sg_n = (subgroup & 3u) * 32u;

    let wi = i32(p.w);
    let hi = i32(p.h);
    let bxi = i32(bx) - 1;
    let byi = i32(by) - 1;

    // Loop-invariant indices for 10x10 x 3 = 300 vec4 halo loads (0 divs in K-loop!)
    let h_pix0 = lane / 3u;
    let h_ck0 = lane - h_pix0 * 3u;
    let h_hy0 = h_pix0 / 10u;
    let h_hx0 = h_pix0 - h_hy0 * 10u;
    let h_iy0 = byi + i32(h_hy0);
    let h_ix0 = bxi + i32(h_hx0);
    let h_ok0 = h_iy0 >= 0 && h_iy0 < hi && h_ix0 >= 0 && h_ix0 < wi;
    let h_px0 = u32(max(h_iy0, 0)) * p.w + u32(max(h_ix0, 0));
    let h_dst0 = h_pix0 * 24u + (h_ck0 << 3u);

    let h_idx1 = lane + 256u;
    let h_pix1 = h_idx1 / 3u;
    let h_ck1 = h_idx1 - h_pix1 * 3u;
    let h_hy1 = h_pix1 / 10u;
    let h_hx1 = h_pix1 - h_hy1 * 10u;
    let h_iy1 = byi + i32(h_hy1);
    let h_ix1 = bxi + i32(h_hx1);
    let h_ok1 = (lane < 44u) && h_iy1 >= 0 && h_iy1 < hi && h_ix1 >= 0 && h_ix1 < wi;
    let h_px1 = u32(max(h_iy1, 0)) * p.w + u32(max(h_ix1, 0));
    let h_dst1 = h_pix1 * 24u + (h_ck1 << 3u);

    // Loop-invariant indices for 24 x 15 = 360 vec4 fc2 weight loads
    let b_rk0 = lane / 15u;
    let b_cn0 = lane - b_rk0 * 15u;
    let b_dst0 = b_rk0 * 120u + (b_cn0 << 3u);
    let b_idx1 = lane + 256u;
    let b_rk1 = b_idx1 / 15u;
    let b_cn1 = b_idx1 - b_rk1 * 15u;
    let b_dst1 = b_rk1 * 120u + (b_cn1 << 3u);

    // Loop-invariant indices for 96-thread half2 sliding-row smix (3 full warps!)
    let sm_lane = min(lane, 95u);
    let sm_ry = sm_lane / 12u;
    let sm_c2 = sm_lane - sm_ry * 12u;
    let sm_ck8 = sm_c2 >> 2u;
    let sm_comp = sm_c2 & 3u;
    let sm_c = sm_c2 << 1u;
    let sm_rb0 = (sm_ry + 0u) * 240u + sm_c;
    let sm_rb1 = (sm_ry + 1u) * 240u + sm_c;
    let sm_rb2 = (sm_ry + 2u) * 240u + sm_c;
    let sm_a_row = sm_ry * 192u + sm_c; // 8 pixels * 24 stride = 192

    var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
    var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
    var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
    var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;
    var c20: coop_mat8x8<f16, C>; var c21: coop_mat8x8<f16, C>;
    var c22: coop_mat8x8<f16, C>; var c23: coop_mat8x8<f16, C>;
    var c30: coop_mat8x8<f16, C>; var c31: coop_mat8x8<f16, C>;
    var c32: coop_mat8x8<f16, C>; var c33: coop_mat8x8<f16, C>;

    for (var k0 = 0u; k0 < 240u; k0 = k0 + 24u) {
        let k0_8 = k0 >> 3u;

        // 1. Overlapped load of 10x10x24 halo + 24x120 fc2 weights before 1st barrier!
        {
            var v = vec4<u32>(0u);
            if h_ok0 {
                v = s0[h_px0 * 30u + k0_8 + h_ck0];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            fc2_halo[h_dst0 + 0u] = p0.x; fc2_halo[h_dst0 + 1u] = p0.y;
            fc2_halo[h_dst0 + 2u] = p1.x; fc2_halo[h_dst0 + 3u] = p1.y;
            fc2_halo[h_dst0 + 4u] = p2.x; fc2_halo[h_dst0 + 5u] = p2.y;
            fc2_halo[h_dst0 + 6u] = p3.x; fc2_halo[h_dst0 + 7u] = p3.y;
        }
        if lane < 44u {
            var v = vec4<u32>(0u);
            if h_ok1 {
                v = s0[h_px1 * 30u + k0_8 + h_ck1];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            fc2_halo[h_dst1 + 0u] = p0.x; fc2_halo[h_dst1 + 1u] = p0.y;
            fc2_halo[h_dst1 + 2u] = p1.x; fc2_halo[h_dst1 + 3u] = p1.y;
            fc2_halo[h_dst1 + 4u] = p2.x; fc2_halo[h_dst1 + 5u] = p2.y;
            fc2_halo[h_dst1 + 6u] = p3.x; fc2_halo[h_dst1 + 7u] = p3.y;
        }
        {
            let v = s3[p.w_off + (k0 + b_rk0) * 15u + b_cn0];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            fc2_b[b_dst0 + 0u] = p0.x; fc2_b[b_dst0 + 1u] = p0.y;
            fc2_b[b_dst0 + 2u] = p1.x; fc2_b[b_dst0 + 3u] = p1.y;
            fc2_b[b_dst0 + 4u] = p2.x; fc2_b[b_dst0 + 5u] = p2.y;
            fc2_b[b_dst0 + 6u] = p3.x; fc2_b[b_dst0 + 7u] = p3.y;
        }
        if lane < 104u {
            let v = s3[p.w_off + (k0 + b_rk1) * 15u + b_cn1];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            fc2_b[b_dst1 + 0u] = p0.x; fc2_b[b_dst1 + 1u] = p0.y;
            fc2_b[b_dst1 + 2u] = p1.x; fc2_b[b_dst1 + 3u] = p1.y;
            fc2_b[b_dst1 + 4u] = p2.x; fc2_b[b_dst1 + 5u] = p2.y;
            fc2_b[b_dst1 + 6u] = p3.x; fc2_b[b_dst1 + 7u] = p3.y;
        }
        workgroupBarrier();

        // 2. 96-thread half2 sliding-row 3x3 depthwise smix from fc2_halo -> fc2_a
        if lane < 96u {
            let dw_c = p.p0 + k0_8 + sm_ck8;
            let w00 = load2h(pick_u32(s3[dw_c + 0u * 30u], sm_comp));
            let w01 = load2h(pick_u32(s3[dw_c + 1u * 30u], sm_comp));
            let w02 = load2h(pick_u32(s3[dw_c + 2u * 30u], sm_comp));
            let w10 = load2h(pick_u32(s3[dw_c + 3u * 30u], sm_comp));
            let w11 = load2h(pick_u32(s3[dw_c + 4u * 30u], sm_comp));
            let w12 = load2h(pick_u32(s3[dw_c + 5u * 30u], sm_comp));
            let w20 = load2h(pick_u32(s3[dw_c + 6u * 30u], sm_comp));
            let w21 = load2h(pick_u32(s3[dw_c + 7u * 30u], sm_comp));
            let w22 = load2h(pick_u32(s3[dw_c + 8u * 30u], sm_comp));

            var a0 = vec2<f16>(fc2_halo[sm_rb0 + 0u], fc2_halo[sm_rb0 + 1u]);
            var a1 = vec2<f16>(fc2_halo[sm_rb0 + 24u], fc2_halo[sm_rb0 + 25u]);
            var b0 = vec2<f16>(fc2_halo[sm_rb1 + 0u], fc2_halo[sm_rb1 + 1u]);
            var b1 = vec2<f16>(fc2_halo[sm_rb1 + 24u], fc2_halo[sm_rb1 + 25u]);
            var d0 = vec2<f16>(fc2_halo[sm_rb2 + 0u], fc2_halo[sm_rb2 + 1u]);
            var d1 = vec2<f16>(fc2_halo[sm_rb2 + 24u], fc2_halo[sm_rb2 + 25u]);

            for (var rx = 0u; rx < 8u; rx = rx + 1u) {
                let off = (rx + 2u) * 24u;
                let a2 = vec2<f16>(fc2_halo[sm_rb0 + off], fc2_halo[sm_rb0 + off + 1u]);
                let b2 = vec2<f16>(fc2_halo[sm_rb1 + off], fc2_halo[sm_rb1 + off + 1u]);
                let d2 = vec2<f16>(fc2_halo[sm_rb2 + off], fc2_halo[sm_rb2 + off + 1u]);
                var acc = fma(a0, w00, fma(a1, w01, a2 * w02));
                acc = fma(b0, w10, fma(b1, w11, fma(b2, w12, acc)));
                acc = fma(d0, w20, fma(d1, w21, fma(d2, w22, acc)));
                let dst = sm_a_row + rx * 24u;
                fc2_a[dst + 0u] = acc.x;
                fc2_a[dst + 1u] = acc.y;
                a0 = a1; a1 = a2;
                b0 = b1; b1 = b2;
                d0 = d1; d1 = d2;
            }
        }
        workgroupBarrier();

        // 3. Matrix multiply fc2_a[64, 24] @ fc2_b[24, 120]
        for (var ks = 0u; ks < 24u; ks = ks + 8u) {
            let a0 = coopLoadT<coop_mat8x8<f16, A>>(&fc2_a[(sg_m + 0u) * 24u + ks], 24u);
            let a1 = coopLoadT<coop_mat8x8<f16, A>>(&fc2_a[(sg_m + 8u) * 24u + ks], 24u);
            let a2 = coopLoadT<coop_mat8x8<f16, A>>(&fc2_a[(sg_m + 16u) * 24u + ks], 24u);
            let a3 = coopLoadT<coop_mat8x8<f16, A>>(&fc2_a[(sg_m + 24u) * 24u + ks], 24u);
            let b0 = coopLoadT<coop_mat8x8<f16, B>>(&fc2_b[ks * 120u + sg_n + 0u], 120u);
            let b1 = coopLoadT<coop_mat8x8<f16, B>>(&fc2_b[ks * 120u + sg_n + 8u], 120u);
            let b2 = coopLoadT<coop_mat8x8<f16, B>>(&fc2_b[ks * 120u + sg_n + 16u], 120u);
            let b3 = coopLoadT<coop_mat8x8<f16, B>>(&fc2_b[ks * 120u + sg_n + 24u], 120u);

            c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
            c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
            c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
            c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
            c20 = coopMultiplyAdd(a2, b0, c20); c21 = coopMultiplyAdd(a2, b1, c21);
            c22 = coopMultiplyAdd(a2, b2, c22); c23 = coopMultiplyAdd(a2, b3, c23);
            c30 = coopMultiplyAdd(a3, b0, c30); c31 = coopMultiplyAdd(a3, b1, c31);
            c32 = coopMultiplyAdd(a3, b2, c32); c33 = coopMultiplyAdd(a3, b3, c33);
        }
        workgroupBarrier();
    }

    // 2-phase epilogue (32 pixels per phase into fc2_b[32 x 120] -> ONLY 3 barriers!)
    let has_ln = (p.flags & FLAG_OUT_LN) != 0u;
    let lane16 = lane & 15u;
    let pix_in_sub = lane >> 4u;
    let lane_ok = lane16 < 15u;

    var g0 = vec4<f32>(0.0); var g1 = vec4<f32>(0.0);
    var b0 = vec4<f32>(0.0); var b1 = vec4<f32>(0.0);
    if has_ln && lane_ok {
        let off = lane16 << 1u;
        let gw0 = s3[p.b_off + off]; let gw1 = s3[p.b_off + off + 1u];
        let bw0 = s3[p.c_off + off]; let bw1 = s3[p.c_off + off + 1u];
        g0 = vec4<f32>(bitcast<f32>(gw0.x), bitcast<f32>(gw0.y), bitcast<f32>(gw0.z), bitcast<f32>(gw0.w));
        g1 = vec4<f32>(bitcast<f32>(gw1.x), bitcast<f32>(gw1.y), bitcast<f32>(gw1.z), bitcast<f32>(gw1.w));
        b0 = vec4<f32>(bitcast<f32>(bw0.x), bitcast<f32>(bw0.y), bitcast<f32>(bw0.z), bitcast<f32>(bw0.w));
        b1 = vec4<f32>(bitcast<f32>(bw1.x), bitcast<f32>(bw1.y), bitcast<f32>(bw1.z), bitcast<f32>(bw1.w));
    }

    for (var phase = 0u; phase < 2u; phase = phase + 1u) {
        if (subgroup >> 2u) == phase {
            coopStoreT(c00, &fc2_b[0u * 120u + sg_n + 0u], 120u);
            coopStoreT(c01, &fc2_b[0u * 120u + sg_n + 8u], 120u);
            coopStoreT(c02, &fc2_b[0u * 120u + sg_n + 16u], 120u);
            coopStoreT(c10, &fc2_b[8u * 120u + sg_n + 0u], 120u);
            coopStoreT(c11, &fc2_b[8u * 120u + sg_n + 8u], 120u);
            coopStoreT(c12, &fc2_b[8u * 120u + sg_n + 16u], 120u);
            coopStoreT(c20, &fc2_b[16u * 120u + sg_n + 0u], 120u);
            coopStoreT(c21, &fc2_b[16u * 120u + sg_n + 8u], 120u);
            coopStoreT(c22, &fc2_b[16u * 120u + sg_n + 16u], 120u);
            coopStoreT(c30, &fc2_b[24u * 120u + sg_n + 0u], 120u);
            coopStoreT(c31, &fc2_b[24u * 120u + sg_n + 8u], 120u);
            coopStoreT(c32, &fc2_b[24u * 120u + sg_n + 16u], 120u);
            if sg_n < 96u {
                coopStoreT(c03, &fc2_b[0u * 120u + sg_n + 24u], 120u);
                coopStoreT(c13, &fc2_b[8u * 120u + sg_n + 24u], 120u);
                coopStoreT(c23, &fc2_b[16u * 120u + sg_n + 24u], 120u);
                coopStoreT(c33, &fc2_b[24u * 120u + sg_n + 24u], 120u);
            }
        }
        workgroupBarrier();

        for (var sub = 0u; sub < 2u; sub = sub + 1u) {
            let pix = sub * 16u + pix_in_sub;
            let py = by + phase * 4u + (pix >> 3u);
            let px = bx + (pix & 7u);
            let valid = (py < p.h) && (px < p.w) && lane_ok;
            let dst = (py * p.w + px) * 15u + lane16;
            var v0 = vec4<f32>(0.0);
            var v1 = vec4<f32>(0.0);
            if valid {
                let s = pix * 120u + (lane16 << 3u);
                let rv = s2[dst];
                let r01 = unpack2x16float(rv.x); let r23 = unpack2x16float(rv.y);
                let r45 = unpack2x16float(rv.z); let r67 = unpack2x16float(rv.w);
                v0 = vec4<f32>(f32(fc2_b[s + 0u]), f32(fc2_b[s + 1u]), f32(fc2_b[s + 2u]), f32(fc2_b[s + 3u])) + vec4<f32>(r01, r23);
                v1 = vec4<f32>(f32(fc2_b[s + 4u]), f32(fc2_b[s + 5u]), f32(fc2_b[s + 6u]), f32(fc2_b[s + 7u])) + vec4<f32>(r45, r67);
                out_buf[dst] = vec4<u32>(
                    pack2x16float(v0.xy), pack2x16float(v0.zw),
                    pack2x16float(v1.xy), pack2x16float(v1.zw),
                );
            }
            if has_ln {
                let sum_p = select(0.0, v0.x + v0.y + v0.z + v0.w + v1.x + v1.y + v1.z + v1.w, valid);
                let mean = warp_sum16(sum_p) * (1.0 / 120.0);
                let d0 = v0 - vec4<f32>(mean);
                let d1 = v1 - vec4<f32>(mean);
                let sq_p = select(0.0, dot(d0, d0) + dot(d1, d1), valid);
                let inv_std = inverseSqrt(warp_sum16(sq_p) * (1.0 / 120.0) + 1e-5);
                if valid {
                    let n0 = fma(d0 * inv_std, g0, b0);
                    let n1 = fma(d1 * inv_std, g1, b1);
                    out2_buf[dst] = vec4<u32>(
                        pack2x16float(n0.xy), pack2x16float(n0.zw),
                        pack2x16float(n1.xy), pack2x16float(n1.zw),
                    );
                }
            }
        }
        if phase == 0u {
            workgroupBarrier();
        }
    }
}

// ============================================================================
// 2D Spatial Halo Conv2d 3x3 for body & conv_after (in_ch=120, out_ch=120):
// Double-buffered conv_b2 (cuts barriers from 98 -> 53!), BK=24 (5 exact iters),
// 2-phase epilogue, zero divisions inside inner tap loop, <= 16.0 KB TG SRAM!
// Total TG SRAM: conv_halo_b(4.69K) + conv_b2(11.27K) = 15.95 KB <= 16 KB!
// Dispatch: (ceil(w / 8), ceil(h / 8), 1).
// ============================================================================
var<workgroup> conv_halo_b: array<f16, 2400>; // 100 pixels x 24 (stride 24 = 48B) = 4.69 KB
var<workgroup> conv_b2: array<f16, 5768>;     // 2 x (24 x 120) + 8 tail pad = 11.27 KB
var<workgroup> conv_halo: array<f16, 3200>;   // used by conv_first & deconv_up2
var<workgroup> conv_b: array<f16, 3072>;      // used by conv_first

@compute @workgroup_size(256, 1, 1)
fn conv2d_3x3(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let bx = wid.x * 8u;
    let by = wid.y * 8u;
    let sg_row = (subgroup >> 2u) * 4u;
    let sg_n = (subgroup & 3u) * 32u;

    // Loop-invariant halo & weight indices (0 integer divisions inside k0/tap loops!)
    let h_pix0 = lane / 3u;
    let h_ck0 = lane - h_pix0 * 3u;
    let h_hy0 = h_pix0 / 10u;
    let h_hx0 = h_pix0 - h_hy0 * 10u;
    let h_dst0 = h_pix0 * 24u + (h_ck0 << 3u);
    let h_idx1 = lane + 256u;
    let h_pix1 = h_idx1 / 3u;
    let h_ck1 = h_idx1 - h_pix1 * 3u;
    let h_hy1 = h_pix1 / 10u;
    let h_hx1 = h_pix1 - h_hy1 * 10u;
    let h_dst1 = h_pix1 * 24u + (h_ck1 << 3u);

    let b_rk0 = lane / 15u;
    let b_cn0 = lane - b_rk0 * 15u;
    let b_off0 = b_rk0 * 120u + (b_cn0 << 3u);
    let b_idx1 = lane + 256u;
    let b_rk1 = b_idx1 / 15u;
    let b_cn1 = b_idx1 - b_rk1 * 15u;
    let b_off1 = b_rk1 * 120u + (b_cn1 << 3u);

    let wi = i32(p.w);
    let hi = i32(p.h);
    let h_iy0 = i32(by) - 1 + i32(h_hy0);
    let h_ix0 = i32(bx) - 1 + i32(h_hx0);
    let h_ok0 = h_iy0 >= 0 && h_iy0 < hi && h_ix0 >= 0 && h_ix0 < wi;
    let h_px0 = u32(max(h_iy0, 0)) * p.w + u32(max(h_ix0, 0));

    let h_iy1 = i32(by) - 1 + i32(h_hy1);
    let h_ix1 = i32(bx) - 1 + i32(h_hx1);
    let h_ok1 = (lane < 44u) && h_iy1 >= 0 && h_iy1 < hi && h_ix1 >= 0 && h_ix1 < wi;
    let h_px1 = u32(max(h_iy1, 0)) * p.w + u32(max(h_ix1, 0));

    var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
    var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
    var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
    var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;
    var c20: coop_mat8x8<f16, C>; var c21: coop_mat8x8<f16, C>;
    var c22: coop_mat8x8<f16, C>; var c23: coop_mat8x8<f16, C>;
    var c30: coop_mat8x8<f16, C>; var c31: coop_mat8x8<f16, C>;
    var c32: coop_mat8x8<f16, C>; var c33: coop_mat8x8<f16, C>;

    let tap_stride = 120u * 15u;

    for (var k0 = 0u; k0 < 120u; k0 = k0 + 24u) {
        let k0_8 = k0 >> 3u;
        {
            var v = vec4<u32>(0u);
            if h_ok0 {
                v = s0[h_px0 * 15u + k0_8 + h_ck0];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            conv_halo_b[h_dst0 + 0u] = p0.x; conv_halo_b[h_dst0 + 1u] = p0.y;
            conv_halo_b[h_dst0 + 2u] = p1.x; conv_halo_b[h_dst0 + 3u] = p1.y;
            conv_halo_b[h_dst0 + 4u] = p2.x; conv_halo_b[h_dst0 + 5u] = p2.y;
            conv_halo_b[h_dst0 + 6u] = p3.x; conv_halo_b[h_dst0 + 7u] = p3.y;
        }
        if lane < 44u {
            var v = vec4<u32>(0u);
            if h_ok1 {
                v = s0[h_px1 * 15u + k0_8 + h_ck1];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            conv_halo_b[h_dst1 + 0u] = p0.x; conv_halo_b[h_dst1 + 1u] = p0.y;
            conv_halo_b[h_dst1 + 2u] = p1.x; conv_halo_b[h_dst1 + 3u] = p1.y;
            conv_halo_b[h_dst1 + 4u] = p2.x; conv_halo_b[h_dst1 + 5u] = p2.y;
            conv_halo_b[h_dst1 + 6u] = p3.x; conv_halo_b[h_dst1 + 7u] = p3.y;
        }

        for (var tap = 0u; tap < 9u; tap = tap + 1u) {
            let dy = tap / 3u;
            let dx = tap - dy * 3u;
            let w_base = p.w_off + tap * tap_stride;
            let slot = (tap & 1u) * 2880u;

            {
                let v = s3[w_base + (k0 + b_rk0) * 15u + b_cn0];
                let p0 = load2h(v.x); let p1 = load2h(v.y);
                let p2 = load2h(v.z); let p3 = load2h(v.w);
                let dst = slot + b_off0;
                conv_b2[dst + 0u] = p0.x; conv_b2[dst + 1u] = p0.y;
                conv_b2[dst + 2u] = p1.x; conv_b2[dst + 3u] = p1.y;
                conv_b2[dst + 4u] = p2.x; conv_b2[dst + 5u] = p2.y;
                conv_b2[dst + 6u] = p3.x; conv_b2[dst + 7u] = p3.y;
            }
            if lane < 104u {
                let v = s3[w_base + (k0 + b_rk1) * 15u + b_cn1];
                let p0 = load2h(v.x); let p1 = load2h(v.y);
                let p2 = load2h(v.z); let p3 = load2h(v.w);
                let dst = slot + b_off1;
                conv_b2[dst + 0u] = p0.x; conv_b2[dst + 1u] = p0.y;
                conv_b2[dst + 2u] = p1.x; conv_b2[dst + 3u] = p1.y;
                conv_b2[dst + 4u] = p2.x; conv_b2[dst + 5u] = p2.y;
                conv_b2[dst + 6u] = p3.x; conv_b2[dst + 7u] = p3.y;
            }
            workgroupBarrier();

            let r0 = ((sg_row + 0u + dy) * 10u + dx) * 24u;
            let r1 = ((sg_row + 1u + dy) * 10u + dx) * 24u;
            let r2 = ((sg_row + 2u + dy) * 10u + dx) * 24u;
            let r3 = ((sg_row + 3u + dy) * 10u + dx) * 24u;

            for (var ks = 0u; ks < 24u; ks = ks + 8u) {
                let a0 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo_b[r0 + ks], 24u);
                let a1 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo_b[r1 + ks], 24u);
                let a2 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo_b[r2 + ks], 24u);
                let a3 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo_b[r3 + ks], 24u);
                let b0 = coopLoadT<coop_mat8x8<f16, B>>(&conv_b2[slot + ks * 120u + sg_n + 0u], 120u);
                let b1 = coopLoadT<coop_mat8x8<f16, B>>(&conv_b2[slot + ks * 120u + sg_n + 8u], 120u);
                let b2 = coopLoadT<coop_mat8x8<f16, B>>(&conv_b2[slot + ks * 120u + sg_n + 16u], 120u);
                let b3 = coopLoadT<coop_mat8x8<f16, B>>(&conv_b2[slot + ks * 120u + sg_n + 24u], 120u);

                c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
                c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
                c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
                c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
                c20 = coopMultiplyAdd(a2, b0, c20); c21 = coopMultiplyAdd(a2, b1, c21);
                c22 = coopMultiplyAdd(a2, b2, c22); c23 = coopMultiplyAdd(a2, b3, c23);
                c30 = coopMultiplyAdd(a3, b0, c30); c31 = coopMultiplyAdd(a3, b1, c31);
                c32 = coopMultiplyAdd(a3, b2, c32); c33 = coopMultiplyAdd(a3, b3, c33);
            }
        }
        // Single barrier at end of k0 protects conv_halo_b reload & epilogue conv_b2 reuse!
        workgroupBarrier();
    }

    let has_ln = (p.flags & FLAG_OUT_LN) != 0u;
    let lane16 = lane & 15u;
    let pix_in_sub = lane >> 4u;
    let lane_ok = lane16 < 15u;

    var g0 = vec4<f32>(0.0); var g1 = vec4<f32>(0.0);
    var b0 = vec4<f32>(0.0); var b1 = vec4<f32>(0.0);
    if has_ln && lane_ok {
        let off = lane16 << 1u;
        let gw0 = s3[p.p0 + off]; let gw1 = s3[p.p0 + off + 1u];
        let bw0 = s3[p.p1 + off]; let bw1 = s3[p.p1 + off + 1u];
        g0 = vec4<f32>(bitcast<f32>(gw0.x), bitcast<f32>(gw0.y), bitcast<f32>(gw0.z), bitcast<f32>(gw0.w));
        g1 = vec4<f32>(bitcast<f32>(gw1.x), bitcast<f32>(gw1.y), bitcast<f32>(gw1.z), bitcast<f32>(gw1.w));
        b0 = vec4<f32>(bitcast<f32>(bw0.x), bitcast<f32>(bw0.y), bitcast<f32>(bw0.z), bitcast<f32>(bw0.w));
        b1 = vec4<f32>(bitcast<f32>(bw1.x), bitcast<f32>(bw1.y), bitcast<f32>(bw1.z), bitcast<f32>(bw1.w));
    }

    // 2-phase epilogue (32 pixels per phase into conv_b2[32 x 120] -> ONLY 3 barriers!)
    for (var phase = 0u; phase < 2u; phase = phase + 1u) {
        if (subgroup >> 2u) == phase {
            coopStoreT(c00, &conv_b2[0u * 120u + sg_n + 0u], 120u);
            coopStoreT(c01, &conv_b2[0u * 120u + sg_n + 8u], 120u);
            coopStoreT(c02, &conv_b2[0u * 120u + sg_n + 16u], 120u);
            coopStoreT(c10, &conv_b2[8u * 120u + sg_n + 0u], 120u);
            coopStoreT(c11, &conv_b2[8u * 120u + sg_n + 8u], 120u);
            coopStoreT(c12, &conv_b2[8u * 120u + sg_n + 16u], 120u);
            coopStoreT(c20, &conv_b2[16u * 120u + sg_n + 0u], 120u);
            coopStoreT(c21, &conv_b2[16u * 120u + sg_n + 8u], 120u);
            coopStoreT(c22, &conv_b2[16u * 120u + sg_n + 16u], 120u);
            coopStoreT(c30, &conv_b2[24u * 120u + sg_n + 0u], 120u);
            coopStoreT(c31, &conv_b2[24u * 120u + sg_n + 8u], 120u);
            coopStoreT(c32, &conv_b2[24u * 120u + sg_n + 16u], 120u);
            if sg_n < 96u {
                coopStoreT(c03, &conv_b2[0u * 120u + sg_n + 24u], 120u);
                coopStoreT(c13, &conv_b2[8u * 120u + sg_n + 24u], 120u);
                coopStoreT(c23, &conv_b2[16u * 120u + sg_n + 24u], 120u);
                coopStoreT(c33, &conv_b2[24u * 120u + sg_n + 24u], 120u);
            }
        }
        workgroupBarrier();

        for (var sub = 0u; sub < 2u; sub = sub + 1u) {
            let pix = sub * 16u + pix_in_sub;
            let py = by + phase * 4u + (pix >> 3u);
            let px = bx + (pix & 7u);
            let valid = (py < p.h) && (px < p.w) && lane_ok;
            let dst = (py * p.w + px) * 15u + lane16;
            var v0 = vec4<f32>(0.0);
            var v1 = vec4<f32>(0.0);
            if valid {
                let s = pix * 120u + (lane16 << 3u);
                let rv = s2[dst];
                let r01 = unpack2x16float(rv.x); let r23 = unpack2x16float(rv.y);
                let r45 = unpack2x16float(rv.z); let r67 = unpack2x16float(rv.w);
                v0 = vec4<f32>(f32(conv_b2[s + 0u]), f32(conv_b2[s + 1u]), f32(conv_b2[s + 2u]), f32(conv_b2[s + 3u])) + vec4<f32>(r01, r23);
                v1 = vec4<f32>(f32(conv_b2[s + 4u]), f32(conv_b2[s + 5u]), f32(conv_b2[s + 6u]), f32(conv_b2[s + 7u])) + vec4<f32>(r45, r67);
                out_buf[dst] = vec4<u32>(
                    pack2x16float(v0.xy), pack2x16float(v0.zw),
                    pack2x16float(v1.xy), pack2x16float(v1.zw),
                );
            }
            if has_ln {
                let sum_p = select(0.0, v0.x + v0.y + v0.z + v0.w + v1.x + v1.y + v1.z + v1.w, valid);
                let mean = warp_sum16(sum_p) * (1.0 / 120.0);
                let d0 = v0 - vec4<f32>(mean);
                let d1 = v1 - vec4<f32>(mean);
                let sq_p = select(0.0, dot(d0, d0) + dot(d1, d1), valid);
                let inv_std = inverseSqrt(warp_sum16(sq_p) * (1.0 / 120.0) + 1e-5);
                if valid {
                    let n0 = fma(d0 * inv_std, g0, b0);
                    let n1 = fma(d1 * inv_std, g1, b1);
                    out2_buf[dst] = vec4<u32>(
                        pack2x16float(n0.xy), pack2x16float(n0.zw),
                        pack2x16float(n1.xy), pack2x16float(n1.zw),
                    );
                }
            }
        }
        if phase == 0u {
            workgroupBarrier();
        }
    }
}

// ============================================================================
// Dedicated conv_first_3x3 (in_ch = 8 for 4x or 16 for 2x -> out_ch = 120)
// Single k0 pass + bias + fused LayerNorm(g0.b0.n1) -> out2_buf!
// Dispatch: (ceil(w / 8), ceil(h / 8), 1).
// ============================================================================
@compute @workgroup_size(256, 1, 1)
fn conv_first_3x3(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let k_len = p.in_ch; // 8 or 16
    let k8 = k_len >> 3u; // 1 or 2
    let tap_stride = k_len * 15u;
    let bx = wid.x * 8u;
    let by = wid.y * 8u;
    let sg_row = (subgroup >> 2u) * 4u;
    let sg_n = (subgroup & 3u) * 32u;

    var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
    var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
    var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
    var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;
    var c20: coop_mat8x8<f16, C>; var c21: coop_mat8x8<f16, C>;
    var c22: coop_mat8x8<f16, C>; var c23: coop_mat8x8<f16, C>;
    var c30: coop_mat8x8<f16, C>; var c31: coop_mat8x8<f16, C>;
    var c32: coop_mat8x8<f16, C>; var c33: coop_mat8x8<f16, C>;

    let wi = i32(p.w);
    let hi = i32(p.h);
    let bxi = i32(bx) - 1;
    let byi = i32(by) - 1;

    // Load 10x10 x 16 = 200 vec4<u32> (100 threads if k8=1, 200 if k8=2)
    if lane < 200u {
        let pix = lane >> 1u;
        let ck8 = lane & 1u;
        let hy = pix / 10u;
        let hx = pix - hy * 10u;
        let iy = byi + i32(hy);
        let ix = bxi + i32(hx);
        var v = vec4<u32>(0u);
        if iy >= 0 && iy < hi && ix >= 0 && ix < wi && ck8 < k8 {
            v = s0[(u32(iy) * p.w + u32(ix)) * k8 + ck8];
        }
        let p0 = load2h(v.x); let p1 = load2h(v.y);
        let p2 = load2h(v.z); let p3 = load2h(v.w);
        let dst = pix * 24u + (ck8 << 3u);
        conv_halo[dst + 0u] = p0.x; conv_halo[dst + 1u] = p0.y;
        conv_halo[dst + 2u] = p1.x; conv_halo[dst + 3u] = p1.y;
        conv_halo[dst + 4u] = p2.x; conv_halo[dst + 5u] = p2.y;
        conv_halo[dst + 6u] = p3.x; conv_halo[dst + 7u] = p3.y;
    }

    for (var tap = 0u; tap < 9u; tap = tap + 1u) {
        let dy = tap / 3u;
        let dx = tap - dy * 3u;
        let w_base = p.w_off + tap * tap_stride;

        // Load 16 x 15 = 240 vec4<u32> -> 1 load/thread!
        if lane < 240u {
            let rk = lane / 15u;
            let cn8 = lane - rk * 15u;
            var v = vec4<u32>(0u);
            if rk < k_len {
                v = s3[w_base + rk * 15u + cn8];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            let dst = rk * 128u + (cn8 << 3u);
            conv_b[dst + 0u] = p0.x; conv_b[dst + 1u] = p0.y;
            conv_b[dst + 2u] = p1.x; conv_b[dst + 3u] = p1.y;
            conv_b[dst + 4u] = p2.x; conv_b[dst + 5u] = p2.y;
            conv_b[dst + 6u] = p3.x; conv_b[dst + 7u] = p3.y;
        }
        workgroupBarrier();

        let r0 = ((sg_row + 0u + dy) * 10u + dx) * 24u;
        let r1 = ((sg_row + 1u + dy) * 10u + dx) * 24u;
        let r2 = ((sg_row + 2u + dy) * 10u + dx) * 24u;
        let r3 = ((sg_row + 3u + dy) * 10u + dx) * 24u;

        for (var ks = 0u; ks < 16u; ks = ks + 8u) {
            let a0 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[r0 + ks], 24u);
            let a1 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[r1 + ks], 24u);
            let a2 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[r2 + ks], 24u);
            let a3 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[r3 + ks], 24u);
            let b0 = coopLoadT<coop_mat8x8<f16, B>>(&conv_b[ks * 128u + sg_n + 0u], 128u);
            let b1 = coopLoadT<coop_mat8x8<f16, B>>(&conv_b[ks * 128u + sg_n + 8u], 128u);
            let b2 = coopLoadT<coop_mat8x8<f16, B>>(&conv_b[ks * 128u + sg_n + 16u], 128u);
            let b3 = coopLoadT<coop_mat8x8<f16, B>>(&conv_b[ks * 128u + sg_n + 24u], 128u);

            c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
            c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
            c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
            c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
            c20 = coopMultiplyAdd(a2, b0, c20); c21 = coopMultiplyAdd(a2, b1, c21);
            c22 = coopMultiplyAdd(a2, b2, c22); c23 = coopMultiplyAdd(a2, b3, c23);
            c30 = coopMultiplyAdd(a3, b0, c30); c31 = coopMultiplyAdd(a3, b1, c31);
            c32 = coopMultiplyAdd(a3, b2, c32); c33 = coopMultiplyAdd(a3, b3, c33);
        }
        workgroupBarrier();
    }

    let lane16 = lane & 15u;
    let pix_in_ph = lane >> 4u;
    let lane_ok = lane16 < 15u;
    var g0 = vec4<f32>(0.0); var g1 = vec4<f32>(0.0);
    var b0 = vec4<f32>(0.0); var b1 = vec4<f32>(0.0);
    var bi0 = vec4<f32>(0.0); var bi1 = vec4<f32>(0.0);
    if lane_ok {
        let off = lane16 << 1u;
        let gw0 = s3[p.p0 + off]; let gw1 = s3[p.p0 + off + 1u];
        let bw0 = s3[p.p1 + off]; let bw1 = s3[p.p1 + off + 1u];
        g0 = vec4<f32>(bitcast<f32>(gw0.x), bitcast<f32>(gw0.y), bitcast<f32>(gw0.z), bitcast<f32>(gw0.w));
        g1 = vec4<f32>(bitcast<f32>(gw1.x), bitcast<f32>(gw1.y), bitcast<f32>(gw1.z), bitcast<f32>(gw1.w));
        b0 = vec4<f32>(bitcast<f32>(bw0.x), bitcast<f32>(bw0.y), bitcast<f32>(bw0.z), bitcast<f32>(bw0.w));
        b1 = vec4<f32>(bitcast<f32>(bw1.x), bitcast<f32>(bw1.y), bitcast<f32>(bw1.z), bitcast<f32>(bw1.w));
        let biv = s3[p.b_off + lane16];
        bi0 = vec4<f32>(unpack2x16float(biv.x), unpack2x16float(biv.y));
        bi1 = vec4<f32>(unpack2x16float(biv.z), unpack2x16float(biv.w));
    }

    for (var ph = 0u; ph < 4u; ph = ph + 1u) {
        if (subgroup >> 2u) == (ph >> 1u) {
            if (ph & 1u) == 0u {
                coopStoreT(c00, &conv_b[0u * 128u + sg_n + 0u], 128u);
                coopStoreT(c01, &conv_b[0u * 128u + sg_n + 8u], 128u);
                coopStoreT(c02, &conv_b[0u * 128u + sg_n + 16u], 128u);
                coopStoreT(c03, &conv_b[0u * 128u + sg_n + 24u], 128u);
                coopStoreT(c10, &conv_b[8u * 128u + sg_n + 0u], 128u);
                coopStoreT(c11, &conv_b[8u * 128u + sg_n + 8u], 128u);
                coopStoreT(c12, &conv_b[8u * 128u + sg_n + 16u], 128u);
                coopStoreT(c13, &conv_b[8u * 128u + sg_n + 24u], 128u);
            } else {
                coopStoreT(c20, &conv_b[0u * 128u + sg_n + 0u], 128u);
                coopStoreT(c21, &conv_b[0u * 128u + sg_n + 8u], 128u);
                coopStoreT(c22, &conv_b[0u * 128u + sg_n + 16u], 128u);
                coopStoreT(c23, &conv_b[0u * 128u + sg_n + 24u], 128u);
                coopStoreT(c30, &conv_b[8u * 128u + sg_n + 0u], 128u);
                coopStoreT(c31, &conv_b[8u * 128u + sg_n + 8u], 128u);
                coopStoreT(c32, &conv_b[8u * 128u + sg_n + 16u], 128u);
                coopStoreT(c33, &conv_b[8u * 128u + sg_n + 24u], 128u);
            }
        }
        workgroupBarrier();

        let py = by + ph * 2u + (pix_in_ph >> 3u);
        let px = bx + (pix_in_ph & 7u);
        let valid = (py < p.h) && (px < p.w) && lane_ok;
        let dst = (py * p.w + px) * 15u + lane16;
        var v0 = vec4<f32>(0.0);
        var v1 = vec4<f32>(0.0);
        if valid {
            let s = pix_in_ph * 128u + (lane16 << 3u);
            v0 = vec4<f32>(f32(conv_b[s + 0u]), f32(conv_b[s + 1u]), f32(conv_b[s + 2u]), f32(conv_b[s + 3u])) + bi0;
            v1 = vec4<f32>(f32(conv_b[s + 4u]), f32(conv_b[s + 5u]), f32(conv_b[s + 6u]), f32(conv_b[s + 7u])) + bi1;
            out_buf[dst] = vec4<u32>(
                pack2x16float(v0.xy), pack2x16float(v0.zw),
                pack2x16float(v1.xy), pack2x16float(v1.zw),
            );
        }
        let sum_p = select(0.0, v0.x + v0.y + v0.z + v0.w + v1.x + v1.y + v1.z + v1.w, valid);
        let mean = warp_sum16(sum_p) * (1.0 / 120.0);
        let d0 = v0 - vec4<f32>(mean);
        let d1 = v1 - vec4<f32>(mean);
        let sq_p = select(0.0, dot(d0, d0) + dot(d1, d1), valid);
        let inv_std = inverseSqrt(warp_sum16(sq_p) * (1.0 / 120.0) + 1e-5);
        if valid {
            let n0 = fma(d0 * inv_std, g0, b0);
            let n1 = fma(d1 * inv_std, g1, b1);
            out2_buf[dst] = vec4<u32>(
                pack2x16float(n0.xy), pack2x16float(n0.zw),
                pack2x16float(n1.xy), pack2x16float(n1.zw),
            );
        }
        workgroupBarrier();
    }
}

// ============================================================================
// Dedicated ultra-fast 3x3 RGB Conv for upsampler.3 (3 -> 3, 1 vec4/px).
// Dispatch: (ceil(w / 16), ceil(h / 16), 1).
// ============================================================================
@compute @workgroup_size(16, 16, 1)
fn conv3x3_rgb(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    if x >= p.w || y >= p.h {
        return;
    }
    let wi = i32(p.w);
    let hi = i32(p.h);
    let bv = s3[p.b_off];
    let b01 = unpack2x16float(bv.x);
    let b2 = unpack2x16float(bv.y).x;
    var o0 = b01.x;
    var o1 = b01.y;
    var o2 = b2;

    // Weights stored as [9, 4, 8] -> 4 vec4<u32> per tap (1 vec4 per ic: w[o0,o1], w[o2,0], 0, 0).
    for (var dy = 0i; dy < 3i; dy = dy + 1i) {
        let iy = i32(y) + dy - 1;
        if iy >= 0 && iy < hi {
            let row_base = u32(iy) * p.w;
            for (var dx = 0i; dx < 3i; dx = dx + 1i) {
                let ix = i32(x) + dx - 1;
                if ix >= 0 && ix < wi {
                    let pv = s0[row_base + u32(ix)];
                    let rg = unpack2x16float(pv.x);
                    let b = unpack2x16float(pv.y).x;
                    let wb = p.w_off + u32(dy * 3 + dx) * 4u;

                    let w0 = s3[wb + 0u];
                    let w1 = s3[wb + 1u];
                    let w2 = s3[wb + 2u];
                    let w0_01 = unpack2x16float(w0.x); let w0_2 = unpack2x16float(w0.y).x;
                    let w1_01 = unpack2x16float(w1.x); let w1_2 = unpack2x16float(w1.y).x;
                    let w2_01 = unpack2x16float(w2.x); let w2_2 = unpack2x16float(w2.y).x;

                    o0 = fma(rg.x, w0_01.x, fma(rg.y, w1_01.x, fma(b, w2_01.x, o0)));
                    o1 = fma(rg.x, w0_01.y, fma(rg.y, w1_01.y, fma(b, w2_01.y, o1)));
                    o2 = fma(rg.x, w0_2, fma(rg.y, w1_2, fma(b, w2_2, o2)));
                }
            }
        }
    }

    out_buf[y * p.w + x] = vec4<u32>(
        pack2x16float(vec2<f32>(o0, o1)),
        pack2x16float(vec2<f32>(o2, 0.0)),
        0u,
        0u,
    );
}

// ============================================================================
// 2D Spatial Halo ConvTranspose2d 4x4 s=2 p=1 for up0 (120 -> 120, BK=40 = 3 iters!).
// Total TG SRAM: up0_halo(6.33K) + up0_b(9.39K) = 15.72 KB <= 16 KB!
// 2-phase epilogue, zero integer divisions inside K/tap loops!
// Dispatch: (ceil(in_w / 8), ceil(in_h / 8), 4).
// ============================================================================
var<workgroup> up0_halo: array<f16, 3240>; // 81 pixels x 40 = 6.33 KB
var<workgroup> up0_b: array<f16, 4808>;    // 40 x 120 + 8 tail pad = 9.39 KB

@compute @workgroup_size(256, 1, 1)
fn deconv_up0_4x4(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let out_w = p.w;
    let out_h = p.h;
    let in_w = out_w >> 1u;
    let in_h = out_h >> 1u;
    let tap_stride = 120u * 15u;

    let bx = wid.x * 8u;
    let by = wid.y * 8u;
    let sub = wid.z;
    let py = sub >> 1u;
    let px = sub & 1u;

    let sg_row = (subgroup >> 2u) * 4u;
    let sg_n = (subgroup & 3u) * 32u;

    let in_wi = i32(in_w);
    let in_hi = i32(in_h);
    let x_off = i32(bx) + i32(px) - 1;
    let y_off = i32(by) + i32(py) - 1;

    // Loop-invariant indices for 9x9 x 5 = 405 vec4 halo loads
    let h_pix0 = lane / 5u;
    let h_ck0 = lane - h_pix0 * 5u;
    let h_hy0 = h_pix0 / 9u;
    let h_hx0 = h_pix0 - h_hy0 * 9u;
    let h_iy0 = y_off + i32(h_hy0);
    let h_ix0 = x_off + i32(h_hx0);
    let h_ok0 = h_iy0 >= 0 && h_iy0 < in_hi && h_ix0 >= 0 && h_ix0 < in_wi;
    let h_px0 = u32(max(h_iy0, 0)) * in_w + u32(max(h_ix0, 0));
    let h_dst0 = h_pix0 * 40u + (h_ck0 << 3u);

    let h_idx1 = lane + 256u;
    let h_pix1 = h_idx1 / 5u;
    let h_ck1 = h_idx1 - h_pix1 * 5u;
    let h_hy1 = h_pix1 / 9u;
    let h_hx1 = h_pix1 - h_hy1 * 9u;
    let h_iy1 = y_off + i32(h_hy1);
    let h_ix1 = x_off + i32(h_hx1);
    let h_ok1 = (lane < 149u) && h_iy1 >= 0 && h_iy1 < in_hi && h_ix1 >= 0 && h_ix1 < in_wi;
    let h_px1 = u32(max(h_iy1, 0)) * in_w + u32(max(h_ix1, 0));
    let h_dst1 = h_pix1 * 40u + (h_ck1 << 3u);

    // Loop-invariant indices for 40 x 15 = 600 vec4 weight loads
    let b_rk0 = lane / 15u;
    let b_cn0 = lane - b_rk0 * 15u;
    let b_dst0 = b_rk0 * 120u + (b_cn0 << 3u);
    let b_idx1 = lane + 256u;
    let b_rk1 = b_idx1 / 15u;
    let b_cn1 = b_idx1 - b_rk1 * 15u;
    let b_dst1 = b_rk1 * 120u + (b_cn1 << 3u);
    let b_idx2 = lane + 512u;
    let b_rk2 = b_idx2 / 15u;
    let b_cn2 = b_idx2 - b_rk2 * 15u;
    let b_dst2 = b_rk2 * 120u + (b_cn2 << 3u);

    var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
    var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
    var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
    var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;
    var c20: coop_mat8x8<f16, C>; var c21: coop_mat8x8<f16, C>;
    var c22: coop_mat8x8<f16, C>; var c23: coop_mat8x8<f16, C>;
    var c30: coop_mat8x8<f16, C>; var c31: coop_mat8x8<f16, C>;
    var c32: coop_mat8x8<f16, C>; var c33: coop_mat8x8<f16, C>;

    for (var k0 = 0u; k0 < 120u; k0 = k0 + 40u) {
        let k0_8 = k0 >> 3u;
        {
            var v = vec4<u32>(0u);
            if h_ok0 {
                v = s0[h_px0 * 15u + k0_8 + h_ck0];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            up0_halo[h_dst0 + 0u] = p0.x; up0_halo[h_dst0 + 1u] = p0.y;
            up0_halo[h_dst0 + 2u] = p1.x; up0_halo[h_dst0 + 3u] = p1.y;
            up0_halo[h_dst0 + 4u] = p2.x; up0_halo[h_dst0 + 5u] = p2.y;
            up0_halo[h_dst0 + 6u] = p3.x; up0_halo[h_dst0 + 7u] = p3.y;
        }
        if lane < 149u {
            var v = vec4<u32>(0u);
            if h_ok1 {
                v = s0[h_px1 * 15u + k0_8 + h_ck1];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            up0_halo[h_dst1 + 0u] = p0.x; up0_halo[h_dst1 + 1u] = p0.y;
            up0_halo[h_dst1 + 2u] = p1.x; up0_halo[h_dst1 + 3u] = p1.y;
            up0_halo[h_dst1 + 4u] = p2.x; up0_halo[h_dst1 + 5u] = p2.y;
            up0_halo[h_dst1 + 6u] = p3.x; up0_halo[h_dst1 + 7u] = p3.y;
        }

        for (var t = 0u; t < 4u; t = t + 1u) {
            let ty = t >> 1u;
            let tx = t & 1u;
            let ky = (py ^ 1u) + ty * 2u;
            let kx = (px ^ 1u) + tx * 2u;
            let tap = ky * 4u + kx;
            let w_base = p.w_off + tap * tap_stride;

            {
                let v = s3[w_base + (k0 + b_rk0) * 15u + b_cn0];
                let p0 = load2h(v.x); let p1 = load2h(v.y);
                let p2 = load2h(v.z); let p3 = load2h(v.w);
                up0_b[b_dst0 + 0u] = p0.x; up0_b[b_dst0 + 1u] = p0.y;
                up0_b[b_dst0 + 2u] = p1.x; up0_b[b_dst0 + 3u] = p1.y;
                up0_b[b_dst0 + 4u] = p2.x; up0_b[b_dst0 + 5u] = p2.y;
                up0_b[b_dst0 + 6u] = p3.x; up0_b[b_dst0 + 7u] = p3.y;
            }
            {
                let v = s3[w_base + (k0 + b_rk1) * 15u + b_cn1];
                let p0 = load2h(v.x); let p1 = load2h(v.y);
                let p2 = load2h(v.z); let p3 = load2h(v.w);
                up0_b[b_dst1 + 0u] = p0.x; up0_b[b_dst1 + 1u] = p0.y;
                up0_b[b_dst1 + 2u] = p1.x; up0_b[b_dst1 + 3u] = p1.y;
                up0_b[b_dst1 + 4u] = p2.x; up0_b[b_dst1 + 5u] = p2.y;
                up0_b[b_dst1 + 6u] = p3.x; up0_b[b_dst1 + 7u] = p3.y;
            }
            if lane < 88u {
                let v = s3[w_base + (k0 + b_rk2) * 15u + b_cn2];
                let p0 = load2h(v.x); let p1 = load2h(v.y);
                let p2 = load2h(v.z); let p3 = load2h(v.w);
                up0_b[b_dst2 + 0u] = p0.x; up0_b[b_dst2 + 1u] = p0.y;
                up0_b[b_dst2 + 2u] = p1.x; up0_b[b_dst2 + 3u] = p1.y;
                up0_b[b_dst2 + 4u] = p2.x; up0_b[b_dst2 + 5u] = p2.y;
                up0_b[b_dst2 + 6u] = p3.x; up0_b[b_dst2 + 7u] = p3.y;
            }
            workgroupBarrier();

            let hdy = 1u - ty;
            let hdx = 1u - tx;
            let r0 = ((sg_row + 0u + hdy) * 9u + hdx) * 40u;
            let r1 = ((sg_row + 1u + hdy) * 9u + hdx) * 40u;
            let r2 = ((sg_row + 2u + hdy) * 9u + hdx) * 40u;
            let r3 = ((sg_row + 3u + hdy) * 9u + hdx) * 40u;

            for (var ks = 0u; ks < 40u; ks = ks + 8u) {
                let a0 = coopLoadT<coop_mat8x8<f16, A>>(&up0_halo[r0 + ks], 40u);
                let a1 = coopLoadT<coop_mat8x8<f16, A>>(&up0_halo[r1 + ks], 40u);
                let a2 = coopLoadT<coop_mat8x8<f16, A>>(&up0_halo[r2 + ks], 40u);
                let a3 = coopLoadT<coop_mat8x8<f16, A>>(&up0_halo[r3 + ks], 40u);
                let b0 = coopLoadT<coop_mat8x8<f16, B>>(&up0_b[ks * 120u + sg_n + 0u], 120u);
                let b1 = coopLoadT<coop_mat8x8<f16, B>>(&up0_b[ks * 120u + sg_n + 8u], 120u);
                let b2 = coopLoadT<coop_mat8x8<f16, B>>(&up0_b[ks * 120u + sg_n + 16u], 120u);
                let b3 = coopLoadT<coop_mat8x8<f16, B>>(&up0_b[ks * 120u + sg_n + 24u], 120u);

                c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
                c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
                c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
                c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
                c20 = coopMultiplyAdd(a2, b0, c20); c21 = coopMultiplyAdd(a2, b1, c21);
                c22 = coopMultiplyAdd(a2, b2, c22); c23 = coopMultiplyAdd(a2, b3, c23);
                c30 = coopMultiplyAdd(a3, b0, c30); c31 = coopMultiplyAdd(a3, b1, c31);
                c32 = coopMultiplyAdd(a3, b2, c32); c33 = coopMultiplyAdd(a3, b3, c33);
            }
            workgroupBarrier();
        }
    }

    let lane16 = lane & 15u;
    let pix_in_sub = lane >> 4u;
    let lane_ok = lane16 < 15u;
    var bi0 = vec4<f32>(0.0); var bi1 = vec4<f32>(0.0);
    if lane_ok {
        let bv = s3[p.b_off + lane16];
        bi0 = vec4<f32>(unpack2x16float(bv.x), unpack2x16float(bv.y));
        bi1 = vec4<f32>(unpack2x16float(bv.z), unpack2x16float(bv.w));
    }

    for (var phase = 0u; phase < 2u; phase = phase + 1u) {
        if (subgroup >> 2u) == phase {
            coopStoreT(c00, &up0_b[0u * 120u + sg_n + 0u], 120u);
            coopStoreT(c01, &up0_b[0u * 120u + sg_n + 8u], 120u);
            coopStoreT(c02, &up0_b[0u * 120u + sg_n + 16u], 120u);
            coopStoreT(c10, &up0_b[8u * 120u + sg_n + 0u], 120u);
            coopStoreT(c11, &up0_b[8u * 120u + sg_n + 8u], 120u);
            coopStoreT(c12, &up0_b[8u * 120u + sg_n + 16u], 120u);
            coopStoreT(c20, &up0_b[16u * 120u + sg_n + 0u], 120u);
            coopStoreT(c21, &up0_b[16u * 120u + sg_n + 8u], 120u);
            coopStoreT(c22, &up0_b[16u * 120u + sg_n + 16u], 120u);
            coopStoreT(c30, &up0_b[24u * 120u + sg_n + 0u], 120u);
            coopStoreT(c31, &up0_b[24u * 120u + sg_n + 8u], 120u);
            coopStoreT(c32, &up0_b[24u * 120u + sg_n + 16u], 120u);
            if sg_n < 96u {
                coopStoreT(c03, &up0_b[0u * 120u + sg_n + 24u], 120u);
                coopStoreT(c13, &up0_b[8u * 120u + sg_n + 24u], 120u);
                coopStoreT(c23, &up0_b[16u * 120u + sg_n + 24u], 120u);
                coopStoreT(c33, &up0_b[24u * 120u + sg_n + 24u], 120u);
            }
        }
        workgroupBarrier();

        for (var sub = 0u; sub < 2u; sub = sub + 1u) {
            let pix = sub * 16u + pix_in_sub;
            let iy = by + phase * 4u + (pix >> 3u);
            let ix = bx + (pix & 7u);
            if iy < in_h && ix < in_w && lane_ok {
                let s = pix * 120u + (lane16 << 3u);
                let v0 = gelu2(vec2<f32>(f32(up0_b[s + 0u]), f32(up0_b[s + 1u])) + bi0.xy);
                let v1 = gelu2(vec2<f32>(f32(up0_b[s + 2u]), f32(up0_b[s + 3u])) + bi0.zw);
                let v2 = gelu2(vec2<f32>(f32(up0_b[s + 4u]), f32(up0_b[s + 5u])) + bi1.xy);
                let v3 = gelu2(vec2<f32>(f32(up0_b[s + 6u]), f32(up0_b[s + 7u])) + bi1.zw);
                let oy = iy * 2u + py;
                let ox = ix * 2u + px;
                out_buf[(oy * out_w + ox) * 15u + lane16] = vec4<u32>(
                    pack2x16float(v0), pack2x16float(v1),
                    pack2x16float(v2), pack2x16float(v3),
                );
            }
        }
        if phase == 0u {
            workgroupBarrier();
        }
    }
}

// ============================================================================
// Fused 4-subpixel ConvTranspose2d 4x4 s=2 p=1 for up2 (120 -> 3, BK=24 = 5 iters!).
// Total TG SRAM: conv_halo(6.4K) + up2_w(6.0K) = 12.4 KB! ONLY 5 K-BARRIERS!
// Dispatch: (ceil(in_w / 8), ceil(in_h / 8), 1).
// ============================================================================
var<workgroup> up2_w: array<f16, 3072>; // 16 taps x 24 K x 8 N = 6.0 KB

@compute @workgroup_size(128, 1, 1)
fn deconv_up2_4x4(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let out_w = p.w;
    let out_h = p.h;
    let in_w = out_w >> 1u;
    let in_h = out_h >> 1u;

    let bx = wid.x * 8u;
    let by = wid.y * 8u;
    let sub = subgroup & 3u;
    let py = sub >> 1u;
    let px = sub & 1u;

    var c0: coop_mat8x8<f16, C>; var c1: coop_mat8x8<f16, C>;
    var c2: coop_mat8x8<f16, C>; var c3: coop_mat8x8<f16, C>;
    var c4: coop_mat8x8<f16, C>; var c5: coop_mat8x8<f16, C>;
    var c6: coop_mat8x8<f16, C>; var c7: coop_mat8x8<f16, C>;

    let in_wi = i32(in_w);
    let in_hi = i32(in_h);
    let bxi = i32(bx) - 1;
    let byi = i32(by) - 1;

    for (var k0 = 0u; k0 < 120u; k0 = k0 + 24u) {
        let k0_8 = k0 >> 3u;
        // Load 10x10 x 24 = 300 vec4<u32>
        for (var idx = lane; idx < 300u; idx = idx + 128u) {
            let pix = idx / 3u;
            let ck8 = idx - pix * 3u;
            let hy = pix / 10u;
            let hx = pix - hy * 10u;
            let iy = byi + i32(hy);
            let ix = bxi + i32(hx);
            var v = vec4<u32>(0u);
            if iy >= 0 && iy < in_hi && ix >= 0 && ix < in_wi {
                v = s0[(u32(iy) * in_w + u32(ix)) * 15u + k0_8 + ck8];
            }
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            let dst = pix * 32u + (ck8 << 3u);
            conv_halo[dst + 0u] = p0.x; conv_halo[dst + 1u] = p0.y;
            conv_halo[dst + 2u] = p1.x; conv_halo[dst + 3u] = p1.y;
            conv_halo[dst + 4u] = p2.x; conv_halo[dst + 5u] = p2.y;
            conv_halo[dst + 6u] = p3.x; conv_halo[dst + 7u] = p3.y;
        }
        // Load 16 taps x 24 K = 384 vec4<u32> -> 3 loads/thread!
        for (var i = 0u; i < 3u; i = i + 1u) {
            let idx = lane + i * 128u;
            let tap = idx / 24u;
            let rk = idx - tap * 24u;
            let v = s3[p.w_off + tap * 120u + (k0 + rk)];
            let p0 = load2h(v.x); let p1 = load2h(v.y);
            let p2 = load2h(v.z); let p3 = load2h(v.w);
            let dst = idx << 3u;
            up2_w[dst + 0u] = p0.x; up2_w[dst + 1u] = p0.y;
            up2_w[dst + 2u] = p1.x; up2_w[dst + 3u] = p1.y;
            up2_w[dst + 4u] = p2.x; up2_w[dst + 5u] = p2.y;
            up2_w[dst + 6u] = p3.x; up2_w[dst + 7u] = p3.y;
        }
        workgroupBarrier();

        for (var t = 0u; t < 4u; t = t + 1u) {
            let ty = t >> 1u;
            let tx = t & 1u;
            let ky = (py ^ 1u) + ty * 2u;
            let kx = (px ^ 1u) + tx * 2u;
            let tap = ky * 4u + kx;
            let w_off_sh = tap * 192u; // 24 * 8

            let hdy = (1u - ty) + py;
            let hdx = (1u - tx) + px;
            for (var ks = 0u; ks < 24u; ks = ks + 8u) {
                let b = coopLoadT<coop_mat8x8<f16, B>>(&up2_w[w_off_sh + ks * 8u], 8u);
                let a0 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[((0u + hdy) * 10u + hdx) * 32u + ks], 32u);
                let a1 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[((1u + hdy) * 10u + hdx) * 32u + ks], 32u);
                let a2 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[((2u + hdy) * 10u + hdx) * 32u + ks], 32u);
                let a3 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[((3u + hdy) * 10u + hdx) * 32u + ks], 32u);
                let a4 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[((4u + hdy) * 10u + hdx) * 32u + ks], 32u);
                let a5 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[((5u + hdy) * 10u + hdx) * 32u + ks], 32u);
                let a6 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[((6u + hdy) * 10u + hdx) * 32u + ks], 32u);
                let a7 = coopLoadT<coop_mat8x8<f16, A>>(&conv_halo[((7u + hdy) * 10u + hdx) * 32u + ks], 32u);
                c0 = coopMultiplyAdd(a0, b, c0); c1 = coopMultiplyAdd(a1, b, c1);
                c2 = coopMultiplyAdd(a2, b, c2); c3 = coopMultiplyAdd(a3, b, c3);
                c4 = coopMultiplyAdd(a4, b, c4); c5 = coopMultiplyAdd(a5, b, c5);
                c6 = coopMultiplyAdd(a6, b, c6); c7 = coopMultiplyAdd(a7, b, c7);
            }
        }
        workgroupBarrier();
    }

    let base_sh = sub * 512u;
    coopStoreT(c0, &up2_w[base_sh + 0u * 64u], 8u);
    coopStoreT(c1, &up2_w[base_sh + 1u * 64u], 8u);
    coopStoreT(c2, &up2_w[base_sh + 2u * 64u], 8u);
    coopStoreT(c3, &up2_w[base_sh + 3u * 64u], 8u);
    coopStoreT(c4, &up2_w[base_sh + 4u * 64u], 8u);
    coopStoreT(c5, &up2_w[base_sh + 5u * 64u], 8u);
    coopStoreT(c6, &up2_w[base_sh + 6u * 64u], 8u);
    coopStoreT(c7, &up2_w[base_sh + 7u * 64u], 8u);
    workgroupBarrier();

    let bv = s3[p.b_off];
    let b01 = unpack2x16float(bv.x);
    let b2 = unpack2x16float(bv.y).x;
    for (var i = 0u; i < 2u; i = i + 1u) {
        let p_idx = lane + i * 128u;
        let oy_loc = p_idx >> 4u;
        let ox_loc = p_idx & 15u;
        let oy = by * 2u + oy_loc;
        let ox = bx * 2u + ox_loc;
        if oy < out_h && ox < out_w {
            let sub_o = ((oy_loc & 1u) << 1u) | (ox_loc & 1u);
            let iy_loc = oy_loc >> 1u;
            let ix_loc = ox_loc >> 1u;
            let s_off = sub_o * 512u + (iy_loc * 8u + ix_loc) * 8u;
            let rg = vec2<f32>(f32(up2_w[s_off]), f32(up2_w[s_off + 1u])) + b01;
            let bval = f32(up2_w[s_off + 2u]) + b2;
            out_buf[oy * out_w + ox] = vec4<u32>(
                pack2x16float(rg),
                pack2x16float(vec2<f32>(bval, 0.0)),
                0u,
                0u,
            );
        }
    }
}

// ============================================================================
// 8x4 TG-Halo Depthwise 3x3 Conv for Spatial block.conv (C=120, + GELU).
// Uses 14.06 KB TG halo (10x6 x 15 vec4<u32>, only 1.875x pixel over-read vs
// 2.25x, zero subgroup shuffles, direct coalesced 128-bit stores!).
// Dispatch: (ceil(w / 8), ceil(h / 4), 1).
// ============================================================================
@compute @workgroup_size(128, 1, 1)
fn dwconv_3x3(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let bx = wid.x * 8u;
    let by = wid.y * 4u;
    let wi = i32(p.w);
    let hi = i32(p.h);
    let bxi = i32(bx) - 1;
    let byi = i32(by) - 1;

    for (var idx = lane; idx < 900u; idx = idx + 128u) {
        let pix = idx / 15u;
        let c8 = idx - pix * 15u;
        let hy = pix / 10u;
        let hx = pix - hy * 10u;
        let iy = byi + i32(hy);
        let ix = bxi + i32(hx);
        var v = vec4<u32>(0u);
        if iy >= 0 && iy < hi && ix >= 0 && ix < wi {
            v = s0[(u32(iy) * p.w + u32(ix)) * 15u + c8];
        }
        sg_halo[idx] = v;
    }
    workgroupBarrier();

    let lane16 = lane & 15u;
    let px_loc = lane >> 4u;
    let px = bx + px_loc;
    if lane16 >= 15u || px >= p.w {
        return;
    }

    for (var ry = 0u; ry < 4u; ry = ry + 1u) {
        let py = by + ry;
        if py < p.h {
            var acc0 = vec2<f16>(0.0h); var acc1 = vec2<f16>(0.0h);
            var acc2 = vec2<f16>(0.0h); var acc3 = vec2<f16>(0.0h);
            for (var dy = 0u; dy < 3u; dy = dy + 1u) {
                let row_h = (ry + dy) * 10u + px_loc;
                let tap_r = dy * 3u;
                for (var dx = 0u; dx < 3u; dx = dx + 1u) {
                    let pv = sg_halo[(row_h + dx) * 15u + lane16];
                    let dw = s3[p.w_off + (tap_r + dx) * 15u + lane16];
                    acc0 = fma(load2h(pv.x), load2h(dw.x), acc0);
                    acc1 = fma(load2h(pv.y), load2h(dw.y), acc1);
                    acc2 = fma(load2h(pv.z), load2h(dw.z), acc2);
                    acc3 = fma(load2h(pv.w), load2h(dw.w), acc3);
                }
            }
            out_buf[(py * p.w + px) * 15u + lane16] = vec4<u32>(
                pack2x16float(gelu2(vec2<f32>(acc0))),
                pack2x16float(gelu2(vec2<f32>(acc1))),
                pack2x16float(gelu2(vec2<f32>(acc2))),
                pack2x16float(gelu2(vec2<f32>(acc3))),
            );
        }
    }
}

// ============================================================================
// FastSpatialWindowAttention (8x8 window = 64 tokens, head_dim padded 30 -> 32):
// 128-bit vec4<u32> loads (2 iters for all 64 tokens!), register-buffered
// single-pass exp() softmax, exact 16.0 KB SRAM!
// s0 = buf_qkv [N, 48 vec4s] (Q:0..16, K:16..32, V:32..48), out = buf_attn [N, 16 vec4s].
// Dispatch: (ceil(w / 8), ceil(h / 8), num_heads = 4).
// ============================================================================
var<workgroup> sh_sq: array<f16, 2048>; // 64 x 32 (4 KB)
var<workgroup> sh_sk: array<f16, 2048>; // 32 x 64 for K^T, then 64 x 32 for V (4 KB)
var<workgroup> sh_ss: array<f16, 4096>; // 64 x 64 scores (8 KB)

@compute @workgroup_size(128, 1, 1)
fn spatial_window_attn(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let head = wid.z;
    let h_off8 = head * 4u; // 32 / 8 = 4 vec4s per head (100% aligned!)
    let scale = f16(inverseSqrt(f32(p.p0))); // 1 / sqrt(30)

    let bx = wid.x * 8u;
    let by = wid.y * 8u;
    let d8 = lane & 3u;       // 0..3 -> 32 channels (4 vec4s)
    let p_grp = lane >> 2u;   // 0..31 -> 32 pixels in parallel!

    // ONLY 2 iterations load ALL 64 tokens of Q and K^T!
    for (var step = 0u; step < 2u; step = step + 1u) {
        let t = step * 32u + p_grp;
        let x = bx + (t & 7u);
        let y = by + (t >> 3u);
        var qv = vec4<u32>(0u);
        var kv = vec4<u32>(0u);
        if x < p.w && y < p.h {
            let pb = (y * p.w + x) * 48u + h_off8 + d8;
            qv = s0[pb];
            kv = s0[pb + 16u];
        }
        let q0 = load2h(qv.x) * scale; let q1 = load2h(qv.y) * scale;
        let q2 = load2h(qv.z) * scale; let q3 = load2h(qv.w) * scale;
        let k0 = load2h(kv.x); let k1 = load2h(kv.y);
        let k2 = load2h(kv.z); let k3 = load2h(kv.w);
        let d = d8 << 3u;
        let qdst = t * 32u + d;
        sh_sq[qdst + 0u] = q0.x; sh_sq[qdst + 1u] = q0.y;
        sh_sq[qdst + 2u] = q1.x; sh_sq[qdst + 3u] = q1.y;
        sh_sq[qdst + 4u] = q2.x; sh_sq[qdst + 5u] = q2.y;
        sh_sq[qdst + 6u] = q3.x; sh_sq[qdst + 7u] = q3.y;
        sh_sk[(d + 0u) * 64u + t] = k0.x; sh_sk[(d + 1u) * 64u + t] = k0.y;
        sh_sk[(d + 2u) * 64u + t] = k1.x; sh_sk[(d + 3u) * 64u + t] = k1.y;
        sh_sk[(d + 4u) * 64u + t] = k2.x; sh_sk[(d + 5u) * 64u + t] = k2.y;
        sh_sk[(d + 6u) * 64u + t] = k3.x; sh_sk[(d + 7u) * 64u + t] = k3.y;
    }
    workgroupBarrier();

    {
        let tile = subgroup & 3u;
        let tm = (tile >> 1u) * 32u;
        let tn = (tile & 1u) * 32u;
        var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
        var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
        var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
        var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;
        var c20: coop_mat8x8<f16, C>; var c21: coop_mat8x8<f16, C>;
        var c22: coop_mat8x8<f16, C>; var c23: coop_mat8x8<f16, C>;
        var c30: coop_mat8x8<f16, C>; var c31: coop_mat8x8<f16, C>;
        var c32: coop_mat8x8<f16, C>; var c33: coop_mat8x8<f16, C>;

        for (var ks = 0u; ks < 32u; ks = ks + 8u) {
            let a0 = coopLoadT<coop_mat8x8<f16, A>>(&sh_sq[(tm + 0u) * 32u + ks], 32u);
            let a1 = coopLoadT<coop_mat8x8<f16, A>>(&sh_sq[(tm + 8u) * 32u + ks], 32u);
            let a2 = coopLoadT<coop_mat8x8<f16, A>>(&sh_sq[(tm + 16u) * 32u + ks], 32u);
            let a3 = coopLoadT<coop_mat8x8<f16, A>>(&sh_sq[(tm + 24u) * 32u + ks], 32u);
            let b0 = coopLoadT<coop_mat8x8<f16, B>>(&sh_sk[ks * 64u + tn + 0u], 64u);
            let b1 = coopLoadT<coop_mat8x8<f16, B>>(&sh_sk[ks * 64u + tn + 8u], 64u);
            let b2 = coopLoadT<coop_mat8x8<f16, B>>(&sh_sk[ks * 64u + tn + 16u], 64u);
            let b3 = coopLoadT<coop_mat8x8<f16, B>>(&sh_sk[ks * 64u + tn + 24u], 64u);

            c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
            c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
            c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
            c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
            c20 = coopMultiplyAdd(a2, b0, c20); c21 = coopMultiplyAdd(a2, b1, c21);
            c22 = coopMultiplyAdd(a2, b2, c22); c23 = coopMultiplyAdd(a2, b3, c23);
            c30 = coopMultiplyAdd(a3, b0, c30); c31 = coopMultiplyAdd(a3, b1, c31);
            c32 = coopMultiplyAdd(a3, b2, c32); c33 = coopMultiplyAdd(a3, b3, c33);
        }
        coopStoreT(c00, &sh_ss[(tm + 0u) * 64u + tn + 0u], 64u);
        coopStoreT(c01, &sh_ss[(tm + 0u) * 64u + tn + 8u], 64u);
        coopStoreT(c02, &sh_ss[(tm + 0u) * 64u + tn + 16u], 64u);
        coopStoreT(c03, &sh_ss[(tm + 0u) * 64u + tn + 24u], 64u);
        coopStoreT(c10, &sh_ss[(tm + 8u) * 64u + tn + 0u], 64u);
        coopStoreT(c11, &sh_ss[(tm + 8u) * 64u + tn + 8u], 64u);
        coopStoreT(c12, &sh_ss[(tm + 8u) * 64u + tn + 16u], 64u);
        coopStoreT(c13, &sh_ss[(tm + 8u) * 64u + tn + 24u], 64u);
        coopStoreT(c20, &sh_ss[(tm + 16u) * 64u + tn + 0u], 64u);
        coopStoreT(c21, &sh_ss[(tm + 16u) * 64u + tn + 8u], 64u);
        coopStoreT(c22, &sh_ss[(tm + 16u) * 64u + tn + 16u], 64u);
        coopStoreT(c23, &sh_ss[(tm + 16u) * 64u + tn + 24u], 64u);
        coopStoreT(c30, &sh_ss[(tm + 24u) * 64u + tn + 0u], 64u);
        coopStoreT(c31, &sh_ss[(tm + 24u) * 64u + tn + 8u], 64u);
        coopStoreT(c32, &sh_ss[(tm + 24u) * 64u + tn + 16u], 64u);
        coopStoreT(c33, &sh_ss[(tm + 24u) * 64u + tn + 24u], 64u);
    }
    workgroupBarrier();

    // Register-buffered 2-thread-per-row softmax (reads sh_ss ONCE, writes sh_ss ONCE!)
    let row = lane >> 1u;
    let half_idx = lane & 1u;
    let j8_start = half_idx * 4u;
    let j_start = half_idx * 32u;
    let row_off = row * 64u + j_start;
    let bias_base = p.w_off + (head * 64u + row) * 8u + j8_start;

    let bv0 = s3[bias_base + 0u];
    let bv1 = s3[bias_base + 1u];
    let bv2 = s3[bias_base + 2u];
    let bv3 = s3[bias_base + 3u];

    var s0v = vec4<f32>(f32(sh_ss[row_off+0u]), f32(sh_ss[row_off+1u]), f32(sh_ss[row_off+2u]), f32(sh_ss[row_off+3u])) + vec4<f32>(unpack2x16float(bv0.x), unpack2x16float(bv0.y));
    var s1v = vec4<f32>(f32(sh_ss[row_off+4u]), f32(sh_ss[row_off+5u]), f32(sh_ss[row_off+6u]), f32(sh_ss[row_off+7u])) + vec4<f32>(unpack2x16float(bv0.z), unpack2x16float(bv0.w));
    var s2v = vec4<f32>(f32(sh_ss[row_off+8u]), f32(sh_ss[row_off+9u]), f32(sh_ss[row_off+10u]), f32(sh_ss[row_off+11u])) + vec4<f32>(unpack2x16float(bv1.x), unpack2x16float(bv1.y));
    var s3v = vec4<f32>(f32(sh_ss[row_off+12u]), f32(sh_ss[row_off+13u]), f32(sh_ss[row_off+14u]), f32(sh_ss[row_off+15u])) + vec4<f32>(unpack2x16float(bv1.z), unpack2x16float(bv1.w));
    var s4v = vec4<f32>(f32(sh_ss[row_off+16u]), f32(sh_ss[row_off+17u]), f32(sh_ss[row_off+18u]), f32(sh_ss[row_off+19u])) + vec4<f32>(unpack2x16float(bv2.x), unpack2x16float(bv2.y));
    var s5v = vec4<f32>(f32(sh_ss[row_off+20u]), f32(sh_ss[row_off+21u]), f32(sh_ss[row_off+22u]), f32(sh_ss[row_off+23u])) + vec4<f32>(unpack2x16float(bv2.z), unpack2x16float(bv2.w));
    var s6v = vec4<f32>(f32(sh_ss[row_off+24u]), f32(sh_ss[row_off+25u]), f32(sh_ss[row_off+26u]), f32(sh_ss[row_off+27u])) + vec4<f32>(unpack2x16float(bv3.x), unpack2x16float(bv3.y));
    var s7v = vec4<f32>(f32(sh_ss[row_off+28u]), f32(sh_ss[row_off+29u]), f32(sh_ss[row_off+30u]), f32(sh_ss[row_off+31u])) + vec4<f32>(unpack2x16float(bv3.z), unpack2x16float(bv3.w));

    let m4 = max(max(max(s0v, s1v), max(s2v, s3v)), max(max(s4v, s5v), max(s6v, s7v)));
    var max_s = max(max(m4.x, m4.y), max(m4.z, m4.w));
    max_s = max(max_s, subgroupShuffleXor(max_s, 1u));
    let mv = vec4<f32>(max_s);

    s0v = exp(s0v - mv); s1v = exp(s1v - mv); s2v = exp(s2v - mv); s3v = exp(s3v - mv);
    s4v = exp(s4v - mv); s5v = exp(s5v - mv); s6v = exp(s6v - mv); s7v = exp(s7v - mv);

    let sum4 = (s0v + s1v) + (s2v + s3v) + (s4v + s5v) + (s6v + s7v);
    var sum_e = (sum4.x + sum4.y) + (sum4.z + sum4.w);
    sum_e = sum_e + subgroupShuffleXor(sum_e, 1u);
    let inv = vec4<f32>(1.0 / sum_e);

    s0v = s0v * inv; s1v = s1v * inv; s2v = s2v * inv; s3v = s3v * inv;
    s4v = s4v * inv; s5v = s5v * inv; s6v = s6v * inv; s7v = s7v * inv;

    sh_ss[row_off+0u]=f16(s0v.x);  sh_ss[row_off+1u]=f16(s0v.y);  sh_ss[row_off+2u]=f16(s0v.z);  sh_ss[row_off+3u]=f16(s0v.w);
    sh_ss[row_off+4u]=f16(s1v.x);  sh_ss[row_off+5u]=f16(s1v.y);  sh_ss[row_off+6u]=f16(s1v.z);  sh_ss[row_off+7u]=f16(s1v.w);
    sh_ss[row_off+8u]=f16(s2v.x);  sh_ss[row_off+9u]=f16(s2v.y);  sh_ss[row_off+10u]=f16(s2v.z); sh_ss[row_off+11u]=f16(s2v.w);
    sh_ss[row_off+12u]=f16(s3v.x); sh_ss[row_off+13u]=f16(s3v.y); sh_ss[row_off+14u]=f16(s3v.z); sh_ss[row_off+15u]=f16(s3v.w);
    sh_ss[row_off+16u]=f16(s4v.x); sh_ss[row_off+17u]=f16(s4v.y); sh_ss[row_off+18u]=f16(s4v.z); sh_ss[row_off+19u]=f16(s4v.w);
    sh_ss[row_off+20u]=f16(s5v.x); sh_ss[row_off+21u]=f16(s5v.y); sh_ss[row_off+22u]=f16(s5v.z); sh_ss[row_off+23u]=f16(s5v.w);
    sh_ss[row_off+24u]=f16(s6v.x); sh_ss[row_off+25u]=f16(s6v.y); sh_ss[row_off+26u]=f16(s6v.z); sh_ss[row_off+27u]=f16(s6v.w);
    sh_ss[row_off+28u]=f16(s7v.x); sh_ss[row_off+29u]=f16(s7v.y); sh_ss[row_off+30u]=f16(s7v.z); sh_ss[row_off+31u]=f16(s7v.w);

    // Coalesced load of V[64, 32] in ONLY 2 iterations!
    for (var step = 0u; step < 2u; step = step + 1u) {
        let t = step * 32u + p_grp;
        let x = bx + (t & 7u);
        let y = by + (t >> 3u);
        var vv = vec4<u32>(0u);
        if x < p.w && y < p.h {
            vv = s0[(y * p.w + x) * 48u + 32u + h_off8 + d8];
        }
        let v0 = load2h(vv.x); let v1 = load2h(vv.y);
        let v2 = load2h(vv.z); let v3 = load2h(vv.w);
        let vdst = t * 32u + (d8 << 3u);
        sh_sk[vdst + 0u] = v0.x; sh_sk[vdst + 1u] = v0.y;
        sh_sk[vdst + 2u] = v1.x; sh_sk[vdst + 3u] = v1.y;
        sh_sk[vdst + 4u] = v2.x; sh_sk[vdst + 5u] = v2.y;
        sh_sk[vdst + 6u] = v3.x; sh_sk[vdst + 7u] = v3.y;
    }
    workgroupBarrier();

    {
        let tm = (subgroup & 3u) * 16u;
        var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
        var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
        var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
        var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;

        for (var ks = 0u; ks < 64u; ks = ks + 8u) {
            let a0 = coopLoadT<coop_mat8x8<f16, A>>(&sh_ss[(tm + 0u) * 64u + ks], 64u);
            let a1 = coopLoadT<coop_mat8x8<f16, A>>(&sh_ss[(tm + 8u) * 64u + ks], 64u);
            let b0 = coopLoadT<coop_mat8x8<f16, B>>(&sh_sk[ks * 32u + 0u], 32u);
            let b1 = coopLoadT<coop_mat8x8<f16, B>>(&sh_sk[ks * 32u + 8u], 32u);
            let b2 = coopLoadT<coop_mat8x8<f16, B>>(&sh_sk[ks * 32u + 16u], 32u);
            let b3 = coopLoadT<coop_mat8x8<f16, B>>(&sh_sk[ks * 32u + 24u], 32u);

            c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
            c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
            c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
            c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
        }
        coopStoreT(c00, &sh_sq[(tm + 0u) * 32u + 0u], 32u);
        coopStoreT(c01, &sh_sq[(tm + 0u) * 32u + 8u], 32u);
        coopStoreT(c02, &sh_sq[(tm + 0u) * 32u + 16u], 32u);
        coopStoreT(c03, &sh_sq[(tm + 0u) * 32u + 24u], 32u);
        coopStoreT(c10, &sh_sq[(tm + 8u) * 32u + 0u], 32u);
        coopStoreT(c11, &sh_sq[(tm + 8u) * 32u + 8u], 32u);
        coopStoreT(c12, &sh_sq[(tm + 8u) * 32u + 16u], 32u);
        coopStoreT(c13, &sh_sq[(tm + 8u) * 32u + 24u], 32u);
    }
    workgroupBarrier();

    // Coalesced store of out[64, 32] in ONLY 2 iterations!
    for (var step = 0u; step < 2u; step = step + 1u) {
        let t = step * 32u + p_grp;
        let x = bx + (t & 7u);
        let y = by + (t >> 3u);
        if x < p.w && y < p.h {
            let s = t * 32u + (d8 << 3u);
            out_buf[(y * p.w + x) * 16u + h_off8 + d8] = vec4<u32>(
                store2h(vec2<f16>(sh_sq[s + 0u], sh_sq[s + 1u])),
                store2h(vec2<f16>(sh_sq[s + 2u], sh_sq[s + 3u])),
                store2h(vec2<f16>(sh_sq[s + 4u], sh_sq[s + 5u])),
                store2h(vec2<f16>(sh_sq[s + 6u], sh_sq[s + 7u])),
            );
        }
    }
}

// ============================================================================
// FastChannelAttention: Fused L2-norm + Split-N coop_mat8x8 Q^T@K with 128-bit
// vec4<u32> loads (2 iters/chunk!).
// Output per (head, slice): 256 vec4<u32> (32x32 f32 QK) + 8 vec4 (32 q_sq) + 8 vec4 (32 k_sq) = 272 vec4!
// Dispatch: (SPLIT_N = 32, num_heads = 4, 1).
// ============================================================================
var<workgroup> cq_q: array<f16, 2304>;    // 32 x 72 = 4.5 KB
var<workgroup> cq_k: array<f16, 2560>;    // 64 x 40 = 5.0 KB
var<workgroup> cq_out: array<f16, 1024>;  // 32 x 32 = 2.0 KB
var<workgroup> cq_nred: array<f32, 256>;  // 4 subgroups x 64 (32 q_sq + 32 k_sq) = 1.0 KB!

@compute @workgroup_size(128, 1, 1)
fn channel_qk_part(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let slice_id = wid.x;
    let head = wid.y;
    let total = p.w * p.h;
    let h_off8 = head * 4u;

    let per_slice = (total + SPLIT_N - 1u) / SPLIT_N;
    let n_start = slice_id * per_slice;
    let n_end = min(n_start + per_slice, total);

    let d8 = lane & 3u;
    let p_grp = lane >> 2u; // 0..31

    var q_sq0 = vec4<f32>(0.0); var q_sq1 = vec4<f32>(0.0);
    var k_sq0 = vec4<f32>(0.0); var k_sq1 = vec4<f32>(0.0);

    var acc0 = 0.0; var acc1 = 0.0; var acc2 = 0.0; var acc3 = 0.0;
    var acc4 = 0.0; var acc5 = 0.0; var acc6 = 0.0; var acc7 = 0.0;

    let sg = subgroup & 3u;
    let tm = (sg >> 1u) * 16u;
    let tn = (sg & 1u) * 16u;

    for (var n0 = n_start; n0 < n_end; n0 = n0 + 64u) {
        for (var step = 0u; step < 2u; step = step + 1u) {
            let t = step * 32u + p_grp;
            let n = n0 + t;
            var q0 = vec2<f32>(0.0); var q1 = vec2<f32>(0.0);
            var q2 = vec2<f32>(0.0); var q3 = vec2<f32>(0.0);
            var k0 = vec2<f32>(0.0); var k1 = vec2<f32>(0.0);
            var k2 = vec2<f32>(0.0); var k3 = vec2<f32>(0.0);
            if n < n_end {
                let pb = n * 48u + h_off8 + d8;
                let qv = s0[pb];
                let kv = s0[pb + 16u];
                q0 = unpack2x16float(qv.x); q1 = unpack2x16float(qv.y);
                q2 = unpack2x16float(qv.z); q3 = unpack2x16float(qv.w);
                k0 = unpack2x16float(kv.x); k1 = unpack2x16float(kv.y);
                k2 = unpack2x16float(kv.z); k3 = unpack2x16float(kv.w);
                let qf0 = vec4<f32>(q0, q1); let qf1 = vec4<f32>(q2, q3);
                let kf0 = vec4<f32>(k0, k1); let kf1 = vec4<f32>(k2, k3);
                q_sq0 = fma(qf0, qf0, q_sq0); q_sq1 = fma(qf1, qf1, q_sq1);
                k_sq0 = fma(kf0, kf0, k_sq0); k_sq1 = fma(kf1, kf1, k_sq1);
            }
            let d = d8 << 3u;
            cq_q[(d + 0u) * 72u + t] = f16(q0.x); cq_q[(d + 1u) * 72u + t] = f16(q0.y);
            cq_q[(d + 2u) * 72u + t] = f16(q1.x); cq_q[(d + 3u) * 72u + t] = f16(q1.y);
            cq_q[(d + 4u) * 72u + t] = f16(q2.x); cq_q[(d + 5u) * 72u + t] = f16(q2.y);
            cq_q[(d + 6u) * 72u + t] = f16(q3.x); cq_q[(d + 7u) * 72u + t] = f16(q3.y);
            let kdst = t * 40u + d;
            cq_k[kdst + 0u] = f16(k0.x); cq_k[kdst + 1u] = f16(k0.y);
            cq_k[kdst + 2u] = f16(k1.x); cq_k[kdst + 3u] = f16(k1.y);
            cq_k[kdst + 4u] = f16(k2.x); cq_k[kdst + 5u] = f16(k2.y);
            cq_k[kdst + 6u] = f16(k3.x); cq_k[kdst + 7u] = f16(k3.y);
        }
        workgroupBarrier();

        var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
        var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
        for (var ks = 0u; ks < 64u; ks = ks + 8u) {
            let a0 = coopLoadT<coop_mat8x8<f16, A>>(&cq_q[(tm + 0u) * 72u + ks], 72u);
            let a1 = coopLoadT<coop_mat8x8<f16, A>>(&cq_q[(tm + 8u) * 72u + ks], 72u);
            let b0 = coopLoadT<coop_mat8x8<f16, B>>(&cq_k[ks * 40u + tn + 0u], 40u);
            let b1 = coopLoadT<coop_mat8x8<f16, B>>(&cq_k[ks * 40u + tn + 8u], 40u);
            c00 = coopMultiplyAdd(a0, b0, c00);
            c01 = coopMultiplyAdd(a0, b1, c01);
            c10 = coopMultiplyAdd(a1, b0, c10);
            c11 = coopMultiplyAdd(a1, b1, c11);
        }
        coopStoreT(c00, &cq_out[(tm + 0u) * 32u + tn + 0u], 32u);
        coopStoreT(c01, &cq_out[(tm + 0u) * 32u + tn + 8u], 32u);
        coopStoreT(c10, &cq_out[(tm + 8u) * 32u + tn + 0u], 32u);
        coopStoreT(c11, &cq_out[(tm + 8u) * 32u + tn + 8u], 32u);
        workgroupBarrier();

        // Thread `lane` accumulates 2 vec4s (8 elements) of cq_out[1024]!
        let i0 = lane * 8u;
        acc0 = acc0 + f32(cq_out[i0 + 0u]); acc1 = acc1 + f32(cq_out[i0 + 1u]);
        acc2 = acc2 + f32(cq_out[i0 + 2u]); acc3 = acc3 + f32(cq_out[i0 + 3u]);
        acc4 = acc4 + f32(cq_out[i0 + 4u]); acc5 = acc5 + f32(cq_out[i0 + 5u]);
        acc6 = acc6 + f32(cq_out[i0 + 6u]); acc7 = acc7 + f32(cq_out[i0 + 7u]);
        workgroupBarrier();
    }

    // Reduce q_sq & k_sq across the 8 p_grp lanes within each subgroup via XOR 16, 8, 4!
    q_sq0 = q_sq0 + subgroupShuffleXor(q_sq0, 16u); q_sq0 = q_sq0 + subgroupShuffleXor(q_sq0, 8u); q_sq0 = q_sq0 + subgroupShuffleXor(q_sq0, 4u);
    q_sq1 = q_sq1 + subgroupShuffleXor(q_sq1, 16u); q_sq1 = q_sq1 + subgroupShuffleXor(q_sq1, 8u); q_sq1 = q_sq1 + subgroupShuffleXor(q_sq1, 4u);
    k_sq0 = k_sq0 + subgroupShuffleXor(k_sq0, 16u); k_sq0 = k_sq0 + subgroupShuffleXor(k_sq0, 8u); k_sq0 = k_sq0 + subgroupShuffleXor(k_sq0, 4u);
    k_sq1 = k_sq1 + subgroupShuffleXor(k_sq1, 16u); k_sq1 = k_sq1 + subgroupShuffleXor(k_sq1, 8u); k_sq1 = k_sq1 + subgroupShuffleXor(k_sq1, 4u);

    if (lane & 28u) == 0u {
        let d = d8 << 3u;
        let sb = sg * 64u;
        cq_nred[sb + d + 0u] = q_sq0.x; cq_nred[sb + d + 1u] = q_sq0.y;
        cq_nred[sb + d + 2u] = q_sq0.z; cq_nred[sb + d + 3u] = q_sq0.w;
        cq_nred[sb + d + 4u] = q_sq1.x; cq_nred[sb + d + 5u] = q_sq1.y;
        cq_nred[sb + d + 6u] = q_sq1.z; cq_nred[sb + d + 7u] = q_sq1.w;
        cq_nred[sb + 32u + d + 0u] = k_sq0.x; cq_nred[sb + 32u + d + 1u] = k_sq0.y;
        cq_nred[sb + 32u + d + 2u] = k_sq0.z; cq_nred[sb + 32u + d + 3u] = k_sq0.w;
        cq_nred[sb + 32u + d + 4u] = k_sq1.x; cq_nred[sb + 32u + d + 5u] = k_sq1.y;
        cq_nred[sb + 32u + d + 6u] = k_sq1.z; cq_nred[sb + 32u + d + 7u] = k_sq1.w;
    }
    workgroupBarrier();

    let out_base = (head * SPLIT_N + slice_id) * 272u;
    // Write 32x32 QK partial = 256 vec4<u32> (2 vec4s per thread!)
    out_buf[out_base + lane * 2u] = vec4<u32>(bitcast<u32>(acc0), bitcast<u32>(acc1), bitcast<u32>(acc2), bitcast<u32>(acc3));
    out_buf[out_base + lane * 2u + 1u] = vec4<u32>(bitcast<u32>(acc4), bitcast<u32>(acc5), bitcast<u32>(acc6), bitcast<u32>(acc7));

    // Write 16 vec4<u32> of (32 q_sq, 32 k_sq)
    if lane < 16u {
        let c = lane << 2u;
        let s0v = cq_nred[0u + c] + cq_nred[64u + c] + cq_nred[128u + c] + cq_nred[192u + c];
        let s1v = cq_nred[1u + c] + cq_nred[65u + c] + cq_nred[129u + c] + cq_nred[193u + c];
        let s2v = cq_nred[2u + c] + cq_nred[66u + c] + cq_nred[130u + c] + cq_nred[194u + c];
        let s3v = cq_nred[3u + c] + cq_nred[67u + c] + cq_nred[131u + c] + cq_nred[195u + c];
        out_buf[out_base + 256u + lane] = vec4<u32>(bitcast<u32>(s0v), bitcast<u32>(s1v), bitcast<u32>(s2v), bitcast<u32>(s3v));
    }
}

// Pass 2: Sum SPLIT_N partials for norms & QK, apply temp, row-wise softmax [4, 32, 32] (hd=30 active!).
// Outputs 32x32 f32 (256 vec4<u32> per head) directly transposed or row-major for channel_apply!
// Wait: output TRANSPOSED attn^T [4, 32, 32] packed as f16 (64 vec4<u32> per head!) so channel_apply loads it in 1 shot!
// Dispatch: (num_heads = 4, 1, 1).
var<workgroup> sh_qn: array<f32, 32>;
var<workgroup> sh_kn: array<f32, 32>;
var<workgroup> sh_row_qk: array<f32, 1024>; // 32 x 32

@compute @workgroup_size(32, 1, 1)
fn channel_softmax(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lid: u32,
) {
    let head = wid.x;
    let hd = p.p0; // 30
    let tv = s3[p.w_off];
    var temp = bitcast<f32>(tv.x);
    if head == 1u { temp = bitcast<f32>(tv.y); }
    if head == 2u { temp = bitcast<f32>(tv.z); }
    if head == 3u { temp = bitcast<f32>(tv.w); }

    let head_base = head * SPLIT_N * 272u;

    // Lanes 0..7 sum q_sq (32 floats), lanes 8..15 sum k_sq (32 floats)
    if lid < 8u {
        var qs = vec4<f32>(0.0);
        var ks = vec4<f32>(0.0);
        for (var sl = 0u; sl < SPLIT_N; sl = sl + 1u) {
            let b = head_base + sl * 272u + 256u;
            let qv = s0[b + lid];
            let kv = s0[b + 8u + lid];
            qs = qs + vec4<f32>(bitcast<f32>(qv.x), bitcast<f32>(qv.y), bitcast<f32>(qv.z), bitcast<f32>(qv.w));
            ks = ks + vec4<f32>(bitcast<f32>(kv.x), bitcast<f32>(kv.y), bitcast<f32>(kv.z), bitcast<f32>(kv.w));
        }
        let c = lid << 2u;
        sh_qn[c + 0u] = temp / max(sqrt(qs.x), 1e-12);
        sh_qn[c + 1u] = temp / max(sqrt(qs.y), 1e-12);
        sh_qn[c + 2u] = temp / max(sqrt(qs.z), 1e-12);
        sh_qn[c + 3u] = temp / max(sqrt(qs.w), 1e-12);
        sh_kn[c + 0u] = 1.0 / max(sqrt(ks.x), 1e-12);
        sh_kn[c + 1u] = 1.0 / max(sqrt(ks.y), 1e-12);
        sh_kn[c + 2u] = 1.0 / max(sqrt(ks.z), 1e-12);
        sh_kn[c + 3u] = 1.0 / max(sqrt(ks.w), 1e-12);
    }
    workgroupBarrier();

    // Thread lid = row d1 (0..29): sum 32 slices for all 8 vec4s of row d1
    if lid < hd {
        let d1 = lid;
        let qn = sh_qn[d1];
        var max_v = -1e30;
        for (var d2_4 = 0u; d2_4 < 8u; d2_4 = d2_4 + 1u) {
            var s = vec4<f32>(0.0);
            let elem4 = d1 * 8u + d2_4;
            for (var sl = 0u; sl < SPLIT_N; sl = sl + 1u) {
                let v = s0[head_base + sl * 272u + elem4];
                s = s + vec4<f32>(bitcast<f32>(v.x), bitcast<f32>(v.y), bitcast<f32>(v.z), bitcast<f32>(v.w));
            }
            let d2 = d2_4 << 2u;
            let sc0 = s.x * qn * sh_kn[d2 + 0u];
            let sc1 = s.y * qn * sh_kn[d2 + 1u];
            let sc2 = s.z * qn * sh_kn[d2 + 2u];
            let sc3 = s.w * qn * sh_kn[d2 + 3u];
            sh_row_qk[d1 * 32u + d2 + 0u] = sc0;
            sh_row_qk[d1 * 32u + d2 + 1u] = sc1;
            sh_row_qk[d1 * 32u + d2 + 2u] = sc2;
            sh_row_qk[d1 * 32u + d2 + 3u] = sc3;
            if d2 + 0u < hd { max_v = max(max_v, sc0); }
            if d2 + 1u < hd { max_v = max(max_v, sc1); }
            if d2 + 2u < hd { max_v = max(max_v, sc2); }
            if d2 + 3u < hd { max_v = max(max_v, sc3); }
        }
        var sum_e = 0.0;
        for (var d2 = 0u; d2 < hd; d2 = d2 + 1u) {
            let e = exp(sh_row_qk[d1 * 32u + d2] - max_v);
            sh_row_qk[d1 * 32u + d2] = e;
            sum_e = sum_e + e;
        }
        let inv_sum = 1.0 / sum_e;
        for (var d2 = 0u; d2 < hd; d2 = d2 + 1u) {
            sh_row_qk[d1 * 32u + d2] = sh_row_qk[d1 * 32u + d2] * inv_sum;
        }
        sh_row_qk[d1 * 32u + 30u] = 0.0;
        sh_row_qk[d1 * 32u + 31u] = 0.0;
    } else {
        for (var d2 = 0u; d2 < 32u; d2 = d2 + 1u) {
            sh_row_qk[lid * 32u + d2] = 0.0;
        }
    }
    workgroupBarrier();

    // Store TRANSPOSED attn^T [32, 32] as packed f16 (128 vec4<u32> across 32 threads = 4 vec4s/thread!)
    // Row r of attn^T = col r of attn: attn^T[r, c] = attn[c, r] = sh_row_qk[c * 32 + r]!
    let out_head = head * 128u;
    for (var c8 = 0u; c8 < 4u; c8 = c8 + 1u) {
        let c = c8 << 3u;
        out_buf[out_head + lid * 4u + c8] = vec4<u32>(
            pack2x16float(vec2<f32>(sh_row_qk[(c + 0u) * 32u + lid], sh_row_qk[(c + 1u) * 32u + lid])),
            pack2x16float(vec2<f32>(sh_row_qk[(c + 2u) * 32u + lid], sh_row_qk[(c + 3u) * 32u + lid])),
            pack2x16float(vec2<f32>(sh_row_qk[(c + 4u) * 32u + lid], sh_row_qk[(c + 5u) * 32u + lid])),
            pack2x16float(vec2<f32>(sh_row_qk[(c + 6u) * 32u + lid], sh_row_qk[(c + 7u) * 32u + lid])),
        );
    }
}

// Pass 3: Coalesced FastChannelAttention apply V[N, 32] @ attn^T[32, 32] via coop_mat8x8!
// 128-bit vec4<u32> loads (2 iters for V, 1 load/thread for attn^T!).
// Dispatch: (ceil(N / 64), num_heads = 4, 1).
var<workgroup> ca_v: array<f16, 2560>;   // 64 x 40 = 5.0 KB
var<workgroup> ca_a: array<f16, 1280>;   // 32 x 40 = 2.5 KB
var<workgroup> ca_out: array<f16, 2560>; // 64 x 40 = 5.0 KB

@compute @workgroup_size(128, 1, 1)
fn channel_apply(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
    @builtin(subgroup_id) subgroup: u32,
) {
    let n_base = wid.x * 64u;
    let head = wid.y;
    let total = p.w * p.h;
    let h_off8 = head * 4u;

    let d8 = lane & 3u;
    let p_grp = lane >> 2u;

    for (var step = 0u; step < 2u; step = step + 1u) {
        let t = step * 32u + p_grp;
        let n = n_base + t;
        var vv = vec4<u32>(0u);
        if n < total {
            vv = s0[n * 48u + 32u + h_off8 + d8];
        }
        let v0 = load2h(vv.x); let v1 = load2h(vv.y);
        let v2 = load2h(vv.z); let v3 = load2h(vv.w);
        let dst = t * 40u + (d8 << 3u);
        ca_v[dst + 0u] = v0.x; ca_v[dst + 1u] = v0.y;
        ca_v[dst + 2u] = v1.x; ca_v[dst + 3u] = v1.y;
        ca_v[dst + 4u] = v2.x; ca_v[dst + 5u] = v2.y;
        ca_v[dst + 6u] = v3.x; ca_v[dst + 7u] = v3.y;
    }

    // Load pre-transposed attn^T[32, 32] = 128 vec4<u32> -> EXACTLY 1 load/thread!
    {
        let r = lane >> 2u;
        let c8 = lane & 3u;
        let av = s1[head * 128u + lane];
        let a0 = load2h(av.x); let a1 = load2h(av.y);
        let a2 = load2h(av.z); let a3 = load2h(av.w);
        let dst = r * 40u + (c8 << 3u);
        ca_a[dst + 0u] = a0.x; ca_a[dst + 1u] = a0.y;
        ca_a[dst + 2u] = a1.x; ca_a[dst + 3u] = a1.y;
        ca_a[dst + 4u] = a2.x; ca_a[dst + 5u] = a2.y;
        ca_a[dst + 6u] = a3.x; ca_a[dst + 7u] = a3.y;
    }
    workgroupBarrier();

    let tm = (subgroup & 3u) * 16u;
    var c00: coop_mat8x8<f16, C>; var c01: coop_mat8x8<f16, C>;
    var c02: coop_mat8x8<f16, C>; var c03: coop_mat8x8<f16, C>;
    var c10: coop_mat8x8<f16, C>; var c11: coop_mat8x8<f16, C>;
    var c12: coop_mat8x8<f16, C>; var c13: coop_mat8x8<f16, C>;

    for (var ks = 0u; ks < 32u; ks = ks + 8u) {
        let a0 = coopLoadT<coop_mat8x8<f16, A>>(&ca_v[(tm + 0u) * 40u + ks], 40u);
        let a1 = coopLoadT<coop_mat8x8<f16, A>>(&ca_v[(tm + 8u) * 40u + ks], 40u);
        let b0 = coopLoadT<coop_mat8x8<f16, B>>(&ca_a[ks * 40u + 0u], 40u);
        let b1 = coopLoadT<coop_mat8x8<f16, B>>(&ca_a[ks * 40u + 8u], 40u);
        let b2 = coopLoadT<coop_mat8x8<f16, B>>(&ca_a[ks * 40u + 16u], 40u);
        let b3 = coopLoadT<coop_mat8x8<f16, B>>(&ca_a[ks * 40u + 24u], 40u);

        c00 = coopMultiplyAdd(a0, b0, c00); c01 = coopMultiplyAdd(a0, b1, c01);
        c02 = coopMultiplyAdd(a0, b2, c02); c03 = coopMultiplyAdd(a0, b3, c03);
        c10 = coopMultiplyAdd(a1, b0, c10); c11 = coopMultiplyAdd(a1, b1, c11);
        c12 = coopMultiplyAdd(a1, b2, c12); c13 = coopMultiplyAdd(a1, b3, c13);
    }
    coopStoreT(c00, &ca_out[(tm + 0u) * 40u + 0u], 40u);
    coopStoreT(c01, &ca_out[(tm + 0u) * 40u + 8u], 40u);
    coopStoreT(c02, &ca_out[(tm + 0u) * 40u + 16u], 40u);
    coopStoreT(c03, &ca_out[(tm + 0u) * 40u + 24u], 40u);
    coopStoreT(c10, &ca_out[(tm + 8u) * 40u + 0u], 40u);
    coopStoreT(c11, &ca_out[(tm + 8u) * 40u + 8u], 40u);
    coopStoreT(c12, &ca_out[(tm + 8u) * 40u + 16u], 40u);
    coopStoreT(c13, &ca_out[(tm + 8u) * 40u + 24u], 40u);
    workgroupBarrier();

    for (var step = 0u; step < 2u; step = step + 1u) {
        let t = step * 32u + p_grp;
        let n = n_base + t;
        if n < total {
            let s = t * 40u + (d8 << 3u);
            out_buf[n * 16u + h_off8 + d8] = vec4<u32>(
                store2h(vec2<f16>(ca_out[s + 0u], ca_out[s + 1u])),
                store2h(vec2<f16>(ca_out[s + 2u], ca_out[s + 3u])),
                store2h(vec2<f16>(ca_out[s + 4u], ca_out[s + 5u])),
                store2h(vec2<f16>(ca_out[s + 6u], ca_out[s + 7u])),
            );
        }
    }
}

// ============================================================================
// SimplifiedAIM: 128-bit vectorized split-N avg_pool (32 WGs -> saturates all GPU cores!)
// + mlp + 16-lane fused LN!
// Dispatch global_avg_pool: (SPLIT_N = 32, 1, 1).
// ============================================================================
var<workgroup> sh_ap: array<vec2<f32>, 240>; // 4 pixel groups x 60 pairs = 1.9 KB

@compute @workgroup_size(64, 1, 1)
fn global_avg_pool(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lid: u32,
) {
    // 4 parallel pixel streams x 15 vec4s = 60 threads per WG, 32 WGs across GPU!
    let c8 = lid & 15u;
    let stream = lid >> 4u; // 0..3
    let slice_id = wid.x;
    let total = p.w * p.h;
    let per_slice = (total + SPLIT_N - 1u) / SPLIT_N;
    let n_start = slice_id * per_slice;
    let n_end = min(n_start + per_slice, total);

    var a0 = vec2<f32>(0.0); var a1 = vec2<f32>(0.0);
    var a2 = vec2<f32>(0.0); var a3 = vec2<f32>(0.0);
    if c8 < 15u {
        for (var n = n_start + stream; n < n_end; n = n + 4u) {
            let v = s0[n * 15u + c8];
            a0 = a0 + unpack2x16float(v.x);
            a1 = a1 + unpack2x16float(v.y);
            a2 = a2 + unpack2x16float(v.z);
            a3 = a3 + unpack2x16float(v.w);
        }
        let b = stream * 60u + (c8 << 2u);
        sh_ap[b + 0u] = a0; sh_ap[b + 1u] = a1;
        sh_ap[b + 2u] = a2; sh_ap[b + 3u] = a3;
    }
    workgroupBarrier();

    if lid < 15u {
        let off = lid << 2u;
        let s0v = sh_ap[0u + off] + sh_ap[60u + off] + sh_ap[120u + off] + sh_ap[180u + off];
        let s1v = sh_ap[1u + off] + sh_ap[61u + off] + sh_ap[121u + off] + sh_ap[181u + off];
        let s2v = sh_ap[2u + off] + sh_ap[62u + off] + sh_ap[122u + off] + sh_ap[182u + off];
        let s3v = sh_ap[3u + off] + sh_ap[63u + off] + sh_ap[123u + off] + sh_ap[183u + off];
        let dst = slice_id * 30u + (lid << 1u);
        out_buf[dst] = vec4<u32>(bitcast<u32>(s0v.x), bitcast<u32>(s0v.y), bitcast<u32>(s1v.x), bitcast<u32>(s1v.y));
        out_buf[dst + 1u] = vec4<u32>(bitcast<u32>(s2v.x), bitcast<u32>(s2v.y), bitcast<u32>(s3v.x), bitcast<u32>(s3v.y));
    }
}

var<workgroup> sh_pool: array<f32, 128>;
var<workgroup> sh_mid: array<f32, 32>;

@compute @workgroup_size(64, 1, 1)
fn aim_cg_mlp(@builtin(local_invocation_index) lid: u32) {
    let mid = p.p0; // 15
    let inv = 1.0 / f32(p.w * p.h);

    if lid < 30u {
        var s = vec4<f32>(0.0);
        for (var sl = 0u; sl < SPLIT_N; sl = sl + 1u) {
            let v = s0[sl * 30u + lid];
            s = s + vec4<f32>(bitcast<f32>(v.x), bitcast<f32>(v.y), bitcast<f32>(v.z), bitcast<f32>(v.w));
        }
        s = s * inv;
        let c = lid << 2u;
        sh_pool[c + 0u] = s.x; sh_pool[c + 1u] = s.y;
        sh_pool[c + 2u] = s.z; sh_pool[c + 3u] = s.w;
    }
    workgroupBarrier();

    if lid < mid {
        var acc = 0.0;
        let w1_base = p.w_off + lid * 15u;
        for (var c8 = 0u; c8 < 15u; c8 = c8 + 1u) {
            let wv = s3[w1_base + c8];
            let w0 = unpack2x16float(wv.x); let w1 = unpack2x16float(wv.y);
            let w2 = unpack2x16float(wv.z); let w3 = unpack2x16float(wv.w);
            let c = c8 << 3u;
            acc = fma(sh_pool[c+0u], w0.x, fma(sh_pool[c+1u], w0.y, acc));
            acc = fma(sh_pool[c+2u], w1.x, fma(sh_pool[c+3u], w1.y, acc));
            acc = fma(sh_pool[c+4u], w2.x, fma(sh_pool[c+5u], w2.y, acc));
            acc = fma(sh_pool[c+6u], w3.x, fma(sh_pool[c+7u], w3.y, acc));
        }
        sh_mid[lid] = gelu(acc);
    }
    if lid == 15u {
        sh_mid[15u] = 0.0;
    }
    workgroupBarrier();

    // 15 threads write 15 vec4<u32> (120 sigmoid gates!)
    if lid < 15u {
        let c_base = lid << 3u;
        var out_arr = array<f32, 8>(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for (var j = 0u; j < 8u; j = j + 1u) {
            let wb = p.b_off + (c_base + j) * 2u; // 16 f16 = 2 vec4s per row
            let w0 = s3[wb];
            let w1 = s3[wb + 1u];
            let a0 = unpack2x16float(w0.x); let a1 = unpack2x16float(w0.y);
            let a2 = unpack2x16float(w0.z); let a3 = unpack2x16float(w0.w);
            let b0 = unpack2x16float(w1.x); let b1 = unpack2x16float(w1.y);
            let b2 = unpack2x16float(w1.z); let b3 = unpack2x16float(w1.w);
            var acc = 0.0;
            acc = fma(sh_mid[0u], a0.x, fma(sh_mid[1u], a0.y, acc));
            acc = fma(sh_mid[2u], a1.x, fma(sh_mid[3u], a1.y, acc));
            acc = fma(sh_mid[4u], a2.x, fma(sh_mid[5u], a2.y, acc));
            acc = fma(sh_mid[6u], a3.x, fma(sh_mid[7u], a3.y, acc));
            acc = fma(sh_mid[8u], b0.x, fma(sh_mid[9u], b0.y, acc));
            acc = fma(sh_mid[10u], b1.x, fma(sh_mid[11u], b1.y, acc));
            acc = fma(sh_mid[12u], b2.x, fma(sh_mid[13u], b2.y, acc));
            acc = fma(sh_mid[14u], b3.x, acc);
            out_arr[j] = sigmoid(acc);
        }
        out_buf[lid] = vec4<u32>(
            pack2x16float(vec2<f32>(out_arr[0], out_arr[1])),
            pack2x16float(vec2<f32>(out_arr[2], out_arr[3])),
            pack2x16float(vec2<f32>(out_arr[4], out_arr[5])),
            pack2x16float(vec2<f32>(out_arr[6], out_arr[7])),
        );
    }
}

// Fused aim_cg_fuse + LayerNorm(n2): 8 pixels per 128-thread WG (16 lanes/pixel,
// 15 active lanes x 8 ch = 120 ch, 128-bit vec4<u32> loads, 4 shuffles, ZERO barriers!).
// Dispatch: (ceil(w * h / 8), 1, 1).
@compute @workgroup_size(128, 1, 1)
fn aim_cg_fuse_ln(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let total = p.w * p.h;
    let lane16 = lane & 15u;
    let row = wid.x * 8u + (lane >> 4u);
    let valid = (row < total) && (lane16 < 15u);
    let base = row * 15u + lane16;

    var y0 = vec4<f32>(0.0);
    var y1 = vec4<f32>(0.0);
    if valid {
        let av = s0[base]; let cv = s1[base]; let xv = s2[base]; let gv = s4[lane16];
        let a0 = vec4<f32>(unpack2x16float(av.x), unpack2x16float(av.y));
        let a1 = vec4<f32>(unpack2x16float(av.z), unpack2x16float(av.w));
        let c0 = vec4<f32>(unpack2x16float(cv.x), unpack2x16float(cv.y));
        let c1 = vec4<f32>(unpack2x16float(cv.z), unpack2x16float(cv.w));
        let x0 = vec4<f32>(unpack2x16float(xv.x), unpack2x16float(xv.y));
        let x1 = vec4<f32>(unpack2x16float(xv.z), unpack2x16float(xv.w));
        let g0 = vec4<f32>(unpack2x16float(gv.x), unpack2x16float(gv.y));
        let g1 = vec4<f32>(unpack2x16float(gv.z), unpack2x16float(gv.w));
        y0 = x0 + fma(a0, g0, c0);
        y1 = x1 + fma(a1, g1, c1);
        out_buf[base] = vec4<u32>(
            pack2x16float(y0.xy), pack2x16float(y0.zw),
            pack2x16float(y1.xy), pack2x16float(y1.zw),
        );
    }
    let sum_p = select(0.0, y0.x + y0.y + y0.z + y0.w + y1.x + y1.y + y1.z + y1.w, valid);
    let mean = warp_sum16(sum_p) * (1.0 / 120.0);
    let d0 = y0 - vec4<f32>(mean);
    let d1 = y1 - vec4<f32>(mean);
    let sq_p = select(0.0, dot(d0, d0) + dot(d1, d1), valid);
    let inv_std = inverseSqrt(warp_sum16(sq_p) * (1.0 / 120.0) + 1e-5);
    if valid {
        let off = lane16 << 1u;
        let gw0 = s3[p.w_off + off]; let gw1 = s3[p.w_off + off + 1u];
        let bw0 = s3[p.b_off + off]; let bw1 = s3[p.b_off + off + 1u];
        let lw0 = vec4<f32>(bitcast<f32>(gw0.x), bitcast<f32>(gw0.y), bitcast<f32>(gw0.z), bitcast<f32>(gw0.w));
        let lw1 = vec4<f32>(bitcast<f32>(gw1.x), bitcast<f32>(gw1.y), bitcast<f32>(gw1.z), bitcast<f32>(gw1.w));
        let lb0 = vec4<f32>(bitcast<f32>(bw0.x), bitcast<f32>(bw0.y), bitcast<f32>(bw0.z), bitcast<f32>(bw0.w));
        let lb1 = vec4<f32>(bitcast<f32>(bw1.x), bitcast<f32>(bw1.y), bitcast<f32>(bw1.z), bitcast<f32>(bw1.w));
        let n0 = fma(d0 * inv_std, lw0, lb0);
        let n1 = fma(d1 * inv_std, lw1, lb1);
        out2_buf[base] = vec4<u32>(
            pack2x16float(n0.xy), pack2x16float(n0.zw),
            pack2x16float(n1.xy), pack2x16float(n1.zw),
        );
    }
}

// Fused block.conv (dwconv 3x3 + GELU) + aim_sg_fuse + LayerNorm(n2) for ALL 12
// Channel blocks! Eliminates 12 dwconv dispatches and 646 MB/tile of DRAM traffic!
// 8x4 spatial tile in 14.06 KB TG halo (10x6 x 15 vec4<u32>), 8 half-warps x 16 lanes!
// s0 = Qkv (proj out), s1 = Norm (n1 out), s2 = cur_x (residual), s3 = weights
// (p0 = blk.conv, w_off = blk.sg, b_off = blk.n2.w, c_off = blk.n2.b),
// out_buf = Attn, out2_buf = disjoint free_norm buffer.
// Dispatch: (ceil(w / 8), ceil(h / 4), 1).
var<workgroup> sg_halo: array<vec4<u32>, 900>; // 10 x 6 x 15 vec4 = 14.06 KB <= 16 KB!

@compute @workgroup_size(128, 1, 1)
fn aim_sg_fuse_ln(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let bx = wid.x * 8u;
    let by = wid.y * 4u;
    let wi = i32(p.w);
    let hi = i32(p.h);
    let bxi = i32(bx) - 1;
    let byi = i32(by) - 1;

    // 1. Load 10 x 6 x 15 = 900 vec4<u32> of Norm (s1) into sg_halo
    for (var idx = lane; idx < 900u; idx = idx + 128u) {
        let pix = idx / 15u;
        let c8 = idx - pix * 15u;
        let hy = pix / 10u;
        let hx = pix - hy * 10u;
        let iy = byi + i32(hy);
        let ix = bxi + i32(hx);
        var v = vec4<u32>(0u);
        if iy >= 0 && iy < hi && ix >= 0 && ix < wi {
            v = s1[(u32(iy) * p.w + u32(ix)) * 15u + c8];
        }
        sg_halo[idx] = v;
    }
    workgroupBarrier();

    // 2. 8 half-warps (px_loc = 0..7) x 16 lanes (lane16 = 0..14 active = 8 ch/lane)
    let lane16 = lane & 15u;
    let px_loc = lane >> 4u;
    let lane_ok = lane16 < 15u;
    let px = bx + px_loc;
    let x_ok = (px < p.w) && lane_ok;

    var w0 = vec4<f32>(0.0); var w1 = vec4<f32>(0.0);
    var lw0 = vec4<f32>(0.0); var lw1 = vec4<f32>(0.0);
    var lb0 = vec4<f32>(0.0); var lb1 = vec4<f32>(0.0);
    if lane_ok {
        let wv = s3[p.w_off + lane16];
        w0 = vec4<f32>(unpack2x16float(wv.x), unpack2x16float(wv.y));
        w1 = vec4<f32>(unpack2x16float(wv.z), unpack2x16float(wv.w));
        let off = lane16 << 1u;
        let gw0 = s3[p.b_off + off]; let gw1 = s3[p.b_off + off + 1u];
        let bw0 = s3[p.c_off + off]; let bw1 = s3[p.c_off + off + 1u];
        lw0 = vec4<f32>(bitcast<f32>(gw0.x), bitcast<f32>(gw0.y), bitcast<f32>(gw0.z), bitcast<f32>(gw0.w));
        lw1 = vec4<f32>(bitcast<f32>(gw1.x), bitcast<f32>(gw1.y), bitcast<f32>(gw1.z), bitcast<f32>(gw1.w));
        lb0 = vec4<f32>(bitcast<f32>(bw0.x), bitcast<f32>(bw0.y), bitcast<f32>(bw0.z), bitcast<f32>(bw0.w));
        lb1 = vec4<f32>(bitcast<f32>(bw1.x), bitcast<f32>(bw1.y), bitcast<f32>(bw1.z), bitcast<f32>(bw1.w));
    }

    for (var ry = 0u; ry < 4u; ry = ry + 1u) {
        let py = by + ry;
        let valid = (py < p.h) && x_ok;
        let base = (py * p.w + px) * 15u + lane16;

        var a0 = vec4<f32>(0.0);
        var a1 = vec4<f32>(0.0);
        var dot_p = 0.0;
        if valid {
            let av = s0[base];
            a0 = vec4<f32>(unpack2x16float(av.x), unpack2x16float(av.y));
            a1 = vec4<f32>(unpack2x16float(av.z), unpack2x16float(av.w));
            dot_p = dot(a0, w0) + dot(a1, w1);
        }
        let sm = sigmoid(warp_sum16(dot_p));

        var y0 = vec4<f32>(0.0);
        var y1 = vec4<f32>(0.0);
        if valid {
            var acc0 = vec2<f16>(0.0h); var acc1 = vec2<f16>(0.0h);
            var acc2 = vec2<f16>(0.0h); var acc3 = vec2<f16>(0.0h);
            for (var dy = 0u; dy < 3u; dy = dy + 1u) {
                let row_h = (ry + dy) * 10u + px_loc;
                let tap_r = dy * 3u;
                for (var dx = 0u; dx < 3u; dx = dx + 1u) {
                    let pv = sg_halo[(row_h + dx) * 15u + lane16];
                    let dw = s3[p.p0 + (tap_r + dx) * 15u + lane16];
                    acc0 = fma(load2h(pv.x), load2h(dw.x), acc0);
                    acc1 = fma(load2h(pv.y), load2h(dw.y), acc1);
                    acc2 = fma(load2h(pv.z), load2h(dw.z), acc2);
                    acc3 = fma(load2h(pv.w), load2h(dw.w), acc3);
                }
            }
            let c0 = vec4<f32>(gelu2(vec2<f32>(acc0)), gelu2(vec2<f32>(acc1)));
            let c1 = vec4<f32>(gelu2(vec2<f32>(acc2)), gelu2(vec2<f32>(acc3)));
            let xv = s2[base];
            let x0 = vec4<f32>(unpack2x16float(xv.x), unpack2x16float(xv.y));
            let x1 = vec4<f32>(unpack2x16float(xv.z), unpack2x16float(xv.w));
            y0 = x0 + fma(c0, vec4<f32>(sm), a0);
            y1 = x1 + fma(c1, vec4<f32>(sm), a1);
            out_buf[base] = vec4<u32>(
                pack2x16float(y0.xy), pack2x16float(y0.zw),
                pack2x16float(y1.xy), pack2x16float(y1.zw),
            );
        }
        let sum_p = select(0.0, y0.x + y0.y + y0.z + y0.w + y1.x + y1.y + y1.z + y1.w, valid);
        let mean = warp_sum16(sum_p) * (1.0 / 120.0);
        let d0 = y0 - vec4<f32>(mean);
        let d1 = y1 - vec4<f32>(mean);
        let sq_p = select(0.0, dot(d0, d0) + dot(d1, d1), valid);
        let inv_std = inverseSqrt(warp_sum16(sq_p) * (1.0 / 120.0) + 1e-5);
        if valid {
            let n0 = fma(d0 * inv_std, lw0, lb0);
            let n1 = fma(d1 * inv_std, lw1, lb1);
            out2_buf[base] = vec4<u32>(
                pack2x16float(n0.xy), pack2x16float(n0.zw),
                pack2x16float(n1.xy), pack2x16float(n1.zw),
            );
        }
    }
}
