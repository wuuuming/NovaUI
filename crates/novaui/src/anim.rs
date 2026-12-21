//! Property animations on the tree. Curves are WinUI's (Microsoft Learn, "Timing and easing"):
//! `Decelerate` = cubic-bezier(0, 0, 0, 1) (FastOutSlowIn / "fast out"), `Accelerate` =
//! cubic-bezier(1, 0, 1, 1), `Standard` = cubic-bezier(0.8, 0, 0.2, 1); plus linear.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prop {
    Opacity,
    X,
    Y,
    Scale,
    /// `Visual::scale_x`: the box's width only.
    ScaleX,
    ScrollY,
    FgAlpha,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ease {
    Linear,
    Decelerate,
    Accelerate,
    Standard,
    /// Cubic ease-out: 1 - (1 - t)^3.
    OutCubic,
    /// Cubic ease-in-out: 4t³ to the middle, then its mirror (an indeterminate progress bar's
    /// sweep).
    InOutCubic,
    /// Smoothstep, t²(3 − 2t): the lane's page turn.
    Smooth,
    Bezier(f32, f32, f32, f32),
    /// An ease-out that starts at speed `r` (in distances per duration, 0 to 3) and comes to
    /// rest at its end: 1 − (1 − t)²(1 + (2 − r)t). A motion turned to a new end mid-way takes it
    /// on at the speed it had (`Glide`); `Carry(3.0)` is `OutCubic`, `Carry(0.0)` a smoothstep.
    Carry(f32),
    /// A speed that falls by the same part in every equal time, cut off at its end:
    /// (1 − e^(−k·t)) / (1 − e^(−k)), `k > 0`. A flung scroll (`Glide::fling`).
    Decay(f32),
}

/// What an exit leaves at its end (`Tree::exit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    /// The element stays where the motion leaves it.
    Stay,
    /// The element goes `shown: false`, its children dropped, its offset reset.
    Hide,
}

/// WinUI durations (Microsoft Learn): fast 167 ms, normal 250 ms, slow 333 ms.
pub const FAST: f32 = 0.167;
pub const NORMAL: f32 = 0.25;
pub const SLOW: f32 = 0.333;

/// Where an entering element comes from, or an exiting one goes: its opacity and offset from
/// rest (dips, as `Tree::set_translate`). An axis left `None` is not touched, so another
/// motion on it (a list's rise under a page turn) carries on. See `Tree::enter` / `exit`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub opacity: f32,
    pub dx: Option<f32>,
    pub dy: Option<f32>,
}

impl Pose {
    /// Transparent; offsets untouched.
    pub const CLEAR: Pose = Pose { opacity: 0.0, dx: None, dy: None };
    /// Transparent, offsets reset to rest (a reveal with no travel over a moved element).
    pub const CLEAR_PLACED: Pose = Pose { opacity: 0.0, dx: Some(0.0), dy: Some(0.0) };
    /// Transparent, `dx` across (a horizontal turn).
    pub const fn clear_x(dx: f32) -> Pose {
        Pose { opacity: 0.0, dx: Some(dx), dy: None }
    }
    /// Transparent, `dy` down (a rise or drop).
    pub const fn clear_y(dy: f32) -> Pose {
        Pose { opacity: 0.0, dx: None, dy: Some(dy) }
    }
    /// The same axes at rest.
    pub fn rest(self) -> Pose {
        Pose { opacity: 1.0, dx: self.dx.map(|_| 0.0), dy: self.dy.map(|_| 0.0) }
    }
}

/// A value easing from `from` to `to` over `dur` seconds from `t0`, on `ease`: what a motion is,
/// read at a frame's time. An element's property animates with `Tree::animate` (which holds one);
/// a value that is not one (an app's open amount, a list's scroll, a row giving way) holds a
/// `Tween` and asks for a frame while it is not `done`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tween {
    pub from: f32,
    pub to: f32,
    pub t0: f64,
    pub dur: f64,
    pub ease: Ease,
}

impl Default for Tween {
    fn default() -> Self {
        Tween::rest(0.0)
    }
}

impl Tween {
    pub fn new(from: f32, to: f32, t0: f64, dur: f64, ease: Ease) -> Tween {
        Tween { from, to, t0, dur, ease }
    }

    /// Standing at `v`.
    pub fn rest(v: f32) -> Tween {
        Tween { from: v, to: v, t0: 0.0, dur: 0.0, ease: Ease::Linear }
    }

    /// The value at `now`.
    pub fn at(&self, now: f64) -> f32 {
        self.from + (self.to - self.from) * self.ease.at(self.progress(now))
    }

    /// The share of the time gone, 0 to 1.
    pub fn progress(&self, now: f64) -> f32 {
        if self.dur <= 0.0 {
            1.0
        } else {
            ((now - self.t0) / self.dur).clamp(0.0, 1.0) as f32
        }
    }

    /// It has arrived (no frame is needed for it any more).
    pub fn done(&self, now: f64) -> bool {
        self.progress(now) >= 1.0
    }

    /// Heads for `to` from where it stands at `now` (no jump), over `dur` on `ease`. A tween
    /// already heading there keeps going as it was. Turned back mid-way toward where it came
    /// from, it takes the time it already went, not a whole `dur` (a toggle flipped back crawled
    /// home over the full duration: it read as lag), as the declarative `tween` retraces.
    pub fn retarget(&mut self, to: f32, now: f64, dur: f64, ease: Ease) {
        if to == self.to {
            return;
        }
        let span = (self.to - self.from).abs();
        let back = !self.done(now) && span > 0.0 && (to - self.from).abs() <= 1e-3 * span.max(1.0);
        let dur = if back { (now - self.t0).clamp(0.0, dur) } else { dur };
        *self = Tween { from: self.at(now), to, t0: now, dur, ease };
    }

    /// Seconds left until it arrives.
    pub fn left(&self, now: f64) -> f64 {
        (self.t0 + self.dur - now).max(0.0)
    }
}

/// How a scroll offset moves to a new end: a time that follows the distance travelled, held
/// between `min` and `max`, on an ease-out; a new end mid-way is taken on from where it stands at
/// the speed it has (`Glide::to`). Quick wheel notches the same way go further. `Default` is
/// `STANDARD`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlideSkin {
    /// Seconds per dip of distance, held between `min` and `max`.
    pub per_dip: f64,
    pub min: f64,
    pub max: f64,
    pub ease: Ease,
    /// Notches the same way within `accel_window` seconds of each other build speed, each by
    /// `accel_step`, up to `accel` notches' worth; a pause or a turn back starts from one.
    pub accel: f32,
    pub accel_window: f64,
    pub accel_step: f32,
}

impl GlideSkin {
    /// 3 ms a dip (a notch of 48 dips in 144 ms), 80 to 400 ms, on a cubic ease-out; uncapped
    /// consecutive-notch acceleration (`accel = INFINITY`), resetting on pause or reversal.
    pub const STANDARD: GlideSkin = GlideSkin {
        per_dip: 0.003,
        min: 0.08,
        max: 0.4,
        ease: Ease::OutCubic,
        accel: f32::INFINITY,
        accel_window: 0.14,
        accel_step: 1.35,
    };
}

impl Default for GlideSkin {
    fn default() -> Self {
        GlideSkin::STANDARD
    }
}

/// A glide moving faster than this (dips/s) is caught by a finger that lands on what it scrolls
/// (`Glide::fast_until`); slower, the finger presses what is under it.
const CATCH_SPEED: f32 = 40.0;
/// How fast a flung scroll slows (1/s): its speed falls by e every third of a second.
const FLING_DECAY: f64 = 3.0;
/// A flung scroll slower than this (dips/s) has stopped.
const FLING_REST: f64 = 24.0;
/// The most quick notches compound to, whatever the skin allows: far past any content's reach,
/// and the product stays finite.
const BOOST_MAX: f32 = 1e6;

/// A scroll offset that glides to where it is sent (a wheel notch, a reveal, a page): every
/// scrolled thing moves the same way. The holder reads `at(now)` each frame and asks for a frame
/// while it is not `done`; a resize or a new content is not a scroll and `jump`s.
#[derive(Clone, Copy, Debug, Default)]
pub struct Glide {
    tween: Tween,
    wheel_at: f64,
    wheel_sign: f32,
    boost: f32,
}

impl Glide {
    /// Standing at `v`.
    pub fn rest(v: f32) -> Glide {
        Glide { tween: Tween::rest(v), ..Default::default() }
    }

    /// Where it is at `now`.
    pub fn at(&self, now: f64) -> f32 {
        self.tween.at(now)
    }

    /// Where it is heading (where it stands once `done`).
    pub fn target(&self) -> f32 {
        self.tween.to
    }

    /// It has arrived: no frame is needed for it.
    pub fn done(&self, now: f64) -> bool {
        self.tween.done(now)
    }

    /// Heads for `to` from where it stands at `now`, over a time that follows the distance. A
    /// glide already heading there (within half a dip) keeps going as it was; one standing there
    /// settles on it. One already moving that way takes the new end on at the speed it has
    /// (`Ease::Carry`), sooner if that speed would carry it past: quick wheel notches make one
    /// even motion, not a lurch at each (a fresh `skin.ease` from each starts fast every time).
    pub fn to(&mut self, to: f32, now: f64, skin: GlideSkin) {
        if (to - self.tween.to).abs() <= 0.5 {
            if self.done(now) {
                self.jump(to);
            }
            return;
        }
        let from = self.at(now);
        let mut dur = ((to - from).abs() as f64 * skin.per_dip).clamp(skin.min, skin.max);
        let v = self.speed(now);
        let way = to - from;
        if v != 0.0 && v.signum() == way.signum() && way.abs() > 0.5 {
            // Its speed in distances per duration; past 3 it would overshoot: arrive sooner.
            let mut r = (f64::from(v) * dur / f64::from(way)) as f32;
            if r > 3.0 {
                dur = (3.0 * f64::from(way) / f64::from(v)).max(1e-3);
                r = 3.0;
            }
            self.tween = Tween::new(from, to, now, dur, Ease::Carry(r));
            return;
        }
        self.tween = Tween::new(from, to, now, dur, skin.ease);
    }

    /// Its speed at `now`, dips a second (0 standing).
    pub fn speed(&self, now: f64) -> f32 {
        if self.done(now) {
            return 0.0;
        }
        const H: f64 = 1e-3;
        let (a, b) = (self.tween.at(now), self.tween.at(now + H));
        ((b - a) as f64 / H) as f32
    }

    /// Seconds left until it arrives (`0.0` when `done`).
    pub fn left(&self, now: f64) -> f64 {
        self.tween.left(now)
    }

    /// Stands where it is at `now` (a finger came down on what it scrolls).
    pub fn stop(&mut self, now: f64) {
        self.jump(self.at(now));
    }

    /// Until when it moves faster than `CATCH_SPEED`: a finger landing on what it scrolls before
    /// then means to stop it, not to press what passes under it (`Ui::scroll_moves`). `now`
    /// when it is no faster already.
    pub fn fast_until(&self, now: f64) -> f64 {
        // Its speed falls toward its end: the last of these steps of its way still that fast.
        const STEPS: u32 = 32;
        let step = self.left(now) / f64::from(STEPS);
        (0..STEPS)
            .rev()
            .map(|k| now + step * f64::from(k))
            .find(|&t| self.speed(t).abs() > CATCH_SPEED)
            .map_or(now, |t| t + step)
    }

    /// Stands at `v` at once.
    pub fn jump(&mut self, v: f32) {
        self.tween = Tween::rest(v);
        self.boost = 1.0;
    }

    /// A wheel notch of `dy` dips (positive: the content moves down): how far it carries the
    /// offset back, quick notches the same way compounding (`GlideSkin::accel`).
    pub fn notch(&mut self, dy: f32, now: f64, skin: GlideSkin) -> f32 {
        let sign = dy.signum();
        let whole = dy.abs() >= 47.5;
        self.boost = if whole && now - self.wheel_at <= skin.accel_window && sign == self.wheel_sign {
            (self.boost.max(1.0) * skin.accel_step).min(skin.accel.max(1.0)).min(BOOST_MAX)
        } else {
            1.0
        };
        self.wheel_at = now;
        self.wheel_sign = sign;
        dy * self.boost
    }

    /// A wheel notch of `dy` dips: heads `notch` dips back from where it was heading, held
    /// between `lo` and `hi`.
    pub fn wheel(&mut self, dy: f32, now: f64, lo: f32, hi: f32, skin: GlideSkin) {
        let by = self.notch(dy, now, skin);
        let to = (self.target().clamp(lo, hi.max(lo)) - by).clamp(lo, hi.max(lo));
        self.to(to, now, skin);
    }

    /// A finger panned it by `dy` dips (positive: the content moves down): it stands that far
    /// back at once, held between `lo` and `hi`. A finger is followed, not eased after.
    pub fn pan(&mut self, dy: f32, now: f64, lo: f32, hi: f32) {
        self.jump((self.at(now) - dy).clamp(lo, hi.max(lo)));
    }

    /// A finger let it go at `v` dips a second (positive: the content moving down): it goes on
    /// from that speed, slowing by `FLING_DECAY`, until it is slower than `FLING_REST` or comes
    /// to `lo` or `hi`.
    pub fn fling(&mut self, v: f32, now: f64, lo: f32, hi: f32) {
        let hi = hi.max(lo);
        let from = self.at(now).clamp(lo, hi);
        let speed = f64::from(v.abs());
        if !v.is_finite() || speed <= FLING_REST {
            self.jump(from);
            return;
        }
        // A speed falling as e^(-λt) travels v/λ in all; down to `FLING_REST`, (v - rest)/λ.
        let all = speed / FLING_DECAY;
        let to = (from - v.signum() * ((speed - FLING_REST) / FLING_DECAY) as f32).clamp(lo, hi);
        let way = f64::from((to - from).abs());
        if way <= 0.5 {
            self.jump(to);
            return;
        }
        // It has gone the part `way / all` of that at e^(-λt) = 1 - way/all: the time it stops
        // or meets an end, and the curve's shape up to there (`Ease::Decay`).
        let k = -(1.0 - (way / all).clamp(1e-4, 1.0 - 1e-5)).ln();
        self.boost = 1.0;
        self.tween = Tween::new(from, to, now, (k / FLING_DECAY).max(1e-3), Ease::Decay(k as f32));
    }

    /// Kept between `lo` and `hi` (the content changed under it): a target past them is
    /// brought in, at once where the offset itself is past them.
    pub fn hold(&mut self, lo: f32, hi: f32, now: f64, skin: GlideSkin) {
        let hi = hi.max(lo);
        let (at, to) = (self.at(now), self.target());
        if at < lo || at > hi {
            self.jump(at.clamp(lo, hi));
        } else if to < lo || to > hi {
            self.to(to.clamp(lo, hi), now, skin);
        }
    }
}

/// A property animation of one element (`Tree::animate`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Anim {
    pub(crate) el: u32,
    pub(crate) prop: Prop,
    pub(crate) tween: Tween,
}

/// y(x) of a CSS cubic-bezier with P0 = (0, 0), P3 = (1, 1) (Horner evaluation + bracketed
/// Halley solver on x(t)).
pub fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    if x.is_nan() {
        return 0.0;
    }
    if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
        return x;
    }
    if x1 == y1 && x2 == y2 {
        return x;
    }

    let cy = 3.0 * y1;
    let by = 3.0 * (y2 - y1) - cy;
    let ay = 1.0 - cy - by;
    let sample_y = |t: f32| ((ay * t + by) * t + cy) * t;

    // Exact closed forms for x(t) = t^3 (e.g. Decelerate) and x(t) = 1 - (1 - t)^3 (Accelerate).
    if x1 == 0.0 && x2 == 0.0 {
        return sample_y(x.cbrt());
    }
    if x1 == 1.0 && x2 == 1.0 {
        return sample_y(1.0 - (1.0 - x).cbrt());
    }

    let cx = 3.0 * x1;
    let bx = 3.0 * (x2 - x1) - cx;
    let ax = 1.0 - cx - bx;

    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    let mut t = x;
    for _ in 0..12 {
        let e = ((ax * t + bx) * t + cx) * t - x;
        if e.abs() < 1e-6 {
            break;
        }
        if e < 0.0 {
            lo = t;
        } else {
            hi = t;
        }
        if hi - lo < 1e-6 {
            t = 0.5 * (lo + hi);
            break;
        }
        let d = (3.0 * ax * t + 2.0 * bx) * t + cx;
        let d2 = 6.0 * ax * t + 2.0 * bx;
        let denom = 2.0 * d * d - e * d2;
        let t_next = if denom.abs() > 1e-12 {
            t - (2.0 * e * d) / denom
        } else if d.abs() > 1e-12 {
            t - e / d
        } else {
            0.5 * (lo + hi)
        };
        t = if t_next > lo && t_next < hi { t_next } else { 0.5 * (lo + hi) };
    }
    sample_y(t)
}

impl Ease {
    pub fn at(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Ease::Linear => t,
            Ease::Decelerate => bezier(0.0, 0.0, 0.0, 1.0, t),
            Ease::Accelerate => bezier(1.0, 0.0, 1.0, 1.0, t),
            Ease::Standard => bezier(0.8, 0.0, 0.2, 1.0, t),
            Ease::OutCubic => 1.0 - (1.0 - t).powi(3),
            Ease::InOutCubic if t < 0.5 => 4.0 * t * t * t,
            Ease::InOutCubic => 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0,
            Ease::Smooth => t * t * (3.0 - 2.0 * t),
            Ease::Bezier(a, b, c, d) => bezier(a, b, c, d, t),
            Ease::Carry(r) => {
                let a = 2.0 - r.clamp(0.0, 3.0);
                1.0 - (1.0 - t) * (1.0 - t) * (1.0 + a * t)
            }
            Ease::Decay(k) => {
                let k = k.max(1e-4);
                let denom = 1.0 - (-k).exp();
                if denom <= 1e-6 {
                    t
                } else {
                    ((1.0 - (-k * t).exp()) / denom).clamp(0.0, 1.0)
                }
            }
        }
    }
}

impl Anim {
    /// (value, finished)
    pub(crate) fn sample(&self, now: f64) -> (f32, bool) {
        (self.tween.at(now), self.tween.done(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Turned back toward where it came from, a tween takes the time it went (a toggle flipped
    /// back crawled home over the whole duration); sent on elsewhere it takes the whole time.
    #[test]
    fn a_tween_turned_back_takes_back_the_time_it_went() {
        let mut t = Tween::new(0.0, 100.0, 1.0, 0.3, Ease::OutCubic);
        let there = t.at(1.1);
        t.retarget(0.0, 1.1, 0.3, Ease::OutCubic);
        assert!((t.at(1.1) - there).abs() < 1e-4, "it turns where it stands");
        assert!((t.left(1.1) - 0.1).abs() < 1e-9, "back in the 0.1 s it went: {}", t.left(1.1));
        assert!(t.at(1.2).abs() < 1e-4, "home: {}", t.at(1.2));
        let mut t = Tween::new(0.0, 100.0, 1.0, 0.3, Ease::OutCubic);
        t.retarget(50.0, 1.1, 0.3, Ease::OutCubic);
        assert!((t.left(1.1) - 0.3).abs() < 1e-9, "a new end: the whole time");
        let mut t = Tween::new(0.0, 100.0, 1.0, 0.3, Ease::OutCubic);
        t.retarget(0.0, 2.0, 0.3, Ease::OutCubic);
        assert!((t.left(2.0) - 0.3).abs() < 1e-9, "arrived: back is a whole new motion");
    }

    #[test]
    fn a_glide_takes_longer_the_further_it_goes_within_its_bounds_and_turns_without_a_jump() {
        let skin = GlideSkin::default();
        let mut g = Glide::rest(0.0);
        g.to(100.0, 0.0, skin);
        assert!(!g.done(0.29) && g.done(0.3), "100 dips at 3 ms a dip");
        g.to(105.0, 1.0, skin);
        assert!(g.done(1.08) && !g.done(1.079), "never under 80 ms");
        let mut far = Glide::rest(0.0);
        far.to(10_000.0, 0.0, skin);
        assert!(far.done(0.4) && !far.done(0.39), "never over 400 ms");
        let at = far.at(0.3);
        far.to(0.0, 0.3, skin);
        assert_eq!(far.at(0.3), at, "a new end starts from where it stands");
        assert_eq!(far.target(), 0.0);
    }

    /// Wheel notches 30 ms apart (a quick spin): one even motion. Each notch used to start a
    /// fresh fast-out curve, so the speed lurched up at every notch and sagged between them, the
    /// text seen stepping. Taken on at the speed it has, the speed never jumps by much.
    #[test]
    fn quick_notches_make_one_even_motion() {
        let skin = GlideSkin::default();
        let mut g = Glide::rest(0.0);
        let (mut t, mut worst, mut last_v) = (0.0, 0.0f32, 0.0f32);
        for _ in 0..12 {
            g.wheel(-48.0, t, 0.0, 1e6, skin);
            let v = g.speed(t + 0.002);
            if t > 0.1 {
                worst = worst.max((v - last_v).abs() / last_v.max(1.0));
            }
            for k in 1..=30 {
                last_v = g.speed(t + k as f64 * 1e-3);
            }
            t += 0.03;
        }
        assert!(worst < 0.5, "the speed jumps by {:.0} % at a notch", worst * 100.0);
        // Still a fast start from rest, and it gets there.
        let mut one = Glide::rest(0.0);
        one.wheel(-48.0, 10.0, 0.0, 1e6, skin);
        assert!(one.at(10.016) > 12.0, "one notch moves at once (a quarter in a 60 Hz frame): {}", one.at(10.016));
        assert!(one.done(10.3) && (one.at(10.3) - 48.0).abs() < 0.01);
        assert!(g.target() > 12.0 * 48.0, "quick notches build speed: {}", g.target());
    }

    #[test]
    fn quick_notches_the_same_way_go_further_and_a_pause_or_a_turn_starts_from_one() {
        let skin = GlideSkin::default();
        let mut g = Glide::rest(1000.0);
        let steps: Vec<f32> = [0.0, 0.1, 0.2, 0.3, 0.4].iter().map(|&t| g.notch(48.0, t, skin)).collect();
        assert_eq!(steps[0], 48.0);
        assert!(steps.windows(2).all(|w| w[1] >= w[0]));
        assert!((steps[4] - 48.0 * skin.accel_step.powi(4)).abs() < 1e-3, "uncapped compounding: {steps:?}");
        assert_eq!(g.notch(48.0, 1.0, skin), 48.0, "a pause");
        g.notch(48.0, 1.05, skin);
        assert_eq!(g.notch(-48.0, 1.1, skin), -48.0, "a turn back");
        g.wheel(48.0, 2.0, 0.0, 2000.0, skin);
        assert_eq!(g.target(), 952.0, "positive: the offset goes back");
        g.wheel(-5000.0, 2.0, 0.0, 2000.0, skin);
        assert_eq!(g.target(), 2000.0, "held at the end");
    }

    #[test]
    fn hold_brings_a_glide_inside_new_bounds() {
        let skin = GlideSkin::default();
        let mut g = Glide::rest(0.0);
        g.to(500.0, 0.0, skin);
        g.hold(0.0, 300.0, 0.1, skin);
        assert_eq!(g.target(), 300.0);
        assert!(!g.done(0.1), "still gliding, from where it was");
        g.hold(0.0, 10.0, 0.2, skin);
        assert_eq!((g.at(0.2), g.done(0.2)), (10.0, true), "standing past the end: at the end at once");
    }
}
