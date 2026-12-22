//! The element tree: slot storage with generation-checked ids, Taffy layout, invalidation bits, per-element
//! display lists in element-local coordinates, promoted layers, damage, and the frame driver.
//!
//! Here: the tree's storage and structure, its accessibility tracking, images and the window's
//! size. `setters.rs`: what an app writes to an element. `motion.rs`: property animations.
//! `frame.rs`: damage, layout, positions, paint and the frame driver. `hit.rs`: hit testing.
//!
//! Frame (novaui-spec.md, "Frame"): layout (only if an element needs layout) → positions (only changed subtrees)
//! → paint (re-record PAINT elements, re-place MOVE elements) → raster damaged layer regions
//! (innermost first) → composite damaged canvas regions → present damage.

use crate::anim::{Anim, Ease, Prop, Then};
use crate::geom::*;
use crate::render::primitive::*;
use crate::style::*;
use crate::text::Text;
use std::collections::BTreeMap;

type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;
use std::sync::atomic::Ordering;
use taffy::{AvailableSpace, NodeId, TaffyTree};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id {
    idx: u32,
    gen: u32,
}

impl Id {
    /// The id as one number (the accessibility tree's node id): a reused slot is another one.
    pub(crate) fn to_bits(self) -> u64 {
        (self.gen as u64) << 32 | self.idx as u64
    }
}

mod frame;
mod hit;
mod motion;
mod setters;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod wrapped_translation_tests;

const PAINT: u8 = 1;
const MOVE: u8 = 2;

/// Keep integer pixel widths intact through intrinsic measure → dips → flex layout → pixels.
/// Floating-point cancellation can otherwise turn e.g. 150 px into 149.99998 and make a
/// naturally sized caption ellipsize. Only cover arithmetic roundoff, not a real pixel of room.
fn text_width_px(width: f32, scale: f32) -> i32 {
    let px = width.max(0.0) * scale;
    (px + 4.0 * f32::EPSILON * px.max(1.0)).floor() as i32
}

#[derive(Default, Clone, Copy, Debug)]
pub struct FrameStats {
    pub layout_runs: u64,
    pub positioned: u64,
    pub painted: u64,
    pub moved: u64,
    pub layer_px: u64,
    pub canvas_px: u64,
    pub draws: u64,
    pub prims: u64,

    /// Uploads this frame: atlas px, images, layer (re)allocations.
    pub atlas_px: u64,
    pub images_up: u64,
    pub layer_allocs: u64,
    /// Text: paragraphs laid out (cache misses) and glyphs rasterized this frame.
    pub paras: u64,
    pub glyphs: u64,
    /// Taffy nodes whose layout was recomputed (approx: all when layout ran).
    pub layout_nodes: u64,
    /// CPU time per phase, µs: layout+position, paint, layers+canvas recording, present.
    pub us_layout: u64,
    pub us_paint: u64,
    pub us_draw: u64,
    pub us_present: u64,
}

/// Packed boolean and small-enum element flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ElFlags(u32);

const F_ALIVE: u32 = 1 << 0;
const F_HOVERED: u32 = 1 << 1;
const F_FOCUSED: u32 = 1 << 2;
const F_PRESSED: u32 = 1 << 3;
const F_LIT: u32 = 1 << 4;
const F_DISABLED: u32 = 1 << 5;
const F_OFF: u32 = 1 << 6;
const F_HOVER_EVENTS: u32 = 1 << 7;
const F_PRESS_EVENTS: u32 = 1 << 8;
const F_WHEEL_EVENTS: u32 = 1 << 9;
const F_SCROLL_EVENTS: u32 = 1 << 10;
const F_DRAG_EVENTS: u32 = 1 << 11;
const F_TOUCH_DRAG_SHIFT: u32 = 12;
const F_TOUCH_DRAG_MASK: u32 = 0b11 << F_TOUCH_DRAG_SHIFT;
const F_EDITABLE: u32 = 1 << 14;
const F_RING: u32 = 1 << 15;
const F_PROMOTED: u32 = 1 << 16;
const F_GROUP: u32 = 1 << 17;
const F_LOC_OVERRIDE: u32 = 1 << 18;
const F_LOC_TRACKED: u32 = 1 << 19;
const F_DEF_W: u32 = 1 << 20;
const F_DEF_H: u32 = 1 << 21;
const F_IN_BASELINE: u32 = 1 << 22;
const F_MAY_SHRINK_MAIN: u32 = 1 << 23;
const F_HIDDEN: u32 = 1 << 24;
const F_TEXT_PENDING: u32 = 1 << 25;
const F_DRAWS_IMAGES: u32 = 1 << 26;
const F_VIS_VISIBLE: u32 = 1 << 27;
const F_VIS_HIT: u32 = 1 << 28;
const F_VIS_CLIP: u32 = 1 << 29;
const F_VIS_UNDERLINE_HOVER: u32 = 1 << 30;
const F_HAS_STATE_BG: u32 = 1 << 31;

impl ElFlags {
    #[inline]
    fn has(self, bit: u32) -> bool {
        self.0 & bit != 0
    }
    #[inline]
    fn set(&mut self, bit: u32, on: bool) {
        if on {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }
    #[inline]
    fn touch_drag(self) -> TouchDrag {
        match (self.0 & F_TOUCH_DRAG_MASK) >> F_TOUCH_DRAG_SHIFT {
            1 => TouchDrag::X,
            2 => TouchDrag::None,
            _ => TouchDrag::Now,
        }
    }
    #[inline]
    fn set_touch_drag(&mut self, d: TouchDrag) {
        let bits = match d {
            TouchDrag::Now => 0,
            TouchDrag::X => 1,
            TouchDrag::None => 2,
        };
        self.0 = (self.0 & !F_TOUCH_DRAG_MASK) | (bits << F_TOUCH_DRAG_SHIFT);
    }
}

/// Hot visual fields stored inline on `El`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct VisualHot {
    bg: Option<Color>,
    border_color: Color,
    fg: Color,
    border: f32,
    radius: f32,
    opacity: f32,
    scale: f32,
    scale_x: f32,
    square: u8,
    cursor: Cursor,
}

impl Default for VisualHot {
    fn default() -> Self {
        VisualHot {
            bg: None,
            border_color: TRANSPARENT,
            fg: [1.0; 4],
            border: 0.0,
            radius: 0.0,
            opacity: 1.0,
            scale: 1.0,
            scale_x: 1.0,
            square: 0,
            cursor: Cursor::Arrow,
        }
    }
}

/// Cold visual fields allocated lazily in `El::visual_extra` only when non-default.
#[derive(Clone, Debug, PartialEq)]
struct VisualExtra {
    bg_hover: Option<Color>,
    bg_press: Option<Color>,
    bg_lit: Option<Color>,
    bg_lit_press: Option<Color>,
    bg_focus: Option<Color>,
    border_focus: Option<Color>,
    underline: Option<Color>,
    underline_focus: Option<Color>,
    plate: Option<[f32; 4]>,
    shadow: Option<Shadow>,
    material: Option<Material>,
    fg_hover: Option<Color>,
    fg_disabled: Option<Color>,
    fg_off: Option<Color>,
    sweep: Option<f32>,
    sweep_fg: Color,
    units: Option<std::rc::Rc<Units>>,
    text_rotate: f32,
    text_origin: [f32; 2],
}

impl Default for VisualExtra {
    fn default() -> Self {
        VisualExtra {
            bg_hover: None,
            bg_press: None,
            bg_lit: None,
            bg_lit_press: None,
            bg_focus: None,
            border_focus: None,
            underline: None,
            underline_focus: None,
            plate: None,
            shadow: None,
            material: None,
            fg_hover: None,
            fg_disabled: None,
            fg_off: None,
            sweep: None,
            sweep_fg: [1.0; 4],
            units: None,
            text_rotate: 0.0,
            text_origin: [0.0; 2],
        }
    }
}

impl VisualExtra {
    fn from_visual(v: &Visual) -> Option<Self> {
        let x = VisualExtra {
            bg_hover: v.bg_hover,
            bg_press: v.bg_press,
            bg_lit: v.bg_lit,
            bg_lit_press: v.bg_lit_press,
            bg_focus: v.bg_focus,
            border_focus: v.border_focus,
            underline: v.underline,
            underline_focus: v.underline_focus,
            plate: v.plate,
            shadow: v.shadow,
            material: v.material,
            fg_hover: v.fg_hover,
            fg_disabled: v.fg_disabled,
            fg_off: v.fg_off,
            sweep: v.sweep,
            sweep_fg: v.sweep_fg,
            units: v.units.clone(),
            text_rotate: v.text_rotate,
            text_origin: v.text_origin,
        };
        (!x.is_default()).then_some(x)
    }

    fn is_default(&self) -> bool {
        self.bg_hover.is_none()
            && self.bg_press.is_none()
            && self.bg_lit.is_none()
            && self.bg_lit_press.is_none()
            && self.bg_focus.is_none()
            && self.border_focus.is_none()
            && self.underline.is_none()
            && self.underline_focus.is_none()
            && self.plate.is_none()
            && self.shadow.is_none()
            && self.material.is_none()
            && self.fg_hover.is_none()
            && self.fg_disabled.is_none()
            && self.fg_off.is_none()
            && self.sweep.is_none()
            && self.sweep_fg == [1.0; 4]
            && self.units.is_none()
            && self.text_rotate == 0.0
            && self.text_origin == [0.0; 2]
    }
}

fn split_visual(v: Visual) -> (VisualHot, Option<Box<VisualExtra>>, u32) {
    let hot = VisualHot {
        bg: v.bg,
        border_color: v.border_color,
        fg: v.fg,
        border: v.border,
        radius: v.radius,
        opacity: v.opacity,
        scale: v.scale,
        scale_x: v.scale_x,
        square: v.square,
        cursor: v.cursor,
    };
    let mut bits = 0u32;
    if v.visible {
        bits |= F_VIS_VISIBLE;
    }
    if v.hit {
        bits |= F_VIS_HIT;
    }
    if v.clip {
        bits |= F_VIS_CLIP;
    }
    if v.underline_hover {
        bits |= F_VIS_UNDERLINE_HOVER;
    }
    if v.bg_hover.is_some() || v.bg_press.is_some() {
        bits |= F_HAS_STATE_BG;
    }
    let extra = VisualExtra::from_visual(&v).map(Box::new);
    (hot, extra, bits)
}

const VIS_FLAG_MASK: u32 = F_VIS_VISIBLE | F_VIS_HIT | F_VIS_CLIP | F_VIS_UNDERLINE_HOVER | F_HAS_STATE_BG;

/// Cold positioning cache stored parallel to `Tree::els`.
#[derive(Clone, Copy)]
struct PosSlot {
    kid: Ctx,
    lay_loc: (f32, f32),
    pkey: Option<PosKey>,
}

impl Default for PosSlot {
    fn default() -> Self {
        PosSlot { kid: NO_CTX, lay_loc: (0.0, 0.0), pkey: None }
    }
}

/// Sparse state for promoted layer elements (`Tree::promoted`).
#[derive(Clone, Copy)]
struct PromotedData {
    ptgt: u32,
    prect: Rect,
    pclip: Rect,
    popacity: f32,
    lpad: i32,
    comp_painted: Rect,
    cgrp: u32,
    comp_slot: u32,
    comp_list: u32,
}

impl Default for PromotedData {
    fn default() -> Self {
        PromotedData {
            ptgt: 0,
            prect: Rect::EMPTY,
            pclip: Rect::HUGE,
            popacity: 1.0,
            lpad: 0,
            comp_painted: Rect::EMPTY,
            cgrp: NONE,
            comp_slot: 0,
            comp_list: u32::MAX,
        }
    }
}

impl PromotedData {
    #[inline]
    fn comp_shown(&self) -> Rect {
        self.comp_painted.intersect(&self.pclip)
    }
    #[inline]
    fn layer_dst(&self) -> Rect {
        self.prect.inflate(self.lpad)
    }
}

const DEFAULT_PROMOTED: PromotedData = PromotedData {
    ptgt: 0,
    prect: Rect::EMPTY,
    pclip: Rect::HUGE,
    popacity: 1.0,
    lpad: 0,
    comp_painted: Rect::EMPTY,
    cgrp: NONE,
    comp_slot: 0,
    comp_list: u32::MAX,
};

/// Sparse state for offset group elements (`Tree::groups`).
#[derive(Clone, Copy)]
struct GroupData {
    goff: (i32, i32),
    gclip: Rect,
    gwclip: Rect,
    gslot: u32,
    gslot_list: u32,
}

impl Default for GroupData {
    fn default() -> Self {
        GroupData { goff: (0, 0), gclip: Rect::EMPTY, gwclip: Rect::EMPTY, gslot: 0, gslot_list: NONE }
    }
}

const DEFAULT_GROUP: GroupData =
    GroupData { goff: (0, 0), gclip: Rect::EMPTY, gwclip: Rect::EMPTY, gslot: 0, gslot_list: NONE };

pub struct El {
    gen: u32,
    /// Parent slot index (`NONE` for root or detached elements).
    parent: u32,
    node: NodeId,
    children: Vec<u32>,
    layout: Box<Layout>,
    content: Box<Content>,
    visual_extra: Option<Box<VisualExtra>>,
    /// What a text's units are cut from (`.nui` `units`, `timing`, `time`); the doc turns it
    /// into `Visual::units`.
    unit_src: Option<Box<crate::style::UnitSrc>>,
    action: Option<Box<crate::app::Action>>,
    /// What it is to the keyboard and to assistive clients, where written (`set_semantics`).
    semantics: Option<Box<crate::semantics::Semantics>>,
    tag: u64,
    /// The glyph atlas pages its prims show (`text::page_mask`).
    pages: u64,
    /// Atlas page buckets (`Tree::page_els`) that currently list this slot index.
    page_tracked: u64,
    prims: Vec<Prim>,
    visual: VisualHot,
    flags: ElFlags,
    invalid: u8,
    tgt: u32,
    opacity: f32,
    /// The innermost offset group above this element (`NONE`: none), across layers: what its
    /// `abs` and `wclip` are relative to.
    grp: u32,
    /// The offset group whose list holds this element's own item (`NONE`: the target's list).
    lgrp: u32,
    /// The draw list this element owns (index into `Tree::lists`): the canvas's for the root, its
    /// own for a layer or an offset group; `NONE` otherwise.
    own: u32,
    /// Where the element's own item sits in its draw list.
    slot: u32,
    slot_list: u32,
    text_margin: i32,
    translate: (f32, f32),
    scroll: (f32, f32),
    size: (f32, f32),
    abs: Rect,
    wclip: Rect,
    trect: Rect,
    tclip: Rect,
    local: Rect,
    painted: Rect,
}

/// Reading an element. Every write goes through a `Tree` setter, which knows what the change
/// invalidates (layout, paint, a composite, the bindings that read units).
impl El {
    #[inline]
    pub(crate) fn alive(&self) -> bool {
        self.flags.has(F_ALIVE)
    }
    #[inline]
    pub(crate) fn hidden(&self) -> bool {
        self.flags.has(F_HIDDEN)
    }
    #[inline]
    pub(crate) fn ring(&self) -> bool {
        self.flags.has(F_RING)
    }
    #[inline]
    pub(crate) fn group(&self) -> bool {
        self.flags.has(F_GROUP)
    }
    #[inline]
    pub(crate) fn text_pending(&self) -> bool {
        self.flags.has(F_TEXT_PENDING)
    }
    #[inline]
    pub(crate) fn draws_images(&self) -> bool {
        self.flags.has(F_DRAWS_IMAGES)
    }
    #[inline]
    pub(crate) fn loc_override(&self) -> bool {
        self.flags.has(F_LOC_OVERRIDE)
    }
    #[inline]
    pub(crate) fn loc_tracked(&self) -> bool {
        self.flags.has(F_LOC_TRACKED)
    }
    #[inline]
    pub(crate) fn definite_w(&self) -> bool {
        self.flags.has(F_DEF_W)
    }
    #[inline]
    pub(crate) fn definite_h(&self) -> bool {
        self.flags.has(F_DEF_H)
    }
    #[inline]
    pub(crate) fn in_baseline(&self) -> bool {
        self.flags.has(F_IN_BASELINE)
    }
    #[inline]
    pub(crate) fn may_shrink_main(&self) -> bool {
        self.flags.has(F_MAY_SHRINK_MAIN)
    }
    #[inline]
    pub(crate) fn vis_visible(&self) -> bool {
        self.flags.has(F_VIS_VISIBLE)
    }
    #[inline]
    pub(crate) fn vis_hit(&self) -> bool {
        self.flags.has(F_VIS_HIT)
    }
    #[inline]
    pub(crate) fn vis_clip(&self) -> bool {
        self.flags.has(F_VIS_CLIP)
    }
    #[inline]
    pub(crate) fn vis_underline_hover(&self) -> bool {
        self.flags.has(F_VIS_UNDERLINE_HOVER)
    }
    #[inline]
    pub(crate) fn has_material(&self) -> bool {
        self.visual_extra.as_ref().is_some_and(|x| x.material.is_some())
    }
    #[inline]
    pub(crate) fn material(&self) -> Option<Material> {
        self.visual_extra.as_ref().and_then(|x| x.material)
    }
    #[inline]
    pub(crate) fn shadow(&self) -> Option<Shadow> {
        self.visual_extra.as_ref().and_then(|x| x.shadow)
    }
    #[inline]
    pub(crate) fn plate(&self) -> Option<[f32; 4]> {
        self.visual_extra.as_ref().and_then(|x| x.plate)
    }
    pub fn layout(&self) -> &Layout {
        &self.layout
    }
    /// Reconstructs the full `Visual` view from inline hot fields and optional cold storage.
    pub fn visual(&self) -> Visual {
        let h = &self.visual;
        let x = self.visual_extra.as_deref();
        Visual {
            bg: h.bg,
            bg_hover: x.and_then(|e| e.bg_hover),
            bg_press: x.and_then(|e| e.bg_press),
            bg_lit: x.and_then(|e| e.bg_lit),
            bg_lit_press: x.and_then(|e| e.bg_lit_press),
            bg_focus: x.and_then(|e| e.bg_focus),
            border_focus: x.and_then(|e| e.border_focus),
            underline: x.and_then(|e| e.underline),
            underline_focus: x.and_then(|e| e.underline_focus),
            border: h.border,
            border_color: h.border_color,
            radius: h.radius,
            square: h.square,
            plate: x.and_then(|e| e.plate),
            shadow: x.and_then(|e| e.shadow),
            material: x.and_then(|e| e.material),
            fg: h.fg,
            fg_hover: x.and_then(|e| e.fg_hover),
            fg_disabled: x.and_then(|e| e.fg_disabled),
            fg_off: x.and_then(|e| e.fg_off),
            opacity: h.opacity,
            clip: self.flags.has(F_VIS_CLIP),
            cursor: h.cursor,
            visible: self.flags.has(F_VIS_VISIBLE),
            hit: self.flags.has(F_VIS_HIT),
            scale: h.scale,
            scale_x: h.scale_x,
            underline_hover: self.flags.has(F_VIS_UNDERLINE_HOVER),
            sweep: x.and_then(|e| e.sweep),
            sweep_fg: x.map_or([1.0; 4], |e| e.sweep_fg),
            units: x.and_then(|e| e.units.clone()),
            text_rotate: x.map_or(0.0, |e| e.text_rotate),
            text_origin: x.map_or([0.0; 2], |e| e.text_origin),
        }
    }
    fn apply_visual(&mut self, v: Visual) {
        let (hot, extra, bits) = split_visual(v);
        self.visual = hot;
        self.flags.0 = (self.flags.0 & !VIS_FLAG_MASK) | bits;
        match (self.visual_extra.as_mut(), extra) {
            (Some(slot), Some(new)) => **slot = *new,
            (_, next) => self.visual_extra = next,
        }
    }
    pub fn content(&self) -> &Content {
        &self.content
    }
    /// The app's number for the element (`Tree::set_tag`): a row index, a lyric line.
    pub fn tag(&self) -> u64 {
        self.tag
    }
    /// What a text's units are cut from (`Tree::set_unit_src`).
    pub fn unit_src(&self) -> Option<&crate::style::UnitSrc> {
        self.unit_src.as_deref()
    }
    pub fn action(&self) -> Option<&crate::app::Action> {
        self.action.as_deref()
    }
    /// What is written of its semantics (`Tree::set_semantics`).
    pub fn semantics(&self) -> Option<&crate::semantics::Semantics> {
        self.semantics.as_deref()
    }
    /// Its written role, if any.
    pub fn role(&self) -> Option<crate::semantics::Role> {
        self.semantics.as_ref().and_then(|s| s.role)
    }
    pub fn hovered(&self) -> bool {
        self.flags.has(F_HOVERED)
    }
    pub fn focused(&self) -> bool {
        self.flags.has(F_FOCUSED)
    }
    pub fn pressed(&self) -> bool {
        self.flags.has(F_PRESSED)
    }
    pub fn lit(&self) -> bool {
        self.flags.has(F_LIT)
    }
    pub fn disabled(&self) -> bool {
        self.flags.has(F_DISABLED)
    }
    pub fn off(&self) -> bool {
        self.flags.has(F_OFF)
    }
    pub fn hover_events(&self) -> bool {
        self.flags.has(F_HOVER_EVENTS)
    }
    pub fn press_events(&self) -> bool {
        self.flags.has(F_PRESS_EVENTS)
    }
    pub fn wheel_events(&self) -> bool {
        self.flags.has(F_WHEEL_EVENTS)
    }
    pub fn drag_events(&self) -> bool {
        self.flags.has(F_DRAG_EVENTS)
    }
    /// A finger moved over it or its content pans it (`Event::Scroll`).
    pub fn scroll_events(&self) -> bool {
        self.flags.has(F_SCROLL_EVENTS)
    }
    /// How a finger drags it, when it hears drags.
    pub fn touch_drag(&self) -> TouchDrag {
        self.flags.touch_drag()
    }
    pub fn editable(&self) -> bool {
        self.flags.has(F_EDITABLE)
    }
    pub fn promoted(&self) -> bool {
        self.flags.has(F_PROMOTED)
    }
    /// The offset `Tree::set_translate` gave it (dips).
    pub fn translate(&self) -> (f32, f32) {
        self.translate
    }
    /// Its children's scroll offset (`Tree::set_scroll`, dips).
    pub fn scroll(&self) -> (f32, f32) {
        self.scroll
    }
}

/// An element's interaction state: each one restyles the element (`Tree::set_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Hovered,
    Focused,
    Pressed,
    Lit,
    Disabled,
    Off,
}

/// What pointer input an element asks for besides clicks (`.nui` `hover-events` & co.).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listen {
    Hover,
    /// `Event::Pressed` as the left button goes down on it and comes up (or the press is called
    /// off): a look that follows the press with motion of its own (a switch's knob).
    Press,
    Wheel,
    /// `Event::Scroll` as a finger pans it: what scrolls under a wheel scrolls under a finger.
    Scroll,
    Drag,
}

/// How a finger drags a `drag-events` element (`.nui` `touch-drag`). A mouse drags them all
/// alike: its wheel scrolls, so a press that moves is never a scroll.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TouchDrag {
    /// From the press on, any way (`now`): a thumb, a grip, a scrubber.
    #[default]
    Now,
    /// Along x (`x`), a slider: inside a `scroll-events` element a finger moved along y scrolls
    /// that instead.
    X,
    /// Not at all (`none`), a row a mouse sweeps: a finger moved over it scrolls what holds it,
    /// one lifted in place presses and releases it, one held still is a secondary press.
    None,
}

/// Layout-containment bits propagated top-down in `Ctx::lay_flags`.
const LAY_DEF_W: u8 = 1 << 0;
const LAY_DEF_H: u8 = 1 << 1;
const LAY_BASELINE: u8 = 1 << 2;
const LAY_SHRINK_W: u8 = 1 << 3;
const LAY_SHRINK_H: u8 = 1 << 4;

/// What positioning hands an element from its parent.
#[derive(Clone, Copy, PartialEq)]
struct Ctx {
    x: f32,
    y: f32,
    origin: (i32, i32),
    tgt: u32,
    tclip: Rect,
    wclip: Rect,
    opacity: f32,
    hidden: bool,
    lay_flags: u8,
}

const NO_CTX: Ctx = Ctx {
    x: 0.0,
    y: 0.0,
    origin: (0, 0),
    tgt: 0,
    tclip: Rect::EMPTY,
    wclip: Rect::EMPTY,
    opacity: 1.0,
    hidden: false,
    lay_flags: 0,
};

#[derive(Clone, Copy, PartialEq)]
struct PosKey {
    c: Ctx,
    lay: (f32, f32, f32, f32),
}

/// No offset group.
const NONE: u32 = u32::MAX;

/// Draw-list items per BVH leaf.
const CHUNK: usize = 16;

/// Branching factor of the Z-order-preserving bounding volume hierarchy.
const BVH_B: usize = 4;

/// The margin (dips) a non-clipping layer keeps around its element.
const LAYER_PAD: f32 = 16.0;

struct Layer {
    w: i32,
    h: i32,
    depth: u32,
    damage: Damage,
    allocated: bool,
}

/// Conservative bounding rectangles for a draw-list leaf or internal BVH node.
/// `paint` and `pending` are in the list's target space; `hit` is in the list's offset-group space.
#[derive(Clone, Copy, Default)]
struct BvhBounds {
    paint: Rect,
    hit: Rect,
    pending: Rect,
}

impl BvhBounds {
    #[inline]
    fn union_in_place(&mut self, o: &BvhBounds) {
        self.paint = self.paint.union(&o.paint);
        self.hit = self.hit.union(&o.hit);
        self.pending = self.pending.union(&o.pending);
    }
}

/// Whether a draw list's BVH needs refitting or a full rebuild.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BvhDirty {
    #[default]
    Clean,
    Partial {
        hit: bool,
    },
    Full,
}

/// SoA storage for a BVH level: `paint`, `hit`, and `pending` sit in separate tight arrays so
/// single-purpose traversals load only the bounds they test.
#[derive(Default)]
struct BvhLevel {
    paint: Vec<Rect>,
    hit: Vec<Rect>,
    pending: Vec<Rect>,
}

impl BvhLevel {
    #[inline]
    fn len(&self) -> usize {
        self.paint.len()
    }
    #[inline]
    fn is_empty(&self) -> bool {
        self.paint.is_empty()
    }
    fn clear(&mut self) {
        self.paint.clear();
        self.hit.clear();
        self.pending.clear();
    }
    fn resize(&mut self, n: usize) {
        self.paint.resize(n, Rect::EMPTY);
        self.hit.resize(n, Rect::EMPTY);
        self.pending.resize(n, Rect::EMPTY);
    }
    #[inline]
    fn set(&mut self, i: usize, b: BvhBounds) {
        self.paint[i] = b.paint;
        self.hit[i] = b.hit;
        self.pending[i] = b.pending;
    }
    #[inline]
    fn get(&self, i: usize) -> BvhBounds {
        BvhBounds { paint: self.paint[i], hit: self.hit[i], pending: self.pending[i] }
    }
    #[inline]
    fn union_range(&self, start: usize, end: usize) -> BvhBounds {
        let mut paint = self.paint[start];
        let mut hit = self.hit[start];
        let mut pending = self.pending[start];
        for j in (start + 1)..end {
            paint = paint.union(&self.paint[j]);
            hit = hit.union(&self.hit[j]);
            pending = pending.union(&self.pending[j]);
        }
        BvhBounds { paint, hit, pending }
    }
}

/// A draw list (the canvas's, a layer's, an offset group's content) with a 4-ary bounding volume
/// hierarchy over its paint-ordered items: `collect`, `reveal_text`, and `hit`/`hits` prune whole
/// subtrees in O(log N + k) while preserving exact paint/z-order.
struct List {
    items: Vec<Item>,
    leaves: BvhLevel,
    leaf_dirty: Vec<bool>,
    /// Internal pyramid levels above `leaves`, bottom-up (`levels[n_levels - 1]` has length 1).
    levels: Vec<BvhLevel>,
    n_levels: usize,
    /// Leaf indices dirtied since the last refit (deduplicated via `leaf_dirty`).
    dirty_leaves: Vec<u32>,
    root: BvhBounds,
    bvh: BvhDirty,
    /// Enclosing draw list and item slot (`NONE` for the canvas root list).
    parent_list: u32,
    parent_slot: u32,
}

impl Default for List {
    fn default() -> Self {
        List {
            items: Vec::new(),
            leaves: BvhLevel::default(),
            leaf_dirty: Vec::new(),
            levels: Vec::new(),
            n_levels: 0,
            dirty_leaves: Vec::new(),
            root: BvhBounds::default(),
            bvh: BvhDirty::Clean,
            parent_list: NONE,
            parent_slot: 0,
        }
    }
}

impl List {
    /// Sizes the BVH pyramid for `self.items` and marks all leaves for an initial build.
    fn reset_bvh(&mut self) {
        let n_leaves = self.items.len().div_ceil(CHUNK);
        self.leaves.clear();
        self.leaves.resize(n_leaves);
        self.leaf_dirty.clear();
        self.leaf_dirty.resize(n_leaves, true);
        self.dirty_leaves.clear();
        let mut cur_len = n_leaves;
        let mut lv = 0;
        while cur_len > 1 {
            let next_len = cur_len.div_ceil(BVH_B);
            if lv == self.levels.len() {
                self.levels.push(BvhLevel::default());
            }
            self.levels[lv].clear();
            self.levels[lv].resize(next_len);
            cur_len = next_len;
            lv += 1;
        }
        for v in &mut self.levels[lv..] {
            v.clear();
        }
        self.n_levels = lv;
        self.root = BvhBounds::default();
        self.bvh = if n_leaves > 0 { BvhDirty::Full } else { BvhDirty::Clean };
    }

    /// Clears contents while keeping heap capacities for the next rebuild.
    fn clear_storage(&mut self) {
        self.items.clear();
        self.leaves.clear();
        self.leaf_dirty.clear();
        self.dirty_leaves.clear();
        for v in &mut self.levels {
            v.clear();
        }
        self.n_levels = 0;
        self.root = BvhBounds::default();
        self.bvh = BvhDirty::Clean;
        self.parent_list = NONE;
        self.parent_slot = 0;
    }
}

#[derive(Clone, Copy)]
enum Item {
    El(u32),
    Layer(u32),
    /// An offset group's content: its own list, drawn moved by its `goff`.
    Group(u32),
}

/// How long a window size must hold before the backend gives back what a larger size used.
const TRIM_AFTER: f64 = 0.5;

/// How long an image keeps its texture while no shown element draws it (every element drawing
/// it hidden or gone, its handle kept elsewhere: an app's cache, a hidden page).
const IMAGE_KEEP: f64 = 10.0;
/// A deadline the tree serves itself, on the host clock.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Deadline {
    #[default]
    Off,
    Armed(f64),
    Due,
}

impl Deadline {
    /// Set to `at` (or cleared), not due.
    fn set(&mut self, at: Option<f64>) {
        *self = at.map_or(Deadline::Off, Deadline::Armed);
    }
    /// When it is, while it has not come.
    fn pending(&self) -> Option<f64> {
        match *self {
            Deadline::Armed(t) => Some(t),
            Deadline::Off | Deadline::Due => None,
        }
    }
    /// It is due once `now` reached it.
    fn serve(&mut self, now: f64) {
        if let Deadline::Armed(t) = *self {
            if now >= t {
                *self = Deadline::Due;
            }
        }
    }
    /// Whether it is due right now.
    fn is_due(&self) -> bool {
        matches!(*self, Deadline::Due)
    }
    /// Whether it was due; no longer.
    fn take_due(&mut self) -> bool {
        if matches!(*self, Deadline::Due) {
            *self = Deadline::Off;
            true
        } else {
            false
        }
    }
}

/// An image some element drew, and who draws it.
struct ImageUse {
    /// Weak: the handles in element content (and the app's own) keep an image; the first frame
    /// after the last one goes frees its texture.
    weak: crate::image::WeakImage,
    /// Elements that recorded it; checked against their content when the image is looked at.
    users: Vec<u32>,
    /// Since when no shown element draws it (host clock).
    unshown_since: Option<f64>,
}

pub struct Tree {
    els: Vec<El>,
    /// Cold positioning state indexed 1-to-1 with `els`.
    pos: Vec<PosSlot>,
    /// Sparse state for promoted layers (keyed by slot index).
    promoted: HashMap<u32, PromotedData>,
    /// Sparse state for offset groups (keyed by slot index).
    groups: HashMap<u32, GroupData>,
    /// What a dead id reads (`el`): an element with nothing in it, belonging nowhere.
    dead: El,
    free: Vec<u32>,
    taffy: TaffyTree<u32>,
    root: Id,
    /// Physical pixels per dip.
    scale: f32,
    w: i32,
    h: i32,
    clear: Color,
    /// A 1-px line around the window, over everything (a host's window edge where the system
    /// draws none: Windows 10, X11). None while maximized or fullscreen.
    frame_stroke: Option<Color>,
    text: Text,
    /// Per-atlas-page lists of element slots holding glyphs on that page: eviction repaints only
    /// affected elements instead of scanning the whole tree.
    page_els: [Vec<u32>; 64],
    layers: BTreeMap<u32, Layer>,
    /// The draw lists, by index (`El::own`, `slot_list`): the first `n_lists` are the current
    /// ones; the rest keep their capacity for the next rebuild.
    lists: Vec<List>,
    n_lists: usize,
    order: Vec<u32>,
    structure: bool,
    layout_dirty: bool,
    /// True when pending layout changes require a full layout from `root`.
    full_layout: bool,
    /// Relayout-boundary subtrees queued for isolated layout.
    sub_layouts: Vec<u32>,
    /// Elements whose `loc_override` was set by a subtree layout (drained on full layout).
    sub_loc_nodes: Vec<u32>,
    /// Scratch buffer for `pos_dirty` roots outside queued subtree boundaries.
    pos_outside: Vec<u32>,
    pos_dirty: Vec<u32>,
    /// Elements whose layout inputs changed since the last layout (style, content measure,
    /// children); `touch_all` when every element's did (a rescale).
    touched: Vec<u32>,
    touch_all: bool,
    /// During a post-layout positioning: elements on a changed path (empty: walk everything).
    on_path: Vec<u32>,
    path_gen: u32,
    walk_all: bool,
    /// Elements with a material (rebuilt with the draw lists): a frame widens damage around
    /// these only, instead of scanning every element.
    materials: Vec<u32>,
    changed: Vec<u32>,
    /// The elements this frame's paint handled (the damage audit skips them).
    audit_fresh: Vec<u32>,
    damage: Damage,
    resized: bool,
    /// When a settled resize trims the backend (host clock), and whether that time has come.
    trim: Deadline,
    /// The window needs its retained pixels presented again, not re-rasterized.
    exposed: bool,
    freed_layers: Vec<u32>,
    /// Images some element drew, by texture id: the ones with a texture on the backend. A
    /// texture goes the frame after its image's last handle does, or `IMAGE_KEEP` after the
    /// last shown element drawing it was hidden or removed (`look_at_images`); an element that
    /// records it again uploads it again. A map, not a slot vector: image ids are process-wide
    /// and never reused (a texture is freed a frame after its image goes, so a reused id could
    /// name two textures at once).
    images: HashMap<u32, ImageUse>,
    image_uploads: Vec<u32>,
    /// An element drawing an image was recorded again or removed since the images were last
    /// looked at.
    images_moved: bool,
    /// When an image no shown element draws may lose its texture (host clock; served by the
    /// first turn after it, never a wake of its own), and whether that time has come.
    image_free: Deadline,
    /// The host's wake, for a backend that makes an image's texture off the UI thread
    /// (`Backend::image_make`); `None` (no host) makes them at once.
    pub(crate) image_wake: Option<crate::render::primitive::Wake>,
    /// Scratch for `Backend::images_made`.
    images_made: Vec<u32>,
    /// Bumped by every `remove`: `Ui` drops its state for dead elements when it moved.
    pub(crate) removal_version: u64,
    /// Bumped when an element's `unit_src` changes.
    pub(crate) unit_version: u64,
    anims: Vec<Anim>,
    /// Elements on their way out (`exit(.., Then::Hide)`) and when they go.
    leaving: Vec<(Id, f64)>,
    pub(crate) stats: FrameStats,
    last: FrameStats,
    scratch: Vec<Draw>,
    /// Layers, innermost first (rebuilt with the draw lists).
    layer_order: Vec<u32>,
    layer_rects: Vec<Rect>,
    /// Around each material, what it samples (`widen_for_materials`).
    reach: Vec<Rect>,
    /// `image::DROP_VERSION` when the registry was last checked for images that went.
    seen_drop_version: u64,
    /// Some shown layer may hold damage (set by damaging a layer, cleared by a frame).
    layer_work: bool,
    /// What the last frame drew (window pixels); kept, not allocated each frame.
    pub(crate) drawn: Vec<Rect>,
    /// Bumped by every layout and structure change: where elements are may have changed
    /// without anything being drawn under the pointer.
    pub(crate) geometry_version: u64,
    /// Positioning's walk (kept, not allocated each frame).
    pos_stack: Vec<(u32, Ctx)>,
    /// A subtree walk's stack (`kill`, `subtree_paint`, `set_disabled`, `make_group`; kept).
    walk: Vec<u32>,
    /// The elements whose accessibility node may have changed since the last look, while an
    /// assistive client has the tree (`access`); `None` (and nothing kept) until one asks.
    access: Option<Vec<u32>>,
    /// `rebuild_lists`' walk and the layers it met with their depths (kept).
    build_stack: Vec<(u32, u32, u32, u32, u32)>,
    seen_layers: Vec<(u32, u32)>,
    /// Layouts run since the tree was made (`NOVAUI_TRACE`: layouts per turn).
    pub(crate) layout_version: u64,
    /// Hit tests asked, and elements they visited, since the tree was made.
    pub(crate) hit_tests: std::cell::Cell<u64>,
    pub(crate) hit_visits: std::cell::Cell<u64>,
    /// Labels and damage reasons (debug builds: the inspector's).
    #[cfg(any(debug_assertions, test))]
    dev: crate::dev::TreeDev,
}

/// Taffy reports only node ids it does not know. The tree makes and frees every node itself, so
/// an error is a bug here: it fails debug builds and is skipped in release.
#[track_caller]
fn taffy_ok<T>(r: taffy::TaffyResult<T>) {
    debug_assert!(r.is_ok(), "taffy: {:?}", r.err());
}

/// An element in a contract's message: its content and its tag.
fn what(e: &El) -> String {
    let content = match e.content.as_ref() {
        Content::None => "box".to_string(),
        Content::Text(t) => format!("text {:?}", t.text),
        Content::Icon(_) => "icon".to_string(),
        Content::Path(_) => "path".to_string(),
        Content::Image(_) | Content::ImageCrossfade(_) => "image".to_string(),
        Content::Effect(..) => "effect".to_string(),
    };
    format!("{content}, tag {}", e.tag)
}

fn px(v: f32, s: f32) -> i32 {
    (v * s).round() as i32
}

/// The keyboard focus visual around `r` (WinUI's: a 2 dip ring in `focus-stroke-outer` whose
/// outer edge stands 3 dips out, and a 1 dip ring in `focus-stroke-inner` inside it), its corners
/// following the element's `radius` (px).
fn focus_visual(r: Rect, radius: f32, s: f32, out: &mut Vec<Prim>) {
    let outer = crate::theme::color("focus-stroke-outer").unwrap_or(argb(0xFFFFFFFF));
    let inner = crate::theme::color("focus-stroke-inner").unwrap_or(argb(0xB3000000));
    let (out_at, thick, thin) = (px(3.0, s).max(2), px(2.0, s).max(1), px(1.0, s).max(1));
    for (at, th, c) in [(out_at, thick, outer), (out_at - thick, thin, inner)] {
        if c[3] > 0.0 {
            out.push(Prim::Quad {
                rect: r.inflate(at),
                radius: if radius > 0.0 { radius + at as f32 } else { 0.0 },
                square: 0,
                fill: TRANSPARENT,
                border: th as f32,
                border_color: c,
            });
        }
    }
}

fn plate_rect(plate: Option<[f32; 4]>, box_rect: Rect, scale: f32) -> Rect {
    plate.map_or(box_rect, |[x, y, w, h]| {
        Rect::new(
            box_rect.x + px(x, scale),
            box_rect.y + px(y, scale),
            px(x + w, scale) - px(x, scale),
            px(y + h, scale) - px(y, scale),
        )
    })
}

impl Tree {
    /// The root element (the window's content box).
    pub fn root(&self) -> Id {
        self.root
    }

    /// Physical pixels per dip.
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// The window's size in physical pixels (`resize`).
    pub fn window_size(&self) -> (i32, i32) {
        (self.w, self.h)
    }

    /// What the window shows where no element paints.
    pub fn clear(&self) -> Color {
        self.clear
    }

    /// Sets the clear colour; the whole window is drawn again when it changed.
    pub fn set_clear(&mut self, c: Color) {
        if self.clear != c {
            self.clear = c;
            self.damage_window();
        }
    }

    /// Text shaping and measuring (its caches are the tree's). The fallback font is the
    /// tree's to change (`set_font`): every text is measured again with it.
    pub fn text(&self) -> &Text {
        &self.text
    }
    pub fn text_mut(&mut self) -> &mut Text {
        &mut self.text
    }

    /// What the last frame did (`FrameStats`).
    pub fn last(&self) -> FrameStats {
        self.last
    }

    /// Sizes of the growable tables (leak checks): element slots, live elements, free slots,
    /// layers, draw lists, images, animations, taffy nodes.
    pub fn sizes(&self) -> [usize; 8] {
        [
            self.els.len(),
            self.els.iter().filter(|e| e.alive()).count(),
            self.free.len(),
            self.layers.len(),
            self.lists[..self.n_lists].iter().map(|l| l.items.len()).sum(),
            self.images.len(),
            self.anims.len(),
            self.taffy.total_node_count(),
        ]
    }
    pub fn new(w: i32, h: i32, scale: f32) -> Self {
        let mut taffy = TaffyTree::new();
        taffy.disable_rounding();
        let mut dead = El::blank(NodeId::from(u64::MAX), Layout::default(), Visual::default(), Content::None);
        dead.flags.set(F_ALIVE, false);
        let mut t = Tree {
            els: Vec::new(),
            pos: Vec::new(),
            promoted: HashMap::default(),
            groups: HashMap::default(),
            dead,
            free: Vec::new(),
            taffy,
            root: Id { idx: 0, gen: 0 },
            scale,
            w,
            h,
            clear: rgb(0, 0, 0),
            frame_stroke: None,
            text: Text::new(),
            page_els: std::array::from_fn(|_| Vec::new()),
            layers: BTreeMap::new(),
            lists: Vec::new(),
            n_lists: 0,
            order: Vec::new(),
            structure: true,
            layout_dirty: true,
            full_layout: true,
            sub_layouts: Vec::new(),
            sub_loc_nodes: Vec::new(),
            pos_outside: Vec::new(),
            pos_dirty: Vec::new(),
            touched: Vec::new(),
            touch_all: true,
            on_path: Vec::new(),
            path_gen: 0,
            walk_all: false,
            materials: Vec::new(),
            changed: Vec::new(),
            audit_fresh: Vec::new(),
            damage: Damage::default(),
            resized: true,
            trim: Deadline::default(),
            exposed: false,
            freed_layers: Vec::new(),
            images: HashMap::default(),
            image_uploads: Vec::new(),
            images_moved: false,
            image_free: Deadline::default(),
            image_wake: None,
            images_made: Vec::new(),
            removal_version: 0,
            unit_version: 0,
            anims: Vec::new(),
            leaving: Vec::new(),
            stats: FrameStats::default(),
            last: FrameStats::default(),
            scratch: Vec::new(),
            pos_stack: Vec::new(),
            walk: Vec::new(),
            access: None,
            build_stack: Vec::new(),
            seen_layers: Vec::new(),
            drawn: Vec::new(),
            seen_drop_version: u64::MAX,
            layer_order: Vec::new(),
            layer_rects: Vec::new(),
            reach: Vec::new(),
            layer_work: false,
            geometry_version: 0,
            layout_version: 0,
            hit_tests: std::cell::Cell::new(0),
            hit_visits: std::cell::Cell::new(0),
            #[cfg(any(debug_assertions, test))]
            dev: Default::default(),
        };
        let root = t.alloc(
            Layout { width: Len::Pct(100.0), height: Len::Pct(100.0), ..Default::default() },
            Visual::default(),
            Content::None,
        );
        t.root = root;
        // A new target has no valid pixels, even where no element paints. Establish the
        // clear-color invariant before incremental damage can expose a previously unused area.
        t.damage.add(Rect::new(0, 0, w, h));
        t
    }

    // ---- structure ------------------------------------------------------------------------

    fn alloc(&mut self, layout: Layout, visual: Visual, content: Content) -> Id {
        let node = self.taffy.new_leaf(layout.to_taffy()).expect("taffy");
        let idx = match self.free.pop() {
            Some(i) => {
                let slot = &mut self.els[i as usize];
                let gen = slot.gen + 1;
                let mut children = std::mem::take(&mut slot.children);
                children.clear();
                let mut prims = std::mem::take(&mut slot.prims);
                prims.clear();
                let mut lay_box = std::mem::replace(&mut slot.layout, Box::new(Layout::default()));
                *lay_box = layout;
                let mut con_box = std::mem::replace(&mut slot.content, Box::new(Content::None));
                *con_box = content;
                // Keep `page_tracked` and `loc_tracked` across slot reuse so each slot appears
                // at most once in `page_els` / `sub_loc_nodes` until drained.
                let page_tracked = slot.page_tracked;
                let loc_tracked = slot.loc_tracked();
                let (hot, extra, vis_bits) = split_visual(visual);
                let mut flags = ElFlags(F_ALIVE | vis_bits);
                flags.set(F_LOC_TRACKED, loc_tracked);
                *slot = El {
                    gen,
                    parent: NONE,
                    node,
                    children,
                    layout: lay_box,
                    content: con_box,
                    visual_extra: extra,
                    unit_src: None,
                    action: None,
                    semantics: None,
                    tag: 0,
                    pages: 0,
                    page_tracked,
                    prims,
                    visual: hot,
                    flags,
                    invalid: PAINT,
                    tgt: 0,
                    opacity: 1.0,
                    grp: NONE,
                    lgrp: NONE,
                    own: NONE,
                    slot: 0,
                    slot_list: u32::MAX,
                    text_margin: 0,
                    translate: (0.0, 0.0),
                    scroll: (0.0, 0.0),
                    size: (0.0, 0.0),
                    abs: Rect::EMPTY,
                    wclip: Rect::HUGE,
                    trect: Rect::EMPTY,
                    tclip: Rect::HUGE,
                    local: Rect::EMPTY,
                    painted: Rect::EMPTY,
                };
                self.pos[i as usize] = PosSlot::default();
                i
            }
            None => {
                let el = El::blank(node, layout, visual, content);
                self.els.push(el);
                self.pos.push(PosSlot::default());
                (self.els.len() - 1) as u32
            }
        };
        taffy_ok(self.taffy.set_node_context(node, Some(idx)));
        self.changed.push(idx);
        self.access_touch(idx);
        Id { idx, gen: self.els[idx as usize].gen }
    }

    pub fn alive(&self, id: Id) -> bool {
        self.slot(id).is_some()
    }

    /// The slot of a live element: the one checked way from an `Id` to its element. A dead id
    /// (removed, its slot maybe reused since) has none, so every public entry reads it as empty
    /// and changes nothing.
    #[inline]
    fn slot(&self, id: Id) -> Option<u32> {
        self.els.get(id.idx as usize).is_some_and(|e| e.alive() && e.gen == id.gen).then_some(id.idx)
    }

    #[inline]
    fn promoted_of(&self, i: u32) -> &PromotedData {
        self.promoted.get(&i).unwrap_or(&DEFAULT_PROMOTED)
    }

    #[inline]
    fn group_of(&self, i: u32) -> &GroupData {
        self.groups.get(&i).unwrap_or(&DEFAULT_GROUP)
    }

    pub(crate) fn id_of(&self, idx: u32) -> Id {
        Id { idx, gen: self.els[idx as usize].gen }
    }

    /// The live element `Id::to_bits` gave `bits`, if it is still alive.
    pub(crate) fn id_from_bits(&self, bits: u64) -> Option<Id> {
        let id = Id { idx: bits as u32, gen: (bits >> 32) as u32 };
        self.alive(id).then_some(id)
    }

    // ---- accessibility --------------------------------------------------------------------

    /// Starts (or stops) keeping the elements whose accessibility node may change (`access`).
    pub(crate) fn access_track(&mut self, on: bool) {
        self.access = on.then(Vec::new);
    }

    /// Marks the window root as changed for accessibility clients (e.g. title updates).
    pub(crate) fn access_touch_root(&mut self) {
        self.access_touch(self.root.idx);
    }

    /// Element `i` may look different to an assistive client: what it shows, where, its
    /// children, what it does.
    #[inline]
    fn access_touch(&mut self, i: u32) {
        if let Some(t) = &mut self.access {
            t.push(i);
        }
    }

    /// The live elements touched since the last call, once each.
    pub(crate) fn access_touched(&mut self) -> Vec<Id> {
        let Some(t) = &mut self.access else { return Vec::new() };
        let mut t = std::mem::take(t);
        t.sort_unstable();
        t.dedup();
        t.into_iter().map(|i| self.id_of(i)).filter(|&id| self.alive(id)).collect()
    }

    /// An offset group: its content moves by its offset (`access_box`).
    pub(crate) fn access_group(&self, id: Id) -> bool {
        self.slot(id).is_some_and(|i| self.els[i as usize].group() && !self.els[i as usize].promoted())
    }

    /// Its box (px) in its offset group's content space, and, for a group, the offset its own
    /// content is moved by (`win_off`).
    pub(crate) fn access_box(&self, id: Id) -> (Rect, Option<(i32, i32)>) {
        let Some(i) = self.slot(id) else { return (Rect::EMPTY, None) };
        let e = &self.els[i as usize];
        (e.abs, self.access_group(id).then(|| self.group_of(i).goff))
    }

    /// The element's parent; `None` for the root and for a dead id.
    pub fn parent(&self, id: Id) -> Option<Id> {
        let i = self.slot(id)?;
        let p = self.els[i as usize].parent;
        (p != NONE).then(|| self.id_of(p))
    }

    /// The element; a dead id reads as an empty one (default layout, visual and content, no
    /// children, no parent).
    pub fn el(&self, id: Id) -> &El {
        match self.slot(id) {
            Some(i) => &self.els[i as usize],
            None => &self.dead,
        }
    }

    /// Appends a new element as the last child of `parent`. Under a dead parent nothing is
    /// made: the id returned is dead.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn add(&mut self, parent: Id, layout: Layout, visual: Visual, content: Content) -> Id {
        self.insert_at(parent, None, layout, visual, content)
    }

    /// Inserts a new element as child `at` of `parent` (`add`'s rules).
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn insert(&mut self, parent: Id, at: usize, layout: Layout, visual: Visual, content: Content) -> Id {
        self.insert_at(parent, Some(at), layout, visual, content)
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    fn insert_at(&mut self, parent: Id, at: Option<usize>, layout: Layout, visual: Visual, content: Content) -> Id {
        let Some(p) = self.slot(parent) else {
            return Id { idx: u32::MAX, gen: 0 };
        };
        let id = self.alloc(layout, visual, content);
        self.attach(p, id, at);
        self.why(id.idx, "made");
        id
    }

    fn attach(&mut self, p: u32, id: Id, at: Option<usize>) {
        self.els[id.idx as usize].parent = p;
        let at = at.unwrap_or(self.els[p as usize].children.len()).min(self.els[p as usize].children.len());
        self.els[p as usize].children.insert(at, id.idx);
        let (pn, n) = (self.els[p as usize].node, self.els[id.idx as usize].node);
        taffy_ok(self.taffy.insert_child_at_index(pn, at, n));
        self.children_changed(p);
    }

    /// Removes `id` and its subtree; their pixels are damaged.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn remove(&mut self, id: Id) {
        if !self.alive(id) || id == self.root {
            return;
        }
        let idx = id.idx;
        let p = self.els[idx as usize].parent;
        if p != NONE {
            self.why(p, "child removed");
            self.els[p as usize].children.retain(|&c| c != idx);
            let (pn, n) = (self.els[p as usize].node, self.els[idx as usize].node);
            taffy_ok(self.taffy.remove_child(pn, n));
            self.touch_children(p);
            self.access_touch(p);
        } else {
            self.full_layout = true;
        }
        self.kill(idx);
    }

    /// Frees the detached subtree at `idx`: its elements die, their pixels are damaged.
    fn kill(&mut self, idx: u32) {
        let mut stack = std::mem::take(&mut self.walk);
        stack.clear();
        stack.push(idx);
        while let Some(i) = stack.pop() {
            stack.extend(self.els[i as usize].children.iter().copied());
            let e = &mut self.els[i as usize];
            let promoted = e.promoted();
            let node = e.node;
            let pages = std::mem::take(&mut e.pages);
            let had_images = e.draws_images();
            e.flags.set(F_ALIVE, false);
            e.flags.set(F_DRAWS_IMAGES, false);
            e.flags.set(F_PROMOTED, false);
            e.flags.set(F_GROUP, false);
            e.parent = NONE;
            e.children.clear();
            e.action = None;
            e.semantics = None;
            e.visual_extra = None;
            // Content may hold image handles: a dead element keeps none alive.
            *e.content = Content::None;
            self.images_moved |= had_images;
            self.text.repage(pages, 0);
            taffy_ok(self.taffy.remove(node));
            self.damage_own(i);
            if promoted {
                self.damage_comp(i);
                self.free_layer(i);
                self.promoted.remove(&i);
            }
            self.groups.remove(&i);
            self.free.push(i);
        }
        self.walk = stack;
        let els = &self.els;
        self.anims.retain(|a| els[a.el as usize].alive());
        self.leaving.retain(|(l, _)| els[l.idx as usize].alive() && els[l.idx as usize].gen == l.gen);
        self.removal_version += 1;
        self.structure = true;
        self.layout_dirty = true;
    }

    /// Removes all children of `id`.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn clear_children(&mut self, id: Id) {
        if !self.alive(id) || self.els[id.idx as usize].children.is_empty() {
            return;
        }
        let p = id.idx;
        self.why(p, "children removed");
        let mut kids = std::mem::take(&mut self.els[p as usize].children);
        taffy_ok(self.taffy.set_children(self.els[p as usize].node, &[]));
        self.touch_children(p);
        self.access_touch(p);
        for &k in &kids {
            self.kill(k);
        }
        // The parent keeps the vector's room for the children that come next.
        kids.clear();
        self.els[p as usize].children = kids;
    }

    pub fn children(&self, id: Id) -> Vec<Id> {
        self.el(id).children.iter().map(|&c| self.id_of(c)).collect()
    }

    /// Moves child `id` to position `at` among its siblings.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn reorder(&mut self, id: Id, at: usize) {
        let Some(i) = self.slot(id) else { return };
        let p = self.els[i as usize].parent;
        if p == NONE {
            return;
        }
        self.why(p, "children reordered");
        let ch = &mut self.els[p as usize].children;
        ch.retain(|&c| c != i);
        let at = at.min(ch.len());
        ch.insert(at, i);
        let (pn, n) = (self.els[p as usize].node, self.els[i as usize].node);
        taffy_ok(self.taffy.remove_child(pn, n));
        taffy_ok(self.taffy.insert_child_at_index(pn, at, n));
        self.children_changed(p);
        self.subtree_paint(p);
    }

    // ---- images ---------------------------------------------------------------------------

    /// Notes the images element `i` draws: one not yet on the backend is uploaded next frame.
    fn use_images(&mut self, i: u32) {
        let e = &self.els[i as usize];
        let was = e.draws_images();
        let mut has = false;
        for h in e.content.images() {
            has = true;
            let id = h.id();
            match self.images.get_mut(&id) {
                Some(u) if u.weak.alive() => {
                    if !u.users.contains(&i) {
                        u.users.push(i);
                    }
                }
                _ => {
                    self.images.insert(id, ImageUse { weak: h.downgrade(), users: vec![i], unshown_since: None });
                    self.image_uploads.push(id);
                }
            }
        }
        // Drawing an image, or no longer (or hidden, or shown again): who shows which may have
        // changed.
        self.images_moved |= has || was;
        self.els[i as usize].flags.set(F_DRAWS_IMAGES, has);
    }

    /// Which images a shown element draws: one none has drawn for `IMAGE_KEEP` gives its
    /// texture back (an element that records it again uploads it again). Runs when an element
    /// drawing images was recorded or removed, and on the first turn after the next such
    /// deadline; not every frame.
    /// Answers how many it freed.
    fn look_at_images(&mut self, now: f64, be: &mut dyn Backend) -> usize {
        let mut next: Option<f64> = None;
        let mut freed = 0;
        let els = &self.els;
        self.images.retain(|&id, u| {
            u.users.retain(|&i| {
                let e = &els[i as usize];
                e.alive() && e.content.images().any(|h| h.id() == id)
            });
            if u.users.iter().any(|&i| !els[i as usize].hidden()) {
                u.unshown_since = None;
                return true;
            }
            let since = *u.unshown_since.get_or_insert(now);
            if now - since >= IMAGE_KEEP {
                be.image_free(id);
                freed += 1;
                return false;
            }
            next = Some(next.map_or(since + IMAGE_KEEP, |n| n.min(since + IMAGE_KEEP)));
            true
        });
        self.image_free.set(next);
        freed
    }

    /// Elements that draw an image the backend made off the UI thread since the last turn paint
    /// again (`Backend::image_make`): it shows from the frame after it was asked for.
    pub(crate) fn take_made_images(&mut self, be: &mut dyn Backend) {
        let mut made = std::mem::take(&mut self.images_made);
        be.images_made(&mut made);
        // The elements that noted each image (`ImageUse::users`), not a walk of the tree; one whose
        // content changed since draws it no more.
        let mut users = std::mem::take(&mut self.walk);
        for id in made.drain(..) {
            users.clear();
            users.extend(self.images.get(&id).map_or(&[][..], |u| &u.users[..]));
            for &i in &users {
                let e = &self.els[i as usize];
                if e.alive() && e.content.images().any(|h| h.id() == id) {
                    self.flag(i, PAINT);
                }
            }
        }
        self.walk = users;
        self.images_made = made;
    }

    // ---- window ---------------------------------------------------------------------------

    pub fn resize(&mut self, w: i32, h: i32, scale: f32) {
        if (w, h, scale) == (self.w, self.h, self.scale) {
            return;
        }
        let rescale = scale != self.scale;
        self.w = w;
        self.h = h;
        self.scale = scale;
        self.resized = true;
        self.layout_dirty = true;
        self.full_layout = true;
        self.damage.add(Rect::new(0, 0, w, h));
        if rescale {
            self.touch_everything();
        }
    }

    /// Every element is measured, laid out and painted again (a new scale, a new font).
    fn touch_everything(&mut self) {
        self.touch_all = true;
        self.layout_dirty = true;
        self.full_layout = true;
        self.damage_window();
        for i in 0..self.els.len() as u32 {
            if self.els[i as usize].alive() {
                self.flag(i, PAINT);
                let n = self.els[i as usize].node;
                taffy_ok(self.taffy.mark_dirty(n));
            }
        }
    }

    /// Puts an installed family first in the text's fallback order (`Text::set_font`); every
    /// text is measured and drawn again. False, and nothing changes, when it does not load.
    pub fn set_font(&mut self, family: Option<&str>) -> bool {
        if self.text.font() == family {
            return true;
        }
        if !self.text.set_font(family) {
            return false;
        }
        self.touch_everything();
        true
    }

    /// Sets the window-edge line (see `frame_stroke`); the edges are redrawn when it changes.
    pub fn set_frame_stroke(&mut self, c: Option<Color>) {
        if self.frame_stroke != c {
            self.frame_stroke = c;
            let (w, h) = (self.w, self.h);
            for r in
                [Rect::new(0, 0, w, 1), Rect::new(0, h - 1, w, 1), Rect::new(0, 0, 1, h), Rect::new(w - 1, 0, 1, h)]
            {
                self.damage.add(r);
            }
        }
    }

    pub fn expose(&mut self) {
        self.exposed = true;
    }

    /// The window rect of an element, in physical pixels.
    pub fn rect(&self, id: Id) -> Rect {
        if self.alive(id) {
            let e = &self.els[id.idx as usize];
            let (dx, dy) = self.win_off(e.grp);
            e.abs.translate(dx, dy)
        } else {
            Rect::EMPTY
        }
    }

    /// Own painted bounds in window pixels after a frame (not its layout box or descendants).
    /// Useful for paint-only controls such as a scrollbar thumb.
    pub fn painted_rect(&self, id: Id) -> Rect {
        if !self.alive(id) {
            return Rect::EMPTY;
        }
        let e = &self.els[id.idx as usize];
        if e.painted.is_empty() {
            Rect::EMPTY
        } else {
            let (dx, dy) = self.win_off(e.grp);
            e.painted.translate(e.abs.x - e.trect.x + dx, e.abs.y - e.trect.y + dy)
        }
    }

    /// Commit pending layout before reading geometry-dependent application state. No paint,
    /// upload or present occurs here; work is still damage-tracked for the next frame.
    /// CPU time for an application-initiated call belongs to that application's update phase.
    pub fn resolve_layout(&mut self) -> bool {
        let ran = self.resolve_layout_inner();
        if ran && self.n_lists > 0 {
            self.ensure_bounds_list(0);
        }
        ran
    }

    pub(super) fn resolve_layout_inner(&mut self) -> bool {
        if !self.layout_dirty {
            return false;
        }
        crate::sched::laid_out();
        let _layout = crate::sched::enter(crate::sched::Phase::Layout);
        if self.structure {
            self.rebuild_lists();
        }
        if !self.full_layout && !self.touch_all && !self.sub_layouts.is_empty() {
            if self.try_sub_layouts() {
                self.layout_dirty = false;
                self.touched.clear();
                self.sub_layouts.clear();
                self.pos_dirty.clear();
                return true;
            }
            self.full_layout = true;
        }
        self.run_layout();
        self.layout_dirty = false;
        self.full_layout = false;
        self.sub_layouts.clear();
        // Everything whose layout inputs changed, and its ancestors, is walked; elsewhere a
        // subtree whose context and box are as they were is skipped.
        // On the path: `on_path[i] == path_gen` (a new stamp per layout, nothing cleared).
        let gen = self.bump_path_gen();
        self.walk_all = std::mem::take(&mut self.touch_all);
        if !self.walk_all {
            if self.on_path.len() < self.els.len() {
                self.on_path.resize(self.els.len(), 0);
            }
            let n = self.touched.len();
            for k in 0..n + self.pos_dirty.len() {
                let mut i = if k < n { self.touched[k] } else { self.pos_dirty[k - n] };
                while (i as usize) < self.on_path.len() && self.on_path[i as usize] != gen {
                    self.on_path[i as usize] = gen;
                    let p = self.els[i as usize].parent;
                    if p == NONE {
                        break;
                    }
                    i = p;
                }
            }
        }
        self.touched.clear();
        self.pos_dirty.clear();
        self.position(self.root.idx);
        self.bump_path_gen();
        self.walk_all = false;
        true
    }

    /// Element size in dips (after layout).
    pub fn size(&self, id: Id) -> (f32, f32) {
        self.el(id).size
    }

    /// Swaps the icon of an icon element, keeping its size and cut-out (the sheet's).
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_icon(&mut self, id: Id, icon: nova_icons::Icon) {
        if !self.alive(id) {
            return;
        }
        let c = match self.els[id.idx as usize].content.as_ref() {
            Content::Icon(c) if c.icon == icon => return,
            Content::Icon(c) => IconContent { icon, named: true, ..*c },
            _ => IconContent { icon, size: 16.0, cut: None, named: true },
        };
        self.set_content(id, Content::Icon(c));
    }
}

impl El {
    /// A new, live element with nothing set but what it is given.
    fn blank(node: NodeId, layout: Layout, visual: Visual, content: Content) -> El {
        let (hot, extra, vis_bits) = split_visual(visual);
        El {
            gen: 0,
            parent: NONE,
            node,
            children: Vec::new(),
            layout: Box::new(layout),
            content: Box::new(content),
            visual_extra: extra,
            unit_src: None,
            action: None,
            semantics: None,
            tag: 0,
            pages: 0,
            page_tracked: 0,
            prims: Vec::new(),
            visual: hot,
            flags: ElFlags(F_ALIVE | vis_bits),
            invalid: PAINT,
            tgt: 0,
            opacity: 1.0,
            grp: NONE,
            lgrp: NONE,
            own: NONE,
            slot: 0,
            slot_list: u32::MAX,
            text_margin: 0,
            translate: (0.0, 0.0),
            scroll: (0.0, 0.0),
            size: (0.0, 0.0),
            abs: Rect::EMPTY,
            wclip: Rect::HUGE,
            trect: Rect::EMPTY,
            tclip: Rect::HUGE,
            local: Rect::EMPTY,
            painted: Rect::EMPTY,
        }
    }

    /// Where primitives recorded at `local` (its own coordinates) show in its target: placed at
    /// its text rect, cut to its clip.
    fn shown(&self, local: Rect) -> Rect {
        if local.is_empty() {
            Rect::EMPTY
        } else {
            local.translate(self.trect.x, self.trect.y).intersect(&self.tclip)
        }
    }

    /// The pointer can land on it (a click's target, a hover's): alive and shown, also when it
    /// was hidden this turn (before the frame that marks it `hidden`).
    pub(crate) fn landable(&self) -> bool {
        self.alive() && !self.hidden() && self.shows_itself()
    }

    /// It is set to show: visible and displayed (an ancestor may still hide it).
    pub(crate) fn shows_itself(&self) -> bool {
        self.vis_visible() && self.layout.display != Display::None
    }

    /// Tab stops at it: written (`focusable`), else it can be pressed, dragged or typed in.
    pub fn focusable(&self) -> bool {
        match self.semantics.as_ref().and_then(|s| s.focusable) {
            Some(f) => f,
            None => self.action.is_some() || self.drag_events() || self.editable(),
        }
    }

    /// The keyboard can reach it now: focusable, enabled and shown (as of the last frame).
    pub(crate) fn reachable(&self) -> bool {
        self.landable() && self.focusable() && !self.disabled() && !self.trect.is_empty()
    }

    /// The pointer can land on it: a target, or an element that hears hover.
    pub(crate) fn takes_pointer(&self) -> bool {
        self.is_target() || self.hover_events()
    }

    pub fn is_target(&self) -> bool {
        self.vis_hit()
            || self.action.is_some()
            || self.flags.has(F_HAS_STATE_BG)
            || self.drag_events()
            || self.editable()
    }
}

#[cfg(test)]
mod size_tests {
    use super::*;

    #[test]
    fn el_size_within_budget() {
        let sz = std::mem::size_of::<El>();
        let pos_sz = std::mem::size_of::<PosSlot>();
        let promo_sz = std::mem::size_of::<PromotedData>();
        let group_sz = std::mem::size_of::<GroupData>();
        let vis_hot_sz = std::mem::size_of::<VisualHot>();
        let vis_extra_sz = std::mem::size_of::<VisualExtra>();
        eprintln!(
            "El={sz}B PosSlot={pos_sz}B PromotedData={promo_sz}B GroupData={group_sz}B VisualHot={vis_hot_sz}B VisualExtra={vis_extra_sz}B"
        );
        assert!(sz <= 384, "El is {sz} bytes, expected <= 384");
    }

    #[test]
    fn bvh_soa_and_slot_reuse_keep_capacity() {
        let mut tree = Tree::new(200, 200, 1.0);
        let root = tree.root();
        let parent = tree.add(root, Layout::default(), Visual::default(), Content::None);
        for _ in 0..10 {
            let _ = tree.add(parent, Layout::default(), Visual::default(), Content::None);
        }
        let cap_before = tree.els[parent.idx as usize].children.capacity();
        assert!(cap_before >= 10);
        tree.clear_children(parent);
        assert_eq!(tree.els[parent.idx as usize].children.capacity(), cap_before);
        let _ = tree.add(root, Layout::default(), Visual::default(), Content::None);
        tree.remove(parent);
        let reused = tree.add(root, Layout::default(), Visual::default(), Content::None);
        assert_eq!(reused.idx, parent.idx);
        assert!(tree.els[reused.idx as usize].children.capacity() >= cap_before);
        assert!(tree.els[reused.idx as usize].children.is_empty());
    }
}
