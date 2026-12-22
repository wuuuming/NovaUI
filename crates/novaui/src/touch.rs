//! Touch: one finger's gesture (`Touch`), and how `Ui` turns a contact's `Input::Touch*` into the
//! element states and app `Event`s a mouse raises, and into `Event::Scroll` for what it pans.
//!
//! | the finger | on | becomes |
//! |---|---|---|
//! | taps | a target | `Click` (twice in place: `DoubleClick`), as the left button's |
//! | taps | a `drag-events` element | `Press`, `DragEnd`: the left button pressed and let go on it |
//! | moves | a `drag-events` element (`touch-drag`) | `Press`, `DragStart`, `Drag`, `DragEnd` |
//! | moves | anything inside a `scroll-events` element | `Scroll`: held, panned, flung |
//! | stays | anything but an element it drags at once | `RightClick` |
//!
//! One finger at a time: the first down is followed until it lifts, others are ignored. A mouse
//! does nothing while a finger is down.

use crate::app::{Event, Scroll, Ui};
use crate::element::{El, Id, TouchDrag};

/// How far a finger moves, in dips, before its press is a scroll or a drag: the pad of a finger
/// rolls as it presses, further than a mouse slips (`input::DRAG_SLOP`).
pub(crate) const TOUCH_SLOP_DIP: f32 = 8.0;
/// How long a press on something inside a scroller waits before it shows pressed (s): a swipe
/// that begins on a row does not flash it.
const PRESS_DELAY: f64 = 0.080;
/// How long a finger held still is a secondary press (`Event::RightClick`), s.
const HOLD_SECS: f64 = 0.500;
/// Two taps on one element this close in time (s) and place (dips) are a double click.
const DOUBLE_TAP_SECS: f64 = 0.300;
const DOUBLE_TAP_DIP: f32 = 24.0;
/// A fling's speed is the finger's over this long before it lifted (s), across at least
/// `VELOCITY_SPAN`: a finger that rested first does not fling.
const VELOCITY_WINDOW: f64 = 0.090;
const VELOCITY_SPAN: f64 = 0.004;
/// A finger lifting slower than `FLING_MIN` (dips/s) leaves the scroll where it is; a fling is
/// no faster than `FLING_MAX` (a digitizer's stray sample).
const FLING_MIN: f32 = 60.0;
const FLING_MAX: f32 = 12_000.0;
/// The contact's last places kept for the fling's speed.
const SAMPLES: usize = 8;

/// A contact that is down and not yet a scroll, a drag or a hold.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Press {
    /// What a tap presses.
    target: Option<Id>,
    /// The target, when it hears drags.
    drag: Option<Id>,
    /// The `scroll-events` element around it.
    scroller: Option<Id>,
    /// Where it went down and where it is, physical px.
    from: (f32, f32),
    at: (f32, f32),
    down_at: f64,
    /// The element shown pressed.
    shown: Option<Id>,
    /// `drag` heard `Press` as the finger went down: its drag has begun.
    engaged: bool,
    /// Held still, it is a `RightClick`.
    holds: bool,
    /// It left the slop.
    moved: bool,
    /// It dismissed a popup, and does nothing else.
    dismissed: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Pressed(Press),
    /// Held still: `RightClick` was raised, and the lift does nothing more.
    Held,
    /// It stopped a scroll moving by itself (`Ui::scroll_moves`): a move pans it, a lift alone
    /// does nothing (the finger caught the list, it did not choose the row passing under it).
    Caught {
        scroller: Id,
        y: f32,
    },
    /// It pans `scroller`, last from `y` (physical px).
    Panning {
        scroller: Id,
        y: f32,
    },
    /// It drags `id`.
    Dragging {
        id: Id,
    },
}

/// The finger's gesture, on `Ui`.
#[derive(Debug, Default)]
pub(crate) struct Touch {
    /// The contact followed.
    pub(crate) active: Option<u64>,
    /// The last pointer input was a finger's (until a mouse moves, presses or wheels).
    pub(crate) last_was_touch: bool,
    phase: Phase,
    /// Where the contact moved to since the gesture last followed it (`Ui::follow_touch`).
    moved: Option<(f32, f32)>,
    /// Its last places (host time s, y dips): a ring, the next written at `head`.
    samples: [(f64, f32); SAMPLES],
    len: usize,
    head: usize,
    /// The last tap (its element, place and time): a second one there is a double click.
    last_tap: Option<(Id, f32, f32, f64)>,
    /// The scrolls moving by themselves, and until when (`Ui::scroll_moves`).
    moving: Vec<(Id, f64)>,
}

impl Touch {
    pub(crate) fn dragging(&self) -> bool {
        matches!(self.phase, Phase::Dragging { .. })
    }

    /// A gesture is under way.
    pub(crate) fn busy(&self) -> bool {
        self.active.is_some() || self.phase != Phase::Idle
    }

    fn sample(&mut self, at: f64, y: f32) {
        if self.len > 0 {
            let last = (self.head + SAMPLES - 1) % SAMPLES;
            // Two reports of one instant: the later stands.
            if (at - self.samples[last].0).abs() < 1e-6 {
                self.samples[last] = (at, y);
                return;
            }
            // The host's clock went back (anchored again): what came before says nothing now.
            if at < self.samples[last].0 {
                self.len = 0;
            }
        }
        self.samples[self.head] = (at, y);
        self.head = (self.head + 1) % SAMPLES;
        self.len = (self.len + 1).min(SAMPLES);
    }

    /// The finger's speed down the window as it lifted at `at` (dips/s): the least-squares line
    /// through its places over `VELOCITY_WINDOW`. 0 when it rested or barely moved.
    fn velocity(&self, at: f64) -> f32 {
        let mut pts = [(0.0f64, 0.0f64); SAMPLES];
        let mut n = 0;
        for k in 0..self.len {
            let (t, y) = self.samples[(self.head + SAMPLES - self.len + k) % SAMPLES];
            if t >= at - VELOCITY_WINDOW && t <= at + 1e-4 {
                pts[n] = (t, f64::from(y));
                n += 1;
            }
        }
        let pts = &pts[..n];
        if n < 2 || pts[n - 1].0 - pts[0].0 < VELOCITY_SPAN {
            return 0.0;
        }
        let mean_t = pts.iter().map(|p| p.0).sum::<f64>() / n as f64;
        let mean_y = pts.iter().map(|p| p.1).sum::<f64>() / n as f64;
        let (mut num, mut den) = (0.0, 0.0);
        for &(t, y) in pts {
            num += (t - mean_t) * (y - mean_y);
            den += (t - mean_t) * (t - mean_t);
        }
        let v = if den > 1e-9 { (num / den) as f32 } else { 0.0 };
        if !v.is_finite() || v.abs() < FLING_MIN {
            0.0
        } else {
            v.clamp(-FLING_MAX, FLING_MAX)
        }
    }

    /// When the gesture next needs a turn with no input: to show a waiting press, to become a hold.
    pub(crate) fn next_wake(&self) -> Option<f64> {
        let Phase::Pressed(p) = self.phase else { return None };
        if p.moved || p.dismissed {
            return None;
        }
        let shows = (p.shown.is_none() && p.target.is_some()).then_some(p.down_at + PRESS_DELAY);
        let holds = p.holds.then_some(p.down_at + HOLD_SECS);
        [shows, holds].into_iter().flatten().reduce(f64::min)
    }
}

impl Ui {
    /// The latest pointer input was a finger's: there is no hover to wait for, and a menu opens
    /// clear of the finger.
    pub fn is_touch(&self) -> bool {
        self.touch.last_was_touch
    }

    /// The contact being followed, if a finger is down (a host cancelling them all names it).
    pub fn active_touch(&self) -> Option<u64> {
        self.touch.active
    }

    /// `id` (a `scroll-events` element) scrolls by itself until `until` (a fling, a glide): a
    /// finger that lands on it before then stops it and presses nothing. Whoever moves its
    /// scroll says so when the motion begins (`widgets::scroll::Scroller` does).
    pub fn scroll_moves(&mut self, id: Id, until: f64) {
        let now = self.now;
        self.touch.moving.retain(|&(m, t)| m != id && t > now);
        if until > now {
            self.touch.moving.push((id, until));
        }
    }

    /// The developer's mouse as a finger (`NOVAUI_TOUCH_SIM=1`, debug builds): the left button
    /// is the contact. `None`: the input has no part in it.
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn sim_touch(&self, ev: crate::input::Input) -> Option<crate::input::Input> {
        use crate::input::{Input, MouseButton};
        const SIM: u64 = u64::MAX;
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("NOVAUI_TOUCH_SIM").is_some_and(|v| v == "1")) {
            return Some(ev);
        }
        let at = self.now;
        let down = self.touch.active == Some(SIM);
        Some(match ev {
            Input::Move(x, y) if down => Input::TouchMove { id: SIM, x: x as f32, y: y as f32, at },
            Input::Move(..) | Input::Leave => return None,
            Input::Down(x, y, MouseButton::Left) | Input::DoubleClick(x, y) => {
                Input::TouchDown { id: SIM, x: x as f32, y: y as f32, at }
            }
            Input::Up(x, y, MouseButton::Left) => Input::TouchUp { id: SIM, x: x as f32, y: y as f32, at },
            Input::CaptureLost if down => Input::TouchCancel { id: SIM },
            other => other,
        })
    }

    /// `Input::TouchMove`: its place is kept for the fling's speed, and the gesture follows it
    /// with the turn (`follow_touch`).
    pub(crate) fn touch_moved(&mut self, id: u64, x: f32, y: f32, at: f64) {
        if self.touch.active == Some(id) {
            self.touch.sample(at, y / self.scale());
            self.touch.moved = Some((x, y));
        }
    }

    /// The gesture follows the contact to where it last moved: once a turn, and before any
    /// other input (a digitizer reports several moves a frame; one is hit-tested and raised).
    pub(crate) fn follow_touch(&mut self) {
        if let Some((x, y)) = self.touch.moved.take() {
            self.touch_move(x, y);
        }
    }

    /// The pointer is nowhere: a finger hovers nothing.
    fn leave_hover(&mut self) {
        self.pointer = None;
        if !self.hovered.is_empty() {
            self.set_hover(-100000, -100000);
        }
    }

    /// `from` or its nearest ancestor that `is`.
    fn nearest(&self, from: Option<Id>, is: impl Fn(&El) -> bool) -> Option<Id> {
        let mut at = from;
        while let Some(id) = at {
            if self.tree.alive(id) && is(self.tree.el(id)) {
                return Some(id);
            }
            at = self.tree.parent(id);
        }
        None
    }

    pub(crate) fn touch_down(&mut self, id: u64, x: f32, y: f32, at: f64) {
        if self.touch.active.is_some() {
            return;
        }
        // What the mouse was doing ends as it does when its capture is lost.
        self.cancel_pointer();
        self.leave_hover();
        self.touch.active = Some(id);
        self.touch.last_was_touch = true;
        self.touch.moved = None;
        self.touch.len = 0;
        self.touch.sample(at, y / self.scale());
        let (ix, iy) = (x.round() as i32, y.round() as i32);
        #[cfg(any(debug_assertions, test))]
        crate::dev::Dev::pointed(self, ix, iy);
        let target = self.tree.hit(ix, iy, |e| e.is_target()).filter(|&t| !self.tree.el(t).disabled());
        let dismissed = self.press_outside(target, ix, iy);
        let scroller =
            self.nearest(target, |e| e.scroll_events()).or_else(|| self.tree.hit(ix, iy, |e| e.scroll_events()));
        if !dismissed {
            if let Some(s) = scroller {
                self.events.push(Event::Scroll { id: s, phase: Scroll::Hold });
                let now = self.now;
                if self.touch.moving.iter().any(|&(m, until)| m == s && until > now) {
                    self.touch.phase = Phase::Caught { scroller: s, y };
                    return;
                }
            }
        }
        let drag = target.filter(|&t| self.tree.el(t).drag_events());
        let how = drag.map(|d| self.tree.el(d).touch_drag());
        let mut press = Press {
            target,
            drag,
            scroller,
            from: (x, y),
            at: (x, y),
            down_at: at,
            shown: None,
            engaged: false,
            holds: false,
            moved: false,
            dismissed,
        };
        if !dismissed {
            // Its drag begins with the press, unless a move may yet be the scroller's.
            let engages = match how {
                Some(TouchDrag::Now) => true,
                Some(TouchDrag::X) => scroller.is_none(),
                Some(TouchDrag::None) | None => false,
            };
            if let Some(d) = drag.filter(|_| engages) {
                // Focus follows presses, as the mouse's (`Input::Down`).
                self.focus_by_press(self.edit_of(d));
                self.set_pressed(d, true);
                self.events.push(Event::Press { id: d, x: ix, y: iy });
                press.shown = Some(d);
                press.engaged = true;
            } else if scroller.is_none() {
                if let Some(t) = target {
                    self.set_pressed(t, true);
                    press.shown = Some(t);
                }
            }
        }
        press.holds = !press.engaged && how.is_none_or(|h| h == TouchDrag::None);
        self.touch.phase = Phase::Pressed(press);
    }

    fn touch_move(&mut self, x: f32, y: f32) {
        let scale = self.scale();
        let (ix, iy) = (x.round() as i32, y.round() as i32);
        match self.touch.phase {
            Phase::Pressed(mut p) => {
                p.at = (x, y);
                let (dx, dy) = (x - p.from.0, y - p.from.1);
                let slop = TOUCH_SLOP_DIP * scale;
                if dx.abs() <= slop && dy.abs() <= slop {
                    self.touch.phase = Phase::Pressed(p);
                    return;
                }
                p.moved = true;
                let (fx, fy) = (p.from.0.round() as i32, p.from.1.round() as i32);
                let along_x = |d: Id| self.tree.el(d).touch_drag() == TouchDrag::X && dx.abs() >= dy.abs();
                if let Some(d) = p.drag.filter(|_| p.engaged) {
                    self.events.push(Event::DragStart { id: d, x: fx, y: fy });
                    self.events.push(Event::Drag { id: d, x: ix, y: iy });
                    self.touch.phase = Phase::Dragging { id: d };
                } else if let Some(d) = p.drag.filter(|&d| !p.dismissed && along_x(d)) {
                    // Along its axis inside a scroller: its drag, begun where the finger went down.
                    if let Some(s) = p.shown.take() {
                        self.set_pressed(s, false);
                    }
                    self.focus_by_press(self.edit_of(d));
                    self.set_pressed(d, true);
                    self.events.push(Event::Press { id: d, x: fx, y: fy });
                    self.events.push(Event::DragStart { id: d, x: fx, y: fy });
                    self.events.push(Event::Drag { id: d, x: ix, y: iy });
                    self.touch.phase = Phase::Dragging { id: d };
                } else if let Some(s) = p.scroller.filter(|_| !p.dismissed) {
                    if let Some(s) = p.shown.take() {
                        self.set_pressed(s, false);
                    }
                    // Panned from the slop's edge, not from where the finger went down: the
                    // content does not jump by the slop as the pan begins.
                    let from = if dy.abs() > slop { p.from.1 + dy.signum() * slop } else { y };
                    self.pan(s, from, y);
                } else {
                    // A plain target: pressed while the finger is on it.
                    if let Some(t) = p.target {
                        let inside = self.tree.rect(t).contains(ix, iy);
                        if !inside {
                            if let Some(s) = p.shown.take() {
                                self.set_pressed(s, false);
                            }
                        } else if p.shown.is_none() && !p.dismissed {
                            self.set_pressed(t, true);
                            p.shown = Some(t);
                        }
                    }
                    self.touch.phase = Phase::Pressed(p);
                }
            }
            Phase::Caught { scroller, y: from } | Phase::Panning { scroller, y: from } => {
                if y != from {
                    self.pan(scroller, from, y);
                }
            }
            Phase::Dragging { id } => self.events.push(Event::Drag { id, x: ix, y: iy }),
            Phase::Held | Phase::Idle => {}
        }
    }

    /// The finger pans `scroller` from `from` to `y` (physical px).
    fn pan(&mut self, scroller: Id, from: f32, y: f32) {
        let dy = (y - from) / self.scale();
        if dy != 0.0 {
            self.events.push(Event::Scroll { id: scroller, phase: Scroll::Pan(dy) });
        }
        self.touch.phase = Phase::Panning { scroller, y };
    }

    pub(crate) fn touch_up(&mut self, id: u64, x: f32, y: f32, at: f64) {
        if self.touch.active != Some(id) {
            return;
        }
        self.touch.sample(at, y / self.scale());
        let (ix, iy) = (x.round() as i32, y.round() as i32);
        self.touch.active = None;
        match std::mem::take(&mut self.touch.phase) {
            Phase::Pressed(p) => {
                if let Some(s) = p.shown {
                    self.set_pressed(s, false);
                }
                if let Some(d) = p.drag.filter(|_| p.engaged) {
                    self.events.push(Event::DragEnd { id: d, x: ix, y: iy });
                } else if !p.dismissed && !std::mem::take(&mut self.dismissing) {
                    self.tap(p, x, y, at);
                }
            }
            Phase::Dragging { id } => {
                self.set_pressed(id, false);
                self.events.push(Event::DragEnd { id, x: ix, y: iy });
            }
            Phase::Panning { scroller, .. } => {
                let v = self.touch.velocity(at);
                self.events.push(Event::Scroll { id: scroller, phase: Scroll::Fling(v) });
            }
            Phase::Caught { .. } | Phase::Held | Phase::Idle => {}
        }
        self.leave_hover();
    }

    /// The finger lifted where it went down: the left button pressed and let go there.
    fn tap(&mut self, p: Press, x: f32, y: f32, at: f64) {
        let (ix, iy) = (x.round() as i32, y.round() as i32);
        let on = |ui: &Ui, id: Id| ui.tree.alive(id) && ui.tree.rect(id).contains(ix, iy);
        // Focus follows presses, as the mouse's (`Input::Down`).
        let edit = p.target.and_then(|t| self.edit_of(t));
        let gained = edit != self.focus;
        self.focus_by_press(edit);
        if let Some(d) = p.drag.filter(|&d| on(self, d)) {
            self.events.push(Event::Press { id: d, x: ix, y: iy });
            self.events.push(Event::DragEnd { id: d, x: ix, y: iy });
            return;
        }
        let Some(t) = p.target.filter(|&t| on(self, t)) else { return };
        let field = edit.filter(|&f| f == t);
        if let Some(f) = field.filter(|&f| !(gained && self.selects_on_focus(f))) {
            self.press_caret(f, ix, false);
        }
        let action = self.tree.el(t).action().cloned();
        self.events.push(Event::Click { id: t, action: action.clone() });
        let near = DOUBLE_TAP_DIP * self.scale();
        let twice = self.touch.last_tap.is_some_and(|(last, lx, ly, last_at)| {
            last == t && at - last_at <= DOUBLE_TAP_SECS && (x - lx).abs() <= near && (y - ly).abs() <= near
        });
        if twice {
            self.touch.last_tap = None;
            if let Some(f) = field {
                self.select_word(f, ix);
            }
            self.events.push(Event::DoubleClick { id: t, action });
        } else {
            self.touch.last_tap = Some((t, x, y, at));
        }
    }

    /// The contact is called off (the system took it, the window lost the focus, Esc): what it
    /// pressed is let go, its drag is cancelled, a pan ends where it stands.
    pub(crate) fn cancel_touch(&mut self) {
        self.touch.active = None;
        self.touch.moved = None;
        match std::mem::take(&mut self.touch.phase) {
            Phase::Pressed(p) => {
                if let Some(s) = p.shown {
                    self.set_pressed(s, false);
                }
                if let Some(d) = p.drag.filter(|_| p.engaged) {
                    self.events.push(Event::DragCancel { id: d });
                }
            }
            Phase::Dragging { id } => {
                self.set_pressed(id, false);
                self.events.push(Event::DragCancel { id });
            }
            Phase::Panning { scroller, .. } => {
                self.events.push(Event::Scroll { id: scroller, phase: Scroll::Fling(0.0) });
            }
            Phase::Caught { .. } | Phase::Held | Phase::Idle => {}
        }
        self.leave_hover();
    }

    /// The gesture's part of a turn: it follows the finger, and time alone moves it on (a
    /// waiting press shows, a still finger becomes a secondary press).
    pub(crate) fn serve_touch(&mut self, now: f64) {
        self.forget_removed();
        self.follow_touch();
        let Phase::Pressed(mut p) = self.touch.phase else { return };
        if p.moved || p.dismissed {
            return;
        }
        if p.holds && now >= p.down_at + HOLD_SECS {
            if let Some(s) = p.shown {
                self.set_pressed(s, false);
            }
            let (ix, iy) = (p.at.0.round() as i32, p.at.1.round() as i32);
            if let Some(t) = self.tree.hit(ix, iy, |e| e.takes_pointer()) {
                self.events.push(Event::RightClick { id: t, x: ix, y: iy });
            }
            self.touch.phase = Phase::Held;
        } else if p.shown.is_none() && now >= p.down_at + PRESS_DELAY {
            if let Some(t) = p.target {
                self.set_pressed(t, true);
                p.shown = Some(t);
                self.touch.phase = Phase::Pressed(p);
            }
        }
    }

    /// The gesture's part of `forget_removed`: an element it named is gone. A drag on it is
    /// cancelled; the rest goes silently.
    pub(crate) fn forget_touched(&mut self) {
        let tree = &self.tree;
        let gone = |id: Id| !tree.alive(id);
        self.touch.moving.retain(|&(id, _)| !gone(id));
        match &mut self.touch.phase {
            Phase::Dragging { id } if gone(*id) => {
                let id = *id;
                self.touch.active = None;
                self.touch.phase = Phase::Idle;
                self.events.push(Event::DragCancel { id });
            }
            Phase::Panning { scroller, .. } | Phase::Caught { scroller, .. } if gone(*scroller) => {
                self.touch.active = None;
                self.touch.phase = Phase::Idle;
            }
            Phase::Pressed(p) => {
                if let Some(d) = p.drag.filter(|&d| gone(d)) {
                    if p.engaged {
                        self.events.push(Event::DragCancel { id: d });
                        p.engaged = false;
                    }
                }
                if p.target.is_some_and(gone) {
                    p.target = None;
                    p.holds = false;
                }
                for id in [&mut p.drag, &mut p.scroller, &mut p.shown] {
                    if id.is_some_and(gone) {
                        *id = None;
                    }
                }
            }
            _ => {}
        }
    }
}
