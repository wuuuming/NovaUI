//! Fonts: a face and its metrics, families (bundled, scanned, the system's fallbacks), files
//! mapped once, and the face picked for a cluster.

use super::*;

/// One instance of a font: rasterised through `font` (ab_glyph), shaped through `shaper`
/// (harfrust), both over the same mapped file at the same weight.
pub(super) struct Face {
    pub(super) font: FontRef<'static>,
    pub(super) shaper: harfrust::Font,
    /// For variable faces: the weight this instance is set to.
    pub(super) weight: u16,
    /// Unscaled ascent and descent and units per em, read once: in a variable face ttf_parser
    /// recomputes them from the variation tables on every call.
    pub(super) ascent: f32,
    pub(super) descent: f32,
    pub(super) upem: f32,
}

impl Face {
    /// Face `index` of the file `data`; at `weight` when it is variable (`Some`), else as it is.
    fn new(data: &'static [u8], index: u32, variable: Option<u16>, weight: u16) -> Option<Face> {
        let mut font = FontRef::try_from_slice_and_index(data, index).ok()?;
        let mut shaper = harfrust::Font::new(data, index)?;
        if let Some(w) = variable {
            font.set_variation(b"wght", w as f32);
            shaper = shaper.instance_builder().variations([("wght", w as f32)]).build();
        }
        let (ascent, descent) = (font.ascent_unscaled(), font.descent_unscaled());
        let upem = font.units_per_em().unwrap_or(1000.0);
        Some(Face { font, shaper, weight, ascent, descent, upem })
    }

    /// `em(font, size)` from the kept metrics.
    pub(super) fn em(&self, size: f32) -> PxScale {
        PxScale::from(size * (self.ascent - self.descent) / self.upem)
    }

    /// Scaled (ascent, descent) at em size `size`.
    pub(super) fn ascent_descent(&self, size: f32) -> (f32, f32) {
        let v = self.em(size).y / (self.ascent - self.descent);
        (v * self.ascent, v * self.descent)
    }
}

/// A font's measures at one size (px, or dips where `Ui::font_metrics` gives them): `ascent`
/// above the baseline, `descent` below it (negative), the capitals' height (`H`'s ink) and the
/// lowercase's (`x`'s).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub cap_height: f32,
    pub x_height: f32,
}

impl FontMetrics {
    /// How far below the middle of a line box the middle of the capitals stands, the text set in
    /// it as a line is (centred by ascent and descent): where a symbol beside the text centres.
    /// The capitals' middle is Apple's rule for SF Symbols; for Chinese it is within 2% of an em
    /// of the ideographs' middle, so a symbol stands level with either.
    pub fn cap_middle(&self) -> f32 {
        (self.ascent + self.descent) / 2.0 - self.cap_height / 2.0
    }
}

/// A family: faces by weight (nearest is used).
pub(super) struct Family {
    pub(super) faces: Vec<Face>,
}

impl Family {
    pub(super) fn face(&self, weight: u16) -> usize {
        let mut best = 0;
        for (i, f) in self.faces.iter().enumerate() {
            if f.weight.abs_diff(weight) < self.faces[best].weight.abs_diff(weight) {
                best = i;
            }
        }
        best
    }
}

/// A sweep's soft edge, as a share of the sung glyph's width.
pub(crate) const SWEEP_SOFT: f32 = 0.6;

/// Raster sizes per pixel, and pen positions per pixel, glyphs are kept at.
pub(super) const SIZE_STEPS: f32 = 4.0;
pub(super) const PHASES: f32 = 4.0;

/// Unbiased linear analytical coverage in `[0, 1]` stored directly in the A8 atlas.
/// Keeping the atlas linear preserves exact subpixel coverage for both light-on-dark and
/// dark-on-light compositing (polarity-aware stem contrast is applied in the renderers)
/// and ensures accurate anti-aliased distance transforms for halos.
pub(super) fn coverage(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(0.0, 1.0)
    }
}

/// The glyph's outline with its bounds taken from its curves. A variable font's glyph keeps the
/// default instance's bounding box while its curves move with the weight: at 700 an edge of
/// Noto Sans' `y` lies a fraction left of that box, the rasterizer drops what falls outside, and
/// every row then accumulates a constant -13 % coverage: a grey box round the glyph, its ink dim.
pub(super) fn outline_bounds(o: &ab_glyph::Outline) -> Option<ab_glyph::Rect> {
    use ab_glyph::OutlineCurve::*;
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for c in &o.curves {
        let pts = match c {
            Line(a, b) => [*a, *b, *b, *b],
            Quad(a, b, c) => [*a, *b, *c, *c],
            Cubic(a, b, c, d) => [*a, *b, *c, *d],
        };
        for p in pts {
            (x0, x1, y0, y1) = (x0.min(p.x), x1.max(p.x), y0.min(p.y), y1.max(p.y));
        }
    }
    (x0 < x1 && y0 < y1).then(|| ab_glyph::Rect {
        // Outline bounds are unscaled, y up: min is (left, top), max is (right, bottom).
        min: ab_glyph::point(x0, y1),
        max: ab_glyph::point(x1, y0),
    })
}

pub(super) fn outline_exact(font: &FontRef<'static>, glyph: ab_glyph::Glyph) -> Option<ab_glyph::OutlinedGlyph> {
    let mut o = font.outline(glyph.id)?;
    if let Some(bounds) = outline_bounds(&o) {
        o.bounds = bounds;
    }
    let sf = font.as_scaled(glyph.scale).scale_factor();
    Some(ab_glyph::OutlinedGlyph::new(glyph, o, sf))
}

/// ab_glyph's `PxScale` is the font's ascent-to-descent height; CSS/WinUI sizes are em sizes.
/// `Face::em` is the one the text uses (from its kept metrics); this one reads them from a bare
/// font, for the tests.
#[cfg(test)]
pub(super) fn em(f: &FontRef<'static>, size: f32) -> PxScale {
    PxScale::from(size * f.height_unscaled() / f.units_per_em().unwrap_or(1000.0))
}

/// A read-only view of a whole file, mapped for the life of the process. Font files are large
/// (Microsoft YaHei is 20 MB) and only a few glyphs of them are ever read: mapped pages are
/// file-backed and shared, load on first touch, and are not the process's private memory.
#[cfg(windows)]
fn map_file(path: &str) -> Option<&'static [u8]> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use windows::core::HSTRING;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::*;
    use windows::Win32::System::Memory::*;
    static MAPS: Mutex<Option<HashMap<String, (usize, usize)>>> = Mutex::new(None);
    let mut maps = MAPS.lock().ok()?;
    let maps = maps.get_or_insert_with(HashMap::new);
    if let Some(&(p, n)) = maps.get(path) {
        // SAFETY: a view mapped below, `n` bytes, never unmapped.
        return Some(unsafe { std::slice::from_raw_parts(p as *const u8, n) });
    }
    // SAFETY: the path is a live HSTRING for the call; the handles are closed once each; the view
    // covers the whole file at the size read from the same handle, which (FILE_SHARE_READ only)
    // no writer holds while it is open, and Windows refuses to shrink a file with a mapped view,
    // so all `len` bytes stay readable for the life of the process (the view is never unmapped).
    unsafe {
        let f = CreateFileW(
            &HSTRING::from(path),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .ok()?;
        let mut size = 0i64;
        let sized = GetFileSizeEx(f, &mut size).is_ok();
        let len = size as usize;
        if !sized || len == 0 {
            let _ = CloseHandle(f);
            return None;
        }
        let m = CreateFileMappingW(f, None, PAGE_READONLY, 0, 0, None);
        let _ = CloseHandle(f);
        let m = m.ok()?;
        let v = MapViewOfFile(m, FILE_MAP_READ, 0, 0, 0);
        let _ = CloseHandle(m);
        if v.Value.is_null() {
            return None;
        }
        maps.insert(path.to_string(), (v.Value as usize, len));
        Some(std::slice::from_raw_parts(v.Value as *const u8, len))
    }
}

#[cfg(unix)]
fn map_file(path: &str) -> Option<&'static [u8]> {
    use std::collections::HashMap;
    use std::os::unix::io::AsRawFd;
    use std::sync::Mutex;
    static MAPS: Mutex<Option<HashMap<String, (usize, usize)>>> = Mutex::new(None);
    let mut maps = MAPS.lock().ok()?;
    let maps = maps.get_or_insert_with(HashMap::new);
    if let Some(&(p, n)) = maps.get(path) {
        // SAFETY: a mapping made below, `n` bytes, never unmapped.
        return Some(unsafe { std::slice::from_raw_parts(p as *const u8, n) });
    }
    let f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len() as usize;
    if len == 0 {
        return None;
    }
    // The mapping outlives the descriptor; pages stay file-backed and shared.
    // SAFETY: a fresh read-only private mapping of `len` bytes of an open descriptor; the kernel
    // chooses the address.
    let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, f.as_raw_fd(), 0) };
    if p == libc::MAP_FAILED {
        return None;
    }
    maps.insert(path.to_string(), (p as usize, len));
    // SAFETY: the mapping just made, `len` bytes, never unmapped. Linux cannot stop another
    // process truncating the file (a read past the new end would fault); like every font stack
    // that maps its files, this relies on font files not being rewritten in place.
    Some(unsafe { std::slice::from_raw_parts(p as *const u8, len) })
}

fn load(path: &str, index: u32, variable: Option<u16>, weight: u16) -> Option<Face> {
    Face::new(map_file(path)?, index, variable, weight)
}

/// The instances a variable family is kept at: every 50 from 400 to 700, so a weight that moves
/// with the window (a heading lighter as it grows) has a face of its own; a text asks for one of
/// these, the nearest is used otherwise.
pub const WEIGHTS: [u16; 7] = [400, 450, 500, 550, 600, 650, 700];

pub(super) fn load_variable(path: &str, weights: &[u16]) -> Vec<Face> {
    weights.iter().filter_map(|&w| load(path, 0, Some(w), w)).collect()
}

/// A rasterized vector shape: its tile and the ink box within it.
pub(super) type ShapeTile = (Slot, [f32; 4]);

pub(super) fn pick_cluster(
    families: &mut Vec<Family>,
    picks: &mut HashMap<(char, u16), Pick>,
    system_chain: &mut bool,
    g: &str,
    c: char,
    weight: u16,
) -> Pick {
    let single = c.len_utf8() == g.len();
    if single {
        if let Some(&hit) = picks.get(&(c, weight)) {
            return hit;
        }
    }
    let has = |fam: &Family, c: char| fam.faces[fam.face(weight)].font.glyph_id(c).0 != 0;
    let all = |fam: &Family| g.chars().all(|c| shape::ignorable(c) || has(fam, c));
    let mut found = families.iter().position(all);
    if found.is_none() {
        if !*system_chain {
            // Preserve the system fallback order, but don't pay for it until the bundle misses.
            *system_chain = true;
            let start = families.len();
            families.extend(MORE.iter().map(|n| scanned_family(n)).filter(|f| !f.faces.is_empty()));
            found = families[start..].iter().position(all).map(|i| start + i);
        }
        if found.is_none() && families.len() <= u8::MAX as usize {
            let mask = crate::font_scan::range_mask(c);
            let mut candidates: Vec<_> = crate::font_scan::scanned()
                .iter()
                .filter(|f| mask == 0 || f.ranges == 0 || f.ranges & mask != 0)
                .collect();
            candidates
                .sort_by_key(|f| (!f.normal_width, f.italic, if f.variable { 0 } else { f.weight.abs_diff(weight) }));
            for f in candidates {
                let path = f.path.to_string_lossy();
                let Some(bytes) = map_file(&path) else { continue };
                let Ok(font) = FontRef::try_from_slice_and_index(bytes, f.index) else { continue };
                if !g.chars().all(|c| shape::ignorable(c) || font.glyph_id(c).0 != 0) {
                    continue;
                }
                let faces = if f.variable {
                    WEIGHTS.iter().filter_map(|&w| Face::new(bytes, f.index, Some(w), w)).collect()
                } else {
                    Face::new(bytes, f.index, None, f.weight).into_iter().collect()
                };
                let fam = Family { faces };
                if fam.faces.is_empty() {
                    continue;
                }
                found = Some(families.len());
                families.push(fam);
                break;
            }
        }
    }
    let hit = found
        .or_else(|| families.iter().position(|f| has(f, c)))
        .map_or_else(|| primary_pick(families, weight), |i| (i as u8, families[i].face(weight) as u8));
    if single {
        if picks.len() >= PICK_CAP {
            picks.clear();
        }
        picks.insert((c, weight), hit);
    }
    hit
}

pub(super) fn load_bundled(dir: &std::path::Path) -> Vec<Family> {
    let mut families = Vec::new();
    for name in ["NotoSans-VF.ttf", "NotoSansSC-VF.ttf", "NotoSansJP-VF.ttf", "NotoSansKR-VF.ttf"] {
        let faces = load_variable(&dir.join(name).to_string_lossy(), &WEIGHTS);
        if faces.is_empty() {
            return Vec::new();
        }
        families.push(Family { faces });
    }
    for name in BUNDLED_SCRIPTS {
        let faces = load_variable(&dir.join(name).to_string_lossy(), &WEIGHTS);
        if !faces.is_empty() {
            families.push(Family { faces });
        }
    }
    families
}

/// The bundle's fonts for scripts the first four lack, each used when it is there.
pub(super) const BUNDLED_SCRIPTS: [&str; 4] =
    ["NotoSansArabic-VF.ttf", "NotoSansHebrew-VF.ttf", "NotoSansDevanagari-VF.ttf", "NotoSansThai-VF.ttf"];

/// An installed family's upright faces of normal width: a variable one at `WEIGHTS`, static ones
/// at their weights (the first file of a weight).
pub(super) fn scanned_family(name: &str) -> Family {
    let mut faces: Vec<Face> = Vec::new();
    for f in crate::font_scan::scanned().iter().filter(|f| f.family == name && !f.italic && f.normal_width) {
        let path = f.path.to_string_lossy();
        if f.variable {
            for w in WEIGHTS {
                if faces.iter().any(|x| x.weight == w) {
                    continue;
                }
                faces.extend(load(&path, f.index, Some(w), w));
            }
        } else if !faces.iter().any(|x| x.weight == f.weight) {
            faces.extend(load(&path, f.index, None, f.weight));
        }
    }
    faces.sort_by_key(|f| f.weight);
    Family { faces }
}

/// The system's fonts the chain is made of, by role, each a list of family names in order of
/// preference (Windows' and the common Linux distributions' names together: a family that is not
/// installed is skipped). Found by name through `font_scan`, not by file path, so any system that
/// has the family has it wherever its files are (NixOS, Flatpak, a user's own folder).
const LATIN: &[&str] = &["Segoe UI Variable", "Segoe UI", "Noto Sans", "DejaVu Sans", "Liberation Sans"];
/// Simplified Chinese first (the app's second language), then the CJK families of distributions.
const CJK: &[&str] = &[
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "Noto Sans CJK SC",
    "Noto Sans SC",
    "Source Han Sans SC",
    "WenQuanYi Zen Hei",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
];
/// After the first two: every one installed, for the scripts and symbols those lack (Segoe UI
/// for Arabic and Hebrew where the first is Segoe UI Variable, which has neither; Nirmala UI for
/// the Indic scripts; Leelawadee UI for Thai; Noto's per-script families on Linux).
const MORE: &[&str] = &[
    "Yu Gothic",
    "Malgun Gothic",
    "Segoe UI",
    "Segoe UI Symbol",
    "Nirmala UI",
    "Leelawadee UI",
    "Segoe UI Emoji",
    "Noto Sans Arabic",
    "Noto Sans Hebrew",
    "Noto Sans Devanagari",
    "Noto Sans Thai",
    "Noto Sans Symbols",
    "Noto Sans Symbols 2",
    "DejaVu Sans",
];

/// The chain: the bundled Noto when it is there, else the system's Latin and CJK families; then
/// the system's others for what those lack. Empty when no font at all loads.
pub(super) fn families() -> (Vec<Family>, bool) {
    let first =
        |names: &[&'static str]| names.iter().map(|&n| (n, scanned_family(n))).find(|(_, f)| !f.faces.is_empty());
    let mut chain = bundled_families();
    if !chain.is_empty() {
        return (chain, false);
    }
    let mut used = Vec::new();
    for (name, f) in first(LATIN).into_iter().chain(first(CJK)) {
        used.push(name);
        chain.push(f);
    }
    for &n in MORE.iter().filter(|n| !used.contains(n)) {
        let f = scanned_family(n);
        if !f.faces.is_empty() {
            chain.push(f);
        }
    }
    (chain, true)
}

/// Whether any font loads (`platform::run` reports none as an error before a `Tree` exists).
pub(crate) fn check_fonts() -> Result<(), crate::Error> {
    if families().0.is_empty() {
        return Err(crate::Error::Platform(
            "no usable font: install one (or put the bundle in fonts/ beside the program, or set NOVAUI_FONTS)".into(),
        ));
    }
    Ok(())
}
