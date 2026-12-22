//! A virtualized list: only the rows in view (plus one overscan row on each side) exist in the
//! tree. Scrolling repositions the few live rows; a list of a million items costs what a screenful
//! does. The app supplies how a row is made and how it is filled.
//!
//! Two modes are supported on the same [`VirtualList`]:
//! - **Fixed pitch** ([`VirtualList::sync`]): every row is `pitch` dips tall, with O(1) offset math.
//! - **Variable height** ([`VirtualList::sync_variable`]): per-row heights are tracked in a
//!   1-indexed Fenwick tree (Binary Indexed Tree; Fenwick, *Software: Practice and Experience*
//!   1994) storing height deltas from the estimated `pitch` in `f64`, giving O(log N) prefix sums,
//!   O(log N) height updates, and O(log N) binary-lifting row lookup.
//!
//! ```ignore
//! let mut list = VirtualList::new(viewport, 24.0);
//! // each update (fixed pitch):
//! list.sync(&mut ui, items.len(), |ui| make_row(ui), |ui, row, i| fill(ui, row, i));
//! // on Event::Wheel for the viewport:
//! list.wheel(dy);
//! ```
//!
//! Rows are made under `viewport` by `make` (an app may instantiate a DSL component there); the
//! list places them absolutely at the full width and, unless a row has a height of its own, the
//! pitch's height, and moves them with translation, so scrolling never relayouts. Rows that leave
//! the view are hidden and reused.
//!
//! An item is a *place*: the list's n-th row. What a place shows is the app's (a filtered list
//! maps places to its items in `fill`). A place may be carried (`carry`: a drag to reorder): its
//! row stays live wherever it is, and the rows between its place and where it would land give way,
//! easing to their new places (`GIVE_WAY`).

use crate::anim::{Ease, Tween};
use crate::element::Id;
use crate::style::{Len, Position};
use crate::Ui;
use std::collections::HashMap;

/// How rows give way to a carried one: WinUI's reorder, 0.25 s on the fast-out curve.
pub const GIVE_WAY: (f64, Ease) = (0.25, Ease::Bezier(0.1, 0.9, 0.2, 1.0));

/// Clamps an estimated default row height to a finite value `>= 1.0`.
#[inline]
fn sanitize_est(est: f32) -> f32 {
    if est.is_finite() {
        est.max(1.0)
    } else {
        1.0
    }
}

/// Clamps a measured row height safely: non-finite or non-positive values fall back to `est`;
/// positive finite values are clamped to `>= 1.0` so prefix sums remain strictly increasing.
#[inline]
fn sanitize_height(h: f32, est: f32) -> f32 {
    if h.is_finite() && h > 0.0 {
        h.max(1.0)
    } else {
        est
    }
}

/// 1-indexed Fenwick tree (Binary Indexed Tree; Fenwick, 1994) storing per-row height deltas
/// `h_i - est`.
///
/// Unmeasured rows have delta `0.0`, so initializing `N` rows requires zero prefix-sum
/// computation. Internal BIT accumulators use `f64` (53-bit mantissa) to prevent cumulative
/// floating-point drift on lists with millions of rows while keeping public APIs in `f32`.
struct Fenwick {
    n: usize,
    est: f32,
    /// 0-indexed per-row height deltas (`h_i - est`), length `n`.
    deltas: Vec<f32>,
    /// 1-indexed BIT over `deltas`, length `n + 1` (`bit[0]` unused).
    bit: Vec<f64>,
    /// Sum of `deltas[0..n]`.
    total_delta: f64,
}

impl Fenwick {
    fn new(count: usize, est: f32) -> Self {
        let est = sanitize_est(est);
        Fenwick { n: count, est, deltas: vec![0.0; count], bit: vec![0.0; count + 1], total_delta: 0.0 }
    }

    #[inline]
    fn len(&self) -> usize {
        self.n
    }

    #[inline]
    fn est(&self) -> f32 {
        self.est
    }

    #[inline]
    fn height(&self, i: usize) -> f32 {
        if i < self.n {
            (f64::from(self.est) + f64::from(self.deltas[i])) as f32
        } else {
            self.est
        }
    }

    #[inline]
    fn height_f64(&self, i: usize) -> f64 {
        if i < self.n {
            f64::from(self.est) + f64::from(self.deltas[i])
        } else {
            f64::from(self.est)
        }
    }

    #[inline]
    fn total_height(&self) -> f64 {
        self.n as f64 * f64::from(self.est) + self.total_delta
    }

    fn bit_add(&mut self, i: usize, diff: f64) {
        let mut idx = i + 1;
        while idx <= self.n {
            self.bit[idx] += diff;
            idx += idx & idx.wrapping_neg();
        }
    }

    /// Sum of `deltas[0..i.min(n)]` accumulated MSB-to-LSB so summation order matches
    /// [`Self::row_at`] bit-for-bit.
    fn prefix_delta(&self, i: usize) -> f64 {
        let mut rem = i.min(self.n);
        let mut sum = 0.0_f64;
        let mut acc = 0usize;
        while rem > 0 {
            let msb = 1usize << (usize::BITS - 1 - rem.leading_zeros());
            acc += msb;
            sum += self.bit[acc];
            rem -= msb;
        }
        sum
    }

    /// Cumulative height of rows `0..i.min(n)` in O(log N).
    fn prefix_sum(&self, i: usize) -> f64 {
        let clamped = i.min(self.n);
        clamped as f64 * f64::from(self.est) + self.prefix_delta(clamped)
    }

    /// Updates row `i`'s height in O(log N). Returns `true` if the height changed by more than
    /// `1e-4` dips.
    fn set_height(&mut self, i: usize, h: f32) -> bool {
        if i >= self.n {
            return false;
        }
        let h = sanitize_height(h, self.est);
        let new_delta = (f64::from(h) - f64::from(self.est)) as f32;
        let old_delta = self.deltas[i];
        let diff = f64::from(new_delta) - f64::from(old_delta);
        if diff.abs() <= 1e-4 {
            return false;
        }
        self.deltas[i] = new_delta;
        self.bit_add(i, diff);
        self.total_delta += diff;
        true
    }

    /// Fenwick binary lifting in O(log N): returns the largest `(i, prefix_sum(i))` with
    /// `0 <= i <= n` and `prefix_sum(i) <= y`.
    fn row_at(&self, y: f64) -> (usize, f64) {
        if self.n == 0 || y.is_nan() || y <= 0.0 {
            return (0, 0.0);
        }
        let mut step = 1usize << (usize::BITS - 1 - self.n.leading_zeros());
        let mut idx = 0usize;
        let mut delta_acc = 0.0_f64;
        let est = f64::from(self.est);
        while step > 0 {
            let next = idx + step;
            if next <= self.n {
                let next_delta = delta_acc + self.bit[next];
                let next_sum = next as f64 * est + next_delta;
                if next_sum <= y {
                    idx = next;
                    delta_acc = next_delta;
                }
            }
            step >>= 1;
        }
        (idx, idx as f64 * est + delta_acc)
    }

    /// Visible row range `first..end` (with 1 overscan row on each side) via O(log N) binary
    /// lifting.
    fn visible_range(&self, offset: f32, h: f32) -> (usize, usize) {
        let top = f64::from(offset);
        let first_hit = self.row_at(top).0;
        let end_hit = self.row_at(top + f64::from(h)).0;
        let end = (end_hit + 2).min(self.n);
        let first = first_hit.saturating_sub(1).min(end);
        (first, end)
    }

    /// Rebuilds the 1-indexed BIT from `deltas` in O(N).
    fn rebuild_bit(&mut self) {
        self.bit.clear();
        self.bit.resize(self.n + 1, 0.0);
        let mut total = 0.0_f64;
        for (i, &delta) in self.deltas.iter().enumerate() {
            let d = f64::from(delta);
            total += d;
            let idx = i + 1;
            self.bit[idx] += d;
            let parent = idx + (idx & idx.wrapping_neg());
            if parent <= self.n {
                self.bit[parent] += self.bit[idx];
            }
        }
        self.total_delta = total;
    }

    /// Resizes the tree to `count` rows with default estimate `est`.
    /// - When `est` changes: preserves existing row heights (`deltas[i] + old_est`) and rebuilds
    ///   the BIT in O(N).
    /// - When shrinking at the same `est`: truncates in O(log N) (existing BIT prefix is exact).
    /// - When growing at the same `est`: extends with zero deltas and updates the O(log N)
    ///   ancestor BIT nodes spanning `old_n`.
    fn resize(&mut self, count: usize, est: f32) {
        let est = sanitize_est(est);
        if est.to_bits() != self.est.to_bits() {
            let old_est = f64::from(self.est);
            let new_est = f64::from(est);
            let keep = self.n.min(count);
            for d in &mut self.deltas[..keep] {
                let actual = (old_est + f64::from(*d)).max(1.0);
                *d = (actual - new_est) as f32;
            }
            self.deltas.resize(count, 0.0);
            self.est = est;
            self.n = count;
            self.rebuild_bit();
            return;
        }
        if count == self.n {
            return;
        }
        if count < self.n {
            self.deltas.truncate(count);
            self.bit.truncate(count + 1);
            self.n = count;
            self.total_delta = self.prefix_delta(count);
        } else {
            let old_n = self.n;
            self.deltas.resize(count, 0.0);
            self.bit.resize(count + 1, 0.0);
            self.n = count;
            if old_n > 0 {
                let mut idx = old_n;
                while let Some(next) = idx.checked_add(idx & idx.wrapping_neg()) {
                    if next > count {
                        break;
                    }
                    let lo = next - (next & next.wrapping_neg());
                    self.bit[next] = self.total_delta - self.prefix_delta(lo);
                    idx = next;
                }
            }
        }
    }

    /// Clears all measured deltas back to `est` while retaining allocated capacity.
    fn reset(&mut self, est: f32) {
        self.est = sanitize_est(est);
        self.deltas.fill(0.0);
        self.bit.fill(0.0);
        self.total_delta = 0.0;
    }
}

pub struct VirtualList {
    /// The clipping element the rows live in.
    pub viewport: Id,
    /// Row pitch, dips (also the estimated default row height in variable-height mode).
    pub pitch: f32,
    /// Scroll offset from the top, dips (clamped at each sync).
    pub offset: f32,
    /// Space above the first row, dips.
    pub lead: f32,
    count: usize,
    /// Live rows by place.
    live: HashMap<usize, Id>,
    /// Rows out of view, kept for reuse.
    spare: Vec<Id>,
    /// Scratch buffer for row indices parked during sync (reused to avoid per-sync allocation).
    gone: Vec<usize>,
    stale: bool,
    /// The place being carried and its row's top (dips, from the list's top, not scrolled).
    carry: Option<(usize, f32)>,
    /// Rows giving way: each one's top (unscrolled), easing to where it now stands.
    tops: HashMap<usize, Tween>,
    /// Variable-height Fenwick tree (`None` in fixed-pitch mode for zero overhead).
    heights: Option<Fenwick>,
}

impl VirtualList {
    pub fn new(viewport: Id, pitch: f32) -> Self {
        VirtualList {
            viewport,
            pitch,
            offset: 0.0,
            lead: 0.0,
            count: 0,
            live: HashMap::new(),
            spare: Vec::new(),
            gone: Vec::new(),
            stale: false,
            carry: None,
            tops: HashMap::new(),
            heights: None,
        }
    }

    /// The furthest the list scrolls, for a viewport `h` dips tall.
    pub fn reach(&self, h: f32) -> f32 {
        match &self.heights {
            Some(fw) => {
                if !h.is_finite() {
                    return 0.0;
                }
                (fw.total_height() - f64::from(h)).max(0.0) as f32
            }
            None => (self.count as f32 * self.pitch - h).max(0.0),
        }
    }

    /// A wheel turn of `dy` dips (positive: toward the top).
    pub fn wheel(&mut self, dy: f32) {
        if dy.is_finite() {
            self.offset -= dy;
        }
    }

    /// Scrolls the least that brings item `i` into a viewport `h` dips tall.
    pub fn reveal(&mut self, i: usize, h: f32) {
        if !h.is_finite() {
            return;
        }
        if self.offset.is_nan() {
            self.offset = 0.0;
        }
        if self.heights.is_some() {
            let top = self.row_top(i);
            let rh = self.row_height(i);
            if top < self.offset {
                self.offset = top;
            } else if top + rh > self.offset + h {
                self.offset = (top + rh - h).min(top);
            }
        } else {
            let top = i as f32 * self.pitch;
            if top < self.offset {
                self.offset = top;
            } else if top + self.pitch > self.offset + h {
                self.offset = top + self.pitch - h;
            }
        }
    }

    /// Updates row `i`'s height in O(log N), activating variable-height mode if needed.
    /// Out-of-bounds indices are ignored; non-finite or non-positive heights fall back to the
    /// estimated pitch (clamped to `>= 1.0`).
    pub fn set_row_height(&mut self, i: usize, height: f32) {
        if i >= self.count {
            return;
        }
        let est = sanitize_est(self.pitch);
        let fw = self.heights.get_or_insert_with(|| Fenwick::new(self.count, est));
        fw.set_height(i, height);
    }

    /// Unscrolled top offset of row `i` in dips: O(log N) in variable-height mode, O(1) in
    /// fixed-pitch mode.
    pub fn row_top(&self, i: usize) -> f32 {
        match &self.heights {
            Some(fw) => {
                if i <= fw.len() {
                    fw.prefix_sum(i) as f32
                } else {
                    (fw.total_height() + (i - fw.len()) as f64 * f64::from(fw.est())) as f32
                }
            }
            None => i as f32 * self.pitch,
        }
    }

    /// Current height of row `i` in dips, in O(1).
    pub fn row_height(&self, i: usize) -> f32 {
        match &self.heights {
            Some(fw) => fw.height(i),
            None => self.pitch,
        }
    }

    /// Clears all measured variable row heights back to `self.pitch` (e.g. on font or width
    /// reflow).
    pub fn reset_heights(&mut self) {
        if let Some(fw) = &mut self.heights {
            fw.reset(self.pitch);
        }
    }

    /// Every live row is refilled at the next sync (the items' content changed).
    pub fn refresh(&mut self) {
        self.stale = true;
    }

    /// The live row showing item `i`, if it is in view.
    pub fn row(&self, i: usize) -> Option<Id> {
        self.live.get(&i).copied()
    }

    /// The item a live row shows.
    pub fn item_of(&self, row: Id) -> Option<usize> {
        self.live.iter().find(|(_, &r)| r == row).map(|(&i, _)| i)
    }

    /// Live rows.
    pub fn live(&self) -> usize {
        self.live.len()
    }

    /// The live rows and the places they show (for state a row shows beyond what `fill` wrote:
    /// hover, the current item).
    pub fn rows(&self) -> impl Iterator<Item = (usize, Id)> + '_ {
        self.live.iter().map(|(&i, &r)| (i, r))
    }

    /// Carries place `from`: its row stands at `y` (dips from the list's top, not scrolled) and
    /// stays live wherever that is; the rows between it and where it would land (`landing`)
    /// give way. Called again as the pointer moves; `end_carry` puts every row back.
    pub fn carry(&mut self, from: usize, y: f32) {
        self.carry = Some((from, y));
    }

    /// The carry is over: the rows stand at their places again.
    pub fn end_carry(&mut self) {
        self.carry = None;
        self.tops.clear();
    }

    /// The place being carried.
    pub fn carried(&self) -> Option<usize> {
        self.carry.map(|(from, _)| from)
    }

    /// Where the carried row would land: the place its middle is over.
    pub fn landing(&self) -> Option<usize> {
        let (from, y) = self.carry?;
        if self.count == 0 {
            return Some(0);
        }
        let last = self.count - 1;
        if let Some(fw) = &self.heights {
            let half = f64::from(fw.height(from)) * 0.5;
            let mid = if y.is_finite() { f64::from(y) + half } else { 0.0 };
            Some(fw.row_at(mid).0.min(last))
        } else {
            if !self.pitch.is_finite() || self.pitch <= 0.0 {
                return Some(0);
            }
            let pos = ((y + self.pitch * 0.5) / self.pitch).floor();
            if pos.is_nan() {
                Some(0)
            } else {
                Some(pos.clamp(0.0, last as f32) as usize)
            }
        }
    }

    /// Rows are still giving way at `now`: the caller requests another frame.
    pub fn moving(&self, now: f64) -> bool {
        self.tops.values().any(|t| !t.done(now))
    }

    /// Where place `i`'s row stands (unscrolled) given its uncarried top `at`, carried or giving
    /// way.
    fn rest_at(&self, i: usize, at: f32) -> f32 {
        let (Some((from, y)), Some(to)) = (self.carry, self.landing()) else { return at };
        if i == from {
            y
        } else if from < to && i > from && i <= to {
            at - self.row_height(from)
        } else if from > to && i >= to && i < from {
            at + self.row_height(from)
        } else {
            at
        }
    }

    /// Brings the tree in line with `count` items at the current offset: rows leaving the view
    /// are parked (hidden, kept); rows entering come from the park or `make`, and are filled
    /// with `fill(ui, row, item)`. Returns true if any row was filled.
    pub fn sync(
        &mut self,
        ui: &mut Ui,
        count: usize,
        make: impl FnMut(&mut Ui) -> Id,
        fill: impl FnMut(&mut Ui, Id, usize),
    ) -> bool {
        self.heights = None;
        // The viewport's own geometry first (its rows do not affect it).
        ui.tree.resolve_layout();
        self.sync_inner(ui, count, make, fill)
    }

    /// Like [`Self::sync`], but skips the leading `ui.tree.resolve_layout()` call.
    /// Intended for callers running after layout is already resolved (e.g. `after_layout`).
    pub fn sync_laid_out(
        &mut self,
        ui: &mut Ui,
        count: usize,
        make: impl FnMut(&mut Ui) -> Id,
        fill: impl FnMut(&mut Ui, Id, usize),
    ) -> bool {
        self.heights = None;
        self.sync_inner(ui, count, make, fill)
    }

    fn sync_inner(
        &mut self,
        ui: &mut Ui,
        count: usize,
        mut make: impl FnMut(&mut Ui) -> Id,
        mut fill: impl FnMut(&mut Ui, Id, usize),
    ) -> bool {
        let (_, raw_h) = ui.tree.size(self.viewport);
        let h = if raw_h.is_finite() { raw_h.max(0.0) } else { 0.0 };
        if count != self.count {
            self.count = count;
            self.stale = true;
        }
        if self.carry.is_some_and(|(from, _)| from >= count) {
            self.end_carry();
        }
        if !self.pitch.is_finite() || self.pitch <= 0.0 {
            return false;
        }
        if self.offset.is_nan() {
            self.offset = 0.0;
        }
        self.offset = self.offset.clamp(0.0, self.reach(h));
        let end = (((self.offset + h) / self.pitch).ceil() as usize + 1).min(count);
        let first = ((self.offset / self.pitch).floor() as usize).saturating_sub(1).min(end);
        let carried = self.carried();
        let shows = |i: usize| (first..end).contains(&i) || carried == Some(i);
        let stale = std::mem::take(&mut self.stale);
        self.gone.clear();
        for &i in self.live.keys() {
            if !shows(i) {
                self.gone.push(i);
            }
        }
        for &i in &self.gone {
            if let Some(r) = self.live.remove(&i) {
                ui.tree.set_visible(r, false);
                self.spare.push(r);
                self.tops.remove(&i);
            }
        }
        let pitch = self.pitch;
        let now = ui.now();
        let mut filled = false;
        for i in (first..end).chain(carried.filter(|&c| !(first..end).contains(&c))) {
            let (row, fresh) = match self.live.get(&i) {
                Some(&r) => (r, false),
                None => {
                    let r = match self.spare.pop() {
                        Some(r) => r,
                        None => {
                            let r = make(ui);
                            ui.tree.set_layout(r, |l| {
                                l.position = Position::Absolute;
                                l.inset = [Len::Px(0.0), Len::Px(0.0), Len::Auto, Len::Px(0.0)];
                                // A row with a height of its own (a sheet's component, sized by
                                // its rules) keeps it; the others are the pitch tall.
                                if l.height == Len::Auto {
                                    l.height = Len::Px(pitch);
                                }
                            });
                            r
                        }
                    };
                    ui.tree.set_visible(r, true);
                    self.live.insert(i, r);
                    (r, true)
                }
            };
            if fresh || stale {
                fill(ui, row, i);
                filled = true;
            }
            // The carried row follows the pointer; the others ease to where they stand.
            let at = i as f32 * pitch;
            let rest = self.rest_at(i, at);
            let top = if self.carry.is_some() && carried != Some(i) {
                let (secs, ease) = GIVE_WAY;
                let t = self.tops.entry(i).or_insert_with(|| Tween::rest(at));
                t.retarget(rest, now, secs, ease);
                t.at(now)
            } else {
                rest
            };
            // Placed by translation: a move, never a relayout.
            ui.tree.set_translate(row, 0.0, self.lead + top - self.offset);
        }
        filled
    }

    /// Variable-height counterpart to [`Self::sync`], using an internal Fenwick tree for O(log N)
    /// visible-range lookup, prefix sums, and height updates.
    ///
    /// Unmeasured rows default to `self.pitch.max(1.0)`. Visible rows are filled when fresh or
    /// stale, measured via `measure(ui, row, i)` to record their real height, resized in layout
    /// only when their height changed, and translated snugly with no gaps or overlaps. Returns
    /// `true` if any row was filled.
    pub fn sync_variable(
        &mut self,
        ui: &mut Ui,
        count: usize,
        mut make: impl FnMut(&mut Ui) -> Id,
        mut fill: impl FnMut(&mut Ui, Id, usize),
        mut measure: impl FnMut(&mut Ui, Id, usize) -> f32,
    ) -> bool {
        const MAX_PASSES: usize = 64;

        ui.tree.resolve_layout();
        let (_, raw_h) = ui.tree.size(self.viewport);
        let h = if raw_h.is_finite() { raw_h.max(0.0) } else { 0.0 };

        if count != self.count {
            self.count = count;
            self.stale = true;
        }
        if self.carry.is_some_and(|(from, _)| from >= count) {
            self.end_carry();
        }

        let est = sanitize_est(self.pitch);
        match &mut self.heights {
            Some(fw) => fw.resize(count, est),
            None => self.heights = Some(Fenwick::new(count, est)),
        }

        let mut wanted_offset = if self.offset.is_nan() { 0.0_f64 } else { f64::from(self.offset) };
        let initial_reach = f64::from(self.reach(h));
        // Anchor to the row currently at the viewport top unless scrolled at/past the end
        // (where bottom-clamping should remain sticky as rows near the end are measured).
        let anchor = if wanted_offset > 0.0 && wanted_offset <= initial_reach + 1e-3 {
            self.heights.as_ref().map(|fw| fw.row_at(wanted_offset.clamp(0.0, initial_reach)).0)
        } else {
            None
        };

        let mut stale = std::mem::take(&mut self.stale);
        let carried = self.carried();
        let now = ui.now();
        let mut filled = false;
        let mut first = 0usize;
        let mut end = 0usize;

        for pass in 0..MAX_PASSES {
            self.offset = (wanted_offset as f32).clamp(0.0, self.reach(h));
            let (new_first, new_end) = match self.heights.as_ref() {
                Some(fw) => fw.visible_range(self.offset, h),
                None => (0, 0),
            };
            first = new_first;
            end = new_end;

            self.gone.clear();
            for &i in self.live.keys() {
                if !(first..end).contains(&i) && carried != Some(i) {
                    self.gone.push(i);
                }
            }
            for &i in &self.gone {
                if let Some(r) = self.live.remove(&i) {
                    ui.tree.set_visible(r, false);
                    self.spare.push(r);
                    self.tops.remove(&i);
                }
            }

            let mut any_height_changed = false;
            let carry_extra = carried.filter(|&c| !(first..end).contains(&c));
            for i in (first..end).chain(carry_extra) {
                let (row, fresh) = match self.live.get(&i) {
                    Some(&r) => (r, false),
                    None => {
                        let r = match self.spare.pop() {
                            Some(r) => r,
                            None => {
                                let r = make(ui);
                                ui.tree.set_layout(r, |l| {
                                    l.position = Position::Absolute;
                                    l.inset = [Len::Px(0.0), Len::Px(0.0), Len::Auto, Len::Px(0.0)];
                                });
                                r
                            }
                        };
                        ui.tree.set_visible(r, true);
                        self.live.insert(i, r);
                        (r, true)
                    }
                };

                if fresh || stale {
                    fill(ui, row, i);
                    filled = true;
                }

                // Measure all visible rows on pass 0 so dynamic height changes are observed;
                // on convergence passes, only measure newly entering rows so each row is measured
                // at most once per sync.
                if pass == 0 || fresh {
                    let rh = measure(ui, row, i);
                    let actual_h = if let Some(fw) = self.heights.as_mut() {
                        let old_h = fw.height_f64(i);
                        if fw.set_height(i, rh) {
                            any_height_changed = true;
                            // Compensate the scroll offset when an overscan row strictly above
                            // the anchored viewport top changes height so visible rows stay
                            // pinned without jumping or cascading upward.
                            if anchor.is_some_and(|a| i < a) {
                                let dh = fw.height_f64(i) - old_h;
                                wanted_offset = (wanted_offset + dh).max(0.0);
                            }
                        }
                        fw.height(i)
                    } else {
                        est
                    };
                    let want_h = Len::Px(actual_h);
                    if ui.tree.el(row).layout().height != want_h {
                        ui.tree.set_layout(row, |l| {
                            l.height = want_h;
                        });
                    }
                }
            }
            stale = false;

            if !any_height_changed {
                break;
            }

            // Re-clamp against the requested offset after measured heights changed and check
            // whether the visible range shifted (e.g., rows shrank and uncovered new items, or
            // grew and shifted reach/bottom).
            self.offset = (wanted_offset as f32).clamp(0.0, self.reach(h));

            let (check_first, check_end) = match self.heights.as_ref() {
                Some(fw) => fw.visible_range(self.offset, h),
                None => (0, 0),
            };
            if check_first == first && check_end == end {
                break;
            }
        }

        self.offset = (wanted_offset as f32).clamp(0.0, self.reach(h));

        // Position every live row using exact final f64 cumulative offsets relative to `offset`,
        // avoiding catastrophic cancellation at large scroll positions.
        if first < end {
            let mut top_f64 = self.heights.as_ref().map_or(0.0, |fw| fw.prefix_sum(first));
            for i in first..end {
                if let Some(&row) = self.live.get(&i) {
                    let y = if self.carry.is_some() {
                        let at = top_f64 as f32;
                        let rest = self.rest_at(i, at);
                        let top = if carried != Some(i) {
                            let (secs, ease) = GIVE_WAY;
                            let t = self.tops.entry(i).or_insert_with(|| Tween::rest(at));
                            t.retarget(rest, now, secs, ease);
                            t.at(now)
                        } else {
                            rest
                        };
                        self.lead + top - self.offset
                    } else {
                        (f64::from(self.lead) + (top_f64 - f64::from(self.offset))) as f32
                    };
                    ui.tree.set_translate(row, 0.0, y);
                }
                if let Some(fw) = self.heights.as_ref() {
                    top_f64 += fw.height_f64(i);
                }
            }
        }
        if let Some((c, row)) =
            carried.filter(|&c| !(first..end).contains(&c)).and_then(|c| self.live.get(&c).map(|&r| (c, r)))
        {
            let at = self.row_top(c);
            let top = self.rest_at(c, at);
            ui.tree.set_translate(row, 0.0, self.lead + top - self.offset);
        }

        filled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::{Content, Layout, Visual};

    fn assert_fenwick_matches_brute_force(fw: &Fenwick, expected: &[f64]) {
        assert_eq!(fw.len(), expected.len());
        let mut prefixes = Vec::with_capacity(expected.len() + 1);
        prefixes.push(0.0_f64);
        for &h in expected {
            prefixes.push(prefixes.last().copied().unwrap_or(0.0) + h);
        }
        let total = *prefixes.last().unwrap_or(&0.0);
        assert!(
            (fw.total_height() - total).abs() < 1e-6,
            "total_height mismatch: got {}, expected {total}",
            fw.total_height()
        );
        for (i, &h) in expected.iter().enumerate() {
            assert!(
                (f64::from(fw.height(i)) - h).abs() < 1e-4,
                "height({i}) mismatch: got {}, expected {h}",
                fw.height(i)
            );
        }
        for (i, &exp_top) in prefixes.iter().enumerate() {
            let got_top = fw.prefix_sum(i);
            assert!((got_top - exp_top).abs() < 1e-6, "prefix_sum({i}) mismatch: got {got_top}, expected {exp_top}");
            // Exact boundary lookup: row_at(prefix_sum(i)) must return (i, prefix_sum(i)).
            let (hit_idx, hit_top) = fw.row_at(got_top);
            assert_eq!(hit_idx, i, "row_at(prefix_sum({i}) = {got_top}) returned {hit_idx}");
            assert!((hit_top - got_top).abs() < 1e-9);
        }
        for (i, &h) in expected.iter().enumerate() {
            let mid = prefixes[i] + h * 0.5;
            let (hit_idx, hit_top) = fw.row_at(mid);
            assert_eq!(hit_idx, i, "row_at(mid={mid}) for row {i} returned {hit_idx}");
            assert!((hit_top - prefixes[i]).abs() < 1e-6);

            let near_end = prefixes[i + 1] - 1e-4;
            let (hit_idx, _) = fw.row_at(near_end);
            assert_eq!(hit_idx, i, "row_at(near_end={near_end}) for row {i} returned {hit_idx}");
        }
        let (past_idx, past_top) = fw.row_at(total + 1000.0);
        assert_eq!(past_idx, expected.len());
        assert!((past_top - total).abs() < 1e-6);
    }

    #[test]
    fn fenwick_matches_brute_force_across_updates_and_resizes() {
        let mut fw = Fenwick::new(32, 24.0);
        let mut expected = vec![24.0_f64; 32];
        assert_fenwick_matches_brute_force(&fw, &expected);

        // Out-of-order updates spanning small, fractional, tall, and reset-to-est heights.
        let updates = [
            (31, 95.5_f32),
            (0, 1.0),
            (15, 140.25),
            (7, 12.75),
            (16, 48.0),
            (3, 215.5),
            (15, 36.5),
            (7, 24.0),
            (24, 63.125),
            (1, 5.25),
        ];
        for (i, h) in updates {
            assert!(fw.set_height(i, h));
            expected[i] = f64::from(h);
        }
        // Sub-epsilon jitter is ignored.
        assert!(!fw.set_height(3, 215.50005));
        assert_fenwick_matches_brute_force(&fw, &expected);

        // Shrink at same est.
        fw.resize(17, 24.0);
        expected.truncate(17);
        assert_fenwick_matches_brute_force(&fw, &expected);

        // Grow across multiple power-of-two BIT boundaries at same est (17 -> 64).
        fw.resize(64, 24.0);
        expected.resize(64, 24.0);
        assert_fenwick_matches_brute_force(&fw, &expected);

        // Mutate newly grown tail and earlier entries.
        for (i, h) in [(17, 70.0_f32), (32, 11.5), (63, 180.0), (2, 42.0)] {
            assert!(fw.set_height(i, h));
            expected[i] = f64::from(h);
        }
        assert_fenwick_matches_brute_force(&fw, &expected);

        // Test tricky non-power-of-two grow boundaries (3->16, 5->16, 9->16, 11->20).
        for (from, to) in [(3usize, 16usize), (5, 16), (9, 16), (11, 20)] {
            let mut g = Fenwick::new(from, 20.0);
            let mut exp = vec![20.0_f64; from];
            for (i, slot) in exp.iter_mut().enumerate() {
                let h = 15.0 + (i as f32) * 7.5;
                g.set_height(i, h);
                *slot = f64::from(h);
            }
            g.resize(to, 20.0);
            exp.resize(to, 20.0);
            assert_fenwick_matches_brute_force(&g, &exp);
        }

        // Change est while shrinking: existing heights are preserved.
        fw.resize(40, 40.0);
        expected.truncate(40);
        assert_fenwick_matches_brute_force(&fw, &expected);

        // Change est while growing: existing heights preserved, new rows use new est.
        fw.resize(55, 18.0);
        expected.resize(55, 18.0);
        assert_fenwick_matches_brute_force(&fw, &expected);

        // Reset clears all deltas back to the new est.
        fw.reset(28.0);
        expected.fill(28.0);
        assert_fenwick_matches_brute_force(&fw, &expected);
    }

    #[test]
    fn fenwick_degenerate_inputs() {
        // Empty tree.
        let mut empty = Fenwick::new(0, 24.0);
        assert_eq!(empty.total_height(), 0.0);
        assert_eq!(empty.prefix_sum(0), 0.0);
        assert_eq!(empty.prefix_sum(10), 0.0);
        assert_eq!(empty.row_at(0.0), (0, 0.0));
        assert_eq!(empty.row_at(100.0), (0, 0.0));
        assert_eq!(empty.row_at(-50.0), (0, 0.0));
        assert_eq!(empty.row_at(f64::NAN), (0, 0.0));
        assert_eq!(empty.row_at(f64::INFINITY), (0, 0.0));
        assert!(!empty.set_height(0, 50.0));

        // Degenerate estimates clamp cleanly to 1.0.
        for bad_est in [0.0_f32, -10.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25] {
            let f = Fenwick::new(4, bad_est);
            assert_eq!(f.est(), 1.0);
            assert_eq!(f.total_height(), 4.0);
        }

        // Non-finite / non-positive heights fall back to est; tiny positive clamps to 1.0.
        let mut fw = Fenwick::new(5, 24.0);
        fw.set_height(0, 60.0);
        assert_eq!(fw.height(0), 60.0);
        for bad_h in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -42.0] {
            fw.set_height(0, 60.0);
            fw.set_height(0, bad_h);
            assert_eq!(fw.height(0), 24.0, "bad height {bad_h} did not fall back to est");
        }
        fw.set_height(1, 0.25);
        assert_eq!(fw.height(1), 1.0);

        // Out-of-bounds updates are safe no-ops.
        assert!(!fw.set_height(5, 80.0));
        assert!(!fw.set_height(usize::MAX, 80.0));

        // Degenerate row_at queries.
        assert_eq!(fw.row_at(-100.0), (0, 0.0));
        assert_eq!(fw.row_at(-0.0), (0, 0.0));
        assert_eq!(fw.row_at(0.0), (0, 0.0));
        assert_eq!(fw.row_at(f64::NAN), (0, 0.0));
        assert_eq!(fw.row_at(f64::NEG_INFINITY), (0, 0.0));
        let (idx_inf, top_inf) = fw.row_at(f64::INFINITY);
        assert_eq!(idx_inf, 5);
        assert!((top_inf - fw.total_height()).abs() < 1e-9);
        let (idx_huge, top_huge) = fw.row_at(1e30);
        assert_eq!(idx_huge, 5);
        assert!((top_huge - fw.total_height()).abs() < 1e-9);
    }

    #[test]
    fn fenwick_100k_binary_lifting_and_total_height() {
        const N: usize = 100_000;
        let est = 24.0_f32;
        let mut fw = Fenwick::new(N, est);
        let mut prefixes = Vec::with_capacity(N + 1);
        prefixes.push(0.0_f64);

        for i in 0..N {
            // Mix measured rows (70%) and unmeasured default rows (30%).
            let h = if i % 10 < 7 { 12.0 + ((i.wrapping_mul(37) % 180) as f32) + ((i % 4) as f32) * 0.25 } else { est };
            if i % 10 < 7 {
                fw.set_height(i, h);
            }
            prefixes.push(prefixes[i] + f64::from(h));
        }

        let expected_total = prefixes[N];
        assert!(
            (fw.total_height() - expected_total).abs() < 1e-6,
            "100k total_height drift: got {}, expected {expected_total}",
            fw.total_height()
        );

        // Verify exact binary lifting across the full 100,000-row range (start, middle, end).
        let probes =
            (0..1000).map(|k| k * (N / 1000)).chain([0, 1, 2, 3, 4095, 4096, 4097, 65535, 65536, N - 2, N - 1]);
        for i in probes {
            let row_top = prefixes[i];
            let row_h = prefixes[i + 1] - row_top;

            let got_top = fw.prefix_sum(i);
            assert!((got_top - row_top).abs() < 1e-6, "prefix_sum({i}) drift");

            let (hit_exact, top_exact) = fw.row_at(got_top);
            assert_eq!(hit_exact, i);
            assert!((top_exact - got_top).abs() < 1e-9);

            let (hit_mid, top_mid) = fw.row_at(row_top + row_h * 0.5);
            assert_eq!(hit_mid, i);
            assert!((top_mid - row_top).abs() < 1e-6);

            let (hit_tail, _) = fw.row_at(prefixes[i + 1] - 1e-3);
            assert_eq!(hit_tail, i);
        }

        let (end_idx, end_top) = fw.row_at(expected_total);
        assert_eq!(end_idx, N);
        assert!((end_top - expected_total).abs() < 1e-6);
    }

    fn test_scene(w: i32, h: i32, pitch: f32) -> (Ui, VirtualList) {
        let mut ui = Ui::new(w, h, 1.0);
        let root = ui.tree.root();
        let view = ui.tree.add(
            root,
            Layout { width: Len::Pct(100.0), height: Len::Pct(100.0), ..Default::default() },
            Visual { clip: true, ..Default::default() },
            Content::None,
        );
        (ui, VirtualList::new(view, pitch))
    }

    fn assert_snug_placement(ui: &Ui, list: &VirtualList, heights: &[f32]) {
        let mut rows: Vec<(usize, Id)> = list.rows().collect();
        rows.sort_by_key(|&(i, _)| i);
        assert!(!rows.is_empty(), "expected live rows");
        for pair in rows.windows(2) {
            let (i0, r0) = pair[0];
            let (i1, r1) = pair[1];
            assert_eq!(i1, i0 + 1, "non-contiguous live rows {i0} and {i1}");
            let y0 = ui.tree.el(r0).translate().1;
            let y1 = ui.tree.el(r1).translate().1;
            let h0 = heights[i0];
            assert!(
                (y1 - y0 - h0).abs() < 1e-3,
                "gap or overlap between row {i0} (y={y0}, h={h0}) and row {i1} (y={y1})"
            );
        }
        for &(i, r) in &rows {
            assert_eq!(ui.tree.el(r).layout().height, Len::Px(heights[i]));
            let expected_y = list.lead + list.row_top(i) - list.offset;
            let actual_y = ui.tree.el(r).translate().1;
            assert!((actual_y - expected_y).abs() < 1e-3, "row {i} translate.y={actual_y} != expected {expected_y}");
        }
    }

    #[test]
    fn sync_variable_end_to_end() {
        let (mut ui, mut list) = test_scene(400, 300, 32.0);
        let view = list.viewport;
        let mut heights: Vec<f32> = (0..500)
            .map(|i| match i % 5 {
                0 => 20.0,
                1 => 36.0,
                2 => 64.0,
                3 => 110.0,
                _ => 28.0,
            })
            .collect();

        let make = |ui: &mut Ui| ui.tree.add(view, Layout::default(), Visual::default(), Content::None);
        let fill = |ui: &mut Ui, row: Id, i: usize| ui.tree.set_tag(row, i as u64);

        // Initial sync at top: bounded live row count and snug non-overlapping placement.
        assert!(list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]));
        assert!(list.live() <= 16, "live rows unbounded: {}", list.live());
        assert_snug_placement(&ui, &list, &heights);

        // Verify viewport is fully covered with no bottom gap.
        let last_visible = list.rows().map(|(i, _)| i).max().unwrap();
        assert!(
            list.row_top(last_visible) + heights[last_visible] >= list.offset + 300.0,
            "viewport not covered to bottom"
        );

        // Scroll mid-list and re-verify placement and reuse.
        list.wheel(-2500.0);
        list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]);
        assert!(list.live() <= 16, "live rows after scroll: {}", list.live());
        assert_snug_placement(&ui, &list, &heights);

        // Scroll past the end: offset clamps cleanly to reach(300.0) and last item is live.
        list.wheel(-100_000.0);
        list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]);
        let expected_reach = (list.row_top(heights.len()) - 300.0).max(0.0);
        assert!((list.reach(300.0) - expected_reach).abs() < 1e-2);
        assert!((list.offset - list.reach(300.0)).abs() < 1e-2);
        assert!(list.row(heights.len() - 1).is_some());
        assert_snug_placement(&ui, &list, &heights);

        // Reveal an earlier item (scrolling up) and then a later item (scrolling down).
        list.reveal(42, 300.0);
        list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]);
        assert!(list.row(42).is_some());
        assert!(list.row_top(42) >= list.offset - 1e-3);
        assert!(list.row_top(42) + list.row_height(42) <= list.offset + 300.0 + 1e-3);
        assert_snug_placement(&ui, &list, &heights);

        list.reveal(0, 300.0);
        list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]);
        assert_eq!(list.offset, 0.0);
        list.reveal(7, 300.0);
        list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]);
        assert!(list.row(7).is_some());
        assert!((list.row_top(7) + list.row_height(7) - (list.offset + 300.0)).abs() < 1e-3);
        assert_snug_placement(&ui, &list, &heights);

        // Dynamic height update on a visible row updates reach, row_top, and snug placement.
        list.reveal(42, 300.0);
        list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]);
        let reach_before = list.reach(300.0);
        let old_h = heights[42];
        heights[42] = 140.0;
        list.set_row_height(42, 140.0);
        assert!((list.row_height(42) - 140.0).abs() < 1e-4);
        assert!((list.reach(300.0) - (reach_before + (140.0 - old_h))).abs() < 1e-2);
        list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]);
        assert_snug_placement(&ui, &list, &heights);

        // Reset heights back to pitch on reflow and verify re-measurement at row 42.
        list.reset_heights();
        assert_eq!(list.row_height(42), 32.0);
        list.reveal(42, 300.0);
        list.sync_variable(&mut ui, heights.len(), make, fill, |_, _, i| heights[i]);
        assert_eq!(list.row_height(42), 140.0);
        assert_snug_placement(&ui, &list, &heights);

        // Shrinking rows below a large pitch estimate still fills the viewport in one sync.
        let (mut ui2, mut list2) = test_scene(400, 300, 150.0);
        let view2 = list2.viewport;
        let short = vec![20.0_f32; 100];
        let make2 = |ui: &mut Ui| ui.tree.add(view2, Layout::default(), Visual::default(), Content::None);
        list2.sync_variable(&mut ui2, short.len(), make2, fill, |_, _, i| short[i]);
        let max_vis = list2.rows().map(|(i, _)| i).max().unwrap();
        assert!(list2.row_top(max_vis) + short[max_vis] >= 300.0);
        assert_snug_placement(&ui2, &list2, &short);

        // Shrinking near the bottom re-clamps offset and keeps rows gap-free.
        list2.wheel(-100_000.0);
        list2.sync_variable(&mut ui2, short.len(), make2, fill, |_, _, i| short[i]);
        assert!(list2.row(short.len() - 1).is_some());
        assert!((list2.offset - list2.reach(300.0)).abs() < 1e-2);
        assert_snug_placement(&ui2, &list2, &short);

        // Shrinking count to 3 and then 0 parks excess rows and clamps offset.
        list.sync_variable(&mut ui, 3, make, fill, |_, _, i| heights[i]);
        assert_eq!(list.live(), 3);
        assert_eq!(list.offset, 0.0);
        assert_snug_placement(&ui, &list, &heights);

        list.sync_variable(&mut ui, 0, make, fill, |_, _, i| heights[i]);
        assert_eq!(list.live(), 0);
        assert_eq!(list.offset, 0.0);
        assert_eq!(list.reach(300.0), 0.0);
    }
}
