//! The frame: deadlines, damage, layout, positions, display lists, layers, and the driver that
//! draws what changed (`Tree::frame`).

use super::*;

impl Tree {
    /// When a settled resize wants a frame to trim the backend (see `Backend::trim`), on the
    /// host clock.
    pub(crate) fn trim_at(&self) -> Option<f64> {
        self.trim.pending()
    }

    /// When an image no shown element draws may give its texture back, on the host clock. Not
    /// a wake: the first turn after it (any cause) frees it, so an idle window stays asleep.
    #[cfg(test)]
    pub(crate) fn image_free_at(&self) -> Option<f64> {
        self.image_free.pending()
    }

    /// The window's live resize (the modal size/move loop) ended: the backend trims again,
    /// `TRIM_AFTER` from `now`. A trim made while the border was held still was a live frame's,
    /// which keeps what the drag grew. Win32's alone: a Linux window has no modal loop and no
    /// live frames, and the trim after a resize's last frame (`frame`) is the settled one.
    #[cfg(windows)]
    pub(crate) fn resize_ended(&mut self, now: f64) {
        self.trim_after(now);
    }

    /// The backend's caches are trimmed `TRIM_AFTER` from `now`, unless the window resizes again.
    fn trim_after(&mut self, now: f64) {
        self.trim.set(Some(now + TRIM_AFTER));
    }

    /// The whole window is drawn again.
    pub(super) fn damage_window(&mut self) {
        self.damage.add(Rect::new(0, 0, self.w, self.h));
    }

    /// Advances `path_gen`, resetting `on_path` on 32-bit wrap so generation `0` is never active.
    pub(super) fn bump_path_gen(&mut self) -> u32 {
        self.path_gen = self.path_gen.wrapping_add(1);
        if self.path_gen == 0 {
            self.on_path.fill(0);
            self.path_gen = 1;
        }
        self.path_gen
    }

    /// Whether element `i` can isolate layout changes strictly inside its subtree.
    ///
    /// A node is a relayout boundary when its outer dimensions and parent-relative location are
    /// fully determined by its own style and its parent's layout, so changes inside `i` cannot
    /// change `i`'s box, its parent, or any sibling.
    fn is_relayout_boundary(&self, i: u32) -> bool {
        if i == self.root.idx {
            return false;
        }
        let e = &self.els[i as usize];
        if !e.alive()
            || self.pos[i as usize].pkey.is_none()
            || e.layout.display == Display::None
            || !e.definite_w()
            || !e.definite_h()
            || e.in_baseline()
            || e.layout.aspect.is_some()
            || !e.size.0.is_finite()
            || !e.size.1.is_finite()
            || e.size.0 <= 0.0
            || e.size.1 <= 0.0
        {
            return false;
        }
        let margin_ok = if e.layout.position == Position::Absolute {
            e.layout.margin.iter().all(|m| match *m {
                Len::Auto => true,
                Len::Px(v) => v.is_finite(),
                Len::Pct(_) => false,
            })
        } else {
            e.layout.margin.iter().all(|m| matches!(*m, Len::Px(v) if v.is_finite()))
        };
        if !margin_ok || !e.layout.padding.iter().all(|v| v.is_finite()) {
            return false;
        }
        if e.layout.position == Position::Absolute {
            return true;
        }
        let p_idx = e.parent;
        if p_idx == NONE {
            return false;
        }
        let p = &self.els[p_idx as usize];
        if !p.alive() {
            return false;
        }
        let p_row = p.layout.direction == FlexDirection::Row;
        let e_min_main = if p_row { e.layout.min_width } else { e.layout.min_height };
        let auto_min_safe = e.layout.shrink == 0.0 || e_min_main != Len::Auto;
        if e.layout.basis != Len::Auto && !auto_min_safe {
            return false;
        }
        !p.may_shrink_main() || auto_min_safe
    }

    /// Walks upward from `cur` for the nearest relayout boundary; `None` requires full layout.
    fn find_boundary(&self, mut cur: u32) -> Option<u32> {
        while cur != NONE {
            if self.is_relayout_boundary(cur) {
                return Some(cur);
            }
            cur = self.els[cur as usize].parent;
        }
        None
    }

    /// Queues `i` for relayout, isolating it to the nearest boundary starting at `start`.
    fn touch_at(&mut self, i: u32, start: u32) {
        self.touched.push(i);
        self.layout_dirty = true;
        if !self.full_layout {
            match self.find_boundary(start) {
                Some(b) => self.sub_layouts.push(b),
                None => self.full_layout = true,
            }
        }
    }

    /// Element `i`'s own layout style changed: `i` itself cannot isolate the change.
    pub(super) fn touch_layout(&mut self, i: u32) {
        let parent = self.els[i as usize].parent;
        self.touch_at(i, parent);
    }

    /// Element `i`'s intrinsic content changed (its own layout style did not).
    pub(super) fn touch_content(&mut self, i: u32) {
        self.touch_at(i, i);
    }

    /// Element `p`'s child list changed: `p` itself absorbs the change when it is a boundary.
    pub(super) fn touch_children(&mut self, p: u32) {
        self.touch_at(p, p);
    }

    /// The children of `p` changed: the tree's structure moved, and `p` is laid out again.
    pub(super) fn children_changed(&mut self, p: u32) {
        self.touch_children(p);
        self.access_touch(p);
        self.structure = true;
    }

    /// The layer of element `i`, if it has one, goes; the backend frees it with the frame.
    pub(super) fn free_layer(&mut self, i: u32) {
        if self.layers.remove(&i).is_some() {
            self.freed_layers.push(i);
        }
    }

    /// Text deferred while off its clip (`text_pending`) now shows: its box, grown by what its
    /// ink overhangs, meets what is visible of `i`.
    fn pending_text_shows(&self, i: u32) -> bool {
        let e = &self.els[i as usize];
        e.trect.inflate(e.text_margin).intersects(&self.vis_clip(i))
    }

    /// The tree's own deadlines that came by `now`: exits that ended, a settled resize's trim.
    pub(crate) fn serve_deadlines(&mut self, now: f64) {
        self.serve_leaving(now);
        self.trim.serve(now);
        self.image_free.serve(now);
    }

    pub fn has_work(&self) -> bool {
        !self.anims.is_empty() || self.has_other_work()
    }

    /// `has_work` but for running animations.
    pub(super) fn has_other_work(&self) -> bool {
        !self.changed.is_empty()
            || !self.damage.is_empty()
            || self.resized
            || self.trim.is_due()
            || self.image_free.is_due()
            || self.exposed
            || self.layout_dirty
            || !self.pos_dirty.is_empty()
            || !self.image_uploads.is_empty()
            || (!self.images.is_empty() && self.seen_drop_version != crate::image::DROP_VERSION.load(Ordering::Acquire))
            || self.layer_work
    }

    fn damage_in(&mut self, tgt: u32, r: Rect) {
        if r.is_empty() {
            return;
        }
        if tgt == 0 {
            self.damage.add(r);
        } else if let Some(l) = self.layers.get_mut(&tgt) {
            l.damage.add(r);
            self.layer_work = true;
        }
    }

    /// Damages where element `i`'s own item shows now: what it painted, in its offset group, on
    /// its target.
    pub(super) fn damage_own(&mut self, i: u32) {
        let e = &self.els[i as usize];
        self.damage_grp(e.lgrp, e.tgt, e.painted);
    }

    /// Damages where layer `i`'s composite (its quad and shadow) shows now: in the group and on
    /// the target it is composited into.
    pub(super) fn damage_comp(&mut self, i: u32) {
        let p = self.promoted_of(i);
        let (cg, pt, r) = (p.cgrp, p.ptgt, p.comp_shown());
        self.damage_grp(cg, pt, r);
    }

    /// Damages where everything under element `i` shows now: each descendant's own item, a layer
    /// by its composite (what is inside it stays in it). Before a change of how they are drawn
    /// (a group made, a layer made); their new places are damaged when they are painted there.
    pub(super) fn damage_under(&mut self, i: u32) {
        let mut stack = std::mem::take(&mut self.walk);
        stack.clear();
        stack.extend(self.els[i as usize].children.iter().copied());
        while let Some(k) = stack.pop() {
            if self.els[k as usize].promoted() {
                self.damage_comp(k);
            } else {
                stack.extend(self.els[k as usize].children.iter().copied());
                self.damage_own(k);
            }
        }
        self.walk = stack;
    }

    /// Damages `r`, given in the space of offset group `g`'s content (`NONE`: of target `tgt`).
    fn damage_grp(&mut self, mut g: u32, tgt: u32, mut r: Rect) {
        while g != NONE && !r.is_empty() {
            let gd = self.group_of(g);
            r = r.translate(gd.goff.0, gd.goff.1).intersect(&gd.gclip);
            g = self.els[g as usize].lgrp;
        }
        self.damage_in(tgt, r);
    }

    /// The sum of the group offsets from `g` out (`g`'s content space to the window's).
    pub(super) fn win_off(&self, mut g: u32) -> (i32, i32) {
        let (mut x, mut y) = (0, 0);
        while g != NONE {
            let gd = self.group_of(g);
            (x, y) = (x + gd.goff.0, y + gd.goff.1);
            g = self.els[g as usize].grp;
        }
        (x, y)
    }

    /// What of group `g`'s content space its target shows (`NONE`: all of it).
    fn group_vis(&self, g: u32) -> Rect {
        if g == NONE {
            return Rect::HUGE;
        }
        let gd = self.group_of(g);
        let lgrp = self.els[g as usize].lgrp;
        let outer = self.group_vis(lgrp).intersect(&gd.gclip);
        outer.translate(-gd.goff.0, -gd.goff.1)
    }

    /// The clip an element's own item is finally drawn under, in its list's space.
    fn vis_clip(&self, i: u32) -> Rect {
        let e = &self.els[i as usize];
        if e.lgrp == NONE {
            e.tclip
        } else {
            e.tclip.intersect(&self.group_vis(e.lgrp))
        }
    }

    fn compute_taffy_at(&mut self, root: NodeId, w: f32, h: f32) {
        let s = self.scale;
        let els = &self.els;
        let text = &mut self.text;
        taffy_ok(self.taffy.compute_layout_with_measure(
            root,
            taffy::Size { width: AvailableSpace::Definite(w), height: AvailableSpace::Definite(h) },
            |inputs, _node, ctx, style| {
                let idx = ctx.copied();
                taffy::compute_leaf_layout(
                    inputs,
                    style,
                    |_, _| 0.0,
                    |known, avail| {
                        let Some(e) = idx.map(|i| &els[i as usize]) else { return taffy::Size::ZERO };
                        match e.content.as_ref() {
                            Content::Text(t) => {
                                let st = t.style(s);
                                let width = known.width.or(match avail.width {
                                    AvailableSpace::Definite(v) => Some(v),
                                    _ => None,
                                });
                                if t.wrap {
                                    let min = matches!(avail.width, AvailableSpace::MinContent);
                                    let wpx = if min { 1 } else { width.map_or(0, |v| text_width_px(v, s)) };
                                    let p = text.measure(&t.text, &st, wpx, t.lines);

                                    taffy::Size {
                                        width: known.width.unwrap_or(p.ink_w as f32 / s),
                                        height: known.height.unwrap_or(p.h as f32 / s),
                                    }
                                } else {
                                    let p = text.measure(&t.text, &st, 0, 1);
                                    let natural = p.ink_w as f32 / s;
                                    let wv = match avail.width {
                                        AvailableSpace::MinContent => 0.0,
                                        _ => natural,
                                    };
                                    taffy::Size {
                                        width: known.width.unwrap_or(wv),
                                        height: known.height.unwrap_or(p.h as f32 / s),
                                    }
                                }
                            }
                            Content::Icon(ic) => taffy::Size {
                                width: known.width.unwrap_or(ic.size),
                                height: known.height.unwrap_or(ic.size),
                            },
                            Content::Path(pc) => taffy::Size {
                                width: known.width.unwrap_or(pc.size),
                                height: known.height.unwrap_or(pc.size),
                            },
                            _ => taffy::Size { width: known.width.unwrap_or(0.0), height: known.height.unwrap_or(0.0) },
                        }
                    },
                )
            },
        ));
    }

    pub(super) fn run_layout(&mut self) {
        for b in self.sub_loc_nodes.drain(..) {
            if let Some(e) = self.els.get_mut(b as usize) {
                e.flags.set(F_LOC_OVERRIDE | F_LOC_TRACKED, false);
            }
        }
        let (w, h) = (self.w as f32 / self.scale, self.h as f32 / self.scale);
        let root = self.els[self.root.idx as usize].node;
        self.compute_taffy_at(root, w, h);
        self.stats.layout_runs += 1;
        self.layout_version += 1;
        self.geometry_version += 1;
    }

    /// Runs Taffy layout strictly on relayout boundary `b`, pinning its outer size to its
    /// parent-assigned `(old_w, old_h)` and restoring its true style immediately after.
    /// Returns `true` when self-verification confirms the outer size did not change.
    fn run_sub_layout(&mut self, b: u32) -> bool {
        let (node, old_w, old_h, orig_layout) = {
            let e = &self.els[b as usize];
            (e.node, e.size.0, e.size.1, *e.layout)
        };
        if !old_w.is_finite() || !old_h.is_finite() || old_w <= 0.0 || old_h <= 0.0 {
            return false;
        }
        let style_exact = orig_layout.width == Len::Px(old_w)
            && orig_layout.height == Len::Px(old_h)
            && orig_layout.min_width == Len::Auto
            && orig_layout.min_height == Len::Auto
            && orig_layout.max_width == Len::Auto
            && orig_layout.max_height == Len::Auto
            && orig_layout.aspect.is_none();
        if !style_exact {
            taffy_ok(self.taffy.set_style(node, orig_layout.to_taffy_fixed(old_w, old_h)));
        }
        self.compute_taffy_at(node, old_w, old_h);
        let new_size = self.taffy.layout(node).map(|l| (l.size.width, l.size.height));
        // Restore `b`'s real style immediately. `set_style` clears only caches (`mark_dirty`);
        // `unrounded_layout` on `b` and its descendants remains intact for positioning.
        if !style_exact {
            taffy_ok(self.taffy.set_style(node, orig_layout.to_taffy()));
        }
        // `compute_layout_with_measure` resets `b`'s `location` to `(0, 0)`; preserve `b.lay_loc`
        // until an ancestor layout refreshes `b`'s Taffy location.
        let e = &mut self.els[b as usize];
        e.flags.set(F_LOC_OVERRIDE, true);
        if !e.loc_tracked() {
            e.flags.set(F_LOC_TRACKED, true);
            self.sub_loc_nodes.push(b);
        }
        matches!(
            new_size,
            Ok((nw, nh))
                if nw.is_finite() && nh.is_finite() && (nw - old_w).abs() <= 1e-3 && (nh - old_h).abs() <= 1e-3
        )
    }

    /// Attempts to resolve pending layout strictly inside queued relayout-boundary subtrees.
    /// Returns `false` if any boundary is invalid or fails self-verification, falling back to a
    /// full layout from `root`.
    pub(super) fn try_sub_layouts(&mut self) -> bool {
        let mut subs = std::mem::take(&mut self.sub_layouts);
        subs.retain(|&b| self.els.get(b as usize).is_some_and(|e| e.alive()));
        if subs.is_empty() {
            self.sub_layouts = subs;
            return false;
        }
        if subs.len() > 1 {
            subs.sort_unstable();
            subs.dedup();
        }
        let mark_gen = if subs.len() > 1 || !self.pos_dirty.is_empty() {
            let g = self.bump_path_gen();
            if self.on_path.len() < self.els.len() {
                self.on_path.resize(self.els.len(), 0);
            }
            for &b in &subs {
                self.on_path[b as usize] = g;
            }
            g
        } else {
            0
        };
        if subs.len() > 1 {
            let els = &self.els;
            let on_path = &self.on_path;
            subs.retain(|&b| {
                let mut cur = els[b as usize].parent;
                while cur != NONE {
                    if on_path[cur as usize] == mark_gen {
                        return false;
                    }
                    cur = els[cur as usize].parent;
                }
                true
            });
        }
        if subs.is_empty() || !subs.iter().all(|&b| self.is_relayout_boundary(b)) {
            subs.clear();
            self.sub_layouts = subs;
            return false;
        }

        // Position `pos_dirty` roots outside every queued boundary first so any ancestor `kid`
        // context is current before subtree positioning; keep interior ones for `on_path`.
        if !self.pos_dirty.is_empty() {
            let mut outside = std::mem::take(&mut self.pos_outside);
            outside.clear();
            let els = &self.els;
            let on_path = &self.on_path;
            self.pos_dirty.retain(|&r| {
                if !els.get(r as usize).is_some_and(|e| e.alive()) {
                    return false;
                }
                let mut cur = r;
                while cur != NONE {
                    if on_path[cur as usize] == mark_gen {
                        return true;
                    }
                    cur = els[cur as usize].parent;
                }
                outside.push(r);
                false
            });
            if !outside.is_empty() {
                outside.sort_unstable();
                outside.dedup();
                self.bump_path_gen();
                for &r in &outside {
                    if self.els[r as usize].alive() {
                        self.position_inner(r, false);
                    }
                }
                outside.clear();
            }
            self.pos_outside = outside;
        }

        let mut all_ok = true;
        for &b in &subs {
            if !self.run_sub_layout(b) {
                all_ok = false;
                break;
            }
        }
        if !all_ok {
            for &b in &subs {
                if self.els[b as usize].alive() {
                    let node = self.els[b as usize].node;
                    taffy_ok(self.taffy.mark_dirty(node));
                }
            }
            subs.clear();
            self.sub_layouts = subs;
            return false;
        }

        self.stats.layout_runs += 1;
        self.layout_version += 1;
        self.geometry_version += 1;

        let gen = self.bump_path_gen();
        if self.on_path.len() < self.els.len() {
            self.on_path.resize(self.els.len(), 0);
        }
        // Stamp boundaries first so upward walks from `touched` / `pos_dirty` stop at the boundary.
        for &b in &subs {
            self.on_path[b as usize] = gen;
        }
        let n = self.touched.len();
        for k in 0..n + self.pos_dirty.len() {
            let mut i = if k < n { self.touched[k] } else { self.pos_dirty[k - n] };
            if !self.els.get(i as usize).is_some_and(|e| e.alive()) {
                continue;
            }
            while (i as usize) < self.on_path.len() && self.on_path[i as usize] != gen {
                self.on_path[i as usize] = gen;
                let p = self.els[i as usize].parent;
                if p == NONE {
                    break;
                }
                i = p;
            }
        }
        for &b in &subs {
            self.position_inner(b, true);
        }
        self.bump_path_gen();
        subs.clear();
        self.sub_layouts = subs;
        true
    }

    /// A new empty draw list (one kept from an earlier rebuild when there is one).
    fn new_list(&mut self) -> u32 {
        if self.n_lists == self.lists.len() {
            self.lists.push(List::default());
        }
        let l = &mut self.lists[self.n_lists];
        l.items.clear();
        l.parent_list = NONE;
        l.parent_slot = 0;
        self.n_lists += 1;
        (self.n_lists - 1) as u32
    }

    /// The draw list element `i` owns (the canvas's for the root).
    pub(super) fn list_of(&self, i: u32) -> Option<usize> {
        let l = self.els[i as usize].own;
        (l != NONE && (l as usize) < self.n_lists).then_some(l as usize)
    }

    pub(super) fn rebuild_lists(&mut self) {
        self.n_lists = 0;
        self.order.clear();
        self.materials.clear();
        let canvas = self.new_list();
        let root = self.root.idx;
        self.els[root as usize].own = canvas;
        // (element, list, depth, the group whose list `list` is, the innermost group above)
        let mut stack = std::mem::take(&mut self.build_stack);
        stack.clear();
        stack.push((root, canvas, 0u32, NONE, NONE));
        let mut seen_layers = std::mem::take(&mut self.seen_layers);
        seen_layers.clear();
        while let Some((i, list, depth, lg, g)) = stack.pop() {
            let e = &self.els[i as usize];
            if !e.alive() {
                continue;
            }
            let (promoted, group) = (e.promoted(), e.group() && !e.promoted());
            let at = self.lists[list as usize].items.len() as u32;
            let own = if promoted || group {
                self.new_list()
            } else if i == root {
                canvas
            } else {
                NONE
            };
            let e = &mut self.els[i as usize];
            e.grp = g;
            e.own = own;
            if promoted {
                let pd = self.promoted.entry(i).or_default();
                pd.comp_slot = at;
                pd.comp_list = list;
                pd.cgrp = lg;
                e.slot = 0;
                e.slot_list = own;
                e.lgrp = NONE;
            } else {
                e.slot = at;
                e.slot_list = list;
                e.lgrp = lg;
                if let Some(pd) = self.promoted.get_mut(&i) {
                    pd.comp_list = u32::MAX;
                    pd.cgrp = NONE;
                }
            }
            if group {
                let gd = self.groups.entry(i).or_default();
                gd.gslot = at + 1;
                gd.gslot_list = list;
            } else if let Some(gd) = self.groups.get_mut(&i) {
                gd.gslot_list = u32::MAX;
            }
            let e = &self.els[i as usize];
            self.order.push(i);
            if e.has_material() {
                self.materials.push(i);
            }
            // What the children's items go into.
            let (kids_list, own_lg, own_g) = if promoted {
                self.lists[own as usize].parent_list = list;
                self.lists[own as usize].parent_slot = at;
                self.lists[list as usize].items.push(Item::Layer(i));
                self.lists[own as usize].items.push(Item::El(i));
                seen_layers.push((i, depth + 1));
                (own, NONE, g)
            } else if group {
                self.lists[own as usize].parent_list = list;
                self.lists[own as usize].parent_slot = at + 1;
                let l = &mut self.lists[list as usize].items;
                l.push(Item::El(i));
                l.push(Item::Group(i));
                (own, i, i)
            } else {
                self.lists[list as usize].items.push(Item::El(i));
                (list, lg, g)
            };
            let d = if promoted { depth + 1 } else { depth };
            for &c in self.els[i as usize].children.iter().rev() {
                stack.push((c, kids_list, d, own_lg, own_g));
            }
        }
        self.build_stack = stack;
        // Lists past the current ones keep their capacity, not their items.
        for l in &mut self.lists[self.n_lists..] {
            l.clear_storage();
        }
        // Rastered innermost first: a layer's composite is drawn into the layer around it.
        seen_layers.sort_unstable_by_key(|&(l, d)| std::cmp::Reverse((d, l)));
        self.layer_order.clear();
        self.layer_order.extend(seen_layers.iter().map(|&(i, _)| i));
        self.layer_work = true;
        for &(i, depth) in &seen_layers {
            let l = self.layers.entry(i).or_insert(Layer {
                w: 0,
                h: 0,
                depth,
                damage: Damage::default(),
                allocated: false,
            });
            l.depth = depth;
        }
        self.seen_layers = seen_layers;
        for l in &mut self.lists[..self.n_lists] {
            l.reset_bvh();
        }
        self.structure = false;
        self.geometry_version += 1;
    }

    /// Computes top-down containment metadata for `i`: `(definite_w, definite_h, in_baseline,
    /// may_shrink_main, child_lay_flags)`.
    fn containment_state(&self, i: u32, w: f32, h: f32, parent_flags: u8) -> (bool, bool, bool, bool, u8) {
        let e = &self.els[i as usize];
        let e_lay = *e.layout;
        let (def_w, def_h, in_baseline) = if e.parent == NONE {
            (true, true, false)
        } else {
            let p_lay = *self.els[e.parent as usize].layout;
            let p_def_w = parent_flags & LAY_DEF_W != 0;
            let p_def_h = parent_flags & LAY_DEF_H != 0;
            let p_base = parent_flags & LAY_BASELINE != 0;
            let px_ok = |l: Len| matches!(l, Len::Px(v) if v.is_finite());
            let pct_ok = |l: Len| matches!(l, Len::Pct(v) if v.is_finite());
            let inset_ok = |l: Len| matches!(l, Len::Px(v) | Len::Pct(v) if v.is_finite());
            if e_lay.position == Position::Absolute {
                let dw = px_ok(e_lay.width)
                    || (pct_ok(e_lay.width) && p_def_w)
                    || (inset_ok(e_lay.inset[side::LEFT]) && inset_ok(e_lay.inset[side::RIGHT]));
                let dh = px_ok(e_lay.height)
                    || (pct_ok(e_lay.height) && p_def_h)
                    || (inset_ok(e_lay.inset[side::TOP]) && inset_ok(e_lay.inset[side::BOTTOM]));
                (dw, dh, false)
            } else {
                let p_row = p_lay.direction == FlexDirection::Row;
                let align = e_lay.align_self.or(p_lay.align_items).unwrap_or(AlignItems::Stretch);
                let stretch_w = !p_row
                    && !p_lay.wrap
                    && p_def_w
                    && e_lay.width == Len::Auto
                    && align == AlignItems::Stretch
                    && e_lay.margin[side::LEFT] != Len::Auto
                    && e_lay.margin[side::RIGHT] != Len::Auto;
                let stretch_h = p_row
                    && !p_lay.wrap
                    && p_def_h
                    && e_lay.height == Len::Auto
                    && align == AlignItems::Stretch
                    && e_lay.margin[side::TOP] != Len::Auto
                    && e_lay.margin[side::BOTTOM] != Len::Auto;
                let dw = px_ok(e_lay.width) || (pct_ok(e_lay.width) && p_def_w) || stretch_w;
                let dh = px_ok(e_lay.height) || (pct_ok(e_lay.height) && p_def_h) || stretch_h;
                let base = p_base
                    || (p_row
                        && align == AlignItems::Baseline
                        && e_lay.margin[side::TOP] != Len::Auto
                        && e_lay.margin[side::BOTTOM] != Len::Auto);
                (dw, dh, base)
            }
        };

        let e_row = e_lay.direction == FlexDirection::Row;
        let rel = e_lay.position == Position::Relative;
        let anc_shrink_w = rel && (parent_flags & LAY_SHRINK_W != 0);
        let anc_shrink_h = rel && (parent_flags & LAY_SHRINK_H != 0);
        let main_constrained = if e_row {
            def_w || e_lay.max_width != Len::Auto || anc_shrink_w
        } else {
            def_h || e_lay.max_height != Len::Auto || anc_shrink_h
        };
        let may_shrink_main = if !main_constrained || e.children.is_empty() {
            false
        } else if e_lay.wrap
            || !e_lay.gap.is_finite()
            || e_lay.gap < 0.0
            || !w.is_finite()
            || !h.is_finite()
            || !e_lay.padding.iter().all(|v| v.is_finite())
        {
            true
        } else {
            let e_def_main = if e_row { def_w } else { def_h };
            let pad_main = if e_row {
                e_lay.padding[side::LEFT] + e_lay.padding[side::RIGHT]
            } else {
                e_lay.padding[side::TOP] + e_lay.padding[side::BOTTOM]
            };
            let inner_main = ((if e_row { w } else { h }) - pad_main).max(0.0);
            let mut sum_outer = 0.0f32;
            let mut flow_count = 0usize;
            let mut all_unshrunk = true;
            for &k in &e.children {
                let ke = &self.els[k as usize];
                if !ke.alive() || ke.layout.display == Display::None || ke.layout.position == Position::Absolute {
                    continue;
                }
                flow_count += 1;
                let (k_size, k_margin) = self
                    .taffy
                    .layout(ke.node)
                    .map(|l| {
                        if e_row {
                            (l.size.width, l.margin.left + l.margin.right)
                        } else {
                            (l.size.height, l.margin.top + l.margin.bottom)
                        }
                    })
                    .unwrap_or((0.0, 0.0));
                sum_outer += k_size + k_margin;
                if all_unshrunk && ke.layout.shrink > 0.0 {
                    let (k_main, k_min, k_max, k_pad) = if e_row {
                        (
                            ke.layout.width,
                            ke.layout.min_width,
                            ke.layout.max_width,
                            ke.layout.padding[side::LEFT] + ke.layout.padding[side::RIGHT],
                        )
                    } else {
                        (
                            ke.layout.height,
                            ke.layout.min_height,
                            ke.layout.max_height,
                            ke.layout.padding[side::TOP] + ke.layout.padding[side::BOTTOM],
                        )
                    };
                    let known_basis = if ke.layout.basis == Len::Auto && ke.layout.aspect.is_none() && k_pad.is_finite()
                    {
                        match k_main {
                            Len::Px(v) if v.is_finite() => Some(v),
                            Len::Pct(p) if e_def_main && p.is_finite() => Some(inner_main * (p / 100.0)),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let unshrunk = match known_basis {
                        Some(v) if k_max == Len::Auto => {
                            let floor = match k_min {
                                Len::Auto => Some(v.max(k_pad)),
                                Len::Px(m) if m.is_finite() => Some(v.max(m).max(k_pad)),
                                Len::Pct(p) if e_def_main && p.is_finite() => {
                                    Some(v.max(inner_main * (p / 100.0)).max(k_pad))
                                }
                                _ => None,
                            };
                            floor.is_some_and(|f| k_size >= f - 1e-3)
                        }
                        _ => false,
                    };
                    if !unshrunk {
                        all_unshrunk = false;
                    }
                }
            }
            let gaps = if flow_count > 1 { e_lay.gap * (flow_count - 1) as f32 } else { 0.0 };
            let total_outer = sum_outer + gaps;
            let provably_unshrunk =
                total_outer < inner_main - 1e-3 || (all_unshrunk && total_outer <= inner_main + 1e-3);
            !provably_unshrunk
        };
        let shrink_kids_w = if e_row { may_shrink_main } else { anc_shrink_w && !def_w };
        let shrink_kids_h = if !e_row { may_shrink_main } else { anc_shrink_h && !def_h };
        let child_flags = (if def_w { LAY_DEF_W } else { 0 })
            | (if def_h { LAY_DEF_H } else { 0 })
            | (if in_baseline { LAY_BASELINE } else { 0 })
            | (if shrink_kids_w { LAY_SHRINK_W } else { 0 })
            | (if shrink_kids_h { LAY_SHRINK_H } else { 0 });
        (def_w, def_h, in_baseline, may_shrink_main, child_flags)
    }

    /// Positions the subtree at `start` given its parent's context.
    pub(super) fn position(&mut self, start: u32) {
        self.position_inner(start, false);
    }

    fn position_inner(&mut self, start: u32, from_sub_layout: bool) {
        // Context of `start` from its parent.
        let s = self.scale;
        let p = self.els[start as usize].parent;
        let ctx = if p == NONE {
            Ctx { tclip: Rect::new(0, 0, self.w, self.h), wclip: Rect::HUGE, ..NO_CTX }
        } else {
            self.pos[p as usize].kid
        };
        let mut stack = std::mem::take(&mut self.pos_stack);
        stack.clear();
        stack.push((start, ctx));
        while let Some((i, c)) = stack.pop() {
            let node = self.els[i as usize].node;
            let use_saved_loc = if from_sub_layout { i == start } else { self.els[i as usize].loc_override() };
            let tlay = self
                .taffy
                .layout(node)
                .map(|l| (l.location.x, l.location.y, l.size.width, l.size.height))
                .unwrap_or_default();
            let (lx, ly) = if use_saved_loc { self.pos[i as usize].lay_loc } else { (tlay.0, tlay.1) };
            let lay = (lx, ly, tlay.2, tlay.3);
            let key = PosKey { c, lay };
            // Same context, same box, nothing changed under it: the subtree stands as it was.
            if i != start
                && self.pos[i as usize].pkey == Some(key)
                && !self.walk_all
                && self.on_path.get(i as usize).is_none_or(|&g| g != self.path_gen)
            {
                if from_sub_layout && self.els[i as usize].loc_override() {
                    self.els[i as usize].flags.set(F_LOC_OVERRIDE, false);
                }
                continue;
            }
            self.stats.positioned += 1;
            let (def_w, def_h, in_baseline, may_shrink_main, child_lay_flags) =
                self.containment_state(i, lay.2, lay.3, c.lay_flags);
            let ps = &mut self.pos[i as usize];
            ps.pkey = Some(key);
            if !use_saved_loc {
                ps.lay_loc = (lx, ly);
            }
            let e = &mut self.els[i as usize];
            if !use_saved_loc {
                e.flags.set(F_LOC_OVERRIDE, false);
            }
            e.flags.set(F_DEF_W, def_w);
            e.flags.set(F_DEF_H, def_h);
            e.flags.set(F_IN_BASELINE, in_baseline);
            e.flags.set(F_MAY_SHRINK_MAIN, may_shrink_main);
            let old_abs = e.abs;
            let old_wclip = e.wclip;
            let old_hidden = e.hidden();
            let promoted = e.promoted();
            // A group moves in whole pixels, after rounding, so its content rounds as at rest.
            let group = e.group() && !promoted;
            let (old_goff, old_gwclip) = if group {
                let gd = self.groups.get(&i).copied().unwrap_or_default();
                (gd.goff, gd.gwclip)
            } else {
                ((0, 0), Rect::EMPTY)
            };
            let (gx, gy) =
                if group { ((e.translate.0 * s).round() as i32, (e.translate.1 * s).round() as i32) } else { (0, 0) };
            let (tx, ty) = if group { (0.0, 0.0) } else { e.translate };
            let x = c.x + lay.0 + tx;
            let y = c.y + lay.1 + ty;
            // Text is laid out in its box's exact (unrounded) size: the wrap width and the
            // vertical centring come from it, not from the pixel rect. A box that grows or shrinks
            // by less than a pixel keeps its rect but can still change where the text breaks or
            // ellipsizes, so a size change re-records text even when the rect stands.
            let text_resized = e.size != (lay.2, lay.3) && matches!(e.content.as_ref(), Content::Text(_));
            e.size = (lay.2, lay.3);
            let x0 = px(x, s);
            let y0 = px(y, s);
            // A layer's size comes from its box alone: from its edges, a translation by a fraction
            // of a pixel would make it a pixel wider or narrower, and a resized layer is rastered
            // again whole (frame after frame while it moves).
            let abs = if promoted {
                Rect::new(x0, y0, (lay.2 * s).round() as i32, (lay.3 * s).round() as i32)
            } else {
                Rect::new(x0 + gx, y0 + gy, px(x + lay.2, s) - x0, px(y + lay.3, s) - y0)
            };
            // Inside a moving layer an element's target rect stands while its box moves: the
            // accessibility tree hears every box that moved, flagged or not.
            let boxed = e.abs != abs;
            e.abs = abs;
            e.wclip = c.wclip;
            let hidden = c.hidden || !e.shows_itself();
            let old = (e.trect, e.tclip, e.opacity, old_hidden, e.tgt);
            let mut comp_change = None;
            let (child_origin, child_tgt, child_opacity);
            if promoted {
                let pd = self.promoted.entry(i).or_default();
                let prect = abs.translate(-c.origin.0, -c.origin.1);
                let pop = c.opacity * e.visual.opacity;
                let changed_comp = prect != pd.prect
                    || pop != pd.popacity
                    || c.tclip != pd.pclip
                    || hidden != old_hidden
                    || pd.ptgt != c.tgt;
                if changed_comp {
                    comp_change = Some((pd.ptgt, pd.comp_shown()));
                }
                pd.ptgt = c.tgt;
                pd.prect = prect;
                pd.pclip = c.tclip;
                pd.popacity = pop;
                let pad = if e.vis_clip() { 0 } else { (LAYER_PAD * s).ceil() as i32 };
                if pad != pd.lpad {
                    comp_change = Some((pd.ptgt, pd.comp_shown()));
                    pd.lpad = pad;
                }
                e.tgt = i;
                e.trect = Rect::new(pad, pad, abs.w, abs.h);
                // No primitive can draw beyond this render target, even without an explicit
                // element clip. Keep that limit in positioning so deferred text is revisited
                // when the target grows, not only when an explicit ancestor clip changes.
                e.tclip = Rect::new(0, 0, abs.w.max(1) + 2 * pad, abs.h.max(1) + 2 * pad);
                e.opacity = 1.0;
                child_origin = (abs.x - pad, abs.y - pad);
                child_tgt = i;
                child_opacity = 1.0;
            } else {
                e.tgt = c.tgt;
                e.trect = abs.translate(-c.origin.0, -c.origin.1);
                e.tclip = c.tclip;
                e.opacity = c.opacity * e.visual.opacity;
                child_origin = c.origin;
                child_tgt = c.tgt;
                child_opacity = e.opacity;
            }
            e.flags.set(F_HIDDEN, hidden);
            let new = (e.trect, e.tclip, e.opacity, hidden, e.tgt);
            let mut flag = if text_resized
                || old.0.w != new.0.w
                || old.0.h != new.0.h
                || old.2 != new.2
                || old.3 != new.3
                || old.4 != new.4
            {
                PAINT
            } else if old.0 != new.0 || old.1 != new.1 {
                // Inherited clipping is applied by collect(), not baked into local primitives.
                // Refresh clipped bounds/damage without re-recording fixed-size descendants.
                MOVE
            } else {
                0
            };
            let pending = e.text_pending() && flag & MOVE != 0;
            let clip_self = e.vis_clip();
            let mut child_tclip = if clip_self { e.tclip.intersect(&e.trect) } else { e.tclip };
            let mut child_wclip = if clip_self { c.wclip.intersect(&abs) } else { c.wclip };
            // A layer's content is laid on its pixel origin: moved by a fraction of a pixel, the
            // children would round to other pixels inside it and the layer would be rastered
            // again every frame of the motion. The composite is pixel-aligned anyway.
            let (fx, fy) = if promoted { (x - abs.x as f32 / s, y - abs.y as f32 / s) } else { (0.0, 0.0) };
            let (mut cx, mut cy) = (x - fx - e.scroll.0, y - fy - e.scroll.1);
            // A group's content is laid out as if it stood still and unscrolled, unclipped by
            // what is around it: its offset and those clips are applied when it is drawn.
            let mut moved = None;
            let (mut ghit_changed, mut gslot_list, mut gslot) = (false, NONE, 0);
            if group {
                let goff = (gx - (e.scroll.0 * s).round() as i32, gy - (e.scroll.1 * s).round() as i32);
                let gd = self.groups.entry(i).or_default();
                if goff != gd.goff || child_tclip != gd.gclip {
                    moved = Some((gd.goff, gd.gclip));
                }
                gd.goff = goff;
                gd.gclip = child_tclip;
                gd.gwclip = child_wclip;
                ghit_changed = gd.goff != old_goff || gd.gwclip != old_gwclip;
                gslot_list = gd.gslot_list;
                gslot = gd.gslot;
                (child_tclip, child_wclip) = (Rect::HUGE, Rect::HUGE);
                (cx, cy) = (x, y);
            }
            let kid = Ctx {
                x: cx,
                y: cy,
                origin: child_origin,
                tgt: child_tgt,
                tclip: child_tclip,
                wclip: child_wclip,
                opacity: child_opacity,
                hidden,
                lay_flags: child_lay_flags,
            };
            self.pos[i as usize].kid = kid;
            let hit_changed = e.abs != old_abs || e.wclip != old_wclip || hidden != old_hidden;
            let hidden_changed = hidden != old_hidden;
            let (slot_list, slot) = (e.slot_list, e.slot);
            let (comp_list, comp_slot, cg) = if promoted {
                let pd = self.promoted_of(i);
                (pd.comp_list, pd.comp_slot, pd.cgrp)
            } else {
                (u32::MAX, 0, NONE)
            };
            if pending && self.pending_text_shows(i) {
                flag = PAINT;
            }
            if flag != 0 {
                self.flag(i, flag);
            } else if boxed || moved.is_some() {
                self.access_touch(i);
            }
            if hit_changed {
                self.stale_at(slot_list, slot, true);
                if promoted && hidden_changed {
                    self.stale_at(comp_list, comp_slot, true);
                }
            }
            if group && (ghit_changed || hidden_changed) {
                self.stale_at(gslot_list, gslot, true);
            }
            if let Some((pt, r)) = comp_change {
                self.damage_grp(cg, pt, r);
                self.update_comp(i);
            }
            if let Some((off, clip)) = moved {
                self.group_moved(i, off, clip);
            }
            if promoted {
                let pad = self.promoted_of(i).lpad;
                let (w, h) = (abs.w.max(1) + 2 * pad, abs.h.max(1) + 2 * pad);
                if let Some(l) = self.layers.get_mut(&i) {
                    if l.w != w || l.h != h {
                        l.w = w;
                        l.h = h;
                        l.allocated = false;
                        l.damage = Damage::default();
                        l.damage.add(Rect::new(0, 0, w, h));
                        self.layer_work = true;
                    }
                }
            }
            let kids = &self.els[i as usize].children;
            stack.extend(kids.iter().rev().map(|&k| (k, kid)));
        }
        self.pos_stack = stack;
    }

    fn record(&mut self, i: u32) {
        self.use_images(i);
        let s = self.scale;
        let mut prims = std::mem::take(&mut self.els[i as usize].prims);
        prims.clear();
        let mut text_pending = false;
        let mut text_margin = 0;
        let vis = self.vis_clip(i);
        let e = &self.els[i as usize];
        if !e.hidden() && e.trect.w > 0 && e.trect.h > 0 {
            let (w, h) = (e.trect.w, e.trect.h);
            let v = &e.visual;
            let x = e.visual_extra.as_deref();
            let mut r = Rect::new(0, 0, w, h);
            if v.scale != 1.0 || v.scale_x != 1.0 {
                let (nw, nh) = ((w as f32 * v.scale * v.scale_x).round() as i32, (h as f32 * v.scale).round() as i32);
                r = Rect::new((w - nw) / 2, (h - nh) / 2, nw, nh);
            }
            let v_plate = x.and_then(|e| e.plate);
            let plate = if v_plate.is_some() { plate_rect(v_plate, Rect::new(0, 0, w, h), s) } else { r };
            let radius = v.radius * s * v.scale;
            let bg = if e.disabled() {
                v.bg
            } else if e.lit() {
                let bg_lit = x.and_then(|e| e.bg_lit);
                let bg_lit_press = x.and_then(|e| e.bg_lit_press);
                if e.pressed() { bg_lit_press.or(bg_lit) } else { bg_lit }.or(v.bg)
            } else if e.focused() && x.is_some_and(|e| e.bg_focus.is_some()) {
                x.and_then(|e| e.bg_focus)
            } else if e.pressed() {
                x.and_then(|e| e.bg_press.or(e.bg_hover)).or(v.bg)
            } else if e.hovered() {
                x.and_then(|e| e.bg_hover).or(v.bg)
            } else {
                v.bg
            };
            // A layer's are drawn where it is composited (`collect_list`).
            if !e.promoted() {
                under_plate(x, plate, radius, s, 1.0, |p| prims.push(p));
            }
            let border_color =
                if e.focused() { x.and_then(|e| e.border_focus).unwrap_or(v.border_color) } else { v.border_color };
            if bg.is_some() || v.border > 0.0 {
                prims.push(Prim::Quad {
                    rect: plate,
                    radius,
                    square: v.square,
                    fill: bg.unwrap_or(TRANSPARENT),
                    border: v.border * s,
                    border_color,
                });
            }
            // The bottom line: inside the rounded plate, clipped to it by drawing it as a thin
            // quad over the plate's flat part (radius-wide insets at the corners).
            let underline = x.and_then(|e| e.underline);
            let underline_focus = x.and_then(|e| e.underline_focus);
            let line = if e.focused() {
                underline_focus.map(|c| (c, 2.0)).or(underline.map(|c| (c, 1.0)))
            } else {
                underline.map(|c| (c, 1.0))
            };
            if let Some((c, th)) = line {
                let th = (th * s).round().max(1.0) as i32;
                let inset = (radius * 0.5).round() as i32;
                prims.push(Prim::Quad {
                    rect: Rect::new(plate.x + inset, plate.b() - th, (plate.w - 2 * inset).max(0), th),
                    radius: 0.0,
                    square: 0,
                    fill: c,
                    border: 0.0,
                    border_color: TRANSPARENT,
                });
            }
            let fg = if e.disabled() {
                x.and_then(|e| e.fg_disabled).unwrap_or(v.fg)
            } else if e.off() {
                x.and_then(|e| e.fg_off).unwrap_or(v.fg)
            } else if e.hovered() || e.pressed() {
                x.and_then(|e| e.fg_hover).unwrap_or(v.fg)
            } else {
                v.fg
            };
            match e.content.as_ref() {
                Content::Text(t) => {
                    let st = t.style(s).scaled(v.scale);
                    let pad_px = (2.0 * s) as i32;
                    let underline_hover = e.vis_underline_hover();
                    let outside = !underline_hover && !e.trect.inflate(pad_px).intersects(&vis);
                    if outside {
                        text_margin = pad_px + self.text.ink_margin(&t.text, t.weight, st.size);
                    }
                    if outside && !e.trect.inflate(text_margin).intersects(&vis) {
                        text_pending = true;
                    } else {
                        let pad = e.layout.padding;
                        let pl = (pad[3] * s).round() as i32;
                        // Layout constraints are local and translation-invariant. Rounded world
                        // edges may differ by a pixel as an ancestor moves; they are raster bounds,
                        // never a new text wrapping constraint.
                        let cw = text_width_px(e.size.0 - pad[3] - pad[1], s);
                        let para = self.text.layout(&t.text, &st, cw, t.max_lines(), t.align);
                        let content_h = ((e.size.1 - pad[0] - pad[2]).max(0.0) * s).round() as i32;
                        let y = (pad[0] * s).round() as i32 + (content_h - para.h) / 2;

                        let mut clip = Rect::new(0, 0, w, h).inflate((2.0 * s) as i32);
                        let sweep = x.and_then(|e| e.sweep.map(|at| crate::style::Sweep { at, lit: e.sweep_fg }));
                        let text_rotate = x.map_or(0.0, |e| e.text_rotate);
                        let text_origin = x.map_or([0.0; 2], |e| e.text_origin);
                        let units = match x.and_then(|e| e.units.as_ref()) {
                            Some(u) if u.fx.len() <= crate::style::UnitFx::MAX_UNITS => Some(u.clone()),
                            _ if text_rotate != 0.0 => Some(Default::default()),
                            _ => None,
                        };
                        match units {
                            Some(u) => {
                                // A unit moves at most a line, scales 2×, turns 45° and glows 16
                                // (`UnitFx::clamped`); the text turns about its centre and `text-origin`.
                                clip = clip.inflate((st.line.ceil() as i32 * 2).max(para.w / 2 + para.h));
                                let turn = (text_rotate, [text_origin[0] * s * v.scale, text_origin[1] * s * v.scale]);
                                // About a far origin the text sweeps an arc as wide as the origin is far.
                                let far = turn.1[0].abs().max(turn.1[1].abs()) * 2.0;
                                clip = clip.inflate(far.ceil() as i32);
                                self.text.prims_units(&para, pl, y, fg, sweep, &u, turn, s * v.scale, clip, &mut prims)
                            }
                            _ => self.text.prims_para(&para, pl, y, fg, sweep, clip, &mut prims),
                        }
                        if underline_hover && e.hovered() && para.ink_w > 0 {
                            let x0 = pl
                                + match t.align {
                                    crate::text::Align::Start => 0,
                                    crate::text::Align::Center => (cw - para.ink_w) / 2,
                                    crate::text::Align::End => cw - para.ink_w,
                                };
                            let uy = y + para.h - (2.0 * s).round() as i32;
                            prims.push(Prim::Quad {
                                rect: Rect::new(x0, uy, para.ink_w.min(w), s.round().max(1.0) as i32),
                                radius: 0.0,
                                square: 0,
                                fill: fg,
                                border: 0.0,
                                border_color: TRANSPARENT,
                            });
                        }
                    }
                }
                Content::Icon(ic) if ic.named => {
                    let (cx, cy) = (r.x as f32 + r.w as f32 * 0.5, r.y as f32 + r.h as f32 * 0.5);
                    self.text.mark_prims(ic.icon, ic.cut, ic.size * s * v.scale, cx, cy, fg, &mut prims);
                }
                Content::Path(pc) => {
                    let (cx, cy) = (r.x as f32 + r.w as f32 * 0.5, r.y as f32 + r.h as f32 * 0.5);
                    self.text.shape_prims(&pc.shape, pc.size * s * v.scale, cx, cy, fg, &mut prims);
                }
                // A size with no icon named: nothing to draw.
                Content::Icon(_) => {}
                Content::Image(a) => self.image_prim(r, radius, a, 1.0, &mut prims),
                Content::ImageCrossfade(x) => {
                    self.image_prim(r, radius, &x.from, 1.0 - x.mix, &mut prims);
                    self.image_prim(r, radius, &x.to, x.mix, &mut prims);
                }
                Content::Effect(a, b) => {
                    for f in std::iter::once(a).chain(b.iter()) {
                        prims.push(Prim::Effect {
                            rect: r,
                            image: f.image.id(),
                            effect: f.effect.0,
                            params: f.params,
                            opacity: f.opacity,
                        });
                    }
                }
                Content::None => {}
            }
            let op = e.opacity;
            if op < 1.0 {
                for p in prims.iter_mut() {
                    *p = p.faded(op);
                }
            }
            // Over the rest and never faded: an invisible hit area shows where the focus is.
            if e.ring() {
                focus_visual(Rect::new(0, 0, w, h), v.radius * s, s, &mut prims);
            }
        }
        let local = prims.iter().fold(Rect::EMPTY, |a, p| a.union(&p.bounds()));
        let pages = prims.iter().fold(0, |m, p| match p {
            Prim::Glyph { uv, .. } | Prim::GlyphXf { uv, .. } => m | crate::text::page_mask(*uv),
            _ => m,
        });
        self.text.repage(self.els[i as usize].pages, pages);
        let e = &mut self.els[i as usize];
        e.pages = pages;
        let added = pages & !e.page_tracked;
        if added != 0 {
            e.page_tracked |= added;
            let mut m = added;
            while m != 0 {
                let p = m.trailing_zeros() as usize;
                m &= m - 1;
                self.page_els[p].push(i);
            }
        }
        e.prims = prims;
        e.local = local;
        e.flags.set(F_TEXT_PENDING, text_pending);
        e.text_margin = text_margin;
    }

    /// The damage audit (a contract, `audit`): every live element this frame's paint did not
    /// handle is recorded again and compared with what it shows, and its painted box with where it
    /// is now. A difference is a change that reached an element without its flag: a setter that
    /// missed `PAINT` or `MOVE` (`runtime.md`, "What each phase may do"). What it shows is left
    /// as it was.
    fn audit_damage(&mut self) {
        let mut fresh = vec![false; self.els.len()];
        for &i in &self.audit_fresh {
            fresh[i as usize] = true;
        }
        for i in 0..self.els.len() as u32 {
            if fresh[i as usize] || !self.els[i as usize].alive() {
                continue;
            }
            let e = &self.els[i as usize];
            let kept = (e.prims.clone(), e.local, e.text_pending(), e.text_margin);
            let kept_pages = e.pages;
            let painted = e.shown(kept.1);
            self.record(i);
            let e = &mut self.els[i as usize];
            // Text that scrolled out keeps what it drew (it is deferred, not stale).
            let same = e.prims == kept.0 || (e.text_pending() && !kept.2);
            let (prims, local, pending, margin) = kept;
            let now = std::mem::replace(&mut e.prims, prims);
            let diff = (!same).then(|| (now, what(e)));
            e.local = local;
            e.flags.set(F_TEXT_PENDING, pending);
            e.text_margin = margin;
            let now_pages = std::mem::replace(&mut e.pages, kept_pages);
            self.text.repage(now_pages, kept_pages);
            if self.text.reset || self.text.has_stale() || self.text.slug.as_ref().is_some_and(|s| s.has_reset()) {
                // The atlas filled while recording again: tiles moved, nothing can be compared.
                // This frame paints everything with text again.
                self.paint();
                return;
            }
            let e = &self.els[i as usize];
            if let Some((now, kind)) = diff {
                panic!(
                    "damage audit: element {i} ({kind}) draws differently than it shows, without a paint flag \
                     (a setter missed PAINT)\n shows: {:?}\n draws: {now:?}",
                    e.prims
                );
            }
            assert!(
                painted == e.painted,
                "damage audit: element {i} ({}) is at {painted:?} but shows at {:?}, without a move flag (a setter missed MOVE)",
                what(e),
                e.painted
            );
        }
    }

    fn image_prim(&self, r: Rect, radius: f32, a: &ImageContent, k: f32, out: &mut Vec<Prim>) {
        let (iw, ih) = a.image.size();
        let uv = if a.fit_square && iw != ih {
            let side = iw.min(ih) as f32;
            let (u, v) = ((iw as f32 - side) * 0.5 / iw as f32, (ih as f32 - side) * 0.5 / ih as f32);
            [u, v, 1.0 - u, 1.0 - v]
        } else {
            [0.0, 0.0, 1.0, 1.0]
        };
        if a.opacity * k > 0.0 {
            let hdr = a.hdr && a.image.has_gain_map();
            out.push(Prim::Image { rect: r, image: a.image.id(), uv, radius, opacity: a.opacity * k, hdr });
        }
    }

    fn paint(&mut self) {
        // Atlas pages evicted for others' glyphs (or full reset): only elements holding glyphs on
        // the affected pages are repainted.
        let mut stale = self.text.take_stale();
        if self.text.reset {
            self.text.reset = false;
            stale = u64::MAX;
        }
        if stale != 0 {
            let mut m = stale;
            while m != 0 {
                let p = m.trailing_zeros() as usize;
                m &= m - 1;
                if self.page_els[p].is_empty() {
                    continue;
                }
                let bit = 1u64 << p;
                let mut list = std::mem::take(&mut self.page_els[p]);
                for i in list.drain(..) {
                    let e = &mut self.els[i as usize];
                    e.page_tracked &= !bit;
                    let repaint = e.alive() && e.pages & bit != 0;
                    if repaint {
                        self.flag(i, PAINT);
                    }
                }
                self.page_els[p] = list;
            }
        }
        if self.text.slug.as_mut().is_some_and(|s| s.take_reset()) {
            for i in 0..self.els.len() as u32 {
                let repaint = {
                    let e = &self.els[i as usize];
                    e.alive() && e.prims.iter().any(|p| matches!(p, Prim::Slug { .. }))
                };
                if repaint {
                    self.flag(i, PAINT);
                }
            }
        }
        let mut changed = std::mem::take(&mut self.changed);
        for i in changed.drain(..) {
            let invalid = std::mem::take(&mut self.els[i as usize].invalid);
            if invalid == 0 || !self.els[i as usize].alive() {
                continue;
            }
            if crate::audit::on() {
                self.audit_fresh.push(i);
            }
            let (tgt, old, lg) = {
                let e = &self.els[i as usize];
                (e.tgt, e.painted, e.lgrp)
            };
            if invalid & PAINT != 0 {
                self.stats.painted += 1;
                self.record(i);
            } else {
                self.stats.moved += 1;
            }
            let e = &mut self.els[i as usize];
            // Kept as drawn: clipped by the clip it was drawn under, so a later damage of the old
            // pixels covers all of them even after the clip has changed (a clipping parent that
            // moved inside a layer's margin).
            e.painted = e.shown(e.local);
            let promoted = e.promoted();
            self.stale_chunk(i, false);
            // Where it was and where it is, in the group and on the target it is drawn in now.
            // When those changed (a layer or a group made above it), where it showed before was
            // damaged at the change (`damage_under`).
            self.damage_grp(lg, tgt, old);
            self.damage_own(i);
            if promoted {
                self.update_comp(i);
            }
        }
        // Keep the queue's storage for the next frame's paint changes.
        changed.append(&mut self.changed);
        self.changed = changed;
    }

    /// A promoted element's composite (its layer quad and shadow in the parent target): recompute
    /// its bounds and damage them there. Its layer is not touched.
    pub(super) fn update_comp(&mut self, i: u32) {
        let e = &self.els[i as usize];
        let hidden = e.hidden();
        let shadow_opt = e.shadow();
        let plate_opt = e.plate();
        let pd = self.promoted.entry(i).or_default();
        let mut cp = pd.layer_dst();
        if let Some(sh) = shadow_opt {
            let shadow = if plate_opt.is_some() { plate_rect(plate_opt, pd.prect, self.scale) } else { cp };
            cp = cp.union(
                &shadow
                    .translate(0, (sh.dy * self.scale).round() as i32)
                    .inflate((sh.sigma * self.scale * 3.0).ceil() as i32 + 1),
            );
        }
        pd.comp_painted = if hidden { Rect::EMPTY } else { cp };
        self.stale_chunk(i, true);
        self.damage_comp(i);
    }

    fn stale_chunk(&mut self, i: u32, comp: bool) {
        let (l, at, content) = if comp {
            let pd = self.promoted_of(i);
            (pd.comp_list, pd.comp_slot, None)
        } else {
            let e = &self.els[i as usize];
            let content = self.groups.get(&i).map(|gd| (gd.gslot_list, gd.gslot));
            (e.slot_list, e.slot, content)
        };
        // A group's content item stands right after its own (it may start the next leaf).
        self.stale_at(l, at, false);
        if let Some((gl, ga)) = content {
            self.stale_at(gl, ga, false);
        }
    }

    /// Marks the leaf holding slot `at` in list `l` dirty and propagates up through enclosing
    /// group/layer lists to the root. Stops early once an ancestor leaf already carries the needed
    /// dirty state.
    fn stale_at(&mut self, mut l: u32, mut at: u32, hit_changed: bool) {
        while (l as usize) < self.n_lists {
            let list = &mut self.lists[l as usize];
            let leaf = at as usize / CHUNK;
            if leaf >= list.leaf_dirty.len() {
                break;
            }
            let already_leaf = list.leaf_dirty[leaf];
            let already_hit = !hit_changed || matches!(list.bvh, BvhDirty::Partial { hit: true } | BvhDirty::Full);
            if already_leaf && already_hit {
                break;
            }
            if !already_leaf {
                list.leaf_dirty[leaf] = true;
                match &mut list.bvh {
                    BvhDirty::Clean => {
                        list.dirty_leaves.push(leaf as u32);
                        list.bvh = BvhDirty::Partial { hit: hit_changed };
                    }
                    BvhDirty::Partial { hit } => {
                        list.dirty_leaves.push(leaf as u32);
                        *hit |= hit_changed;
                    }
                    BvhDirty::Full => {}
                }
            } else if hit_changed {
                if let BvhDirty::Partial { hit } = &mut list.bvh {
                    *hit = true;
                }
            }
            if list.parent_list == NONE {
                break;
            }
            at = list.parent_slot;
            l = list.parent_list;
        }
    }

    /// Ensures the 4-ary BVH of element `key`'s draw list is clean and returns its root bounds.
    fn ensure_bounds(&mut self, key: u32) -> BvhBounds {
        let Some(li) = self.list_of(key) else { return BvhBounds::default() };
        self.ensure_bounds_list(li)
    }

    /// Recomputes only dirty leaves of list `li` and refits affected internal nodes bottom-up in
    /// O(k log_4 N) (or linearly when most leaves are dirty).
    pub(super) fn ensure_bounds_list(&mut self, li: usize) -> BvhBounds {
        if li >= self.n_lists {
            return BvhBounds::default();
        }
        if matches!(self.lists[li].bvh, BvhDirty::Clean) {
            return self.lists[li].root;
        }
        let n_leaves = self.lists[li].leaves.len();
        if n_leaves == 0 {
            let l = &mut self.lists[li];
            l.root = BvhBounds::default();
            l.bvh = BvhDirty::Clean;
            l.dirty_leaves.clear();
            return BvhBounds::default();
        }
        let full = matches!(self.lists[li].bvh, BvhDirty::Full) || self.lists[li].dirty_leaves.len() * 4 >= n_leaves;
        if full {
            self.lists[li].bvh = BvhDirty::Partial { hit: true };
            self.lists[li].dirty_leaves.clear();
            for leaf in 0..n_leaves {
                if self.lists[li].leaf_dirty[leaf] {
                    let b = self.compute_leaf_bounds(li, leaf);
                    let l = &mut self.lists[li];
                    l.leaves.set(leaf, b);
                    l.leaf_dirty[leaf] = false;
                }
            }
            let l = &mut self.lists[li];
            if l.n_levels == 0 {
                l.root = l.leaves.get(0);
            } else {
                let dst0 = &mut l.levels[0];
                for p in 0..dst0.len() {
                    let start = p * BVH_B;
                    let end = (start + BVH_B).min(n_leaves);
                    let acc = l.leaves.union_range(start, end);
                    dst0.set(p, acc);
                }
                for lv in 1..l.n_levels {
                    let (prev, rest) = l.levels.split_at_mut(lv);
                    let prev = &prev[lv - 1];
                    let prev_len = prev.len();
                    let dst = &mut rest[0];
                    for p in 0..dst.len() {
                        let start = p * BVH_B;
                        let end = (start + BVH_B).min(prev_len);
                        let acc = prev.union_range(start, end);
                        dst.set(p, acc);
                    }
                }
                l.root = l.levels[l.n_levels - 1].get(0);
            }
            l.bvh = BvhDirty::Clean;
            return l.root;
        }

        let mut dirty = std::mem::take(&mut self.lists[li].dirty_leaves);
        for &leaf_u32 in &dirty {
            let leaf = leaf_u32 as usize;
            let b = self.compute_leaf_bounds(li, leaf);
            let l = &mut self.lists[li];
            l.leaves.set(leaf, b);
            l.leaf_dirty[leaf] = false;
        }
        let l = &mut self.lists[li];
        if l.n_levels == 0 {
            l.root = l.leaves.get(0);
        } else {
            let mut cur_len = n_leaves;
            for lv in 0..l.n_levels {
                for idx in &mut dirty {
                    *idx /= BVH_B as u32;
                }
                if dirty.len() > 1 {
                    dirty.sort_unstable();
                    dirty.dedup();
                }
                if lv == 0 {
                    let leaves = &l.leaves;
                    let dst = &mut l.levels[0];
                    for &p_u32 in &dirty {
                        let p = p_u32 as usize;
                        let start = p * BVH_B;
                        let end = (start + BVH_B).min(cur_len);
                        let acc = leaves.union_range(start, end);
                        dst.set(p, acc);
                    }
                } else {
                    let (prev, rest) = l.levels.split_at_mut(lv);
                    let prev = &prev[lv - 1];
                    let dst = &mut rest[0];
                    for &p_u32 in &dirty {
                        let p = p_u32 as usize;
                        let start = p * BVH_B;
                        let end = (start + BVH_B).min(cur_len);
                        let acc = prev.union_range(start, end);
                        dst.set(p, acc);
                    }
                }
                cur_len = l.levels[lv].len();
            }
            l.root = l.levels[l.n_levels - 1].get(0);
        }
        dirty.clear();
        l.dirty_leaves = dirty;
        l.bvh = BvhDirty::Clean;
        l.root
    }

    fn compute_leaf_bounds(&mut self, li: usize, leaf: usize) -> BvhBounds {
        let start = leaf * CHUNK;
        let end = (start + CHUNK).min(self.lists[li].items.len());
        let mut b = BvhBounds::default();
        for j in start..end {
            let it = self.lists[li].items[j];
            let ib = self.item_bounds(it);
            b.union_in_place(&ib);
        }
        b
    }

    fn item_bounds(&mut self, it: Item) -> BvhBounds {
        match it {
            Item::El(i) => {
                let e = &self.els[i as usize];
                if !e.alive() {
                    return BvhBounds::default();
                }
                let paint = e.painted;
                let hit = if e.hidden() { Rect::EMPTY } else { e.abs.intersect(&e.wclip) };
                let pending = if e.text_pending() && !e.hidden() {
                    e.trect.inflate(e.text_margin).intersect(&e.tclip)
                } else {
                    Rect::EMPTY
                };
                BvhBounds { paint, hit, pending }
            }
            Item::Layer(i) => {
                let e = &self.els[i as usize];
                if !e.alive() || e.hidden() {
                    return BvhBounds::default();
                }
                let child = self.ensure_bounds(i);
                let pd = self.promoted_of(i);
                BvhBounds { paint: pd.comp_painted, hit: child.hit, pending: Rect::EMPTY }
            }
            Item::Group(g) => {
                let e = &self.els[g as usize];
                if !e.alive() || e.hidden() {
                    return BvhBounds::default();
                }
                let child = self.ensure_bounds(g);
                let gd = self.group_of(g);
                let (dx, dy) = gd.goff;
                let paint = if child.paint.is_empty() {
                    Rect::EMPTY
                } else {
                    child.paint.translate(dx, dy).intersect(&gd.gclip)
                };
                let hit =
                    if child.hit.is_empty() { Rect::EMPTY } else { child.hit.translate(dx, dy).intersect(&gd.gwclip) };
                let pending = if child.pending.is_empty() {
                    Rect::EMPTY
                } else {
                    child.pending.translate(dx, dy).intersect(&gd.gclip)
                };
                BvhBounds { paint, hit, pending }
            }
        }
    }

    /// Group `g` moved (or its clip changed) from `old_off` / `old_clip`: its content's old and
    /// new places are damaged, and text it had left unrecorded off its clip comes into view.
    fn group_moved(&mut self, g: u32, old_off: (i32, i32), old_clip: Rect) {
        let b = self.ensure_bounds(g).paint;
        let e = &self.els[g as usize];
        let gd = self.group_of(g);
        let (lg, tgt, off, clip, gl, ga) = (e.lgrp, e.tgt, gd.goff, gd.gclip, gd.gslot_list, gd.gslot);
        if !b.is_empty() {
            self.damage_grp(lg, tgt, b.translate(old_off.0, old_off.1).intersect(&old_clip));
            self.damage_grp(lg, tgt, b.translate(off.0, off.1).intersect(&clip));
        }
        self.stale_at(gl, ga, false);
        self.reveal_text(g);
    }

    /// Records the deferred text in group `g`'s content that its clip now shows, using the 4-ary
    /// `pending` BVH: O(1) when no text is deferred, O(log N + k) otherwise.
    fn reveal_text(&mut self, g: u32) {
        if self.els[g as usize].hidden() {
            return;
        }
        let Some(li) = self.list_of(g) else { return };
        if self.lists[li].root.pending.is_empty() {
            return;
        }
        let vis = self.group_vis(g);
        if vis.is_empty() || !self.lists[li].root.pending.intersects(&vis) {
            return;
        }
        let mut revealed = std::mem::take(&mut self.walk);
        revealed.clear();
        self.reveal_collect(li, vis, &mut revealed);
        for &i in &revealed {
            self.flag(i, PAINT);
        }
        revealed.clear();
        self.walk = revealed;
    }

    fn reveal_collect(&self, li: usize, vis: Rect, out: &mut Vec<u32>) {
        let list = &self.lists[li];
        if list.leaves.is_empty() || !list.root.pending.intersects(&vis) {
            return;
        }
        if list.n_levels == 0 {
            self.reveal_leaf(list, 0, vis, out);
            return;
        }
        let mut stack = [(0usize, 0usize); 64];
        let mut sp = 1usize;
        stack[0] = (list.n_levels - 1, 0);
        while sp > 0 {
            sp -= 1;
            let (lv, idx) = stack[sp];
            if lv == 0 {
                let start = idx * BVH_B;
                let end = (start + BVH_B).min(list.leaves.len());
                for (offset, b) in list.leaves.pending[start..end].iter().enumerate() {
                    if b.intersects(&vis) {
                        self.reveal_leaf(list, start + offset, vis, out);
                    }
                }
            } else {
                let child_lv = lv - 1;
                let child_pending = &list.levels[child_lv].pending;
                let start = idx * BVH_B;
                let end = (start + BVH_B).min(child_pending.len());
                for (c, b) in child_pending[start..end].iter().enumerate().rev() {
                    if b.intersects(&vis) && sp < stack.len() {
                        stack[sp] = (child_lv, start + c);
                        sp += 1;
                    }
                }
            }
        }
    }

    fn reveal_leaf(&self, list: &List, leaf: usize, vis: Rect, out: &mut Vec<u32>) {
        let start = leaf * CHUNK;
        let end = (start + CHUNK).min(list.items.len());
        for &it in &list.items[start..end] {
            match it {
                Item::El(i) => {
                    let e = &self.els[i as usize];
                    if e.alive() && e.text_pending() && !e.hidden() {
                        let clip = e.tclip.intersect(&vis);
                        if e.trect.inflate(e.text_margin).intersects(&clip) {
                            out.push(i);
                        }
                    }
                }
                Item::Group(h) => {
                    let e = &self.els[h as usize];
                    if !e.alive() || e.hidden() {
                        continue;
                    }
                    let gd = self.group_of(h);
                    let hvis = vis.intersect(&gd.gclip).translate(-gd.goff.0, -gd.goff.1);
                    if !hvis.is_empty() {
                        if let Some(child_li) = self.list_of(h) {
                            self.reveal_collect(child_li, hvis, out);
                        }
                    }
                }
                Item::Layer(_) => {}
            }
        }
    }

    fn collect(&mut self, tgt: u32, region: Rect, out: &mut Vec<Draw>) {
        out.clear();
        let li = if tgt == 0 {
            if self.n_lists == 0 {
                return;
            }
            0
        } else {
            let Some(li) = self.list_of(tgt) else { return };
            li
        };
        self.ensure_bounds_list(li);
        self.collect_list(li, region, out);
    }

    fn collect_list(&self, li: usize, region: Rect, out: &mut Vec<Draw>) {
        let list = &self.lists[li];
        if list.leaves.is_empty() || !list.root.paint.intersects(&region) {
            return;
        }
        if list.n_levels == 0 {
            self.collect_leaf(list, 0, region, out);
            return;
        }
        let mut stack = [(0usize, 0usize); 64];
        let mut sp = 1usize;
        stack[0] = (list.n_levels - 1, 0);
        while sp > 0 {
            sp -= 1;
            let (lv, idx) = stack[sp];
            if lv == 0 {
                let start = idx * BVH_B;
                let end = (start + BVH_B).min(list.leaves.len());
                for (offset, b) in list.leaves.paint[start..end].iter().enumerate() {
                    if b.intersects(&region) {
                        self.collect_leaf(list, start + offset, region, out);
                    }
                }
            } else {
                let child_lv = lv - 1;
                let child_paint = &list.levels[child_lv].paint;
                let start = idx * BVH_B;
                let end = (start + BVH_B).min(child_paint.len());
                // Push reversed so LIFO pop visits left-to-right (exact painter order).
                for (c, b) in child_paint[start..end].iter().enumerate().rev() {
                    if b.intersects(&region) && sp < stack.len() {
                        stack[sp] = (child_lv, start + c);
                        sp += 1;
                    }
                }
            }
        }
    }

    fn collect_leaf(&self, list: &List, leaf: usize, region: Rect, out: &mut Vec<Draw>) {
        let start = leaf * CHUNK;
        let end = (start + CHUNK).min(list.items.len());
        let s = self.scale;
        for &it in &list.items[start..end] {
            match it {
                Item::El(i) => {
                    let e = &self.els[i as usize];
                    if e.hidden() || !e.painted.intersects(&region) {
                        continue;
                    }
                    let clip = e.tclip.intersect(&region);
                    if clip.is_empty() {
                        continue;
                    }
                    let (ox, oy) = (e.trect.x, e.trect.y);
                    let lr = clip.translate(-ox, -oy);
                    for p in &e.prims {
                        if p.bounds().intersects(&lr) {
                            out.push(Draw { prim: p.translated(ox, oy), clip });
                        }
                    }
                }
                Item::Layer(i) => {
                    let e = &self.els[i as usize];
                    let pd = self.promoted_of(i);
                    if e.hidden() || !pd.comp_painted.intersects(&region) {
                        continue;
                    }
                    let clip = pd.pclip.intersect(&region);
                    let plate = plate_rect(e.plate(), pd.prect, s);
                    under_plate(e.visual_extra.as_deref(), plate, e.visual.radius * s, s, pd.popacity, |prim| {
                        out.push(Draw { prim, clip })
                    });
                    if self.layers.get(&i).is_some_and(|l| l.allocated) {
                        out.push(Draw {
                            prim: Prim::Layer {
                                dst: pd.layer_dst(),
                                layer: i,
                                src: (0, 0),
                                opacity: pd.popacity,
                                fade: None,
                            },
                            clip,
                        });
                    }
                }
                Item::Group(g) => {
                    let e = &self.els[g as usize];
                    let gd = self.group_of(g);
                    let r = region.intersect(&gd.gclip);
                    if e.hidden() || r.is_empty() {
                        continue;
                    }
                    let (dx, dy) = gd.goff;
                    let k = out.len();
                    if let Some(child_li) = self.list_of(g) {
                        self.collect_list(child_li, r.translate(-dx, -dy), out);
                    }
                    for d in &mut out[k..] {
                        d.prim = d.prim.translated(dx, dy);
                        d.clip = d.clip.translate(dx, dy);
                    }
                }
            }
        }
    }

    /// One frame. Returns false when nothing was drawn.
    pub(crate) fn frame(&mut self, be: &mut dyn Backend, now: f64) -> bool {
        use crate::sched::{enter, phase, Phase};
        crate::audit::contract!(
            phase() == Phase::Idle,
            "a frame drawn inside a turn's dispatch, layout or after_layout"
        );
        let _frame = enter(Phase::Frame);
        let audit = crate::audit::on();
        let (paras0, glyphs0) = (self.text.stats_laid_out, self.text.stats_rasterized);
        self.tick(now);
        self.text.between_frames();
        let t_start = std::time::Instant::now();
        let us = |t: std::time::Instant| t.elapsed().as_micros() as u64;
        if self.structure {
            self.rebuild_lists();
        }
        if !self.resolve_layout_inner() && !self.pos_dirty.is_empty() {
            let mut roots = std::mem::take(&mut self.pos_dirty);
            roots.sort_unstable();
            roots.dedup();
            for &r in &roots {
                if self.els[r as usize].alive() {
                    self.position(r);
                }
            }
            roots.clear();
            roots.append(&mut self.pos_dirty);
            self.pos_dirty = roots;
        }

        self.stats.us_layout = us(t_start);
        let t_paint = std::time::Instant::now();
        if audit {
            self.audit_fresh.clear();
        }
        self.paint();
        // The atlas evicted pages part-way through this paint, or started over: what showed
        // glyphs from them points at cleared tiles. Paint those again, in this same frame. A
        // page used this frame is never evicted, so this settles.
        for _ in 0..4 {
            if !self.text.reset && !self.text.has_stale() && !self.text.slug.as_ref().is_some_and(|s| s.has_reset()) {
                break;
            }
            self.paint();
        }
        self.stats.us_paint = us(t_paint);
        if audit {
            self.audit_damage();
        }
        let t_draw = std::time::Instant::now();
        // Keep all visible draw-list BVHs (paint, hit, pending) clean for collect() and hit().
        if self.n_lists > 0 {
            self.ensure_bounds_list(0);
        }

        if std::mem::take(&mut self.resized) {
            be.resize(self.w, self.h);
            self.trim_after(now);
        } else if self.trim.take_due() {
            self.trim.set(None);
            be.trim();
        }
        for id in self.freed_layers.drain(..) {
            be.layer_free(id);
        }
        // A texture goes the first frame after its image's last handle did.
        let drops = crate::image::DROP_VERSION.load(Ordering::Acquire);
        if drops != self.seen_drop_version {
            self.seen_drop_version = drops;
            self.images.retain(|&id, u| {
                u.weak.alive() || {
                    be.image_free(id);
                    false
                }
            });
        }
        let due = self.image_free.take_due();
        if std::mem::take(&mut self.images_moved) || due {
            let freed = self.look_at_images(now, be);
            if due && freed > 0 {
                // The deadline's frees are for a window that went still: the driver keeps
                // released textures in its pools until told to let them go.
                be.release_pools();
            }
        }
        for id in std::mem::take(&mut self.image_uploads) {
            if let Some(h) = self.images.get(&id).and_then(|u| u.weak.upgrade()) {
                be.image_make(&h, self.image_wake.as_ref());
                self.stats.images_up += 1;
            }
        }
        for r in self.text.take_uploads() {
            be.upload_atlas(r, &self.text.atlas, crate::text::ATLAS);
            self.stats.atlas_px += r.area();
        }
        if let Some(slug) = &mut self.text.slug {
            if let Some((y0, y1)) = slug.take_dirty() {
                be.upload_slug(y0, y1, slug.data(), crate::render::slug::SLUG_TEX_W);
            }
        }
        // Layers, innermost first.
        let mut scratch = std::mem::take(&mut self.scratch);
        let mut rects = std::mem::take(&mut self.layer_rects);
        for k in 0..if self.layer_work { self.layer_order.len() } else { 0 } {
            let id = self.layer_order[k];
            // A hidden layer is neither allocated nor rastered: its texture is not composited,
            // and what it would draw is drawn whole when it shows (its damage is kept). A
            // resize no longer repaints the pages behind the one shown, the closed menus, the
            // toast.
            if self.els[id as usize].hidden() {
                continue;
            }
            let Some(l) = self.layers.get_mut(&id) else { continue };
            if !l.allocated {
                self.stats.layer_allocs += 1;
                be.layer_alloc(id, l.w, l.h);
                l.allocated = true;
                l.damage = Damage::default();
                l.damage.add(Rect::new(0, 0, l.w, l.h));
            }
            l.damage.take_into(&mut rects);
            let bounds = Rect::new(0, 0, l.w, l.h);
            for &r in &rects {
                let r = r.intersect(&bounds);
                if r.is_empty() {
                    continue;
                }
                self.collect(id, r, &mut scratch);
                self.stats.prims += scratch.len() as u64;
                self.stats.layer_px += r.area();
                self.stats.draws += 1;
                be.draw(Target::Layer(id), r, (0, 0), TRANSPARENT, &scratch);
                let pd = self.promoted_of(id);
                let lr = pd.layer_dst();
                let (pt, pr, pc, cg) = (pd.ptgt, r.translate(lr.x, lr.y).intersect(&lr), pd.pclip, pd.cgrp);
                self.damage_grp(cg, pt, pr.intersect(&pc));
            }
        }
        self.layer_rects = rects;
        // What a hidden layer holds waits: showing it is a change of its own.
        self.layer_work = false;
        let win = Rect::new(0, 0, self.w, self.h);
        let mut dmg = std::mem::take(&mut self.drawn);
        self.damage.take_into(&mut dmg);
        dmg.retain_mut(|r| {
            *r = r.intersect(&win);
            !r.is_empty()
        });
        let mut reach = std::mem::take(&mut self.reach);
        self.widen_for_materials(&mut dmg, win, &mut reach);
        self.reach = reach;
        let exposed = std::mem::take(&mut self.exposed);
        let drew = !dmg.is_empty() || exposed;
        let clear = self.clear;
        for r in &dmg {
            self.collect(0, *r, &mut scratch);
            self.stats.prims += scratch.len() as u64;
            self.stats.canvas_px += r.area();
            self.stats.draws += 1;
            if let Some(c) = self.frame_stroke {
                // Only where the region reaches the window's edge.
                if r.x == 0 || r.y == 0 || r.r() >= win.w || r.b() >= win.h {
                    scratch.push(Draw {
                        prim: Prim::Quad {
                            rect: win,
                            radius: 0.0,
                            square: 0,
                            fill: TRANSPARENT,
                            border: 1.0,
                            border_color: c,
                        },
                        clip: *r,
                    });
                }
            }
            be.draw(Target::Canvas, *r, (0, 0), clear, &scratch);
        }
        self.scratch = scratch;
        if exposed {
            dmg.clear();
            dmg.push(win);
        }

        {
            self.stats.paras = self.text.stats_laid_out - paras0;
        }
        {
            self.stats.glyphs = self.text.stats_rasterized - glyphs0;
        }

        self.stats.us_draw = us(t_draw);
        let t_present = std::time::Instant::now();
        if drew {
            let full = [win];
            be.present(if exposed { &full } else { &dmg });
        }
        be.end_frame();
        self.stats.us_present = us(t_present); // Resource-only changes also release backend references without a present.
        {
            self.last = std::mem::take(&mut self.stats);
        }
        self.drawn = dmg;
        drew
    }

    /// `r` (unclipped) and `c` (a clip) from group `g`'s content space into its target's.
    fn out_of_groups(&self, mut g: u32, mut r: Rect, mut c: Rect) -> (Rect, Rect) {
        while g != NONE {
            let gd = self.group_of(g);
            r = r.translate(gd.goff.0, gd.goff.1);
            c = c.translate(gd.goff.0, gd.goff.1).intersect(&gd.gclip);
            g = self.els[g as usize].lgrp;
        }
        (r, c)
    }

    /// A material reads what is drawn around it, up to its blur's reach: every damage rect that
    /// touches that reach must hold all of it, so the material samples this frame's pixels drawn
    /// before it in the same draw, never stale ones or its own plate.
    fn widen_for_materials(&self, dmg: &mut Vec<Rect>, win: Rect, reach: &mut Vec<Rect>) {
        let s = self.scale;
        reach.clear();
        reach.extend(self.materials.iter().filter_map(|&i| {
            let e = &self.els[i as usize];
            if !e.alive() || e.hidden() || !e.vis_visible() {
                return None;
            }
            let m = e.material()?;
            // The unclipped rect: the material samples around all of it.
            let (tgt, r, c, g) = if e.promoted() {
                let pd = self.promoted_of(i);
                (pd.ptgt, pd.prect, pd.pclip, pd.cgrp)
            } else {
                (e.tgt, e.trect, e.tclip, e.lgrp)
            };
            let r = plate_rect(e.plate(), r, s);
            // Out of offset groups, into the target's pixels.
            let (r, c) = self.out_of_groups(g, r, c);
            (tgt == 0 && !r.intersect(&c).is_empty())
                .then(|| r.inflate(crate::render::primitive::kawase(m.sigma * s).1).intersect(&win))
        }));
        if reach.is_empty() {
            return;
        }
        loop {
            let mut changed = false;
            for g in reach.iter() {
                let mut hits = dmg.iter().filter(|d| d.intersects(g));
                let Some(first) = hits.next() else { continue };
                if hits.next().is_none() && first.intersect(g) == *g {
                    continue;
                }
                let u = dmg.iter().filter(|d| d.intersects(g)).fold(*g, |a, b| a.union(b));
                dmg.retain(|d| !d.intersects(g));
                dmg.push(u);
                changed = true;
            }
            if !changed {
                break;
            }
        }
    }

    /// Forgets every cache (reference rendering / device loss).
    pub fn invalidate_all(&mut self) {
        self.resized = true;
        self.damage_window();
        for i in 0..self.els.len() as u32 {
            if self.els[i as usize].alive() {
                self.flag(i, PAINT);
            }
        }
        for l in self.layers.values_mut() {
            l.allocated = false;
        }
        self.layer_work = true;
        self.image_uploads = self.images.keys().copied().collect();
        self.text.reupload_all();
    }
}

/// What stands under an element's plate: its material's backdrop first (it samples what is
/// behind), then its shadow, cut out under the plate when there is a material (a shadow drawn
/// before would be blurred into the glass). `opacity`: a layer's, where it is composited.
fn under_plate(
    extra: Option<&VisualExtra>,
    plate: Rect,
    radius: f32,
    s: f32,
    opacity: f32,
    mut push: impl FnMut(Prim),
) {
    let Some(x) = extra else { return };
    if let Some(m) = x.material {
        let (levels, extent) = crate::render::primitive::kawase(m.sigma * s);
        push(Prim::Backdrop { rect: plate, radius, levels, extent, tint: m.tint, lum: m.lum, opacity });
    }
    if let Some(sh) = x.shadow {
        let mut color = sh.color;
        color[3] *= opacity;
        push(Prim::Shadow {
            rect: plate.translate(0, (sh.dy * s).round() as i32),
            radius,
            sigma: sh.sigma * s,
            color,
            cut: x.material.map(|_| plate),
        });
    }
}
