//! Hit testing: what stands under a point, and who an element's ancestors are.

use super::*;

impl Tree {
    /// Topmost element under (x, y) px for which `pred` holds.
    pub fn hit(&self, x: i32, y: i32, pred: impl Fn(&El) -> bool) -> Option<Id> {
        self.hit_tests.set(self.hit_tests.get() + 1);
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

    /// All elements under (x, y) px for which `pred` holds, topmost first.
    pub fn hits(&self, x: i32, y: i32, pred: impl Fn(&El) -> bool) -> Vec<Id> {
        let mut out = Vec::new();
        self.hit_tests.set(self.hit_tests.get() + 1);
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
        out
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
            let ge = &self.els[g as usize];
            (x, y) = (x + ge.goff.0, y + ge.goff.1);
            if !ge.gwclip.contains(x, y) {
                return false;
            }
            g = ge.grp;
        }
        true
    }

    /// The element's parent, its parent's, and so on to the root.
    pub fn ancestors(&self, id: Id) -> impl Iterator<Item = Id> + '_ {
        let mut p = self.el(id).parent;
        std::iter::from_fn(move || {
            let i = p?;
            p = self.els[i as usize].parent;
            Some(self.id_of(i))
        })
    }

    /// `id` is `of` or inside it; false when either is dead.
    pub fn is_descendant(&self, id: Id, of: Id) -> bool {
        let Some(of) = self.slot(of) else { return false };
        let mut p = self.slot(id);
        while let Some(i) = p {
            if i == of {
                return true;
            }
            p = self.els[i as usize].parent;
        }
        false
    }
}
