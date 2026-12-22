//! Primitive → instance encoding shared by GPU backends. Lightweight textureless primitives
//! (quads, glyphs, and affine glyphs) share one ubershader (`K_UBER`) so consecutive draws merge
//! into a single instanced call while analytical shadows use `K_SHADOW` to keep `fs_uber`'s
//! register footprint small; opaque solid interiors run front-to-back (`K_OPAQUE`) with a
//! painter's-order Z-buffer for hardware Early-Z culling when occlusion justifies the depth pass.

use crate::geom::*;
use crate::render::primitive::*;

/// The renderer's shader (novaui-shaders' `prims.wgsl`) as HLSL, compiled when novaui was built.
#[cfg(windows)]
pub const HLSL: &str = include_str!(concat!(env!("OUT_DIR"), "/prims.hlsl"));

#[cfg(not(windows))]
mod spirv {
    include!(concat!(env!("OUT_DIR"), "/prims_spirv.rs"));
}

/// The renderer's SPIR-V module of `entry` (one per entry point), compiled when novaui was built.
#[cfg(not(windows))]
pub fn spirv(entry: &str) -> Option<&'static [u8]> {
    spirv::SPIRV.iter().find(|(e, _)| *e == entry).map(|(_, b)| *b)
}

pub const K_UBER: u8 = 0;
pub const K_OPAQUE: u8 = 1;
pub const K_SHADOW: u8 = 2;
pub const K_LAYER: u8 = 3;
pub const K_IMAGE: u8 = 4;
pub const K_CLEAR: u8 = 5;
pub const K_BACKDROP: u8 = 6;
pub const K_DOWN: u8 = 7;
pub const K_UP: u8 = 8;
pub const K_SLUG: u8 = 9;
/// The first registered image effect (`image::effect`); effect `k` is `K_EFFECT + k`.
pub const K_EFFECT: u8 = 10;
/// The built-in fragment entry points, by kind.
pub const FS: [&str; 10] = [
    "fs_uber",
    "fs_opaque",
    "fs_shadow",
    "fs_layer",
    "fs_image",
    "fs_clear",
    "fs_backdrop",
    "fs_down",
    "fs_up",
    "fs_slug",
];

const UBER_QUAD: f32 = 0.0;
const UBER_GLYPH: f32 = 1.0;
const UBER_GLYPH_XF: f32 = 2.0;
const UBER_OPAQUE_QUAD: f32 = 3.0;

/// Minimum non-empty draws in a segment before enabling the painter's-order depth pass.
const MIN_DEPTH_DRAWS: usize = 8;
/// Maximum non-empty draws in a depth-enabled segment so every draw maps to a distinct
/// `D16_UNORM` depth slot (65,535 levels, leaving margin below 1.0 and above 0.0).
const MAX_DEPTH_DRAWS: usize = 60_000;
/// Minimum inscribed opaque area (px²) for splitting a rounded quad into an opaque interior plus
/// translucent corners.
const MIN_OPAQUE_INNER_AREA: u64 = 256;
/// Minimum damage/occlusion area (px²) before paying a full-target depth clear and Early-Z pass.
const MIN_DEPTH_OCCLUDED_AREA: u64 = 16_384;

/// The fragment entry point of an image effect's module (novaui-shaders' `EFFECT_ENTRY`).
pub const EFFECT_ENTRY: &str = "fs_effect_main";

/// Whether a batch can be drawn: every texture it names is there (`have`). A batch missing
/// one (a layer not allocated yet or any more, an image still being made) is left out whole,
/// on every backend.
pub fn drawable(tex: (Tex, Tex), have: impl Fn(Tex) -> bool) -> bool {
    [tex.0, tex.1].into_iter().all(|t| t == Tex::None || have(t))
}

/// Whether draws of `kind` blend over what is drawn (premultiplied source-over); clears, opaque
/// solid interiors, and blur passes replace it.
pub fn blends(kind: u8) -> bool {
    !matches!(kind, K_CLEAR | K_OPAQUE | K_DOWN | K_UP)
}

/// Render targets grow in 256-px steps and are reused within a step: a window resize or a layer
/// that changes size by a few pixels per frame does not create (and leave for deferred
/// destruction) a texture per frame.
pub fn bucket(v: i32) -> i32 {
    ((v.max(1) + 255) / 256) * 256
}

/// Whether a target of `have` (width, height) is reused for `w`×`h`: it fits and is not more
/// than twice too large on an axis.
pub fn fits(have: (i32, i32), w: i32, h: i32) -> bool {
    w <= have.0 && h <= have.1 && bucket(w) * 2 > have.0 && bucket(h) * 2 > have.1
}

/// A `Prim::Backdrop`'s instance read back (as `encode` writes it): its plate, its Kawase levels
/// and the margin they read.
pub fn backdrop_of(i: &Inst) -> (Rect, u8, i32) {
    let rect = Rect::new(i.p0[0] as i32, i.p0[1] as i32, i.p0[2] as i32, i.p0[3] as i32);
    (rect, i.k[1] as u8, i.k[2] as i32)
}

/// One blur pass's instance: a full-level quad of level `to` reading level `from` (`sizes` from
/// `kawase_sizes`).
pub fn kawase_pass(sizes: &[(i32, i32)], from: usize, to: usize) -> Inst {
    let (fw, fh) = sizes[from];
    let (w, h) = sizes[to];
    Inst { dst: [0.0, 0.0, w as f32, h as f32], p0: [fw as f32, fh as f32, 0.0, 0.0], ..Default::default() }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Inst {
    pub dst: [f32; 4],
    pub p0: [f32; 4],
    pub c0: [f32; 4],
    pub c1: [f32; 4],
    pub k: [f32; 4],
    pub c2: [f32; 4],
    pub meta: [f32; 4],
}

/// Vec4 attributes per instance (`Inst`).
pub const INST_ATTRS: u32 = 7;

pub const INST_SIZE: usize = std::mem::size_of::<Inst>();

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tex {
    None,
    Layer(u32),
    Image(u32),
    /// An image's HDR rendition where the backend shows HDR, else the image (`Prim::Image`).
    ImageHdr(u32),
}

/// Depth-buffer mode for a batch.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DepthMode {
    /// Depth test and write disabled.
    Off,
    /// Depth test (`LESS`) and depth write enabled (front-to-back opaque interiors).
    Write,
    /// Depth test (`LESS`) enabled, depth write disabled (back-to-front translucent pass).
    Test,
}

pub struct Batch {
    pub kind: u8,
    pub first: u32,
    pub count: u32,
    pub tex: (Tex, Tex),
    pub depth: DepthMode,
    pub clear_depth: bool,
}

fn r4(r: Rect) -> [f32; 4] {
    r.to_f()
}

/// Maps draw index `idx` (`1..=m`, `m <= MAX_DEPTH_DRAWS`) to a strictly decreasing NDC depth in
/// `(0.0, 1.0)` snapped to exact `D16_UNORM` steps so adjacent draws never alias on 16-bit depth.
#[inline]
fn depth_z(idx: usize, m: usize) -> f32 {
    let slot = ((m - idx + 1) as u64 * 65_534) / (m as u64 + 1);
    slot as f32 / 65_535.0
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OpaqueCover {
    None,
    Full,
    Inner(Rect),
}

/// Strictly opaque solid interior of a borderless `Quad` within its clipped cover `b`.
/// Every pixel in the returned rectangle is guaranteed to have SDF coverage `1.0` and alpha `1.0`.
fn opaque_cover(rect: Rect, radius: f32, square: u8, fill: Color, border: f32, b: Rect) -> OpaqueCover {
    if !(fill[3] >= 1.0 && border <= 0.0 && radius >= 0.0) || rect.is_empty() {
        return OpaqueCover::None;
    }
    let r = radius.min(rect.w as f32 * 0.5).min(rect.h as f32 * 0.5);
    let cr = r.ceil() as i32;
    if cr <= 0 || (square & corner::ALL) == corner::ALL {
        return OpaqueCover::Full;
    }
    let in_l = if (square & corner::LEFT) == corner::LEFT { 0 } else { cr };
    let in_r = if (square & corner::RIGHT) == corner::RIGHT { 0 } else { cr };
    let in_t = if (square & corner::TOP) == corner::TOP { 0 } else { cr };
    let in_b = if (square & corner::BOTTOM) == corner::BOTTOM { 0 } else { cr };
    let iv = if rect.h > in_t.saturating_add(in_b) {
        Rect::new(rect.x, rect.y + in_t, rect.w, rect.h - in_t - in_b).intersect(&b)
    } else {
        Rect::EMPTY
    };
    let ih = if rect.w > in_l.saturating_add(in_r) {
        Rect::new(rect.x + in_l, rect.y, rect.w - in_l - in_r, rect.h).intersect(&b)
    } else {
        Rect::EMPTY
    };
    let inner = if iv.area() >= ih.area() { iv } else { ih };
    if inner == b {
        OpaqueCover::Full
    } else if inner.area() >= MIN_OPAQUE_INNER_AREA {
        OpaqueCover::Inner(inner)
    } else {
        OpaqueCover::None
    }
}

fn push_batch(
    kind: u8,
    tex: (Tex, Tex),
    depth: DepthMode,
    clear_depth: bool,
    i: Inst,
    out: &mut Vec<Inst>,
    batches: &mut Vec<Batch>,
) {
    match batches.last_mut() {
        Some(b) if !clear_depth && b.kind == kind && b.tex == tex && b.depth == depth => b.count += 1,
        _ => batches.push(Batch { kind, first: out.len() as u32, count: 1, tex, depth, clear_depth }),
    }
    out.push(i);
}

use std::cell::RefCell;

struct TransDraw {
    kind: u8,
    tex: (Tex, Tex),
    idx: usize,
    is_full_opaque: bool,
    inst: Inst,
}

struct EncodeScratch {
    opaque: Vec<(usize, Inst)>,
    trans: Vec<TransDraw>,
}

impl EncodeScratch {
    const fn new() -> Self {
        Self { opaque: Vec::new(), trans: Vec::new() }
    }

    fn clear(&mut self) {
        self.opaque.clear();
        self.trans.clear();
    }
}

thread_local! {
    static ENCODE_SCRATCH: RefCell<EncodeScratch> = const { RefCell::new(EncodeScratch::new()) };
}

fn encode_prim(prim: Prim, b: Rect, z: f32) -> Option<(u8, (Tex, Tex), Inst)> {
    let none = (Tex::None, Tex::None);
    let (kind, tex, i) = match prim {
        Prim::Quad { rect, radius, square, fill, border, border_color } => (
            K_UBER,
            none,
            Inst {
                dst: r4(b),
                p0: r4(rect),
                c0: fill,
                c1: border_color,
                k: [radius, border, f32::from(square), 0.0],
                meta: [UBER_QUAD, z, 0.0, 0.0],
                ..Default::default()
            },
        ),
        Prim::Shadow { rect, radius, sigma, color, cut } => (
            K_SHADOW,
            none,
            Inst {
                dst: r4(b),
                p0: r4(rect),
                c0: color,
                c1: cut.map_or([0.0; 4], r4),
                k: [radius, 0.0, shadow_sigma(sigma), if cut.is_some() { 1.0 } else { 0.0 }],
                meta: [0.0, z, 0.0, 0.0],
                ..Default::default()
            },
        ),
        Prim::Backdrop { .. } => return None,
        Prim::Glyph { x, y, uv, color } => (
            K_UBER,
            none,
            Inst {
                dst: r4(b),
                p0: [x as f32, y as f32, uv.x as f32, uv.y as f32],
                c0: color,
                meta: [UBER_GLYPH, z, 0.0, 0.0],
                ..Default::default()
            },
        ),
        Prim::GlyphXf { o, m: mat, uv, color, lit, sweep, mode } => {
            let (inv, edge, soft) = glyph_xf_params(mat, uv, sweep)?;
            let (tz, tw) = match mode {
                GlyphMode::Coverage => (0.0, 0.0),
                GlyphMode::Outline { radius, pad } => (radius.max(0.0), pad.max(1.0)),
                GlyphMode::Glow { radius, pad } => (-radius.max(0.0), pad.max(1.0)),
            };
            (
                K_UBER,
                none,
                Inst {
                    dst: r4(b),
                    p0: [o[0], o[1], uv.x as f32, uv.y as f32],
                    c0: color,
                    c1: inv,
                    k: [uv.w as f32, uv.h as f32, edge, soft],
                    c2: lit,
                    meta: [UBER_GLYPH_XF, z, tz, tw],
                },
            )
        }
        Prim::Slug { o, m: mat, header, color, lit, sweep } => {
            let (inv, px_per_u, px_per_v, edge, soft) = slug_params(mat, sweep, color, lit)?;
            (
                K_SLUG,
                none,
                Inst {
                    dst: r4(b),
                    p0: [o[0], o[1], px_per_u, px_per_v],
                    c0: color,
                    c1: inv,
                    k: [header as f32, 0.0, edge, soft],
                    c2: lit,
                    meta: [0.0, z, 0.0, 0.0],
                },
            )
        }
        Prim::Image { rect, image, uv, radius, opacity, hdr } => (
            K_IMAGE,
            (if hdr { Tex::ImageHdr(image) } else { Tex::Image(image) }, Tex::None),
            Inst {
                dst: r4(b),
                p0: r4(rect),
                c0: uv,
                k: [radius, 0.0, 0.0, opacity],
                meta: [0.0, z, 0.0, 0.0],
                ..Default::default()
            },
        ),
        Prim::Effect { rect, image, effect, params, opacity } => (
            K_EFFECT + effect,
            (Tex::Image(image), Tex::None),
            Inst {
                dst: r4(b),
                p0: r4(rect),
                c0: params,
                k: [0.0, 0.0, 0.0, opacity],
                meta: [0.0, z, 0.0, 0.0],
                ..Default::default()
            },
        ),
        Prim::Layer { dst: dd, layer, src, opacity, fade } => {
            let w = fade.map_or(0.0, |f| f.1);
            (
                K_LAYER,
                (Tex::Layer(layer), fade.map_or(Tex::None, |f| Tex::Layer(f.0))),
                Inst {
                    dst: r4(b),
                    p0: [src.0 as f32, src.1 as f32, w, opacity],
                    c0: [dd.x as f32, dd.y as f32, 0.0, 0.0],
                    k: [0.0, 0.0, 0.0, if fade.is_some() { 1.0 } else { 0.0 }],
                    meta: [0.0, z, 0.0, 0.0],
                    ..Default::default()
                },
            )
        }
    };
    Some((kind, tex, i))
}

fn encode_segment(
    clip: Rect,
    off: (i32, i32),
    seg: &[Draw],
    allow_depth: bool,
    out: &mut Vec<Inst>,
    batches: &mut Vec<Batch>,
) {
    let none = (Tex::None, Tex::None);
    let clip_area = clip.area();
    let can_depth = allow_depth && seg.len() >= MIN_DEPTH_DRAWS && clip_area >= MIN_DEPTH_OCCLUDED_AREA;
    if !can_depth {
        for d in seg {
            if matches!(d.prim, Prim::Backdrop { .. }) {
                continue;
            }
            let b = d.cover(clip, off);
            if b.is_empty() {
                continue;
            }
            if let Some((kind, tex, inst)) = encode_prim(d.prim.translated(off.0, off.1), b, 0.0) {
                push_batch(kind, tex, DepthMode::Off, false, inst, out, batches);
            }
        }
        return;
    }

    // Single pass over `seg`: compute `cover`, `translated`, `opaque_cover`, and the occlusion
    // heuristic once per draw, routing opaque interiors and translucent draws into dual scratch
    // buffers. Depth values are stamped once the visible draw count `m` is known.
    let need_occluded = (clip_area / 4).max(MIN_DEPTH_OCCLUDED_AREA);
    let need_prior = clip_area / 2;
    let mut prior_box = Rect::EMPTY;
    let mut prior_area = 0u64;
    let mut occluded_area = 0u64;
    let mut m = 0usize;

    ENCODE_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        scratch.clear();
        for d in seg {
            if matches!(d.prim, Prim::Backdrop { .. }) {
                continue;
            }
            let b = d.cover(clip, off);
            if b.is_empty() {
                continue;
            }
            m += 1;
            let shifted = d.prim.translated(off.0, off.1);
            let mut is_full_opaque = false;
            if let Prim::Quad { rect, radius, square, fill, border, .. } = shifted {
                match opaque_cover(rect, radius, square, fill, border, b) {
                    OpaqueCover::None => {}
                    OpaqueCover::Full => {
                        is_full_opaque = true;
                        if b.area() >= 1024 && !prior_box.is_empty() {
                            occluded_area = occluded_area.saturating_add(b.intersect(&prior_box).area());
                        }
                        scratch.opaque.push((
                            m,
                            Inst {
                                dst: r4(b),
                                c0: fill,
                                meta: [UBER_OPAQUE_QUAD, 0.0, 0.0, 0.0],
                                ..Default::default()
                            },
                        ));
                    }
                    OpaqueCover::Inner(inner) => {
                        if inner.area() >= 1024 && !prior_box.is_empty() {
                            occluded_area = occluded_area.saturating_add(inner.intersect(&prior_box).area());
                        }
                        scratch.opaque.push((
                            m,
                            Inst {
                                dst: r4(inner),
                                c0: fill,
                                meta: [UBER_OPAQUE_QUAD, 0.0, 0.0, 0.0],
                                ..Default::default()
                            },
                        ));
                    }
                }
            }
            prior_box = if prior_box.is_empty() { b } else { prior_box.union(&b) };
            prior_area = prior_area.saturating_add(b.area());

            if let Some((kind, tex, inst)) = encode_prim(shifted, b, 0.0) {
                scratch.trans.push(TransDraw { kind, tex, idx: m, is_full_opaque, inst });
            }
        }

        let use_depth = (MIN_DEPTH_DRAWS..=MAX_DEPTH_DRAWS).contains(&m)
            && occluded_area >= need_occluded
            && prior_area >= need_prior;
        if use_depth {
            if !scratch.opaque.is_empty() {
                let opaque_first = out.len();
                for &(idx, mut inst) in scratch.opaque.iter().rev() {
                    inst.meta[1] = depth_z(idx, m);
                    out.push(inst);
                }
                batches.push(Batch {
                    kind: K_OPAQUE,
                    first: opaque_first as u32,
                    count: scratch.opaque.len() as u32,
                    tex: none,
                    depth: DepthMode::Write,
                    clear_depth: true,
                });
            }
            for &TransDraw { kind, tex, idx, is_full_opaque, mut inst } in &scratch.trans {
                if is_full_opaque {
                    continue;
                }
                inst.meta[1] = depth_z(idx, m);
                push_batch(kind, tex, DepthMode::Test, false, inst, out, batches);
            }
        } else {
            for &TransDraw { kind, tex, inst, .. } in &scratch.trans {
                push_batch(kind, tex, DepthMode::Off, false, inst, out, batches);
            }
        }
    });
}

/// Encodes a clear of `clip` + `draws` (offset applied, boxes clipped) into instances and batches.
/// Splits `draws` at visible `Prim::Backdrop` boundaries; when `allow_depth` is true, segments
/// with opaque depth-writers and `8..=60_000` draws emit a front-to-back `K_OPAQUE` pass followed
/// by a depth-tested back-to-front translucent pass.
pub fn encode(
    clear: Color,
    clip: Rect,
    off: (i32, i32),
    draws: &[Draw],
    allow_depth: bool,
    out: &mut Vec<Inst>,
    batches: &mut Vec<Batch>,
) {
    out.clear();
    batches.clear();
    let none = (Tex::None, Tex::None);
    batches.push(Batch { kind: K_CLEAR, first: 0, count: 1, tex: none, depth: DepthMode::Off, clear_depth: false });
    out.push(Inst { dst: r4(clip), c0: clear, meta: [0.0, 1.0, 0.0, 0.0], ..Default::default() });

    let mut seg_start = 0;
    while seg_start < draws.len() {
        let mut seg_end = seg_start;
        let mut backdrop: Option<(Rect, Prim)> = None;
        while seg_end < draws.len() {
            if matches!(draws[seg_end].prim, Prim::Backdrop { .. }) {
                let b = draws[seg_end].cover(clip, off);
                if !b.is_empty() {
                    backdrop = Some((b, draws[seg_end].prim.translated(off.0, off.1)));
                    break;
                }
            }
            seg_end += 1;
        }
        if seg_start < seg_end {
            encode_segment(clip, off, &draws[seg_start..seg_end], allow_depth, out, batches);
        }
        if let Some((b, Prim::Backdrop { rect, radius, levels, extent, tint, lum, opacity })) = backdrop {
            batches.push(Batch {
                kind: K_BACKDROP,
                first: out.len() as u32,
                count: 1,
                tex: none,
                depth: DepthMode::Off,
                clear_depth: false,
            });
            out.push(Inst {
                dst: r4(b),
                p0: r4(rect),
                c0: tint,
                c1: lum,
                k: [radius, levels as f32, extent as f32, opacity],
                ..Default::default()
            });
            seg_start = seg_end + 1;
        } else {
            break;
        }
    }
}

/// A `Prim::GlyphXf`'s inverse map (target to glyph pixel), its karaoke edge in glyph pixels
/// and the edge's softness (`text::glyph_swept`: before the band lit, past it unlit); none when the
/// map is degenerate. Shared by the GPU encoding and the software renderer.
pub fn glyph_xf_params(m: [f32; 4], uv: Rect, sweep: f32) -> Option<([f32; 4], f32, f32)> {
    let det = m[0] * m[3] - m[2] * m[1];
    if det.abs() < 1e-6 {
        return None;
    }
    let inv = [m[3] / det, -m[1] / det, -m[2] / det, m[0] / det];
    let w = uv.w as f32;
    let soft = (w * crate::text::SWEEP_SOFT).max(2.0);
    let edge = if sweep <= 0.0 {
        -1.0e4
    } else if sweep >= 1.0 {
        1.0e4
    } else {
        sweep * (w + soft)
    };
    Some((inv, edge, soft))
}

/// A `Prim::Slug`'s inverse map (target to normalized `[0, 1]^2` ink-box coordinates),
/// screen-pixel Jacobian scales `(px_per_u, px_per_v)`, and karaoke `(edge, soft)` in normalized
/// `u` units; `None` when the affine matrix is singular or non-finite. Shared by GPU batch
/// encoding and the software renderer.
pub fn slug_params(m: [f32; 4], sweep: f32, color: Color, lit: Color) -> Option<([f32; 4], f32, f32, f32, f32)> {
    let det = m[0] * m[3] - m[2] * m[1];
    if !det.is_finite() || det.abs() < 1e-6 {
        return None;
    }
    let inv = [m[3] / det, -m[1] / det, -m[2] / det, m[0] / det];
    if !inv.iter().all(|v| v.is_finite()) {
        return None;
    }
    let px_per_u = 1.0 / inv[0].hypot(inv[2]).max(1e-6);
    let px_per_v = 1.0 / inv[1].hypot(inv[3]).max(1e-6);
    let (edge, soft) = if !sweep.is_finite() || sweep <= 0.0 || lit == color {
        (-1.0, 1.0)
    } else if sweep >= 1.0 {
        (2.0, 1.0)
    } else {
        let soft = crate::text::SWEEP_SOFT.max(2.0 / px_per_u.max(1.0));
        (sweep * (1.0 + soft), soft)
    };
    Some((inv, px_per_u, px_per_v, edge, soft))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad_draw(rect: Rect, radius: f32, fill: Color) -> Draw {
        Draw {
            prim: Prim::Quad { rect, radius, square: 0, fill, border: 0.0, border_color: TRANSPARENT },
            clip: Rect::HUGE,
        }
    }

    #[test]
    fn depth_z_strictly_decreasing_and_distinct_in_d16() {
        for m in [MIN_DEPTH_DRAWS, 100, MAX_DEPTH_DRAWS] {
            let mut prev = 65_535u32;
            for idx in 1..=m {
                let z = depth_z(idx, m);
                assert!(z > 0.0 && z < 1.0, "m={m} idx={idx} z={z}");
                let q = (z * 65_535.0).round() as u32;
                assert!(q < prev, "m={m} idx={idx} q={q} prev={prev}");
                prev = q;
            }
            assert!(prev >= 1);
        }
    }

    #[test]
    fn opaque_cover_handles_square_rounded_pills_and_degenerate() {
        let opaque = rgb(10, 20, 30);
        let semi = rgba(10, 20, 30, 0.5);
        let r = Rect::new(0, 0, 200, 100);
        assert_eq!(opaque_cover(r, 0.0, 0, opaque, 0.0, r), OpaqueCover::Full);
        assert_eq!(opaque_cover(r, 12.0, corner::ALL, opaque, 0.0, r), OpaqueCover::Full);
        assert_eq!(opaque_cover(r, 12.0, 0, semi, 0.0, r), OpaqueCover::None);
        assert_eq!(opaque_cover(r, 12.0, 0, opaque, 1.0, r), OpaqueCover::None);
        assert_eq!(opaque_cover(r, f32::NAN, 0, opaque, 0.0, r), OpaqueCover::None);
        assert_eq!(opaque_cover(r, -4.0, 0, opaque, 0.0, r), OpaqueCover::None);
        // Clipped strictly to the middle band of a rounded quad -> Full.
        let mid = Rect::new(0, 20, 200, 60);
        assert_eq!(opaque_cover(r, 12.0, 0, opaque, 0.0, mid), OpaqueCover::Full);
        // Horizontal pill button (`h == 2*r`): vertical strip is empty, horizontal strip succeeds.
        let pill = Rect::new(0, 0, 200, 32);
        assert_eq!(opaque_cover(pill, 16.0, 0, opaque, 0.0, pill), OpaqueCover::Inner(Rect::new(16, 0, 168, 32)));
        // Every corner bitmask produces an interior strictly inside `r`.
        for mask in 0..=corner::ALL {
            match opaque_cover(r, 12.0, mask, opaque, 0.0, r) {
                OpaqueCover::Full => assert_eq!(mask, corner::ALL),
                OpaqueCover::Inner(inner) => {
                    assert_eq!(inner.intersect(&r), inner);
                    assert!(inner.area() >= MIN_OPAQUE_INNER_AREA);
                }
                OpaqueCover::None => panic!("expected opaque interior for mask {mask}"),
            }
        }
    }

    #[test]
    fn uber_merges_textureless_primitives_on_small_frames() {
        let clip = Rect::new(0, 0, 400, 300);
        let draws = [
            quad_draw(Rect::new(10, 10, 100, 50), 8.0, rgb(40, 40, 40)),
            Draw {
                prim: Prim::Shadow {
                    rect: Rect::new(10, 10, 100, 50),
                    radius: 8.0,
                    sigma: 4.0,
                    color: rgba(0, 0, 0, 0.4),
                    cut: None,
                },
                clip: Rect::HUGE,
            },
            Draw {
                prim: Prim::Glyph { x: 20, y: 20, uv: Rect::new(0, 0, 12, 16), color: rgb(255, 255, 255) },
                clip: Rect::HUGE,
            },
            Draw {
                prim: Prim::GlyphXf {
                    o: [40.0, 20.0],
                    m: [1.0, 0.0, 0.0, 1.0],
                    uv: Rect::new(0, 0, 12, 16),
                    color: rgb(255, 255, 255),
                    lit: rgb(255, 200, 0),
                    sweep: 0.5,
                    mode: GlyphMode::Coverage,
                },
                clip: Rect::HUGE,
            },
        ];
        let (mut insts, mut batches) = (Vec::new(), Vec::new());
        encode(rgb(0, 0, 0), clip, (0, 0), &draws, true, &mut insts, &mut batches);
        assert_eq!(batches.len(), 4);
        assert_eq!(batches[0].kind, K_CLEAR);
        assert_eq!(batches[1].kind, K_UBER);
        assert_eq!(batches[1].count, 1);
        assert_eq!(batches[2].kind, K_SHADOW);
        assert_eq!(batches[2].count, 1);
        assert_eq!(batches[3].kind, K_UBER);
        assert_eq!(batches[3].count, 2);
        assert_eq!(batches[3].depth, DepthMode::Off);
        assert!(!batches[3].clear_depth);
    }

    #[test]
    fn depth_segment_orders_opaque_front_to_back_and_skips_full_quads() {
        let clip = Rect::new(0, 0, 400, 300);
        let mut draws = Vec::new();
        // 4 full opaque square quads + 4 rounded opaque quads + 2 glyphs = 10 draws (>= 8).
        for i in 0..4 {
            draws.push(quad_draw(Rect::new(i * 10, i * 10, 100, 100), 0.0, rgb(50, 50, 50)));
        }
        for i in 0..4 {
            draws.push(quad_draw(Rect::new(i * 10, i * 10, 120, 120), 10.0, rgb(80, 80, 80)));
        }
        for i in 0..2 {
            draws.push(Draw {
                prim: Prim::Glyph { x: 20 + i * 10, y: 20, uv: Rect::new(0, 0, 10, 14), color: rgb(255, 255, 255) },
                clip: Rect::HUGE,
            });
        }
        let (mut insts, mut batches) = (Vec::new(), Vec::new());
        encode(rgb(0, 0, 0), clip, (0, 0), &draws, true, &mut insts, &mut batches);
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].kind, K_CLEAR);
        assert_eq!(batches[1].kind, K_OPAQUE);
        assert_eq!(batches[1].count, 8);
        assert_eq!(batches[1].depth, DepthMode::Write);
        assert!(batches[1].clear_depth);
        // Opaque instances are strictly front-to-back (ascending NDC z).
        let op = &insts[batches[1].first as usize..(batches[1].first + batches[1].count) as usize];
        for w in op.windows(2) {
            assert!(w[0].meta[1] < w[1].meta[1]);
        }
        // Translucent pass skips the 4 full square quads and merges 4 rounded quads + 2 glyphs.
        assert_eq!(batches[2].kind, K_UBER);
        assert_eq!(batches[2].count, 6);
        assert_eq!(batches[2].depth, DepthMode::Test);
        assert!(!batches[2].clear_depth);
        // Translucent instances are strictly back-to-front (descending NDC z).
        let tr = &insts[batches[2].first as usize..(batches[2].first + batches[2].count) as usize];
        for w in tr.windows(2) {
            assert!(w[0].meta[1] > w[1].meta[1]);
        }
        // Rounded quads share exact z between opaque interior and translucent corners.
        assert_eq!(op[0].meta[1], tr[3].meta[1]);
    }

    #[test]
    fn backdrop_splits_depth_segments() {
        let clip = Rect::new(0, 0, 400, 300);
        let mut draws = Vec::new();
        for _ in 0..8 {
            draws.push(quad_draw(Rect::new(0, 0, 100, 100), 0.0, rgb(30, 30, 30)));
        }
        draws.push(Draw {
            prim: Prim::Backdrop {
                rect: Rect::new(10, 10, 200, 200),
                radius: 8.0,
                levels: 2,
                extent: 12,
                tint: rgba(255, 255, 255, 0.2),
                lum: rgba(255, 255, 255, 0.5),
                opacity: 1.0,
            },
            clip: Rect::HUGE,
        });
        for _ in 0..8 {
            draws.push(quad_draw(Rect::new(20, 20, 100, 100), 8.0, rgb(60, 60, 60)));
        }
        let (mut insts, mut batches) = (Vec::new(), Vec::new());
        encode(rgb(0, 0, 0), clip, (0, 0), &draws, true, &mut insts, &mut batches);
        let kinds: Vec<(u8, DepthMode, bool)> = batches.iter().map(|b| (b.kind, b.depth, b.clear_depth)).collect();
        assert_eq!(
            kinds,
            vec![
                (K_CLEAR, DepthMode::Off, false),
                (K_OPAQUE, DepthMode::Write, true),
                (K_BACKDROP, DepthMode::Off, false),
                (K_OPAQUE, DepthMode::Write, true),
                (K_UBER, DepthMode::Test, false),
            ]
        );
    }

    #[test]
    fn glyph_xf_mode_encodes_sdf_meta() {
        let clip = Rect::new(0, 0, 400, 300);
        let mk = |mode| Draw {
            prim: Prim::GlyphXf {
                o: [20.0, 20.0],
                m: [1.0, 0.0, 0.0, 1.0],
                uv: Rect::new(0, 0, 32, 32),
                color: rgb(255, 255, 255),
                lit: rgb(255, 255, 255),
                sweep: 0.0,
                mode,
            },
            clip: Rect::HUGE,
        };
        let draws = [
            mk(GlyphMode::Coverage),
            mk(GlyphMode::Outline { radius: 3.5, pad: 12.0 }),
            mk(GlyphMode::Glow { radius: 6.25, pad: 24.0 }),
            mk(GlyphMode::Outline { radius: -2.0, pad: 0.25 }),
            mk(GlyphMode::Glow { radius: f32::NAN, pad: f32::NAN }),
        ];
        let (mut insts, mut batches) = (Vec::new(), Vec::new());
        encode(rgb(0, 0, 0), clip, (0, 0), &draws, false, &mut insts, &mut batches);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[1].kind, K_UBER);
        assert_eq!(batches[1].count, 5);
        assert_eq!((insts[1].meta[2], insts[1].meta[3]), (0.0, 0.0));
        assert_eq!((insts[2].meta[2], insts[2].meta[3]), (3.5, 12.0));
        assert_eq!((insts[3].meta[2], insts[3].meta[3]), (-6.25, 24.0));
        assert_eq!((insts[4].meta[2], insts[4].meta[3]), (0.0, 1.0));
        assert_eq!((insts[5].meta[2], insts[5].meta[3]), (0.0, 1.0));
    }

    #[test]
    fn slug_batches_merge_and_skip_singular_transforms() {
        let clip = Rect::new(0, 0, 400, 300);
        let white = rgb(255, 255, 255);
        let gold = rgb(255, 200, 0);
        let mk = |o, m, header, lit, sweep| Draw {
            prim: Prim::Slug { o, m, header, color: white, lit, sweep },
            clip: Rect::HUGE,
        };
        let draws = [
            mk([10.0, 20.0], [24.0, 0.0, 0.0, 32.0], 0, white, 0.0),
            // Singular transforms and non-finite entries must be skipped cleanly.
            mk([40.0, 20.0], [0.0, 0.0, 0.0, 0.0], 16, white, 0.0),
            mk([40.0, 20.0], [2.0, 4.0, 1.0, 2.0], 32, white, 0.0),
            mk([40.0, 20.0], [f32::NAN, 0.0, 0.0, 16.0], 48, white, 0.0),
            // Consecutive valid Slug primitive with karaoke sweep merges into the same K_SLUG batch.
            mk([60.0, 20.0], [20.0, 0.0, 0.0, 20.0], 64, gold, 0.5),
            // Fully lit rotated Slug primitive also merges into the same K_SLUG batch.
            mk([100.0, 20.0], [0.0, 16.0, -24.0, 0.0], 96, gold, 1.0),
        ];
        let (mut insts, mut batches) = (Vec::new(), Vec::new());
        encode(rgb(0, 0, 0), clip, (0, 0), &draws, false, &mut insts, &mut batches);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].kind, K_CLEAR);
        assert_eq!(batches[1].kind, K_SLUG);
        assert_eq!(batches[1].tex, (Tex::None, Tex::None));
        assert_eq!(batches[1].count, 3);
        assert!(blends(K_SLUG));
        assert_eq!(FS[K_SLUG as usize], "fs_slug");

        // Instance 0: axis-aligned scale (24, 32), unlit.
        assert_eq!(insts[1].p0, [10.0, 20.0, 24.0, 32.0]);
        assert_eq!(insts[1].k, [0.0, 0.0, -1.0, 1.0]);
        // Instance 1: karaoke sweep 0.5 on 20px width.
        let expected_soft = crate::text::SWEEP_SOFT.max(2.0 / 20.0);
        assert_eq!(insts[2].k[0], 64.0);
        assert!((insts[2].k[2] - 0.5 * (1.0 + expected_soft)).abs() < 1e-6);
        assert!((insts[2].k[3] - expected_soft).abs() < 1e-6);
        assert_eq!(insts[2].c2, gold);
        // Instance 2: 90-degree rotation with anisotropic scales (16, 24), fully lit.
        assert!((insts[3].p0[2] - 16.0).abs() < 1e-5);
        assert!((insts[3].p0[3] - 24.0).abs() < 1e-5);
        assert_eq!(insts[3].k, [96.0, 0.0, 2.0, 1.0]);
    }
}
