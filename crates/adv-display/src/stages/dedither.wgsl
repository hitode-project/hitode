// Reflect at the canvas edge to preserve parity. Never clamp to a damage tile.
fn neighbours(p: i32, last: i32) -> vec4<i32> {
    let d = abs(vec4(p) + vec4(-2, -1, 1, 2));
    return max(vec4(0), vec4(last) - abs(vec4(last) - d));
}

fn difference(c: vec3<f32>, p: vec2<i32>) -> f32 {
    return max_channel(abs(textureLoad(image, p, 0).rgb - c));
}

@fragment fn fs_dedither(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let p = vec2<i32>(position.xy);
    let last = vec2<i32>(output.source) - 1;
    let x = neighbours(p.x, last.x);
    let y = neighbours(p.y, last.y);
    let c = textureLoad(image, p, 0).rgb;
    let l = textureLoad(image, vec2(x.y, p.y), 0).rgb;
    let r = textureLoad(image, vec2(x.z, p.y), 0).rgb;
    let t = textureLoad(image, vec2(p.x, y.y), 0).rgb;
    let b = textureLoad(image, vec2(p.x, y.z), 0).rgb;
    // Estimate the opposite phase from the middle two values. Three
    // neighbours must agree, allowing the fourth to cross an outline.
    let lo = min(min(l, r), min(t, b));
    let hi = max(max(l, r), max(t, b));
    let a = min(max(l, r), max(t, b));
    let z = max(min(l, r), min(t, b));
    let other = (a + z) * 0.5;
    let spread = max_channel(min(hi - min(a, z), max(a, z) - lo));
    let distance = max_channel(abs(c - other));
    if distance <= spread || distance >= 96.0 / 255.0 {
        return vec4(c, 1.0);
    }

    // Require a repeated colour two steps away on both axes and a pair
    // of adjacent matching diagonals. Single dots and strokes fail here.
    let horizontal = min(difference(c, vec2(x.x, p.y)), difference(c, vec2(x.w, p.y)));
    let vertical = min(difference(c, vec2(p.x, y.x)), difference(c, vec2(p.x, y.w)));
    let tl = difference(c, vec2(x.y, y.y));
    let tr = difference(c, vec2(x.z, y.y));
    let bl = difference(c, vec2(x.y, y.z));
    let br = difference(c, vec2(x.z, y.z));
    let diagonals = max(min(tl, br), min(tr, bl));
    let noise = max(max(horizontal, vertical), max(diagonals, spread));
    // Within a ramp the two phases can each span a quantization step.
    let weight = (1.0 - smoothstep(0.4 * distance, 0.8 * distance, noise))
        * (1.0 - smoothstep(64.0 / 255.0, 96.0 / 255.0, distance));
    return vec4(mix(c, other, 0.5 * weight), 1.0);
}
