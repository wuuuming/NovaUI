//! Band-accelerated quadratic Bézier outline engine (Eric Lengyel, *GPU-Centered Font Rendering
//! Directly from Glyph Outlines*, JCGT 2017).
//!
//! Each glyph or vector shape is stored once in a flat RGBA32F texel table (`SLUG_TEX_W` ×
//! `SLUG_TEX_H`) as normalized `[0, 1]^2` quadratic Bézier curves indexed by horizontal and
//! vertical spatial bands sorted descending by their far coordinate for early ray exit. Both
//! GPU shaders (`fs_slug`) and the CPU reference evaluator (`eval_coverage`) read this exact
//! layout, rendering crisp resolution-independent outlines under arbitrary affine transforms.

type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;

pub const SLUG_TEX_W: i32 = 1024;
pub const SLUG_TEX_H: i32 = 256;
pub const SLUG_TEX_SHIFT: u32 = 10;
pub const SLUG_CAP: usize = (SLUG_TEX_W * SLUG_TEX_H) as usize;

/// Maximum recursive de Casteljau subdivision depth when converting a cubic Bézier to quadratics.
const MAX_CUBIC_DEPTH: u32 = 6;
/// Reciprocal of `12 * sqrt(3)`: exact maximum deviation factor of a midpoint quadratic
/// approximating a cubic Bézier (`max_t |C(t) - Q(t)| = |p3 - 3 p2 + 3 p1 - p0| / (12 sqrt(3))`).
const INV_12_SQRT3: f32 = 1.0 / 20.784_61;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuadCurve {
    pub p0: [f32; 2],
    pub p1: [f32; 2],
    pub p2: [f32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlugEntry {
    /// Texel index of the metadata header inside the RGBA32F curve/band table.
    pub header: u32,
    /// Source-space (y-down) ink bounding box `[min_x, min_y, max_x, max_y]`.
    pub bounds: [f32; 4],
}

/// Shared RGBA32F curve and band table backing GPU and software Slug rendering.
pub struct SlugAtlas {
    data: Vec<[f32; 4]>,
    cursor: usize,
    dirty: Option<(i32, i32)>,
    reset: bool,
    glyphs: HashMap<(u8, u8, u32), Option<SlugEntry>>,
    shapes: HashMap<u64, Option<SlugEntry>>,
    scratch_norm: Vec<QuadCurve>,
    scratch_h: [Vec<(usize, f32)>; 8],
    scratch_v: [Vec<(usize, f32)>; 8],
}

impl Default for SlugAtlas {
    fn default() -> Self {
        Self::new()
    }
}

impl SlugAtlas {
    pub fn new() -> Self {
        Self {
            data: Vec::new(),
            cursor: 0,
            dirty: None,
            reset: false,
            glyphs: HashMap::default(),
            shapes: HashMap::default(),
            scratch_norm: Vec::new(),
            scratch_h: std::array::from_fn(|_| Vec::new()),
            scratch_v: std::array::from_fn(|_| Vec::new()),
        }
    }

    pub fn data(&self) -> &[[f32; 4]] {
        &self.data
    }

    pub fn take_dirty(&mut self) -> Option<(i32, i32)> {
        self.dirty.take()
    }

    pub fn has_dirty(&self) -> bool {
        self.dirty.is_some()
    }

    pub fn reupload_all(&mut self) {
        if self.cursor == 0 {
            self.dirty = None;
            return;
        }
        let rows = self.cursor.div_ceil(SLUG_TEX_W as usize).clamp(1, SLUG_TEX_H as usize) as i32;
        self.dirty = Some((0, rows));
    }

    pub fn take_reset(&mut self) -> bool {
        std::mem::take(&mut self.reset)
    }

    pub fn has_reset(&self) -> bool {
        self.reset
    }

    pub fn clear(&mut self) {
        let had = self.cursor > 0 || !self.glyphs.is_empty() || !self.shapes.is_empty();
        if self.cursor > 0 {
            self.data[..self.cursor].fill([0.0; 4]);
        }
        self.glyphs.clear();
        self.shapes.clear();
        self.cursor = 0;
        self.dirty = None;
        if had {
            self.reset = true;
        }
    }

    #[cfg(test)]
    pub fn entry_count(&self) -> usize {
        self.glyphs.len() + self.shapes.len()
    }

    pub fn glyph(&mut self, key: (u8, u8, u32), build: impl FnOnce() -> Option<Vec<QuadCurve>>) -> Option<SlugEntry> {
        if let Some(&entry) = self.glyphs.get(&key) {
            return entry;
        }
        let entry = build().and_then(|curves| self.insert_curves(&curves));
        self.glyphs.insert(key, entry);
        entry
    }

    pub fn shape(&mut self, key: u64, build: impl FnOnce() -> Option<Vec<QuadCurve>>) -> Option<SlugEntry> {
        if let Some(&entry) = self.shapes.get(&key) {
            return entry;
        }
        let entry = build().and_then(|curves| self.insert_curves(&curves));
        self.shapes.insert(key, entry);
        entry
    }

    /// Computes exact ink bounds for `curves`, normalizes them to `[0, 1]^2`, packs horizontal
    /// and vertical band lists plus curve texels into the table, and returns the entry handle.
    pub fn insert_curves(&mut self, curves: &[QuadCurve]) -> Option<SlugEntry> {
        if curves.is_empty() {
            return None;
        }

        let (mut min_x, mut min_y, mut max_x, mut max_y) =
            (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        let mut finite_count = 0usize;
        for c in curves {
            if !curve_is_finite(c) {
                continue;
            }
            let (lx, hx) = quad_bounds_1d(c.p0[0], c.p1[0], c.p2[0]);
            let (ly, hy) = quad_bounds_1d(c.p0[1], c.p1[1], c.p2[1]);
            min_x = min_x.min(lx);
            max_x = max_x.max(hx);
            min_y = min_y.min(ly);
            max_y = max_y.max(hy);
            finite_count += 1;
        }
        if finite_count == 0 || !(min_x.is_finite() && max_x.is_finite() && min_y.is_finite() && max_y.is_finite()) {
            return None;
        }

        let w = max_x - min_x;
        let h = max_y - min_y;
        if !(w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite()) {
            return None;
        }
        let inv_w = 1.0 / w;
        let inv_h = 1.0 / h;
        if !(inv_w.is_finite() && inv_h.is_finite()) {
            return None;
        }

        self.scratch_norm.clear();
        for c in curves {
            if !curve_is_finite(c) {
                continue;
            }
            let n = QuadCurve {
                p0: [(c.p0[0] - min_x) * inv_w, (c.p0[1] - min_y) * inv_h],
                p1: [(c.p1[0] - min_x) * inv_w, (c.p1[1] - min_y) * inv_h],
                p2: [(c.p2[0] - min_x) * inv_w, (c.p2[1] - min_y) * inv_h],
            };
            if curve_is_finite(&n) {
                self.scratch_norm.push(n);
            }
        }
        let n_curves = self.scratch_norm.len();
        if n_curves == 0 {
            return None;
        }

        let hb = n_curves.div_ceil(4).clamp(1, 8) as u32;
        let vb = hb;
        for b in &mut self.scratch_h[..hb as usize] {
            b.clear();
        }
        for b in &mut self.scratch_v[..vb as usize] {
            b.clear();
        }

        for (ci, c) in self.scratch_norm.iter().enumerate() {
            // Horizontal bands: skip strictly horizontal curves (no horizontal ray crossings).
            if (c.p0[1] - c.p1[1]).abs() > 1e-6 || (c.p1[1] - c.p2[1]).abs() > 1e-6 {
                let (cmin_y, cmax_y) = quad_bounds_1d(c.p0[1], c.p1[1], c.p2[1]);
                let b0 = (((cmin_y - 1e-4) * hb as f32).floor() as i32).clamp(0, hb as i32 - 1) as usize;
                let b1 = (((cmax_y + 1e-4) * hb as f32).floor() as i32).clamp(0, hb as i32 - 1) as usize;
                let c_max_x = c.p0[0].max(c.p1[0]).max(c.p2[0]);
                for band in &mut self.scratch_h[b0..=b1] {
                    band.push((ci, c_max_x));
                }
            }
            // Vertical bands: skip strictly vertical curves (no vertical ray crossings).
            if (c.p0[0] - c.p1[0]).abs() > 1e-6 || (c.p1[0] - c.p2[0]).abs() > 1e-6 {
                let (cmin_x, cmax_x) = quad_bounds_1d(c.p0[0], c.p1[0], c.p2[0]);
                let b0 = (((cmin_x - 1e-4) * vb as f32).floor() as i32).clamp(0, vb as i32 - 1) as usize;
                let b1 = (((cmax_x + 1e-4) * vb as f32).floor() as i32).clamp(0, vb as i32 - 1) as usize;
                let c_max_y = c.p0[1].max(c.p1[1]).max(c.p2[1]);
                for band in &mut self.scratch_v[b0..=b1] {
                    band.push((ci, c_max_y));
                }
            }
        }

        let mut h_entries = 0usize;
        for band in &mut self.scratch_h[..hb as usize] {
            band.sort_by(|a, b| b.1.total_cmp(&a.1));
            h_entries += band.len();
        }
        let mut v_entries = 0usize;
        for band in &mut self.scratch_v[..vb as usize] {
            band.sort_by(|a, b| b.1.total_cmp(&a.1));
            v_entries += band.len();
        }

        let total = 1usize
            .checked_add(hb as usize)?
            .checked_add(vb as usize)?
            .checked_add(h_entries)?
            .checked_add(v_entries)?
            .checked_add(n_curves.checked_mul(2)?)?;
        if total > SLUG_CAP {
            return None;
        }
        if self.data.is_empty() {
            self.data.resize(SLUG_CAP, [0.0; 4]);
        }
        if self.cursor + total > SLUG_CAP {
            self.clear();
        }

        let base = self.cursor;
        let h_desc_base = base + 1;
        let v_desc_base = h_desc_base + hb as usize;
        let h_list_base = v_desc_base + vb as usize;
        let v_list_base = h_list_base + h_entries;
        let curve_base = v_list_base + v_entries;

        self.data[base] = [hb as f32, vb as f32, 0.0, 0.0];

        let mut cur = h_list_base;
        for (b, list) in self.scratch_h[..hb as usize].iter().enumerate() {
            self.data[h_desc_base + b] = [cur as f32, list.len() as f32, 0.0, 0.0];
            for &(ci, c_max_x) in list {
                let c_off = curve_base + 2 * ci;
                self.data[cur] = [c_off as f32, c_max_x, 0.0, 0.0];
                cur += 1;
            }
        }

        cur = v_list_base;
        for (b, list) in self.scratch_v[..vb as usize].iter().enumerate() {
            self.data[v_desc_base + b] = [cur as f32, list.len() as f32, 0.0, 0.0];
            for &(ci, c_max_y) in list {
                let c_off = curve_base + 2 * ci;
                self.data[cur] = [c_off as f32, c_max_y, 0.0, 0.0];
                cur += 1;
            }
        }

        for (i, c) in self.scratch_norm.iter().enumerate() {
            let off = curve_base + 2 * i;
            self.data[off] = [c.p0[0], c.p0[1], c.p1[0], c.p1[1]];
            self.data[off + 1] = [c.p2[0], c.p2[1], 0.0, 0.0];
        }

        self.cursor = base + total;
        let y0 = (base >> SLUG_TEX_SHIFT) as i32;
        let y1 = (((self.cursor - 1) >> SLUG_TEX_SHIFT) as i32 + 1).min(SLUG_TEX_H);
        self.dirty = Some(match self.dirty {
            Some((a, b)) => (a.min(y0), b.max(y1)),
            None => (y0, y1),
        });

        Some(SlugEntry { header: base as u32, bounds: [min_x, min_y, max_x, max_y] })
    }
}

#[inline]
fn curve_is_finite(c: &QuadCurve) -> bool {
    c.p0[0].is_finite()
        && c.p0[1].is_finite()
        && c.p1[0].is_finite()
        && c.p1[1].is_finite()
        && c.p2[0].is_finite()
        && c.p2[1].is_finite()
}

/// Exact 1D minimum and maximum of a quadratic Bézier over `t in [0, 1]`.
#[inline]
fn quad_bounds_1d(p0: f32, p1: f32, p2: f32) -> (f32, f32) {
    let mut lo = p0.min(p2);
    let mut hi = p0.max(p2);
    let denom = p0 - 2.0 * p1 + p2;
    if denom.abs() > 1e-12 {
        let t = (p0 - p1) / denom;
        if t > 0.0 && t < 1.0 {
            let u = 1.0 - t;
            let ext = u * u * p0 + 2.0 * u * t * p1 + t * t * p2;
            lo = lo.min(ext);
            hi = hi.max(ext);
        }
    }
    (lo, hi)
}

#[inline]
fn pt_finite(p: [f32; 2]) -> bool {
    p[0].is_finite() && p[1].is_finite()
}

#[inline]
fn mid2(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])]
}

/// Subdivides a cubic Bézier into watertight quadratic Béziers within `tol` using recursive
/// de Casteljau splitting and midpoint degree reduction.
pub fn push_cubic_as_quads(
    p0: [f32; 2],
    p1: [f32; 2],
    p2: [f32; 2],
    p3: [f32; 2],
    tol: f32,
    depth: u32,
    out: &mut Vec<QuadCurve>,
) {
    if !(pt_finite(p0) && pt_finite(p1) && pt_finite(p2) && pt_finite(p3)) {
        return;
    }
    let tol = if tol.is_finite() { tol.max(1e-6) } else { 1e-4 };
    let vx = p3[0] - 3.0 * p2[0] + 3.0 * p1[0] - p0[0];
    let vy = p3[1] - 3.0 * p2[1] + 3.0 * p1[1] - p0[1];
    let err = vx.hypot(vy) * INV_12_SQRT3;
    if depth >= MAX_CUBIC_DEPTH || !err.is_finite() || err <= tol {
        let q1 = [0.25 * (3.0 * (p1[0] + p2[0]) - (p0[0] + p3[0])), 0.25 * (3.0 * (p1[1] + p2[1]) - (p0[1] + p3[1]))];
        if pt_finite(q1) {
            out.push(QuadCurve { p0, p1: q1, p2: p3 });
        }
        return;
    }
    let p01 = mid2(p0, p1);
    let p12 = mid2(p1, p2);
    let p23 = mid2(p2, p3);
    let p012 = mid2(p01, p12);
    let p123 = mid2(p12, p23);
    let p0123 = mid2(p012, p123);
    push_cubic_as_quads(p0, p01, p012, p0123, tol, depth + 1, out);
    push_cubic_as_quads(p0123, p123, p23, p3, tol, depth + 1, out);
}

/// Converts an `ab_glyph::Outline` (y-up font units) into y-down quadratic Bézier curves.
pub fn curves_from_ab_glyph(o: &ab_glyph::Outline) -> Vec<QuadCurve> {
    use ab_glyph::OutlineCurve;
    let flip = |p: ab_glyph::Point| [p.x, -p.y];

    let has_cubic = o.curves.iter().any(|c| matches!(c, OutlineCurve::Cubic(..)));
    let tol = if has_cubic {
        let (mut min_x, mut min_y, mut max_x, mut max_y) =
            (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        let mut feed = |p: ab_glyph::Point| {
            if p.x.is_finite() && p.y.is_finite() {
                min_x = min_x.min(p.x);
                max_x = max_x.max(p.x);
                min_y = min_y.min(p.y);
                max_y = max_y.max(p.y);
            }
        };
        for c in &o.curves {
            match *c {
                OutlineCurve::Line(a, b) => {
                    feed(a);
                    feed(b);
                }
                OutlineCurve::Quad(a, b, c) => {
                    feed(a);
                    feed(b);
                    feed(c);
                }
                OutlineCurve::Cubic(a, b, c, d) => {
                    feed(a);
                    feed(b);
                    feed(c);
                    feed(d);
                }
            }
        }
        let span = if min_x.is_finite() && max_x.is_finite() && min_y.is_finite() && max_y.is_finite() {
            (max_x - min_x).abs().max((max_y - min_y).abs())
        } else {
            0.0
        };
        (span * 1e-3).max(1e-4)
    } else {
        1e-4
    };

    let mut out = Vec::with_capacity(o.curves.len());
    for c in &o.curves {
        match *c {
            OutlineCurve::Line(a, b) => {
                let p0 = flip(a);
                let p2 = flip(b);
                if pt_finite(p0) && pt_finite(p2) && p0 != p2 {
                    out.push(QuadCurve { p0, p1: mid2(p0, p2), p2 });
                }
            }
            OutlineCurve::Quad(a, b, c) => {
                let q = QuadCurve { p0: flip(a), p1: flip(b), p2: flip(c) };
                if curve_is_finite(&q) {
                    out.push(q);
                }
            }
            OutlineCurve::Cubic(a, b, c, d) => {
                push_cubic_as_quads(flip(a), flip(b), flip(c), flip(d), tol, 0, &mut out);
            }
        }
    }
    out
}

/// Lengyel (JCGT 2017) equivalence-class root eligibility lookup (`0x2E74`): bit 0 enables root
/// `t1` (`+ -> <=0` crossing), bit 1 enables root `t2` (`<=0 -> +` crossing).
#[inline(always)]
fn slug_root_code(y0: f32, y1: f32, y2: f32) -> u32 {
    let shift = u32::from(y0 > 0.0) | (u32::from(y1 > 0.0) << 1) | (u32::from(y2 > 0.0) << 2);
    (0x2E74u32 >> (shift * 2)) & 3
}

/// Exact CPU reference evaluator matching `fs_slug`: computes anti-aliased non-zero coverage in
/// `[0, 1]` at normalized ink-box coordinate `p` with Jacobian scales `(px_per_u, px_per_v)`.
pub fn eval_coverage(data: &[[f32; 4]], header: u32, p: [f32; 2], px_per_u: f32, px_per_v: f32) -> f32 {
    if !(p[0].is_finite() && p[1].is_finite() && px_per_u.is_finite() && px_per_v.is_finite()) {
        return 0.0;
    }
    let px_u = px_per_u.max(1e-6);
    let px_v = px_per_v.max(1e-6);
    if p[0] < -1.0 / px_u || p[0] > 1.0 + 1.0 / px_u || p[1] < -1.0 / px_v || p[1] > 1.0 + 1.0 / px_v {
        return 0.0;
    }

    let base = header as usize;
    let Some(&hdr) = data.get(base) else {
        return 0.0;
    };
    if !(hdr[0].is_finite() && hdr[1].is_finite() && hdr[0] >= 0.5 && hdr[1] >= 0.5) {
        return 0.0;
    }
    let hb = (hdr[0] + 0.5) as usize;
    let vb = (hdr[1] + 0.5) as usize;
    if hb == 0 || hb > 8 || vb == 0 || vb > 8 {
        return 0.0;
    }

    // Horizontal ray pass: intersects curves in horizontal band `by` with the +x ray from `p`.
    let by = (p[1] * hb as f32).floor().clamp(0.0, (hb - 1) as f32) as usize;
    let Some(&h_desc) = base.checked_add(1).and_then(|i| i.checked_add(by)).and_then(|i| data.get(i)) else {
        return 0.0;
    };
    let h_off = if h_desc[0].is_finite() && h_desc[0] >= 0.0 { (h_desc[0] + 0.5) as usize } else { return 0.0 };
    let h_cnt = if h_desc[1].is_finite() && h_desc[1] >= 0.0 { (h_desc[1] + 0.5) as usize } else { 0 };
    let h_start = h_off.min(data.len());
    let h_end = h_off.saturating_add(h_cnt).min(data.len());
    let min_max_x = p[0] - 0.5 / px_u;

    let mut xcov = 0.0_f32;
    let mut xwgt = 0.0_f32;
    for entry in &data[h_start..h_end] {
        if entry[1] < min_max_x {
            break;
        }
        if !(entry[0].is_finite() && entry[0] >= 0.0) {
            continue;
        }
        let c_off = (entry[0] + 0.5) as usize;
        let (Some(&c0), Some(&c1)) = (data.get(c_off), c_off.checked_add(1).and_then(|i| data.get(i))) else {
            continue;
        };
        let q0x = c0[0] - p[0];
        let q0y = c0[1] - p[1];
        let q1x = c0[2] - p[0];
        let q1y = c0[3] - p[1];
        let q2x = c1[0] - p[0];
        let q2y = c1[1] - p[1];
        let code = slug_root_code(q0y, q1y, q2y);
        if code == 0 {
            continue;
        }
        let ax = q0x - 2.0 * q1x + q2x;
        let ay = q0y - 2.0 * q1y + q2y;
        let bx = q0x - q1x;
        let by_c = q0y - q1y;
        let (t1, t2) = if ay.abs() < 1e-5 {
            let t = if by_c.abs() > 1e-7 { q0y / (2.0 * by_c) } else { 0.0 };
            (t, t)
        } else {
            let d = (by_c * by_c - ay * q0y).max(0.0).sqrt();
            ((by_c - d) / ay, (by_c + d) / ay)
        };
        if code & 1 != 0 {
            let x1 = (ax * t1 - 2.0 * bx) * t1 + q0x;
            xcov += (x1 * px_u + 0.5).clamp(0.0, 1.0);
            xwgt = xwgt.max((1.0 - x1.abs() * px_u * 2.0).clamp(0.0, 1.0));
        }
        if code & 2 != 0 {
            let x2 = (ax * t2 - 2.0 * bx) * t2 + q0x;
            xcov -= (x2 * px_u + 0.5).clamp(0.0, 1.0);
            xwgt = xwgt.max((1.0 - x2.abs() * px_u * 2.0).clamp(0.0, 1.0));
        }
    }

    // Vertical ray pass: intersects curves in vertical band `bx` with the +y ray from `p`.
    // Root signs are inverted relative to horizontal so `ycov` shares `xcov`'s winding sign.
    let bx_band = (p[0] * vb as f32).floor().clamp(0.0, (vb - 1) as f32) as usize;
    let Some(&v_desc) = base
        .checked_add(1)
        .and_then(|i| i.checked_add(hb))
        .and_then(|i| i.checked_add(bx_band))
        .and_then(|i| data.get(i))
    else {
        return 0.0;
    };
    let v_off = if v_desc[0].is_finite() && v_desc[0] >= 0.0 { (v_desc[0] + 0.5) as usize } else { return 0.0 };
    let v_cnt = if v_desc[1].is_finite() && v_desc[1] >= 0.0 { (v_desc[1] + 0.5) as usize } else { 0 };
    let v_start = v_off.min(data.len());
    let v_end = v_off.saturating_add(v_cnt).min(data.len());
    let min_max_y = p[1] - 0.5 / px_v;

    let mut ycov = 0.0_f32;
    let mut ywgt = 0.0_f32;
    for entry in &data[v_start..v_end] {
        if entry[1] < min_max_y {
            break;
        }
        if !(entry[0].is_finite() && entry[0] >= 0.0) {
            continue;
        }
        let c_off = (entry[0] + 0.5) as usize;
        let (Some(&c0), Some(&c1)) = (data.get(c_off), c_off.checked_add(1).and_then(|i| data.get(i))) else {
            continue;
        };
        let q0x = c0[0] - p[0];
        let q0y = c0[1] - p[1];
        let q1x = c0[2] - p[0];
        let q1y = c0[3] - p[1];
        let q2x = c1[0] - p[0];
        let q2y = c1[1] - p[1];
        let code = slug_root_code(q0x, q1x, q2x);
        if code == 0 {
            continue;
        }
        let ax = q0x - 2.0 * q1x + q2x;
        let ay = q0y - 2.0 * q1y + q2y;
        let bx_c = q0x - q1x;
        let by_c = q0y - q1y;
        let (t1, t2) = if ax.abs() < 1e-5 {
            let t = if bx_c.abs() > 1e-7 { q0x / (2.0 * bx_c) } else { 0.0 };
            (t, t)
        } else {
            let d = (bx_c * bx_c - ax * q0x).max(0.0).sqrt();
            ((bx_c - d) / ax, (bx_c + d) / ax)
        };
        if code & 1 != 0 {
            let y1 = (ay * t1 - 2.0 * by_c) * t1 + q0y;
            ycov -= (y1 * px_v + 0.5).clamp(0.0, 1.0);
            ywgt = ywgt.max((1.0 - y1.abs() * px_v * 2.0).clamp(0.0, 1.0));
        }
        if code & 2 != 0 {
            let y2 = (ay * t2 - 2.0 * by_c) * t2 + q0y;
            ycov += (y2 * px_v + 0.5).clamp(0.0, 1.0);
            ywgt = ywgt.max((1.0 - y2.abs() * px_v * 2.0).clamp(0.0, 1.0));
        }
    }

    let denom = (xwgt + ywgt).max(1e-4);
    let cov = ((xcov * xwgt + ycov * ywgt).abs() / denom).max(xcov.abs().min(ycov.abs()));
    cov.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_curve(a: [f32; 2], b: [f32; 2]) -> QuadCurve {
        QuadCurve { p0: a, p1: mid2(a, b), p2: b }
    }

    fn rect_curves(x0: f32, y0: f32, x1: f32, y1: f32, cw: bool) -> Vec<QuadCurve> {
        if cw {
            vec![
                line_curve([x0, y0], [x1, y0]),
                line_curve([x1, y0], [x1, y1]),
                line_curve([x1, y1], [x0, y1]),
                line_curve([x0, y1], [x0, y0]),
            ]
        } else {
            vec![
                line_curve([x0, y0], [x0, y1]),
                line_curve([x0, y1], [x1, y1]),
                line_curve([x1, y1], [x1, y0]),
                line_curve([x1, y0], [x0, y0]),
            ]
        }
    }

    fn cubic_circle(cx: f32, cy: f32, r: f32) -> Vec<QuadCurve> {
        let k = 0.552_284_8 * r;
        let mut out = Vec::new();
        let tol = (2.0 * r * 1e-3).max(1e-4);
        push_cubic_as_quads([cx, cy - r], [cx + k, cy - r], [cx + r, cy - k], [cx + r, cy], tol, 0, &mut out);
        push_cubic_as_quads([cx + r, cy], [cx + r, cy + k], [cx + k, cy + r], [cx, cy + r], tol, 0, &mut out);
        push_cubic_as_quads([cx, cy + r], [cx - k, cy + r], [cx - r, cy + k], [cx - r, cy], tol, 0, &mut out);
        push_cubic_as_quads([cx - r, cy], [cx - r, cy - k], [cx - k, cy - r], [cx, cy - r], tol, 0, &mut out);
        out
    }

    #[test]
    fn unit_square_coverage_and_corners() {
        for cw in [true, false] {
            let mut atlas = SlugAtlas::new();
            let entry = atlas.insert_curves(&rect_curves(10.0, 20.0, 30.0, 40.0, cw)).unwrap();
            assert_eq!(entry.bounds, [10.0, 20.0, 30.0, 40.0]);
            let px = 32.0;
            let eval = |p| eval_coverage(atlas.data(), entry.header, p, px, px);

            assert_eq!(eval([0.5, 0.5]), 1.0, "cw={cw} interior");
            assert_eq!(eval([0.1, 0.9]), 1.0, "cw={cw} inner");
            assert_eq!(eval([-0.2, 0.5]), 0.0, "cw={cw} left exterior");
            assert_eq!(eval([1.2, 0.5]), 0.0, "cw={cw} right exterior");
            assert_eq!(eval([0.5, -0.2]), 0.0, "cw={cw} top exterior");
            assert_eq!(eval([0.5, 1.2]), 0.0, "cw={cw} bottom exterior");

            // Midpoints of all four edges evaluate to exact 0.5.
            for p in [[0.0, 0.5], [1.0, 0.5], [0.5, 0.0], [0.5, 1.0]] {
                let c = eval(p);
                assert!((c - 0.5).abs() < 1e-4, "cw={cw} edge {p:?}: got {c}");
            }

            // Anti-aliased subpixel ramp across edges (0.25 px outside -> 0.25, 0.25 px inside -> 0.75).
            assert!((eval([-0.25 / px, 0.5]) - 0.25).abs() < 1e-4);
            assert!((eval([0.25 / px, 0.5]) - 0.75).abs() < 1e-4);
            assert!((eval([1.0 + 0.25 / px, 0.5]) - 0.25).abs() < 1e-4);
            assert!((eval([0.5, 1.0 + 0.25 / px]) - 0.25).abs() < 1e-4);
            assert!((eval([-0.25 / px, 0.25 / px]) - 0.25).abs() < 1e-4);
        }

        // 45-degree rotated square (diamond): apex corner evaluates to exact 0.25 and total
        // integrated area matches analytical 0.5 within 1%.
        let mut atlas = SlugAtlas::new();
        let diamond = vec![
            line_curve([0.5, 0.0], [1.0, 0.5]),
            line_curve([1.0, 0.5], [0.5, 1.0]),
            line_curve([0.5, 1.0], [0.0, 0.5]),
            line_curve([0.0, 0.5], [0.5, 0.0]),
        ];
        let entry = atlas.insert_curves(&diamond).unwrap();
        let px = 40.0;
        let top_corner = eval_coverage(atlas.data(), entry.header, [0.5, 0.0], px, px);
        assert!((top_corner - 0.25).abs() < 1e-4, "diamond apex corner: {top_corner}");

        let n = 40i32;
        let mut area = 0.0_f32;
        for y in -1..=n {
            for x in -1..=n {
                let p = [(x as f32 + 0.5) / n as f32, (y as f32 + 0.5) / n as f32];
                area += eval_coverage(atlas.data(), entry.header, p, n as f32, n as f32);
            }
        }
        let expected = 0.5 * (n * n) as f32;
        assert!((area - expected).abs() / expected < 0.01, "diamond area={area} expected={expected}");
    }

    #[test]
    fn hollow_ring_nonzero_winding() {
        let mut atlas = SlugAtlas::new();
        let mut ring = rect_curves(0.0, 0.0, 100.0, 100.0, true);
        ring.extend(rect_curves(25.0, 25.0, 75.0, 75.0, false));
        let entry = atlas.insert_curves(&ring).unwrap();
        let px = 64.0;
        let eval = |p| eval_coverage(atlas.data(), entry.header, p, px, px);

        // Center hole stays empty.
        assert_eq!(eval([0.5, 0.5]), 0.0);
        assert_eq!(eval([0.35, 0.65]), 0.0);
        // All four walls of the frame are solid.
        for p in [[0.125, 0.5], [0.875, 0.5], [0.5, 0.125], [0.5, 0.875]] {
            assert_eq!(eval(p), 1.0, "wall at {p:?}");
        }
        // Exterior stays empty.
        assert_eq!(eval([-0.1, 0.5]), 0.0);
        assert_eq!(eval([1.1, 0.5]), 0.0);
    }

    #[test]
    fn cubic_circle_area_and_mirror_symmetry() {
        let mut atlas = SlugAtlas::new();
        let curves = cubic_circle(50.0, 50.0, 50.0);
        assert!(curves.len() >= 8);
        let entry = atlas.insert_curves(&curves).unwrap();
        assert!((entry.bounds[0] - 0.0).abs() < 0.05);
        assert!((entry.bounds[1] - 0.0).abs() < 0.05);
        assert!((entry.bounds[2] - 100.0).abs() < 0.05);
        assert!((entry.bounds[3] - 100.0).abs() < 0.05);

        let n = 64i32;
        let nf = n as f32;
        let mut area = 0.0_f32;
        for y in -1..=n {
            for x in -1..=n {
                let p = [(x as f32 + 0.5) / nf, (y as f32 + 0.5) / nf];
                area += eval_coverage(atlas.data(), entry.header, p, nf, nf);
            }
        }
        let expected = std::f32::consts::FRAC_PI_4 * nf * nf;
        let rel_err = (area - expected).abs() / expected;
        assert!(rel_err < 0.01, "circle area={area} expected={expected} rel_err={rel_err}");

        // 4-way mirror and transpose symmetry on interior/boundary pixel centers.
        for y in 0..n / 2 {
            for x in 0..n / 2 {
                let u = (x as f32 + 0.5) / nf;
                let v = (y as f32 + 0.5) / nf;
                let c0 = eval_coverage(atlas.data(), entry.header, [u, v], nf, nf);
                let cx = eval_coverage(atlas.data(), entry.header, [1.0 - u, v], nf, nf);
                let cy = eval_coverage(atlas.data(), entry.header, [u, 1.0 - v], nf, nf);
                let ct = eval_coverage(atlas.data(), entry.header, [v, u], nf, nf);
                assert!((c0 - cx).abs() < 1e-3, "x-mirror ({u},{v}): {c0} vs {cx}");
                assert!((c0 - cy).abs() < 1e-3, "y-mirror ({u},{v}): {c0} vs {cy}");
                assert!((c0 - ct).abs() < 1e-3, "transpose ({u},{v}): {c0} vs {ct}");
            }
        }
    }

    #[test]
    fn ab_glyph_outline_flips_y_and_converts_all_curves() {
        use ab_glyph::{Outline, OutlineCurve, Point, Rect};
        let outline = Outline {
            bounds: Rect { min: Point { x: 0.0, y: 0.0 }, max: Point { x: 100.0, y: 200.0 } },
            curves: vec![
                OutlineCurve::Line(Point { x: 0.0, y: 0.0 }, Point { x: 0.0, y: 200.0 }),
                OutlineCurve::Quad(
                    Point { x: 0.0, y: 200.0 },
                    Point { x: 50.0, y: 220.0 },
                    Point { x: 100.0, y: 200.0 },
                ),
                OutlineCurve::Cubic(
                    Point { x: 100.0, y: 200.0 },
                    Point { x: 110.0, y: 120.0 },
                    Point { x: 110.0, y: 80.0 },
                    Point { x: 100.0, y: 0.0 },
                ),
                OutlineCurve::Line(Point { x: 100.0, y: 0.0 }, Point { x: 0.0, y: 0.0 }),
            ],
        };
        let curves = curves_from_ab_glyph(&outline);
        assert!(curves.len() >= 4);
        let mut atlas = SlugAtlas::new();
        let entry = atlas.insert_curves(&curves).unwrap();
        // Y-up [0, 210] flips to y-down [-210, 0].
        assert!(entry.bounds[1] < -200.0 && entry.bounds[3].abs() < 1e-4, "bounds={:?}", entry.bounds);
        assert_eq!(eval_coverage(atlas.data(), entry.header, [0.5, 0.5], 32.0, 32.0), 1.0);
    }

    #[test]
    fn atlas_caching_dirty_rows_and_wrap_reset() {
        let mut atlas = SlugAtlas::new();
        assert!(!atlas.has_dirty());
        assert!(!atlas.has_reset());
        assert_eq!(atlas.entry_count(), 0);

        let sq = rect_curves(0.0, 0.0, 10.0, 10.0, true);
        let mut builds = 0usize;
        let e1 = atlas.glyph((0, 0, 65), || {
            builds += 1;
            Some(sq.clone())
        });
        let e2 = atlas.glyph((0, 0, 65), || {
            builds += 1;
            Some(sq.clone())
        });
        assert_eq!(builds, 1);
        assert_eq!(e1, e2);
        assert_eq!(atlas.entry_count(), 1);
        assert!(atlas.has_dirty());
        assert_eq!(atlas.take_dirty(), Some((0, 1)));
        assert!(!atlas.has_dirty());

        let s1 = atlas.shape(42, || Some(sq.clone()));
        assert!(s1.is_some());
        assert_eq!(atlas.entry_count(), 2);
        atlas.reupload_all();
        assert_eq!(atlas.take_dirty(), Some((0, 1)));

        // Force wrap by inserting enough distinct shapes to exceed SLUG_CAP.
        let dense = cubic_circle(0.0, 0.0, 50.0);
        let mut wrapped = false;
        for id in 100u64..20_000 {
            let entry = atlas.shape(id, || Some(dense.clone())).unwrap();
            if atlas.has_reset() {
                wrapped = true;
                assert!(atlas.take_reset());
                assert!(!atlas.has_reset());
                assert_eq!(entry.header, 0, "wrapped entry restarts at texel 0");
                assert_eq!(atlas.entry_count(), 1, "old cache entries cleared on wrap");
                assert_eq!(eval_coverage(atlas.data(), entry.header, [0.5, 0.5], 32.0, 32.0), 1.0);
                break;
            }
        }
        assert!(wrapped, "atlas must wrap cleanly when full");

        atlas.clear();
        assert!(atlas.take_reset());
        assert_eq!(atlas.entry_count(), 0);
        assert!(!atlas.has_dirty());
    }

    #[test]
    fn degenerate_inputs_never_panic() {
        let mut atlas = SlugAtlas::new();
        assert!(atlas.insert_curves(&[]).is_none());
        assert!(atlas.insert_curves(&[line_curve([5.0, 5.0], [5.0, 5.0])]).is_none());
        // Zero-height horizontal line only.
        assert!(atlas.insert_curves(&[line_curve([0.0, 5.0], [10.0, 5.0])]).is_none());
        // Non-finite control points.
        let bad = [
            QuadCurve { p0: [f32::NAN, 0.0], p1: [1.0, 1.0], p2: [2.0, 0.0] },
            QuadCurve { p0: [0.0, f32::INFINITY], p1: [1.0, 1.0], p2: [2.0, 2.0] },
        ];
        assert!(atlas.insert_curves(&bad).is_none());

        // Cubic helper with NaN / extreme depth.
        let mut out = Vec::new();
        push_cubic_as_quads([f32::NAN, 0.0], [1.0, 1.0], [2.0, 1.0], [3.0, 0.0], 0.01, 0, &mut out);
        assert!(out.is_empty());
        push_cubic_as_quads([0.0, 0.0], [1.0, 2.0], [2.0, 2.0], [3.0, 0.0], 0.0, 99, &mut out);
        assert_eq!(out.len(), 1);

        // Malformed / out-of-range headers and non-finite query coordinates return 0.0 safely.
        assert_eq!(eval_coverage(&[], 0, [0.5, 0.5], 20.0, 20.0), 0.0);
        assert_eq!(eval_coverage(atlas.data(), u32::MAX, [0.5, 0.5], 20.0, 20.0), 0.0);
        assert_eq!(eval_coverage(atlas.data(), 0, [f32::NAN, 0.5], 20.0, 20.0), 0.0);
        assert_eq!(eval_coverage(atlas.data(), 0, [0.5, 0.5], 0.0, f32::INFINITY), 0.0);
        let corrupt = vec![[4.0, 4.0, 0.0, 0.0], [f32::INFINITY, 100.0, 0.0, 0.0]];
        assert_eq!(eval_coverage(&corrupt, 0, [0.5, 0.5], 20.0, 20.0), 0.0);
    }
}
