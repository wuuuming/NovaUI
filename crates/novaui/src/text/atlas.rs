//! The glyph atlas: pages, slots allocated and evicted, what is stale, and a glyph's slot.

use super::*;

impl Text {
    /// Room for a `w` x `h` tile: on the page being filled, else on an empty page, else on the
    /// page used longest ago (evicted). A tile taller than a page takes whole pages. Only when
    /// this frame uses every page does the atlas start over.
    pub(super) fn alloc(&mut self, w: i32, h: i32) -> Option<(i32, i32)> {
        if w + 2 > ATLAS || h + 2 > ATLAS {
            return None;
        }
        if h + 2 > PAGE_H {
            return Some(self.alloc_tall(h));
        }
        let p = match self.fit(self.cur, w, h) {
            true => self.cur,
            false => {
                let p = match self.pages.iter().position(|p| !p.used) {
                    Some(p) => p,
                    None => match self.oldest(1) {
                        Some(p) => {
                            self.evict(p);
                            p
                        }
                        None => {
                            self.start_over();
                            0
                        }
                    },
                };
                self.cur = p;
                p
            }
        };
        let pg = &mut self.pages[p];
        if pg.x + w + 1 > ATLAS {
            pg.x = 1;
            pg.y += pg.h + 1;
            pg.h = 0;
        }
        let at = (pg.x, p as i32 * PAGE_H + pg.y);
        pg.x += w + 1;
        pg.h = pg.h.max(h);
        pg.used = true;
        pg.stamp = self.frame;
        Some(at)
    }

    /// Whether page `p` has room for `w` x `h` (on its shelf or a new one).
    fn fit(&self, p: usize, w: i32, h: i32) -> bool {
        let pg = &self.pages[p];
        let y = if pg.x + w + 1 > ATLAS { pg.y + pg.h + 1 } else { pg.y };
        y + h < PAGE_H
    }

    /// A tile taller than a page: the run of whole pages used longest ago, emptied and closed to
    /// other tiles.
    fn alloc_tall(&mut self, h: i32) -> (i32, i32) {
        let k = ((h + 2 + PAGE_H - 1) / PAGE_H) as usize;
        let start = self.oldest(k).unwrap_or_else(|| {
            self.start_over();
            0
        });
        for p in start..start + k {
            if self.pages[p].used {
                self.evict(p);
            }
            self.pages[p] = Page { x: ATLAS, y: PAGE_H, used: true, stamp: self.frame, ..self.pages[p] };
        }
        (1, start as i32 * PAGE_H + 1)
    }

    /// The first of `k` pages in a row, none used this frame, that is cheapest to evict: fewest
    /// pages shown by elements (repainted when it goes), then used longest ago.
    fn oldest(&self, k: usize) -> Option<usize> {
        (0..=PAGES - k).filter(|&s| self.pages[s..s + k].iter().all(|p| !p.used || p.stamp < self.frame)).min_by_key(
            |&s| {
                let run = &self.pages[s..s + k];
                let shown = run.iter().filter(|p| p.used && p.refs > 0).count();
                let last = run.iter().filter(|p| p.used).map(|p| p.stamp).max().unwrap_or(0);
                (shown, last)
            },
        )
    }

    /// Empties page `p`: every tile, halo, icon and shape on it and every paragraph using it
    /// goes. Elements that show glyphs from it are stale (`take_stale`).
    fn evict(&mut self, p: usize) {
        let band = Rect::new(0, p as i32 * PAGE_H, ATLAS, PAGE_H);
        let on = |s: &Option<Slot>| s.is_some_and(|s| s.uv.intersects(&band));
        self.slots.retain(|_, s| !on(s));
        self.glows.retain(|_, s| !on(s));
        let marks = &mut self.marks;
        self.icons.retain(|k, s| {
            let gone = on(s);
            if gone {
                marks.remove(k);
            }
            !gone
        });
        self.shapes.retain(|_, s| !s.is_some_and(|(s, _)| s.uv.intersects(&band)));
        let bit = 1u64 << p;
        self.runs.retain(|para| para.pages & bit == 0);
        let rows = (p * PAGE_H as usize * ATLAS as usize)..((p + 1) * PAGE_H as usize * ATLAS as usize);
        self.atlas[rows].fill(0);
        self.uploads.push(band);
        let pg = &mut self.pages[p];
        if pg.refs > 0 {
            self.stale |= bit;
        }
        *pg = Page { refs: pg.refs, stamp: pg.stamp, ..Page::EMPTY };
        #[cfg(test)]
        {
            self.evictions += 1;
        }
    }

    /// The pages `uv` lies on are used this frame.
    pub(super) fn touch(&mut self, mask: u64) {
        for p in pages(mask) {
            self.pages[p].stamp = self.frame;
        }
    }

    /// A cached tile was hit: its pages are used this frame.
    pub(super) fn hit(&mut self, s: Option<Slot>) -> Option<Slot> {
        if let Some(s) = s {
            self.touch(page_mask(s.uv));
        }
        s
    }

    /// A tile was written into the atlas at `uv`: queued for upload, and counted.
    pub(super) fn wrote(&mut self, uv: Rect) {
        self.uploads.push(uv);
        self.stats_rasterized += 1;
    }

    /// An element that showed glyphs from pages `old` now shows them from `new` (bits,
    /// `page_mask`): a page an element shows is evicted last, and that element is then stale.
    pub(crate) fn repage(&mut self, old: u64, new: u64) {
        if old == new {
            return;
        }
        for p in pages(old) {
            self.pages[p].refs = self.pages[p].refs.saturating_sub(1);
        }
        for p in pages(new) {
            self.pages[p].refs += 1;
        }
    }

    /// Pages evicted since the last call while elements showed glyphs from them: those
    /// elements are painted again.
    pub(crate) fn take_stale(&mut self) -> u64 {
        std::mem::take(&mut self.stale)
    }

    pub(crate) fn has_stale(&self) -> bool {
        self.stale != 0
    }

    /// Empties the atlas: every paragraph is laid out again (and every text repainted).
    pub(super) fn start_over(&mut self) {
        self.atlas.fill(0);
        self.slots.clear();
        self.glows.clear();
        self.icons.clear();
        self.shapes.clear();
        self.marks.clear();
        self.runs.clear();
        for p in &mut self.pages {
            *p = Page { refs: p.refs, ..Page::EMPTY };
        }
        self.cur = 0;
        self.stale = 0;
        self.uploads.clear();
        self.uploads.push(Rect::new(0, 0, ATLAS, ATLAS));
        self.reset = true;
        #[cfg(test)]
        {
            self.resets += 1;
        }
        if std::env::var_os("NOVAUI_TEXT_LOG").is_some() {
            eprintln!("novaui: glyph atlas full, reset (every text is laid out again)");
        }
    }

    /// Called before a frame lays anything out: a new frame, whose pages are kept while it runs.
    /// A resize rasters each text at every size it passes through; the pages holding the sizes
    /// passed are the ones evicted when room runs out.
    pub(crate) fn between_frames(&mut self) {
        self.frame += 1;
    }

    /// The tile of glyph `id` at size `q` / `SIZE_STEPS` px, its pen `phase` / `PHASES` px right
    /// of a pixel edge.
    pub(super) fn slot(&mut self, fam: u8, face: u8, id: GlyphId, q: u32, phase: u8) -> Option<Slot> {
        let key = (fam, face, id.0 as u32, q, phase);
        if let Some(&s) = self.slots.get(&key) {
            return self.hit(s);
        }
        let kept = &self.families[fam as usize].faces[face as usize];
        let font = &kept.font;
        let at = ab_glyph::point(phase as f32 / PHASES, 0.0);
        let glyph = id.with_scale_and_position(kept.em(q as f32 / SIZE_STEPS), at);
        let slot = outline_exact(font, glyph).and_then(|og| {
            let b = og.px_bounds();
            let (w, h) = (b.width().ceil() as i32, b.height().ceil() as i32);
            if w <= 0 || h <= 0 {
                return None;
            }
            let mut buf = vec![0u8; (w * h) as usize];
            og.draw(|x, y, v| {
                if (x as i32) < w && (y as i32) < h {
                    buf[(y as i32 * w + x as i32) as usize] = (coverage(v) * 255.0 + 0.5) as u8;
                }
            });
            Some((b, w, h, buf))
        });
        let slot = match slot {
            None => None,
            Some((b, w, h, buf)) => {
                let (ox, oy) = self.alloc(w, h)?;
                for y in 0..h {
                    let d = ((oy + y) * ATLAS + ox) as usize;
                    self.atlas[d..d + w as usize].copy_from_slice(&buf[(y * w) as usize..((y + 1) * w) as usize]);
                }
                let uv = Rect::new(ox, oy, w, h);
                self.wrote(uv);
                Some(Slot { uv, bx: b.min.x.floor() as i32, by: b.min.y.floor() as i32 })
            }
        };
        self.slots.insert(key, slot);
        slot
    }

    /// An icon tile at `size` physical pixels (em box) with `cut` (an icon and its size in percent) knocked out of it: the cut-out's ink
    /// centred across the icon's ink and level with the middle of its body (the rows whose ink
    /// reaches its right edge: a speech bubble less its tail), in whole pixels.
    pub(crate) fn mark(
        &mut self,
        icon: Icon,
        cut: Option<(Icon, u8)>,
        size: f32,
    ) -> Option<(Rect, [f32; 4], [i32; 2])> {
        let px = size.round().max(1.0) as u32;
        let key = (icon, px, cut);
        // A mark kept as empty is a hit too: it is not rasterized again (`hit`).
        if let Some(&kept) = self.icons.get(&key) {
            let s = self.hit(kept)?;
            if let Some(&(ink, origin)) = self.marks.get(&key) {
                return Some((s.uv, ink, origin));
            }
            let m = nova_icons::metrics(icon, px as f32, 1.0);
            return Some((s.uv, m.ink_bounds, m.origin));
        }
        let mut tile = nova_icons::rasterize(icon, px as f32, 1.0);
        let (w, h) = (tile.w as i32, tile.h as i32);
        if w <= 0 || h <= 0 {
            self.icons.insert(key, None);
            return None;
        }
        if let Some((inner, pct)) = cut {
            let ins = nova_icons::rasterize(inner, px as f32 * pct as f32 / 100.0, 1.0);
            let reaches = |row: i32| tile.a8[(row * w + w - 1) as usize] >= 128;
            let cx = (tile.ink_bounds[0] + tile.ink_bounds[2]) * 0.5 - tile.origin[0] as f32;
            let cy = match ((0..h).find(|&r| reaches(r)), (0..h).rev().find(|&r| reaches(r))) {
                (Some(a), Some(b)) => (a + b + 1) as f32 * 0.5,
                _ => (tile.ink_bounds[1] + tile.ink_bounds[3]) * 0.5 - tile.origin[1] as f32,
            };
            let ix = (ins.ink_bounds[0] + ins.ink_bounds[2]) * 0.5 - ins.origin[0] as f32;
            let iy = (ins.ink_bounds[1] + ins.ink_bounds[3]) * 0.5 - ins.origin[1] as f32;
            let (dx, dy) = ((cx - ix).round() as i32, (cy - iy).round() as i32);
            for row in 0..ins.h as i32 {
                for col in 0..ins.w as i32 {
                    let (x, y) = (col + dx, row + dy);
                    if x < 0 || y < 0 || x >= w || y >= h {
                        continue;
                    }
                    let hole = ins.a8[(row * ins.w as i32 + col) as usize] as u32;
                    let p = &mut tile.a8[(y * w + x) as usize];
                    *p = ((*p as u32 * (255 - hole) + 127) / 255) as u8;
                }
            }
            self.marks.insert(key, (tile.ink_bounds, tile.origin));
        }
        let (ox, oy) = self.alloc(w, h)?;
        for y in 0..h {
            let d = ((oy + y) * ATLAS + ox) as usize;
            self.atlas[d..d + w as usize].copy_from_slice(&tile.a8[(y * w) as usize..((y + 1) * w) as usize]);
        }
        let uv = Rect::new(ox, oy, w, h);
        self.wrote(uv);
        self.icons.insert(key, Some(Slot { uv, bx: tile.origin[0], by: tile.origin[1] }));
        Some((uv, tile.ink_bounds, tile.origin))
    }
}
