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
@group(3) @binding(0) var<storage, read> input4: array<vec4<f32>>;
@group(3) @binding(1) var<storage, read> s1: array<f32>;
@group(3) @binding(2) var<storage, read> s2: array<f32>;
@group(3) @binding(3) var<storage, read> s3: array<vec4<f32>>;
@group(3) @binding(4) var<storage, read_write> out_buf: array<f32>;

// Vector views for entry points whose channel counts are a multiple of four.
@group(3) @binding(1) var<storage, read> aux4: array<vec4<f32>>;
@group(3) @binding(2) var<storage, read> residual4: array<vec4<f32>>;
@group(3) @binding(4) var<storage, read_write> output4: array<vec4<f32>>;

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

// Dense weights are [tap, input channel, output channel padded to four].
// Keep the original FP32 reduction order and reuse each input over four outputs.
fn weight_at(i: u32) -> f32 {
    return s3[i / 4u][i % 4u];
}

fn load_weights(i: u32) -> vec4<f32> {
    return s3[i / 4u];
}

fn postprocess(col: u32, value: vec4<f32>) -> vec4<f32> {
    var v = value;
    if (p.flags & FLAG_BIAS) != 0u {
        // The final RGB bias also has a padded fourth lane.
        v += load_weights(p.b_off + col);
    }
    if (p.flags & FLAG_GELU) != 0u {
        v = vec4<f32>(gelu(v.x), gelu(v.y), gelu(v.z), gelu(v.w));
    }
    return v;
}

fn store_dense(row: u32, col: u32, value: vec4<f32>) {
    var v = postprocess(col, value);
    let dst = row * p.out_ch + col;
    if (p.flags & FLAG_RESIDUAL) != 0u {
        v += vec4<f32>(s2[dst], s2[dst + 1u], s2[dst + 2u], s2[dst + 3u]);
    }
    out_buf[dst] = v.x;
    out_buf[dst + 1u] = v.y;
    out_buf[dst + 2u] = v.z;
    if p.out_ch != 3u { out_buf[dst + 3u] = v.w; }
}

// Channel attention reduces each Q and K channel across pixels. Write
// those planes directly in the projection pass. Eight-pixel alignment
// permits complete vector stores at the tail. V stays pixel-major.
fn channel_stride() -> u32 {
    return (p.w * p.h + 7u) & ~7u;
}

fn store_linear(row: u32, col: u32, value: vec4<f32>) {
    var v = postprocess(col, value);
    let dst = select((row * p.out_ch + col) / 4u,
                     (channel_stride() * 240u + row * 120u + col) / 4u, p.p0 != 0u);
    if (p.flags & FLAG_RESIDUAL) != 0u { v += residual4[dst]; }
    output4[dst] = v;
}

fn mul4(acc: vec4<f32>, offset: u32, weights: mat4x4<f32>) -> vec4<f32> {
    let v = input4[offset / 4u];
    let a = fma(vec4<f32>(v.x), weights[0], acc);
    let b = fma(vec4<f32>(v.y), weights[1], a);
    let c = fma(vec4<f32>(v.z), weights[2], b);
    return fma(vec4<f32>(v.w), weights[3], c);
}

fn weight_block(i: u32, stride: u32) -> mat4x4<f32> {
    return mat4x4<f32>(load_weights(i), load_weights(i + stride),
                       load_weights(i + stride * 2u), load_weights(i + stride * 3u));
}

// Reuse the same four weight vectors across adjacent pixels.
fn mul_rows(acc: mat4x4<f32>, src: vec4<u32>, weights: mat4x4<f32>) -> mat4x4<f32> {
    return mat4x4<f32>(mul4(acc[0], src.x, weights), mul4(acc[1], src.y, weights),
                       mul4(acc[2], src.z, weights), mul4(acc[3], src.w, weights));
}

// Ordinary and transposed convolutions both skip taps outside the image.
fn spatial_tap(prev: mat4x4<f32>, x: vec4<u32>, y: vec4<u32>, w: u32, h: u32,
               tap: u32, col: u32) -> mat4x4<f32> {
    let valid = select(vec4<bool>(false), x < vec4<u32>(w), y < vec4<u32>(h));
    let base = select(vec4<u32>(0u), y * w + x, valid) * p.in_ch;
    let offset = p.w_off + tap * p.in_ch * p.out_ch + col;
    var next = prev;
    for (var k = 0u; k < p.in_ch; k += 4u) {
        next = mul_rows(next, base + k, weight_block(offset + k * p.out_ch, p.out_ch));
    }
    return mat4x4<f32>(select(prev[0], next[0], valid.x), select(prev[1], next[1], valid.y),
                       select(prev[2], next[2], valid.z), select(prev[3], next[3], valid.w));
}

fn store4(row: u32, col: u32, block: mat4x4<f32>) {
    let count = p.w * p.h;
    store_dense(row, col, block[0]);
    if row + 1u < count { store_dense(row + 1u, col, block[1]); }
    if row + 2u < count { store_dense(row + 2u, col, block[2]); }
    if row + 3u < count { store_dense(row + 3u, col, block[3]); }
}

fn store_linear4(row: u32, col: u32, block: mat4x4<f32>) {
    let count = p.w * p.h;
    store_linear(row, col, block[0]);
    if row + 1u < count { store_linear(row + 1u, col, block[1]); }
    if row + 2u < count { store_linear(row + 2u, col, block[2]); }
    if row + 3u < count { store_linear(row + 3u, col, block[3]); }
}

@compute @workgroup_size(8, 8, 1)
fn linear_1x1(@builtin(global_invocation_id) id: vec3<u32>) {
    let row = id.y * 8u;
    let col = id.x * 4u;
    let count = p.w * p.h;
    if row >= count || col >= p.out_ch { return; }
    let idx = row + vec4<u32>(0u, 1u, 2u, 3u);
    let last = vec4<u32>(count - 1u);
    let lo = min(idx, last) * p.in_ch;
    let hi = min(idx + 4u, last) * p.in_ch;
    var a = mat4x4<f32>();
    var b = mat4x4<f32>();
    for (var k = 0u; k < p.in_ch; k += 4u) {
        let weights = weight_block(p.w_off + col + k * p.out_ch, p.out_ch);
        a = mul_rows(a, lo + k, weights);
        b = mul_rows(b, hi + k, weights);
    }
    if p.p0 != 0u {
        if col < 240u {
            let stride = channel_stride() / 4u;
            let dst = col * stride + row / 4u;
            let lo_t = transpose(a);
            let hi_t = transpose(b);
            for (var c = 0u; c < 4u; c++) {
                output4[dst + c * stride] = lo_t[c];
                if row + 4u < count { output4[dst + c * stride + 1u] = hi_t[c]; }
            }
        } else {
            store_linear4(row, col - 240u, a);
            if row + 4u < count { store_linear4(row + 4u, col - 240u, b); }
        }
        return;
    }
    store_linear4(row, col, a);
    if row + 4u < count { store_linear4(row + 4u, col, b); }
}

fn accumulate_tap(pixel: u32, tap: u32, col: u32, prev: vec4<f32>) -> vec4<f32> {
    let stride = max(p.out_ch, 4u);
    let base = p.w_off + tap * p.in_ch * stride + col;
    var acc = prev;
    let src = pixel * p.in_ch;
    if p.in_ch == 3u {
        for (var k = 0u; k < 3u; k++) {
            acc = fma(vec4<f32>(input4[(src+k)/4u][(src+k)%4u]), load_weights(base + k * stride), acc);
        }
    } else {
        for (var k = 0u; k < p.in_ch; k += 4u) {
            acc = mul4(acc, src + k, weight_block(base + k * stride, stride));
        }
    }
    return acc;
}

// For the RGB head the entire workgroup processes pixels.
fn spatial_coord(id: vec3<u32>) -> vec2<u32> {
    return select(vec2<u32>(id.y, id.x * 4u), vec2<u32>(id.y * 8u + id.x, 0u), p.out_ch == 3u);
}

@compute @workgroup_size(8, 8, 1)
fn conv2d_3x3(@builtin(global_invocation_id) id: vec3<u32>) {
    let rc = spatial_coord(id);
    let col = rc.y;
    if p.in_ch == 120u {
        let first = id.y * 4u;
        if first >= p.w * p.h || col >= p.out_ch { return; }
        let pix = first + vec4<u32>(0u, 1u, 2u, 3u);
        let y4 = pix / vec4<u32>(p.w);
        let x4 = pix % vec4<u32>(p.w);
        var acc4 = mat4x4<f32>();
        for (var ky = 0u; ky < 3u; ky++) {
            let iy = y4 + ky - 1u;
            for (var kx = 0u; kx < 3u; kx++) {
                let ix = x4 + kx - 1u;
                acc4 = spatial_tap(acc4, ix, iy, p.w, p.h, ky * 3u + kx, col);
            }
        }
        store4(first, col, acc4);
        return;
    }
    let row = rc.x;
    if row >= p.w * p.h || col >= p.out_ch { return; }
    let y = row / p.w;
    let x = row % p.w;
    var acc = vec4<f32>(0.0);
    for (var ky = 0u; ky < 3u; ky++) {
        let iy = y + ky - 1u;
        if iy >= p.h { continue; }
        for (var kx = 0u; kx < 3u; kx++) {
            let ix = x + kx - 1u;
            if ix < p.w {
                acc = accumulate_tap(iy * p.w + ix, ky * 3u + kx, col, acc);
            }
        }
    }
    store_dense(row, col, acc);
}

// Depthwise weights are tap-major, just like the feature vectors.
@compute @workgroup_size(30, 2, 1)
fn dwconv_3x3(@builtin(global_invocation_id) id: vec3<u32>) {
    let ch = p.in_ch / 4u;
    if id.y >= p.w * p.h || id.x >= ch { return; }
    let x = id.y % p.w;
    let y = id.y / p.w;
    var acc = vec4<f32>(0.0);
    for (var ky = 0u; ky < 3u; ky++) {
        let iy = y + ky - 1u;
        for (var kx = 0u; kx < 3u; kx++) {
            let ix = x + kx - 1u;
            if iy < p.h && ix < p.w {
                let v = input4[(iy * p.w + ix) * ch + id.x];
                acc = fma(v, s3[p.w_off / 4u + (ky * 3u + kx) * ch + id.x], acc);
            }
        }
    }
    if (p.flags & FLAG_GELU) != 0u {
        acc = vec4<f32>(gelu(acc.x), gelu(acc.y), gelu(acc.z), gelu(acc.w));
    }
    output4[id.y * ch + id.x] = acc;
}

fn dot4_ordered(acc: f32, v: vec4<f32>, w: vec4<f32>) -> f32 {
    let a = fma(v.x, w.x, acc);
    let b = fma(v.y, w.y, a);
    return fma(v.w, w.w, fma(v.z, w.z, b));
}

@compute @workgroup_size(64, 1, 1)
fn layer_norm(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= p.w * p.h { return; }
    let ch = 30u; // 120 channels in all layer norms.
    let base = id.x * ch;
    var sum = 0.0;
    for (var c = 0u; c < ch; c++) {
        let v = input4[base + c];
        sum = sum + v.x + v.y + v.z + v.w;
    }
    let mean = vec4<f32>(sum / f32(p.in_ch));
    var var_sum = 0.0;
    for (var c = 0u; c < ch; c++) {
        let d = input4[base + c] - mean;
        var_sum = dot4_ordered(var_sum, d, d);
    }
    let inv_std = inverseSqrt(var_sum / f32(p.in_ch) + 1e-5);
    for (var c = 0u; c < ch; c++) {
        let norm = (input4[base + c] - mean) * inv_std;
        output4[base + c] = fma(norm, s3[p.w_off / 4u + c], s3[p.b_off / 4u + c]);
    }
}

// FastSpatialWindowAttention (fixed 8x8 window = 64 tokens, head_dim = 30).
// Dispatch: (ceil(w/8), ceil(h/8), num_heads).
// s0 = QKV [h, w, 3 * dim], s3[w_off..] = bias [num_heads, 64, 64], out_buf = [h, w, dim].
var<workgroup> sh_kv: array<f32, 1920>; // 64 * 30 = 7680 bytes

fn read_keys(i: u32) -> vec4<f32> {
    return vec4<f32>(sh_kv[i], sh_kv[i + 1u], sh_kv[i + 2u], sh_kv[i + 3u]);
}

fn read_value(i: u32) -> vec3<f32> {
    return vec3<f32>(sh_kv[i], sh_kv[i + 1u], sh_kv[i + 2u]);
}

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

    // Broadcast a query component across all 64 contiguous keys. Index
    // score registers statically inside the reduction to avoid local spills.
    for (var d = 0u; d < 30u; d++) {
        var k = 0.0;
        if in_bounds { k = s0[pix_base + dim + h_off + d]; }
        sh_kv[d * 64u + t] = k;
    }
    workgroupBarrier();

    let scale = inverseSqrt(f32(hd));
    let bias_base = p.w_off + (head * 64u + t) * 64u;
    var scores: array<vec4<f32>, 16>;
    for (var d = 0u; d < 30u; d++) {
        var q = 0.0;
        if in_bounds { q = s0[pix_base + h_off + d]; }
        let i = d * 64u;
        let query = vec4<f32>(q);
        scores[0] = fma(query, read_keys(i + 0u), scores[0]);
        scores[1] = fma(query, read_keys(i + 4u), scores[1]);
        scores[2] = fma(query, read_keys(i + 8u), scores[2]);
        scores[3] = fma(query, read_keys(i + 12u), scores[3]);
        scores[4] = fma(query, read_keys(i + 16u), scores[4]);
        scores[5] = fma(query, read_keys(i + 20u), scores[5]);
        scores[6] = fma(query, read_keys(i + 24u), scores[6]);
        scores[7] = fma(query, read_keys(i + 28u), scores[7]);
        scores[8] = fma(query, read_keys(i + 32u), scores[8]);
        scores[9] = fma(query, read_keys(i + 36u), scores[9]);
        scores[10] = fma(query, read_keys(i + 40u), scores[10]);
        scores[11] = fma(query, read_keys(i + 44u), scores[11]);
        scores[12] = fma(query, read_keys(i + 48u), scores[12]);
        scores[13] = fma(query, read_keys(i + 52u), scores[13]);
        scores[14] = fma(query, read_keys(i + 56u), scores[14]);
        scores[15] = fma(query, read_keys(i + 60u), scores[15]);
    }
    var max_s = -1e30;
    for (var j = 0u; j < 16u; j++) {
        let v = fma(scores[j], vec4<f32>(scale), load_weights(bias_base + j * 4u));
        scores[j] = v;
        max_s = max(max_s, max(max(v.x, v.y), max(v.z, v.w)));
    }
    var sum_exp = 0.0;
    for (var j = 0u; j < 16u; j++) {
        let e = exp(scores[j] - vec4<f32>(max_s));
        scores[j] = e;
        sum_exp = sum_exp + e.x + e.y + e.z + e.w;
    }
    let inv_sum = 1.0 / sum_exp;
    for (var j = 0u; j < 16u; j++) {
        scores[j] *= inv_sum;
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
        for (var d = 0u; d < 30u; d += 3u) {
            var acc = vec3<f32>(0.0);
            for (var j = 0u; j < 16u; j++) {
                let v = scores[j];
                let i = j * 120u + d;
                acc = fma(vec3<f32>(v.x), read_value(i), acc);
                acc = fma(vec3<f32>(v.y), read_value(i + 30u), acc);
                acc = fma(vec3<f32>(v.z), read_value(i + 60u), acc);
                acc = fma(vec3<f32>(v.w), read_value(i + 90u), acc);
            }
            out_buf[out_base + d] = acc.x;
            out_buf[out_base + d + 1u] = acc.y;
            out_buf[out_base + d + 2u] = acc.z;
        }
    }
}

// FastChannelAttention pass 1: L2 inverse norm of Q (0..dim) and K (dim..2*dim).
// Each workgroup reduces four adjacent channels with the original tree.
var<workgroup> sh_red: array<f32, 64>;
var<workgroup> sh_red4: array<vec4<f32>, 64>;

fn reduce4(lane: u32, acc: vec4<f32>) {
    sh_red4[lane] = acc;
    workgroupBarrier();
    for (var step = 32u; step > 0u; step >>= 1u) {
        if lane < step {
            sh_red4[lane] += sh_red4[lane + step];
        }
        workgroupBarrier();
    }
}

@compute @workgroup_size(64, 1, 1)
fn channel_l2_norm(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let idx = wid.x;
    let total = p.w * p.h;
    let stride = channel_stride();
    var acc = vec4<f32>(0.0);
    for (var n = lid.x; n < total; n = n + 64u) {
        let i = idx * 4u * stride + n;
        let v = vec4<f32>(s0[i], s0[i + stride], s0[i + 2u * stride], s0[i + 3u * stride]);
        acc = fma(v, v, acc);
    }
    reduce4(lid.x, acc);
    if lid.x == 0u {
        output4[idx] = vec4<f32>(1.0) / max(sqrt(sh_red4[0]), vec4<f32>(1e-12));
    }
}

// FastChannelAttention pass 2: normalized Q @ K^T * temp -> [num_heads, hd, hd].
// Each lane reads one pixel from five Q and six K planes.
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
    let stride = channel_stride();
    let q_off = head * hd + d1_base;
    let k_off = dim + head * hd + d2_base;

    var acc: array<f32, 30>;
    for (var i = 0u; i < 30u; i = i + 1u) {
        acc[i] = 0.0;
    }

    for (var n = lid.x; n < total; n = n + 64u) {
        let q0 = s0[(q_off + 0u) * stride + n];
        let q1 = s0[(q_off + 1u) * stride + n];
        let q2 = s0[(q_off + 2u) * stride + n];
        let q3 = s0[(q_off + 3u) * stride + n];
        let q4 = s0[(q_off + 4u) * stride + n];
        let k0 = s0[(k_off + 0u) * stride + n];
        let k1 = s0[(k_off + 1u) * stride + n];
        let k2 = s0[(k_off + 2u) * stride + n];
        let k3 = s0[(k_off + 3u) * stride + n];
        let k4 = s0[(k_off + 4u) * stride + n];
        let k5 = s0[(k_off + 5u) * stride + n];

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

    let temp = weight_at(p.w_off + head);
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
// Ten lanes per head, three output channels and four pixels per lane.
fn write3(i: u32, value: vec3<f32>) {
    out_buf[i] = value.x;
    out_buf[i + 1u] = value.y;
    out_buf[i + 2u] = value.z;
}

@compute @workgroup_size(10, 6, 1)
fn channel_apply(@builtin(global_invocation_id) id: vec3<u32>) {
    let row = id.y * 4u;
    let count = p.w * p.h;
    if row >= count { return; }
    let hd = p.p0;
    let dim = p.in_ch;
    let oc = id.x * 3u;
    let idx = min(row + vec4<u32>(0u, 1u, 2u, 3u), vec4<u32>(count - 1u));
    let v_base = channel_stride() * 240u + idx * dim + (oc / hd) * hd;
    var x = vec3<f32>(0.0);
    var y = vec3<f32>(0.0);
    var z = vec3<f32>(0.0);
    var w = vec3<f32>(0.0);
    for (var k = 0u; k < hd; k++) {
        let a = oc * hd + k;
        let coeff = vec3<f32>(s1[a], s1[a + hd], s1[a + 2u * hd]);
        x = fma(coeff, vec3<f32>(s0[v_base.x + k]), x);
        y = fma(coeff, vec3<f32>(s0[v_base.y + k]), y);
        z = fma(coeff, vec3<f32>(s0[v_base.z + k]), z);
        w = fma(coeff, vec3<f32>(s0[v_base.w + k]), w);
    }
    let base = row * dim + oc;
    write3(base, x);
    if row + 1u < count { write3(base + dim, y); }
    if row + 2u < count { write3(base + dim * 2u, z); }
    if row + 3u < count { write3(base + dim * 3u, w); }
}

// SimplifiedAIM (spatial block) pass 1: global average pool over spatial dims.
// Four channels per workgroup. s0 = conv_feat [N, dim], out_buf = avg [dim].
@compute @workgroup_size(64, 1, 1)
fn global_avg_pool(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let c = wid.x;
    let dim = p.in_ch;
    let total = p.w * p.h;
    var acc = vec4<f32>(0.0);
    for (var n = lid.x; n < total; n = n + 64u) {
        acc = acc + input4[n * (dim / 4u) + c];
    }
    reduce4(lid.x, acc);
    if lid.x == 0u {
        output4[c] = sh_red4[0] / f32(total);
    }
}

// SimplifiedAIM (spatial block) pass 2: 2-layer channel gate MLP (dim -> mid -> dim).
// Dispatch: (1, 1, 1), workgroup_size(64, 1, 1). s0 = avg [dim], weight_at(w_off) = cg1, weight_at(b_off) = cg3.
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
            acc = fma(s0[c], weight_at(w1_base + c), acc);
        }
        sh_mid[k] = gelu(acc);
    }
    workgroupBarrier();
    for (var c = lid.x; c < dim; c = c + 64u) {
        var acc = 0.0;
        let w2_base = p.b_off + c * mid;
        for (var k = 0u; k < mid; k = k + 1u) {
            acc = fma(sh_mid[k], weight_at(w2_base + k), acc);
        }
        out_buf[c] = sigmoid(acc);
    }
}

// SimplifiedAIM (spatial block) pass 3: x_out = x_in + attn_feat * cm + conv_feat.
// s0 = attn_feat, s1 = conv_feat, s2 = x_in, s3 = cm [dim].
@compute @workgroup_size(8, 8, 1)
fn aim_cg_fuse(@builtin(global_invocation_id) id: vec3<u32>) {
    let ch = p.in_ch / 4u;
    if id.x >= ch || id.y >= p.w * p.h { return; }
    let i = id.y * ch + id.x;
    output4[i] = residual4[i] + fma(input4[i], s3[id.x], aux4[i]);
}

@compute @workgroup_size(64, 1, 1)
fn aim_sg_fuse(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= p.w * p.h { return; }
    let ch = p.in_ch / 4u;
    let base = id.x * ch;
    var dot = 0.0;
    for (var c = 0u; c < ch; c++) {
        dot = dot4_ordered(dot, input4[base + c], s3[p.w_off / 4u + c]);
    }
    let sm = vec4<f32>(sigmoid(dot));
    for (var c = 0u; c < ch; c++) {
        let i = base + c;
        output4[i] = residual4[i] + fma(aux4[i], sm, input4[i]);
    }
}

// A stride-two output phase samples four of the 16 filter taps.
@compute @workgroup_size(8, 8, 1)
fn conv_transpose2d_4x4_s2(@builtin(global_invocation_id) id: vec3<u32>) {
    let rc = spatial_coord(id);
    let row = rc.x;
    let col = rc.y;
    let iw = p.w / 2u;
    let ih = p.h / 2u;
    if row >= iw * ih || col >= p.out_ch { return; }
    let py = id.z / 2u;
    let px = id.z % 2u;
    if p.out_ch == 120u {
        let first = row * 4u;
        if first >= iw * ih { return; }
        let pix = first + vec4<u32>(0u, 1u, 2u, 3u);
        let x4 = pix % vec4<u32>(iw);
        let y4 = pix / vec4<u32>(iw);
        var acc4 = mat4x4<f32>();
        for (var dy = 0u; dy < 2u; dy++) {
            for (var dx = 0u; dx < 2u; dx++) {
                let tap = (1u - py + dy * 2u) * 4u + (1u - px + dx * 2u);
                acc4 = spatial_tap(acc4, x4 + px - dx, y4 + py - dy, iw, ih, tap, col);
            }
        }
        let dst = (y4 * 2u + py) * p.w + x4 * 2u + px;
        store_dense(dst.x, col, acc4[0]);
        if first + 1u < iw * ih { store_dense(dst.y, col, acc4[1]); }
        if first + 2u < iw * ih { store_dense(dst.z, col, acc4[2]); }
        if first + 3u < iw * ih { store_dense(dst.w, col, acc4[3]); }
        return;
    }
    let y = row / iw;
    let x = row % iw;
    let oy = y * 2u + py;
    let ox = x * 2u + px;
    let ky0 = 1u - py;
    let kx0 = 1u - px;
    var acc = vec4<f32>(0.0);
    for (var dy = 0u; dy < 2u; dy++) {
        let iy = y + py - dy;
        for (var dx = 0u; dx < 2u; dx++) {
            let ix = x + px - dx;
            if iy < ih && ix < iw {
                let tap = (ky0 + dy * 2u) * 4u + kx0 + dx * 2u;
                acc = accumulate_tap(iy * iw + ix, tap, col, acc);
            }
        }
    }
    store_dense(oy * p.w + ox, col, acc);
}
