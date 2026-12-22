//! Hit testing: what stands under a point, and who an element's ancestors are.

use super::*;

impl Tree {
    /// Topmost element under (x, y) px for which `pred` holds.
    pub fn hit(&self, x: i32, y: i32, pred: impl Fn(&El) -> bool) -> Option<Id> {
        self.hit_tests.set(self.hit_tests.get() + 1);
        let Some(root_li) = self.bvh_hit_root() else {
            return self.hit_linear(x, y, &pred);
        };
        self.hit_first_in(root_li, x, y, &pred)
    }

    /// All elements under (x, y) px for which `pred` holds, topmost first.
    pub fn hits(&self, x: i32, y: i32, pred: impl Fn(&El) -> bool) -> Vec<Id> {
        let mut out = Vec::new();
        self.hit_tests.set(self.hit_tests.get() + 1);
        let Some(root_li) = self.bvh_hit_root() else {
            self.hits_linear(x, y, &pred, &mut out);
            return out;
        };
        self.hit_all_in(root_li, x, y, &pred, &mut out);
        out
    }

    /// Returns the canvas draw-list index when its 4-ary hit BVH is built and clean.
    fn bvh_hit_root(&self) -> Option<usize> {
        (self.n_lists > 0 && !matches!(self.lists[0].bvh, BvhDirty::Partial { hit: true } | BvhDirty::Full))
            .then_some(0)
    }

    fn hit_first_in<F: Fn(&El) -> bool>(&self, li: usize, x: i32, y: i32, pred: &F) -> Option<Id> {
        let list = &self.lists[li];
        if list.leaves.is_empty() || !list.root.hit.contains(x, y) {
            return None;
        }
        if list.n_levels == 0 {
            return self.hit_first_leaf(list, 0, x, y, pred);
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
                for (offset, b) in list.leaves.hit[start..end].iter().enumerate().rev() {
                    if b.contains(x, y) {
                        if let Some(id) = self.hit_first_leaf(list, start + offset, x, y, pred) {
                            return Some(id);
                        }
                    }
                }
            } else {
                let child_lv = lv - 1;
                let child_hit = &list.levels[child_lv].hit;
                let start = idx * BVH_B;
                let end = (start + BVH_B).min(child_hit.len());
                // Push forward so LIFO pop visits right-to-left (topmost z-order first).
                for (c, b) in child_hit[start..end].iter().enumerate() {
                    if b.contains(x, y) && sp < stack.len() {
                        stack[sp] = (child_lv, start + c);
                        sp += 1;
                    }
                }
            }
        }
        None
    }

    fn hit_first_leaf<F: Fn(&El) -> bool>(&self, list: &List, leaf: usize, x: i32, y: i32, pred: &F) -> Option<Id> {
        let start = leaf * CHUNK;
        let end = (start + CHUNK).min(list.items.len());
        for &it in list.items[start..end].iter().rev() {
            match it {
                Item::El(i) => {
                    self.hit_visits.set(self.hit_visits.get() + 1);
                    let e = &self.els[i as usize];
                    if e.landable() && e.abs.contains(x, y) && e.wclip.contains(x, y) && pred(e) {
                        return Some(self.id_of(i));
                    }
                }
                Item::Layer(i) => {
                    let e = &self.els[i as usize];
                    let Some(child_li) = (e.alive() && !e.hidden()).then(|| self.list_of(i)).flatten() else {
                        continue;
                    };
                    if let Some(id) = self.hit_first_in(child_li, x, y, pred) {
                        return Some(id);
                    }
                }
                Item::Group(g) => {
                    let e = &self.els[g as usize];
                    let Some(gd) = (e.alive() && !e.hidden())
                        .then(|| self.groups.get(&g))
                        .flatten()
                        .filter(|gd| gd.gwclip.contains(x, y))
                    else {
                        continue;
                    };
                    let Some(child_li) = self.list_of(g) else { continue };
                    let gx = x.saturating_sub(gd.goff.0);
                    let gy = y.saturating_sub(gd.goff.1);
                    if let Some(id) = self.hit_first_in(child_li, gx, gy, pred) {
                        return Some(id);
                    }
                }
            }
        }
        None
    }

    fn hit_all_in<F: Fn(&El) -> bool>(&self, li: usize, x: i32, y: i32, pred: &F, out: &mut Vec<Id>) {
        let list = &self.lists[li];
        if list.leaves.is_empty() || !list.root.hit.contains(x, y) {
            return;
        }
        if list.n_levels == 0 {
            self.hit_all_leaf(list, 0, x, y, pred, out);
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
                for (offset, b) in list.leaves.hit[start..end].iter().enumerate().rev() {
                    if b.contains(x, y) {
                        self.hit_all_leaf(list, start + offset, x, y, pred, out);
                    }
                }
            } else {
                let child_lv = lv - 1;
                let child_hit = &list.levels[child_lv].hit;
                let start = idx * BVH_B;
                let end = (start + BVH_B).min(child_hit.len());
                // Push forward so LIFO pop visits right-to-left (topmost z-order first).
                for (c, b) in child_hit[start..end].iter().enumerate() {
                    if b.contains(x, y) && sp < stack.len() {
                        stack[sp] = (child_lv, start + c);
                        sp += 1;
                    }
                }
            }
        }
    }

    fn hit_all_leaf<F: Fn(&El) -> bool>(&self, list: &List, leaf: usize, x: i32, y: i32, pred: &F, out: &mut Vec<Id>) {
        let start = leaf * CHUNK;
        let end = (start + CHUNK).min(list.items.len());
        for &it in list.items[start..end].iter().rev() {
            match it {
                Item::El(i) => {
                    self.hit_visits.set(self.hit_visits.get() + 1);
                    let e = &self.els[i as usize];
                    if e.landable() && e.abs.contains(x, y) && e.wclip.contains(x, y) && pred(e) {
                        out.push(self.id_of(i));
                    }
                }
                Item::Layer(i) => {
                    let e = &self.els[i as usize];
                    if let Some(child_li) = (e.alive() && !e.hidden()).then(|| self.list_of(i)).flatten() {
                        self.hit_all_in(child_li, x, y, pred, out);
                    }
                }
                Item::Group(g) => {
                    let e = &self.els[g as usize];
                    if let Some(gd) = (e.alive() && !e.hidden())
                        .then(|| self.groups.get(&g))
                        .flatten()
                        .filter(|gd| gd.gwclip.contains(x, y))
                    {
                        if let Some(child_li) = self.list_of(g) {
                            let gx = x.saturating_sub(gd.goff.0);
                            let gy = y.saturating_sub(gd.goff.1);
                            self.hit_all_in(child_li, gx, gy, pred, out);
                        }
                    }
                }
            }
        }
    }

    fn hit_linear<F: Fn(&El) -> bool>(&self, x: i32, y: i32, pred: &F) -> Option<Id> {
        for &i in self.order.iter().rev() {
            self.hit_visits.set(self.hit_visits.get() + 1);
            let e = &self.els[i as usize];
            if !e.landable() {
                continue;
            }
            if self.under(e, x, y) && pred(e) {
                return Some(self.id_of(i));
            }
        }
        None
    }

    fn hits_linear<F: Fn(&El) -> bool>(&self, x: i32, y: i32, pred: &F, out: &mut Vec<Id>) {
        for &i in self.order.iter().rev() {
            self.hit_visits.set(self.hit_visits.get() + 1);
            let e = &self.els[i as usize];
            if !e.landable() {
                continue;
            }
            if self.under(e, x, y) && pred(e) {
                out.push(self.id_of(i));
            }
        }
    }

    /// Whether window point (x, y) px is on `e` and inside every clip above it.
    fn under(&self, e: &El, x: i32, y: i32) -> bool {
        if e.grp == NONE {
            return e.abs.contains(x, y) && e.wclip.contains(x, y);
        }
        let (dx, dy) = self.win_off(e.grp);
        let (mut x, mut y) = (x - dx, y - dy);
        if !(e.abs.contains(x, y) && e.wclip.contains(x, y)) {
            return false;
        }
        let mut g = e.grp;
        while g != NONE {
            let gd = self.group_of(g);
            (x, y) = (x + gd.goff.0, y + gd.goff.1);
            if !gd.gwclip.contains(x, y) {
                return false;
            }
            g = self.els[g as usize].grp;
        }
        true
    }

    /// The element's parent, its parent's, and so on to the root.
    pub fn ancestors(&self, id: Id) -> impl Iterator<Item = Id> + '_ {
        let mut p = self.el(id).parent;
        std::iter::from_fn(move || {
            if p == NONE {
                return None;
            }
            let i = p;
            p = self.els[i as usize].parent;
            Some(self.id_of(i))
        })
    }

    /// `id` is `of` or inside it; false when either is dead.
    pub fn is_descendant(&self, id: Id, of: Id) -> bool {
        let Some(of) = self.slot(of) else { return false };
        let Some(mut p) = self.slot(id) else { return false };
        while p != NONE {
            if p == of {
                return true;
            }
            p = self.els[p as usize].parent;
        }
        false
    }
}
