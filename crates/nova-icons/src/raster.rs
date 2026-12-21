//! Exact-area coverage rasterization of one outline into an A8 tile.
//!
//! The algorithm is signed-area accumulation (the one font-rs, stb_truetype 2 and ab_glyph use):
//! every line segment deposits, into each pixel it crosses, the exact signed area it sweeps to its
//! right inside that pixel; a running sum along each row then turns those deposits into the signed
//! coverage of every pixel. `min(|sum|, 1)` is the nonzero fill for outlines whose contours do not
//! cross each other with opposite winding — which is how Fluent outlines are drawn (holes run the
//! other way and never overlap their outer contour) and which `laws.rs` checks against a
//! point-sampled nonzero reference for every icon.
//!
//! Curves are flattened with Raph Levien's analytical parabola flattening: each quadratic Bézier
//! is mapped onto the canonical parabola `y = x²` and partitioned at equal intervals of the
//! curvature integral `∫ (1 + 4x²)^(-1/4) dx`, while each cubic Bézier is split into symmetric
//! midpoint-elevated quadratic sub-segments whose breakpoints are evaluated on the exact cubic.
//! There is no recursion, no heap allocation, and only plain IEEE arithmetic (Rust never fuses
//! multiply-adds implicitly), so the same inputs give the same bytes on every platform.

/// The flattening tolerance, in pixels: how far a chord may stray from its curve.
const TOLERANCE_PX: f64 = 0.02;
/// Maximum equal-parameter quadratic sub-segments a single cubic Bézier is split into.
const MAX_CUBIC_QUADS: u32 = 64;
/// Maximum chords a single quadratic Bézier is flattened into.
const MAX_QUAD_SEGMENTS: u32 = 512;

/// Path verbs as stored in `data/paths.bin`.
pub(crate) const MOVE: u8 = 0;
pub(crate) const LINE: u8 = 1;
pub(crate) const QUAD: u8 = 2;
pub(crate) const CUBIC: u8 = 3;
pub(crate) const CLOSE: u8 = 4;

/// Master units to tile pixels: `p * scale + offset`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Transform {
    pub scale: f32,
    pub offset: [f32; 2],
}

impl Transform {
    fn apply(self, point: [f32; 2]) -> [f32; 2] {
        [point[0] * self.scale + self.offset[0], point[1] * self.scale + self.offset[1]]
    }
}

/// Reusable working memory: the accumulation buffer. Kept by `crate::Rasterizer` so rasterizing
/// again into a warm tile allocates nothing.
#[derive(Default)]
pub(crate) struct Scratch {
    acc: Vec<f32>,
}

/// Accumulates one tile. Rows are `stride = w + 2` wide: a segment's deposit may land one cell past
/// its last covered column, and it must not spill into the next row.
struct Accumulator<'a> {
    acc: &'a mut [f32],
    w: usize,
    h: usize,
    stride: usize,
}

impl Accumulator<'_> {
    /// Deposits a vertical edge along `x = 0` for the span `[y0, y1]`, adding full winding to
    /// column 0 for every row it covers.
    fn vertical_left(&mut self, y0: f32, y1: f32, direction: f32) {
        if y0 >= y1 {
            return;
        }
        let y_first = y0 as usize;
        let y_end = (y1.ceil() as usize).min(self.h);
        for y in y_first..y_end {
            let bottom = (y as f32 + 1.0).min(y1);
            let dy = bottom - (y as f32).max(y0);
            self.acc[y * self.stride] += dy * direction;
        }
    }

    fn line(&mut self, from: [f32; 2], to: [f32; 2]) {
        if self.w == 0
            || self.h == 0
            || !(from[0].is_finite() && from[1].is_finite() && to[0].is_finite() && to[1].is_finite())
        {
            return;
        }
        if from[1] == to[1] {
            return;
        }
        let (direction, mut p0, mut p1) = if from[1] < to[1] { (1.0_f32, from, to) } else { (-1.0_f32, to, from) };
        let w_f = self.w as f32;
        let h_f = self.h as f32;

        // Clip vertically to [0, h] along the exact line.
        if p1[1] <= 0.0 || p0[1] >= h_f {
            return;
        }
        if p0[1] < 0.0 {
            let t = (-p0[1] / (p1[1] - p0[1])).clamp(0.0, 1.0);
            p0 = [(1.0 - t) * p0[0] + t * p1[0], 0.0];
        }
        if p1[1] > h_f {
            let t = ((h_f - p0[1]) / (p1[1] - p0[1])).clamp(0.0, 1.0);
            p1 = [(1.0 - t) * p0[0] + t * p1[0], h_f];
        }
        if p0[1] >= p1[1] {
            return;
        }

        // Discard any portion at or beyond x >= w: it contributes nothing to [0, w).
        if p0[0] >= w_f && p1[0] >= w_f {
            return;
        }
        if p0[0] > w_f {
            let t = ((p0[0] - w_f) / (p0[0] - p1[0])).clamp(0.0, 1.0);
            p0 = [w_f, (p0[1] + t * (p1[1] - p0[1])).clamp(p0[1], p1[1])];
        } else if p1[0] > w_f {
            let t = ((w_f - p0[0]) / (p1[0] - p0[0])).clamp(0.0, 1.0);
            p1 = [w_f, (p0[1] + t * (p1[1] - p0[1])).clamp(p0[1], p1[1])];
        }

        // Any portion at or left of x <= 0 projects onto x = 0 and adds full winding to column 0.
        if p0[0] <= 0.0 && p1[0] <= 0.0 {
            self.vertical_left(p0[1], p1[1], direction);
            return;
        }
        if p0[0] < 0.0 {
            let t = (-p0[0] / (p1[0] - p0[0])).clamp(0.0, 1.0);
            let y_cut = (p0[1] + t * (p1[1] - p0[1])).clamp(p0[1], p1[1]);
            self.vertical_left(p0[1], y_cut, direction);
            p0 = [0.0, y_cut];
        } else if p1[0] < 0.0 {
            let t = (p0[0] / (p0[0] - p1[0])).clamp(0.0, 1.0);
            let y_cut = (p0[1] + t * (p1[1] - p0[1])).clamp(p0[1], p1[1]);
            self.vertical_left(y_cut, p1[1], direction);
            p1 = [0.0, y_cut];
        }

        if p0[1] >= p1[1] {
            return;
        }
        let dxdy = (p1[0] - p0[0]) / (p1[1] - p0[1]);
        if !dxdy.is_finite() {
            return;
        }
        let (x_low, x_high) = (p0[0].min(p1[0]), p0[0].max(p1[0]));
        let mut x = p0[0];
        let y_first = p0[1] as usize;
        let y_end = (p1[1].ceil() as usize).min(self.h);
        for y in y_first..y_end {
            let row = y * self.stride;
            let bottom = (y as f32 + 1.0).min(p1[1]);
            let dy = bottom - (y as f32).max(p0[1]);
            // Where the segment leaves this row, from its start rather than by stepping, and held
            // inside its own x range: a step that drifts past an integer (0.0 to -1e-8) would move
            // the whole row's deposit into the wrong column.
            let x_next = if bottom == p1[1] { p1[0] } else { (p0[0] + dxdy * (bottom - p0[1])).clamp(x_low, x_high) };
            let d = dy * direction;
            let (x0, x1) = if x < x_next { (x, x_next) } else { (x_next, x) };
            let x0_floor = x0.floor();
            let x0_index = x0_floor as usize;
            let x1_ceil = x1.ceil();
            let x1_index = x1_ceil as usize;
            if x1_index <= x0_index + 1 {
                // The segment stays inside one pixel column: the area right of its mean x.
                let mean = 0.5 * (x + x_next) - x0_floor;
                self.acc[row + x0_index] += d - d * mean;
                self.acc[row + x0_index + 1] += d * mean;
            } else {
                let inverse = (x1 - x0).recip();
                let x0_fraction = x0 - x0_floor;
                let first = 0.5 * inverse * (1.0 - x0_fraction) * (1.0 - x0_fraction);
                let x1_fraction = x1 - x1_ceil + 1.0;
                let last = 0.5 * inverse * x1_fraction * x1_fraction;
                self.acc[row + x0_index] += d * first;
                if x1_index == x0_index + 2 {
                    self.acc[row + x0_index + 1] += d * (1.0 - first - last);
                } else {
                    let second = inverse * (1.5 - x0_fraction);
                    self.acc[row + x0_index + 1] += d * (second - first);
                    for cell in &mut self.acc[row + x0_index + 2..row + x1_index - 1] {
                        *cell += d * inverse;
                    }
                    let before_last = second + (x1_index - x0_index - 3) as f32 * inverse;
                    self.acc[row + x1_index - 1] += d * (1.0 - before_last - last);
                }
                self.acc[row + x1_index] += d * last;
            }
            x = x_next;
        }
    }
}

/// Raph Levien's fast rational-root approximation to `∫_0^x (1 + 4 t²)^(-1/4) dt`.
/// Strictly odd (`f(-x) == -f(x)`) and strictly increasing on `(-∞, +∞)`.
#[inline]
fn approx_parabola_integral(x: f64) -> f64 {
    const D: f64 = 0.67;
    let d4 = D * D * D * D;
    x / (1.0 - D + (d4 + 0.25 * x * x).sqrt().sqrt())
}

/// Raph Levien's approximate inverse of [`approx_parabola_integral`].
/// Strictly odd (`g(-x) == -g(x)`) and strictly increasing on `(-∞, +∞)`.
#[inline]
fn approx_parabola_inv_integral(x: f64) -> f64 {
    const B: f64 = 0.39;
    x * (1.0 - B + (B * B + 0.25 * x * x).sqrt())
}

#[inline]
fn to_f64(p: [f32; 2]) -> [f64; 2] {
    [f64::from(p[0]), f64::from(p[1])]
}

#[inline]
fn is_finite_point(p: [f64; 2]) -> bool {
    p[0].is_finite() && p[1].is_finite()
}

/// Evaluates a quadratic Bézier symmetrically at `(t, u = 1 - t)` so reversing control points
/// and swapping `(t, u)` produces the exact same floating-point value.
#[inline]
fn eval_quad(q: [[f64; 2]; 3], t: f64, u: f64) -> [f32; 2] {
    let uu = u * u;
    let tt = t * t;
    let two_ut = 2.0 * (u * t);
    [(uu * q[0][0] + tt * q[2][0] + two_ut * q[1][0]) as f32, (uu * q[0][1] + tt * q[2][1] + two_ut * q[1][1]) as f32]
}

/// Evaluates a cubic Bézier symmetrically at `(t, u = 1 - t)`.
#[inline]
fn eval_cubic(c: [[f64; 2]; 4], t: f64, u: f64) -> [f64; 2] {
    let uuu = u * u * u;
    let ttt = t * t * t;
    let three_ut = 3.0 * (u * t);
    [
        (uuu * c[0][0] + ttt * c[3][0]) + three_ut * (u * c[1][0] + t * c[2][0]),
        (uuu * c[0][1] + ttt * c[3][1]) + three_ut * (u * c[1][1] + t * c[2][1]),
    ]
}

/// Evaluates `C'(t) / 3` symmetrically at `(t, u = 1 - t)`.
#[inline]
fn eval_cubic_deriv3(c: [[f64; 2]; 4], t: f64, u: f64) -> [f64; 2] {
    let uu = u * u;
    let tt = t * t;
    let two_ut = 2.0 * (u * t);
    [
        (uu * (c[1][0] - c[0][0]) + tt * (c[3][0] - c[2][0])) + two_ut * (c[2][0] - c[1][0]),
        (uu * (c[1][1] - c[0][1]) + tt * (c[3][1] - c[2][1])) + two_ut * (c[2][1] - c[1][1]),
    ]
}

/// Flattens a curve guided by the quadratic Bézier `quad` using Levien's canonical parabola
/// mapping (`y = x²`), emitting chords starting at `endpoints.0`, ending at `endpoints.1`, and
/// sampling interior breakpoints through `eval(t, 1 - t)`.
fn flatten_quad_guided(
    endpoints: ([f32; 2], [f32; 2]),
    quad: [[f64; 2]; 3],
    tol: f64,
    each_line: &mut impl FnMut([f32; 2], [f32; 2]),
    eval: impl Fn(f64, f64) -> [f32; 2],
) {
    let [q0, q1, q2] = quad;
    if !(is_finite_point(q0) && is_finite_point(q1) && is_finite_point(q2)) {
        return;
    }

    // B(t) = (1 - t) q0 + t q2 + t(1 - t) dd; exact max deviation from chord (q0, q2) is ||dd|| / 4.
    let ddx = 2.0 * q1[0] - (q0[0] + q2[0]);
    let ddy = 2.0 * q1[1] - (q0[1] + q2[1]);
    let dd_len_sq = ddx * ddx + ddy * ddy;
    let dd_len = dd_len_sq.sqrt();
    if dd_len <= 4.0 * tol {
        each_line(endpoints.0, endpoints.1);
        return;
    }

    // Rigid + uniform-scale mapping to canonical parabola y = x²:
    //   x(t) = x0 + (x2 - x0) t,  x0 = d0 / cross,  x2 = d2 / cross,  scale = cross² / ||dd||³.
    let d0 = (q1[0] - q0[0]) * ddx + (q1[1] - q0[1]) * ddy;
    let d2 = (q2[0] - q1[0]) * ddx + (q2[1] - q1[1]) * ddy;
    let cross = (q2[0] - q0[0]) * ddy - (q2[1] - q0[1]) * ddx;

    // Collinear or hairline parabola: perpendicular width <= 1e-12 * ||dd||. Split at the turning
    // point if the curve folds back inside (0, 1); otherwise a single chord is exact.
    if cross.abs() <= 1e-12 * dd_len_sq {
        let t_star = d0 / dd_len_sq;
        let u_star = -d2 / dd_len_sq;
        if t_star > 0.0 && u_star > 0.0 {
            let mid = eval(t_star, u_star);
            each_line(endpoints.0, mid);
            each_line(mid, endpoints.1);
        } else {
            each_line(endpoints.0, endpoints.1);
        }
        return;
    }

    let x0 = d0 / cross;
    let x2 = d2 / cross;
    let scale = (cross * cross) / (dd_len * dd_len_sq);
    let a0 = approx_parabola_integral(x0);
    let a2 = approx_parabola_integral(x2);
    let da = (a2 - a0).abs();

    // When x0 and x2 straddle the vertex x = 0, require s * (I⁻¹(Δa / 2))² <= tol directly
    // (Δa <= 2 * I(sqrt(tol / s))) so tight near-cusps cannot collapse across the apex.
    let count = if x0 * x2 < 0.0 {
        let step = 2.0 * approx_parabola_integral((tol / scale).sqrt());
        if step > 0.0 {
            da / step
        } else {
            f64::from(MAX_QUAD_SEGMENTS)
        }
    } else {
        0.5 * da * (scale / tol).sqrt()
    };
    let n = if count.is_nan() || count <= 1.0 {
        1
    } else if count >= f64::from(MAX_QUAD_SEGMENTS) {
        MAX_QUAD_SEGMENTS
    } else {
        (count.ceil() as u32).clamp(1, MAX_QUAD_SEGMENTS)
    };
    if n <= 1 {
        each_line(endpoints.0, endpoints.1);
        return;
    }

    // Map through the inverse at both ends so every interior parameter stays strictly in (0, 1).
    let u0 = approx_parabola_inv_integral(a0);
    let u2 = approx_parabola_inv_integral(a2);
    let du = u2 - u0;
    if du == 0.0 || !du.is_finite() {
        each_line(endpoints.0, endpoints.1);
        return;
    }

    let inv_n = 1.0 / f64::from(n);
    let mut previous = endpoints.0;
    for i in 1..n {
        let a = (a0 * f64::from(n - i) + a2 * f64::from(i)) * inv_n;
        let u = approx_parabola_inv_integral(a);
        let t = ((u - u0) / du).clamp(0.0, 1.0);
        let s = ((u2 - u) / du).clamp(0.0, 1.0);
        let point = eval(t, s);
        each_line(previous, point);
        previous = point;
    }
    each_line(previous, endpoints.1);
}

fn flatten_quad(p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], tol: f64, each_line: &mut impl FnMut([f32; 2], [f32; 2])) {
    let quad = [to_f64(p0), to_f64(p1), to_f64(p2)];
    flatten_quad_guided((p0, p2), quad, tol, each_line, |t, u| eval_quad(quad, t, u));
}

fn flatten_cubic(pts: [[f32; 2]; 4], tol: f64, each_line: &mut impl FnMut([f32; 2], [f32; 2])) {
    let c = [to_f64(pts[0]), to_f64(pts[1]), to_f64(pts[2]), to_f64(pts[3])];
    if !(is_finite_point(c[0]) && is_finite_point(c[1]) && is_finite_point(c[2]) && is_finite_point(c[3])) {
        return;
    }

    // Midpoint-quadratic elevation error is ||(P3 - P0) + 3(P1 - P2)|| / (12 * sqrt(3)).
    // Splitting into n equal-parameter sub-cubics scales that bound by 1 / n³ (squared: 1 / n⁶,
    // with (12 * sqrt(3))² = 432). Budgeting 0.2 * tol for degree reduction and 0.7 * tol for
    // parabola flattening keeps total chord error <= tol while sampling points on the exact cubic.
    let vx = (c[3][0] - c[0][0]) + 3.0 * (c[1][0] - c[2][0]);
    let vy = (c[3][1] - c[0][1]) + 3.0 * (c[1][1] - c[2][1]);
    let v_len_sq = vx * vx + vy * vy;
    let q_tol = 0.2 * tol;
    let f_tol = 0.7 * tol;
    let max_v_sq = 432.0 * q_tol * q_tol;
    let n_quads = if v_len_sq <= max_v_sq {
        1
    } else {
        let count = (v_len_sq / max_v_sq).powf(1.0 / 6.0);
        if count.is_nan() || count <= 1.0 {
            1
        } else if count >= f64::from(MAX_CUBIC_QUADS) {
            MAX_CUBIC_QUADS
        } else {
            (count.ceil() as u32).clamp(1, MAX_CUBIC_QUADS)
        }
    };

    if n_quads == 1 {
        let q1 = [
            0.25 * (3.0 * (c[1][0] + c[2][0]) - (c[0][0] + c[3][0])),
            0.25 * (3.0 * (c[1][1] + c[2][1]) - (c[0][1] + c[3][1])),
        ];
        flatten_quad_guided((pts[0], pts[3]), [c[0], q1, c[3]], f_tol, each_line, |t, u| {
            let pt = eval_cubic(c, t, u);
            [pt[0] as f32, pt[1] as f32]
        });
        return;
    }

    let inv_n = 1.0 / f64::from(n_quads);
    let mut prev_pt = c[0];
    let mut prev_out = pts[0];
    let mut prev_d3 = [c[1][0] - c[0][0], c[1][1] - c[0][1]];
    for k in 0..n_quads {
        let (next_pt, next_out, next_d3) = if k + 1 == n_quads {
            (c[3], pts[3], [c[3][0] - c[2][0], c[3][1] - c[2][1]])
        } else {
            let t1 = f64::from(k + 1) * inv_n;
            let u1 = f64::from(n_quads - 1 - k) * inv_n;
            let pt = eval_cubic(c, t1, u1);
            let d3 = eval_cubic_deriv3(c, t1, u1);
            (pt, [pt[0] as f32, pt[1] as f32], d3)
        };
        let s0 = prev_pt;
        let s3 = next_pt;
        let s1 = [s0[0] + inv_n * prev_d3[0], s0[1] + inv_n * prev_d3[1]];
        let s2 = [s3[0] - inv_n * next_d3[0], s3[1] - inv_n * next_d3[1]];
        let q1 = [0.25 * (3.0 * (s1[0] + s2[0]) - (s0[0] + s3[0])), 0.25 * (3.0 * (s1[1] + s2[1]) - (s0[1] + s3[1]))];
        let sub = [s0, s1, s2, s3];
        flatten_quad_guided((prev_out, next_out), [s0, q1, s3], f_tol, each_line, |t, u| {
            let pt = eval_cubic(sub, t, u);
            [pt[0] as f32, pt[1] as f32]
        });
        prev_pt = next_pt;
        prev_out = next_out;
        prev_d3 = next_d3;
    }
}

/// The outline's verbs and points, already in tile pixels, handed to `each_line` as line segments.
/// Every contour is closed, whether or not it ends in an explicit close.
pub(crate) fn flatten(
    verbs: &[u8],
    points: &mut dyn Iterator<Item = [f32; 2]>,
    transform: Transform,
    mut each_line: impl FnMut([f32; 2], [f32; 2]),
) {
    let mut start = [0.0_f32; 2];
    let mut current = [0.0_f32; 2];
    let mut open = false;
    let mut next = || transform.apply(points.next().expect("path data holds a point for every verb operand"));
    for &verb in verbs {
        match verb {
            MOVE => {
                if open {
                    close(current, start, &mut each_line);
                }
                start = next();
                current = start;
                open = true;
            }
            LINE => {
                let to = next();
                each_line(current, to);
                current = to;
            }
            QUAD => {
                let (c, to) = (next(), next());
                flatten_quad(current, c, to, TOLERANCE_PX, &mut each_line);
                current = to;
            }
            CUBIC => {
                let (c1, c2, to) = (next(), next(), next());
                flatten_cubic([current, c1, c2, to], TOLERANCE_PX, &mut each_line);
                current = to;
            }
            CLOSE => {
                close(current, start, &mut each_line);
                current = start;
                open = false;
            }
            other => panic!("path data holds an unknown verb {other}"),
        }
    }
    if open {
        close(current, start, &mut each_line);
    }
}

/// A contour ending at `current` is closed back to its `start`, unless it is already there.
fn close(current: [f32; 2], start: [f32; 2], each_line: &mut impl FnMut([f32; 2], [f32; 2])) {
    if current != start {
        each_line(current, start);
    }
}

/// Fills `out` (`w * h` bytes, row-major) with the nonzero coverage of the outline under
/// `transform`, reusing `scratch`.
pub(crate) fn fill(
    scratch: &mut Scratch,
    verbs: &[u8],
    points: &mut dyn Iterator<Item = [f32; 2]>,
    transform: Transform,
    w: u32,
    h: u32,
    out: &mut Vec<u8>,
) {
    let (w, h) = (w as usize, h as usize);
    let stride = w + 2;
    scratch.acc.clear();
    scratch.acc.resize(stride * h, 0.0);
    let mut accumulator = Accumulator { acc: &mut scratch.acc, w, h, stride };
    flatten(verbs, points, transform, |from, to| accumulator.line(from, to));
    out.clear();
    out.reserve(w * h);
    for row in scratch.acc.chunks_exact(stride) {
        let mut sum = 0.0_f32;
        for &delta in &row[..w] {
            sum += delta;
            let coverage = sum.abs().min(1.0);
            out.push((coverage * 255.0 + 0.5) as u8);
        }
    }
}
