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
use std::collections::{BTreeMap, HashMap};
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

pub struct El {
    gen: u32,
    alive: bool,
    parent: Option<u32>,
    children: Vec<u32>,
    node: NodeId,
    layout: Layout,
    visual: Visual,
    content: Content,
    tag: u64,
    /// What a text's units are cut from (`.nui` `units`, `timing`, `time`); the doc turns it
    /// into `Visual::units`.
    unit_src: Option<Box<crate::style::UnitSrc>>,
    // interaction state
    hovered: bool,
    focused: bool,
    pressed: bool,
    lit: bool,
    disabled: bool,
    off: bool,
    hover_events: bool,
    press_events: bool,
    wheel_events: bool,
    scroll_events: bool,
    drag_events: bool,
    touch_drag: TouchDrag,
    editable: bool,
    /// It has the keyboard focus and the focus came from the keyboard (or an assistive client):
    /// the focus visual is drawn around it.
    ring: bool,
    action: Option<crate::app::Action>,
    /// What it is to the keyboard and to assistive clients, where written (`set_semantics`).
    semantics: Option<Box<crate::semantics::Semantics>>,
    promoted: bool,
    translate: (f32, f32),
    scroll: (f32, f32),
    /// An offset group (`set_translate` / `set_scroll` on an element with children): its
    /// descendants keep positions, clips and draw lists as if it had not moved, in a list of
    /// their own, and `goff` is added when they are drawn, damaged and hit. Moving it then costs
    /// one element, not its subtree (`runtime.md`, "Frame cost follows change").
    group: bool,
    // computed
    /// The positioning context this element hands its children.
    kid: Ctx,
    size: (f32, f32),
    /// Parent-relative layout location `(location.x, location.y)` from the parent's last layout.
    lay_loc: (f32, f32),
    /// True while Taffy's `unrounded_layout.location` was zeroed by a subtree layout rooted here;
    /// positioning reads `lay_loc` until an ancestor layout refreshes it.
    loc_override: bool,
    /// True while this slot is listed in `Tree::sub_loc_nodes` (kept across slot reuse).
    loc_tracked: bool,
    /// Outer dimensions are determined independently of descendants (resolved top-down).
    definite_w: bool,
    definite_h: bool,
    /// This element or an ancestor participates in `AlignItems::Baseline` alignment.
    in_baseline: bool,
    /// This container may have shrunk a flow child along its main axis during layout.
    may_shrink_main: bool,
    abs: Rect,
    wclip: Rect,
    tgt: u32,
    trect: Rect,
    tclip: Rect,
    opacity: f32,
    hidden: bool,
    // promoted: composite in the parent target
    ptgt: u32,
    prect: Rect,
    pclip: Rect,
    popacity: f32,
    /// A layer's margin around the element (px): what its content paints past the element's box
    /// (a hover plate reaching out, a child's shadow) stays in the texture. 0 when it clips.
    lpad: i32,
    comp_painted: Rect,
    /// The innermost offset group above this element (`NONE`: none), across layers: what its
    /// `abs` and `wclip` are relative to.
    grp: u32,
    /// The offset group whose list holds this element's own item, and (promoted) its composite
    /// item (`NONE`: the target's list).
    lgrp: u32,
    cgrp: u32,
    /// A group's content offset (px) in its own list's space, and the clips around its content
    /// there: `gclip` in its list's pixels, `gwclip` in its `grp` space (hit testing).
    goff: (i32, i32),
    gclip: Rect,
    gwclip: Rect,
    /// Where a group's `Item::Group` sits (as `slot` / `slot_list` for its own item).
    gslot: u32,
    gslot_list: u32,
    /// What the last positioning of this element read (its parent's context and its layout box);
    /// `None` before the first. Unchanged, and off every layout-invalidating path, its subtree is
    /// exactly as it was and positioning skips it.
    pkey: Option<PosKey>,
    /// The draw list this element owns (index into `Tree::lists`): the canvas's for the root, its
    /// own for a layer or an offset group; `NONE` otherwise.
    own: u32,
    /// Where the element's own item and (promoted) its composite item sit in their draw lists.
    slot: u32,
    comp_slot: u32,
    slot_list: u32,
    comp_list: u32,
    // display list
    invalid: u8,
    /// Text recording deferred outside the inherited clip. Not runnable work until position
    /// changes; a move/clip change promotes it to PAINT before it can become visible again.
    text_pending: bool,
    /// Its content had an image when it was last recorded (`use_images`).
    draws_images: bool,
    text_margin: i32,
    /// The glyph atlas pages its prims show (`text::page_mask`).
    pages: u64,
    /// Atlas page buckets (`Tree::page_els`) that currently list this slot index.
    page_tracked: u64,
    prims: Vec<Prim>,
    local: Rect,
    painted: Rect,
}

/// Reading an element. Every write goes through a `Tree` setter, which knows what the change
/// invalidates (layout, paint, a composite, the bindings that read units).
impl El {
    pub fn layout(&self) -> &Layout {
        &self.layout
    }
    pub fn visual(&self) -> &Visual {
        &self.visual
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
        self.action.as_ref()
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
        self.hovered
    }
    pub fn focused(&self) -> bool {
        self.focused
    }
    pub fn pressed(&self) -> bool {
        self.pressed
    }
    pub fn lit(&self) -> bool {
        self.lit
    }
    pub fn disabled(&self) -> bool {
        self.disabled
    }
    pub fn off(&self) -> bool {
        self.off
    }
    pub fn hover_events(&self) -> bool {
        self.hover_events
    }
    pub fn press_events(&self) -> bool {
        self.press_events
    }
    pub fn wheel_events(&self) -> bool {
        self.wheel_events
    }
    pub fn drag_events(&self) -> bool {
        self.drag_events
    }
    /// A finger moved over it or its content pans it (`Event::Scroll`).
    pub fn scroll_events(&self) -> bool {
        self.scroll_events
    }
    /// How a finger drags it, when it hears drags.
    pub fn touch_drag(&self) -> TouchDrag {
        self.touch_drag
    }
    pub fn editable(&self) -> bool {
        self.editable
    }
    pub fn promoted(&self) -> bool {
        self.promoted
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

/// A draw list (the canvas's, a layer's, an offset group's content) with a 4-ary bounding volume
/// hierarchy over its paint-ordered items: `collect`, `reveal_text`, and `hit`/`hits` prune whole
/// subtrees in O(log N + k) while preserving exact paint/z-order.
struct List {
    items: Vec<Item>,
    leaves: Vec<BvhBounds>,
    leaf_dirty: Vec<bool>,
    /// Internal pyramid levels above `leaves`, bottom-up (`levels[n_levels - 1]` has length 1).
    levels: Vec<Vec<BvhBounds>>,
    n_levels: usize,
    /// Leaf indices dirtied since the last refit (deduplicated via `leaf_dirty`).
    dirty_leaves: Vec<u32>,
    root: BvhBounds,
    dirty: bool,
    hit_dirty: bool,
    full_rebuild: bool,
    /// Enclosing draw list and item slot (`NONE` for the canvas root list).
    parent_list: u32,
    parent_slot: u32,
}

impl Default for List {
    fn default() -> Self {
        List {
            items: Vec::new(),
            leaves: Vec::new(),
            leaf_dirty: Vec::new(),
            levels: Vec::new(),
            n_levels: 0,
            dirty_leaves: Vec::new(),
            root: BvhBounds::default(),
            dirty: false,
            hit_dirty: false,
            full_rebuild: false,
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
        self.leaves.resize(n_leaves, BvhBounds::default());
        self.leaf_dirty.clear();
        self.leaf_dirty.resize(n_leaves, true);
        self.dirty_leaves.clear();
        let mut cur_len = n_leaves;
        let mut lv = 0;
        while cur_len > 1 {
            let next_len = cur_len.div_ceil(BVH_B);
            if lv == self.levels.len() {
                self.levels.push(Vec::new());
            }
            self.levels[lv].clear();
            self.levels[lv].resize(next_len, BvhBounds::default());
            cur_len = next_len;
            lv += 1;
        }
        for v in &mut self.levels[lv..] {
            v.clear();
        }
        self.n_levels = lv;
        self.root = BvhBounds::default();
        self.dirty = n_leaves > 0;
        self.hit_dirty = n_leaves > 0;
        self.full_rebuild = n_leaves > 0;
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
        self.dirty = false;
        self.hit_dirty = false;
        self.full_rebuild = false;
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
/// A deadline the tree serves itself, on the host clock: when it is (none: not set), and
/// whether that time has come (`serve`); its work takes it (`take_due`).
#[derive(Clone, Copy, Debug, Default)]
struct Deadline {
    at: Option<f64>,
    due: bool,
}

impl Deadline {
    /// Set to `at` (or cleared), not due.
    fn set(&mut self, at: Option<f64>) {
        self.at = at;
        self.due = false;
    }
    /// When it is, while it has not come.
    fn pending(&self) -> Option<f64> {
        self.at.filter(|_| !self.due)
    }
    /// It is due once `now` reached it.
    fn serve(&mut self, now: f64) {
        if self.at.is_some_and(|t| now >= t) {
            self.due = true;
        }
    }
    /// Whether it was due; no longer.
    fn take_due(&mut self) -> bool {
        std::mem::take(&mut self.due)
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
    let content = match &e.content {
        Content::None => "box".to_string(),
        Content::Text(t) => format!("text {:?}", t.text),
        Content::Icon(_) => "icon".to_string(),
        Content::Path(_) => "path".to_string(),
        Content::Image(_) | Content::ImageCrossfade(_) => "image".to_string(),
        Content::Effect(..) => "effect".to_string(),
    };
    format!("{content}, tag {}", e.tag)
}

/// A visual's plain-data fields, by value (its units left out: `None`).
fn plain(v: &Visual) -> Visual {
    Visual { units: None, ..*v }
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
            self.els.iter().filter(|e| e.alive).count(),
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
        let mut t = Tree {
            els: Vec::new(),
            dead: El {
                alive: false,
                ..El::blank(NodeId::from(u64::MAX), Layout::default(), Visual::default(), Content::None)
            },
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
            images: HashMap::new(),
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
        let el = El::blank(node, layout, visual, content);
        let idx = match self.free.pop() {
            Some(i) => {
                let gen = self.els[i as usize].gen + 1;
                let mut prims = std::mem::take(&mut self.els[i as usize].prims);
                prims.clear();
                // Keep `page_tracked` and `loc_tracked` across slot reuse so each slot appears
                // at most once in `page_els` / `sub_loc_nodes` until drained.
                let page_tracked = self.els[i as usize].page_tracked;
                let loc_tracked = self.els[i as usize].loc_tracked;
                self.els[i as usize] = El { gen, prims, page_tracked, loc_tracked, ..el };
                i
            }
            None => {
                self.els.push(el);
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
        self.els.get(id.idx as usize).is_some_and(|e| e.alive && e.gen == id.gen).then_some(id.idx)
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
        self.slot(id).is_some_and(|i| self.els[i as usize].group && !self.els[i as usize].promoted)
    }

    /// Its box (px) in its offset group's content space, and, for a group, the offset its own
    /// content is moved by (`win_off`).
    pub(crate) fn access_box(&self, id: Id) -> (Rect, Option<(i32, i32)>) {
        let Some(i) = self.slot(id) else { return (Rect::EMPTY, None) };
        let e = &self.els[i as usize];
        (e.abs, self.access_group(id).then_some(e.goff))
    }

    /// The element's parent; `None` for the root and for a dead id.
    pub fn parent(&self, id: Id) -> Option<Id> {
        let i = self.slot(id)?;
        self.els[i as usize].parent.map(|p| self.id_of(p))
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
        self.els[id.idx as usize].parent = Some(p);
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
        if let Some(p) = self.els[idx as usize].parent {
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
            e.alive = false;
            e.parent = None;
            e.children.clear();
            e.action = None;
            e.semantics = None;
            // Content may hold image handles: a dead element keeps none alive.
            e.content = Content::None;
            self.images_moved |= std::mem::take(&mut e.draws_images);
            let pages = std::mem::take(&mut e.pages);
            let (promoted, node) = (e.promoted, e.node);
            self.text.repage(pages, 0);
            taffy_ok(self.taffy.remove(node));
            self.damage_own(i);
            if promoted {
                self.damage_comp(i);
                self.free_layer(i);
            }
            self.free.push(i);
        }
        self.walk = stack;
        let els = &self.els;
        self.anims.retain(|a| els[a.el as usize].alive);
        self.leaving.retain(|(l, _)| els[l.idx as usize].alive && els[l.idx as usize].gen == l.gen);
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
        let Some(p) = self.els[i as usize].parent else { return };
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
        let was = e.draws_images;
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
        self.els[i as usize].draws_images = has;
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
                e.alive && e.content.images().any(|h| h.id() == id)
            });
            if u.users.iter().any(|&i| !els[i as usize].hidden) {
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
                if e.alive && e.content.images().any(|h| h.id() == id) {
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
            if self.els[i as usize].alive {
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
                    match self.els[i as usize].parent {
                        Some(p) => i = p,
                        None => break,
                    }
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
        let c = match &self.els[id.idx as usize].content {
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
        El {
            gen: 0,
            alive: true,
            parent: None,
            children: Vec::new(),
            node,
            layout,
            visual,
            content,
            tag: 0,
            unit_src: None,
            hovered: false,
            focused: false,
            pressed: false,
            lit: false,
            disabled: false,
            off: false,
            hover_events: false,
            press_events: false,
            wheel_events: false,
            scroll_events: false,
            drag_events: false,
            touch_drag: TouchDrag::Now,
            editable: false,
            ring: false,
            action: None,
            semantics: None,
            promoted: false,
            translate: (0.0, 0.0),
            scroll: (0.0, 0.0),
            group: false,
            kid: NO_CTX,
            size: (0.0, 0.0),
            lay_loc: (0.0, 0.0),
            loc_override: false,
            loc_tracked: false,
            definite_w: false,
            definite_h: false,
            in_baseline: false,
            may_shrink_main: false,
            abs: Rect::EMPTY,
            wclip: Rect::HUGE,
            tgt: 0,
            trect: Rect::EMPTY,
            tclip: Rect::HUGE,
            opacity: 1.0,
            hidden: false,
            ptgt: 0,
            prect: Rect::EMPTY,
            pclip: Rect::HUGE,
            popacity: 1.0,
            lpad: 0,
            comp_painted: Rect::EMPTY,
            grp: NONE,
            lgrp: NONE,
            cgrp: NONE,
            goff: (0, 0),
            gclip: Rect::EMPTY,
            gwclip: Rect::EMPTY,
            gslot: 0,
            gslot_list: NONE,
            pkey: None,
            own: NONE,
            slot: 0,
            comp_slot: 0,
            slot_list: u32::MAX,
            comp_list: u32::MAX,
            invalid: PAINT,
            text_pending: false,
            draws_images: false,
            text_margin: 0,
            pages: 0,
            page_tracked: 0,
            prims: Vec::new(),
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

    /// Where its composite shows in its parent's target: its composite's painted box, cut to the
    /// parent's clip.
    fn comp_shown(&self) -> Rect {
        self.comp_painted.intersect(&self.pclip)
    }

    /// Where its layer's texture lands: its box grown by the layer's margin.
    fn layer_dst(&self) -> Rect {
        self.prect.inflate(self.lpad)
    }

    /// The pointer can land on it (a click's target, a hover's): alive and shown, also when it
    /// was hidden this turn (before the frame that marks it `hidden`).
    pub(crate) fn landable(&self) -> bool {
        self.alive && !self.hidden && self.shows_itself()
    }

    /// It is set to show: visible and displayed (an ancestor may still hide it).
    pub(crate) fn shows_itself(&self) -> bool {
        self.visual.visible && self.layout.display != Display::None
    }

    /// Tab stops at it: written (`focusable`), else it can be pressed, dragged or typed in.
    pub fn focusable(&self) -> bool {
        match self.semantics.as_ref().and_then(|s| s.focusable) {
            Some(f) => f,
            None => self.action.is_some() || self.drag_events || self.editable,
        }
    }

    /// The keyboard can reach it now: focusable, enabled and shown (as of the last frame).
    pub(crate) fn reachable(&self) -> bool {
        self.landable() && self.focusable() && !self.disabled && !self.trect.is_empty()
    }

    /// The pointer can land on it: a target, or an element that hears hover.
    pub(crate) fn takes_pointer(&self) -> bool {
        self.is_target() || self.hover_events()
    }

    pub fn is_target(&self) -> bool {
        self.visual.hit
            || self.action.is_some()
            || self.visual.bg_hover.is_some()
            || self.visual.bg_press.is_some()
            || self.drag_events
            || self.editable
    }
}
