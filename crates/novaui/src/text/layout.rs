//! Paragraphs: line breaking, carets, measuring and laying out text.

use super::*;

/// `s` less its `\r`s (a text is laid out, and its chars counted, without them).
pub(super) fn without_cr(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains('\r') {
        s.replace('\r', "").into()
    } else {
        s.into()
    }
}

/// Family and face for the grapheme `g` at `weight`: the first family with a glyph for each of
/// its chars (default-ignorable ones aside), else the first with one for its first char.
/// Memoized per (char, weight) for a grapheme of one char: the fallback walk looks up every
/// family's cmap until one has it.
/// The first family's face nearest `weight`: what a line is laid out by, and the fallback a
/// cluster no family has is drawn with.
pub(super) fn primary_pick(families: &[Family], weight: u16) -> Pick {
    (0, families[0].face(weight) as u8)
}

/// Characters a line may not start with (closing punctuation, CJK kinsoku subset).
pub(super) fn no_break_before(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '）'
            | '」'
            | '』'
            | '】'
            | '》'
            | '〉'
            | ','
            | '.'
            | ';'
            | ':'
            | '!'
            | '?'
            | ')'
            | ']'
            | '}'
            | '…'
            | '・'
            | 'ー'
            | 'ゃ'
            | 'ゅ'
            | 'ょ'
            | 'っ'
            | 'ャ'
            | 'ュ'
            | 'ョ'
            | 'ッ'
    )
}

/// The fonts shipped beside the program (`fonts/` next to the executable, or `NOVAUI_FONTS`):
/// Noto Sans (Latin), then Noto Sans SC / JP / KR, each one variable file giving every weight;
/// then those of `BUNDLED_SCRIPTS` that are there. One design across scripts and platforms, and
/// every script has its bold (the system fallbacks had a regular face only for Korean). Empty
/// when the first four are not there: the system's fonts then.
pub(super) fn bundled_families() -> Vec<Family> {
    let dir = std::env::var_os("NOVAUI_FONTS")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("fonts"))));
    let Some(dir) = dir else { return Vec::new() };
    load_bundled(&dir)
}

impl Text {
    /// Where a caret stands before each char of `s` (laid out as one line, `\r` not counted),
    /// and after the last: `chars + 1` x positions, px from the line's left. Before a cluster's
    /// first char, its leading edge (the left of a left-to-right cluster, the right of a
    /// right-to-left one); before a later char of a cluster of several (a ligature, a conjunct),
    /// that share of its width; after the last char, the trailing edge of the last cluster. The
    /// advances and order `layout` places glyphs by (caret placement, hit testing, selection).
    pub fn carets(&mut self, s: &str, style: &TextStyle) -> Vec<f32> {
        let t = without_cr(s);
        let sh = self.shaped(&t, style.weight);
        let size = style.size;
        // Each cluster's extent on the line, and whether it reads right to left.
        let mut ext = vec![(f32::INFINITY, f32::NEG_INFINITY, false); sh.clusters.len()];
        let mut pen = 0.0;
        for (gs, level, _) in shape::visual(&sh, 0..t.len() as u32, None) {
            for g in gs {
                if let Ok(i) = sh.clusters.binary_search_by_key(&g.cluster, |c| c.at) {
                    let e = &mut ext[i];
                    (e.0, e.1, e.2) = (e.0.min(pen), e.1.max(pen + g.adv * size), shape::rtl(level));
                }
                pen += g.adv * size;
            }
        }
        let mut out = Vec::with_capacity(t.len() + 1);
        let mut trailing = 0.0;
        for (i, c) in sh.clusters.iter().enumerate() {
            let end = sh.clusters.get(i + 1).map_or(t.len(), |n| n.at as usize);
            // A cluster with no glyph (a hard break) stands where the one before it ended.
            let (x0, x1, rtl) = if ext[i].0.is_finite() { ext[i] } else { (trailing, trailing, false) };
            let n = t[c.at as usize..end].chars().count();
            for k in 0..n {
                let f = k as f32 / n as f32;
                out.push(if rtl { x1 - f * (x1 - x0) } else { x0 + f * (x1 - x0) });
            }
            trailing = if rtl { x0 } else { x1 };
        }
        out.push(trailing);
        out
    }

    /// Lays out `s` within `width` px (0 = unbounded), at most `max_lines` (0 = unbounded).
    /// Layout measurement must not populate the atlas or retain positioned glyph arrays.
    /// Alignment affects placement, not dimensions, so it is canonicalized here.
    pub fn measure(&mut self, s: &str, style: &TextStyle, width: i32, max_lines: u16) -> Measurement {
        let key = Key::new(style, width, max_lines, Align::Start);
        if let Some(m) = self.measures.get(key, s) {
            return m;
        }
        self.stats_measured += 1;
        let p = self.layout_uncached(s, style, width, max_lines, Align::Start, false);
        let m = Measurement { ink_w: p.ink_w, h: p.h, lines: p.lines };
        self.measures.insert(key, s.to_owned(), m);
        m
    }

    pub fn layout(&mut self, s: &str, style: &TextStyle, width: i32, max_lines: u16, align: Align) -> Rc<Para> {
        let key = Key::new(style, width, max_lines, align);
        if let Some(r) = self.runs.get(key, s) {
            self.touch(r.pages);
            return r;
        }
        self.stats_laid_out += 1;
        let para = Rc::new(self.layout_uncached(s, style, width, max_lines, align, true));
        self.runs.insert(key, s.to_owned(), para.clone());
        para
    }

    fn layout_uncached(
        &mut self,
        s: &str,
        style: &TextStyle,
        width: i32,
        max_lines: u16,
        align: Align,
        emit_glyphs: bool,
    ) -> Para {
        // Glyphs are rastered at the size laid out, to 1/8 px, and at the pen's position to 1/4 px.
        // Rastered at whole pixel sizes, a fluidly scaled UI (the size following the window
        // through a resize) switched raster size every pixel: unhinted, each size lands its
        // stems on the pixel grid differently, so text went sharp, soft, sharp through the drag.
        let q = size_step(style.size).max(SIZE_STEPS as u32);
        let (ascent, descent) = self.metrics(style);
        let line_h = style.line.max(ascent - descent);
        let baseline = ((line_h - (ascent - descent)) * 0.5 + ascent).round() as i32;
        let t = without_cr(s);
        let (sh, ell) = (self.shaped(&t, style.weight), self.shaped("\u{2026}", style.weight));
        let size = style.size;
        let cl = &sh.clusters;
        let adv = |i: usize| cl[i].adv * size;
        let at = |i: usize| cl.get(i).map_or(t.len() as u32, |c| c.at);
        let first_char = |i: usize| t[cl[i].at as usize..].chars().next().unwrap_or(' ');
        // Greedy breaking into lines of cluster ranges, each with its width and whether it was
        // broken at an opportunity (its trailing spaces then neither counted nor placed).
        let limit = if width > 0 { width as f32 } else { f32::INFINITY };
        let mut lines: Vec<(usize, usize, f32, bool)> = Vec::new();
        let (mut start, mut x, mut last_break) = (0usize, 0f32, None::<(usize, f32)>);
        // `x` at the end of the last cluster that is not a space.
        let mut ink = 0f32;
        let mut i = 0;
        while i < cl.len() {
            let c = cl[i];
            if c.hard {
                lines.push((start, i, x, false));
                start = i + 1;
                (x, ink) = (0.0, 0.0);
                last_break = None;
                i += 1;
                continue;
            }
            if x + adv(i) > limit && i > start && !c.space {
                // Break: at the last opportunity if any, else before this cluster (one earlier
                // when this one may not start a line).
                let (end, w) = match last_break {
                    Some((b, w)) if b > start => (b, w),
                    _ => {
                        let mut e = i;
                        if no_break_before(first_char(i)) && e > start + 1 {
                            e -= 1;
                        }
                        (e, (start..e).map(adv).sum())
                    }
                };
                lines.push((start, end, w, true));
                start = end;
                while start < cl.len() && cl[start].space {
                    start += 1;
                }
                (x, ink) = (0.0, 0.0);
                for (k, c) in cl.iter().enumerate().take(i.max(start)).skip(start) {
                    x += adv(k);
                    if !c.space {
                        ink = x;
                    }
                }
                last_break = None;
                if start > i {
                    i = start;
                    continue;
                }
            }
            x += adv(i);
            if !c.space {
                ink = x;
            }
            if c.brk == shape::Break::May {
                last_break = Some((i + 1, ink));
            }
            i += 1;
        }
        lines.push((start, cl.len(), x, false));
        let mut truncated = false;
        if max_lines > 0 && lines.len() > max_lines as usize {
            lines.truncate(max_lines as usize);
            truncated = true;
        }
        // Ellipsis on the last line when truncated or overflowing.
        let ell_adv: f32 = ell.glyphs.iter().map(|g| g.adv * size).sum();
        // The char each byte starts (`Para::chars`).
        let mut char_at = Vec::new();
        if emit_glyphs {
            char_at = vec![0u32; t.len() + 1];
            let mut n = 0;
            for (b, _) in t.char_indices() {
                char_at[b] = n;
                n += 1;
            }
            char_at[t.len()] = n;
        }
        let mut glyphs = Vec::new();
        let mut glyph_chars = Vec::new();
        let mut src = Vec::new();
        let mut ink_w = 0i32;
        let n = lines.len();
        for (li, &(a, b, w, soft)) in lines.iter().enumerate() {
            let mut end = b;
            let mut lw = w;
            let last = li + 1 == n;
            let overflow = lw > limit + 0.5;
            let ellipsis = last && (truncated || overflow) && width > 0;
            if ellipsis {
                while end > a && lw + ell_adv > limit {
                    end -= 1;
                    lw -= adv(end);
                }
                while end > a && cl[end - 1].space {
                    end -= 1;
                    lw -= adv(end);
                }
                lw += ell_adv;
                truncated = true;
            }
            let lwi = lw.ceil() as i32;
            ink_w = ink_w.max(lwi);
            if !emit_glyphs {
                continue;
            }
            let x0 = match align {
                Align::Start => 0.0,
                Align::Center => ((width.max(lwi) - lwi) as f32 * 0.5).floor(),
                Align::End => (width.max(lwi) - lwi) as f32,
            };
            let y = li as i32 * line_h.round() as i32 + baseline;
            let mut shown = end;
            while soft && shown > a && cl[shown - 1].space {
                shown -= 1;
            }
            // The ellipsis follows the line's text in its paragraph's direction.
            let level = sh.para_level(at(a));
            let extra = ellipsis.then_some((&ell.glyphs[..], level));
            let mut pen = x0;
            for (gs, level, is_ell) in shape::visual(&sh, at(a)..at(shown), extra) {
                for g in gs {
                    let gx = pen + g.dx * size;
                    pen += g.adv * size;
                    if !is_ell && t.as_bytes()[g.cluster as usize] == b' ' {
                        continue;
                    }
                    let k = char_at[if is_ell { at(end) } else { g.cluster } as usize];
                    let rise = g.dy * size;
                    let (whole, phase) = pen_cell(gx);
                    let id = GlyphId(g.id);
                    if let Some(slot) = self.slot(g.fam, g.face, id, q, phase) {
                        glyphs.push((whole + slot.bx, y - rise.round() as i32 + slot.by, slot.uv));
                        glyph_chars.push(k);
                        let (fam, face, adv) = (g.fam, g.face, g.adv * size);
                        src.push(GlyphSrc { fam, face, id, pen: gx, adv, base: y, rise, rtl: shape::rtl(level) });
                    }
                }
            }
        }
        let h = (n as f32 * line_h).round() as i32;
        let w = if width > 0 { width.max(0) } else { ink_w };
        let pages = glyphs.iter().fold(0, |m, g| m | page_mask(g.2));
        Para { glyphs, chars: glyph_chars, w, h, lines: n, ink_w, truncated, src, q, pages }
    }
}
