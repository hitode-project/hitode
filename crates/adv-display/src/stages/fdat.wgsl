// Offline tiled FDAT (Fast Dual Aggregation Transformer, IllustrationJaNai V3)
// super-resolution compute kernels running natively on adv-gpu (Metal / Vulkan).
//
// All feature tensors use HWC layout: index = (y * w + x) * ch + c.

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
@group(3) @binding(0) var<storage, read> s0: array<f32>;
@group(3) @binding(1) var<storage, read> s1: array<f32>;
@group(3) @binding(2) var<storage, read> s2: array<f32>;
@group(3) @binding(3) var<storage, read> s3: array<f32>;
@group(3) @binding(4) var<storage, read_write> out_buf: array<f32>;

const FLAG_BIAS: u32 = 1u;
const FLAG_GELU: u32 = 2u;
const FLAG_RESIDUAL: u32 = 4u;

// Abramowitz & Stegun 7.1.26 erf approximation (max |err| < 1.5e-7).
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

fn sigmoid(x: f32) -> f32 {
    return 1.0 / (1.0 + exp(-x));
}

// PixelUnshuffle(2): [2*h, 2*w, 3] -> [h, w, 12] matching PyTorch channel order.
@compute @workgroup_size(8, 8, 1)
fn pixel_unshuffle_2x(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    if x >= p.w || y >= p.h {
        return;
    }
    let in_w = p.w * 2u;
    let dst_base = (y * p.w + x) * 12u;
    for (var c = 0u; c < 3u; c = c + 1u) {
        for (var sy = 0u; sy < 2u; sy = sy + 1u) {
            for (var sx = 0u; sx < 2u; sx = sx + 1u) {
                let src_idx = ((y * 2u + sy) * in_w + (x * 2u + sx)) * 3u + c;
                let out_c = c * 4u + sy * 2u + sx;
                out_buf[dst_base + out_c] = s0[src_idx];
            }
        }
    }
}

// 3x3 Conv2d (padding=1, zero-padded borders) via 16x16 shared-memory tiled GEMM.
// Weights packed as [out_ch, 9, in_ch] in s3.
// Dispatch: (ceil(out_ch / 16), ceil(w * h / 16), 1).
var<workgroup> sh_a: array<f32, 256>;
var<workgroup> sh_b: array<f32, 256>;

@compute @workgroup_size(16, 16, 1)
fn conv2d_3x3(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let m_len = p.w * p.h;
    let k_len = p.in_ch;
    let n_len = p.out_ch;
    let row = wid.y * 16u + lid.y;
    let col = wid.x * 16u + lid.x;
    let col_b = wid.x * 16u + lid.y;
    let py = row / p.w;
    let px = row % p.w;

    var acc = 0.0;
    for (var ky = 0u; ky < 3u; ky = ky + 1u) {
        let iy = i32(py) + i32(ky) - 1;
        let y_ok = (row < m_len) && (iy >= 0) && (iy < i32(p.h));
        for (var kx = 0u; kx < 3u; kx = kx + 1u) {
            let ix = i32(px) + i32(kx) - 1;
            let valid_a = y_ok && (ix >= 0) && (ix < i32(p.w));
            let k_idx = ky * 3u + kx;
            let src_pix = select(0u, u32(iy) * p.w + u32(ix), valid_a);

            for (var k0 = 0u; k0 < k_len; k0 = k0 + 16u) {
                let k = k0 + lid.x;
                if valid_a && k < k_len {
                    sh_a[lid.y * 16u + lid.x] = s0[src_pix * k_len + k];
                } else {
                    sh_a[lid.y * 16u + lid.x] = 0.0;
                }
                if col_b < n_len && k < k_len {
                    sh_b[lid.y * 16u + lid.x] = s3[p.w_off + (col_b * 9u + k_idx) * k_len + k];
                } else {
                    sh_b[lid.y * 16u + lid.x] = 0.0;
                }
                workgroupBarrier();

                let a_base = lid.y * 16u;
                let b_base = lid.x * 16u;
                for (var kk = 0u; kk < 16u; kk = kk + 1u) {
                    acc = fma(sh_a[a_base + kk], sh_b[b_base + kk], acc);
                }
                workgroupBarrier();
            }
        }
    }

    if row >= m_len || col >= n_len {
        return;
    }
    if (p.flags & FLAG_BIAS) != 0u {
        acc = acc + s3[p.b_off + col];
    }
    if (p.flags & FLAG_GELU) != 0u {
        acc = gelu(acc);
    }
    let dst_idx = row * n_len + col;
    if (p.flags & FLAG_RESIDUAL) != 0u {
        acc = acc + s2[dst_idx];
    }
    out_buf[dst_idx] = acc;
}

// 1x1 Linear / pointwise Conv2d via 16x16 shared-memory tiled SGEMM.
// s0: [M, K] (M = w*h, K = in_ch), s3[w_off..]: [N, K] (N = out_ch).
// Dispatch: (ceil(out_ch / 16), ceil(w*h / 16), 1).

@compute @workgroup_size(16, 16, 1)
fn linear_1x1(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let m_len = p.w * p.h;
    let k_len = p.in_ch;
    let n_len = p.out_ch;
    let row = wid.y * 16u + lid.y;
    let col = wid.x * 16u + lid.x;
    let col_b = wid.x * 16u + lid.y;

    var acc = 0.0;
    for (var k0 = 0u; k0 < k_len; k0 = k0 + 16u) {
        let k = k0 + lid.x;
        if row < m_len && k < k_len {
            sh_a[lid.y * 16u + lid.x] = s0[row * k_len + k];
        } else {
            sh_a[lid.y * 16u + lid.x] = 0.0;
        }
        if col_b < n_len && k < k_len {
            sh_b[lid.y * 16u + lid.x] = s3[p.w_off + col_b * k_len + k];
        } else {
            sh_b[lid.y * 16u + lid.x] = 0.0;
        }
        workgroupBarrier();

        let a_base = lid.y * 16u;
        let b_base = lid.x * 16u;
        for (var kk = 0u; kk < 16u; kk = kk + 1u) {
            acc = fma(sh_a[a_base + kk], sh_b[b_base + kk], acc);
        }
        workgroupBarrier();
    }

    if row >= m_len || col >= n_len {
        return;
    }
    if (p.flags & FLAG_BIAS) != 0u {
        acc = acc + s3[p.b_off + col];
    }
    if (p.flags & FLAG_GELU) != 0u {
        acc = gelu(acc);
    }
    let dst_idx = row * n_len + col;
    if (p.flags & FLAG_RESIDUAL) != 0u {
        acc = acc + s2[dst_idx];
    }
    out_buf[dst_idx] = acc;
}

// Depthwise 3x3 Conv2d (groups=in_ch, padding=1, no bias). Weights packed as [ch, 9] in s3.
@compute @workgroup_size(8, 8, 1)
fn dwconv_3x3(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    let c = id.z;
    if x >= p.w || y >= p.h || c >= p.in_ch {
        return;
    }
    let ch = p.in_ch;
    let w_base = p.w_off + c * 9u;
    var acc = 0.0;
    for (var ky = 0u; ky < 3u; ky = ky + 1u) {
        let iy = i32(y) + i32(ky) - 1;
        if iy < 0 || iy >= i32(p.h) {
            continue;
        }
        for (var kx = 0u; kx < 3u; kx = kx + 1u) {
            let ix = i32(x) + i32(kx) - 1;
            if ix < 0 || ix >= i32(p.w) {
                continue;
            }
            let src_idx = (u32(iy) * p.w + u32(ix)) * ch + c;
            acc = fma(s0[src_idx], s3[w_base + ky * 3u + kx], acc);
        }
    }
    if (p.flags & FLAG_GELU) != 0u {
        acc = gelu(acc);
    }
    out_buf[(y * p.w + x) * ch + c] = acc;
}

// Per-pixel LayerNorm(dim, eps=1e-5). Gamma at w_off, beta at b_off in s3.
@compute @workgroup_size(64, 1, 1)
fn layer_norm(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = id.x;
    let total = p.w * p.h;
    if n >= total {
        return;
    }
    let ch = p.in_ch;
    let base = n * ch;
    var sum = 0.0;
    for (var c = 0u; c < ch; c = c + 1u) {
        sum = sum + s0[base + c];
    }
    let mean = sum / f32(ch);
    var var_sum = 0.0;
    for (var c = 0u; c < ch; c = c + 1u) {
        let d = s0[base + c] - mean;
        var_sum = fma(d, d, var_sum);
    }
    let inv_std = inverseSqrt(var_sum / f32(ch) + 1e-5);
    for (var c = 0u; c < ch; c = c + 1u) {
        let norm = (s0[base + c] - mean) * inv_std;
        out_buf[base + c] = fma(norm, s3[p.w_off + c], s3[p.b_off + c]);
    }
}

// FastSpatialWindowAttention (fixed 8x8 window = 64 tokens, head_dim = 30).
// Dispatch: (ceil(w/8), ceil(h/8), num_heads).
// s0 = QKV [h, w, 3 * dim], s3[w_off..] = bias [num_heads, 64, 64], out_buf = [h, w, dim].
var<workgroup> sh_kv: array<f32, 1920>; // 64 * 30 = 7680 bytes

@compute @workgroup_size(64, 1, 1)
fn spatial_window_attn(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let head = wid.z;
    let t = lid.x;
    let wy = t / 8u;
    let wx = t % 8u;
    let x = wid.x * 8u + wx;
    let y = wid.y * 8u + wy;
    let in_bounds = (x < p.w) && (y < p.h);
    let dim = p.in_ch;
    let hd = p.p0; // 30
    let qkv_stride = dim * 3u;
    let pix_base = (y * p.w + x) * qkv_stride;
    let h_off = head * hd;

    var q_loc: array<f32, 30>;
    for (var d = 0u; d < 30u; d = d + 1u) {
        if in_bounds {
            q_loc[d] = s0[pix_base + h_off + d];
            sh_kv[t * 30u + d] = s0[pix_base + dim + h_off + d];
        } else {
            q_loc[d] = 0.0;
            sh_kv[t * 30u + d] = 0.0;
        }
    }
    workgroupBarrier();

    let scale = inverseSqrt(f32(hd));
    let bias_base = p.w_off + (head * 64u + t) * 64u;
    var scores: array<f32, 64>;
    var max_s = -1e30;
    for (var j = 0u; j < 64u; j = j + 1u) {
        var dot = 0.0;
        let k_base = j * 30u;
        for (var d = 0u; d < 30u; d = d + 1u) {
            dot = fma(q_loc[d], sh_kv[k_base + d], dot);
        }
        let s = fma(dot, scale, s3[bias_base + j]);
        scores[j] = s;
        max_s = max(max_s, s);
    }

    var sum_exp = 0.0;
    for (var j = 0u; j < 64u; j = j + 1u) {
        let e = exp(scores[j] - max_s);
        scores[j] = e;
        sum_exp = sum_exp + e;
    }
    let inv_sum = 1.0 / sum_exp;
    for (var j = 0u; j < 64u; j = j + 1u) {
        scores[j] = scores[j] * inv_sum;
    }

    workgroupBarrier();
    for (var d = 0u; d < 30u; d = d + 1u) {
        if in_bounds {
            sh_kv[t * 30u + d] = s0[pix_base + dim * 2u + h_off + d];
        } else {
            sh_kv[t * 30u + d] = 0.0;
        }
    }
    workgroupBarrier();

    if in_bounds {
        let out_base = (y * p.w + x) * dim + h_off;
        for (var d = 0u; d < 30u; d = d + 1u) {
            var acc = 0.0;
            for (var j = 0u; j < 64u; j = j + 1u) {
                acc = fma(scores[j], sh_kv[j * 30u + d], acc);
            }
            out_buf[out_base + d] = acc;
        }
    }
}

// FastChannelAttention pass 1: L2 inverse norm of Q (0..dim) and K (dim..2*dim).
// Dispatch: (2 * dim, 1, 1).
var<workgroup> sh_red: array<f32, 64>;

@compute @workgroup_size(64, 1, 1)
fn channel_l2_norm(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let idx = wid.x;
    let dim = p.in_ch;
    let total = p.w * p.h;
    let stride = dim * 3u;
    var acc = 0.0;
    for (var n = lid.x; n < total; n = n + 64u) {
        let v = s0[n * stride + idx];
        acc = fma(v, v, acc);
    }
    sh_red[lid.x] = acc;
    workgroupBarrier();
    for (var s = 32u; s > 0u; s = s >> 1u) {
        if lid.x < s {
            sh_red[lid.x] = sh_red[lid.x] + sh_red[lid.x + s];
        }
        workgroupBarrier();
    }
    if lid.x == 0u {
        out_buf[idx] = 1.0 / max(sqrt(sh_red[0]), 1e-12);
    }
}

// FastChannelAttention pass 2: normalized Q @ K^T * temp -> [num_heads, hd, hd].
// Tiled 5x6 in (d1, d2) so each pixel reads 5 contiguous Q and 6 contiguous K values.
// Dispatch: (6, 5, num_heads) where d1_base = wid.x * 5, d2_base = wid.y * 6 (hd = 30).
@compute @workgroup_size(64, 1, 1)
fn channel_qk_dot(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let d1_base = wid.x * 5u;
    let d2_base = wid.y * 6u;
    let head = wid.z;
    let dim = p.in_ch;
    let hd = p.p0;
    let total = p.w * p.h;
    let stride = dim * 3u;
    let q_off = head * hd + d1_base;
    let k_off = dim + head * hd + d2_base;

    var acc: array<f32, 30>;
    for (var i = 0u; i < 30u; i = i + 1u) {
        acc[i] = 0.0;
    }

    for (var n = lid.x; n < total; n = n + 64u) {
        let base = n * stride;
        let q0 = s0[base + q_off + 0u];
        let q1 = s0[base + q_off + 1u];
        let q2 = s0[base + q_off + 2u];
        let q3 = s0[base + q_off + 3u];
        let q4 = s0[base + q_off + 4u];
        let k0 = s0[base + k_off + 0u];
        let k1 = s0[base + k_off + 1u];
        let k2 = s0[base + k_off + 2u];
        let k3 = s0[base + k_off + 3u];
        let k4 = s0[base + k_off + 4u];
        let k5 = s0[base + k_off + 5u];

        acc[0] = fma(q0, k0, acc[0]); acc[1] = fma(q0, k1, acc[1]); acc[2] = fma(q0, k2, acc[2]);
        acc[3] = fma(q0, k3, acc[3]); acc[4] = fma(q0, k4, acc[4]); acc[5] = fma(q0, k5, acc[5]);
        acc[6] = fma(q1, k0, acc[6]); acc[7] = fma(q1, k1, acc[7]); acc[8] = fma(q1, k2, acc[8]);
        acc[9] = fma(q1, k3, acc[9]); acc[10] = fma(q1, k4, acc[10]); acc[11] = fma(q1, k5, acc[11]);
        acc[12] = fma(q2, k0, acc[12]); acc[13] = fma(q2, k1, acc[13]); acc[14] = fma(q2, k2, acc[14]);
        acc[15] = fma(q2, k3, acc[15]); acc[16] = fma(q2, k4, acc[16]); acc[17] = fma(q2, k5, acc[17]);
        acc[18] = fma(q3, k0, acc[18]); acc[19] = fma(q3, k1, acc[19]); acc[20] = fma(q3, k2, acc[20]);
        acc[21] = fma(q3, k3, acc[21]); acc[22] = fma(q3, k4, acc[22]); acc[23] = fma(q3, k5, acc[23]);
        acc[24] = fma(q4, k0, acc[24]); acc[25] = fma(q4, k1, acc[25]); acc[26] = fma(q4, k2, acc[26]);
        acc[27] = fma(q4, k3, acc[27]); acc[28] = fma(q4, k4, acc[28]); acc[29] = fma(q4, k5, acc[29]);
    }

    let temp = s3[p.w_off + head];
    for (var i = 0u; i < 30u; i = i + 1u) {
        sh_red[lid.x] = acc[i];
        workgroupBarrier();
        for (var s = 32u; s > 0u; s = s >> 1u) {
            if lid.x < s {
                sh_red[lid.x] = sh_red[lid.x] + sh_red[lid.x + s];
            }
            workgroupBarrier();
        }
        if lid.x == 0u {
            let d1 = d1_base + i / 6u;
            let d2 = d2_base + i % 6u;
            let c1 = head * hd + d1;
            let c2 = head * hd + d2;
            out_buf[(head * hd + d1) * hd + d2] = sh_red[0] * s1[c1] * s1[dim + c2] * temp;
        }
        workgroupBarrier();
    }
}

// FastChannelAttention pass 3: row-wise softmax over hd (= 30) elements.
// Dispatch: (num_heads, 1, 1), workgroup_size(30, 1, 1).
@compute @workgroup_size(30, 1, 1)
fn channel_softmax(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let head = wid.x;
    let d1 = lid.x;
    let hd = p.p0;
    if d1 >= hd {
        return;
    }
    let row_base = (head * hd + d1) * hd;
    var max_v = -1e30;
    for (var d2 = 0u; d2 < hd; d2 = d2 + 1u) {
        max_v = max(max_v, s0[row_base + d2]);
    }
    var sum_e = 0.0;
    for (var d2 = 0u; d2 < hd; d2 = d2 + 1u) {
        sum_e = sum_e + exp(s0[row_base + d2] - max_v);
    }
    let inv_sum = 1.0 / sum_e;
    for (var d2 = 0u; d2 < hd; d2 = d2 + 1u) {
        out_buf[row_base + d2] = exp(s0[row_base + d2] - max_v) * inv_sum;
    }
}

// FastChannelAttention pass 4: apply attn [num_heads, hd, hd] to V in QKV.
// Dispatch: (ceil(w/8), ceil(h/8), dim). s0 = QKV, s1 = attn.
@compute @workgroup_size(8, 8, 1)
fn channel_apply(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    let oc = id.z;
    if x >= p.w || y >= p.h || oc >= p.in_ch {
        return;
    }
    let dim = p.in_ch;
    let hd = p.p0;
    let head = oc / hd;
    let d1 = oc % hd;
    let n = y * p.w + x;
    let v_base = n * dim * 3u + dim * 2u + head * hd;
    let a_base = (head * hd + d1) * hd;
    var acc = 0.0;
    for (var d2 = 0u; d2 < hd; d2 = d2 + 1u) {
        acc = fma(s1[a_base + d2], s0[v_base + d2], acc);
    }
    out_buf[n * dim + oc] = acc;
}

// SimplifiedAIM (spatial block) pass 1: global average pool over spatial dims.
// Dispatch: (dim, 1, 1). s0 = conv_feat [N, dim], out_buf = avg [dim].
@compute @workgroup_size(64, 1, 1)
fn global_avg_pool(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let c = wid.x;
    let dim = p.in_ch;
    let total = p.w * p.h;
    var acc = 0.0;
    for (var n = lid.x; n < total; n = n + 64u) {
        acc = acc + s0[n * dim + c];
    }
    sh_red[lid.x] = acc;
    workgroupBarrier();
    for (var s = 32u; s > 0u; s = s >> 1u) {
        if lid.x < s {
            sh_red[lid.x] = sh_red[lid.x] + sh_red[lid.x + s];
        }
        workgroupBarrier();
    }
    if lid.x == 0u {
        out_buf[c] = sh_red[0] / f32(total);
    }
}

// SimplifiedAIM (spatial block) pass 2: 2-layer channel gate MLP (dim -> mid -> dim).
// Dispatch: (1, 1, 1), workgroup_size(64, 1, 1). s0 = avg [dim], s3[w_off] = cg1, s3[b_off] = cg3.
var<workgroup> sh_mid: array<f32, 32>;

@compute @workgroup_size(64, 1, 1)
fn aim_cg_mlp(@builtin(local_invocation_id) lid: vec3<u32>) {
    let dim = p.in_ch;
    let mid = p.p0; // 15
    if lid.x < mid {
        let k = lid.x;
        var acc = 0.0;
        let w1_base = p.w_off + k * dim;
        for (var c = 0u; c < dim; c = c + 1u) {
            acc = fma(s0[c], s3[w1_base + c], acc);
        }
        sh_mid[k] = gelu(acc);
    }
    workgroupBarrier();
    for (var c = lid.x; c < dim; c = c + 64u) {
        var acc = 0.0;
        let w2_base = p.b_off + c * mid;
        for (var k = 0u; k < mid; k = k + 1u) {
            acc = fma(sh_mid[k], s3[w2_base + k], acc);
        }
        out_buf[c] = sigmoid(acc);
    }
}

// SimplifiedAIM (spatial block) pass 3: x_out = x_in + attn_feat * cm + conv_feat.
// s0 = attn_feat, s1 = conv_feat, s2 = x_in, s3 = cm [dim].
@compute @workgroup_size(8, 8, 1)
fn aim_cg_fuse(@builtin(global_invocation_id) id: vec3<u32>) {
    let x = id.x;
    let y = id.y;
    let c = id.z;
    if x >= p.w || y >= p.h || c >= p.in_ch {
        return;
    }
    let idx = (y * p.w + x) * p.in_ch + c;
    out_buf[idx] = s2[idx] + fma(s0[idx], s3[c], s1[idx]);
}

// SimplifiedAIM (channel block): sm = sigmoid(dot(sg, attn_feat)),
// x_out = x_in + attn_feat + conv_feat * sm.
// s0 = attn_feat, s1 = conv_feat, s2 = x_in, s3[w_off] = sg [dim].
@compute @workgroup_size(64, 1, 1)
fn aim_sg_fuse(@builtin(global_invocation_id) id: vec3<u32>) {
    let n = id.x;
    let total = p.w * p.h;
    if n >= total {
        return;
    }
    let dim = p.in_ch;
    let base = n * dim;
    var dot = 0.0;
    for (var c = 0u; c < dim; c = c + 1u) {
        dot = fma(s0[base + c], s3[p.w_off + c], dot);
    }
    let sm = sigmoid(dot);
    for (var c = 0u; c < dim; c = c + 1u) {
        let idx = base + c;
        out_buf[idx] = s2[idx] + fma(s1[idx], sm, s0[idx]);
    }
}

// ConvTranspose2d(kernel=4, stride=2, padding=1) via phase-grouped 16x16 tiled GEMM.
// Input s0: [in_h, in_w, in_ch] (p.h, p.w = OUTPUT dims; in_h = p.h / 2, in_w = p.w / 2).
// Weights packed as [out_ch, 16, in_ch] in s3.
// Dispatch: (ceil(out_ch / 16), ceil(in_w * in_h / 16), 4) where wid.z = phase (0..3).
@compute @workgroup_size(16, 16, 1)
fn conv_transpose2d_4x4_s2(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let in_w = p.w / 2u;
    let in_h = p.h / 2u;
    let in_total = in_w * in_h;
    let k_len = p.in_ch;
    let n_len = p.out_ch;

    let phase = wid.z;
    let py_p = phase / 2u;
    let px_p = phase % 2u;
    let in_pix = wid.y * 16u + lid.y;
    let col = wid.x * 16u + lid.x;
    let col_b = wid.x * 16u + lid.y;

    let oy = (in_pix / in_w) * 2u + py_p;
    let ox = (in_pix % in_w) * 2u + px_p;
    let ky0 = (py_p + 1u) & 1u;
    let kx0 = (px_p + 1u) & 1u;

    var acc = 0.0;
    for (var dy = 0u; dy < 2u; dy = dy + 1u) {
        let ky = ky0 + dy * 2u;
        let iy_num = i32(oy) + 1 - i32(ky);
        let y_ok = (in_pix < in_total) && (iy_num >= 0) && (u32(iy_num / 2) < in_h);
        let iy = select(0u, u32(iy_num / 2), y_ok);
        for (var dx = 0u; dx < 2u; dx = dx + 1u) {
            let kx = kx0 + dx * 2u;
            let ix_num = i32(ox) + 1 - i32(kx);
            let valid_a = y_ok && (ix_num >= 0) && (u32(ix_num / 2) < in_w);
            let ix = select(0u, u32(ix_num / 2), valid_a);
            let src_pix = iy * in_w + ix;
            let k_idx = ky * 4u + kx;

            for (var k0 = 0u; k0 < k_len; k0 = k0 + 16u) {
                let k = k0 + lid.x;
                if valid_a && k < k_len {
                    sh_a[lid.y * 16u + lid.x] = s0[src_pix * k_len + k];
                } else {
                    sh_a[lid.y * 16u + lid.x] = 0.0;
                }
                if col_b < n_len && k < k_len {
                    sh_b[lid.y * 16u + lid.x] = s3[p.w_off + (col_b * 16u + k_idx) * k_len + k];
                } else {
                    sh_b[lid.y * 16u + lid.x] = 0.0;
                }
                workgroupBarrier();

                let a_base = lid.y * 16u;
                let b_base = lid.x * 16u;
                for (var kk = 0u; kk < 16u; kk = kk + 1u) {
                    acc = fma(sh_a[a_base + kk], sh_b[b_base + kk], acc);
                }
                workgroupBarrier();
            }
        }
    }

    if in_pix >= in_total || col >= n_len {
        return;
    }
    if (p.flags & FLAG_BIAS) != 0u {
        acc = acc + s3[p.b_off + col];
    }
    if (p.flags & FLAG_GELU) != 0u {
        acc = gelu(acc);
    }
    out_buf[(oy * p.w + ox) * n_len + col] = acc;
}
