//! What an app writes to an element: its layout, look, content, state and what it listens
//! for. Each setter flags what must be redone (layout, paint, a move) and nothing more.

use super::*;

impl Tree {
    /// Notes why element `i` changed, and who asked (debug builds: the inspector shows it).
    #[cfg(any(debug_assertions, test))]
    #[track_caller]
    pub(super) fn why(&mut self, i: u32, what: &'static str) {
        let gen = self.els[i as usize].gen;
        self.dev.why(i, gen, what, std::panic::Location::caller());
    }
    #[cfg(not(any(debug_assertions, test)))]
    #[inline(always)]
    pub(super) fn why(&mut self, _: u32, _: &'static str) {}

    /// What element `id` is, as its builder named it (a `.nui` element's kind, name and line).
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn set_dev_label(&mut self, id: Id, label: String) {
        if let Some(i) = self.slot(id) {
            self.dev.label(i, id.gen, label);
        }
    }
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn dev_label(&self, id: Id) -> Option<&str> {
        self.slot(id).and_then(|i| self.dev.label_of(i, id.gen))
    }
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn dev_why(&self, id: Id) -> Option<crate::dev::Why> {
        self.slot(id).and_then(|i| self.dev.why_of(i, id.gen))
    }

    /// Moves `id` (with its subtree) under `parent` at `at` (a `.nui` reload's new elements,
    /// built aside, put in place). Its pixels are damaged where it was and painted where it goes.
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn dev_move(&mut self, id: Id, parent: Id, at: usize) {
        let (Some(i), Some(p)) = (self.slot(id), self.slot(parent)) else { return };
        let old = self.els[i as usize].parent;
        if old != NONE {
            self.els[old as usize].children.retain(|&c| c != i);
            let (on, n) = (self.els[old as usize].node, self.els[i as usize].node);
            taffy_ok(self.taffy.remove_child(on, n));
            self.touch_children(old);
        }
        self.damage_own(i);
        // Positioned afresh where it lands.
        self.pos[i as usize].pkey = None;
        self.els[i as usize].flags.set(F_LOC_OVERRIDE, false);
        self.full_layout = true;
        self.attach(p, id, Some(at));
        self.subtree_paint(i);
    }

    pub(super) fn flag(&mut self, i: u32, f: u8) {
        let e = &mut self.els[i as usize];
        if e.invalid == 0 {
            self.changed.push(i);
        }
        e.invalid |= f;
        self.access_touch(i);
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn mark(&mut self, id: Id) {
        if self.alive(id) {
            self.why(id.idx, "marked");
            self.flag(id.idx, PAINT);
        }
    }

    pub(super) fn subtree_paint(&mut self, i: u32) {
        let mut stack = std::mem::take(&mut self.walk);
        stack.clear();
        stack.push(i);
        while let Some(i) = stack.pop() {
            self.flag(i, PAINT);
            stack.extend(self.els[i as usize].children.iter().copied());
        }
        self.walk = stack;
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_layout(&mut self, id: Id, f: impl FnOnce(&mut Layout)) {
        if !self.alive(id) {
            return;
        }
        let e = &mut self.els[id.idx as usize];
        let old = *e.layout;
        f(&mut e.layout);
        if *e.layout != old {
            let st = e.layout.to_taffy();
            let node = e.node;
            taffy_ok(self.taffy.set_style(node, st));
            self.touch_layout(id.idx);
            if old.padding != self.els[id.idx as usize].layout.padding {
                // Text is placed inside the padding when it is recorded; a box whose size the
                // layout fixes would otherwise keep its text where the old padding put it.
                self.flag(id.idx, PAINT);
            }
            self.why(id.idx, "layout");
        }
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_visual(&mut self, id: Id, f: impl FnOnce(&mut Visual)) {
        if !self.alive(id) {
            return;
        }
        let e = &mut self.els[id.idx as usize];
        // Every field but the units is plain data: kept by value. The units are compared by
        // pointer first (the same `Rc` is the same units), by value only when they were replaced.
        let mut v = e.visual();
        let old_units = v.units.clone();
        let old = Visual { units: None, ..v.clone() };
        f(&mut v);
        let units_same = match (&old_units, &v.units) {
            (Some(a), Some(b)) => std::rc::Rc::ptr_eq(a, b) || a == b,
            (a, b) => a.is_none() && b.is_none(),
        };
        let new_opacity = v.opacity;
        let now = Visual { units: None, ..v.clone() };
        let rest_same = Visual { opacity: old.opacity, units: None, ..now.clone() } == old;
        if !(units_same && rest_same && new_opacity == old.opacity) {
            let subtree = new_opacity != old.opacity || now.visible != old.visible || now.clip != old.clip;
            let promoted = e.promoted();
            let composite_changed =
                promoted && (now.plate != old.plate || now.shadow != old.shadow || now.material != old.material);
            let material_toggled = now.material.is_some() != old.material.is_some();
            e.apply_visual(v);
            self.why(id.idx, "visual");
            if material_toggled {
                self.structure = true;
            }
            if subtree {
                self.pos_dirty.push(id.idx);
            }
            // A layer's opacity is applied when it is composited: its content is unchanged.
            let only_opacity = promoted && units_same && rest_same;
            let only_interaction = units_same && Visual { cursor: old.cursor, hit: old.hit, units: None, ..now } == old;
            if !only_opacity && !only_interaction {
                self.flag(id.idx, PAINT);
            }
            if composite_changed {
                self.damage_comp(id.idx);
                self.update_comp(id.idx);
            }
        }
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_content(&mut self, id: Id, c: Content) {
        if !self.alive(id) {
            return;
        }
        let e = &mut self.els[id.idx as usize];
        if *e.content != c {
            if e.unit_src.is_some() {
                self.unit_version += 1;
            }
            let relayout = match (e.content.as_ref(), &c) {
                (Content::Text(a), Content::Text(b)) => {
                    a.text != b.text
                        || a.size != b.size
                        || a.line != b.line
                        || a.weight != b.weight
                        || a.lines != b.lines
                        || a.wrap != b.wrap
                }
                (Content::Icon(a), Content::Icon(b)) => a.size != b.size,
                (Content::Path(a), Content::Path(b)) => a.size != b.size,
                (a, b) => std::mem::discriminant(a) != std::mem::discriminant(b),
            };
            *e.content = c;
            self.why(id.idx, "content");
            self.content_changed(id.idx, relayout);
        }
    }

    /// Element `i`'s content changed (`relayout`: in what it measures): it is painted again, and
    /// measured again unless the layout fixes its size.
    fn content_changed(&mut self, i: u32, relayout: bool) {
        let e = &self.els[i as usize];
        // A box whose size the layout fixes (both axes) measures nothing: new text in it
        // re-records it, it moves nothing.
        if relayout && !e.layout.fixed_size() {
            let node = e.node;
            taffy_ok(self.taffy.mark_dirty(node));
            self.touch_content(i);
        }
        self.flag(i, PAINT);
    }

    /// Sets the text of a text element (keeps its style): written into the string it has.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_text(&mut self, id: Id, s: &str) {
        if !self.alive(id) {
            return;
        }
        let e = &mut self.els[id.idx as usize];
        let Content::Text(t) = e.content.as_mut() else { return };
        if t.text == s {
            return;
        }
        t.text.clear();
        t.text.push_str(s);
        if e.unit_src.is_some() {
            self.unit_version += 1;
        }
        self.why(id.idx, "text");
        self.content_changed(id.idx, true);
    }

    /// Edit the text's kept drawing buffers and damage it only if a unit changed.
    pub(crate) fn edit_units(&mut self, id: Id, edit: impl FnOnce(&mut crate::style::Units) -> bool) {
        let extra = self.els[id.idx as usize].visual_extra.get_or_insert_with(Default::default);
        let slot = &mut extra.units;
        let first = slot.is_none();
        let units = slot.get_or_insert_with(Default::default);
        if edit(std::rc::Rc::make_mut(units)) || first {
            self.why(id.idx, "visual");
            self.flag(id.idx, PAINT);
        }
    }

    /// Changes what a text's units are cut from (`El::unit_src`; made when first set).
    pub fn set_unit_src(&mut self, id: Id, f: impl FnOnce(&mut crate::style::UnitSrc)) {
        if !self.alive(id) {
            return;
        }
        let src = self.els[id.idx as usize].unit_src.get_or_insert_with(Default::default);
        // The timing is compared by pointer first (the same `Rc` is the same timing).
        let (words, time, timing) = (src.words, src.time, src.timing.clone());
        f(src);
        let same = src.words == words
            && src.time == time
            && (std::rc::Rc::ptr_eq(&src.timing, &timing) || src.timing == timing);
        if !same {
            self.unit_version += 1;
        }
    }

    /// How many lines element `id`'s text takes at `width` dips, broken as its layout breaks it
    /// (its size, line, weight, wrap and line limit): what a rule that grows for a second line
    /// reads before the element stands at that width. 0 without text. From the text cache: no
    /// atlas, no layout of the tree.
    pub fn text_lines(&mut self, id: Id, width: f32) -> usize {
        let Some(i) = self.slot(id) else { return 0 };
        let Content::Text(t) = self.els[i as usize].content.as_ref() else { return 0 };
        let s = self.scale;
        let wpx = if t.wrap { text_width_px(width, s) } else { 0 };
        self.text.measure(&t.text, &t.style(s), wpx, t.max_lines()).lines
    }

    /// A text's line height, in dips.
    pub fn text_line(&self, id: Id) -> Option<f32> {
        match self.el(id).content.as_ref() {
            Content::Text(t) => Some(t.line),
            _ => None,
        }
    }

    pub fn text_of(&self, id: Id) -> Option<&str> {
        match self.el(id).content.as_ref() {
            Content::Text(t) => Some(&t.text),
            _ => None,
        }
    }

    /// Sets one interaction state; the element is painted again when it changed.
    ///
    /// Input owns `Hovered`, `Pressed` and `Focused` (`Ui`'s pointer and focus): set directly,
    /// they last until the next pointer move or focus change (tests, custom hosts). This sets
    /// the one element; `set_disabled` disables a subtree.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_state(&mut self, id: Id, state: State, on: bool) {
        if !self.alive(id) {
            return;
        }
        let e = &mut self.els[id.idx as usize];
        let bit = match state {
            State::Hovered => F_HOVERED,
            State::Focused => F_FOCUSED,
            State::Pressed => F_PRESSED,
            State::Lit => F_LIT,
            State::Disabled => F_DISABLED,
            State::Off => F_OFF,
        };
        if e.flags.has(bit) != on {
            e.flags.set(bit, on);
            self.why(id.idx, "state");
            self.flag(id.idx, PAINT);
        }
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_lit(&mut self, id: Id, on: bool) {
        self.set_state(id, State::Lit, on);
    }
    /// Disabled holds for the whole subtree (WinUI's inherited `IsEnabled`): a row's icon and
    /// label take their `fg-disabled` with it, and nothing inside it can be pressed.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_disabled(&mut self, id: Id, on: bool) {
        if !self.alive(id) {
            return;
        }
        let mut stack = std::mem::take(&mut self.walk);
        stack.clear();
        stack.push(id.idx);
        while let Some(i) = stack.pop() {
            let e = &mut self.els[i as usize];
            if e.flags.has(F_DISABLED) != on {
                e.flags.set(F_DISABLED, on);
                self.why(i, "disabled");
                self.flag(i, PAINT);
            }
            stack.extend(self.els[i as usize].children.iter().copied());
        }
        self.walk = stack;
    }
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_off(&mut self, id: Id, on: bool) {
        self.set_state(id, State::Off, on);
    }

    /// A text field's element (`Ui::text_field`): a hit target that takes the focus.
    pub(crate) fn set_editable(&mut self, id: Id) {
        if self.alive(id) {
            self.els[id.idx as usize].flags.set(F_EDITABLE, true);
            self.access_touch(id.idx);
        }
    }

    /// Moves an element (dips) without layout. An element with children becomes an offset group
    /// (`group`), moved in whole pixels: its subtree is not walked again.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_translate(&mut self, id: Id, dx: f32, dy: f32) {
        if self.alive(id) && self.els[id.idx as usize].translate != (dx, dy) {
            self.els[id.idx as usize].translate = (dx, dy);
            self.why(id.idx, "translate");
            self.make_group(id.idx);
            self.pos_dirty.push(id.idx);
        }
    }

    /// Scrolls an element's children (dips). The element becomes an offset group.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_scroll(&mut self, id: Id, sx: f32, sy: f32) {
        if self.alive(id) && self.els[id.idx as usize].scroll != (sx, sy) {
            self.els[id.idx as usize].scroll = (sx, sy);
            self.why(id.idx, "scroll");
            self.make_group(id.idx);
            // Positioned again from itself, whether a group (its offset) or a layer (no group:
            // its children's context carries the scroll). Its children alone would be laid from
            // the context it gave them before the scroll, and stand where they stood.
            self.pos_dirty.push(id.idx);
        }
    }

    /// Makes `i` an offset group, once: what its subtree drew is damaged where it is now (its
    /// items move to a list of their own, in other coordinates).
    fn make_group(&mut self, i: u32) {
        let e = &self.els[i as usize];
        if e.group() || e.promoted() || e.children.is_empty() || i == self.root.idx {
            return;
        }
        self.damage_under(i);
        self.els[i as usize].flags.set(F_GROUP, true);
        self.groups.entry(i).or_default();
        self.structure = true;
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_opacity(&mut self, id: Id, o: f32) {
        if !self.alive(id) {
            return;
        }
        let e = &mut self.els[id.idx as usize];
        if e.visual.opacity != o {
            let promoted = e.promoted();
            e.visual.opacity = o;
            self.why(id.idx, "visual");
            self.pos_dirty.push(id.idx);
            if !promoted {
                self.flag(id.idx, PAINT);
            }
        }
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_visible(&mut self, id: Id, on: bool) {
        if !self.alive(id) {
            return;
        }
        let e = &mut self.els[id.idx as usize];
        if e.flags.has(F_VIS_VISIBLE) != on {
            e.flags.set(F_VIS_VISIBLE, on);
            self.why(id.idx, "visual");
            self.pos_dirty.push(id.idx);
            self.flag(id.idx, PAINT);
        }
    }

    /// Promotes an element to its own layer (texture): changes of its translation and opacity
    /// then cost only a composite, and changes inside it re-raster only the layer.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_promoted(&mut self, id: Id, on: bool) {
        if !self.alive(id) || self.els[id.idx as usize].promoted() == on {
            return;
        }
        self.why(id.idx, "promoted");
        self.els[id.idx as usize].flags.set(F_PROMOTED, on);
        self.damage_own(id.idx);
        if on {
            self.promoted.entry(id.idx).or_default();
            // What is under it leaves the target it was drawn in for the layer, cut at the
            // layer's edge: what showed past that edge is gone.
            self.damage_under(id.idx);
        } else {
            self.damage_comp(id.idx);
            self.free_layer(id.idx);
            self.promoted.remove(&id.idx);
        }
        self.structure = true;
        self.pos_dirty.push(id.idx);
        self.subtree_paint(id.idx);
    }

    pub fn set_action(&mut self, id: Id, a: Option<&str>) {
        if self.alive(id) {
            self.els[id.idx as usize].action = a.map(|s| Box::new(crate::app::Action::parse(s)));
            self.access_touch(id.idx);
        }
    }

    /// Writes what the element is to the keyboard and to assistive clients (`Semantics`).
    pub fn set_semantics(&mut self, id: Id, f: impl FnOnce(&mut crate::semantics::Semantics)) {
        let Some(i) = self.slot(id) else { return };
        let e = &mut self.els[i as usize];
        let old = e.semantics.take();
        let mut s = old.as_deref().cloned().unwrap_or_default();
        f(&mut s);
        let changed = s != old.as_deref().cloned().unwrap_or_default();
        e.semantics = match (s == Default::default(), old) {
            (true, _) => None,
            (false, Some(mut b)) => {
                *b = s;
                Some(b)
            }
            (false, None) => Some(Box::new(s)),
        };
        // Written again as it was (a view presenting each turn) is no change to a client.
        if changed {
            self.access_touch(i);
        }
    }

    /// Draws (or stops drawing) the focus visual around `id` (`Ui`'s keyboard focus).
    pub(crate) fn set_ring(&mut self, id: Id, on: bool) {
        if self.alive(id) && self.els[id.idx as usize].ring() != on {
            self.els[id.idx as usize].flags.set(F_RING, on);
            self.why(id.idx, "focus visual");
            self.flag(id.idx, PAINT);
        }
    }

    pub fn set_tag(&mut self, id: Id, tag: u64) {
        if self.alive(id) {
            self.els[id.idx as usize].tag = tag;
        }
    }

    /// How a finger drags it (`TouchDrag`).
    pub fn set_touch_drag(&mut self, id: Id, how: TouchDrag) {
        if self.alive(id) {
            self.els[id.idx as usize].flags.set_touch_drag(how);
        }
    }

    /// Asks for (or stops asking for) one kind of pointer input (`Listen`).
    pub fn set_listen(&mut self, id: Id, listen: Listen, on: bool) {
        if self.alive(id) {
            let e = &mut self.els[id.idx as usize];
            let bit = match listen {
                Listen::Hover => F_HOVER_EVENTS,
                Listen::Press => F_PRESS_EVENTS,
                Listen::Wheel => F_WHEEL_EVENTS,
                Listen::Scroll => F_SCROLL_EVENTS,
                Listen::Drag => F_DRAG_EVENTS,
            };
            e.flags.set(bit, on);
            self.access_touch(id.idx);
        }
    }
}
