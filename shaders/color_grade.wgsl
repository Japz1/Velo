// color_grade.wgsl
// Pass 2: brightness, contrast, saturation, gamma and optional 3D LUT (.cube).
// Grading happens in sRGB-encoded space so the sliders feel familiar; values
// above SDR white (HDR highlights) keep their headroom.
// Requires hdr_tonemap.wgsl to be prepended.

struct GradeParams {
    brightness: f32,
    contrast: f32,
    saturation: f32,
    gamma: f32,
    lut_enabled: u32,
    lut_size: f32,
    _pad0: f32,
    _pad1: f32,
};

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var lut: texture_3d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> g: GradeParams;

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    return fullscreen_vertex(vi);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let lin = textureSample(src, samp, in.uv).rgb;
    let peak = max(max(lin.r, lin.g), max(lin.b, 1.0));
    // Normalise HDR highlights into [0,1] for grading, restore afterwards.
    var c = linear_to_srgb(lin / peak);

    c = c + vec3<f32>(g.brightness);
    c = (c - 0.5) * g.contrast + 0.5;
    let luma = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    c = mix(vec3<f32>(luma), c, g.saturation);
    c = pow(max(c, vec3<f32>(0.0)), vec3<f32>(1.0 / max(g.gamma, 0.01)));

    if (g.lut_enabled == 1u) {
        // Sample texel centres: scale into [0.5/N, 1 - 0.5/N].
        let n = g.lut_size;
        let coord = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0)) * ((n - 1.0) / n) + 0.5 / n;
        c = textureSampleLevel(lut, samp, coord, 0.0).rgb;
    }

    return vec4<f32>(srgb_to_linear(max(c, vec3<f32>(0.0))) * peak, 1.0);
}
