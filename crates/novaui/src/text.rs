//! Text: a font fallback chain (per grapheme), shaping (`shape`: runs by face, script and
//! direction, bidi, break opportunities), greedy line breaking at UAX #14's opportunities with
//! max lines and an ellipsis, lines in visual order, a cache of laid-out paragraphs, a paged A8
//! glyph atlas (LRU pages), and icons from `nova-icons` in the same atlas.
//!
//! Here: the styles, the measurement and paragraph types, glyph primitives and the `Text` that
//! holds them. `fonts.rs`: faces and families. `shape.rs`: shaping. `layout.rs`: line breaking,
//! carets and paragraphs. `atlas.rs`: the glyph atlas.

mod atlas;
mod fonts;
mod layout;
mod shape;
pub use fonts::*;
use layout::*;

use crate::geom::*;
use crate::render::primitive::{GlyphMode, Prim};
use crate::style::{Sweep, Units};
use ab_glyph::VariableFont;
use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont};
use nova_icons::Icon;
/// Measurements keyed by short strings: a fast, per-process seeded hash.
type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;
use std::rc::Rc;

pub const ATLAS: i32 = 2048;
/// Minimum em size (physical pixels) routed to resolution-independent Slug curve rendering
/// instead of the A8 glyph atlas for static axis-aligned text.
pub(crate) const SLUG_MIN_PX: f32 = 96.0;
/// Minimum effective em size (physical pixels) for scaled units to route through Slug curves,
/// preventing A8 atlas thrashing during continuous zoom animations while keeping static text
/// on the 1-texel A8 atlas path.
const SLUG_ZOOM_MIN_PX: f32 = 48.0;
/// Maximum physical size (px) for vector shapes cached in the A8 atlas (matches one 256² atlas
/// page); shapes larger than this route to resolution-independent Slug curves.
const SLUG_SHAPE_MIN_PX: f32 = 256.0;
const RUN_CAP: usize = 2048;
/// A cluster's family and face (`pick_cluster`).
type Pick = (u8, u8);

/// Most (char, weight) face picks kept (`pick_cluster`); past it they start over.
const PICK_CAP: usize = 8192;
/// The atlas is cut into `PAGES` bands `PAGE_H` rows tall, each shelf-packed on its own. When it
/// is full the page used longest ago goes (`evict`), not the whole atlas.
const PAGE_H: i32 = 128;
const PAGES: usize = (ATLAS / PAGE_H) as usize;

/// The pages (bits) atlas rows `uv` lies on.
pub(crate) fn page_mask(uv: Rect) -> u64 {
    if uv.h <= 0 {
        return 0;
    }
    let (a, b) = ((uv.y / PAGE_H) as u32, ((uv.y + uv.h - 1) / PAGE_H) as u32);
    (u64::MAX >> (63 - b)) & (u64::MAX << a)
}

/// The pages a page mask names, lowest first.
fn pages(mask: u64) -> impl Iterator<Item = usize> {
    let mut m = mask;
    std::iter::from_fn(move || {
        (m != 0).then(|| {
            let p = m.trailing_zeros() as usize;
            m &= m - 1;
            p
        })
    })
}

/// Where a pen position falls: its whole pixel and its quarter-pixel phase (glyphs are rastered
/// at the phase).
fn pen_cell(x: f32) -> (i32, u8) {
    let cell = (x * PHASES).round() as i32;
    (cell.div_euclid(PHASES as i32), cell.rem_euclid(PHASES as i32) as u8)
}

/// The raster size step of a pixel size (1/`SIZE_STEPS` px).
fn size_step(px: f32) -> u32 {
    (px * SIZE_STEPS).round() as u32
}

/// One band of the atlas: its shelf (pen `x`, shelf top `y` and height `h`, in the band), the
/// frame it was last used in, and how many elements show glyphs from it.
#[derive(Clone, Copy)]
struct Page {
    x: i32,
    y: i32,
    h: i32,
    used: bool,
    stamp: u64,
    refs: u32,
}

impl Page {
    const EMPTY: Page = Page { x: 1, y: 1, h: 0, used: false, stamp: 0, refs: 0 };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Align {
    Start,
    Center,
    End,
}

/// (icon, pixel size, optional cut-out icon and its inset).
type IconKey = (Icon, u32, Option<(Icon, u8)>);

/// What a paragraph is laid out with. Sizes are physical pixels (already scaled by DPI).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    pub size: f32,
    pub line: f32,
    pub weight: u16,
}

impl TextStyle {
    /// The same style, its size and line times `f`.
    pub(crate) fn scaled(self, f: f32) -> Self {
        TextStyle { size: self.size * f, line: self.line * f, weight: self.weight }
    }
}

/// A two-generation cache by (key, string): a lookup borrows the string (no allocation); an
/// entry not used since the last roll-over goes at the next one.
struct StrCache<K, V> {
    cur: HashMap<K, HashMap<String, V>>,
    old: HashMap<K, HashMap<String, V>>,
    n: usize,
    n_old: usize,
}

impl<K: Copy + Eq + std::hash::Hash, V: Clone> StrCache<K, V> {
    fn new() -> Self {
        StrCache { cur: HashMap::default(), old: HashMap::default(), n: 0, n_old: 0 }
    }
    fn len(&self) -> usize {
        self.n + self.n_old
    }
    fn clear(&mut self) {
        self.cur.clear();
        self.old.clear();
        (self.n, self.n_old) = (0, 0);
    }
    fn get(&mut self, key: K, s: &str) -> Option<V> {
        if let Some(v) = self.cur.get(&key).and_then(|m| m.get(s)) {
            return Some(v.clone());
        }
        let (s, v) = self.old.get_mut(&key)?.remove_entry(s)?;
        self.n_old -= 1;
        self.insert(key, s, v.clone());
        Some(v)
    }
    /// Keeps the entries `f` holds to.
    fn retain(&mut self, f: impl Fn(&V) -> bool) {
        for (gen, n) in [(&mut self.cur, &mut self.n), (&mut self.old, &mut self.n_old)] {
            for m in gen.values_mut() {
                let before = m.len();
                m.retain(|_, v| f(v));
                *n -= before - m.len();
            }
        }
    }
    fn insert(&mut self, key: K, s: String, v: V) {
        if self.n >= RUN_CAP {
            self.old = std::mem::take(&mut self.cur);
            (self.n_old, self.n) = (self.n, 0);
        }
        if self.cur.entry(key).or_default().insert(s, v).is_none() {
            self.n += 1;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    size: u32,
    line: u32,
    weight: u16,
    width: i32,
    lines: u16,
    align: Align,
}

impl Key {
    /// What makes two layouts or measures the same: the style (size and line to 1/64 px, the
    /// weight), the width, the line limit and the alignment.
    fn new(style: &TextStyle, width: i32, lines: u16, align: Align) -> Self {
        Key {
            size: (style.size * 64.0) as u32,
            line: (style.line * 64.0) as u32,
            weight: style.weight,
            width,
            lines,
            align,
        }
    }
}

/// A glyph slot's key `(family, face, glyph, size step, phase)` and SDF padding bucket.
/// Both `u-glow` and `u-outline` at every continuous radius within the bucket share one SDF tile.
type SdfKey = ((u8, u8, u32, u32, u8), u8);

/// Padding bucket (px) for a continuous halo radius `0 < r <= 32`.
fn sdf_pad(r: f32) -> i32 {
    if r <= 10.0 {
        12
    } else if r <= 22.0 {
        24
    } else {
        34
    }
}

/// What a unit's halo is (`Text::halo_slot` in tests): a soft glow (`u-glow`) or a crisp border
/// (`u-outline`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Halo {
    Glow,
    Outline,
}

/// Finite sentinel for unseeded pixels in the squared Euclidean distance transform.
const EDT_INF: f32 = 1e20;
/// Sentinel seed coordinate when a row or column contains no seeded pixel.
const NO_SEED: u32 = u32::MAX;

/// 1D squared Euclidean distance transform (Felzenszwalb & Huttenlocher, Theory of Computing 2012):
/// computes `dst[q] = min_p ((q - p)^2 + src[p])` in O(n) time using reusable lower-envelope
/// scratch buffers `v` and `z`.
fn edt_1d(src: &[f32], dst: &mut [f32], v: &mut Vec<usize>, z: &mut Vec<f32>) {
    let n = src.len();
    if n == 0 || dst.len() < n {
        return;
    }
    if v.len() < n {
        v.resize(n, 0);
    }
    if z.len() < n + 1 {
        z.resize(n + 1, 0.0);
    }

    let Some(first) = src.iter().position(|&val| val.is_finite() && val < EDT_INF) else {
        dst[..n].fill(EDT_INF);
        return;
    };

    let mut k = 0usize;
    v[0] = first;
    z[0] = f32::NEG_INFINITY;
    z[1] = f32::INFINITY;

    for (q, &fq) in src.iter().enumerate().skip(first + 1) {
        if !fq.is_finite() || fq >= EDT_INF {
            continue;
        }
        let s = loop {
            let p = v[k];
            let s = 0.5 * ((fq - src[p]) / (q - p) as f32 + (q + p) as f32);
            if s <= z[k] && k > 0 {
                k -= 1;
            } else {
                break s;
            }
        };
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f32::INFINITY;
    }

    let mut j = 0usize;
    for (q, out) in dst[..n].iter_mut().enumerate() {
        let qf = q as f32;
        while z[j + 1] < qf {
            j += 1;
        }
        let p = v[j];
        let diff = qf - p as f32;
        *out = diff * diff + src[p];
    }
}

/// 1D squared Euclidean distance transform (Felzenszwalb & Huttenlocher, Theory of Computing 2012)
/// that also records the winning seed coordinate in `idx[q]` (`NO_SEED` if unseeded).
fn edt_1d_idx(src: &[f32], dst: &mut [f32], idx: &mut [u32], v: &mut Vec<usize>, z: &mut Vec<f32>) {
    let n = src.len();
    if n == 0 || dst.len() < n || idx.len() < n {
        return;
    }
    if v.len() < n {
        v.resize(n, 0);
    }
    if z.len() < n + 1 {
        z.resize(n + 1, 0.0);
    }

    let Some(first) = src.iter().position(|&val| val.is_finite() && val < EDT_INF) else {
        dst[..n].fill(EDT_INF);
        idx[..n].fill(NO_SEED);
        return;
    };

    let mut k = 0usize;
    v[0] = first;
    z[0] = f32::NEG_INFINITY;
    z[1] = f32::INFINITY;

    for (q, &fq) in src.iter().enumerate().skip(first + 1) {
        if !fq.is_finite() || fq >= EDT_INF {
            continue;
        }
        let s = loop {
            let p = v[k];
            let s = 0.5 * ((fq - src[p]) / (q - p) as f32 + (q + p) as f32);
            if s <= z[k] && k > 0 {
                k -= 1;
            } else {
                break s;
            }
        };
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f32::INFINITY;
    }

    let mut j = 0usize;
    for (q, (out_d, out_i)) in dst[..n].iter_mut().zip(&mut idx[..n]).enumerate() {
        let qf = q as f32;
        while z[j + 1] < qf {
            j += 1;
        }
        let p = v[j];
        let diff = qf - p as f32;
        *out_d = diff * diff + src[p];
        *out_i = p as u32;
    }
}

/// Reusable scratch buffers for AA-EDT SDF generation (`Text::sdf_slot`).
#[derive(Default)]
struct HaloScratch {
    buf: Vec<f32>,
    tmp: Vec<f32>,
    full_d2: Vec<f32>,
    edge_sx: Vec<u32>,
    edt_in: Vec<f32>,
    edt_out: Vec<f32>,
    edt_idx: Vec<u32>,
    edt_v: Vec<usize>,
    edt_z: Vec<f32>,
}

impl HaloScratch {
    /// Computes an anti-aliased unsigned Euclidean distance field (Gustavson & Strand, Pattern
    /// Recognition Letters 2011; Felzenszwalb & Huttenlocher, Theory of Computing 2012) from
    /// linear coverage in `self.buf[..w * h]` (`[0, 1]`) and writes normalized SDF values
    /// `u = clamp(1 - d / pad, 0, 1)` into `self.full_d2[..w * h]`, reusing all scratch buffers.
    fn sdf(&mut self, w: i32, h: i32, pad: i32) {
        if w <= 0 || h <= 0 || pad <= 0 {
            return;
        }
        let (wu, hu) = (w as usize, h as usize);
        let Some(len) = wu.checked_mul(hu) else {
            return;
        };
        if self.buf.len() < len {
            return;
        }
        let max_dim = wu.max(hu);
        if self.tmp.len() < len {
            self.tmp.resize(len, 0.0);
        }
        if self.full_d2.len() < len {
            self.full_d2.resize(len, 0.0);
        }
        if self.edge_sx.len() < len {
            self.edge_sx.resize(len, NO_SEED);
        }
        if self.edt_in.len() < max_dim {
            self.edt_in.resize(max_dim, 0.0);
        }
        if self.edt_out.len() < max_dim {
            self.edt_out.resize(max_dim, 0.0);
        }
        if self.edt_idx.len() < max_dim {
            self.edt_idx.resize(max_dim, NO_SEED);
        }

        let mut has_solid = false;
        let mut has_partial = false;
        for &c in &self.buf[..len] {
            if c >= 1.0 {
                has_solid = true;
            } else if c > 0.0 {
                has_partial = true;
            }
        }
        if !has_solid && !has_partial {
            self.full_d2[..len].fill(0.0);
            return;
        }

        let pad_f = pad as f32;

        // Pass A: exact squared distance `d2_full` from solid ink (`c >= 1.0`).
        if has_solid {
            for y in 0..hu {
                let row = y * wu;
                for (&c, dst) in self.buf[row..row + wu].iter().zip(&mut self.edt_in[..wu]) {
                    *dst = if c >= 1.0 { 0.0 } else { EDT_INF };
                }
                edt_1d(&self.edt_in[..wu], &mut self.tmp[row..row + wu], &mut self.edt_v, &mut self.edt_z);
            }
            for x in 0..wu {
                for (y, dst) in self.edt_in[..hu].iter_mut().enumerate() {
                    *dst = self.tmp[y * wu + x];
                }
                edt_1d(&self.edt_in[..hu], &mut self.edt_out[..hu], &mut self.edt_v, &mut self.edt_z);
                for (y, &d2) in self.edt_out[..hu].iter().enumerate() {
                    self.full_d2[y * wu + x] = d2;
                }
            }
        }

        if !has_partial {
            for out in &mut self.full_d2[..len] {
                let d = out.max(0.0).sqrt();
                *out = (1.0 - d / pad_f).clamp(0.0, 1.0);
            }
            return;
        }

        // Pass B: exact nearest anti-aliased boundary seed (`c > 0.0`) with subpixel offset
        // `1 - c`, refined over the seed's 3x3 neighborhood when `c < 1.0`.
        for y in 0..hu {
            let row = y * wu;
            for (&c, dst) in self.buf[row..row + wu].iter().zip(&mut self.edt_in[..wu]) {
                *dst = if c > 0.0 { 0.0 } else { EDT_INF };
            }
            edt_1d_idx(
                &self.edt_in[..wu],
                &mut self.tmp[row..row + wu],
                &mut self.edge_sx[row..row + wu],
                &mut self.edt_v,
                &mut self.edt_z,
            );
        }
        for x in 0..wu {
            for (y, dst) in self.edt_in[..hu].iter_mut().enumerate() {
                *dst = self.tmp[y * wu + x];
            }
            edt_1d_idx(
                &self.edt_in[..hu],
                &mut self.edt_out[..hu],
                &mut self.edt_idx[..hu],
                &mut self.edt_v,
                &mut self.edt_z,
            );
            let xf = x as f32;
            for y in 0..hu {
                let idx = y * wu + x;
                let c = self.buf[idx];
                let d = if c >= 1.0 {
                    0.0
                } else if c > 0.0 {
                    1.0 - c
                } else {
                    let mut d = if has_solid { self.full_d2[idx].max(0.0).sqrt() } else { EDT_INF };
                    let sy = self.edt_idx[y];
                    if sy != NO_SEED {
                        let syi = sy as usize;
                        let sx = self.edge_sx[syi * wu + x];
                        if sx != NO_SEED {
                            let sxi = sx as usize;
                            let dist_s = self.edt_out[y].max(0.0).sqrt();
                            let cs = self.buf[syi * wu + sxi];
                            let mut d_edge = dist_s + (1.0 - cs);
                            if cs < 1.0 && dist_s < pad_f + 1.5 {
                                let yf = y as f32;
                                let y0 = syi.saturating_sub(1);
                                let y1 = (syi + 1).min(hu - 1);
                                let x0 = sxi.saturating_sub(1);
                                let x1 = (sxi + 1).min(wu - 1);
                                for ny in y0..=y1 {
                                    let nrow = ny * wu;
                                    let ndy = yf - ny as f32;
                                    let ndy2 = ndy * ndy;
                                    for nx in x0..=x1 {
                                        if nx == sxi && ny == syi {
                                            continue;
                                        }
                                        let cn = self.buf[nrow + nx];
                                        if cn > 0.0 {
                                            let ndx = xf - nx as f32;
                                            let cand = (ndx * ndx + ndy2).sqrt() + (1.0 - cn);
                                            if cand < d_edge {
                                                d_edge = cand;
                                            }
                                        }
                                    }
                                }
                            }
                            d = d.min(d_edge);
                        }
                    }
                    d
                };
                self.full_d2[idx] = (1.0 - d / pad_f).clamp(0.0, 1.0);
            }
        }
    }

    /// Replaces `self.buf[..w * h]` with an anti-aliased outline of radius `r` px using the
    /// separable squared Euclidean distance transform (Felzenszwalb & Huttenlocher, 2012).
    #[cfg(test)]
    fn grow(&mut self, w: i32, h: i32, r: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let (wu, hu) = (w as usize, h as usize);
        let Some(len) = wu.checked_mul(hu) else {
            return;
        };
        if self.buf.len() < len {
            return;
        }
        if r <= 0 {
            for v in &mut self.buf[..len] {
                *v = if v.is_finite() { v.clamp(0.0, 255.0) } else { 0.0 };
            }
            return;
        }

        let rf = r as f32;
        let reach = rf + 1.0;
        let reach2 = reach * reach;
        let max_dim = wu.max(hu);
        if self.tmp.len() < len {
            self.tmp.resize(len, 0.0);
        }
        if self.edt_in.len() < max_dim {
            self.edt_in.resize(max_dim, 0.0);
        }
        if self.edt_out.len() < max_dim {
            self.edt_out.resize(max_dim, 0.0);
        }

        // Pass 1 (horizontal): seed squared distance from anti-aliased coverage and transform
        // each row. A boundary pixel of coverage `c in (0, 1)` sits `delta = 1 - c` px behind
        // the ink edge; seeding `f = (r + delta)^2 - r^2 = delta * (2r + delta)` yields
        // `sqrt(r^2 + f) = r + delta`, preserving exact anti-aliased coverage `r + 1 - d = c`
        // at the outer outline edge while remaining exact (`f = 0`) for solid ink (`c = 1`).
        for y in 0..hu {
            let row = y * wu;
            for (&v, dst) in self.buf[row..row + wu].iter().zip(&mut self.edt_in[..wu]) {
                *dst = if v >= 255.0 {
                    0.0
                } else if v > 0.0 {
                    let delta = (255.0 - v) * (1.0 / 255.0);
                    delta * (2.0 * rf + delta)
                } else {
                    EDT_INF
                };
            }
            edt_1d(&self.edt_in[..wu], &mut self.tmp[row..row + wu], &mut self.edt_v, &mut self.edt_z);
        }

        // Pass 2 (vertical): transform each column, then map Euclidean distance to coverage.
        for x in 0..wu {
            for (y, dst) in self.edt_in[..hu].iter_mut().enumerate() {
                *dst = self.tmp[y * wu + x];
            }
            edt_1d(&self.edt_in[..hu], &mut self.edt_out[..hu], &mut self.edt_v, &mut self.edt_z);
            for (y, &d2) in self.edt_out[..hu].iter().enumerate() {
                let cov = if d2 < reach2 { (reach - d2.max(0.0).sqrt()).clamp(0.0, 1.0) * 255.0 } else { 0.0 };
                let idx = y * wu + x;
                let src_v = self.buf[idx];
                self.buf[idx] = if src_v.is_finite() { cov.max(src_v) } else { cov };
            }
        }
    }
}

#[cfg(test)]
fn grown(src: &[f32], w: i32, h: i32, r: i32) -> Vec<f32> {
    let mut scratch = HaloScratch { buf: src.to_vec(), ..Default::default() };
    scratch.grow(w, h, r);
    scratch.buf
}

#[derive(Clone, Copy)]
struct Slot {
    uv: Rect,
    bx: i32,
    by: i32,
}

/// Intrinsic dimensions, independent of glyph atlas contents and alignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measurement {
    pub ink_w: i32,
    pub h: i32,
    /// Lines it breaks into.
    pub lines: usize,
}

/// A laid-out paragraph: glyphs relative to its top-left, its size, and each line's extent.
pub struct Para {
    pub glyphs: Vec<(i32, i32, Rect)>,
    /// The char (of the text, `\r` not counted) each glyph draws; an ellipsis counts as the
    /// first char it stands for. For a sweep (`Visual::sweep`).
    pub chars: Vec<u32>,
    pub w: i32,
    pub h: i32,
    pub lines: usize,
    /// Width of the widest line, before alignment.
    pub ink_w: i32,
    pub truncated: bool,
    /// What each glyph is, to raster it again at another size (a scaled unit, `Units`) or draw
    /// resolution-independently with Slug.
    src: Vec<GlyphSrc>,
    /// Exact em size (px) laid out.
    size: f32,
    /// The size laid out, in `SIZE_STEPS` per px.
    q: u32,
    /// The atlas pages its glyphs are on (`page_mask`).
    pages: u64,
}

/// A glyph's font, id, pen (px, from the paragraph's left, its offset included), advance,
/// baseline, how far it is raised off the baseline (px; a mark's offset), and whether its run
/// reads right to left.
#[derive(Clone, Copy)]
struct GlyphSrc {
    fam: u8,
    face: u8,
    id: GlyphId,
    pen: f32,
    adv: f32,
    base: i32,
    rise: f32,
    rtl: bool,
}

/// A glyph whose char is `k` sung (`Sweep::at` less the char: 1 or more lit, 0 or less unlit):
/// the char being sung is cut into columns whose colour moves from lit to unlit over a soft
/// edge (`SWEEP_SOFT` of the glyph's width) that enters at its left as the char starts and
/// leaves at its right as it ends (its left, in a right-to-left run), so the sweep never jumps
/// between glyphs. No backend work: the columns are ordinary glyph primitives over narrower atlas
/// cells.
/// `glyph_swept` for a glyph at (x, y) that `clip` shows; nothing for one it does not.
#[allow(clippy::too_many_arguments)]
fn glyph_swept_in(
    clip: Rect,
    x: i32,
    y: i32,
    uv: Rect,
    unlit: Color,
    lit: Color,
    k: f32,
    rtl: bool,
    out: &mut Vec<Prim>,
) {
    if clip.intersects(&Rect::new(x, y, uv.w, uv.h)) {
        glyph_swept(x, y, uv, unlit, lit, k, rtl, out);
    }
}

#[allow(clippy::too_many_arguments)]
fn glyph_swept(x: i32, y: i32, uv: Rect, unlit: Color, lit: Color, k: f32, rtl: bool, out: &mut Vec<Prim>) {
    if k <= 0.0 || k >= 1.0 || uv.w <= 0 {
        out.push(Prim::Glyph { x, y, uv, color: if k >= 1.0 { lit } else { unlit } });
        return;
    }
    // Lit share of column `col` (centre, counted from where the sweep enters): 1 before the
    // edge, 0 past the soft band.
    let w = uv.w as f32;
    let soft = (w * SWEEP_SOFT).max(2.0);
    let edge = k * (w + soft);
    let lit_at = |col: i32| ((edge - (col as f32 + 0.5)) / soft).clamp(0.0, 1.0);
    // Whole-lit columns [0, a), the soft band [a, b), whole-unlit [b, w), from the entry side.
    let a = ((edge - soft).floor() as i32).clamp(0, uv.w);
    let b = (edge.ceil() as i32).clamp(a, uv.w);
    let strip = |c0: i32, c1: i32, col: Color, out: &mut Vec<Prim>| {
        let (c0, c1) = if rtl { (uv.w - c1, uv.w - c0) } else { (c0, c1) };
        if c1 > c0 {
            let uv = Rect::new(uv.x + c0, uv.y, c1 - c0, uv.h);
            out.push(Prim::Glyph { x: x + c0, y, uv, color: col });
        }
    };
    strip(0, a, lit, out);
    for col in a..b {
        let t = lit_at(col);
        let mix = std::array::from_fn(|i| unlit[i] + (lit[i] - unlit[i]) * t);
        strip(col, col + 1, mix, out);
    }
    strip(b, uv.w, unlit, out);
}

/// Maps a karaoke sweep fraction `ks` and run direction `rtl` to `Prim::Slug`'s
/// `(color, lit, sweep)` fields. For RTL partial sweeps (`0 < ks < 1`), swapping `(unlit, lit)`
/// with `1 - ks` mirrors the soft sweep edge horizontally without flipping the glyph outline.
fn slug_sweep(unlit: Color, lit: Color, ks: f32, rtl: bool) -> (Color, Color, f32) {
    if ks.is_nan() || ks <= 0.0 {
        (unlit, unlit, 0.0)
    } else if ks >= 1.0 {
        (lit, lit, 0.0)
    } else if rtl {
        (lit, unlit, 1.0 - ks)
    } else {
        (unlit, lit, ks)
    }
}

impl Para {
    pub(crate) fn prims(&self, x: i32, y: i32, color: Color, clip: Rect, out: &mut Vec<Prim>) {
        for &(gx, gy, uv) in &self.glyphs {
            let g = Prim::Glyph { x: x + gx, y: y + gy, uv, color };
            if clip.intersects(&g.bounds()) {
                out.push(g);
            }
        }
    }

    /// `prims` with a karaoke sweep: glyphs of chars before `sweep.at` in `sweep.lit`, after it
    /// in `color`, the one being sung blended across its width (`glyph_swept`).
    pub(crate) fn prims_swept(&self, x: i32, y: i32, color: Color, sweep: Sweep, clip: Rect, out: &mut Vec<Prim>) {
        for ((&(gx, gy, uv), &c), s) in self.glyphs.iter().zip(&self.chars).zip(&self.src) {
            glyph_swept_in(clip, x + gx, y + gy, uv, color, sweep.lit, sweep.at - c as f32, s.rtl, out);
        }
    }
}

impl Text {
    /// Looks up or packs a glyph's quadratic Bézier curves into the Slug curve atlas, returning
    /// its entry (with unscaled y-down ink bounds) and the face's units per em.
    fn slug_glyph(&mut self, fam: u8, face: u8, id: GlyphId) -> Option<(crate::render::slug::SlugEntry, f32)> {
        let kept = self.families.get(fam as usize)?.faces.get(face as usize)?;
        let upem = kept.upem;
        if !upem.is_finite() || upem <= 0.0 {
            return None;
        }
        let font = &kept.font;
        let entry = self.slug.get_or_insert_with(crate::render::slug::SlugAtlas::new).glyph(
            (fam, face, id.0 as u32),
            || {
                let o = font.outline(id)?;
                let curves = crate::render::slug::curves_from_ab_glyph(&o);
                (!curves.is_empty()).then_some(curves)
            },
        )?;
        Some((entry, upem))
    }

    /// Emits display primitives for a laid-out paragraph `p` at `(x, y)`: A8 atlas glyphs below
    /// `SLUG_MIN_PX` and resolution-independent Slug curve primitives at or above `SLUG_MIN_PX`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prims_para(
        &mut self,
        p: &Para,
        x: i32,
        y: i32,
        color: Color,
        sweep: Option<Sweep>,
        clip: Rect,
        out: &mut Vec<Prim>,
    ) {
        if p.size >= SLUG_MIN_PX {
            let (xf, yf) = (x as f32, y as f32);
            for (s, &c) in p.src.iter().zip(&p.chars) {
                let Some((entry, upem)) = self.slug_glyph(s.fam, s.face, s.id) else { continue };
                let sc = p.size / upem;
                let ox = xf + s.pen + entry.bounds[0] * sc;
                let oy = yf + s.base as f32 - s.rise + entry.bounds[1] * sc;
                let w_px = (entry.bounds[2] - entry.bounds[0]) * sc;
                let h_px = (entry.bounds[3] - entry.bounds[1]) * sc;
                if !(ox.is_finite()
                    && oy.is_finite()
                    && w_px.is_finite()
                    && h_px.is_finite()
                    && w_px > 0.0
                    && h_px > 0.0)
                {
                    continue;
                }
                let (c0, c_lit, sw_val) = match sweep {
                    Some(sw) => slug_sweep(color, sw.lit, sw.at - c as f32, s.rtl),
                    None => (color, color, 0.0),
                };
                let prim = Prim::Slug {
                    o: [ox, oy],
                    m: [w_px, 0.0, 0.0, h_px],
                    header: entry.header,
                    color: c0,
                    lit: c_lit,
                    sweep: sw_val,
                };
                if clip.intersects(&prim.bounds()) {
                    out.push(prim);
                }
            }
            return;
        }
        match sweep {
            Some(sw) => p.prims_swept(x, y, color, sw, clip, out),
            None => p.prims(x, y, color, clip, out),
        }
    }

    /// `Para::prims` (or `prims_swept`) with each unit drawn its own way (`Units`): faded, given
    /// its colour, and, unless at rest, moved by its offset (`k` px per dip), scaled and turned
    /// about its centre (across its glyphs, at the middle of their line's body) as a
    /// `Prim::GlyphXf` (or `Prim::Slug` at or above `SLUG_MIN_PX`): sub-pixel, so a unit glides
    /// and settles without stepping a pixel. A unit at rest below `SLUG_MIN_PX` is the crisp
    /// glyph laid out. Scaled below `SLUG_MIN_PX`, a glyph is rastered at the nearest whole-px
    /// size (an animated scale adds a few atlas sizes, not one per frame) and the rest of the
    /// scale is the map's. A glowing or outlined unit shares a single AA-EDT SDF tile
    /// (`sdf_slot`) evaluated continuously in the renderer (`GlyphMode::Glow` / `Outline`),
    /// cropped to the active radius's margin; `turn` (degrees clockwise, about the text's centre
    /// plus an origin in px) turns the whole text after.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prims_units(
        &mut self,
        p: &Para,
        x: i32,
        y: i32,
        color: Color,
        sweep: Option<Sweep>,
        units: &Units,
        turn: (f32, [f32; 2]),
        k: f32,
        clip: Rect,
        out: &mut Vec<Prim>,
    ) {
        let para_slug = p.size >= SLUG_MIN_PX;
        let size = p.q as f32 / SIZE_STEPS;
        let still = |f: &crate::style::UnitFx| {
            f.dx == 0.0 && f.dy == 0.0 && f.rotate == 0.0 && f.scale == 1.0 && f.scale_y == 1.0
        };
        // Each unit's horizontal centre, in pen px.
        let mut centre = Vec::new();
        if !units.fx.iter().all(still) {
            let mut ext = vec![(f32::INFINITY, f32::NEG_INFINITY); units.fx.len()];
            for (s, &c) in p.src.iter().zip(&p.chars) {
                if let Some(u) = units.of(c) {
                    ext[u] = (ext[u].0.min(s.pen), ext[u].1.max(s.pen + s.adv));
                }
            }
            centre = ext.into_iter().map(|(a, b)| (a + b) * 0.5).collect();
        }
        // The text's turn about its centre and the origin (px from it).
        let (turn, origin) = turn;
        let (ts, tc) = turn.to_radians().sin_cos();
        let tm = [tc, ts, -ts, tc];
        let (tx, ty) = (x as f32 + p.w as f32 * 0.5 + origin[0], y as f32 + p.h as f32 * 0.5 + origin[1]);
        let turned = turn != 0.0;
        let place = |o: [f32; 2], m: [f32; 4]| -> ([f32; 2], [f32; 4]) {
            if !turned {
                return (o, m);
            }
            let (rx, ry) = (o[0] - tx, o[1] - ty);
            (
                [tx + tm[0] * rx + tm[2] * ry, ty + tm[1] * rx + tm[3] * ry],
                [
                    tm[0] * m[0] + tm[2] * m[1],
                    tm[1] * m[0] + tm[3] * m[1],
                    tm[0] * m[2] + tm[2] * m[3],
                    tm[1] * m[2] + tm[3] * m[3],
                ],
            )
        };
        // Halos go under every glyph of the text.
        let (mut halos, start) = (Vec::new(), out.len());
        for (j, (&s, &c)) in p.src.iter().zip(&p.chars).enumerate() {
            let u = units.of(c);
            let fx = u.map(|u| units.fx[u]).unwrap_or_default();
            let mut unlit = color;
            if let Some(f) = fx.fg {
                unlit[..3].copy_from_slice(&f[..3]);
            }
            unlit[3] *= fx.opacity;
            let mut lit = sweep.map_or(unlit, |s| s.lit);
            lit[3] = sweep.map_or(unlit[3], |s| s.lit[3] * fx.opacity);
            let ks = sweep.map_or(0.0, |s| s.at - c as f32);
            let glow_raw = fx.glow * k;
            let glow_r = if glow_raw.is_finite() { glow_raw.clamp(0.0, 32.0) } else { 0.0 };
            let glowing = glow_r > 0.05 && fx.glow_fg[3] * unlit[3] > 1.0 / 255.0;
            let outline_raw = fx.outline * k;
            let outline_r = if outline_raw.is_finite() { outline_raw.clamp(0.0, 32.0) } else { 0.0 };
            let outlined = outline_r > 0.05 && fx.outline_fg[3] * unlit[3] > 1.0 / 255.0;
            let has_halo = glowing || outlined;
            let moved = u.is_some() && !still(&fx);
            let zoomed = moved && ((fx.scale - 1.0).abs() > 0.01 || (fx.scale_y - 1.0).abs() > 0.01);
            let use_slug = para_slug || (zoomed && p.size * fx.scale.max(fx.scale_y) >= SLUG_ZOOM_MIN_PX);

            if use_slug {
                let body = s.base as f32 - p.size * 0.35;
                let cu = u.filter(|_| moved).map_or(s.pen, |u| centre[u]);
                if has_halo && p.size.is_finite() && p.size > 0.0 {
                    let px = if moved { (p.size * fx.scale.max(fx.scale_y)).round().max(1.0) } else { p.size };
                    let r = px / p.size;
                    if r.is_finite() && r > 0.0 {
                        let q = size_step(px).max(SIZE_STEPS as u32);
                        let pen = cu + (s.pen - cu) * r;
                        let (whole, phase) = pen_cell(pen);
                        let base_y = body + (s.base as f32 - s.rise - body) * r;
                        for (hr, fg, is_outline) in [(glow_r, fx.glow_fg, false), (outline_r, fx.outline_fg, true)] {
                            if hr <= 0.05 || fg[3] * unlit[3] <= 1.0 / 255.0 {
                                continue;
                            }
                            let pad = sdf_pad(hr);
                            if let Some(h) = self.sdf_slot(s.fam, s.face, s.id, q, phase, pad) {
                                let m_pad = (hr.ceil() as i32 + 1).min(pad);
                                let trim = pad - m_pad;
                                let sub_uv =
                                    Rect::new(h.uv.x + trim, h.uv.y + trim, h.uv.w - 2 * trim, h.uv.h - 2 * trim);
                                if sub_uv.is_empty() {
                                    continue;
                                }
                                let gpos = ((x + whole + h.bx + pad) as f32, y as f32 + base_y + (h.by + pad) as f32);
                                let (ho_base, hm_base) = if moved {
                                    let (cx, cy) = (x as f32 + cu, y as f32 + body);
                                    let (sx, sy) = (fx.scale / r, fx.scale_y / r);
                                    let (sin, cos) = fx.rotate.to_radians().sin_cos();
                                    let m = [cos * sx, sin * sx, -sin * sy, cos * sy];
                                    let (rx, ry) = (gpos.0 - cx, gpos.1 - cy);
                                    (
                                        [
                                            cx + fx.dx * k + m[0] * rx + m[2] * ry,
                                            cy + fx.dy * k + m[1] * rx + m[3] * ry,
                                        ],
                                        m,
                                    )
                                } else {
                                    ([gpos.0, gpos.1], [1.0, 0.0, 0.0, 1.0])
                                };
                                let (ho_base, hm_base) = place(ho_base, hm_base);
                                let g = m_pad as f32;
                                let ho = [
                                    ho_base[0] - (hm_base[0] + hm_base[2]) * g,
                                    ho_base[1] - (hm_base[1] + hm_base[3]) * g,
                                ];
                                let mut hc = fg;
                                hc[3] *= unlit[3];
                                let mode = if is_outline {
                                    GlyphMode::Outline { radius: hr, pad: pad as f32 }
                                } else {
                                    GlyphMode::Glow { radius: hr, pad: pad as f32 }
                                };
                                let halo = Prim::GlyphXf {
                                    o: ho,
                                    m: hm_base,
                                    uv: sub_uv,
                                    color: hc,
                                    lit: hc,
                                    sweep: 0.0,
                                    mode,
                                };
                                if clip.intersects(&halo.bounds()) {
                                    halos.push(halo);
                                }
                            }
                        }
                    }
                }
                let Some((entry, upem)) = self.slug_glyph(s.fam, s.face, s.id) else { continue };
                let sc = p.size / upem;
                let gx0 = x as f32 + s.pen + entry.bounds[0] * sc;
                let gy0 = y as f32 + s.base as f32 - s.rise + entry.bounds[1] * sc;
                let w_px = (entry.bounds[2] - entry.bounds[0]) * sc;
                let h_px = (entry.bounds[3] - entry.bounds[1]) * sc;
                if !(gx0.is_finite()
                    && gy0.is_finite()
                    && w_px.is_finite()
                    && h_px.is_finite()
                    && w_px > 0.0
                    && h_px > 0.0)
                {
                    continue;
                }
                let (o_unit, m_unit) = if moved {
                    let (cx, cy) = (x as f32 + cu, y as f32 + body);
                    let (sin, cos) = fx.rotate.to_radians().sin_cos();
                    let um = [cos * fx.scale, sin * fx.scale, -sin * fx.scale_y, cos * fx.scale_y];
                    let (rx, ry) = (gx0 - cx, gy0 - cy);
                    (
                        [cx + fx.dx * k + um[0] * rx + um[2] * ry, cy + fx.dy * k + um[1] * rx + um[3] * ry],
                        [um[0] * w_px, um[1] * w_px, um[2] * h_px, um[3] * h_px],
                    )
                } else {
                    ([gx0, gy0], [w_px, 0.0, 0.0, h_px])
                };
                let (o, m) = place(o_unit, m_unit);
                if !(o[0].is_finite() && o[1].is_finite() && m.iter().all(|v| v.is_finite())) {
                    continue;
                }
                let (c0, c_lit, sw_val) =
                    if sweep.is_some() { slug_sweep(unlit, lit, ks, s.rtl) } else { (unlit, unlit, 0.0) };
                let g = Prim::Slug { o, m, header: entry.header, color: c0, lit: c_lit, sweep: sw_val };
                if clip.intersects(&g.bounds()) {
                    out.push(g);
                }
                continue;
            }

            let Some(&(gx, gy, uv)) = p.glyphs.get(j) else { continue };
            if !moved && !turned && !has_halo {
                glyph_swept_in(clip, x + gx, y + gy, uv, unlit, lit, ks, s.rtl, out);
                continue;
            }
            // The raster: as laid out, or at the nearest whole-px size to the larger scale about
            // the unit's centre (where this glyph's line has its body); `key`: its slot.
            let body = s.base as f32 - size * 0.35;
            let px = if moved { (size * fx.scale.max(fx.scale_y)).round().max(1.0) } else { size };
            let r = px / size;
            let q = if px == size { p.q } else { size_step(px) };
            let cu = u.filter(|_| moved).map_or(s.pen, |u| centre[u]);
            let pen = cu + (s.pen - cu) * r;
            let (whole, phase) = pen_cell(pen);
            let (gpos, uv) = if px == size {
                (((x + gx) as f32, (y + gy) as f32), uv)
            } else {
                let Some(slot) = self.slot(s.fam, s.face, s.id, q, phase) else { continue };
                let base = body + (s.base as f32 - s.rise - body) * r;
                (((x + whole + slot.bx) as f32, y as f32 + base + slot.by as f32), slot.uv)
            };
            // The rest of the scale, then the unit's turn (clockwise), about its centre; then
            // the move; then the text's turn.
            let (o, m) = if moved {
                let (cx, cy) = (x as f32 + cu, y as f32 + body);
                let (sx, sy) = (fx.scale / r, fx.scale_y / r);
                let (sin, cos) = fx.rotate.to_radians().sin_cos();
                let m = [cos * sx, sin * sx, -sin * sy, cos * sy];
                let (rx, ry) = (gpos.0 - cx, gpos.1 - cy);
                ([cx + fx.dx * k + m[0] * rx + m[2] * ry, cy + fx.dy * k + m[1] * rx + m[3] * ry], m)
            } else {
                ([gpos.0, gpos.1], [1.0, 0.0, 0.0, 1.0])
            };
            let (o, m) = place(o, m);
            // The glow, then the border over it, both under every glyph.
            for (hr, fg, is_outline) in [(glow_r, fx.glow_fg, false), (outline_r, fx.outline_fg, true)] {
                if hr <= 0.05 || fg[3] * unlit[3] <= 1.0 / 255.0 {
                    continue;
                }
                let pad = sdf_pad(hr);
                if let Some(h) = self.sdf_slot(s.fam, s.face, s.id, q, phase, pad) {
                    let m_pad = (hr.ceil() as i32 + 1).min(pad);
                    let trim = pad - m_pad;
                    let sub_uv = Rect::new(h.uv.x + trim, h.uv.y + trim, h.uv.w - 2 * trim, h.uv.h - 2 * trim);
                    if sub_uv.is_empty() {
                        continue;
                    }
                    let g = m_pad as f32;
                    let ho = [o[0] - (m[0] + m[2]) * g, o[1] - (m[1] + m[3]) * g];
                    let mut hc = fg;
                    hc[3] *= unlit[3];
                    let mode = if is_outline {
                        GlyphMode::Outline { radius: hr, pad: pad as f32 }
                    } else {
                        GlyphMode::Glow { radius: hr, pad: pad as f32 }
                    };
                    let halo = Prim::GlyphXf { o: ho, m, uv: sub_uv, color: hc, lit: hc, sweep: 0.0, mode };
                    if clip.intersects(&halo.bounds()) {
                        halos.push(halo);
                    }
                }
            }
            if !moved && !turned {
                glyph_swept_in(clip, gpos.0 as i32, gpos.1 as i32, uv, unlit, lit, ks, s.rtl, out);
                continue;
            }
            let g = Prim::GlyphXf { o, m, uv, color: unlit, lit, sweep: ks, mode: GlyphMode::Coverage };
            if clip.intersects(&g.bounds()) {
                out.push(g);
            }
        }
        if !halos.is_empty() {
            out.splice(start..start, halos);
        }
    }

    /// Single-tile AA-EDT unsigned distance field for glyph `(fam, face, id, q, phase)`, padded
    /// by `pad` px on every side. Shared across `u-glow`, `u-outline`, and every continuous
    /// radius within the bucket (`sdf_pad`).
    #[allow(clippy::too_many_arguments)]
    fn sdf_slot(&mut self, fam: u8, face: u8, id: GlyphId, q: u32, phase: u8, pad: i32) -> Option<Slot> {
        if pad <= 0 || pad > u8::MAX as i32 {
            return None;
        }
        let key: SdfKey = ((fam, face, id.0 as u32, q, phase), pad as u8);
        if let Some(&s) = self.glows.get(&key) {
            return self.hit(s);
        }
        let base = self.slot(fam, face, id, q, phase)?;
        if base.uv.w <= 0 || base.uv.h <= 0 {
            self.glows.insert(key, None);
            return None;
        }
        let (w, h) = (base.uv.w + 2 * pad, base.uv.h + 2 * pad);
        let len = (w as usize).checked_mul(h as usize)?;
        if self.halo.buf.len() < len {
            self.halo.buf.resize(len, 0.0);
        }
        self.halo.buf[..len].fill(0.0);
        let bw = base.uv.w as usize;
        for yy in 0..base.uv.h {
            let src_row = ((base.uv.y + yy) * ATLAS + base.uv.x) as usize;
            let dst_row = ((yy + pad) * w + pad) as usize;
            for (&v, dst) in self.atlas[src_row..src_row + bw].iter().zip(&mut self.halo.buf[dst_row..dst_row + bw]) {
                *dst = v as f32 / 255.0;
            }
        }
        self.halo.sdf(w, h, pad);
        let slot = self.alloc(w, h).map(|(ox, oy)| {
            let wu = w as usize;
            for yy in 0..h {
                let src_row = yy as usize * wu;
                let dst_row = ((oy + yy) * ATLAS + ox) as usize;
                for (&u, dst) in
                    self.halo.full_d2[src_row..src_row + wu].iter().zip(&mut self.atlas[dst_row..dst_row + wu])
                {
                    *dst = (u * 255.0 + 0.5) as u8;
                }
            }
            let uv = Rect::new(ox, oy, w, h);
            self.wrote(uv);
            Slot { uv, bx: base.bx - pad, by: base.by - pad }
        });
        self.glows.insert(key, slot);
        slot
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn halo_slot(&mut self, fam: u8, face: u8, id: GlyphId, q: u32, phase: u8, r: i32, kind: Halo) -> Option<Slot> {
        let _ = kind;
        if r <= 0 {
            return None;
        }
        self.sdf_slot(fam, face, id, q, phase, sdf_pad((r as f32).min(32.0)))
    }
}

/// A text's units: its words (`words`) or its chars, each with the time it is sung from and
/// to. `timing` is spans `(first char, from, to)` in order, each lasting to the next one's first
/// char (chars before the first belong to it); none: one span at 0. Words are cut where lines
/// break (at spaces, around a CJK char, never before closing punctuation); chars are every char
/// but a space. A span cut into several units shares its time out by its chars (spaces take none). Chars count as in
/// `Para::chars` (`\r` not counted).
pub fn units(text: &str, words: bool, timing: &[(u32, f32, f32)]) -> Vec<(std::ops::Range<u32>, f32, f32)> {
    let cs: Vec<char> = text.chars().filter(|c| *c != '\r').collect();
    let n = cs.len() as u32;
    let mut spans: Vec<(u32, u32, f32, f32)> = Vec::with_capacity(timing.len().max(1));
    if timing.is_empty() {
        spans.push((0, n, 0.0, 0.0));
    }
    for (i, &(a, t0, t1)) in timing.iter().enumerate() {
        let a = if i == 0 { 0 } else { a.min(n) };
        let b = timing.get(i + 1).map_or(n, |s| s.0.min(n)).max(a);
        spans.push((a, b, t0, t1));
    }
    let space = |c: char| c.is_whitespace();
    let mut out = Vec::new();
    for (a, b, t0, t1) in spans {
        // Time goes to the span's chars that are not spaces.
        let sung = |c: u32| cs[a as usize..c as usize].iter().filter(|c| !space(**c)).count() as f32;
        let len = sung(b).max(1.0);
        let at = |c: u32| t0 + (t1 - t0) * sung(c) / len;
        let mut c = a;
        while c < b {
            if space(cs[c as usize]) {
                c += 1;
                continue;
            }
            let mut e = c + 1;
            if words && !is_cjk(cs[c as usize]) {
                while e < b && !space(cs[e as usize]) && !is_cjk(cs[e as usize]) {
                    e += 1;
                }
            }
            // Closing punctuation stays with what it closes.
            while e < b && no_break_before(cs[e as usize]) {
                e += 1;
            }
            out.push((c..e, at(c), at(e)));
            c = e;
        }
    }
    out
}

/// Work a `Text` did since it was made (diagnostics, tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextCounts {
    /// Glyphs, halos, icons and shapes rasterized into the atlas.
    pub rasterized: u64,
    /// Paragraphs laid out (cache misses).
    pub laid_out: u64,
    /// Intrinsic measurements made (cache misses).
    pub measured: u64,
}

pub struct Text {
    families: Vec<Family>,
    /// The family chosen over the default ones (`set_font`), first in the fallback order.
    font: Option<String>,
    pub(crate) atlas: Vec<u8>,
    pub(crate) slug: Option<crate::render::slug::SlugAtlas>,
    slots: HashMap<(u8, u8, u32, u32, u8), Option<Slot>>,
    /// Single-tile AA-EDT SDF halos (`sdf_slot`): a slot's key and padding bucket.
    glows: HashMap<SdfKey, Option<Slot>>,
    /// Reusable scratch buffers for AA-EDT SDF generation (`sdf_slot`).
    halo: HaloScratch,
    icons: HashMap<IconKey, Option<Slot>>,
    /// Vector shapes by (digest, px).
    shapes: HashMap<(u64, u32), Option<ShapeTile>>,
    /// The ink bounds and tile origin of each knocked-out mark, as rasterized.
    marks: HashMap<IconKey, ([f32; 4], [i32; 2])>,
    runs: StrCache<Key, Rc<Para>>,
    measures: StrCache<Key, Measurement>,
    /// Texts shaped, by weight (`shaped`): in ems, for every size and width.
    shaped: StrCache<u16, Rc<shape::Shaped>>,
    shaper: shape::Shaper,
    /// Largest glyph extent in ems per text/weight, independent of size, wrapping and atlas UVs.
    ink_spans: HashMap<u16, HashMap<String, f32>>,
    ink_count: usize,
    /// Reuse curve extents across different strings, including when the text cache rolls over.
    ink_glyphs: HashMap<(u8, u8, u16), f32>,
    /// The face each (char, weight) falls back to (`pick_cluster`).
    picks: HashMap<(char, u16), Pick>,
    /// Whether the named system families have joined the fallback chain.
    system_chain: bool,
    pages: [Page; PAGES],
    /// The page being filled.
    cur: usize,
    /// Frames since start (`between_frames`): a page used in this one is not evicted.
    frame: u64,
    /// Pages evicted while elements showed glyphs from them (`take_stale`).
    stale: u64,
    /// Pages evicted since start (diagnostics).
    #[cfg(test)]
    pub(crate) evictions: u64,
    /// Atlas regions written since the backend last took them (`take_uploads`).
    uploads: Vec<Rect>,
    /// Set when the atlas was reset: every cached paragraph and every text element is stale.
    pub(crate) reset: bool,
    /// Resets since start (diagnostics).
    #[cfg(test)]
    pub(crate) resets: u64,
    pub(crate) stats_rasterized: u64,
    pub(crate) stats_laid_out: u64,
    pub(crate) stats_measured: u64,
}

pub fn is_cjk_char(c: char) -> bool {
    is_cjk(c)
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF | 0x2E80..=0x2FDF | 0x3000..=0x30FF | 0x3100..=0x31FF | 0x3200..=0x9FFF |
        0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF)
}

impl Text {
    /// Entry counts of growable caches (leak checks): slots, icons, runs+old, atlas-independent metrics.
    pub fn sizes(&self) -> [usize; 4] {
        [
            self.slots.len(),
            self.icons.len(),
            self.runs.len(),
            self.measures.len() + self.shaped.len() + self.ink_count + self.ink_glyphs.len() + self.picks.len(),
        ]
    }
    /// The text system with the default chain.
    ///
    /// # Panics
    ///
    /// When no font loads at all; `platform::run` reports that as an `Error` before it makes one.
    pub fn new() -> Self {
        let (families, system_chain) = families();
        assert!(!families.is_empty(), "no usable font");
        Text {
            families,
            system_chain,
            font: None,
            atlas: vec![0; (ATLAS * ATLAS) as usize],
            slug: None,
            slots: HashMap::default(),
            glows: HashMap::default(),
            halo: HaloScratch::default(),
            icons: HashMap::default(),
            shapes: HashMap::default(),
            marks: HashMap::default(),
            runs: StrCache::new(),
            measures: StrCache::new(),
            shaped: StrCache::new(),
            shaper: Default::default(),
            ink_spans: HashMap::default(),
            ink_count: 0,
            ink_glyphs: HashMap::default(),
            picks: Default::default(),
            pages: [Page::EMPTY; PAGES],
            cur: 0,
            frame: 1,
            stale: 0,
            #[cfg(test)]
            evictions: 0,
            uploads: Vec::new(),
            reset: false,
            #[cfg(test)]
            resets: 0,
            stats_rasterized: 0,
            stats_laid_out: 0,
            stats_measured: 0,
        }
    }

    /// Puts an installed family (`font_scan::system_fonts`) first, ahead of the default ones,
    /// which still give what it lacks (CJK in a Latin font, symbols); `None`: the defaults alone.
    /// Every cached glyph, run and measure is dropped. False, and nothing changes, when no
    /// upright face of `family` loads.
    pub(crate) fn set_font(&mut self, family: Option<&str>) -> bool {
        if self.font.as_deref() == family {
            return true;
        }
        let first = match family {
            None => None,
            Some(name) => {
                let fam = scanned_family(name);
                if fam.faces.is_empty() {
                    return false;
                }
                Some(fam)
            }
        };
        let (mut families, system_chain) = families();
        self.system_chain = system_chain;
        families.splice(0..0, first);
        self.families = families;
        self.font = family.map(str::to_owned);
        self.start_over();
        if let Some(slug) = &mut self.slug {
            slug.clear();
        }
        self.measures.clear();
        self.shaped.clear();
        self.shaper.clear();
        self.ink_spans.clear();
        self.ink_count = 0;
        self.ink_glyphs.clear();
        self.picks.clear();
        true
    }

    /// The chosen family (`set_font`).
    pub fn font(&self) -> Option<&str> {
        self.font.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn counts(&self) -> TextCounts {
        TextCounts { rasterized: self.stats_rasterized, laid_out: self.stats_laid_out, measured: self.stats_measured }
    }

    /// Atlas pixels or Slug curve data written that no backend has taken yet.
    pub fn has_uploads(&self) -> bool {
        !self.uploads.is_empty() || self.slug.as_ref().is_some_and(|s| s.has_dirty())
    }

    /// The whole atlas and Slug curve buffer go to the backend again (new backend, device loss).
    pub(crate) fn reupload_all(&mut self) {
        self.uploads.clear();
        self.uploads.push(Rect::new(0, 0, ATLAS, ATLAS));
        if let Some(slug) = &mut self.slug {
            slug.reupload_all();
        }
    }

    pub(crate) fn take_uploads(&mut self) -> Vec<Rect> {
        std::mem::take(&mut self.uploads)
    }

    /// Conservative glyph overhang beyond the paragraph's local primitive-culling box.
    /// Compute curve bounds once per text/weight; no rasterization or atlas lookup. A glyph
    /// intersecting that box cannot reach farther than its full ink extent outside it.
    pub(crate) fn ink_margin(&mut self, text: &str, weight: u16, size: f32) -> i32 {
        let span = match self.ink_spans.get(&weight).and_then(|m| m.get(text)).copied() {
            Some(span) => span,
            None => {
                let mut span = 0.0_f32;
                // The glyphs the text is shaped into; truncation can append an ellipsis which was
                // not in the input.
                let clean = without_cr(text);
                let (sh, ell) = (self.shaped(&clean, weight), self.shaped("…", weight));
                for g in sh.glyphs.iter().chain(&ell.glyphs) {
                    let (family, face, id) = (g.fam, g.face, GlyphId(g.id));
                    let key = (family, face, id.0);
                    let extent = match self.ink_glyphs.get(&key).copied() {
                        Some(extent) => extent,
                        None => {
                            let kept = &self.families[family as usize].faces[face as usize];
                            let extent =
                                kept.font.outline(id).and_then(|o| outline_bounds(&o)).map_or(0.0, |b| {
                                    (b.max.x - b.min.x).abs().max((b.max.y - b.min.y).abs()) / kept.upem
                                });
                            if self.ink_glyphs.len() >= RUN_CAP {
                                self.ink_glyphs.clear();
                            }
                            self.ink_glyphs.insert(key, extent);
                            extent
                        }
                    };
                    span = span.max(extent);
                }
                if self.ink_count >= RUN_CAP {
                    self.ink_spans.clear();
                    self.ink_count = 0;
                }
                self.ink_spans.entry(weight).or_default().insert(text.to_owned(), span);
                self.ink_count += 1;
                span
            }
        };
        // Raster sizes round to quarter pixels; pixel bounds round both edges outward.
        let size = (size.max(0.0) * SIZE_STEPS).ceil() / SIZE_STEPS;
        (span * size).ceil() as i32 + 2
    }

    /// `t` (no `\r`) shaped at `weight`, from the cache when it was shaped before.
    fn shaped(&mut self, t: &str, weight: u16) -> Rc<shape::Shaped> {
        if let Some(sh) = self.shaped.get(weight, t) {
            return sh;
        }
        let pick = &mut |families: &mut Vec<Family>, g: &str, first| {
            pick_cluster(families, &mut self.picks, &mut self.system_chain, g, first, weight)
        };
        let sh = Rc::new(self.shaper.shape(&mut self.families, t, pick));
        self.shaped.insert(weight, t.to_owned(), sh.clone());
        sh
    }

    /// Primitives of a vector shape `size` px square, centred on (cx, cy) by its ink:
    /// resolution-independent Slug curves above `SLUG_SHAPE_MIN_PX`, A8 atlas tiles up to it.
    pub(crate) fn shape_prims(
        &mut self,
        shape: &crate::vector::Shape,
        size: f32,
        cx: f32,
        cy: f32,
        color: Color,
        out: &mut Vec<Prim>,
    ) {
        if size > SLUG_SHAPE_MIN_PX {
            if !size.is_finite()
                || !cx.is_finite()
                || !cy.is_finite()
                || shape.is_empty()
                || !shape.view.is_finite()
                || shape.view <= 0.0
            {
                return;
            }
            let Some(entry) =
                self.slug.get_or_insert_with(crate::render::slug::SlugAtlas::new).shape(shape.key, || {
                    let mut v = Vec::new();
                    shape.to_quad_curves(&mut v);
                    (!v.is_empty()).then_some(v)
                })
            else {
                return;
            };
            let sc = size / shape.view;
            let w_px = (entry.bounds[2] - entry.bounds[0]) * sc;
            let h_px = (entry.bounds[3] - entry.bounds[1]) * sc;
            if !(w_px.is_finite() && h_px.is_finite() && w_px > 0.0 && h_px > 0.0) {
                return;
            }
            let o = [cx - w_px * 0.5, cy - h_px * 0.5];
            let m = [w_px, 0.0, 0.0, h_px];
            out.push(Prim::Slug { o, m, header: entry.header, color, lit: color, sweep: 0.0 });
            return;
        }
        let px = size.round().clamp(1.0, 1024.0) as u32;
        let key = (shape.key, px);
        let hit = match self.shapes.get(&key) {
            Some(&v) => {
                if let Some((s, _)) = v {
                    self.touch(page_mask(s.uv));
                }
                v
            }
            None => {
                let t = crate::vector::rasterize(shape, px);
                let v = if t.ink[2] > t.ink[0] {
                    // Only the ink goes in the atlas.
                    let (x0, y0) = (t.ink[0] as i32, t.ink[1] as i32);
                    let (w, h) = (t.ink[2] as i32 - x0, t.ink[3] as i32 - y0);
                    self.alloc(w, h).map(|(ox, oy)| {
                        for y in 0..h {
                            let d = ((oy + y) * ATLAS + ox) as usize;
                            let s = ((y0 + y) as u32 * t.px + x0 as u32) as usize;
                            self.atlas[d..d + w as usize].copy_from_slice(&t.a8[s..s + w as usize]);
                        }
                        let uv = Rect::new(ox, oy, w, h);
                        self.wrote(uv);
                        (Slot { uv, bx: x0, by: y0 }, t.ink)
                    })
                } else {
                    None
                };
                self.shapes.insert(key, v);
                v
            }
        };
        let Some((slot, ink)) = hit else { return };
        // The ink's own centre on (cx, cy), as an icon's.
        let x = (cx - (ink[2] - ink[0]) * 0.5).round() as i32;
        let y = (cy - (ink[3] - ink[1]) * 0.5).round() as i32;
        out.push(Prim::Glyph { x, y, uv: slot.uv, color });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mark_prims(
        &mut self,
        icon: Icon,
        cut: Option<(Icon, u8)>,
        size: f32,
        cx: f32,
        cy: f32,
        color: Color,
        out: &mut Vec<Prim>,
    ) {
        if let Some((uv, ink, origin)) = self.mark(icon, cut, size) {
            let icx = (ink[0] + ink[2]) * 0.5;
            let icy = (ink[1] + ink[3]) * 0.5;
            let x = (cx - icx).round() as i32 + origin[0];
            let y = (cy - icy).round() as i32 + origin[1];
            out.push(Prim::Glyph { x, y, uv, color });
        }
    }

    fn metrics(&self, style: &TextStyle) -> (f32, f32) {
        self.primary(style.weight).ascent_descent(style.size)
    }

    /// The face a line is laid out by: the first family's, nearest `weight`.
    fn primary(&self, weight: u16) -> &Face {
        let (fam, face) = primary_pick(&self.families, weight);
        &self.families[fam as usize].faces[face as usize]
    }

    /// The first family's measures at em size `size` (px) and `weight`: what a line of text is
    /// laid out by, and where its capitals and lowercase stand.
    pub fn font_metrics(&self, size: f32, weight: u16) -> FontMetrics {
        let face = self.primary(weight);
        let (ascent, descent) = face.ascent_descent(size);
        let ink = |c: char| {
            let id = face.font.glyph_id(c);
            face.font.outline(id).map_or(0.0, |o| (o.bounds.max.y - o.bounds.min.y).abs() * size / face.upem)
        };
        FontMetrics { ascent, descent, cap_height: ink('H'), x_height: ink('x') }
    }
}

impl Default for Text {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod exact_bounds {
    /// Noto Sans' bold `y`: no coverage where it has no ink (between its arms at the top, the
    /// bottom-right corner). Through ab_glyph's own bounds those pixels carried a flat leak.
    #[test]
    fn bold_variable_glyph_has_a_clean_tile() {
        let Some(dir) = std::env::var_os("NOVA_FONTS_DIR") else {
            eprintln!("skipped: NOVA_FONTS_DIR not set");
            return;
        };
        let path = std::path::Path::new(&dir).join("NotoSans-VF.ttf");
        let path = path.to_str().unwrap();
        if !std::path::Path::new(path).is_file() {
            eprintln!("skipped: no {path}");
            return;
        }
        use ab_glyph::Font;
        let faces = super::load_variable(path, &[700]);
        let f = &faces[0].font;
        let render = |og: ab_glyph::OutlinedGlyph| {
            let b = og.px_bounds();
            let (w, h) = (b.width() as usize, b.height() as usize);
            let mut buf = vec![0f32; w * h];
            og.draw(|x, y, v| buf[y as usize * w + x as usize] = v);
            [buf[w / 2], buf[(h - 1) * w + w - 1]]
        };
        for px in [14u32, 20, 28, 36] {
            let g = f.glyph_id('y').with_scale_and_position(super::em(f, px as f32), ab_glyph::point(0.0, 0.0));
            let old = render(f.outline_glyph(g.clone()).unwrap());
            let new = render(super::outline_exact(f, g).unwrap());
            eprintln!("px {px}: ab_glyph bounds {old:.3?}  exact bounds {new:.3?}");
            for v in new {
                assert!(v < 0.02, "px {px}: coverage {v} where the y has no ink");
            }
        }
    }
}

#[cfg(test)]
mod drag_atlas {

    /// A resize of a page of large text: four lines of mixed CJK / Latin at a size sweeping 24 -> 36 px
    /// over 400 frames. The atlas must hold the whole drag without starting over.
    #[test]
    fn a_fluid_resize_fits_in_the_atlas() {
        let Some(dir) = std::env::var_os("NOVA_FONTS_DIR").map(std::path::PathBuf::from) else {
            eprintln!("skipped: NOVA_FONTS_DIR not set");
            return;
        };
        if !dir.join("NotoSans-VF.ttf").is_file() {
            eprintln!("skipped: no bundled fonts");
            return;
        }
        // Not through NOVAUI_FONTS: the variable is process-wide and the other tests of this
        // binary build their own Text at the same time.
        let mut t = super::Text::new();
        t.families = super::load_bundled(&dir);
        let lines = [
            "夜明けの空に 光る星を 数えてた daydream",
            "Every single day I think of you, yeah",
            "君がいた季節 忘れないよ 사랑해 영원히",
            "insane dream — 拂晓 HOYO-MiX 2026",
        ];
        let (t0, mut peak) = (std::time::Instant::now(), 0usize);
        // Starting over between frames is fine; a frame filling the atlas half-way is not.
        let (mut mid, mut t_mid) = (0, 0);
        for f in 0..400 {
            let size = 24.0 + 12.0 * f as f32 / 399.0;
            for (k, l) in lines.iter().enumerate() {
                let st = super::TextStyle { size, line: size * 1.4, weight: if k == 0 { 700 } else { 400 } };
                let _ = t.layout(l, &st, 0, 0, super::Align::Start);
            }
            peak = peak.max(t.slots.len());
            let before = t.resets;
            t.between_frames();
            mid += before - t_mid;
            t_mid = t.resets;
        }
        eprintln!(
            "400 frames: {:.1} ms total, peak slots {peak}, resets {}",
            t0.elapsed().as_secs_f64() * 1e3,
            t.resets
        );
        assert_eq!(mid, 0, "the atlas filled in the middle of a frame");
    }

    /// A long lyric whose units glow and scale, each at its own scale, over 300 frames: far more
    /// tiles than the atlas holds over the run, a frame's worth at a time. The pages used
    /// longest ago make room; the atlas never starts over.
    #[test]
    fn a_long_glowing_lyric_at_several_scales_does_not_reset_the_atlas() {
        let Some(dir) = std::env::var_os("NOVA_FONTS_DIR").map(std::path::PathBuf::from) else {
            eprintln!("skipped: NOVA_FONTS_DIR not set");
            return;
        };
        if !dir.join("NotoSans-VF.ttf").is_file() {
            eprintln!("skipped: no bundled fonts");
            return;
        }
        let mut t = super::Text::new();
        t.families = super::load_bundled(&dir);
        let lines = [
            "夜明けの空に 光る星を 数えてた",
            "君がいた季節 忘れないよ",
            "風が吹いて 花が散って 春が終わる",
            "遠い街の灯り ひとつずつ消えて",
            "Every single day I think of you",
            "사랑해 영원히 너와 함께",
            "拂晓的光 照亮回家的路",
            "雨上がりの道 二人で歩いた",
        ];
        let st = super::TextStyle { size: 32.0, line: 44.0, weight: 400 };
        let clip = super::Rect::new(0, 0, 4096, 4096);
        let mut out = Vec::new();
        for f in 0..300u32 {
            for l in &lines {
                let p = t.layout(l, &st, 0, 0, super::Align::Start);
                let n = p.chars.iter().max().map_or(0, |&c| c + 1);
                let units = crate::style::Units {
                    chars: (0..n).map(|c| c..c + 1).collect(),
                    fx: (0..n)
                        .map(|u| crate::style::UnitFx {
                            scale: 1.0 + 0.04 * ((f / 4 + u % 3) % 16) as f32,
                            glow: 6.0,
                            glow_fg: [1.0; 4],
                            ..Default::default()
                        })
                        .collect(),
                };
                out.clear();
                t.prims_units(&p, 0, 0, [1.0; 4], None, &units, (0.0, [0.0; 2]), 1.0, clip, &mut out);
                assert!(!out.is_empty());
            }
            t.between_frames();
        }
        eprintln!("300 frames: {} slots, {} evictions, {} resets", t.slots.len(), t.evictions, t.resets);
        assert!(t.evictions > 0, "the lyric fits in the atlas: the test does not fill it");
        assert_eq!(t.resets, 0, "the atlas started over");
    }
}

#[cfg(test)]
mod scripts {
    //! Lines of the scripts shaping exists for (Arabic, Hebrew, Devanagari, Thai), laid out with
    //! the bundled Noto fonts and drawn from the atlas: right where per-char layout was wrong.
    use super::{Align, Para, Text, TextStyle, ATLAS};
    use ab_glyph::Font;

    /// A `Text` over the bundle, with its script fonts; `None` (skipped) without them.
    fn bundled() -> Option<Text> {
        let Some(dir) = std::env::var_os("NOVA_FONTS_DIR").map(std::path::PathBuf::from) else {
            eprintln!("skipped: NOVA_FONTS_DIR not set");
            return None;
        };
        if !super::BUNDLED_SCRIPTS.iter().all(|f| dir.join(f).is_file()) {
            eprintln!("skipped: the bundle has no script fonts");
            return None;
        }
        let mut t = Text::new();
        t.families = super::load_bundled(&dir);
        Some(t)
    }

    fn line(t: &mut Text, s: &str) -> std::rc::Rc<Para> {
        t.layout(s, &TextStyle { size: 40.0, line: 60.0, weight: 400 }, 0, 0, Align::Start)
    }

    /// The paragraph's glyphs drawn from the atlas (coverage, the most of overlapping glyphs).
    fn draw(t: &Text, p: &Para, only: impl Fn(usize) -> bool) -> (usize, Vec<u8>) {
        let (w, h) = (p.w.max(1) as usize + 64, p.h.max(1) as usize + 64);
        let mut img = vec![0u8; w * h];
        for &(gx, gy, uv) in p.glyphs.iter().enumerate().filter(|(i, _)| only(*i)).map(|(_, g)| g) {
            for y in 0..uv.h {
                for x in 0..uv.w {
                    let (px, py) = (gx + x + 32, gy + y + 32);
                    if px < 0 || py < 0 || px as usize >= w || py as usize >= h {
                        continue;
                    }
                    let v = t.atlas[((uv.y + y) * ATLAS + uv.x + x) as usize];
                    let d = &mut img[py as usize * w + px as usize];
                    *d = (*d).max(v);
                }
            }
        }
        (w, img)
    }

    /// The columns holding ink (any coverage of 64 or more), left to right.
    fn ink_columns(w: usize, img: &[u8]) -> Vec<usize> {
        (0..w).filter(|&x| img.iter().skip(x).step_by(w).any(|&v| v >= 64)).collect()
    }

    /// The clusters (their first chars), left to right.
    fn order(p: &Para) -> Vec<u32> {
        let mut g: Vec<(i32, u32)> = p.src.iter().zip(&p.chars).map(|(s, &c)| ((s.pen * 4.0) as i32, c)).collect();
        g.sort();
        let mut o: Vec<u32> = g.into_iter().map(|g| g.1).collect();
        o.dedup();
        o
    }

    /// Glyphs of no advance (marks, set on their letter by the font) and the glyph of their
    /// cluster each stands on.
    fn marks(p: &Para) -> Vec<(usize, usize)> {
        let is_mark = |i: usize| p.src[i].adv == 0.0;
        (0..p.glyphs.len())
            .filter(|&i| is_mark(i))
            .filter_map(|i| (0..p.glyphs.len()).find(|&b| !is_mark(b) && p.chars[b] == p.chars[i]).map(|b| (i, b)))
            .collect()
    }

    #[test]
    fn arabic_joins_its_letters_and_reads_right_to_left() {
        let Some(mut t) = bundled() else { return };
        // ب ي ت all join: drawn as one stroke, the first letter on the right.
        let s = "بيت";
        let p = line(&mut t, s);
        assert_eq!(order(&p), [2, 1, 0], "not right to left");
        let (w, img) = draw(&t, &p, |_| true);
        let cols = ink_columns(w, &img);
        let (a, b) = (cols[0], *cols.last().unwrap());
        let gaps: Vec<usize> = (a..=b).filter(|x| !cols.contains(x)).collect();
        assert!(gaps.is_empty(), "the word is broken at columns {gaps:?}: its letters do not join");
        // Each letter takes its joining form: the glyph it has alone is not drawn.
        for (c, ch) in s.chars().enumerate() {
            let face = &t.families[p.src[0].fam as usize].faces[p.src[0].face as usize].font;
            let alone = face.glyph_id(ch);
            let drawn = p.src.iter().zip(&p.chars).any(|(g, &k)| k == c as u32 && g.id == alone);
            assert!(!drawn, "char {c} drawn in its isolated form");
        }
        // In a left-to-right line, an Arabic word and the number after it read right to left as
        // one stretch: the number left of the word, its digits in their own order.
        let p = line(&mut t, "abc بيت 123");
        let o = order(&p);
        assert_eq!(o, [0, 1, 2, 8, 9, 10, 6, 5, 4], "{o:?}");
    }

    #[test]
    fn hebrew_reads_right_to_left_with_its_points_on_their_letters() {
        let Some(mut t) = bundled() else { return };
        // בְּרֵאשִׁית: bet with dagesh and sheva, resh with tsere, alef, shin with its dot and
        // hiriq, yod, tav; a letter and its points are one cluster.
        let p = line(&mut t, "בְּרֵאשִׁית");
        assert_eq!(order(&p), [10, 9, 6, 5, 3, 0], "the letters do not read right to left");
        // Every point stands over, in or under the letter it belongs to.
        let m = marks(&p);
        assert!(m.len() >= 4, "{} points placed as marks", m.len());
        for (i, b) in m {
            let (mk, l) = (p.glyphs[i], p.glyphs[b]);
            let mid = mk.0 + mk.2.w / 2;
            assert!(l.0 <= mid && mid <= l.0 + l.2.w, "a point at x {mid}, its letter spans {}..{}", l.0, l.0 + l.2.w);
        }
    }

    #[test]
    fn devanagari_sets_its_i_sign_before_the_consonant_and_joins_conjuncts() {
        let Some(mut t) = bundled() else { return };
        // कि: the sign of i (after क in the text) is drawn first, left of क.
        let p = line(&mut t, "कि");
        let face = &t.families[p.src[0].fam as usize].faces[p.src[0].face as usize].font;
        let ka = p.src.iter().position(|g| g.id == face.glyph_id('क')).expect("क is drawn");
        let sign = (0..p.glyphs.len()).find(|&i| i != ka).expect("the i sign is drawn");
        assert!(p.src[sign].pen < p.src[ka].pen, "the i sign is set after क");
        let (w, all) = draw(&t, &p, |_| true);
        let (_, alone) = draw(&t, &p, |i| i == sign);
        assert_eq!(ink_columns(w, &all)[0], ink_columns(w, &alone)[0], "the i sign is not the leftmost ink");
        // क्ष (ka, virama, ssa) is one conjunct glyph, not ka with a visible virama and ssa.
        let p = line(&mut t, "क्ष");
        assert_eq!(p.glyphs.len(), 1, "क्ष drawn as {} glyphs", p.glyphs.len());
    }

    #[test]
    fn thai_stacks_its_marks_and_breaks_between_words() {
        let Some(mut t) = bundled() else { return };
        // ที่: the tone mark stands above the vowel above the consonant, not on it.
        let p = line(&mut t, "ที่");
        let m = marks(&p);
        assert_eq!(m.len(), 2, "{} marks", m.len());
        let (mut a, mut b) = (p.glyphs[m[0].0], p.glyphs[m[1].0]);
        if b.1 < a.1 {
            std::mem::swap(&mut a, &mut b);
        }
        assert!(a.1 + a.2.h <= b.1 + 1, "the tone mark ({a:?}) overlaps the vowel ({b:?})");
        // Two words a line can only hold one of break at the space between them, neither cut.
        let st = TextStyle { size: 40.0, line: 60.0, weight: 400 };
        let one = t.measure("สวัสดี", &st, 0, 0).ink_w;
        let p = t.layout("สวัสดี ครับ", &st, one + 4, 0, Align::Start);
        assert_eq!((p.lines, p.truncated), (2, false));
        let top = p.src[0].base;
        let on = |first: bool| -> Vec<u32> {
            p.chars.iter().zip(&p.src).filter(|(_, s)| (s.base == top) == first).map(|(&c, _)| c).collect()
        };
        let (first, second) = (on(true), on(false));
        assert!(first.iter().all(|&c| c < 6) && second.iter().all(|&c| c >= 7), "{first:?} / {second:?}");
    }

    #[test]
    fn carets_stand_at_cluster_edges_in_their_direction() {
        let Some(mut t) = bundled() else { return };
        let st = TextStyle { size: 40.0, line: 60.0, weight: 400 };
        // Left to right: rising; right to left: falling, the end at the line's left.
        let c = t.carets("abc", &st);
        assert!(c.windows(2).all(|w| w[0] < w[1]), "{c:?}");
        let c = t.carets("שלום", &st);
        assert!(c.windows(2).all(|w| w[0] > w[1]), "{c:?}");
        assert!(c[4].abs() < 0.5, "{c:?}");
        // One cluster of two chars (क and its i sign): the caret before it at its left edge.
        let c = t.carets("कि", &st);
        assert_eq!(c.len(), 3);
        assert!(c[0].abs() < 0.5 && c[2] > c[0], "{c:?}");
    }
}

#[cfg(test)]
mod outline {
    /// A border is the glyph grown: every pixel within its width of the glyph is covered
    /// whole, the next one partly, past it nothing.
    #[test]
    fn a_glyph_grows_by_the_outline_width() {
        let (w, h) = (9, 9);
        let mut src = vec![0f32; 81];
        src[4 * 9 + 4] = 255.0;
        let out = super::grown(&src, w, h, 2);
        let at = |x: i32, y: i32| out[(y * w + x) as usize];
        assert_eq!(at(4, 4), 255.0);
        assert_eq!((at(6, 4), at(4, 2)), (255.0, 255.0), "two pixels out, whole");
        assert!(at(6, 6) > 0.0 && at(6, 6) < 255.0, "the corner, partly: {}", at(6, 6));
        assert_eq!((at(7, 4), at(8, 8)), (0.0, 0.0), "past the width, nothing");
    }

    /// AA-EDT SDF: exact Euclidean distances on solid ink, continuous subpixel offsets across
    /// partial coverage (including `c -> 0+` and `c = 0.5`), and thin strokes without solid ink.
    #[test]
    fn aa_edt_sdf_is_exact_and_subpixel_continuous() {
        let mut scratch = super::HaloScratch::default();
        let pad = 12;
        let pad_f = pad as f32;
        let to_d = |u: f32| (1.0 - u) * pad_f;

        // 1. Isolated solid pixel at (12, 12) in a 25x25 grid.
        let (w, h) = (25, 25);
        scratch.buf = vec![0.0; (w * h) as usize];
        scratch.buf[(12 * w + 12) as usize] = 1.0;
        scratch.sdf(w, h, pad);
        let at = |s: &super::HaloScratch, x: i32, y: i32| to_d(s.full_d2[(y * w + x) as usize]);
        assert!(at(&scratch, 12, 12).abs() < 1e-5);
        assert!((at(&scratch, 14, 12) - 2.0).abs() < 1e-5);
        assert!((at(&scratch, 14, 14) - 8.0_f32.sqrt()).abs() < 1e-5);
        assert_eq!(scratch.full_d2[(12 * w + 24) as usize], 0.0);

        // 2. Vertical edge with continuous subpixel coverage `c` at x = 5: d(6) = 2 - c.
        let (w, h) = (16, 5);
        let mut prev_d6 = f32::INFINITY;
        for c in [0.0, 0.01, 0.25, 0.49, 0.5, 0.51, 0.75, 0.99, 1.0] {
            scratch.buf = vec![0.0; (w * h) as usize];
            for y in 0..h {
                for x in 0..=4 {
                    scratch.buf[(y * w + x) as usize] = 1.0;
                }
                scratch.buf[(y * w + 5) as usize] = c;
            }
            scratch.sdf(w, h, pad);
            let d5 = to_d(scratch.full_d2[(2 * w + 5) as usize]);
            let d6 = to_d(scratch.full_d2[(2 * w + 6) as usize]);
            assert!((d5 - (1.0 - c)).abs() < 1e-5, "c={c}: d5={d5}");
            assert!((d6 - (2.0 - c)).abs() < 1e-5, "c={c}: d6={d6}");
            assert!(d6 < prev_d6, "c={c}: non-monotonic d6={d6} >= {prev_d6}");
            prev_d6 = d6;
        }

        // 3. Thin 1px horizontal stroke with no solid pixels (`c = 0.6` everywhere on row 6).
        let (w, h) = (13, 13);
        scratch.buf = vec![0.0; (w * h) as usize];
        scratch.buf[6 * w as usize..7 * w as usize].fill(0.6);
        scratch.sdf(w, h, pad);
        assert!((to_d(scratch.full_d2[(6 * w + 6) as usize]) - 0.4).abs() < 1e-5);
        assert!((to_d(scratch.full_d2[(7 * w + 6) as usize]) - 1.4).abs() < 1e-5);
        assert!((to_d(scratch.full_d2[(8 * w + 6) as usize]) - 2.4).abs() < 1e-5);

        // 4. Empty tile and degenerate dimensions produce zeros without panicking.
        scratch.buf = vec![0.0; (w * h) as usize];
        scratch.sdf(w, h, pad);
        assert!(scratch.full_d2[..(w * h) as usize].iter().all(|&u| u == 0.0));
        scratch.sdf(0, 0, pad);
        scratch.sdf(w, h, 0);
    }
}

#[cfg(test)]
mod halo_count {
    /// A halo written into the atlas counts as rasterized, as `TextCounts::rasterized` says (it
    /// was uploaded without being counted); one already kept does not count again.
    #[test]
    fn a_halo_counts_once_as_rasterized() {
        let Some(dir) = std::env::var_os("NOVA_FONTS_DIR").map(std::path::PathBuf::from) else {
            eprintln!("skipped: NOVA_FONTS_DIR not set");
            return;
        };
        if !dir.join("NotoSans-VF.ttf").is_file() {
            eprintln!("skipped: no bundled fonts");
            return;
        }
        let mut t = super::Text::new();
        t.families = super::load_bundled(&dir);
        let st = super::TextStyle { size: 24.0, line: 32.0, weight: 400 };
        let p = t.layout("A", &st, 0, 0, super::Align::Start);
        let s = p.src[0];
        let q = super::size_step(st.size);
        assert!(t.slot(s.fam, s.face, s.id, q, 0).is_some());
        let before = t.stats_rasterized;
        assert!(t.halo_slot(s.fam, s.face, s.id, q, 0, 4, super::Halo::Glow).is_some());
        assert_eq!(t.stats_rasterized, before + 1, "the halo");
        assert!(t.halo_slot(s.fam, s.face, s.id, q, 0, 4, super::Halo::Glow).is_some());
        assert_eq!(t.stats_rasterized, before + 1, "kept: nothing rasterized again");
    }

    /// Animating radius continuously across `[1.0, 10.0]` for both `Glow` and `Outline` shares
    /// one single SDF tile in the atlas while trimming `sub_uv` to each radius's active margin.
    #[test]
    fn continuous_glow_and_outline_share_one_sdf_tile() {
        let Some(dir) = std::env::var_os("NOVA_FONTS_DIR").map(std::path::PathBuf::from) else {
            eprintln!("skipped: NOVA_FONTS_DIR not set");
            return;
        };
        if !dir.join("NotoSans-VF.ttf").is_file() {
            eprintln!("skipped: no bundled fonts");
            return;
        }
        let mut t = super::Text::new();
        t.families = super::load_bundled(&dir);
        let st = super::TextStyle { size: 24.0, line: 32.0, weight: 400 };
        let p = t.layout("A", &st, 0, 0, super::Align::Start);
        let s = p.src[0];
        let (_, phase) = super::pen_cell(s.pen);
        let clip = super::Rect::new(0, 0, 1024, 1024);
        let before = t.stats_rasterized;
        let mut out = Vec::new();
        let mut first_w = None;
        let mut last_w = None;
        for step in 2..=20 {
            let r = step as f32 * 0.5;
            let units = crate::style::Units {
                chars: std::iter::once(0..1).collect(),
                fx: vec![crate::style::UnitFx {
                    glow: r,
                    glow_fg: [1.0; 4],
                    outline: r,
                    outline_fg: [1.0; 4],
                    ..Default::default()
                }],
            };
            out.clear();
            t.prims_units(&p, 64, 64, [1.0; 4], None, &units, (0.0, [0.0; 2]), 1.0, clip, &mut out);
            assert!(out.len() >= 3, "expected glow, outline, and glyph prims");
            match out[0] {
                super::Prim::GlyphXf { uv, mode: super::GlyphMode::Glow { radius, pad }, .. } => {
                    assert_eq!((radius, pad), (r, 12.0));
                    first_w.get_or_insert(uv.w);
                    last_w = Some(uv.w);
                }
                other => panic!("expected Glow GlyphXf first, got {other:?}"),
            }
            match out[1] {
                super::Prim::GlyphXf { mode: super::GlyphMode::Outline { radius, pad }, .. } => {
                    assert_eq!((radius, pad), (r, 12.0));
                }
                other => panic!("expected Outline GlyphXf second, got {other:?}"),
            }
        }
        assert!(first_w.unwrap() < last_w.unwrap(), "sub_uv should trim overdraw for smaller radii");
        assert!(t.halo_slot(s.fam, s.face, s.id, p.q, phase, 8, super::Halo::Outline).is_some());
        assert_eq!(t.stats_rasterized, before + 1, "all radii and both halo modes must share 1 SDF tile");
    }
}

#[cfg(test)]
mod slug_routing {
    /// Sweeping a mixed Latin + CJK heading from 96 px to 256 px over 200 frames routes every
    /// glyph through Slug curves with zero A8 atlas rasterizations and zero curve uploads after
    /// the initial frame.
    #[test]
    fn slug_fluid_resize_uses_zero_a8_atlas_tiles() {
        let mut t = super::Text::new();
        if let Some(dir) = std::env::var_os("NOVA_FONTS_DIR").map(std::path::PathBuf::from) {
            if dir.join("NotoSans-VF.ttf").is_file() {
                let bundled = super::load_bundled(&dir);
                if !bundled.is_empty() {
                    t.families = bundled;
                }
            }
        }
        let heading = "NovaUI 拂晓 — Fluid Display Heading 2026";
        let clip = super::Rect::new(0, 0, 16384, 4096);
        let mut out = Vec::new();
        for f in 0..200u32 {
            let size = 96.0 + 160.0 * f as f32 / 199.0;
            let st = super::TextStyle { size, line: size * 1.25, weight: 700 };
            let p = t.layout(heading, &st, 0, 0, super::Align::Start);
            assert!(p.glyphs.is_empty(), "frame {f}: large text must not allocate A8 glyph tiles");
            assert_eq!(p.pages, 0, "frame {f}: large text must not reference A8 atlas pages");
            out.clear();
            t.prims_para(&p, 0, 0, [1.0; 4], None, clip, &mut out);
            assert!(
                !out.is_empty() && out.iter().all(|pr| matches!(pr, super::Prim::Slug { .. })),
                "frame {f}: expected Prim::Slug primitives, got {}",
                out.len()
            );
            let dirty = t.slug.as_mut().and_then(|s| s.take_dirty());
            if f == 0 {
                assert!(dirty.is_some(), "frame 0 must mark Slug curve data dirty for upload");
            } else {
                assert!(dirty.is_none(), "frame {f}: fluid resize must not re-upload Slug curve data");
            }
            assert!(!t.has_uploads(), "frame {f}: no A8 or Slug uploads should remain pending");
            t.between_frames();
        }
        assert_eq!(t.stats_rasterized, 0, "fluid resize >= 96 px must use zero A8 atlas tiles");
        assert!(t.slug.as_ref().is_some_and(|s| s.entry_count() > 0), "Slug atlas must cache the heading glyphs");
    }
}
