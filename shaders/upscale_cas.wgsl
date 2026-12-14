// upscale_cas.wgsl
// Pass 3 (final, renders into the swapchain viewport):
//  * rotate 90/180/270 + flip H/V through an affine UV transform
//  * scaling: bilinear, Lanczos-2 (4x4 taps) or bilinear + CAS
//  * AMD FidelityFX CAS-style contrast adaptive sharpening
//  * HDR10 passthrough (scRGB) or tone-mapping + sRGB encode for SDR
// Requires hdr_tonemap.wgsl to be prepended.

struct OutParams {
    uv_m: vec4<f32>,      // src = mat2(uv_m.xy, uv_m.zw) * uv + uv_o.xy
    uv_o: vec4<f32>,
    src_size: vec2<f32>,
    sharpness: f32,
    scaler: u32,          // 0 bilinear, 1 lanczos, 2 cas
    tonemap: u32,         // TONEMAP_*
    output_hdr: u32,      // 1 = scRGB swapchain (Rgba16Float)
    content_hdr: u32,
    white: f32,           // Reinhard white point (peak / SDR white)
    sdr_white: f32,       // nits
    srgb_fast: u32,       // 1 = input is already perceptual sRGB (skip linear_to_srgb pow)
    _pad1: f32,
    _pad2: f32,
};

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var<uniform> o: OutParams;

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    return fullscreen_vertex(vi);
}

fn src_uv(uv: vec2<f32>) -> vec2<f32> {
    return vec2<f32>(
        o.uv_m.x * uv.x + o.uv_m.y * uv.y,
        o.uv_m.z * uv.x + o.uv_m.w * uv.y,
    ) + o.uv_o.xy;
}

fn load_clamped(p: vec2<i32>) -> vec3<f32> {
    let maxp = vec2<i32>(o.src_size) - vec2<i32>(1);
    return textureLoad(src, clamp(p, vec2<i32>(0), maxp), 0).rgb;
}

fn lanczos2(x: f32) -> f32 {
    let ax = abs(x);
    if (ax < 1e-5) {
        return 1.0;
    }
    if (ax >= 2.0) {
        return 0.0;
    }
    let pi = 3.14159265;
    let px = pi * ax;
    return 2.0 * sin(px) * sin(px * 0.5) / (px * px);
}

fn sample_lanczos(uv: vec2<f32>) -> vec3<f32> {
    let pos = uv * o.src_size - 0.5;
    let base = floor(pos);
    let f = pos - base;
    var wx: array<f32, 4>;
    var wy: array<f32, 4>;
    var sx = 0.0;
    var sy = 0.0;
    for (var i = 0; i < 4; i = i + 1) {
        wx[i] = lanczos2(f32(i - 1) - f.x);
        wy[i] = lanczos2(f32(i - 1) - f.y);
        sx = sx + wx[i];
        sy = sy + wy[i];
    }
    var acc = vec3<f32>(0.0);
    let b = vec2<i32>(base);
    for (var j = 0; j < 4; j = j + 1) {
        var row = vec3<f32>(0.0);
        for (var i = 0; i < 4; i = i + 1) {
            row = row + load_clamped(b + vec2<i32>(i - 1, j - 1)) * wx[i];
        }
        acc = acc + row * wy[j];
    }
    // Lanczos rings can go negative; clamp to keep the image valid.
    return max(acc / (sx * sy), vec3<f32>(0.0));
}

// Contrast Adaptive Sharpening (after AMD FidelityFX CAS, MIT licence).
fn cas(center: vec3<f32>, uv: vec2<f32>) -> vec3<f32> {
    let t = 1.0 / o.src_size;
    let n = textureSampleLevel(src, samp, uv + vec2<f32>(0.0, -t.y), 0.0).rgb;
    let s = textureSampleLevel(src, samp, uv + vec2<f32>(0.0, t.y), 0.0).rgb;
    let e = textureSampleLevel(src, samp, uv + vec2<f32>(t.x, 0.0), 0.0).rgb;
    let w = textureSampleLevel(src, samp, uv + vec2<f32>(-t.x, 0.0), 0.0).rgb;
    // CAS works on perceptual [0,1] values.
    let cc = clamp(linear_to_srgb(center), vec3<f32>(0.0), vec3<f32>(1.0));
    let nn = clamp(linear_to_srgb(n), vec3<f32>(0.0), vec3<f32>(1.0));
    let ss = clamp(linear_to_srgb(s), vec3<f32>(0.0), vec3<f32>(1.0));
    let ee = clamp(linear_to_srgb(e), vec3<f32>(0.0), vec3<f32>(1.0));
    let ww = clamp(linear_to_srgb(w), vec3<f32>(0.0), vec3<f32>(1.0));
    let mn = min(cc, min(min(nn, ss), min(ee, ww)));
    let mx = max(cc, max(max(nn, ss), max(ee, ww)));
    let amp = sqrt(clamp(min(mn, 2.0 - mx) / max(mx, vec3<f32>(1e-5)), vec3<f32>(0.0), vec3<f32>(1.0)));
    let peak = -1.0 / mix(8.0, 5.0, clamp(o.sharpness, 0.0, 1.0));
    let wt = amp * peak;
    let res = (cc + wt * (nn + ss + ee + ww)) / (1.0 + 4.0 * wt);
    let sharpened = srgb_to_linear(clamp(res, vec3<f32>(0.0), vec3<f32>(1.0)));
    // Keep HDR highlights above 1.0 untouched by the clamp.
    return select(sharpened, center, center > vec3<f32>(1.0));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let uv = src_uv(in.uv);
    var c: vec3<f32>;
    if (o.scaler == 1u) {
        c = sample_lanczos(uv);
    } else {
        c = textureSampleLevel(src, samp, uv, 0.0).rgb;
    }
    if (o.sharpness > 0.001 || o.scaler == 2u) {
        c = cas(c, uv);
    }

    if (o.srgb_fast == 1u) {
        return vec4<f32>(clamp(c, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    }
    if (o.output_hdr == 1u) {
        // scRGB: linear, BT.709 primaries, 1.0 = 80 nits.
        return vec4<f32>(c * (o.sdr_white / 80.0), 1.0);
    }
    if (o.content_hdr == 1u) {
        c = apply_tonemap(c, o.tonemap, o.white);
    }
    return vec4<f32>(linear_to_srgb(clamp(c, vec3<f32>(0.0), vec3<f32>(1.0))), 1.0);
}
