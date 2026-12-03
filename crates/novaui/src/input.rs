//! Input: raw host input (`Input`), the pointer gesture (`Pointer`), and how `Ui` turns them into
//! element states and app `Event`s.

use crate::app::{Event, Ui};
use crate::element::Id;
use crate::style::*;

/// How far a held pointer moves, in physical px, before a press becomes a drag (an element's, or
/// the title bar's window move).
pub(crate) const DRAG_SLOP: i32 = 4;

/// Touch slop in DIPs: accommodates finger-pad roll during a tap before starting a scroll or drag.
pub(crate) const TOUCH_SLOP_DIP: f32 = 8.0;
/// Delay (s) before lighting `State::Pressed` on a target inside a scrollable container so fast
/// swipes never flash child rows.
const TOUCH_PRESS_DELAY: f64 = 0.080;
/// Stationary hold duration (s) before firing `Event::RightClick`.
const LONG_PRESS_SECS: f64 = 0.500;
/// Maximum interval (s) and distance (DIPs) between two taps to form a `DoubleClick`.
const DOUBLE_TAP_SECS: f64 = 0.300;
const DOUBLE_TAP_SLOP_DIP: f32 = 24.0;
/// Lookback window (s) before `TouchUp` for least-squares fling velocity; a pause longer than
/// this yields zero velocity.
const VELOCITY_HORIZON: f64 = 0.090;

/// Key codes by name (`Input::Key`, `Event::Key`). The values are Windows' virtual-key numbers:
/// the one vocabulary every host translates its own keys into (Linux's keysyms in
/// `platform::linux`), so an app matches on these names, never on a number.
pub mod key {
    pub const BACKSPACE: u32 = 0x08;
    pub const TAB: u32 = 0x09;
    pub const ENTER: u32 = 0x0D;
    pub const SHIFT: u32 = 0x10;
    pub const CONTROL: u32 = 0x11;
    pub const ALT: u32 = 0x12;
    pub const ESCAPE: u32 = 0x1B;
    pub const SPACE: u32 = 0x20;
    pub const PAGE_UP: u32 = 0x21;
    pub const PAGE_DOWN: u32 = 0x22;
    pub const END: u32 = 0x23;
    pub const HOME: u32 = 0x24;
    pub const LEFT: u32 = 0x25;
    pub const UP: u32 = 0x26;
    pub const RIGHT: u32 = 0x27;
    pub const DOWN: u32 = 0x28;
    pub const DELETE: u32 = 0x2E;
    /// The mouse's back button, and a keyboard's Back key.
    pub const BROWSER_BACK: u32 = 0xA6;

    /// A letter's key (`'a'` and `'A'` are one key).
    pub const fn letter(c: char) -> u32 {
        c.to_ascii_uppercase() as u32
    }

    /// A digit's key on the main block (`0..=9`).
    pub const fn digit(n: u32) -> u32 {
        0x30 + n
    }

    /// Function key F`n` (`1..=12`).
    pub const fn function(n: u32) -> u32 {
        0x6F + n
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// A mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Raw input from the host, in physical client pixels.
#[derive(Clone, Debug)]
pub enum Input {
    Move(i32, i32),
    Leave,
    Down(i32, i32, MouseButton),
    Up(i32, i32, MouseButton),
    DoubleClick(i32, i32),
    Wheel(i32, i32, f32),
    Key(u32, Mods),
    Char(char),
    Files(Vec<std::path::PathBuf>),
    Focus(bool),
    /// Pointer ownership changed externally, without implying keyboard/window focus changed.
    CaptureLost,
    /// The IME's composition string and its cursor (chars); empty = composition ended.
    Preedit(String, usize),
    /// Committed IME text.
    Commit(String),
    /// The modifier keys held as the pointer goes down: a host sends it before every `Down`
    /// (`Ui::press_mods`; Shift+press extends a text selection, a list reads Shift / Ctrl).
    Mods(Mods),
    /// Raw touch contact down in subpixel physical client pixels and host clock seconds.
    TouchDown {
        id: u64,
        x: f32,
        y: f32,
        at: f64,
    },
    /// Raw touch contact move in subpixel physical client pixels and host clock seconds.
    TouchMove {
        id: u64,
        x: f32,
        y: f32,
        at: f64,
    },
    /// Raw touch contact lift in subpixel physical client pixels and host clock seconds.
    TouchUp {
        id: u64,
        x: f32,
        y: f32,
        at: f64,
    },
    /// Touch contact cancelled by the OS or compositor.
    TouchCancel {
        id: u64,
    },
}

/// What the left button is doing. One gesture at a time; the transitions are in `Ui::input`,
/// `Ui::cancel_drag` and `Ui::forget_removed`:
///
/// | from | left Down | Move | left Up | right Down | cancel¹ | element removed |
/// |---|---|---|---|---|---|---|
/// | Idle | Pressed, or Selecting² | – | – | RightClick | – | – |
/// | Pressed | Pressed (again) | Dragging past the slop³ | Click (DragEnd³), Idle | RightClick | DragCancel³, Idle | DragCancel, Idle |
/// | Dragging | – | Drag | DragEnd, Idle | DragCancel, Idle | DragCancel, Idle | DragCancel, Idle |
/// | Selecting | – | the selection follows | Click, Idle | RightClick | Idle | Idle |
///
/// ¹ capture lost, window focus lost, Esc while dragging, `cancel_drag`. ² a press into a text
/// field's text. ³ only for `drag-events` elements.
///
/// The middle button is not a state here: it chords with the left one (a carry can be
/// autoscrolled), so it is a flag beside it, raising `MiddleDown` / `MiddleMove` / `MiddleUp`.
/// What it does (autoscroll) is the app's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pointer {
    #[default]
    Idle,
    /// The left button went down on `id` at (x, y).
    Pressed { id: Id, x: i32, y: i32 },
    /// A `drag-events` element is being dragged.
    Dragging { id: Id },
    /// The left button went down in a text field's text: moves select.
    Selecting { field: Id },
}

impl Pointer {
    /// The element holding the left button.
    pub fn captured(&self) -> Option<Id> {
        match *self {
            Pointer::Pressed { id, .. } | Pointer::Dragging { id } => Some(id),
            Pointer::Selecting { field } => Some(field),
            Pointer::Idle => None,
        }
    }
}

/// Single-primary touch gesture phase (`Touch`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum TouchPhase {
    #[default]
    Idle,
    Pending {
        target: Option<Id>,
        drag_target: Option<Id>,
        scroller: Option<Id>,
        x0: f32,
        y0: f32,
        x: f32,
        y: f32,
        down_at: f64,
        pressed_id: Option<Id>,
        drag_engaged: bool,
        can_long_press: bool,
        slop_broken: bool,
        dismissed_popup: bool,
    },
    /// Stationary 500 ms hold fired `Event::RightClick`; `TouchUp` swallows `Click`.
    LongPressed,
    /// Finger caught a fast-moving scroll (`Ui::catch_scroll`); lift without move does not click.
    CaughtScroll { scroller: Id, last_y: f32 },
    /// 1:1 touch pan on `scroller`.
    Scrolling { scroller: Id, last_y: f32 },
    /// Direct drag on `drag-events` element `id`.
    Dragging { id: Id },
}

/// Zero-allocation single-primary touch recognizer and 8-sample velocity ring on `Ui`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Touch {
    /// Primary contact ID currently held (`None` when no finger is down).
    pub(crate) active: Option<u64>,
    /// True from `TouchDown` until the next mouse move/button/wheel input.
    pub(crate) last_was_touch: bool,
    pub(crate) phase: TouchPhase,
    samples: [(f64, f32); 8],
    sample_len: u8,
    sample_head: u8,
    last_tap: Option<(Id, f32, f32, f64)>,
}

impl Touch {
    fn reset_samples(&mut self) {
        self.sample_len = 0;
        self.sample_head = 0;
    }

    pub(crate) fn push_sample(&mut self, at: f64, y_dip: f32) {
        if self.sample_len > 0 {
            let prev = ((self.sample_head + 7) % 8) as usize;
            if (at - self.samples[prev].0).abs() < 1e-6 {
                self.samples[prev] = (at, y_dip);
                return;
            }
            if at < self.samples[prev].0 {
                self.reset_samples();
            }
        }
        let idx = self.sample_head as usize;
        self.samples[idx] = (at, y_dip);
        self.sample_head = (self.sample_head + 1) % 8;
        if self.sample_len < 8 {
            self.sample_len += 1;
        }
    }

    /// 1st-degree least-squares vertical velocity (DIPs/s) over samples within `VELOCITY_HORIZON`
    /// of `up_at`. Returns `0.0` if the finger paused (`>= 90 ms`) before lifting.
    fn velocity(&self, up_at: f64) -> f32 {
        let len = self.sample_len as usize;
        if len < 2 {
            return 0.0;
        }
        let start = if len == 8 { self.sample_head as usize } else { 0 };
        let cutoff = up_at - VELOCITY_HORIZON;
        let mut pts = [(0.0f64, 0.0f64); 8];
        let mut n = 0usize;
        for k in 0..len {
            let (t, y) = self.samples[(start + k) % 8];
            if t >= cutoff && t <= up_at + 1e-4 {
                pts[n] = (t, f64::from(y));
                n += 1;
            }
        }
        if n < 2 || pts[n - 1].0 - pts[0].0 < 0.004 {
            return 0.0;
        }
        let inv = 1.0 / n as f64;
        let mean_t = pts[..n].iter().map(|p| p.0).sum::<f64>() * inv;
        let mean_y = pts[..n].iter().map(|p| p.1).sum::<f64>() * inv;
        let (mut num, mut den) = (0.0, 0.0);
        for &(t, y) in &pts[..n] {
            let dt = t - mean_t;
            num += dt * (y - mean_y);
            den += dt * dt;
        }
        if den <= 1e-9 {
            return 0.0;
        }
        let vy = (num / den) as f32;
        if !vy.is_finite() || vy.abs() < 60.0 {
            0.0
        } else {
            vy.clamp(-12_000.0, 12_000.0)
        }
    }

    pub(crate) fn next_wake(&self) -> Option<f64> {
        let TouchPhase::Pending { target, down_at, pressed_id, can_long_press, slop_broken, dismissed_popup, .. } =
            self.phase
        else {
            return None;
        };
        if slop_broken || dismissed_popup {
            return None;
        }
        let press_at = (pressed_id.is_none() && target.is_some()).then_some(down_at + TOUCH_PRESS_DELAY);
        let hold_at = can_long_press.then_some(down_at + LONG_PRESS_SECS);
        [press_at, hold_at].into_iter().flatten().reduce(f64::min)
    }
}

impl Ui {
    /// The left button's press on `id` begins (`on`) or ends: its `Pressed` state, and
    /// `Event::Pressed` for a `press-events` element.
    fn set_pressed(&mut self, id: Id, on: bool) {
        self.tree.set_state(id, crate::element::State::Pressed, on);
        if self.tree.alive(id) && self.tree.el(id).press_events() {
            self.events.push(Event::Pressed { id, on });
        }
    }

    /// The pointer comes onto `id` (`on`) or leaves it: its `Hovered` state, and `Event::Hover`
    /// for a `hover-events` element.
    fn set_hovered(&mut self, id: Id, on: bool) {
        self.tree.set_state(id, crate::element::State::Hovered, on);
        if self.tree.el(id).hover_events() {
            self.events.push(Event::Hover { id, on });
        }
    }

    /// The gesture in progress ends: the element it pressed is released. Returns it.
    fn end_gesture(&mut self) -> Pointer {
        let gesture = std::mem::take(&mut self.gesture);
        if let Some(id) = gesture.captured() {
            self.set_pressed(id, false);
        }
        gesture
    }

    /// An ending gesture on `id` ends as a drag (`DragEnd`, `DragCancel`): it was dragging, or
    /// `id` hears its drags from the press on.
    fn ends_as_drag(&self, gesture: Pointer, id: Id) -> bool {
        matches!(gesture, Pointer::Dragging { .. }) || self.tree.el(id).drag_events()
    }

    pub(crate) fn set_hover(&mut self, x: i32, y: i32) {
        let mut hits = self.tree.hits(x, y, |e| e.takes_pointer());
        // The topmost of them is hovered, and its ancestors with it; what it covers is not (a
        // list row under an open flyout, a row under its scrollbar).
        if let Some(&top) = hits.first() {
            hits.retain(|&h| h == top || self.tree.is_descendant(top, h));
        }
        let target = self.tree.hit(x, y, |e| e.is_target());
        // While pressed, only the pressed element keeps hover.
        let hits = if let Some(p) = self.gesture.captured() {
            hits.into_iter().filter(|&h| h == p || self.tree.el(h).hover_events()).collect()
        } else {
            hits
        };
        for &h in &self.hovered.clone() {
            if !hits.contains(&h) && self.tree.alive(h) {
                self.set_hovered(h, false);
            }
        }
        for &h in &hits {
            if !self.hovered.contains(&h) {
                self.set_hovered(h, true);
            }
        }
        self.hovered = hits;
        self.target = target;
        self.cursor = if let Some(c) = self.cursor_override {
            c
        } else {
            match self.gesture.captured().or(target) {
                Some(t) if self.tree.alive(t) => {
                    let e = self.tree.el(t);
                    if e.disabled() {
                        Cursor::Arrow
                    } else {
                        e.visual().cursor
                    }
                }
                _ => Cursor::Arrow,
            }
        };
    }

    /// Recomputes hover after layout changed under a still pointer.
    /// After a drawn frame: what is under the pointer may have changed only where the frame drew,
    /// or anywhere when layout or structure changed. Otherwise the hit test is skipped.
    pub fn refresh_hover(&mut self) {
        let Some((x, y)) = self.pointer else { return };
        let moved = self.tree.geometry_version != self.seen_geometry_version;
        if moved || self.tree.drawn.iter().any(|r| r.contains(x, y)) {
            self.seen_geometry_version = self.tree.geometry_version;
            self.set_hover(x, y);
        }
    }

    #[cfg(any(debug_assertions, test))]
    fn sim_touch(&self, ev: Input) -> Option<Input> {
        use std::sync::atomic::{AtomicU8, Ordering};
        const SIM_ID: u64 = u64::MAX;
        static MODE: AtomicU8 = AtomicU8::new(0);
        let m = match MODE.load(Ordering::Relaxed) {
            0 => {
                let on = std::env::var_os("NOVAUI_TOUCH_SIM").is_some_and(|v| v == "1");
                let v = if on { 2 } else { 1 };
                MODE.store(v, Ordering::Relaxed);
                v
            }
            v => v,
        };
        if m != 2 {
            return Some(ev);
        }
        let at = self.now;
        match ev {
            Input::Move(x, y) if self.touch.active == Some(SIM_ID) => {
                Some(Input::TouchMove { id: SIM_ID, x: x as f32, y: y as f32, at })
            }
            Input::Move(..) | Input::Leave => None,
            Input::Down(x, y, MouseButton::Left) | Input::DoubleClick(x, y) => {
                Some(Input::TouchDown { id: SIM_ID, x: x as f32, y: y as f32, at })
            }
            Input::Up(x, y, MouseButton::Left) => Some(Input::TouchUp { id: SIM_ID, x: x as f32, y: y as f32, at }),
            Input::CaptureLost if self.touch.active == Some(SIM_ID) => Some(Input::TouchCancel { id: SIM_ID }),
            other => Some(other),
        }
    }

    pub fn input(&mut self, ev: Input) {
        #[cfg(any(debug_assertions, test))]
        let Some(ev) = self.sim_touch(ev) else {
            return;
        };
        if let Some(tr) = &mut self.trace {
            tr.input();
        }
        self.forget_removed();
        match ev {
            Input::Move(x, y) => {
                if self.touch.active.is_some() {
                    return;
                }
                self.touch.last_was_touch = false;
                self.pointer = Some((x, y));
                #[cfg(any(debug_assertions, test))]
                crate::dev::Dev::pointed(self, x, y);
                if self.middle_down {
                    self.events.push(Event::MiddleMove { x, y });
                }
                match self.gesture {
                    Pointer::Selecting { field } => {
                        let at = self.edit_hit(field, x);
                        if let Some(e) = self.io.edits.get_mut(&field) {
                            if e.st.caret != at {
                                e.st.move_to(at, true);
                                self.edit_changed_caret(field);
                            }
                        }
                    }
                    Pointer::Pressed { id, x: px, y: py } if self.tree.el(id).drag_events() => {
                        if !within((x, y), (px, py), DRAG_SLOP) {
                            self.gesture = Pointer::Dragging { id };
                            self.events.push(Event::DragStart { id, x: px, y: py });
                            self.events.push(Event::Drag { id, x, y });
                        }
                    }
                    Pointer::Dragging { id } => self.events.push(Event::Drag { id, x, y }),
                    _ => {}
                }
                self.set_hover(x, y);
            }
            // A held button keeps the pointer (the host has the capture).
            Input::Leave if self.gesture != Pointer::Idle => {}
            Input::Leave => {
                self.pointer = None;
                self.set_hover(-100000, -100000);
            }
            Input::Down(x, y, button) => {
                if self.touch.active.is_some() {
                    return;
                }
                self.touch.last_was_touch = false;
                self.pointer = Some((x, y));
                self.set_hover(x, y);
                let t = self.target.filter(|&t| !self.tree.el(t).disabled());
                self.dismissing = false;
                if !self.popups.is_empty() {
                    let inside =
                        self.popups.iter().any(|p| self.tree.alive(p.id) && self.tree.rect(p.id).contains(x, y));
                    if !inside {
                        self.events.push(Event::PressOutside { x, y });
                        let under = |a: Id| t.is_some_and(|t| self.tree.is_descendant(t, a));
                        self.dismissing = self.popups.iter().any(|p| p.anchor.is_some_and(under));
                    }
                }
                // Focus follows presses: a text field takes it, anything else drops it; either
                // way the focus visual goes.
                let edit = t.and_then(|t| self.edit_of(t));
                let gained = edit != self.focus;
                self.focus_by_press(edit);
                if button == MouseButton::Left {
                    self.end_gesture();
                    if let Some(t) = t {
                        self.set_pressed(t, true);
                        self.gesture = Pointer::Pressed { id: t, x, y };
                        if self.tree.el(t).drag_events() {
                            self.events.push(Event::Press { id: t, x, y });
                        }
                    }
                    // An embedded clear/action button keeps the editor's focus but is not a
                    // press into its text and must not start a selection drag.
                    // A field that selects on focus keeps the selection the press gave it.
                    let selects =
                        gained && edit.is_some_and(|f| self.io.edits.get(&f).is_some_and(|e| e.select_on_focus));
                    if let Some(f) = edit.filter(|f| Some(*f) == t && !selects) {
                        let at = self.edit_hit(f, x);
                        let extend = self.press_mods.shift;
                        if let Some(e) = self.io.edits.get_mut(&f) {
                            e.st.move_to(at, extend);
                        }
                        self.gesture = Pointer::Selecting { field: f };
                        self.edit_changed_caret(f);
                    }
                } else if button == MouseButton::Middle {
                    self.middle_down = true;
                    if let Some(t) = self.tree.hit(x, y, |e| e.wheel_events()) {
                        self.events.push(Event::MiddleDown { id: t, x, y });
                    }
                } else if button == MouseButton::Right && matches!(self.gesture, Pointer::Dragging { .. }) {
                    // WinUI ListView reorder: a right press during a drag calls it off.
                    self.cancel_drag();
                } else if button == MouseButton::Right {
                    let t = self.tree.hit(x, y, |e| e.takes_pointer());
                    // A right press that dismissed a popup on its anchor is that press's whole
                    // effect too (the context menu it opened goes, not again).
                    if let Some(t) = t.filter(|_| !std::mem::take(&mut self.dismissing)) {
                        self.events.push(Event::RightClick { id: t, x, y });
                    }
                }
            }
            Input::Up(x, y, button) => {
                if self.touch.active.is_some() {
                    return;
                }
                if button == MouseButton::Middle && std::mem::take(&mut self.middle_down) {
                    self.events.push(Event::MiddleUp { x, y });
                }
                if button == MouseButton::Left {
                    let gesture = self.end_gesture();
                    if let Some(id) = gesture.captured() {
                        if self.ends_as_drag(gesture, id) {
                            self.events.push(Event::DragEnd { id, x, y });
                        } else if self.tree.rect(id).contains(x, y) && !std::mem::take(&mut self.dismissing) {
                            let action = self.tree.el(id).action().cloned();
                            self.events.push(Event::Click { id, action });
                        }
                    }
                    self.set_hover(x, y);
                }
            }
            Input::DoubleClick(x, y) => {
                if self.touch.active.is_some() {
                    return;
                }
                self.touch.last_was_touch = false;
                self.set_hover(x, y);
                if let Some(t) = self.tree.hit(x, y, |e| e.takes_pointer()) {
                    let action = self.tree.el(t).action().cloned();
                    self.events.push(Event::DoubleClick { id: t, action });
                }
                // A double click is also a press (Windows sends DBLCLK in place of the 2nd DOWN).
                self.input(Input::Down(x, y, MouseButton::Left));
                // In a field it selects the word under the pointer; moves do not extend it.
                if let Pointer::Selecting { field } = self.gesture {
                    let at = self.edit_hit(field, x);
                    if let Some(e) = self.io.edits.get_mut(&field) {
                        let (a, b) = crate::widgets::text_field::word_at(&e.st.text, at);
                        e.st.anchor = a;
                        e.st.caret = b;
                    }
                    self.gesture = Pointer::Pressed { id: field, x, y };
                    self.edit_changed_caret(field);
                }
            }
            Input::Wheel(x, y, notches) => {
                self.touch.last_was_touch = false;
                if let Some(t) = self.tree.hit(x, y, |e| e.wheel_events()) {
                    // 1 notch = 3 lines ≈ 48 dips (WinUI ScrollViewer's mouse wheel delta).
                    self.events.push(Event::Wheel { id: t, dy: notches * 48.0 });
                }
            }
            Input::TouchDown { id, x, y, at } => self.touch_down(id, x, y, at),
            Input::TouchMove { id, x, y, at } => self.touch_move(id, x, y, at),
            Input::TouchUp { id, x, y, at } => self.touch_up(id, x, y, at),
            Input::TouchCancel { id } => {
                if self.touch.active == Some(id) {
                    self.cancel_touch();
                }
            }
            Input::Key(key::ESCAPE, _) if self.is_dragging() => self.cancel_drag(),
            #[cfg(any(debug_assertions, test))]
            Input::Key(crate::dev::INSPECT_KEY, _) => crate::dev::Dev::toggle(self),
            Input::Mods(m) => self.press_mods = m,
            Input::Key(vk, mods) => {
                if let Some(f) = self.focus {
                    if self.edit_key(f, vk, mods) {
                        return;
                    }
                }
                if self.focus_key(vk, mods) {
                    return;
                }
                self.events.push(Event::Key { vk, mods });
            }
            Input::Char(c) => {
                if let Some(f) = self.focus {
                    self.edit_char(f, c);
                }
            }
            Input::Files(p) => self.events.push(Event::Files(p)),
            Input::Preedit(t, c) => {
                if let Some(f) = self.focus {
                    if let Some(e) = self.io.edits.get_mut(&f) {
                        if !t.is_empty() && e.st.has_sel() {
                            // Composition replaces the selection, as typing does.
                            e.st.insert("");
                        }
                        e.st.preedit = t;
                        e.st.preedit_caret = c;
                    }
                    self.edit_changed_caret(f);
                }
            }
            Input::Commit(t) => {
                if let Some(f) = self.focus {
                    if let Some(e) = self.io.edits.get_mut(&f) {
                        e.st.preedit.clear();
                    }
                    self.edit_insert(f, &t);
                }
            }
            Input::CaptureLost => self.cancel_drag(),
            Input::Focus(on) => {
                if !on {
                    self.cancel_drag();
                }
                self.window.focused = on;
                self.events.push(Event::WindowFocus(on));
            }
        }
    }

    /// Ends the gesture in progress without a drop: a `drag-events` element hears `DragCancel`.
    pub fn cancel_drag(&mut self) {
        self.forget_removed();
        if self.touch.active.is_some() || self.touch.phase != TouchPhase::Idle {
            self.cancel_touch();
        }
        let gesture = self.end_gesture();
        if let Some(id) = gesture.captured() {
            if self.ends_as_drag(gesture, id) {
                self.events.push(Event::DragCancel { id });
            }
        }
        if let Some((x, y)) = self.pointer {
            self.set_hover(x, y);
        }
    }

    pub fn is_dragging(&self) -> bool {
        matches!(self.gesture, Pointer::Dragging { .. }) || matches!(self.touch.phase, TouchPhase::Dragging { .. })
    }

    /// True while a touch gesture is active or the latest pointer interaction came from touch.
    pub fn is_touch(&self) -> bool {
        self.touch.last_was_touch
    }

    /// Primary touch contact ID currently down, if any.
    pub fn active_touch(&self) -> Option<u64> {
        self.touch.active
    }

    /// Feeds an intermediate coalesced digitizer sample `(at, y)` (physical client px) into the
    /// velocity ring without running hit-testing or emitting a duplicate `TouchMove`.
    pub fn touch_sample(&mut self, id: u64, y: f32, at: f64) {
        if self.touch.active == Some(id) {
            self.touch.push_sample(at, y / self.scale());
        }
    }

    /// Marks the current `TouchDown` as having caught a moving scroll (`Glide::touch` on
    /// `Scroll::Hold`): suppresses child `Click` on lift and pans immediately on further move.
    pub fn catch_scroll(&mut self) {
        if let TouchPhase::Pending { scroller: Some(s), y, mut pressed_id, drag_engaged, drag_target, .. } =
            self.touch.phase
        {
            if let Some(p) = pressed_id.take() {
                self.set_pressed(p, false);
            }
            if drag_engaged {
                if let Some(d) = drag_target {
                    self.events.push(Event::DragCancel { id: d });
                }
            }
            self.touch.phase = TouchPhase::CaughtScroll { scroller: s, last_y: y };
        }
    }

    fn clear_touch_hover(&mut self) {
        self.pointer = None;
        if !self.hovered.is_empty() {
            self.set_hover(-100000, -100000);
        }
    }

    fn find_ancestor(&self, mut from: Option<Id>, pred: impl Fn(&crate::element::El) -> bool) -> Option<Id> {
        while let Some(cur) = from {
            if self.tree.alive(cur) && pred(self.tree.el(cur)) {
                return Some(cur);
            }
            from = self.tree.parent(cur);
        }
        None
    }

    fn is_deferrable_drag(&self, id: Id) -> bool {
        let e = self.tree.el(id);
        e.semantics().is_some_and(|s| s.range.is_some()) || e.role() == Some(crate::semantics::Role::ListItem)
    }

    fn touch_down(&mut self, id: u64, x: f32, y: f32, at: f64) {
        if self.touch.active.is_some() {
            // Single-primary contact only: ignore secondary fingers completely.
            return;
        }
        // Cancel any lingering mouse gesture cleanly before touch takes ownership.
        let old = self.end_gesture();
        if let Some(cid) = old.captured() {
            if self.ends_as_drag(old, cid) {
                self.events.push(Event::DragCancel { id: cid });
            }
        }
        self.clear_touch_hover();
        self.touch.active = Some(id);
        self.touch.last_was_touch = true;
        self.touch.reset_samples();
        let scale = self.scale();
        let at = if at > 0.0 { at } else { self.now };
        self.touch.push_sample(at, y / scale);

        let (ix, iy) = (x.round() as i32, y.round() as i32);
        #[cfg(any(debug_assertions, test))]
        crate::dev::Dev::pointed(self, ix, iy);

        let t = self.tree.hit(ix, iy, |e| e.is_target()).filter(|&t| !self.tree.el(t).disabled());
        self.dismissing = false;
        let mut dismissed_popup = false;
        if !self.popups.is_empty() {
            let inside = self.popups.iter().any(|p| self.tree.alive(p.id) && self.tree.rect(p.id).contains(ix, iy));
            if !inside {
                self.events.push(Event::PressOutside { x: ix, y: iy });
                let under = |a: Id| t.is_some_and(|t| self.tree.is_descendant(t, a));
                self.dismissing = self.popups.iter().any(|p| p.anchor.is_some_and(under));
                dismissed_popup = true;
            }
        }

        let is_scroller = |e: &crate::element::El| {
            e.wheel_events() && !e.drag_events() && e.semantics().is_none_or(|s| s.range.is_none())
        };
        let drag_target = self.find_ancestor(t, |e| !e.disabled() && e.drag_events());
        let scroller = self.find_ancestor(t, is_scroller).or_else(|| self.tree.hit(ix, iy, is_scroller));

        if let Some(s) = scroller {
            self.events.push(Event::Scroll { id: s, phase: crate::anim::Scroll::Hold });
        }

        let mut pressed_id = None;
        let mut drag_engaged = false;
        if !dismissed_popup {
            if let Some(d) = drag_target.filter(|&d| scroller.is_none() || !self.is_deferrable_drag(d)) {
                self.set_pressed(d, true);
                self.events.push(Event::Press { id: d, x: ix, y: iy });
                pressed_id = Some(d);
                drag_engaged = true;
            } else if scroller.is_none() {
                if let Some(t) = t {
                    self.set_pressed(t, true);
                    pressed_id = Some(t);
                }
            }
        }
        let can_long_press = !drag_engaged
            && drag_target.is_none_or(|d| self.tree.el(d).role() == Some(crate::semantics::Role::ListItem));

        self.touch.phase = TouchPhase::Pending {
            target: t,
            drag_target,
            scroller,
            x0: x,
            y0: y,
            x,
            y,
            down_at: at,
            pressed_id,
            drag_engaged,
            can_long_press,
            slop_broken: false,
            dismissed_popup,
        };
    }

    fn touch_move(&mut self, id: u64, x: f32, y: f32, at: f64) {
        if self.touch.active != Some(id) {
            return;
        }
        let scale = self.scale();
        let at = if at > 0.0 { at } else { self.now };
        self.touch.push_sample(at, y / scale);
        let (ix, iy) = (x.round() as i32, y.round() as i32);
        let slop_px = TOUCH_SLOP_DIP * scale;

        match self.touch.phase {
            TouchPhase::Pending {
                target,
                drag_target,
                scroller,
                x0,
                y0,
                down_at,
                mut pressed_id,
                drag_engaged,
                can_long_press,
                mut slop_broken,
                dismissed_popup,
                ..
            } => {
                let (dx, dy) = (x - x0, y - y0);
                let past_slop = dx.abs() > slop_px || dy.abs() > slop_px;
                if !past_slop {
                    self.touch.phase = TouchPhase::Pending {
                        target,
                        drag_target,
                        scroller,
                        x0,
                        y0,
                        x,
                        y,
                        down_at,
                        pressed_id,
                        drag_engaged,
                        can_long_press,
                        slop_broken,
                        dismissed_popup,
                    };
                    return;
                }
                slop_broken = true;
                let (ix0, iy0) = (x0.round() as i32, y0.round() as i32);

                // 1. Already-engaged drag target (`#track`, `#gain`, scrollbar rail, `#grip`).
                if drag_engaged {
                    if let Some(d) = drag_target {
                        self.touch.phase = TouchPhase::Dragging { id: d };
                        self.events.push(Event::DragStart { id: d, x: ix0, y: iy0 });
                        self.events.push(Event::Drag { id: d, x: ix, y: iy });
                        return;
                    }
                }

                // 2. Range slider inside a scrollable page: horizontal gesture drags slider, vertical scrolls page.
                if let Some(d) = drag_target.filter(|&d| {
                    !dismissed_popup
                        && self.tree.el(d).semantics().is_some_and(|s| s.range.is_some())
                        && dx.abs() >= dy.abs()
                }) {
                    if let Some(p) = pressed_id.take() {
                        self.set_pressed(p, false);
                    }
                    self.set_pressed(d, true);
                    self.events.push(Event::Press { id: d, x: ix0, y: iy0 });
                    self.events.push(Event::DragStart { id: d, x: ix0, y: iy0 });
                    self.events.push(Event::Drag { id: d, x: ix, y: iy });
                    self.touch.phase = TouchPhase::Dragging { id: d };
                    return;
                }

                // 3. Scrollable ancestor steals the touch into 1:1 pan without an initial slop jump.
                if let Some(s) = scroller {
                    if let Some(p) = pressed_id.take() {
                        self.set_pressed(p, false);
                    }
                    let start_y = if dy.abs() > slop_px { y0 + dy.signum() * slop_px } else { y };
                    let pan_dy = (y - start_y) / scale;
                    if pan_dy.abs() > 0.0 {
                        self.events.push(Event::Scroll { id: s, phase: crate::anim::Scroll::Pan(pan_dy) });
                    }
                    self.touch.phase = TouchPhase::Scrolling { scroller: s, last_y: y };
                    return;
                }

                // 4. Standalone button/area with no scroller and no drag: track inside/outside visual state.
                if let Some(t) = target {
                    let inside = self.tree.rect(t).contains(ix, iy);
                    if !inside {
                        if let Some(p) = pressed_id.take() {
                            self.set_pressed(p, false);
                        }
                    } else if pressed_id.is_none() && !dismissed_popup {
                        self.set_pressed(t, true);
                        pressed_id = Some(t);
                    }
                }
                self.touch.phase = TouchPhase::Pending {
                    target,
                    drag_target,
                    scroller,
                    x0,
                    y0,
                    x,
                    y,
                    down_at,
                    pressed_id,
                    drag_engaged,
                    can_long_press,
                    slop_broken,
                    dismissed_popup,
                };
            }
            TouchPhase::CaughtScroll { scroller, last_y } => {
                let pan_dy = (y - last_y) / scale;
                if pan_dy.abs() > 0.0 {
                    self.events.push(Event::Scroll { id: scroller, phase: crate::anim::Scroll::Pan(pan_dy) });
                    self.touch.phase = TouchPhase::Scrolling { scroller, last_y: y };
                }
            }
            TouchPhase::Scrolling { scroller, last_y } => {
                let pan_dy = (y - last_y) / scale;
                if pan_dy.abs() > 0.0 {
                    self.events.push(Event::Scroll { id: scroller, phase: crate::anim::Scroll::Pan(pan_dy) });
                    self.touch.phase = TouchPhase::Scrolling { scroller, last_y: y };
                }
            }
            TouchPhase::Dragging { id: d } => {
                self.events.push(Event::Drag { id: d, x: ix, y: iy });
            }
            TouchPhase::LongPressed | TouchPhase::Idle => {}
        }
    }

    fn touch_up(&mut self, id: u64, x: f32, y: f32, at: f64) {
        if self.touch.active != Some(id) {
            return;
        }
        let scale = self.scale();
        let at = if at > 0.0 { at } else { self.now };
        self.touch.push_sample(at, y / scale);
        let (ix, iy) = (x.round() as i32, y.round() as i32);
        let phase = std::mem::take(&mut self.touch.phase);
        self.touch.active = None;

        match phase {
            TouchPhase::Pending { target, drag_target, mut pressed_id, drag_engaged, dismissed_popup, .. } => {
                if let Some(p) = pressed_id.take() {
                    self.set_pressed(p, false);
                }
                if drag_engaged {
                    if let Some(d) = drag_target {
                        self.events.push(Event::DragEnd { id: d, x: ix, y: iy });
                    }
                } else if !dismissed_popup && !std::mem::take(&mut self.dismissing) {
                    if let Some(d) = drag_target.filter(|&d| {
                        self.tree.rect(d).contains(ix, iy)
                            && self.tree.el(d).semantics().is_some_and(|s| s.range.is_some())
                    }) {
                        self.events.push(Event::Press { id: d, x: ix, y: iy });
                        self.events.push(Event::DragEnd { id: d, x: ix, y: iy });
                    } else {
                        let edit = target.and_then(|t| self.edit_of(t));
                        let gained = edit != self.focus;
                        self.focus_by_press(edit);
                        if let Some(t) = target.filter(|&t| self.tree.rect(t).contains(ix, iy)) {
                            let selects = gained
                                && edit.is_some_and(|f| self.io.edits.get(&f).is_some_and(|e| e.select_on_focus));
                            if let Some(f) = edit.filter(|&f| f == t && !selects) {
                                let caret = self.edit_hit(f, ix);
                                if let Some(e) = self.io.edits.get_mut(&f) {
                                    e.st.move_to(caret, false);
                                }
                                self.edit_changed_caret(f);
                            }
                            let action = self.tree.el(t).action().cloned();
                            self.events.push(Event::Click { id: t, action: action.clone() });
                            let dbl_slop = DOUBLE_TAP_SLOP_DIP * scale;
                            let is_double = self.touch.last_tap.is_some_and(|(lt, lx, ly, lat)| {
                                lt == t
                                    && at - lat <= DOUBLE_TAP_SECS
                                    && (x - lx).abs() <= dbl_slop
                                    && (y - ly).abs() <= dbl_slop
                            });
                            if is_double {
                                self.touch.last_tap = None;
                                if let Some(f) = edit.filter(|&f| f == t) {
                                    let caret = self.edit_hit(f, ix);
                                    if let Some(e) = self.io.edits.get_mut(&f) {
                                        let (a, b) = crate::widgets::text_field::word_at(&e.st.text, caret);
                                        e.st.anchor = a;
                                        e.st.caret = b;
                                    }
                                    self.edit_changed_caret(f);
                                }
                                self.events.push(Event::DoubleClick { id: t, action });
                            } else {
                                self.touch.last_tap = Some((t, x, y, at));
                            }
                        }
                    }
                }
            }
            TouchPhase::Dragging { id: d } => {
                self.set_pressed(d, false);
                self.events.push(Event::DragEnd { id: d, x: ix, y: iy });
            }
            TouchPhase::Scrolling { scroller, .. } => {
                let vy = self.touch.velocity(at);
                self.events.push(Event::Scroll { id: scroller, phase: crate::anim::Scroll::Fling(vy) });
            }
            TouchPhase::CaughtScroll { .. } | TouchPhase::LongPressed | TouchPhase::Idle => {}
        }
        self.clear_touch_hover();
    }

    fn cancel_touch(&mut self) {
        let phase = std::mem::take(&mut self.touch.phase);
        self.touch.active = None;
        match phase {
            TouchPhase::Pending { mut pressed_id, drag_engaged, drag_target, .. } => {
                if let Some(p) = pressed_id.take() {
                    self.set_pressed(p, false);
                }
                if drag_engaged {
                    if let Some(d) = drag_target {
                        self.events.push(Event::DragCancel { id: d });
                    }
                }
            }
            TouchPhase::Dragging { id: d } => {
                self.set_pressed(d, false);
                self.events.push(Event::DragCancel { id: d });
            }
            TouchPhase::Scrolling { scroller, .. } => {
                self.events.push(Event::Scroll { id: scroller, phase: crate::anim::Scroll::Fling(0.0) });
            }
            TouchPhase::CaughtScroll { .. } | TouchPhase::LongPressed | TouchPhase::Idle => {}
        }
        self.clear_touch_hover();
    }

    /// Serves delayed touch press visuals (80 ms) and stationary long-press `RightClick` (500 ms).
    pub(crate) fn serve_touch(&mut self, now: f64) {
        self.forget_removed();
        let TouchPhase::Pending {
            target,
            drag_target,
            scroller,
            x0,
            y0,
            x,
            y,
            down_at,
            mut pressed_id,
            drag_engaged,
            can_long_press,
            slop_broken,
            dismissed_popup,
        } = self.touch.phase
        else {
            return;
        };
        if slop_broken || dismissed_popup {
            return;
        }
        if can_long_press && now >= down_at + LONG_PRESS_SECS {
            if let Some(p) = pressed_id.take() {
                self.set_pressed(p, false);
            }
            let (ix, iy) = (x.round() as i32, y.round() as i32);
            if let Some(rt) = self.tree.hit(ix, iy, |e| e.takes_pointer()) {
                self.events.push(Event::RightClick { id: rt, x: ix, y: iy });
            }
            self.touch.phase = TouchPhase::LongPressed;
            return;
        }
        if pressed_id.is_none() && now >= down_at + TOUCH_PRESS_DELAY {
            if let Some(t) = target {
                self.set_pressed(t, true);
                pressed_id = Some(t);
                self.touch.phase = TouchPhase::Pending {
                    target,
                    drag_target,
                    scroller,
                    x0,
                    y0,
                    x,
                    y,
                    down_at,
                    pressed_id,
                    drag_engaged,
                    can_long_press,
                    slop_broken,
                    dismissed_popup,
                };
            }
        }
    }

    /// What the left button is doing.
    pub fn gesture(&self) -> Pointer {
        self.gesture
    }

    /// After `Tree::remove`: state that named a removed element goes with it (the remove
    /// cascade's `Ui` half). A gesture on it ends with `DragCancel` (a drag never commits against
    /// a replacement generation); focus, edit state, hover and popup entries go silently (the
    /// app removed the element: there is no field left to blur).
    /// Runs on every input and frame; nothing to do while nothing was removed.
    pub fn forget_removed(&mut self) {
        if self.seen_removals == self.tree.removal_version {
            return;
        }
        self.seen_removals = self.tree.removal_version;
        let tree = &self.tree;
        self.hovered.retain(|&h| tree.alive(h));
        self.popups.retain(|p| tree.alive(p.id));
        self.io.edits.retain(|&id, _| tree.alive(id));
        if self.target.is_some_and(|t| !tree.alive(t)) {
            self.target = None;
        }
        if let Some(id) = self.gesture.captured().filter(|&id| !tree.alive(id)) {
            self.gesture = Pointer::Idle;
            self.events.push(Event::DragCancel { id });
        }
        match &mut self.touch.phase {
            TouchPhase::Dragging { id } if !tree.alive(*id) => {
                let dead = *id;
                self.touch.phase = TouchPhase::Idle;
                self.events.push(Event::DragCancel { id: dead });
            }
            TouchPhase::Scrolling { scroller, .. } | TouchPhase::CaughtScroll { scroller, .. }
                if !tree.alive(*scroller) =>
            {
                self.touch.phase = TouchPhase::Idle;
            }
            TouchPhase::Pending { target, drag_target, scroller, pressed_id, drag_engaged, .. } => {
                if *drag_engaged {
                    if let Some(d) = drag_target.filter(|d| !tree.alive(*d)) {
                        self.events.push(Event::DragCancel { id: d });
                        *drag_engaged = false;
                    }
                }
                if target.is_some_and(|id| !tree.alive(id)) {
                    *target = None;
                }
                if drag_target.is_some_and(|id| !tree.alive(id)) {
                    *drag_target = None;
                }
                if scroller.is_some_and(|id| !tree.alive(id)) {
                    *scroller = None;
                }
                if pressed_id.is_some_and(|id| !tree.alive(id)) {
                    *pressed_id = None;
                }
            }
            _ => {}
        }
        if self.focus.is_some_and(|f| !tree.alive(f)) {
            self.focus = None;
            self.io.ime_at = None;
        }
    }
}

/// Point `a` lies within `slop` px of `b` on both axes (a press that has not moved, a second
/// click at the first's place).
pub(crate) fn within(a: (i32, i32), b: (i32, i32), slop: i32) -> bool {
    (a.0 - b.0).abs() <= slop && (a.1 - b.1).abs() <= slop
}
