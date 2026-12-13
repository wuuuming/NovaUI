//! `.nui`: a small declarative language for structure, layout and style (novaui-spec.md, "The `.nui` language").
//!
//! ```text
//! token accent-soft = #3360CDFF;             // #RRGGBB, #AARRGGBB, number, or another token
//! style caption-button { width: 46; height: 32; bg-hover: subtle-secondary; }
//! component TitleBar(title) {
//!   Row #bar { height: 32; Text { text: $title; type: caption; grow: 1; } }
//! }
//! Column #root { TitleBar("Gallery") #tb; Text #t { text: $title; } }
//! ```
//!
//! Elements: `Column`/`Box`, `Row`, `Stack` (children absolute by default), `Text`, `Icon`,
//! `Image`, `Button`, `Spacer`, `Edit`, `Custom`, or a component name. `#id` names an
//! element; inside a component instance with an id the name becomes `instance.id`. `.style`
//! applies a style. `$name` is a binding (set later with `Doc::set`) or, inside a component, a
//! parameter. `on-click: name` sends the action `name`.
//!
//! Layout that depends on the window is written as expressions, next to the tokens:
//!
//! ```text
//! let q = max(0, min(window.w / 1706.667, (window.h - 32) / 928));
//! let s_t = q < 1 ? max(0.85, pow(q, 0.647)) : pow(q, 0.647);
//! latch two { enter: band_w >= 876 * s_t; keep: band_w >= 844 * s_t; }
//! let art_w = tween(two ? col_w : band_w, two, 300ms);   // eases across a flip of `two`
//! Column #face { left: m_x; width: art_w; }
//! Text #title { font-size: 28 * s_t; line: 36 * s_t; }
//! ```
//!
//! `let`s and `latch`es are evaluated in source order whenever the window size or a binding they
//! could read changes (`Doc::update`); a property written as an expression is re-applied only when
//! its value changes. Operators: `?:` `||` `&&` `== != < <= > >=` `+ -` `* /` unary `! -`.
//! Functions: `min max clamp pow exp ln sqrt abs floor ceil round lerp smoothstep smoothstep5
//! sin cos keys spring mix tween`. Numbers may carry `dip`, `ms` or `s`. `window.w`, `window.h` (dips),
//! `window.fullscreen`, `window.maximized`. `-` between names needs spaces (`a - b`: names may
//! contain `-`).

use crate::app::Ui;
use crate::element::Id;
use crate::geom::*;
use crate::style::*;
use crate::theme::{token as builtin, Tok};
use nova_icons::Icon;
/// Maps with a fast, per-process seeded hash: keys are the program's own names, not hostile input.
type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;
type HashSet<K> = std::collections::HashSet<K, foldhash::fast::RandomState>;

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Num(f32),
    Pct(f32),
    Str(String),
    Ident(String),
    Color(Color),
    Bind(String),
    /// `@key`: a string looked up by key in the active locale (`Ui::t`) when applied.
    Key(String),
    Bool(bool),
    List(Vec<Val>),
    /// A value computed from lets, latches, the window and bindings.
    Expr(Expr),
}

/// An expression, as a sheet holds it (opaque: its syntax is the parser's).
#[derive(Clone, Debug, PartialEq)]
pub struct Expr(pub(crate) std::rc::Rc<Ex>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
}

impl Ex {
    /// The expressions this one is made of, in order: none for a literal, a name or a binding
    /// (a literal's own expressions are its value's).
    pub(crate) fn children(&self) -> impl Iterator<Item = &Ex> {
        let (fixed, list): ([Option<&Ex>; 3], &[Ex]) = match self {
            Ex::Not(a) | Ex::Neg(a) => ([Some(a), None, None], &[]),
            Ex::Bin(_, a, b) => ([Some(a), Some(b), None], &[]),
            Ex::Tern(c, a, b) => ([Some(c), Some(a), Some(b)], &[]),
            Ex::Call(_, args, _) => ([None; 3], args),
            Ex::Lit(_) | Ex::Name(_) | Ex::Bind(_) => ([None; 3], &[]),
        };
        fixed.into_iter().flatten().chain(list)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Ex {
    Lit(Val),
    /// A let, a latch, `window.*`, a token, or a bare word (`center`, `none`).
    Name(String),
    Bind(String),
    Not(Box<Ex>),
    Neg(Box<Ex>),
    Bin(Op, Box<Ex>, Box<Ex>),
    Tern(Box<Ex>, Box<Ex>, Box<Ex>),
    /// Function, arguments, call site (tween keeps state per site).
    Call(String, Vec<Ex>, u32),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Decl {
    Let(String, Ex),
    Latch(String, Ex, Ex),
}

impl From<&str> for Val {
    fn from(s: &str) -> Self {
        Val::Str(s.to_string())
    }
}
impl From<String> for Val {
    fn from(s: String) -> Self {
        Val::Str(s)
    }
}
impl From<f32> for Val {
    fn from(v: f32) -> Self {
        Val::Num(v)
    }
}
impl From<bool> for Val {
    fn from(v: bool) -> Self {
        Val::Bool(v)
    }
}
impl From<Color> for Val {
    fn from(v: Color) -> Self {
        Val::Color(v)
    }
}
impl From<Icon> for Val {
    fn from(v: Icon) -> Self {
        Val::Ident(v.name().to_string())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub(crate) kind: String,
    pub(crate) id: Option<String>,
    pub(crate) classes: Vec<String>,
    pub(crate) args: Vec<Val>,
    pub(crate) props: Vec<(String, Val)>,
    pub(crate) children: Vec<Node>,
    pub(crate) line: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct Component {
    pub(crate) params: Vec<String>,
    pub(crate) body: Vec<Node>,
}

#[derive(Default, Clone, Debug)]
pub struct Sheet {
    /// `let` and `latch` declarations, in source order.
    pub(crate) decls: Vec<Decl>,
    pub(crate) tokens: HashMap<String, Val>,
    pub(crate) styles: HashMap<String, Vec<(String, Val)>>,
    pub(crate) components: HashMap<String, Component>,
    pub(crate) roots: Vec<Node>,
}

use crate::error::Error;

// ---- lexer ----------------------------------------------------------------------------------

/// A parsed document bound to a UI: named elements, bindings, and the sheet for later
/// instantiation of components (lists).
/// What a doc keeps about the elements it built, per element: their names, the bindings and
/// expressions their properties read, their `@key` texts and their per-unit programs; and the
/// index from a binding to the expressions reading it, dropped whenever those change.
#[derive(Default)]
struct Records {
    ids: HashMap<String, Id>,
    binds: HashMap<String, Vec<(Id, String)>>,
    /// Properties written as expressions, with what they read.
    dyn_props: Vec<DynProp>,
    /// Properties written `@key` in the sheet: (element, property, key).
    keyed: Vec<(Id, String, String)>,
    /// Texts drawn per unit (`u-*`).
    unit_progs: Vec<units::UnitProg>,
    /// Binding name to the `dyn_props` reading it; rebuilt when they change.
    bind_index: Option<HashMap<String, Vec<u32>>>,
}

impl Records {
    /// The records of elements `alive` says are gone are dropped; the tween sites of the gone
    /// expressions are returned.
    fn retain_alive(&mut self, alive: impl Fn(Id) -> bool) -> HashSet<u64> {
        for l in self.binds.values_mut() {
            l.retain(|(id, _)| alive(*id));
        }
        self.ids.retain(|_, id| alive(*id));
        self.keyed.retain(|(id, _, _)| alive(*id));
        let dead = self.dyn_props.iter().filter(|p| !alive(p.id)).map(|p| p.site).collect();
        self.dyn_props.retain(|p| alive(p.id));
        self.unit_progs.retain(|p| alive(p.id));
        self.bind_index = None;
        self.binds.retain(|_, ids| !ids.is_empty());
        dead
    }

    /// A property written as an expression is kept; an existing binding index is updated in place.
    fn push_prop(&mut self, p: DynProp) {
        if let Some(ix) = &mut self.bind_index {
            let idx = self.dyn_props.len() as u32;
            for b in &p.binds {
                let v = ix.entry(b.clone()).or_default();
                if v.last() != Some(&idx) {
                    v.push(idx);
                }
            }
        }
        self.dyn_props.push(p);
    }

    /// The expressions, taken to be gone through (`put_props` gives them back).
    fn take_props(&mut self) -> Vec<DynProp> {
        self.bind_index = None;
        std::mem::take(&mut self.dyn_props)
    }

    /// `take_props`' expressions back, ahead of any kept meanwhile.
    fn put_props(&mut self, mut props: Vec<DynProp>) {
        props.append(&mut self.dyn_props);
        self.dyn_props = props;
        self.bind_index = None;
    }
}

pub struct Doc {
    pub(crate) sheet: std::rc::Rc<Sheet>,
    /// What it keeps about the elements it built.
    rec: Records,
    values: HashMap<String, Val>,
    /// `update_binds`' list of properties to evaluate (kept, not allocated each turn).
    hit: Vec<u32>,
    lets: HashMap<String, Val>,
    tweens: HashMap<(u64, u32), Tween>,
    tweening: bool,
    /// Bindings set since the last `update` (only the expressions reading them re-evaluate).
    changed_binds: HashSet<String>,
    last_key: Option<(u32, u32, bool, bool)>,
    snap_version: u64,
    now: f64,
    win: Win,
    /// Mounts made so far (each mount's names are keyed by its number).
    mounts: u32,
    /// `tree.removal_version` when this doc last dropped its records of removed elements.
    seen_removals: u64,
    /// `ui.strings.version()` when keyed texts were last looked up.
    strings_version: u64,
    /// A program is stale (`update_units` has work).
    units_pending: bool,
    /// `tree.unit_version` when the programs were last checked.
    unit_version: u64,
    /// Which build made each element, and the watched file (debug builds: live reload).
    #[cfg(any(debug_assertions, test))]
    dev: reload::DocDev,
}

/// The message a watched sheet's change wakes the app with (`Doc::watch`, debug builds): the
/// app's next `Doc::update` applies the change. An app can let it pass like any message it
/// does not know, so long as it updates the doc in that turn.
#[derive(Clone, Copy, Debug)]
pub struct SheetChanged;

/// A mounted fragment: its key (its names' prefix) and its root element.
#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    key: String,
    pub root: Id,
}

/// A fragment taken in by `Doc::adopt`: its components, ready to be built many times.
#[derive(Clone, Debug)]
pub struct Adopted {
    key: String,
}

impl Adopted {
    /// The doc's name of the fragment's component `n`.
    fn name(&self, n: &str) -> String {
        under(&self.key, n)
    }
}

/// The doc's name of an adopted fragment's `n` (a style, component or binding): under the key
/// `Doc::adopt` gave it (`under(key, "")` is the prefix of every such name).
fn under(key: &str, n: &str) -> String {
    format!("{key}/{n}")
}

/// A name taken in from outside (`Doc::adopt`, `Doc::mount`): its key starts with `~`, which a
/// host's own names never do.
fn adopted_name(n: &str) -> bool {
    n.starts_with('~')
}

/// A value with each binding it reads rewritten by `to` (`None`: kept as written); in an
/// expression a binding becomes the binding, the expression or the literal it is given.
fn rebind(v: &Val, to: &impl Fn(&str) -> Option<Val>) -> Val {
    match v {
        Val::Bind(n) => to(n).unwrap_or_else(|| v.clone()),
        Val::List(l) => Val::List(l.iter().map(|x| rebind(x, to)).collect()),
        Val::Expr(Expr(e)) => Val::Expr(Expr(std::rc::Rc::new(rebind_ex(e, to)))),
        o => o.clone(),
    }
}

fn rebind_ex(e: &Ex, to: &impl Fn(&str) -> Option<Val>) -> Ex {
    let b = |x: &Ex| Box::new(rebind_ex(x, to));
    match e {
        Ex::Bind(n) => match to(n) {
            Some(Val::Bind(m)) => Ex::Bind(m),
            Some(Val::Expr(Expr(x))) => (*x).clone(),
            Some(v) => Ex::Lit(v),
            None => e.clone(),
        },
        Ex::Not(a) => Ex::Not(b(a)),
        Ex::Neg(a) => Ex::Neg(b(a)),
        Ex::Bin(o, x, y) => Ex::Bin(*o, b(x), b(y)),
        Ex::Tern(c, x, y) => Ex::Tern(b(c), b(x), b(y)),
        Ex::Call(f, a, s) => Ex::Call(f.clone(), a.iter().map(|x| rebind_ex(x, to)).collect(), *s),
        o => o.clone(),
    }
}

/// The bindings (`$name`) a value reads, in expressions too.
fn val_binds(v: &Val, out: &mut std::collections::BTreeSet<String>) {
    fn ex(e: &Ex, out: &mut std::collections::BTreeSet<String>) {
        match e {
            Ex::Bind(n) => {
                out.insert(n.clone());
            }
            Ex::Lit(v) => val_binds(v, out),
            e => e.children().for_each(|x| ex(x, out)),
        }
    }
    match v {
        Val::Bind(n) => {
            out.insert(n.clone());
        }
        Val::List(l) => l.iter().for_each(|x| val_binds(x, out)),
        Val::Expr(Expr(e)) => ex(e, out),
        _ => {}
    }
}

impl Sheet {
    /// Every value the sheet writes, with its property's name: its styles', and every element's
    /// in its components and roots ("" for a component's argument).
    fn each_value(&self, mut f: impl FnMut(&str, &Val)) {
        fn node(n: &Node, f: &mut impl FnMut(&str, &Val)) {
            n.props.iter().for_each(|(k, v)| f(k, v));
            n.args.iter().for_each(|v| f("", v));
            n.children.iter().for_each(|c| node(c, f));
        }
        for st in self.styles.values() {
            st.iter().for_each(|(k, v)| f(k, v));
        }
        for c in self.components.values() {
            c.body.iter().for_each(|n| node(n, &mut f));
        }
        self.roots.iter().for_each(|n| node(n, &mut f));
    }

    /// The names of its components.
    pub fn component_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.components.keys().map(String::as_str)
    }

    /// It defines component `name`.
    pub fn has_component(&self, name: &str) -> bool {
        self.components.contains_key(name)
    }

    /// The bindings (`$name`) the sheet reads anywhere: properties, arguments, expressions,
    /// styles. Sorted, each once.
    pub fn reads(&self) -> Vec<String> {
        let mut out = std::collections::BTreeSet::new();
        self.each_value(|_, v| val_binds(v, &mut out));
        out.into_iter().collect()
    }

    /// What its presses send: every `on-click` it writes out, in elements and styles. One
    /// written as a binding or an expression is not listed (a fragment cannot write one).
    pub fn actions(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.each_value(|k, v| {
            if let ("on-click", Val::Str(a) | Val::Ident(a)) = (k, v) {
                out.push(a.clone());
            }
        });
        out
    }
}

/// Every binding a component's body names, nested components' and styles' included.
fn comp_binds(sheet: &Sheet, comp: &str) -> std::collections::BTreeSet<String> {
    fn node(sheet: &Sheet, n: &Node, seen: &mut Vec<String>, out: &mut std::collections::BTreeSet<String>) {
        n.props.iter().for_each(|(_, v)| val_binds(v, out));
        n.args.iter().for_each(|v| val_binds(v, out));
        for c in &n.classes {
            if let Some(st) = sheet.styles.get(c) {
                st.iter().for_each(|(_, v)| val_binds(v, out));
            }
        }
        if sheet.components.contains_key(&n.kind) && !seen.contains(&n.kind) {
            seen.push(n.kind.clone());
            for b in &sheet.components[&n.kind].body {
                node(sheet, b, seen, out);
            }
        }
        n.children.iter().for_each(|c| node(sheet, c, seen, out));
    }
    let mut out = std::collections::BTreeSet::new();
    let mut seen = vec![comp.to_string()];
    if let Some(c) = sheet.components.get(comp) {
        for b in &c.body {
            node(sheet, b, &mut seen, &mut out);
        }
    }
    out
}

/// A property written as an expression: re-evaluated only when something it reads changed
/// (a binding, a let or latch, the window) or while a tween runs.
struct DynProp {
    id: Id,
    prop: String,
    expr: Val,
    last: Option<Val>,
    /// Lets, latches and other names it reads (`window.*` included).
    names: Vec<String>,
    binds: Vec<String>,
    tween: bool,
    /// It reads `window.*` itself (a let it reads that does is in `names`).
    window: bool,
    /// `property_site(id, prop)`: its tweens' key.
    site: u64,
}

impl DynProp {
    /// The property is the same one on element `id` now (a reload's copy taken over by a live
    /// element): its tweens' key follows.
    #[cfg(any(debug_assertions, test))]
    fn move_to(&mut self, id: Id) {
        self.id = id;
        self.site = property_site(id, &self.prop);
    }

    fn new(id: Id, prop: &str, expr: Val, last: Option<Val>) -> Self {
        let (mut names, mut binds, mut tween) = (Vec::new(), Vec::new(), false);
        fn walk(e: &Ex, names: &mut Vec<String>, binds: &mut Vec<String>, tween: &mut bool) {
            match e {
                Ex::Lit(v) => walk_val(v, names, binds, tween),
                Ex::Name(n) => names.push(n.clone()),
                Ex::Bind(b) => binds.push(b.clone()),
                Ex::Call(f, ..) => *tween |= f == "tween",
                Ex::Not(_) | Ex::Neg(_) | Ex::Bin(..) | Ex::Tern(..) => {}
            }
            for c in e.children() {
                walk(c, names, binds, tween);
            }
        }
        fn walk_val(v: &Val, names: &mut Vec<String>, binds: &mut Vec<String>, tween: &mut bool) {
            match v {
                Val::Expr(Expr(e)) => walk(e, names, binds, tween),
                Val::Bind(b) => binds.push(b.clone()),
                Val::List(l) => l.iter().for_each(|x| walk_val(x, names, binds, tween)),
                _ => {}
            }
        }
        walk_val(&expr, &mut names, &mut binds, &mut tween);
        names.sort();
        names.dedup();
        binds.sort();
        binds.dedup();
        let window = names.iter().any(|n| n.starts_with("window."));
        DynProp { id, prop: prop.to_string(), expr, last, names, binds, tween, window, site: property_site(id, prop) }
    }
}

#[derive(Clone, Copy, Default)]
struct Win {
    w: f32,
    h: f32,
    fullscreen: bool,
    maximized: bool,
}

#[derive(Clone, Debug)]
struct Tween {
    across: bool,
    from: f32,
    t0: f64,
    out: f32,
    running: bool,
    /// The value it was easing to when last evaluated.
    goal: f32,
    /// How far along its curve (0..1) it was then.
    k: f32,
}

/// Shared instantiation context: the sheet being read, the parameter bindings and the id prefix.
#[derive(Clone, Copy)]
struct Inst<'a> {
    sheet: &'a Sheet,
    env: &'a HashMap<String, Val>,
    prefix: Option<&'a str>,
}

mod apply;
mod eval;
mod parse;
pub use apply::*;
pub use eval::*;
pub use parse::*;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(any(debug_assertions, test))]
mod reload;
mod units;

fn site_of(name: &str) -> u64 {
    use std::hash::BuildHasher;
    foldhash::fast::FixedState::default().hash_one(name)
}

fn property_site(id: Id, property: &str) -> u64 {
    use std::hash::BuildHasher;
    foldhash::fast::FixedState::default().hash_one(("property", id, property))
}

fn has_expr(v: &Val) -> bool {
    match v {
        Val::Expr(_) => true,
        Val::List(l) => l.iter().any(has_expr),
        _ => false,
    }
}

pub fn icon_by_name(s: &str) -> Option<Icon> {
    Icon::ALL.iter().copied().find(|i| i.name() == s)
}

impl Doc {
    /// Entry counts of the growable tables (leak checks): ids, bindings, dynamic props, tweens.
    pub fn sizes(&self) -> [usize; 4] {
        [self.rec.ids.len(), self.rec.binds.values().map(Vec::len).sum(), self.rec.dyn_props.len(), self.tweens.len()]
    }
    pub fn new(sheet: Sheet) -> Self {
        Doc {
            sheet: std::rc::Rc::new(sheet),
            rec: Records::default(),
            values: HashMap::default(),
            hit: Vec::new(),
            lets: HashMap::default(),
            tweens: HashMap::default(),
            tweening: false,
            changed_binds: Default::default(),
            last_key: None,
            snap_version: 0,
            now: 0.0,
            win: Win::default(),
            mounts: 0,
            seen_removals: 0,
            strings_version: 0,
            units_pending: false,
            unit_version: 0,
            #[cfg(any(debug_assertions, test))]
            dev: Default::default(),
        }
    }

    /// Debug builds watch the file (`reload.rs`); a release build does nothing.
    #[cfg(not(any(debug_assertions, test)))]
    pub fn watch(&mut self, _: &mut Ui, _: impl AsRef<std::path::Path>) {}

    /// The locale changed (or a table was added): every text given by key is looked up again,
    /// whether written `@key` in the sheet, set as a binding's value or computed by an expression.
    fn present_keys(&mut self, ui: &mut Ui) {
        self.rec.keyed.retain(|(id, _, _)| ui.tree.alive(*id));
        for (id, prop, key) in &self.rec.keyed {
            apply(ui, &self.sheet, *id, prop, &Val::Key(key.clone()));
        }
        for (name, list) in &self.rec.binds {
            if let Some(v @ Val::Key(_)) = self.values.get(name) {
                for (id, prop) in list {
                    if ui.tree.alive(*id) {
                        apply(ui, &self.sheet, *id, prop, v);
                    }
                }
            }
        }
        for p in &self.rec.dyn_props {
            if let (Some(v @ Val::Key(_)), true) = (&p.last, ui.tree.alive(p.id)) {
                apply(ui, &self.sheet, p.id, &p.prop, v);
            }
        }
    }

    /// The value of a `let` or latch as last evaluated (0 / false when unknown).
    pub fn num(&self, name: &str) -> f32 {
        self.lets.get(name).map_or(0.0, |v| num(v, &self.sheet))
    }

    pub fn flag(&self, name: &str) -> bool {
        self.lets.get(name).is_some_and(truth)
    }

    /// An evaluator over the doc's state: its sheet, lets, bindings, tweens, window and clock;
    /// `site` keys its tweens.
    fn evaluator(&mut self, site: u64) -> Eval<'_> {
        Eval {
            sheet: &self.sheet,
            lets: &self.lets,
            values: &self.values,
            tweens: &mut self.tweens,
            win: self.win,
            now: self.now,
            site,
            tweening: false,
        }
    }

    fn eval_val(&mut self, v: &Val, site: u64) -> Val {
        let mut ev = self.evaluator(site);
        let out = ev.val(v);
        let tweening = ev.tweening;
        self.tweening |= tweening;
        out
    }

    fn eval_ex(&mut self, e: &Ex, site: u64) -> Val {
        let mut ev = self.evaluator(site);
        let out = ev.eval(e);
        let tweening = ev.tweening;
        self.tweening |= tweening;
        out
    }

    /// A property's new value is applied when it moved, and kept as the last applied.
    fn show(ui: &mut Ui, sheet: &Sheet, p: &mut DynProp, v: Val) {
        if p.last.as_ref() != Some(&v) {
            apply(ui, sheet, p.id, &p.prop, &v);
            p.last = Some(v);
        }
    }

    /// Evaluates the lets and latches in order; the names whose value moved go to `moved`.
    fn eval_decls(&mut self, mut moved: Option<&mut HashSet<String>>) {
        let sheet = std::rc::Rc::clone(&self.sheet);
        for d in &sheet.decls {
            let (n, v) = match d {
                Decl::Let(n, e) => (n, self.eval_ex(e, site_of(n))),
                Decl::Latch(n, enter, keep) => {
                    let on = self.lets.get(n).is_some_and(truth);
                    let e = if on { keep } else { enter };
                    let v = self.eval_ex(e, site_of(n));
                    (n, Val::Bool(truth(&v)))
                }
            };
            if self.lets.get(n) != Some(&v) {
                if let Some(m) = moved.as_deref_mut() {
                    m.insert(n.clone());
                }
                self.lets.insert(n.clone(), v);
            }
        }
    }

    /// Every expression and unit program is evaluated afresh at the next update, no tween
    /// carried over (a new layout epoch, a reload).
    fn evaluate_all_again(&mut self) {
        self.last_key = None;
        self.tweens.clear();
        self.tweening = false;
        self.units_pending = true;
    }

    fn set_window(&mut self, ui: &Ui) {
        if self.snap_version != ui.snap_version {
            self.snap_version = ui.snap_version;
            self.evaluate_all_again();
        }
        let s = ui.scale();
        self.win = Win {
            w: ui.tree.window_size().0 as f32 / s,
            h: ui.tree.window_size().1 as f32 / s,
            fullscreen: ui.window.fullscreen,
            maximized: ui.window.maximized,
        };
        self.now = ui.now;
    }

    /// Re-evaluates the lets, latches and expression properties when the window or a binding
    /// changed (or a tween is running). Returns true while a tween needs further frames.
    ///
    /// Only what reads a change is evaluated again: a property whose bindings, lets or latches
    /// did not change keeps its value (a window change or a running tween re-evaluates what
    /// depends on them). Lets and latches are few and are evaluated together.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    fn update_binds(&mut self, ui: &mut Ui, changed_binds: &HashSet<String>) {
        let index = self.rec.bind_index.get_or_insert_with(|| {
            let mut ix: HashMap<String, Vec<u32>> = HashMap::default();
            for (i, p) in self.rec.dyn_props.iter().enumerate() {
                for b in &p.binds {
                    let v = ix.entry(b.clone()).or_default();
                    if v.last() != Some(&(i as u32)) {
                        v.push(i as u32);
                    }
                }
            }
            ix
        });
        let mut hit = std::mem::take(&mut self.hit);
        hit.clear();
        hit.extend(changed_binds.iter().filter_map(|b| index.get(b)).flatten().copied());
        hit.sort_unstable();
        hit.dedup();
        for &i in &hit {
            let p = &self.rec.dyn_props[i as usize];
            if !ui.tree.alive(p.id) {
                continue;
            }
            let (expr, site) = (p.expr.clone(), p.site);
            let v = self.eval_val(&expr, site);
            Self::show(ui, &self.sheet, &mut self.rec.dyn_props[i as usize], v);
        }
        self.hit = hit;
    }

    /// Applies what changed since the last update (bindings, the window, running tweens).
    /// Returns whether tweens still run: the owner then updates again every frame (its ticker),
    /// the doc keeps no wake of its own.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn update(&mut self, ui: &mut Ui) -> bool {
        #[cfg(any(debug_assertions, test))]
        self.reload_if_changed(ui);
        // Elements the tree took away since (a hidden flyout's rows): their records go.
        if self.seen_removals != ui.tree.removal_version {
            self.prune(ui);
        }
        if self.strings_version != ui.strings.version() {
            self.strings_version = ui.strings.version();
            self.present_keys(ui);
        }
        self.set_window(ui);
        let key = (self.win.w.to_bits(), self.win.h.to_bits(), self.win.fullscreen, self.win.maximized);
        let window = self.last_key != Some(key);
        // The first update, and the first after a new layout epoch (tweens dropped), evaluates
        // every expression; a window change only those reading the window.
        let all = self.last_key.is_none();
        if !window && self.changed_binds.is_empty() && !self.tweening {
            self.update_units(ui);
            return false;
        }
        let tweening = std::mem::replace(&mut self.tweening, false);
        self.last_key = Some(key);
        let changed_binds = std::mem::take(&mut self.changed_binds);
        // The lets and latches whose value moved (a window change re-evaluates everything).
        let mut moved = HashSet::default();
        self.eval_decls(Some(&mut moved));
        if !window && !tweening && moved.is_empty() {
            // Only bindings moved (a karaoke line's light every frame): visit just the
            // expressions that read them, not every expression of the doc.
            self.update_binds(ui, &changed_binds);
            self.units_touched(&changed_binds, &moved, false);
            self.update_units(ui);
            return self.tweening;
        }
        let mut props = self.rec.take_props();
        props.retain(|p| ui.tree.alive(p.id));
        for p in props.iter_mut() {
            let reads = all
                || (window && p.window)
                || (tweening && p.tween)
                || p.binds.iter().any(|b| changed_binds.contains(b))
                || p.names.iter().any(|n| moved.contains(n));
            if !reads {
                continue;
            }
            let v = self.eval_val(&p.expr, p.site);
            Self::show(ui, &self.sheet, p, v);
        }
        // Expressions registered while applying (none today) are kept.
        self.rec.put_props(props);
        self.units_touched(&changed_binds, &moved, window);
        self.update_units(ui);
        self.tweening
    }

    /// Builds the sheet's root elements under `parent`.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn build(&mut self, ui: &mut Ui, parent: Id) -> Result<(), Error> {
        #[cfg(any(debug_assertions, test))]
        {
            let prev = self.dev.begin(reload::RecKind::Build, parent);
            let res = self.build_roots(ui, parent);
            self.dev.end(prev);
            res
        }
        #[cfg(not(any(debug_assertions, test)))]
        self.build_roots(ui, parent)
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    // A release build has only this body: the same code as before the debug records.
    #[cfg_attr(not(any(debug_assertions, test)), inline(always))]
    fn build_roots(&mut self, ui: &mut Ui, parent: Id) -> Result<(), Error> {
        self.set_window(ui);
        self.eval_decls(None);
        let sheet = std::rc::Rc::clone(&self.sheet);
        let empty = HashMap::default();
        let ctx = Inst { sheet: &sheet, env: &empty, prefix: None };
        for n in &sheet.roots {
            self.inst(ui, parent, n, &ctx)?;
        }
        Ok(())
    }

    /// Instantiates component `name` under `parent` (at `at`, or last). Ids inside it are
    /// prefixed with `prefix.`; returns the component's first root element.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn instantiate(
        &mut self,
        ui: &mut Ui,
        parent: Id,
        at: Option<usize>,
        name: &str,
        args: &[Val],
        prefix: &str,
    ) -> Result<Id, Error> {
        // A fragment's component (`mount`) is not the sheet's: no reload record.
        #[cfg(any(debug_assertions, test))]
        if !adopted_name(name) {
            let kind =
                reload::RecKind::Instance { name: name.to_string(), args: args.to_vec(), prefix: prefix.to_string() };
            let prev = self.dev.begin(kind, parent);
            let res = self.instantiate_body(ui, parent, at, name, args, prefix);
            self.dev.end(prev);
            return res;
        }
        self.instantiate_body(ui, parent, at, name, args, prefix)
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    // A release build has only this body: the same code as before the debug records.
    #[cfg_attr(not(any(debug_assertions, test)), inline(always))]
    fn instantiate_body(
        &mut self,
        ui: &mut Ui,
        parent: Id,
        at: Option<usize>,
        name: &str,
        args: &[Val],
        prefix: &str,
    ) -> Result<Id, Error> {
        let sheet = std::rc::Rc::clone(&self.sheet);
        let comp = sheet.components.get(name).ok_or(Error::parse(0, format!("no component {name}")))?;
        let env: HashMap<String, Val> = comp.params.iter().cloned().zip(args.iter().cloned()).collect();
        let ctx = Inst { sheet: &sheet, env: &env, prefix: Some(prefix) };
        self.inst_body(ui, parent, at, &comp.body, &ctx)?.ok_or(Error::parse(0, format!("component {name} is empty")))
    }

    /// Builds a component's body under `parent` (from `at`, or last), each root in order;
    /// returns the first root (the instance), none for an empty body.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    fn inst_body(
        &mut self,
        ui: &mut Ui,
        parent: Id,
        at: Option<usize>,
        body: &[Node],
        ctx: &Inst<'_>,
    ) -> Result<Option<Id>, Error> {
        let mut first = None;
        for (k, n) in body.iter().enumerate() {
            let id = self.inst_at(ui, parent, at.map(|a| a + k), n, ctx)?;
            first.get_or_insert(id);
        }
        Ok(first)
    }

    pub fn id(&self, name: &str) -> Id {
        *self.rec.ids.get(name).unwrap_or_else(|| panic!("no element #{name}"))
    }

    /// Mounts a component of a fragment from outside the app (`parse_fragment`) under `parent`.
    /// Its element ids, bindings and actions are its own: ids under the mount's prefix; `$name`
    /// reads only this mount's values (`set_in`); `on-click: x` reaches the app as
    /// `action_prefix + x`. Its styles are its own, then the host styles named in `base` (the
    /// app's buttons' look, shared on purpose), then the theme's tokens. Where it stands is the
    /// parent's: a fragment's profile has no position.
    pub fn mount(
        &mut self,
        ui: &mut Ui,
        parent: Id,
        frag: &Sheet,
        component: &str,
        base: &[&str],
        action_prefix: &str,
    ) -> Result<Mount, Error> {
        if !frag.components.contains_key(component) {
            return Err(Error::parse(0, format!("no component {component}")));
        }
        let a = self.adopt(frag, base, action_prefix);
        let root = self.instantiate(ui, parent, None, &a.name(component), &[], &a.key)?;
        Ok(Mount { key: a.key, root })
    }

    /// Takes in a fragment's components and styles once, under names of their own (the rules
    /// of `mount`), so that `instantiate_scoped` can build them many times. Each instance
    /// reads its own bindings: what a long list of styled rows (transcript lines) needs, without a
    /// mount (and a copy of the fragment) per row. Forget it with `unmount`'s rules: `drop_adopted`.
    pub fn adopt(&mut self, frag: &Sheet, base: &[&str], action_prefix: &str) -> Adopted {
        self.mounts += 1;
        let key = format!("~m{}", self.mounts);
        // The fragment's names never meet the host's: its styles and components are renamed
        // under the mount's key, its bindings too.
        let rename = |n: &str| under(&key, n);
        let mut styles: HashMap<String, Vec<(String, Val)>> = HashMap::default();
        for b in base {
            if let Some(st) = self.sheet.styles.get(*b) {
                styles.insert(b.to_string(), st.clone());
            }
        }
        for (n, st) in &frag.styles {
            styles.insert(n.clone(), st.clone());
        }
        fn fix_val(v: &Val, key: &str) -> Val {
            rebind(v, &|n| Some(Val::Bind(under(key, n))))
        }
        // A property as the mount has it: its bindings renamed, and what a press sends prefixed,
        // wherever it is written (a node or a style): the fragment's presses reach the app
        // only under its prefix.
        fn fix_prop(k: &str, v: &Val, key: &str, prefix: &str) -> (String, Val) {
            let v = fix_val(v, key);
            if k == "on-click" {
                if let Val::Ident(s) | Val::Str(s) = &v {
                    return (k.to_string(), Val::Str(format!("{prefix}{s}")));
                }
            }
            (k.to_string(), v)
        }
        fn fix(n: &Node, key: &str, prefix: &str, comps: &HashMap<String, Component>) -> Node {
            let kind = if comps.contains_key(&n.kind) { under(key, &n.kind) } else { n.kind.clone() };
            let props = n.props.iter().map(|(k, v)| fix_prop(k, v, key, prefix)).collect();
            // Every class is the mount's own: one it neither defines nor was offered names no
            // style at all (the host's other styles stay out of reach).
            let classes = n.classes.iter().map(|c| under(key, c)).collect();
            Node {
                kind,
                id: n.id.clone(),
                classes,
                args: n.args.iter().map(|a| fix_val(a, key)).collect(),
                props,
                children: n.children.iter().map(|c| fix(c, key, prefix, comps)).collect(),
                line: n.line,
            }
        }
        let sheet = std::rc::Rc::make_mut(&mut self.sheet);
        for (n, st) in &styles {
            let st = st.iter().map(|(k, v)| fix_prop(k, v, &key, action_prefix)).collect();
            sheet.styles.insert(rename(n), st);
        }
        for (n, c) in &frag.components {
            let body = c.body.iter().map(|b| fix(b, &key, action_prefix, &frag.components)).collect();
            // `$param` in the body was renamed with every other binding: the parameter is too,
            // so an argument still reaches it.
            let params = c.params.iter().map(|p| rename(p)).collect();
            sheet.components.insert(rename(n), Component { params, body });
        }
        Adopted { key }
    }

    /// Builds component `component` of an adopted fragment under `parent` (at `at`, or last).
    /// Its ids are under `scope.`; its `$name` bindings are the instance's own, set with
    /// `set("{scope}/{name}")` (`Adopted::bind`). Returns the component's first root.
    #[allow(clippy::too_many_arguments)]
    pub fn instantiate_scoped(
        &mut self,
        ui: &mut Ui,
        parent: Id,
        at: Option<usize>,
        a: &Adopted,
        component: &str,
        args: &[Val],
        scope: &str,
    ) -> Result<Id, Error> {
        let name = a.name(component);
        let sheet = std::rc::Rc::clone(&self.sheet);
        let comp = sheet.components.get(&name).ok_or(Error::parse(0, format!("no component {component}")))?;
        let mut env: HashMap<String, Val> = comp.params.iter().cloned().zip(args.iter().cloned()).collect();
        // Every binding the fragment names (renamed under its key by `adopt`) maps to the
        // instance's own name. Nested components inherit these (`inst_at`).
        let pre = under(&a.key, "");
        for n in comp_binds(&sheet, &name) {
            if comp.params.contains(&n) {
                continue;
            }
            if let Some(tail) = n.strip_prefix(&pre) {
                env.insert(n.clone(), Val::Bind(format!("{scope}/{tail}")));
            }
        }
        let ctx = Inst { sheet: &sheet, env: &env, prefix: Some(scope) };
        self.inst_body(ui, parent, at, &comp.body, &ctx)?
            .ok_or(Error::parse(0, format!("component {component} is empty")))
    }

    /// Forgets the values of every binding under `scope/` (instances removed for good).
    pub fn forget_scope(&mut self, scope: &str) {
        let pre = format!("{scope}/");
        self.values.retain(|k, _| !k.starts_with(&pre));
        self.changed_binds.retain(|k| !k.starts_with(&pre));
    }

    /// Forgets an adopted fragment's names (its instances are the caller's to remove).
    pub fn drop_adopted(&mut self, a: &Adopted) {
        self.forget_key(&a.key);
    }

    /// Forgets the styles, components and binding values taken in under `key` (`adopt`).
    fn forget_key(&mut self, key: &str) {
        let pre = under(key, "");
        let sheet = std::rc::Rc::make_mut(&mut self.sheet);
        sheet.styles.retain(|k, _| !k.starts_with(&pre));
        sheet.components.retain(|k, _| !k.starts_with(&pre));
        self.values.retain(|k, _| !k.starts_with(&pre));
    }

    /// Removes a mount's elements and forgets its names.
    pub fn unmount(&mut self, ui: &mut Ui, m: &Mount) {
        ui.tree.remove(m.root);
        self.forget_key(&m.key);
        self.prune(ui);
    }

    /// Sets a mount's own binding `name`.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_in(&mut self, ui: &mut Ui, m: &Mount, name: &str, v: impl Into<Val>) {
        self.set(ui, &under(&m.key, name), v);
    }

    /// An element of a mount by its id in the fragment.
    pub fn get_in(&self, m: &Mount, id: &str) -> Option<Id> {
        self.rec.ids.get(&format!("{}.{id}", m.key)).copied()
    }

    pub fn get(&self, name: &str) -> Option<Id> {
        self.rec.ids.get(name).copied()
    }

    /// Every named element: its full name (`instance.id`) and its id.
    pub fn names(&self) -> impl Iterator<Item = (&str, &Id)> + '_ {
        self.rec.ids.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Sets binding `name` and updates every element that reads it.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set(&mut self, ui: &mut Ui, name: &str, v: impl Into<Val>) {
        let v = v.into();
        if self.values.get(name) == Some(&v) {
            return;
        }
        // A binding set again keeps its key: no allocation for a value that changes per frame.
        match self.values.get_mut(name) {
            Some(slot) => *slot = v.clone(),
            None => {
                self.values.insert(name.to_string(), v.clone());
            }
        }
        if !self.changed_binds.contains(name) {
            self.changed_binds.insert(name.to_string());
        }
        if let Some(list) = self.rec.binds.get_mut(name) {
            list.retain(|(id, _)| ui.tree.alive(*id));
            for (id, prop) in list.iter() {
                apply(ui, &self.sheet, *id, prop, &v);
            }
        }
    }

    /// Empties `id` (its children removed) and forgets their names at once: what a container
    /// built from the sheet needs before it is built again with the same names.
    pub fn clear(&mut self, ui: &mut Ui, id: Id) {
        ui.tree.clear_children(id);
        self.prune(ui);
    }

    /// Forgets bindings of elements that no longer exist. `update` does it when elements were
    /// removed since; call it to forget them sooner (names reused right after a removal).
    pub fn prune(&mut self, ui: &Ui) {
        self.seen_removals = ui.tree.removal_version;
        #[cfg(any(debug_assertions, test))]
        self.dev.prune(ui);
        // Prune on removal, not only when window/bindings next change. Scrolling can create
        // thousands of short-lived component instances without invalidating that update key.
        let dead = self.rec.retain_alive(|id| ui.tree.alive(id));
        self.tweens.retain(|(site, _), _| !dead.contains(site));
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    fn inst(&mut self, ui: &mut Ui, parent: Id, n: &Node, ctx: &Inst<'_>) -> Result<Id, Error> {
        self.inst_at(ui, parent, None, n, ctx)
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    fn inst_at(&mut self, ui: &mut Ui, parent: Id, at: Option<usize>, n: &Node, ctx: &Inst<'_>) -> Result<Id, Error> {
        let Inst { sheet, env, prefix } = *ctx;
        let full_id = n.id.as_ref().map(|i| match prefix {
            Some(p) if !p.is_empty() => format!("{p}.{i}"),
            _ => i.clone(),
        });
        // A component instance.
        if let Some(comp) = sheet.components.get(&n.kind) {
            let args: Vec<Val> = n.args.iter().map(|a| subst(a, env).into_owned()).collect();
            let mut cenv: HashMap<String, Val> = comp.params.iter().cloned().zip(args).collect();
            // An adopted fragment's instance bindings (`instantiate_scoped`) reach its nested
            // components; a host's own names never start with `~`.
            for (k, v) in env {
                if adopted_name(k) {
                    cenv.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            for (k, v) in &n.props {
                // `name: value` on an instance passes a parameter by name…
                if comp.params.contains(k) {
                    cenv.insert(k.clone(), subst(v, env).into_owned());
                }
            }
            let child_prefix = full_id.clone().or(prefix.map(str::to_string));
            let child_ctx = Inst { sheet, env: &cenv, prefix: child_prefix.as_deref() };
            let first = self
                .inst_body(ui, parent, at, &comp.body, &child_ctx)?
                .ok_or(Error::parse(n.line, format!("component {} is empty", n.kind)))?;
            #[cfg(any(debug_assertions, test))]
            {
                let body = ui.tree.dev_label(first).unwrap_or("").to_string();
                ui.tree.set_dev_label(first, format!("{} = {body}", reload::label_key(n)));
            }
            if let Some(fid) = full_id {
                self.rec.ids.insert(fid, first);
            }
            // …other props style the component's root, and children are appended to it.
            for (k, v) in &n.props {
                if !comp.params.contains(k) {
                    self.prop(ui, sheet, first, k, &subst(v, env), n.line)?;
                }
            }
            for c in &n.children {
                self.inst(ui, first, c, ctx)?;
            }
            return Ok(first);
        }
        let (layout, visual, content) =
            kind_defaults(&n.kind).ok_or(Error::parse(n.line, format!("unknown element {}", n.kind)))?;
        let id = match at {
            Some(a) => ui.tree.insert(parent, a, layout, visual, content),
            None => ui.tree.add(parent, layout, visual, content),
        };
        if let Some(fid) = &full_id {
            self.rec.ids.insert(fid.clone(), id);
        }
        #[cfg(any(debug_assertions, test))]
        {
            self.dev.made(id);
            ui.tree.set_dev_label(id, reload::label(n));
        }
        // A mount's elements do not take the host's per-kind styles (a host `style Text`):
        // only what the mount was offered.
        let mounted = prefix.is_some_and(adopted_name);
        if mounted {
        } else if let Some(st) = sheet.styles.get(&n.kind) {
            for (k, v) in st {
                self.prop(ui, sheet, id, k, &subst(v, env), n.line)?;
            }
        }
        for c in &n.classes {
            let st = sheet.styles.get(c).ok_or(Error::parse(n.line, format!("no style .{c}")))?;
            for (k, v) in st {
                self.prop(ui, sheet, id, k, &subst(v, env), n.line)?;
            }
        }
        for (k, v) in &n.props {
            self.prop(ui, sheet, id, k, &subst(v, env), n.line)?;
        }
        if n.kind == "Edit" {
            let hint = n.props.iter().find(|(k, _)| k == "hint").and_then(|(_, v)| hint_text(ui, &subst(v, env)));
            // Its text's `size` / `line` / `weight`, written on it (default 14 / 20), are its text's:
            // the field itself holds no text.
            let tc = match ui.tree.el(id).content().clone() {
                Content::Text(t) => {
                    ui.tree.set_content(id, Content::None);
                    TextContent { text: String::new(), ..t }
                }
                _ => TextContent { size: 14.0, line: 20.0, ..Default::default() },
            };
            let fg = ui.tree.el(id).visual().fg;
            let hint_fg = resolve_color(sheet, &Val::Ident("text-secondary".into())).unwrap_or(fg);
            ui.make_edit(id, tc, fg, hint_fg, hint.as_deref().unwrap_or(""));
            let selects = n
                .props
                .iter()
                .any(|(k, v)| k == "select-on-focus" && matches!(subst(v, env).as_ref(), Val::Bool(true)));
            ui.set_edit_select_on_focus(id, selects);
            let action = n.props.iter().find(|(k, _)| k == "on-edit").and_then(|(_, v)| match subst(v, env).as_ref() {
                Val::Str(s) | Val::Ident(s) => Some(s.clone()),
                _ => None,
            });
            ui.set_edit_action(id, action.as_deref());
        }
        for c in &n.children {
            self.inst(ui, id, c, ctx)?;
        }
        Ok(id)
    }

    #[cfg_attr(any(debug_assertions, test), track_caller)]
    fn prop(&mut self, ui: &mut Ui, sheet: &Sheet, id: Id, k: &str, v: &Val, line: usize) -> Result<(), Error> {
        if units::PROPS.contains(&k) {
            self.unit_prop(id, k, v);
            return Ok(());
        }
        if let Val::Bind(name) = v {
            self.rec.binds.entry(name.clone()).or_default().push((id, k.to_string()));
            if let Some(cur) = self.values.get(name).cloned() {
                apply(ui, sheet, id, k, &cur);
            }
            return Ok(());
        }
        if FIELD_PROPS.contains(&k) {
            // Set up with the field (`inst`); a key's text follows the locale.
            if let ("hint", Val::Key(key)) = (k, v) {
                self.rec.keyed.push((id, k.to_string(), key.clone()));
            }
            return Ok(());
        }
        if let Val::Key(key) = v {
            if !apply(ui, sheet, id, k, v) {
                return Err(Error::parse(line, format!("bad property {k}: @{key}")));
            }
            self.rec.keyed.push((id, k.to_string(), key.clone()));
            return Ok(());
        }
        // A token whose parts are expressions (a type ramp at the scaling law:
        // `token body = 14 * s_t, 20 * s_t, 400;`) is those expressions where it is used.
        let v = match v {
            Val::Ident(t) => token(sheet, t).filter(|x| has_expr(x)).unwrap_or(v),
            _ => v,
        };
        if has_expr(v) {
            let site = property_site(id, k);
            let now = self.eval_val(v, site);
            self.rec.push_prop(DynProp::new(id, k, v.clone(), Some(now.clone())));
            if !apply(ui, sheet, id, k, &now) {
                return Err(Error::parse(line, format!("bad property {k}: {now:?}")));
            }
            return Ok(());
        }
        if !apply(ui, sheet, id, k, v) {
            return Err(Error::parse(line, format!("bad property {k}: {v:?}")));
        }
        Ok(())
    }
}
