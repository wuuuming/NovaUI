//! Properties applied: a `Val` resolved against the sheet's tokens (colours, numbers, lengths,
//! type, shadows) and written to an element (`apply`).

use super::*;

/// A value as a component instance has it: each `$param` it reads replaced by its argument.
fn reads_env(v: &Val, env: &HashMap<String, Val>) -> bool {
    fn ex(e: &Ex, env: &HashMap<String, Val>) -> bool {
        match e {
            Ex::Bind(n) => env.contains_key(n),
            Ex::Lit(v) => reads_env(v, env),
            e => e.children().any(|c| ex(c, env)),
        }
    }
    match v {
        Val::Bind(n) => env.contains_key(n),
        Val::List(l) => l.iter().any(|x| reads_env(x, env)),
        Val::Expr(Expr(e)) => ex(e, env),
        _ => false,
    }
}

pub(super) fn subst<'a>(v: &'a Val, env: &HashMap<String, Val>) -> std::borrow::Cow<'a, Val> {
    if env.is_empty() || !reads_env(v, env) {
        return std::borrow::Cow::Borrowed(v);
    }
    std::borrow::Cow::Owned(rebind(v, &|n| env.get(n).cloned()))
}

/// A text field's own properties: set up with the field (`inst_at`), not applied one by one.
pub(super) const FIELD_PROPS: [&str; 3] = ["hint", "select-on-focus", "on-edit"];

/// A text field's hint as shown: written out, or a key's text in the locale.
pub(super) fn hint_text(ui: &Ui, v: &Val) -> Option<String> {
    match v {
        Val::Str(s) => Some(s.clone()),
        Val::Key(k) => Some(ui.t(k, &[])),
        _ => None,
    }
}

pub(super) fn kind_defaults(kind: &str) -> Option<(Layout, Visual, Content)> {
    let l = Layout::default();
    let v = Visual::default();
    Some(match kind {
        "Column" | "Box" => (l, v, Content::None),
        "Row" => {
            (Layout { direction: FlexDirection::Row, align_items: Some(AlignItems::Center), ..l }, v, Content::None)
        }
        "Stack" => (l, v, Content::None),
        "Spacer" => (Layout { grow: 1.0, ..l }, v, Content::None),
        "Text" => (Layout { shrink: 1.0, min_width: Len::Px(0.0), ..l }, v, Content::Text(TextContent::default())),
        "Icon" => (l, v, Content::Icon(IconContent { icon: Icon::ALL[0], size: 16.0, cut: None, named: false })),
        // `Path { view: 24; d: "…"; icon-size: 18; }`: a vector mark (vector.rs).
        "Path" => (
            l,
            v,
            Content::Path(crate::style::PathContent {
                shape: crate::vector::Shape::empty(),
                size: 16.0,
                d: None,
                view: 24.0,
            }),
        ),
        "Image" => (l, v, Content::None),
        "Custom" => (l, v, Content::None),
        "Button" => (
            Layout {
                direction: FlexDirection::Row,
                align_items: Some(AlignItems::Center),
                justify: Some(JustifyContent::Center),
                ..l
            },
            Visual { cursor: Cursor::Hand, hit: true, ..v },
            Content::None,
        ),
        "Edit" => {
            (Layout { direction: FlexDirection::Row, align_items: Some(AlignItems::Center), ..l }, v, Content::None)
        }
        _ => return None,
    })
}

pub(super) fn token<'a>(sheet: &'a Sheet, name: &str) -> Option<&'a Val> {
    sheet.tokens.get(name)
}

/// What a name stands for as a `T`: the sheet's token of that name, resolved again by
/// `again`; else the theme's token, read by `from_theme`.
fn named<T>(
    sheet: &Sheet,
    s: &str,
    again: fn(&Sheet, &Val) -> Option<T>,
    from_theme: impl FnOnce(Tok) -> Option<T>,
) -> Option<T> {
    match token(sheet, s) {
        Some(t) => again(sheet, &t.clone()),
        None => from_theme(builtin(s)?),
    }
}

pub fn resolve_color(sheet: &Sheet, v: &Val) -> Option<Color> {
    match v {
        Val::Color(c) => Some(*c),
        Val::Ident(s) if s == "none" => Some(TRANSPARENT),
        Val::Ident(s) => named(sheet, s, resolve_color, |t| match t {
            Tok::Color(c) => Some(c),
            _ => None,
        }),
        // `color alpha`: a colour at a share of its alpha.
        Val::List(l) if l.len() == 2 => {
            let c = resolve_color(sheet, &l[0])?;
            let k = resolve_num(sheet, &l[1])?;
            Some(with_alpha(c, k))
        }
        _ => None,
    }
}

pub fn resolve_num(sheet: &Sheet, v: &Val) -> Option<f32> {
    match v {
        Val::Num(n) => Some(*n),
        Val::Ident(s) => named(sheet, s, resolve_num, |t| match t {
            Tok::Num(n) => Some(n),
            _ => None,
        }),
        _ => None,
    }
}

fn resolve_len(sheet: &Sheet, v: &Val) -> Option<Len> {
    match v {
        Val::Pct(p) => Some(Len::Pct(*p)),
        Val::Ident(s) if s == "auto" => Some(Len::Auto),
        o => resolve_num(sheet, o).map(Len::Px),
    }
}

fn resolve_type(sheet: &Sheet, v: &Val) -> Option<(f32, f32, u16)> {
    match v {
        Val::Ident(s) => named(sheet, s, resolve_type, |t| match t {
            Tok::Type(a, b, c) => Some((a, b, c)),
            _ => None,
        }),
        Val::List(l) if l.len() == 3 => {
            Some((resolve_num(sheet, &l[0])?, resolve_num(sheet, &l[1])?, resolve_num(sheet, &l[2])? as u16))
        }
        _ => None,
    }
}

fn resolve_shadow(sheet: &Sheet, v: &Val) -> Option<Option<Shadow>> {
    match v {
        Val::Ident(s) if s == "none" => Some(None),
        Val::Ident(s) => named(sheet, s, resolve_shadow, |t| match t {
            Tok::Shadow(sigma, dy, color) => Some(Some(Shadow { sigma, dy, color })),
            _ => None,
        }),
        Val::List(l) if l.len() == 3 => Some(Some(Shadow {
            sigma: resolve_num(sheet, &l[0])?,
            dy: resolve_num(sheet, &l[1])?,
            color: resolve_color(sheet, &l[2])?,
        })),
        _ => None,
    }
}

fn truthy(v: &Val) -> Option<bool> {
    match v {
        Val::Bool(b) => Some(*b),
        Val::Num(n) => Some(*n != 0.0),
        Val::Str(s) => Some(!s.is_empty()),
        _ => None,
    }
}

fn sides(sheet: &Sheet, v: &Val) -> Option<[f32; 4]> {
    let l: Vec<f32> = match v {
        Val::List(l) => l.iter().map(|x| resolve_num(sheet, x)).collect::<Option<_>>()?,
        o => vec![resolve_num(sheet, o)?],
    };
    Some(match l.len() {
        1 => [l[0]; 4],
        2 => [l[0], l[1], l[0], l[1]],
        4 => [l[0], l[1], l[2], l[3]],
        _ => return None,
    })
}

/// The side (`style::side`) a property names after `prefix`: `padding-left`, `margin-top`, `left`.
fn side_named(k: &str, prefix: &str) -> Option<usize> {
    use crate::style::side;
    Some(match k.strip_prefix(prefix)? {
        "top" => side::TOP,
        "right" => side::RIGHT,
        "bottom" => side::BOTTOM,
        "left" => side::LEFT,
        _ => return None,
    })
}

/// A Path element's content changed by `f`, its outline parsed again; false when it does not parse.
fn path_mut(t: &mut crate::element::Tree, id: Id, f: impl FnOnce(&mut crate::style::PathContent)) -> bool {
    let Content::Path(mut p) = t.el(id).content().clone() else { return false };
    f(&mut p);
    let ok = match p.d.as_deref() {
        Some(d) => match crate::vector::parse(d, p.view) {
            Ok(shape) => {
                p.shape = shape;
                true
            }
            Err(_) => {
                p.shape = crate::vector::Shape::empty();
                false
            }
        },
        None => true,
    };
    t.set_content(id, Content::Path(p));
    ok
}

fn text_mut(ui: &mut Ui, id: Id, f: impl FnOnce(&mut TextContent)) -> bool {
    // A text field holds no text: its text's style is its text element's (the hint's too).
    if ui.io.edits.contains_key(&id) {
        ui.set_edit_style(id, f);
        return true;
    }
    let mut t = match &ui.tree.el(id).content() {
        Content::Text(t) => t.clone(),
        _ => TextContent::default(),
    };
    f(&mut t);
    ui.tree.set_content(id, Content::Text(t));
    true
}

/// Batches layout and visual writes during element instantiation so `to_taffy()` and
/// `set_visual()` run at most once per instantiated node.
pub(super) struct PropBatch {
    pub(super) layout: Layout,
    pub(super) visual: Visual,
    pub(super) layout_dirty: bool,
    pub(super) visual_dirty: bool,
}

impl PropBatch {
    pub(super) fn new(layout: Layout, visual: Visual) -> Self {
        PropBatch { layout, visual, layout_dirty: false, visual_dirty: false }
    }
}

/// Applies one property to an element. Returns false for an unknown property or a bad value.
#[cfg_attr(any(debug_assertions, test), track_caller)]
pub fn apply(ui: &mut Ui, sheet: &Sheet, id: Id, k: &str, v: &Val) -> bool {
    apply_batched(ui, sheet, id, k, v, None)
}

#[cfg_attr(any(debug_assertions, test), track_caller)]
pub(super) fn apply_batched(
    ui: &mut Ui,
    sheet: &Sheet,
    id: Id,
    k: &str,
    v: &Val,
    mut batch: Option<&mut PropBatch>,
) -> bool {
    let t = &mut ui.tree;
    macro_rules! lay {
        ($f:ident, $val:expr) => {{
            let Some(x) = $val else { return false };
            if let Some(b) = batch.as_deref_mut() {
                b.layout.$f = x;
                b.layout_dirty = true;
            } else {
                t.set_layout(id, |l| l.$f = x);
            }
            true
        }};
    }
    macro_rules! lay_with {
        ($f:expr) => {{
            if let Some(b) = batch.as_deref_mut() {
                $f(&mut b.layout);
                b.layout_dirty = true;
            } else {
                t.set_layout(id, $f);
            }
        }};
    }
    macro_rules! vis {
        ($f:ident, $val:expr) => {{
            let Some(x) = $val else { return false };
            if let Some(b) = batch.as_deref_mut() {
                b.visual.$f = x;
                b.visual_dirty = true;
            } else {
                t.set_visual(id, |vv| vv.$f = x);
            }
            true
        }};
    }
    macro_rules! vis_with {
        ($f:expr) => {{
            if let Some(b) = batch.as_deref_mut() {
                $f(&mut b.visual);
                b.visual_dirty = true;
            } else {
                t.set_visual(id, $f);
            }
        }};
    }
    let color = |v: &Val| resolve_color(sheet, v);
    let num = |v: &Val| resolve_num(sheet, v);
    let len = |v: &Val| resolve_len(sheet, v);
    match k {
        "width" => lay!(width, len(v)),
        "height" => lay!(height, len(v)),
        // A text field's hint (a key's text is looked up again when the locale changes).
        "hint" if ui.io.edits.contains_key(&id) => {
            let Some(s) = hint_text(ui, v) else { return false };
            ui.set_edit_hint(id, &s);
            true
        }
        // One word, one concept (novaui-spec, "The .nui language"): `size` is a square box, on any element;
        // a text's size is `font-size`, an icon's or a path's `icon-size`.
        "size" => {
            let Some(x) = len(v) else { return false };
            lay_with!(|l: &mut Layout| {
                l.width = x;
                l.height = x;
            });
            true
        }
        "min-width" => lay!(min_width, len(v)),
        "min-height" => lay!(min_height, len(v)),
        "max-width" => lay!(max_width, len(v)),
        "max-height" => lay!(max_height, len(v)),
        "grow" => lay!(grow, num(v)),
        "shrink" => lay!(shrink, num(v)),
        "basis" => lay!(basis, len(v)),
        "gap" => lay!(gap, num(v)),
        "aspect" => lay!(aspect, num(v).map(Some)),
        "wrap-children" => lay!(wrap, truthy(v)),
        "padding" => lay!(padding, sides(sheet, v)),
        "padding-left" | "padding-right" | "padding-top" | "padding-bottom" => {
            let Some(x) = num(v) else { return false };
            let Some(i) = side_named(k, "padding-") else { return false };
            lay_with!(|l: &mut Layout| l.padding[i] = x);
            true
        }
        "margin" => {
            let Some(s) = sides(sheet, v) else { return false };
            lay_with!(|l: &mut Layout| l.margin = s.map(Len::Px));
            true
        }
        "margin-left" | "margin-right" | "margin-top" | "margin-bottom" => {
            let Some(x) = len(v) else { return false };
            let Some(i) = side_named(k, "margin-") else { return false };
            lay_with!(|l: &mut Layout| l.margin[i] = x);
            true
        }
        "left" | "right" | "top" | "bottom" => {
            let Some(x) = len(v) else { return false };
            let Some(i) = side_named(k, "") else { return false };
            lay_with!(|l: &mut Layout| {
                l.inset[i] = x;
                l.position = Position::Absolute;
            });
            true
        }
        "position" => {
            let p = match v {
                Val::Ident(s) if s == "absolute" => Position::Absolute,
                Val::Ident(s) if s == "relative" => Position::Relative,
                _ => return false,
            };
            lay_with!(|l: &mut Layout| l.position = p);
            true
        }
        "direction" => {
            let d = match v {
                Val::Ident(s) if s == "row" => FlexDirection::Row,
                Val::Ident(s) if s == "column" => FlexDirection::Column,
                _ => return false,
            };
            lay_with!(|l: &mut Layout| l.direction = d);
            true
        }
        "shown" => {
            let on = match v {
                Val::Ident(s) if s == "none" => false,
                Val::Ident(s) if s == "flex" => true,
                o => match truthy(o) {
                    Some(b) => b,
                    None => return false,
                },
            };
            lay_with!(|l: &mut Layout| l.display = if on { Display::Flex } else { Display::None });
            true
        }
        "align" | "align-self" => {
            let a = match v {
                Val::Ident(s) => match s.as_str() {
                    "start" => AlignItems::Start,
                    "center" => AlignItems::Center,
                    "end" => AlignItems::End,
                    "stretch" => AlignItems::Stretch,
                    "baseline" => AlignItems::Baseline,
                    _ => return false,
                },
                _ => return false,
            };
            if k == "align" {
                lay_with!(|l: &mut Layout| l.align_items = Some(a));
            } else {
                lay_with!(|l: &mut Layout| l.align_self = Some(a));
            }
            true
        }
        "justify" => {
            let j = match v {
                Val::Ident(s) => match s.as_str() {
                    "start" => JustifyContent::Start,
                    "center" => JustifyContent::Center,
                    "end" => JustifyContent::End,
                    "between" => JustifyContent::SpaceBetween,
                    "around" => JustifyContent::SpaceAround,
                    "evenly" => JustifyContent::SpaceEvenly,
                    _ => return false,
                },
                _ => return false,
            };
            lay_with!(|l: &mut Layout| l.justify = Some(j));
            true
        }
        "bg" => vis!(bg, color(v).map(|c| (c[3] > 0.0).then_some(c))),
        "bg-hover" => vis!(bg_hover, color(v).map(Some)),
        "bg-press" => vis!(bg_press, color(v).map(Some)),
        "bg-lit" => vis!(bg_lit, color(v).map(Some)),
        "bg-lit-press" => vis!(bg_lit_press, color(v).map(Some)),
        "bg-focus" => vis!(bg_focus, color(v).map(Some)),
        "border-focus" => vis!(border_focus, color(v).map(Some)),
        "underline" => vis!(underline, color(v).map(Some)),
        "underline-focus" => vis!(underline_focus, color(v).map(Some)),
        "border" => {
            let cur_border_color = match batch.as_deref() {
                Some(b) => b.visual.border_color,
                None => t.el(id).visual().border_color,
            };
            let (w, c) = match v {
                Val::List(l) if l.len() == 2 => (num(&l[0]), color(&l[1])),
                o => (num(o), Some(cur_border_color)),
            };
            let (Some(w), Some(c)) = (w, c) else { return false };
            vis_with!(|vv: &mut Visual| {
                vv.border = w;
                vv.border_color = c;
            });
            true
        }
        "border-color" => vis!(border_color, color(v)),
        "radius" => vis!(radius, num(v)),
        // Which corners `radius` rounds (the others square): all, top, bottom, left, right, none.
        "corners" => {
            use crate::render::primitive::corner;
            let round = match v {
                Val::Ident(s) => match s.as_str() {
                    "all" => Some(corner::ALL),
                    "top" => Some(corner::TOP),
                    "bottom" => Some(corner::BOTTOM),
                    "left" => Some(corner::LEFT),
                    "right" => Some(corner::RIGHT),
                    "none" => Some(0),
                    _ => None,
                },
                _ => None,
            };
            vis!(square, round.map(|r| corner::ALL & !r))
        }
        "shadow" => vis!(shadow, resolve_shadow(sheet, v)),
        "material" => {
            let m = match v {
                Val::Ident(s) if s == "none" => Some(None),
                Val::Ident(s) => match builtin(s) {
                    Some(Tok::Material(m)) => Some(Some(m)),
                    _ => None,
                },
                _ => None,
            };
            vis!(material, m)
        }
        "fg" => vis!(fg, color(v)),
        // The fg's alpha alone (an ink level computed from state, the colour kept).
        "fg-alpha" => {
            let Some(a) = num(v) else { return false };
            vis_with!(|vv: &mut Visual| vv.fg[3] = a);
            true
        }
        // A text's karaoke sweep: chars sung (negative: none), and the sung chars' colour.
        "sweep" => {
            let Some(n) = num(v) else { return false };
            vis_with!(|vv: &mut Visual| vv.sweep = (n >= 0.0).then_some(n));
            true
        }
        // A text's units (`word`, `char`, `none`), their timing (`[first char, from, to, …]`,
        // seconds) and the time now: what the `u-*` expressions are evaluated for, per unit.
        "units" => {
            let words = match v {
                Val::Ident(s) | Val::Str(s) if s == "word" => Some(true),
                Val::Ident(s) | Val::Str(s) if s == "char" => Some(false),
                Val::Ident(s) | Val::Str(s) if s == "none" => None,
                _ => return false,
            };
            t.set_unit_src(id, |u| u.words = words);
            true
        }
        "timing" => {
            let l: &[Val] = match v {
                Val::List(l) => l,
                o => std::slice::from_ref(o),
            };
            let n: Option<Vec<f32>> = l.iter().map(num).collect();
            let Some(n) = n else { return false };
            let spans: std::rc::Rc<[(u32, f32, f32)]> =
                n.chunks_exact(3).map(|s| (s[0].max(0.0) as u32, s[1], s[2])).collect();
            t.set_unit_src(id, |u| u.timing = spans);
            true
        }
        "time" => {
            let Some(n) = num(v) else { return false };
            t.set_unit_src(id, |u| u.time = n);
            true
        }
        "sweep-fg" => vis!(sweep_fg, color(v)),
        // A text turned about its centre (degrees clockwise, ±90), paint only.
        "text-rotate" => vis!(text_rotate, num(v).map(|a| if a.is_finite() { a.clamp(-90.0, 90.0) } else { 0.0 })),
        // Where it turns about: dips from the text's centre, each within ±4096.
        "text-origin" => {
            let ok = |v: Option<f32>| v.filter(|v| v.is_finite()).map(|v| v.clamp(-4096.0, 4096.0));
            let xy = match v {
                Val::List(l) if l.len() == 2 => ok(num(&l[0])).zip(ok(num(&l[1]))),
                o => ok(num(o)).map(|x| (x, 0.0)),
            };
            vis!(text_origin, xy.map(|(x, y)| [x, y]))
        }
        "sweep-alpha" => {
            let Some(a) = num(v) else { return false };
            vis_with!(|vv: &mut Visual| vv.sweep_fg[3] = a);
            true
        }
        // Moves the element as drawn (layout keeps its place): `translate: x, y` in dips.
        "translate" => {
            let (x, y) = match v {
                Val::List(l) if l.len() == 2 => (num(&l[0]), num(&l[1])),
                o => (Some(0.0), num(o)),
            };
            let (Some(x), Some(y)) = (x, y) else { return false };
            t.set_translate(id, x, y);
            true
        }
        "fg-hover" => vis!(fg_hover, color(v).map(Some)),
        "fg-disabled" => vis!(fg_disabled, color(v).map(Some)),
        "fg-off" => vis!(fg_off, color(v).map(Some)),
        "opacity" => vis!(opacity, num(v)),
        "clip" => vis!(clip, truthy(v)),
        "visible" => vis!(visible, truthy(v)),
        "hit" => vis!(hit, truthy(v)),
        "scale" => vis!(scale, num(v)),
        "scale-x" => vis!(scale_x, num(v)),
        "underline-hover" => vis!(underline_hover, truthy(v)),
        "cursor" => {
            let c = match v {
                Val::Ident(s) => match s.as_str() {
                    "arrow" => Cursor::Arrow,
                    "hand" => Cursor::Hand,
                    "text" => Cursor::Text,
                    "grab" => Cursor::Grab,
                    _ => return false,
                },
                _ => return false,
            };
            vis_with!(|vv: &mut Visual| vv.cursor = c);
            true
        }
        "layer" => {
            let Some(b) = truthy(v) else { return false };
            t.set_promoted(id, b);
            true
        }
        "on-click" => match v {
            Val::Ident(s) | Val::Str(s) => {
                let s = s.clone();
                t.set_action(id, Some(&s));
                vis_with!(|vv: &mut Visual| vv.hit = true);
                true
            }
            _ => false,
        },
        // What the element is to the keyboard and to assistive clients (`semantics.rs`).
        "role" => {
            let (Val::Ident(s) | Val::Str(s)) = v else { return false };
            let Some(r) = crate::semantics::Role::parse(s) else { return false };
            t.set_semantics(id, |a| a.role = Some(r));
            true
        }
        "label" => {
            let s = match v {
                Val::Str(s) => s.clone(),
                Val::Key(k) => ui.t(k, &[]),
                _ => return false,
            };
            ui.tree.set_semantics(id, |a| a.label = Some(s));
            true
        }
        "focusable" => {
            let Some(b) = truthy(v) else { return false };
            t.set_semantics(id, |a| a.focusable = Some(b));
            true
        }
        "live" => {
            let Some(b) = truthy(v) else { return false };
            t.set_semantics(id, |a| a.live = b);
            true
        }
        "value" | "min" | "max" | "step" => {
            let Some(n) = num(v) else { return false };
            let n = n as f64;
            t.set_semantics(id, |a| {
                let r = a.range.get_or_insert_with(Default::default);
                match k {
                    "value" => r.value = n,
                    "min" => r.min = n,
                    "max" => r.max = n,
                    _ => r.step = n,
                }
            });
            true
        }
        "hover-events" | "press-events" | "wheel-events" | "scroll-events" | "drag-events" => {
            let Some(b) = truthy(v) else { return false };
            let listen = match k {
                "hover-events" => crate::element::Listen::Hover,
                "press-events" => crate::element::Listen::Press,
                "wheel-events" => crate::element::Listen::Wheel,
                "scroll-events" => crate::element::Listen::Scroll,
                _ => crate::element::Listen::Drag,
            };
            t.set_listen(id, listen, b);
            true
        }
        "touch-drag" => {
            let how = match v {
                Val::Ident(s) => match s.as_str() {
                    "now" => crate::element::TouchDrag::Now,
                    "x" => crate::element::TouchDrag::X,
                    "none" => crate::element::TouchDrag::None,
                    _ => return false,
                },
                _ => return false,
            };
            t.set_touch_drag(id, how);
            true
        }
        "lit" => {
            let Some(b) = truthy(v) else { return false };
            t.set_lit(id, b);
            true
        }
        "disabled" => {
            let Some(b) = truthy(v) else { return false };
            t.set_disabled(id, b);
            true
        }
        "off" => {
            let Some(b) = truthy(v) else { return false };
            t.set_off(id, b);
            true
        }
        "tag" => {
            let Some(n) = num(v) else { return false };
            t.set_tag(id, n as u64);
            true
        }
        // text
        "text" => {
            let s = match v {
                Val::Str(s) => s.clone(),
                Val::Key(k) => ui.t(k, &[]),
                Val::Num(n) => format!("{n}"),
                Val::Ident(s) => s.clone(),
                _ => return false,
            };
            text_mut(ui, id, |tc| tc.text = s)
        }
        "type" => {
            let Some((sz, ln, w)) = resolve_type(sheet, v) else { return false };
            text_mut(ui, id, |tc| {
                tc.size = sz;
                tc.line = ln;
                tc.weight = w;
            })
        }
        "icon-size" if matches!(t.el(id).content(), Content::Path(_)) => {
            let Some(n) = num(v) else { return false };
            path_mut(t, id, |p| p.size = n)
        }
        // A Path's box (`view`, default 24) and outline (`d`): parsed when set; a bad outline
        // is refused (the element draws nothing).
        "view" if matches!(t.el(id).content(), Content::Path(_)) => {
            let Some(n) = num(v) else { return false };
            path_mut(t, id, |p| p.view = n)
        }
        "d" if matches!(t.el(id).content(), Content::Path(_)) => {
            let Val::Str(s) = v else { return false };
            let s: std::sync::Arc<str> = std::sync::Arc::from(s.as_str());
            path_mut(t, id, |p| p.d = Some(s))
        }
        "font-size" if !matches!(t.el(id).content(), Content::Icon(_) | Content::Path(_)) => {
            let Some(n) = num(v) else { return false };
            text_mut(ui, id, |tc| tc.size = n)
        }
        "line" => {
            let Some(n) = num(v) else { return false };
            text_mut(ui, id, |tc| tc.line = n)
        }
        "weight" => {
            let Some(n) = num(v) else { return false };
            text_mut(ui, id, |tc| tc.weight = n as u16)
        }
        "lines" => {
            let Some(n) = num(v) else { return false };
            text_mut(ui, id, |tc| {
                tc.lines = n as u16;
                tc.wrap = n != 1.0;
            })
        }
        "text-align" => {
            let a = match v {
                Val::Ident(s) => match s.as_str() {
                    "start" | "left" => crate::text::Align::Start,
                    "center" => crate::text::Align::Center,
                    "end" | "right" => crate::text::Align::End,
                    _ => return false,
                },
                _ => return false,
            };
            text_mut(ui, id, |tc| tc.align = a)
        }
        "icon" => {
            let ic = match v {
                Val::Ident(s) | Val::Str(s) => match icon_by_name(s) {
                    Some(i) => i,
                    None => return false,
                },
                _ => return false,
            };
            let (size, cut) = match &t.el(id).content() {
                Content::Icon(c) => (c.size, c.cut),
                _ => (16.0, None),
            };
            t.set_content(id, Content::Icon(IconContent { icon: ic, size, cut, named: true }));
            true
        }
        // `icon-cut: TextQuote 80`: an icon knocked out of this one, at a percent of its size.
        "icon-cut" => {
            let (name, pct) = match v {
                Val::List(l) if l.len() == 2 => (l[0].clone(), num(&l[1]).unwrap_or(80.0)),
                o => (o.clone(), 80.0),
            };
            let cut = match &name {
                Val::Ident(s) | Val::Str(s) => icon_by_name(s).map(|i| (i, pct.clamp(1.0, 100.0) as u8)),
                _ => None,
            };
            let ic = match &t.el(id).content() {
                Content::Icon(c) => IconContent { cut, ..*c },
                _ => return false,
            };
            t.set_content(id, Content::Icon(ic));
            true
        }
        "icon-size" => {
            let Some(n) = num(v) else { return false };
            let ic = match &t.el(id).content() {
                Content::Icon(c) => IconContent { size: n, ..*c },
                // A style may give the size before the element names its icon.
                Content::None => IconContent { icon: Icon::ALL[0], size: n, cut: None, named: false },
                _ => return false,
            };
            t.set_content(id, Content::Icon(ic));
            true
        }
        _ => false,
    }
}
