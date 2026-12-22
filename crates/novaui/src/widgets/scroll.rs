//! What scrolls: a `Scroller` (the offset's motion, and what a wheel, a finger and a rail do to
//! it) and its `Scrollbar` (the rail's mechanics). The app supplies the rail's elements and its
//! skin, says how far the content reaches, and puts it at the offset.
use crate::anim::{Ease, Glide, GlideSkin};
use crate::{Event, Id, Len, Position, Scroll, Ui};

#[derive(Clone, Copy, Debug, Default)]
pub struct Range {
    pub viewport: f32,
    pub content: f32,
    pub offset: f32,
}
impl Range {
    pub fn reach(self) -> f32 {
        (self.content - self.viewport).max(0.0)
    }
    /// It scrolls at all: its reach is more than half a dip.
    fn scrolls(self) -> bool {
        self.reach() > 0.5
    }
    /// An offset kept within its reach.
    fn clamp(self, offset: f32) -> f32 {
        offset.clamp(0.0, self.reach())
    }
    pub fn thumb(self, minimum: f32) -> (f32, f32) {
        let height = self.viewport.max(0.0);
        if height == 0.0 || !self.scrolls() {
            return (0.0, height);
        }
        let length = (height * height / self.content).clamp(minimum.min(height).max(0.0), height);
        let top = (height - length) * (self.offset / self.reach()).clamp(0.0, 1.0);
        (top, length)
    }
}
#[derive(Clone, Copy)]
pub struct Skin {
    pub thin: f32,
    pub width: f32,
    pub thumb_width: f32,
    pub minimum: f32,
    pub enter_delay: f64,
    pub leave_delay: f64,
    pub duration: f64,
    pub ease: Ease,
}
#[derive(Clone, Copy)]
pub struct Parts {
    pub root: Id,
    pub track: Id,
    pub thumb: Id,
}
/// How long a press on the track is held before the offset runs toward the pointer (s); let go
/// sooner, it pages.
pub const HOLD_DELAY: f64 = 0.25;
/// A held track's run: it starts at this many viewports a second and gathers speed by e every
/// `1 / HOLD_GATHER` s, so a long list is crossed in a few seconds and a near place is not
/// overshot.
const HOLD_SPEED: f64 = 2.5;
const HOLD_GATHER: f64 = 1.8;

/// A held track's run toward the pointer: since when it gathers speed, up to when it has been
/// stepped, which way.
#[derive(Clone, Copy)]
struct Run {
    at: f64,
    last: f64,
    way: f32,
}

#[derive(Clone, Copy)]
enum Press {
    /// The thumb, held at this part of its length.
    Thumb { grab: f32, moved: bool },
    /// The track at `y`, since `at`, before `HOLD_DELAY`.
    TrackWait { y: f32, at: f64, way: f32 },
    /// The track at `y`, held past `HOLD_DELAY`, running toward it.
    TrackHold { y: f32, run: Option<Run> },
}

#[derive(Clone, Copy, Default)]
enum Expand {
    #[default]
    Thin,
    Entering(f64),
    Wide,
    Leaving(f64),
}

#[derive(Default)]
pub struct Scrollbar {
    range: Range,
    minimum: f32,
    press: Option<Press>,
    expand: Expand,
    /// How far it is expanded, 0 to 1.
    pose: crate::anim::Tween,
}
impl Scrollbar {
    pub fn offset(&self) -> f32 {
        self.range.offset
    }
    pub fn grabbed(&self) -> bool {
        matches!(self.press, Some(Press::Thumb { .. }))
    }
    /// A press on the track has been held past `HOLD_DELAY`: the offset runs toward it.
    pub fn holding(&self) -> bool {
        matches!(self.press, Some(Press::TrackHold { .. }))
    }
    pub fn cancel(&mut self) {
        self.press = None;
    }
    /// A press at `y` (dips from the rail's top) at `now`: on the thumb, or on the track.
    pub fn press(&mut self, y: f32, now: f64) {
        let (top, length) = self.range.thumb(self.minimum);
        self.press = if y >= top && y <= top + length && length > 0.0 {
            Some(Press::Thumb { grab: (y - top) / length, moved: false })
        } else {
            Some(Press::TrackWait { y, at: now, way: if y < top { -1.0 } else { 1.0 } })
        };
    }
    fn dragged_to(&self, y: f32) -> Option<f32> {
        let Press::Thumb { grab, .. } = self.press? else { return None };
        let (_, length) = self.range.thumb(self.minimum);
        let travel = self.range.viewport - length;
        (travel > 0.0).then(|| self.range.clamp((y - grab * length) / travel * self.range.reach()))
    }
    /// The offset that centres the thumb under `y` on the track.
    fn track_target(&self, y: f32) -> f32 {
        let (_, length) = self.range.thumb(self.minimum);
        let travel = self.range.viewport - length;
        if travel <= 0.0 {
            return 0.0;
        }
        self.range.clamp((y - length * 0.5) / travel * self.range.reach())
    }
    pub fn drag(&mut self, y: f32) -> Option<f32> {
        match &mut self.press {
            Some(Press::Thumb { moved, .. }) => {
                *moved = true;
                let offset = self.dragged_to(y);
                if let Some(offset) = offset {
                    self.range.offset = offset;
                }
                offset
            }
            Some(Press::TrackWait { y: py, .. } | Press::TrackHold { y: py, .. }) => {
                *py = y;
                None
            }
            None => None,
        }
    }
    /// A press held on the track past `HOLD_DELAY`: the offset runs toward where the thumb
    /// would sit under the pointer, faster the longer it runs, and stops there. Where it is at
    /// `now`, when that moved it.
    pub fn hold_step(&mut self, now: f64) -> Option<f32> {
        let (y, began, run) = match self.press {
            Some(Press::TrackWait { y, at, .. }) => {
                if now < at + HOLD_DELAY {
                    return None;
                }
                self.press = Some(Press::TrackHold { y, run: None });
                (y, at + HOLD_DELAY, None)
            }
            Some(Press::TrackHold { y, run }) => (y, now, run),
            _ => return None,
        };
        let target = self.track_target(y);
        let left = target - self.range.offset;
        if left.abs() <= 0.5 {
            self.press = Some(Press::TrackHold { y, run: None });
            return (left != 0.0).then(|| {
                self.range.offset = target;
                target
            });
        }
        // A run goes one way: a pointer moved to the thumb's other side, or on after the thumb
        // reached it, begins another, from rest.
        let r = match run {
            Some(r) if r.way == left.signum() => r,
            _ => Run { at: began, last: began, way: left.signum() },
        };
        // The way gone since the last step: the speed's integral over that time, so the offset
        // is the same however often it is stepped.
        let first = HOLD_SPEED * f64::from(self.range.viewport.max(48.0));
        let gathered = |t: f64| (HOLD_GATHER * (t - r.at).max(0.0)).exp();
        let gone = first / HOLD_GATHER * (gathered(now) - gathered(r.last));
        self.press = Some(Press::TrackHold { y, run: Some(Run { last: now, ..r }) });
        let next = self.range.offset + r.way * gone.min(f64::from(left.abs())) as f32;
        if next == self.range.offset {
            return None;
        }
        self.range.offset = next;
        Some(next)
    }
    pub fn release(&mut self, y: f32) -> Option<f32> {
        let result = match self.press {
            Some(Press::Thumb { .. }) => self.dragged_to(y),
            Some(Press::TrackWait { way, .. }) => Some(self.range.clamp(self.range.offset + way * self.range.viewport)),
            _ => None,
        };
        if let Some(offset) = result {
            self.range.offset = offset;
        }
        self.cancel();
        result
    }
    /// When a press on the track next moves the offset: once it has been held long enough,
    /// then every frame until the thumb is under the pointer.
    fn hold_wake(&self, now: f64) -> Option<f64> {
        match self.press {
            Some(Press::TrackWait { at, .. }) => Some(at + HOLD_DELAY),
            Some(Press::TrackHold { y, .. }) => ((self.track_target(y) - self.range.offset).abs() > 0.5).then_some(now),
            _ => None,
        }
    }
    fn pose(&mut self, now: f64, hovered: bool, touch_press: bool, skin: Skin) -> (f32, Option<f64>) {
        let mut wake = None;
        let thumb_moved = matches!(self.press, Some(Press::Thumb { moved: true, .. }));
        if thumb_moved || self.holding() || touch_press {
            self.expand = Expand::Wide;
        } else if hovered {
            self.expand = match self.expand {
                Expand::Thin | Expand::Leaving(_) => {
                    let deadline = now + skin.enter_delay;
                    if now >= deadline {
                        Expand::Wide
                    } else {
                        wake = Some(deadline);
                        Expand::Entering(deadline)
                    }
                }
                Expand::Entering(deadline) => {
                    if now >= deadline {
                        Expand::Wide
                    } else {
                        wake = Some(deadline);
                        Expand::Entering(deadline)
                    }
                }
                Expand::Wide => Expand::Wide,
            };
        } else {
            self.expand = match self.expand {
                Expand::Wide | Expand::Entering(_) => {
                    let deadline = now + skin.leave_delay;
                    if now >= deadline {
                        Expand::Thin
                    } else {
                        wake = Some(deadline);
                        Expand::Leaving(deadline)
                    }
                }
                Expand::Leaving(deadline) => {
                    if now >= deadline {
                        Expand::Thin
                    } else {
                        wake = Some(deadline);
                        Expand::Leaving(deadline)
                    }
                }
                Expand::Thin => Expand::Thin,
            };
        }
        let target = if matches!(self.expand, Expand::Wide | Expand::Leaving(_)) { 1.0 } else { 0.0 };
        self.pose.retarget(target, now, skin.duration, skin.ease);
        if !self.pose.done(now) {
            wake = Some(now);
        }
        let hold = self.hold_wake(now);
        let wake = [wake, hold].into_iter().flatten().reduce(f64::min);
        (self.pose.at(now), wake)
    }
    /// Geometry is in DIPs. The root's placement and the brushes are owned by the DSL skin.
    ///
    /// Returns when it must be synced again, which its owner arranges with its own handles: a
    /// time at or before `ui.now` means every frame (it is moving: a ticker), a later one a hover
    /// delay (a timer); `None` at rest.
    #[must_use]
    pub fn sync(
        &mut self,
        ui: &mut Ui,
        parts: Parts,
        range: Range,
        skin: Skin,
        active: bool,
        opacity: f32,
    ) -> Option<f64> {
        self.range = range;
        self.minimum = skin.minimum;
        let shown = active && range.scrolls() && range.viewport > 0.0;
        ui.tree.set_visible(parts.root, shown);
        if !shown {
            *self = Self::default();
            return None;
        }
        let hovered = ui.tree.el(parts.root).hovered();
        let touch_press = ui.is_touch() && self.press.is_some();
        let (pose, wake) = self.pose(ui.now, hovered, touch_press, skin);
        ui.tree.set_opacity(parts.root, opacity);
        let gutter = skin.thin + (skin.width - skin.thin) * pose;
        let width = skin.thin + (skin.thumb_width - skin.thin) * pose;
        let (top, length) = range.thumb(skin.minimum);
        // Stable layout boxes inherit the skin root's size. Range/hover/drag only change the
        // painted plates, never invalidate the surrounding flex tree after its layout barrier.
        // The root owns hit testing; press/drag above use the same DIP range as these plates.
        for id in [parts.track, parts.thumb] {
            ui.tree.set_layout(id, |l| {
                l.position = Position::Absolute;
                l.width = Len::Pct(100.0);
                l.height = Len::Pct(100.0);
                l.inset = [Len::Px(0.0), Len::Auto, Len::Auto, Len::Px(0.0)];
            });
        }
        ui.tree.set_visual(parts.track, |v| {
            v.radius = gutter * 0.5;
            v.plate = Some([skin.width - gutter, 0.0, gutter, range.viewport]);
        });
        ui.tree.set_opacity(parts.track, pose);
        ui.tree.set_visual(parts.thumb, |v| {
            v.radius = width * 0.5;
            v.plate = Some([skin.width - (gutter + width) * 0.5, top, width, length]);
        });
        wake
    }
}

/// `ev` is one a scroller of `host` (the `wheel-events`, `scroll-events` element) and `rail` (the
/// rail's root, `drag-events`) answers: a wheel over either, a finger on `host`, a press or drag
/// on `rail`. An owner asks before it measures how far its content reaches.
pub fn concerns(ev: &Event, host: Id, rail: Option<Id>) -> bool {
    let on_rail = |id: Id| Some(id) == rail;
    match *ev {
        Event::Wheel { id, .. } => id == host || on_rail(id),
        Event::Scroll { id, .. } => id == host,
        Event::Press { id, .. } | Event::Drag { id, .. } | Event::DragEnd { id, .. } | Event::DragCancel { id } => {
            on_rail(id)
        }
        _ => false,
    }
}

/// What scrolls one thing: where its offset is and is heading (`Glide`), its rail when it has one
/// (`Scrollbar`), and what a wheel, a finger and the rail do to them. Its owner says how far the
/// offset reaches, `lo` to `hi` in dips, with each call that needs it (content changes under a
/// scroll), puts the content at `at(now)`, and asks for frames while it is not `done`.
#[derive(Default)]
pub struct Scroller {
    glide: Glide,
    rail: Scrollbar,
    /// How it glides: `GlideSkin::STANDARD` unless the owner gives its own.
    pub skin: GlideSkin,
}

impl Scroller {
    /// Where the offset is at `now`.
    pub fn at(&self, now: f64) -> f32 {
        self.glide.at(now)
    }

    /// Where it is heading (where it stands once `done`).
    pub fn target(&self) -> f32 {
        self.glide.target()
    }

    /// It has arrived: no frame is needed for it.
    pub fn done(&self, now: f64) -> bool {
        self.glide.done(now)
    }

    /// Seconds left until it arrives.
    pub fn left(&self, now: f64) -> f64 {
        self.glide.left(now)
    }

    /// A hand has it through the rail: the thumb is held, or the track is.
    pub fn held(&self) -> bool {
        self.rail.grabbed() || self.rail.holding()
    }

    /// Stands at `v` at once: a new content or a resize is not a scroll.
    pub fn jump(&mut self, v: f32) {
        self.glide.jump(v);
    }

    /// Glides to `to` (a reveal, a goal that moved). `host` is the element that hears its
    /// `scroll-events`: a finger landing on it meanwhile stops the glide.
    pub fn to(&mut self, ui: &mut Ui, host: Id, to: f32) {
        let turns = (to - self.glide.target()).abs() > 0.5;
        self.glide.to(to, ui.now, self.skin);
        if turns {
            self.moves(ui, host);
        }
    }

    /// The hand on the rail lets go without a drop (its content went: another song's lyrics).
    pub fn let_go(&mut self) {
        self.rail.cancel();
    }

    /// The hand on the rail moves the offset on at `now`: a thumb held keeps the content where
    /// it is on the rail while the reach moves under it, a track held runs it toward the
    /// pointer. True while a hand has the rail. `sync_rail` does this; an owner that places its
    /// content before it syncs its rail asks first.
    pub fn rail_step(&mut self, now: f64, (lo, hi): (f32, f32)) -> bool {
        let hi = hi.max(lo);
        if let Some(offset) = self.rail.hold_step(now) {
            self.glide.jump((lo + offset).clamp(lo, hi));
        } else if self.rail.grabbed() {
            self.glide.jump((lo + self.rail.offset()).clamp(lo, hi));
        }
        self.held()
    }

    /// Kept between `lo` and `hi` after the content changed under it (`Glide::hold`).
    pub fn keep(&mut self, lo: f32, hi: f32, now: f64) {
        self.glide.hold(lo, hi, now, self.skin);
    }

    fn moves(&self, ui: &mut Ui, host: Id) {
        ui.scroll_moves(host, self.glide.fast_until(ui.now));
    }

    /// What `ev` does to it (`concerns`). False when the event is not its.
    pub fn event(&mut self, ui: &mut Ui, host: Id, rail: Option<Id>, (lo, hi): (f32, f32), ev: &Event) -> bool {
        let now = ui.now;
        let hi = hi.max(lo);
        if !concerns(ev, host, rail) {
            return false;
        }
        // The rail's own measure: dips from its top.
        let along = |ui: &Ui, id: Id, y: i32| (y - ui.tree.rect(id).y) as f32 / ui.scale();
        match *ev {
            Event::Wheel { dy, .. } => {
                self.glide.wheel(dy, now, lo, hi, self.skin);
                self.moves(ui, host);
            }
            Event::Scroll { phase, .. } => match phase {
                Scroll::Hold => {
                    self.glide.stop(now);
                    ui.scroll_moves(host, now);
                }
                Scroll::Pan(dy) => self.glide.pan(dy, now, lo, hi),
                Scroll::Fling(v) => {
                    self.glide.fling(v, now, lo, hi);
                    self.moves(ui, host);
                }
            },
            Event::Press { id, y, .. } => {
                self.glide.stop(now);
                self.rail.press(along(ui, id, y), now);
            }
            // The thumb carries the content with it.
            Event::Drag { id, y, .. } => {
                if let Some(offset) = self.rail.drag(along(ui, id, y)) {
                    self.glide.jump(lo + offset);
                }
            }
            Event::DragEnd { id, y, .. } => {
                let thumb = self.rail.grabbed();
                match self.rail.release(along(ui, id, y)) {
                    Some(offset) if thumb => self.glide.jump(lo + offset),
                    // A press on the track let go: a page, glided to as a wheel notch is.
                    Some(offset) => self.to(ui, host, lo + offset),
                    None => {}
                }
            }
            Event::DragCancel { .. } => self.rail.cancel(),
            _ => {}
        }
        true
    }

    /// The rail shows where the offset is in a viewport `viewport` dips tall (`Scrollbar::sync`:
    /// what it returns, and the rest of what it takes), and a press held on its track moves the
    /// offset on.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn sync_rail(
        &mut self,
        ui: &mut Ui,
        parts: Parts,
        viewport: f32,
        (lo, hi): (f32, f32),
        skin: Skin,
        active: bool,
        opacity: f32,
    ) -> Option<f64> {
        let hi = hi.max(lo);
        self.rail_step(ui.now, (lo, hi));
        let range = Range { viewport, content: viewport + hi - lo, offset: self.glide.at(ui.now) - lo };
        self.rail.sync(ui, parts, range, skin, active, opacity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn skin() -> Skin {
        Skin {
            thin: 2.0,
            width: 12.0,
            thumb_width: 6.0,
            minimum: 24.0,
            enter_delay: 0.4,
            leave_delay: 2.0,
            duration: 0.167,
            ease: Ease::Bezier(0.0, 0.0, 0.0, 1.0),
        }
    }
    #[test]
    fn geometry_drag_page_cancel_and_dwell() {
        let mut bar = Scrollbar {
            range: Range { viewport: 200.0, content: 1000.0, offset: 400.0 },
            minimum: 24.0,
            ..Default::default()
        };
        assert_eq!(bar.range.thumb(24.0), (80.0, 40.0));
        bar.press(90.0, 0.0);
        assert_eq!(bar.drag(110.0), Some(500.0));
        assert_eq!(bar.release(999.0), Some(800.0));
        bar.range.offset = 400.0;
        bar.press(10.0, 0.0);
        assert_eq!(bar.release(10.0), Some(200.0));
        bar.range.offset = 400.0;
        bar.press(190.0, 0.0);
        assert_eq!(bar.release(190.0), Some(600.0));
        bar.range.offset = 400.0;
        bar.press(90.0, 0.0);
        bar.cancel();
        assert_eq!(bar.release(100.0), None);
        assert_eq!(Range { viewport: 10.0, content: 1000.0, offset: 20.0 }.thumb(24.0), (0.0, 10.0));
        assert_eq!(bar.pose(1.0, true, false, skin()).0, 0.0);
        assert_eq!(bar.pose(1.39, true, false, skin()).0, 0.0);
        bar.pose(1.4, true, false, skin());
        assert!((bar.pose(1.6, true, false, skin()).0 - 1.0).abs() < 0.001);
        bar.pose(2.0, false, false, skin());
        assert_eq!(bar.pose(3.99, false, false, skin()).0, 1.0);
        bar.pose(4.0, false, false, skin());
        assert!(bar.pose(4.2, false, false, skin()).0.abs() < 0.001);
    }
}
