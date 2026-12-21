// One source for every GPU backend: naga translates it to HLSL (D3D11) and SPIR-V (Vulkan) when
// novaui is built (novaui-shaders). Lightweight textureless primitives (quad, glyph, transformed
// glyph) share one ubershader (`fs_uber`) so consecutive primitives merge into a single instanced
// draw, while heavier analytical shadows run in `fs_shadow` to keep `fs_uber`'s register footprint
// small; opaque solid interiors run front-to-back in `fs_opaque` for hardware Early-Z culling.
// The math mirrors software.rs expression by expression. An image effect's module
// (`image::effect`) is this source with the effect appended and its entry point `fs_effect_main`,
// compiled when the app is built.

struct Globals { size: vec2<f32>, origin: vec2<f32> };   // origin: the backdrop region's (fs_backdrop)
@group(0) @binding(0) var<uniform> g: Globals;
@group(0) @binding(1) var atlas: texture_2d<f32>;
@group(0) @binding(2) var tex_a: texture_2d<f32>;
@group(0) @binding(3) var tex_b: texture_2d<f32>;
@group(0) @binding(4) var samp_lin: sampler;
@group(0) @binding(5) var slug_tex: texture_2d<f32>;

struct Inst {
    @location(0) dst: vec4<f32>,   // target-space box to cover (x, y, w, h)
    @location(1) p0: vec4<f32>,    // shape rect; glyph: x, y, uv x, uv y; layer: src.x, src.y, w, opacity
    @location(2) c0: vec4<f32>,    // colour; image: uv; effect: its parameters; layer: dst origin
    @location(3) c1: vec4<f32>,    // border colour
    @location(4) k: vec4<f32>,     // radius, border, sigma, extra (image, effect: opacity; layer: has_fade)
    @location(5) c2: vec4<f32>,    // glyph_xf: lit colour
    @location(6) tag: vec4<f32>,   // x: uber sub-kind, y: NDC depth z in [0, 1], z/w: glyph_xf SDF (+/-radius, pad)
};

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) @interpolate(flat) dst: vec4<f32>,
    @location(1) @interpolate(flat) p0: vec4<f32>,
    @location(2) @interpolate(flat) c0: vec4<f32>,
    @location(3) @interpolate(flat) c1: vec4<f32>,
    @location(4) @interpolate(flat) k: vec4<f32>,
    @location(5) @interpolate(flat) c2: vec4<f32>,
    @location(6) @interpolate(flat) tag: vec4<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32, i: Inst) -> VOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let p = i.dst.xy + corner * i.dst.zw;
    let ndc = vec2<f32>(p.x / g.size.x * 2.0 - 1.0, 1.0 - p.y / g.size.y * 2.0);
    var o: VOut;
    o.pos = vec4<f32>(ndc, i.tag.y, 1.0);
    o.dst = i.dst; o.p0 = i.p0; o.c0 = i.c0; o.c1 = i.c1; o.k = i.k; o.c2 = i.c2; o.tag = i.tag;
    return o;
}

fn premul(c: vec4<f32>, cov: f32) -> vec4<f32> {
    let a = c.a * cov;
    return vec4<f32>(c.rgb * a, a);
}

fn sd_round_box(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r, r);
    let o = max(q, vec2<f32>(0.0, 0.0));
    return sqrt(o.x * o.x + o.y * o.y) + min(max(q.x, q.y), 0.0) - r;
}

fn round_cov(rect: vec4<f32>, radius: f32, p: vec2<f32>) -> f32 {
    let h = rect.zw * 0.5;
    let c = p - (rect.xy + h);
    let r = min(min(radius, h.x), h.y);
    return clamp(0.5 - sd_round_box(c, h, r), 0.0, 1.0);
}

@fragment
fn fs_clear(v: VOut) -> @location(0) vec4<f32> {
    return premul(v.c0, 1.0);
}

@fragment
fn fs_opaque(v: VOut) -> @location(0) vec4<f32> {
    return premul(v.c0, 1.0);
}

// The radius of the corner `c` (from the centre) lies toward, 0 where `square` (k.z: a mask of
// corner bits, 1 top-left, 2 top-right, 4 bottom-right, 8 bottom-left) leaves it square.
fn corner_radius(c: vec2<f32>, r: f32, square: f32) -> f32 {
    let bits = u32(square + 0.5);
    var bit = 1u;
    if (c.x >= 0.0 && c.y < 0.0) { bit = 2u; }
    if (c.x >= 0.0 && c.y >= 0.0) { bit = 4u; }
    if (c.x < 0.0 && c.y >= 0.0) { bit = 8u; }
    return select(r, 0.0, (bits & bit) != 0u);
}

fn fs_quad(v: VOut) -> vec4<f32> {
    let rect = v.p0;
    let h = rect.zw * 0.5;
    let c = v.pos.xy - (rect.xy + h);
    let r = corner_radius(c, min(min(v.k.x, h.x), h.y), v.k.z);
    let d = sd_round_box(c, h, r);
    let cov = clamp(0.5 - d, 0.0, 1.0);
    var col = premul(v.c0, 1.0);
    let border = v.k.y;
    if (border > 0.0) {
        let di = sd_round_box(c, h - vec2<f32>(border, border), max(r - border, 0.0));
        let inside = clamp(0.5 - di, 0.0, 1.0);
        col = col * inside + premul(v.c1, 1.0) * (1.0 - inside);
    }
    return col * cov;
}

// Abramowitz–Stegun style erf used by Evan Wallace's rounded-box shadow.
fn erf_ws(x: f32) -> f32 {
    let s = sign(x);
    let a = abs(x);
    var t = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    t = t * t;
    return s - s / (t * t);
}

fn gaussian(x: f32, sigma: f32) -> f32 {
    return exp(-(x * x) / (2.0 * sigma * sigma)) / (2.5066283 * sigma);
}

fn shadow_x(x: f32, y: f32, sigma: f32, corner: f32, half: vec2<f32>) -> f32 {
    let delta = min(half.y - corner - abs(y), 0.0);
    let curved = half.x - corner + sqrt(max(0.0, corner * corner - delta * delta));
    let k = 0.70710678 / sigma;
    let lo = 0.5 + 0.5 * erf_ws((x - curved) * k);
    let hi = 0.5 + 0.5 * erf_ws((x + curved) * k);
    return hi - lo;
}

// Interleaved Gradient Noise (Jorge Jimenez, SIGGRAPH 2014).
fn noise(p: vec2<i32>) -> f32 {
    let q = vec2<f32>(p & vec2<i32>(1023, 1023));
    return fract(52.9829189 * fract(0.06711056 * q.x + 0.00583715 * q.y));
}

// Triangular-PDF blue-noise dither in [-0.5/255, +0.5/255] from Interleaved Gradient Noise.
fn tri_dither(p: vec2<i32>) -> f32 {
    let u = noise(p);
    let t = select(1.0 - sqrt(max(2.0 - 2.0 * u, 0.0)), sqrt(max(2.0 * u, 0.0)) - 1.0, u < 0.5);
    return t * (0.5 / 255.0);
}

// 4-point Gauss-Legendre quadrature along y (exact through degree 7), normalized to the exact
// analytic Gaussian mass on [start, end].
fn shadow_alpha(rect: vec4<f32>, corner_in: f32, sigma: f32, p_in: vec2<f32>) -> f32 {
    let half = rect.zw * 0.5;
    let corner = min(min(corner_in, half.x), half.y);
    let p = p_in - (rect.xy + half);
    let low = p.y - half.y;
    let high = p.y + half.y;
    let start = clamp(-3.0 * sigma, low, high);
    let end = clamp(3.0 * sigma, low, high);
    let mid = 0.5 * (start + end);
    let half_span = 0.5 * (end - start);
    let y0 = mid - 0.8611363 * half_span;
    let y1 = mid - 0.33998104 * half_span;
    let y2 = mid + 0.33998104 * half_span;
    let y3 = mid + 0.8611363 * half_span;
    let g0 = gaussian(y0, sigma) * 0.34785485;
    let g1 = gaussian(y1, sigma) * 0.65214515;
    let g2 = gaussian(y2, sigma) * 0.65214515;
    let g3 = gaussian(y3, sigma) * 0.34785485;
    let sum_w = half_span * (g0 + g1 + g2 + g3);
    let k = 0.70710678 / sigma;
    let exact_mass = 0.5 * (erf_ws(end * k) - erf_ws(start * k));
    let scale = select(0.0, exact_mass / max(sum_w, 1e-7), sum_w > 1e-7);
    let v0 = shadow_x(p.x, p.y - y0, sigma, corner, half) * g0;
    let v1 = shadow_x(p.x, p.y - y1, sigma, corner, half) * g1;
    let v2 = shadow_x(p.x, p.y - y2, sigma, corner, half) * g2;
    let v3 = shadow_x(p.x, p.y - y3, sigma, corner, half) * g3;
    return (v0 + v1 + v2 + v3) * (half_span * scale);
}

@fragment
fn fs_shadow(v: VOut) -> @location(0) vec4<f32> {
    var a = shadow_alpha(v.p0, v.k.x, v.k.z, v.pos.xy);
    if (v.k.w > 0.5) {
        // The shadow of a translucent plate: nothing under the plate itself.
        a = a * (1.0 - round_cov(v.c1, v.k.x, floor(v.pos.xy) + vec2<f32>(0.5, 0.5)));
    }
    if (a > 0.0 && a < 1.0) {
        a = clamp(a + tri_dither(vec2<i32>(floor(v.pos.xy))), 0.0, 1.0);
    }
    return premul(v.c0, a);
}

// Polarity-aware text contrast: light ink on dark surfaces uses gamma < 1; dark ink on light
// surfaces uses gamma > 1.
fn text_contrast(cov: f32, c: vec3<f32>) -> f32 {
    if (cov <= 0.0 || cov >= 1.0) {
        return cov;
    }
    let luma = clamp(dot(c, vec3<f32>(0.299, 0.587, 0.114)), 0.0, 1.0);
    let gamma = 1.25 - 0.45 * luma;
    return pow(cov, gamma);
}

fn fs_glyph(v: VOut) -> vec4<f32> {
    let t = vec2<i32>(floor(v.pos.xy)) - vec2<i32>(v.p0.xy) + vec2<i32>(v.p0.zw);
    let a = text_contrast(textureLoad(atlas, t, 0).r, v.c0.rgb);
    return premul(v.c0, a);
}

// A glyph's coverage at cell pixel p, zero outside its cell (size) at org in the atlas.
fn glyph_cell(p: vec2<i32>, size: vec2<i32>, org: vec2<i32>) -> f32 {
    if (p.x < 0 || p.y < 0 || p.x >= size.x || p.y >= size.y) {
        return 0.0;
    }
    return textureLoad(atlas, org + p, 0).r;
}

// A glyph through an affine map: the pixel's centre taken back into the glyph (c1, the inverse
// map; p0.xy, where glyph pixel 0 lands), sampled bilinear; lit behind the karaoke edge (k.z,
// soft over k.w glyph pixels), or decoded as an SDF outline (tag.z > 0) / Gaussian glow
// (tag.z <= 0) when tag.w > 0 (pad in texels).
fn fs_glyph_xf(v: VOut) -> vec4<f32> {
    let q = floor(v.pos.xy) + vec2<f32>(0.5, 0.5) - v.p0.xy;
    let l = vec2<f32>(v.c1.x * q.x + v.c1.z * q.y, v.c1.y * q.x + v.c1.w * q.y);
    let size = vec2<i32>(v.k.xy);
    let org = vec2<i32>(v.p0.zw);
    let t = l - vec2<f32>(0.5, 0.5);
    let f = floor(t);
    let w = t - f;
    let i = vec2<i32>(f);
    let a = glyph_cell(i, size, org);
    let b = glyph_cell(i + vec2<i32>(1, 0), size, org);
    let c = glyph_cell(i + vec2<i32>(0, 1), size, org);
    let d = glyph_cell(i + vec2<i32>(1, 1), size, org);
    let u = mix(mix(a, b, w.x), mix(c, d, w.x), w.y);
    if (v.tag.w > 0.0) {
        if (u <= 0.0) {
            return vec4<f32>(0.0, 0.0, 0.0, 0.0);
        }
        let dist = (1.0 - u) * v.tag.w;
        var cov = 0.0;
        if (v.tag.z > 0.0) {
            cov = clamp(v.tag.z + 1.0 - dist, 0.0, 1.0);
        } else {
            let r = max(-v.tag.z, 0.5);
            let s = clamp(dist / r, 0.0, 1.0);
            cov = select(0.0, clamp((exp(-2.5 * s * s) - 0.082085) * 1.089426, 0.0, 1.0), s < 1.0);
        }
        return premul(v.c0, cov);
    }
    let lit = clamp((v.k.z - l.x) / v.k.w, 0.0, 1.0);
    let col = mix(v.c0, v.c2, lit);
    return premul(col, text_contrast(u, col.rgb));
}

// Textureless ubershader: dispatches Quad (0), Glyph (1), and GlyphXf (2) via flat per-instance
// `tag.x` so consecutive primitives merge into one instanced draw while keeping heavy shadows in
// `fs_shadow`.
@fragment
fn fs_uber(v: VOut) -> @location(0) vec4<f32> {
    let kind = u32(v.tag.x + 0.5);
    if (kind == 0u) {
        return fs_quad(v);
    }
    if (kind == 1u) {
        return fs_glyph(v);
    }
    return fs_glyph_xf(v);
}

// ---- Public-domain Slug (Eric Lengyel, JCGT 2017) ---------------------------------------------

fn slug_load(idx: u32) -> vec4<f32> {
    if (idx >= 262144u) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    return textureLoad(slug_tex, vec2<i32>(i32(idx & 1023u), i32(idx >> 10u)), 0);
}

fn slug_root_code(y0: f32, y1: f32, y2: f32) -> u32 {
    let shift = select(0u, 1u, y0 > 0.0) | select(0u, 2u, y1 > 0.0) | select(0u, 4u, y2 > 0.0);
    return (0x2E74u >> (shift * 2u)) & 3u;
}

@fragment
fn fs_slug(v: VOut) -> @location(0) vec4<f32> {
    let q = floor(v.pos.xy) + vec2<f32>(0.5, 0.5) - v.p0.xy;
    let l = vec2<f32>(v.c1.x * q.x + v.c1.z * q.y, v.c1.y * q.x + v.c1.w * q.y);
    let px_u = max(v.p0.z, 1e-6);
    let px_v = max(v.p0.w, 1e-6);
    if (!(l.x >= -1.0 / px_u && l.x <= 1.0 + 1.0 / px_u && l.y >= -1.0 / px_v && l.y <= 1.0 + 1.0 / px_v)) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    if (v.k.x < 0.0) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let base = u32(v.k.x + 0.5);
    let hdr = slug_load(base);
    if (hdr.x < 0.5 || hdr.y < 0.5) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let hb = u32(hdr.x + 0.5);
    let vb = u32(hdr.y + 0.5);
    if (hb == 0u || hb > 8u || vb == 0u || vb > 8u) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }

    var xcov = 0.0;
    var xwgt = 0.0;
    let by = u32(clamp(floor(l.y * f32(hb)), 0.0, f32(hb - 1u)));
    let hband = slug_load(base + 1u + by);
    let hoff = u32(max(hband.x, 0.0) + 0.5);
    let hcnt = u32(max(hband.y, 0.0) + 0.5);
    let x_stop = l.x - 0.5 / px_u;
    for (var i = 0u; i < hcnt; i = i + 1u) {
        let ent = slug_load(hoff + i);
        if (ent.y < x_stop) {
            break;
        }
        let coff = u32(max(ent.x, 0.0) + 0.5);
        let c0 = slug_load(coff);
        let c1 = slug_load(coff + 1u);
        let q0 = c0.xy - l;
        let q1 = c0.zw - l;
        let q2 = c1.xy - l;
        let code = slug_root_code(q0.y, q1.y, q2.y);
        if (code == 0u) {
            continue;
        }
        let a = q0 - 2.0 * q1 + q2;
        let b = q0 - q1;
        let c = q0;
        var t1 = 0.0;
        var t2 = 0.0;
        if (abs(a.y) < 1e-5) {
            if (abs(b.y) > 1e-7) {
                let t = c.y / (2.0 * b.y);
                t1 = t;
                t2 = t;
            }
        } else {
            let d = sqrt(max(b.y * b.y - a.y * c.y, 0.0));
            t1 = (b.y - d) / a.y;
            t2 = (b.y + d) / a.y;
        }
        if ((code & 1u) != 0u) {
            let x1 = (a.x * t1 - 2.0 * b.x) * t1 + c.x;
            xcov = xcov + clamp(x1 * px_u + 0.5, 0.0, 1.0);
            xwgt = max(xwgt, clamp(1.0 - abs(x1) * px_u * 2.0, 0.0, 1.0));
        }
        if ((code & 2u) != 0u) {
            let x2 = (a.x * t2 - 2.0 * b.x) * t2 + c.x;
            xcov = xcov - clamp(x2 * px_u + 0.5, 0.0, 1.0);
            xwgt = max(xwgt, clamp(1.0 - abs(x2) * px_u * 2.0, 0.0, 1.0));
        }
    }

    var ycov = 0.0;
    var ywgt = 0.0;
    let bx = u32(clamp(floor(l.x * f32(vb)), 0.0, f32(vb - 1u)));
    let vband = slug_load(base + 1u + hb + bx);
    let voff = u32(max(vband.x, 0.0) + 0.5);
    let vcnt = u32(max(vband.y, 0.0) + 0.5);
    let y_stop = l.y - 0.5 / px_v;
    for (var j = 0u; j < vcnt; j = j + 1u) {
        let ent = slug_load(voff + j);
        if (ent.y < y_stop) {
            break;
        }
        let coff = u32(max(ent.x, 0.0) + 0.5);
        let c0 = slug_load(coff);
        let c1 = slug_load(coff + 1u);
        let q0 = c0.xy - l;
        let q1 = c0.zw - l;
        let q2 = c1.xy - l;
        let code = slug_root_code(q0.x, q1.x, q2.x);
        if (code == 0u) {
            continue;
        }
        let a = q0 - 2.0 * q1 + q2;
        let b = q0 - q1;
        let c = q0;
        var t1 = 0.0;
        var t2 = 0.0;
        if (abs(a.x) < 1e-5) {
            if (abs(b.x) > 1e-7) {
                let t = c.x / (2.0 * b.x);
                t1 = t;
                t2 = t;
            }
        } else {
            let d = sqrt(max(b.x * b.x - a.x * c.x, 0.0));
            t1 = (b.x - d) / a.x;
            t2 = (b.x + d) / a.x;
        }
        if ((code & 1u) != 0u) {
            let y1 = (a.y * t1 - 2.0 * b.y) * t1 + c.y;
            ycov = ycov - clamp(y1 * px_v + 0.5, 0.0, 1.0);
            ywgt = max(ywgt, clamp(1.0 - abs(y1) * px_v * 2.0, 0.0, 1.0));
        }
        if ((code & 2u) != 0u) {
            let y2 = (a.y * t2 - 2.0 * b.y) * t2 + c.y;
            ycov = ycov + clamp(y2 * px_v + 0.5, 0.0, 1.0);
            ywgt = max(ywgt, clamp(1.0 - abs(y2) * px_v * 2.0, 0.0, 1.0));
        }
    }

    let denom = max(xwgt + ywgt, 1e-4);
    let cov = clamp(max(abs(xcov * xwgt + ycov * ywgt) / denom, min(abs(xcov), abs(ycov))), 0.0, 1.0);
    let lit = clamp((v.k.z - l.x) / max(v.k.w, 1e-6), 0.0, 1.0);
    let col = mix(v.c0, v.c2, lit);
    return premul(col, text_contrast(cov, col.rgb));
}

// Hardware bilinear filtering clamped to the logical subrect [0, size) of `tex`; `t` is in texel
// units (texel centres at +0.5). Half-texel clamping keeps unused bucket padding out of the filter
// footprint.
fn bilinear_in(tex: texture_2d<f32>, t: vec2<f32>, size: vec2<f32>) -> vec4<f32> {
    let phys = vec2<f32>(textureDimensions(tex, 0));
    let clamped = clamp(t, vec2<f32>(0.5, 0.5), max(size - vec2<f32>(0.5, 0.5), vec2<f32>(0.5, 0.5)));
    return textureSampleLevel(tex, samp_lin, clamped / phys, 0.0);
}

// Bilinear filtering with clamp-to-edge; `t` in texel units (texel centres at +0.5).
fn bilinear(tex: texture_2d<f32>, t: vec2<f32>) -> vec4<f32> {
    let phys = vec2<f32>(textureDimensions(tex, 0));
    let clamped = clamp(t, vec2<f32>(0.5, 0.5), max(phys - vec2<f32>(0.5, 0.5), vec2<f32>(0.5, 0.5)));
    return textureSampleLevel(tex, samp_lin, clamped / phys, 0.0);
}

@fragment
fn fs_image(v: VOut) -> @location(0) vec4<f32> {
    let rect = v.p0;
    let p = floor(v.pos.xy) + vec2<f32>(0.5, 0.5);
    let t = (p - rect.xy) / rect.zw;
    let uv = v.c0.xy + t * (v.c0.zw - v.c0.xy);
    let c = textureSampleLevel(tex_a, samp_lin, uv, 0.0);
    return c * (round_cov(rect, v.k.x, p) * v.k.w);
}

// ---- the acrylic material (Prim::Backdrop) ----------------------------------------------------
// Dual-Kawase blur (Bjorge, "Bandwidth-efficient rendering", SIGGRAPH 2015): each pass reads the
// level above it bilinearly; p0.xy = the source level's logical size (its texture may be larger).

// 13-tap anti-flicker downsample (Jorge Jimenez, SIGGRAPH 2014): five overlapping bilinear quads
// summing to 1 (4 centre, 4*4 inner diagonals, 4*2 cardinals, 4*1 outer corners, over 32).
@fragment
fn fs_down(v: VOut) -> @location(0) vec4<f32> {
    let size = v.p0.xy;
    let s = (floor(v.pos.xy) + vec2<f32>(0.5, 0.5)) * 2.0;
    let c0 = bilinear_in(tex_a, s, size);
    let inner = bilinear_in(tex_a, s + vec2<f32>(-1.0, -1.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(1.0, -1.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(-1.0, 1.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(1.0, 1.0), size);
    let card = bilinear_in(tex_a, s + vec2<f32>(-2.0, 0.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(2.0, 0.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(0.0, -2.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(0.0, 2.0), size);
    let outer = bilinear_in(tex_a, s + vec2<f32>(-2.0, -2.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(2.0, -2.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(-2.0, 2.0), size)
        + bilinear_in(tex_a, s + vec2<f32>(2.0, 2.0), size);
    return (c0 * 4.0 + inner * 4.0 + card * 2.0 + outer) * (1.0 / 32.0);
}

@fragment
fn fs_up(v: VOut) -> @location(0) vec4<f32> {
    let size = v.p0.xy;
    let s = (floor(v.pos.xy) + vec2<f32>(0.5, 0.5)) * 0.5;
    var c = bilinear_in(tex_a, s + vec2<f32>(-2.0, 0.0), size);
    c = c + bilinear_in(tex_a, s + vec2<f32>(-1.0, 1.0), size) * 2.0;
    c = c + bilinear_in(tex_a, s + vec2<f32>(0.0, 2.0), size);
    c = c + bilinear_in(tex_a, s + vec2<f32>(1.0, 1.0), size) * 2.0;
    c = c + bilinear_in(tex_a, s + vec2<f32>(2.0, 0.0), size);
    c = c + bilinear_in(tex_a, s + vec2<f32>(1.0, -1.0), size) * 2.0;
    c = c + bilinear_in(tex_a, s + vec2<f32>(0.0, -2.0), size);
    c = c + bilinear_in(tex_a, s + vec2<f32>(-1.0, -1.0), size) * 2.0;
    return c / 12.0;
}

// The material (WinUI acrylic, in gamma space as Windows composes it): the blurred backdrop, its
// luminance pulled toward the luminosity colour, the tint over it, 2 % IGN noise + triangular-PDF
// dithering over that (k.y, the blur's passes: a flat material, none, has no noise or dithering).
@fragment
fn fs_backdrop(v: VOut) -> @location(0) vec4<f32> {
    let ip = vec2<i32>(floor(v.pos.xy));
    let b = textureLoad(tex_a, ip - vec2<i32>(g.origin), 0);
    // An HDR image under the material shows through at SDR white at most (an HDR canvas holds
    // values above 1 only there; SDR ones never reach it).
    var c = min(b.rgb, vec3<f32>(1.0));
    let luma = vec3<f32>(0.299, 0.587, 0.114);
    let lb = dot(c, luma);
    let ll = dot(v.c1.rgb, luma);
    let lum = clamp(c + vec3<f32>(ll - lb), vec3<f32>(0.0), vec3<f32>(1.0));
    c = mix(c, lum, v.c1.a);
    c = mix(c, v.c0.rgb, v.c0.a);
    if (v.k.y > 0.5) {
        c = mix(c, vec3<f32>(noise(ip)), 0.02);
        c = clamp(c + vec3<f32>(tri_dither(ip)), vec3<f32>(0.0), vec3<f32>(1.0));
    }
    let cov = round_cov(v.p0, v.k.x, floor(v.pos.xy) + vec2<f32>(0.5, 0.5)) * v.k.w;
    return vec4<f32>(c * cov, cov);
}

// HDR output (D3D11, scRGB): the canvas holds sRGB-encoded colour as on SDR (an HDR image's
// above 1.0); the swap chain takes linear light where 1.0 is 80 nits. Each pixel is decoded with
// sRGB's curve, carried on past 1.0, and scaled by c0.x (the SDR white over 80 nits): SDR content
// shows as Windows shows an SDR window. Opaque: the window is.
// Perceptually weighted degree-5 Remez minimax polynomial for the sRGB EOTF on [0.04045, 1.0]
// (max perceptual error 0.012/255, max linear error 1.1e-4, zero SFU ops on SDR content);
// extended HDR values (a > 1.0) keep the exact curve.
fn srgb_linear(c: f32) -> f32 {
    let a = abs(c);
    var l: f32;
    if (a <= 1.0) {
        let p = ((((0.087282084 * a - 0.30737686) * a + 0.66716003) * a + 0.51938218) * a + 0.032746054) * a + 0.00091689144;
        l = select(p, a * (1.0 / 12.92), a <= 0.04045);
    } else {
        l = pow((a + 0.055) / 1.055, 2.4);
    }
    return sign(c) * l;
}

@fragment
fn fs_present(v: VOut) -> @location(0) vec4<f32> {
    let c = textureLoad(tex_a, vec2<i32>(floor(v.pos.xy)), 0);
    let l = vec3<f32>(srgb_linear(c.r), srgb_linear(c.g), srgb_linear(c.b));
    return vec4<f32>(l * v.c0.x, 1.0);
}

fn load_or_zero(tex: texture_2d<f32>, p: vec2<i32>) -> vec4<f32> {
    let d = vec2<i32>(textureDimensions(tex, 0));
    if (p.x < 0 || p.y < 0 || p.x >= d.x || p.y >= d.y) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    return textureLoad(tex, p, 0);
}

@fragment
fn fs_layer(v: VOut) -> @location(0) vec4<f32> {
    // c0.xy = unclipped layer destination origin.
    let p = vec2<i32>(floor(v.pos.xy)) - vec2<i32>(v.c0.xy) + vec2<i32>(v.p0.xy);
    var c = load_or_zero(tex_a, p);
    if (v.k.w > 0.5) {
        c = c * (1.0 - v.p0.z) + load_or_zero(tex_b, p) * v.p0.z;
    }
    return c * v.p0.w;
}
