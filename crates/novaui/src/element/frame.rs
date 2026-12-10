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

    /// Layout inputs of `i` changed: it is laid out again.
    pub(super) fn touch(&mut self, i: u32) {
        self.touched.push(i);
        self.layout_dirty = true;
    }

    /// The children of `p` changed: the tree's structure moved, and `p` is laid out again.
    pub(super) fn children_changed(&mut self, p: u32) {
        self.touch(p);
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
            || self.trim.due
            || self.image_free.due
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
        let e = &self.els[i as usize];
        self.damage_grp(e.cgrp, e.ptgt, e.comp_shown());
    }

    /// Damages where everything under element `i` shows now: each descendant's own item, a layer
    /// by its composite (what is inside it stays in it). Before a change of how they are drawn
    /// (a group made, a layer made); their new places are damaged when they are painted there.
    pub(super) fn damage_under(&mut self, i: u32) {
        let mut stack = std::mem::take(&mut self.walk);
        stack.clear();
        stack.extend(self.els[i as usize].children.iter().copied());
        while let Some(k) = stack.pop() {
            if self.els[k as usize].promoted {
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
            let e = &self.els[g as usize];
            r = r.translate(e.goff.0, e.goff.1).intersect(&e.gclip);
            g = e.lgrp;
        }
        self.damage_in(tgt, r);
    }

    /// The sum of the group offsets from `g` out (`g`'s content space to the window's).
    pub(super) fn win_off(&self, mut g: u32) -> (i32, i32) {
        let (mut x, mut y) = (0, 0);
        while g != NONE {
            let e = &self.els[g as usize];
            (x, y) = (x + e.goff.0, y + e.goff.1);
            g = e.grp;
        }
        (x, y)
    }

    /// What of group `g`'s content space its target shows (`NONE`: all of it).
    fn group_vis(&self, g: u32) -> Rect {
        if g == NONE {
            return Rect::HUGE;
        }
        let e = &self.els[g as usize];
        let outer = self.group_vis(e.lgrp).intersect(&e.gclip);
        outer.translate(-e.goff.0, -e.goff.1)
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

    pub(super) fn run_layout(&mut self) {
        let (w, h, s) = (self.w as f32 / self.scale, self.h as f32 / self.scale, self.scale);
        let els = &self.els;
        let text = &mut self.text;
        let root = self.els[self.root.idx as usize].node;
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
                        match &e.content {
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
        self.stats.layout_runs += 1;
        self.layout_version += 1;
        self.geometry_version += 1;
    }

    /// A new empty draw list (one kept from an earlier rebuild when there is one).
    fn new_list(&mut self) -> u32 {
        if self.n_lists == self.lists.len() {
            self.lists.push(List::default());
        }
        self.lists[self.n_lists].items.clear();
        self.n_lists += 1;
        (self.n_lists - 1) as u32
    }

    /// The draw list element `i` owns (the canvas's for the root).
    fn list_of(&self, i: u32) -> Option<usize> {
        let l = self.els[i as usize].own;
        (l != NONE).then_some(l as usize)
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
            if !e.alive {
                continue;
            }
            let (promoted, group) = (e.promoted, e.group && !e.promoted);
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
                e.comp_slot = at;
                e.comp_list = list;
                e.cgrp = lg;
                e.slot = 0;
                e.slot_list = own;
                e.lgrp = NONE;
            } else {
                e.slot = at;
                e.slot_list = list;
                e.lgrp = lg;
                e.comp_list = u32::MAX;
                e.cgrp = NONE;
            }
            if group {
                e.gslot = at + 1;
                e.gslot_list = list;
            } else {
                e.gslot_list = u32::MAX;
            }
            let e = &self.els[i as usize];
            self.order.push(i);
            if e.visual.material.is_some() {
                self.materials.push(i);
            }
            // What the children's items go into.
            let (kids_list, own_lg, own_g) = if promoted {
                self.lists[list as usize].items.push(Item::Layer(i));
                self.lists[own as usize].items.push(Item::El(i));
                seen_layers.push((i, depth + 1));
                (own, NONE, g)
            } else if group {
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
            l.items.clear();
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
            l.chunks.clear();
            l.chunks.resize(l.items.len().div_ceil(CHUNK), (Rect::EMPTY, true));
        }
        self.structure = false;
        self.geometry_version += 1;
    }

    /// Positions the subtree at `i` given its parent's context.
    pub(super) fn position(&mut self, start: u32) {
        // Context of `start` from its parent.
        let s = self.scale;
        let ctx = match self.els[start as usize].parent {
            None => Ctx { tclip: Rect::new(0, 0, self.w, self.h), wclip: Rect::HUGE, ..NO_CTX },
            Some(p) => self.els[p as usize].kid,
        };
        let mut stack = std::mem::take(&mut self.pos_stack);
        stack.clear();
        stack.push((start, ctx));
        while let Some((i, c)) = stack.pop() {
            let node = self.els[i as usize].node;
            let lay = self
                .taffy
                .layout(node)
                .map(|l| (l.location.x, l.location.y, l.size.width, l.size.height))
                .unwrap_or_default();
            let key = PosKey { c, lay };
            // Same context, same box, nothing changed under it: the subtree stands as it was.
            if i != start
                && self.els[i as usize].pkey == Some(key)
                && !self.walk_all
                && self.on_path.get(i as usize).is_none_or(|&g| g != self.path_gen)
            {
                continue;
            }
            self.stats.positioned += 1;
            let e = &mut self.els[i as usize];
            e.pkey = Some(key);
            // A group moves in whole pixels, after rounding, so its content rounds as at rest.
            let group = e.group && !e.promoted;
            let (gx, gy) =
                if group { ((e.translate.0 * s).round() as i32, (e.translate.1 * s).round() as i32) } else { (0, 0) };
            let (tx, ty) = if group { (0.0, 0.0) } else { e.translate };
            let x = c.x + lay.0 + tx;
            let y = c.y + lay.1 + ty;
            // Text is laid out in its box's exact (unrounded) size: the wrap width and the
            // vertical centring come from it, not from the pixel rect. A box that grows or shrinks
            // by less than a pixel keeps its rect but can still change where the text breaks or
            // ellipsizes, so a size change re-records text even when the rect stands.
            let text_resized = e.size != (lay.2, lay.3) && matches!(e.content, Content::Text(_));
            e.size = (lay.2, lay.3);
            let x0 = px(x, s);
            let y0 = px(y, s);
            // A layer's size comes from its box alone: from its edges, a translation by a fraction
            // of a pixel would make it a pixel wider or narrower, and a resized layer is rastered
            // again whole (frame after frame while it moves).
            let abs = if e.promoted {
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
            let old = (e.trect, e.tclip, e.opacity, e.hidden, e.tgt);
            let mut comp_change = None;
            let (child_origin, child_tgt, child_opacity);
            if e.promoted {
                let prect = abs.translate(-c.origin.0, -c.origin.1);
                let pop = c.opacity * e.visual.opacity;
                let changed_comp = prect != e.prect
                    || pop != e.popacity
                    || c.tclip != e.pclip
                    || hidden != e.hidden
                    || e.ptgt != c.tgt;
                if changed_comp {
                    comp_change = Some((e.ptgt, e.comp_shown()));
                }
                e.ptgt = c.tgt;
                e.prect = prect;
                e.pclip = c.tclip;
                e.popacity = pop;
                let pad = if e.visual.clip { 0 } else { (LAYER_PAD * s).ceil() as i32 };
                if pad != e.lpad {
                    comp_change = Some((e.ptgt, e.comp_shown()));
                    e.lpad = pad;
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
            e.hidden = hidden;
            let new = (e.trect, e.tclip, e.opacity, e.hidden, e.tgt);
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
            let pending = e.text_pending && flag & MOVE != 0;
            let clip_self = e.visual.clip;
            let mut child_tclip = if clip_self { e.tclip.intersect(&e.trect) } else { e.tclip };
            let mut child_wclip = if clip_self { c.wclip.intersect(&abs) } else { c.wclip };
            // A layer's content is laid on its pixel origin: moved by a fraction of a pixel, the
            // children would round to other pixels inside it and the layer would be rastered
            // again every frame of the motion. The composite is pixel-aligned anyway.
            let (fx, fy) = if e.promoted { (x - abs.x as f32 / s, y - abs.y as f32 / s) } else { (0.0, 0.0) };
            let (mut cx, mut cy) = (x - fx - e.scroll.0, y - fy - e.scroll.1);
            // A group's content is laid out as if it stood still and unscrolled, unclipped by
            // what is around it: its offset and those clips are applied when it is drawn.
            let mut moved = None;
            if group {
                let goff = (gx - (e.scroll.0 * s).round() as i32, gy - (e.scroll.1 * s).round() as i32);
                if goff != e.goff || child_tclip != e.gclip {
                    moved = Some((e.goff, e.gclip));
                }
                (e.goff, e.gclip, e.gwclip) = (goff, child_tclip, child_wclip);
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
            };
            e.kid = kid;
            let promoted = e.promoted;
            let cg = e.cgrp;
            if pending && self.pending_text_shows(i) {
                flag = PAINT;
            }
            if flag != 0 {
                self.flag(i, flag);
            } else if boxed || moved.is_some() {
                self.access_touch(i);
            }
            if let Some((pt, r)) = comp_change {
                self.damage_grp(cg, pt, r);
                self.update_comp(i);
            }
            if let Some((off, clip)) = moved {
                self.group_moved(i, off, clip);
            }
            if promoted {
                let pad = self.els[i as usize].lpad;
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
        if !e.hidden && e.trect.w > 0 && e.trect.h > 0 {
            let (w, h) = (e.trect.w, e.trect.h);
            let v = &e.visual;
            let mut r = Rect::new(0, 0, w, h);
            if v.scale != 1.0 || v.scale_x != 1.0 {
                let (nw, nh) = ((w as f32 * v.scale * v.scale_x).round() as i32, (h as f32 * v.scale).round() as i32);
                r = Rect::new((w - nw) / 2, (h - nh) / 2, nw, nh);
            }
            let plate = if v.plate.is_some() { plate_rect(v.plate, Rect::new(0, 0, w, h), s) } else { r };
            let radius = v.radius * s * v.scale;
            let bg = if e.disabled {
                v.bg
            } else if e.lit {
                if e.pressed { v.bg_lit_press.or(v.bg_lit) } else { v.bg_lit }.or(v.bg)
            } else if e.focused && v.bg_focus.is_some() {
                v.bg_focus
            } else if e.pressed {
                v.bg_press.or(v.bg_hover).or(v.bg)
            } else if e.hovered {
                v.bg_hover.or(v.bg)
            } else {
                v.bg
            };
            // A layer's are drawn where it is composited (`collect_list`).
            if !e.promoted {
                under_plate(v, plate, radius, s, 1.0, |p| prims.push(p));
            }
            let border_color = if e.focused { v.border_focus.unwrap_or(v.border_color) } else { v.border_color };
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
            let line = if e.focused {
                v.underline_focus.map(|c| (c, 2.0)).or(v.underline.map(|c| (c, 1.0)))
            } else {
                v.underline.map(|c| (c, 1.0))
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
            let fg = if e.disabled {
                v.fg_disabled.unwrap_or(v.fg)
            } else if e.off {
                v.fg_off.unwrap_or(v.fg)
            } else if e.hovered || e.pressed {
                v.fg_hover.unwrap_or(v.fg)
            } else {
                v.fg
            };
            match &e.content {
                Content::Text(t) => {
                    let st = t.style(s).scaled(v.scale);
                    let pad_px = (2.0 * s) as i32;
                    let outside = !v.underline_hover && !e.trect.inflate(pad_px).intersects(&vis);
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
                        let sweep = v.sweep.map(|at| crate::style::Sweep { at, lit: v.sweep_fg });
                        let units = match &v.units {
                            Some(u) if u.fx.len() <= crate::style::UnitFx::MAX_UNITS => Some(u.clone()),
                            _ if v.text_rotate != 0.0 => Some(Default::default()),
                            _ => None,
                        };
                        match units {
                            Some(u) => {
                                // A unit moves at most a line, scales 2×, turns 45° and glows 16
                                // (`UnitFx::clamped`); the text turns about its centre and `text-origin`.
                                clip = clip.inflate((st.line.ceil() as i32 * 2).max(para.w / 2 + para.h));
                                let turn =
                                    (v.text_rotate, [v.text_origin[0] * s * v.scale, v.text_origin[1] * s * v.scale]);
                                // About a far origin the text sweeps an arc as wide as the origin is far.
                                let far = turn.1[0].abs().max(turn.1[1].abs()) * 2.0;
                                clip = clip.inflate(far.ceil() as i32);
                                self.text.prims_units(&para, pl, y, fg, sweep, &u, turn, s * v.scale, clip, &mut prims)
                            }
                            _ => match sweep {
                                Some(sw) => para.prims_swept(pl, y, fg, sw, clip, &mut prims),
                                None => para.prims(pl, y, fg, clip, &mut prims),
                            },
                        }
                        if v.underline_hover && e.hovered && para.ink_w > 0 {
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
            if e.ring {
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
        e.prims = prims;
        e.local = local;
        e.text_pending = text_pending;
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
            if fresh[i as usize] || !self.els[i as usize].alive {
                continue;
            }
            let e = &self.els[i as usize];
            let kept = (e.prims.clone(), e.local, e.text_pending, e.text_margin);
            let kept_pages = e.pages;
            let painted = e.shown(kept.1);
            self.record(i);
            let e = &mut self.els[i as usize];
            // Text that scrolled out keeps what it drew (it is deferred, not stale).
            let same = e.prims == kept.0 || (e.text_pending && !kept.2);
            let (prims, local, pending, margin) = kept;
            let now = std::mem::replace(&mut e.prims, prims);
            let diff = (!same).then(|| (now, what(e)));
            e.local = local;
            e.text_pending = pending;
            e.text_margin = margin;
            let now_pages = std::mem::replace(&mut e.pages, kept_pages);
            self.text.repage(now_pages, kept_pages);
            if self.text.reset || self.text.has_stale() {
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
        if self.text.reset {
            self.text.reset = false;
            for i in 0..self.els.len() as u32 {
                if self.els[i as usize].alive
                    && matches!(self.els[i as usize].content, Content::Text(_) | Content::Icon(_) | Content::Path(_))
                {
                    self.flag(i, PAINT);
                }
            }
        }
        // Atlas pages evicted for others' glyphs: what showed glyphs from them is painted again.
        let stale = self.text.take_stale();
        if stale != 0 {
            for i in 0..self.els.len() as u32 {
                if self.els[i as usize].alive && self.els[i as usize].pages & stale != 0 {
                    self.flag(i, PAINT);
                }
            }
        }
        let mut changed = std::mem::take(&mut self.changed);
        for i in changed.drain(..) {
            let invalid = std::mem::take(&mut self.els[i as usize].invalid);
            if invalid == 0 || !self.els[i as usize].alive {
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
            self.stale_chunk(i, false);
            // Where it was and where it is, in the group and on the target it is drawn in now.
            // When those changed (a layer or a group made above it), where it showed before was
            // damaged at the change (`damage_under`).
            self.damage_grp(lg, tgt, old);
            self.damage_own(i);
            if self.els[i as usize].promoted {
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
        let e = &mut self.els[i as usize];
        let mut cp = e.layer_dst();
        if let Some(sh) = e.visual.shadow {
            let shadow = if e.visual.plate.is_some() { plate_rect(e.visual.plate, e.prect, self.scale) } else { cp };
            cp = cp.union(
                &shadow
                    .translate(0, (sh.dy * self.scale).round() as i32)
                    .inflate((sh.sigma * self.scale * 3.0).ceil() as i32 + 1),
            );
        }
        e.comp_painted = if e.hidden { Rect::EMPTY } else { cp };
        self.stale_chunk(i, true);
        self.damage_comp(i);
    }

    fn stale_chunk(&mut self, i: u32, comp: bool) {
        let e = &self.els[i as usize];
        let (l, at, g) = if comp { (e.comp_list, e.comp_slot, e.cgrp) } else { (e.slot_list, e.slot, e.lgrp) };
        // A group's content item stands right after its own (it may start the next run).
        let content = (!comp).then_some((e.gslot_list, e.gslot));
        self.stale_at(l, at);
        if let Some((gl, ga)) = content {
            self.stale_at(gl, ga);
        }
        self.stale_group(g);
    }

    fn stale_at(&mut self, l: u32, at: u32) {
        if let Some(c) = self.lists.get_mut(l as usize).and_then(|l| l.chunks.get_mut(at as usize / CHUNK)) {
            c.1 = true;
        }
    }

    /// Group `g`'s content changed: the runs holding it, out to its target's list, are stale.
    fn stale_group(&mut self, mut g: u32) {
        while g != NONE {
            let (l, at, up) = {
                let e = &self.els[g as usize];
                (e.gslot_list, e.gslot, e.lgrp)
            };
            self.stale_at(l, at);
            g = up;
        }
    }

    /// The bounds of what list `key` paints, in its space; recomputes the runs that changed.
    fn list_bounds(&mut self, key: u32) -> Rect {
        let Some(li) = self.list_of(key) else { return Rect::EMPTY };
        let list = std::mem::take(&mut self.lists[li].items);
        let mut all = Rect::EMPTY;
        for k in 0..self.lists[li].chunks.len() {
            if self.lists[li].chunks[k].1 {
                let mut b = Rect::EMPTY;
                for it in &list[k * CHUNK..((k + 1) * CHUNK).min(list.len())] {
                    let r = match *it {
                        Item::El(i) => self.els[i as usize].painted,
                        Item::Layer(i) => self.els[i as usize].comp_painted,
                        Item::Group(g) => self.group_bounds(g),
                    };
                    b = b.union(&r);
                }
                self.lists[li].chunks[k] = (b, false);
            }
            all = all.union(&self.lists[li].chunks[k].0);
        }
        self.lists[li].items = list;
        all
    }

    /// What group `g`'s content paints, in the space of the list its item is in.
    fn group_bounds(&mut self, g: u32) -> Rect {
        if self.els[g as usize].hidden {
            return Rect::EMPTY;
        }
        let b = self.list_bounds(g);
        let e = &self.els[g as usize];
        b.translate(e.goff.0, e.goff.1).intersect(&e.gclip)
    }

    /// Group `g` moved (or its clip changed) from `old_off` / `old_clip`: its content's old and
    /// new places are damaged, and text it had left unrecorded off its clip comes into view.
    fn group_moved(&mut self, g: u32, old_off: (i32, i32), old_clip: Rect) {
        let b = self.list_bounds(g);
        let e = &self.els[g as usize];
        let (lg, tgt, off, clip) = (e.lgrp, e.tgt, e.goff, e.gclip);
        self.damage_grp(lg, tgt, b.translate(old_off.0, old_off.1).intersect(&old_clip));
        self.damage_grp(lg, tgt, b.translate(off.0, off.1).intersect(&clip));
        self.stale_group(g);
        self.reveal_text(g);
    }

    /// Records the deferred text in group `g`'s content that its clip now shows.
    fn reveal_text(&mut self, g: u32) {
        let Some(li) = self.list_of(g) else { return };
        let list = std::mem::take(&mut self.lists[li].items);
        for it in &list {
            match *it {
                Item::El(i) => {
                    let e = &self.els[i as usize];
                    if e.text_pending && !e.hidden && self.pending_text_shows(i) {
                        self.flag(i, PAINT);
                    }
                }
                Item::Group(h) => self.reveal_text(h),
                Item::Layer(_) => {}
            }
        }
        self.lists[li].items = list;
    }

    fn collect(&mut self, tgt: u32, region: Rect, out: &mut Vec<Draw>) {
        out.clear();
        // Run bounds first (recomputed where an item changed since).
        self.list_bounds(tgt);
        self.collect_list(tgt, region, out);
    }

    fn collect_list(&self, key: u32, region: Rect, out: &mut Vec<Draw>) {
        let Some(li) = self.list_of(key) else { return };
        let List { items: list, chunks } = &self.lists[li];
        let s = self.scale;
        let mut n = 0;
        while n < list.len() {
            // A run that paints nothing in the region is passed over whole.
            if n % CHUNK == 0 && chunks.get(n / CHUNK).is_some_and(|c| !c.0.intersects(&region)) {
                n += CHUNK;
                continue;
            }
            let it = &list[n];
            n += 1;
            match *it {
                Item::El(i) => {
                    let e = &self.els[i as usize];
                    if e.hidden || !e.painted.intersects(&region) {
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
                    if e.hidden || !e.comp_painted.intersects(&region) {
                        continue;
                    }
                    let clip = e.pclip.intersect(&region);
                    let plate = plate_rect(e.visual.plate, e.prect, s);
                    under_plate(&e.visual, plate, e.visual.radius * s, s, e.popacity, |prim| {
                        out.push(Draw { prim, clip })
                    });
                    if self.layers.get(&i).is_some_and(|l| l.allocated) {
                        out.push(Draw {
                            prim: Prim::Layer {
                                dst: e.layer_dst(),
                                layer: i,
                                src: (0, 0),
                                opacity: e.popacity,
                                fade: None,
                            },
                            clip,
                        });
                    }
                }
                Item::Group(g) => {
                    let e = &self.els[g as usize];
                    let r = region.intersect(&e.gclip);
                    if e.hidden || r.is_empty() {
                        continue;
                    }
                    let (dx, dy) = e.goff;
                    let k = out.len();
                    self.collect_list(g, r.translate(-dx, -dy), out);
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
        if !self.resolve_layout() && !self.pos_dirty.is_empty() {
            let mut roots = std::mem::take(&mut self.pos_dirty);
            roots.sort_unstable();
            roots.dedup();
            for r in roots {
                if self.els[r as usize].alive {
                    self.position(r);
                }
            }
        }
        if self.structure {
            self.rebuild_lists();
            let r = self.root.idx;
            self.position(r);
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
            if !self.text.reset && !self.text.has_stale() {
                break;
            }
            self.paint();
        }
        self.stats.us_paint = us(t_paint);
        if audit {
            self.audit_damage();
        }
        let t_draw = std::time::Instant::now();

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
        // Layers, innermost first.
        let mut scratch = std::mem::take(&mut self.scratch);
        let mut rects = std::mem::take(&mut self.layer_rects);
        for k in 0..if self.layer_work { self.layer_order.len() } else { 0 } {
            let id = self.layer_order[k];
            // A hidden layer is neither allocated nor rastered: its texture is not composited,
            // and what it would draw is drawn whole when it shows (its damage is kept). A
            // resize no longer repaints the pages behind the one shown, the closed menus, the
            // toast.
            if self.els[id as usize].hidden {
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
                let e = &self.els[id as usize];
                let lr = e.layer_dst();
                let (pt, pr, pc, cg) = (e.ptgt, r.translate(lr.x, lr.y).intersect(&lr), e.pclip, e.cgrp);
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
            let e = &self.els[g as usize];
            r = r.translate(e.goff.0, e.goff.1);
            c = c.translate(e.goff.0, e.goff.1).intersect(&e.gclip);
            g = e.lgrp;
        }
        (r, c)
    }

    /// A material reads what is drawn around it, up to its blur's reach: every damage rect that
    /// touches that reach must hold all of it, so the material samples this frame's pixels drawn
    /// before it in the same draw, never stale ones or its own plate.
    fn widen_for_materials(&self, dmg: &mut Vec<Rect>, win: Rect, reach: &mut Vec<Rect>) {
        let s = self.scale;
        reach.clear();
        reach.extend(
            self.materials
                .iter()
                .map(|&i| &self.els[i as usize])
                .filter(|e| e.alive && !e.hidden && e.visual.material.is_some() && e.visual.visible)
                .filter_map(|e| {
                    let m = e.visual.material?;
                    // The unclipped rect: the material samples around all of it.
                    let (tgt, r, c, g) =
                        if e.promoted { (e.ptgt, e.prect, e.pclip, e.cgrp) } else { (e.tgt, e.trect, e.tclip, e.lgrp) };
                    let r = plate_rect(e.visual.plate, r, s);
                    // Out of offset groups, into the target's pixels.
                    let (r, c) = self.out_of_groups(g, r, c);
                    (tgt == 0 && !r.intersect(&c).is_empty())
                        .then(|| r.inflate(crate::render::primitive::kawase(m.sigma * s).1).intersect(&win))
                }),
        );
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
            if self.els[i as usize].alive {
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
fn under_plate(v: &Visual, plate: Rect, radius: f32, s: f32, opacity: f32, mut push: impl FnMut(Prim)) {
    if let Some(m) = v.material {
        let (levels, extent) = crate::render::primitive::kawase(m.sigma * s);
        push(Prim::Backdrop { rect: plate, radius, levels, extent, tint: m.tint, lum: m.lum, opacity });
    }
    if let Some(sh) = v.shadow {
        let mut color = sh.color;
        color[3] *= opacity;
        push(Prim::Shadow {
            rect: plate.translate(0, (sh.dy * s).round() as i32),
            radius,
            sigma: sh.sigma * s,
            color,
            cut: v.material.map(|_| plate),
        });
    }
}
