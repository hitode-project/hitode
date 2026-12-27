// DisplayProfile. Only the final draw uses this entry, after any model or
// motion reuse. The mask stays fixed when the content scrolls underneath.
@group(2) @binding(0) var linear_sampler: sampler;

@fragment fn fs_profile(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = source_position(position.xy);
    let viewport = select(output.dst.zw, output.dst.wz, (output.rotation & 1u) != 0u);
    let scale = viewport / output.canvas;
    let p = uv * output.source;
    // Sharp bilinear in one filtered sample. On CRT soften the horizontal
    // pixel boundary a little, leaving the vertical stroke structure intact.
    let edge = floor(p + 0.5);
    var at = edge + clamp((p - edge) * output.prescale, vec2(-0.5), vec2(0.5));
    if output.profile == 1u { at.x = mix(at.x, p.x, 0.28); }
    var c = textureSampleLevel(image, linear_sampler, at / output.source, 0.0).rgb;
    if output.profile == 3u {
        return vec4(c * vec3(0.995, 0.905, 0.775), 1.0);
    }

    // Each RGB triplet averages to unity. Ease out the mask at small scales
    // and in highlights to keep white text neutral.
    let column = u32(uv.x * viewport.x) % 3u;
    let stripe = select(vec3(-0.5), vec3(1.0), vec3(column) == vec3(0u, 1u, 2u));
    let mask = stripe * smoothstep(1.0, 2.5, scale.x)
        * (1.0 - 0.85 * smoothstep(0.75, 1.0, max_channel(c)));
    if output.profile == 2u {
        let gray = dot(c, vec3(0.299, 0.587, 0.114));
        c = mix(vec3(gray), c, 0.94) * vec3(0.935, 0.964, 0.986) + 0.014;
        return vec4(c * (1.0 + 0.043 * mask), 1.0);
    }

    // One beam per original row. At 2x align its peak with a pixel centre
    // so both samples don't fall halfway between the peak and the trough.
    let phase = uv.y * output.canvas.y + 0.25 * (1.0 - smoothstep(2.0, 3.0, scale.y));
    let beam = -cos(6.2831853 * fract(phase)) * smoothstep(1.8, 2.6, scale.y);
    c *= (1.0 + 0.09 * mask) * (1.0 + beam * (0.095 - 0.055 * max_channel(c)));
    return vec4(c, 1.0);
}
