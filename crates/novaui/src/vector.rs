//! Vector marks given as data: an SVG path outline (`M L H V C Q Z`, absolute and relative) in
//! a square `view` box, filled with the non-zero rule into an A8 coverage tile. The `Path`
//! element draws one in its `fg`, as an icon is drawn; apps and plugin fragments (dsl.rs
//! `parse_fragment`) use it for marks the built-in icon set does not have.

use std::sync::Arc;

/// At most this many commands in one outline.
pub const MAX_CMDS: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cmd {
    Move(f32, f32),
    Line(f32, f32),
    Quad(f32, f32, f32, f32),
    Cubic(f32, f32, f32, f32, f32, f32),
    Close,
}

/// A parsed outline: its commands in absolute view units, its box, and a digest that keys the
/// rasterized tiles (two equal outlines share them).
#[derive(Clone, Debug)]
pub struct Shape {
    cmds: Arc<[Cmd]>,
    pub view: f32,
    pub key: u64,
}

impl PartialEq for Shape {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key && self.view == o.view
    }
}

impl Shape {
    pub fn empty() -> Shape {
        Shape { cmds: Arc::from(Vec::new()), view: 24.0, key: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.cmds.is_empty()
    }

    /// Appends this outline's closed subpaths as quadratic Bézier curves in view-box units
    /// (y-down), auto-closing any open subpath to match [`rasterize`]'s non-zero fill rule.
    pub(crate) fn to_quad_curves(&self, out: &mut Vec<crate::render::slug::QuadCurve>) {
        use crate::render::slug::{push_cubic_as_quads, QuadCurve};
        if self.cmds.is_empty() || !self.view.is_finite() || self.view <= 0.0 {
            return;
        }
        let tol = (self.view * 1e-3).max(1e-4);
        let push_line = |a: [f32; 2], b: [f32; 2], out: &mut Vec<QuadCurve>| {
            if a != b {
                out.push(QuadCurve { p0: a, p1: [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])], p2: b });
            }
        };
        let (mut cx, mut cy, mut sx, mut sy) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
        let mut open = false;
        for c in self.cmds.iter() {
            match *c {
                Cmd::Move(x, y) => {
                    if open {
                        push_line([cx, cy], [sx, sy], out);
                    }
                    (cx, cy, sx, sy) = (x, y, x, y);
                    open = true;
                }
                Cmd::Line(x, y) => {
                    push_line([cx, cy], [x, y], out);
                    (cx, cy) = (x, y);
                    open = true;
                }
                Cmd::Quad(x1, y1, x, y) => {
                    out.push(QuadCurve { p0: [cx, cy], p1: [x1, y1], p2: [x, y] });
                    (cx, cy) = (x, y);
                    open = true;
                }
                Cmd::Cubic(x1, y1, x2, y2, x, y) => {
                    push_cubic_as_quads([cx, cy], [x1, y1], [x2, y2], [x, y], tol, 0, out);
                    (cx, cy) = (x, y);
                    open = true;
                }
                Cmd::Close => {
                    push_line([cx, cy], [sx, sy], out);
                    (cx, cy) = (sx, sy);
                    open = false;
                }
            }
        }
        if open {
            push_line([cx, cy], [sx, sy], out);
        }
    }
}

/// Parses an SVG path's `d` in a `view`-unit square. Coordinates must stay within
/// [-view, 2·view]; `S T A` are not supported.
pub fn parse(d: &str, view: f32) -> Result<Shape, String> {
    if !(view > 0.0 && view <= 4096.0) {
        return Err(format!("view must be in (0, 4096], got {view}"));
    }
    let b = d.as_bytes();
    let mut i = 0;
    let skip = |i: &mut usize| {
        while *i < b.len() && (b[*i].is_ascii_whitespace() || b[*i] == b',') {
            *i += 1;
        }
    };
    let number = |i: &mut usize| -> Option<f32> {
        skip(i);
        let s = *i;
        if *i < b.len() && (b[*i] == b'-' || b[*i] == b'+') {
            *i += 1;
        }
        let mut dot = false;
        let mut digits = 0;
        while *i < b.len() && (b[*i].is_ascii_digit() || (b[*i] == b'.' && !dot)) {
            dot |= b[*i] == b'.';
            digits += usize::from(b[*i].is_ascii_digit());
            *i += 1;
        }
        if digits > 0 && *i < b.len() && (b[*i] == b'e' || b[*i] == b'E') {
            let save = *i;
            *i += 1;
            if *i < b.len() && (b[*i] == b'-' || b[*i] == b'+') {
                *i += 1;
            }
            let e0 = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            if *i == e0 {
                *i = save;
            }
        }
        if digits == 0 {
            *i = s;
            return None;
        }
        d[s..*i].parse().ok()
    };
    let (lo, hi) = (-view, 2.0 * view);
    let mut out: Vec<Cmd> = Vec::new();
    let (mut cx, mut cy, mut sx, mut sy) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut cmd = 0u8;
    loop {
        skip(&mut i);
        if i >= b.len() {
            break;
        }
        if b[i].is_ascii_alphabetic() {
            cmd = b[i];
            i += 1;
        } else if cmd == 0 {
            return Err(format!("a path starts with a command, found '{}'", b[i] as char));
        }
        let rel = cmd.is_ascii_lowercase();
        let (ox, oy) = if rel { (cx, cy) } else { (0.0, 0.0) };
        let n = |i: &mut usize| number(i).ok_or_else(|| format!("'{}' needs numbers", cmd as char));
        let p = match cmd.to_ascii_uppercase() {
            b'M' => {
                let (x, y) = (n(&mut i)? + ox, n(&mut i)? + oy);
                (cx, cy, sx, sy) = (x, y, x, y);
                // Further pairs after M are lines.
                cmd = if rel { b'l' } else { b'L' };
                Cmd::Move(x, y)
            }
            b'L' => {
                (cx, cy) = (n(&mut i)? + ox, n(&mut i)? + oy);
                Cmd::Line(cx, cy)
            }
            b'H' => {
                cx = n(&mut i)? + ox;
                Cmd::Line(cx, cy)
            }
            b'V' => {
                cy = n(&mut i)? + if rel { cy } else { 0.0 };
                Cmd::Line(cx, cy)
            }
            b'Q' => {
                let (x1, y1) = (n(&mut i)? + ox, n(&mut i)? + oy);
                (cx, cy) = (n(&mut i)? + ox, n(&mut i)? + oy);
                Cmd::Quad(x1, y1, cx, cy)
            }
            b'C' => {
                let (x1, y1) = (n(&mut i)? + ox, n(&mut i)? + oy);
                let (x2, y2) = (n(&mut i)? + ox, n(&mut i)? + oy);
                (cx, cy) = (n(&mut i)? + ox, n(&mut i)? + oy);
                Cmd::Cubic(x1, y1, x2, y2, cx, cy)
            }
            b'Z' => {
                (cx, cy) = (sx, sy);
                cmd = 0;
                Cmd::Close
            }
            c => return Err(format!("path command '{}' is not supported (M L H V C Q Z)", c as char)),
        };
        let pts: &[f32] = match &p {
            Cmd::Move(x, y) | Cmd::Line(x, y) => &[*x, *y],
            Cmd::Quad(a, b2, c, d2) => &[*a, *b2, *c, *d2],
            Cmd::Cubic(a, b2, c, d2, e, f) => &[*a, *b2, *c, *d2, *e, *f],
            Cmd::Close => &[],
        };
        if pts.iter().any(|v| !v.is_finite() || *v < lo || *v > hi) {
            return Err(format!("path coordinates must stay within [{lo}, {hi}]"));
        }
        out.push(p);
        if out.len() > MAX_CMDS {
            return Err(format!("a path has at most {MAX_CMDS} commands"));
        }
    }
    // FNV-1a over the commands' bits and the box: the tiles' key.
    let mut h: u64 = 0xcbf29ce484222325;
    let mut feed = |v: u32| {
        for byte in v.to_le_bytes() {
            h = (h ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    };
    feed(view.to_bits());
    for c in &out {
        match *c {
            Cmd::Move(x, y) => [1.0, x, y].iter().for_each(|v| feed(v.to_bits())),
            Cmd::Line(x, y) => [2.0, x, y].iter().for_each(|v| feed(v.to_bits())),
            Cmd::Quad(a, b2, c2, d2) => [3.0, a, b2, c2, d2].iter().for_each(|v| feed(v.to_bits())),
            Cmd::Cubic(a, b2, c2, d2, e, f) => [4.0, a, b2, c2, d2, e, f].iter().for_each(|v| feed(v.to_bits())),
            Cmd::Close => feed(5),
        }
    }
    Ok(Shape { cmds: Arc::from(out), view, key: h.max(1) })
}

/// A rasterized shape: `px`² A8 coverage and the box its ink covers (x0, y0, x1, y1) in pixels.
pub struct Tile {
    pub px: u32,
    pub a8: Vec<u8>,
    pub ink: [f32; 4],
}

/// The flattening tolerance, in pixels: how far a chord may stray from its curve.
const TOLERANCE_PX: f64 = 0.02;
/// Maximum equal-parameter quadratic sub-segments a single cubic Bézier is split into.
const MAX_CUBIC_QUADS: u32 = 64;
/// Maximum chords a single quadratic Bézier is flattened into.
const MAX_QUAD_SEGMENTS: u32 = 512;
/// Tiles up to this side length accumulate on the stack without a scratch heap allocation.
const STACK_SIDE: usize = 32;

/// Exact signed-area accumulator for one tile. Rows are `stride = w + 2` wide so a deposit one
/// cell past the last covered column never spills into the next row.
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
            let x_next = if bottom == p1[1] { p1[0] } else { (p0[0] + dxdy * (bottom - p0[1])).clamp(x_low, x_high) };
            let d = dy * direction;
            let (x0, x1) = if x < x_next { (x, x_next) } else { (x_next, x) };
            let x0_floor = x0.floor();
            let x0_index = x0_floor as usize;
            let x1_ceil = x1.ceil();
            let x1_index = x1_ceil as usize;
            if x1_index <= x0_index + 1 {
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

/// Evaluates a quadratic Bézier symmetrically at `(t, u = 1 - t)`.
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

/// Flattens a curve guided by the quadratic Bézier `quad` using Raph Levien's canonical parabola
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

    let ddx = 2.0 * q1[0] - (q0[0] + q2[0]);
    let ddy = 2.0 * q1[1] - (q0[1] + q2[1]);
    let dd_len_sq = ddx * ddx + ddy * ddy;
    let dd_len = dd_len_sq.sqrt();
    if dd_len <= 4.0 * tol {
        each_line(endpoints.0, endpoints.1);
        return;
    }

    let d0 = (q1[0] - q0[0]) * ddx + (q1[1] - q0[1]) * ddy;
    let d2 = (q2[0] - q1[0]) * ddx + (q2[1] - q1[1]) * ddy;
    let cross = (q2[0] - q0[0]) * ddy - (q2[1] - q0[1]) * ddx;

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

/// Fills the shape (non-zero) into a `px`-square tile using exact signed-area accumulation and
/// Raph Levien's analytical parabola flattening; open contours are closed.
pub fn rasterize(s: &Shape, px: u32) -> Tile {
    let px = px.clamp(1, 1024);
    let side = px as usize;
    if s.cmds.is_empty() || !s.view.is_finite() || s.view <= 0.0 {
        return Tile { px, a8: vec![0u8; side * side], ink: [0.0; 4] };
    }
    let k = px as f32 / s.view;
    let stride = side + 2;
    let mut stack_acc = [0.0_f32; STACK_SIDE * (STACK_SIDE + 2)];
    let mut heap_acc = Vec::new();
    let acc: &mut [f32] = if side <= STACK_SIDE {
        &mut stack_acc[..stride * side]
    } else {
        heap_acc.resize(stride * side, 0.0);
        &mut heap_acc
    };
    let mut accumulator = Accumulator { acc, w: side, h: side, stride };
    let (mut cx, mut cy, mut sx, mut sy) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    let mut open = false;
    let p = |x: f32, y: f32| [x * k, y * k];
    // A contour ends with a line back to its start, unless it is there already.
    let close = |acc: &mut Accumulator<'_>, (cx, cy): (f32, f32), (sx, sy): (f32, f32)| {
        if (cx, cy) != (sx, sy) {
            acc.line(p(cx, cy), p(sx, sy));
        }
    };
    for c in s.cmds.iter() {
        match *c {
            Cmd::Move(x, y) => {
                if open {
                    close(&mut accumulator, (cx, cy), (sx, sy));
                }
                (cx, cy, sx, sy) = (x, y, x, y);
                open = true;
            }
            Cmd::Line(x, y) => {
                accumulator.line(p(cx, cy), p(x, y));
                (cx, cy) = (x, y);
            }
            Cmd::Quad(x1, y1, x, y) => {
                flatten_quad(p(cx, cy), p(x1, y1), p(x, y), TOLERANCE_PX, &mut |a, b| accumulator.line(a, b));
                (cx, cy) = (x, y);
            }
            Cmd::Cubic(x1, y1, x2, y2, x, y) => {
                flatten_cubic([p(cx, cy), p(x1, y1), p(x2, y2), p(x, y)], TOLERANCE_PX, &mut |a, b| {
                    accumulator.line(a, b);
                });
                (cx, cy) = (x, y);
            }
            Cmd::Close => {
                close(&mut accumulator, (cx, cy), (sx, sy));
                (cx, cy) = (sx, sy);
                open = false;
            }
        }
    }
    if open {
        close(&mut accumulator, (cx, cy), (sx, sy));
    }

    // Write coverage bytes and compute ink bounds in a single scan over the accumulation rows.
    let mut a8 = Vec::with_capacity(side * side);
    let (mut x0, mut y0, mut x1, mut y1) = (px, px, 0u32, 0u32);
    for (y, row) in accumulator.acc.chunks_exact(stride).enumerate() {
        let mut sum = 0.0_f32;
        let mut row_x0 = px;
        let mut row_x1 = 0u32;
        for (x, &delta) in row[..side].iter().enumerate() {
            sum += delta;
            let a = (sum.abs().min(1.0) * 255.0 + 0.5) as u8;
            a8.push(a);
            if a != 0 {
                let xu = x as u32;
                if row_x0 == px {
                    row_x0 = xu;
                }
                row_x1 = xu + 1;
            }
        }
        if row_x1 > 0 {
            let yu = y as u32;
            x0 = x0.min(row_x0);
            x1 = x1.max(row_x1);
            if y0 == px {
                y0 = yu;
            }
            y1 = yu + 1;
        }
    }
    let ink = if x1 > x0 { [x0 as f32, y0 as f32, x1 as f32, y1 as f32] } else { [0.0; 4] };
    Tile { px, a8, ink }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cov(t: &Tile, x: u32, y: u32) -> u8 {
        t.a8[(y * t.px + x) as usize]
    }

    #[test]
    fn a_square_fills_its_box_and_nothing_else() {
        let s = parse("M4 4H20V20H4Z", 24.0).unwrap();
        let t = rasterize(&s, 24);
        assert_eq!(cov(&t, 12, 12), 255);
        assert_eq!(cov(&t, 2, 2), 0);
        assert_eq!(t.ink, [4.0, 4.0, 20.0, 20.0]);
        // Doubling the pixels doubles the ink box.
        assert_eq!(rasterize(&s, 48).ink, [8.0, 8.0, 40.0, 40.0]);
    }

    #[test]
    fn relative_commands_match_absolute_ones() {
        let a = parse("M4 4 L20 4 L20 20 L4 20 Z", 24.0).unwrap();
        let r = parse("m4 4 h16 v16 h-16 z", 24.0).unwrap();
        assert_eq!(rasterize(&a, 24).a8, rasterize(&r, 24).a8);
        // Implicit lines after a move.
        let m = parse("M4 4 20 4 20 20 4 20z", 24.0).unwrap();
        assert_eq!(rasterize(&a, 24).a8, rasterize(&m, 24).a8);
    }

    #[test]
    fn a_hole_wound_the_other_way_stays_empty() {
        let s = parse("M2 2H22V22H2Z M8 8V16H16V8Z", 24.0).unwrap();
        let t = rasterize(&s, 24);
        assert_eq!(cov(&t, 12, 12), 0, "the hole");
        assert_eq!(cov(&t, 4, 12), 255, "the ring");
    }

    #[test]
    fn curves_fill_inside_their_hull() {
        let s = parse("M2 12 C2 4 22 4 22 12 C22 20 2 20 2 12Z", 24.0).unwrap();
        let t = rasterize(&s, 24);
        assert_eq!(cov(&t, 12, 12), 255);
        assert_eq!(cov(&t, 1, 1), 0);
        let q = parse("M2 20 Q12 0 22 20Z", 24.0).unwrap();
        assert_eq!(cov(&rasterize(&q, 24), 12, 16), 255);
    }

    #[test]
    fn bad_outlines_are_refused() {
        assert!(parse("L4 4", 24.0).is_ok(), "a line from the origin is still an outline");
        assert!(parse("4 4", 24.0).is_err());
        assert!(parse("M0 0 A5 5 0 0 1 10 10", 24.0).is_err(), "arcs unsupported");
        assert!(parse("M0 0 L100 0", 24.0).is_err(), "out of the box's reach");
        assert!(parse("M0 0 L", 24.0).is_err(), "missing numbers");
        assert!(parse("M0 0", 0.0).is_err());
        let long = "M0 0".to_string() + &" L1 1".repeat(MAX_CMDS + 1);
        assert!(parse(&long, 24.0).is_err());
    }

    #[test]
    fn equal_outlines_share_a_key() {
        let a = parse("M4 4H20V20H4Z", 24.0).unwrap();
        let b = parse("M 4,4 H 20 V 20 H 4 Z", 24.0).unwrap();
        let c = parse("M4 4H20V21H4Z", 24.0).unwrap();
        assert_eq!(a.key, b.key);
        assert_ne!(a.key, c.key);
    }

    #[test]
    fn to_quad_curves_closes_subpaths_and_matches_slug_fill() {
        use crate::render::slug::{eval_coverage, SlugAtlas};
        let mut atlas = SlugAtlas::new();

        // Open square subpath is auto-closed and fills identically to a closed one.
        let open_sq = parse("M4 4 H20 V20 H4", 24.0).unwrap();
        let mut curves = Vec::new();
        open_sq.to_quad_curves(&mut curves);
        assert_eq!(curves.len(), 4);
        let sq_entry = atlas.insert_curves(&curves).unwrap();
        assert_eq!(sq_entry.bounds, [4.0, 4.0, 20.0, 20.0]);
        assert_eq!(eval_coverage(atlas.data(), sq_entry.header, [0.5, 0.5], 32.0, 32.0), 1.0);

        // Ring with hole (non-zero winding) and cubic curve shape both convert cleanly.
        let ring = parse("M2 2H22V22H2Z M8 8V16H16V8Z", 24.0).unwrap();
        curves.clear();
        ring.to_quad_curves(&mut curves);
        let ring_entry = atlas.insert_curves(&curves).unwrap();
        assert_eq!(eval_coverage(atlas.data(), ring_entry.header, [0.5, 0.5], 32.0, 32.0), 0.0);
        assert_eq!(eval_coverage(atlas.data(), ring_entry.header, [0.15, 0.5], 32.0, 32.0), 1.0);

        let lens = parse("M2 12 C2 4 22 4 22 12 C22 20 2 20 2 12Z", 24.0).unwrap();
        curves.clear();
        lens.to_quad_curves(&mut curves);
        let lens_entry = atlas.insert_curves(&curves).unwrap();
        assert_eq!(eval_coverage(atlas.data(), lens_entry.header, [0.5, 0.5], 32.0, 32.0), 1.0);
        assert_eq!(eval_coverage(atlas.data(), lens_entry.header, [0.05, 0.05], 32.0, 32.0), 0.0);

        // Empty shape emits nothing.
        curves.clear();
        Shape::empty().to_quad_curves(&mut curves);
        assert!(curves.is_empty());
    }
}
