//! Software backend: CPU rasteriser for every primitive, matching `prims.wgsl` within 2/255.
//! Pixels are premultiplied, packed 0xAARRGGBB (BGRA in memory, the layout of a top-down 32-bit
//! DIB). Uses Blinn (1995) exact fixed-point Z_255 compositing, 9-slice analytical span
//! decomposition, D_2 dihedral symmetry for shadows, reusable dual-Kawase scratch buffers, and
//! deterministic band-parallel rasterisation. Window presentation: `SetDIBitsToDevice` of the
//! damage rows.

use crate::geom::*;
use crate::render::primitive::*;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;

const INV_255: f32 = 1.0 / 255.0;

pub struct Surface {
    pub w: i32,
    pub h: i32,
    pub px: Vec<u32>,
}

impl Surface {
    fn new(w: i32, h: i32) -> Self {
        let len = (w.max(0) as usize).saturating_mul(h.max(0) as usize);
        Surface { w, h, px: vec![0; len] }
    }
    fn resize_reuse(&mut self, w: i32, h: i32) {
        self.w = w;
        self.h = h;
        let len = (w.max(0) as usize).saturating_mul(h.max(0) as usize);
        self.px.resize(len, 0);
    }
    fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }
}

/// A mutable view over a contiguous horizontal band of rows `[y0 .. y0 + rows)` in a `Surface`.
struct SurfaceBand<'a> {
    w: i32,
    y0: i32,
    px: &'a mut [u32],
}

impl<'a> SurfaceBand<'a> {
    fn full(s: &'a mut Surface) -> Self {
        SurfaceBand { w: s.w, y0: 0, px: &mut s.px }
    }

    #[inline(always)]
    fn row_mut(&mut self, y: i32) -> &mut [u32] {
        let w = self.w as usize;
        let start = (y - self.y0) as usize * w;
        &mut self.px[start..start + w]
    }

    /// Borrows two distinct rows `y_lo < y_hi` mutably at the same time.
    #[inline(always)]
    fn two_rows_mut(&mut self, y_lo: i32, y_hi: i32) -> (&mut [u32], &mut [u32]) {
        debug_assert!(y_lo < y_hi);
        let w = self.w as usize;
        let lo_start = (y_lo - self.y0) as usize * w;
        let hi_start = (y_hi - self.y0) as usize * w;
        let (head, tail) = self.px.split_at_mut(hi_start);
        (&mut head[lo_start..lo_start + w], &mut tail[..w])
    }

    fn fill(&mut self, clip: Rect, v: u32) {
        let x0 = clip.x as usize;
        let x1 = clip.r() as usize;
        for y in clip.y..clip.b() {
            self.row_mut(y)[x0..x1].fill(v);
        }
    }
}

/// Immutable shared resources read during rasterisation (`Send + Sync` on every platform).
#[derive(Clone, Copy)]
struct RasterCtx<'a> {
    layers: &'a HashMap<u32, Surface>,
    images: &'a HashMap<u32, Surface>,
    atlas: &'a [u8],
    slug: &'a [[f32; 4]],
}

pub struct Software {
    pub canvas: Surface,
    layers: HashMap<u32, Surface>,
    images: HashMap<u32, Surface>,
    atlas: Vec<u8>,
    slug: Vec<[f32; 4]>,
    blur_scratch: Vec<Surface>,
    #[cfg(target_os = "linux")]
    pub(crate) wayland: Option<crate::platform::wayland::Presenter>,
    #[cfg(windows)]
    pub hwnd: Option<windows::Win32::Foundation::HWND>,
}

fn max_worker_threads() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8))
}

struct PoolState {
    epoch: u64,
    next_idx: usize,
    count: usize,
    remaining: usize,
    run: Option<fn(*const (), usize)>,
    ctx: *const (),
}

// SAFETY: `ctx` points to a stack-local closure on the dispatching thread, which waits inside
// `WaitGuard::drop` until `remaining == 0` before returning or unwinding; each worker receives a
// distinct band index in `0..count` operating on a disjoint row slice.
unsafe impl Send for PoolState {}

struct PoolShared {
    state: Mutex<PoolState>,
    wake_workers: Condvar,
    wake_done: Condvar,
}

struct BandPool {
    workers: usize,
    dispatch: Mutex<()>,
    shared: Arc<PoolShared>,
}

struct WaitGuard<'a> {
    shared: &'a PoolShared,
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.remaining > 0 {
            st = self.shared.wake_done.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.run = None;
        st.ctx = std::ptr::null();
        st.count = 0;
        st.next_idx = 0;
    }
}

impl BandPool {
    fn new(workers: usize) -> Self {
        let shared = Arc::new(PoolShared {
            state: Mutex::new(PoolState {
                epoch: 0,
                next_idx: 0,
                count: 0,
                remaining: 0,
                run: None,
                ctx: std::ptr::null(),
            }),
            wake_workers: Condvar::new(),
            wake_done: Condvar::new(),
        });
        let mut spawned = 0usize;
        for _ in 0..workers {
            let shared = shared.clone();
            if std::thread::Builder::new()
                .name("novaui-sw-band".into())
                .spawn(move || loop {
                    let (epoch, idx, run, ctx) = {
                        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        while st.next_idx >= st.count {
                            st = shared.wake_workers.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        let idx = st.next_idx;
                        st.next_idx += 1;
                        (st.epoch, idx, st.run, st.ctx)
                    };
                    if let Some(run) = run {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(ctx, idx)));
                    }
                    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.epoch == epoch && st.remaining > 0 {
                        st.remaining -= 1;
                        if st.remaining == 0 {
                            shared.wake_done.notify_one();
                        }
                    }
                })
                .is_ok()
            {
                spawned += 1;
            }
        }
        BandPool { workers: spawned, dispatch: Mutex::new(()), shared }
    }

    /// Runs `f(0)..f(count - 1)` on persistent worker threads while the caller runs `f(count)`.
    /// Falls back to sequential execution when the pool is busy or has no workers.
    fn dispatch<F: Fn(usize) + Sync>(&self, count: usize, f: &F) {
        if count == 0 || self.workers == 0 {
            for i in 0..=count {
                f(i);
            }
            return;
        }
        let Ok(_guard) = self.dispatch.try_lock() else {
            for i in 0..=count {
                f(i);
            }
            return;
        };
        fn trampoline<F: Fn(usize) + Sync>(ctx: *const (), idx: usize) {
            // SAFETY: `ctx` points to the live `f: &F` on the caller's stack; `WaitGuard::drop`
            // blocks until every worker finishes before returning or unwinding.
            unsafe { (*(ctx as *const F))(idx) };
        }
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.epoch = st.epoch.wrapping_add(1);
            st.next_idx = 0;
            st.count = count;
            st.remaining = count;
            st.run = Some(trampoline::<F>);
            st.ctx = (f as *const F).cast();
        }
        if count == 1 {
            self.shared.wake_workers.notify_one();
        } else {
            self.shared.wake_workers.notify_all();
        }
        let wait = WaitGuard { shared: &self.shared };
        f(count);
        drop(wait);
    }
}

fn band_pool(max_threads: usize) -> &'static BandPool {
    static POOL: OnceLock<BandPool> = OnceLock::new();
    POOL.get_or_init(|| BandPool::new(max_threads.saturating_sub(1)))
}

#[derive(Clone, Copy)]
struct BandSpec {
    ptr: usize,
    len: usize,
    w: i32,
    y0: i32,
    clip: Rect,
}

/// Exact rounding division by 255 (Blinn, 1995): returns `round(x / 255.0)` for all
/// `x in 0..=65535` (in particular every `a * b` with `a, b in 0..=255`).
#[inline(always)]
const fn div255(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

#[inline(always)]
fn quantize_premul(c: [f32; 4]) -> (u32, u32, u32, u32) {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    (q(c[3]), q(c[0]), q(c[1]), q(c[2]))
}

/// Premultiplied source-over onto a packed `0xAARRGGBB` pixel using Blinn (1995) exact
/// fixed-point division in 16-bit SWAR lanes. Caller guarantees `sr, sg, sb <= sa <= 255`.
#[inline(always)]
fn over_premul_valid_u32(dst: &mut u32, sa: u32, src: u32) {
    if sa == 0 {
        return;
    }
    if sa == 255 {
        *dst = src;
        return;
    }
    let d = *dst;
    let inv_a = 255 - sa;
    let rb = d & 0x00FF_00FF;
    let ag = (d >> 8) & 0x00FF_00FF;
    let trb = rb.wrapping_mul(inv_a).wrapping_add(0x0080_0080);
    let tag = ag.wrapping_mul(inv_a).wrapping_add(0x0080_0080);
    let rb_out = ((trb.wrapping_add((trb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let ag_out = tag.wrapping_add((tag >> 8) & 0x00FF_00FF) & 0xFF00_FF00;
    *dst = src.wrapping_add(ag_out | rb_out);
}

/// General premultiplied source-over onto a packed `0xAARRGGBB` pixel (`sa, sr, sg, sb in 0..=255`).
/// Handles additive or out-of-range premultiplied channels (`rgb > a`) with per-channel clamping.
#[inline(always)]
fn over_premul_u32(dst: &mut u32, sa: u32, sr: u32, sg: u32, sb: u32) {
    if (sa | sr | sg | sb) == 0 {
        return;
    }
    if sa >= 255 {
        *dst = (255 << 24) | (sr.min(255) << 16) | (sg.min(255) << 8) | sb.min(255);
        return;
    }
    let d = *dst;
    let inv_a = 255 - sa;
    let oa = (sa + div255((d >> 24) * inv_a)).min(255);
    let or = (sr + div255(((d >> 16) & 0xFF) * inv_a)).min(255);
    let og = (sg + div255(((d >> 8) & 0xFF) * inv_a)).min(255);
    let ob = (sb + div255((d & 0xFF) * inv_a)).min(255);
    *dst = (oa << 24) | (or << 16) | (og << 8) | ob;
}

/// Composites a constant premultiplied colour `(sa, sr, sg, sb)` (`0..=255`) over `row`.
#[inline]
fn over_span_const(row: &mut [u32], sa: u32, sr: u32, sg: u32, sb: u32) {
    if row.is_empty() || (sa | sr | sg | sb) == 0 {
        return;
    }
    let src = (sa.min(255) << 24) | (sr.min(255) << 16) | (sg.min(255) << 8) | sb.min(255);
    if sa >= 255 {
        row.fill(src);
        return;
    }
    let inv_a = 255 - sa;
    if sr <= sa && sg <= sa && sb <= sa {
        for px in row.iter_mut() {
            let d = *px;
            let rb = d & 0x00FF_00FF;
            let ag = (d >> 8) & 0x00FF_00FF;
            let trb = rb.wrapping_mul(inv_a).wrapping_add(0x0080_0080);
            let tag = ag.wrapping_mul(inv_a).wrapping_add(0x0080_0080);
            let rb_out = ((trb.wrapping_add((trb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
            let ag_out = tag.wrapping_add((tag >> 8) & 0x00FF_00FF) & 0xFF00_FF00;
            *px = src.wrapping_add(ag_out | rb_out);
        }
    } else {
        for px in row.iter_mut() {
            let d = *px;
            let oa = (sa + div255((d >> 24) * inv_a)).min(255);
            let or = (sr + div255(((d >> 16) & 0xFF) * inv_a)).min(255);
            let og = (sg + div255(((d >> 8) & 0xFF) * inv_a)).min(255);
            let ob = (sb + div255((d & 0xFF) * inv_a)).min(255);
            *px = (oa << 24) | (or << 16) | (og << 8) | ob;
        }
    }
}

#[inline]
fn premul(c: Color, cov: f32) -> [f32; 4] {
    let a = c[3] * cov;
    [c[0] * a, c[1] * a, c[2] * a, a]
}

#[inline]
fn pack(c: [f32; 4]) -> u32 {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    (q(c[3]) << 24) | (q(c[0]) << 16) | (q(c[1]) << 8) | q(c[2])
}

#[inline]
fn over(dst: &mut u32, s: [f32; 4]) {
    if s[3] <= 0.0 && s[0] <= 0.0 && s[1] <= 0.0 && s[2] <= 0.0 {
        return;
    }
    if s[3] >= 1.0 {
        *dst = pack(s);
        return;
    }
    let d = argb(*dst);
    let k = 1.0 - s[3];
    *dst = pack([s[0] + d[0] * k, s[1] + d[1] * k, s[2] + d[2] * k, s[3] + d[3] * k]);
}

#[inline]
fn scale(c: [f32; 4], k: f32) -> [f32; 4] {
    [c[0] * k, c[1] * k, c[2] * k, c[3] * k]
}

#[inline]
fn is_normal_color(c: Color) -> bool {
    (0.0..=1.0).contains(&c[0])
        && (0.0..=1.0).contains(&c[1])
        && (0.0..=1.0).contains(&c[2])
        && (0.0..=1.0).contains(&c[3])
}

#[inline]
pub fn sd_round_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

#[inline]
fn round_cov(rect: Rect, radius: f32, px: f32, py: f32) -> f32 {
    let hw = rect.w as f32 * 0.5;
    let hh = rect.h as f32 * 0.5;
    let r = radius.min(hw).min(hh);
    (0.5 - sd_round_box(px - (rect.x as f32 + hw), py - (rect.y as f32 + hh), hw, hh, r)).clamp(0.0, 1.0)
}

/// The radius of the corner (cx, cy) from the centre lies toward: 0 where `square` (a mask of
/// `primitive::corner` bits) leaves it square. `prims.wgsl`'s `corner_radius`.
#[inline]
fn corner_radius(cx: f32, cy: f32, r: f32, square: u8) -> f32 {
    use crate::render::primitive::corner;
    let bit = match (cx >= 0.0, cy >= 0.0) {
        (false, false) => corner::TOP_LEFT,
        (true, false) => corner::TOP_RIGHT,
        (true, true) => corner::BOTTOM_RIGHT,
        (false, true) => corner::BOTTOM_LEFT,
    };
    if square & bit != 0 {
        0.0
    } else {
        r
    }
}

#[allow(clippy::too_many_arguments, reason = "the quad's fields, as the shader takes them")]
pub fn quad_color(
    rect: Rect,
    radius: f32,
    square: u8,
    fill: Color,
    border: f32,
    bc: Color,
    px: f32,
    py: f32,
) -> [f32; 4] {
    let hw = rect.w as f32 * 0.5;
    let hh = rect.h as f32 * 0.5;
    let cx = px - (rect.x as f32 + hw);
    let cy = py - (rect.y as f32 + hh);
    let r = corner_radius(cx, cy, radius.min(hw).min(hh), square);
    let d = sd_round_box(cx, cy, hw, hh, r);
    let cov = (0.5 - d).clamp(0.0, 1.0);
    if cov <= 0.0 {
        return [0.0; 4];
    }
    let fill_p = premul(fill, 1.0);
    let c = if border > 0.0 {
        let di = sd_round_box(cx, cy, hw - border, hh - border, (r - border).max(0.0));
        let inside = (0.5 - di).clamp(0.0, 1.0);
        let b = premul(bc, 1.0);
        let inv = 1.0 - inside;
        [
            fill_p[0] * inside + b[0] * inv,
            fill_p[1] * inside + b[1] * inv,
            fill_p[2] * inside + b[2] * inv,
            fill_p[3] * inside + b[3] * inv,
        ]
    } else {
        fill_p
    };
    scale(c, cov)
}

/// Triangular-PDF blue-noise dither in `[-0.5/255, +0.5/255]` from Interleaved Gradient Noise.
#[inline(always)]
fn tri_dither(x: i32, y: i32) -> f32 {
    let u = noise(x, y);
    let t = if u < 0.5 { (2.0 * u).max(0.0).sqrt() - 1.0 } else { 1.0 - (2.0 - 2.0 * u).max(0.0).sqrt() };
    t * (0.5 / 255.0)
}

#[inline(always)]
fn erf_ws(x: f32) -> f32 {
    let s = x.signum();
    let a = x.abs();
    let mut t = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a;
    t *= t;
    s - s / (t * t)
}

#[inline]
fn load_clamped(s: &Surface, x: i32, y: i32) -> [f32; 4] {
    if s.w <= 0 || s.h <= 0 {
        return [0.0; 4];
    }
    let x = x.clamp(0, s.w - 1);
    let y = y.clamp(0, s.h - 1);
    argb(s.px[(y * s.w + x) as usize])
}

#[inline]
fn bilinear(s: &Surface, tx: f32, ty: f32) -> [f32; 4] {
    if s.w <= 0 || s.h <= 0 {
        return [0.0; 4];
    }
    let (qx, qy) = (tx - 0.5, ty - 0.5);
    let (fx, fy) = (qx.floor(), qy.floor());
    let (wx, wy) = (qx - fx, qy - fy);
    let (ix, iy) = (fx as i32, fy as i32);
    let a = load_clamped(s, ix, iy);
    let b = load_clamped(s, ix + 1, iy);
    let c = load_clamped(s, ix, iy + 1);
    let d = load_clamped(s, ix + 1, iy + 1);
    let mut o = [0.0; 4];
    for i in 0..4 {
        let top = a[i] + (b[i] - a[i]) * wx;
        let bot = c[i] + (d[i] - c[i]) * wx;
        o[i] = top + (bot - top) * wy;
    }
    o
}

#[inline(always)]
fn bilinear_from_rows(srow0: &[u32], srow1: &[u32], max_x: i32, wy: f32, tx: f32) -> [f32; 4] {
    let qx = tx - 0.5;
    let fx = qx.floor();
    let wx = qx - fx;
    let ix = fx as i32;
    let ix0 = ix.clamp(0, max_x) as usize;
    let ix1 = (ix + 1).clamp(0, max_x) as usize;
    let a = argb(srow0[ix0]);
    let b = argb(srow0[ix1]);
    let c = argb(srow1[ix0]);
    let d = argb(srow1[ix1]);
    [
        (a[0] + (b[0] - a[0]) * wx) + ((c[0] + (d[0] - c[0]) * wx) - (a[0] + (b[0] - a[0]) * wx)) * wy,
        (a[1] + (b[1] - a[1]) * wx) + ((c[1] + (d[1] - c[1]) * wx) - (a[1] + (b[1] - a[1]) * wx)) * wy,
        (a[2] + (b[2] - a[2]) * wx) + ((c[2] + (d[2] - c[2]) * wx) - (a[2] + (b[2] - a[2]) * wx)) * wy,
        (a[3] + (b[3] - a[3]) * wx) + ((c[3] + (d[3] - c[3]) * wx) - (a[3] + (b[3] - a[3]) * wx)) * wy,
    ]
}

// ---- Dual-Kawase blur (Bjorge, SIGGRAPH 2015) -------------------------------------------------

#[inline(always)]
fn sum_px<const N: usize>(px: [u32; N]) -> (u32, u32) {
    let mut rb = 0u32;
    let mut ag = 0u32;
    for p in px {
        rb += p & 0x00FF_00FF;
        ag += (p >> 8) & 0x00FF_00FF;
    }
    (rb, ag)
}

/// Exact integer 13-tap anti-flicker downsample pass (Jorge Jimenez, SIGGRAPH 2014): all 13
/// bilinear taps sit at half-pixel centres `(wx = wy = 0.5)`, collapsing into a 6x6 integer
/// kernel with weights summing to 128 (`>> 7`) in 16-bit SWAR lanes without overflow.
fn kawase_down(from: &Surface, to: &mut Surface) {
    let (fw, fh) = (from.w, from.h);
    let (tw, th) = (to.w, to.h);
    if fw <= 0 || fh <= 0 || tw <= 0 || th <= 0 {
        return;
    }
    let fw_u = fw as usize;
    let max_x = fw - 1;
    let max_y = fh - 1;
    let row_of = |sy: i32| -> &[u32] {
        let cy = sy.clamp(0, max_y) as usize;
        &from.px[cy * fw_u..(cy + 1) * fw_u]
    };

    for y in 0..th {
        let sy = y * 2;
        let r0 = row_of(sy - 2);
        let r1 = row_of(sy - 1);
        let r2 = row_of(sy);
        let r3 = row_of(sy + 1);
        let r4 = row_of(sy + 2);
        let r5 = row_of(sy + 3);
        let dst_row = &mut to.px[(y * tw) as usize..((y + 1) * tw) as usize];

        for (x, dst) in dst_row.iter_mut().enumerate() {
            let sx = x as i32 * 2;
            let x0 = (sx - 2).clamp(0, max_x) as usize;
            let x1 = (sx - 1).clamp(0, max_x) as usize;
            let x2 = sx.clamp(0, max_x) as usize;
            let x3 = (sx + 1).clamp(0, max_x) as usize;
            let x4 = (sx + 2).clamp(0, max_x) as usize;
            let x5 = (sx + 3).clamp(0, max_x) as usize;

            let w1 = sum_px([
                r0[x0], r0[x1], r0[x4], r0[x5], r1[x0], r1[x5], r4[x0], r4[x5], r5[x0], r5[x1], r5[x4], r5[x5],
            ]);
            let w2 = sum_px([r0[x2], r0[x3], r2[x0], r2[x5], r3[x0], r3[x5], r5[x2], r5[x3]]);
            let w5 = sum_px([r1[x1], r1[x4], r4[x1], r4[x4]]);
            let w6 = sum_px([r1[x2], r1[x3], r2[x1], r2[x4], r3[x1], r3[x4], r4[x2], r4[x3]]);
            let w8 = sum_px([r2[x2], r2[x3], r3[x2], r3[x3]]);

            let sum_rb = w1.0 + w2.0 * 2 + w5.0 * 5 + w6.0 * 6 + w8.0 * 8;
            let sum_ag = w1.1 + w2.1 * 2 + w5.1 * 5 + w6.1 * 6 + w8.1 * 8;
            let out_rb = ((sum_rb + 0x0040_0040) >> 7) & 0x00FF_00FF;
            let out_ag = ((sum_ag + 0x0040_0040) >> 7) & 0x00FF_00FF;
            *dst = (out_ag << 8) | out_rb;
        }
    }
}

/// Exact integer upsample pass: every bilinear tap falls on quarter-texel weights `(1/4, 3/4)`,
/// yielding exact integer weights summing to `12 * 16 = 192` per channel.
fn kawase_up(from: &Surface, to: &mut Surface) {
    const TAPS: [(i32, usize, u32); 8] =
        [(-2, 2, 1), (-1, 3, 2), (0, 4, 1), (1, 3, 2), (2, 2, 1), (1, 1, 2), (0, 0, 1), (-1, 1, 2)];
    let (fw, fh) = (from.w, from.h);
    let (tw, th) = (to.w, to.h);
    if fw <= 0 || fh <= 0 || tw <= 0 || th <= 0 {
        return;
    }
    let fw_u = fw as usize;
    let max_x = fw - 1;
    let max_y = fh - 1;
    let row_of = |sy: i32| -> &[u32] {
        let cy = sy.clamp(0, max_y) as usize;
        &from.px[cy * fw_u..(cy + 1) * fw_u]
    };

    for y in 0..th {
        let base_y = (y >> 1) - (1 - (y & 1));
        let wy_4 = if y & 1 == 0 { 3u32 } else { 1u32 };
        let iwy_4 = 4 - wy_4;
        let rows = [
            row_of(base_y - 2),
            row_of(base_y - 1),
            row_of(base_y),
            row_of(base_y + 1),
            row_of(base_y + 2),
            row_of(base_y + 3),
        ];
        let dst_row = &mut to.px[(y * tw) as usize..((y + 1) * tw) as usize];

        for (xi, dst) in dst_row.iter_mut().enumerate() {
            let x = xi as i32;
            let base_x = (x >> 1) - (1 - (x & 1));
            let wx_4 = if x & 1 == 0 { 3u32 } else { 1u32 };
            let iwx_4 = 4 - wx_4;
            let w00 = iwx_4 * iwy_4;
            let w10 = wx_4 * iwy_4;
            let w01 = iwx_4 * wy_4;
            let w11 = wx_4 * wy_4;

            let mut sum_rb = 0u32;
            let mut sum_ag = 0u32;
            for &(dx, ri, wt) in &TAPS {
                let ix0 = (base_x + dx).clamp(0, max_x) as usize;
                let ix1 = (base_x + dx + 1).clamp(0, max_x) as usize;
                let r_top = rows[ri];
                let r_bot = rows[ri + 1];
                let p00 = r_top[ix0];
                let p10 = r_top[ix1];
                let p01 = r_bot[ix0];
                let p11 = r_bot[ix1];
                let t_rb = (p00 & 0x00FF_00FF) * w00
                    + (p10 & 0x00FF_00FF) * w10
                    + (p01 & 0x00FF_00FF) * w01
                    + (p11 & 0x00FF_00FF) * w11;
                let t_ag = ((p00 >> 8) & 0x00FF_00FF) * w00
                    + ((p10 >> 8) & 0x00FF_00FF) * w10
                    + ((p01 >> 8) & 0x00FF_00FF) * w01
                    + ((p11 >> 8) & 0x00FF_00FF) * w11;
                sum_rb += t_rb * wt;
                sum_ag += t_ag * wt;
            }
            let a = ((sum_ag >> 16) + 96) / 192;
            let r = ((sum_rb >> 16) + 96) / 192;
            let g = ((sum_ag & 0xFFFF) + 96) / 192;
            let b = ((sum_rb & 0xFFFF) + 96) / 192;
            *dst = (a << 24) | (r << 16) | (g << 8) | b;
        }
    }
}

/// Dual-Kawase blur of `region` of `src` (Bjorge 2015), reusing `scratch` across frames.
/// Leaves the blurred result in `scratch[0]` (of size `region.w` × `region.h`).
fn kawase_blur(src: &Surface, region: Rect, levels: u8, scratch: &mut Vec<Surface>) {
    let n_levels = levels as usize + 1;
    if scratch.len() < n_levels {
        scratch.resize_with(n_levels, || Surface::new(0, 0));
    }
    let mut w = region.w.max(1);
    let mut h = region.h.max(1);
    scratch[0].resize_reuse(w, h);
    for level in &mut scratch[1..n_levels] {
        w = (w + 1) / 2;
        h = (h + 1) / 2;
        level.resize_reuse(w, h);
    }
    let rw = region.w as usize;
    for y in 0..region.h {
        let src_o = ((region.y + y) * src.w + region.x) as usize;
        let dst_o = (y * region.w) as usize;
        scratch[0].px[dst_o..dst_o + rw].copy_from_slice(&src.px[src_o..src_o + rw]);
    }
    for (from, to, up) in kawase_passes(levels) {
        if up {
            let (lo, hi) = scratch.split_at_mut(from);
            kawase_up(&hi[0], &mut lo[to]);
        } else {
            let (lo, hi) = scratch.split_at_mut(to);
            kawase_down(&lo[from], &mut hi[0]);
        }
    }
}

// ---- Prim::Quad (9-slice analytical span decomposition) ---------------------------------------

struct QuadArgs {
    rect: Rect,
    radius: f32,
    square: u8,
    fill: Color,
    border: f32,
    border_color: Color,
}

struct QuadPre {
    rect_cx: f32,
    rect_cy: f32,
    hw: f32,
    hh: f32,
    r: f32,
    square: u8,
    fill_p: [f32; 4],
    fill_u8: (u32, u32, u32, u32),
    border: f32,
    border_p: [f32; 4],
}

#[inline]
fn quad_edge_fill_span(row: &mut [u32], x0: i32, x1: i32, cy: f32, q: &QuadPre, r_q: f32) {
    let qy = cy.abs() - q.hh + r_q;
    let oy = qy.max(0.0);
    let oy2 = oy * oy;
    let (fa, fr, fg, fb) = q.fill_u8;
    for x in x0..x1 {
        let cx = x as f32 + 0.5 - q.rect_cx;
        let qx = cx.abs() - q.hw + r_q;
        let ox = qx.max(0.0);
        let d = (ox * ox + oy2).sqrt() + qx.max(qy).min(0.0) - r_q;
        let cov = (0.5 - d).clamp(0.0, 1.0);
        if cov >= 1.0 {
            over_premul_u32(&mut row[x as usize], fa, fr, fg, fb);
        } else if cov > 0.0 {
            over(&mut row[x as usize], scale(q.fill_p, cov));
        }
    }
}

#[inline]
fn quad_edge_border_span(row: &mut [u32], x0: i32, x1: i32, cy: f32, q: &QuadPre) {
    let hw_i = q.hw - q.border;
    let hh_i = q.hh - q.border;
    let (fa, fr, fg, fb) = q.fill_u8;
    for x in x0..x1 {
        let cx = x as f32 + 0.5 - q.rect_cx;
        let r_q = corner_radius(cx, cy, q.r, q.square);
        let d = sd_round_box(cx, cy, q.hw, q.hh, r_q);
        let cov = (0.5 - d).clamp(0.0, 1.0);
        if cov <= 0.0 {
            continue;
        }
        let di = sd_round_box(cx, cy, hw_i, hh_i, (r_q - q.border).max(0.0));
        let inside = (0.5 - di).clamp(0.0, 1.0);
        if cov >= 1.0 && inside >= 1.0 {
            over_premul_u32(&mut row[x as usize], fa, fr, fg, fb);
            continue;
        }
        let inv = 1.0 - inside;
        let c = [
            (q.fill_p[0] * inside + q.border_p[0] * inv) * cov,
            (q.fill_p[1] * inside + q.border_p[1] * inv) * cov,
            (q.fill_p[2] * inside + q.border_p[2] * inv) * cov,
            (q.fill_p[3] * inside + q.border_p[3] * inv) * cov,
        ];
        over(&mut row[x as usize], c);
    }
}

fn raster_quad(band: &mut SurfaceBand, b: Rect, args: QuadArgs) {
    let QuadArgs { rect, radius, square, fill, border, border_color } = args;
    let fill_p = premul(fill, 1.0);
    let has_border = border > 0.0;
    let border_p = if has_border { premul(border_color, 1.0) } else { [0.0; 4] };
    let is_zero = |c: [f32; 4]| c.iter().all(|&v| v <= 0.0 || v.is_nan());
    if is_zero(fill_p) && (!has_border || is_zero(border_p)) {
        return;
    }

    if radius < 0.0 || radius.is_nan() || border < 0.0 || border.is_nan() {
        for y in b.y..b.b() {
            let py = y as f32 + 0.5;
            let row = band.row_mut(y);
            for x in b.x..b.r() {
                let c = quad_color(rect, radius, square, fill, border, border_color, x as f32 + 0.5, py);
                over(&mut row[x as usize], c);
            }
        }
        return;
    }

    let hw = rect.w as f32 * 0.5;
    let hh = rect.h as f32 * 0.5;
    let r = radius.min(hw).min(hh);
    let fill_u8 = quantize_premul(fill_p);
    let q = QuadPre {
        rect_cx: rect.x as f32 + hw,
        rect_cy: rect.y as f32 + hh,
        hw,
        hh,
        r,
        square,
        fill_p,
        fill_u8,
        border,
        border_p,
    };
    let (fa, fr, fg, fb) = fill_u8;
    let mid_x = rect.x + rect.w / 2;
    let mid_y = rect.y + rect.h / 2;

    if !has_border {
        let cr = r.ceil() as i32;
        if cr == 0 || (square & corner::ALL) == corner::ALL {
            let bx0 = b.x as usize;
            let bx1 = b.r() as usize;
            for y in b.y..b.b() {
                over_span_const(&mut band.row_mut(y)[bx0..bx1], fa, fr, fg, fb);
            }
            return;
        }
        let cr_tl = if square & corner::TOP_LEFT != 0 { 0 } else { cr };
        let cr_tr = if square & corner::TOP_RIGHT != 0 { 0 } else { cr };
        let cr_bl = if square & corner::BOTTOM_LEFT != 0 { 0 } else { cr };
        let cr_br = if square & corner::BOTTOM_RIGHT != 0 { 0 } else { cr };
        let top_end = (rect.y + cr_tl.max(cr_tr)).min(mid_y);
        let bot_start = (rect.b() - cr_bl.max(cr_br)).max(mid_y);

        // Top corner band.
        let ty0 = b.y;
        let ty1 = b.b().min(top_end);
        if ty0 < ty1 {
            let left_end = (rect.x + cr_tl).min(mid_x);
            let right_start = (rect.r() - cr_tr).max(mid_x);
            let r_tl = if cr_tl > 0 { r } else { 0.0 };
            let r_tr = if cr_tr > 0 { r } else { 0.0 };
            let lx0 = b.x;
            let lx1 = b.r().min(left_end);
            let mx0 = b.x.max(left_end);
            let mx1 = b.r().min(right_start);
            let rx0 = b.x.max(right_start);
            let rx1 = b.r();
            for y in ty0..ty1 {
                let cy = y as f32 + 0.5 - q.rect_cy;
                let row = band.row_mut(y);
                if lx0 < lx1 {
                    quad_edge_fill_span(row, lx0, lx1, cy, &q, r_tl);
                }
                if mx0 < mx1 {
                    over_span_const(&mut row[mx0 as usize..mx1 as usize], fa, fr, fg, fb);
                }
                if rx0 < rx1 {
                    quad_edge_fill_span(row, rx0, rx1, cy, &q, r_tr);
                }
            }
        }

        // Middle full-interior band.
        let my0 = b.y.max(top_end);
        let my1 = b.b().min(bot_start);
        if my0 < my1 {
            let bx0 = b.x as usize;
            let bx1 = b.r() as usize;
            for y in my0..my1 {
                over_span_const(&mut band.row_mut(y)[bx0..bx1], fa, fr, fg, fb);
            }
        }

        // Bottom corner band.
        let by0 = b.y.max(bot_start);
        let by1 = b.b();
        if by0 < by1 {
            let left_end = (rect.x + cr_bl).min(mid_x);
            let right_start = (rect.r() - cr_br).max(mid_x);
            let r_bl = if cr_bl > 0 { r } else { 0.0 };
            let r_br = if cr_br > 0 { r } else { 0.0 };
            let lx0 = b.x;
            let lx1 = b.r().min(left_end);
            let mx0 = b.x.max(left_end);
            let mx1 = b.r().min(right_start);
            let rx0 = b.x.max(right_start);
            let rx1 = b.r();
            for y in by0..by1 {
                let cy = y as f32 + 0.5 - q.rect_cy;
                let row = band.row_mut(y);
                if lx0 < lx1 {
                    quad_edge_fill_span(row, lx0, lx1, cy, &q, r_bl);
                }
                if mx0 < mx1 {
                    over_span_const(&mut row[mx0 as usize..mx1 as usize], fa, fr, fg, fb);
                }
                if rx0 < rx1 {
                    quad_edge_fill_span(row, rx0, rx1, cy, &q, r_br);
                }
            }
        }
        return;
    }

    // Bordered quad: 9-slice decomposition with an extra 1-px safety margin on the inner edge.
    let max_half = hw.max(hh);
    let bi = border.min(max_half).ceil() as i32 + 1;
    if i64::from(bi) * 2 >= i64::from(rect.w) || i64::from(bi) * 2 >= i64::from(rect.h) {
        for y in b.y..b.b() {
            let cy = y as f32 + 0.5 - q.rect_cy;
            let row = band.row_mut(y);
            quad_edge_border_span(row, b.x, b.r(), cy, &q);
        }
        return;
    }
    let ci = r.max(border).min(max_half).ceil() as i32 + 1;
    let ci_tl = if square & corner::TOP_LEFT != 0 { bi } else { ci };
    let ci_tr = if square & corner::TOP_RIGHT != 0 { bi } else { ci };
    let ci_bl = if square & corner::BOTTOM_LEFT != 0 { bi } else { ci };
    let ci_br = if square & corner::BOTTOM_RIGHT != 0 { bi } else { ci };

    let top_b = (rect.y + bi).min(mid_y);
    let bot_b = (rect.b() - bi).max(mid_y);
    let top_c = (rect.y + ci_tl.max(ci_tr)).min(mid_y).max(top_b);
    let bot_c = (rect.b() - ci_bl.max(ci_br)).max(mid_y).min(bot_b);

    // Strip 1: top border rows.
    for y in b.y..b.b().min(top_b) {
        let cy = y as f32 + 0.5 - q.rect_cy;
        quad_edge_border_span(band.row_mut(y), b.x, b.r(), cy, &q);
    }

    // Strip 2: top inner-corner rows.
    let s2_y0 = b.y.max(top_b);
    let s2_y1 = b.b().min(top_c);
    if s2_y0 < s2_y1 {
        let left_end = (rect.x + ci_tl).min(mid_x);
        let right_start = (rect.r() - ci_tr).max(mid_x);
        let lx1 = b.r().min(left_end);
        let mx0 = b.x.max(left_end);
        let mx1 = b.r().min(right_start);
        let rx0 = b.x.max(right_start);
        for y in s2_y0..s2_y1 {
            let cy = y as f32 + 0.5 - q.rect_cy;
            let row = band.row_mut(y);
            if b.x < lx1 {
                quad_edge_border_span(row, b.x, lx1, cy, &q);
            }
            if mx0 < mx1 {
                over_span_const(&mut row[mx0 as usize..mx1 as usize], fa, fr, fg, fb);
            }
            if rx0 < b.r() {
                quad_edge_border_span(row, rx0, b.r(), cy, &q);
            }
        }
    }

    // Strip 3: middle rows (straight side borders + interior fill).
    let s3_y0 = b.y.max(top_c);
    let s3_y1 = b.b().min(bot_c);
    if s3_y0 < s3_y1 {
        let left_end = (rect.x + bi).min(mid_x);
        let right_start = (rect.r() - bi).max(mid_x);
        let lx1 = b.r().min(left_end);
        let mx0 = b.x.max(left_end);
        let mx1 = b.r().min(right_start);
        let rx0 = b.x.max(right_start);
        for y in s3_y0..s3_y1 {
            let cy = y as f32 + 0.5 - q.rect_cy;
            let row = band.row_mut(y);
            if b.x < lx1 {
                quad_edge_border_span(row, b.x, lx1, cy, &q);
            }
            if mx0 < mx1 {
                over_span_const(&mut row[mx0 as usize..mx1 as usize], fa, fr, fg, fb);
            }
            if rx0 < b.r() {
                quad_edge_border_span(row, rx0, b.r(), cy, &q);
            }
        }
    }

    // Strip 4: bottom inner-corner rows.
    let s4_y0 = b.y.max(bot_c);
    let s4_y1 = b.b().min(bot_b);
    if s4_y0 < s4_y1 {
        let left_end = (rect.x + ci_bl).min(mid_x);
        let right_start = (rect.r() - ci_br).max(mid_x);
        let lx1 = b.r().min(left_end);
        let mx0 = b.x.max(left_end);
        let mx1 = b.r().min(right_start);
        let rx0 = b.x.max(right_start);
        for y in s4_y0..s4_y1 {
            let cy = y as f32 + 0.5 - q.rect_cy;
            let row = band.row_mut(y);
            if b.x < lx1 {
                quad_edge_border_span(row, b.x, lx1, cy, &q);
            }
            if mx0 < mx1 {
                over_span_const(&mut row[mx0 as usize..mx1 as usize], fa, fr, fg, fb);
            }
            if rx0 < b.r() {
                quad_edge_border_span(row, rx0, b.r(), cy, &q);
            }
        }
    }

    // Strip 5: bottom border rows.
    for y in b.y.max(bot_b)..b.b() {
        let cy = y as f32 + 0.5 - q.rect_cy;
        quad_edge_border_span(band.row_mut(y), b.x, b.r(), cy, &q);
    }
}

// ---- Prim::Shadow (row-hoisted Gaussian + D_2 4-fold dihedral symmetry) -----------------------

struct ShadowArgs {
    rect: Rect,
    radius: f32,
    sigma: f32,
    color: Color,
    cut: Option<Rect>,
}

struct ShadowRow {
    count: usize,
    curved: [f32; 4],
    weight: [f32; 4],
}

/// Precomputes the y-dependent terms of Evan Wallace's rounded-box shadow using 4-point
/// Gauss-Legendre quadrature normalized to the exact analytic Gaussian mass on `[start, end]`,
/// for a row at distance `ay0 >= 0` from the shadow's vertical centre, merging straight-edge taps
/// into one.
#[inline]
fn shadow_row(ay0: f32, hx: f32, hy: f32, corner: f32, sigma: f32) -> ShadowRow {
    const GL: [(f32, f32); 4] =
        [(-0.8611363, 0.34785485), (-0.33998104, 0.65214515), (0.33998104, 0.65214515), (0.8611363, 0.34785485)];
    let low = ay0 - hy;
    let high = ay0 + hy;
    let start = (-3.0 * sigma).clamp(low, high);
    let end = (3.0 * sigma).clamp(low, high);
    let half_span = 0.5 * (end - start);
    if half_span <= 0.0 || half_span.is_nan() {
        return ShadowRow { count: 0, curved: [0.0; 4], weight: [0.0; 4] };
    }
    let mid = 0.5 * (start + end);
    let inv_2s2 = -0.5 / (sigma * sigma);
    let norm = half_span / (2.5066283 * sigma);
    let c2 = corner * corner;
    let hy_c = hy - corner;
    let hx_c = hx - corner;
    let flat_c = if corner >= 0.0 { hx } else { hx_c + c2.sqrt() };

    let mut curved = [0.0f32; 4];
    let mut weight = [0.0f32; 4];
    let mut count = 0usize;
    let mut flat_w = 0.0f32;
    let mut sum_w = 0.0f32;
    for (gx, gw) in GL {
        let y = mid + half_span * gx;
        let w = (y * y * inv_2s2).exp() * (norm * gw);
        sum_w += w;
        let delta = (hy_c - (ay0 - y).abs()).min(0.0);
        if delta == 0.0 {
            flat_w += w;
        } else {
            curved[count] = hx_c + (c2 - delta * delta).max(0.0).sqrt();
            weight[count] = w;
            count += 1;
        }
    }
    if sum_w <= 1e-7 || !sum_w.is_finite() {
        return ShadowRow { count: 0, curved: [0.0; 4], weight: [0.0; 4] };
    }
    let k = std::f32::consts::FRAC_1_SQRT_2 / sigma;
    let exact_mass = 0.5 * (erf_ws(end * k) - erf_ws(start * k));
    let half_scale = 0.5 * (exact_mass / sum_w);
    if flat_w > 0.0 {
        curved[count] = flat_c;
        weight[count] = flat_w;
        count += 1;
    }
    for w in &mut weight[..count] {
        *w *= half_scale;
    }
    ShadowRow { count, curved, weight }
}

#[inline(always)]
fn shadow_eval_x(row: &ShadowRow, ax: f32, k: f32) -> f32 {
    let mut v = 0.0f32;
    for i in 0..row.count {
        let c = row.curved[i];
        v += (erf_ws((ax + c) * k) - erf_ws((ax - c) * k)) * row.weight[i];
    }
    v
}

#[inline(always)]
fn shadow_pack(a: f32, pa: f32, pr: f32, pg: f32, pb: f32) -> (u32, u32) {
    let a = a.min(1.0);
    let sa = (pa * a + 0.5) as u32;
    if sa == 0 {
        return (0, 0);
    }
    let sr = (pr * a + 0.5) as u32;
    let sg = (pg * a + 0.5) as u32;
    let sb = (pb * a + 0.5) as u32;
    (sa, (sa << 24) | (sr << 16) | (sg << 8) | sb)
}

fn raster_shadow(band: &mut SurfaceBand, b: Rect, args: ShadowArgs) {
    let ShadowArgs { rect, radius, sigma, color, cut } = args;
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let c_p = premul(color, 1.0);
    if c_p.iter().all(|&v| v <= 0.0 || v.is_nan()) {
        return;
    }
    let sigma = shadow_sigma(sigma);
    if sigma <= 0.0 || !sigma.is_finite() {
        return;
    }

    let hx = rect.w as f32 * 0.5;
    let hy = rect.h as f32 * 0.5;
    let corner = radius.min(hx).min(hy);
    let rect_cx = rect.x as f32 + hx;
    let rect_cy = rect.y as f32 + hy;
    let k = std::f32::consts::FRAC_1_SQRT_2 / sigma;

    let normal = is_normal_color(color);
    let pa = c_p[3] * 255.0;
    let pr = c_p[0] * 255.0;
    let pg = c_p[1] * 255.0;
    let pb = c_p[2] * 255.0;

    let blend_at = |dst: &mut u32, x: i32, y: i32, mut a: f32| {
        if a <= 0.0 || a.is_nan() {
            return;
        }
        if a < 1.0 {
            a = (a + tri_dither(x, y)).clamp(0.0, 1.0);
            if a <= 0.0 {
                return;
            }
        }
        if normal {
            let (sa, src) = shadow_pack(a, pa, pr, pg, pb);
            if sa != 0 {
                over_premul_valid_u32(dst, sa, src);
            }
        } else {
            over(dst, premul(color, a));
        }
    };

    // Partition `[b.x, b.r())` around the horizontal mirror axis `sum_x = rect.x + rect.r() - 1`.
    let sum_x = i64::from(rect.x) + i64::from(rect.r()) - 1;
    let sum_y = i64::from(rect.y) + i64::from(rect.b()) - 1;
    let sym_x0 = i64::from(b.x).max(sum_x - (i64::from(b.r()) - 1));
    let sym_x1 = i64::from(b.r()).min(sum_x - i64::from(b.x) + 1);
    let (left_unpaired, paired_x, center_x, right_unpaired) = if sym_x0 < sym_x1 {
        let sx0 = sym_x0 as i32;
        let sx1 = sym_x1 as i32;
        let half = (sx1 - sx0) / 2;
        let p_end = sx0 + half;
        let center = if (sx1 - sx0) & 1 != 0 { Some(p_end) } else { None };
        (b.x..sx0, sx0..p_end, center, sx1..b.r())
    } else {
        (b.x..b.r(), 0..0, None, 0..0)
    };

    if let Some(c) = cut {
        let c_r =
            if radius >= 0.0 && c.w > 0 && c.h > 0 { radius.min(c.w as f32 * 0.5).min(c.h as f32 * 0.5) } else { -1.0 };
        let c_cr = if c_r >= 0.0 { c_r.ceil() as i32 } else { 0 };
        let cut_f = |x: i32, y: i32| -> f32 {
            if c_r < 0.0 {
                1.0 - round_cov(c, radius, x as f32 + 0.5, y as f32 + 0.5)
            } else if x < c.x || x >= c.r() || y < c.y || y >= c.b() {
                1.0
            } else if (x >= c.x + c_cr && x < c.r() - c_cr) || (y >= c.y + c_cr && y < c.b() - c_cr) {
                0.0
            } else {
                1.0 - round_cov(c, radius, x as f32 + 0.5, y as f32 + 0.5)
            }
        };

        for y in b.y..b.b() {
            let my_i64 = sum_y - i64::from(y);
            if my_i64 >= i64::from(b.y) && my_i64 < i64::from(y) {
                continue;
            }
            let pair_y = if my_i64 > i64::from(y) && my_i64 < i64::from(b.b()) { Some(my_i64 as i32) } else { None };
            let ay0 = (y as f32 + 0.5 - rect_cy).abs();
            let row_p = shadow_row(ay0, hx, hy, corner, sigma);
            if row_p.count == 0 {
                continue;
            }
            if let Some(my) = pair_y {
                let (row0, row1) = band.two_rows_mut(y, my);
                for x in paired_x.clone() {
                    let mx = (sum_x - i64::from(x)) as i32;
                    let f00 = cut_f(x, y);
                    let f01 = cut_f(mx, y);
                    let f10 = cut_f(x, my);
                    let f11 = cut_f(mx, my);
                    if f00 == 0.0 && f01 == 0.0 && f10 == 0.0 && f11 == 0.0 {
                        continue;
                    }
                    let a = shadow_eval_x(&row_p, (x as f32 + 0.5 - rect_cx).abs(), k);
                    if f00 > 0.0 {
                        blend_at(&mut row0[x as usize], x, y, a * f00);
                    }
                    if f01 > 0.0 {
                        blend_at(&mut row0[mx as usize], mx, y, a * f01);
                    }
                    if f10 > 0.0 {
                        blend_at(&mut row1[x as usize], x, my, a * f10);
                    }
                    if f11 > 0.0 {
                        blend_at(&mut row1[mx as usize], mx, my, a * f11);
                    }
                }
                for x in left_unpaired.clone().chain(center_x).chain(right_unpaired.clone()) {
                    let f0 = cut_f(x, y);
                    let f1 = cut_f(x, my);
                    if f0 == 0.0 && f1 == 0.0 {
                        continue;
                    }
                    let a = shadow_eval_x(&row_p, (x as f32 + 0.5 - rect_cx).abs(), k);
                    if f0 > 0.0 {
                        blend_at(&mut row0[x as usize], x, y, a * f0);
                    }
                    if f1 > 0.0 {
                        blend_at(&mut row1[x as usize], x, my, a * f1);
                    }
                }
            } else {
                let row0 = band.row_mut(y);
                for x in paired_x.clone() {
                    let mx = (sum_x - i64::from(x)) as i32;
                    let f0 = cut_f(x, y);
                    let f1 = cut_f(mx, y);
                    if f0 == 0.0 && f1 == 0.0 {
                        continue;
                    }
                    let a = shadow_eval_x(&row_p, (x as f32 + 0.5 - rect_cx).abs(), k);
                    if f0 > 0.0 {
                        blend_at(&mut row0[x as usize], x, y, a * f0);
                    }
                    if f1 > 0.0 {
                        blend_at(&mut row0[mx as usize], mx, y, a * f1);
                    }
                }
                for x in left_unpaired.clone().chain(center_x).chain(right_unpaired.clone()) {
                    let f0 = cut_f(x, y);
                    if f0 == 0.0 {
                        continue;
                    }
                    let a = shadow_eval_x(&row_p, (x as f32 + 0.5 - rect_cx).abs(), k);
                    blend_at(&mut row0[x as usize], x, y, a * f0);
                }
            }
        }
        return;
    }

    // Uncut shadow: full D_2 4-fold dihedral symmetry shares `shadow_eval_x` across all 4
    // mirrored pixels, applying per-pixel blue-noise dither for `0 < a < 1` before packing.
    for y in b.y..b.b() {
        let my_i64 = sum_y - i64::from(y);
        if my_i64 >= i64::from(b.y) && my_i64 < i64::from(y) {
            continue;
        }
        let pair_y = if my_i64 > i64::from(y) && my_i64 < i64::from(b.b()) { Some(my_i64 as i32) } else { None };
        let ay0 = (y as f32 + 0.5 - rect_cy).abs();
        let row_p = shadow_row(ay0, hx, hy, corner, sigma);
        if row_p.count == 0 {
            continue;
        }
        if let Some(my) = pair_y {
            let (row0, row1) = band.two_rows_mut(y, my);
            for x in paired_x.clone() {
                let mx = (sum_x - i64::from(x)) as i32;
                let a = shadow_eval_x(&row_p, (x as f32 + 0.5 - rect_cx).abs(), k);
                if a <= 0.0 || a.is_nan() {
                    continue;
                }
                if a >= 1.0 {
                    if normal {
                        let (sa, src) = shadow_pack(a, pa, pr, pg, pb);
                        if sa != 0 {
                            over_premul_valid_u32(&mut row0[x as usize], sa, src);
                            over_premul_valid_u32(&mut row0[mx as usize], sa, src);
                            over_premul_valid_u32(&mut row1[x as usize], sa, src);
                            over_premul_valid_u32(&mut row1[mx as usize], sa, src);
                        }
                    } else {
                        let c = premul(color, a);
                        over(&mut row0[x as usize], c);
                        over(&mut row0[mx as usize], c);
                        over(&mut row1[x as usize], c);
                        over(&mut row1[mx as usize], c);
                    }
                } else {
                    blend_at(&mut row0[x as usize], x, y, a);
                    blend_at(&mut row0[mx as usize], mx, y, a);
                    blend_at(&mut row1[x as usize], x, my, a);
                    blend_at(&mut row1[mx as usize], mx, my, a);
                }
            }
            for x in left_unpaired.clone().chain(center_x).chain(right_unpaired.clone()) {
                let a = shadow_eval_x(&row_p, (x as f32 + 0.5 - rect_cx).abs(), k);
                if a <= 0.0 || a.is_nan() {
                    continue;
                }
                blend_at(&mut row0[x as usize], x, y, a);
                blend_at(&mut row1[x as usize], x, my, a);
            }
        } else {
            let row0 = band.row_mut(y);
            for x in paired_x.clone() {
                let mx = (sum_x - i64::from(x)) as i32;
                let a = shadow_eval_x(&row_p, (x as f32 + 0.5 - rect_cx).abs(), k);
                if a <= 0.0 || a.is_nan() {
                    continue;
                }
                blend_at(&mut row0[x as usize], x, y, a);
                blend_at(&mut row0[mx as usize], mx, y, a);
            }
            for x in left_unpaired.clone().chain(center_x).chain(right_unpaired.clone()) {
                let a = shadow_eval_x(&row_p, (x as f32 + 0.5 - rect_cx).abs(), k);
                blend_at(&mut row0[x as usize], x, y, a);
            }
        }
    }
}

// ---- Prim::Glyph & Prim::GlyphXf --------------------------------------------------------------

/// Polarity-aware text contrast matching `prims.wgsl::text_contrast`.
#[inline(always)]
fn text_contrast(cov: f32, rgb: [f32; 3]) -> f32 {
    if cov <= 0.0 || cov >= 1.0 {
        return cov;
    }
    let luma = (rgb[0] * 0.299 + rgb[1] * 0.587 + rgb[2] * 0.114).clamp(0.0, 1.0);
    let gamma = 1.25 - 0.45 * luma;
    cov.powf(gamma)
}

/// 33-row luma-indexed contrast LUT for `raster_glyph` (matches GPU `pow` within 1/255).
fn contrast_lut(color: Color) -> &'static [u8; 256] {
    static LUTS: OnceLock<[[u8; 256]; 33]> = OnceLock::new();
    let table = LUTS.get_or_init(|| {
        let mut t = [[0u8; 256]; 33];
        for (li, row) in t.iter_mut().enumerate() {
            let gamma = 1.25 - 0.45 * (li as f32 / 32.0);
            row[0] = 0;
            for (v, slot) in row.iter_mut().enumerate().take(255).skip(1) {
                *slot = ((v as f32 * INV_255).powf(gamma) * 255.0 + 0.5) as u8;
            }
            row[255] = 255;
        }
        t
    });
    let luma = (color[0] * 0.299 + color[1] * 0.587 + color[2] * 0.114).clamp(0.0, 1.0);
    let idx = (luma * 32.0 + 0.5) as usize;
    &table[idx.min(32)]
}

fn raster_glyph(atlas: &[u8], band: &mut SurfaceBand, b: Rect, gx: i32, gy: i32, uv: Rect, color: Color) {
    let aw = crate::text::ATLAS;
    let c_p = premul(color, 1.0);
    if c_p.iter().all(|&v| v <= 0.0 || v.is_nan()) {
        return;
    }
    let nx = (b.r() - b.x) as usize;
    let bx = b.x as usize;
    let lut = contrast_lut(color);

    if is_normal_color(color) {
        const FP: f32 = (1u32 << 20) as f32;
        const HALF: u32 = 1u32 << 19;
        let pa = (c_p[3] * FP + 0.5) as u32;
        let pr = (c_p[0] * FP + 0.5) as u32;
        let pg = (c_p[1] * FP + 0.5) as u32;
        let pb = (c_p[2] * FP + 0.5) as u32;
        let opaque = color[3] >= 1.0;
        let opaque_px = pack(c_p);

        for y in b.y..b.b() {
            let ay = uv.y + y - gy;
            let ax = uv.x + b.x - gx;
            if ay < 0 || ay >= aw || ax < 0 || ax + (b.r() - b.x) > aw {
                continue;
            }
            let a_start = (ay * aw + ax) as usize;
            let Some(a_row) = atlas.get(a_start..a_start + nx) else { continue };
            let dst_row = &mut band.row_mut(y)[bx..bx + nx];
            for (dst, &raw_u8) in dst_row.iter_mut().zip(a_row) {
                if raw_u8 == 0 {
                    continue;
                }
                let cov_u8 = lut[raw_u8 as usize];
                if cov_u8 == 0 {
                    continue;
                }
                if cov_u8 == 255 && opaque {
                    *dst = opaque_px;
                    continue;
                }
                let cov = cov_u8 as u32;
                let sa = (pa * cov + HALF) >> 20;
                if sa == 0 {
                    continue;
                }
                let sr = (pr * cov + HALF) >> 20;
                let sg = (pg * cov + HALF) >> 20;
                let sb = (pb * cov + HALF) >> 20;
                let src = (sa << 24) | (sr << 16) | (sg << 8) | sb;
                over_premul_valid_u32(dst, sa, src);
            }
        }
    } else {
        for y in b.y..b.b() {
            let ay = uv.y + y - gy;
            let ax = uv.x + b.x - gx;
            if ay < 0 || ay >= aw || ax < 0 || ax + (b.r() - b.x) > aw {
                continue;
            }
            let a_start = (ay * aw + ax) as usize;
            let Some(a_row) = atlas.get(a_start..a_start + nx) else { continue };
            let dst_row = &mut band.row_mut(y)[bx..bx + nx];
            for (dst, &raw_u8) in dst_row.iter_mut().zip(a_row) {
                if raw_u8 == 0 {
                    continue;
                }
                let cov_u8 = lut[raw_u8 as usize];
                if cov_u8 == 0 {
                    continue;
                }
                over(dst, premul(color, cov_u8 as f32 * INV_255));
            }
        }
    }
}

struct GlyphXfArgs {
    o: [f32; 2],
    m: [f32; 4],
    uv: Rect,
    color: Color,
    lit: Color,
    sweep: f32,
    mode: GlyphMode,
}

fn raster_glyph_xf(atlas: &[u8], band: &mut SurfaceBand, b: Rect, args: GlyphXfArgs) {
    let GlyphXfArgs { o, m, uv, color, lit, sweep, mode } = args;
    if uv.w <= 0 || uv.h <= 0 {
        return;
    }
    let Some((inv, edge, soft)) = crate::render::batch::glyph_xf_params(m, uv, sweep) else { return };
    let [ox, oy] = o;
    let aw = crate::text::ATLAS;
    let inv_soft = 1.0 / soft;
    let dc = [lit[0] - color[0], lit[1] - color[1], lit[2] - color[2], lit[3] - color[3]];
    let (sdf_z, sdf_pad) = match mode {
        GlyphMode::Coverage => (0.0, 0.0),
        GlyphMode::Outline { radius, pad } => (radius, pad),
        GlyphMode::Glow { radius, pad } => (-radius, pad),
    };
    let is_sdf = sdf_pad > 0.0;
    let is_outline = sdf_z > 0.0;
    let glow_r = (-sdf_z).max(0.5);

    let cell_u8 = |px: i32, py: i32| -> u8 {
        if px < 0 || py < 0 || px >= uv.w || py >= uv.h {
            return 0;
        }
        let ay = uv.y + py;
        let ax = uv.x + px;
        if ay < 0 || ay >= aw || ax < 0 || ax >= aw {
            return 0;
        }
        atlas.get((ay * aw + ax) as usize).copied().unwrap_or(0)
    };

    for y in b.y..b.b() {
        let qy = y as f32 + 0.5 - oy;
        let lx_row = inv[2] * qy;
        let ly_row = inv[3] * qy;
        let dst_row = band.row_mut(y);
        for x in b.x..b.r() {
            let qx = x as f32 + 0.5 - ox;
            let lx = inv[0] * qx + lx_row;
            let ly = inv[1] * qx + ly_row;
            let tx = lx - 0.5;
            let ty = ly - 0.5;
            let fx = tx.floor();
            let fy = ty.floor();
            let ix = fx as i32;
            let iy = fy as i32;
            if ix < -1 || iy < -1 || ix >= uv.w || iy >= uv.h {
                continue;
            }
            let a0 = cell_u8(ix, iy);
            let a1 = cell_u8(ix + 1, iy);
            let a2 = cell_u8(ix, iy + 1);
            let a3 = cell_u8(ix + 1, iy + 1);
            if (a0 | a1 | a2 | a3) == 0 {
                continue;
            }
            let wx = tx - fx;
            let wy = ty - fy;
            let top = a0 as f32 + (a1 as f32 - a0 as f32) * wx;
            let bot = a2 as f32 + (a3 as f32 - a2 as f32) * wx;
            let u = (top + (bot - top) * wy) * INV_255;
            if is_sdf {
                if u <= 0.0 {
                    continue;
                }
                let dist = (1.0 - u) * sdf_pad;
                let cov = if is_outline {
                    (sdf_z + 1.0 - dist).clamp(0.0, 1.0)
                } else {
                    let s = (dist / glow_r).clamp(0.0, 1.0);
                    if s < 1.0 {
                        (((-2.5 * s * s).exp() - 0.082085) * 1.089426).clamp(0.0, 1.0)
                    } else {
                        0.0
                    }
                };
                if cov > 0.0 {
                    over(&mut dst_row[x as usize], premul(color, cov));
                }
            } else {
                let t = ((edge - lx) * inv_soft).clamp(0.0, 1.0);
                let c = [color[0] + dc[0] * t, color[1] + dc[1] * t, color[2] + dc[2] * t, color[3] + dc[3] * t];
                over(&mut dst_row[x as usize], premul(c, text_contrast(u, [c[0], c[1], c[2]])));
            }
        }
    }
}

// ---- Prim::Slug (Eric Lengyel, JCGT 2017) -----------------------------------------------------

struct SlugArgs {
    o: [f32; 2],
    m: [f32; 4],
    header: u32,
    color: Color,
    lit: Color,
    sweep: f32,
}

fn raster_slug(slug: &[[f32; 4]], band: &mut SurfaceBand, b: Rect, args: SlugArgs) {
    let SlugArgs { o, m, header, color, lit, sweep } = args;
    if slug.is_empty() {
        return;
    }
    let Some((inv, px_per_u, px_per_v, edge, soft)) = crate::render::batch::slug_params(m, sweep, color, lit) else {
        return;
    };
    let px_u = px_per_u.max(1e-6);
    let px_v = px_per_v.max(1e-6);
    let margin_u = 1.0 / px_u;
    let margin_v = 1.0 / px_v;
    let inv_soft = 1.0 / soft.max(1e-6);
    let [ox, oy] = o;
    let dc = [lit[0] - color[0], lit[1] - color[1], lit[2] - color[2], lit[3] - color[3]];
    let fixed_normal = color == lit && is_normal_color(color);
    let fixed_p = premul(color, 1.0);
    let (pa, pr, pg, pb) = (fixed_p[3] * 255.0, fixed_p[0] * 255.0, fixed_p[1] * 255.0, fixed_p[2] * 255.0);

    for y in b.y..b.b() {
        let qy = y as f32 + 0.5 - oy;
        let lx_row = inv[2] * qy;
        let ly_row = inv[3] * qy;
        let dst_row = band.row_mut(y);
        for x in b.x..b.r() {
            let qx = x as f32 + 0.5 - ox;
            let lx = inv[0] * qx + lx_row;
            let ly = inv[1] * qx + ly_row;
            if !(lx >= -margin_u && lx <= 1.0 + margin_u && ly >= -margin_v && ly <= 1.0 + margin_v) {
                continue;
            }
            let cov = crate::render::slug::eval_coverage(slug, header, [lx, ly], px_u, px_v);
            if cov <= 0.0 || cov.is_nan() {
                continue;
            }
            if fixed_normal {
                let a = text_contrast(cov, [color[0], color[1], color[2]]);
                let (sa, src) = shadow_pack(a, pa, pr, pg, pb);
                if sa != 0 {
                    over_premul_valid_u32(&mut dst_row[x as usize], sa, src);
                }
            } else {
                let t = ((edge - lx) * inv_soft).clamp(0.0, 1.0);
                let c = [color[0] + dc[0] * t, color[1] + dc[1] * t, color[2] + dc[2] * t, color[3] + dc[3] * t];
                let a = text_contrast(cov, [c[0], c[1], c[2]]);
                over(&mut dst_row[x as usize], premul(c, a));
            }
        }
    }
}

// ---- Prim::Layer & Prim::Image ----------------------------------------------------------------

#[inline]
fn blend_layer_opaque_span(dst_row: &mut [u32], src_row: &[u32]) {
    for (dst, &s) in dst_row.iter_mut().zip(src_row) {
        if s == 0 {
            continue;
        }
        let sa = s >> 24;
        if sa == 255 {
            *dst = s;
            continue;
        }
        over_premul_u32(dst, sa, (s >> 16) & 0xFF, (s >> 8) & 0xFF, s & 0xFF);
    }
}

#[inline]
fn blend_layer_scaled_span(dst_row: &mut [u32], src_row: &[u32], op_fp: u32) {
    // Single-rounding 16.16 fixed-point compositing matching GPU float output-merger blending
    // `s * op + d * (1 - sa * op)` without intermediate 8-bit quantization of `s * op`.
    for (dst, &s) in dst_row.iter_mut().zip(src_row) {
        if s == 0 {
            continue;
        }
        let sa_fp = (s >> 24) * op_fp;
        let sr_fp = ((s >> 16) & 0xFF) * op_fp;
        let sg_fp = ((s >> 8) & 0xFF) * op_fp;
        let sb_fp = (s & 0xFF) * op_fp;
        let inv_a_16 = 65536u32.saturating_sub((sa_fp + 127) / 255);
        let d = *dst;
        let oa = ((sa_fp + (d >> 24) * inv_a_16 + 32768) >> 16).min(255);
        let or = ((sr_fp + ((d >> 16) & 0xFF) * inv_a_16 + 32768) >> 16).min(255);
        let og = ((sg_fp + ((d >> 8) & 0xFF) * inv_a_16 + 32768) >> 16).min(255);
        let ob = ((sb_fp + (d & 0xFF) * inv_a_16 + 32768) >> 16).min(255);
        *dst = (oa << 24) | (or << 16) | (og << 8) | ob;
    }
}

struct LayerArgs {
    dst: Rect,
    layer: u32,
    src: (i32, i32),
    opacity: f32,
    fade: Option<(u32, f32)>,
}

fn raster_layer(layers: &HashMap<u32, Surface>, band: &mut SurfaceBand, b: Rect, args: LayerArgs) {
    let LayerArgs { dst, layer, src, opacity, fade } = args;
    let Some(la) = layers.get(&layer) else { return };
    // A fade into a layer that is not there draws nothing (`batch::drawable`).
    let lb = match fade {
        Some((id, _)) => match layers.get(&id) {
            Some(l) => Some(l),
            None => return,
        },
        None => None,
    };
    if opacity <= 0.0 || opacity.is_nan() {
        return;
    }

    if let Some(lb) = lb {
        let wgt = fade.map_or(0.0, |(_, w)| w);
        let sample_u32 = |l: &Surface, sx: i64, sy: i64| -> u32 {
            if sx < 0 || sy < 0 || sx >= i64::from(l.w) || sy >= i64::from(l.h) {
                0
            } else {
                l.px[(sy * i64::from(l.w) + sx) as usize]
            }
        };
        if (0.0..=1.0).contains(&wgt) && (0.0..=1.0).contains(&opacity) {
            let k0 = ((1.0 - wgt) * opacity * 65536.0 + 0.5) as u32;
            let k1 = (wgt * opacity * 65536.0 + 0.5) as u32;
            for y in b.y..b.b() {
                let sy = i64::from(y) - i64::from(dst.y) + i64::from(src.1);
                let dst_row = band.row_mut(y);
                for x in b.x..b.r() {
                    let sx = i64::from(x) - i64::from(dst.x) + i64::from(src.0);
                    let a = sample_u32(la, sx, sy);
                    let bp = sample_u32(lb, sx, sy);
                    if (a | bp) == 0 {
                        continue;
                    }
                    let sa_fp = (a >> 24) * k0 + (bp >> 24) * k1;
                    let sr_fp = ((a >> 16) & 0xFF) * k0 + ((bp >> 16) & 0xFF) * k1;
                    let sg_fp = ((a >> 8) & 0xFF) * k0 + ((bp >> 8) & 0xFF) * k1;
                    let sb_fp = (a & 0xFF) * k0 + (bp & 0xFF) * k1;
                    let inv_a_16 = 65536u32.saturating_sub((sa_fp + 127) / 255);
                    let d = dst_row[x as usize];
                    let oa = ((sa_fp + (d >> 24) * inv_a_16 + 32768) >> 16).min(255);
                    let or = ((sr_fp + ((d >> 16) & 0xFF) * inv_a_16 + 32768) >> 16).min(255);
                    let og = ((sg_fp + ((d >> 8) & 0xFF) * inv_a_16 + 32768) >> 16).min(255);
                    let ob = ((sb_fp + (d & 0xFF) * inv_a_16 + 32768) >> 16).min(255);
                    dst_row[x as usize] = (oa << 24) | (or << 16) | (og << 8) | ob;
                }
            }
        } else {
            let inv_w = 1.0 - wgt;
            for y in b.y..b.b() {
                let sy = i64::from(y) - i64::from(dst.y) + i64::from(src.1);
                let dst_row = band.row_mut(y);
                for x in b.x..b.r() {
                    let sx = i64::from(x) - i64::from(dst.x) + i64::from(src.0);
                    let a = argb(sample_u32(la, sx, sy));
                    let bp = argb(sample_u32(lb, sx, sy));
                    let c = [
                        (a[0] * inv_w + bp[0] * wgt) * opacity,
                        (a[1] * inv_w + bp[1] * wgt) * opacity,
                        (a[2] * inv_w + bp[2] * wgt) * opacity,
                        (a[3] * inv_w + bp[3] * wgt) * opacity,
                    ];
                    over(&mut dst_row[x as usize], c);
                }
            }
        }
        return;
    }

    // No-fade fast path: pre-clip to `la`'s bounds and composite row slices directly.
    let ox = i64::from(dst.x) - i64::from(src.0);
    let oy = i64::from(dst.y) - i64::from(src.1);
    let x0 = i64::from(b.x).max(ox);
    let x1 = i64::from(b.r()).min(ox + i64::from(la.w));
    let y0 = i64::from(b.y).max(oy);
    let y1 = i64::from(b.b()).min(oy + i64::from(la.h));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let (x0, x1, y0, y1) = (x0 as i32, x1 as i32, y0 as i32, y1 as i32);
    let nx = (x1 - x0) as usize;
    let sx0 = (i64::from(x0) - ox) as usize;
    let dx0 = x0 as usize;
    let lw = la.w as usize;

    if opacity == 1.0 {
        for y in y0..y1 {
            let sy = (i64::from(y) - oy) as usize;
            let s_start = sy * lw + sx0;
            let src_row = &la.px[s_start..s_start + nx];
            let dst_row = &mut band.row_mut(y)[dx0..dx0 + nx];
            blend_layer_opaque_span(dst_row, src_row);
        }
    } else if opacity < 1.0 {
        let op_fp = (opacity * 65536.0 + 0.5) as u32;
        if op_fp == 0 {
            return;
        }
        for y in y0..y1 {
            let sy = (i64::from(y) - oy) as usize;
            let s_start = sy * lw + sx0;
            let src_row = &la.px[s_start..s_start + nx];
            let dst_row = &mut band.row_mut(y)[dx0..dx0 + nx];
            blend_layer_scaled_span(dst_row, src_row, op_fp);
        }
    } else {
        for y in y0..y1 {
            let sy = (i64::from(y) - oy) as usize;
            let s_start = sy * lw + sx0;
            let src_row = &la.px[s_start..s_start + nx];
            let dst_row = &mut band.row_mut(y)[dx0..dx0 + nx];
            for (dpx, &spx) in dst_row.iter_mut().zip(src_row) {
                if spx == 0 {
                    continue;
                }
                over(dpx, scale(argb(spx), opacity));
            }
        }
    }
}

struct ImageRow<'a> {
    srow0: &'a [u32],
    srow1: &'a [u32],
    max_x: i32,
    rect_x: i32,
    sx_base: f32,
    sx_scale: f32,
    wy: f32,
    wy_top: u32,
    wy_bot: u32,
    opacity: f32,
}

#[inline]
fn image_interior_bilinear_span(dst_row: &mut [u32], x0: i32, x1: i32, r: &ImageRow) {
    if r.opacity <= 1.0 {
        for x in x0..x1 {
            let tx = r.sx_base + ((x - r.rect_x) as f32 + 0.5) * r.sx_scale;
            let qx = tx - 0.5;
            let fx = qx.floor();
            let wx_12 = ((qx - fx).clamp(0.0, 1.0) * 4096.0 + 0.5) as u32;
            let inv_wx = 4096 - wx_12;
            let ix = fx as i32;
            let ix0 = ix.clamp(0, r.max_x) as usize;
            let ix1 = (ix + 1).clamp(0, r.max_x) as usize;
            let p00 = r.srow0[ix0];
            let p10 = r.srow0[ix1];
            let p01 = r.srow1[ix0];
            let p11 = r.srow1[ix1];
            if (p00 | p10 | p01 | p11) == 0 {
                continue;
            }
            let w00 = inv_wx * r.wy_top;
            let w10 = wx_12 * r.wy_top;
            let w01 = inv_wx * r.wy_bot;
            let w11 = wx_12 * r.wy_bot;
            let sa = ((p00 >> 24) * w00 + (p10 >> 24) * w10 + (p01 >> 24) * w01 + (p11 >> 24) * w11 + (1 << 23)) >> 24;
            let sr = (((p00 >> 16) & 0xFF) * w00
                + ((p10 >> 16) & 0xFF) * w10
                + ((p01 >> 16) & 0xFF) * w01
                + ((p11 >> 16) & 0xFF) * w11
                + (1 << 23))
                >> 24;
            let sg = (((p00 >> 8) & 0xFF) * w00
                + ((p10 >> 8) & 0xFF) * w10
                + ((p01 >> 8) & 0xFF) * w01
                + ((p11 >> 8) & 0xFF) * w11
                + (1 << 23))
                >> 24;
            let sb =
                ((p00 & 0xFF) * w00 + (p10 & 0xFF) * w10 + (p01 & 0xFF) * w01 + (p11 & 0xFF) * w11 + (1 << 23)) >> 24;
            over_premul_u32(&mut dst_row[x as usize], sa, sr, sg, sb);
        }
    } else {
        for x in x0..x1 {
            let tx = r.sx_base + ((x - r.rect_x) as f32 + 0.5) * r.sx_scale;
            let c = bilinear_from_rows(r.srow0, r.srow1, r.max_x, r.wy, tx);
            over(&mut dst_row[x as usize], scale(c, r.opacity));
        }
    }
}

#[inline]
fn image_corner_bilinear_span(dst_row: &mut [u32], x0: i32, x1: i32, py: f32, rect: Rect, radius: f32, r: &ImageRow) {
    for x in x0..x1 {
        let cov = round_cov(rect, radius, x as f32 + 0.5, py) * r.opacity;
        if cov <= 0.0 {
            continue;
        }
        let tx = r.sx_base + ((x - r.rect_x) as f32 + 0.5) * r.sx_scale;
        let c = bilinear_from_rows(r.srow0, r.srow1, r.max_x, r.wy, tx);
        over(&mut dst_row[x as usize], scale(c, cov));
    }
}

fn raster_image(img: &Surface, band: &mut SurfaceBand, b: Rect, rect: Rect, uv: [f32; 4], radius: f32, opacity: f32) {
    if img.w <= 0 || img.h <= 0 || rect.w <= 0 || rect.h <= 0 || opacity <= 0.0 || opacity.is_nan() {
        return;
    }

    let hw = rect.w as f32 * 0.5;
    let hh = rect.h as f32 * 0.5;
    let r_valid = radius >= 0.0;
    let cr = if r_valid { radius.min(hw).min(hh).ceil() as i32 } else { rect.w.max(rect.h) };
    let mid_x = rect.x + rect.w / 2;
    let mid_y = rect.y + rect.h / 2;
    let top_end = (rect.y + cr).min(mid_y);
    let bot_start = (rect.b() - cr).max(mid_y);
    let left_end = (rect.x + cr).min(mid_x);
    let right_start = (rect.r() - cr).max(mid_x);

    let lx0 = b.x;
    let lx1 = b.r().min(left_end);
    let mx0 = b.x.max(left_end);
    let mx1 = b.r().min(right_start);
    let rx0 = b.x.max(right_start);
    let rx1 = b.r();
    let img_w = img.w as usize;

    // 1:1 pixel-aligned fast path (bilinear weights are identically zero).
    if uv == [0.0, 0.0, 1.0, 1.0] && rect.w == img.w && rect.h == img.h {
        let op_fp = if opacity < 1.0 { (opacity * 65536.0 + 0.5) as u32 } else { 65536 };
        let interior_1to1 = |dst_row: &mut [u32], src_row: &[u32], x0: i32, x1: i32| {
            let dx0 = x0 as usize;
            let dx1 = x1 as usize;
            let sx0 = (x0 - rect.x) as usize;
            let sx1 = (x1 - rect.x) as usize;
            if opacity == 1.0 {
                blend_layer_opaque_span(&mut dst_row[dx0..dx1], &src_row[sx0..sx1]);
            } else if opacity < 1.0 {
                if op_fp != 0 {
                    blend_layer_scaled_span(&mut dst_row[dx0..dx1], &src_row[sx0..sx1], op_fp);
                }
            } else {
                for (d, &s) in dst_row[dx0..dx1].iter_mut().zip(&src_row[sx0..sx1]) {
                    if s != 0 {
                        over(d, scale(argb(s), opacity));
                    }
                }
            }
        };
        let corner_1to1 = |dst_row: &mut [u32], src_row: &[u32], x0: i32, x1: i32, py: f32| {
            for x in x0..x1 {
                let s = src_row[(x - rect.x) as usize];
                if s == 0 {
                    continue;
                }
                let rc = round_cov(rect, radius, x as f32 + 0.5, py);
                if rc <= 0.0 {
                    continue;
                }
                let dst = &mut dst_row[x as usize];
                if rc >= 1.0 && opacity == 1.0 {
                    let sa = s >> 24;
                    if sa == 255 {
                        *dst = s;
                    } else {
                        over_premul_u32(dst, sa, (s >> 16) & 0xFF, (s >> 8) & 0xFF, s & 0xFF);
                    }
                } else if rc >= 1.0 && opacity < 1.0 {
                    if op_fp != 0 {
                        let sa = ((s >> 24) * op_fp + 32768) >> 16;
                        let sr = (((s >> 16) & 0xFF) * op_fp + 32768) >> 16;
                        let sg = (((s >> 8) & 0xFF) * op_fp + 32768) >> 16;
                        let sb = ((s & 0xFF) * op_fp + 32768) >> 16;
                        over_premul_u32(dst, sa, sr, sg, sb);
                    }
                } else {
                    over(dst, scale(argb(s), rc * opacity));
                }
            }
        };

        for y in b.y..b.b() {
            let sy = (y - rect.y) as usize;
            let src_row = &img.px[sy * img_w..(sy + 1) * img_w];
            let dst_row = band.row_mut(y);
            if y >= top_end && y < bot_start {
                interior_1to1(dst_row, src_row, b.x, b.r());
            } else {
                let py = y as f32 + 0.5;
                if lx0 < lx1 {
                    corner_1to1(dst_row, src_row, lx0, lx1, py);
                }
                if mx0 < mx1 {
                    interior_1to1(dst_row, src_row, mx0, mx1);
                }
                if rx0 < rx1 {
                    corner_1to1(dst_row, src_row, rx0, rx1, py);
                }
            }
        }
        return;
    }

    // Scaled / sub-UV bilinear path.
    let sx_base = uv[0] * img.w as f32;
    let sx_scale = (uv[2] - uv[0]) * img.w as f32 / rect.w as f32;
    let sy_base = uv[1] * img.h as f32;
    let sy_scale = (uv[3] - uv[1]) * img.h as f32 / rect.h as f32;
    if !sx_base.is_finite() || !sx_scale.is_finite() || !sy_base.is_finite() || !sy_scale.is_finite() {
        return;
    }
    let max_x = img.w - 1;
    let max_y = img.h - 1;

    for y in b.y..b.b() {
        let ty = sy_base + ((y - rect.y) as f32 + 0.5) * sy_scale;
        let qy = ty - 0.5;
        let fy = qy.floor();
        let wy = (qy - fy).clamp(0.0, 1.0);
        let iy = fy as i32;
        let iy0 = iy.clamp(0, max_y) as usize;
        let iy1 = (iy + 1).clamp(0, max_y) as usize;
        let (wy_top, wy_bot) = if opacity == 1.0 {
            let wb = (wy * 4096.0 + 0.5) as u32;
            (4096 - wb, wb)
        } else if opacity < 1.0 {
            let op_s = (opacity * 4096.0 + 0.5) as u32;
            let wb = ((wy * op_s as f32 + 0.5) as u32).min(op_s);
            (op_s - wb, wb)
        } else {
            (0, 0)
        };
        let row_info = ImageRow {
            srow0: &img.px[iy0 * img_w..(iy0 + 1) * img_w],
            srow1: &img.px[iy1 * img_w..(iy1 + 1) * img_w],
            max_x,
            rect_x: rect.x,
            sx_base,
            sx_scale,
            wy,
            wy_top,
            wy_bot,
            opacity,
        };
        let dst_row = band.row_mut(y);
        if y >= top_end && y < bot_start {
            image_interior_bilinear_span(dst_row, b.x, b.r(), &row_info);
        } else {
            let py = y as f32 + 0.5;
            if lx0 < lx1 {
                image_corner_bilinear_span(dst_row, lx0, lx1, py, rect, radius, &row_info);
            }
            if mx0 < mx1 {
                image_interior_bilinear_span(dst_row, mx0, mx1, &row_info);
            }
            if rx0 < rx1 {
                image_corner_bilinear_span(dst_row, rx0, rx1, py, rect, radius, &row_info);
            }
        }
    }
}

// ---- Prim::Backdrop ---------------------------------------------------------------------------

struct BackdropParams {
    ll: f32,
    lum_a: f32,
    inv_lum_a: f32,
    inv_tint_a: f32,
    tint_rgb: [f32; 3],
    has_noise: bool,
}

#[inline(always)]
fn backdrop_pixel(bp: &BackdropParams, blurred_px: u32, ix: i32, iy: i32, cov: f32, dst: &mut u32) {
    if cov <= 0.0 {
        return;
    }
    let mut r = ((blurred_px >> 16) & 0xFF) as f32 * INV_255;
    let mut g = ((blurred_px >> 8) & 0xFF) as f32 * INV_255;
    let mut bl = (blurred_px & 0xFF) as f32 * INV_255;
    let d_lum = bp.ll - (r * 0.299 + g * 0.587 + bl * 0.114);
    r = r * bp.inv_lum_a + (r + d_lum).clamp(0.0, 1.0) * bp.lum_a;
    g = g * bp.inv_lum_a + (g + d_lum).clamp(0.0, 1.0) * bp.lum_a;
    bl = bl * bp.inv_lum_a + (bl + d_lum).clamp(0.0, 1.0) * bp.lum_a;
    r = r * bp.inv_tint_a + bp.tint_rgb[0];
    g = g * bp.inv_tint_a + bp.tint_rgb[1];
    bl = bl * bp.inv_tint_a + bp.tint_rgb[2];
    if bp.has_noise {
        let n = noise(ix, iy) * NOISE_OPACITY;
        let k = 1.0 - NOISE_OPACITY;
        let d = tri_dither(ix, iy);
        r = (r * k + n + d).clamp(0.0, 1.0);
        g = (g * k + n + d).clamp(0.0, 1.0);
        bl = (bl * k + n + d).clamp(0.0, 1.0);
    }
    over(dst, [r * cov, g * cov, bl * cov, cov]);
}

fn raster_backdrop(target: &mut Surface, clip: Rect, off: (i32, i32), d: &Draw, scratch: &mut Vec<Surface>) {
    let b = d.cover(clip, off);
    if b.is_empty() {
        return;
    }
    let Prim::Backdrop { rect, radius, levels, extent, tint, lum, opacity } = d.prim.translated(off.0, off.1) else {
        return;
    };
    if opacity <= 0.0 || opacity.is_nan() {
        return;
    }
    let region = backdrop_region(rect, extent, clip);
    if region.is_empty() {
        return;
    }
    let b = b.intersect(&region);
    if b.is_empty() {
        return;
    }
    kawase_blur(target, region, levels, scratch);
    let blurred = &scratch[0];

    let bp = BackdropParams {
        ll: lum[0] * 0.299 + lum[1] * 0.587 + lum[2] * 0.114,
        lum_a: lum[3],
        inv_lum_a: 1.0 - lum[3],
        inv_tint_a: 1.0 - tint[3],
        tint_rgb: [tint[0] * tint[3], tint[1] * tint[3], tint[2] * tint[3]],
        has_noise: levels > 0,
    };

    let hw = rect.w as f32 * 0.5;
    let hh = rect.h as f32 * 0.5;
    let r_valid = radius >= 0.0;
    let cr = if r_valid { radius.min(hw).min(hh).ceil() as i32 } else { rect.w.max(rect.h) };
    let mid_x = rect.x + rect.w / 2;
    let mid_y = rect.y + rect.h / 2;
    let top_end = (rect.y + cr).min(mid_y);
    let bot_start = (rect.b() - cr).max(mid_y);
    let left_end = (rect.x + cr).min(mid_x);
    let right_start = (rect.r() - cr).max(mid_x);

    let lx0 = b.x;
    let lx1 = b.r().min(left_end);
    let mx0 = b.x.max(left_end);
    let mx1 = b.r().min(right_start);
    let rx0 = b.x.max(right_start);
    let rx1 = b.r();
    let tw = target.w as usize;
    let bw = blurred.w as usize;

    for y in b.y..b.b() {
        let brow = &blurred.px[(y - region.y) as usize * bw..((y - region.y) as usize + 1) * bw];
        let trow = &mut target.px[y as usize * tw..(y as usize + 1) * tw];
        if y >= top_end && y < bot_start {
            for x in b.x..b.r() {
                backdrop_pixel(&bp, brow[(x - region.x) as usize], x, y, opacity, &mut trow[x as usize]);
            }
        } else {
            let py = y as f32 + 0.5;
            for x in lx0..lx1 {
                let cov = round_cov(rect, radius, x as f32 + 0.5, py) * opacity;
                backdrop_pixel(&bp, brow[(x - region.x) as usize], x, y, cov, &mut trow[x as usize]);
            }
            for x in mx0..mx1 {
                backdrop_pixel(&bp, brow[(x - region.x) as usize], x, y, opacity, &mut trow[x as usize]);
            }
            for x in rx0..rx1 {
                let cov = round_cov(rect, radius, x as f32 + 0.5, py) * opacity;
                backdrop_pixel(&bp, brow[(x - region.x) as usize], x, y, cov, &mut trow[x as usize]);
            }
        }
    }
}

// ---- Dispatch ---------------------------------------------------------------------------------

impl RasterCtx<'_> {
    fn raster(&self, band: &mut SurfaceBand, clip: Rect, off: (i32, i32), d: &Draw) {
        let b = d.cover(clip, off);
        if b.is_empty() {
            return;
        }
        match d.prim.translated(off.0, off.1) {
            Prim::Quad { rect, radius, square, fill, border, border_color } => {
                raster_quad(band, b, QuadArgs { rect, radius, square, fill, border, border_color });
            }
            Prim::Shadow { rect, radius, sigma, color, cut } => {
                raster_shadow(band, b, ShadowArgs { rect, radius, sigma, color, cut });
            }
            Prim::Backdrop { .. } => unreachable!("backdrops are drawn by the full-surface pass"),
            Prim::Glyph { x, y, uv, color } => {
                raster_glyph(self.atlas, band, b, x, y, uv, color);
            }
            Prim::GlyphXf { o, m, uv, color, lit, sweep, mode } => {
                raster_glyph_xf(self.atlas, band, b, GlyphXfArgs { o, m, uv, color, lit, sweep, mode });
            }
            Prim::Slug { o, m, header, color, lit, sweep } => {
                raster_slug(self.slug, band, b, SlugArgs { o, m, header, color, lit, sweep });
            }
            Prim::Image { rect, image, uv, radius, opacity, .. } => {
                if let Some(img) = self.images.get(&image) {
                    raster_image(img, band, b, rect, uv, radius, opacity);
                }
            }
            Prim::Effect { rect, image, effect, params, opacity } => {
                let Some(img) = self.images.get(&image) else { return };
                if img.w <= 0 || img.h <= 0 || opacity <= 0.0 || opacity.is_nan() {
                    return;
                }
                let Some(prog) = crate::image::effect::program(crate::image::effect::Effect(effect)) else {
                    return;
                };
                let sample = |x: f32, y: f32| bilinear(img, x, y);
                let (w, h, size) = (rect.w as f32, rect.h as f32, (img.w as f32, img.h as f32));
                for y in b.y..b.b() {
                    let py = y as f32 + 0.5 - rect.y as f32;
                    let row = band.row_mut(y);
                    for x in b.x..b.r() {
                        let px = crate::image::effect::EffectPixel {
                            x: x as f32 + 0.5 - rect.x as f32,
                            y: py,
                            w,
                            h,
                            params,
                            size,
                            sample: &sample,
                        };
                        over(&mut row[x as usize], scale((prog.cpu)(&px), opacity));
                    }
                }
            }
            Prim::Layer { dst, layer, src, opacity, fade } => {
                raster_layer(self.layers, band, b, LayerArgs { dst, layer, src, opacity, fade });
            }
        }
    }
}

impl Software {
    pub fn new(w: i32, h: i32) -> Self {
        Software {
            canvas: Surface::new(w, h),
            layers: HashMap::default(),
            images: HashMap::default(),
            atlas: vec![0; (crate::text::ATLAS * crate::text::ATLAS) as usize],
            slug: Vec::new(),
            blur_scratch: Vec::new(),
            #[cfg(windows)]
            hwnd: None,
            #[cfg(target_os = "linux")]
            wayland: None,
        }
    }

    #[cfg(windows)]
    pub fn blit(&self, hwnd: windows::Win32::Foundation::HWND, rects: &[Rect]) {
        use windows::Win32::Graphics::Gdi::*;
        let c = &self.canvas;
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: c.w,
                biHeight: -c.h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the window's DC, taken and released here; each band reads `r.h` rows of `c.w`
        // pixels from row `r.y` of the canvas (`r` is clipped to it), inside `c.px`.
        unsafe {
            let dc = GetDC(hwnd);
            for r in rects {
                let r = r.intersect(&c.bounds());
                if r.is_empty() {
                    continue;
                }
                let mut band = bmi;
                band.bmiHeader.biHeight = -r.h;
                let rows = c.px[(r.y * c.w) as usize..].as_ptr();
                SetDIBitsToDevice(
                    dc,
                    r.x,
                    r.y,
                    r.w as u32,
                    r.h as u32,
                    r.x,
                    0,
                    0,
                    r.h as u32,
                    rows as _,
                    &band,
                    DIB_RGB_COLORS,
                );
            }
            ReleaseDC(hwnd, dc);
        }
    }
}

impl Backend for Software {
    fn name(&self) -> &'static str {
        "software"
    }
    fn resize(&mut self, w: i32, h: i32) {
        self.canvas.resize_reuse(w, h);
    }
    fn atlas_size(&self) -> i32 {
        crate::text::ATLAS
    }
    fn upload_atlas(&mut self, rect: Rect, atlas: &[u8], aw: i32) {
        let dst_aw = crate::text::ATLAS;
        if rect.is_empty()
            || aw <= 0
            || !atlas_rows_fit(rect, aw, atlas.len())
            || !atlas_rows_fit(rect, dst_aw, self.atlas.len())
        {
            return;
        }
        let rw = rect.w as usize;
        for y in rect.y..rect.b() {
            let so = (y * aw + rect.x) as usize;
            let do_ = (y * dst_aw + rect.x) as usize;
            self.atlas[do_..do_ + rw].copy_from_slice(&atlas[so..so + rw]);
        }
    }
    fn upload_slug(&mut self, y0: i32, y1: i32, data: &[[f32; 4]], width: i32) {
        use crate::render::slug::{SLUG_CAP, SLUG_TEX_H, SLUG_TEX_W};
        if width != SLUG_TEX_W || y0 < 0 || y1 <= y0 || y1 > SLUG_TEX_H {
            return;
        }
        let start = (y0 as usize).saturating_mul(SLUG_TEX_W as usize);
        let end = (y1 as usize).saturating_mul(SLUG_TEX_W as usize);
        if end > data.len() || end > SLUG_CAP {
            return;
        }
        if self.slug.len() < SLUG_CAP {
            self.slug.resize(SLUG_CAP, [0.0; 4]);
        }
        self.slug[start..end].copy_from_slice(&data[start..end]);
    }
    fn layer_alloc(&mut self, id: u32, w: i32, h: i32) {
        match self.layers.get_mut(&id) {
            Some(s) => s.resize_reuse(w, h),
            None => {
                self.layers.insert(id, Surface::new(w, h));
            }
        }
    }
    fn layer_free(&mut self, id: u32) {
        self.layers.remove(&id);
    }
    fn image_upload(&mut self, id: u32, w: i32, h: i32, rgba: &[u8]) {
        let s = self.images.entry(id).or_insert_with(|| Surface::new(0, 0));
        s.resize_reuse(w, h);
        let count = (w.max(0) as usize).saturating_mul(h.max(0) as usize);
        for (dst, p) in s.px.iter_mut().zip(rgba.chunks_exact(4)).take(count) {
            *dst = argb_of_rgba8(p);
        }
    }
    fn image_free(&mut self, id: u32) {
        self.images.remove(&id);
    }
    fn draw(&mut self, target: Target, clip: Rect, off: (i32, i32), clear: Color, draws: &[Draw]) {
        let mut t = match target {
            Target::Canvas => std::mem::replace(&mut self.canvas, Surface::new(0, 0)),
            Target::Layer(id) => match self.layers.remove(&id) {
                Some(l) => l,
                None => return,
            },
        };
        let clip = clip.intersect(&t.bounds());
        if !clip.is_empty() {
            let c = pack(premul(target.clear(clear), 1.0));
            let ctx = RasterCtx { layers: &self.layers, images: &self.images, atlas: &self.atlas, slug: &self.slug };
            let has_backdrop = draws.iter().any(|d| matches!(d.prim, Prim::Backdrop { .. }));
            let bands = if clip.area() >= 65_536 && draws.len() >= 16 && !has_backdrop {
                max_worker_threads().min((clip.h / 32) as usize)
            } else {
                1
            };
            if bands >= 2 {
                let w = t.w;
                let base_h = clip.h / bands as i32;
                let rem = clip.h % bands as i32;
                let start_px = (clip.y * w) as usize;
                let end_px = (clip.b() * w) as usize;
                let mut rest = &mut t.px[start_px..end_px];
                let mut y = clip.y;
                let mut specs = [BandSpec { ptr: 0, len: 0, w: 0, y0: 0, clip: Rect::EMPTY }; 8];
                for spec in specs.iter_mut().take(bands) {
                    let bh = base_h + i32::from(y < clip.y + rem * (base_h + 1));
                    let (band_px, next) = std::mem::take(&mut rest).split_at_mut((bh * w) as usize);
                    rest = next;
                    *spec = BandSpec {
                        ptr: band_px.as_mut_ptr() as usize,
                        len: band_px.len(),
                        w,
                        y0: y,
                        clip: Rect::new(clip.x, y, clip.w, bh),
                    };
                    y += bh;
                }
                let run_band = |idx: usize| {
                    let s = specs[idx];
                    // SAFETY: `specs[..bands]` partitions `t.px[start_px..end_px]` into mutually
                    // disjoint row slices; each `idx` runs on exactly one thread while the caller
                    // waits inside `BandPool::dispatch` until every worker finishes.
                    let px = unsafe { std::slice::from_raw_parts_mut(s.ptr as *mut u32, s.len) };
                    let mut band = SurfaceBand { w: s.w, y0: s.y0, px };
                    band.fill(s.clip, c);
                    for d in draws {
                        ctx.raster(&mut band, s.clip, off, d);
                    }
                };
                band_pool(max_worker_threads()).dispatch(bands - 1, &run_band);
            } else {
                SurfaceBand::full(&mut t).fill(clip, c);
                for d in draws {
                    if matches!(d.prim, Prim::Backdrop { .. }) {
                        raster_backdrop(&mut t, clip, off, d, &mut self.blur_scratch);
                    } else {
                        ctx.raster(&mut SurfaceBand::full(&mut t), clip, off, d);
                    }
                }
            }
        }
        match target {
            Target::Canvas => self.canvas = t,
            Target::Layer(id) => {
                self.layers.insert(id, t);
            }
        }
    }
    fn present(&mut self, _damage: &[Rect]) {
        #[cfg(target_os = "linux")]
        if let Some(wl) = &mut self.wayland {
            wl.present(&self.canvas, _damage);
        }
        #[cfg(windows)]
        if let Some(hwnd) = self.hwnd {
            self.blit(hwnd, _damage);
        }
    }
    fn trim(&mut self) {
        self.blur_scratch.clear();
        self.blur_scratch.shrink_to_fit();
    }
    fn readback(&mut self) -> Vec<u32> {
        self.canvas.px.clone()
    }
}
