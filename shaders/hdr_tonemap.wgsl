// hdr_tonemap.wgsl
// Shared colour math, prepended to every pass by player-render:
// transfer functions (sRGB, PQ / SMPTE ST 2084, HLG), BT.2020 -> BT.709
// gamut conversion and the ACES / Reinhard tone-mapping operators used
// when HDR content plays on an SDR monitor.

const TONEMAP_CLIP: u32 = 0u;
const TONEMAP_ACES: u32 = 1u;
const TONEMAP_REINHARD: u32 = 2u;

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((max(c, vec3<f32>(0.0)) + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

fn linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    let x = max(c, vec3<f32>(0.0));
    let lo = x * 12.92;
    let hi = 1.055 * pow(x, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(hi, lo, x <= vec3<f32>(0.0031308));
}

// PQ EOTF: non-linear [0,1] -> linear [0,1] where 1.0 = 10000 nits.
fn pq_eotf(e: vec3<f32>) -> vec3<f32> {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let ep = pow(clamp(e, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / m2));
    let num = max(ep - c1, vec3<f32>(0.0));
    let den = c2 - c3 * ep;
    return pow(num / den, vec3<f32>(1.0 / m1));
}

// HLG inverse OETF -> scene linear [0,1], followed by a 1.2 system gamma OOTF.
fn hlg_to_display(e: vec3<f32>) -> vec3<f32> {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    let x = clamp(e, vec3<f32>(0.0), vec3<f32>(1.0));
    let lo = x * x / 3.0;
    let hi = (exp((x - c) / a) + b) / 12.0;
    let scene = select(hi, lo, x <= vec3<f32>(0.5));
    let y = dot(scene, vec3<f32>(0.2627, 0.6780, 0.0593));
    return scene * pow(max(y, 1e-6), 0.2);
}

fn bt2020_to_bt709(c: vec3<f32>) -> vec3<f32> {
    let m = mat3x3<f32>(
        vec3<f32>( 1.6605, -0.1246, -0.0182),
        vec3<f32>(-0.5876,  1.1329, -0.1006),
        vec3<f32>(-0.0728, -0.0083,  1.1187),
    );
    return m * c;
}

// Narkowicz ACES filmic fit. Input/output linear, 1.0 = SDR white.
fn tonemap_aces(x: vec3<f32>) -> vec3<f32> {
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d = 0.59;
    let e = 0.14;
    let v = x * 0.6;
    return clamp((v * (a * v + b)) / (v * (c * v + d) + e), vec3<f32>(0.0), vec3<f32>(1.0));
}

// Extended Reinhard on luminance; `white` maps to 1.0.
fn tonemap_reinhard(x: vec3<f32>, white: f32) -> vec3<f32> {
    let l = dot(x, vec3<f32>(0.2126, 0.7152, 0.0722));
    let ln = l * (1.0 + l / (white * white)) / (1.0 + l);
    return clamp(x * (ln / max(l, 1e-6)), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn apply_tonemap(x: vec3<f32>, mode: u32, white: f32) -> vec3<f32> {
    if (mode == TONEMAP_ACES) {
        return tonemap_aces(x);
    }
    if (mode == TONEMAP_REINHARD) {
        return tonemap_reinhard(x, white);
    }
    return clamp(x, vec3<f32>(0.0), vec3<f32>(1.0));
}

// Fullscreen triangle used by every pass.
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

fn fullscreen_vertex(vi: u32) -> VsOut {
    var out: VsOut;
    let x = f32((vi << 1u) & 2u);
    let y = f32(vi & 2u);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}
