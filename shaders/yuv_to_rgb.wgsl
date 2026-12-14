// yuv_to_rgb.wgsl
// Pass 1: NV12 / P010 / planar YUV 4:2:0 -> linear RGB (BT.709 primaries,
// 1.0 = SDR reference white). Output target: Rgba16Float at video size.
// Requires hdr_tonemap.wgsl to be prepended.

struct YuvParams {
    row0: vec4<f32>,
    row1: vec4<f32>,
    row2: vec4<f32>,
    offset: vec4<f32>,
    plane_layout: u32, // 0 = semi-planar (Y + UV), 1 = planar (Y, U, V)
    transfer: u32,    // 0 = SDR->linear, 1 = PQ, 2 = HLG, 3 = SDR fast-path (keep perceptual sRGB)
    bt2020: u32,      // 1 = convert BT.2020 primaries to BT.709
    bit_scale: f32,   // multiplier for raw normalised samples (LSB-aligned 10-bit)
    misc: vec4<f32>,  // x = SDR white nits
};

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
@group(0) @binding(4) var<uniform> p: YuvParams;

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    return fullscreen_vertex(vi);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let y = textureSample(tex_y, samp, in.uv).r * p.bit_scale;
    var c: vec2<f32>;
    if (p.plane_layout == 0u) {
        c = textureSample(tex_u, samp, in.uv).rg * p.bit_scale;
    } else {
        c = vec2<f32>(textureSample(tex_u, samp, in.uv).r, textureSample(tex_v, samp, in.uv).r) * p.bit_scale;
    }
    let yuv = vec3<f32>(y, c.x, c.y) - p.offset.xyz;
    let rgb = vec3<f32>(dot(p.row0.xyz, yuv), dot(p.row1.xyz, yuv), dot(p.row2.xyz, yuv));

    var lin: vec3<f32>;
    if (p.transfer == 1u) {
        lin = pq_eotf(rgb) * (10000.0 / p.misc.x);
    } else if (p.transfer == 2u) {
        lin = hlg_to_display(rgb) * (1000.0 / p.misc.x);
    } else if (p.transfer == 3u) {
        return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
    } else {
        lin = srgb_to_linear(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)));
    }
    if (p.bt2020 == 1u) {
        lin = max(bt2020_to_bt709(lin), vec3<f32>(0.0));
    }
    return vec4<f32>(lin, 1.0);
}
