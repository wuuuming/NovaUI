//! Property animations on the tree: tweens started, turned and stopped, entrances and exits,
//! and each frame's step of them.

use super::*;

impl Tree {
    /// Returns the seconds the motion takes: a running one turned back toward where it came
    /// from takes the time it already went (`Tween::retarget`).
    pub fn animate(&mut self, id: Id, prop: Prop, to: f32, secs: f32, ease: Ease, now: f64) -> f32 {
        if !self.alive(id) {
            return 0.0;
        }
        let from = self.prop(id, prop);
        let running = self
            .slot(id)
            .and_then(|i| self.anims.iter().find(|a| a.el == i && a.prop == prop))
            .map(|a| a.tween)
            .filter(|t| !t.done(now));
        self.stop(id, prop);
        if secs <= 0.0 || (from - to).abs() < 1e-4 {
            self.set_prop(id, prop, to);
            return 0.0;
        }
        let tween = match running {
            Some(mut t) => {
                t.retarget(to, now, secs as f64, ease);
                t
            }
            None => crate::anim::Tween::new(from, to, now, secs as f64, ease),
        };
        self.anims.push(Anim { el: id.idx, prop, tween });
        tween.left(now) as f32
    }

    /// Ends an animation where it stands (the property keeps its current value).
    pub fn stop(&mut self, id: Id, prop: Prop) {
        if let Some(i) = self.slot(id) {
            self.anims.retain(|a| !(a.el == i && a.prop == prop));
        }
    }

    /// Entrance: the element comes from `from` (offset from rest) to rest. `from` is set first,
    /// so a running motion of these properties is replaced, not blended.
    pub fn enter(&mut self, id: Id, from: crate::anim::Pose, secs: f32, ease: Ease, now: f64) {
        self.keep(id);
        self.place_pose(id, from);
        self.animate_pose(id, from.rest(), secs, ease, now);
    }

    /// Entrance along `axes`' axes that continues from where the element stands (a reversed
    /// exit, a page turned back mid-way): no jump.
    pub fn reenter(&mut self, id: Id, axes: crate::anim::Pose, secs: f32, ease: Ease, now: f64) {
        self.keep(id);
        self.animate_pose(id, axes.rest(), secs, ease, now);
    }

    /// Exit: from where the element stands to `to`. Returns when the motion ends. `then`: what
    /// happens at the end: `Stay` leaves it there (the caller's), `Hide` makes it
    /// `shown: false`, drops its children and resets its offset (a closed flyout); a hide is taken back by
    /// `enter`, `settle` or `keep`.
    pub fn exit(&mut self, id: Id, to: crate::anim::Pose, secs: f32, ease: Ease, now: f64, then: Then) -> f64 {
        let took = self.animate_pose(id, to, secs, ease, now);
        let end = now + f64::from(took);
        self.keep(id);
        if then == Then::Hide && self.alive(id) {
            self.leaving.push((id, end));
        }
        end
    }

    /// Shown and not on its way out (an entrance may still be running).
    pub fn is_up(&self, id: Id) -> bool {
        self.alive(id) && self.el(id).layout.display != Display::None && !self.is_leaving(id)
    }

    /// The element is on its way out (an `exit(.., Then::Hide)` running).
    pub fn is_leaving(&self, id: Id) -> bool {
        self.leaving.iter().any(|(i, _)| *i == id)
    }

    /// Cancels a pending hide: the element stays where its motion leaves it.
    pub fn keep(&mut self, id: Id) {
        self.leaving.retain(|(i, _)| *i != id);
    }

    /// At rest now: motions stopped, opaque, no offset.
    pub fn settle(&mut self, id: Id) {
        self.keep(id);
        self.place_pose(id, crate::anim::Pose { opacity: 1.0, dx: Some(0.0), dy: Some(0.0) });
    }

    fn place_pose(&mut self, id: Id, p: crate::anim::Pose) {
        self.stop(id, Prop::Opacity);
        self.set_opacity(id, p.opacity);
        for (prop, v) in [(Prop::X, p.dx), (Prop::Y, p.dy)] {
            if let Some(v) = v {
                self.stop(id, prop);
                self.set_prop(id, prop, v);
            }
        }
    }

    /// Returns the seconds the longest of its motions takes.
    fn animate_pose(&mut self, id: Id, p: crate::anim::Pose, secs: f32, ease: Ease, now: f64) -> f32 {
        let mut took = self.animate(id, Prop::Opacity, p.opacity, secs, ease, now);
        for (prop, v) in [(Prop::X, p.dx), (Prop::Y, p.dy)] {
            if let Some(v) = v {
                took = took.max(self.animate(id, prop, v, secs, ease, now));
            }
        }
        took
    }

    pub fn animating(&self) -> bool {
        !self.anims.is_empty() || !self.leaving.is_empty()
    }

    /// Running animations are the tree's only work. Their next frame differs from the last only
    /// once the clock has moved on.
    pub(crate) fn only_animating(&self) -> bool {
        !self.anims.is_empty() && !self.has_other_work()
    }

    pub fn is_animating(&self, id: Id, prop: Prop) -> bool {
        self.slot(id).is_some_and(|i| self.anims.iter().any(|a| a.el == i && a.prop == prop))
    }

    /// An animatable property's value now (a dead id: an empty element's).
    pub fn prop(&self, id: Id, prop: Prop) -> f32 {
        let e = self.el(id);
        match prop {
            Prop::Opacity => e.visual.opacity,
            Prop::X => e.translate.0,
            Prop::Y => e.translate.1,
            Prop::Scale => e.visual.scale,
            Prop::ScaleX => e.visual.scale_x,
            Prop::ScrollY => e.scroll.1,
            Prop::FgAlpha => e.visual.fg[3],
        }
    }

    pub fn set_prop(&mut self, id: Id, prop: Prop, v: f32) {
        match prop {
            Prop::Opacity => self.set_opacity(id, v),
            Prop::X => {
                let t = self.el(id).translate;
                self.set_translate(id, v, t.1)
            }
            Prop::Y => {
                let t = self.el(id).translate;
                self.set_translate(id, t.0, v)
            }
            Prop::Scale => self.set_visual(id, |vis| vis.scale = v),
            Prop::ScaleX => self.set_visual(id, |vis| vis.scale_x = v),
            Prop::ScrollY => {
                let s = self.el(id).scroll;
                self.set_scroll(id, s.0, v)
            }
            Prop::FgAlpha => self.set_visual(id, |vis| vis.fg[3] = v),
        }
    }

    /// Advances animations to `now`.
    pub fn tick(&mut self, now: f64) {
        // Compacted in place: the running ones stay at the front.
        let mut anims = std::mem::take(&mut self.anims);
        let mut kept = 0;
        for r in 0..anims.len() {
            let a = &anims[r];
            if !self.els[a.el as usize].alive() {
                continue;
            }
            let (id, prop) = (self.id_of(a.el), a.prop);
            let (v, done) = a.sample(now);
            self.set_prop(id, prop, v);
            if !done {
                anims.swap(kept, r);
                kept += 1;
            }
        }
        anims.truncate(kept);
        // Animations started by setters during this tick are kept too.
        anims.append(&mut self.anims);
        self.anims = anims;
        self.serve_deadlines(now);
    }

    /// When the next element on its way out goes (a deadline like a timer's).
    pub(crate) fn next_leave(&self) -> Option<f64> {
        self.leaving.iter().map(|&(_, t)| t).reduce(f64::min)
    }

    /// Hides the elements whose exit ended by `now` (their subtree goes).
    pub(crate) fn serve_leaving(&mut self, now: f64) {
        if self.leaving.iter().any(|&(_, t)| now >= t) {
            let (done, wait): (Vec<_>, Vec<_>) =
                std::mem::take(&mut self.leaving).into_iter().partition(|&(_, t)| now >= t);
            self.leaving = wait;
            for (id, _) in done {
                if self.alive(id) {
                    self.set_layout(id, |l| l.display = Display::None);
                    self.clear_children(id);
                    self.set_translate(id, 0.0, 0.0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reenter_cancels_pending_hide_and_keeps_children() {
        let mut tree = Tree::new(100, 100, 1.0);
        let root = tree.root();
        let pane = tree.add(root, Layout::default(), Visual::default(), Content::None);
        let child = tree.add(pane, Layout::default(), Visual::default(), Content::None);
        let end =
            tree.exit(pane, crate::anim::Pose { opacity: 0.0, dx: None, dy: None }, 0.2, Ease::Linear, 0.0, Then::Hide);
        assert!(tree.is_leaving(pane));
        tree.reenter(pane, crate::anim::Pose { opacity: 0.0, dx: None, dy: None }, 0.2, Ease::Linear, 0.05);
        assert!(!tree.is_leaving(pane));
        tree.serve_leaving(end + 1.0);
        assert!(tree.alive(child), "reentered pane must keep its children past the old exit deadline");
        assert_ne!(tree.el(pane).layout().display, Display::None);
    }
}
