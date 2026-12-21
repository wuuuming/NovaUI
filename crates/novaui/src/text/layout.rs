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
        let p = self.layout_uncached_mode(s, style, width, max_lines, Align::Start, false, false);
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
        let para = Rc::new(self.layout_uncached_mode(s, style, width, max_lines, align, true, false));
        self.runs.insert(key, s.to_owned(), para.clone());
        para
    }

    /// Measures `s` within `width` px (0 = unbounded), at most `max_lines` (0 = unbounded), using
    /// balanced line breaking to minimize quadratic raggedness at minimum line count without
    /// populating the glyph atlas.
    pub fn measure_balanced(&mut self, s: &str, style: &TextStyle, width: i32, max_lines: u16) -> Measurement {
        self.stats_measured += 1;
        let p = self.layout_uncached_mode(s, style, width, max_lines, Align::Start, false, true);
        Measurement { ink_w: p.ink_w, h: p.h, lines: p.lines }
    }

    /// Lays out `s` within `width` px (0 = unbounded), at most `max_lines` (0 = unbounded), using
    /// balanced line breaking to minimize quadratic raggedness at minimum line count.
    pub fn layout_balanced(
        &mut self,
        s: &str,
        style: &TextStyle,
        width: i32,
        max_lines: u16,
        align: Align,
    ) -> Rc<Para> {
        self.stats_laid_out += 1;
        Rc::new(self.layout_uncached_mode(s, style, width, max_lines, align, true, true))
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_uncached_mode(
        &mut self,
        s: &str,
        style: &TextStyle,
        width: i32,
        max_lines: u16,
        align: Align,
        emit_glyphs: bool,
        balanced: bool,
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
        let limit = if width > 0 { width as f32 } else { f32::INFINITY };
        let mut lines =
            if balanced { break_lines_balanced(cl, &t, size, width) } else { break_lines_greedy(cl, &t, size, limit) };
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
        let use_slug = size >= SLUG_MIN_PX;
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
                    let id = GlyphId(g.id);
                    if use_slug {
                        glyph_chars.push(k);
                        let (fam, face, adv) = (g.fam, g.face, g.adv * size);
                        src.push(GlyphSrc { fam, face, id, pen: gx, adv, base: y, rise, rtl: shape::rtl(level) });
                    } else {
                        let (whole, phase) = pen_cell(gx);
                        if let Some(slot) = self.slot(g.fam, g.face, id, q, phase) {
                            glyphs.push((whole + slot.bx, y - rise.round() as i32 + slot.by, slot.uv));
                            glyph_chars.push(k);
                            let (fam, face, adv) = (g.fam, g.face, g.adv * size);
                            src.push(GlyphSrc { fam, face, id, pen: gx, adv, base: y, rise, rtl: shape::rtl(level) });
                        }
                    }
                }
            }
        }
        let h = (n as f32 * line_h).round() as i32;
        let w = if width > 0 { width.max(0) } else { ink_w };
        let pages = glyphs.iter().fold(0, |m, g| m | page_mask(g.2));
        Para { glyphs, chars: glyph_chars, w, h, lines: n, ink_w, truncated, src, size, q, pages }
    }
}

/// Greedy UAX #14 breaking into lines of cluster ranges `(start, end, width, soft)`, where `soft`
/// marks a line ended at a break opportunity (its trailing spaces neither counted nor placed).
fn break_lines_greedy(cl: &[shape::Cluster], t: &str, size: f32, limit: f32) -> Vec<(usize, usize, f32, bool)> {
    let adv = |i: usize| cl[i].adv * size;
    let first_char = |i: usize| t[cl[i].at as usize..].chars().next().unwrap_or(' ');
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
    lines
}

/// Feasibility tolerance (px) for balanced line breaking so floating-point rounding on exact-fit
/// lines does not force an extra wrap.
const BALANCE_EPS: f64 = 1e-4;

/// Prefix advance sums and whitespace-trim maps for one hard-break-free paragraph.
struct ParaPrefix {
    pref: Vec<f64>,
    trim_left: Vec<usize>,
    trim_right: Vec<usize>,
}

impl ParaPrefix {
    fn new(para: &[shape::Cluster], size: f32) -> Self {
        let len = para.len();
        let mut pref = Vec::with_capacity(len + 1);
        pref.push(0.0);
        for (k, c) in para.iter().enumerate() {
            let a = f64::from(c.adv * size);
            let a = if a.is_finite() && a > 0.0 { a } else { 0.0 };
            pref.push(pref[k] + a);
        }
        let mut trim_left = vec![len; len + 1];
        for k in (0..len).rev() {
            trim_left[k] = if para[k].space { trim_left[k + 1] } else { k };
        }
        let mut trim_right = vec![0usize; len + 1];
        for k in 1..=len {
            trim_right[k] = if para[k - 1].space { trim_right[k - 1] } else { k };
        }
        ParaPrefix { pref, trim_left, trim_right }
    }

    fn start_of(&self, b: usize) -> usize {
        if b == 0 {
            0
        } else {
            self.trim_left[b]
        }
    }

    fn end_of(&self, b: usize) -> usize {
        self.trim_right[b]
    }
}

/// Candidate break points in paragraph-local cluster coordinates and their start/end prefix widths.
struct BreakTable {
    bps: Vec<usize>,
    s: Vec<f64>,
    e: Vec<f64>,
}

/// Collects valid break opportunities for a hard-break-free paragraph `para`: `0`, every UAX #14
/// `Break::May` opportunity (respecting `no_break_before` when not preceded by whitespace), forced
/// interior character breaks respecting `no_break_before` when an unbreakable segment exceeds
/// `limit`, and paragraph end `para.len()`.
fn collect_para_breaks(para: &[shape::Cluster], t: &str, px: &ParaPrefix, limit: f64) -> BreakTable {
    let len = para.len();
    let first_char = |local: usize| t.get(para[local].at as usize..).and_then(|s| s.chars().next()).unwrap_or(' ');

    let mut raw = Vec::new();
    raw.push(0usize);
    for (k, c) in para.iter().enumerate().take(len.saturating_sub(1)) {
        if c.brk == shape::Break::May {
            let b = k + 1;
            if c.space || !no_break_before(first_char(b)) {
                raw.push(b);
            }
        }
    }
    raw.push(len);

    // Expand any unbreakable span exceeding `limit` with forced interior character breaks: first
    // respecting `no_break_before`, and falling back to unrestricted cluster breaks only when a
    // run of `no_break_before` clusters itself exceeds `limit`.
    let mut bps = Vec::with_capacity(raw.len());
    bps.push(0usize);
    for win in raw.windows(2) {
        let (a, b) = (win[0], win[1]);
        let sa = px.start_of(a);
        let eb = px.end_of(b);
        if eb > sa && px.pref[eb] - px.pref[sa] > limit + BALANCE_EPS {
            let mut sub = Vec::new();
            sub.push(sa);
            for (k, c) in para.iter().enumerate().take(eb).skip(sa + 1) {
                if !c.space && !no_break_before(first_char(k)) {
                    sub.push(k);
                }
            }
            sub.push(eb);
            for sw in sub.windows(2) {
                let (u, v) = (sw[0], sw[1]);
                if u > sa && u < b && bps.last().copied() != Some(u) {
                    bps.push(u);
                }
                if v > u + 1 && px.pref[v] - px.pref[u] > limit + BALANCE_EPS {
                    for (k, c) in para.iter().enumerate().take(v).skip(u + 1) {
                        if !c.space {
                            bps.push(k);
                        }
                    }
                }
            }
        }
        if bps.last().copied() != Some(b) {
            bps.push(b);
        }
    }

    // Drop any interior break point that leaves no non-space clusters since the preceding break
    // point, guaranteeing `s[j] <= e[i]` for all `0 <= j < i <= m`.
    let mut clean = Vec::with_capacity(bps.len());
    clean.push(0usize);
    for &b in &bps[1..bps.len() - 1] {
        let prev_b = clean[clean.len() - 1];
        if px.start_of(prev_b) <= px.end_of(b) {
            clean.push(b);
        }
    }
    while clean.len() > 1 && px.start_of(clean[clean.len() - 1]) > px.end_of(len) {
        clean.pop();
    }
    clean.push(len);

    let s = clean.iter().map(|&b| px.pref[px.start_of(b)]).collect();
    let e = clean.iter().map(|&b| px.pref[px.end_of(b)]).collect();
    BreakTable { bps: clean, s, e }
}

/// Solves optimal Knuth–Plass balanced quadratic raggedness at minimum line count over monotone
/// start/end prefix widths `s[0..=m]` and `e[0..=m]` (`s[j] <= e[i]` for all `j < i`).
///
/// Because `penalty(j, i) = l_penalty + (limit - (e[i] - s[j]))^2` satisfies the convex (Monge)
/// quadrangle inequality on feasible lines (`e[i] - s[j] <= limit + BALANCE_EPS`) and the
/// feasibility horizon `r_max[j]` is monotonically non-decreasing, this runs the exact
/// Hirschberg–Larmore / Wilber monotone-deque 1D DP with binary-search dominance crossover in
/// `O(m log m)` time and `O(m)` space. Single segments exceeding `limit` fall back cleanly to
/// forced single-segment lines `(i - 1, i)` without NaN or Inf.
fn solve_balanced_dp(s: &[f64], e: &[f64], limit: f64) -> (Vec<usize>, f64) {
    if s.len() != e.len() || e.len() < 2 || !limit.is_finite() || limit <= 0.0 {
        return (if e.len() <= 1 { vec![0] } else { vec![0, e.len() - 1] }, 0.0);
    }
    let m = e.len() - 1;
    let limit_eps = limit + BALANCE_EPS;

    // Monotone feasibility horizon `r_max[j] = max { i in j..=m : i == j || e[i] - s[j] <= limit_eps }`.
    let mut r_max = vec![0usize; m];
    let mut r = 0usize;
    for (j, slot) in r_max.iter_mut().enumerate() {
        if r < j {
            r = j;
        }
        while r < m && e[r + 1] - s[j] <= limit_eps {
            r += 1;
        }
        *slot = r;
    }

    // Greedy achieves exact minimum line count `L_min` by monotonicity of `r_max`. Choosing
    // `l_penalty` strictly above greedy's feasible squared slack guarantees that every optimal
    // DP solution has exact line count `L_min` regardless of paragraph length.
    let mut greedy_feas_ragged = 0.0f64;
    let mut pos = 0usize;
    while pos < m {
        let next = r_max[pos];
        if next > pos {
            let slack = limit - (e[next] - s[pos]);
            greedy_feas_ragged += slack * slack;
            pos = next;
        } else {
            pos += 1;
        }
    }
    let l_penalty = (limit * limit * 4.0).max(greedy_feas_ragged * 1.125) + 1.0;

    let mut dp = vec![0.0f64; m + 1];
    let mut prev = vec![0usize; m + 1];

    // Smallest index `i` in `b + 1 ..= r_max[b] + 1` where candidate `b` beats (`<=`) `a`
    // (either because `a` becomes infeasible while `b` stays feasible, or because `b` achieves
    // lower or equal total cost). Returns `r_max[b] + 1` if `b` never beats `a` while feasible.
    let crossover = |a: usize, b: usize, dp: &[f64]| -> usize {
        if r_max[a] <= b {
            return b + 1;
        }
        let ds = s[b] - s[a];
        let base_dp = dp[b] - dp[a];
        let two_l_plus_s = 2.0 * limit + s[a] + s[b];
        let mut lo = b + 1;
        let mut hi = r_max[a] + 1;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            // Exact algebraic form of `(dp[b] + slack_b^2) - (dp[a] + slack_a^2)`, guaranteed
            // monotonically non-increasing in `e[mid]` under IEEE 754 arithmetic.
            let diff = base_dp + ds * (two_l_plus_s - 2.0 * e[mid]);
            if diff <= 0.0 {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        lo
    };

    // Monotone deque of `(candidate_j, crossover_from_prev)` backed by a slice with moving `head`.
    let mut deque: Vec<(usize, usize)> = Vec::with_capacity(m.min(64) + 1);
    let mut head = 0usize;
    if r_max[0] > 0 {
        deque.push((0, 1));
    }

    for i in 1..=m {
        while head < deque.len() && r_max[deque[head].0] < i {
            head += 1;
        }
        while head + 1 < deque.len() && deque[head + 1].1 <= i {
            head += 1;
        }

        if head < deque.len() {
            let j = deque[head].0;
            let slack = limit - (e[i] - s[j]);
            dp[i] = dp[j] + l_penalty + slack * slack;
            prev[i] = j;
        } else {
            // Forced single-segment overflow fallback: every valid partition must take `(i - 1, i)`.
            let j = i - 1;
            dp[i] = dp[j] + l_penalty;
            prev[i] = j;
        }

        if i < m && r_max[i] > i {
            let mut cross_with_back = i + 1;
            while head < deque.len() {
                let (b, cross_ab) = deque[deque.len() - 1];
                let cross_bi = crossover(b, i, &dp);
                if cross_bi <= i + 1 || (head + 1 < deque.len() && cross_bi <= cross_ab) {
                    deque.pop();
                } else {
                    cross_with_back = cross_bi;
                    break;
                }
            }
            if head == deque.len() || cross_with_back <= r_max[i] {
                deque.push((i, cross_with_back));
            }
        }
    }

    let mut breaks = Vec::new();
    let mut cur = m;
    breaks.push(cur);
    while cur > 0 {
        cur = prev[cur];
        breaks.push(cur);
    }
    breaks.reverse();
    (breaks, dp[m])
}

/// Balanced line breaking for one hard-break-free paragraph slice `para` starting at `p_start`.
fn break_para_balanced(
    para: &[shape::Cluster],
    t: &str,
    size: f32,
    width: i32,
    p_start: usize,
    out: &mut Vec<(usize, usize, f32, bool)>,
) {
    let len = para.len();
    let p_end = p_start + len;
    if len == 0 {
        out.push((p_start, p_end, 0.0, false));
        return;
    }

    // Fast O(n) zero-allocation check for unbounded width or single-line paragraphs.
    let mut total_x = 0.0f64;
    let mut total_ink = 0.0f64;
    let mut last_ink = 0usize;
    for (k, c) in para.iter().enumerate() {
        let a = f64::from(c.adv * size);
        let a = if a.is_finite() && a > 0.0 { a } else { 0.0 };
        total_x += a;
        if !c.space {
            total_ink = total_x;
            last_ink = k + 1;
        }
    }
    if width <= 0 {
        out.push((p_start, p_end, total_x as f32, false));
        return;
    }
    let limit = f64::from(width);
    if total_ink <= limit + BALANCE_EPS {
        if total_x <= limit + BALANCE_EPS {
            out.push((p_start, p_end, total_x as f32, false));
        } else {
            out.push((p_start, p_start + last_ink, total_ink as f32, true));
        }
        return;
    }

    let px = ParaPrefix::new(para, size);
    let tbl = collect_para_breaks(para, t, &px, limit);
    let (chosen, _) = solve_balanced_dp(&tbl.s, &tbl.e, limit);

    let num_lines = chosen.len().saturating_sub(1);
    for (li, win) in chosen.windows(2).enumerate() {
        let bp_a = tbl.bps[win[0]];
        let bp_b = tbl.bps[win[1]];
        let a = px.start_of(bp_a);
        let last_line = li + 1 == num_lines;
        if last_line {
            let full_w = px.pref[len] - px.pref[a];
            if full_w <= limit + BALANCE_EPS {
                out.push((p_start + a, p_end, full_w as f32, false));
            } else {
                let b = px.end_of(len).max(a);
                let w = (px.pref[b] - px.pref[a]) as f32;
                out.push((p_start + a, p_start + b, w, true));
            }
        } else {
            let b = px.end_of(bp_b).max(a);
            let w = (px.pref[b] - px.pref[a]) as f32;
            out.push((p_start + a, p_start + b, w, true));
        }
    }
}

/// Balanced line breaking across hard-break-delimited paragraphs.
fn break_lines_balanced(cl: &[shape::Cluster], t: &str, size: f32, width: i32) -> Vec<(usize, usize, f32, bool)> {
    let mut out = Vec::new();
    let mut p_start = 0usize;
    for (idx, c) in cl.iter().enumerate() {
        if c.hard {
            break_para_balanced(&cl[p_start..idx], t, size, width, p_start, &mut out);
            p_start = idx + 1;
        }
    }
    break_para_balanced(&cl[p_start..], t, size, width, p_start, &mut out);
    out
}

#[cfg(test)]
mod balanced_tests {
    use super::*;

    /// Brute-force O(m^2) lexicographic DP oracle minimizing `(line_count, sum_squared_slack)`
    /// directly, with single-segment fallback `(i - 1, i)` whenever no `j < i` is feasible.
    fn solve_balanced_oracle(s: &[f64], e: &[f64], limit: f64) -> (Vec<usize>, usize, f64) {
        let m = e.len() - 1;
        let limit_eps = limit + BALANCE_EPS;
        let mut dp_lines = vec![usize::MAX; m + 1];
        let mut dp_cost = vec![f64::INFINITY; m + 1];
        let mut prev = vec![0usize; m + 1];
        dp_lines[0] = 0;
        dp_cost[0] = 0.0;
        for i in 1..=m {
            let mut best_lines = usize::MAX;
            let mut best_cost = f64::INFINITY;
            let mut best_j = i - 1;
            for j in 0..i {
                let w = e[i] - s[j];
                if w <= limit_eps {
                    let lines = dp_lines[j] + 1;
                    let slack = limit - w;
                    let cost = dp_cost[j] + slack * slack;
                    if lines < best_lines || (lines == best_lines && cost <= best_cost) {
                        best_lines = lines;
                        best_cost = cost;
                        best_j = j;
                    }
                }
            }
            if best_lines == usize::MAX {
                dp_lines[i] = dp_lines[i - 1] + 1;
                dp_cost[i] = dp_cost[i - 1];
                prev[i] = i - 1;
            } else {
                dp_lines[i] = best_lines;
                dp_cost[i] = best_cost;
                prev[i] = best_j;
            }
        }
        let mut breaks = Vec::new();
        let mut cur = m;
        breaks.push(cur);
        while cur > 0 {
            cur = prev[cur];
            breaks.push(cur);
        }
        breaks.reverse();
        (breaks, dp_lines[m], dp_cost[m])
    }

    /// Independently validates a break partition and evaluates `(line_count, sum_squared_slack)`.
    fn eval_partition(breaks: &[usize], s: &[f64], e: &[f64], limit: f64) -> (usize, f64) {
        let m = e.len() - 1;
        assert!(breaks.len() >= 2 && breaks[0] == 0 && *breaks.last().unwrap() == m);
        let limit_eps = limit + BALANCE_EPS;
        let mut ragged = 0.0f64;
        for win in breaks.windows(2) {
            let (j, i) = (win[0], win[1]);
            assert!(j < i && i <= m, "breaks not strictly increasing: {breaks:?}");
            let w = e[i] - s[j];
            if w <= limit_eps {
                let slack = limit - w;
                ragged += slack * slack;
            } else {
                assert_eq!(i, j + 1, "multi-segment line ({j}, {i}) overflowed limit {limit} with width {w}");
            }
        }
        (breaks.len() - 1, ragged)
    }

    fn line_texts<'a>(cl: &[shape::Cluster], t: &'a str, lines: &[(usize, usize, f32, bool)]) -> Vec<&'a str> {
        let at = |i: usize| cl.get(i).map_or(t.len(), |c| c.at as usize);
        lines
            .iter()
            .map(|&(a, b, _, soft)| {
                let mut end = b;
                while soft && end > a && cl[end - 1].space {
                    end -= 1;
                }
                &t[at(a)..at(end)]
            })
            .collect()
    }

    #[test]
    fn fast_solver_matches_quadratic_oracle() {
        let mut text = Text::new();
        let style = TextStyle { size: 16.0, line: 22.0, weight: 400 };
        let samples = [
            "The quick brown fox jumps over the lazy dog and runs away into the quiet forest.",
            "夜明けの空に光る星を数えてた。君がいた季節、忘れないよ！ずっと一緒にいようね。",
            "NovaUI supports optimal balanced line breaking，适用于中英文混排、标题换行与字幕排版。",
            "あいうえお。かきくけこ、さしすせそ！たちつてと？なにぬねの）はひふへほ」",
            "  alpha   beta  gamma   delta   epsilon  zeta   eta  ",
            "hi supercalifragilisticexpialidocious ok antidisestablishmentarianism end",
        ];
        let widths = [24, 48, 72, 100, 140, 200, 280, 420];
        for s in samples {
            let sh = text.shaped(s, style.weight);
            let px = ParaPrefix::new(&sh.clusters, style.size);
            for &width in &widths {
                let limit = f64::from(width);
                let tbl = collect_para_breaks(&sh.clusters, s, &px, limit);
                let (fast_breaks, fast_total) = solve_balanced_dp(&tbl.s, &tbl.e, limit);
                assert!(fast_total.is_finite(), "non-finite DP cost on {s:?} at width {width}");
                let (fast_lines, fast_ragged) = eval_partition(&fast_breaks, &tbl.s, &tbl.e, limit);
                let (_, oracle_lines, oracle_ragged) = solve_balanced_oracle(&tbl.s, &tbl.e, limit);
                assert_eq!(
                    fast_lines, oracle_lines,
                    "line count mismatch on {s:?} at width {width}: fast={fast_lines}, oracle={oracle_lines}"
                );
                let tol = 1e-6 * oracle_ragged.abs().max(1.0);
                assert!(
                    (fast_ragged - oracle_ragged).abs() <= tol,
                    "cost mismatch on {s:?} at width {width}: fast={fast_ragged}, oracle={oracle_ragged}"
                );
            }
        }

        // Stress synthetic sequences with zero-width plateaus, forced single-segment overflows,
        // and pseudo-random variable widths + space gaps.
        let mut seed = 0x5EED_CAFE_u64;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };
        for &(m, limit) in &[(40usize, 35.0), (80, 50.0), (120, 100.0)] {
            let mut s_arr = Vec::with_capacity(m + 1);
            let mut e_arr = Vec::with_capacity(m + 1);
            s_arr.push(0.0);
            e_arr.push(0.0);
            let mut cur = 0.0f64;
            for k in 0..m {
                let r = next_u32() % 20;
                let word = match r {
                    0 => 0.0,
                    1 => limit * 1.35,
                    _ => f64::from(r) * 2.5 + 1.0,
                };
                let space = if k + 1 < m { f64::from(next_u32() % 4) } else { 0.0 };
                e_arr.push(cur + word);
                cur += word + space;
                s_arr.push(cur);
            }
            let (fast_breaks, fast_total) = solve_balanced_dp(&s_arr, &e_arr, limit);
            assert!(fast_total.is_finite());
            let (fast_lines, fast_ragged) = eval_partition(&fast_breaks, &s_arr, &e_arr, limit);
            let (_, oracle_lines, oracle_ragged) = solve_balanced_oracle(&s_arr, &e_arr, limit);
            assert_eq!(fast_lines, oracle_lines, "synthetic m={m} limit={limit}");
            let tol = 1e-6 * oracle_ragged.abs().max(1.0);
            assert!(
                (fast_ragged - oracle_ragged).abs() <= tol,
                "synthetic m={m} limit={limit}: fast={fast_ragged}, oracle={oracle_ragged}"
            );
        }
    }

    #[test]
    fn balances_the_quick_brown_fox_without_orphan() {
        let mut text = Text::new();
        let style = TextStyle { size: 16.0, line: 22.0, weight: 400 };
        let s = "The quick brown fox jumps over";
        let w5 = text.measure("The quick brown fox jumps", &style, 0, 0).ink_w;
        let w6 = text.measure(s, &style, 0, 0).ink_w;
        let width = w5 + 1;
        assert!(width < w6, "expected width {width} to wrap 6 words (full width {w6})");

        let sh = text.shaped(s, style.weight);
        let greedy = break_lines_greedy(&sh.clusters, s, style.size, width as f32);
        let balanced = break_lines_balanced(&sh.clusters, s, style.size, width);

        assert_eq!(line_texts(&sh.clusters, s, &greedy), vec!["The quick brown fox jumps", "over"]);
        assert_eq!(line_texts(&sh.clusters, s, &balanced), vec!["The quick brown", "fox jumps over"]);
        assert_eq!(balanced.len(), greedy.len());

        let limit = f64::from(width);
        let ragged = |ls: &[(usize, usize, f32, bool)]| -> f64 {
            ls.iter().map(|&(_, _, w, _)| (limit - f64::from(w)).powi(2)).sum()
        };
        assert!(
            ragged(&balanced) < ragged(&greedy),
            "balanced raggedness {} should be strictly lower than greedy {}",
            ragged(&balanced),
            ragged(&greedy)
        );

        let m_bal = text.measure_balanced(s, &style, width, 0);
        let p_bal = text.layout_balanced(s, &style, width, 0, Align::Start);
        assert_eq!(m_bal.lines, 2);
        assert_eq!(p_bal.lines, 2);
        assert!(!p_bal.truncated);
        assert_eq!(m_bal.ink_w, p_bal.ink_w);
        assert_eq!(m_bal.h, p_bal.h);
        assert!(p_bal.ink_w < w5, "balanced max line width {} should be narrower than 5-word line {}", p_bal.ink_w, w5);
    }

    #[test]
    fn handles_degenerate_and_kinsoku_inputs() {
        let mut text = Text::new();
        let style = TextStyle { size: 16.0, line: 22.0, weight: 400 };

        // Empty string at positive, zero, and negative widths.
        for width in [100, 0, -20] {
            let m = text.measure_balanced("", &style, width, 0);
            let p = text.layout_balanced("", &style, width, 0, Align::Start);
            assert_eq!((m.lines, m.ink_w), (1, 0));
            assert_eq!((p.lines, p.ink_w, p.truncated), (1, 0, false));
            assert!(p.glyphs.is_empty());
        }

        // Whitespace-only at wide, narrow, and unbounded widths.
        for width in [200, 1, 0] {
            let m = text.measure_balanced("     ", &style, width, 0);
            let p = text.layout_balanced("     ", &style, width, 0, Align::Center);
            assert_eq!(m.lines, 1);
            assert_eq!(p.lines, 1);
            assert!(!p.truncated);
            assert_eq!(m.ink_w, p.ink_w);
        }

        // Non-positive widths (unbounded): single line matching greedy.
        let phrase = "The quick brown fox jumps over";
        let greedy_unbounded = text.measure(phrase, &style, 0, 0);
        for width in [0, -100] {
            let m = text.measure_balanced(phrase, &style, width, 0);
            let p = text.layout_balanced(phrase, &style, width, 0, Align::End);
            assert_eq!(m, greedy_unbounded);
            assert_eq!((p.lines, p.ink_w, p.truncated), (1, greedy_unbounded.ink_w, false));
        }

        // Single word wider than width wraps cleanly; single glyph wider than width never panics.
        let long = "supercalifragilisticexpialidocious";
        let p_long = text.layout_balanced(long, &style, 60, 0, Align::Start);
        assert!(p_long.lines >= 3 && !p_long.truncated);
        assert!(p_long.ink_w <= 61, "forced word wrap exceeded width: {}", p_long.ink_w);

        let p_tiny = text.layout_balanced("WWWW", &style, 1, 0, Align::Start);
        assert_eq!(p_tiny.lines, 4);

        // Hard newlines (including empty lines and trailing newline) match greedy line structure.
        let multi = "The quick brown fox jumps over\nSecond\n\nEnd";
        let w5 = text.measure("The quick brown fox jumps", &style, 0, 0).ink_w + 1;
        let sh_multi = text.shaped(multi, style.weight);
        let lines_multi = break_lines_balanced(&sh_multi.clusters, multi, style.size, w5);
        assert_eq!(
            line_texts(&sh_multi.clusters, multi, &lines_multi),
            vec!["The quick brown", "fox jumps over", "Second", "", "End"]
        );
        assert_eq!(text.measure_balanced("\n", &style, 100, 0).lines, 2);
        assert_eq!(text.measure_balanced("a\n", &style, 100, 0).lines, 2);

        // CJK closing punctuation (`no_break_before`) must never start a wrapped line.
        let cjk = "あいうえおかきくけこ。さしすせそ、たちつてと！なにぬねの）はひふへほ」";
        let char_w = text.measure("あ", &style, 0, 0).ink_w.max(1);
        let full_cjk = text.measure(cjk, &style, 0, 0).ink_w;
        let sh_cjk = text.shaped(cjk, style.weight);
        let mut w = (char_w * 3).max(16);
        while w < full_cjk {
            let lines = break_lines_balanced(&sh_cjk.clusters, cjk, style.size, w);
            let texts = line_texts(&sh_cjk.clusters, cjk, &lines);
            for line in &texts {
                if let Some(ch) = line.chars().next() {
                    assert!(!no_break_before(ch), "line started with forbidden char {ch:?} at width {w}: {texts:?}");
                }
            }
            w += char_w;
        }

        // Forced break inside an overlong word must keep trailing closing punctuation attached.
        let long_punct = "supercalifragilistic.";
        let sh_lp = text.shaped(long_punct, style.weight);
        let two_w = text.measure("c.", &style, 0, 0).ink_w.max(1);
        for w in [two_w + 10, two_w + 30, two_w + 50] {
            let lines = break_lines_balanced(&sh_lp.clusters, long_punct, style.size, w);
            for line in line_texts(&sh_lp.clusters, long_punct, &lines) {
                if let Some(ch) = line.chars().next() {
                    assert!(!no_break_before(ch), "forced wrap started line with {ch:?} at width {w}");
                }
            }
        }

        // `max_lines` truncation and ellipsis parity.
        let long_sent = "The quick brown fox jumps over the lazy dog";
        let w3 = text.measure("The quick brown", &style, 0, 0).ink_w;
        assert!(text.measure_balanced(long_sent, &style, w3, 0).lines >= 3);
        let m_cap = text.measure_balanced(long_sent, &style, w3, 2);
        let p_cap = text.layout_balanced(long_sent, &style, w3, 2, Align::Start);
        assert_eq!((m_cap.lines, p_cap.lines, p_cap.truncated), (2, 2, true));
        assert_eq!((m_cap.ink_w, m_cap.h), (p_cap.ink_w, p_cap.h));
        assert!(p_cap.ink_w <= w3 + 1);
    }
}
